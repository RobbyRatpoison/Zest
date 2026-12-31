//! The rules for keeping a game's saves the same here and in its store's cloud (Epic, EA). Newer saves come down before a start, changed ones go up after the game, replaced ones are
//! copied first, and when both sides changed a person chooses.
use std::collections::BTreeMap;
use std::path::PathBuf;
use serde_json::{json, Value};
use crate::net::log;

/// Content by name.
pub type Files = BTreeMap<String, Vec<u8>>;
/// The two sides differ and neither is simply newer: when the saves here and those in the cloud were made (Unix time).
pub use crate::ubisoft_cloud::Differ;

pub trait Cloud {
    /// What names the newest set of saves (it changes with them), and its time. None = no saves there.
    fn newest(&mut self) -> Result<Option<(String, i64)>, String>;
    /// The files of the set `newest` named, checked.
    fn fetch(&mut self, set: &str) -> Result<Files, String>;
    /// Makes these the newest set, checks that they arrived, and gives its name.
    fn send(&mut self, files: &Files) -> Result<String, String>;
}
/// Where a game keeps its saves on this PC.
pub trait Place { fn read(&self) -> Result<Files, String>; /// None = no file of this name belongs here.
    fn path(&self, name: &str) -> Option<PathBuf>; }

pub fn sha1(b: &[u8]) -> [u8; 20] { ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, b).as_ref().try_into().expect("20 bytes") }
pub fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
fn sums(f: &Files) -> BTreeMap<String, String> { f.iter().map(|(k, b)| (k.clone(), hex(&sha1(b)))).collect() }
#[derive(Default, Clone, PartialEq, Debug)] struct Known { set: String, files: BTreeMap<String, String> }

/// What a launch helper writes, on a line of its own after the log line with the reason, when saves could not be brought down or sent up: the app pops it up.
pub const NOT_FETCHED: &str = "zest-saves-not-fetched";
pub const NOT_SENT: &str = "zest-saves-not-sent";
/// The same way, what a start is doing (the words after it are shown in the menu), and that the game's own program is being started now.
pub const STEP: &str = "zest-step: ";
pub const STARTED: &str = "zest-started";

pub struct Rules<'a> { /// The store's name, for the log.
    pub who: &'static str, pub place: &'a dyn Place, /// What was the same on both sides last time.
    pub state: PathBuf, pub copies: PathBuf, pub user: &'a str, /// Kept beside the state.
    pub extra: Value }
/// A copy of saves that are about to be replaced; the last ten are kept.
pub fn keep_copy(copies: &std::path::Path, what: &str, f: &Files) -> Result<(), String> {
    if f.is_empty() { return Ok(()); }
    (|| { let base = format!("{}-{what}", crate::signins::now()); let mut d = copies.join(&base); let mut n = 1; while d.exists() { n += 1; d = copies.join(format!("{base}-{n}")); }
        for (k, b) in f { let p = d.join(k.replace(['%', ':'], "").trim_start_matches('/')); if let Some(x) = p.parent() { std::fs::create_dir_all(x)?; } std::fs::write(p, b)?; }
        let mut l: Vec<PathBuf> = std::fs::read_dir(copies)?.filter_map(|e| Some(e.ok()?.path())).filter(|p| p.is_dir()).collect(); l.sort(); for old in l.iter().rev().skip(10) { let _ = std::fs::remove_dir_all(old); } Ok(()) })().map_err(|e: std::io::Error| format!("Could not keep a copy of the saves: {e}"))
}
impl Rules<'_> {
    fn known(&self) -> Known {
        let v = std::fs::read_to_string(&self.state).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).filter(|v| v["user"] == self.user).unwrap_or_default();
        Known { set: v["set"].as_str().unwrap_or("").into(), files: v["files"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect() }
    }
    fn note(&self, set: &str, files: &Files) -> Result<(), String> { self.state.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(&self.state, json!({"user": self.user, "set": set, "files": sums(files), "spec": self.extra}).to_string())).map_err(|e| format!("Could not note the state of the saves: {e}")) }
    /// Every save here is in the cloud as it is (asks nobody).
    pub fn safe_in_cloud(&self) -> bool { let k = self.known(); !k.set.is_empty() && self.place.read().is_ok_and(|f| !f.is_empty() && sums(&f) == k.files) }
    /// Before a start: brings newer saves from the cloud, or says that a person has to choose. `choice` = their answer (true = the saves here).
    pub fn before(&self, c: &mut dyn Cloud, choice: Option<bool>) -> Result<Option<Differ>, String> {
        let here = self.place.read()?; let k = self.known(); let Some((set, made)) = c.newest()? else { return Ok(None) }; let (mine, theirs) = (sums(&here) != k.files, set != k.set);
        // what changed only here goes up after the game; with no saves here at all (deleted, a fresh folder) the cloud's come back, or the game's blank ones would go up over them
        if !theirs && choice.is_none() && !here.is_empty() { return Ok(None); }
        if choice == Some(true) { return self.send(c, &here).map(|_| None); }
        let mut new = c.fetch(&set)?; new.retain(|n, _| { let ok = self.place.path(n).is_some(); if !ok { log(&format!("{} saves: a cloud save does not belong to this game's folders and was left out", self.who)); } ok }); if new.is_empty() { return Ok(None); }
        if new.iter().all(|(n, b)| here.get(n) == Some(b)) { self.note(&set, &here)?; return Ok(None); }   // the same already
        if mine && !here.is_empty() && choice.is_none() {
            let t = here.keys().filter_map(|n| std::fs::metadata(self.place.path(n)?).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).max().unwrap_or(0); return Ok(Some(Differ { here: t, cloud: made }));
        }
        keep_copy(&self.copies, "here", &here)?;
        // files only here stay: the folder can hold more than saves
        (|| { for (n, b) in &new { let Some(p) = self.place.path(n) else { continue }; if let Some(d) = p.parent() { std::fs::create_dir_all(d)?; } let t = PathBuf::from(format!("{}.zest-part", p.display())); std::fs::write(&t, b)?; std::fs::rename(&t, &p)?; } Ok(()) })().map_err(|e: std::io::Error| format!("Could not write the saves: {e}"))?;
        log(&format!("{} saves: {} brought from the cloud", self.who, new.len())); self.note(&set, &self.place.read()?)?; Ok(None)
    }
    /// After the game: sends what changed. A cloud that changed meanwhile is left alone (the next start asks).
    pub fn after(&self, c: &mut dyn Cloud) -> Result<(), String> {
        let here = self.place.read()?; let k = self.known(); if here.is_empty() || sums(&here) == k.files { return Ok(()); }
        if c.newest()?.is_some_and(|n| n.0 != k.set) { return Err("the cloud has other saves; the next start asks which to keep".into()); } self.send(c, &here)
    }
    fn send(&self, c: &mut dyn Cloud, here: &Files) -> Result<(), String> {
        if here.is_empty() { return Err("There are no saves here to send.".into()); }
        let set = c.send(here)?; log(&format!("{} saves: {} sent to the cloud", self.who, here.len())); self.note(&set, here)
    }
}
