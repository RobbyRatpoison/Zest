//! Emoji in color. egui draws one-color letters only, so each emoji keeps its place in the text with an invisible letter and its picture is painted there afterwards. The pictures
//! are Noto Color Emoji's (`assets/emoji`), so they look the same on every system.
use egui::{text::LayoutJob, Color32, ColorImage, Context, Galley, Pos2, Rect, TextFormat, TextureHandle, TextureOptions, Ui, Vec2};
use std::collections::HashMap;
use std::sync::OnceLock;

static PACK: &[u8] = include_bytes!("../../assets/emoji/emoji.pack");
/// Holds an emoji's place: a private character no font has.
const HOLDER: char = '\u{E0E0}';
const JOINER: char = '\u{200D}';
const AS_PICTURE: char = '\u{FE0F}';

/// The emoji and its picture file. The format is described in assets/emoji/make-pack.py.
fn pictures() -> &'static HashMap<&'static str, &'static [u8]> {
    static MAP: OnceLock<HashMap<&'static str, &'static [u8]>> = OnceLock::new();
    MAP.get_or_init(|| read(PACK).unwrap_or_default())
}
fn read(pack: &'static [u8]) -> Option<HashMap<&'static str, &'static [u8]>> {
    let num = |at: usize| Some(u32::from_le_bytes(pack.get(at..at + 4)?.try_into().ok()?) as usize);
    let (mut at, mut list) = (4, vec![]);
    for _ in 0..num(0)? {
        let n = *pack.get(at)? as usize;
        list.push((std::str::from_utf8(pack.get(at + 1..at + 1 + n)?).ok()?, num(at + 1 + n)?));
        at += 5 + n;
    }
    list.into_iter().map(|(k, len)| { let b = pack.get(at..at + len)?; at += len; Some((k, b)) }).collect()
}

fn is_tone(c: char) -> bool { ('\u{1F3FB}'..='\u{1F3FF}').contains(&c) }
/// Below U+1F000 most symbols that can be emoji (a check mark, ©, ™) are letters unless the text asks for the picture; these are pictures by themselves.
fn picture_by_itself(c: char) -> bool {
    matches!(c as u32, 0x231A..=0x231B | 0x23E9..=0x23EC | 0x23F0 | 0x23F3 | 0x25FD..=0x25FE | 0x2614..=0x2615 | 0x2648..=0x2653 | 0x267F | 0x2693 | 0x26A1 | 0x26AA..=0x26AB | 0x26BD..=0x26BE
        | 0x26C4..=0x26C5 | 0x26CE | 0x26D4 | 0x26EA | 0x26F2..=0x26F3 | 0x26F5 | 0x26FA | 0x26FD | 0x2705 | 0x270A..=0x270B | 0x2728 | 0x274C | 0x274E | 0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797
        | 0x27B0 | 0x27BF | 0x2B1B..=0x2B1C | 0x2B50 | 0x2B55) || c as u32 >= 0x1F000
}

/// The emoji at the start of `t` and how many bytes it takes there: the longest one known (a family is several joined emoji).
fn first(t: &str) -> Option<(&'static str, usize)> {
    let start = t.chars().next()?;
    if start.is_ascii_alphabetic() || start == ' ' { return None; }
    let (mut key, mut best) = (String::new(), None);
    for (i, c) in t.char_indices().take(16) {
        if c != AS_PICTURE && !is_tone(c) { key.push(c); } else if i == 0 { return None; }
        if let Some((k, _)) = pictures().get_key_value(key.as_str()) { best = Some((*k, i + c.len_utf8())); }
    }
    let (k, n) = best?;
    (k.chars().nth(1).is_some() || picture_by_itself(start) || t[..n].contains(AS_PICTURE)).then_some((k, n))
}

/// Text being laid out, with the emoji in it in order.
#[derive(Default)]
pub struct Line { pub job: LayoutJob, found: Vec<&'static str> }
impl Line {
    pub fn add(&mut self, text: &str, format: TextFormat) {
        let hidden = TextFormat { color: Color32::TRANSPARENT, italics: false, ..format.clone() };
        let (mut plain, mut at) = (String::new(), 0);
        while let Some(c) = text[at..].chars().next() {
            if let Some((k, n)) = first(&text[at..]) {
                if !plain.is_empty() { self.job.append(&std::mem::take(&mut plain), 0.0, format.clone()); }
                self.job.append(HOLDER.encode_utf8(&mut [0; 4]), 0.0, hidden.clone());
                self.found.push(k); at += n;
                if text[at..].starts_with(JOINER) { at += JOINER.len_utf8(); }
            } else { if c != HOLDER && c != AS_PICTURE { plain.push(c); } at += c.len_utf8(); }
        }
        if !plain.is_empty() { self.job.append(&plain, 0.0, format); }
    }
    /// Lays the text out as a label and paints it, emoji included.
    pub fn show(self, ui: &mut Ui, sense: egui::Sense) -> egui::Response {
        let (pos, galley, resp) = egui::Label::new(self.job).sense(sense).selectable(false).layout_in_ui(ui);
        if ui.is_rect_visible(resp.rect) { ui.painter().galley(pos, galley.clone(), Color32::WHITE); paint(ui, pos, &galley, &self.found); }
        resp
    }
}

fn paint(ui: &Ui, pos: Pos2, galley: &Galley, found: &[&'static str]) {
    let mut left = found.iter();
    for row in &galley.rows {
        for g in row.glyphs.iter().filter(|g| g.chr == HOLDER) {
            let Some(t) = left.next().and_then(|k| texture(ui.ctx(), k)) else { continue };
            let side = g.advance_width.max(g.font_height * 0.95);
            let middle = pos + row.pos.to_vec2() + Vec2::new(g.pos.x + g.advance_width / 2.0, row.size.y / 2.0);
            ui.painter().image(t.id(), Rect::from_center_size(middle, Vec2::splat(side)), Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
        }
    }
}

fn texture(ctx: &Context, key: &'static str) -> Option<TextureHandle> {
    type Seen = HashMap<&'static str, Option<TextureHandle>>;
    let id = egui::Id::new("zest_emoji");
    if let Some(t) = ctx.data(|d| d.get_temp::<Seen>(id)).and_then(|m| m.get(key).cloned()) { return t; }
    let made = pictures().get(key).and_then(|b| image::load_from_memory(b).ok()).map(|im| {
        let im = im.to_rgba8();
        ctx.load_texture("emoji", ColorImage::from_rgba_unmultiplied([im.width() as usize, im.height() as usize], im.as_raw()), TextureOptions::LINEAR)
    });
    ctx.data_mut(|d| { d.get_temp_mut_or_default::<Seen>(id).insert(key, made.clone()); });
    made
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parts(t: &str) -> (String, Vec<&'static str>) { let mut l = Line::default(); l.add(t, TextFormat::default()); (l.job.text.replace(HOLDER, "_"), l.found) }
    #[test] fn the_pack_reads_whole() {
        assert!(pictures().len() > 1500);
        assert!(pictures().values().all(|b| b.starts_with(b"RIFF")), "every entry points at a picture");
        assert!(image::load_from_memory(pictures()["\u{1F3B6}"]).is_ok());
    }
    #[test] fn emoji_are_found_in_text() {
        assert_eq!(parts("a \u{1F3B6} b"), ("a _ b".into(), vec!["\u{1F3B6}"]));
        assert_eq!(parts("\u{1F44D}\u{1F3FD}!"), ("_!".into(), vec!["\u{1F44D}"]), "a skin tone is the plain one");
        assert_eq!(parts("\u{1F468}\u{200D}\u{1F4BB}"), ("_".into(), vec!["\u{1F468}\u{200D}\u{1F4BB}"]), "joined ones are one picture");
        assert_eq!(parts("\u{1F1E9}\u{1F1EA}"), ("_".into(), vec!["\u{1F1E9}\u{1F1EA}"]), "a flag");
        assert_eq!(parts("1\u{FE0F}\u{20E3} 12"), ("_ 12".into(), vec!["1\u{20E3}"]));
    }
    #[test] fn letters_stay_letters() {
        for t in ["Zest\u{2122} \u{A9} 2026 #1 * 5", "\u{2714} yes", "caf\u{e9} \u{65E5}\u{672C}"] { assert_eq!(parts(t), (t.to_string(), vec![])); }
        assert_eq!(parts("\u{2764}\u{FE0F}").1, ["\u{2764}"], "unless the text asks for the picture");
    }
}
