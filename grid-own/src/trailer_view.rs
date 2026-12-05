//! The screen that plays a Steam trailer, over whatever page it was asked from. The pictures are drawn by `video`; the bar with the title,
//! the time and the buttons is egui, shown while paused or loading and for a moment after any input.

use crate::ui_kit::{self, Kind};
use crate::video::{self, Input, Player};
use pd_filter::net::UreqHttp;
use pd_filter::trailers::{self, Quality, Streams};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

/// How long the bar stays after the last input.
const LINGER: Duration = Duration::from_secs(3);
const STEP: f64 = 10.0;

/// A trailer picked in a card's menu.
#[derive(Clone, Debug)]
pub struct Ask { pub title: String, pub playlist: String, pub quality: Quality }

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Do { Pause, Back, Forward, Seek(f64), Mute, Close }

enum State { Opening(Receiver<Result<Streams, String>>), Playing(Player), Failed(String) }

pub struct View {
    title: String,
    root: PathBuf,
    streams: Option<Streams>,
    state: State,
    /// Where playback starts once the player is made (the window's size is needed for that).
    start_at: f64,
    paused: bool,
    muted: bool,
    sound: bool,
    stirred: Instant,
}

fn clock(s: f64) -> String { let s = s.max(0.0) as u64; format!("{}:{:02}", s / 60, s % 60) }

impl View {
    pub fn new(root: PathBuf, ask: Ask, sound: bool) -> View {
        let (tx, rx) = channel();
        let (playlist, quality) = (ask.playlist.clone(), ask.quality);
        std::thread::spawn(move || { let _ = tx.send(trailers::open(&UreqHttp::new(), &playlist, quality)); });
        View { title: ask.title, root, streams: None, state: State::Opening(rx), start_at: 0.0, paused: false, muted: false, sound, stirred: Instant::now() }
    }

    fn start(&mut self, size: (usize, usize)) {
        let Some(streams) = self.streams.clone() else { return };
        let Some(ffmpeg) = pd_filter::ffmpeg::find(&self.root) else { self.state = State::Failed("The video player (ffmpeg) is missing. Zest downloads it when it next starts.".into()); return };
        match Player::start(&ffmpeg, &Input::Stream(streams), video::output_size(size.0, size.1), self.start_at, self.sound) {
            Ok(mut p) => { p.set_paused(self.paused); p.set_muted(self.muted); self.state = State::Playing(p); }
            Err(e) => self.state = State::Failed(e),
        }
    }

    /// Moves playback along. True when the trailer has run out.
    pub fn update(&mut self, size: (usize, usize)) -> bool {
        match &mut self.state {
            State::Opening(rx) => {
                match rx.try_recv() {
                    Ok(Ok(s)) => { self.streams = Some(s); self.start(size); }
                    Ok(Err(e)) => { pd_filter::net::log(&format!("trailer: {e}")); self.state = State::Failed(e); }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(_) => self.state = State::Failed("The trailer could not be opened.".into()),
                }
                false
            }
            State::Playing(p) => {
                p.update();
                if let Some(e) = p.failure() { pd_filter::net::log(&format!("trailer: {e}")); self.state = State::Failed("The trailer could not be played. The log says why.".into()); return false; }
                p.finished()
            }
            State::Failed(_) => false,
        }
    }

    pub fn stir(&mut self) { self.stirred = Instant::now(); }

    /// The bar is on screen (or has something to say).
    pub fn bar_shown(&self) -> bool { self.paused || self.stirred.elapsed() < LINGER || !matches!(&self.state, State::Playing(p) if p.has_picture()) }

    /// The size the pictures arrive in, once playing.
    pub fn picture_size(&self) -> Option<(usize, usize)> { match &self.state { State::Playing(p) if p.has_picture() => Some(p.size), _ => None } }

    pub fn paint(&self, out: &mut [u32], w: usize, h: usize) { match &self.state { State::Playing(p) => p.paint(out, w, h), _ => out.fill(0) } }

    pub fn position(&self) -> f64 { match &self.state { State::Playing(p) => p.position(), _ => self.start_at } }

    /// Carries out a press. True = close.
    pub fn act(&mut self, what: Do, size: (usize, usize)) -> bool {
        self.stir();
        let length = self.streams.as_ref().map_or(0.0, |s| s.video.duration());
        match what {
            Do::Close => return true,
            Do::Pause => { self.paused = !self.paused; if let State::Playing(p) = &mut self.state { p.set_paused(self.paused); } }
            Do::Mute => { self.muted = !self.muted; if let State::Playing(p) = &mut self.state { p.set_muted(self.muted); } }
            Do::Back | Do::Forward | Do::Seek(_) => {
                if !matches!(self.state, State::Playing(_)) { return false; }
                let to = match what { Do::Back => self.position() - STEP, Do::Forward => self.position() + STEP, Do::Seek(t) => t, _ => 0.0 };
                // a stream starts at one of its pieces; going forward must not land where it already is
                self.start_at = to.clamp(0.0, (length - 1.0).max(0.0));
                if what == Do::Forward { if let Some(s) = &self.streams { let (i, begins) = s.video.piece_at(self.start_at); if begins <= self.position() { if let Some(p) = s.video.pieces.get(i) { self.start_at = (begins + p.1).min((length - 1.0).max(0.0)); } } } }
                self.start(size);
            }
        }
        false
    }

    /// The bar along the bottom. Returns what was pressed.
    pub fn bar(&self, ui: &mut egui::Ui, accent: egui::Color32) -> Option<Do> {
        if !self.bar_shown() { return None; }
        let r = ui_kit::rem(ui.ctx());
        let screen = ui.ctx().content_rect();
        let mut pressed = None;
        let length = self.streams.as_ref().map_or(0.0, |s| s.video.duration());
        egui::Area::new(egui::Id::new("trailer_bar")).order(egui::Order::Foreground).fixed_pos(egui::pos2(screen.min.x, screen.max.y - 7.0 * r)).show(ui.ctx(), |ui| {
            egui::Frame::new().fill(egui::Color32::from_black_alpha(190)).inner_margin(egui::Margin::symmetric((1.2 * r) as i8, (0.7 * r) as i8)).show(ui, |ui| {
                let width = screen.width() - 2.4 * r;
                ui.set_width(width);
                ui.add(egui::Label::new(egui::RichText::new(&self.title).size(0.95 * r).strong().color(egui::Color32::WHITE)).truncate());
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 0.9 * r), egui::Sense::click());
                let track = egui::Rect::from_center_size(rect.center(), egui::vec2(width, 0.35 * r));
                ui.painter().rect_filled(track, 3, egui::Color32::from_white_alpha(60));
                if length > 0.0 {
                    let done = (self.position() / length).clamp(0.0, 1.0) as f32;
                    ui.painter().rect_filled(egui::Rect::from_min_size(track.min, egui::vec2(width * done, track.height())), 3, accent);
                }
                if let Some(at) = resp.interact_pointer_pos().filter(|_| resp.clicked()) { pressed = Some(Do::Seek(((at.x - rect.min.x) / width) as f64 * length)); }
                ui.horizontal(|ui| {
                    if ui_kit::button(ui, if self.paused { "PLAY" } else { "PAUSE" }, Kind::Primary, accent, 0.8 * r).clicked() { pressed = Some(Do::Pause); }
                    if ui_kit::button(ui, "-10 S", Kind::Plain, accent, 0.8 * r).clicked() { pressed = Some(Do::Back); }
                    if ui_kit::button(ui, "+10 S", Kind::Plain, accent, 0.8 * r).clicked() { pressed = Some(Do::Forward); }
                    if ui_kit::button(ui, if self.muted { "UNMUTE" } else { "MUTE" }, Kind::Plain, accent, 0.8 * r).clicked() { pressed = Some(Do::Mute); }
                    if ui_kit::button(ui, "CLOSE", Kind::Plain, accent, 0.8 * r).clicked() { pressed = Some(Do::Close); }
                    let state = match &self.state {
                        State::Opening(_) => "Loading\u{2026}".to_string(),
                        State::Playing(p) if !p.has_picture() => "Loading\u{2026}".to_string(),
                        State::Playing(_) => format!("{} / {}", clock(self.position()), clock(length)),
                        State::Failed(e) => e.clone(),
                    };
                    ui.add(egui::Label::new(egui::RichText::new(state).size(0.85 * r).color(egui::Color32::from_white_alpha(210))).truncate());
                });
            });
        });
        pressed
    }
}
