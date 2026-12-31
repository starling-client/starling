//! Frame generation (a Sunrise setting, off by default): Feather (`feather.rs`) makes a
//! frame halfway between each two real ones. The world, without the hand and HUD, is kept at
//! the screen's size each frame; Feather runs on it and the one before, the hand and HUD are
//! drawn over the made frame as over the real one, and a present thread shows the made frame,
//! then the real one half a real frame later.
//!
//! The renderer draws into frames of its own while this is on; the present thread
//! puts each on the swapchain, which it alone acquires and presents.
//!
//! With HDR output (the float frame with the HUD's layer) the world kept is light, as the
//! frame holds it before the tone curve; the made frame's light goes through the frame's
//! own passes, the tone curve, the HUD's layer and `Hdr::present`, as the real frame's
//! does (`Renderer::draw_generated`).

mod feather;
#[cfg(test)]
mod hdr_tests;
mod worth;

use super::pack_timing::PassTiming;
use glam::{DMat4, DVec3, Mat4};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
pub use worth::Worth;

/// Frames to draw into: a pair being drawn, a pair waiting and a pair being shown.
const FRAMES: usize = 6;

/// `SUNRISE_FRAMEGEN_DEBUG=generated`: show only made frames , so a
/// screenshot or an offscreen frame is the made one; `motion`: the same, each made frame
/// showing its motion in red and green.
pub(super) fn generated_only() -> bool {
    debug().is_some()
}

fn debug() -> Option<&'static str> {
    static DEBUG: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    DEBUG
        .get_or_init(|| {
            std::env::var("SUNRISE_FRAMEGEN_DEBUG")
                .ok()
                .filter(|v| v == "generated" || v == "motion")
        })
        .as_deref()
}

pub struct FrameGen {
    pub on: bool,
    /// On a window, whether it is worth running now.
    pub worth: Worth,
    /// The present thread failed to show a frame (or died): until the renderer has
    /// acquired a frame itself, the normal path runs and handles the surface.
    pub paused: bool,
    /// The surface refused its last configuration (HDR's colour space, once the window is on
    /// a display without it) and kept its old swapchain, while wgpu describes its frames by
    /// the new size: the present thread's copy would overrun, a validation error that is
    /// fatal there. Frame generation stays off until the next attempt (`stop_to_configure`).
    pub refused: bool,
    /// Feather for the frame's format, or `None` within once this device refused it.
    feather: Option<(wgpu::TextureFormat, Option<feather::Feather>)>,
    gpu: Option<Gpu>,
    presenter: Option<Presenter>,
    /// When the last real frame was handed over, and the time between real frames.
    last: Option<Instant>,
    interval: Duration,
    /// The last frame's `view_proj` and camera.
    previous: Option<(DMat4, DVec3)>,
    /// The last frame's hand vertices and the bob and view they were drawn with.
    hand: Vec<crate::mesher::Vertex>,
    hand_view: Mat4,
    /// Offscreen, the frame the made frame is drawn into.
    offscreen_generated: Option<wgpu::Texture>,
    /// Real frames and made ones handed to the screen since `shown_since`, and the share
    /// of real frames that had a made frame over the last half second (the F3 screen's),
    /// `None` while off.
    real: u32,
    made: u32,
    shown_since: Instant,
    pub made_share: Option<f32>,
}

/// What runs on the GPU for one screen size.
struct Gpu {
    size: [u32; 2],
    format: wgpu::TextureFormat,
    pair: feather::Pair,
    /// The worlds at the screen's size of this frame (`now`) and the one before, taking turns,
    /// and bindings that copy them (`Post::show`).
    worlds: [wgpu::TextureView; 2],
    groups: [wgpu::BindGroup; 2],
    now: usize,
    /// The next frame has no previous one.
    reset: bool,
}

impl FrameGen {
    pub fn new() -> Self {
        Self {
            on: false,
            worth: Worth::new(),
            paused: false,
            refused: false,
            feather: None,
            gpu: None,
            presenter: None,
            last: None,
            interval: Duration::from_millis(16),
            previous: None,
            hand: Vec::new(),
            hand_view: Mat4::IDENTITY,
            offscreen_generated: None,
            real: 0,
            made: 0,
            shown_since: Instant::now(),
            made_share: None,
        }
    }

    /// `stop`, before the surface is configured again: what it `refused` no longer counts.
    pub fn stop_to_configure(&mut self) {
        self.refused = false;
        self.stop();
    }

    /// Ends frame generation's frames and present thread: before the surface is
    /// reconfigured or the renderer acquires from it itself.
    pub fn stop(&mut self) {
        self.presenter = None;
        self.made_share = None;
        (self.real, self.made) = (0, 0);
        self.last = None;
        self.previous = None;
        self.hand.clear();
        if let Some(gpu) = &mut self.gpu {
            gpu.reset = true;
        }
    }

    /// The hand for the made frame, appended to `out`: each vertex halfway between where
    /// it was on screen last frame and where it is now (the hand swings and bobs on its
    /// own, so the world's interpolation can't move it), in this frame's space
    /// (`view`: this frame's bob and view). This frame's hand where the two differ in
    /// shape (another item, the first frame).
    pub fn halfway_hand(
        &mut self,
        hand: &[crate::mesher::Vertex],
        view: Mat4,
        out: &mut Vec<crate::mesher::Vertex>,
    ) {
        let same = self.hand.len() == hand.len()
            && self
                .hand
                .iter()
                .zip(hand)
                .all(|(a, b)| a.layer == b.layer && a.uv == b.uv);
        if same {
            let back = view.inverse();
            out.extend(self.hand.iter().zip(hand).map(|(before, now)| {
                let then = self.hand_view.transform_point3(before.pos.into());
                let mid = (then + view.transform_point3(now.pos.into())) * 0.5;
                crate::mesher::Vertex {
                    pos: back.transform_point3(mid).into(),
                    ..*now
                }
            }));
        } else {
            out.extend_from_slice(hand);
        }
        self.hand.clear();
        self.hand.extend_from_slice(hand);
        self.hand_view = view;
    }

    /// Whether this device runs Feather on frames of `format`. The first time it makes the
    /// passes; a device that refuses them plays on without frame generation.
    pub fn runs(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat) -> bool {
        if self.feather.as_ref().is_none_or(|(f, _)| *f != format) {
            self.gpu = None;
            let feather = feather::Feather::new(device, format)
                .inspect_err(|e| {
                    log::warn!("Sunrise renderer: no frame generation on this graphics driver: {e}")
                })
                .ok();
            self.feather = Some((format, feather));
        }
        self.feather.as_ref().is_some_and(|(_, f)| f.is_some())
    }

    fn feather(&self) -> &feather::Feather {
        let feather = self.feather.as_ref().and_then(|(_, f)| f.as_ref());
        feather.expect("runs() was true this frame")
    }

    /// Frames to draw the real and the made frame into, from the present thread's
    /// (started for this `config`'s surface) or, offscreen, the offscreen target and
    /// one of its own. `None` once the present thread failed or died: it is stopped and
    /// frame generation `paused`.
    pub fn frames(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface: Option<&Arc<wgpu::Surface<'static>>>,
        offscreen: Option<&wgpu::Texture>,
        window: &Arc<winit::window::Window>,
        config: &wgpu::SurfaceConfiguration,
    ) -> Option<(wgpu::Texture, wgpu::Texture)> {
        let Some(surface) = surface else {
            let real = offscreen.cloned().unwrap_or_else(|| frame(device, config));
            if self
                .offscreen_generated
                .as_ref()
                .is_none_or(|t| t.size() != real.size())
            {
                self.offscreen_generated = Some(frame(device, config));
            }
            let generated = self.offscreen_generated.clone().expect("made above");
            return Some((real, generated));
        };
        if self.presenter.as_ref().is_some_and(|p| p.config != *config) {
            self.presenter = None;
        }
        let presenter = self.presenter.get_or_insert_with(|| {
            Presenter::start(device, queue, surface.clone(), window.clone(), config)
        });
        // A closed channel: the thread died.
        let pair = if presenter.failed() {
            None
        } else {
            presenter.free.recv().ok().zip(presenter.free.recv().ok())
        };
        if pair.is_none() {
            self.stop();
            self.paused = true;
        }
        pair
    }

    /// The world's target at the screen's size this frame, in the frame's `format`:
    /// where the world is drawn, or `Post::finish` draws it (`Post::only_copies`). Once a frame: the last one's becomes the previous.
    pub fn world(
        &mut self,
        device: &wgpu::Device,
        post: &super::world_post::Post,
        config: &wgpu::SurfaceConfiguration,
        format: wgpu::TextureFormat,
    ) -> wgpu::TextureView {
        let size = [config.width, config.height];
        if self
            .gpu
            .as_ref()
            .is_none_or(|g| g.size != size || g.format != format)
        {
            let worlds = [0, 1].map(|_| {
                device
                    .create_texture(&wgpu::TextureDescriptor {
                        label: Some("Frame generation world"),
                        size: wgpu::Extent3d {
                            width: size[0],
                            height: size[1],
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        // As the world target's (`Post::prepare`), which it stands in for.
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                            | wgpu::TextureUsages::TEXTURE_BINDING
                            | wgpu::TextureUsages::COPY_SRC,
                        view_formats: &[],
                    })
                    .create_view(&Default::default())
            });
            self.gpu = Some(Gpu {
                size,
                format,
                pair: self.feather().pair(device, size, &worlds),
                groups: [0, 1].map(|i| post.bind(device, &worlds[i])),
                worlds,
                now: 0,
                reset: true,
            });
        }
        let gpu = self.gpu.as_mut().expect("made above");
        gpu.now = 1 - gpu.now;
        gpu.worlds[gpu.now].clone()
    }

    /// Copy this frame's world onto `screen` for the real frame, or draw the made frame's
    /// (`made`, after `generate`).
    pub fn show_world(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        post: &super::world_post::Post,
        screen: &wgpu::TextureView,
        made: bool,
        timing: Option<&mut PassTiming>,
    ) {
        let gpu = self.gpu.as_ref().expect("world() ran this frame");
        if made {
            let motion = debug() == Some("motion");
            self.feather()
                .picture(encoder, &gpu.pair, gpu.now, screen, motion, timing);
        } else {
            post.show(encoder, screen, &gpu.groups[gpu.now], timing);
        }
    }

    /// This frame's clip space to the last one's for what is far away, from their `view_proj`s
    /// (relative to `camera`, without jitter). `None` where nothing lies between the two: the
    /// first frame, a teleport, a view turned so far that its middle was not on the last screen.
    fn turn(&mut self, view_proj: Mat4, camera: DVec3) -> Option<Mat4> {
        /// Blocks a frame: past any flight, short of most teleports.
        const JUMP: f64 = 8.0;
        let now = view_proj.as_dmat4();
        let (before, from) = self.previous.replace((now, camera))?;
        let turn = before * now.inverse();
        let middle = turn.w_axis;
        (from.distance(camera) < JUMP
            && middle.w > 0.0
            && middle.x.abs().max(middle.y.abs()) < middle.w)
            .then(|| turn.as_mat4())
    }

    /// Draw the made frame's world onto `generated`. `view_proj` and `camera`: this frame's
    /// (`turn`). `peak`: on the float frame, the display's peak in paper whites. Returns false when there is no made frame (the first
    /// after a reset): `generated` then holds this frame's world.
    pub fn generate(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        post: &super::world_post::Post,
        generated: &wgpu::TextureView,
        (view_proj, camera): (Mat4, DVec3),
        peak: Option<f32>,
        mut timing: Option<&mut PassTiming>,
    ) -> bool {
        let gpu = self.gpu.as_mut().expect("world() ran this frame");
        let reset = std::mem::take(&mut gpu.reset);
        let turn = self.turn(view_proj, camera).filter(|_| !reset);
        let gpu = self.gpu.as_ref().expect("world() ran this frame");
        // The frame holds light in vanilla's gamma (`Hdr`), the peak too then.
        let peak = peak.map_or(1.0, |p| p.powf(1.0 / 2.2));
        self.feather().follow(
            queue,
            encoder,
            &gpu.pair,
            gpu.now,
            peak,
            turn,
            timing.as_deref_mut(),
        );
        self.show_world(encoder, post, generated, turn.is_some(), timing);
        turn.is_some()
    }

    /// The present thread presented a frame.
    pub fn shown(&self) -> bool {
        self.presenter
            .as_ref()
            .is_some_and(|p| p.shown.load(Ordering::Relaxed))
    }

    /// What hands this frame's pair to the present thread, to run after the frame's
    /// submission, on any thread: the made frame (when `made`) goes first. It waits while
    /// another pair is waiting. `None` without a present thread (offscreen).
    pub fn hand_over(
        &mut self,
        real: wgpu::Texture,
        generated: wgpu::Texture,
        made: bool,
    ) -> Option<super::submit::AfterSubmit> {
        let now = Instant::now();
        if let Some(last) = self.last {
            // A real frame's time, smoothed: the made frame shows for half of it.
            let dt = (now - last).min(Duration::from_millis(250));
            self.interval = self.interval.mul_f32(0.9) + dt.mul_f32(0.1);
        }
        self.last = Some(now);
        self.real += 1;
        self.made += u32::from(made && !generated_only());
        if now - self.shown_since >= Duration::from_millis(500) {
            self.made_share = Some(self.made as f32 / self.real as f32);
            (self.real, self.made, self.shown_since) = (0, 0, now);
        }
        let send = self.presenter.as_ref()?.send.clone()?;
        let pair = if generated_only() {
            Pair {
                first: None,
                second: generated,
                spare: Some(real),
                interval: self.interval,
            }
        } else if made {
            Pair {
                first: Some(generated),
                second: real,
                spare: None,
                interval: self.interval,
            }
        } else {
            Pair {
                first: None,
                second: real,
                spare: Some(generated),
                interval: self.interval,
            }
        };
        Some(Box::new(move || {
            let _ = send.send(pair);
        }))
    }
}

impl super::Renderer {
    /// Frame generation's part of a frame once the world is drawn (`scaled`): the world at the
    /// screen's size becomes the real frame's on `view_target` (`target`'s), and the made
    /// frame is drawn onto `generated`, the hand and HUD over it (`overlay`) as over the real
    /// one. Returns whether there is a made frame.
    ///
    /// With HDR output the made frame's world is light, as the real one's: it takes the frame
    /// first and goes through the same passes, the tone curve, the HUD's layer and the last
    /// pass into `generated`, so the two match in brightness, tone curve and HUD; then this
    /// frame's world takes the frame. Under `SUNRISE_FRAMEGEN_DEBUG` it is the made frame's
    /// world again, so screenshots, drawn from HDR's targets, show the made frame too.
    pub(super) fn draw_generated(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        frame: &super::Frame,
        view_proj: Mat4,
        overlay: &super::Overlay,
        (view_target, target, generated): (&wgpu::TextureView, &wgpu::Texture, &wgpu::Texture),
        lifts_world: bool,
    ) -> bool {
        // Else the world was drawn straight into it.
        if !self.world_post.only_copies() {
            let format = self.output.frame.format;
            let world = self
                .frame_gen
                .world(&self.device, &self.world_post, &self.config, format);
            let timing = self.own_timing.as_mut();
            self.world_post.finish(&self.queue, encoder, &world, timing);
        }
        let peak = self
            .hdr
            .as_ref()
            .map(|h| (h.peak / h.paper_white.max(1.0)).max(1.0));
        let generated_view = generated.create_view(&wgpu::TextureViewDescriptor {
            format: Some(generated.format().remove_srgb_suffix()),
            ..Default::default()
        });
        let made_onto = match peak {
            Some(_) => (view_target, target),
            None => {
                self.frame_gen.show_world(
                    encoder,
                    &self.world_post,
                    view_target,
                    false,
                    self.own_timing.as_mut(),
                );
                (&generated_view, generated)
            }
        };
        let made = self.frame_gen.generate(
            &self.queue,
            encoder,
            &self.world_post,
            made_onto.0,
            (view_proj, frame.camera),
            peak,
            self.own_timing.as_mut(),
        );
        // With HDR output, a reset's world too under the debug view, which shows `generated`.
        if made || peak.is_some() && generated_only() {
            self.draw_overlay(encoder, frame, made_onto.0, made_onto.1, overlay);
            if let Some(hdr) = &self.hdr {
                hdr.present(&self.queue, encoder, generated, lifts_world, None);
            }
        }
        if peak.is_some() {
            let debug = made && generated_only();
            self.frame_gen.show_world(
                encoder,
                &self.world_post,
                view_target,
                debug,
                self.own_timing.as_mut(),
            );
        }
        made
    }
}

/// A frame to draw into, like the swapchain's.
fn frame(device: &wgpu::Device, config: &wgpu::SurfaceConfiguration) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Frame generation frame"),
        size: wgpu::Extent3d {
            width: config.width,
            height: config.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        // As the frame's passes write the swapchain: unconverted.
        format: config.format.remove_srgb_suffix(),
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

/// One real frame's frames for the present thread: `first` (the made frame) now,
/// `second` (the real one) half an `interval` later; `spare` goes straight back.
struct Pair {
    first: Option<wgpu::Texture>,
    second: wgpu::Texture,
    spare: Option<wgpu::Texture>,
    interval: Duration,
}

/// Whether the present thread may call `Window::pre_present_notify`.
///
/// On macOS winit implements that call as `dispatch_sync` onto the main queue,
/// and the callback it runs there is empty. This thread is not the main thread.
/// The main thread is blocked in the pair channel until `show` returns, so the
/// sync never runs and the window stops (spinning cursor). Wayland is the
/// platform that uses the notify.
fn notify_before_present(vsync: bool) -> bool {
    vsync && cfg!(not(target_os = "macos"))
}

/// The thread that puts frames on the swapchain and presents them on time.
struct Presenter {
    config: wgpu::SurfaceConfiguration,
    send: Option<mpsc::SyncSender<Pair>>,
    free: mpsc::Receiver<wgpu::Texture>,
    /// The surface gave something other than a frame: the renderer takes it back.
    failed: Arc<AtomicBool>,
    /// A frame was presented.
    shown: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Presenter {
    fn start(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface: Arc<wgpu::Surface<'static>>,
        window: Arc<winit::window::Window>,
        config: &wgpu::SurfaceConfiguration,
    ) -> Self {
        // One pair waiting at most: the renderer then waits as for a swapchain image.
        let (send, receive) = mpsc::sync_channel::<Pair>(1);
        let (give, free) = mpsc::channel();
        for _ in 0..FRAMES {
            let _ = give.send(frame(device, config));
        }
        let (device, queue) = (device.clone(), queue.clone());
        let vsync = config.present_mode == wgpu::PresentMode::Fifo;
        let failed = Arc::new(AtomicBool::new(false));
        let failed_here = failed.clone();
        let shown = Arc::new(AtomicBool::new(false));
        let shown_here = shown.clone();
        let thread = thread::Builder::new()
            .name("Frame generation present".into())
            .spawn(move || {
                let mut draw = super::readback::Readback::default();
                let mut show = |texture: &wgpu::Texture| {
                    if failed_here.load(Ordering::Relaxed) {
                        return;
                    }
                    // Anything but a frame (outdated, lost, occluded...): the renderer
                    // stops this thread and acquires itself, handling it as it does
                    // without frame generation. A suboptimal frame still shows.
                    // This runs off the main thread. On macOS the Metal acquire must
                    // not call into AppKit here, and `nextDrawable` must be able to
                    // time out: the main thread waits on this thread for targets.
                    let target = match surface.get_current_texture() {
                        wgpu::CurrentSurfaceTexture::Success(t) => t,
                        wgpu::CurrentSurfaceTexture::Suboptimal(t) => {
                            failed_here.store(true, Ordering::Relaxed);
                            t
                        }
                        _ => {
                            failed_here.store(true, Ordering::Relaxed);
                            return;
                        }
                    };
                    let mut encoder = device.create_command_encoder(&Default::default());
                    // OpenGL's surfaces can only be drawn onto.
                    if (target.texture.usage()).contains(wgpu::TextureUsages::COPY_DST) {
                        encoder.copy_texture_to_texture(
                            texture.as_image_copy(),
                            target.texture.as_image_copy(),
                            target.texture.size(),
                        );
                    } else {
                        draw.draw_onto(&device, &mut encoder, texture, &target.texture);
                    }
                    queue.submit([encoder.finish()]);
                    if notify_before_present(vsync) {
                        window.pre_present_notify();
                    }
                    queue.present(target);
                    shown_here.store(true, Ordering::Relaxed);
                };
                while let Ok(pair) = receive.recv() {
                    if let Some(first) = pair.first {
                        let shown = Instant::now();
                        show(&first);
                        let _ = give.send(first);
                        // ponytail: sleep pacing; a spin for the last half millisecond
                        // if it shows uneven on some systems.
                        let due = shown + pair.interval / 2;
                        if let Some(wait) = due.checked_duration_since(Instant::now()) {
                            thread::sleep(wait);
                        }
                    }
                    show(&pair.second);
                    let _ = give.send(pair.second);
                    if let Some(spare) = pair.spare {
                        let _ = give.send(spare);
                    }
                }
            })
            .expect("spawn the frame generation present thread");
        Self {
            config: config.clone(),
            send: Some(send),
            free,
            failed,
            shown,
            thread: Some(thread),
        }
    }

    /// The surface failed it or the thread died (a panic).
    fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed) || self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        self.send = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesher::Vertex;
    use glam::Vec3;

    fn vertex(pos: Vec3) -> Vertex {
        Vertex {
            pos: pos.into(),
            ..bytemuck::Zeroable::zeroed()
        }
    }

    /// macOS must not hop to the main queue from the present thread. That hop is
    /// what froze the window with upscaling and frame generation on.
    #[test]
    fn the_present_thread_does_not_wait_on_the_main_queue() {
        assert!(!notify_before_present(false));
        assert_eq!(notify_before_present(true), cfg!(not(target_os = "macos")));
    }

    /// A step and a small turn have a frame between them; the first frame, a teleport and a
    /// view from the front (F5) have none.
    #[test]
    fn a_jump_of_the_camera_has_no_frame_between() {
        let proj = Mat4::perspective_infinite_reverse_rh(1.2, 2.0, 0.05);
        let looking = |yaw: f32| proj * Mat4::from_rotation_y(yaw);
        let at = DVec3::new(10.0, 64.0, 10.0);
        let mut fg = FrameGen::new();
        assert!(fg.turn(looking(0.0), at).is_none());
        let turn = fg.turn(looking(0.1), at + DVec3::X).expect("a pair");
        // What is far ahead now was on the last screen where that frame's projection puts it.
        let ahead = Mat4::from_rotation_y(0.1).inverse() * glam::Vec4::NEG_Z;
        let before = looking(0.0) * ahead;
        let moved = turn * glam::Vec4::new(0.0, 0.0, 0.0, 1.0);
        assert!((before.x / before.w - moved.x / moved.w).abs() < 1e-3);
        assert!(fg.turn(looking(0.1), at + DVec3::X * 100.0).is_none());
        assert!(fg.turn(looking(0.1), at + DVec3::X * 100.0).is_some());
        let front = looking(0.1 + std::f32::consts::PI);
        assert!(fg.turn(front, at + DVec3::X * 100.0).is_none());
    }

    /// A swing lands halfway; a hand still on screen while the camera turns stays still;
    /// another item shows as it is.
    #[test]
    fn the_made_frame_s_hand_is_halfway_on_screen() {
        let mut fg = FrameGen::new();
        let mut out = Vec::new();
        fg.halfway_hand(
            &[vertex(Vec3::new(0.0, 0.0, -1.0))],
            Mat4::IDENTITY,
            &mut out,
        );
        fg.halfway_hand(
            &[vertex(Vec3::new(0.4, 0.0, -1.0))],
            Mat4::IDENTITY,
            &mut out,
        );
        assert!((Vec3::from(out[1].pos) - Vec3::new(0.2, 0.0, -1.0)).length() < 1e-6);
        // The camera turned: the vertex turned with it, the same on screen.
        let turned = Mat4::from_rotation_y(0.3);
        let on_screen = Vec3::new(0.4, 0.0, -1.0);
        let pos = turned.inverse().transform_point3(on_screen);
        fg.halfway_hand(&[vertex(pos)], turned, &mut out);
        assert!((Vec3::from(out[2].pos) - pos).length() < 1e-6);
        let mut other = vertex(Vec3::ZERO);
        other.uv = [0.5, 0.5];
        fg.halfway_hand(&[other], turned, &mut out);
        assert_eq!(out[3].pos, [0.0; 3]);
    }
}
