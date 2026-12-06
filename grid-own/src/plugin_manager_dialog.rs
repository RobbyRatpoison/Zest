//! Plugins: where the plugins folder is and what Zest found in it. A plugin is not only a game source (it could be a metadata source or anything else
//! the protocol grows to cover), so this is its own window under Library Tools. A plugin that supplies games also gets a card under Game Sources > STORES.
use crate::ui_kit::{self, Kind};

pub struct PluginManager {
    pub folder: String,
    pub runner: String,
    /// Zest plugins found: (name, version, platform).
    pub installed: Vec<(String, String, String)>,
    /// Folders with a plugin.json Zest could not use: (folder, reason).
    pub errors: Vec<(String, String)>,
    /// PlayDate-only plugins: (name, version, what happens to it).
    pub legacy: Vec<(String, String, &'static str)>,
}

pub enum PluginManagerOut { None, Close, OpenFolder }

impl PluginManager {
    pub fn show(&self, ctx: &egui::Context) -> PluginManagerOut {
        let accent = ui_kit::accent();
        let mut out = PluginManagerOut::None;
        let res = ui_kit::modal(ctx, "plugin_manager", "Plugins", 34.0, |ui, r| {
            ui.label(ui_kit::muted("Plugins add things to Zest that it does not do itself, such as another game source. A plugin is a folder in the plugins folder and talks to Zest through a simple protocol, so it can be written in any language.", 0.82 * r));
            ui.add_space(0.5 * r);
            if ui_kit::button(ui, "OPEN PLUGIN FOLDER", Kind::Plain, accent, r).clicked() { out = PluginManagerOut::OpenFolder; }
            ui.label(ui_kit::muted(self.folder.clone(), 0.7 * r));
            if !cfg!(windows) { ui.label(ui_kit::muted(self.runner.clone(), 0.75 * r)); }
            ui.add_space(0.6 * r);
            if self.installed.is_empty() && self.errors.is_empty() && self.legacy.is_empty() { ui.label(ui_kit::muted("No plugins installed.", 0.9 * r)); }
            for (name, version, platform) in &self.installed {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(name).size(0.9 * r).color(ui_kit::heading()));
                    ui.label(ui_kit::muted(format!("v{version}  \u{b7}  {platform}"), 0.75 * r));
                });
            }
            for (name, e) in &self.errors { ui.label(egui::RichText::new(format!("{name}: {e}")).size(0.8 * r).color(ui_kit::warning())); }
            if !self.legacy.is_empty() {
                ui.add_space(0.4 * r);
                ui.label(egui::RichText::new("PlayDate plugins found in this folder").size(0.95 * r).strong().color(ui_kit::heading()));
                ui.label(ui_kit::muted("These are written for PlayDate and cannot run in Zest. Your games from them are already in the library and stay as they are.", 0.78 * r));
                ui.add_space(0.3 * r);
                for (name, version, note) in &self.legacy {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(name).size(0.9 * r).color(ui_kit::heading()));
                        ui.label(ui_kit::muted(format!("v{version}  \u{b7}  {note}"), 0.75 * r));
                    });
                }
            }
        });
        if res.closed { return PluginManagerOut::Close; }
        out
    }
}
