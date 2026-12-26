//! Group management. A group is not a thing of its own: each game's `groups` column lists the ones it is in, so a group exists while a game is in it.
//! Filters name groups (`column: "groups"`, and a PAGYWOSG filter's `sg_group`), which a rename follows and a deletion leaves alone.
use crate::blaeo::{split_groups, GroupSources};
use rusqlite::{params, Connection};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// A usable name: trimmed, not empty, and without a comma (the list separator).
pub fn clean_name(name: &str) -> Option<String> { let n = name.trim(); (!n.is_empty() && !n.contains(',')).then(|| n.to_string()) }

/// Every group with the number of games in it, by name whatever its case.
pub fn list(conn: &Connection) -> rusqlite::Result<Vec<(String, usize)>> {
    let mut st = conn.prepare("SELECT `groups` FROM games WHERE `groups` IS NOT NULL AND `groups` != ''")?;
    let mut count: BTreeMap<String, usize> = BTreeMap::new();
    for row in st.query_map([], |r| r.get::<_, String>(0))?.flatten() { for g in split_groups(&row) { *count.entry(g).or_default() += 1; } }
    let mut v: Vec<(String, usize)> = count.into_iter().collect();
    v.sort_by_key(|(n, _)| (n.to_lowercase(), n.clone()));
    Ok(v)
}

fn rows(conn: &Connection) -> rusqlite::Result<Vec<(i64, String, String, Vec<String>)>> {
    let mut st = conn.prepare("SELECT appid, COALESCE(name, ''), COALESCE(platform, ''), COALESCE(`groups`, '') FROM games ORDER BY name COLLATE NOCASE, appid")?;
    let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, split_groups(&r.get::<_, String>(3)?))))?.flatten().collect();
    Ok(v)
}

/// A game as the group window lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct Game { pub appid: i64, pub name: String, pub platform: String }

pub fn members(conn: &Connection, group: &str) -> rusqlite::Result<Vec<Game>> {
    Ok(rows(conn)?.into_iter().filter(|r| r.3.iter().any(|g| g == group)).map(|r| Game { appid: r.0, name: r.1, platform: r.2 }).collect())
}

/// Up to `limit` games outside `group` whose name holds `text`.
pub fn outside(conn: &Connection, group: &str, text: &str, limit: usize) -> rusqlite::Result<Vec<Game>> {
    let t = text.trim().to_lowercase();
    if t.is_empty() { return Ok(vec![]); }
    Ok(rows(conn)?.into_iter().filter(|r| r.1.to_lowercase().contains(&t) && !r.3.iter().any(|g| g == group)).take(limit).map(|r| Game { appid: r.0, name: r.1, platform: r.2 }).collect())
}

fn write(conn: &Connection, appid: i64, groups: &[String]) -> rusqlite::Result<()> {
    conn.execute("UPDATE games SET `groups` = ? WHERE appid = ?", params![groups.join(","), appid]).map(|_| ())
}
fn read(conn: &Connection, appid: i64) -> rusqlite::Result<Vec<String>> {
    conn.query_row("SELECT COALESCE(`groups`, '') FROM games WHERE appid = ?", [appid], |r| r.get::<_, String>(0)).map(|s| split_groups(&s))
}

pub fn add(conn: &Connection, group: &str, appid: i64) -> rusqlite::Result<()> {
    let mut g = read(conn, appid)?;
    if !g.iter().any(|x| x == group) { g.push(group.to_string()); write(conn, appid, &g)?; }
    Ok(())
}

/// Takes one game out of the group.
pub fn remove(conn: &Connection, sources: &mut GroupSources, group: &str, appid: i64) -> rusqlite::Result<()> {
    let mut g = read(conn, appid)?;
    g.retain(|x| x != group);
    write(conn, appid, &g)?;
    sources.forget(appid, group);
    Ok(())
}

/// Renames the group on every game; into a name in use, the two become one. `new` = None deletes the group. All or nothing. Returns the games touched.
pub fn rename(conn: &Connection, sources: &mut GroupSources, old: &str, new: Option<&str>) -> rusqlite::Result<usize> {
    let tx = conn.unchecked_transaction()?;
    let mut n = 0;
    for (appid, _, _, mut g) in rows(&tx)? {
        if !g.iter().any(|x| x == old) { continue; }
        match new { Some(new) if g.iter().any(|x| x == new) => g.retain(|x| x != old), Some(new) => for x in g.iter_mut() { if x == old { *x = new.to_string(); } }, None => g.retain(|x| x != old) }
        write(&tx, appid, &g)?;
        match new { Some(new) => sources.rename(appid, old, new), None => sources.forget(appid, old) }
        n += 1;
    }
    tx.commit()?;
    Ok(n)
}

// ───────────────────────── the groups a sync writes ─────────────────────────

pub fn sources_path(root: &Path, steam_id: &str) -> PathBuf { root.join(if steam_id.is_empty() { "group_sources.json".to_string() } else { format!("group_sources_{steam_id}.json") }) }

/// Group name -> what keeps writing it. A sync may put such a group (or a game in it) back, so it is not renamed.
pub fn synced(root: &Path, steam_id: &str) -> HashMap<String, &'static str> {
    let mut out = HashMap::new();
    for name in GroupSources::load(&sources_path(root, steam_id)).stored_lists().into_values() { out.insert(name, "BLAEO"); }
    out.insert(crate::steamgifts::GROUP_NAME.to_string(), "SteamGifts");
    for (tag, _) in crate::pop_sync::load_state(root, steam_id).events.into_values() { if !tag.is_empty() { out.insert(tag, "Play or Pay"); } }
    for g in [crate::xbox_owned::GROUP_OWNED, crate::xbox_owned::GROUP_GAMEPASS, crate::xbox_owned::GROUP_PLAYED] { out.insert(g.to_string(), "Xbox"); }
    out
}

// ───────────────────────── filters that name groups ─────────────────────────

/// Renames `old` wherever `v` names a group. True when something changed.
pub fn rename_in(v: &mut Value, old: &str, new: &str) -> bool {
    let same = |x: &Value| x.as_str().is_some_and(|s| s.trim().eq_ignore_ascii_case(old));
    let mut changed = false;
    match v {
        Value::Array(a) => for x in a { changed |= rename_in(x, old, new); },
        Value::Object(o) => {
            if o.get("sg_group").is_some_and(same) { o.insert("sg_group".into(), new.into()); changed = true; }
            if o.get("column").and_then(|c| c.as_str()) == Some("groups") {
                match o.get_mut("value") {
                    Some(Value::Array(list)) => if list.iter().any(same) {
                        for x in list.iter_mut() { if same(x) { *x = new.into(); } }
                        let mut seen = vec![]; list.retain(|x| { let first = !seen.contains(x); seen.push(x.clone()); first });
                        changed = true;
                    },
                    Some(x) => if same(x) { *x = new.into(); changed = true; },
                    None => {}
                }
            }
            for x in o.values_mut() { changed |= rename_in(x, old, new); }
        }
        _ => {}
    }
    changed
}

/// Does hand-written SQL anywhere in `v` mention the name? Such a filter is the user's to change.
pub fn sql_mentions(v: &Value, name: &str) -> bool {
    match v {
        Value::Array(a) => a.iter().any(|x| sql_mentions(x, name)),
        Value::Object(o) => o.iter().any(|(k, x)| if k == "custom_sql" || k == "sql" { x.as_str().is_some_and(|s| s.to_lowercase().contains(&name.to_lowercase())) } else { sql_mentions(x, name) }),
        _ => false,
    }
}

/// The `state.json` entries a rename changes: filters, saved filters, pins and whatever else names the group.
pub fn renamed_state(state: &Value, old: &str, new: &str) -> Vec<(String, Value)> {
    let Some(o) = state.as_object() else { return vec![] };
    o.iter().filter_map(|(k, v)| { let mut v = v.clone(); rename_in(&mut v, old, new).then(|| (k.clone(), v)) }).collect()
}

/// The filters and pins whose hand-written SQL mentions the name: a rename cannot change those.
pub fn sql_users(state: &Value, name: &str) -> Vec<String> {
    let mut out: Vec<String> = state["saved_filters"].as_object().into_iter().flatten().filter(|(_, v)| sql_mentions(v, name)).map(|(k, _)| format!("Saved filter \"{k}\"")).collect();
    out.extend(crate::pins::read(state).iter().filter(|p| sql_mentions(&p.filter_now(state), name)).map(|p| format!("Pin \"{}\"", p.name)));
    if state["filter_tree"].get("saved_filter").is_none() && sql_mentions(&state["filter_tree"], name) { out.push("The filter in use now".into()); }
    out
}

/// A filter or pin whose results a deletion changes.
#[derive(Debug, Clone, PartialEq)]
pub struct Effect { pub what: String, pub before: i64, pub after: i64 }

fn count(conn: &Connection, state: &Value, supplements: &HashMap<String, Vec<i64>>) -> rusqlite::Result<i64> {
    let mut q = crate::query::library_query(state, supplements, None);
    // the search box's words narrow the Library outside the query
    let words = if state["filter_tree"].get("saved_filter").is_none() { crate::query::search_words(&state["filter_tree"]) } else { String::new() };
    if !words.is_empty() { q.query = format!("SELECT * FROM ({}) WHERE name LIKE ?", q.query); q.params.push(Value::String(format!("%{words}%"))); }
    let sql = |v: &Value| -> rusqlite::types::Value { match v { Value::String(s) => s.clone().into(), Value::Bool(b) => (*b as i64).into(),
        Value::Number(n) => n.as_i64().map(Into::into).unwrap_or_else(|| n.as_f64().unwrap_or(0.0).into()), _ => rusqlite::types::Value::Null } };
    conn.query_row(&format!("SELECT COUNT(*) FROM ({})", q.query), rusqlite::params_from_iter(q.params.iter().map(sql)), |r| r.get(0))
}

/// The pins, saved filters and current filter as library states of their own.
fn views(state: &Value) -> Vec<(String, Value)> {
    let with = |prefs: Vec<(&str, Value)>| { let mut s = state.clone(); if !s.is_object() { s = Value::Object(Default::default()); } for (k, v) in prefs { s[k] = v; } s };
    let mut out: Vec<(String, Value)> = crate::pins::read(state).iter().map(|p| (format!("Pin \"{}\"", p.name), with(p.prefs(state)))).collect();
    let home: Vec<&str> = state["shelves"].as_array().into_iter().flatten().filter_map(|s| s["filter_key"].as_str()).collect();
    let active = state["filter_tree"].get("saved_filter").and_then(|v| v.as_str());
    for name in state["saved_filters"].as_object().into_iter().flatten().map(|(k, _)| k) {
        let at: Vec<&str> = [home.contains(&name.as_str()).then_some("on Home"), (active == Some(name.as_str())).then_some("in use now")].into_iter().flatten().collect();
        let label = format!("Saved filter \"{name}\"{}", if at.is_empty() { String::new() } else { format!(" ({})", at.join(", ")) });
        out.push((label, with(vec![("filter_tree", serde_json::json!({"saved_filter": name})), ("hidden_platforms", serde_json::json!([]))])));
    }
    if state["filter_tree"].is_object() && state["filter_tree"].get("saved_filter").is_none() { out.push(("The filter in use now (Library and Pick 6)".into(), with(vec![]))); }
    out
}

/// What deleting the group would change, by trying it and taking it back.
pub fn deletion_effects(conn: &Connection, state: &Value, supplements: &HashMap<String, Vec<i64>>, group: &str) -> rusqlite::Result<Vec<Effect>> {
    let views = views(state);
    let before: Vec<Option<i64>> = views.iter().map(|(_, s)| count(conn, s, supplements).ok()).collect();
    let tx = conn.unchecked_transaction()?;
    strip(&tx, group)?;
    let out = views.iter().zip(before).filter_map(|((what, s), b)| { let (b, a) = (b?, count(&tx, s, supplements).ok()?); (a != b).then(|| Effect { what: what.clone(), before: b, after: a }) }).collect();
    tx.rollback()?;
    Ok(out)
}

/// Takes the group off every game, inside the caller's transaction.
fn strip(conn: &Connection, group: &str) -> rusqlite::Result<()> {
    for (appid, _, _, mut g) in rows(conn)? { if g.iter().any(|x| x == group) { g.retain(|x| x != group); write(conn, appid, &g)?; } }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE games (appid INTEGER PRIMARY KEY, name TEXT, platform TEXT, installed INTEGER, duplicate_of TEXT, date_added TEXT, `groups` TEXT);
            INSERT INTO games VALUES (1,'Alpha','steam',1,NULL,NULL,'Backlog,Favorites'), (2,'Beta','gog',0,NULL,NULL,'Backlog'), (3,'Gamma','steam',1,NULL,NULL,NULL);").unwrap();
        c
    }
    fn cond(op: &str, v: Value) -> Value { json!({"type": "condition", "column": "groups", "operator": op, "value": v}) }
    fn all(items: Vec<Value>) -> Value { json!({"type": "group", "logic": "AND", "items": items}) }

    #[test] fn games_are_added_removed_and_listed() {
        let (c, mut gs) = (db(), GroupSources::empty());
        assert_eq!(list(&c).unwrap(), [("Backlog".into(), 2), ("Favorites".into(), 1)]);
        add(&c, "New", 3).unwrap(); add(&c, "New", 3).unwrap();
        assert_eq!(members(&c, "New").unwrap().len(), 1);
        assert_eq!(outside(&c, "Backlog", "a", 9).unwrap().iter().map(|g| g.appid).collect::<Vec<_>>(), [3]);
        remove(&c, &mut gs, "New", 3).unwrap();
        assert_eq!(list(&c).unwrap().len(), 2);
        assert_eq!((clean_name("  a b "), clean_name("a,b"), clean_name("  ")), (Some("a b".into()), None, None));
    }
    #[test] fn a_rename_merges_into_a_name_in_use_and_ownership_follows() {
        let (c, mut gs) = (db(), GroupSources::empty());
        gs.add_owner(1, "Backlog", "manual"); gs.add_owner(2, "Backlog", "manual");
        assert_eq!(rename(&c, &mut gs, "Backlog", Some("Favorites")).unwrap(), 2);
        assert_eq!(list(&c).unwrap(), [("Favorites".into(), 2)]);
        assert!(gs.is_protected(2, "Favorites", "x") && !gs.is_protected(2, "Backlog", "x"));
        assert_eq!(rename(&c, &mut gs, "Favorites", None).unwrap(), 2);
        assert!(list(&c).unwrap().is_empty());
    }
    #[test] fn filters_follow_a_rename() {
        let state = json!({"filter_tree": all(vec![cond("LIKE", json!("backlog"))]), "other": 1,
            "saved_filters": {"S": {"tree": all(vec![cond("NOT LIKE", json!(["Backlog", "New"]))])}, "P": {"tree": {"items": [{"type": "pag_filter", "spec": {"sg_group": "Backlog"}}]}}},
            "unrelated": all(vec![json!({"column": "tags", "value": "Backlog"})])});
        let changed: serde_json::Map<String, Value> = renamed_state(&state, "Backlog", "New").into_iter().collect();
        assert_eq!(changed.len(), 2);
        assert_eq!(changed["filter_tree"]["items"][0]["value"], "New");
        assert_eq!(changed["saved_filters"]["S"]["tree"]["items"][0]["value"], json!(["New"]));
        assert_eq!(changed["saved_filters"]["P"]["tree"]["items"][0]["spec"]["sg_group"], "New");
        assert!(sql_mentions(&json!({"custom_sql": "groups LIKE '%Backlog%'"}), "backlog") && !sql_mentions(&state, "Backlog"));
    }
    #[test] fn a_deletions_effects_are_counted_and_nothing_is_changed() {
        let c = db();
        let state = json!({"saved_filters": {"In": {"tree": all(vec![cond("LIKE", json!("Backlog"))])}, "Out": {"tree": all(vec![cond("NOT LIKE", json!("Backlog"))])},
            "Fav": {"tree": all(vec![cond("LIKE", json!("Favorites"))])}}, "shelves": [{"filter_key": "In"}]});
        let fx = deletion_effects(&c, &state, &HashMap::new(), "Backlog").unwrap();
        assert_eq!(fx, [Effect { what: "Saved filter \"In\" (on Home)".into(), before: 2, after: 0 }, Effect { what: "Saved filter \"Out\"".into(), before: 1, after: 3 }]);
        assert_eq!(list(&c).unwrap().len(), 2, "nothing was changed");
    }
}
