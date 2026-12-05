//! The startup intro (opt-in, Settings > Startup): the logo forming out of rings of particles, with its sound. Both are computed while it runs
//! (`scene.rs`, `sound.rs`); no video or audio file is shipped. It plays in Zest's own window before the first page, any press skips it, and it
//! dissolves into the page.

mod scene;
mod sound;

use crate::video::{self, Input, Player};
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use scene::{size_for, Intro, DUR};
use std::time::{Duration, Instant};

const FADE: f32 = 0.4;
/// The release that brought the intro: its "What's new" offers to play it and to switch it on.
pub const SINCE: &str = "v2026.12.2";
/// Threads that draw the intro. On every core of a big processor most of the time went into handing out small jobs.
const THREADS: usize = 4;
/// The scene's own background where nothing is lit (its dimmed corners): what fills a window too long and thin for the scene.
const EDGE: u32 = 0x010105;
/// Time between the intro's frames: 60 a second.
pub const FRAME: Duration = Duration::from_micros(16_667);

/// What plays at startup: the Zest intro, or the theme's own video or picture.
#[derive(Clone, Debug, PartialEq)]
pub enum Choice { Zest, Video(PathBuf), Picture(PathBuf) }

/// How long a picture stays before it dissolves into the page.
const PICTURE_SECS: f32 = 3.0;

enum Show { Scene, Video { file: PathBuf, sound: bool, player: Option<Player> }, Picture(PathBuf) }

/// Held only to keep playing: dropping it stops the sound.
struct Audio { _stream: rodio::OutputStream, _sink: rodio::Sink }

pub struct Run {
    show: Show,
    root: PathBuf,
    /// The theme's file could not be shown: straight to the page.
    dead: bool,
    /// The intro's own small pool, gone with the intro.
    pool: Option<rayon::ThreadPool>,
    scene: Option<Intro>,
    frame: Vec<u32>,
    /// The last intro picture at the window's size: what dissolves away over the page.
    shown: Vec<u32>,
    size: (usize, usize),
    /// macOS: the window's size while the intro is presented at the scene's own size and stretched by the system.
    grown: Option<(usize, usize)>,
    sound: Option<std::thread::JoinHandle<Vec<f32>>>,
    audio: Option<Audio>,
    start: Option<Instant>,
    skipped: bool,
    fade: Option<Instant>,
    /// Test hooks for screenshots: a fixed moment of the intro, or a fixed point of the dissolve (0..1).
    pub at: Option<f32>,
    pub fade_at: Option<f32>,
}

impl Run {
    pub fn new(root: &Path, choice: Choice, with_sound: bool) -> Run {
        let sound = (with_sound && choice == Choice::Zest).then(|| std::thread::spawn(sound::intro_sound));
        let show = match choice { Choice::Zest => Show::Scene, Choice::Video(file) => Show::Video { file, sound: with_sound, player: None }, Choice::Picture(file) => Show::Picture(file) };
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(THREADS);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).thread_name(|i| format!("intro{i}")).build().ok();
        Run { show, root: root.to_path_buf(), dead: false, pool, scene: None, frame: Vec::new(), shown: Vec::new(), size: (0, 0), grown: None, sound, audio: None, start: None, skipped: false, fade: None, at: None, fade_at: None }
    }

    /// Still covering the whole window (as against dissolving over the page).
    pub fn playing(&self) -> bool {
        if self.fade_at.is_some() || self.dead { return false; }
        if self.at.is_some() { return true; }
        let over = match &self.show {
            Show::Scene => self.start.map_or(false, |s| s.elapsed().as_secs_f32() >= DUR),
            Show::Picture(_) => self.start.map_or(false, |s| s.elapsed().as_secs_f32() >= PICTURE_SECS),
            Show::Video { player, .. } => player.as_ref().map_or(false, |p| p.finished()),
        };
        !self.skipped && !over
    }

    /// Cut to the dissolve and stop the sound.
    pub fn skip(&mut self) {
        self.skipped = true;
        self.audio = None;
        if let Show::Video { player: Some(p), .. } = &mut self.show { p.set_paused(true); }
    }

    /// The clock and the sound start once a picture is really on screen.
    pub fn presented(&mut self) {
        if self.start.is_some() { return; }
        self.start = Some(Instant::now());
        let Some(samples) = self.sound.take().and_then(|t| t.join().ok()) else { return };
        match rodio::OutputStreamBuilder::open_default_stream() {
            Ok(mut stream) => {
                stream.log_on_drop(false);
                let sink = rodio::Sink::connect_new(stream.mixer());
                sink.append(rodio::buffer::SamplesBuffer::new(2, sound::SR, samples));
                self.audio = Some(Audio { _stream: stream, _sink: sink });
                // starting the audio device takes a moment: the picture's clock starts with the sound
                self.start = Some(Instant::now());
            }
            Err(e) => pd_filter::net::log(&format!("intro: no sound: {e}")),
        }
    }

    /// Draws the intro's current moment over the whole window.
    pub fn paint(&mut self, out: &mut [u32], w: usize, h: usize) {
        match &mut self.show {
            Show::Scene => {
                let t = self.at.or(self.fade_at.map(|_| DUR)).unwrap_or_else(|| self.start.map_or(0.0, |s| s.elapsed().as_secs_f32())).min(DUR);
                let (iw, ih) = size_for(w, h);
                if self.scene.as_ref().map_or(true, |s| (s.w, s.h) != (iw, ih)) { self.scene = Some(Intro::new(iw, ih)); }
                let (scene, frame) = (self.scene.as_mut().unwrap(), &mut self.frame);
                let page = &mut *out;
                on(&self.pool, move || { scene.render(t, frame); stretch(frame, (iw, ih), page, w, h); });
            }
            Show::Picture(file) => {
                if self.frame.len() != w * h || self.size != (w, h) {
                    match picture(file, w, h) { Ok(p) => self.frame = p, Err(e) => { pd_filter::net::log(&format!("intro: the theme's picture: {e}")); self.dead = true; return; } }
                }
                out.copy_from_slice(&self.frame);
            }
            Show::Video { file, sound, player } => {
                let at = self.at.or(self.fade_at);
                if player.is_none() {
                    let Some(ffmpeg) = pd_filter::ffmpeg::find(&self.root) else { pd_filter::net::log("intro: no ffmpeg, so no video"); self.dead = true; return };
                    match Player::start(&ffmpeg, &Input::File(file.clone()), video::output_size(w, h), video::FPS, at.unwrap_or(0.0) as f64, *sound) {
                        Ok(p) => *player = Some(p),
                        Err(e) => { pd_filter::net::log(&format!("intro: {e}")); self.dead = true; return; }
                    }
                }
                let p = player.as_mut().unwrap();
                p.update();
                // a screenshot of one moment waits for its picture
                while at.is_some() && !p.has_picture() && p.failure().is_none() { std::thread::sleep(Duration::from_millis(10)); p.update(); }
                if let Some(e) = p.failure() { pd_filter::net::log(&format!("intro: the theme's video: {e}")); self.dead = true; return; }
                p.paint(out, w, h);
            }
        }
        self.shown.clear();
        self.shown.extend_from_slice(out);
        self.size = (w, h);
    }

    /// The size to draw and present the intro at in a window `w` by `h`: the window's own, except on macOS, where the system stretches a smaller
    /// picture for free (patches/softbuffer-macos-display.patch), so the scene is handed over as it is.
    pub fn present_size(&mut self, w: usize, h: usize) -> (usize, usize) {
        let s = match &self.show { Show::Scene => size_for(w, h), Show::Video { .. } => video::output_size(w, h), Show::Picture(_) => (w, h) };
        // only when the scene has the window's shape (not past about 3.5 to 1, where it gets bars) and is the smaller of the two
        let fits = ((s.0 * h) as f32 / (s.1 * w) as f32 - 1.0).abs() < 0.01;
        self.grown = (cfg!(target_os = "macos") && fits && s.1 < h).then_some((w, h));
        if self.grown.is_some() { s } else { (w, h) }
    }

    /// Dissolves the last intro picture away over the page already drawn in `out`. False once it is gone.
    pub fn fade_over(&mut self, out: &mut [u32], w: usize, h: usize) -> bool {
        // nothing drawn yet, or the window changed size under it: just show the page
        if self.shown.is_empty() && !self.dead { self.paint(out, w, h); }
        if self.dead { return false; }
        if self.size != (w, h) {
            // presented at the scene's size: stretched here once for the dissolve over the full-size page
            if self.grown != Some((w, h)) { return false; }
            let (iw, ih) = self.size;
            let (shown, frame) = (&mut self.shown, &self.frame);
            shown.resize(w * h, 0);
            match &self.show { Show::Video { player: Some(p), .. } => p.paint(shown, w, h), _ => on(&self.pool, move || stretch(frame, (iw, ih), shown, w, h)) }
            self.size = (w, h);
        }
        let x = self.fade_at.unwrap_or_else(|| self.fade.get_or_insert_with(Instant::now).elapsed().as_secs_f32() / FADE);
        if x >= 1.0 { return false; }
        let keep = ((1.0 - x * x * (3.0 - 2.0 * x)) * 256.0) as u32;
        let shown = &self.shown;
        on(&self.pool, move || out.par_chunks_mut(w).zip(shown.par_chunks(w)).for_each(|(page, intro)| for (p, i) in page.iter_mut().zip(intro) { *p = mix(*p, *i, keep); }));
        true
    }
}

/// A theme's picture, whole and centered on black, at the window's size.
fn picture(file: &Path, w: usize, h: usize) -> Result<Vec<u32>, String> {
    let img = image::open(file).map_err(|e| e.to_string())?;
    let img = img.resize(w as u32, h as u32, image::imageops::FilterType::CatmullRom).to_rgb8();
    let (iw, ih) = (img.width() as usize, img.height() as usize);
    let (ox, oy) = ((w - iw) / 2, (h - ih) / 2);
    let mut out = vec![0u32; w * h];
    for (y, row) in img.as_raw().chunks_exact(iw * 3).enumerate() {
        for (o, p) in out[(y + oy) * w + ox..][..iw].iter_mut().zip(row.chunks_exact(3)) { *o = (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32; }
    }
    Ok(out)
}

/// Runs `work` on the intro's pool (or the shared one if it could not be made).
fn on<R: Send>(pool: &Option<rayon::ThreadPool>, work: impl FnOnce() -> R + Send) -> R { match pool { Some(p) => p.install(work), None => work() } }

/// Dissolves what is left of the intro over the page just drawn, and drops it once it is gone.
pub fn over(slot: &mut Option<Run>, window: &winit::window::Window, page: &mut [u32], w: usize, h: usize) {
    let Some(run) = slot.as_mut() else { return };
    if !run.fade_over(page, w, h) { *slot = None; }
    window.request_redraw();
}

/// `a` moved `t`/256 of the way to `b` (0x00RRGGBB).
fn mix(a: u32, b: u32, t: u32) -> u32 {
    let rb = ((a & 0xFF00FF) * (256 - t) + (b & 0xFF00FF) * t) >> 8;
    let g = ((a & 0x00FF00) * (256 - t) + (b & 0x00FF00) * t) >> 8;
    (rb & 0xFF00FF) | (g & 0x00FF00)
}

/// The scene (`iw` by `ih`) stretched to the window, keeping its shape. A window past the scene's widest shape has room left over: the scene's
/// ends fade into its background there, so no edge shows.
pub(crate) fn stretch(frame: &[u32], (iw, ih): (usize, usize), out: &mut [u32], w: usize, h: usize) {
    if (w, h) == (iw, ih) { out.copy_from_slice(frame); return; }
    let scale = (w as f32 / iw as f32).min(h as f32 / ih as f32);
    let (ox, oy) = ((w as f32 - iw as f32 * scale) / 2.0, (h as f32 - ih as f32 * scale) / 2.0);
    // where each column of the window falls in the scene (the same on every row): left pixel, right pixel, weight, and how much of the scene shows
    let columns: Vec<Option<(u32, u32, u32, f32)>> = (0..w).map(|x| {
        let sx = (x as f32 + 0.5 - ox) / scale;
        if sx < 0.0 || sx > iw as f32 { return None; }
        let fx = (sx - 0.5).clamp(0.0, (iw - 1) as f32);
        let x0 = fx as usize;
        Some((x0 as u32, (x0 + 1).min(iw - 1) as u32, (fx.fract() * 256.0) as u32, edge_keep(sx, iw, ox)))
    }).collect();
    out.par_chunks_mut(w).enumerate().for_each_init(|| vec![0u32; iw], |line, (y, row)| scene::wide_math(|| {
        let sy = (y as f32 + 0.5 - oy) / scale;
        if sy < 0.0 || sy > ih as f32 { row.fill(EDGE); return; }
        let fy = (sy - 0.5).clamp(0.0, (ih - 1) as f32);
        let (y0, ty) = (fy as usize, (fy.fract() * 256.0) as u32);
        let y1 = (y0 + 1).min(ih - 1);
        let tall = edge_keep(sy, ih, oy);
        // the two source rows are blended once, then walked across
        for ((l, a), b) in line.iter_mut().zip(&frame[y0 * iw..(y0 + 1) * iw]).zip(&frame[y1 * iw..(y1 + 1) * iw]) { *l = mix(*a, *b, ty); }
        for (o, column) in row.iter_mut().zip(&columns) {
            let Some((x0, x1, tx, wide)) = *column else { *o = EDGE; continue };
            let pixel = mix(line[x0 as usize], line[x1 as usize], tx);
            let keep = wide * tall;
            *o = if keep >= 1.0 { pixel } else { mix(EDGE, pixel, (keep * 256.0) as u32) };
        }
    }));
}

/// How much of the scene shows at `at` along a side `len` long: all of it, except near an end that has more than a couple of pixels of window
/// left over beyond it (`left_over`), where it fades out over the outer fifth.
fn edge_keep(at: f32, len: usize, left_over: f32) -> f32 {
    if left_over <= 2.0 { return 1.0; }
    let k = (at.min(len as f32 - at) / (len as f32 * 0.2)).clamp(0.0, 1.0);
    k * k * (3.0 - 2.0 * k)
}

#[cfg(test)]
mod tests {
    use super::scene::size_for;

    #[test]
    fn the_scene_takes_the_windows_shape() {
        assert_eq!(size_for(1920, 1080), (1280, 720));
        assert_eq!(size_for(1080, 1920), (720, 1280));
        assert_eq!(size_for(900, 900), (720, 720));
    }
}

// the CPU time comes from a Unix call
#[cfg(all(test, unix))]
mod cost {
    use super::*;
    fn cpu() -> f64 { let mut u: libc::rusage = unsafe { std::mem::zeroed() }; unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) }; let s = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6; s(u.ru_utime) + s(u.ru_stime) }
    /// The whole intro played in real time into a window-sized buffer: `cargo test --profile fast -p grid-own intro_cost -- --ignored --nocapture`
    #[test] #[ignore]
    fn intro_cost() {
        let (w, h): (usize, usize) = (std::env::var("W").ok().and_then(|v| v.parse().ok()).unwrap_or(1920), std::env::var("HH").ok().and_then(|v| v.parse().ok()).unwrap_or(1080));
        for fps in [60u32] {
            let mut run = Run::new(Path::new("."), Choice::Zest, false);
            let mut out = vec![0u32; w * h];
            run.presented();
            let (c0, t0) = (cpu(), Instant::now());
            let (mut frames, mut busy, mut next) = (0, 0.0, t0);
            while t0.elapsed().as_secs_f32() < DUR {
                let b = Instant::now(); run.paint(&mut out, w, h); busy += b.elapsed().as_secs_f64(); frames += 1;
                next = (next + Duration::from_secs(1) / fps).max(Instant::now());
                std::thread::sleep(next - Instant::now().min(next));
            }
            let (c, t) = (cpu() - c0, t0.elapsed().as_secs_f64());
            println!("{w}x{h} target {fps} fps: {frames} frames ({:.0} fps), {:.1} ms a frame, {c:.2} CPU seconds over {t:.1} s = {:.1} cores busy", frames as f64 / t, busy * 1000.0 / frames as f64, c / t);
        }
    }
}
