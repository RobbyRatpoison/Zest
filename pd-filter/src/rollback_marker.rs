//! The update-rollback handshake, Zest's half. When PlayDate's updater installs a new version it writes `.rollback/pending.json` and starts a watchdog that
//! restores the old version unless the new one proves it works by deleting that file. Proof = "the window showed its first page". The old process that
//! wrote the marker can still be alive for a moment, so it must not count itself: each process has its own random token and the marker names the writer's.
//! Zest's own updater uses the same files (selfupdate.rs for program swaps and the Windows installer, the Flatpak watchdog script); this module also
//! keeps the record of a rollback that happened (`rolled_back.json`, shown once as a notice) and the watchdog's log.
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// A marker nothing resolved for this long (installer cancelled, watchdog killed) is dropped at start.
pub const PENDING_MAX_AGE_SECS: f64 = 24.0 * 3600.0;
const SNAPSHOTS: [&str; 7] = ["code", "data", "old.flatpak", "repo", "repo.ref", "watchdog.sh", "starts"];

/// This process's identity for the handshake (a pid cannot do it: every Flatpak sandbox has its own pid namespace).
pub fn token() -> &'static str {
    static T: OnceLock<String> = OnceLock::new();
    T.get_or_init(|| {
        let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(1);
        let a = (ns as u64) ^ ((std::process::id() as u64) << 32).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let b = a.rotate_left(29).wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ (ns >> 64) as u64;
        format!("{a:016x}{b:016x}")
    })
}

fn dir(root: &Path) -> PathBuf { root.join(".rollback") }
fn read_pending(root: &Path) -> Option<Value> { serde_json::from_str(&std::fs::read_to_string(dir(root).join("pending.json")).ok()?).ok() }
fn remove_all(p: &Path) { if p.is_dir() { let _ = std::fs::remove_dir_all(p); } else { let _ = std::fs::remove_file(p); } }
fn discard_snapshot(root: &Path) { for n in SNAPSHOTS { remove_all(&dir(root).join(n)); } }

/// Call once the first page has been drawn. Returns true when a marker written by another process was cleared (the watchdog then stops supervising).
pub fn mark_healthy(root: &Path) -> bool { mark_healthy_as(root, token()) }

fn mark_healthy_as(root: &Path, me: &str) -> bool {
    let Some(p) = read_pending(root) else { return false };
    if p.get("old_token").and_then(|v| v.as_str()) == Some(me) { return false; }
    remove_all(&dir(root).join("pending.json"));
    discard_snapshot(root);
    true
}

/// Early in every start: while an update is being watched (a marker another process wrote), adds this start to `.rollback/starts`. The Flatpak
/// watchdog counts these lines: it cannot see the exit code of a start it did not make itself (RESTART NOW through Steam, the menu).
pub fn note_start(root: &Path) {
    use std::io::Write;
    let Some(p) = read_pending(root) else { return };
    if p.get("old_token").and_then(|v| v.as_str()) == Some(token()) { return; }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir(root).join("starts")) { let _ = writeln!(f, "{}", token()); }
}

/// A line for `.rollback/watchdog.log`: what an update supervisor did (it runs with no window and no zest.log of its own). The next start copies it into zest.log.
pub fn log(root: &Path, msg: &str) {
    use std::io::Write;
    let _ = std::fs::create_dir_all(dir(root));
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir(root).join("watchdog.log")) { let _ = writeln!(f, "{secs} {msg}"); }
}
/// The watchdog's log, taken once (the app writes it into zest.log, so Send Log has it).
pub fn take_log(root: &Path) -> Option<String> { let p = dir(root).join("watchdog.log"); let t = std::fs::read_to_string(&p).ok()?; let _ = std::fs::remove_file(&p); (!t.trim().is_empty()).then_some(t) }

/// Adds a version to `.rollback/failed.json`: an update rolled back from it, so it is never offered again.
pub fn record_failed(root: &Path, version: &str) {
    let p = dir(root).join("failed.json");
    let mut v: Vec<String> = std::fs::read_to_string(&p).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    if !v.iter().any(|x| x == version) { v.push(version.to_string()); }
    let _ = std::fs::create_dir_all(dir(root));
    let _ = std::fs::write(&p, serde_json::to_string(&v).unwrap_or_default());
}

/// A rollback that happened: the version that failed to start and the one Zest went back to.
#[derive(Debug, Clone, PartialEq)]
pub struct RolledBack { pub failed: String, pub back_to: String, pub data_restored: bool }

/// Written by a watchdog after it put the old version back (with `record_failed`).
pub fn write_rolled_back(root: &Path, failed: &str, back_to: &str, data_restored: bool) {
    record_failed(root, failed);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let _ = std::fs::write(dir(root).join("rolled_back.json"), serde_json::json!({ "failed": failed, "back_to": back_to, "data_restored": data_restored, "at": now }).to_string());
}

/// At start: the rollback to tell the player about, taken once. Also reads the older shapes (`version`; PlayDate's `from_version`/`to_version`).
pub fn take_notice(root: &Path) -> Option<RolledBack> {
    let p = dir(root).join("rolled_back.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).ok()?).ok()?;
    let _ = std::fs::remove_file(&p);
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let failed = [s("failed"), s("version"), s("from_version")].into_iter().find(|x| !x.is_empty())?;
    let back_to = [s("back_to"), s("to_version")].into_iter().find(|x| !x.is_empty()).unwrap_or_default();
    record_failed(root, &failed);
    Some(RolledBack { failed, back_to, data_restored: v.get("data_restored").and_then(|x| x.as_bool()).unwrap_or(false) })
}

/// At start: drop a marker that is too old to be an update still in flight.
pub fn housekeeping(root: &Path) {
    let Some(p) = read_pending(root) else { return };
    let started = p.get("started").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    if now - started > PENDING_MAX_AGE_SECS { remove_all(&dir(root).join("pending.json")); discard_snapshot(root); }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn setup(n: &str, pending: Value) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zest_rb_{n}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".rollback/code")).unwrap();
        std::fs::write(d.join(".rollback/code/f"), "x").unwrap();
        std::fs::write(d.join(".rollback/old.flatpak"), "x").unwrap();
        std::fs::write(d.join(".rollback/pending.json"), pending.to_string()).unwrap();
        d
    }
    fn now() -> f64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() }

    #[test] fn a_marker_from_another_process_is_cleared_with_its_snapshot() {
        let d = setup("other", serde_json::json!({"old_token": "someone-else", "started": now()}));
        assert!(mark_healthy(&d));
        assert!(!d.join(".rollback/pending.json").exists() && !d.join(".rollback/code").exists() && !d.join(".rollback/old.flatpak").exists());
        assert!(!mark_healthy(&d), "nothing left to clear");
    }
    #[test] fn the_process_that_wrote_the_marker_does_not_count_itself() {
        let d = setup("self", serde_json::json!({"old_token": token(), "started": now()}));
        assert!(!mark_healthy(&d));
        assert!(d.join(".rollback/pending.json").exists() && d.join(".rollback/code/f").exists());
    }
    #[test] fn a_stale_marker_is_dropped_at_start_a_fresh_one_kept() {
        let d = setup("stale", serde_json::json!({"old_token": "x", "started": now() - 2.0 * 24.0 * 3600.0}));
        housekeeping(&d);
        assert!(!d.join(".rollback/pending.json").exists() && !d.join(".rollback/code").exists());
        let d = setup("fresh", serde_json::json!({"old_token": "x", "started": now() - 60.0}));
        housekeeping(&d);
        assert!(d.join(".rollback/pending.json").exists());
        let d = std::env::temp_dir().join(format!("zest_rb_none_{}", std::process::id()));
        assert!(!mark_healthy(&d));   // no .rollback folder at all: nothing happens
    }
    #[test] fn a_rollback_is_told_once_and_its_version_never_offered_again() {
        let d = setup("notice", serde_json::json!({"old_token": "x", "started": now()}));
        write_rolled_back(&d, "2026.11.2", "2026.11.1", true);
        assert_eq!(take_notice(&d), Some(RolledBack { failed: "2026.11.2".into(), back_to: "2026.11.1".into(), data_restored: true }));
        assert_eq!(take_notice(&d), None);
        assert_eq!(crate::updater::failed_versions(&d), vec!["2026.11.2".to_string()]);
        // the shape the program-swap watchdog wrote before, and PlayDate's Flatpak script
        std::fs::write(d.join(".rollback/rolled_back.json"), r#"{"version": "2026.11.3", "at": 1}"#).unwrap();
        assert_eq!(take_notice(&d).map(|n| n.failed), Some("2026.11.3".into()));
        std::fs::write(d.join(".rollback/rolled_back.json"), r#"{"from_version": "2026.11.4", "to_version": "2026.11.1"}"#).unwrap();
        assert_eq!(take_notice(&d), Some(RolledBack { failed: "2026.11.4".into(), back_to: "2026.11.1".into(), data_restored: false }));
        assert_eq!(crate::updater::failed_versions(&d).len(), 3);
        log(&d, "one"); log(&d, "two");
        let t = take_log(&d).unwrap(); assert!(t.contains(" one\n") && t.contains(" two\n"));
        assert_eq!(take_log(&d), None);
    }
}
