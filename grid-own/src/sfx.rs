//! Interface sound effects: Kenney's CC0 sounds (assets/sounds), off unless Settings > Sound turns them on. Each one can be
//! switched off on its own or replaced with a file of the user's.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use crate::gamepad::Nav;

/// In order of importance: when one frame asks for several, the last in this list is the one heard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Sound { Move, Press, Back, Launch, Error }

impl Sound {
    pub const ALL: [Sound; 5] = [Sound::Move, Sound::Press, Sound::Back, Sound::Launch, Sound::Error];
    pub fn key(self) -> &'static str { match self { Sound::Move => "move", Sound::Press => "press", Sound::Back => "back", Sound::Launch => "launch", Sound::Error => "error" } }
    pub fn title(self) -> &'static str { match self { Sound::Move => "Move", Sound::Press => "Press", Sound::Back => "Back / close", Sound::Launch => "Launch", Sound::Error => "Error" } }
    pub fn about(self) -> &'static str { match self { Sound::Move => "The cursor moves", Sound::Press => "A button is chosen", Sound::Back => "Something is closed", Sound::Launch => "A game starts", Sound::Error => "A game fails to start" } }
}

/// Files a sound can be made from, and how much of one is used.
pub const AUDIO_TYPES: &[&str] = &["wav", "mp3", "ogg", "flac", "m4a", "aac", "opus"];
const LONGEST: &str = "5";

/// Where a sound of the user's own is kept, as the plain WAV `import` makes of it.
pub fn custom_file(root: &Path, s: Sound) -> PathBuf { root.join("static/sounds").join(format!("{}.wav", s.key())) }

/// Makes `from` the sound for `s`: ffmpeg turns its first seconds into the form the player reads.
pub fn import(root: &Path, s: Sound, from: &Path) -> Result<(), String> {
    let ffmpeg = pd_filter::ffmpeg::find(root).ok_or("The audio converter (ffmpeg) is missing. Zest downloads it when it next starts.")?;
    let mut c = Command::new(ffmpeg);
    #[cfg(windows)]
    { use std::os::windows::process::CommandExt; c.creation_flags(0x0800_0000); }   // no console window
    c.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-protocol_whitelist", "file,pipe", "-i"]).arg(from)
        .args(["-map", "0:a:0", "-vn", "-t", LONGEST, "-ac", "1", "-ar", "44100", "-f", "f32le", "pipe:1"]).stdin(Stdio::null());
    let out = c.output().map_err(|e| format!("Could not run ffmpeg: {e}"))?;
    let samples: Vec<f32> = out.stdout.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
    if !out.status.success() || samples.is_empty() { return Err("Zest could not read a sound from that file.".into()); }
    let to = custom_file(root, s);
    let part = to.with_extension("part");
    to.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(&part, wav(&samples))).and_then(|_| std::fs::rename(&part, &to))
        .map_err(|e| format!("Could not save the sound: {e}"))
}

/// Back to the sound Zest comes with.
pub fn reset(root: &Path, s: Sound) { let _ = std::fs::remove_file(custom_file(root, s)); }

/// Mono 16-bit WAV at `SR`.
fn wav(samples: &[f32]) -> Vec<u8> {
    let len = samples.len() as u32 * 2;
    let mut f = b"RIFF".to_vec();
    f.extend((36 + len).to_le_bytes()); f.extend(b"WAVEfmt ");
    for v in [16u32, 0x0001_0001, SR, SR * 2, 0x0010_0002] { f.extend(v.to_le_bytes()); }
    f.extend(b"data"); f.extend(len.to_le_bytes());
    f.extend(samples.iter().flat_map(|v| ((v.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes()));
    f
}

/// The samples of a WAV as `wav` and `assets/sounds` have it: everything after the data chunk's header.
fn samples(file: &[u8]) -> Vec<f32> {
    let start = file.windows(4).position(|w| w == b"data").map_or(file.len(), |p| p + 8);
    file[start.min(file.len())..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect()
}

pub const DEFAULT_VOLUME: u64 = 75;
const SR: u32 = 44100;
/// A cursor that moves this long after a direction press moved because of it (a dialog's focus follows a frame or two later).
const FOLLOWS: Duration = Duration::from_millis(250);
/// The audio device is given back after this long without a sound.
const IDLE: Duration = Duration::from_secs(60);

thread_local! {
    static WANTED: Cell<Option<Sound>> = const { Cell::new(None) };
    static PREVIEW: Cell<Option<Sound>> = const { Cell::new(None) };
}

/// Settings > Sound's PLAY: heard whatever is switched off, in place of the button's own sound.
pub fn preview(s: Sound) { PREVIEW.with(|p| p.set(Some(s))); }

/// Ask for a sound; it plays when the frame is over.
pub fn want(s: Sound) { WANTED.with(|w| w.set(w.get().max(Some(s)))); }

/// Screenshot runs never open the audio device.
static SILENT: AtomicBool = AtomicBool::new(false);
pub fn silence() { SILENT.store(true, Relaxed); }

/// What one frame's input asked of the interface. A direction is only heard if the cursor then really moves.
#[derive(Default)]
pub struct Cues {
    moved_at: Option<Instant>,
    clicked: bool,
    cursor: u64,
    volume: Option<u64>,
    player: Option<Sender<Request>>,
}

impl Cues {
    /// Controller presses. `open` = a dialog or menu is on screen; `typing` = a text field has the keyboard.
    pub fn pad(&mut self, navs: &[(Nav, bool)], open: bool, typing: bool, cursor_shown: bool) {
        for (n, _) in navs.iter().filter(|n| n.1) {
            match n {
                Nav::Up | Nav::Down | Nav::Left | Nav::Right | Nav::PagePrev | Nav::PageNext => self.moved_at = Some(Instant::now()),
                Nav::Confirm if cursor_shown && !typing => want(Sound::Press),
                Nav::Back if open => want(Sound::Back),
                Nav::Select => want(Sound::Press),
                _ => {}
            }
        }
    }

    /// Keyboard and mouse.
    pub fn events(&mut self, events: &[egui::Event], open: bool, typing: bool, focused: bool) {
        use egui::Key;
        for e in events {
            match e {
                egui::Event::Key { key: Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight | Key::Tab, pressed: true, .. } => self.moved_at = Some(Instant::now()),
                egui::Event::Key { key: Key::Enter | Key::Space, pressed: true, repeat: false, .. } if focused && !typing => want(Sound::Press),
                egui::Event::Key { key: Key::Escape, pressed: true, repeat: false, .. } if open => want(Sound::Back),
                egui::Event::PointerButton { pressed: false, .. } => self.clicked = true,
                _ => {}
            }
        }
    }

    /// After a frame: `clicked` = a control took a click in it, `cursor` = a fingerprint of where the keyboard or controller cursor is,
    /// `setting` = (on, volume 0 to 100), `off` = the keys of the sounds switched off, `root` = the data folder.
    pub fn finish(&mut self, clicked: bool, cursor: u64, setting: (bool, u64), off: &[&str], root: &Path) {
        if std::mem::take(&mut self.clicked) && clicked { want(Sound::Press); }
        if cursor != self.cursor {
            self.cursor = cursor;
            if self.moved_at.take().is_some_and(|t| t.elapsed() < FOLLOWS) { want(Sound::Move); }
        }
        let (on, volume) = setting;
        // a new volume is heard at once
        if self.volume.replace(volume).is_some_and(|v| v != volume) { want(Sound::Press); }
        let wanted = WANTED.with(|w| w.take());
        let sound = match PREVIEW.with(|p| p.take()) {
            Some(s) => s,
            None => { let Some(s) = wanted.filter(|s| on && !off.contains(&s.key())) else { return }; s }
        };
        if volume == 0 { return; }
        if std::env::var_os("ZEST_SOUND_DEBUG").is_some() { eprintln!("sound: {sound:?} at {volume}"); }
        if SILENT.load(Relaxed) { return; }
        let gain = (volume.min(100) as f32 / 100.0).powi(2);
        let _ = self.player.get_or_insert_with(spawn_player).send((sound, gain, custom_file(root, sound)));
    }
}

/// What to play, how loud, and where the user's own file for it would be.
type Request = (Sound, f32, PathBuf);

/// The user's own file if there is a readable one, else Zest's.
fn load(s: Sound, own: &Path) -> Vec<f32> {
    std::fs::read(own).ok().map(|f| samples(&f)).filter(|v| !v.is_empty()).unwrap_or_else(|| render(s))
}

/// The audio device belongs to a thread of its own, so opening it never holds up a frame.
fn spawn_player() -> Sender<Request> {
    let (tx, rx) = mpsc::channel::<Request>();
    let _ = std::thread::Builder::new().name("sfx".into()).spawn(move || {
        let mut stream: Option<rodio::OutputStream> = None;
        let mut failed = false;
        loop {
            let (sound, gain, own) = match rx.recv_timeout(IDLE) { Ok(m) => m, Err(RecvTimeoutError::Timeout) => { stream = None; continue; } Err(RecvTimeoutError::Disconnected) => return };
            let mut samples = load(sound, &own);
            if stream.is_none() {
                match rodio::OutputStreamBuilder::open_default_stream() {
                    Ok(mut s) => { s.log_on_drop(false); stream = Some(s); failed = false; }
                    Err(e) => { if !std::mem::replace(&mut failed, true) { pd_filter::net::log(&format!("sound effects: no audio device: {e}")); } continue; }
                }
                // a device just opened swallows the first moments
                samples.splice(0..0, std::iter::repeat_n(0.0, SR as usize / 20));
            }
            for v in &mut samples { *v *= gain; }
            if let Some(s) = &stream { s.mixer().add(rodio::buffer::SamplesBuffer::new(1, SR, samples)); }
        }
    });
    tx
}

/// Mono samples at `SR`, from the file built into the program.
fn render(s: Sound) -> Vec<f32> {
    let file: &[u8] = match s {
        Sound::Move => include_bytes!("../../assets/sounds/move.wav"),
        Sound::Press => include_bytes!("../../assets/sounds/press.wav"),
        Sound::Back => include_bytes!("../../assets/sounds/back.wav"),
        Sound::Launch => include_bytes!("../../assets/sounds/launch.wav"),
        Sound::Error => include_bytes!("../../assets/sounds/error.wav"),
    };
    // the press is a click of a few milliseconds, already at the top of its file: it stands out by the others being turned down
    let level = if s == Sound::Press { 1.15 } else { 0.65 };
    samples(file).into_iter().map(|v| v * level).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sound_is_there_and_short() {
        for s in Sound::ALL {
            let w = render(s);
            let peak = w.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            assert!(!w.is_empty() && w.len() < SR as usize, "{s:?}: {} samples", w.len());
            assert!(peak > 0.03 && peak <= 1.0, "{s:?} peaks at {peak}");
        }
    }

    #[test]
    fn the_most_important_sound_of_a_frame_wins() {
        want(Sound::Press); want(Sound::Launch); want(Sound::Move);
        assert_eq!(WANTED.with(|w| w.take()), Some(Sound::Launch));
    }

    #[test]
    fn a_users_sound_replaces_zests_until_reset() {
        let root = std::env::temp_dir().join(format!("zest-sfx-{}", std::process::id()));
        let own = custom_file(&root, Sound::Back);
        assert_eq!(load(Sound::Back, &own), render(Sound::Back));
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        std::fs::write(&own, wav(&[0.5, -0.5, 0.25])).unwrap();
        assert_eq!(load(Sound::Back, &own).len(), 3);
        std::fs::write(&own, b"not a sound").unwrap();
        assert_eq!(load(Sound::Back, &own), render(Sound::Back));
        reset(&root, Sound::Back);
        assert!(!own.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Needs ffmpeg: `cargo test -p grid-own a_chosen_file -- --ignored`
    #[test] #[ignore]
    fn a_chosen_file_is_converted() {
        let root = std::env::temp_dir().join(format!("zest-sfx-in-{}", std::process::id()));
        let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("../assets/sounds/launch.wav");
        import(&root, Sound::Error, &from).unwrap();
        assert!(samples(&std::fs::read(custom_file(&root, Sound::Error)).unwrap()).len() > 1000);
        assert!(import(&root, Sound::Error, &Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).is_err());
        let _ = std::fs::remove_dir_all(root);
    }
}
