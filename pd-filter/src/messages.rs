//! Urgent messages from the developer: `notifications.json` on the repository's main branch (PlayDate's format), asked once at each start and shown as a popup.
//! For emergencies only (Rob: not for news, that is what the changelog is for). Released copies read it from there: do not move or rename it.
//! `{"notifications": [{"id": "…", "title": "…", "message": "…", "url": "https://…", "url_label": "…", "platforms": ["linux", "mac", "windows"], "min_version": "2026.12.9", "max_version": "2026.12.9"}]}`,
//! all but `id` and `message` optional.
use crate::net::Http;
use crate::updater::is_newer;
use serde_json::Value;
use std::time::Duration;

pub const REMOTE: &str = "https://raw.githubusercontent.com/RobbyRatpoison/Zest/main/notifications.json";

#[derive(Debug, Clone, PartialEq)]
pub struct Message { pub id: String, pub title: String, pub text: String, /** https only, with its button's label */ pub link: Option<(String, String)> }

/// This system as the file's `platforms` names it (the Flatpak is linux).
pub fn platform() -> &'static str { if cfg!(windows) { "windows" } else if cfg!(target_os = "macos") { "mac" } else { "linux" } }

/// The messages meant for this copy that have not been read, in the file's order. Anything unreadable is no message.
pub fn due(body: &str, platform: &str, version: &str, seen: &[String]) -> Vec<Message> {
    let Ok(v) = serde_json::from_str::<Value>(body) else { return vec![] };
    let s = |m: &Value, k: &str| m[k].as_str().map(str::trim).unwrap_or("").to_string();
    v["notifications"].as_array().into_iter().flatten().filter_map(|m| {
        let (id, text) = (s(m, "id"), s(m, "message"));
        if id.is_empty() || text.is_empty() || seen.contains(&id) { return None; }
        let wanted: Vec<String> = m["platforms"].as_array().into_iter().flatten().filter_map(|p| p.as_str()).map(|p| p.trim().to_lowercase()).filter(|p| !p.is_empty()).collect();
        if !wanted.is_empty() && !wanted.iter().any(|p| p == platform) { return None; }
        let (min, max) = (s(m, "min_version"), s(m, "max_version"));
        if (!min.is_empty() && is_newer(&min, version)) || (!max.is_empty() && is_newer(version, &max)) { return None; }
        let (url, label, title) = (s(m, "url"), s(m, "url_label"), s(m, "title"));
        let link = url.starts_with("https://").then(|| (url, if label.is_empty() { "OPEN LINK".to_string() } else { label.to_uppercase() }));
        Some(Message { id, title: if title.is_empty() { "A message from the developer".into() } else { title }, text, link })
    }).collect()
}

/// The file's text. `ZEST_MESSAGES_FILE` (a test hook) reads a local file instead. Nothing on any failure.
pub fn fetch(http: &dyn Http) -> String {
    if let Ok(p) = std::env::var("ZEST_MESSAGES_FILE") { return std::fs::read_to_string(p).unwrap_or_default(); }
    match http.get(REMOTE, &[("User-Agent", "Zest-App")], Duration::from_secs(10)) { Ok(r) if r.status == 200 => r.body, _ => String::new() }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn only_unread_messages_for_this_system_and_version_are_due() {
        let body = r#"{"notifications": [
            {"id": "a", "message": "all"},
            {"id": "read", "message": "seen"},
            {"id": "win", "message": "w", "platforms": ["windows"]},
            {"id": "old", "message": "o", "max_version": "2026.12.8"},
            {"id": "new", "message": "n", "min_version": "2026.12.10"},
            {"id": "this", "message": "t", "min_version": "2026.12.9", "max_version": "2026.12.9", "platforms": ["Linux"], "url": "https://x", "url_label": "Get the fix"},
            {"id": "bad", "message": "b", "url": "file:///etc/passwd"},
            {"message": "no id"}]}"#;
        let got = due(body, "linux", "2026.12.9", &["read".to_string()]);
        assert_eq!(got.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["a", "this", "bad"]);
        assert_eq!(got[1].link, Some(("https://x".into(), "GET THE FIX".into())));
        assert_eq!(got[2].link, None);
        assert!(due("not json", "linux", "1", &[]).is_empty());
        assert!(due(include_str!("../../notifications.json"), "linux", "2026.12.9", &[]).len() < 2, "the real file parses");
        assert!(serde_json::from_str::<Value>(include_str!("../../notifications.json")).is_ok());
    }
}
