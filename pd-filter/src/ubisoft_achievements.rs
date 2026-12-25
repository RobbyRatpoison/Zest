//! Achievements of a Ubisoft game while Zest plays it: the game asks for its list and says what was earned, Ubisoft keeps the record. Zest passes on only what the game itself reports, and only
//! what Ubisoft does not have yet (so an older date stays). What could not be sent waits in the game's prefix and goes with the next start. Games without an `achievements_sync_id` have none.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use serde_json::{json, Value};
use crate::net::log;
use crate::ubisoft_account::{Demux, In, Out, Session, UbiErr};

const FILES: &str = "https://ubistatic3-a.akamaihd.net/orbit/uplay_launcher_3_0/assets/";

/// One value of the launcher's YAML about a game (`achievements_sync_id: AC3`).
fn value(config: &str, key: &str) -> Option<String> { config.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix(':').map(|v| v.trim().trim_matches(['"', '\'']).to_string())).filter(|v| !v.is_empty()) }
/// `number<tab>name<tab>description` per line.
fn names(text: &str) -> Vec<(u64, String, String)> {
    text.trim_start_matches('\u{feff}').lines().filter_map(|l| { let mut p = l.split('\t'); Some((p.next()?.trim().parse().ok()?, p.next()?.trim().to_string(), p.next().unwrap_or("").trim().to_string())) }).collect()
}

/// Ubisoft's record of one game: number and time.
pub trait Record: Send + Sync {
    fn read(&self) -> Result<BTreeMap<u64, u64>, String>;
    fn add(&self, l: &BTreeMap<u64, u64>) -> Result<(), String>;
}
pub struct Online { session: Session, id: String }
impl Online {
    fn product(&self) -> Out { Out::default().text(1, &self.id).text(2, "PC") }
    /// Ubisoft drops a connection now and then: tried again, further apart. Asking or sending the same twice changes nothing.
    fn call(&self, build: impl Fn(Out) -> Out) -> Result<Vec<u8>, String> {
        let mut r = Err(String::new());
        for wait in [0u64, 1000, 4000] {
            std::thread::sleep(std::time::Duration::from_millis(wait));
            r = (|| { let mut d = Demux::connect(&self.session)?; let mut v = d.open("achievements_service")?; d.call_bare(&mut v, &build) })().map_err(UbiErr::text); if r.is_ok() { break; }
        }
        r
    }
}
impl Record for Online {
    fn read(&self) -> Result<BTreeMap<u64, u64>, String> { let r = self.call(|q| q.msg(3, Out::default().text(1, &self.session.user_id).msg(2, self.product())))?; earned_in(&r).ok_or("Ubisoft gave no list of achievements.".into()) }
    fn add(&self, l: &BTreeMap<u64, u64>) -> Result<(), String> {
        let a = l.iter().fold(Out::default(), |o, (id, t)| o.msg(1, Out::default().int(1, *id).int(2, *t)));
        let r = self.call(|q| q.msg(4, Out::default().msg(1, Out::default().msg(1, Out::default().msg(1, self.product()).msg(2, a.clone())))))?;
        if In::parse(&r).is_some_and(|r| r.has(4)) { Ok(()) } else { Err("Ubisoft did not take the achievement.".into()) }
    }
}
fn earned_in(r: &[u8]) -> Option<BTreeMap<u64, u64>> {
    let r = In::parse(r)?; let blob = r.msg(3)?.msg(2).unwrap_or_default();
    Some(blob.all(1).into_iter().filter_map(In::parse).filter_map(|p| p.msg(2)).flat_map(|a| a.all(1).into_iter().filter_map(In::parse).map(|a| (a.int(1), a.int(2))).collect::<Vec<_>>()).filter(|a| a.0 != 0).collect())
}

#[derive(Default)]
struct State { earned: BTreeMap<u64, u64>, waiting: BTreeMap<u64, u64> }
pub struct Achievements { list: Vec<(u64, String, String)>, user: String, file: PathBuf, state: Mutex<State>, sending: Mutex<()>, record: Box<dyn Record> }
impl Achievements {
    /// None = the game has none, or Ubisoft's list of them could not be had (the game is then told they are unavailable).
    pub fn of(http: &dyn crate::net::Http, session: &Session, config: &str, prefix: &Path) -> Option<Arc<Achievements>> {
        let (id, file) = (value(config, "achievements_sync_id")?, value(config, "achievements")?);
        if !file.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') { return None; }
        // kept in the prefix, so it is fetched once
        let (zip, text) = (prefix.join("zest/achievements.zip"), prefix.join(format!("zest/achievements-{file}.txt")));
        let list = (|| {
            if !text.is_file() {
                let (c, b) = http.get_bytes(&format!("{FILES}{file}"), &[], std::time::Duration::from_secs(15)).map_err(|e| e.0)?; if c != 200 { return Err(format!("HTTP {c}")); }
                std::fs::create_dir_all(prefix.join("zest")).and_then(|_| std::fs::write(&zip, b)).map_err(|e| e.to_string())?;
                let r = crate::archive::extract_entry(&zip, "en-US_loc.txt", &text); let _ = std::fs::remove_file(&zip); r?;
            }
            std::fs::read(&text).map(|t| names(&String::from_utf8_lossy(&t))).map_err(|e| e.to_string())
        })();
        match list { Ok(l) if !l.is_empty() => Some(Self::new(l, session.user_id.clone(), prefix.join("zest/achievements.json"), Box::new(Online { session: session.clone(), id }))), r => { log(&format!("Ubisoft achievements: no list ({})", r.err().unwrap_or("empty".into()))); None } }
    }
    fn new(list: Vec<(u64, String, String)>, user: String, file: PathBuf, record: Box<dyn Record>) -> Arc<Self> {
        // what an earlier run could not send, for this account only
        let waiting = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).filter(|v| v["user"] == user.as_str())
            .and_then(|v| Some(v["waiting"].as_array()?.iter().filter_map(|x| Some((x[0].as_u64()?, x[1].as_u64()?))).collect::<BTreeMap<_, _>>())).unwrap_or_default();
        Arc::new(Achievements { list, user, file, state: Mutex::new(State { earned: waiting.clone(), waiting }), sending: Mutex::new(()), record })
    }
    fn keep(&self, s: &State) {
        let r = if s.waiting.is_empty() { if self.file.exists() { std::fs::remove_file(&self.file) } else { Ok(()) } } else { std::fs::write(&self.file, json!({"user": self.user, "waiting": s.waiting.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>()}).to_string()) };
        if let Err(e) = r { log(&format!("Ubisoft achievements: could not keep what waits: {e}")); }
    }
    /// Reads Ubisoft's record and sends what waits and is not in it.
    pub fn sync(&self) {
        let _one = self.sending.lock().unwrap_or_else(|e| e.into_inner());
        let r = (|| { let had = self.record.read()?; let new: BTreeMap<u64, u64> = { let mut s = self.state.lock().unwrap(); s.earned.extend(had.iter()); s.waiting.iter().filter(|(k, _)| !had.contains_key(k)).map(|(k, t)| (*k, *t)).collect() };
            // the whole record goes along: nothing says whether Ubisoft adds to it or replaces it
            if !new.is_empty() { let mut all = had.clone(); all.extend(new.iter()); self.record.add(&all)?; let now = self.record.read()?; if let Some(k) = new.keys().find(|k| !now.contains_key(k)) { return Err(format!("number {k} is not in Ubisoft's record after sending")); } log(&format!("Ubisoft achievements: {} sent", new.len())); }
            let mut s = self.state.lock().unwrap(); s.waiting.retain(|k, _| !had.contains_key(k) && !new.contains_key(k)); self.keep(&s); Ok::<(), String>(()) })();
        if let Err(e) = r { log(&format!("Ubisoft achievements: {e} (tried again later)")); }
    }
    /// The game says one was earned. True = it is one of the game's; `now` = when.
    fn earn(&self, id: u64, now: u64) -> (bool, bool) {
        if !self.list.iter().any(|a| a.0 == id) { return (false, false); }
        let mut s = self.state.lock().unwrap(); if s.earned.contains_key(&id) { return (true, false); }
        s.earned.insert(id, now); s.waiting.insert(id, now); self.keep(&s); (true, true)
    }
    /// The answer to a game's message about achievements, None = not one this knows.
    pub fn answer(self: &Arc<Self>, a: &In) -> Option<Out> {
        let e = Out::default;
        if let Some(q) = a.msg(1) {
            let r = e().int(1, q.int(1)); let who = q.text(3); if !who.is_empty() && who != self.user { return Some(e().msg(1, r.int(2, 8))); }   // someone else's are not known here
            let s = self.state.lock().unwrap();
            return Some(e().msg(1, self.list.iter().filter(|x| q.int(2) == 0 || s.earned.contains_key(&x.0)).fold(r.int(2, 1), |r, (id, name, text)| { let t = s.earned.get(id); r.msg(3, e().int(1, *id).text(2, name).text(3, text).int(4, u64::from(t.is_some())).int(5, t.copied().unwrap_or(0))) })));
        }
        let q = a.msg(3)?; let (known, new) = self.earn(q.int(2), crate::signins::now().max(0) as u64);
        if new { log(&format!("Ubisoft achievements: the game says number {} was earned", q.int(2))); let me = self.clone(); std::thread::spawn(move || me.sync()); }
        Some(e().msg(3, e().int(1, q.int(1)).int(2, if known { 1 } else { 8 })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default, Clone)] struct Fake { has: Arc<Mutex<BTreeMap<u64, u64>>>, down: Arc<std::sync::atomic::AtomicBool> }
    impl Record for Fake {
        fn read(&self) -> Result<BTreeMap<u64, u64>, String> { if self.down.load(std::sync::atomic::Ordering::Relaxed) { Err("offline".into()) } else { Ok(self.has.lock().unwrap().clone()) } }
        fn add(&self, l: &BTreeMap<u64, u64>) -> Result<(), String> { *self.has.lock().unwrap() = l.clone(); Ok(()) }   // the worse case: it replaces
    }
    #[test] fn what_a_game_reports_reaches_ubisoft_once_and_older_dates_stay() {
        let d = std::env::temp_dir().join(format!("zest_ubi_ach_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap(); let f = d.join("a.json");
        let list = names("\u{feff}1\tRude Awakening\tRe-Enter the Animus.\r\n2\tDaddy Dearest\tStadium.\r\n3\tC\tD\r\n"); assert_eq!((list.len(), list[1].1.as_str()), (3, "Daddy Dearest"));
        let net = Fake::default(); net.has.lock().unwrap().insert(1, 1482560832); let down = |b| net.down.store(b, std::sync::atomic::Ordering::Relaxed);
        let open = |u: &str| Achievements::new(list.clone(), u.into(), f.clone(), Box::new(net.clone()));
        down(true); let a = open("U"); assert_eq!((a.earn(1, 50), a.earn(2, 60), a.earn(2, 70), a.earn(9, 80)), ((true, true), (true, true), (true, false), (false, false)));
        a.sync(); assert!(f.is_file(), "it waits while offline"); drop(a);
        assert!(open("other").state.lock().unwrap().waiting.is_empty(), "never on another account");
        down(false); let a = open("U"); a.sync(); assert_eq!(*net.has.lock().unwrap(), BTreeMap::from([(1, 1482560832), (2, 60)])); assert!(!f.exists());
        let ask = |only: u64| { let r = a.answer(&In::parse(&Out::default().msg(1, Out::default().int(1, 4).int(2, only)).done()).unwrap()).unwrap().done(); let r = In::parse(&r).unwrap().msg(1).unwrap(); (r.int(2), r.all(3).into_iter().map(|x| { let x = In::parse(x).unwrap(); (x.int(1), x.int(4)) }).collect::<Vec<_>>()) };
        assert_eq!((ask(0), ask(1)), ((1, vec![(1, 1), (2, 1), (3, 0)]), (1, vec![(1, 1), (2, 1)]))); let _ = std::fs::remove_dir_all(&d);
    }
    #[test] fn the_launchers_text_says_which_games_have_them() { let c = "root:\n  uplay:\n    achievements: e58f\n    achievements_sync_id: AC3\n"; assert_eq!((value(c, "achievements"), value(c, "achievements_sync_id"), value("a: b", "achievements")), (Some("e58f".into()), Some("AC3".into()), None)); }
}
