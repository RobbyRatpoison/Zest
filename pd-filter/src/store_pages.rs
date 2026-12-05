//! Game page addresses for the stores whose sync does not give a usable one (EA, Battle.net). Zest ships `assets/store-pages.json` and fetches a newer
//! copy of that file from the `main` branch at most once a day, so a new game needs an edit of it pushed there and no release.

use crate::net::Http;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

const BUILT_IN: &str = include_str!("../../assets/store-pages.json");
pub const REMOTE: &str = "https://raw.githubusercontent.com/RobbyRatpoison/Zest/main/assets/store-pages.json";
const CACHE: &str = "store_pages.json";
/// Epic's own public list of product pages by namespace. It has the older store pages and almost none of the newer ones (`name-1a2b3c`).
pub const EPIC_REMOTE: &str = "https://store-content-ipv4.ak.epicgames.com/api/content/productmapping";
const EPIC_CACHE: &str = "epic_pages.json";
const FRESH: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Default, Clone, Debug)]
struct Pages { ea: Vec<String>, battle_net: HashMap<String, String> }

/// A section of `text` that is there and holds something replaces the one in `base`. Entries that are not a plain path (EA) or an https address are dropped.
fn merged(mut base: Pages, text: &str) -> Option<Pages> {
    let v: Value = serde_json::from_str(text).ok()?;
    let ea: Vec<String> = v["ea_app"].as_array().into_iter().flatten().filter_map(Value::as_str)
        .filter(|p| !p.is_empty() && !p.starts_with('/') && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '/')).map(String::from).collect();
    let bn: HashMap<String, String> = v["battle_net"].as_object().into_iter().flatten()
        .filter_map(|(k, u)| u.as_str().filter(|u| u.starts_with("https://") && !u.chars().any(|c| c.is_whitespace() || c.is_control() || c == '"')).map(|u| (k.to_lowercase(), u.to_string()))).collect();
    if ea.is_empty() && bn.is_empty() { return None; }
    if !ea.is_empty() { base.ea = ea; }
    if !bn.is_empty() { base.battle_net = bn; }
    Some(base)
}
fn built_in() -> Pages { merged(Pages::default(), BUILT_IN).unwrap_or_default() }
fn current() -> &'static RwLock<Pages> { static P: OnceLock<RwLock<Pages>> = OnceLock::new(); P.get_or_init(|| RwLock::new(built_in())) }
fn apply(text: &str) -> bool {
    let Some(p) = merged(built_in(), text) else { return false };
    if let Ok(mut c) = current().write() { *c = p; }
    true
}

/// The listed EA path (under `ea.com/games/`) that ends in `name`.
pub fn ea_path(name: &str) -> Option<String> { current().read().ok()?.ea.iter().find(|p| p.rsplit('/').next() == Some(name)).cloned() }
/// The page of a Battle.net game by its product code.
pub fn battle_net(code: &str) -> Option<String> { current().read().ok()?.battle_net.get(&code.to_lowercase()).cloned() }

fn epic_list() -> &'static RwLock<HashMap<String, String>> { static P: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new(); P.get_or_init(Default::default) }
fn parse_epic(text: &str) -> Option<HashMap<String, String>> {
    let v: Value = serde_json::from_str(text).ok()?;
    let m: HashMap<String, String> = v.as_object()?.iter().filter_map(|(ns, s)| {
        let s = s.as_str()?.trim_matches('/').split('/').next()?;
        (!s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')).then(|| (ns.clone(), s.to_string()))
    }).collect();
    (!m.is_empty()).then_some(m)
}
fn apply_epic(text: &str) -> bool {
    let Some(m) = parse_epic(text) else { return false };
    if let Ok(mut c) = epic_list().write() { *c = m; }
    true
}

/// The product page of an Epic game: the listed one for its namespace, else the one the sync stored. A stored address of the newer kind is kept,
/// as the list stopped before those.
pub fn epic_slug(namespace: &str, stored: &str) -> Option<String> { pick_epic(epic_list().read().ok()?.get(namespace), stored) }
fn pick_epic(listed: Option<&String>, stored: &str) -> Option<String> {
    let stored = stored.trim();
    let newer = stored.rsplit_once('-').is_some_and(|(_, h)| h.len() == 6 && h.chars().all(|c| c.is_ascii_hexdigit()));
    listed.filter(|_| !newer).cloned().or_else(|| (!stored.is_empty()).then(|| stored.to_string()))
}

fn refresh(http: &dyn Http, url: &str, cache: &Path, apply: fn(&str) -> bool) {
    if std::fs::metadata(cache).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age < FRESH) { return; }
    let Ok(r) = http.get(url, &[], Duration::from_secs(15)) else { return };
    if r.status != 200 || r.body.len() > 1_000_000 || !apply(&r.body) { return; }
    let part = cache.with_extension("part");
    if std::fs::write(&part, &r.body).and_then(|_| std::fs::rename(&part, cache)).is_err() { let _ = std::fs::remove_file(part); }
}

/// Uses the copies fetched earlier, if any, and with `fetch` looks for newer ones in the background.
pub fn start(data_dir: &Path, fetch: bool) {
    let (cache, epic) = (data_dir.join(CACHE), data_dir.join(EPIC_CACHE));
    if let Ok(t) = std::fs::read_to_string(&cache) { apply(&t); }
    if let Ok(t) = std::fs::read_to_string(&epic) { apply_epic(&t); }
    if fetch { std::thread::spawn(move || { let http = crate::net::UreqHttp::new(); refresh(&http, REMOTE, &cache, apply); refresh(&http, EPIC_REMOTE, &epic, apply_epic); }); }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_built_in_list_is_whole() {
        let p = built_in();
        let v: Value = serde_json::from_str(BUILT_IN).unwrap();
        assert_eq!(p.ea.len(), v["ea_app"].as_array().unwrap().len());
        assert_eq!(p.battle_net.len(), v["battle_net"].as_object().unwrap().len());
        for code in p.battle_net.keys() { assert!(crate::battle_net_local::by_code(code).is_some(), "{code}"); }
        assert_eq!(battle_net("WTCG").as_deref(), Some("https://hearthstone.blizzard.com/en-us/"));
        assert_eq!(battle_net("D1"), None);
    }
    #[test]
    fn a_fetched_list_replaces_a_section_and_bad_entries_are_dropped() {
        let p = merged(built_in(), r#"{"ea_app": ["a/new-game", "../x", "//evil", "a b"], "battle_net": {}}"#).unwrap();
        assert_eq!(p.ea, ["a/new-game"]);
        assert_eq!(p.battle_net.len(), built_in().battle_net.len());
        let p = merged(built_in(), r#"{"battle_net": {"NEW": "https://example.com/", "BAD": "file:///etc/passwd"}}"#).unwrap();
        assert_eq!(p.battle_net.keys().collect::<Vec<_>>(), ["new"]);
        assert!(merged(built_in(), "<html>404</html>").is_none() && merged(built_in(), "{}").is_none());
    }
    #[test]
    fn epics_list_fills_in_and_corrects_but_leaves_newer_addresses() {
        let m = parse_epic(r#"{"a": "football-manager-2024", "b": "x/home", "c": "../bad?", "d": 3}"#).unwrap();
        assert_eq!((m.len(), m["b"].as_str()), (2, "x"));
        assert_eq!(pick_epic(m.get("a"), "football-manager-2024--in-game-editor").as_deref(), Some("football-manager-2024"));
        assert_eq!(pick_epic(m.get("a"), "").as_deref(), Some("football-manager-2024"));
        assert_eq!(pick_epic(m.get("a"), "terrascape-2b12b1").as_deref(), Some("terrascape-2b12b1"));
        assert_eq!(pick_epic(None, "plain").as_deref(), Some("plain"));
        assert_eq!(pick_epic(None, " "), None);
    }
}

#[cfg(test)]
mod live_tests {
    /// `cargo test -p pd-filter epics_public_list -- --ignored`
    #[test] #[ignore]
    fn epics_public_list_can_be_fetched() {
        let dir = std::env::temp_dir().join(format!("zest-epicpages-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = dir.join(super::EPIC_CACHE);
        super::refresh(&crate::net::UreqHttp::new(), super::EPIC_REMOTE, &cache, super::apply_epic);
        let n = super::parse_epic(&std::fs::read_to_string(&cache).unwrap()).unwrap().len();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(n > 1000, "{n}");
    }
}
