//! Video playback through ffmpeg run as a separate program: one copy decodes the pictures (already scaled and padded to the size asked for),
//! another the sound. The sound is the clock; without sound the wall clock is, held while pictures are late. Used by a theme's startup video and
//! by Steam trailers, whose pieces are downloaded here and written into ffmpeg.

use pd_filter::net::{Http, UreqHttp};
use pd_filter::proc::Hide;
use pd_filter::trailers::{Streams, Track};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Pictures a second Zest asks ffmpeg for, whatever the video has.
pub const FPS: f64 = 30.0;
const RATE: u32 = 44_100;
/// How long to wait for the first picture before giving the video up.
const PATIENCE_FILE: Duration = Duration::from_secs(10);
const PATIENCE_STREAM: Duration = Duration::from_secs(30);

pub enum Input { File(PathBuf), Stream(Streams) }

/// The size to ask for in a window `w` by `h`: the window's shape, at most 1920 by 1080 either way round. A smaller picture is stretched
/// when drawn (on macOS by the system, at no cost).
pub fn output_size(w: usize, h: usize) -> (usize, usize) {
    let (w, h) = (w.max(2), h.max(2));
    let k = (1920.0 / w.max(h) as f64).min(1080.0 / w.min(h) as f64).min(1.0);
    (((w as f64 * k) as usize).max(2) & !1, ((h as f64 * k) as usize).max(2) & !1)
}

fn video_filter((w, h): (usize, usize)) -> String {
    format!("fps={FPS},scale=iw*sar:ih,scale={w}:{h}:force_original_aspect_ratio=decrease:flags=bilinear,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1")
}

pub struct Player {
    pub size: (usize, usize),
    pictures: Receiver<Vec<u32>>,
    spare: SyncSender<Vec<u32>>,
    current: Vec<u32>,
    next: Option<Vec<u32>>,
    /// Pictures taken so far: the next one's time is `from + taken / FPS`.
    taken: u64,
    pictures_done: bool,
    from: f64,
    position: f64,
    ticked: Instant,
    began: Instant,
    patience: Duration,
    paused: bool,
    muted: bool,
    sound: Option<Sound>,
    /// Made when the first picture is there, so both start together.
    waiting_sound: Option<Receiver<Vec<f32>>>,
    children: Vec<Child>,
    stop: Arc<AtomicBool>,
    complaint: Arc<Mutex<String>>,
    failed: Option<String>,
}

struct Sound { _stream: rodio::OutputStream, sink: rodio::Sink, played: Arc<AtomicU64>, ended: Arc<AtomicBool> }

/// The samples as ffmpeg delivers them; silence, not counted, while it is behind.
struct Samples { from: Receiver<Vec<f32>>, now: std::vec::IntoIter<f32>, played: Arc<AtomicU64>, ended: Arc<AtomicBool>, other_ear: bool }
impl Iterator for Samples {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if std::mem::take(&mut self.other_ear) { return Some(0.0); }
        loop {
            if let Some(s) = self.now.next() { self.played.fetch_add(1, Relaxed); return Some(s); }
            match self.from.try_recv() {
                Ok(v) => self.now = v.into_iter(),
                Err(TryRecvError::Empty) => { self.other_ear = true; return Some(0.0); }
                Err(TryRecvError::Disconnected) => { self.ended.store(true, Relaxed); return None; }
            }
        }
    }
}
impl rodio::Source for Samples {
    fn current_span_len(&self) -> Option<usize> { None }
    fn channels(&self) -> u16 { 2 }
    fn sample_rate(&self) -> u32 { RATE }
    fn total_duration(&self) -> Option<Duration> { None }
}

/// ffmpeg reading `file`, or its standard input, from `from` seconds on.
fn command(ffmpeg: &Path, file: Option<&Path>, from: f64) -> Command {
    let mut c = Command::new(ffmpeg);
    c.hidden().args(["-hide_banner", "-loglevel", "error"]);
    // only the file itself (or the pipe): a file that is really a playlist must not send ffmpeg to the network or to other files
    match file {
        Some(p) => {
            if from > 0.0 { c.args(["-ss", &format!("{from:.3}")]); }
            c.args(["-protocol_whitelist", "file,pipe", "-i"]).arg(p).stdin(Stdio::null());
        }
        None => { c.args(["-protocol_whitelist", "pipe", "-i", "pipe:0"]).stdin(Stdio::piped()); }
    }
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    c
}

/// Downloads a stream's pieces from `first` on and writes them into ffmpeg, which takes them as fast as they are shown.
fn feed(mut into: ChildStdin, track: Track, first: usize, stop: Arc<AtomicBool>, complaint: Arc<Mutex<String>>) {
    std::thread::spawn(move || {
        let http = UreqHttp::new();
        for url in std::iter::once(&track.init).chain(track.pieces.iter().skip(first).map(|p| &p.0)) {
            let mut tries = 0;
            let bytes = loop {
                if stop.load(Relaxed) { return; }
                let why = match http.get_bytes(url, &[], Duration::from_secs(30)) {
                    Ok((200, b)) => break b,
                    Ok((status, _)) => format!("HTTP {status}"),
                    Err(e) => e.to_string(),
                };
                tries += 1;
                if tries == 3 { if let Ok(mut c) = complaint.lock() { *c = format!("The download stopped: {why}"); } return; }
                std::thread::sleep(Duration::from_secs(1));
            };
            if into.write_all(&bytes).is_err() { return; }
        }
    });
}

fn listen(child: &mut Child, complaint: Arc<Mutex<String>>) {
    let Some(mut err) = child.stderr.take() else { return };
    std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        while let Ok(n) = err.read(&mut buf) {
            if n == 0 { return; }
            if let Ok(mut c) = complaint.lock() { if c.len() < 600 { c.push_str(&String::from_utf8_lossy(&buf[..n])); } }
        }
    });
}

fn read_pictures(mut from: impl Read + Send + 'static, len: usize, to: SyncSender<Vec<u32>>, spare: Receiver<Vec<u32>>) {
    std::thread::spawn(move || loop {
        let mut picture = spare.try_recv().unwrap_or_default();
        picture.resize(len, 0);
        if from.read_exact(bytemuck::cast_slice_mut(&mut picture)).is_err() || to.send(picture).is_err() { return; }
    });
}

fn read_sound(mut from: impl Read + Send + 'static, to: SyncSender<Vec<f32>>) {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 16 * 1024];
        let mut held = 0;
        while let Ok(n) = from.read(&mut buf[held..]) {
            if n == 0 { return; }
            held += n;
            let whole = held & !7; // both ears of every sample, so nothing ever swaps sides
            if whole == 0 { continue; }
            if to.send(buf[..whole].chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()).is_err() { return; }
            buf.copy_within(whole..held, 0);
            held -= whole;
        }
    });
}

impl Player {
    /// Starts decoding at `at` seconds (a stream starts at the piece that holds it).
    pub fn start(ffmpeg: &Path, input: &Input, size: (usize, usize), at: f64, sound: bool) -> Result<Player, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let complaint = Arc::new(Mutex::new(String::new()));
        let (file, streams) = match input { Input::File(p) => (Some(p.as_path()), None), Input::Stream(s) => (None, Some(s)) };
        let from = streams.map_or(at, |s| s.video.piece_at(at).1);
        let spawn = |args: &[&str], track: Option<&Track>| -> Result<Child, String> {
            let mut child = command(ffmpeg, file, from).args(args).spawn().map_err(|e| format!("ffmpeg could not be started: {e}"))?;
            listen(&mut child, complaint.clone());
            if let (Some(t), Some(i)) = (track, child.stdin.take()) { feed(i, t.clone(), t.piece_at(at).0, stop.clone(), complaint.clone()); }
            Ok(child)
        };
        let filter = video_filter(size);
        let mut video = spawn(&["-map", "0:v:0", "-an", "-sn", "-vf", &filter, "-pix_fmt", "bgr0", "-f", "rawvideo", "pipe:1"], streams.map(|s| &s.video))?;
        let (to, pictures) = sync_channel(4);
        let (spare, spares) = sync_channel(8);
        read_pictures(video.stdout.take().ok_or("ffmpeg gave no output.")?, size.0 * size.1, to, spares);
        let mut children = vec![video];
        let wants_sound = sound && streams.map_or(true, |s| s.audio.is_some());
        let mut waiting_sound = None;
        if wants_sound {
            // a stream that does not start at 0 begins its sound at its own piece, which lines up with the picture's
            let mut audio = spawn(&["-map", "0:a:0", "-vn", "-sn", "-ac", "2", "-ar", "44100", "-f", "f32le", "pipe:1"], streams.and_then(|s| s.audio.as_ref()))?;
            let (to, from) = sync_channel(64);
            read_sound(audio.stdout.take().ok_or("ffmpeg gave no output.")?, to);
            children.push(audio);
            waiting_sound = Some(from);
        }
        let now = Instant::now();
        Ok(Player { size, pictures, spare, current: Vec::new(), next: None, taken: 0, pictures_done: false, from, position: from, ticked: now, began: now,
            patience: if file.is_some() { PATIENCE_FILE } else { PATIENCE_STREAM }, paused: false, muted: false, sound: None, waiting_sound, children, stop, complaint, failed: None })
    }

    fn open_sound(&mut self) {
        let Some(from) = self.waiting_sound.take() else { return };
        match rodio::OutputStreamBuilder::open_default_stream() {
            Ok(mut stream) => {
                stream.log_on_drop(false);
                let sink = rodio::Sink::connect_new(stream.mixer());
                let (played, ended) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicBool::new(false)));
                sink.append(Samples { from, now: Vec::new().into_iter(), played: played.clone(), ended: ended.clone(), other_ear: false });
                if self.paused { sink.pause(); }
                if self.muted { sink.set_volume(0.0); }
                self.sound = Some(Sound { _stream: stream, sink, played, ended });
            }
            Err(e) => pd_filter::net::log(&format!("video: no sound: {e}")),
        }
    }

    /// Moves to the picture that belongs on screen now. True when it changed.
    pub fn update(&mut self) -> bool {
        if self.failed.is_some() { return false; }
        let now = Instant::now();
        let passed = now.duration_since(self.ticked).as_secs_f64();
        self.ticked = now;
        if !self.paused && !self.current.is_empty() {
            match &self.sound {
                // the samples played, unless the sound is over before the pictures are
                Some(s) if !s.ended.load(Relaxed) => self.position = self.from + s.played.load(Relaxed) as f64 / (2.0 * RATE as f64),
                _ => {
                    self.position += passed;
                    // pictures that have not arrived hold the clock
                    if self.next.is_none() && !self.pictures_done { self.position = self.position.min(self.from + self.taken as f64 / FPS); }
                }
            }
        }
        let mut changed = false;
        loop {
            if self.next.is_none() && !self.pictures_done {
                match self.pictures.try_recv() {
                    Ok(p) => self.next = Some(p),
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => self.pictures_done = true,
                }
            }
            let due = self.current.is_empty() || self.from + self.taken as f64 / FPS <= self.position;
            let Some(picture) = self.next.take_if(|_| due) else { break };
            let first = self.current.is_empty();
            let old = std::mem::replace(&mut self.current, picture);
            if !old.is_empty() { let _ = self.spare.try_send(old); }
            self.taken += 1;
            changed = true;
            if first { self.open_sound(); self.ticked = Instant::now(); break; }
        }
        if self.current.is_empty() {
            let waited = self.began.elapsed();
            if self.pictures_done || waited > self.patience {
                let said = self.complaint.lock().map(|c| c.trim().to_string()).unwrap_or_default();
                self.failed = Some(if !said.is_empty() { said } else if self.pictures_done { "ffmpeg found no video in it.".into() } else { "No picture arrived in time.".into() });
            }
        }
        changed
    }

    /// Draws the current picture (black before the first) over `out`, `w` by `h`.
    pub fn paint(&self, out: &mut [u32], w: usize, h: usize) {
        if self.current.is_empty() { out.fill(0); return; }
        if (w, h) == self.size { out.copy_from_slice(&self.current); } else { crate::intro::stretch(&self.current, self.size, out, w, h); }
    }

    pub fn has_picture(&self) -> bool { !self.current.is_empty() }
    pub fn failure(&self) -> Option<&str> { self.failed.as_deref() }
    /// The last picture has had its time.
    pub fn finished(&self) -> bool { self.pictures_done && self.next.is_none() && !self.current.is_empty() && self.position + 0.5 / FPS >= self.from + (self.taken - 1) as f64 / FPS }
    pub fn position(&self) -> f64 { self.position }
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if let Some(s) = &self.sound { s.sink.set_volume(if muted { 0.0 } else { 1.0 }); }
    }
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        self.ticked = Instant::now();
        if let Some(s) = &self.sound { if paused { s.sink.pause(); } else { s.sink.play(); } }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        self.sound = None;
        for c in &mut self.children { let _ = c.kill(); let _ = c.wait(); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_asked_size_keeps_the_windows_shape_within_full_hd() {
        assert_eq!(output_size(1280, 720), (1280, 720));
        assert_eq!(output_size(3840, 2160), (1920, 1080));
        assert_eq!(output_size(2560, 1544), (1790, 1080));
        assert_eq!(output_size(1080, 2400), (864, 1920));
    }

    /// A real trailer from the store, seeked into: `cargo test -p grid-own trailer_from_steam -- --ignored --nocapture`
    #[test] #[ignore]
    fn a_trailer_from_steam_plays_from_the_middle() {
        let ffmpeg = pd_filter::ffmpeg::find(&std::env::temp_dir()).unwrap();
        let http = UreqHttp::new();
        let list = pd_filter::trailers::list(&http, 2379780).unwrap();
        for quality in [pd_filter::trailers::Quality::Sd, pd_filter::trailers::Quality::Hd] {
            let streams = pd_filter::trailers::open(&http, &list[0].playlist, quality).unwrap();
            let length = streams.video.duration();
            let mut p = Player::start(&ffmpeg, &Input::Stream(streams), (1280, 720), 20.0, false).unwrap();
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(6) && p.failure().is_none() { p.update(); std::thread::sleep(Duration::from_millis(5)); }
            println!("{quality:?}: {} of {length:.0}s, at {:.1}s after {:.1}s, {} pictures, failure {:?}", list[0].name, p.position(), t.elapsed().as_secs_f32(), p.taken, p.failure());
            assert!(p.has_picture() && p.position() > 22.0 && p.position() < 25.0);
        }
    }

    /// Needs ffmpeg on the machine; skips without.
    #[test]
    fn a_file_plays_to_its_end_and_a_broken_one_says_why() {
        let dir = std::env::temp_dir().join(format!("zest_video_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let Some(ffmpeg) = pd_filter::ffmpeg::find(&dir) else { return };
        let file = dir.join("t.mkv");
        let made = Command::new(&ffmpeg).args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "color=c=red:s=64x64:d=0.5", "-c:v", "mpeg4"]).arg(&file).status();
        if !made.map_or(false, |s| s.success()) { return; }
        let mut p = Player::start(&ffmpeg, &Input::File(file), (128, 72), 0.0, false).unwrap();
        let t = Instant::now();
        while !p.finished() && p.failure().is_none() && t.elapsed() < Duration::from_secs(10) { p.update(); std::thread::sleep(Duration::from_millis(5)); }
        assert!(p.finished(), "{:?}", p.failure());
        assert!((15..=16).contains(&p.taken), "half a second at 30 a second: {}", p.taken);
        let mut out = vec![0u32; 128 * 72];
        p.paint(&mut out, 128, 72);
        let at = |x: usize, y: usize| out[y * 128 + x];
        assert!(at(64, 36) >> 16 > 200 && at(64, 36) & 0xFFFF < 0x4040, "red in the middle: {:06x}", at(64, 36));
        assert_eq!(at(5, 36), 0, "a square video gets black sides");
        let bad = dir.join("not-a-video.mp4");
        std::fs::write(&bad, "hello").unwrap();
        let mut p = Player::start(&ffmpeg, &Input::File(bad), (128, 72), 0.0, false).unwrap();
        let t = Instant::now();
        while p.failure().is_none() && t.elapsed() < Duration::from_secs(10) { p.update(); std::thread::sleep(Duration::from_millis(5)); }
        assert!(p.failure().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
