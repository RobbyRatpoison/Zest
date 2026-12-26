//! EA's cloud saves without the EA App. The offer names the files (`cloudSaveConfigurationOverride`, an XML list of folders and patterns). EA keeps one list per game (`manifest.xml`) and
//! the files by size and MD5; all of it is read and written under a short lock, which is always released. When what is brought or sent: `cloud_sync.rs`.
use std::path::PathBuf;
use std::time::Duration;
use serde_json::{json, Value};
use crate::cloud_sync::{hex, keep_copy, Cloud, Files, Place, Rules};
use crate::epic_cloud::{folder, matches, walk};
use crate::net::{log, Http, Raw};
use crate::ubisoft_cloud::{base64, md5};

const API: &str = "https://cloudsync.juno.ea.com";
const NS: &str = "http://origin.com/cloudsaves/manifest";
const WAIT: Duration = Duration::from_secs(30);
const MOST: u64 = 512 << 20;

// ------------------------------------------------------------------ which files

/// What EA says about a game's saves. `id` = the game's number at the cloud service.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spec { pub id: String, pub include: Vec<String>, pub exclude: Vec<String> }
/// EA's names of folders, as `epic_cloud::folder` knows them.
const ROOTS: &[(&str, &str)] = &[("%documents%", "{UserDir}"), ("%savedgames%", "{UserSavedGames}"), ("%localappdata%", "{AppData}"), ("%appdata%", "{AppData}/../Roaming"), ("%installdir%", "{InstallDir}")];
impl Spec {
    /// From the offer; None = the game has no cloud saves.
    pub fn of(offer: &Value) -> Option<Spec> {
        let t = |k: &str| offer[k].as_str().unwrap_or("").trim().to_string(); let (title, mp, x) = (t("primaryMasterTitleId"), t("multiplayerId"), t("cloudSaveConfigurationOverride")); if title.is_empty() || !title.bytes().chain(mp.bytes()).all(|b| b.is_ascii_alphanumeric()) { return None; }
        let d = roxmltree::Document::parse(&x).ok()?; let l = |k: &str| d.descendants().filter(|n| n.tag_name().name() == k).filter_map(|n| n.text()).map(|t| t.trim().replace('\\', "/")).filter(|t| !t.is_empty()).collect::<Vec<_>>();
        // a pattern without a folder ("*.xml") narrows nothing that the folders beside it do not have
        let mut include = l("include"); include.retain(|p| p.starts_with('%')); (!include.is_empty()).then(|| Spec { id: format!("{title}_{mp}"), include, exclude: l("exclude") })
    }
    pub fn to_json(&self) -> Value { json!({"id": self.id, "include": self.include, "exclude": self.exclude}) }
    pub fn from_json(v: &Value) -> Option<Spec> { let l = |k: &str| v[k].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect(); Some(Spec { id: v["id"].as_str().filter(|i| !i.is_empty())?.into(), include: l("include"), exclude: l("exclude") }) }
    fn wants(&self, name: &str) -> bool { !self.exclude.iter().any(|p| matches(p, name)) && self.include.iter().any(|p| { let (d, f) = split(p); if f.is_empty() { name.to_lowercase().starts_with(&format!("{}/", d.to_lowercase())) } else { split(name).0.eq_ignore_ascii_case(d) && matches(p, name) } }) }
}
/// "folder", "file or pattern" (empty = the whole folder: "x/" and "x/.").
fn split(p: &str) -> (&str, &str) { let (d, f) = p.rsplit_once('/').unwrap_or(("", p)); (d, if f == "." { "" } else { f }) }

pub struct Saves { pub spec: Spec, pub prefix: PathBuf, pub install: PathBuf, pub user: String }
impl Saves {
    fn dir(&self, d: &str) -> Result<PathBuf, String> { let end = d[1..].find('%').map_or(d.len(), |i| i + 2); let (_, to) = ROOTS.iter().find(|r| r.0 == d[..end].to_lowercase()).ok_or("Zest cannot tell where this game keeps its saves.")?; folder(&format!("{to}{}", &d[end..]), &self.prefix, &self.install, &self.user) }
    pub fn copies(&self) -> PathBuf { self.prefix.parent().and_then(|p| p.parent()).unwrap_or(&self.prefix).join(".saves").join(&self.spec.id) }
    /// The saves of a game that was synced before, as it was noted then.
    pub fn noted(prefix: &std::path::Path, install: &std::path::Path, user: &str) -> Option<Saves> { let v: Value = serde_json::from_str(&std::fs::read_to_string(prefix.join("zest/cloud.json")).ok()?).ok()?; Some(Saves { spec: Spec::from_json(&v["spec"])?, prefix: prefix.into(), install: install.into(), user: user.into() }) }
    pub fn online<'a>(&self, http: &'a dyn Http, token: &str) -> Online<'a> { Online { http, token: token.into(), pid: self.user.clone(), id: self.spec.id.clone(), copies: self.copies() } }
    pub fn rules(&self) -> Rules<'_> { Rules { who: "EA", place: self, state: self.prefix.join("zest/cloud.json"), copies: self.copies(), user: &self.user, extra: self.spec.to_json() } }
}
impl Place for Saves {
    fn read(&self) -> Result<Files, String> {
        let mut m = Files::new(); let mut all = 0; let mut done: Vec<String> = vec![];
        for p in &self.spec.include { let (d, _) = split(p); if done.contains(&d.to_lowercase()) { continue; } done.push(d.to_lowercase()); let mut got = Files::new(); walk(&self.dir(d)?, "", &|n| self.spec.wants(&format!("{d}/{n}")), &mut all, &mut got)?; for (n, b) in got { let n = format!("{d}/{n}"); if !m.keys().any(|k| k.eq_ignore_ascii_case(&n)) { m.insert(n, b); } } }
        Ok(m)
    }
    fn path(&self, name: &str) -> Option<PathBuf> {
        if !name.starts_with('%') || !self.spec.wants(name) { return None; } crate::sources::epic_install::safe_rel(name)?; let (d, f) = split(name); let dir = self.dir(d).ok()?; if f.is_empty() { return None; }
        let exact = dir.join(f); Some(if exact.exists() { exact } else { std::fs::read_dir(&dir).ok().and_then(|l| l.flatten().map(|e| e.file_name()).find(|n| n.to_string_lossy().eq_ignore_ascii_case(f))).map_or(exact, |n| dir.join(n)) })
    }
}

// ------------------------------------------------------------------ EA

#[derive(Clone, Debug, PartialEq)] struct Entry { name: String, size: u64, md5: String, href: String, time: String }
fn list(xml: &str) -> Result<Vec<Entry>, String> {
    let bad = || "EA's list of cloud saves was not readable.".to_string(); let d = roxmltree::Document::parse(xml).map_err(|_| bad())?;
    d.root_element().children().filter(|n| n.tag_name().name() == "file").map(|f| { let a = |k: &str| f.attribute(k).unwrap_or("").to_string(); let n = f.children().find(|n| n.tag_name().name() == "localName").ok_or_else(bad)?;
        Ok(Entry { name: n.text().unwrap_or("").trim().replace('\\', "/"), size: a("size").parse().map_err(|_| bad())?, md5: a("md5"), href: a("href"), time: n.attribute("lastModified").unwrap_or("").to_string() }) }).collect()
}
/// What names a set: its files and their contents.
fn set_of(l: &[Entry]) -> String { let mut v: Vec<String> = l.iter().map(|e| format!("{}|{}", e.name.to_lowercase(), e.md5)).collect(); v.sort(); hex(&md5(v.join("\n").as_bytes())) }
fn esc(s: &str) -> String { s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;") }
fn write_list(l: &[Entry]) -> String { format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><manifest xmlns=\"{NS}\">{}</manifest>", l.iter().map(|e| format!("<file href=\"{}\" size=\"{}\" md5=\"{}\"><localName lastModified=\"{}\">{}</localName></file>", esc(&e.href), e.size, esc(&e.md5), esc(&e.time), esc(&e.name))).collect::<String>()) }

/// The service itself, or a stand-in in the tests: (method, address, headers, body).
pub struct Online<'a> { pub http: &'a dyn Http, pub token: String, pub pid: String, pub id: String, /// Cloud saves that are replaced are copied here first.
    pub copies: PathBuf }
struct Lock<'a> { on: &'a Online<'a>, key: String, manifest: String }
impl Drop for Lock<'_> { fn drop(&mut self) {
    let u = format!("{API}/lock/delete/{}", self.on.pid); for i in 0..3 { if matches!(self.on.http.send_raw("DELETE", &u, &[("X-Origin-AuthToken", &self.on.token), ("X-Origin-Sync-Lock", &self.key)], b"", WAIT), Ok(r) if r.status < 300) { return; } std::thread::sleep(Duration::from_millis(500 * i)); }
    log("EA saves: the lock could not be released; EA ends it by itself");
} }
impl<'a> Online<'a> {
    fn lock(&'a self, kind: &str) -> Result<Lock<'a>, String> {
        if [&self.pid, &self.id].iter().any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')) { return Err("EA's number for the game was not readable.".into()); }
        let r = self.http.send_raw("POST", &format!("{API}/lock/{kind}/{}/{}", self.pid, self.id), &[("X-Origin-AuthToken", &self.token)], b"", WAIT).map_err(|_| "Could not reach EA's cloud saves.".to_string())?;
        let key = r.header_all("x-origin-sync-lock").first().map(|k| k.to_string()).ok_or(format!("EA's cloud saves are not free right now ({}).", r.status))?; let mut l = Lock { on: self, key, manifest: String::new() };
        l.manifest = roxmltree::Document::parse(&r.body).ok().and_then(|d| d.descendants().find(|n| n.tag_name().name() == "manifest").and_then(|n| n.text()).map(|t| t.trim().to_string())).filter(|u| u.starts_with("https://")).ok_or("EA's cloud saves answered something Zest could not read.")?; Ok(l)
    }
}
impl Lock<'_> {
    fn entries(&self) -> Result<Vec<Entry>, String> { match self.on.http.get_bytes(&self.manifest, &[], WAIT) { Ok((200, b)) => list(&String::from_utf8_lossy(&b)), Ok((403 | 404, _)) => Ok(vec![]), Ok((c, _)) => Err(format!("EA's list of cloud saves answered {c}.")), Err(_) => Err("Could not reach EA's cloud saves.".into()) } }
    /// Signed addresses, with the headers each wants: (verb, resource, content type, MD5) -> (address, headers).
    #[allow(clippy::type_complexity)]
    fn addresses(&self, q: &[(&str, String, &str, String)]) -> Result<Vec<(String, Vec<(String, String)>)>, String> {
        let part = |k: &str, v: &str| if v.is_empty() { String::new() } else { format!("<{k}>{}</{k}>", esc(v)) };
        let x: String = q.iter().enumerate().map(|(i, r)| format!("<request id=\"{i}\"><verb>{}</verb><resource>{}</resource>{}{}</request>", r.0, esc(&r.1), part("md5", &r.3), part("content-type", r.2))).collect();
        let r: Raw = self.on.http.send_raw("PUT", &format!("{API}/lock/authorize/{}", self.on.pid), &[("X-Origin-AuthToken", &self.on.token), ("X-Origin-Sync-Lock", &self.key), ("Content-Type", "application/xml")], format!("<requests>{x}</requests>").as_bytes(), WAIT).map_err(|_| "Could not reach EA's cloud saves.".to_string())?;
        if r.status >= 300 { return Err(format!("EA did not open its cloud saves ({}).", r.status)); } let bad = || "EA's cloud saves answered something Zest could not read.".to_string(); let d = roxmltree::Document::parse(&r.body).map_err(|_| bad())?;
        (0..q.len()).map(|i| { let n = d.descendants().find(|n| n.tag_name().name() == "request" && n.attribute("id") == Some(&i.to_string())).ok_or_else(bad)?; let u = n.children().find(|c| c.tag_name().name() == "url").and_then(|c| c.text()).map(str::trim).filter(|u| u.starts_with("https://")).ok_or_else(bad)?;
            Ok((u.to_string(), n.descendants().filter(|h| h.tag_name().name() == "header").filter_map(|h| Some((h.attribute("key")?.to_string(), h.attribute("value")?.to_string()))).collect())) }).collect()
    }
    fn files(&self, l: &[Entry]) -> Result<Files, String> {
        if l.is_empty() { return Ok(Files::new()); } if l.iter().map(|e| e.size).sum::<u64>() > MOST { return Err("EA's cloud save is too large.".into()); }
        let a = self.addresses(&l.iter().map(|e| ("GET", e.href.clone(), "", String::new())).collect::<Vec<_>>())?; let mut m = Files::new();
        for (e, (u, h)) in l.iter().zip(a) { let h: Vec<(&str, &str)> = h.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect(); let b = match self.on.http.get_bytes(&u, &h, WAIT) { Ok((200, b)) => b, Ok((c, _)) => return Err(format!("EA did not hand out a cloud save ({c}).")), Err(_) => return Err("Could not reach EA's cloud saves.".into()) };
            if b.len() as u64 != e.size || base64(&md5(&b)) != e.md5 { return Err("A cloud save does not match EA's list.".into()); } m.insert(e.name.clone(), b); }
        Ok(m)
    }
}
impl Cloud for Online<'_> {
    fn newest(&mut self) -> Result<Option<(String, i64)>, String> { let l = self.lock("read")?.entries()?; if l.is_empty() { return Ok(None); } let t = l.iter().filter_map(|e| crate::sources::playstation::parse_time(&format!("{}Z", e.time.trim_end_matches('Z')))).max().unwrap_or(0); Ok(Some((set_of(&l), t))) }
    fn fetch(&mut self, set: &str) -> Result<Files, String> { let k = self.lock("read")?; let l = k.entries()?; if set_of(&l) != set { return Err("EA's cloud saves changed just now. Try again.".into()); } k.files(&l) }
    fn send(&mut self, files: &Files) -> Result<String, String> {
        let k = self.lock("write")?; let old = k.entries()?; keep_copy(&self.copies, "cloud", &k.files(&old)?)?;
        let now = crate::ubisoft_cloud::iso(crate::signins::now()); let new: Vec<Entry> = files.iter().map(|(n, b)| { let m = md5(b); Entry { name: n.clone(), size: b.len() as u64, md5: base64(&m), href: format!("content/{}-{}", b.len(), hex(&m)), time: old.iter().find(|o| o.name.eq_ignore_ascii_case(n) && o.md5 == base64(&m)).map_or(now.clone(), |o| o.time.clone()) } }).collect();
        // the contents first and the list last: until then the old saves are the ones that count
        let add: Vec<&Entry> = new.iter().filter(|n| !old.iter().any(|o| o.href == n.href)).collect(); let put = |a: (String, Vec<(String, String)>), b: &[u8]| -> Result<(), String> { let h: Vec<(&str, &str)> = a.1.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect(); match self.http.put_bytes(&a.0, &h, b, Duration::from_secs(120)) { Ok(200..=299) => Ok(()), Ok(c) => Err(format!("EA did not take a cloud save ({c}).")), Err(_) => Err("Could not reach EA's cloud saves.".into()) } };
        if !add.is_empty() { let a = k.addresses(&add.iter().map(|e| ("PUT", e.href.clone(), "", e.md5.clone())).collect::<Vec<_>>())?; for (e, a) in add.iter().zip(a) { put(a, &files[&e.name])?; } }
        if k.files(&new)? != *files { return Err("A save did not arrive as it was sent.".into()); }
        let x = write_list(&new); let a = k.addresses(&[("PUT", "manifest.xml".into(), "text/xml", String::new())])?.remove(0); put(a, x.as_bytes())?;
        if set_of(&k.entries()?) != set_of(&new) { return Err("EA does not show the new saves.".into()); } Ok(set_of(&new))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{NetError, Response};
    use std::cell::RefCell;
    /// EA's service in memory. `log` = what was asked, `break_at` = an address that is refused.
    #[derive(Default)] struct Site { files: RefCell<Files>, log: RefCell<Vec<String>>, break_at: RefCell<String>, held: RefCell<bool> }
    unsafe impl Sync for Site {} unsafe impl Send for Site {}
    impl Http for Site {
        fn get(&self, _: &str, _: &[(&str, &str)], _: Duration) -> Result<Response, NetError> { Err(NetError("no".into())) }
        fn send_raw(&self, m: &str, u: &str, h: &[(&str, &str)], b: &[u8], _: Duration) -> Result<Raw, NetError> {
            assert!(h.contains(&("X-Origin-AuthToken", "T"))); let p = u.strip_prefix(API).unwrap(); self.log.borrow_mut().push(format!("{m} {p}")); let ok = |body: String, headers: Vec<(String, String)>| Ok(Raw { status: 200, headers, body });
            match (m, p.split('/').nth(2).unwrap()) {
                ("POST", "read" | "write") => { assert!(!self.held.replace(true), "one lock at a time"); ok("<?xml version=\"1.0\"?><sync><host>h</host><root>r</root><manifest>https://s/manifest.xml?a=1&amp;b=2</manifest></sync>".into(), vec![("X-Origin-Sync-Lock".into(), "K".into())]) }
                ("DELETE", "delete") => { assert!(self.held.replace(false)); ok(String::new(), vec![]) }
                ("PUT", "authorize") => { assert!(h.contains(&("X-Origin-Sync-Lock", "K"))); let t = String::from_utf8(b.to_vec()).unwrap(); let d = roxmltree::Document::parse(&t).unwrap(); let c = |n: &roxmltree::Node, k: &str| n.children().find(|c| c.tag_name().name() == k).and_then(|c| c.text()).unwrap_or("").to_string();
                    ok(format!("<requests>{}</requests>", d.root_element().children().map(|n| format!("<request id=\"{}\"><url>https://s/{}?x=1</url><headers><header key=\"M\" value=\"{}\"/></headers></request>", n.attribute("id").unwrap(), c(&n, "resource"), c(&n, "md5"))).rev().collect::<String>()), vec![]) }
                _ => panic!("{m} {u}"),
            }
        }
        fn get_bytes(&self, u: &str, _: &[(&str, &str)], _: Duration) -> Result<(u16, Vec<u8>), NetError> { assert!(*self.held.borrow()); let n = &u[10..u.find('?').unwrap()]; Ok(self.files.borrow().get(n).map_or((404, vec![]), |b| (200, b.clone()))) }
        fn put_bytes(&self, u: &str, h: &[(&str, &str)], b: &[u8], _: Duration) -> Result<u16, NetError> { let n = &u[10..u.find('?').unwrap()]; if !self.break_at.borrow().is_empty() && n.starts_with(&*self.break_at.borrow()) { return Ok(403); } assert_eq!(h[0].1, if n == "manifest.xml" { String::new() } else { base64(&md5(b)) }); self.files.borrow_mut().insert(n.into(), b.to_vec()); Ok(200) }
    }
    fn spec(x: &str) -> Option<Spec> { Spec::of(&json!({"primaryMasterTitleId": "193383", "multiplayerId": "", "cloudSaveConfigurationOverride": format!("<saveFileCriteria>{x}</saveFileCriteria>")})) }
    fn place(tag: &str, x: &str) -> (PathBuf, Saves) { let d = std::env::temp_dir().join(format!("zest_ea_cloud_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); let p = d.join(".prefixes/-1"); std::fs::create_dir_all(crate::wine::c_drive(&p).join("users/steamuser/Documents")).unwrap(); std::fs::create_dir_all(d.join("Game/Data/Game/SAVE")).unwrap(); let s = Saves { spec: spec(x).unwrap(), prefix: p, install: d.join("Game"), user: "7".into() }; (d, s) }
    #[test] fn the_files_are_the_ones_ea_names() {
        let (d, s) = place("which", "<exclude order=\"0\">%Documents%/G/settings/*_profile</exclude><include order=\"1\">%Documents%/G/settings/</include><include order=\"2\">*.xml</include><include order=\"3\">%InstallDir%/data/Game/SAVE/*.SAV</include>");
        assert_eq!((s.spec.id.as_str(), s.spec.include.len()), ("193383_", 2)); assert_eq!(Spec::from_json(&s.spec.to_json()), Some(s.spec.clone())); let w = |n: &str| s.spec.wants(n);
        assert!(w("%Documents%/G/settings/a") && w("%documents%/g/settings/sub/b.xml") && w("%InstallDir%/data/Game/SAVE/x.sav")); assert!(!w("%Documents%/G/settings/me_profile") && !w("%Documents%/G/other") && !w("%InstallDir%/data/Game/SAVE/sub/x.sav") && !w("%InstallDir%/data/Game/SAVE/x.txt") && !w("a.xml"));
        std::fs::write(d.join("Game/Data/Game/SAVE/One.sav"), "1").unwrap(); assert_eq!(s.read().unwrap().keys().collect::<Vec<_>>(), ["%InstallDir%/data/Game/SAVE/One.sav"]); if cfg!(target_os = "linux") { assert_eq!(s.path("%InstallDir%/data/Game/SAVE/ONE.SAV"), Some(d.join("Game/Data/Game/SAVE/One.sav")), "letter case is the disk's"); }
        for n in ["%Documents%/G/settings/../../x", "/etc/passwd", "%InstallDir%/data/Game/SAVE/../x.sav", "%Documents%/G/settings/"] { assert_eq!(s.path(n), None, "{n}"); } assert!(spec("").is_none() && spec("<include>*.xml</include>").is_none() && spec("<include>%InstallDir%/Save/.</include>").unwrap().wants("%InstallDir%/Save/a")); let _ = std::fs::remove_dir_all(&d);
    }
    #[test] fn saves_go_both_ways_under_a_lock_that_is_always_released() {
        let (d, s) = place("ways", "<include>%Documents%/G &amp; H/</include>"); let site = Site::default(); let f = crate::wine::c_drive(&s.prefix).join("users/steamuser/Documents/G & H/a.sav"); std::fs::create_dir_all(f.parent().unwrap()).unwrap(); let on = || Online { http: &site, token: "T".into(), pid: "7".into(), id: s.spec.id.clone(), copies: s.copies() }; let r = s.rules();
        assert_eq!(r.before(&mut on(), None), Ok(None)); assert_eq!(r.after(&mut on()), Ok(())); assert!(site.files.borrow().is_empty()); std::fs::write(&f, "one").unwrap(); r.after(&mut on()).unwrap(); assert!(r.safe_in_cloud() && !*site.held.borrow()); assert_eq!(site.files.borrow().len(), 2);
        let l = list(std::str::from_utf8(&site.files.borrow()["manifest.xml"]).unwrap()).unwrap(); assert_eq!((l.len(), l[0].name.as_str(), l[0].size), (1, "%Documents%/G & H/a.sav", 3)); let n = site.log.borrow().len(); r.after(&mut on()).unwrap(); assert_eq!(site.log.borrow().len(), n, "nothing changed, nothing asked");
        // a failed upload leaves the old list, and the lock is released
        for b in ["content", "manifest"] { std::fs::write(&f, format!("two {b}")).unwrap(); *site.break_at.borrow_mut() = b.into(); assert!(r.after(&mut on()).is_err()); assert!(!*site.held.borrow()); assert_eq!(on().newest().unwrap().unwrap().0, set_of(&l)); } site.break_at.borrow_mut().clear();
        r.after(&mut on()).unwrap(); assert!(std::fs::read_dir(s.copies()).unwrap().any(|x| std::fs::read(x.unwrap().path().join("Documents/G & H/a.sav")).is_ok_and(|b| b == b"one")), "the replaced cloud saves are kept");
        // another PC wrote: taken when only that side changed, a question when both did
        let other = |t: &str| { on().send(&[("%Documents%/G & H/a.sav".to_string(), t.as_bytes().to_vec())].into()).unwrap(); }; other("far"); assert_eq!(r.before(&mut on(), None), Ok(None)); assert_eq!(std::fs::read(&f).unwrap(), b"far"); std::fs::write(&f, "near").unwrap(); other("far 2"); assert!(r.before(&mut on(), None).unwrap().unwrap().cloud > 1_700_000_000);
        assert_eq!(r.before(&mut on(), Some(true)), Ok(None)); assert!(r.safe_in_cloud()); assert!(!*site.held.borrow());
        // a list that lies is refused, and a file that belongs elsewhere is left out
        let good = site.files.borrow()["manifest.xml"].clone(); let x = write_list(&[Entry { md5: "x".into(), ..list(std::str::from_utf8(&site.files.borrow()["manifest.xml"]).unwrap()).unwrap().remove(0) }]); site.files.borrow_mut().insert("manifest.xml".into(), x.into_bytes()); assert!(r.before(&mut on(), Some(false)).is_err()); assert_eq!(std::fs::read(&f).unwrap(), b"near");
        assert!(r.before(&mut on(), Some(true)).is_err(), "cloud saves that cannot be copied first are not replaced"); assert!(!*site.held.borrow()); site.files.borrow_mut().insert("manifest.xml".into(), good);
        other("ok"); on().send(&[("%Documents%/Other/a.sav".to_string(), b"evil".to_vec())].into()).unwrap(); assert_eq!(r.before(&mut on(), None), Ok(None)); assert!(!f.parent().unwrap().parent().unwrap().join("Other").exists()); let _ = std::fs::remove_dir_all(&d);
    }
}
