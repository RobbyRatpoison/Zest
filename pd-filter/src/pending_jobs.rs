//! Jobs that were cut off (Zest quit, crashed or updated while they ran or waited in the queue) continue at the next start.
//!
//! Each library database has a small file beside it (`games_<id>.db` -> `games_<id>.pending.json`) listing the jobs that are running or queued: the kind, the
//! status-line label, the store (a store sync) and the games still left. A job is added when it starts or is queued, its list shrinks as games finish (saved every
//! few seconds, not after every game), and it is removed when it ends or the user cancels it. What is left in the file at the next start is read before any job
//! of that run is recorded, and queued again shortly after.
//! A job that gave up (a rate limit that never cleared) keeps what it had left, so it is tried again next time rather than lost.
//! The file is written whole each time (a temporary file renamed over it), from the UI thread and from a store sync's thread, so one lock covers every write.
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: u64,
    /// The job kind's stable name (`sync::Kind::name` in the app).
    pub kind: String,
    pub label: String,
    /// The store of a store sync.
    pub platform: Option<String>,
    /// The games still to do (empty for a store sync, which is one task).
    pub appids: Vec<i64>,
    /// What the person picked for an install (`sources::install_picks`), else null.
    pub picks: Value,
    /// Cancelled by the person: not queued at the next start, kept until what it had left is asked for again (`release`, `continue_asked`).
    pub held: bool,
    /// Queued by a sync (not started by hand): the store's next sync continues it.
    pub auto: bool,
    /// The games the job was first asked to do, to recognize the same job being run again.
    pub asked: Vec<i64>,
}

/// The file beside a library database.
pub fn path_for(db: &Path) -> PathBuf {
    let stem = db.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "games".into());
    db.with_file_name(format!("{stem}.pending.json"))
}

fn read(path: &Path) -> Vec<Entry> {
    let Ok(text) = std::fs::read_to_string(path) else { return vec![] };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return vec![] };
    v.get("jobs").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|j| Some(Entry {
        id: j.get("id")?.as_u64()?,
        kind: j.get("kind")?.as_str()?.to_string(),
        label: j.get("label").and_then(|l| l.as_str()).unwrap_or("").to_string(),
        platform: j.get("platform").and_then(|p| p.as_str()).map(String::from),
        appids: j.get("appids").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|x| x.as_i64()).collect()).unwrap_or_default(),
        picks: j.get("picks").cloned().unwrap_or(Value::Null),
        held: j.get("held").and_then(Value::as_bool).unwrap_or(false),
        auto: j.get("auto").and_then(Value::as_bool).unwrap_or(false),
        asked: j.get("asked").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|x| x.as_i64()).collect()).unwrap_or_default(),
    })).collect()).unwrap_or_default()
}

fn write(path: &Path, jobs: &[Entry]) {
    if jobs.is_empty() { let _ = std::fs::remove_file(path); return; }
    let body = json!({ "jobs": jobs.iter().map(|e| json!({ "id": e.id, "kind": e.kind, "label": e.label, "platform": e.platform, "appids": e.appids, "picks": e.picks, "held": e.held, "auto": e.auto, "asked": e.asked })).collect::<Vec<_>>() });
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, body.to_string()).is_ok() { let _ = std::fs::rename(&tmp, path); }
}

/// Records a job (running or queued) and returns its id.
pub fn add(db: &Path, kind: &str, label: &str, platform: Option<&str>, appids: &[i64]) -> u64 { add_with(db, kind, label, platform, appids, Value::Null) }
pub fn add_with(db: &Path, kind: &str, label: &str, platform: Option<&str>, appids: &[i64], picks: Value) -> u64 {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = path_for(db);
    let mut jobs = read(&path);
    let id = jobs.iter().map(|e| e.id).max().unwrap_or(0) + 1;
    jobs.push(Entry { id, kind: kind.into(), label: label.into(), platform: platform.map(String::from), appids: appids.to_vec(), picks, held: false, auto: false, asked: appids.to_vec() });
    write(&path, &jobs);
    id
}

/// The user cancelled a job: what it had left is kept, on hold. Held jobs of the same kind and store are merged into one.
pub fn hold(db: &Path, id: u64, left: &[i64], auto: bool) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = path_for(db);
    let mut jobs = read(&path);
    let Some(i) = jobs.iter().position(|e| e.id == id) else { return };
    let mut job = jobs.remove(i);
    if !left.is_empty() {
        job.appids = left.to_vec(); job.held = true; job.auto = auto;
        jobs.retain(|e| {
            let same = e.held && e.auto == auto && e.kind == job.kind && e.platform == job.platform;
            if same {
                for a in &e.appids { if !job.appids.contains(a) { job.appids.push(*a); } }
                for a in &e.asked { if !job.asked.contains(a) { job.asked.push(*a); } }
            }
            !same
        });
        jobs.push(job);
    }
    write(&path, &jobs);
}

/// A sync ended: the held jobs that came from syncs, narrowed to the games `theirs` accepts, are taken off hold and returned to be queued. The other games stay held.
pub fn release(db: &Path, theirs: &dyn Fn(i64) -> bool) -> Vec<Entry> {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = path_for(db);
    let mut jobs = read(&path);
    let mut next = jobs.iter().map(|e| e.id).max().unwrap_or(0);
    let (mut out, mut rest) = (vec![], vec![]);
    for e in jobs.iter_mut().filter(|e| e.held && e.auto) {
        let (now, later): (Vec<i64>, Vec<i64>) = e.appids.iter().partition(|a| theirs(**a));
        if now.is_empty() { continue; }
        if !later.is_empty() { next += 1; rest.push(Entry { id: next, appids: later, ..e.clone() }); }
        e.appids = now; e.held = false;
        out.push(e.clone());
    }
    if out.is_empty() { return out; }
    jobs.extend(rest);
    write(&path, &jobs);
    out
}

/// A job started by hand. If it is a cancelled one asked for again (the same games), its held entry goes and what was left is returned. Otherwise None, and the
/// games about to be done are taken off any held job of that kind.
pub fn continue_asked(db: &Path, kind: &str, appids: &[i64]) -> Option<Vec<i64>> {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = path_for(db);
    let mut jobs = read(&path);
    let sorted = |v: &[i64]| { let mut v = v.to_vec(); v.sort_unstable(); v };
    let want = sorted(appids);
    if let Some(i) = jobs.iter().position(|e| e.held && !e.auto && e.kind == kind && sorted(&e.asked) == want) {
        let e = jobs.remove(i);
        write(&path, &jobs);
        return Some(e.appids);
    }
    let doing: std::collections::HashSet<i64> = appids.iter().copied().collect();
    for e in jobs.iter_mut().filter(|e| e.held && e.kind == kind) { e.appids.retain(|a| !doing.contains(a)); }
    jobs.retain(|e| !e.held || !e.appids.is_empty());
    write(&path, &jobs);
    None
}

/// The games a job was first asked to do, when its own list is only what was left of them.
pub fn set_asked(db: &Path, id: u64, asked: &[i64]) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = path_for(db);
    let mut jobs = read(&path);
    let Some(j) = jobs.iter_mut().find(|j| j.id == id) else { return };
    j.asked = asked.to_vec();
    write(&path, &jobs);
}

/// Writes a leftover from `load_all` back as it is re-queued (it keeps its id; its list may have been narrowed).
pub fn put_back(db: &Path, e: &Entry) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = path_for(db);
    let mut jobs = read(&path);
    jobs.retain(|j| j.id != e.id);
    jobs.push(e.clone());
    write(&path, &jobs);
}

/// The games a job still has left.
pub fn set_remaining(db: &Path, id: u64, appids: &[i64]) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = path_for(db);
    let mut jobs = read(&path);
    let Some(j) = jobs.iter_mut().find(|j| j.id == id) else { return };
    if j.appids == appids { return; }
    j.appids = appids.to_vec();
    write(&path, &jobs);
}

/// The job ended or was cancelled: it is not continued.
pub fn remove(db: &Path, id: u64) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = path_for(db);
    let mut jobs = read(&path);
    let n = jobs.len();
    jobs.retain(|j| j.id != id);
    if jobs.len() != n { write(&path, &jobs); }
}

/// At start, before any job of this run is recorded: every job left over from the last run, oldest first. They stay in the file (a quit before they are queued
/// again loses nothing); the app later re-queues each with `put_back` or drops it with `remove`.
pub fn load_all(db: &Path) -> Vec<Entry> {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut jobs = read(&path_for(db));
    jobs.sort_by_key(|e| e.id);
    jobs
}

/// Which games of a job are still to do, from its progress events. A game counts as done once it has finished `passes` times (a batch re-scrape reads every game in
/// two passes and reports each game once per pass); a failed game counts as done too (trying it again at every start would fail again).
pub struct Progress { left: Vec<i64>, seen: HashMap<i64, u8>, passes: u8, changed: bool }
impl Progress {
    pub fn new(appids: &[i64], passes: u8) -> Progress { Progress { left: appids.to_vec(), seen: HashMap::new(), passes: passes.max(1), changed: false } }
    /// A game reported done or failed (`0` = an event that names no game, ignored).
    pub fn finished(&mut self, appid: i64) {
        if appid == 0 { return; }
        let n = self.seen.entry(appid).or_insert(0); *n += 1;
        if *n >= self.passes { let before = self.left.len(); self.left.retain(|a| *a != appid); self.changed |= self.left.len() != before; }
    }
    pub fn left(&self) -> &[i64] { &self.left }
    /// True once since the last call when the list shrank.
    pub fn take_changed(&mut self) -> bool { std::mem::take(&mut self.changed) }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tmpdb(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zest-pending-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap();
        d.join("games_765.db")
    }
    #[test] fn a_cancelled_sync_job_waits_for_the_next_sync_of_its_store() {
        let db = tmpdb("held");
        let id = add(&db, "art", "Art", None, &[1, 2, -3]);
        hold(&db, id, &[2, -3], true);
        assert!(load_all(&db)[0].held);
        let back = release(&db, &|a| a > 0);
        assert_eq!((back.len(), back[0].appids.clone(), back[0].held), (1, vec![2], false));
        let all = load_all(&db);
        assert_eq!(all.iter().filter(|e| e.held).map(|e| e.appids.clone()).collect::<Vec<_>>(), vec![vec![-3]], "the other store's game stays held");
    }
    #[test] fn a_cancelled_job_run_again_does_only_what_was_left() {
        let db = tmpdb("again");
        let id = add(&db, "rescrape", "Re-scraping", None, &[1, 2, 3]);
        hold(&db, id, &[3], false);
        assert!(release(&db, &|_| true).is_empty(), "a job started by hand waits to be asked for");
        assert_eq!(continue_asked(&db, "rescrape", &[3, 2, 1]), Some(vec![3]));
        assert!(load_all(&db).is_empty());
    }
    #[test] fn an_install_keeps_what_was_picked_for_it() {
        let db = tmpdb("picks");
        crate::sources::set_dlc_choice(-4711, vec!["a".into(), "b".into()]); crate::sources::set_install_choice(-4711, "linux");
        add_with(&db, "install", "Installing X", Some("gog"), &[-4711], crate::sources::install_picks(-4711));
        assert_eq!((crate::sources::take_dlc_choice(-4711).unwrap().len(), crate::sources::take_install_choice(-4711).as_deref()), (2, Some("linux")), "saving takes nothing away");
        let e = load_all(&db).remove(0); crate::sources::restore_picks(-4711, &e.picks);
        assert_eq!((crate::sources::take_dlc_choice(-4711), crate::sources::take_install_choice(-4711).as_deref()), (Some(vec!["a".into(), "b".into()]), Some("linux")));
        crate::sources::restore_picks(-4712, &crate::sources::install_picks(-4712)); assert_eq!(crate::sources::take_dlc_choice(-4712), None, "nothing picked stays nothing picked");
    }
    #[test] fn jobs_are_recorded_shrunk_removed_and_taken_back_at_start() {
        let db = tmpdb("cycle");
        assert_eq!(path_for(&db).file_name().unwrap(), "games_765.pending.json");
        let a = add(&db, "art", "Art for new games", None, &[1, 2, 3]);
        let b = add(&db, "plugin_sync", "Syncing GOG", Some("gog"), &[]);
        let c = add(&db, "hltb", "HLTB", None, &[7]);
        assert!(a < b && b < c);
        set_remaining(&db, a, &[3]);
        remove(&db, c);
        let back = load_all(&db);
        assert_eq!(back.iter().map(|e| (e.id, e.kind.as_str(), e.appids.clone())).collect::<Vec<_>>(), vec![(a, "art", vec![3]), (b, "plugin_sync", vec![])]);
        assert_eq!(back[1].platform.as_deref(), Some("gog"));
        assert_eq!(load_all(&db), back, "loading leaves them in the file");
        // the next run: a job of its own is recorded before the leftovers are re-queued, and gets a new id
        let mine = add(&db, "hltb", "new", None, &[9]);
        assert!(mine > b);
        let mut shorter = back[0].clone(); shorter.appids = vec![]; put_back(&db, &shorter);
        remove(&db, b);
        assert_eq!(load_all(&db).iter().map(|e| (e.id, e.appids.clone())).collect::<Vec<_>>(), vec![(a, vec![]), (mine, vec![9])], "put back keeps the id, the run's own job stays");
        remove(&db, a); remove(&db, mine);
        assert!(!path_for(&db).exists(), "an empty list leaves no file");
        remove(&db, 999);
        assert!(!path_for(&db).exists());
    }
    #[test] fn a_damaged_file_is_ignored() {
        let db = tmpdb("bad");
        std::fs::write(path_for(&db), "{not json").unwrap();
        assert!(load_all(&db).is_empty());
        let id = add(&db, "art", "x", None, &[5]);
        assert_eq!(load_all(&db).iter().map(|e| e.id).collect::<Vec<_>>(), vec![id]);
    }
    #[test] fn a_game_is_done_after_every_pass_and_failures_count() {
        let mut p = Progress::new(&[10, 20, 30], 2);
        p.finished(10); assert_eq!(p.left(), [10, 20, 30]); assert!(!p.take_changed(), "first pass only");
        p.finished(10); assert_eq!(p.left(), [20, 30]); assert!(p.take_changed()); assert!(!p.take_changed());
        p.finished(0); assert_eq!(p.left(), [20, 30], "an event with no game changes nothing");
        let mut q = Progress::new(&[1, 2], 1); q.finished(2); assert_eq!(q.left(), [1]);
    }
}
