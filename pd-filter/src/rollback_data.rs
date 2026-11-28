//! The data half of an update rollback, shared by every kind of install (program swap, Windows installer, Flatpak).
//! Before an update, `snapshot` copies the library databases (`VACUUM INTO`: a consistent copy while Zest runs) and the settings files of the data
//! folder into `.rollback/data`. If the new version fails to start twice, its watchdog calls `restore` (the Flatpak one does the same in shell):
//! the `-wal`/`-shm` files go first, or SQLite would replay the failed version's leftover writes onto the restored database, then the copies go back.
//! A healthy start deletes the snapshot (`rollback_marker::mark_healthy`). Nothing the user did is lost: a rollback only happens when the new version
//! never got as far as showing its first page.
use std::path::{Path, PathBuf};

pub fn dir(root: &Path) -> PathBuf { root.join(".rollback/data") }

/// The files a snapshot covers: the databases and the settings files at the top of the data folder (covers, logs and the lock file are not data to roll back).
fn wanted(name: &str) -> Option<bool> {
    let n = name.to_ascii_lowercase();
    if n.ends_with(".db") { return Some(true); }
    if n.ends_with(".json") { return Some(false); }
    None
}

/// Copies the data into `.rollback/data` (replacing an older snapshot). Returns how many files were copied. On an error nothing half-made is left behind.
pub fn snapshot(root: &Path) -> Result<usize, String> {
    let to = dir(root);
    let _ = std::fs::remove_dir_all(&to);
    std::fs::create_dir_all(&to).map_err(|e| format!("could not make {}: {e}", to.display()))?;
    let r = (|| {
        let mut n = 0;
        for e in std::fs::read_dir(root).map_err(|e| e.to_string())?.flatten() {
            let p = e.path();
            if !p.is_file() { continue; }
            let name = e.file_name().to_string_lossy().to_string();
            let Some(is_db) = wanted(&name) else { continue };
            let dest = to.join(&name);
            if is_db {
                let c = rusqlite::Connection::open_with_flags(&p, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| format!("{name}: {e}"))?;
                c.busy_timeout(std::time::Duration::from_secs(10)).map_err(|e| format!("{name}: {e}"))?;
                c.execute("VACUUM INTO ?1", [dest.to_string_lossy().to_string()]).map_err(|e| format!("{name}: {e}"))?;
            } else {
                std::fs::copy(&p, &dest).map_err(|e| format!("{name}: {e}"))?;
            }
            n += 1;
        }
        Ok(n)
    })();
    if r.is_err() { let _ = std::fs::remove_dir_all(&to); }
    r
}

/// Puts the snapshot back over the data folder and removes it. Returns how many files were restored (0 = there was no snapshot).
pub fn restore(root: &Path) -> Result<usize, String> {
    let from = dir(root);
    let Ok(rd) = std::fs::read_dir(&from) else { return Ok(0) };
    let files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    let mut n = 0;
    let mut errors = vec![];
    for f in &files {
        let name = f.file_name().unwrap_or_default().to_string_lossy().to_string();
        if name.to_ascii_lowercase().ends_with(".db") {
            for s in ["-wal", "-shm", "-journal"] { let _ = std::fs::remove_file(root.join(format!("{name}{s}"))); }
        }
        match std::fs::copy(f, root.join(&name)) { Ok(_) => n += 1, Err(e) => errors.push(format!("{name}: {e}")) }
    }
    if !errors.is_empty() { return Err(errors.join("; ")); }
    let _ = std::fs::remove_dir_all(&from);
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tmp(tag: &str) -> PathBuf { let d = std::env::temp_dir().join(format!("zest_rbdata_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap(); d }
    fn names(c: &rusqlite::Connection) -> Vec<String> { let mut s = c.prepare("SELECT name FROM games ORDER BY appid").unwrap(); s.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect() }

    #[test] fn a_rollback_brings_back_the_databases_and_settings_from_before_the_update() {
        let root = tmp("roundtrip");
        // a live library in WAL mode, as Zest runs it, with a write still in the -wal file
        let c = rusqlite::Connection::open(root.join("games_1.db")).unwrap();
        c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE games(appid INTEGER, name TEXT); INSERT INTO games VALUES (1, 'Before');").unwrap();
        std::fs::write(root.join("state.json"), r#"{"a":1}"#).unwrap();
        std::fs::write(root.join("zest.log"), "log").unwrap();
        std::fs::create_dir_all(root.join("static")).unwrap();
        assert_eq!(snapshot(&root).unwrap(), 2, "the database and state.json; not the log, not folders");
        assert!(!dir(&root).join("zest.log").exists());
        // the failed version damages both, and leaves its writes in the -wal file
        c.execute_batch("UPDATE games SET name = 'Broken'; INSERT INTO games VALUES (2, 'Junk');").unwrap();
        std::fs::write(root.join("state.json"), r#"{"a":2}"#).unwrap();
        std::fs::write(root.join("new.json"), "{}").unwrap();
        assert!(root.join("games_1.db-wal").exists());
        // as a crashed program would leave it: the failed version's writes in a -wal next to the database. The connection is closed first and the -wal put back
        // from a copy (on Windows an open connection locks the -wal, which the real rollback never meets: the failed program has exited by then)
        let wal = std::fs::read(root.join("games_1.db-wal")).unwrap();
        drop(c);
        std::fs::write(root.join("games_1.db-wal"), &wal).unwrap();
        assert_eq!(restore(&root).unwrap(), 2);
        assert!(!root.join("games_1.db-wal").exists(), "the failed version's -wal must not be replayed");
        let c = rusqlite::Connection::open(root.join("games_1.db")).unwrap();
        assert_eq!(names(&c), vec!["Before".to_string()]);
        assert_eq!(std::fs::read_to_string(root.join("state.json")).unwrap(), r#"{"a":1}"#);
        assert!(!dir(&root).exists(), "the snapshot is used up");
        assert_eq!(restore(&root).unwrap(), 0, "a second restore finds nothing to do");
    }

    #[test] fn an_unreadable_database_leaves_no_half_snapshot() {
        let root = tmp("bad");
        std::fs::write(root.join("games_1.db"), "not a database").unwrap();
        std::fs::write(root.join("state.json"), "{}").unwrap();
        assert!(snapshot(&root).is_err());
        assert!(!dir(&root).exists());
    }
}
