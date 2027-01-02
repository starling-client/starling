//! Feather (<https://github.com/WesleyVanNeck/feather-framegen>), ported from its OpenGL ES
//! passes: the frame halfway between two, from the two pictures and the camera's turn. Every pass
//! is one fullscreen triangle into an `Rgba8Unorm` or `Rgba16Float` target, so it runs on Vulkan,
//! OpenGL ES and the rest alike, on phone GPUs whose drivers fail at compute shaders too.
//!
//! Per frame: Y, Cb, Cr at `ROWS` rows and at half of them. Per pair: a search round the camera's
//! turn, a refinement, a weighted vector median, and all the picture needs in one texel, with two
//! least-squares steps. `feather.wgsl` has each pass.
//!
//! Phones set the shape: there a pass costs about a millisecond however little it draws, so there
//! are few, and what they read doesn't grow with the screen.

use crate::gfx::pack_timing::PassTiming;
use glam::Mat4;
use wgpu::TextureFormat::{Rgba8Unorm, Rgba16Float};

/// What each pass reads (`t0`..`t2` in the shader), by name.
#[derive(Clone, Copy)]
enum Input {
    /// The previous frame and this one at the screen's size.
    Before,
    Now,
    /// Level `n` of their pyramids, the finest first.
    LevelBefore(usize),
    LevelNow(usize),
    /// A target of `TARGETS`.
    Field(usize),
}
use Input::{Before, Field, LevelBefore, LevelNow, Now};

/// The finest level's rows. The levels and vectors cost the same on every screen of a shape.
const ROWS: u32 = 135;
const LEVELS: usize = 2;

const FOUND: usize = 0;
const REFINED: usize = 1;
const MEDIAN: usize = 2;
const PACKED: usize = 3;

/// A pair's targets: the shader entries (vertex, fragment) that fill each and what they read, in
/// the order they run.
const TARGETS: [([&str; 2], &[Input]); 4] = [
    (["vs_gain", "search"], &[LevelBefore(1), LevelNow(1)]),
    (
        ["vs", "refine"],
        &[LevelBefore(0), LevelNow(0), Field(FOUND)],
    ),
    (
        ["vs", "smooth_vectors"],
        &[LevelBefore(0), LevelNow(0), Field(REFINED)],
    ),
    (
        ["vs", "pack"],
        &[LevelBefore(0), LevelNow(0), Field(MEDIAN)],
    ),
];
/// The most textures a pass reads.
const READS: usize = 3;

/// `feather.wgsl`'s `Params`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    turn: [[f32; 4]; 4],
    exposure: [f32; 4],
}

/// The passes' pipelines: made once per device and frame format.
pub struct Feather {
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params: wgpu::Buffer,
    down: wgpu::RenderPipeline,
    halve: wgpu::RenderPipeline,
    fields: Vec<wgpu::RenderPipeline>,
    picture: wgpu::RenderPipeline,
    motion: wgpu::RenderPipeline,
}

/// One pass: its target and what it reads, for each of the two frames that can be this one.
struct Pass {
    target: [wgpu::TextureView; 2],
    group: [wgpu::BindGroup; 2],
}

/// The passes of one screen size. The two world textures take turns: frame `now` of a pair is
/// the previous one of the next, its pyramid with it.
pub struct Pair {
    pyramid: Vec<Pass>,
    fields: Vec<Pass>,
    picture: [wgpu::BindGroup; 2],
}

fn target(device: &wgpu::Device, size: [u32; 2], format: wgpu::TextureFormat) -> wgpu::TextureView {
    device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("Feather field"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
        .create_view(&Default::default())
}

fn draw(
    encoder: &mut wgpu::CommandEncoder,
    pipeline: &wgpu::RenderPipeline,
    group: &wgpu::BindGroup,
    onto: &wgpu::TextureView,
    timing: Option<wgpu::RenderPassTimestampWrites<'_>>,
) {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("Feather"),
        timestamp_writes: timing,
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: onto,
            resolve_target: None,
            depth_slice: None,
            // Every pixel is drawn: a tile GPU needn't load what was there.
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Store,
            },
        })],
        ..Default::default()
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, group, &[]);
    pass.draw(0..3, 0..1);
}

impl Feather {
    /// The passes for frames of `format`, or why this device can't run them: a half-float
    /// target it can't draw or filter, or a shader its driver refuses.
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Result<Self, String> {
        crate::core_shader::scoped(device, "Feather frame generation", || {
            let feather = Self::build(device, format);
            // What every pair makes, small: refused here and not in the middle of a frame.
            let worlds = [0, 1].map(|_| target(device, [64, 64], format));
            feather.pair(device, [64, 64], &worlds);
            feather
        })
    }

    fn build(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Feather"),
            source: wgpu::ShaderSource::Wgsl(include_str!("feather.wgsl").into()),
        });
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty,
            count: None,
        };
        let texture = wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Feather"),
            entries: &[
                entry(
                    0,
                    wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                ),
                entry(
                    1,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
            ]
            .into_iter()
            .chain((0..READS as u32).map(|i| entry(2 + i, texture)))
            .collect::<Vec<_>>(),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Feather"),
            bind_group_layouts: &[Some(&layout)],
            ..Default::default()
        });
        let pipeline = |[vertex, entry]: [&str; 2], format: wgpu::TextureFormat| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some(vertex),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(format.into())],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        Self {
            sampler: device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("Feather"),
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            }),
            params: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("Feather"),
                size: std::mem::size_of::<Params>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            down: pipeline(["vs", "down"], Rgba8Unorm),
            halve: pipeline(["vs", "halve"], Rgba8Unorm),
            fields: (TARGETS.iter())
                .map(|(entries, _)| pipeline(*entries, Rgba16Float))
                .collect(),
            picture: pipeline(["vs", "picture"], format),
            motion: pipeline(["vs", "motion"], format),
            layout,
        }
    }

    /// The passes at the screen's `size`, on the two `worlds` that take turns.
    pub fn pair(
        &self,
        device: &wgpu::Device,
        size: [u32; 2],
        worlds: &[wgpu::TextureView; 2],
    ) -> Pair {
        let rows = size[1].min(ROWS);
        let mut levels = [[(size[0] * rows).div_ceil(size[1]), rows]; LEVELS];
        for i in 1..LEVELS {
            levels[i] = levels[i - 1].map(|n| n.div_ceil(2));
        }
        let pyramids = [0, 1].map(|_| levels.map(|size| target(device, size, Rgba8Unorm)));
        let fields: Vec<_> = (0..TARGETS.len())
            .map(|i| target(device, field_size(i, &levels), Rgba16Float))
            .collect();
        // `now`: which of the two worlds is this frame.
        let group = |now: usize, inputs: &[Input]| {
            let view = |input: Input| match input {
                Before => &worlds[1 - now],
                Now => &worlds[now],
                LevelBefore(n) => &pyramids[1 - now][n],
                LevelNow(n) => &pyramids[now][n],
                Field(i) => &fields[i],
            };
            // A pass that reads fewer than `READS` has its first in the others' places.
            let textures = (0..READS).map(|i| wgpu::BindGroupEntry {
                binding: 2 + i as u32,
                resource: wgpu::BindingResource::TextureView(view(
                    *inputs.get(i).unwrap_or(&inputs[0]),
                )),
            });
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Feather"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: self.params.as_entire_binding(),
                    },
                ]
                .into_iter()
                .chain(textures)
                .collect::<Vec<_>>(),
            })
        };
        let both = |inputs: &[Input]| [0, 1].map(|now| group(now, inputs));
        Pair {
            pyramid: (0..LEVELS)
                .map(|n| Pass {
                    target: [0, 1].map(|now| pyramids[now][n].clone()),
                    group: match n {
                        0 => both(&[Now]),
                        _ => both(&[LevelNow(n - 1)]),
                    },
                })
                .collect(),
            fields: (TARGETS.iter().zip(&fields))
                .map(|((_, inputs), field)| Pass {
                    target: [field.clone(), field.clone()],
                    group: both(inputs),
                })
                .collect(),
            picture: both(&[Before, Now, Field(PACKED)]),
        }
    }

    /// World `now` is this frame: keep what the next pair needs of it and, with a `turn` since
    /// the previous one (this frame's clip space to that one's, for what is far away), find how
    /// the picture moved. `peak`: what counts as the brightest value, 1 on an SDR frame.
    pub fn follow(
        &self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        pair: &Pair,
        now: usize,
        peak: f32,
        turn: Option<Mat4>,
        mut timing: Option<&mut PassTiming>,
    ) {
        // Together on the F3 screen: a name's passes are summed.
        const NAME: &str = "Feather motion";
        let params = Params {
            turn: turn.unwrap_or_default().to_cols_array_2d(),
            exposure: [1.0 / peak, 0.0, 0.0, 0.0],
        };
        queue.write_buffer(&self.params, 0, bytemuck::bytes_of(&params));
        for (n, pass) in pair.pyramid.iter().enumerate() {
            let pipeline = if n == 0 { &self.down } else { &self.halve };
            let timing = timing.as_deref_mut().and_then(|t| t.writes(NAME));
            draw(
                encoder,
                pipeline,
                &pass.group[now],
                &pass.target[now],
                timing,
            );
        }
        if turn.is_some() {
            for (pipeline, pass) in self.fields.iter().zip(&pair.fields) {
                let timing = timing.as_deref_mut().and_then(|t| t.writes(NAME));
                draw(
                    encoder,
                    pipeline,
                    &pass.group[now],
                    &pass.target[now],
                    timing,
                );
            }
        }
    }

    /// The picture halfway to world `now` onto `onto`, or, for debugging, its `motion`.
    /// After `follow` with a pair.
    pub fn picture(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pair: &Pair,
        now: usize,
        onto: &wgpu::TextureView,
        motion: bool,
        timing: Option<&mut PassTiming>,
    ) {
        let pipeline = if motion { &self.motion } else { &self.picture };
        let timing = timing.and_then(|t| t.writes("Feather picture"));
        draw(encoder, pipeline, &pair.picture[now], onto, timing);
    }
}

/// `field`'s size, from the pyramid's `levels`.
fn field_size(field: usize, levels: &[[u32; 2]; LEVELS]) -> [u32; 2] {
    match field {
        // The search's reads fall on the corners of its level's texels.
        FOUND => levels[1].map(|n| n.div_ceil(4)),
        _ => levels[1],
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const SIZE: [u32; 2] = [640, 360];

    /// Feather's test picture: smooth noise that never repeats (a repeating pattern fools any
    /// motion search), in two octaves, moved by `shift` pixels; another scene per `seed`.
    fn scene(seed: u32, shift: [f32; 2]) -> Vec<u8> {
        let lattice = |x: i32, y: i32, c: u32| {
            let n = (x as u32)
                .wrapping_mul(374_761_393)
                .wrapping_add((y as u32).wrapping_mul(668_265_263))
                .wrapping_add(c.wrapping_mul(2_147_483_647))
                .wrapping_add(seed.wrapping_mul(1_274_126_177));
            let n = (n ^ (n >> 13)).wrapping_mul(1_274_126_177);
            ((n ^ (n >> 16)) & 1023) as f32 / 1023.0
        };
        let noise = |x: f32, y: f32, c: u32| {
            let (i, j) = (x.floor() as i32, y.floor() as i32);
            let [u, v] = [x - x.floor(), y - y.floor()].map(|t| t * t * (3.0 - 2.0 * t));
            let row = |j: i32| lattice(i, j, c) * (1.0 - u) + lattice(i + 1, j, c) * u;
            row(j) * (1.0 - v) + row(j + 1) * v
        };
        let mut pixels = Vec::with_capacity((SIZE[0] * SIZE[1] * 4) as usize);
        for y in 0..SIZE[1] {
            for x in 0..SIZE[0] {
                let (x, y) = (x as f32 - shift[0], y as f32 - shift[1]);
                let fine = 60.0 * noise(x / 9.0, y / 9.0, 3);
                pixels.extend(
                    [0, 1, 2].map(|c| (20.0 + 150.0 * noise(x / 37.0, y / 37.0, c) + fine) as u8),
                );
                pixels.push(255);
            }
        }
        pixels
    }

    pub fn upload(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        size: [u32; 2],
        format: wgpu::TextureFormat,
        pixels: &[u8],
    ) -> wgpu::TextureView {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            texture.as_image_copy(),
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(pixels.len() as u32 / size[1]),
                rows_per_image: None,
            },
            texture.size(),
        );
        texture.create_view(&Default::default())
    }

    /// `texture`'s texels (`texel` bytes each), row by row.
    pub fn read(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        texel: u32,
    ) -> Vec<u8> {
        let size = texture.size();
        let row = (size.width * texel).next_multiple_of(256);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(row * size.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: None,
                },
            },
            size,
        );
        queue.submit([encoder.finish()]);
        buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("wait for the GPU");
        let mapped = buffer.slice(..).get_mapped_range().expect("mapped");
        (mapped.chunks(row as usize))
            .flat_map(|line| line[..(size.width * texel) as usize].to_vec())
            .collect()
    }

    /// The mean difference in levels, away from the edges.
    fn error(a: &[u8], b: &[u8]) -> f32 {
        let (mut sum, mut count) = (0.0, 0.0);
        for y in 32..SIZE[1] - 32 {
            for x in 32..SIZE[0] - 32 {
                let i = ((y * SIZE[0] + x) * 4) as usize;
                for c in 0..3 {
                    sum += f32::from(a[i + c].abs_diff(b[i + c]));
                    count += 1.0;
                }
            }
        }
        sum / count
    }

    /// The made frame between two scenes.
    fn between(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scenes: [&[u8]; 2],
        turn: Mat4,
    ) -> Vec<u8> {
        let feather = Feather::new(device, Rgba8Unorm).expect("Feather runs here");
        let worlds = scenes.map(|s| upload(device, queue, SIZE, Rgba8Unorm, s));
        let pair = feather.pair(device, SIZE, &worlds);
        let made = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: worlds[0].texture().size(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        feather.follow(queue, &mut encoder, &pair, 0, 1.0, None, None);
        feather.follow(queue, &mut encoder, &pair, 1, 1.0, Some(turn), None);
        let onto = made.create_view(&Default::default());
        feather.picture(&mut encoder, &pair, 1, &onto, false, None);
        queue.submit([encoder.finish()]);
        read(device, queue, &made, 4)
    }

    /// Feather's own test: a picture moved 14, 6 pixels is halfway in the made frame, both
    /// axes the right way up. So is one the camera's turn moved further than the search looks.
    #[test]
    #[ignore = "daily"]
    fn a_moved_picture_lands_halfway() {
        let _gpu = crate::gfx::test_gpu::lock();
        let Some((_, device, queue)) = crate::gfx::test_gpu::optional_device() else {
            return;
        };
        let (a, b) = (scene(1, [0.0, 0.0]), scene(1, [14.0, 6.0]));
        let halfway = scene(1, [7.0, 3.0]);
        let blend: Vec<u8> = (a.iter().zip(&b)).map(|(a, b)| a.midpoint(*b)).collect();
        let (made, mixed) = (
            error(
                &between(&device, &queue, [&a, &b], Mat4::IDENTITY),
                &halfway,
            ),
            error(&blend, &halfway),
        );
        assert!(mixed > 3.0, "the scene moves too little to tell: {mixed}");
        assert!(made < 1.5 && made < 0.25 * mixed, "{made} against {mixed}");

        let turned = scene(1, [120.0, 0.0]);
        let turn = Mat4::from_translation(glam::Vec3::new(-2.0 * 120.0 / SIZE[0] as f32, 0.0, 0.0));
        let made = between(&device, &queue, [&a, &turned], turn);
        let made = error(&made, &scene(1, [60.0, 0.0]));
        assert!(made < 1.5, "a turn is off by {made}");
    }
}
