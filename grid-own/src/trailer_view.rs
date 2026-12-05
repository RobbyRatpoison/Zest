//! The Steam trailer player. It opens as a window over the page it was asked from and can be expanded to fill Zest's window. The pictures
//! are decoded by `video` and copied in here; everything around them is egui. Expanded, the title and the controls show while paused or
//! loading and for a moment after any input.

use crate::ui_kit;
use crate::video::{self, Input, Player};
use egui::{pos2, vec2, Align2, Color32, Rect, Sense, Shape, Stroke};
use pd_filter::net::UreqHttp;
use pd_filter::trailers::{self, Quality, Streams};
use rayon::prelude::*;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

/// How long the expanded player's controls stay after the last input.
const LINGER: Duration = Duration::from_secs(3);
const STEP: f64 = 5.0;
const VOLUME_STEP: u32 = 10;

/// A trailer picked in a card's menu.
#[derive(Clone, Debug)]
pub struct Ask { pub title: String, pub playlist: String, pub quality: Quality }

/// `Leave` is Esc and B: out of the expanded view, or else close.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Do { Pause, Back, Forward, Seek(f64), Mute, Volume(u32), Louder, Quieter, Wide, Leave, Close }

/// The last frame of the page, kept when a trailer is picked.
#[derive(Default)]
pub struct Behind { seen: u8, picture: Option<(Vec<u32>, usize, usize)> }

impl Behind {
    /// A page frame was drawn while a trailer waits. The first one still shows the card menu it was picked from.
    pub fn see(&mut self, page: &[u32], w: usize, h: usize) {
        self.seen = self.seen.saturating_add(1);
        if self.seen >= 2 { self.picture = Some((page.iter().map(|p| (p >> 2) & 0x3F3F3F).collect(), w, h)); }
    }
    /// Nothing to wait for: either the backdrop is there, or none is being made.
    pub fn ready(&self) -> bool { self.seen != 1 }
    pub fn take(&mut self) -> Option<(Vec<u32>, usize, usize)> { self.seen = 0; self.picture.take() }
}

/// Copies the part `from` (x, y, width, height) of `src` (`sw` wide) into the part `to` of `out` (`w` by `h`), smoothly.
fn scale(src: &[u32], sw: usize, from: [usize; 4], out: &mut [u32], w: usize, h: usize, to: [usize; 4]) {
    let ([fx, fy, fw, fh], [tx, ty, tw, th]) = (from, to);
    let (tw, th) = (tw.min(w.saturating_sub(tx)), th.min(h.saturating_sub(ty)));
    if tw == 0 || th == 0 || fw == 0 || fh == 0 { return; }
    // where each output pixel falls in the source, in 256ths, never past the last pixel
    let at = |n: usize, to: usize, from: usize| { let p = ((2 * n + 1) * from * 128 / to).saturating_sub(128).min((from - 1) * 256); (p >> 8, (p >> 8).min(from - 1) + usize::from((p >> 8) + 1 < from), (p & 255) as u32) };
    let columns: Vec<(usize, usize, u32)> = (0..tw).map(|x| at(x, tw, fw)).collect();
    let mix = |a: u32, b: u32, t: u32| (((a & 0xFF00FF) * (256 - t) + (b & 0xFF00FF) * t) >> 8) & 0xFF00FF | (((a & 0x00FF00) * (256 - t) + (b & 0x00FF00) * t) >> 8) & 0x00FF00;
    out[ty * w..(ty + th) * w].par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let (y0, y1, v) = at(y, th, fh);
        let (a, b) = (&src[(fy + y0) * sw + fx..], &src[(fy + y1) * sw + fx..]);
        for (px, &(x0, x1, u)) in row[tx..tx + tw].iter_mut().zip(&columns) { *px = mix(mix(a[x0], a[x1], u), mix(b[x0], b[x1], u), v); }
    });
}

/// The middle part of a picture that has the shape `aspect` (width over height).
fn middle((w, h): (usize, usize), aspect: f32) -> [usize; 4] {
    let (cw, ch) = if w as f32 / h as f32 > aspect { (((h as f32 * aspect).round() as usize).clamp(1, w), h) } else { (w, ((w as f32 / aspect).round() as usize).clamp(1, h)) };
    [(w - cw) / 2, (h - ch) / 2, cw, ch]
}

/// Where everything goes on a screen: the whole player, its title strip, the picture and the controls.
struct Places { panel: Rect, title: Rect, video: Rect, bar: Rect }

fn places(screen: Rect, r: f32, wide: bool, hints: bool) -> Places {
    // with a gamepad in hand the controls get a line under them for the button names
    let (th, bh) = (3.0 * r, if hints { 6.8 * r } else { 5.8 * r });
    if wide {
        return Places { panel: screen, title: Rect::from_min_size(screen.min, vec2(screen.width(), th)), video: screen,
            bar: Rect::from_min_max(pos2(screen.min.x, screen.max.y - bh), screen.max) };
    }
    // a 16:9 picture, with room around the window for the page to show
    let vw = (screen.width() * 0.72).min((screen.height() * 0.9 - th - bh) * 16.0 / 9.0).max(34.0 * r).min(screen.width() - 2.0).round();
    let vh = (vw * 9.0 / 16.0).round();
    let min = pos2((screen.center().x - vw / 2.0).round(), (screen.center().y - (th + vh + bh) / 2.0).max(screen.min.y).round());
    let title = Rect::from_min_size(min, vec2(vw, th));
    let video = Rect::from_min_size(title.left_bottom(), vec2(vw, vh));
    let bar = Rect::from_min_size(video.left_bottom(), vec2(vw, bh));
    Places { panel: title.union(bar), title, video, bar }
}

#[derive(Clone, Copy)]
enum Icon { Play, Pause, Back, Forward, Sound, Muted, Expand, Contract, Close }

/// The gamepad's names for what each control does (`None` where no button does it).
struct Hints { play: Option<String>, back: Option<String>, forward: Option<String>, volume: Option<String>, mute: Option<String>, wide: Option<String>, close: Option<String> }

impl Hints {
    fn now(wide: bool) -> Hints {
        use crate::gamepad::{button_for, button_name, Nav};
        let name = |ns: &[Nav]| ns.iter().find_map(|n| button_for(*n)).map(button_name);
        let volume = match (button_for(Nav::Up), button_for(Nav::Down)) {
            (Some(12), Some(13)) => Some("D-pad \u{25B2}\u{25BC}".to_string()),
            (up, down) => { let both: Vec<String> = [up, down].into_iter().flatten().map(button_name).collect(); (!both.is_empty()).then(|| both.join(" / ")) }
        };
        // expanded, the first press of Back only makes the player smaller
        let close = name(&[Nav::Back]).map(|b| if wide { format!("{b} \u{00D7}2") } else { b });
        Hints { play: name(&[Nav::Confirm, Nav::Start]), back: name(&[Nav::PagePrev, Nav::Left]), forward: name(&[Nav::PageNext, Nav::Right]), volume, mute: name(&[Nav::Select]), wide: name(&[Nav::Menu, Nav::Edit]), close }
    }
}

/// A button name in a small pill, placed by `align` at `at`.
fn hint(ui: &egui::Ui, at: egui::Pos2, align: Align2, name: &Option<String>, r: f32) {
    let Some(name) = name else { return };
    let galley = ui.painter().layout_no_wrap(name.clone(), crate::theme::bold(0.8 * r), Color32::WHITE);
    let pill = align.anchor_size(at, vec2((galley.size().x + 0.7 * r).max(1.3 * r), galley.size().y + 0.1 * r));
    ui.painter().rect_filled(pill, pill.height() / 2.0, Color32::from_white_alpha(40));
    ui.painter().galley(pill.center() - galley.size() / 2.0, galley, Color32::WHITE);
}

/// A turning arc on a dark disc: something is loading.
fn spinner(ui: &egui::Ui, center: egui::Pos2, radius: f32, accent: Color32) {
    let turn = (ui.input(|i| i.time) * 1.1).fract() as f32 * std::f32::consts::TAU;
    let p = ui.painter();
    p.circle_filled(center, radius * 1.45, Color32::from_black_alpha(160));
    p.circle_stroke(center, radius, Stroke::new(radius * 0.18, Color32::from_white_alpha(35)));
    let arc = (0..=24).map(|n| { let a = turn + n as f32 / 24.0 * std::f32::consts::TAU * 0.3; center + radius * vec2(a.cos(), a.sin()) }).collect();
    p.add(Shape::line(arc, Stroke::new(radius * 0.18, accent)));
    ui.ctx().request_repaint();
}

/// A round-cornered button with a drawn symbol (the fonts have no reliable media symbols).
fn button(ui: &mut egui::Ui, rect: Rect, icon: Icon, tip: &str, accent: Color32) -> bool {
    let resp = ui.interact(rect, egui::Id::new(("trailer", tip)), Sense::CLICK).on_hover_text(tip).on_hover_cursor(egui::CursorIcon::PointingHand);
    let p = ui.painter();
    if matches!(icon, Icon::Play | Icon::Pause) { p.circle_filled(rect.center(), rect.height() / 2.0, if resp.hovered() { accent } else { accent.gamma_multiply(0.85) }); }
    else if resp.hovered() { p.rect_filled(rect, 6.0, Color32::from_white_alpha(30)); }
    let (c, u) = (rect.center(), rect.height() / 10.0);
    let at = |x: f32, y: f32| pos2(c.x + x * u, c.y + y * u);
    let white = Color32::WHITE;
    let line = Stroke::new((u * 0.75).max(1.4), white);
    let solid = |points: &[(f32, f32)]| { p.add(Shape::convex_polygon(points.iter().map(|&(x, y)| at(x, y)).collect(), white, Stroke::NONE)); };
    match icon {
        Icon::Play => solid(&[(-1.4, -2.3), (2.5, 0.0), (-1.4, 2.3)]),
        Icon::Pause => for x in [-1.2, 1.2] { p.rect_filled(Rect::from_center_size(at(x, 0.0), vec2(1.2 * u, 4.4 * u)), 1.0, white); },
        Icon::Back | Icon::Forward => {
            let s = if matches!(icon, Icon::Back) { -1.0 } else { 1.0 };
            for x in [-1.9, 0.7] { solid(&if s > 0.0 { [(x - 0.4, -2.9), (x + 2.2, -1.2), (x - 0.4, 0.5)] } else { [(-x + 0.4, -2.9), (-x + 0.4, 0.5), (-x - 2.2, -1.2)] }); }
            p.text(at(0.0, 2.7), Align2::CENTER_CENTER, format!("{STEP:.0} s"), crate::theme::bold(2.5 * u), white);
        }
        Icon::Sound | Icon::Muted => {
            p.rect_filled(Rect::from_min_max(at(-3.2, -1.0), at(-1.6, 1.0)), 0.0, white);
            solid(&[(-1.6, -1.0), (0.4, -2.7), (0.4, 2.7), (-1.6, 1.0)]);
            if matches!(icon, Icon::Muted) { p.line_segment([at(1.5, -1.2), at(3.7, 1.2)], line); p.line_segment([at(1.5, 1.2), at(3.7, -1.2)], line); }
            else { for (x, k) in [(1.5, 1.2), (2.7, 2.1)] { p.add(Shape::line(vec![at(x, -k), at(x + 0.55, -k / 2.0), at(x + 0.7, 0.0), at(x + 0.55, k / 2.0), at(x, k)], line)); } }
        }
        Icon::Expand | Icon::Contract => for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            // corner brackets, pointing out to expand and in to contract
            let (corner, arm) = if matches!(icon, Icon::Expand) { (2.9, -1.8) } else { (1.1, 1.8) };
            p.add(Shape::line(vec![at(x * (corner + arm), y * corner), at(x * corner, y * corner), at(x * corner, y * (corner + arm))], line));
        },
        Icon::Close => { p.line_segment([at(-2.2, -2.2), at(2.2, 2.2)], line); p.line_segment([at(-2.2, 2.2), at(2.2, -2.2)], line); }
    }
    resp.clicked()
}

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
    /// 0 to 100.
    volume: u32,
    /// Fills Zest's window.
    wide: bool,
    sound: bool,
    stirred: Instant,
    /// Where the seek bar is being dragged to, as a part of the whole.
    scrub: Option<f32>,
    behind: Option<(Vec<u32>, usize, usize)>,
    /// The last picture before a skip, and its size.
    held: Option<(Vec<u32>, (usize, usize))>,
}

fn clock(s: f64) -> String { let s = s.max(0.0) as u64; format!("{}:{:02}", s / 60, s % 60) }

impl View {
    pub fn new(root: PathBuf, ask: Ask, sound: bool, volume: u32, wide: bool) -> View {
        let (tx, rx) = channel();
        let (playlist, quality) = (ask.playlist.clone(), ask.quality);
        std::thread::spawn(move || { let _ = tx.send(trailers::open(&UreqHttp::new(), &playlist, quality)); });
        View { title: ask.title, root, streams: None, state: State::Opening(rx), start_at: 0.0, paused: false, muted: false, volume, wide, sound, stirred: Instant::now(), scrub: None, behind: None, held: None }
    }

    fn start(&mut self, size: (usize, usize)) {
        let Some(streams) = self.streams.clone() else { return };
        // the picture on screen stays there while the new place loads
        if let State::Playing(p) = &self.state { if let Some(i) = p.picture() { self.held = Some((i.to_vec(), p.size)); } }
        let Some(ffmpeg) = pd_filter::ffmpeg::find(&self.root) else { self.state = State::Failed("The video player (ffmpeg) is missing. Zest downloads it when it next starts.".into()); return };
        match Player::start(&ffmpeg, &Input::Stream(streams), video::output_size(size.0, size.1), video::TRAILER_FPS, self.start_at, self.sound) {
            Ok(mut p) => { p.set_paused(self.paused); p.set_volume(self.volume as f32 / 100.0, self.muted); self.state = State::Playing(p); }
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

    /// The expanded player's controls are on screen (or have something to say).
    pub fn bar_shown(&self) -> bool { self.paused || self.scrub.is_some() || self.stirred.elapsed() < LINGER || !matches!(&self.state, State::Playing(p) if p.has_picture()) }

    pub fn wide(&self) -> bool { self.wide }
    pub fn paused(&self) -> bool { self.paused }
    /// What is remembered for the next trailer: volume and whether the player was expanded.
    pub fn prefs(&self) -> (u32, bool) { (self.volume, self.wide) }
    pub fn set_behind(&mut self, behind: Option<(Vec<u32>, usize, usize)>) { self.behind = behind; }
    pub fn describe(&self) -> String { format!("trailer: at {:.1}s, paused {}, muted {}, volume {}, expanded {}", self.position(), self.paused, self.muted, self.volume, self.wide) }

    /// The size the pictures arrive in, once playing.
    pub fn picture_size(&self) -> Option<(usize, usize)> { match &self.state { State::Playing(p) if p.has_picture() => Some(p.size), _ => None } }

    /// Draws what goes under the controls: expanded, the picture over everything; else the page, dimmed, and the picture at `video`
    /// (x, y, width, height in pixels).
    pub fn paint(&self, out: &mut [u32], w: usize, h: usize, video: [f32; 4]) {
        let picture = match &self.state { State::Playing(p) => p.picture().map(|i| (i, p.size)), _ => None }
            .or_else(|| self.held.as_ref().filter(|_| !matches!(self.state, State::Failed(_))).map(|(i, size)| (&i[..], *size)));
        if self.wide {
            match picture { Some((p, size)) if size == (w, h) => out.copy_from_slice(p), Some((p, size)) => crate::intro::stretch(p, size, out, w, h), None => out.fill(0) }
            return;
        }
        match &self.behind {
            Some((page, pw, ph)) if (*pw, *ph) == (w, h) => out.copy_from_slice(page),
            Some((page, pw, ph)) => scale(page, *pw, [0, 0, *pw, *ph], out, w, h, [0, 0, w, h]),
            None => out.fill(0),
        }
        let to = [video[0].round().max(0.0) as usize, video[1].round().max(0.0) as usize, video[2].round().max(0.0) as usize, video[3].round().max(0.0) as usize];
        match picture {
            Some((p, size)) => scale(p, size.0, middle(size, to[2] as f32 / to[3].max(1) as f32), out, w, h, to),
            None => for y in to[1]..(to[1] + to[3]).min(h) { out[y * w + to[0].min(w)..y * w + (to[0] + to[2]).min(w)].fill(0); }
        }
    }

    /// How long the window may wait before drawing again.
    pub fn until_next(&self) -> Duration { match &self.state { State::Playing(p) => p.until_next(), _ => Duration::from_millis(16) } }

    pub fn position(&self) -> f64 { match &self.state { State::Playing(p) => p.position(), _ => self.start_at } }

    fn sound_changed(&mut self) { if let State::Playing(p) = &mut self.state { p.set_volume(self.volume as f32 / 100.0, self.muted); } }

    /// Carries out a press. True = close.
    pub fn act(&mut self, what: Do, size: (usize, usize)) -> bool {
        self.stir();
        let length = self.streams.as_ref().map_or(0.0, |s| s.video.duration());
        match what {
            // the end of the trailer closes it too, without a sound
            Do::Close => return true,
            Do::Leave => { crate::sfx::want(crate::sfx::Sound::Back); if self.wide { self.wide = false; } else { return true; } }
            Do::Wide => self.wide = !self.wide,
            Do::Pause => { self.paused = !self.paused; if let State::Playing(p) = &mut self.state { p.set_paused(self.paused); } }
            Do::Mute => { self.muted = !self.muted; if !self.muted && self.volume == 0 { self.volume = 50; } self.sound_changed(); }
            Do::Volume(v) => { self.volume = v.min(100); self.muted = false; self.sound_changed(); }
            Do::Louder | Do::Quieter => {
                let from = if self.muted { 0 } else { self.volume };
                self.volume = if what == Do::Louder { (from + VOLUME_STEP).min(100) } else { from.saturating_sub(VOLUME_STEP) };
                self.muted = false;
                self.sound_changed();
            }
            Do::Back | Do::Forward | Do::Seek(_) => {
                if !matches!(self.state, State::Playing(_)) { return false; }
                let to = match what { Do::Back => self.position() - STEP, Do::Forward => self.position() + STEP, Do::Seek(t) => t, _ => 0.0 };
                self.start_at = to.clamp(0.0, (length - 1.0).max(0.0));
                self.start(size);
            }
        }
        false
    }

    /// Draws the title, the controls and any message, and adds what was pressed to `acts`. Returns where the picture goes.
    pub fn ui(&mut self, ui: &mut egui::Ui, accent: Color32, pad: bool, acts: &mut Vec<Do>) -> Rect {
        let r = ui_kit::rem(ui.ctx());
        let screen = ui.ctx().content_rect();
        let at = places(screen, r, self.wide, pad);
        let hints = pad.then(|| Hints::now(self.wide));
        // later areas win: the backdrop, then the player, then its picture, then the controls
        let outside = ui.interact(screen, egui::Id::new("trailer_outside"), Sense::CLICK);
        ui.interact(at.panel, egui::Id::new("trailer_panel"), Sense::CLICK);
        if !self.wide && outside.clicked() && outside.interact_pointer_pos().is_some_and(|p| !at.panel.contains(p)) { acts.push(Do::Leave); }
        if ui.interact(at.video, egui::Id::new("trailer_video"), Sense::CLICK).clicked() { acts.push(Do::Pause); }
        match &self.state {
            State::Failed(e) => {
                let galley = ui.painter().layout(e.clone(), egui::FontId::proportional(r), Color32::WHITE, at.video.width() - 4.0 * r);
                ui.painter().galley(at.video.center() - galley.size() / 2.0, galley, Color32::WHITE);
            }
            State::Playing(p) if p.has_picture() => {}
            _ => spinner(ui, at.video.center(), 2.0 * r, accent),
        }
        if self.wide && !self.bar_shown() { return at.video; }
        if ui.input(|i| i.pointer.hover_pos().is_some_and(|p| at.bar.contains(p) || at.title.contains(p)) && (i.pointer.any_down() || i.pointer.delta() != egui::Vec2::ZERO)) { self.stir(); }

        let fill = if self.wide { Color32::from_black_alpha(190) } else { ui_kit::surface() };
        ui.painter().rect_filled(at.title, 0.0, fill);
        ui.painter().rect_filled(at.bar, 0.0, fill);
        if !self.wide { ui.painter().rect_stroke(at.panel.expand(1.0), 0.0, Stroke::new(1.0_f32, accent), egui::StrokeKind::Outside); }
        ui.interact(at.title, egui::Id::new("trailer_title"), Sense::CLICK);
        ui.interact(at.bar, egui::Id::new("trailer_controls"), Sense::CLICK);

        // the title, and the X in the top right
        let x = Rect::from_center_size(pos2(at.title.max.x - 1.7 * r, at.title.center().y), vec2(2.3 * r, 2.3 * r));
        if button(ui, x, Icon::Close, "Close", accent) { acts.push(Do::Leave); if self.wide { acts.push(Do::Leave); } }
        if let Some(h) = &hints { hint(ui, pos2(x.min.x - 0.2 * r, x.center().y), Align2::RIGHT_CENTER, &h.close, r); }
        let room = x.min.x - at.title.min.x - if pad { 6.0 * r } else { 2.0 * r };
        let title = ui.painter().layout_job({ let mut j = egui::text::LayoutJob::simple_singleline(self.title.clone(), crate::theme::bold(r), Color32::WHITE); j.wrap = egui::text::TextWrapping::truncate_at_width(room); j });
        ui.painter().galley(pos2(at.title.min.x + r, at.title.center().y - title.size().y / 2.0), title, Color32::WHITE);

        // the seek bar across the top of the controls
        let length = self.streams.as_ref().map_or(0.0, |s| s.video.duration());
        let seek = Rect::from_min_size(pos2(at.bar.min.x + r, at.bar.min.y + 0.45 * r), vec2(at.bar.width() - 2.0 * r, 1.3 * r));
        let resp = ui.interact(seek, egui::Id::new("trailer_seek"), Sense::click_and_drag()).on_hover_cursor(egui::CursorIcon::PointingHand);
        let pointed = resp.interact_pointer_pos().map(|p| ((p.x - seek.min.x) / seek.width()).clamp(0.0, 1.0));
        if resp.dragged() { self.scrub = pointed; }
        if resp.clicked() || resp.drag_stopped() { if let Some(f) = pointed.or(self.scrub) { acts.push(Do::Seek(f as f64 * length)); } self.scrub = None; }
        let done = self.scrub.unwrap_or(if length > 0.0 { (self.position() / length).clamp(0.0, 1.0) as f32 } else { 0.0 });
        let track = Rect::from_center_size(seek.center(), vec2(seek.width(), 0.32 * r));
        ui.painter().rect_filled(track, 3.0, Color32::from_white_alpha(55));
        ui.painter().rect_filled(Rect::from_min_size(track.min, vec2(track.width() * done, track.height())), 3.0, accent);
        ui.painter().circle_filled(pos2(track.min.x + track.width() * done, track.center().y), if resp.hovered() || resp.dragged() { 0.52 * r } else { 0.4 * r }, accent);

        // below it: the time on the left, play in the middle with the skips beside it, sound and size on the right
        let y = at.bar.max.y - if pad { 3.0 * r } else { 2.0 * r };
        let square = |x: f32, side: f32| Rect::from_center_size(pos2(x, y), vec2(side * r, side * r));
        let shown = self.scrub.map_or(self.position(), |f| f as f64 * length);
        let time = if length > 0.0 { format!("{} / {}", clock(shown), clock(length)) } else { String::new() };
        ui.painter().text(pos2(at.bar.min.x + r, y), Align2::LEFT_CENTER, time, egui::FontId::proportional(0.85 * r), Color32::from_white_alpha(215));
        let mid = at.bar.center().x;
        if button(ui, square(mid, 3.1), if self.paused { Icon::Play } else { Icon::Pause }, "Play / pause", accent) { acts.push(Do::Pause); }
        if button(ui, square(mid - 3.8 * r, 2.9), Icon::Back, "Back 5 seconds", accent) { acts.push(Do::Back); }
        if button(ui, square(mid + 3.8 * r, 2.9), Icon::Forward, "Forward 5 seconds", accent) { acts.push(Do::Forward); }
        let size = square(at.bar.max.x - 2.0 * r, 2.4);
        if button(ui, size, if self.wide { Icon::Contract } else { Icon::Expand }, if self.wide { "Smaller" } else { "Expand" }, accent) { acts.push(Do::Wide); }
        let slider = Rect::from_min_max(pos2(size.min.x - 7.4 * r, y - 8.0), pos2(size.min.x - 0.6 * r, y + 8.0));
        let mut v = if self.muted { 0.0 } else { self.volume as f32 };
        let moved = ui.scope_builder(egui::UiBuilder::new().max_rect(slider), |ui| ui_kit::slider(ui, &mut v, 0.0, 100.0, 1.0, slider.width(), accent).changed()).inner;
        if moved { acts.push(Do::Volume(v as u32)); }
        let silent = self.muted || self.volume == 0;
        if button(ui, square(slider.min.x - 1.5 * r, 2.4), if silent { Icon::Muted } else { Icon::Sound }, if silent { "Unmute" } else { "Mute" }, accent) { acts.push(Do::Mute); }
        if let Some(h) = &hints {
            for (x, name) in [(mid, &h.play), (mid - 3.8 * r, &h.back), (mid + 3.8 * r, &h.forward), (slider.min.x - 1.5 * r, &h.mute), (slider.center().x, &h.volume), (size.center().x, &h.wide)] {
                hint(ui, pos2(x, y + 2.15 * r), Align2::CENTER_CENTER, name, r);
            }
        }
        at.video
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_player_leaves_room_around_itself_until_expanded() {
        for (w, h) in [(1300.0, 900.0), (1920.0, 1080.0), (900.0, 1200.0), (1280.0, 600.0)] {
            let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(w, h));
            for hints in [false, true] {
            let small = places(screen, 12.0, false, hints);
            assert!(screen.contains_rect(small.panel) && small.panel.width() < w, "{w}x{h}: {:?}", small.panel);
            assert!((small.video.width() / small.video.height() - 16.0 / 9.0).abs() < 0.02);
            assert_eq!(places(screen, 12.0, true, hints).video, screen);
            }
        }
    }

    #[test]
    fn a_picture_is_cut_to_shape_and_scaled_into_its_place() {
        assert_eq!(middle((1300, 900), 16.0 / 9.0), [0, 84, 1300, 731]);
        assert_eq!(middle((2000, 900), 16.0 / 9.0), [200, 0, 1600, 900]);
        let src = vec![0x102030u32; 8 * 8];
        let mut out = vec![0u32; 10 * 10];
        scale(&src, 8, [0, 2, 8, 4], &mut out, 10, 10, [2, 3, 5, 4]);
        for y in 0..10 { for x in 0..10 { assert_eq!(out[y * 10 + x], if (2..7).contains(&x) && (3..7).contains(&y) { 0x102030 } else { 0 }, "{x},{y}"); } }
    }

    #[test]
    fn the_page_is_kept_from_its_second_frame() {
        let mut b = Behind::default();
        assert!(b.ready());
        b.see(&[0xFFFFFF], 1, 1);
        assert!(!b.ready());
        b.see(&[0x808080], 1, 1);
        assert!(b.ready());
        assert_eq!(b.take().unwrap().0, vec![0x202020]);
        assert!(b.ready());
    }
}
