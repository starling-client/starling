// Feather (https://github.com/WesleyVanNeck/feather-framegen, commit ece7d8f), ported from GLSL ES to WGSL.
//
// MIT License
//
// Copyright (c) 2026 apklayer contributors
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

// Light frame generation from two pictures, with fragment passes only: no compute, no storage
// textures, which phone GPUs' drivers fail at. `feather.rs` runs the passes and says what each
// reads. `a` is the previous frame, `b` this one; a displacement is a fraction of the picture,
// from a to b.
//
// Differs from the GLSL, which knows the pictures alone and draws for any program:
// - The game says how the camera turned (`Params::turn`), so no pass looks for it, and the search
//   runs round it, and when it jumped, which is no pair (`FrameGen::turn`). The pictures have no
//   HUD, so none looks for what stands still over them.
// - A pass costs a phone about a millisecond however little it draws. The brightness
//   gain, which the GLSL drew into one pixel, is found in the search's vertex shader and goes
//   along in the vectors' alpha, and `pack` settles the vectors itself.
// - The levels are sized by rows and not as 1/4 of the frame, and there are two: a read at the
//   corner of four texels is the next level's.
// - Colours are compared through `seen`, so the float frame's light past white is compared by the
//   display's peak, while the picture keeps the frames' own light.

struct Params {
    /// This frame's clip space to the previous one's, for what is far away.
    turn: mat4x4<f32>,
    /// x: what brings the frame's brightest value to 1: 1 on an SDR frame.
    exposure: vec4<f32>,
}

@group(0) @binding(0) var linear_clamp: sampler;
@group(0) @binding(1) var<uniform> params: Params;
@group(0) @binding(2) var t0: texture_2d<f32>;
@group(0) @binding(3) var t1: texture_2d<f32>;
@group(0) @binding(4) var t2: texture_2d<f32>;

struct Varying {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    /// What the vertex shader found for the whole picture.
    @location(1) @interpolate(flat) whole: vec4<f32>,
}

fn corner(i: u32, whole: vec4<f32>) -> Varying {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var out: Varying;
    out.clip = vec4(p * 2.0 - 1.0, 0.0, 1.0);
    out.uv = vec2(p.x, 1.0 - p.y);
    out.whole = whole;
    return out;
}

@vertex fn vs(@builtin(vertex_index) i: u32) -> Varying {
    return corner(i, vec4(0.0));
}

fn read(t: texture_2d<f32>, uv: vec2<f32>) -> vec4<f32> {
    return textureSampleLevel(t, linear_clamp, uv, 0.0);
}

/// One texel of `t`, as a fraction of the picture.
fn texel(t: texture_2d<f32>) -> vec2<f32> {
    return 1.0 / vec2<f32>(textureDimensions(t));
}

fn seen(c: vec3<f32>) -> vec3<f32> {
    return min(c * params.exposure.x, vec3(1.0));
}

fn lum(c: vec3<f32>) -> f32 {
    return dot(c, vec3(0.299, 0.587, 0.114));
}

fn grid(x: i32, y: i32) -> vec2<f32> {
    return vec2(f32(x), f32(y));
}

/// How far the camera's turn moved what is at `uv`.
fn turned(uv: vec2<f32>) -> vec2<f32> {
    let p = params.turn * vec4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    if p.w <= 0.0 { return vec2(0.0); }
    let before = vec2(0.5 + 0.5 * p.x / p.w, 0.5 - 0.5 * p.y / p.w);
    return clamp(uv - before, vec2(-1.0), vec2(1.0));
}

/// The difference of two Y, Cb, Cr texels, chroma twice.
fn miss(e: vec3<f32>) -> f32 {
    return e.x + 2.0 * (e.y + e.z);
}

// Y, Cb, Cr of the pixels under each texel (9 bilinear taps). t0: the frame.
@fragment fn down(in: Varying) -> @location(0) vec4<f32> {
    let box = vec2(dpdx(in.uv.x), dpdy(in.uv.y));
    var c = vec3(0.0);
    for (var y = 0; y < 3; y++) {
        for (var x = 0; x < 3; x++) {
            c += seen(read(t0, in.uv + (grid(x, y) - 1.0) / 3.0 * box).rgb);
        }
    }
    c /= 9.0;
    let y = lum(c);
    return vec4(y, (c.b - y) * 0.564 + 0.5, (c.r - y) * 0.713 + 0.5, 1.0);
}

// The [1 3 3 1]/8 tent over 4 x 4 texels of the level above (4 bilinear taps). t0: that level.
@fragment fn halve(in: Varying) -> @location(0) vec4<f32> {
    let size = vec2<f32>((textureDimensions(t0) + 1u) / 2u);
    let q = 0.375 / size;
    return 0.25 * (read(t0, in.uv - q) + read(t0, in.uv + q)
        + read(t0, in.uv + vec2(q.x, -q.y)) + read(t0, in.uv + vec2(-q.x, q.y)));
}

// `whole`: the brightness gain from a to b (a flash, a fade): a * gain is compared with b. 1
// within 2 %. t0, t1: a and b at the coarse level.
@vertex fn vs_gain(@builtin(vertex_index) i: u32) -> Varying {
    var sa = 0.0;
    var sb = 0.0;
    for (var y = 0; y < 9; y++) {
        for (var x = 0; x < 12; x++) {
            let p = 0.04 + 0.92 * (grid(x, y) + 0.5) / vec2(12.0, 9.0);
            sa += read(t0, p).r;
            sb += read(t1, p).r;
        }
    }
    let k = clamp(sb / max(sa, 0.01), 0.5, 1.5);
    return corner(i, vec4(1.0 + sign(k - 1.0) * max(abs(k - 1.0) - 0.02, 0.0)));
}

/// A 3 x 3 match at `d`, taps `step` apart, symmetric (a at -d/2, b at +d/2); a tap off the
/// frame costs a constant. t0, t1: a and b.
fn cost(uv: vec2<f32>, d: vec2<f32>, step: vec2<f32>, k: vec3<f32>) -> f32 {
    let h = 0.5 * d;
    var s = 0.0;
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let p = uv + grid(x, y) * step;
            let o = abs(p - 0.5) + abs(h);
            let e = miss(abs(read(t1, p + h).rgb - k * read(t0, p - h).rgb));
            s += select(e, 0.06, max(o.x, o.y) > 0.5);
        }
    }
    return s / 9.0;
}

/// `search`'s match of b at `p` with a's texel.
fn near(a: vec3<f32>, p: vec2<f32>) -> f32 {
    return miss(abs(read(t1, p).rgb - a));
}

// Every displacement in steps of two texels within 4 steps of the camera's turn, a's window read
// once; a small cost for length keeps flat areas with the camera. Each read is at the corner of
// four texels, their mean. t0, t1: a and b at the coarse level.
@fragment fn search(in: Varying) -> @location(0) vec4<f32> {
    let uv = in.uv;
    let px = 2.0 * texel(t0);
    let g = turned(uv);
    let h = 0.5 * g;
    let k = vec3(in.whole.x, 1.0, 1.0);
    let o0 = vec2(-1.0, -1.0) * px;
    let o1 = vec2(0.0, -1.0) * px;
    let o2 = vec2(1.0, -1.0) * px;
    let o3 = vec2(-1.0, 0.0) * px;
    let o5 = vec2(1.0, 0.0) * px;
    let o6 = vec2(-1.0, 1.0) * px;
    let o7 = vec2(0.0, 1.0) * px;
    let o8 = vec2(1.0, 1.0) * px;
    let a0 = k * read(t0, uv - h + o0).rgb;
    let a1 = k * read(t0, uv - h + o1).rgb;
    let a2 = k * read(t0, uv - h + o2).rgb;
    let a3 = k * read(t0, uv - h + o3).rgb;
    let a4 = k * read(t0, uv - h).rgb;
    let a5 = k * read(t0, uv - h + o5).rgb;
    let a6 = k * read(t0, uv - h + o6).rgb;
    let a7 = k * read(t0, uv - h + o7).rgb;
    let a8 = k * read(t0, uv - h + o8).rgb;
    var best = vec2(0.0);
    var least = 1e9;
    for (var i = 0; i < 81; i++) {
        let o = grid(i % 9 - 4, i / 9 - 4);
        let l = 0.002 * length(o);
        if l >= least { continue; }
        let p = uv + h + o * px;
        // Written out: an array in a loop makes NVIDIA's compiler five times slower here.
        let c = (near(a0, p + o0) + near(a1, p + o1) + near(a2, p + o2)
            + near(a3, p + o3) + near(a4, p) + near(a5, p + o5)
            + near(a6, p + o6) + near(a7, p + o7) + near(a8, p + o8)) / 9.0 + l;
        if c < least {
            least = c;
            best = g + o * px;
        }
    }
    // Standing still on the screen, where that is not among them.
    if max(abs(g.x / px.x), abs(g.y / px.y)) > 0.5
        && cost(uv, vec2(0.0), px, k) + 0.002 < least { best = vec2(0.0); }
    return vec4(best, 0.0, in.whole.x);
}

// The coarser vectors round the texel and none at all, then the steps of one texel round the
// best. t0, t1: a and b at the fine level; t2: the coarser vectors.
@fragment fn refine(in: Varying) -> @location(0) vec4<f32> {
    let uv = in.uv;
    let px = 2.0 * texel(t0);
    let up = texel(t2);
    let centre = read(t2, uv);
    let k = vec3(centre.w, 1.0, 1.0);
    var v: array<vec2<f32>, 6>;
    v[0] = centre.xy;
    v[1] = read(t2, uv + vec2(up.x, 0.0)).xy;
    v[2] = read(t2, uv - vec2(up.x, 0.0)).xy;
    v[3] = read(t2, uv + vec2(0.0, up.y)).xy;
    v[4] = read(t2, uv - vec2(0.0, up.y)).xy;
    v[5] = vec2(0.0);
    var best = v[0];
    var least = cost(uv, best, 2.0 * px, k);
    for (var i = 1; i < 6; i++) {
        var known = false;
        for (var j = 0; j < i; j++) {
            let q = abs(v[i] - v[j]) / px;
            known = known || max(q.x, q.y) < 0.25;
        }
        if known { continue; }
        let c = cost(uv, v[i], 2.0 * px, k) + 0.002;
        if c < least {
            least = c;
            best = v[i];
        }
    }
    let from_here = best;
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            if x == 0 && y == 0 { continue; }
            let o = from_here + grid(x, y) * px;
            let c = cost(uv, o, 2.0 * px, k) + 0.002;
            if c < least {
                least = c;
                best = o;
            }
        }
    }
    return vec4(best, least, centre.w);
}

// A weighted vector median over 3 x 3 texels 3 apart: weights by match and by likeness of the
// picture there (edges stay). t0, t1: a and b at the fine level; t2: the vectors.
@fragment fn smooth_vectors(in: Varying) -> @location(0) vec4<f32> {
    let px = texel(t2);
    let kg = read(t2, in.uv).w;
    let k = vec3(kg, 1.0, 1.0);
    var v: array<vec4<f32>, 9>;
    var g: array<f32, 9>;
    var w: array<f32, 9>;
    for (var i = 0; i < 9; i++) {
        let q = in.uv + grid(i % 3 - 1, i / 3 - 1) * 3.0 * px;
        let m = read(t2, q);
        let a = kg * read(t0, q - 0.5 * m.xy).r;
        let b = read(t1, q + 0.5 * m.xy).r;
        v[i] = m;
        g[i] = 0.5 * (a + b);
        w[i] = 1.0 / (abs(a - b) + 0.02);
    }
    for (var i = 0; i < 9; i++) {
        let dg = (g[i] - g[4]) * 5.0;
        w[i] *= exp(-dg * dg);
    }
    let own = v[4];
    var best = own;
    var least = 1e9;
    for (var i = 0; i < 9; i++) {
        var s = 0.0;
        for (var j = 0; j < 9; j++) {
            s += w[j] * length((v[i].xy - v[j].xy) / px);
        }
        if s < least {
            least = s;
            best = v[i];
        }
    }
    let moved = best.xy - own.xy;
    if dot(moved, moved) > 0.25 * dot(px, px) {
        var c0 = 0.0;
        var c1 = 0.0;
        for (var y = -1; y <= 1; y++) {
            for (var x = -1; x <= 1; x++) {
                let q = in.uv + grid(x, y) * px;
                c0 += miss(abs(read(t1, q + 0.5 * own.xy).rgb - k * read(t0, q - 0.5 * own.xy).rgb));
                c1 += miss(abs(read(t1, q + 0.5 * best.xy).rgb - k * read(t0, q - 0.5 * best.xy).rgb));
            }
        }
        if c0 / 9.0 + 0.01 < c1 / 9.0 { best = own; }
    }
    return best;
}

/// Two least-squares (Lucas-Kanade) steps from `o` on 5 x 5 texels of the fine level, the
/// gradients of the first kept; zero stays zero. t0, t1: a and b at the fine level.
fn settle(uv: vec2<f32>, o: vec2<f32>, kg: f32) -> vec2<f32> {
    if all(o == vec2(0.0)) { return o; }
    let q = texel(t0);
    var v = o;
    var g: array<vec2<f32>, 25>;
    var sum: array<f32, 49>;
    var off_by: array<f32, 49>;
    for (var y = 0; y < 7; y++) {
        for (var x = 0; x < 7; x++) {
            let p = uv + (grid(x, y) - 3.0) * q;
            let a = kg * read(t0, p - 0.5 * v).r;
            let b = read(t1, p + 0.5 * v).r;
            sum[y * 7 + x] = a + b;
            off_by[y * 7 + x] = b - a;
        }
    }
    for (var n = 0; n < 2; n++) {
        var xx = 0.002;
        var yy = 0.002;
        var xy = 0.0;
        var r = vec2(0.0);
        for (var y = 0; y < 5; y++) {
            for (var x = 0; x < 5; x++) {
                let i = y * 5 + x;
                let c = y * 7 + x + 8;
                var e = 0.0;
                if n == 0 {
                    g[i] = 0.25 * vec2(sum[c + 1] - sum[c - 1], sum[c + 7] - sum[c - 7]);
                    e = off_by[c];
                } else {
                    let p = uv + (grid(x, y) - 2.0) * q;
                    e = read(t1, p + 0.5 * v).r - kg * read(t0, p - 0.5 * v).r;
                }
                let w = 0.05 / (abs(e) + 0.05);
                let h = g[i];
                xx += w * h.x * h.x;
                yy += w * h.y * h.y;
                xy += w * h.x * h.y;
                r -= w * e * h;
            }
        }
        let step = vec2(yy * r.x - xy * r.y, xx * r.y - xy * r.x) / max(xx * yy - xy * xy, 1e-9);
        v += clamp(step, vec2(-1.0), vec2(1.0)) * q;
    }
    return v;
}

// What the picture reads, in one texel: the settled vector and the gain. t0, t1: a and
// b at the fine level; t2: the vectors.
@fragment fn pack(in: Varying) -> @location(0) vec4<f32> {
    let found = read(t2, in.uv);
    return vec4(settle(in.uv, found.xy, found.w), 0.0, found.w);
}

fn outside(p: vec2<f32>) -> bool {
    let q = abs(p - 0.5);
    return max(q.x, q.y) > 0.5;
}

fn most(c: vec3<f32>) -> f32 {
    return max(c.r, max(c.g, c.b));
}

// The picture halfway. Most pixels: one read of the field, one of each frame. Where those two
// differ: the pictures of the four field texels round the pixel, each by its distance and its
// miss, a sample off the picture left out.
// t0, t1: the frames; t2: `pack`'s field.
@fragment fn picture(in: Varying) -> @location(0) vec4<f32> {
    // The pixel's own centre: some GPUs interpolate `in.uv` a hair off it, and a read there
    // mixes in the neighbours.
    let uv = in.clip.xy / vec2<f32>(textureDimensions(t0));
    let m = read(t2, uv);
    let kg = m.a;
    let pa = uv - 0.5 * m.xy;
    let pb = uv + 0.5 * m.xy;
    var a = read(t0, pa).rgb;
    var b = read(t1, pb).rgb;
    var w = mix(a, b, 0.5);
    let q = most(abs(seen(b) - kg * seen(a)));
    let oa = outside(pa);
    let ob = outside(pb);
    if q < 0.04 && !oa && !ob { return vec4(w, 1.0); }
    let size = vec2<f32>(textureDimensions(t2));
    let tc = uv * size - 0.5;
    let c = floor(tc);
    let f = tc - c;
    var sw = exp(-40.0 * q) * 0.3 + 1e-5;
    var least = q;
    var sa = a * sw;
    var sb = b * sw;
    if oa != ob {
        w = select(a * mix(1.0, kg, 0.5), b * mix(1.0 / kg, 1.0, 0.5), oa);
        sa = w * sw;
        sb = sa;
    }
    for (var i = 0; i < 4; i++) {
        let o = grid(i % 2, i / 2);
        let v = read(t2, (c + o * 3.0 - 1.0 + 0.5) / size).xy;
        let qa = uv - 0.5 * v;
        let qb = uv + 0.5 * v;
        if outside(qa) || outside(qb) { continue; }
        let na = read(t0, qa).rgb;
        let nb = read(t1, qb).rgb;
        let k = most(abs(seen(nb) - kg * seen(na)));
        let near_by = mix(1.0 - f, f, o);
        let r = (near_by.x * near_by.y + 0.1) * exp(-25.0 * k);
        sa += r * na;
        sb += r * nb;
        sw += r;
        least = min(least, k);
    }
    a = sa / sw;
    b = sb / sw;
    // Nothing matches: toward this frame, moved (one picture, not two).
    w = mix(mix(a, b, 0.5), b, smoothstep(0.15, 0.4, least));
    return vec4(w, 1.0);
}

// The debug view: the motion in red and green.
@fragment fn motion(in: Varying) -> @location(0) vec4<f32> {
    let m = read(t2, in.uv);
    return vec4(saturate(m.xy * 8.0 + 0.5), 0.5, 1.0);
}
