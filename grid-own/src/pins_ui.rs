//! The dialogs of pinned views (`pd_filter::pins`): naming a new pin, a pin's own options, and the list of pins the top bar has no room for.
use crate::ui_kit::{self, Kind};
use pd_filter::pins::Pin;

/// What the top bar, the Library View window or the pad asked for; carried out with the library at hand.
#[derive(Clone, Copy, PartialEq)]
pub enum Want { Open(usize), Options(usize), Overflow, New }

pub enum EditOut { None, Close, Save(String), Update, Move(isize), Remove }

/// `existing`: the pin's place among `count`, or None for one being made.
pub fn edit(ctx: &egui::Context, existing: Option<usize>, count: usize, name: &mut String) -> EditOut {
    let mut out = EditOut::None;
    let title = if existing.is_some() { "Pinned view" } else { "Pin this view" };
    let m = ui_kit::modal(ctx, "pin_edit", title, 26.0, |ui, r| {
        let accent = ui_kit::accent();
        if existing.is_none() { ui.label(ui_kit::muted("Adds a tab to the top bar that brings back this filter, sort, grouping, layout and choice of libraries.", 0.82 * r)); ui.add_space(0.4 * r); }
        ui_kit::field_row(ui, r, |ui| {
            crate::filter_dialog::FilterDialog::input(ui, name, 16.0 * r, r, "Name");
            if ui_kit::button(ui, if existing.is_some() { "RENAME" } else { "PIN" }, Kind::Primary, accent, r).clicked() { out = EditOut::Save(name.clone()); }
        });
        if ui.input(|i| i.key_pressed(egui::Key::Enter)) { out = EditOut::Save(name.clone()); }
        let Some(i) = existing else { return };
        ui.add_space(0.8 * r);
        if ui_kit::settings_row(ui, "Update to current view", r, false).clicked() { out = EditOut::Update; }
        if i > 0 && ui_kit::settings_row(ui, "Move left", r, false).clicked() { out = EditOut::Move(-1); }
        if i + 1 < count && ui_kit::settings_row(ui, "Move right", r, false).clicked() { out = EditOut::Move(1); }
        if ui_kit::settings_row(ui, "Remove pin", r, false).clicked() { out = EditOut::Remove; }
    });
    if m.closed { return EditOut::Close; }
    out
}

/// The pins from `first` on. Returns (closed, what was asked).
pub fn overflow(ctx: &egui::Context, pins: &[Pin], first: usize) -> (bool, Option<Want>) {
    let mut want = None;
    let m = ui_kit::modal(ctx, "pin_more", "Pinned views", 26.0, |ui, r| {
        ui.label(ui_kit::muted("Right-click a view (X on a gamepad) to rename, move or remove it.", 0.8 * r));
        ui.add_space(0.4 * r);
        egui::ScrollArea::vertical().max_height(24.0 * r).show(ui, |ui| {
            for (i, p) in pins.iter().enumerate().skip(first) {
                let b = ui_kit::settings_row(ui, &p.name, r, false);
                if b.clicked() { want = Some(Want::Open(i)); }
                if b.secondary_clicked() || (b.has_focus() && ui.input(|x| x.key_pressed(egui::Key::F2))) { want = Some(Want::Options(i)); }
            }
        });
    });
    (m.closed, want)
}
