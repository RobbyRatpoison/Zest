//! The short silent clips in store descriptions, looping. Each is downloaded to a temporary file when it first comes into view and decoded by ffmpeg (a program of its own, as in
//! `video.rs`) at the size it is drawn. Only clips in view have a decoder running, and it waits whenever its pictures are not taken.
use egui::{ColorImage, Context, TextureHandle, TextureOptions};
use pd_filter::proc::Hide;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver, TryRecvError};
use std::time::{Duration, Instant};

const FPS: f64 = 30.0;
/// A larger file is not a decoration any more; its still stays.
pub const MAX_BYTES: usize = 60 << 20;

struct Playing { child: Child, rx: Receiver<Vec<u8>>, size: [usize; 2], due: Instant, last: Vec<u8> }
impl Drop for Playing { fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); } }

impl Playing {
    fn start(ffmpeg: &Path, file: &Path, size: [usize; 2]) -> Option<Playing> {
        let mut child = Command::new(ffmpeg).hidden()
            .args(["-hide_banner", "-loglevel", "error", "-threads", "2", "-stream_loop", "-1", "-protocol_whitelist", "file,pipe", "-i"]).arg(file)
            .args(["-an", "-vf", &format!("fps={FPS},scale={}:{}", size[0], size[1]), "-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        let mut from = child.stdout.take()?;
        let (tx, rx) = sync_channel(2);
        // ends when the clip is dropped: ffmpeg is stopped, or nobody takes the pictures
        std::thread::spawn(move || loop { let mut b = vec![0u8; size[0] * size[1] * 4]; if from.read_exact(&mut b).is_err() || tx.send(b).is_err() { return; } });
        Some(Playing { child, rx, size, due: Instant::now(), last: vec![] })
    }
}

enum Clip { Asked, File { path: PathBuf, playing: Option<Playing>, shown: Option<TextureHandle>, seen: u64 }, Failed }

pub struct Clips { ffmpeg: Option<PathBuf>, dir: PathBuf, list: HashMap<String, Clip>, frame: u64, count: u64 }

impl Clips {
    pub fn new(root: &Path) -> Clips {
        let tmp = std::env::temp_dir();
        // what a Zest that was killed left behind
        for e in std::fs::read_dir(&tmp).into_iter().flatten().flatten() {
            let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|a| a > Duration::from_secs(86400));
            if old && e.file_name().to_string_lossy().starts_with("zest-clips-") { let _ = std::fs::remove_dir_all(e.path()); }
        }
        Clips { ffmpeg: pd_filter::ffmpeg::find(root), dir: tmp.join(format!("zest-clips-{}", std::process::id())), list: HashMap::new(), frame: 0, count: 0 }
    }
    /// Another game: its clips and their files go.
    pub fn clear(&mut self) { self.list.clear(); let _ = std::fs::remove_dir_all(&self.dir); }
    /// Where the next clip is to be written. None: there is no ffmpeg to play it.
    pub fn place(&mut self) -> Option<PathBuf> { self.ffmpeg.as_ref()?; self.count += 1; std::fs::create_dir_all(&self.dir).ok()?; Some(self.dir.join(self.count.to_string())) }
    pub fn knows(&self, url: &str) -> bool { self.list.contains_key(url) }
    pub fn asked(&mut self, url: &str) { self.list.insert(url.to_string(), Clip::Asked); }
    pub fn arrived(&mut self, url: String, file: Option<PathBuf>) { self.list.insert(url, file.map_or(Clip::Failed, |path| Clip::File { path, playing: None, shown: None, seen: 0 })); }

    /// The clip's picture now, `size` pixels large; None while there is none (the still is drawn instead). Called only for a clip in view. `run` false: the picture stands.
    pub fn picture(&mut self, ctx: &Context, url: &str, size: [usize; 2], run: bool) -> Option<TextureHandle> {
        let Some(Clip::File { path, playing, shown, seen }) = self.list.get_mut(url) else { return None };
        *seen = self.frame;
        if !run { return shown.clone(); }
        if playing.as_ref().is_none_or(|p| p.size != size) { *playing = Playing::start(self.ffmpeg.as_ref()?, path, size); }
        let now = Instant::now();
        let mut broken = playing.is_none();
        if let Some(p) = playing.as_mut() {
            if now >= p.due {
                match p.rx.try_recv() {
                    Ok(b) => {
                        // a clip with fewer pictures a second than asked for repeats them: nothing to draw again
                        if b != p.last {
                            let im = ColorImage::from_rgba_unmultiplied(size, &b);
                            // a new texture every time: the renderer draws again only what has moved or has another texture, so a changed one would never show
                            *shown = Some(ctx.load_texture("clip", im, TextureOptions::LINEAR));
                            p.last = b;
                        }
                        let step = Duration::from_secs_f64(1.0 / FPS);
                        p.due = if now - p.due > step * 4 { now + step } else { p.due + step };
                    }
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => broken = true,
                }
            }
            if !broken { ctx.request_repaint_after(p.due.saturating_duration_since(now).max(Duration::from_millis(5))); }
        }
        let t = shown.clone();
        if broken { self.list.insert(url.to_string(), Clip::Failed); }
        t
    }
    /// After each drawn page: clips that were not in view stop.
    pub fn end_frame(&mut self) {
        for c in self.list.values_mut() { if let Clip::File { playing, seen, .. } = c { if *seen != self.frame { *playing = None; } } }
        self.frame += 1;
    }
}
impl Drop for Clips { fn drop(&mut self) { self.clear(); } }

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn a_clip_loops_and_stops_out_of_view() {
        let root = std::env::temp_dir();
        let Some(ffmpeg) = pd_filter::ffmpeg::find(&root) else { return };
        let file = root.join(format!("zest_clip_test_{}.gif", std::process::id()));
        // two pictures, red then blue, 0.2 s in all
        { let mut g = image::codecs::gif::GifEncoder::new(std::fs::File::create(&file).unwrap());
          for c in [[255, 0, 0, 255], [0, 0, 255, 255]] { g.encode_frame(image::Frame::from_parts(image::RgbaImage::from_pixel(16, 16, image::Rgba(c)), 0, 0, image::Delay::from_numer_denom_ms(100, 1))).unwrap(); } }
        let mut p = Playing::start(&ffmpeg, &file, [8, 8]).unwrap();
        let reds: Vec<bool> = (0..24).map(|_| { let b = p.rx.recv_timeout(Duration::from_secs(10)).unwrap(); assert_eq!(b.len(), 256); b[0] > 128 }).collect();
        assert!(reds.windows(2).filter(|w| w[0] != w[1]).count() >= 3, "it starts over: {reds:?}");
        let _ = p.child.kill(); drop(p);
        let mut c = Clips { ffmpeg: Some(ffmpeg), dir: root.join("zest-clips-test-none"), list: HashMap::new(), frame: 0, count: 0 };
        c.arrived("u".into(), Some(file.clone()));
        let ctx = Context::default();
        c.picture(&ctx, "u", [8, 8], true); c.end_frame();
        assert!(matches!(&c.list["u"], Clip::File { playing: Some(_), .. }));
        c.end_frame(); assert!(matches!(&c.list["u"], Clip::File { playing: None, .. }));
        let _ = std::fs::remove_file(file);
    }
}
