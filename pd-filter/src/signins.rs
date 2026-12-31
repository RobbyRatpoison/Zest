//! Keeping store sign-ins alive, and saying so when one ends. Once a day at start every store with a saved sign-in is asked whether it still works
//! (`LibrarySource::keep_signed_in`), which also renews the ones that renew: a token is refreshed, a cookie the site sends again is saved. What is known about each sign-in
//! (when it was last checked, when it ends, what the user was told) is in `sign_ins.json` in the data folder; it holds no secrets.
use crate::sources::LibrarySource;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};

const FILE: &str = "sign_ins.json";
/// Asked again after this long: a little under a day, so opening Zest at about the same time every day counts.
const EVERY: i64 = 20 * 3600;
/// A sign-in that ends within this many days is announced (once per end date).
pub const SOON_DAYS: i64 = 7;

static LOCK: Mutex<()> = Mutex::new(());
fn read(dir: &Path) -> Map<String, Value> { std::fs::read_to_string(dir.join(FILE)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default() }
fn edit(dir: &Path, store: &str, f: impl FnOnce(&mut Map<String, Value>)) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = read(dir);
    let mut one = all.get(store).and_then(|v| v.as_object().cloned()).unwrap_or_default();
    f(&mut one);
    all.insert(store.to_string(), Value::Object(one));
    crate::status::changed();
    let tmp = dir.join(format!("{FILE}.tmp"));
    if std::fs::write(&tmp, Value::Object(all).to_string()).and_then(|_| std::fs::rename(&tmp, dir.join(FILE))).is_err() { crate::net::log("sign-ins: could not save sign_ins.json"); }
}
pub fn now() -> i64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) }

/// A new sign-in: what was known about the last one goes. `ends` = when its cookie runs out, if the sign-in window saw that.
pub fn started(dir: &Path, store: &str, ends: Option<i64>) { edit(dir, store, |m| { m.retain(|k, _| k == "told_ended" || k == "in"); if let Some(e) = ends { m.insert("ends".into(), json!(e)); } }); }
/// The user signed in or out: an ended sign-in is answered. (Not part of `started`: an attempt that fails answers nothing.)
pub fn settled(dir: &Path, store: &str) { edit(dir, store, |m| { m.remove("told_ended"); }); }
/// What a store just said about itself. One that was signed in and no longer is (refused, or what was saved is gone) counts as ended, unless the user disconnected it.
pub fn seen(dir: &Path, store: &str, connected: bool) {
    let was = read(dir).get(store).is_some_and(|v| v["in"] == true);
    // written only when something changes: every write makes the dialogs look again
    if connected && !was { edit(dir, store, |m| { m.insert("in".into(), json!(true)); }); }
    if !connected && was { edit(dir, store, |m| { m.remove("in"); m.insert("told_ended".into(), json!(true)); }); }
}
/// The user disconnected the store: being signed out of it is expected.
pub fn disconnected(dir: &Path, store: &str) { edit(dir, store, |m| { m.remove("in"); m.remove("told_ended"); }); }
/// The stores whose sign-in ended and has not been answered.
pub fn ended(dir: &Path) -> Vec<String> { let mut v: Vec<String> = read(dir).iter().filter(|(_, v)| v["told_ended"] == true).map(|(k, _)| k.clone()).collect(); v.sort(); v }
/// The site gave the sign-in a new end.
pub fn set_ends(dir: &Path, store: &str, ends: i64) { edit(dir, store, |m| { m.insert("ends".into(), json!(ends)); }); }
/// When the sign-in ends, as far as known (unix time).
pub fn ends(dir: &Path, store: &str) -> Option<i64> { read(dir).get(store)?.get("ends")?.as_i64() }
fn ends_of(dir: &Path, src: &dyn LibrarySource) -> Option<i64> { src.sign_in_ends().or_else(|| ends(dir, src.id())) }
/// ", until January 5", for the line that says who is signed in; empty when the end is not known or already past.
pub fn until(dir: &Path, src: &dyn LibrarySource) -> String { ends_of(dir, src).filter(|e| *e > now()).map(|e| format!(", until {}", day(e))).unwrap_or_default() }
fn day(ts: i64) -> String {
    const M: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let z = crate::dates::local(ts).div_euclid(86400) + 719468; let era = z.div_euclid(146097); let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); let mp = (5 * doy + 2) / 153;
    format!("{} {}", M[(if mp < 10 { mp + 2 } else { mp - 10 }) as usize], doy - (153 * mp + 2) / 5 + 1)
}

// ------------------------------------------------------------------ cookies a site sends again

struct Sent<'a> { name: &'a str, value: &'a str, ends: Option<i64> }
fn sent<'a>(line: &'a str, now: i64) -> Option<Sent<'a>> {
    let mut parts = line.split(';');
    let (name, value) = parts.next()?.split_once('=')?;
    let (mut age, mut at) = (None, None);
    for p in parts { if let Some((k, v)) = p.split_once('=') { match k.trim().to_ascii_lowercase().as_str() { "max-age" => age = v.trim().parse::<i64>().ok().map(|s| now.saturating_add(s)), "expires" => at = crate::net::parse_http_date(&v.replace('-', " ")), _ => {} } } }
    Some(Sent { name: name.trim(), value: value.trim(), ends: age.or(at) })
}
/// `header` (`a=b; c=d`) with the values the site sent again put in; None when nothing changed. Only cookies already in it are replaced, and one the site deletes is left alone:
/// this is called for an answer that says the sign-in is good.
pub fn renewed(header: &str, set_cookie: &[&str], now: i64) -> Option<String> {
    let mut have: Vec<(String, String)> = header.split(';').filter_map(|p| p.trim().split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let mut changed = false;
    for s in set_cookie.iter().filter_map(|l| sent(l, now)) {
        if s.value.trim_matches('"').is_empty() || s.value == "deleted" || s.ends.is_some_and(|e| e <= now) { continue; }
        // a name held twice belongs to two addresses of the site: there is no telling which one this is
        if have.iter().filter(|(k, _)| k == s.name).count() != 1 { continue; }
        for (_, v) in have.iter_mut().filter(|(k, v)| k == s.name && v != s.value) { *v = s.value.to_string(); changed = true; }
    }
    changed.then(|| have.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; "))
}
/// The end the site gave the cookie `name`.
pub fn cookie_ends(set_cookie: &[&str], name: &str, now: i64) -> Option<i64> { set_cookie.iter().filter_map(|l| sent(l, now)).filter(|s| s.name == name && !s.value.is_empty()).filter_map(|s| s.ends).filter(|e| *e > now).last() }
/// After an answer that says the sign-in is good: saves the cookies it sent again (`key` = where the store keeps them, as a header or, with `bare`, one cookie's value) and
/// the end of the cookie `main`. Nothing is written when the user signed out or in again meanwhile.
pub fn keep_cookies(dir: &Path, store: &str, key: &str, used: &str, bare: Option<&str>, main: &str, set_cookie: &[&str]) {
    let now = now();
    if crate::account::plugin_secret_get(dir, store, key).as_deref() != Some(used) { return; }
    if let Some(e) = cookie_ends(set_cookie, main, now) { set_ends(dir, store, e); }
    let header = bare.map_or_else(|| used.to_string(), |n| format!("{n}={used}"));
    let Some(new) = renewed(&header, set_cookie, now) else { return };
    let new = match bare { Some(n) => new[n.len() + 1..].to_string(), None => new };
    match crate::account::plugin_secret_set(dir, store, key, Some(&new)) { Ok(()) => crate::net::log(&format!("{store}: renewed sign-in saved")), Err(_) => crate::net::log(&format!("{store}: the renewed sign-in could not be saved")) }
}

// ------------------------------------------------------------------ the daily check

/// Asks every store that was not asked today. What to tell the user: at most one line about sign-ins that ended and one about sign-ins about to end, each sign-in once.
pub fn daily(dir: &Path, sources: &[Arc<dyn LibrarySource>], now: i64) -> Vec<String> {
    // earlier versions checked the Battle.net account daily and reported its end, which is expected: what they noted goes
    if read(dir).get("battle_net").is_some_and(|v| v.get("checked").is_some()) { edit(dir, "battle_net", |m| m.retain(|k, _| !matches!(k.as_str(), "checked" | "told_ended" | "in"))); }
    let known = read(dir);
    let due: Vec<&Arc<dyn LibrarySource>> = sources.iter().filter(|s| { let at = known.get(s.id()).and_then(|v| v["checked"].as_i64()).unwrap_or(0); at > now || now - at >= EVERY }).collect();
    crate::net::log(&format!("sign-ins: the daily look ({} of {} stores due)", due.len(), sources.len()));
    let answers: Vec<(&Arc<dyn LibrarySource>, Option<bool>)> = std::thread::scope(|sc| {
        let hs: Vec<_> = due.iter().map(|s| (*s, sc.spawn(move || s.keep_signed_in()))).collect();
        hs.into_iter().map(|(s, h)| (s, h.join().unwrap_or(None))).collect()
    });
    let (mut ended, mut soon) = (vec![], vec![]);
    for (s, a) in answers {
        // no answer (offline), or nothing to ask: looked at again at the next start
        let Some(good) = a else {
            // nothing to ask: for a store that was signed in, what was saved may be gone
            if known.get(s.id()).is_some_and(|v| v["in"] == true) && s.auth_status().is_ok_and(|st| !st.connected) { seen(dir, s.id(), false); ended.push(s.label().to_string()); }
            continue
        };
        if good { seen(dir, s.id(), true); }
        crate::net::log(&format!("sign-ins: {} {}", s.id(), if good { "is good" } else { "has ended" }));
        let end = ends_of(dir, s.as_ref());
        edit(dir, s.id(), |m| {
            m.insert("checked".into(), json!(now));
            if !good { if m.insert("told_ended".into(), json!(true)).is_none() { ended.push(s.account_login().map_or_else(|| s.label().to_string(), |a| a.label)); } return; }
            m.remove("told_ended");
            if let Some(e) = end.filter(|e| *e > now && *e - now <= SOON_DAYS * 86400) {
                // the end is worked out from "seconds left", so it moves by a moment each time: the same day is the same end
                if m.get("told_soon").and_then(|v| v.as_i64()).map_or(true, |t| (t - e).abs() > 43200) { m.insert("told_soon".into(), json!(e)); soon.push(format!("{} ({})", s.label(), day(e))); }
            }
        });
    }
    ended.sort(); soon.sort();
    let mut out = vec![];
    if !ended.is_empty() { out.push(format!("Signed out: {}. Sign in again under Game Sources.", ended.join(", "))); }
    if !soon.is_empty() { out.push(format!("Sign-in ending soon: {}. Sign in again under Game Sources to keep it going.", soon.join(", "))); }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{AuthStatus, Caps};
    use std::path::PathBuf;
    const NOW: i64 = 1_798_000_000;
    fn tmp(tag: &str) -> PathBuf { let d = std::env::temp_dir().join(format!("zest_signins_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap(); d }
    struct Shop { id: &'static str, answer: Mutex<Option<bool>>, ends: Mutex<Option<i64>>, asked: Mutex<u32> }
    impl LibrarySource for Shop {
        fn id(&self) -> &str { self.id }
        fn label(&self) -> &str { self.id }
        fn caps(&self) -> Caps { Caps { auth: true, ..Default::default() } }
        fn auth_status(&self) -> Result<AuthStatus, String> { panic!("not asked here") }
        fn keep_signed_in(&self) -> Option<bool> { *self.asked.lock().unwrap() += 1; *self.answer.lock().unwrap() }
        fn sign_in_ends(&self) -> Option<i64> { *self.ends.lock().unwrap() }
    }
    fn shop(id: &'static str, answer: Option<bool>, ends: Option<i64>) -> Arc<Shop> { Arc::new(Shop { id, answer: Mutex::new(answer), ends: Mutex::new(ends), asked: Mutex::new(0) }) }

    #[test] fn a_cookie_sent_again_replaces_the_saved_one_and_nothing_else_does() {
        assert_eq!(renewed("a=1; s=old; q=\"x\"", &["s=new; Path=/; Max-Age=60", "other=9; Path=/"], NOW).as_deref(), Some("a=1; s=new; q=\"x\""), "a cookie that was not saved is not added");
        assert_eq!(renewed("s=old", &["s=old; Max-Age=60"], NOW), None, "the same value");
        assert_eq!(renewed("s=old", &["s=; Max-Age=0", "s=deleted", "s=x; Expires=Thu, 01 Jan 1970 00:00:00 GMT"], NOW), None, "a deletion is not a renewal");
        assert_eq!(renewed("s=a; s=b", &["s=c"], NOW), None, "which of the two is not known");
        assert_eq!(renewed("s=a==; t=1", &["s=b==; HttpOnly"], NOW).as_deref(), Some("s=b==; t=1"), "an = inside a value stays");
    }
    #[test] fn a_cookies_end_is_read_from_either_field() {
        assert_eq!(cookie_ends(&["s=1; Max-Age=3600; Expires=Sun, 06 Nov 1994 08:49:37 GMT"], "s", NOW), Some(NOW + 3600), "Max-Age wins");
        assert_eq!(cookie_ends(&["s=1; expires=Fri, 01 Jan 2027 00:00:00 GMT"], "s", NOW), Some(1_798_761_600));
        assert_eq!(cookie_ends(&["s=1; expires=Fri, 01-Jan-2027 00:00:00 GMT"], "s", NOW), Some(1_798_761_600), "the older way of writing it");
        assert_eq!(cookie_ends(&["s=1; Path=/", "t=1; Max-Age=5"], "s", NOW), None);
    }
    #[test] fn a_renewed_cookie_is_saved_unless_the_user_signed_out_meanwhile() {
        let d = tmp("keep"); std::fs::write(d.join("config.json"), "{}").unwrap();
        let get = || crate::account::plugin_secret_get(&d, "shop", "session_cookie");
        crate::account::plugin_secret_set(&d, "shop", "session_cookie", Some("old")).unwrap();
        keep_cookies(&d, "shop", "session_cookie", "old", Some("sid"), "sid", &["sid=new; Max-Age=86400"]);
        assert_eq!(get().as_deref(), Some("new")); assert!(ends(&d, "shop").unwrap() > now() + 86000);
        keep_cookies(&d, "shop", "session_cookie", "old", Some("sid"), "sid", &["sid=late; Max-Age=86400"]);
        assert_eq!(get().as_deref(), Some("new"), "an answer to an older cookie changes nothing");
        crate::account::plugin_secret_set(&d, "shop", "session_cookie", None).unwrap();
        keep_cookies(&d, "shop", "session_cookie", "new", Some("sid"), "sid", &["sid=back; Max-Age=86400"]);
        assert_eq!(get(), None, "signed out stays signed out");
    }
    #[test] fn each_store_is_asked_once_a_day_and_an_ended_sign_in_is_told_once() {
        let d = tmp("daily"); let (a, b, off) = (shop("Beta", Some(false), None), shop("Alpha", Some(false), None), shop("Offline", None, None));
        let all: Vec<Arc<dyn LibrarySource>> = vec![a.clone(), b.clone(), off.clone()];
        assert_eq!(daily(&d, &all, NOW), vec!["Signed out: Alpha, Beta. Sign in again under Game Sources."]);
        assert!(daily(&d, &all, NOW + 3600).is_empty());
        assert_eq!((*a.asked.lock().unwrap(), *off.asked.lock().unwrap()), (1, 2), "one that gave no answer is asked again");
        assert!(daily(&d, &all, NOW + 90_000).is_empty(), "told once");
        *a.answer.lock().unwrap() = Some(true); assert!(daily(&d, &all, NOW + 180_000).is_empty());
        *a.answer.lock().unwrap() = Some(false); assert_eq!(daily(&d, &all, NOW + 270_000), vec!["Signed out: Beta. Sign in again under Game Sources."], "it worked in between");
        started(&d, "Alpha", None); assert_eq!(ended(&d), ["Alpha", "Beta"], "an attempt answers nothing");
        settled(&d, "Alpha"); assert_eq!(ended(&d), ["Beta"]);
        assert_eq!(daily(&d, &all, NOW + 360_000), vec!["Signed out: Alpha. Sign in again under Game Sources."], "a new sign-in is a new one to tell about");
    }
    #[test] fn a_sign_in_about_to_end_is_told_once_per_end() {
        let d = tmp("soon"); let s = shop("Shop", Some(true), Some(NOW + 20 * 86400)); let all: Vec<Arc<dyn LibrarySource>> = vec![s.clone()];
        assert!(daily(&d, &all, NOW).is_empty(), "20 days is not soon");
        let later = NOW + 15 * 86400;
        let m = daily(&d, &all, later); assert!(m.len() == 1 && m[0].starts_with("Sign-in ending soon: Shop ("), "{m:?}");
        *s.ends.lock().unwrap() = Some(NOW + 20 * 86400 + 3); assert!(daily(&d, &all, later + 86400).is_empty(), "the same end, a moment off");
        *s.ends.lock().unwrap() = Some(later + 6 * 86400 + 86400); assert_eq!(daily(&d, &all, later + 2 * 86400).len(), 1, "a new end");
    }
    #[test] fn an_end_noted_for_the_battle_net_account_by_an_earlier_version_is_dropped() {
        let d = tmp("bnet"); std::fs::write(d.join(FILE), r#"{"battle_net":{"checked":1,"told_ended":true},"gog":{"checked":1,"told_ended":true}}"#).unwrap();
        daily(&d, &[], NOW); assert_eq!(ended(&d), ["gog"]);
    }
    #[test] fn days_are_written_out() { assert_eq!(day(1_798_761_600 + 43200).split(' ').next(), Some("January")); assert_eq!(day(951_782_400 + 43200), "February 29"); }
    #[test] fn a_store_that_stops_being_signed_in_is_flagged_unless_the_user_disconnected_it() {
        let d = std::env::temp_dir().join(format!("zest_seen_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap();
        seen(&d, "gog", false); assert!(ended(&d).is_empty(), "never signed in");
        seen(&d, "gog", true); started(&d, "gog", None); seen(&d, "gog", false); assert_eq!(ended(&d), ["gog"]);
        seen(&d, "epic", true); disconnected(&d, "epic"); seen(&d, "epic", false); assert_eq!(ended(&d), ["gog"]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
