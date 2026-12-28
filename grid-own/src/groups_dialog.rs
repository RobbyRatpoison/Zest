//! Library Tools > Groups: every group with its size; make one, add and remove games, rename or merge, delete (`pd_filter::groups`).
use crate::home::{platform_label, HomeData};
use crate::ui_kit::{self, Kind};
use pd_filter::blaeo::GroupSources;
use pd_filter::groups::{self, Effect, Game};
use std::collections::{BTreeSet, HashMap};

/// How many search results are offered at once.
const FOUND: usize = 8;

enum View {
    List,
    New { name: String, picked: Vec<Game> },
    Open { group: String, name: String, members: Vec<Game>, selected: BTreeSet<i64> },
    Merge { group: String, into: String },
    Delete { group: String, effects: Vec<Effect> },
}

pub struct GroupsDialog {
    view: View,
    list: Vec<(String, usize)>,
    synced: HashMap<String, &'static str>,
    /// The search box of the view, the words the results are for, and the results.
    query: String,
    asked: Option<String>,
    found: Vec<Game>,
    note: Option<String>,
}

enum Act { None, Back, New, Open(String), Create, Add(Game), Remove, Rename, Merge, AskDelete, Delete }

#[derive(Default)]
pub struct Out { pub closed: bool, /// The library or a filter was changed.
    pub changed: bool }

impl GroupsDialog {
    pub fn new(data: &HomeData) -> Self {
        let mut d = GroupsDialog { view: View::List, list: vec![], synced: groups::synced(&data.root_dir(), data.account_id.as_deref().unwrap_or("")), query: String::new(), asked: None, found: vec![], note: None };
        d.reload(data);
        d
    }

    fn reload(&mut self, data: &HomeData) {
        self.list = data.dup_conn().ok().and_then(|c| groups::list(&c).ok()).unwrap_or_default();
        self.asked = None;
    }

    fn go(&mut self, view: View) { self.view = view; self.query.clear(); self.asked = None; self.found.clear(); self.note = None; }

    fn open(&mut self, data: &HomeData, group: String) {
        let members = data.dup_conn().ok().and_then(|c| groups::members(&c, &group).ok()).unwrap_or_default();
        self.go(View::Open { name: group.clone(), group, members, selected: BTreeSet::new() });
    }

    /// The group this name already means, whatever its case, other than `not`.
    fn existing(&self, name: &str, not: &str) -> Option<String> {
        self.list.iter().map(|g| &g.0).find(|g| g.as_str() != not && g.eq_ignore_ascii_case(name)).cloned()
    }

    fn search(&mut self, data: &HomeData) {
        if self.asked.as_deref() == Some(self.query.as_str()) { return; }
        let (group, picked): (&str, &[Game]) = match &self.view { View::Open { group, .. } => (group, &[]), View::New { picked, .. } => ("", picked), _ => return };
        self.found = data.dup_conn().ok().and_then(|c| groups::outside(&c, group, &self.query, FOUND + picked.len()).ok()).unwrap_or_default();
        self.found.retain(|g| !picked.iter().any(|p| p.appid == g.appid));
        self.found.truncate(FOUND);
        self.asked = Some(self.query.clone());
    }

    pub fn show(&mut self, ctx: &egui::Context, data: &mut HomeData) -> Out {
        self.search(data);
        let mut act = Act::None;
        let (list, synced, found, note) = (&self.list, &self.synced, &self.found, self.note.clone());
        let query = &mut self.query;
        let row = |ui: &mut egui::Ui, text: String, r: f32, on: bool| {
            let b = ui_kit::settings_row(ui, &text, r, false);
            if on { ui.painter().rect_stroke(b.rect, 4.0, egui::Stroke::new(1.5_f32, ui_kit::accent()), egui::StrokeKind::Inside); }
            b.clicked()
        };
        let title_of = |g: &Game| format!("{}  ({})", g.name, platform_label(&g.platform));
        let (id, title) = match &self.view {
            View::List => ("groups", "Groups".to_string()),
            View::New { .. } => ("group_new", "New group".to_string()),
            View::Open { group, .. } => ("group_open", group.clone()),
            View::Merge { into, .. } => ("group_merge", format!("Merge into \"{into}\"?")),
            View::Delete { group, .. } => ("group_delete", format!("Delete the group \"{group}\"?")),
        };
        let view = &mut self.view;
        let m = ui_kit::modal(ctx, id, &title, 34.0, |ui, r| {
            let accent = ui_kit::accent();
            ui.spacing_mut().item_spacing.y = 0.3 * r;
            let line = |ui: &mut egui::Ui, t: String| { ui.label(ui_kit::muted(t, 0.82 * r)); };
            let finder = |ui: &mut egui::Ui, query: &mut String, act: &mut Act| {
                crate::filter_dialog::FilterDialog::input(ui, query, 30.0 * r, r, "Search your library to add games");
                for g in found { if ui_kit::settings_row(ui, &format!("+  {}", title_of(g)), r, false).clicked() { *act = Act::Add(g.clone()); } }
                if found.is_empty() && !query.trim().is_empty() { line(ui, "No other games match.".into()); }
            };
            match view {
                View::List => {
                    if ui_kit::button(ui, "NEW GROUP", Kind::Primary, accent, r).clicked() { act = Act::New; }
                    if list.is_empty() { line(ui, "You have no groups yet.".into()); }
                    egui::ScrollArea::vertical().max_height(24.0 * r).show(ui, |ui| {
                        for (name, n) in list {
                            let from = synced.get(name).map(|s| format!("  \u{00B7}  synced from {s}")).unwrap_or_default();
                            if row(ui, format!("{name}  ({n}){from}"), r, false) { act = Act::Open(name.clone()); }
                        }
                    });
                }
                View::New { name, picked } => {
                    crate::filter_dialog::FilterDialog::input(ui, name, 30.0 * r, r, "Group name");
                    egui::ScrollArea::vertical().max_height(22.0 * r).show(ui, |ui| {
                        finder(ui, query, &mut act);
                        if !picked.is_empty() {
                            line(ui, format!("In the group ({}). Choose one to take it out.", picked.len()));
                            let mut out = None;
                            for (i, g) in picked.iter().enumerate() { if row(ui, title_of(g), r, true) { out = Some(i); } }
                            if let Some(i) = out { picked.remove(i); }
                        }
                    });
                    if ui_kit::button(ui, "CREATE GROUP", Kind::Primary, accent, r).clicked() { act = Act::Create; }
                }
                View::Open { group, name, members, selected } => {
                    match synced.get(group.as_str()) {
                        Some(s) => line(ui, format!("This group is synced from {s}, so it keeps its name. A sync may put back games you take out.")),
                        None => { ui_kit::field_row(ui, r, |ui| {
                            crate::filter_dialog::FilterDialog::input(ui, name, 22.0 * r, r, "Group name");
                            if ui_kit::button(ui, "RENAME", Kind::Plain, accent, r).clicked() { act = Act::Rename; }
                        }); }
                    }
                    egui::ScrollArea::vertical().max_height(22.0 * r).show(ui, |ui| {
                        finder(ui, query, &mut act);
                        line(ui, format!("In the group ({}). Tick games to remove them.", members.len()));
                        let all = members.iter().all(|g| selected.contains(&g.appid));
                        if ui_kit::button(ui, if all { "SELECT NONE" } else { "SELECT ALL" }, Kind::Plain, accent, r).clicked() {
                            if all { selected.clear(); } else { selected.extend(members.iter().map(|g| g.appid)); }
                        }
                        for g in members.iter() {
                            let mut on = selected.contains(&g.appid);
                            if ui.checkbox(&mut on, egui::RichText::new(title_of(g)).size(0.88 * r)).changed() {
                                if on { selected.insert(g.appid); } else { selected.remove(&g.appid); }
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        if ui_kit::button(ui, "BACK", Kind::Plain, accent, r).clicked() { act = Act::Back; }
                        if !selected.is_empty() && ui_kit::button(ui, &format!("REMOVE {}", selected.len()), Kind::Primary, accent, r).clicked() { act = Act::Remove; }
                        if ui_kit::button(ui, "DELETE GROUP", Kind::Plain, accent, r).clicked() { act = Act::AskDelete; }
                    });
                }
                View::Merge { group, into } => {
                    ui.label(format!("A group named \"{into}\" already exists. The games of \"{group}\" move into it, and \"{group}\" is gone."));
                    ui.horizontal(|ui| {
                        if ui_kit::button(ui, "CANCEL", Kind::Plain, accent, r).clicked() { act = Act::Back; }
                        if ui_kit::button(ui, "MERGE", Kind::Primary, accent, r).clicked() { act = Act::Merge; }
                    });
                }
                View::Delete { group, effects } => {
                    ui.label("Your games stay in your library.");
                    if !effects.is_empty() {
                        ui.label("These use the group and will change:");
                        egui::ScrollArea::vertical().max_height(18.0 * r).show(ui, |ui| {
                            for e in effects.iter() { line(ui, format!("{}: shows {} game{} now, {} after", e.what, e.before, if e.before == 1 { "" } else { "s" }, e.after)); }
                        });
                    }
                    if let Some(s) = synced.get(group.as_str()) { ui.label(format!("This group is synced from {s}. A sync may bring it back.")); }
                    ui.horizontal(|ui| {
                        if ui_kit::button(ui, "CANCEL", Kind::Plain, accent, r).clicked() { act = Act::Back; }
                        if ui_kit::button(ui, "DELETE GROUP", Kind::Primary, accent, r).clicked() { act = Act::Delete; }
                    });
                }
            }
            if let Some(n) = &note { ui.label(egui::RichText::new(n).size(0.85 * r).color(ui_kit::warning())); }
        });
        if m.closed {
            if m.by_x || matches!(self.view, View::List) { return Out { closed: true, changed: false }; }
            act = Act::Back;
        }
        let changed = self.act(data, act);
        if changed || !matches!(self.asked.as_deref(), Some(q) if q == self.query) { ctx.request_repaint(); }
        Out { closed: false, changed }
    }

    /// Carries out what was asked. True when the library or a filter changed.
    fn act(&mut self, data: &mut HomeData, act: Act) -> bool {
        if matches!(act, Act::None) { return false; }
        let conn = match data.dup_conn() { Ok(c) => c, Err(e) => { self.note = Some(format!("Could not open the library: {e}")); return false; } };
        let path = groups::sources_path(&data.root_dir(), data.account_id.as_deref().unwrap_or(""));
        let mut sources = GroupSources::load(&path);
        match act {
            Act::None => false,
            Act::Back => {
                match &self.view { View::Merge { group, .. } | View::Delete { group, .. } => { let g = group.clone(); self.open(data, g) } _ => self.go(View::List) }
                false
            }
            Act::New => { self.go(View::New { name: String::new(), picked: vec![] }); false }
            Act::Open(g) => { self.open(data, g); false }
            Act::Add(game) => match &mut self.view {
                View::New { picked, .. } => { picked.push(game); self.query.clear(); false }
                View::Open { group, .. } => {
                    let g = group.clone();
                    if let Err(e) = groups::add(&conn, &g, game.appid) { self.note = Some(format!("Could not add: {e}")); return false; }
                    self.reload(data);
                    if let View::Open { members, .. } = &mut self.view { *members = groups::members(&conn, &g).unwrap_or_default(); }
                    true
                }
                _ => false,
            },
            Act::Create => {
                let View::New { name, picked } = &self.view else { return false };
                let Some(name) = groups::clean_name(name) else { self.note = Some("Give the group a name, without commas.".into()); return false };
                if picked.is_empty() { self.note = Some("Pick at least one game: a group exists while games are in it.".into()); return false; }
                let name = self.existing(&name, "").unwrap_or(name);
                for g in picked { if let Err(e) = groups::add(&conn, &name, g.appid) { self.note = Some(format!("Could not add: {e}")); return false; } }
                self.reload(data);
                self.open(data, name);
                true
            }
            Act::Remove => {
                let View::Open { group, selected, .. } = &self.view else { return false };
                let (g, ids) = (group.clone(), selected.clone());
                for id in ids { if let Err(e) = groups::remove(&conn, &mut sources, &g, id) { self.note = Some(format!("Could not remove: {e}")); return false; } }
                let _ = sources.save(&path);
                self.reload(data);
                // a group with no games left is gone
                if self.list.iter().any(|x| x.0 == g) { self.open(data, g) } else { self.go(View::List) }
                true
            }
            Act::Rename => {
                let View::Open { group, name, .. } = &self.view else { return false };
                let group = group.clone();
                let Some(name) = groups::clean_name(name) else { self.note = Some("Give the group a name, without commas.".into()); return false };
                if name == group { return false; }
                match self.existing(&name, &group) { Some(into) => { self.go(View::Merge { group, into }); false } None => self.rename(data, &conn, sources, &path, group, name) }
            }
            Act::Merge => {
                let View::Merge { group, into } = &self.view else { return false };
                let (g, into) = (group.clone(), into.clone());
                self.rename(data, &conn, sources, &path, g, into)
            }
            Act::AskDelete => {
                let View::Open { group, .. } = &self.view else { return false };
                let group = group.clone();
                match groups::deletion_effects(&conn, &data.library_state(), &HashMap::new(), &group) {
                    Ok(effects) => self.go(View::Delete { group, effects }),
                    Err(e) => self.note = Some(format!("Could not check what uses the group: {e}")),
                }
                false
            }
            Act::Delete => {
                let View::Delete { group, .. } = &self.view else { return false };
                let group = group.clone();
                if let Err(e) = groups::rename(&conn, &mut sources, &group, None) { self.note = Some(format!("Could not delete: {e}")); return false; }
                let _ = sources.save(&path);
                self.go(View::List);
                self.reload(data);
                true
            }
        }
    }

    fn rename(&mut self, data: &mut HomeData, conn: &rusqlite::Connection, mut sources: GroupSources, path: &std::path::Path, old: String, new: String) -> bool {
        let by_hand = groups::sql_users(data.state_json(), &old);
        if let Err(e) = groups::rename(conn, &mut sources, &old, Some(&new)) { self.note = Some(format!("Could not rename: {e}")); return false; }
        let _ = sources.save(path);
        let library = groups::renamed_state(&data.library_state(), &old, &new);
        for (key, value) in groups::renamed_state(data.state_json(), &old, &new) { data.save_pref(&key, value); }
        for (key, value) in library { data.save_library_view(&key, value); }
        self.reload(data);
        self.open(data, new);
        if !by_hand.is_empty() { self.note = Some(format!("Hand-written SQL still says \"{old}\". Change it yourself in: {}.", by_hand.join(", "))); }
        true
    }
}
