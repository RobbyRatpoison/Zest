//! Epic's cloud saves without Epic's launcher. A game's catalog entry names a folder (`CloudSaveFolder`) and which files in it count (`CloudIncludeList`). Epic keeps each set of saves as
//! a small "build" in the format of its game downloads: a manifest named after the time, and chunk files. Sets are added, never replaced, so an upload takes nothing away.
//!
//! When what is brought or sent: `cloud_sync.rs`.
use std::collections::BTreeMap;
use crate::cloud_sync::{sha1, Cloud, Files, Place, Rules};
use std::path::{Path, PathBuf};
use std::time::Duration;
use serde_json::{json, Value};
use crate::net::Http;
use crate::sources::epic_install as ei;
pub use crate::ubisoft_cloud::Differ;

const API: &str = "https://datastorage-public-service-liveegs.live.use1a.on.epicgames.com/api/v1/access/egstore/savesync";
const WAIT: Duration = Duration::from_secs(30);
const MIB: usize = 1 << 20;
/// More than this is no save folder.
const MOST: u64 = 512 << 20;

// ------------------------------------------------------------------ the format

/// The rolling hash in a chunk's name, over the whole 1 MiB window.
fn rolling(b: &[u8]) -> u64 {
    let t: Vec<u64> = (0..256u64).map(|i| (0..8).fold(i, |h, _| if h & 1 == 1 { (h >> 1) ^ 0xC96C_5795_D787_0F42 } else { h >> 1 })).collect();
    b.iter().fold(0u64, |h, x| h.rotate_left(1) ^ t[*x as usize])
}
fn zlib(b: &[u8]) -> Vec<u8> { use std::io::Write; let mut e = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::default()); let _ = e.write_all(b); e.finish().unwrap_or_default() }
#[derive(Default)] struct W(Vec<u8>);
impl W {
    fn raw(mut self, b: &[u8]) -> Self { self.0.extend_from_slice(b); self }
    fn u32(self, v: u32) -> Self { self.raw(&v.to_le_bytes()) }
    fn text(self, s: &str) -> Self {
        if s.is_empty() { return self.u32(0); }
        if s.is_ascii() { return self.u32(s.len() as u32 + 1).raw(s.as_bytes()).raw(&[0]); }
        let w: Vec<u8> = s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect(); self.u32((-((w.len() / 2) as i32)) as u32).raw(&w)
    }
    fn section(self, body: W) -> Self { self.u32(body.0.len() as u32 + 5).raw(&[0]).raw(&body.0) }
}
/// Saves as Epic stores them: (name, content) of the chunks, then of the manifest.
fn pack(files: &Files, label: &str, folder: &str, name: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
    let stream: Vec<u8> = files.values().flatten().copied().collect(); let mut out = vec![]; let mut chunks: Vec<(ei::Guid, u64, [u8; 20], u8, u64)> = vec![];
    for w in stream.chunks(MIB) {
        let mut full = w.to_vec(); full.resize(MIB, 0); let r = crate::sources::amazon_games::random(16)?; let guid: ei::Guid = std::array::from_fn(|i| u32::from_le_bytes(r[i * 4..i * 4 + 4].try_into().expect("4 bytes")));
        let id: Vec<u8> = guid.iter().flat_map(|g| g.to_le_bytes()).collect(); let mut crc = flate2::Crc::new(); crc.update(&id); let group = (crc.sum() % 100) as u8;
        let (hash, sha, body) = (rolling(&full), sha1(&full), zlib(&full));
        let b = W::default().u32(0xB1FE_3AA2).u32(3).u32(66).u32(body.len() as u32).raw(&id).raw(&hash.to_le_bytes()).raw(&[1]).raw(&sha).raw(&[3]).u32(MIB as u32).raw(&body).0;
        chunks.push((guid, hash, sha, group, b.len() as u64)); out.push((format!("ChunksV4/{group:02}/{hash:016X}_{}.chunk", ei::guid_hex(&guid)), b));
    }
    let meta = W::default().u32(17).raw(&[0]).u32(0).text(label).text(name).text("").text("").u32(0).text("").text("").text("");
    let mut c = W::default().u32(chunks.len() as u32);
    for x in &chunks { for g in x.0 { c = c.u32(g); } } for x in &chunks { c = c.raw(&x.1.to_le_bytes()); } for x in &chunks { c = c.raw(&x.2); } for x in &chunks { c = c.raw(&[x.3]); } for _ in &chunks { c = c.u32(MIB as u32); } for x in &chunks { c = c.raw(&x.4.to_le_bytes()); }
    let mut f = W::default().u32(files.len() as u32);
    for n in files.keys() { f = f.text(n); } for _ in files { f = f.text(""); } for b in files.values() { f = f.raw(&sha1(b)); } for _ in files { f = f.raw(&[0]); } for _ in files { f = f.u32(0); }
    let mut at = 0usize;
    for b in files.values() {
        let end = at + b.len(); let mut parts = vec![]; while at < end { let n = (MIB - at % MIB).min(end - at); parts.push((at / MIB, at % MIB, n)); at += n; }
        f = f.u32(parts.len() as u32); for (i, off, n) in parts { f = f.u32(28); for g in chunks[i].0 { f = f.u32(g); } f = f.u32(off as u32).u32(n as u32); }
    }
    let custom = W::default().u32(1).text("CloudSaveFolder").text(folder);
    let body = W::default().section(meta).section(c).section(f).section(custom).0; let z = zlib(&body);
    out.push((format!("manifests/{name}.manifest"), W::default().u32(0x44BE_C00C).u32(41).u32(body.len() as u32).u32(z.len() as u32).raw(&sha1(&body)).raw(&[1]).u32(17).raw(&z).0)); Ok(out)
}
/// The files of one set. Everything is checked; names that would leave the folder are refused.
fn unpack(manifest: &[u8], chunk: &mut dyn FnMut(&str) -> Result<Vec<u8>, String>) -> Result<Files, String> {
    let m = ei::parse_manifest(manifest)?; if m.install_size() > MOST { return Err("Epic's cloud save is too large.".into()); }
    let mut have: std::collections::HashMap<ei::Guid, Vec<u8>> = Default::default(); let mut out = Files::new();
    for f in &m.files {
        let name = ei::safe_rel(&f.filename).ok_or("A cloud save has a name that leaves its folder.")?; let mut b = vec![];
        for p in &f.parts {
            if !have.contains_key(&p.guid) { let c = m.chunks.get(&p.guid).ok_or("A cloud save is missing a part.")?; let d = ei::decode_chunk(&chunk(m.chunk_url("", c).trim_start_matches('/'))?, c)?; have.insert(p.guid, d); }
            b.extend_from_slice(have[&p.guid].get(p.offset as usize..p.offset as usize + p.size as usize).ok_or("A cloud save has a part that is too short.")?);
        }
        if sha1(&b) != f.sha1 { return Err("A cloud save does not match its checksum.".into()); } out.insert(name, b);
    }
    Ok(out)
}

// ------------------------------------------------------------------ Epic

/// Where the account's saves of one game are: Epic, or a stand-in in the tests. Names are as in `pack`.
pub trait Store {
    /// The newest set's manifest: its name and time (Unix); None = no saves there.
    fn newest(&mut self) -> Result<Option<(String, i64)>, String>;
    fn get(&mut self, name: &str) -> Result<Vec<u8>, String>;
    fn put(&mut self, files: &[(String, Vec<u8>)]) -> Result<(), String>;
}
pub struct Online<'a> { pub http: &'a dyn Http, pub token: String, pub user: String, pub app: String, pub files: BTreeMap<String, Value> }
impl<'a> Online<'a> {
    pub fn new(http: &'a dyn Http, token: String, user: &str, app: &str) -> Result<Self, String> {
        if [user, app].iter().any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) || s.contains("..")) { return Err("Epic's number for the game was not readable.".into()); }
        Ok(Online { http, token, user: user.into(), app: app.into(), files: BTreeMap::new() })
    }
    fn read(&self, r: Result<crate::net::Response, crate::net::NetError>) -> Result<BTreeMap<String, Value>, String> {
        let r = r.map_err(|_| "Could not reach Epic's cloud saves.".to_string())?; if r.status == 404 { return Ok(BTreeMap::new()); } if r.status != 200 { return Err(format!("Epic's cloud saves answered {}.", r.status)); }
        let v: Value = serde_json::from_str(&r.body).map_err(|_| "Epic's list of cloud saves was not readable.".to_string())?; Ok(names(&v, &self.user, &self.app))
    }
    pub fn list(&mut self) -> Result<(), String> { let r = self.http.get(&format!("{API}/{}/{}/", self.user, self.app), &[("Authorization", &format!("Bearer {}", self.token))], WAIT); self.files = self.read(r)?; Ok(()) }
    /// Signed addresses for new files; the sign-in itself never goes to them.
    fn links(&self, files: &[(String, Vec<u8>)]) -> Result<BTreeMap<String, Value>, String> {
        let l: Vec<&str> = files.iter().map(|f| f.0.as_str()).collect(); let r = self.http.post(&format!("{API}/{}/{}/", self.user, self.app), &[("Authorization", &format!("Bearer {}", self.token)), ("Content-Type", "application/json")], &json!({"files": l}).to_string(), WAIT);
        if let Ok(r) = &r { fits(&serde_json::from_str(&r.body).unwrap_or_default(), files)?; } self.read(r)
    }
}
/// The files of an answer by their short names: a list has them with the account and game in front, the answer about new files does not.
fn names(v: &Value, user: &str, app: &str) -> BTreeMap<String, Value> { let start = format!("{user}/{app}/"); v["files"].as_object().into_iter().flatten().map(|(n, f)| (n.find(&start).map_or(n.as_str(), |i| &n[i + start.len()..]).to_string(), f.clone())).collect() }
/// Epic says how much it takes for one game.
fn fits(v: &Value, files: &[(String, Vec<u8>)]) -> Result<(), String> {
    if v["folderThrottled"] == true { return Err("Epic takes no more saves of this game for now.".into()); } let most = |k: &str| v[k].as_u64().filter(|n| *n > 0).unwrap_or(u64::MAX);
    if files.iter().any(|f| f.1.len() as u64 > most("maxFileSizeBytes")) || files.iter().map(|f| f.1.len() as u64).sum::<u64>() > most("maxFolderSizeBytes") { return Err("The saves are larger than Epic takes for this game.".into()); } Ok(())
}
fn link(f: Option<&Value>, k: &str) -> Result<String, String> { f.and_then(|f| f[k].as_str()).filter(|u| u.starts_with("https://")).map(String::from).ok_or_else(|| "Epic gave no address for a cloud save.".into()) }
impl Store for Online<'_> {
    fn newest(&mut self) -> Result<Option<(String, i64)>, String> {
        self.list()?; Ok(self.files.iter().filter(|(n, _)| n.starts_with("manifests/") && n.ends_with(".manifest")).map(|(n, f)| (n.clone(), f["lastModified"].as_str().and_then(|t| crate::sources::playstation::parse_time(t)).unwrap_or(0))).max_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0))))
    }
    fn get(&mut self, name: &str) -> Result<Vec<u8>, String> {
        if !self.files.contains_key(name) { self.list()?; }
        match self.http.get_bytes(&link(self.files.get(name), "readLink")?, &[], WAIT) { Ok((200, b)) => Ok(b), Ok((c, _)) => Err(format!("Epic did not hand out a cloud save ({c}).")), Err(_) => Err("Could not reach Epic's cloud saves.".into()) }
    }
    fn put(&mut self, files: &[(String, Vec<u8>)]) -> Result<(), String> {
        let l = self.links(files)?;
        for (n, b) in files { match self.http.put_bytes(&link(l.get(n), "writeLink")?, &[], b, Duration::from_secs(120)) { Ok(200..=299) => {} Ok(c) => return Err(format!("Epic did not take a cloud save ({c}).")), Err(_) => return Err("Could not reach Epic's cloud saves.".into()) } }
        self.files.clear(); Ok(())
    }
}

// ------------------------------------------------------------------ the folder

/// `*` and `?`, letter case ignored; `*` also crosses folders.
pub(crate) fn matches(pat: &str, name: &str) -> bool {
    fn go(p: &[char], n: &[char]) -> bool { match p.first() { None => n.is_empty(), Some('*') => (0..=n.len()).any(|i| go(&p[1..], &n[i..])), Some('?') => !n.is_empty() && go(&p[1..], &n[1..]), Some(c) => n.first() == Some(c) && go(&p[1..], &n[1..]) } }
    let l = |s: &str| { let mut v: Vec<char> = s.trim().replace('\\', "/").trim_start_matches("./").to_lowercase().chars().collect(); v.dedup_by(|a, b| *a == '*' && *b == '*'); v }; go(&l(pat), &l(name))
}
/// The user folders a game sees: the person's own on Windows, else those in the game's prefix.
struct Home { dir: PathBuf, /// Documents and Saved Games, where Windows has them elsewhere (OneDrive moves them).
    documents: Option<PathBuf>, saved_games: Option<PathBuf>, /// Nothing may lead out of this through a link.
    limit: Option<PathBuf> }
impl Home {
    fn of(prefix: &Path) -> Option<Home> {
        // (not in the tests, which must never touch the real folders)
        #[cfg(all(windows, not(test)))]
        { let _ = prefix; let dir = PathBuf::from(std::env::var_os("USERPROFILE")?); Some(Home { documents: shell_folder("Personal"), saved_games: shell_folder("{4C5C32FF-BB9D-43B0-B5B4-2D72E54EAAA4}"), dir, limit: None }) }
        #[cfg(not(all(windows, not(test))))]
        {
            let users = crate::wine::c_drive(prefix).join("users");
            let dir = if users.join("steamuser").is_dir() { users.join("steamuser") } else { let mut l: Vec<PathBuf> = std::fs::read_dir(&users).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir() && !p.is_symlink() && p.file_name().is_some_and(|n| n != "Public")).collect(); l.sort(); l.into_iter().next().unwrap_or(users.join("steamuser")) };
            Some(Home { dir, documents: None, saved_games: None, limit: Some(prefix.to_path_buf()) })
        }
    }
}
/// Where Windows says one of the person's folders is; None = in the usual place.
#[cfg(all(windows, not(test)))]
fn shell_folder(name: &str) -> Option<PathBuf> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    let v: String = RegKey::predef(HKEY_CURRENT_USER).open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders").ok()?.get_value(name).ok()?;
    expanded(&v, &|n| std::env::var(n).ok()).map(PathBuf::from).filter(|p| p.is_absolute())
}
/// `%NAME%\rest` with the names filled in; None when one is unknown.
#[cfg_attr(not(windows), allow(dead_code))]
fn expanded(v: &str, var: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut parts = v.split('%'); let mut out = parts.next().unwrap_or("").to_string();
    while let Some(name) = parts.next() { out += &var(name)?; out += parts.next()?; }
    Some(out)
}
/// The folder's address as the game sees it -> on this disk, in the user folders the game sees or its own folder. Letter case is ignored, as on Windows.
pub(crate) fn folder(spec: &str, prefix: &Path, install: &Path, user: &str) -> Result<PathBuf, String> {
    folder_in(spec, &Home::of(prefix).ok_or("Zest cannot tell where this game keeps its saves.")?, install, user)
}
fn folder_in(spec: &str, home: &Home, install: &Path, user: &str) -> Result<PathBuf, String> {
    let bad = || "Zest cannot tell where this game keeps its saves.".to_string(); let spec = spec.replace('\\', "/"); let end = spec.find('}').ok_or_else(bad)?;
    let (mut moved, limit, home) = (None, home.limit.as_deref(), (home.dir.clone(), &home.documents, &home.saved_games));
    let (home, documents, saved_games) = home;
    let (root, first): (PathBuf, &[&str]) = match spec[..=end].to_lowercase().as_str() { "{appdata}" => (home, &["AppData", "Local"]), "{userdir}" => { moved = documents.as_ref().map(|d| ("Documents", d)); (home, &["Documents"]) } "{usersavedgames}" => { moved = saved_games.as_ref().map(|d| ("Saved Games", d)); (home, &["Saved Games"]) } "{userprofile}" => (home, &[]), "{installdir}" => (install.to_path_buf(), &[]), _ => return Err(bad()) };
    let inside = root == install; let mut parts: Vec<String> = first.iter().map(|s| s.to_string()).collect();
    for p in spec[end + 1..].split('/').filter(|p| !p.is_empty() && *p != ".") { if p == ".." { parts.pop().ok_or_else(bad)?; } else if p.eq_ignore_ascii_case("{epicid}") { parts.push(user.into()); } else if p.contains(['{', '}', ':']) { return Err(bad()); } else { parts.push(p.into()); } }
    // never a whole Documents or AppData folder
    let least = if inside { 1 } else if parts.first().is_some_and(|p| p.eq_ignore_ascii_case("AppData")) { 3 } else { 2 }; if parts.len() < least { return Err(bad()); }
    // the folder Windows moved stands in for the usual one, unless the address has climbed out of it
    let moved = moved.filter(|(name, _)| parts.first().is_some_and(|p| p == name)); let skip = usize::from(moved.is_some());
    let mut p = moved.map_or_else(|| root.clone(), |m| m.1.clone());
    for part in &parts[skip..] { let exact = p.join(part); p = if exact.exists() { exact } else { std::fs::read_dir(&p).ok().and_then(|l| l.flatten().map(|e| e.file_name()).find(|n| n.to_string_lossy().eq_ignore_ascii_case(part))).map_or(exact, |n| p.join(n)) }; }
    // a link must not lead out of it (Documents can point to the person's own)
    // (on Windows the person's own folders are the place, wherever their links go)
    let Some(limit) = (if inside { Some(install) } else { limit }) else { return Ok(p) };
    let mut there = p.as_path(); while !there.exists() { there = there.parent().ok_or_else(bad)?; } let real = |x: &Path| std::fs::canonicalize(x).map_err(|_| bad());
    if limit.exists() && !real(there)?.starts_with(real(limit)?) { return Err(bad()); } Ok(p)
}

/// What the store says about a game's saves.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spec { pub folder: String, pub include: Vec<String>, pub exclude: Vec<String> }
/// None = the game has no cloud saves.
pub fn spec(catalog: &Value) -> Option<Spec> {
    let t = |k: &str| catalog.pointer(&format!("/customAttributes/{k}/value")).and_then(|v| v.as_str()).unwrap_or("").trim().to_string(); let l = |k: &str| t(k).split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>();
    Some(Spec { folder: Some(t("CloudSaveFolder")).filter(|f| !f.is_empty())?, include: l("CloudIncludeList"), exclude: l("CloudExcludeList") })
}
impl Spec {
    pub fn to_json(&self) -> Value { json!({"folder": self.folder, "include": self.include, "exclude": self.exclude}) }
    pub fn from_json(v: &Value) -> Option<Spec> { let l = |k: &str| v[k].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect(); Some(Spec { folder: v["folder"].as_str().filter(|f| !f.is_empty())?.into(), include: l("include"), exclude: l("exclude") }) }
    fn wants(&self, name: &str) -> bool {
        if self.exclude.iter().any(|p| matches(p, name)) { return false; } if !self.include.is_empty() { return self.include.iter().any(|p| matches(p, name)); }
        // the whole folder: without what changes at every start and is no save
        !["*.log", "log.txt", "*/log.txt", "unity/*", "*/analytics/*"].iter().any(|p| matches(p, name))
    }
}

pub struct Saves { pub dir: PathBuf, pub spec: Spec, pub state: PathBuf, pub copies: PathBuf, pub user: String, /// How Epic labels the set.
    pub label: String }
/// Epic's sets as the shared rules see them.
struct Sets<'a> { st: &'a mut dyn Store, saves: &'a Saves }
impl Cloud for Sets<'_> {
    fn newest(&mut self) -> Result<Option<(String, i64)>, String> { self.st.newest() }
    fn fetch(&mut self, set: &str) -> Result<Files, String> { let m = self.st.get(set)?; let st = &mut *self.st; unpack(&m, &mut |n| st.get(n)) }
    fn send(&mut self, files: &Files) -> Result<String, String> {
        let t = crate::ubisoft_cloud::iso(crate::signins::now()); let name = format!("{}-{}", t[..10].replace('-', "."), t[11..19].replace(':', ".")); let mut l = pack(files, &self.saves.label, &self.saves.spec.folder, &name)?; let man = l.pop().expect("the manifest is last");
        self.st.put(&l)?;   // the manifest goes last: until then nobody sees the new set
        for (n, b) in &l { if self.st.get(n)? != *b { return Err("A save did not arrive as it was sent.".into()); } } self.st.put(std::slice::from_ref(&man))?;
        if self.st.newest()?.map(|n| n.0).as_deref() != Some(&man.0) || self.st.get(&man.0)? != man.1 { return Err("Epic does not show the new saves.".into()); } Ok(man.0)
    }
}
impl Place for Saves {
    fn read(&self) -> Result<Files, String> { let mut m = Files::new(); walk(&self.dir, "", &|n| self.spec.wants(n), &mut 0, &mut m)?; Ok(m) }
    fn path(&self, name: &str) -> Option<PathBuf> { ei::safe_rel(name).map(|n| self.dir.join(n)) }
}
/// Every wanted file under a folder, by its name from there.
pub(crate) fn walk(d: &Path, rel: &str, wants: &dyn Fn(&str) -> bool, all: &mut u64, m: &mut Files) -> Result<(), String> {
    let e = |e: std::io::Error| format!("Could not read the saves: {e}"); let l = match std::fs::read_dir(d) { Ok(l) => l, Err(x) if x.kind() == std::io::ErrorKind::NotFound => return Ok(()), Err(x) => return Err(e(x)) };
    for f in l { let f = f.map_err(e)?; let t = f.file_type().map_err(e)?; let n = format!("{rel}{}", f.file_name().to_string_lossy());
        if t.is_dir() { if rel.matches('/').count() < 12 { walk(&f.path(), &format!("{n}/"), wants, all, m)?; } }
        else if t.is_file() && !n.ends_with(".zest-part") && wants(&n) { *all += f.metadata().map_err(e)?.len(); if *all > MOST || m.len() > 5000 { return Err("The save folder is too large for the cloud.".into()); } m.insert(n, std::fs::read(f.path()).map_err(e)?); } }
    Ok(())
}
impl Saves {
    pub fn of(spec: Spec, prefix: &Path, install: &Path, user: &str, ids: (&str, &str, &str)) -> Result<Saves, String> {
        let games = prefix.parent().and_then(|p| p.parent()).unwrap_or(prefix); let app: String = ids.2.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        Ok(Saves { dir: folder(&spec.folder, prefix, install, user)?, spec, state: prefix.join("zest/cloud.json"), copies: games.join(".saves").join(app), user: user.into(), label: format!("{}:{}:{}:{user}", ids.0, ids.1, ids.2) })
    }
    /// The saves of a game that was synced before, from what was noted then.
    pub fn noted(prefix: &Path, install: &Path, user: &str, ids: (&str, &str, &str)) -> Option<Saves> { let v: Value = serde_json::from_str(&std::fs::read_to_string(prefix.join("zest/cloud.json")).ok()?).ok()?; Saves::of(Spec::from_json(&v["spec"])?, prefix, install, user, ids).ok() }
    fn rules(&self) -> Rules<'_> { Rules { who: "Epic", place: self, state: self.state.clone(), copies: self.copies.clone(), user: &self.user, extra: self.spec.to_json() } }
    pub fn safe_in_cloud(&self) -> bool { self.rules().safe_in_cloud() }
    pub fn before(&self, st: &mut dyn Store, choice: Option<bool>) -> Result<Option<Differ>, String> { self.rules().before(&mut Sets { st, saves: self }, choice) }
    pub fn after(&self, st: &mut dyn Store) -> Result<(), String> { self.rules().after(&mut Sets { st, saves: self }) }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[derive(Default)] pub(crate) struct Fake { files: Files, pub(crate) order: Vec<String>, refuse: Option<&'static str> }
    impl Store for std::rc::Rc<std::cell::RefCell<Fake>> { fn newest(&mut self) -> Result<Option<(String, i64)>, String> { self.borrow_mut().newest() } fn get(&mut self, n: &str) -> Result<Vec<u8>, String> { self.borrow_mut().get(n) } fn put(&mut self, l: &[(String, Vec<u8>)]) -> Result<(), String> { self.borrow_mut().put(l) } }
    impl Store for Fake {
        fn newest(&mut self) -> Result<Option<(String, i64)>, String> { Ok(self.order.iter().rev().find(|n| n.starts_with("manifests/")).map(|n| (n.clone(), 1_700_000_000))) }
        fn get(&mut self, n: &str) -> Result<Vec<u8>, String> { self.files.get(n).cloned().ok_or("gone".into()) }
        fn put(&mut self, l: &[(String, Vec<u8>)]) -> Result<(), String> { for (n, b) in l { if self.refuse.is_some_and(|r| n.starts_with(r)) { return Err("no".into()); } self.files.insert(n.clone(), b.clone()); self.order.push(n.clone()); } Ok(()) }
    }
    pub(crate) fn set(f: &mut Fake, name: &str, l: &[(&str, &[u8])]) { let m: Files = l.iter().map(|(n, b)| (n.to_string(), b.to_vec())).collect(); f.put(&pack(&m, "l", "{AppData}/G/", name).unwrap()).unwrap(); }
    fn place(tag: &str) -> (PathBuf, Saves) {
        let d = std::env::temp_dir().join(format!("zest_epic_cloud_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); let p = d.join(".prefixes/-1"); std::fs::create_dir_all(crate::wine::c_drive(&p).join("users/steamuser/AppData/Local/g")).unwrap();
        let s = Saves::of(Spec { folder: "{appdata}/G/".into(), include: vec!["*.sav".into()], exclude: vec![] }, &p, &d.join("Game"), "ME", ("n", "c", "App")).unwrap(); assert!(!cfg!(target_os = "linux") || s.dir.ends_with("Local/g"), "letter case is the disk's"); (d, s)
    }
    #[test] fn a_folder_windows_moved_is_followed() {
        let d = std::env::temp_dir().join(format!("zest_moved_{}", std::process::id())); let home = Home { dir: d.join("me"), documents: Some(d.join("OneDrive/Documents")), saved_games: None, limit: None };
        let at = |s: &str| folder_in(s, &home, &d.join("Game"), "ID").unwrap();
        assert_eq!(at("{UserDir}/My Games/X"), d.join("OneDrive/Documents/My Games/X"));
        assert_eq!(at("{UserSavedGames}/X/{EpicID}"), d.join("me/Saved Games/X/ID"));
        assert_eq!(at("{AppData}/../Roaming/X"), d.join("me/AppData/Roaming/X"));
        assert!(folder_in("{UserDir}/", &home, &d, "ID").is_err(), "never all of Documents");
        let var = |n: &str| (n == "USERPROFILE").then(|| "C:\\Users\\me".to_string());
        assert_eq!(expanded("%USERPROFILE%\\Documents", &var).as_deref(), Some("C:\\Users\\me\\Documents"));
        assert_eq!(expanded("D:\\Docs", &var).as_deref(), Some("D:\\Docs")); assert_eq!(expanded("%NOPE%\\x", &var), None);
    }
    #[test] fn the_format_is_epics() {
        // a chunk's hash as Epic's launcher made it covers the window filled up with zeros
        // (the reference value is from a separate program that gives the hashes of three real saves of Epic's launcher)
        let mut w = b"Zest saves".to_vec(); w.resize(MIB, 0); assert_eq!(rolling(&w), 0xB688E9F9EB18370B);
        let big: Vec<u8> = (0..MIB + 5000).map(|i| (i * 7 % 251) as u8).collect(); let f: Files = [("a.sav".to_string(), b"one".to_vec()), ("d/b.sav".into(), big), ("e.sav".into(), vec![]), ("\u{e9}.sav".into(), b"x".to_vec())].into();
        let mut l = pack(&f, "n:c:App:ME", "{AppData}/G/", "2026.12.24-21.00.00").unwrap(); assert_eq!(l.len(), 3); let m = l.pop().unwrap(); assert_eq!(m.0, "manifests/2026.12.24-21.00.00.manifest"); let by: Files = l.into_iter().collect();
        assert_eq!(unpack(&m.1, &mut |n| by.get(n).cloned().ok_or(n.to_string())).unwrap(), f); let p = ei::parse_manifest(&m.1).unwrap(); assert_eq!((p.app_name.as_str(), p.custom["CloudSaveFolder"].as_str(), p.feature_level), ("n:c:App:ME", "{AppData}/G/", 17));
        assert!(unpack(&m.1, &mut |n| { let mut b = by[n].clone(); let i = b.len() - 9; b[i] ^= 1; Ok(b) }).is_err());
        let evil: Files = [("../x".to_string(), b"x".to_vec())].into(); let mut l = pack(&evil, "l", "f", "t").unwrap(); let m = l.pop().unwrap(); assert!(unpack(&m.1, &mut |_| Ok(l[0].1.clone())).is_err());
    }
    #[test] fn saves_go_both_ways_and_a_person_chooses() {
        let (d, s) = place("ways"); let mut c = Fake::default(); let w = |b: &str| std::fs::write(s.dir.join("a.sav"), b).unwrap(); let r = || std::fs::read_to_string(s.dir.join("a.sav")).unwrap(); std::fs::write(s.dir.join("other.txt"), "x").unwrap();
        assert_eq!((s.before(&mut c, None), s.after(&mut c)), (Ok(None), Ok(()))); assert!(c.files.is_empty()); set(&mut c, "1", &[("a.sav", b"cloud")]); assert_eq!(s.before(&mut c, None), Ok(None)); assert_eq!(r(), "cloud"); assert!(s.safe_in_cloud());
        s.after(&mut c).unwrap(); assert_eq!(c.order.len(), 2, "nothing changed, nothing sent"); w("mine"); assert_eq!(s.before(&mut c, None), Ok(None)); s.after(&mut c).unwrap(); assert!(s.safe_in_cloud() && c.files.contains_key("manifests/1.manifest"), "the older set stays");
        w("mine 2"); set(&mut c, "9", &[("a.sav", b"elsewhere")]); assert!(s.before(&mut c, None).unwrap().is_some()); assert!(s.after(&mut c).is_err()); assert_eq!(r(), "mine 2");
        assert_eq!(s.before(&mut c, Some(false)), Ok(None)); assert_eq!(r(), "elsewhere"); assert!(std::fs::read_dir(&s.copies).unwrap().any(|x| std::fs::read(x.unwrap().path().join("a.sav")).unwrap() == b"mine 2")); assert!(s.dir.join("other.txt").exists());
        w("mine 3"); set(&mut c, "99", &[("a.sav", b"again")]); assert_eq!(s.before(&mut c, Some(true)), Ok(None)); assert!(r() == "mine 3" && s.safe_in_cloud());
        std::fs::remove_file(s.dir.join("a.sav")).unwrap(); assert_eq!(s.before(&mut c, None), Ok(None)); assert_eq!(r(), "mine 3", "deleted here, the cloud unchanged: brought back"); let _ = std::fs::remove_dir_all(&d);
    }
    #[test] fn a_failure_changes_nothing() {
        let (d, s) = place("fail"); let mut c = Fake::default(); std::fs::write(s.dir.join("a.sav"), "mine").unwrap(); for r in ["Chunks", "manifests"] { c.refuse = Some(r); assert!(s.after(&mut c).is_err()); assert_eq!(c.newest(), Ok(None)); assert!(!s.safe_in_cloud()); }
        c.refuse = None; set(&mut c, "5", &[("a.sav", b"cloud")]); c.files.retain(|n, _| !n.starts_with("Chunks")); assert!(s.before(&mut c, Some(false)).is_err()); assert_eq!(std::fs::read(s.dir.join("a.sav")).unwrap(), b"mine"); let _ = std::fs::remove_dir_all(&d);
    }
    #[test] fn only_a_folder_of_the_game_and_only_its_saves() {
        let (d, s) = place("where"); let p = d.join(".prefixes/-1"); let f = |x: &str| folder(x, &p, &d.join("Game"), "ME"); let u = crate::wine::c_drive(&p).join("users/steamuser");
        assert_eq!(f("{AppData}/../LocalLow/Dev/Game/").unwrap(), u.join("AppData/LocalLow/Dev/Game")); assert_eq!(f("{AppData}\\Sifu/{EpicID}").unwrap(), u.join("AppData/Local/Sifu/ME")); assert_eq!(f("{InstallDir}/save").unwrap(), d.join("Game/save"));
        for x in ["{AppData}/", "{AppData}/../../../../../x", "{UserDir}", "{UserProfile}/..", "{InstallDir}", "{Other}/x", "/etc", "{UserDir}/{What}/x", "{AppData}/../../x"] { assert!(f(x).is_err(), "{x}"); }
        #[cfg(unix)] { std::os::unix::fs::symlink("/", u.join("Documents")).unwrap(); assert!(f("{UserDir}/Game").is_err(), "a link that leads out"); }
        assert!(matches("*.SAV", "a/b.sav") && matches("Save?.dat", "save1.dat") && !matches("*.sav", "a.sav.bak")); let all = Spec { folder: "x".into(), ..Default::default() }; assert!(all.wants("save/1.dat") && !all.wants("Player.log") && !all.wants("Unity/x/Analytics/values")); assert!(!s.spec.wants("log.txt"));
        for n in ["egstore/savesync/me/App/manifests/1.manifest", "manifests/1.manifest"] { assert!(names(&json!({"files": {n: {}}}), "me", "App").contains_key("manifests/1.manifest")); } let one = [("a".to_string(), vec![0; 10])];
        assert!(fits(&json!({"folderThrottled": false, "maxFileSizeBytes": 10, "maxFolderSizeBytes": 0}), &one).is_ok() && fits(&json!({"folderThrottled": true}), &one).is_err() && fits(&json!({"maxFileSizeBytes": 9}), &one).is_err());
        let c = json!({"customAttributes": {"CloudSaveFolder": {"value": "{AppData}/x/"}, "CloudIncludeList": {"value": "*.a, *.b"}}}); assert_eq!(spec(&c).unwrap().include, ["*.a", "*.b"]); assert_eq!(spec(&json!({})), None);
        assert!(Online::new(&crate::net::UreqHttp::new(), String::new(), "me", "../x").is_err()); let _ = std::fs::remove_dir_all(&d);
    }
    /// Reads the newest saves of ZEST_EPIC_APPS (comma-separated) on the real account. With ZEST_SEND=1 also a small file under a spare name in the first one, which is deleted again.
    #[test] #[ignore] fn real_epic_cloud_round_trip() {
        let dir = PathBuf::from(std::env::var("ZEST_REAL_DIR").unwrap()); let v = crate::secrets::platform_vault().expect("a keyring"); let at = crate::account::plugin_secret_in(v.as_ref(), &dir, "epic_games", "access_token").unwrap(); let me = crate::account::plugin_secret_get(&dir, "epic_games", "account_id").unwrap();
        let http = crate::net::UreqHttp::new(); let apps = std::env::var("ZEST_EPIC_APPS").unwrap(); let apps: Vec<&str> = apps.split(',').collect();
        for a in &apps { let mut o = Online::new(&http, at.clone(), &me, a).unwrap(); let n = o.newest().unwrap(); println!("{a}: {n:?}, {} files there", o.files.len()); if let Some((n, _)) = n { let m = o.get(&n).unwrap(); let f = unpack(&m, &mut |c| o.get(c)).unwrap(); println!("   {:?}", f.iter().map(|(n, b)| (n, b.len())).collect::<Vec<_>>()); } }
        if std::env::var("ZEST_SEND").as_deref() != Ok("1") { return; }
        const NAME: &str = "zest-check/1.bin"; let mut o = Online::new(&http, at.clone(), &me, apps[0]).unwrap(); o.list().unwrap(); assert!(!o.files.contains_key(NAME), "the name is taken: nothing was sent"); let before = o.files.len(); let v: Value = serde_json::from_str(&http.get(&format!("{API}/{me}/{}/", apps[0]), &[("Authorization", &format!("Bearer {at}"))], WAIT).unwrap().body).unwrap(); println!("limits: file {} folder {} throttled {}", v["maxFileSizeBytes"], v["maxFolderSizeBytes"], v["folderThrottled"]);
        let sent = o.put(&[(NAME.into(), b"Zest saves".to_vec())]); println!("sent: {sent:?}; came back the same: {:?}", o.get(NAME).map(|b| b == b"Zest saves"));
        let u = format!("https://datastorage-public-service-liveegs.live.use1a.on.epicgames.com/api/v1/data/egstore/savesync/{me}/{}/{NAME}", apps[0]);
        let gone = ureq::delete(&u).set("Authorization", &format!("Bearer {at}")).call().map(|r| r.status()).map_err(|e| match e { ureq::Error::Status(c, _) => c.to_string(), _ => "no answer".into() }); o.list().unwrap(); println!("deleted: {gone:?}; gone: {}; {before} files before, {} now", !o.files.contains_key(NAME), o.files.len()); assert!(sent.is_ok());
    }
}
