//! The Zest intro drawn on the CPU. Every frame depends only on the time.
//! The scene is laid out 720 units tall (the original video's size) and as wide as the window's shape asks.

use super::sound::Rng;
use rayon::prelude::*;

/// The scene's shorter side, in its own units (the logo is 440 wide).
const SHORT: usize = 720;

/// The scene's size for a window of this shape: the shorter side is `SHORT`, the longer one follows the window, so it fills portrait and
/// landscape screens alike. Only shapes past about 3.5 to 1 are left with bars.
pub fn size_for(w: usize, h: usize) -> (usize, usize) {
    let (w, h) = (w.max(1), h.max(1));
    if w >= h { ((SHORT * w / h).min(2560), SHORT) } else { (SHORT, (SHORT * h / w).min(2560)) }
}
pub const DUR: f32 = 4.7;
const NOTES: [f32; 3] = [0.32, 0.85, 1.32];
const CHORD: f32 = 1.7;
const G0: f32 = 2.6;
const G1: f32 = 3.6;
const COOL0: [f32; 3] = [0.418, 0.351, 0.985];
const BG: [f32; 3] = [0.012, 0.012, 0.04];
const LOGO_W: usize = 440;

fn sm(x: f32) -> f32 { let y = x.clamp(0.0, 1.0); y * y * (3.0 - 2.0 * y) }

struct Particle { r0: f32, th0: f32, dir: f32, omega: f32, tx: f32, ty: f32, tc: [f32; 3], stem: bool, delay: f32, cool: [f32; 3] }

/// RGBA in 0..1, straight (not premultiplied) alpha.
struct Img { w: usize, h: usize, px: Vec<[f32; 4]> }
impl Img {
    fn get(&self, x: i64, y: i64) -> [f32; 4] { if x < 0 || y < 0 || x >= self.w as i64 || y >= self.h as i64 { [0.0; 4] } else { self.px[y as usize * self.w + x as usize] } }
}

fn load_logo() -> Img {
    let src = image::load_from_memory(include_bytes!("../../../assets/intro_logo.png")).expect("logo").to_rgba32f();
    let mut pre = src.clone();
    for p in pre.pixels_mut() { let a = p[3]; for c in 0..3 { p[c] *= a; } }
    let h = (src.height() as usize * LOGO_W) / src.width() as usize;
    let small = image::imageops::resize(&pre, LOGO_W as u32, h as u32, image::imageops::FilterType::Lanczos3);
    let px = small.pixels().map(|p| { let a = p[3].clamp(0.0, 1.0); if a <= 0.0 { [0.0; 4] } else { [(p[0] / a).clamp(0.0, 1.0), (p[1] / a).clamp(0.0, 1.0), (p[2] / a).clamp(0.0, 1.0), a] } }).collect();
    Img { w: LOGO_W, h, px }
}

/// A one-channel or three-channel picture the blurs work on.
#[derive(Clone)]
struct Plane { w: usize, h: usize, px: Vec<[f32; 4]> }
impl Plane {
    fn new(w: usize, h: usize) -> Plane { Plane { w, h, px: vec![[0.0; 4]; w * h] } }
    /// This plane blurred into `out`, with `tmp` for the pass in between (both are resized to fit).
    fn blur_into(&self, sigma: f32, tmp: &mut Plane, out: &mut Plane) {
        let r = (sigma * 2.8).ceil() as usize;
        let mut k: Vec<f32> = (0..=2 * r).map(|i| { let d = i as f32 - r as f32; (-(d * d) / (2.0 * sigma * sigma)).exp() }).collect();
        let s: f32 = k.iter().sum();
        k.iter_mut().for_each(|v| *v /= s);
        let w = self.w;
        tmp.fit(w, self.h);
        out.fit(w, self.h);
        tmp.px.par_chunks_mut(w).zip(self.px.par_chunks(w)).for_each_init(|| Vec::with_capacity(w + 2 * r), |wide, (row, src)| wide_math(|| {
            // the row with its end pixels repeated outwards, so no tap needs a bounds clamp
            wide.clear();
            wide.extend(std::iter::repeat(src[0]).take(r));
            wide.extend_from_slice(src);
            wide.extend(std::iter::repeat(src[w - 1]).take(r));
            row.fill([0.0; 4]);
            for (i, kv) in k.iter().enumerate() { for (o, p) in row.iter_mut().zip(&wide[i..]) { for c in 0..4 { o[c] += p[c] * kv; } } }
        }));
        let h = self.h;
        out.px.par_chunks_mut(w).enumerate().for_each(|(y, row)| wide_math(|| {
            row.fill([0.0; 4]);
            for (i, kv) in k.iter().enumerate() {
                let sy = (y + i).saturating_sub(r).min(h - 1);
                for (o, p) in row.iter_mut().zip(&tmp.px[sy * w..(sy + 1) * w]) { for c in 0..4 { o[c] += p[c] * kv; } }
            }
        }));
    }
    fn fit(&mut self, w: usize, h: usize) { self.w = w; self.h = h; self.px.resize(w * h, [0.0; 4]); }
    /// Holds each value in 8 bits, as the original did (which trims the faintest haze), and weighs it.
    fn settle(&mut self, gain: f32) {
        self.px.par_chunks_mut(self.w).for_each(|row| for p in row { for v in p { *v = (*v * 255.0 + 0.5) as i32 as f32 * (gain / 255.0); } });
    }
    /// Row `y` of this plane stretched back up by `f`, added into `row` (which starts at column `from` of the stretched picture).
    #[inline(always)]
    fn add_row(&self, row: &mut [[f32; 4]], from: usize, y: usize, f: usize) {
        let step = 1.0 / f as f32;
        let fy = ((y as f32 + 0.5) * step - 0.5).clamp(0.0, (self.h - 1) as f32);
        let (y0, ty) = (fy as usize, fy.fract());
        let y1 = (y0 + 1).min(self.h - 1);
        let (top, bot) = (&self.px[y0 * self.w..(y0 + 1) * self.w], &self.px[y1 * self.w..(y1 + 1) * self.w]);
        let column = |x: usize| -> [f32; 4] { let (a, b) = (top[x], bot[x]); std::array::from_fn(|c| a[c] + (b[c] - a[c]) * ty) };
        let last = self.w - 1;
        // `at` counts pixels of the stretched picture; the first half run and the last lie outside the outer column centers
        let (start, end) = (from, from + row.len());
        let inner = (f / 2, last * f + f / 2);
        let first = column(0);
        for at in start..inner.0.min(end) { for c in 0..4 { row[at - from][c] += first[c]; } }
        let mut x0 = start.saturating_sub(inner.0) / f;
        let mut a = column(x0.min(last));
        while x0 < last {
            let run = x0 * f + inner.0;
            if run >= end { break; }
            let b = column(x0 + 1);
            let slope: [f32; 4] = std::array::from_fn(|c| (b[c] - a[c]) * step);
            let (lo, hi) = (run.max(start), (run + f).min(end));
            let mut value: [f32; 4] = std::array::from_fn(|c| a[c] + slope[c] * ((lo - run) as f32 + 0.5));
            for o in &mut row[lo - from..hi - from] { for c in 0..4 { o[c] += value[c]; value[c] += slope[c]; } }
            a = b;
            x0 += 1;
        }
        let tail = column(last);
        for at in inner.1.max(start)..end { for c in 0..4 { row[at - from][c] += tail[c]; } }
    }
}

fn empty() -> Plane { Plane { w: 0, h: 0, px: Vec::new() } }

/// The working pictures of a frame.
struct Scratch { core: Plane, near: Plane, quarter: Plane, eighth: Plane, tmp: Plane, wide: Plane, far: Plane, lit: Vec<usize> }

/// Runs `work` as code built for AVX2 where the processor has it (twice the numbers per instruction), else as it is. Everything `work` calls has to be
/// inlined into it for that to reach it.
#[inline]
pub fn wide_math<R>(work: impl FnOnce() -> R) -> R {
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "avx2,fma")]
        unsafe fn avx2<R>(work: impl FnOnce() -> R) -> R { work() }
        // the check is cached by the standard library
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") { return unsafe { avx2(work) }; }
    }
    work()
}

/// Reach of the tight glow, and its blur radius.
const TIGHT: usize = 4;
fn tight_kernel() -> [f32; 2 * TIGHT + 1] {
    let mut k: [f32; 2 * TIGHT + 1] = std::array::from_fn(|i| { let d = i as f32 - TIGHT as f32; (-(d * d) / (2.0 * 1.3 * 1.3)).exp() });
    let s: f32 = k.iter().sum();
    k.iter_mut().for_each(|v| *v /= s);
    k
}

/// Rows drawn by one job: few enough jobs that handing them out costs little.
const BAND: usize = 24;

pub struct Intro { work: Scratch, tight: [f32; 2 * TIGHT + 1], pub w: usize, pub h: usize, parts: Vec<Particle>, logo: Img, mask: Vec<bool>, dist: Vec<u16>, vign: Vec<f32> }

impl Intro {
    pub fn new(w: usize, h: usize) -> Intro {
        let logo = load_logo();
        let k = LOGO_W as f32 / 824.0;
        let mut mask = vec![false; logo.w * logo.h];
        for y in 0..logo.h { for x in 0..logo.w {
            let across = |a: f32, b: f32| x >= (a * k) as usize && x < (b * k) as usize;
            mask[y * logo.w + x] = (y < (170.0 * k) as usize && across(355.0, 640.0)) || (y >= (170.0 * k) as usize && y < (240.0 * k) as usize && across(355.0, 530.0));
        } }

        let mut rng = Rng::new(21);
        let mut rings: Vec<(f32, usize)> = vec![];
        let mut ring = 0;
        let mut radius = 30.0f32;
        while radius < 1320.0 {
            for _ in 0..(std::f32::consts::TAU * radius * 0.06) as usize { rings.push((radius + rng.normal() * 4.0, ring)); }
            ring += 1; radius += 30.0;
        }
        for i in 0..55 { rings.push((rng.f().sqrt() * 88.0, i % 2)); }
        let n = rings.len();

        // targets: logo pixels, matched inner-to-inner so the collapse is orderly
        let mut spots: Vec<usize> = (0..logo.px.len()).filter(|&i| logo.px[i][3] > 0.6).collect();
        for i in 0..n.min(spots.len()) { let j = i + (rng.f() * (spots.len() - i) as f32) as usize; let j = j.min(spots.len() - 1); spots.swap(i, j); }
        let picks: Vec<usize> = (0..n).map(|i| spots[i % spots.len()]).collect();
        let place = |i: usize| ((i % logo.w) as f32 - logo.w as f32 / 2.0, (i / logo.w) as f32 - logo.h as f32 / 2.0);
        let mut by_ring: Vec<(f32, usize)> = (0..n).map(|i| (rings[i].0 + rng.normal() * 25.0, i)).collect();
        let mut by_target: Vec<(f32, usize)> = (0..n).map(|i| { let (x, y) = place(picks[i]); (x.hypot(y) + rng.normal() * 10.0, i) }).collect();
        by_ring.sort_by(|a, b| a.0.total_cmp(&b.0));
        by_target.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut target = vec![0usize; n];
        for (a, b) in by_ring.iter().zip(&by_target) { target[a.1] = picks[b.1]; }

        let parts = (0..n).map(|i| {
            let (r0, ring) = rings[i];
            let dir = if ring % 2 == 0 { 1.0 } else { -1.0 };
            let (tx, ty) = place(target[i]);
            let c = logo.px[target[i]];
            let hue = rng.f();
            Particle { r0, th0: rng.f() * std::f32::consts::TAU, dir, omega: dir * (0.35 + 0.9 * (-r0 / 330.0).exp()), tx, ty, tc: [c[0], c[1], c[2]], stem: mask[target[i]],
                delay: (r0 / 1300.0) * 0.12 + rng.f() * 0.34, cool: [0.38 + 0.25 * hue, 0.32 + 0.2 * hue, 1.0 - 0.1 * hue] }
        }).collect();

        let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0 + 10.0);
        let mut dist = vec![0u16; w * h];
        let mut vign = vec![0.0; w * h];
        for y in 0..h { for x in 0..w {
            let (dx, dy) = (x as f32 - cx, y as f32 - cy);
            dist[y * w + x] = (dx.hypot(dy) * 2.0 + 0.5) as u16;
            // the original's vignette was shaped for 16:9; its width follows the window here
            vign[y * w + x] = 0.55 + 0.45 * (1.0 - (dx / (w as f32 * 0.62)).hypot(dy / (h as f32 * 0.78)).powf(1.8)).clamp(0.0, 1.0);
        } }
        let work = Scratch { core: Plane::new(w, h), near: Plane::new(w, h), quarter: Plane::new(w.div_ceil(4), h.div_ceil(4)), eighth: Plane::new(w.div_ceil(8), h.div_ceil(8)), tmp: empty(), wide: empty(), far: empty(), lit: Vec::new() };
        Intro { work, tight: tight_kernel(), w, h, parts, logo, mask, dist, vign }
    }

    /// The frame at `t` seconds as 0x00RRGGBB pixels, `self.w` by `self.h`.
    pub fn render(&mut self, t: f32, out: &mut Vec<u32>) {
        let (w, h) = (self.w, self.h);
        let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0 + 10.0);
        let g = sm((t - G0) / (G1 - G0));
        let mix = 1.0 - g;
        let k = LOGO_W as f32 / 824.0;
        let basey = 222.0 * k;
        let (lw, lh) = (self.logo.w, self.logo.h);
        let s = sm((t - 3.0) / 0.8);

        // each note pulls the rings inward (the outer ones most) and winds them up faster; the pull stays
        let back = |u: f32| { let u = u.clamp(0.0, 1.0) - 1.0; 1.0 + 1.9 * u.powi(3) + 0.9 * u.powi(2) };
        let (mut pull, mut spin) = (0.0f32, t);
        for tn in NOTES { pull += 0.21 * back((t - tn) / 0.4); spin += 0.7 * sm((t - tn) / 0.45); }
        let front = basey - (basey + 6.0) * g;

        let Scratch { core, near, quarter, eighth, tmp, wide, far, lit } = &mut self.work;
        // only what the last frame lit needs clearing in the full-size pictures
        for &at in lit.iter() {
            core.px[at] = [0.0; 4];
            let (x, y) = (at % w, at / w);
            for yy in y.saturating_sub(TIGHT)..(y + TIGHT + 1).min(h) { near.px[yy * w + x.saturating_sub(TIGHT)..yy * w + (x + TIGHT + 1).min(w)].fill([0.0; 4]); }
        }
        lit.clear();
        quarter.px.fill([0.0; 4]);
        eighth.px.fill([0.0; 4]);
        for (i, p) in self.parts.iter().enumerate() {
            let reff = p.r0 * (1.0 - pull * (0.38 + 0.62 * (-p.r0 / 650.0).exp()));
            let th = p.th0 + p.omega * spin;
            let (px, py) = (cx + reff * th.cos(), cy + reff * th.sin());
            let mut br = 2.6 * sm(t / 0.4);
            for tn in NOTES {
                let d = t - tn;
                if d > 0.0 && d < 0.9 {
                    let rw = 1100.0 * (1.0 - sm(d / 0.9));
                    br += 1.8 * (-((reff - rw) / 70.0).powi(2)).exp() * (1.0 - d / 0.9) + 0.5 * (-d * 5.0).exp();
                }
            }
            let wv = sm((t - CHORD - p.delay) / 0.7);
            let mut sx = px * (1.0 - wv) + (p.tx + cx) * wv;
            let mut sy = py * (1.0 - wv) + (p.ty + cy) * wv;
            // curve the paths so the collapse spirals in
            let (nx, ny) = (-(py - cy), px - cx);
            let nn = nx.hypot(ny) + 1e-3;
            let bow = 70.0 * ((px - cx).hypot(py - cy) / 220.0).clamp(0.0, 1.0) * wv * (1.0 - wv) * 4.0 * p.dir;
            sx += nx / nn * bow; sy += ny / nn * bow;
            if sx < 0.0 || sy < 0.0 || sx >= w as f32 || sy >= h as f32 { continue; }
            let bright = br * (1.0 - wv) + (0.9 + 0.5 * g) * wv;
            let rev = if p.stem { (((p.ty + lh as f32 / 2.0) - front) / (18.0 * k)).clamp(0.0, 1.0) } else { 1.0 };
            let wt = bright * (1.0 + 0.25 * (t * 9.0 + self.parts[i].th0 * 5.0).sin() * (1.0 - g)) * (1.0 - 0.9 * s) * rev;
            let at = sy as usize * w + sx as usize;
            let o = &mut core.px[at];
            if o[3] == 0.0 { o[3] = 1.0; lit.push(at); }
            for c in 0..3 { o[c] += (p.cool[c] * mix + p.tc[c] * (1.0 - mix) * 1.1) * wt * 0.9; }
        }

        // the three glows of the original (blur radius 1.3, 6 and 22), the wide ones worked at lower resolution
        // Only some ten thousand pixels hold a particle, so the glows start from those: the tight one is stamped around each, the wide ones are gathered at lower resolution.
        for &at in lit.iter() {
            let p = core.px[at];
            let v: [f32; 4] = std::array::from_fn(|c| if c < 3 { (p[c].clamp(0.0, 1.0) * 255.0).floor() / 255.0 } else { 0.0 });
            let (x, y) = (at % w, at / w);
            for c in 0..3 { quarter.px[y / 4 * quarter.w + x / 4][c] += v[c] / 16.0; eighth.px[y / 8 * eighth.w + x / 8][c] += v[c] / 64.0; }
            for (dy, ky) in self.tight.iter().enumerate() {
                let Some(yy) = (y + dy).checked_sub(TIGHT).filter(|&yy| yy < h) else { continue };
                for (dx, kx) in self.tight.iter().enumerate() {
                    let Some(xx) = (x + dx).checked_sub(TIGHT).filter(|&xx| xx < w) else { continue };
                    let k = kx * ky;
                    let o = &mut near.px[yy * w + xx];
                    for c in 0..4 { o[c] += v[c] * k; }
                }
            }
        }
        // the near glow is weighed where it is used; the two wide ones become one quarter-size picture
        quarter.blur_into(1.45, tmp, wide);
        wide.settle(6.0);
        eighth.blur_into(2.75, tmp, far);
        far.settle(3.0);
        wide.px.par_chunks_mut(wide.w).enumerate().for_each(|(y, row)| far.add_row(row, 0, y, 2));

        // the logo's stem on a padded sheet, revealed from the base upwards
        const P: usize = 40;
        let stem = (t >= G0 && s > 0.0).then(|| {
            let (sw_, sh_) = (lw + 2 * P, lh + 2 * P);
            let mut st = Img { w: sw_, h: sh_, px: vec![[0.0; 4]; sw_ * sh_] };
            for y in 0..lh { let row = y as f32;
                let a = ((row - front) / (18.0 * k)).clamp(0.0, 1.0) * if row <= basey + 6.0 * k { s } else { 0.0 };
                for x in 0..lw { if self.mask[y * lw + x] { let mut p = self.logo.px[y * lw + x]; p[3] *= a; st.px[(y + P) * sw_ + x + P] = p; } }
            }
            st
        });
        let x0 = cx as i64 - lw as i64 / 2;
        let y0 = cy as i64 - lh as i64 / 2;
        // the stem's green glow, at a quarter of the size and only around the sheet it can reach
        let glow = stem.as_ref().map(|st| {
            let (left, top) = ((x0 - P as i64 - 64).max(0) as usize / 4 * 4, (y0 - P as i64 - 64).max(0) as usize / 4 * 4);
            let (right, bottom) = (((x0 - P as i64) as usize + st.w + 64).min(w), ((y0 - P as i64) as usize + st.h + 64).min(h));
            let mut small = Plane::new((right - left).div_ceil(4), (bottom - top).div_ceil(4));
            for y in 0..st.h { for x in 0..st.w {
                let (fx, fy) = (x0 - P as i64 + x as i64, y0 - P as i64 + y as i64);
                if fx >= left as i64 && fy >= top as i64 && (fx as usize) < right && (fy as usize) < bottom {
                    let v = st.px[y * st.w + x][3] / 16.0;
                    let o = &mut small.px[(fy as usize - top) / 4 * small.w + (fx as usize - left) / 4];
                    o[0] += v * 0.5; o[1] += v; o[2] += v * 0.7;
                }
            } }
            let mut soft = empty();
            small.blur_into(4.0, tmp, &mut soft);
            soft.settle(0.5 * g * s);
            (soft, left, top, right, bottom)
        });

        let d = t - CHORD;
        let tint = |rgb: [f32; 4]| { let gray = (rgb[0] + rgb[1] + rgb[2]) / 3.0; let mut o = [0.0; 3]; for c in 0..3 { o[c] = gray * COOL0[c] * 1.5 * mix + rgb[c] * (1.0 - mix) * (1.0 + 0.15 * g); } o };
        let far_dist = (w as f32 / 2.0).hypot(h as f32) as usize + 2;
        let halo: Vec<[f32; 4]> = (0..far_dist * 2).map(|i| {
            let dist = i as f32 / 2.0;
            let mut add = [BG[0], BG[1], BG[2], 0.0];
            if d > 0.0 && d < 0.9 {
                let r = 90.0 + 520.0 * sm(d / 0.9);
                let ring = (-((dist - r) / 12.0).powi(2)).exp() * 0.45 * (1.0 - d / 0.9);
                let flash = (-d * 7.0).exp() * 0.18 * (-(dist / 330.0).powi(2)).exp();
                for c in 0..3 { add[c] += ring * COOL0[c] + flash * [0.8, 0.8, 1.0][c]; }
            }
            if g > 0.0 { let warm = (-(dist / (260.0 + 260.0 * g)).powi(2)).exp() * 0.34 * g; for c in 0..3 { add[c] += warm * [1.0, 0.82, 0.45][c]; } }
            add
        }).collect();
        let flat = !(d > 0.0 && d < 0.9) && g <= 0.0;
        out.resize(w * h, 0);
        let (near, wide, logo, mask, dist, vign) = (&*near, &*wide, &self.logo, &self.mask, &self.dist, &self.vign);
        out.par_chunks_mut(w * BAND).enumerate().for_each_init(|| vec![[0.0f32; 4]; w], |img, (band, rows)| wide_math(|| {
            for (row, orow) in rows.chunks_mut(w).enumerate() {
                let y = band * BAND + row;
                let base = y * w;
                if flat { img.fill(halo[0]); } else { for (px, at) in img.iter_mut().zip(&dist[base..base + w]) { *px = halo[*at as usize]; } }
                for (px, n) in img.iter_mut().zip(&near.px[base..base + w]) { for c in 0..4 { px[c] += ((n[c] * 255.0 + 0.5) as i32 as f32) * (3.8 / 255.0); } }
                wide.add_row(img, 0, y, 4);
                let ly = y as i64 - y0;
                if ly >= -(P as i64) && ly < (lh + P) as i64 {
                    for lx in -(P as i64)..(lw + P) as i64 {
                        let x = lx + x0;
                        if x < 0 || x >= w as i64 { continue; }
                        let px = &mut img[x as usize];
                        // the dots dissolve into the clean controller (no stem yet), tinted the same way
                        if s > 0.0 && lx >= 0 && ly >= 0 && (lx as usize) < lw && (ly as usize) < lh && !mask[ly as usize * lw + lx as usize] {
                            let p = logo.px[ly as usize * lw + lx as usize];
                            let a = p[3] * s * 0.98; let c3 = tint(p);
                            for c in 0..3 { px[c] = px[c] * (1.0 - a) + c3[c] * a; }
                        }
                        if let Some(st) = &stem {
                            let p = st.get(lx + P as i64, ly + P as i64);
                            if p[3] > 0.0 { let c3 = tint(p); for c in 0..3 { px[c] = px[c] * (1.0 - p[3]) + c3[c] * p[3]; } }
                        }
                    }
                }
                if let Some((soft, left, top, right, bottom)) = &glow {
                    if y >= *top && y < *bottom { soft.add_row(&mut img[*left..*right], 0, y - top, 4); }
                }
                for ((o, px), v) in orow.iter_mut().zip(img.iter()).zip(&vign[base..base + w]) {
                    let b = |c: usize| (px[c] * v * 255.0).clamp(0.0, 255.0) as i32 as u32;
                    *o = b(0) << 16 | b(1) << 8 | b(2);
                }
            }
        }));
    }
}
