//! The intro's sound, made from nothing at startup.

use std::f32::consts::TAU;

pub struct Rng(u64);
impl Rng {
    pub fn new(seed: u64) -> Rng { Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1) }
    pub fn f(&mut self) -> f32 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; (self.0 >> 40) as f32 / (1u64 << 24) as f32 }
    pub fn normal(&mut self) -> f32 { let (a, b) = (self.f().max(1e-7), self.f()); (-2.0 * a.ln()).sqrt() * (std::f32::consts::TAU * b).cos() }
}

pub const SR: u32 = 44100;
const DUR: f64 = 4.7;

fn sm(x: f64) -> f64 { let x = x.clamp(0.0, 1.0); x * x * (3.0 - 2.0 * x) }
/// The pitch `semis` semitones above C of that octave.
fn note(semis: i32, oct: i32) -> f64 { 440.0 * 2f64.powf((semis - 9) as f64 / 12.0 + (oct - 4) as f64) }

struct Mix { l: Vec<f64>, r: Vec<f64> }
impl Mix {
    fn add(&mut self, t0: f64, dur: f64, mut sample: impl FnMut(f64, f64) -> (f64, f64)) {
        let sr = SR as f64;
        let n = (sr * dur.min(DUR - t0)) as usize;
        let i = (t0 * sr) as usize;
        for j in 0..n.min(self.l.len() - i) { let (a, b) = sample(j as f64 / sr, n as f64 / sr); self.l[i + j] += a; self.r[i + j] += b; }
    }
}

/// Interleaved stereo samples at `SR`.
pub fn intro_sound() -> Vec<f32> {
    let tau = TAU as f64;
    let sr = SR as f64;
    let total = (sr * DUR) as usize;
    let mut m = Mix { l: vec![0.0; total], r: vec![0.0; total] };

    // D2 pedal
    m.add(0.0, 4.6, |t, _| {
        let env = (t / 0.35).min(1.0) * (-t * 0.5).exp() * ((4.6 - t) / 0.8).min(1.0);
        let s = ((tau * 73.42 * t).sin() + 0.3 * (tau * 146.84 * t).sin()) * env * 0.22;
        (s, s)
    });
    // a breath of noise under the opening
    {
        let n = (sr * 2.2) as usize;
        let mut rng = Rng::new(3);
        let raw: Vec<f64> = (0..n).map(|_| rng.normal() as f64).collect();
        let x: Vec<f64> = (0..n).map(|i| { let sum: f64 = (0..6).filter_map(|k| (i + k).checked_sub(3).and_then(|j| raw.get(j))).sum(); sum / 6.0 * (std::f64::consts::PI * (i as f64 / sr) / 2.2).sin().powi(2) * 0.012 }).collect();
        for i in 0..n { m.l[i] += x[i]; m.r[i] += x[(i + n - 200) % n]; }
    }
    // three electric-piano notes: B, A, C
    for (i, ((semis, oct), t0)) in [(11, 4), (9, 4), (0, 5)].into_iter().zip([0.32, 0.85, 1.32]).enumerate() {
        let f = note(semis, oct);
        let pan = 0.3 + 0.08 * i as f64;
        m.add(t0, 2.2, |t, len| {
            let md = 2.2 * (-t * 5.0).exp() * (tau * f * t).sin();
            let mut s = (tau * f * t + md).sin() + 0.25 * (tau * 2.0 * f * t + 0.6 * md).sin() * (-t * 3.0).exp();
            s *= (-t * 1.7).exp() * (1.0 + 0.12 * (tau * 4.5 * t).sin());
            s *= (t / 0.006).min(1.0) * ((len - t) / 0.2).min(1.0);
            (s * 0.15 * (1.0 - pan), s * 0.15 * pan)
        });
    }
    // the unresolved chord is struck once; the F then slides up to F# while the rest hold
    for ((f0, f1), (g0, g1), (amp, pan)) in [
        ((note(2, 3), note(2, 3)), (0.0, 1.0), (0.12, 0.4)),
        ((note(5, 4), note(6, 4)), (0.9, 2.0), (0.13, 0.35)),
        ((note(9, 4), note(9, 4)), (0.0, 1.0), (0.12, 0.6)),
        ((note(1, 5), note(1, 5)), (0.0, 1.0), (0.12, 0.7)),
        ((note(4, 5), note(4, 5)), (0.0, 1.0), (0.12, 0.5)),
    ] {
        let mut ph = 0.0;
        m.add(1.7, 3.0, |t, len| {
            let slide = sm((t - g0) / (g1 - g0));
            ph += tau * (f0 + (f1 - f0) * slide) / sr;
            let bright = 0.25 + 0.75 * slide;
            let md = 1.5 * (-t * 4.0).exp() * f64::sin(ph);
            let mut x = (ph + md).sin() + 0.3 * bright * (2.0 * ph + 0.5 * md).sin() + 0.12 * bright * (3.0 * ph).sin();
            x *= (-t * 0.45).exp() * (1.0 + 0.10 * (tau * 4.2 * t).sin());
            x *= (t / 0.008).min(1.0) * ((len - t) / 0.3).min(1.0);
            (x * amp * (1.0 - pan), x * amp * pan)
        });
    }

    let reverb = |x: &[f64]| {
        let mut out = x.to_vec();
        for (d, g) in [(0.0297, 0.7), (0.0371, 0.68), (0.0411, 0.65), (0.0437, 0.62), (0.0533, 0.6)] {
            let k = (d * sr) as usize;
            let mut y = vec![0.0; x.len()];
            for i in k..x.len() { y[i] = x[i - k] + g * y[i - k]; }
            for (o, v) in out.iter_mut().zip(&y) { *o += v * 0.42 * 0.4; }
        }
        out
    };
    let shift = (0.0017 * sr) as usize;
    let mut rr = m.r.clone();
    rr.rotate_right(shift);
    let (l, r) = (reverb(&m.l), reverb(&rr));
    let peak = l.iter().chain(&r).fold(0.0f64, |a, v| a.max(v.abs()));
    let gain = 0.85 / peak;
    (0..total).flat_map(|i| {
        let t = i as f64 / sr;
        let fade = (t / 0.05).min(1.0) * ((DUR - t) / 1.2).min(1.0);
        [(l[i] * gain * fade).clamp(-1.0, 1.0) as f32, (r[i] * gain * fade).clamp(-1.0, 1.0) as f32]
    }).collect()
}
