//! Which day a stored time belongs to. The date columns (`last_played`, `date_added`, `release_date`) hold two kinds of value:
//! a moment (a launch, a purchase), which belongs to the day it was where the user is, and a plain day (a date someone typed, a store's release date),
//! kept as midnight UTC, which stays that day in every time zone. Nothing stored is ever converted; only reading it goes through here.
//! (A moment that falls on midnight UTC to the second reads as a plain day.)

thread_local! { static CLOCK: Option<rusqlite::Connection> = rusqlite::Connection::open_in_memory().ok(); }

/// A Unix time moved to the user's time zone (daylight saving as of that moment), so that UTC arithmetic on the result gives the local date and time.
pub fn local(ts: i64) -> i64 {
    CLOCK.with(|c| c.as_ref()?.prepare_cached("SELECT CAST(strftime('%s', ?1, 'unixepoch', 'localtime') AS INTEGER)").ok()?.query_row([ts], |r| r.get::<_, Option<i64>>(0)).ok()?).unwrap_or(ts)
}

/// The same for a value of a date column: a plain day is left alone.
pub fn stored(ts: i64) -> i64 { if ts.rem_euclid(86400) == 0 { ts } else { local(ts) } }

/// Now, in the user's time zone.
pub fn now() -> i64 { local(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)) }

/// `stored` in SQL: a date column formatted with a `strftime` format, NULL when it is empty or 0.
pub fn sql(col: &str, fmt: &str) -> String {
    format!("strftime('{fmt}', NULLIF({col}, 0), 'unixepoch', CASE WHEN {col} % 86400 = 0 THEN '+0 days' ELSE 'localtime' END)")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sql_and_rust_agree_and_plain_days_stay() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        let day = |ts: i64| c.query_row(&format!("SELECT {} FROM (SELECT ?1 AS t)", sql("t", "%Y-%m-%d")), [ts], |r| r.get::<_, Option<String>>(0)).unwrap();
        // both halves of the year (daylight saving) and times close to midnight on either side
        for ts in [1766548800, 1766534400 + 1, 1766534400 - 1, 1782873000, 1782864000 + 60, 1782864000 - 60, 951782400] {
            assert_eq!(day(ts).unwrap(), crate::backup::ts_to_date(&rusqlite::types::Value::Integer(ts)), "{ts}");
        }
        assert_eq!(day(1797897600).unwrap(), "2026-12-22", "a typed date, in every time zone");
        assert_eq!(day(0), None);
        let here: String = c.query_row("SELECT date(1766534401, 'unixepoch', 'localtime')", [], |r| r.get(0)).unwrap();
        assert_eq!(day(1766534401).unwrap(), here);
    }
}
