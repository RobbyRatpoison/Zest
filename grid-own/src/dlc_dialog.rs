//! Which of a game's DLC to download: asked when an install starts and the account owns some, and from the card menu of a game Zest installed. One picker for every store; the store
//! only supplies the list (`LibrarySource::dlc_offers`).
use crate::ui_kit::{self, Kind};
use egui::{Color32, RichText};
use pd_filter::sources::{folder::size, DlcOffer};

pub struct DlcDialog { pub appid: i64, name: String, offers: Vec<DlcOffer>, on: Vec<bool>, /// The game is installed: this only adds DLC to it.
    adding: bool }
pub enum DlcOut { None, Closed, /// The keys picked (may be empty for an install).
    Go(Vec<String>) }

impl DlcDialog {
    /// Everything is picked to begin with: it is what the person owns.
    pub fn new(appid: i64, name: String, offers: Vec<DlcOffer>, adding: bool) -> Self { let on = offers.iter().map(|o| !o.installed).collect(); DlcDialog { appid, name, offers, on, adding } }
    fn picked(&self) -> impl Iterator<Item = &DlcOffer> { self.offers.iter().zip(&self.on).filter(|(o, on)| **on && !o.installed).map(|(o, _)| o) }

    pub fn show(&mut self, ctx: &egui::Context, accent: Color32) -> DlcOut {
        let mut out = DlcOut::None;
        let (n, bytes) = self.picked().fold((0, 0), |(n, b), o| (n + 1, b + o.bytes));
        let free = self.offers.iter().filter(|o| !o.installed).count();
        let (adding, mut all, mut go) = (self.adding, None, false);
        let max_h = ctx.content_rect().height() * 0.5;
        let m = ui_kit::modal_footer(ctx, "dlc_pick", if adding { "Add DLC" } else { "Install with DLC" }, 34.0, |ui, r| {
            ui.label(RichText::new(&self.name).size(0.95 * r).strong().color(ui_kit::TEXT()));
            ui.label(ui_kit::muted(if free == 0 { "All the DLC you own for this game is installed." } else if adding { "Pick the DLC to add. Uninstalling the game removes its DLC too." } else { "You own DLC for this game. Pick what to install with it. Uninstalling the game removes its DLC too." }, 0.85 * r));
            if self.offers.iter().any(|o| o.sign_in) { ui.label(RichText::new("For DLC marked *, the game may ask you to sign in to your account before it turns it on.").size(0.85 * r).color(ui_kit::TEXT())); }
            ui.add_space(0.4 * r);
            if free > 1 {
                ui.horizontal(|ui| {
                    if ui_kit::button(ui, "SELECT ALL", Kind::Plain, accent, r).clicked() { all = Some(true); }
                    if ui_kit::button(ui, "SELECT NONE", Kind::Plain, accent, r).clicked() { all = Some(false); }
                });
                ui.add_space(0.3 * r);
            }
            egui::ScrollArea::vertical().id_salt("dlc_list").max_height(max_h).auto_shrink([false, true]).show(ui, |ui| for (o, on) in self.offers.iter().zip(self.on.iter_mut()) {
                let name = if o.sign_in { format!("* {}", o.name) } else { o.name.clone() };
                ui.horizontal(|ui| {
                    // the size keeps its place on the right, whatever the name's length
                    let w = ui.available_width();
                    ui.scope(|ui| {
                        ui.set_max_width(w - 6.5 * r);
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                        if o.installed { ui.add_enabled(false, egui::Checkbox::new(&mut true, RichText::new(&name).size(0.9 * r))); }
                        else { let c = ui.checkbox(on, RichText::new(&name).size(0.9 * r).color(ui_kit::TEXT())); if c.gained_focus() { c.scroll_to_me(None); } c.on_hover_text(&o.name); }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { ui.add_space(0.8 * r); ui.label(ui_kit::muted(if o.installed { "Installed".to_string() } else { size(o.bytes) }, 0.82 * r)); });
                });
            });
        }, |ui, r| {
            let label = match (adding, n) { (true, 0) => "NOTHING TO ADD".to_string(), (true, _) => format!("ADD {n} DLC ({})", size(bytes)), (false, 0) => "INSTALL WITHOUT DLC".into(), (false, _) => format!("INSTALL WITH {n} DLC (+{})", size(bytes)) };
            ui.add_enabled_ui(!adding || n > 0, |ui| if ui_kit::button(ui, &label, Kind::Primary, accent, r).clicked() { go = true; });
        });
        if let Some(v) = all { self.on.iter_mut().for_each(|o| *o = v); }
        if m.closed { out = DlcOut::Closed; }
        if go { out = DlcOut::Go(self.picked().map(|o| o.key.clone()).collect()); }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn everything_not_installed_is_picked_to_begin_with() {
        let o = |k: &str, installed| DlcOffer { key: k.into(), name: k.into(), bytes: 5_000_000, installed, sign_in: false };
        let mut d = DlcDialog::new(1, "G".into(), vec![o("a", false), o("b", true), o("c", false)], true);
        assert_eq!(d.picked().map(|o| o.key.as_str()).collect::<Vec<_>>(), ["a", "c"]);
        // SELECT ALL never downloads an installed one again
        d.on = vec![true; 3]; assert_eq!(d.picked().count(), 2);
        d.on = vec![false; 3]; assert_eq!(d.picked().count(), 0);
    }
}
