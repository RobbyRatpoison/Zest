//! What a filter does with games whose value is missing, run in SQLite.
use pd_filter::{build_tree_sql, Ctx};
use serde_json::{json, Value};

fn ids(tree: Value) -> Vec<i64> {
    let c = rusqlite::Connection::open_in_memory().unwrap();
    // 1: everything set; 2: nothing set; 3: other values, never played (zeros)
    c.execute_batch("CREATE TABLE games (appid INTEGER, name TEXT, tags TEXT, groups TEXT, review_score TEXT, protondb_tier TEXT, developers TEXT, playtime_forever INT, last_played INTEGER);
        INSERT INTO games VALUES (1, 'One', 'RPG,Indie', 'Mine', 'Mixed', 'gold', 'Dev', 90, 1600000000), (2, 'Two', NULL, NULL, NULL, NULL, NULL, NULL, NULL), (3, 'Three', 'Action', '', 'Positive', 'borked', 'Other', 0, 0);").unwrap();
    let mut ctx = Ctx::default();
    ctx.saved_filters.insert("RPGs".into(), json!({"id": "s", "tree": {"type": "group", "logic": "AND", "items": [{"type": "condition", "column": "tags", "operator": "LIKE", "value": "RPG"}]}}));
    let mut p = Vec::new();
    let sql = build_tree_sql(&tree, &mut p, &ctx);
    let p: Vec<String> = p.iter().map(|v| v.as_str().map_or_else(|| v.to_string(), String::from)).collect();
    let mut st = c.prepare(&format!("SELECT appid FROM games WHERE {sql} ORDER BY appid")).unwrap();
    let r = st.query_map(rusqlite::params_from_iter(p), |r| r.get(0)).unwrap().map(|x| x.unwrap()).collect();
    r
}
fn cond(col: &str, op: &str, val: Value) -> Vec<i64> { ids(json!({"type": "condition", "column": col, "operator": op, "value": val})) }

#[test]
fn is_not_keeps_games_without_a_value() {
    assert_eq!(cond("tags", "NOT LIKE", json!("RPG")), vec![2, 3]);
    assert_eq!(cond("tags", "NOT LIKE", json!(["RPG", "Action"])), vec![2]);
    assert_eq!(cond("groups", "NOT LIKE", json!("Mine")), vec![2, 3]);
    assert_eq!(cond("review_score", "!=", json!("Mixed")), vec![2, 3]);
    assert_eq!(cond("protondb_tier", "!=", json!("borked")), vec![1, 2]);
    assert_eq!(cond("developers", "NOT LIKE", json!("Dev")), vec![2, 3]);
    assert_eq!(ids(json!({"type": "saved_filter_ref", "id": "s", "negate": true})), vec![2, 3]);
    // the positive ones never list them
    assert_eq!(cond("tags", "LIKE", json!("RPG")), vec![1]);
    assert_eq!(cond("review_score", "=", json!("Mixed")), vec![1]);
}

#[test]
fn never_played_games_count_as_zero_minutes_and_have_no_last_played_day() {
    assert_eq!(cond("playtime_forever", "<", json!("60")), vec![2, 3]);
    assert_eq!(cond("playtime_forever", "=", json!("0")), vec![2, 3]);
    assert_eq!(cond("playtime_forever", ">", json!("60")), vec![1]);
    assert_eq!(cond("last_played", "<", json!("2021-01-01")), vec![1]);
    assert_eq!(cond("last_played", ">", json!("2021-01-01")), Vec::<i64>::new());
}

#[test]
fn date_filters_go_by_the_day_that_is_shown() {
    let c = rusqlite::Connection::open_in_memory().unwrap();
    c.execute_batch("CREATE TABLE games (appid INTEGER, date_added INTEGER, last_played INTEGER)").unwrap();
    // a moment every hour over three days (so some fall on another day than in UTC, wherever this runs), and plain days
    let times: Vec<i64> = (0..72).map(|h| 1798700000 + h * 3600).chain([1798675200, 1798761600, 1798848000]).collect();
    for (i, t) in times.iter().enumerate() { c.execute("INSERT INTO games VALUES (?1, ?2, ?2)", rusqlite::params![i as i64, t]).unwrap(); }
    let shown: Vec<String> = times.iter().map(|t| pd_filter::backup::ts_to_date(&rusqlite::types::Value::Integer(*t))).collect();
    assert_eq!(&shown[72..], ["2026-12-31", "2027-01-01", "2027-01-02"], "plain days are the same in every time zone");
    let run = |op: &str, val: &str| -> Vec<usize> {
        let mut p = Vec::new();
        let sql = build_tree_sql(&json!({"type": "condition", "column": "last_played", "operator": op, "value": val}), &mut p, &Ctx::default());
        let p: Vec<String> = p.iter().map(|v| v.as_str().unwrap().to_string()).collect();
        let mut st = c.prepare(&format!("SELECT appid FROM games WHERE {sql} ORDER BY appid")).unwrap();
        let r = st.query_map(rusqlite::params_from_iter(p), |r| r.get::<_, i64>(0)).unwrap().map(|x| x.unwrap() as usize).collect();
        r
    };
    let want = |f: &dyn Fn(&str) -> bool| -> Vec<usize> { (0..shown.len()).filter(|i| f(&shown[*i])).collect() };
    let d = "2027-01-01";
    assert_eq!(run("=", d), want(&|s| s == d));
    assert_eq!(run("!=", d), want(&|s| s != d));
    assert_eq!(run("<", d), want(&|s| s < d));
    assert_eq!(run(">", d), want(&|s| s > d));
    assert_eq!(run("<=", d), want(&|s| s <= d));
    assert_eq!(run(">=", d), want(&|s| s >= d));
    assert_eq!(run("LIKE", "%-01-%"), want(&|s| &s[5..7] == "01"));
    assert_eq!(run("STRFTIME_YEAR", "2027"), want(&|s| s.starts_with("2027")));
    assert_eq!(run("STRFTIME_MONTH", "1"), want(&|s| &s[5..7] == "01"));
    assert_eq!(run("STRFTIME_DAY", "1"), want(&|s| &s[8..] == "01"));
    assert_eq!(run("STRFTIME_WEEKDAY", "5"), want(&|s| s == d));   // a Friday
    for (t, s) in times.iter().zip(&shown) { assert_eq!(pd_filter::pick::year_of(*t as f64).unwrap().to_string(), s[..4]); }
}
