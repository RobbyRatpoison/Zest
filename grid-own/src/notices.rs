//! What needs the user's attention, in one place: the dot beside the menu button and every dot that leads from it to the thing itself read this, so they cannot
//! disagree. A new kind of notification is added here and marked along its way.
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Clone, Default, PartialEq)]
pub struct Notices {
    /// A newer Zest was found.
    pub update: bool,
    /// ...and the menu has not been opened since.
    pub update_new: bool,
    /// Stores whose sign-in ended.
    pub signed_out: BTreeSet<String>,
    /// Stores whose last sync failed.
    pub failed: BTreeSet<String>,
    /// A BLAEO sync finished (or failed) behind a closed window and has not been looked at.
    pub blaeo: bool,
}

impl Notices {
    /// The dot on the menu button.
    pub fn any(&self) -> bool { self.update_new || self.stores() || self.blaeo }
    /// Game Sources and its STORES tab.
    pub fn stores(&self) -> bool { !self.signed_out.is_empty() || !self.failed.is_empty() }
    pub fn store(&self, id: &str) -> bool { self.signed_out.contains(id) || self.failed.contains(id) }
}

/// The two lists that are read from files, kept until something changes them.
#[derive(Default)]
pub struct Stored { at: Option<u64>, signed_out: BTreeSet<String>, failed: BTreeSet<String> }

impl Stored {
    /// `known`: is this a store Zest has (one of a plugin that is gone must not keep a dot lit with nothing to click).
    pub fn read(&mut self, dir: &Path, known: &dyn Fn(&str) -> bool) -> (BTreeSet<String>, BTreeSet<String>) {
        let now = pd_filter::status::changes();
        if self.at != Some(now) {
            self.at = Some(now);
            self.signed_out = pd_filter::signins::ended(dir).into_iter().filter(|s| known(s)).collect();
            self.failed = pd_filter::status::failed(dir).into_iter().filter(|s| known(s)).collect();
        }
        (self.signed_out.clone(), self.failed.clone())
    }
}

/// The user signed in to a store or out of it: what was pointed at about it is answered.
pub fn settled(dir: &Path, store: &str) { pd_filter::signins::settled(dir, store); pd_filter::status::dismiss(dir, store); }

fn id() -> egui::Id { egui::Id::new("zest_notices") }
/// Set once a frame; dialogs read it with `get`.
pub fn set(ctx: &egui::Context, n: Notices) { ctx.data_mut(|d| d.insert_temp(id(), n)); }
pub fn get(ctx: &egui::Context) -> Notices { ctx.data(|d| d.get_temp(id())).unwrap_or_default() }

/// The dot itself, in the theme's accent.
pub fn dot(painter: &egui::Painter, center: egui::Pos2, r: f32) { painter.circle_filled(center, (0.27 * r).max(3.0), crate::ui_kit::accent()); }
/// A dot on the top right corner of a button or tab.
pub fn corner(ui: &egui::Ui, rect: egui::Rect) { dot(ui.painter(), rect.right_top() + egui::vec2(-2.0, 2.0), crate::ui_kit::rem(ui.ctx())); }
