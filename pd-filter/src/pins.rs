//! Pinned views: a Library view (filter, search words, sort, order, grouping, layout, hidden libraries) saved under a name and shown as a tab in the top bar.
//! A pin stays as it was saved; only "update to current view" changes it. Kept in `state.json` (`pinned_views`).
use serde_json::{json, Value};

pub const KEY: &str = "pinned_views";

#[derive(Debug, Clone, PartialEq)]
pub struct Pin {
    pub name: String,
    /// The filter tree, or a `{"saved_filter": name}` pointer: a pin of a saved filter follows its edits.
    pub filter: Value,
    /// For a pointer: the saved filter's tree, used once the saved filter is gone.
    pub copy: Value,
    pub sort: String, pub order: String, pub group_by: String,
    /// `vertical`, `horizontal` or `list`.
    pub layout: String,
    pub hidden: Vec<String>,
}

fn empty() -> Value { json!({"type": "group", "logic": "AND", "items": []}) }
fn text(v: &Value, key: &str, default: &str) -> String { v.get(key).and_then(|x| x.as_str()).filter(|s| !s.is_empty()).unwrap_or(default).to_string() }
fn filter_of(state: &Value) -> Value { state.get("filter_tree").filter(|t| t.is_object()).cloned().unwrap_or_else(empty) }
fn hidden_of(v: &Value, key: &str) -> Vec<String> { let mut h: Vec<String> = v.get(key).and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(); h.sort(); h.dedup(); h }
fn saved_tree(state: &Value, name: &str) -> Option<Value> { let f = state.get("saved_filters")?.get(name)?; Some(f.get("tree").cloned().unwrap_or_else(|| f.clone())) }

impl Pin {
    /// The view the Library shows now.
    pub fn capture(state: &Value, name: &str) -> Pin {
        let filter = filter_of(state);
        let copy = filter.get("saved_filter").and_then(|n| n.as_str()).and_then(|n| saved_tree(state, n)).unwrap_or_else(empty);
        Pin { name: name.trim().to_string(), filter, copy, sort: text(state, "sort", "name"), order: text(state, "order", "ASC"), group_by: text(state, "group_by", ""),
              layout: text(state, "artwork_orientation", "vertical"), hidden: hidden_of(state, "hidden_platforms") }
    }
    /// The filter to apply: the pointer while its saved filter exists, else the copy.
    pub fn filter_now(&self, state: &Value) -> Value {
        match self.filter.get("saved_filter").and_then(|n| n.as_str()) { Some(n) if saved_tree(state, n).is_none() => self.copy.clone(), _ => self.filter.clone() }
    }
    /// What to write into `state.json` to show this view.
    pub fn prefs(&self, state: &Value) -> Vec<(&'static str, Value)> {
        vec![("filter_tree", self.filter_now(state)), ("sort", json!(self.sort)), ("order", json!(self.order)),
             ("group_by", if self.group_by.is_empty() { Value::Null } else { json!(self.group_by) }), ("artwork_orientation", json!(self.layout)), ("hidden_platforms", json!(self.hidden))]
    }
    /// Is this what the Library shows?
    pub fn matches(&self, state: &Value) -> bool {
        let now = Pin::capture(state, &self.name);
        // a random order has no direction
        now.filter == self.filter_now(state) && now.sort == self.sort && (self.sort == "random" || now.order == self.order) && now.group_by == self.group_by && now.layout == self.layout && now.hidden == self.hidden
    }
    fn to_value(&self) -> Value { json!({"name": self.name, "filter": self.filter, "copy": self.copy, "sort": self.sort, "order": self.order, "group_by": self.group_by, "layout": self.layout, "hidden": self.hidden}) }
}

/// The pins in their order. An entry without a name is skipped.
pub fn read(state: &Value) -> Vec<Pin> {
    state.get(KEY).and_then(|a| a.as_array()).map(|a| a.iter().filter(|p| p["name"].as_str().is_some_and(|n| !n.is_empty())).map(|p| Pin {
        name: text(p, "name", ""), filter: p.get("filter").filter(|f| f.is_object()).cloned().unwrap_or_else(empty), copy: p.get("copy").filter(|f| f.is_object()).cloned().unwrap_or_else(empty),
        sort: text(p, "sort", "name"), order: text(p, "order", "ASC"), group_by: text(p, "group_by", ""), layout: text(p, "layout", "vertical"), hidden: hidden_of(p, "hidden") }).collect()).unwrap_or_default()
}
pub fn to_value(pins: &[Pin]) -> Value { Value::Array(pins.iter().map(Pin::to_value).collect()) }

/// A saved filter was renamed: pins of it keep following it.
pub fn filter_renamed(pins: &mut [Pin], old: &str, new: &str) { for p in pins { if p.filter["saved_filter"] == old { p.filter = json!({"saved_filter": new}); } } }
/// A saved filter is about to be deleted (`state` still has it): pins of it keep what it was last.
pub fn filter_deleted(pins: &mut [Pin], name: &str, state: &Value) {
    let Some(tree) = saved_tree(state, name) else { return };
    for p in pins { if p.filter["saved_filter"] == name { p.filter = tree.clone(); } }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn cond(col: &str, v: &str) -> Value { json!({"type": "group", "logic": "AND", "items": [{"type": "condition", "column": col, "operator": "=", "value": v}]}) }

    #[test] fn a_pin_matches_what_it_was_made_from_and_stops_when_anything_changes() {
        let st = json!({"filter_tree": cond("installed", "1"), "sort": "playtime_forever", "order": "DESC", "hidden_platforms": ["gog", "ea_app"]});
        let p = Pin::capture(&st, " Tonight ");
        assert_eq!(p.name, "Tonight"); assert!(p.matches(&st));
        for (k, v) in [("sort", json!("name")), ("order", json!("ASC")), ("group_by", json!("platform")), ("artwork_orientation", json!("list")), ("hidden_platforms", json!([])), ("filter_tree", cond("installed", "0"))] {
            let mut other = st.clone(); other[k] = v; assert!(!p.matches(&other), "{k}");
        }
        let mut applied = json!({"sort": "name", "filter_tree": cond("name", "x")});
        for (k, v) in p.prefs(&applied) { applied[k] = v; }
        assert!(p.matches(&applied));
        assert_eq!(read(&json!({KEY: to_value(&[p.clone()])})), [p]);
    }
    #[test] fn a_view_with_nothing_set_is_the_default_view() {
        let p = Pin::capture(&json!({}), "All");
        assert!(p.matches(&json!({"sort": "name", "order": "ASC", "group_by": null, "artwork_orientation": "vertical", "filter_tree": empty()})));
    }
    #[test] fn a_pin_of_a_saved_filter_follows_it_and_outlives_it() {
        let mut st = json!({"saved_filters": {"Short": {"id": "1", "tree": cond("installed", "1")}}, "filter_tree": {"saved_filter": "Short"}});
        let mut pins = vec![Pin::capture(&st, "S")];
        st["saved_filters"]["Short"]["tree"] = cond("installed", "0");
        assert_eq!(pins[0].filter_now(&st), json!({"saved_filter": "Short"}), "edits are followed");
        filter_renamed(&mut pins, "Short", "Brief");
        assert_eq!(pins[0].filter, json!({"saved_filter": "Brief"}));
        st["saved_filters"] = json!({"Brief": {"id": "1", "tree": cond("installed", "0")}});
        filter_deleted(&mut pins, "Brief", &st);
        assert_eq!(pins[0].filter, cond("installed", "0"), "the last version is kept");
        // gone some other way: the copy taken when pinning
        let p = Pin::capture(&json!({"saved_filters": {"A": {"tree": cond("name", "a")}}, "filter_tree": {"saved_filter": "A"}}), "A");
        assert_eq!(p.filter_now(&json!({})), cond("name", "a"));
    }
}
