//! The blacklist: games a sync must not bring back. A Steam game is known by its appid; a game of any other store by the store (`platform`) and the store's own id
//! (`platform_id`), never by the id alone, since two stores can use the same one. `appid` stays the table's key so an older Zest can still read it.
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;

/// The blacklisted store ids of `platform`. Entries from before the store was recorded have none and count for every store.
pub fn store_ids(c: &Connection, platform: &str) -> HashSet<String> {
    c.prepare("SELECT platform_id FROM blacklist WHERE platform_id IS NOT NULL AND COALESCE(platform, '') IN ('', ?1)")
        .and_then(|mut s| s.query_map([platform], |r| r.get::<_, String>(0)).map(|r| r.flatten().collect())).unwrap_or_default()
}

/// Puts a game on the blacklist, dated today. An earlier entry for the same store game is replaced.
pub fn add(c: &Connection, appid: i64, name: &str, platform: Option<&str>, platform_id: Option<&str>) -> rusqlite::Result<()> {
    c.execute("DELETE FROM blacklist WHERE platform = ?1 AND platform_id = ?2 AND platform_id <> ''", params![platform, platform_id])?;
    c.execute("INSERT OR REPLACE INTO blacklist (appid, name, date_blacklisted, platform_id, platform) VALUES (?1, ?2, date('now','localtime'), ?3, ?4)", params![appid, name, platform_id, platform])?;
    Ok(())
}

/// Takes the entry `appid` off the blacklist, with any other entry for the same store game.
pub fn remove(c: &Connection, appid: i64) -> rusqlite::Result<()> {
    let key: Option<(Option<String>, Option<String>)> = c.query_row("SELECT platform, platform_id FROM blacklist WHERE appid = ?1", [appid], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    if let Some((platform, pid)) = key { c.execute("DELETE FROM blacklist WHERE platform = ?1 AND platform_id = ?2 AND platform_id <> ''", params![platform, pid])?; }
    c.execute("DELETE FROM blacklist WHERE appid = ?1", [appid])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn db() -> Connection { let c = Connection::open_in_memory().unwrap(); crate::schema::ensure(&c).unwrap(); c }
    fn count(c: &Connection) -> i64 { c.query_row("SELECT COUNT(*) FROM blacklist", [], |r| r.get(0)).unwrap() }

    #[test] fn a_store_id_is_blacklisted_for_its_own_store_only() {
        let c = db();
        add(&c, -1, "Gog game", Some("gog"), Some("1006")).unwrap();
        add(&c, -2, "From before stores were recorded", None, Some("old")).unwrap();
        assert_eq!(store_ids(&c, "gog"), ["1006".to_string(), "old".into()].into_iter().collect());
        assert_eq!(store_ids(&c, "humble"), ["old".to_string()].into_iter().collect());
    }
    #[test] fn one_entry_for_each_store_game() {
        let c = db();
        add(&c, -1, "A", Some("gog"), Some("7")).unwrap(); add(&c, -5, "A again", Some("gog"), Some("7")).unwrap();
        add(&c, -6, "Other store", Some("humble"), Some("7")).unwrap();
        assert_eq!(count(&c), 2);
        remove(&c, -5).unwrap();
        assert!(store_ids(&c, "gog").is_empty()); assert_eq!(store_ids(&c, "humble").len(), 1);
    }
    #[test] fn games_without_a_store_id_are_kept_apart() {
        let c = db();
        add(&c, 620, "Portal 2", Some("steam"), None).unwrap(); add(&c, 400, "Portal", Some("steam"), None).unwrap(); add(&c, -3, "By hand", Some("custom"), None).unwrap();
        assert_eq!(count(&c), 3);
        remove(&c, 620).unwrap(); assert_eq!(count(&c), 2);
    }
}
