//! Cover files left behind by a removed game. A non-Steam game gets the next id below the lowest one, so after the lowest games are removed their ids are
//! handed out again, and a file still lying there would be taken for the new game's cover. (PlayDate left such files when a plugin was removed with its
//! games, and its import brought them along.) They are deleted: the right pictures can be fetched again, and one the user chose has a recorded origin.

use rusqlite::{Connection, OpenFlags};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// (art folder, the column that says where that picture came from)
pub const KINDS: [(&str, &str); 3] = [("vertical", "vertical_art_source"), ("horizontal", "horizontal_art_source"), ("icons", "icon_source")];
/// The `state.json` key that says the one-time check has run.
pub const CHECKED_KEY: &str = "art_leftovers_checked";

pub fn file(root: &Path, kind: &str, appid: i64) -> PathBuf { root.join("static/img/library").join(kind).join(format!("{appid}.jpg")) }

fn remove(root: &Path, kind: &str, appid: i64) -> bool { std::fs::remove_file(file(root, kind, appid)).is_ok() }

/// Called when `appid` is given to a new game: whatever pictures are already stored under it are another game's.
pub fn free_id(c: &Connection, appid: i64) {
    let Some(root) = c.path().filter(|p| !p.is_empty()).and_then(|p| Path::new(p).parent()) else { return };
    for (kind, _) in KINDS { remove(root, kind, appid); }
    remove(root, "hero", appid);
}

fn day_start(date: &str) -> Option<u64> {
    let mut p = date.get(..10)?.split('-').map(|x| x.parse::<i64>().ok());
    let (y, m, d) = (p.next()??, p.next()??, p.next()??);
    crate::sources::itch_io::utc_ts(y, m, d, 0, 0, 0).and_then(|t| u64::try_from(t).ok())
}

/// The pictures in `root` that were there well before their game's art was fetched and have no recorded origin: (appid, index into `KINDS`).
/// The fetch found a file and kept it. Copying a file gives it a new time, so this only sees folders that kept their times.
pub fn stale(c: &Connection, root: &Path) -> Vec<(i64, usize)> {
    let mut out = vec![];
    for (i, (kind, column)) in KINDS.iter().enumerate() {
        let Ok(mut st) = c.prepare(&format!("SELECT appid, art_fetched FROM games WHERE appid < 0 AND COALESCE({column}, '') = ''")) else { continue };
        let rows: Vec<(i64, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?))).into_iter().flatten().flatten().collect();
        for (appid, fetched) in rows {
            let Some(day) = day_start(&fetched) else { continue };
            let written = std::fs::metadata(file(root, kind, appid)).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
            if written.is_some_and(|t| t.as_secs() + 2 * 86400 < day) { out.push((appid, i)); }
        }
    }
    out
}

fn read_only(db: &Path) -> Option<Connection> { Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok() }

/// The art files of a PlayDate folder an import should leave behind: those of non-Steam ids no library has a game for, and stale ones.
/// Also the games (per database file name) whose pictures were left out as stale, to be fetched again.
pub fn not_to_import(from: &Path, dbs: &[PathBuf]) -> (std::collections::HashSet<PathBuf>, BTreeMap<String, Vec<i64>>) {
    let (mut known, mut bad, mut again) = (std::collections::HashSet::new(), vec![], BTreeMap::<String, Vec<i64>>::new());
    for db in dbs {
        // a library that cannot be read means nothing can be called unused
        let Some(c) = read_only(db) else { return Default::default() };
        let Ok(ids) = c.prepare("SELECT appid FROM games WHERE appid < 0").and_then(|mut s| s.query_map([], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()) else { return Default::default() };
        known.extend(ids);
        let name = db.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        for (appid, i) in stale(&c, from) {
            bad.push(file(from, KINDS[i].0, appid));
            let v = again.entry(name.clone()).or_default(); if !v.contains(&appid) { v.push(appid); }
        }
    }
    for (kind, _) in KINDS {
        for e in std::fs::read_dir(from.join("static/img/library").join(kind)).into_iter().flatten().flatten() {
            let p = e.path();
            if p.file_stem().and_then(|s| s.to_str()?.parse::<i64>().ok()).is_some_and(|a| a < 0 && !known.contains(&a)) { bad.push(p); }
        }
    }
    (bad.into_iter().collect(), again)
}

/// Marks games as not having had their art fetched, so the art job takes them again.
pub fn fetch_again(db: &Path, appids: &[i64]) {
    let Ok(c) = Connection::open(db) else { return };
    c.busy_timeout(std::time::Duration::from_secs(10)).ok();
    for a in appids { let _ = c.execute("UPDATE games SET art_fetched = '0' WHERE appid = ?", [a]); }
}

fn same_file(a: &Path, b: &Path) -> bool { matches!((std::fs::read(a), std::fs::read(b)), (Ok(x), Ok(y)) if x == y) }

/// Deletes the stale pictures of one library in `root`, and those it copied unchanged from a PlayDate folder where they are stale. Returns the games.
fn repair_library(root: &Path, db: &Path, playdate: &[PathBuf]) -> Vec<i64> {
    let Some(c) = read_only(db) else { return vec![] };
    let mut found = stale(&c, root);
    for dir in playdate {
        let Some(old) = db.file_name().and_then(|n| read_only(&dir.join(n))) else { continue };
        for (appid, i) in stale(&old, dir) {
            let (kind, column) = KINDS[i];
            // the same game, still without an origin here, and still the very picture that was copied
            let id = |c: &Connection| c.query_row(&format!("SELECT COALESCE(platform, '') || ':' || COALESCE(platform_id, '') FROM games WHERE appid = ? AND COALESCE({column}, '') = ''"), [appid], |r| r.get::<_, String>(0)).ok();
            if id(&c).is_some_and(|mine| Some(mine) == id(&old)) && same_file(&file(root, kind, appid), &file(dir, kind, appid)) { found.push((appid, i)); }
        }
    }
    drop(c);
    let mut games = vec![];
    for (appid, i) in found { if remove(root, KINDS[i].0, appid) && !games.contains(&appid) { games.push(appid); } }
    games.sort_unstable();
    if !games.is_empty() { fetch_again(db, &games); }
    games
}

/// The one-time check of a data folder, before anything is drawn from it. The affected games get a queued art job, which the start resumes.
pub fn repair_once(root: &Path, playdate: &[PathBuf]) {
    let state = root.join("state.json");
    let Some(mut v) = std::fs::read_to_string(&state).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).filter(|v| v.is_object()) else { return };
    if v[CHECKED_KEY].as_bool() == Some(true) { return; }
    for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let db = e.path();
        if !db.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("games_") && n.ends_with(".db")) { continue; }
        let games = repair_library(root, &db, playdate);
        if games.is_empty() { continue; }
        crate::net::log(&format!("art: removed leftover pictures of another game for {} game(s), fetching theirs: {games:?}", games.len()));
        crate::pending_jobs::add(&db, "art", "Artwork", None, &games);
    }
    v[CHECKED_KEY] = serde_json::Value::Bool(true);
    let _ = crate::account::write_json(&state, &v);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tmp(tag: &str) -> PathBuf { let d = std::env::temp_dir().join(format!("zest_leftover_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(d.join("static/img/library/vertical")).unwrap(); d }
    fn picture(root: &Path, appid: i64, days_old: u64) {
        let p = file(root, "vertical", appid); std::fs::write(&p, format!("picture {appid}")).unwrap();
        // art_fetched below is 2026-10-08
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(day_start("2026-10-08").unwrap() - days_old * 86400 + 3600);
        std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }
    fn library(root: &Path) -> PathBuf {
        let db = root.join("games_1.db");
        Connection::open(&db).unwrap().execute_batch("CREATE TABLE games (appid INTEGER PRIMARY KEY, platform TEXT, platform_id TEXT, art_fetched TEXT, vertical_art_source TEXT, horizontal_art_source TEXT, icon_source TEXT);
            INSERT INTO games VALUES (-1, 'epic_games', 'a', '2026-10-08', NULL, NULL, NULL), (-2, 'epic_games', 'b', '2026-10-08', 'custom', NULL, NULL), (-3, 'xbox', 'c', '2026-10-08', NULL, NULL, NULL), (5, 'steam', '', '2026-10-08', NULL, NULL, NULL);").unwrap();
        db
    }
    #[test]
    fn only_old_pictures_of_unknown_origin_are_stale_and_are_removed() {
        let d = tmp("own"); let db = library(&d);
        picture(&d, -1, 30); picture(&d, -2, 30); picture(&d, -3, 0); picture(&d, 5, 30);
        std::fs::write(d.join("state.json"), "{}").unwrap();
        repair_once(&d, &[]);
        assert!(!file(&d, "vertical", -1).exists());
        assert!(file(&d, "vertical", -2).exists() && file(&d, "vertical", -3).exists() && file(&d, "vertical", 5).exists());
        let c = Connection::open(&db).unwrap();
        assert_eq!(c.query_row("SELECT art_fetched FROM games WHERE appid = -1", [], |r| r.get::<_, String>(0)).unwrap(), "0");
        assert_eq!(crate::pending_jobs::path_for(&db).exists(), true);
        picture(&d, -3, 30); repair_once(&d, &[]); assert!(file(&d, "vertical", -3).exists(), "runs once");
        free_id(&c, -3); assert!(!file(&d, "vertical", -3).exists());
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn a_copy_is_judged_by_the_folder_it_came_from() {
        let (old, new) = (tmp("old"), tmp("new")); library(&old); library(&new);
        picture(&old, -1, 30); picture(&old, -3, 30); picture(&old, -9, 0);
        let (bad, again) = not_to_import(&old, &[old.join("games_1.db")]);
        assert_eq!(bad.len(), 3, "{bad:?}");
        assert_eq!(again["games_1.db"].len(), 2);
        // already imported: -1 is still the copied picture, -3 was replaced since
        std::fs::copy(file(&old, "vertical", -1), file(&new, "vertical", -1)).unwrap();
        std::fs::write(file(&new, "vertical", -3), "a newer one").unwrap();
        assert_eq!(repair_library(&new, &new.join("games_1.db"), &[old.clone()]), vec![-1]);
        assert!(file(&old, "vertical", -1).exists() && file(&new, "vertical", -3).exists());
        let _ = (std::fs::remove_dir_all(&old), std::fs::remove_dir_all(&new));
    }
    /// `ZEST_LEFTOVER_ROOT=<a copy of a data folder> cargo test -p pd-filter leftover_real -- --ignored --nocapture`
    #[test] #[ignore]
    fn leftover_real() {
        let root = PathBuf::from(std::env::var("ZEST_LEFTOVER_ROOT").unwrap());
        for e in std::fs::read_dir(&root).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "db")) {
            if let Some(c) = read_only(&e) { println!("{}: {:?}", e.display(), stale(&c, &root)); }
        }
    }
}
