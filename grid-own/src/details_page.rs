//! The list view's details page: the selected game's wide art across the top, fading into a dark, blurred copy of itself that also lies behind the list; the title and buttons over
//! it, then the cover with the game's facts beside the store's full description. Wide art and descriptions are fetched for the selected game only, once it has stayed selected for a
//! moment. Text is light on every theme: the picture behind it is always darkened.
use crate::home::{self, EditInfo, HomeData};
use crate::{artstore, theme};
use egui::{Align2, Color32, ColorImage, FontId, Pos2, Rect, RichText, Sense, Stroke, TextureHandle, TextureOptions, Ui, Vec2};
use pd_filter::artclient::Kind;
use pd_filter::descriptions::{self, Block, Span};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{atomic::{AtomicU64, Ordering}, mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};

/// How long a game stays selected before anything is asked of a store: holding Down through the list asks for nothing.
const SETTLE: Duration = Duration::from_millis(300);
/// How long wide art that was not ready takes to fade in.
const FADE: Duration = Duration::from_millis(80);
/// Finished backdrops that are kept: the selected game's, its neighbours' and the last few. One is about 15 MB of graphics memory at 2560 x 1440.
const KEEP: usize = 6;
/// Pictures of one description (a page with more is cut off), and the widest they are kept.
const MAX_IMAGES: usize = 40;
const IMAGE_W: u32 = 900;
/// How many games' wide art is downloaded at a time for the rows on screen, and how much smaller than the page their prepared pictures are (about 1.5 MB each instead of 14).
const FETCHES: usize = 3;
const SMALL: u32 = 3;
const INK: Color32 = Color32::from_rgb(0xe8, 0xea, 0xed);
const DIM: Color32 = Color32::from_rgb(0xa9, 0xb1, 0xba);

pub enum PageOut { None, Play(i64), /// The card menu, at this place.
    More(i64, Pos2), Edit(i64), Open(String) }

enum Msg { /// The look for wide art is over (found or not).
    Hero(i64), Text(i64, Option<String>), Backdrop(Want, Option<ColorImage>), /// A row's small backdrop.
    Small(Want, Option<ColorImage>), Image(i64, String, Option<ColorImage>), /// A clip's file.
    Clip(i64, String, Option<PathBuf>) }
/// What a backdrop is made from. Another one is made when any of it changes.
#[derive(Clone, PartialEq, Debug)]
struct Want { appid: i64, size: (u32, u32), split: u32, art: Option<(PathBuf, SystemTime, bool)> }
type Stores = Arc<std::sync::Mutex<Option<(PathBuf, Arc<pd_filter::sources::Registry>)>>>;
enum Picture { Loading, Ready(TextureHandle), Failed }

pub struct DetailsPage {
    root: PathBuf,
    appid: Option<i64>, since: Instant, info: Option<EditInfo>,
    /// Asked the stores for this selection already.
    asked: bool,
    /// Games whose wide art was looked for since the start: a game without any is not asked about at every click.
    looked: HashSet<i64>, hero_busy: HashSet<i64>,
    /// The games of the list's rows on screen, top to bottom, and since when they are the same ones.
    rows: Vec<i64>, rows_since: Instant,
    /// A small backdrop for each of them: shown at once when its game is chosen, until the full one is there.
    small: HashMap<i64, (Want, TextureHandle)>, small_failed: Vec<Want>, small_busy: bool,
    /// The stores the wide art lookups share. Held while one is asked: a sign-in that renews itself (Epic's changes with every renewal) must not be renewed twice at once.
    stores: Stores,
    blocks: Vec<Block>, text_busy: bool,
    /// The facts to show, in order (Settings > Appearance > List View Details).
    shown: Vec<&'static str>,
    pictures: HashMap<String, Picture>,
    cover: Option<((PathBuf, SystemTime), TextureHandle)>,
    /// What lies behind the page, when it came, and what the same game had there before (another window size, other art): the new one fades in over it.
    backdrop: Option<(Want, Option<TextureHandle>)>, came: Instant, under: Option<TextureHandle>, making: Vec<Want>,
    /// Finished backdrops, the last used first: the games just seen and the ones next to the selected one show without a wait.
    ready: Vec<(Want, Option<TextureHandle>)>,
    /// The selected game's was not ready when it was needed: it fades in when it comes.
    waited: bool,
    clips: crate::clips::Clips,
    /// Tells the picture loader of an earlier selection to stop.
    turn: Arc<AtomicU64>,
    tx: mpsc::Sender<Msg>, rx: mpsc::Receiver<Msg>,
}

fn stamp(p: &Path) -> Option<SystemTime> { std::fs::metadata(p).and_then(|m| m.modified()).ok() }
fn now() -> i64 { SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) }

impl DetailsPage {
    pub fn new(root: &Path) -> DetailsPage {
        let (tx, rx) = mpsc::channel();
        DetailsPage { root: root.to_path_buf(), appid: None, since: Instant::now(), info: None, asked: false, looked: HashSet::new(), hero_busy: HashSet::new(), rows: vec![], rows_since: Instant::now(), small: HashMap::new(), small_failed: vec![], small_busy: false, stores: Default::default(), blocks: vec![], text_busy: false, shown: vec![], pictures: HashMap::new(),
            cover: None, backdrop: None, came: Instant::now(), under: None, making: vec![], ready: vec![], waited: false, clips: crate::clips::Clips::new(root), turn: Default::default(), tx, rx }
    }

    /// Called before each frame of the list view with the selected game: reads its facts again (an edit or a sync shows at once) and starts what is missing.
    pub fn select(&mut self, ctx: &egui::Context, data: &HomeData, appid: Option<i64>) {
        let db = data.db_path();
        if self.appid != appid {
            self.appid = appid; self.since = Instant::now(); self.asked = false; self.text_busy = false;
            // the last game's art goes at once: it must never lie behind another game's name
            self.backdrop = None; self.under = None; self.waited = false; self.clips.clear();
            self.blocks.clear(); self.pictures.clear(); self.turn.fetch_add(1, Ordering::Relaxed);
            if let Some(id) = appid {
                let kept = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok().and_then(|c| descriptions::stored(&c, id, now()));
                if let Some((html, _)) = &kept { self.set_text(ctx, html); }
                self.text_busy = kept.is_none();
            }
        }
        self.info = appid.and_then(|id| data.load_edit(id));
        self.shown = read_facts(data.state_json().get(FACTS_KEY)).into_iter().filter(|f| f.1).map(|f| f.0).collect();
        while let Ok(m) = self.rx.try_recv() { self.take(ctx, m); }
        self.fetch_rows(ctx, &db);
        let (Some(id), Some(info)) = (appid, &self.info) else { return };
        if self.asked { return; }
        let left = SETTLE.saturating_sub(self.since.elapsed());
        if !left.is_zero() { ctx.request_repaint_after(left); return; }
        self.asked = true;
        let game = data.game_ref(id);
        let (platform, platform_id) = game.map(|g| (g.platform, g.platform_id)).unwrap_or_else(|| (info.platform.clone(), String::new()));
        if !artstore::library_file(&self.root, Kind::Hero, id).is_file() && info.art_sources[3] != "none" && self.looked.insert(id) {
            self.fetch(ctx, &db, id);
        }
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || { let html = fetch_text(&db, id, platform, platform_id); let _ = tx.send(Msg::Text(id, html)); ctx.request_repaint(); });
    }

    /// The games of the rows on screen (called while the list is drawn).
    pub fn set_rows(&mut self, ctx: &egui::Context, rows: Vec<i64>) {
        if rows != self.rows { self.rows = rows; self.rows_since = Instant::now(); ctx.request_repaint_after(SETTLE); }
    }
    /// Once the list has stopped moving: looks for the wide art of the games on screen, the ones nearest the selected game first, a few at a time.
    fn fetch_rows(&mut self, ctx: &egui::Context, db: &Path) {
        if self.hero_busy.len() >= FETCHES || self.rows_since.elapsed() < SETTLE { return; }
        let at = self.rows.iter().position(|r| Some(*r) == self.appid).unwrap_or(0);
        let mut next: Vec<(usize, i64)> = self.rows.iter().enumerate().filter(|(_, r)| !self.looked.contains(r)).map(|(i, r)| (i.abs_diff(at), *r)).collect();
        next.sort();
        for (_, id) in next {
            if self.hero_busy.len() >= FETCHES { return; }
            self.looked.insert(id);
            if !artstore::library_file(&self.root, Kind::Hero, id).is_file() { self.fetch(ctx, db, id); }
        }
    }
    fn fetch(&mut self, ctx: &egui::Context, db: &Path, id: i64) {
        self.hero_busy.insert(id);
        let (root, db, stores, tx, ctx) = (self.root.clone(), db.to_path_buf(), self.stores.clone(), self.tx.clone(), ctx.clone());
        std::thread::spawn(move || { fetch_hero(&root, &db, id, &stores); let _ = tx.send(Msg::Hero(id)); ctx.request_repaint(); });
    }

    /// Zest is closing (no destructor runs then): the clips' files go.
    pub fn close(&mut self) { self.clips.clear(); }

    /// Nothing is loading any more (screenshots wait for this).
    pub fn settled(&self) -> bool { self.appid.is_none() || (self.asked && !self.text_busy && self.hero_busy.is_empty() && !self.small_busy && self.making.is_empty() && !self.pictures.values().any(|p| matches!(p, Picture::Loading))) }

    fn take(&mut self, ctx: &egui::Context, m: Msg) {
        match m {
            Msg::Hero(id) => { self.hero_busy.remove(&id); }
            Msg::Text(id, html) if self.appid == Some(id) => { self.text_busy = false; if let Some(h) = html { self.set_text(ctx, &h); } }
            Msg::Backdrop(want, img) => {
                self.making.retain(|w| *w != want);
                self.ready.insert(0, (want, img.map(|i| ctx.load_texture("details_backdrop", i, TextureOptions::LINEAR)))); self.ready.truncate(KEEP);
            }
            Msg::Small(want, img) => {
                self.small_busy = false;
                match img { Some(i) => { let t = ctx.load_texture("details_small", i, TextureOptions::LINEAR); self.small.insert(want.appid, (want, t)); } None => self.small_failed.push(want) }
            }
            Msg::Image(id, url, img) if self.appid == Some(id) => { let p = img.map_or(Picture::Failed, |i| Picture::Ready(ctx.load_texture("details_picture", i, TextureOptions::LINEAR))); self.pictures.insert(url, p); }
            Msg::Clip(id, url, file) => if self.appid == Some(id) { self.clips.arrived(url, file); } else if let Some(f) = file { let _ = std::fs::remove_file(f); },
            _ => {}
        }
    }

    fn set_text(&mut self, ctx: &egui::Context, html: &str) {
        let blocks = descriptions::parse(html);
        if blocks == self.blocks { return; }
        self.blocks = blocks;
        let mut urls: Vec<String> = vec![];
        for b in &self.blocks { if let Block::Image { url, .. } = b { if !self.pictures.contains_key(url) && !urls.contains(url) && urls.len() < MAX_IMAGES { urls.push(url.clone()); } } }
        if urls.is_empty() { return; }
        for u in &urls { self.pictures.insert(u.clone(), Picture::Loading); }
        let Some(id) = self.appid else { return };
        let gifs: Vec<Option<PathBuf>> = urls.iter().map(|u| if u.to_ascii_lowercase().contains(".gif") { self.clips.place() } else { None }).collect();
        let (turn, mine, tx, ctx) = (self.turn.clone(), self.turn.load(Ordering::Relaxed), self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            // a game passed by on the way down the list loads nothing
            std::thread::sleep(SETTLE);
            let http = pd_filter::net::UreqHttp::new();
            for (u, gif) in urls.into_iter().zip(gifs) {
                if turn.load(Ordering::Relaxed) != mine { return; }
                let img = pd_filter::net::Http::get_bytes(&http, &u, &[], Duration::from_secs(15)).ok().filter(|(s, _)| *s == 200).and_then(|(_, b)| {
                    if let Some(to) = gif.filter(|_| moves(&b)) { if std::fs::write(&to, &b).is_ok() { let _ = tx.send(Msg::Clip(id, u.clone(), Some(to))); } }
                    decode(&b)
                });
                let _ = tx.send(Msg::Image(id, u, img)); ctx.request_repaint();
            }
        });
    }

    /// Wide art is being looked for, or will be once the game has stayed selected.
    fn hero_to_come(&self, id: i64) -> bool { self.hero_busy.contains(&id) || (!self.looked.contains(&id) && self.info.as_ref().is_some_and(|i| i.art_sources[3] != "none")) }

    fn want(&self, id: i64, size: (u32, u32), split: u32) -> Want {
        let art = [(Kind::Hero, true), (Kind::Horizontal, false), (Kind::Vertical, false)].into_iter().find_map(|(k, sharp)| { let p = artstore::library_file(&self.root, k, id); stamp(&p).map(|t| (p, t, sharp)) });
        Want { appid: id, size, split, art }
    }
    fn make(&mut self, ctx: &egui::Context, want: Want) {
        self.making.push(want.clone());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || { let img = want.art.as_ref().and_then(|(p, _, sharp)| compose(p, want.size, want.split, *sharp)); let _ = tx.send(Msg::Backdrop(want, img)); ctx.request_repaint(); });
    }
    /// Prepares the small backdrop of the next row that has none, one at a time, and lets go of those of rows no longer on screen.
    fn make_small(&mut self, ctx: &egui::Context, size: (u32, u32), split: u32) {
        if self.small_busy { return; }
        let (size, split) = ((size.0.div_ceil(SMALL), size.1.div_ceil(SMALL)), split / SMALL);
        let rows = &self.rows; self.small.retain(|id, _| rows.contains(id)); self.small_failed.retain(|w| rows.contains(&w.appid));
        for &id in &self.rows {
            let w = self.want(id, size, split);
            // wide art only: a blurred cover is for a game known to have none
            if !w.art.as_ref().is_some_and(|a| a.2 || (self.looked.contains(&id) && !self.hero_busy.contains(&id))) || self.small.get(&id).is_some_and(|(k, _)| *k == w) || self.small_failed.contains(&w) { continue; }
            self.small_busy = true;
            let (tx, ctx) = (self.tx.clone(), ctx.clone());
            std::thread::spawn(move || { let img = w.art.as_ref().and_then(|(p, _, sharp)| compose(p, w.size, w.split, *sharp)); let _ = tx.send(Msg::Small(w, img)); ctx.request_repaint(); });
            return;
        }
    }
    /// The list is not on screen: the kept backdrops give their memory back.
    pub fn rest(&mut self) { if !self.ready.is_empty() || self.backdrop.is_some() || !self.small.is_empty() { self.ready.clear(); self.small.clear(); self.backdrop = None; self.under = None; self.waited = false; } }

    /// The picture behind the whole view. `split`: where the details start (the list's side shows only the blur). `near`: the games next to the selected one, made ready ahead of time.
    pub fn paint_backdrop(&mut self, ui: &Ui, area: Rect, split: f32, near: &[i64]) {
        let Some(id) = self.appid else { return };
        let ppp = ui.ctx().pixels_per_point();
        let size = ((area.width() * ppp).round().max(1.0) as u32, (area.height() * ppp).round().max(1.0) as u32); let split = ((split - area.min.x) * ppp).round().max(0.0) as u32;
        let want = self.want(id, size, split);
        // a blurred cover is for a game without wide art, not for the wait: it would show for a moment and be replaced
        let wait = !want.art.as_ref().is_some_and(|a| a.2) && self.hero_to_come(id);
        let shown = self.backdrop.as_ref().is_some_and(|(w, _)| *w == want);
        if !wait && !shown {
            if let Some(i) = self.ready.iter().position(|(w, _)| *w == want) {
                let b = self.ready.remove(i); self.ready.insert(0, b.clone());
                if let Some(old) = self.backdrop.take().and_then(|b| b.1) { self.under = Some(old); } self.backdrop = Some(b);
                self.came = Instant::now(); if !self.waited { self.came = self.came.checked_sub(FADE).unwrap_or(self.came); }
                self.waited = false;
            } else {
                self.waited = true;
                if self.under.is_none() && self.backdrop.is_none() { self.under = self.small.get(&id).filter(|(w, _)| w.art == want.art).map(|(_, t)| t.clone()); }
                self.ready.retain(|(w, _)| w.size == size && w.split == split);
                // a few at once: the selected game does not wait for one that was passed by, but a held key does not start one per game
                if !self.making.contains(&want) && self.making.len() < 3 { self.make(ui.ctx(), want); }
            }
        } else if self.making.is_empty() {
            for &n in near {
                let w = self.want(n, size, split);
                if (w.art.as_ref().is_some_and(|a| a.2) || self.looked.contains(&n)) && !self.ready.iter().any(|(k, _)| *k == w) { self.make(ui.ctx(), w); }
            }
        }
        // after the selected game and its neighbours
        if self.making.is_empty() { self.make_small(ui.ctx(), size, split); }
        let t = (self.came.elapsed().as_secs_f32() / FADE.as_secs_f32()).min(1.0);
        let new = self.backdrop.as_ref().and_then(|b| b.1.as_ref());
        let whole = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        if t >= 1.0 && new.is_some() { self.under = None; } else { ui.painter().rect_filled(area, 0, Color32::from_black_alpha(190)); }
        if let Some(u) = &self.under { ui.painter().image(u.id(), area, whole, Color32::WHITE); }
        if let Some(n) = new { ui.painter().image(n.id(), area, whole, Color32::from_white_alpha((t * 255.0) as u8)); if t < 1.0 { ui.ctx().request_repaint(); } }
    }

    /// `stick`: pixels the right stick scrolls this frame (down positive). `run`: clips play (not while Zest is in the background).
    pub fn show(&mut self, ui: &mut Ui, area: Rect, r: f32, accent: Color32, stick: f32, run: bool) -> PageOut {
        let mut out = PageOut::None;
        let mut ui = ui.new_child(egui::UiBuilder::new().max_rect(area));
        let (Some(id), Some(info)) = (self.appid, self.info.clone()) else { ui.label(RichText::new("Select a game from the list").size(r).color(DIM)); return out };
        // room for wide art that is still to be looked for too: the page does not jump when it arrives
        let sharp = self.hero_to_come(id) || artstore::library_file(&self.root, Kind::Hero, id).is_file();
        let top = if sharp { area.height() * 0.46 } else { 3.0 * r };
        let width = (area.width() - 4.0 * r).min(64.0 * r).max(20.0 * r);
        let left = ((area.width() - width) / 2.0).max(0.0);
        let shade = ui.painter().add(egui::Shape::Noop);
        let scroll = egui::ScrollArea::vertical().id_salt(("details_page", id)).auto_shrink([false, false]).show(&mut ui, |ui| {
            if stick != 0.0 { ui.scroll_with_delta_animation(Vec2::new(0.0, -stick), egui::style::ScrollAnimation::none()); }
            ui.add_space(top);
            ui.horizontal_top(|ui| {
                ui.add_space(left);
                ui.vertical(|ui| {
                    ui.set_width(width);
                    ui.spacing_mut().item_spacing = Vec2::new(0.6 * r, 0.6 * r);
                    self.head(ui, id, &info, width, r, accent, &mut out);
                    ui.add_space(0.2 * r);
                    let side = (width * 0.33).clamp(12.0 * r, 20.0 * r);
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 1.4 * r;
                        ui.vertical(|ui| { ui.set_width(side); self.facts(ui, id, &info, side, r); });
                        let w = width - side - 1.4 * r;
                        ui.vertical(|ui| { ui.set_width(w); if let Some(u) = self.text(ui, id, &info, w, r, accent, run) { out = PageOut::Open(u); } });
                    });
                    ui.add_space(3.0 * r);
                });
            });
        });
        // the picture stays put while the page scrolls over it, so it darkens for the text that arrives on top
        if sharp {
            let dark = (scroll.state.offset.y / (area.height() * 0.4)).clamp(0.0, 1.0);
            if dark > 0.0 { ui.painter().set(shade, egui::Shape::rect_filled(area, 0, Color32::from_black_alpha((dark * 165.0) as u8))); }
        }
        out
    }

    fn head(&self, ui: &mut Ui, id: i64, info: &EditInfo, width: f32, r: f32, accent: Color32, out: &mut PageOut) {
        let font = FontId::proportional(2.1 * r);
        let (g, dark) = (ui.painter().layout(info.fields.name.clone(), font.clone(), Color32::WHITE, width), ui.painter().layout(info.fields.name.clone(), font, Color32::from_black_alpha(200), width));
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, g.size().y), Sense::hover());
        ui.painter().galley(rect.min + Vec2::splat(0.12 * r), dark, Color32::BLACK);
        ui.painter().galley(rect.min, g, Color32::WHITE);
        ui.horizontal(|ui| {
            if button(ui, if info.fields.installed { "PLAY" } else { "INSTALL" }, 10.0 * r, r, Some(accent)).clicked() { *out = PageOut::Play(id); }
            let more = button(ui, "MORE", 10.0 * r, r, None);
            if more.clicked() { *out = PageOut::More(id, more.rect.left_bottom() + Vec2::new(0.0, 4.0)); }
            if button(ui, "\u{270E}", 2.7 * r, r, None).on_hover_text("Edit game").clicked() { *out = PageOut::Edit(id); }
        });
    }

    fn facts(&mut self, ui: &mut Ui, id: i64, info: &EditInfo, w: f32, r: f32) {
        if let Some((p, t)) = [Kind::Horizontal, Kind::Vertical].into_iter().find_map(|k| { let p = artstore::library_file(&self.root, k, id); stamp(&p).map(|t| (p, t)) }) {
            let key = (p, t);
            if self.cover.as_ref().map_or(true, |c| c.0 != key) {
                self.cover = image::open(&key.0).ok().map(|im| { let im = im.thumbnail(800, 800).to_rgb8(); (key.clone(), ui.ctx().load_texture("details_cover", color_image(&im), TextureOptions::LINEAR)) });
            }
            if let Some((_, t)) = &self.cover {
                let s = t.size_vec2(); let k = (w / s.x).min(1.5 * w / s.y);
                let (rect, _) = ui.allocate_exact_size(s * k, Sense::hover());
                ui.painter().image(t.id(), rect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
            }
        }
        ui.spacing_mut().item_spacing.y = 0.45 * r;
        let label_w = 0.42 * w;
        for (k, v, ink) in fact_rows(info, &self.shown) {
            let value = ui.painter().layout(v, FontId::proportional(0.88 * r), ink, w - label_w - 0.6 * r);
            let label = ui.painter().layout_no_wrap(k.to_string(), FontId::proportional(0.88 * r), DIM);
            let (rect, _) = ui.allocate_exact_size(Vec2::new(w, value.size().y.max(label.size().y)), Sense::hover());
            ui.painter().galley(Pos2::new(rect.min.x + label_w - label.size().x, rect.min.y), label, DIM);
            ui.painter().galley(Pos2::new(rect.min.x + label_w + 0.6 * r, rect.min.y), value, ink);
        }
    }

    /// The description. Returns the link that was clicked.
    fn text(&mut self, ui: &mut Ui, id: i64, info: &EditInfo, w: f32, r: f32, accent: Color32, run: bool) -> Option<String> {
        let mut open = None;
        ui.spacing_mut().item_spacing.y = 0.7 * r;
        // some pages are nothing but pictures: the short text leads, so there is always something to read
        let no_text = !self.blocks.iter().any(|b| matches!(b, Block::Text { .. }));
        if no_text && !self.blocks.is_empty() && !info.fields.description.is_empty() { plain(ui, &info.fields.description, 0.95 * r, INK); }
        if self.blocks.is_empty() {
            // the store has none, or it is on its way: the short one Zest keeps
            let t = if !info.fields.description.is_empty() { info.fields.description.as_str() } else if self.text_busy { "Loading the description\u{2026}" } else { "No description." };
            plain(ui, t, 0.95 * r, if info.fields.description.is_empty() { DIM } else { INK });
            return None;
        }
        // taken out while they are drawn: the clips among them change as they play
        let blocks = std::mem::take(&mut self.blocks);
        for (i, b) in blocks.iter().enumerate() {
            match b {
                Block::Text { spans, heading, bullet } => {
                    let size = match heading { 0 => 0.95, 1 => 1.5, 2 => 1.3, _ => 1.1 } * r;
                    if *heading > 0 && i > 0 { ui.add_space(0.4 * r); }
                    let indent = bullet.as_ref().map_or(0.0, |(d, _)| 1.4 * r * *d as f32);
                    if let Some((_, mark)) = bullet {
                        let g = ui.painter().layout_no_wrap(mark.clone(), FontId::proportional(size), INK);
                        ui.painter().galley(ui.cursor().min + Vec2::new(indent - g.size().x - 0.4 * r, 0.0), g, INK);
                    }
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(indent);
                        ui.vertical(|ui| { ui.set_width(w - indent); if let Some(u) = paragraph(ui, spans, size, *heading > 0, if *heading > 0 { Color32::WHITE } else { INK }, accent) { open = Some(u); } });
                    });
                }
                Block::Image { url, size, link, clip } => {
                    let shape = match self.pictures.get(url) { Some(Picture::Ready(t)) => Some(t.size_vec2()), Some(Picture::Loading) => size.map(|(a, b)| Vec2::new(a as f32, b as f32)), _ => None };
                    let Some(mut s) = shape else { continue };
                    // the store's own size says how large it is meant to be; the file may be twice that
                    if let Some((a, _)) = size { s *= *a as f32 / s.x; }
                    let s = s * (w / s.x).min(1.0);
                    let (rect, resp) = ui.allocate_exact_size(s, if link.is_some() { Sense::click() } else { Sense::hover() });
                    let mut moving = None;
                    let key = clip.as_ref().unwrap_or(url);
                    if ui.is_rect_visible(rect) {
                        if let Some(c) = clip { if !self.clips.knows(c) { self.clips.asked(c); if let Some(to) = self.clips.place() { fetch_clip(id, c.clone(), to, self.tx.clone(), ui.ctx().clone()); } } }
                        let ppp = ui.ctx().pixels_per_point();
                        moving = self.clips.picture(ui.ctx(), key, [(rect.width() * ppp).round().max(1.0) as usize, (rect.height() * ppp).round().max(1.0) as usize], run);
                    }
                    if let Some(t) = moving { ui.painter().image(t.id(), rect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE); }
                    else { match self.pictures.get(url) { Some(Picture::Ready(t)) => { ui.painter().image(t.id(), rect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE); } _ => { ui.painter().rect_filled(rect, 4, Color32::from_white_alpha(10)); } } }
                    if let Some(u) = link { let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(u); if resp.clicked() { open = Some(u.clone()); } }
                }
            }
        }
        self.blocks = blocks;
        self.clips.end_frame();
        open
    }
}

fn plain(ui: &mut Ui, text: &str, size: f32, ink: Color32) { paragraph(ui, &[Span { text: text.to_string(), ..Default::default() }], size, false, ink, ink); }

/// One paragraph. Without links it is a single label; with them, its pieces follow each other on the line so each link is a control of its own.
fn paragraph(ui: &mut Ui, spans: &[Span], size: f32, heading: bool, ink: Color32, accent: Color32) -> Option<String> {
    let font = |s: &Span| if s.bold || heading { theme::bold(size) } else { FontId::proportional(size) };
    if spans.iter().all(|s| s.link.is_none()) {
        let mut line = crate::emoji::Line::default();
        for s in spans { line.add(&s.text, egui::TextFormat { font_id: font(s), color: ink, italics: s.italic, ..Default::default() }); }
        line.show(ui, Sense::hover());
        return None;
    }
    let mut open = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        for s in spans {
            let color = if s.link.is_some() { accent } else { ink };
            let mut line = crate::emoji::Line::default();
            line.add(&s.text, egui::TextFormat { font_id: font(s), color, italics: s.italic, underline: if s.link.is_some() { Stroke::new(1.0_f32, color) } else { Stroke::NONE }, ..Default::default() });
            match &s.link {
                Some(u) => { let resp = line.show(ui, Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(u); if resp.clicked() { open = Some(u.clone()); } }
                None => { line.show(ui, Sense::hover()); }
            }
        }
    });
    open
}

/// A see-through button that stays readable over any picture. `main`: filled with this color when hovered (the game's own action).
fn button(ui: &mut Ui, text: &str, w: f32, r: f32, main: Option<Color32>) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 2.7 * r), Sense::click());
    let hot = resp.hovered() || resp.has_focus();
    let (fill, ink) = match (hot, main) { (true, Some(a)) => (a, crate::ui_kit::ON_ACCENT()), (true, None) => (Color32::from_white_alpha(45), Color32::WHITE), _ => (Color32::from_black_alpha(120), Color32::WHITE) };
    ui.painter().rect(rect, (0.2 * r) as u8, fill, Stroke::new(1.0_f32, if main.is_some() && !hot { main.unwrap() } else { Color32::from_white_alpha(110) }), egui::StrokeKind::Inside);
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, theme::bold(0.95 * r), ink);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// What is shown beside the cover, in order; a fact that is not known is left out.
/// The facts beside the description: key, name, shown unless the user says otherwise; in the order they start out in.
pub const FACTS: &[(&str, &str, bool)] = &[
    ("playtime", "Time played", true), ("last_played", "Last played", true), ("status", "Status", true), ("date_added", "Date added", true), ("release_date", "Released", true), ("library", "Library", true),
    ("community_score", "Community score", true), ("critic_score", "Critic score", true), ("achievements", "Achievements", true), ("hltb", "HowLongToBeat", true),
    ("developer", "Developer", true), ("publisher", "Publisher", true), ("genres", "Genres", true), ("tags", "Tags", false), ("protondb", "ProtonDB", false),
];
/// The setting in `state.json`: every fact in the user's order, `[{"key", "on"}]`.
pub const FACTS_KEY: &str = "list_details_facts";
pub fn fact_name(key: &str) -> &'static str { FACTS.iter().find(|f| f.0 == key).map_or("", |f| f.1) }
/// The saved setting made whole: unknown and repeated keys are left out, facts it does not know yet come last as they start out.
pub fn read_facts(v: Option<&serde_json::Value>) -> Vec<(&'static str, bool)> {
    let mut out: Vec<(&'static str, bool)> = vec![];
    for e in v.and_then(|v| v.as_array()).into_iter().flatten() {
        let Some(f) = FACTS.iter().find(|f| Some(f.0) == e.get("key").and_then(|k| k.as_str())) else { continue };
        if !out.iter().any(|o| o.0 == f.0) { out.push((f.0, e.get("on").and_then(|b| b.as_bool()).unwrap_or(f.2))); }
    }
    for f in FACTS { if !out.iter().any(|o| o.0 == f.0) { out.push((f.0, f.2)); } }
    out
}
pub fn facts_json(facts: &[(&'static str, bool)]) -> serde_json::Value { facts.iter().map(|(k, on)| serde_json::json!({ "key": k, "on": on })).collect() }

/// The chosen facts, in order; one the game does not have is left out.
fn fact_rows(info: &EditInfo, shown: &[&'static str]) -> Vec<(&'static str, String, Color32)> {
    let f = &info.fields;
    let commas = |s: &str| s.split(',').map(str::trim).filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", ");
    let score = |s: &str| s.parse::<f64>().ok().map(|v| (format!("{}", v.round()), if v >= 75.0 { Color32::from_rgb(0x7c, 0xe0, 0x8a) } else if v >= 50.0 { Color32::from_rgb(0xf0, 0xe0, 0x82) } else { Color32::from_rgb(0xf0, 0x8a, 0x7a) }));
    let ink = |s: String| (s, INK);
    shown.iter().filter_map(|k| {
        let (text, color) = match *k {
            "playtime" => { let mins: f64 = f.playtime_mins.parse().unwrap_or(0.0); ink(if mins > 0.0 { home::fmt_hours(mins) } else { "Not played".into() }) }
            "last_played" => ink(home::tip_date(&f.last_played).unwrap_or_else(|| "Never".into())),
            "status" => ink(f.completion_status.clone()),
            "date_added" => ink(home::tip_date(&f.date_added)?),
            "release_date" => ink(home::tip_date(&f.release_date)?),
            "library" => ink(home::platform_label(&info.platform)),
            "community_score" => score(&f.review_percentage)?,
            "critic_score" => score(&f.metacritic_score)?,
            "achievements" => { let (n, all) = (f.unlocked.parse::<i64>().ok()?, f.total_ach.parse::<i64>().ok()?); if all <= 0 { return None; } ink(format!("{n} of {all}")) }
            "hltb" => ink(info.hltb.replace(" \u{b7} ", "\n")),
            "developer" => ink(commas(&f.developers)),
            "publisher" => ink(commas(&f.publishers)),
            "genres" => ink(f.genres.join(", ")),
            "tags" => ink(f.tags.join(", ")),
            "protondb" => { let mut c = info.protondb.chars(); ink(c.next().map(|a| a.to_uppercase().chain(c).collect()).unwrap_or_default()) }
            _ => return None,
        };
        (!text.is_empty() || *k == "status").then(|| (fact_name(k), text, color))
    }).collect()
}

/// Looks for the game's wide art and keeps it. A cover's rules (shape, order setting) do not apply to it. Not for a game whose wide art the player cleared.
fn fetch_hero(root: &Path, db: &Path, appid: i64, stores: &Stores) {
    let row = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).and_then(|c| c.query_row("SELECT COALESCE(name,''), COALESCE(hero_art_source,'') FROM games WHERE appid = ?", [appid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))));
    let Ok((name, source)) = row else { return };
    if source == "none" { return; }
    let art = |sources| pd_filter::artclient::Art::new(Arc::new(pd_filter::net::UreqHttp::new()), Arc::new(artstore::FsStore { root: root.to_path_buf(), db: db.to_path_buf(), stage: false }), Arc::new(artstore::DbHooks::new(db.to_path_buf(), sources)), pd_filter::account::sgdb_key(root));
    let mut tag = "missing".to_string();
    for from in crate::sync::hero_order() {
        let one = std::slice::from_ref(&from);
        tag = if from == "store" {
            if appid > 0 { continue; }
            let mut held = stores.lock().unwrap_or_else(|e| e.into_inner());
            if held.as_ref().is_none_or(|(d, _)| d != db) { *held = Some((db.to_path_buf(), Arc::new(pd_filter::sources::Registry::builtin_with(root, db)))); }
            art(held.as_ref().map(|h| h.1.clone())).download_art(Kind::Hero, appid, None, "auto", Some(one), false, None, None, "")
        } else {
            let a = art(None);
            let sgdb = if from == "sgdb" && appid < 0 && !name.is_empty() { a.sgdb_search_game_id(&name) } else { None };
            a.download_art(Kind::Hero, appid, None, "auto", Some(one), false, sgdb, None, "")
        };
        if tag != "missing" { break; }
    }
    pd_filter::net::log(&format!("wide art for {appid}: {tag}"));
    if tag == "missing" { return; }
    if let Ok(c) = rusqlite::Connection::open(db) {
        let _ = c.busy_timeout(Duration::from_secs(10));
        let _ = c.execute("UPDATE games SET hero_art_source = ?1 WHERE appid = ?2", rusqlite::params![tag, appid]);
    }
}

/// The store's description when the kept one is missing or old. None: keep what is shown.
fn fetch_text(db: &Path, appid: i64, platform: String, platform_id: String) -> Option<String> {
    let c = rusqlite::Connection::open(db).ok()?;
    let _ = c.busy_timeout(Duration::from_secs(10));
    let kept = descriptions::stored(&c, appid, now());
    if kept.as_ref().is_some_and(|(_, fresh)| *fresh) { return None; }
    let steam = pd_filter::artclient::Hooks::steam_copy_of(&artstore::DbHooks::new(db.to_path_buf(), None), appid).map(|s| s.0);
    match descriptions::fetch(&pd_filter::net::UreqHttp::new(), &descriptions::Game { appid, platform, platform_id, steam }) {
        // a store that lost its text (a delisted game) does not take away what was kept
        Ok(h) if h.is_empty() && kept.as_ref().is_some_and(|k| !k.0.is_empty()) => None,
        Ok(h) => { if let Err(e) = descriptions::store(&c, appid, &h, now()) { pd_filter::net::log(&format!("description for {appid} not kept: {e}")); } Some(h) }
        Err(e) => { pd_filter::net::log(&format!("description for {appid}: {e}")); None }
    }
}

fn fetch_clip(id: i64, url: String, to: PathBuf, tx: mpsc::Sender<Msg>, ctx: egui::Context) {
    std::thread::spawn(move || {
        let got = pd_filter::net::Http::get_bytes(&pd_filter::net::UreqHttp::new(), &url, &[], Duration::from_secs(60)).ok().filter(|(s, b)| *s == 200 && b.len() <= crate::clips::MAX_BYTES);
        let file = got.and_then(|(_, b)| std::fs::write(&to, b).ok()).map(|_| to);
        let _ = tx.send(Msg::Clip(id, url, file)); ctx.request_repaint();
    });
}

/// A GIF with more than one picture.
fn moves(b: &[u8]) -> bool {
    use image::AnimationDecoder;
    b.starts_with(b"GIF8") && image::codecs::gif::GifDecoder::new(std::io::Cursor::new(b)).is_ok_and(|d| d.into_frames().take(2).filter(|f| f.is_ok()).count() == 2)
}

fn color_image(im: &image::RgbImage) -> ColorImage { ColorImage::from_rgb([im.width() as usize, im.height() as usize], im.as_raw()) }

fn decode(bytes: &[u8]) -> Option<ColorImage> {
    let im = if crate::avif::is_avif(bytes) { image::DynamicImage::ImageRgba8(crate::avif::decode(bytes)?) } else { image::load_from_memory(bytes).ok()? };
    let im = if im.width() > IMAGE_W { im.resize(IMAGE_W, u32::MAX, image::imageops::FilterType::Triangle) } else { im };
    let im = im.to_rgba8();
    Some(ColorImage::from_rgba_unmultiplied([im.width() as usize, im.height() as usize], im.as_raw()))
}

fn luma(p: &image::Rgb<u8>) -> f32 { p.0[0] as f32 * 0.3 + p.0[1] as f32 * 0.59 + p.0[2] as f32 * 0.11 }

/// The finished backdrop: the picture blurred and dark over the whole view and, when it is wide art (`sharp`), as it is from `split` to the right edge, fading out at its bottom.
pub(crate) fn compose(path: &Path, (w, h): (u32, u32), split: u32, sharp: bool) -> Option<ColorImage> {
    // cut to the shape asked for, around the middle
    let fit = |im: &image::RgbImage, w: u32, h: u32| image::RgbImage::from_raw(w, h, theme::scale_cover(im, w as usize, h as usize).iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect());
    let src = image::open(path).ok()?.to_rgb8();
    let small = fit(&src, 96, (96 * h / w.max(1)).max(1))?;
    let mut soft = image::imageops::blur(&small, 2.5);
    // dark and half as colorful, and darker still the brighter the picture is: the text over it is always light
    let mean = small.pixels().map(luma).sum::<f32>() / (small.width() * small.height()).max(1) as f32;
    let k = (46.0 / mean.max(1.0)).min(0.34);
    for p in soft.pixels_mut() { let l = luma(p); for c in &mut p.0 { *c = ((l + (*c as f32 - l) * 0.55) * k) as u8; } }
    let mut out = fit(&soft, w, h)?;
    if sharp && split < w {
        let dw = w - split;
        // as tall as the art is at this width, but always about two thirds of the page
        let hh = ((dw as f32 * src.height() as f32 / src.width() as f32) as u32).clamp(h * 58 / 100, h * 80 / 100).max(1);
        let top = fit(&src, dw, hh)?;
        for (y, row) in top.rows().enumerate() {
            let t = ((y as f32 / hh as f32 - 0.45) / 0.55).clamp(0.0, 1.0);
            let a = 1.0 - t * t * (3.0 - 2.0 * t);
            let light = a * (1.0 - 0.35 * t);
            for (x, p) in row.enumerate() {
                let o = out.get_pixel_mut(split + x as u32, y as u32);
                for i in 0..3 { o.0[i] = (p.0[i] as f32 * light + o.0[i] as f32 * (1.0 - a)) as u8; }
            }
        }
    }
    Some(color_image(&out))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn the_next_game_is_ready_before_it_is_chosen() {
        let root = std::env::temp_dir().join(format!("zest_details_near_{}", std::process::id()));
        for id in 1..=9 { let p = artstore::library_file(&root, Kind::Hero, id); std::fs::create_dir_all(p.parent().unwrap()).unwrap(); image::RgbImage::from_pixel(192, 62, image::Rgb([200, 200, 200])).save(&p).unwrap(); }
        let ctx = egui::Context::default(); let mut d = DetailsPage::new(&root);
        let mut frame = |d: &mut DetailsPage, near: &[i64]| { while let Ok(m) = d.rx.try_recv() { d.take(&ctx, m); }
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| d.paint_backdrop(ui, Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 200.0)), 80.0, near)); };
        let pick = |d: &mut DetailsPage, id| { d.appid = Some(id); d.backdrop = None; d.under = None; d.waited = false; };
        let until = |d: &mut DetailsPage, f: &mut dyn FnMut(&mut DetailsPage), ok: &dyn Fn(&DetailsPage) -> bool| { for _ in 0..500 { f(d); if ok(d) { return; } std::thread::sleep(Duration::from_millis(10)); } panic!("not in time"); };
        pick(&mut d, 1); until(&mut d, &mut |d| frame(d, &[2]), &|d| d.backdrop.is_some() && d.ready.len() == 2 && d.making.is_empty());
        // the neighbour shows in the very first frame, without a fade
        pick(&mut d, 2); frame(&mut d, &[]); assert!(d.backdrop.as_ref().is_some_and(|b| b.0.appid == 2 && b.1.is_some()) && d.came.elapsed() >= FADE);
        // and so does the one before
        pick(&mut d, 1); frame(&mut d, &[]); assert!(d.backdrop.is_some());
        // only a few are kept
        for id in 3..=9 { pick(&mut d, id); until(&mut d, &mut |d| frame(d, &[]), &|d| d.backdrop.is_some()); }
        assert_eq!(d.ready.len(), KEEP); d.rest(); assert!(d.ready.is_empty() && d.backdrop.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test] fn a_row_on_screen_has_a_small_picture_ready_and_it_gives_way_to_the_full_one() {
        let root = std::env::temp_dir().join(format!("zest_details_rows_{}", std::process::id()));
        for id in 1..=9 { let p = artstore::library_file(&root, Kind::Hero, id); std::fs::create_dir_all(p.parent().unwrap()).unwrap(); image::RgbImage::from_pixel(192, 62, image::Rgb([200, 200, 200])).save(&p).unwrap(); }
        let ctx = egui::Context::default(); let mut d = DetailsPage::new(&root);
        let frame = |d: &mut DetailsPage| { while let Ok(m) = d.rx.try_recv() { d.take(&ctx, m); }
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| d.paint_backdrop(ui, Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 200.0)), 80.0, &[])); };
        d.appid = Some(1); d.set_rows(&ctx, (1..=8).collect());
        for _ in 0..500 { frame(&mut d); if d.small.len() == 8 { break; } std::thread::sleep(Duration::from_millis(10)); }
        assert_eq!(d.small.len(), 8); assert!(d.small.values().all(|s| s.0.size == (100, 67)));
        // chosen with a click, far from the last one: its small picture is there in the first frame
        d.appid = Some(7); d.backdrop = None; d.under = None; frame(&mut d);
        assert!(d.backdrop.is_none() && d.under.as_ref().is_some_and(|t| t.id() == d.small[&7].1.id()));
        // the full one fades in over it
        for _ in 0..500 { frame(&mut d); if d.backdrop.is_some() { break; } std::thread::sleep(Duration::from_millis(5)); }
        assert!(d.backdrop.as_ref().is_some_and(|b| b.0.appid == 7) && d.under.is_some());
        // rows scrolled away give theirs back
        d.set_rows(&ctx, vec![7, 9]);
        for _ in 0..500 { frame(&mut d); if d.small.len() == 2 && d.small.contains_key(&9) { break; } std::thread::sleep(Duration::from_millis(10)); }
        assert!(d.small.len() == 2 && d.small.contains_key(&9));
        d.rest(); assert!(d.small.is_empty()); let _ = std::fs::remove_dir_all(&root);
    }
    #[test] fn the_facts_come_in_the_chosen_order_and_new_ones_are_added_to_an_old_setting() {
        let start = read_facts(None);
        assert_eq!(start.iter().filter(|f| f.1).count(), 13); assert_eq!(start[0].0, "playtime"); assert_eq!(read_facts(Some(&facts_json(&start))), start);
        let saved = serde_json::json!([{ "key": "genres", "on": true }, { "key": "gone", "on": true }, { "key": "playtime", "on": false }, { "key": "genres", "on": false }]);
        let got = read_facts(Some(&saved));
        assert_eq!(got.len(), FACTS.len()); assert_eq!(got[..3], [("genres", true), ("playtime", false), ("last_played", true)]);
        let mut info = EditInfo { platform: "steam".into(), protondb: "gold".into(), ..Default::default() }; info.fields.genres = vec!["RPG".into(), "Action".into()];
        let rows: Vec<(&str, String)> = fact_rows(&info, &["protondb", "genres", "developer", "library"]).into_iter().map(|r| (r.0, r.1)).collect();
        assert_eq!(rows, [("ProtonDB", "Gold".to_string()), ("Genres", "RPG, Action".to_string()), ("Library", "Steam".to_string())]);
    }
    /// How long real wide art takes: `ZEST_HEROES` = a folder of them. Run with an optimised profile.
    #[test] #[ignore] fn time_real_wide_art() {
        for e in std::fs::read_dir(std::env::var("ZEST_HEROES").unwrap()).unwrap().flatten().take(12) {
            let t = Instant::now(); let im = image::open(e.path()).unwrap().to_rgb8(); let a = t.elapsed(); let t = Instant::now();
            compose(&e.path(), (2560, 1340), 530, true).unwrap(); println!("{}x{}: decode {a:?}, all {:?}", im.width(), im.height(), t.elapsed());
        }
    }
    #[test] fn the_backdrop_is_sharp_beside_the_list_and_fades_into_the_blur() {
        let p = std::env::temp_dir().join(format!("zest_backdrop_{}.png", std::process::id()));
        image::RgbImage::from_pixel(384, 124, image::Rgb([200, 200, 200])).save(&p).unwrap();
        let at = |im: &ColorImage, x: usize, y: usize| im.pixels[y * im.size[0] + x].r();
        let im = compose(&p, (400, 200), 100, true).unwrap();
        assert_eq!(im.size, [400, 200]);
        assert!((44..=47).contains(&at(&im, 10, 5)), "behind the list: dark"); assert_eq!(at(&im, 300, 5), 200, "the art as it is");
        assert!(at(&im, 300, 90) < 200 && at(&im, 300, 90) > 47, "on its way out"); assert!((44..=47).contains(&at(&im, 300, 195)));
        assert!((44..=47).contains(&at(&compose(&p, (400, 200), 100, false).unwrap(), 300, 5)), "a cover is only ever blurred");
        assert!(compose(&p, (80, 200), 100, true).is_some(), "a window narrower than the list");
        let _ = std::fs::remove_file(&p);
        assert!(compose(&p, (400, 200), 100, true).is_none());
    }
}
