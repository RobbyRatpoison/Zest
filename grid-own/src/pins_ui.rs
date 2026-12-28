//! The dialogs of pinned views (`pd_filter::pins`): naming a new pin (or choosing which one it replaces) and a pin's own options.
use crate::ui_kit::{self, Kind};

/// What the top bar, the Library View window or the pad asked for; carried out with the library at hand.
#[derive(Clone, Copy, PartialEq)]
pub enum Want { Open(usize), Options(usize), New }

pub enum EditOut { None, Close, Save(String), Replace(usize, String), Update, Move(isize), Remove }

/// `existing`: the pin's place among `names`, or None for one being made.
pub fn edit(ctx: &egui::Context, existing: Option<usize>, names: &[String], name: &mut String) -> EditOut {
    let count = names.len();
    let full = existing.is_none() && count >= pd_filter::pins::MAX;
    let mut out = EditOut::None;
    let title = if existing.is_some() { "Pinned view" } else { "Pin this view" };
    let m = ui_kit::modal(ctx, "pin_edit", title, 26.0, |ui, r| {
        let accent = ui_kit::accent();
        if existing.is_none() { ui.label(ui_kit::muted("Adds a tab to the top bar that brings back this filter, sort, grouping, layout and choice of libraries.", 0.82 * r)); ui.add_space(0.4 * r); }
        ui_kit::field_row(ui, r, |ui| {
            crate::filter_dialog::FilterDialog::input(ui, name, 16.0 * r, r, "Name");
            if !full && ui_kit::button(ui, if existing.is_some() { "RENAME" } else { "PIN" }, Kind::Primary, accent, r).clicked() { out = EditOut::Save(name.clone()); }
        });
        if full {
            ui.add_space(0.6 * r);
            ui.label(ui_kit::muted(format!("The top bar holds {count} pinned views. Choose the one this replaces."), 0.82 * r));
            for (i, old) in names.iter().enumerate() { if ui_kit::settings_row(ui, &format!("Replace {old}"), r, false).clicked() { out = EditOut::Replace(i, name.clone()); } }
        } else if ui.input(|i| i.key_pressed(egui::Key::Enter)) { out = EditOut::Save(name.clone()); }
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
