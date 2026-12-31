//! Ubisoft's cloud saves. The list of a game's saves is one entity of the account (`upcCloudSaveUplayId_<product>`); the files, packed with zlib, go through signed addresses that the launcher
//! service gives out. Facts: `YoobieRE/ubisoft-demux-node` (MIT) for the messages, `Foxtrot47/Ubisoft-Connect-RE` for the order of an upload.
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use serde_json::{json, Value};
use crate::net::{log, Http};
use crate::ubisoft_account::{ownership_token, Demux, In, Out, Service, Session, UbiErr};

const WAIT: Duration = Duration::from_secs(30);
const MAX: u64 = 256 << 20;
fn other(m: impl Into<String>) -> UbiErr { UbiErr::Other(m.into()) }

/// MD5, which the storage service wants with an upload (a check for transfer errors, nothing secret).
pub fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 16] = [7, 12, 17, 22, 5, 9, 14, 20, 4, 11, 16, 23, 6, 10, 15, 21];
    let k: Vec<u32> = (0..64).map(|i| (((i + 1) as f64).sin().abs() * 4294967296.0) as u32).collect();
    let mut h: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    let mut m = data.to_vec(); m.push(0x80); while m.len() % 64 != 56 { m.push(0); } m.extend(((data.len() as u64).wrapping_mul(8)).to_le_bytes());
    for b in m.chunks(64) {
        let w: Vec<u32> = b.chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect(); let [mut a, mut b, mut c, mut d] = h;
        for i in 0..64 {
            let (f, g) = match i / 16 { 0 => ((b & c) | (!b & d), i), 1 => ((d & b) | (!d & c), (5 * i + 1) % 16), 2 => (b ^ c ^ d, (3 * i + 5) % 16), _ => (c ^ (b | !d), (7 * i) % 16) };
            let t = a.wrapping_add(f).wrapping_add(k[i]).wrapping_add(w[g]); a = d; d = c; c = b; b = b.wrapping_add(t.rotate_left(S[i / 16 * 4 + i % 4]));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d]) { *x = x.wrapping_add(y); }
    }
    let mut o = [0; 16]; for (i, x) in h.iter().enumerate() { o[i * 4..i * 4 + 4].copy_from_slice(&x.to_le_bytes()); } o
}
pub(crate) fn base64(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    b.chunks(3).map(|c| { let n = c.iter().fold(0u32, |n, x| n << 8 | *x as u32) << (8 * (3 - c.len())); (0..4).map(|i| if i <= c.len() { A[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' }).collect::<String>() }).collect()
}

/// The files of one game's cloud saves.
pub struct Cloud<'a> { http: &'a dyn Http, demux: Demux, service: Service, token: String, user: String, product: u64 }
impl<'a> Cloud<'a> {
    pub fn open(http: &'a dyn Http, s: &Session, mut demux: Demux, mut own: Service, product: u64) -> Result<Cloud<'a>, UbiErr> {
        let token = ownership_token(&mut demux, &mut own, s, product)?; let service = demux.open("cloudsave_service")?; Ok(Cloud { http, demux, service, token, user: s.user_id.clone(), product })
    }
    /// The signed address for one slot: 1 = put, 2 = get, 3 = delete.
    fn address(&mut self, method: u64, slot: &str, put: Option<(usize, &str)>) -> Result<String, UbiErr> {
        let item = Out::default().text(1, slot); let item = match put { Some((n, md5)) => item.msg(2, Out::default().int(1, n as u64).text(2, md5)), None => item }; let (token, p) = (self.token.clone(), self.product);
        let r = self.demux.call(&mut self.service, |q| q.msg(2, Out::default().text(1, &token).int(2, p).int(3, method).msg(4, item)))?;
        let r = In::parse(&r).and_then(|r| r.msg(2)).filter(|r| r.int(1) == 1).ok_or_else(|| other("Ubisoft did not open its cloud saves for this game."))?;
        // only ever this account's, this game's and this slot's place
        r.msg(2).map(|h| h.text(2)).filter(|u| u.starts_with("https://") && u.split('?').next().unwrap_or("").ends_with(&format!("/{}/{p}/{slot}.savegame", self.user))).ok_or_else(|| other("Ubisoft gave no address for the cloud save."))
    }
    /// None = there is nothing in this slot.
    pub fn get(&mut self, slot: &str) -> Result<Option<Vec<u8>>, UbiErr> {
        let u = self.address(2, slot, None)?;
        match self.http.get_bytes(&u, &[], WAIT) {
            Ok((200, b)) => { let mut t = vec![]; flate2::read::ZlibDecoder::new(&b[..]).take(MAX).read_to_end(&mut t).map_err(|_| other("A cloud save came damaged."))?; Ok(Some(t)) }
            Ok((404, _)) => Ok(None), Ok((c, _)) => Err(other(format!("Ubisoft's cloud answered {c}."))), Err(_) => Err(other("Could not reach Ubisoft's cloud saves.")),
        }
    }
    pub fn put(&mut self, slot: &str, save: &[u8]) -> Result<(), UbiErr> {
        let mut z = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::default()); let b = z.write_all(save).and_then(|_| z.finish()).map_err(|e| other(e.to_string()))?; let sum = base64(&md5(&b));
        let u = self.address(1, slot, Some((b.len(), &sum)))?;
        match self.http.put_bytes(&u, &[("Content-MD5", &sum)], &b, WAIT) { Ok(200..=299) => Ok(()), Ok(c) => Err(other(format!("Ubisoft's cloud did not take the save ({c})."))), Err(_) => Err(other("Could not reach Ubisoft's cloud saves.")) }
    }
}

// ------------------------------------------------------------------ keeping both sides the same

/// Where the account's saves of one game are: Ubisoft, or a stand-in in the tests.
pub trait Store {
    /// The entity with the list; None = the account has none for this game (yet).
    fn list(&mut self) -> Result<Option<Value>, String>;
    /// Makes an empty list, for a game that has cloud saves but never sent one. false = the game has no cloud saves.
    fn create_list(&mut self) -> Result<bool, String>;
    fn write_list(&mut self, entity: &Value) -> Result<(), String>;
    fn get(&mut self, slot: &str) -> Result<Option<Vec<u8>>, String>;
    fn put(&mut self, slot: &str, save: &[u8]) -> Result<(), String>;
}
pub struct Online<'a> { pub http: &'a dyn Http, pub session: Session, pub product: u64, /// Ubisoft's entry says the game has cloud saves.
    pub has_cloud_saves: bool, cloud: Option<Cloud<'a>> }
impl<'a> Online<'a> {
    pub fn new(http: &'a dyn Http, session: Session, product: u64) -> Self { Online { http, session, product, has_cloud_saves: false, cloud: None } }
    fn cloud(&mut self) -> Result<&mut Cloud<'a>, String> {
        if self.cloud.is_none() { let (d, own, _) = crate::ubisoft_account::open_owned(&self.session).map_err(UbiErr::text)?; self.cloud = Some(Cloud::open(self.http, &self.session, d, own, self.product).map_err(UbiErr::text)?); }
        Ok(self.cloud.as_mut().expect("just opened"))
    }
}
const API: &str = "https://public-ubiservices.ubi.com/v1/profiles";
/// Where Ubisoft Connect keeps the lists, the same for every game.
const LIST_SPACE: &str = "e17be87d-2996-4f3b-97c4-19bb2dae2933";
/// Does the launcher's entry about a game say that it has cloud saves?
pub fn has_cloud_saves(config: &str) -> bool { config.lines().any(|l| l.trim() == "cloud_saves: yes") }
impl Store for Online<'_> {
    fn list(&mut self) -> Result<Option<Value>, String> {
        let auth = format!("Ubi_v1 t={}", self.session.ticket); let name = format!("upcCloudSaveUplayId_{}", self.product);
        let r = self.http.get(&format!("{API}/{}/entities?name={name}", self.session.user_id), &[("Ubi-AppId", crate::ubisoft_account::APP_ID), ("Ubi-SessionId", &self.session.session_id), ("Authorization", &auth)], WAIT).map_err(|_| "Could not reach Ubisoft's cloud saves.".to_string())?;
        if r.status != 200 { return Err(format!("Ubisoft's list of cloud saves answered {}.", r.status)); }
        let v: Value = serde_json::from_str(&r.body).map_err(|_| "Ubisoft's list of cloud saves was not readable.".to_string())?;
        Ok(v["entities"].as_array().ok_or("Ubisoft's list of cloud saves was not readable.")?.iter().find(|e| e["name"] == name.as_str()).cloned())
    }
    fn create_list(&mut self) -> Result<bool, String> {
        if !self.has_cloud_saves { return Ok(false); }
        let auth = format!("Ubi_v1 t={}", self.session.ticket);
        let body = json!({"name": format!("upcCloudSaveUplayId_{}", self.product), "type": "cloudSave", "spaceId": LIST_SPACE, "tags": [], "obj": {"slots": [], "timestamp": crate::signins::now().to_string(), "pc_name": "Zest"}}).to_string();
        let r = self.http.post(&format!("{API}/{}/entities", self.session.user_id), &[("Ubi-AppId", crate::ubisoft_account::APP_ID), ("Ubi-SessionId", &self.session.session_id), ("Authorization", &auth), ("Content-Type", "application/json")], &body, WAIT).map_err(|_| "Could not reach Ubisoft's cloud saves.".to_string())?;
        if !(200..=299).contains(&r.status) { return Err(format!("Ubisoft did not make a list of saves for this game ({}).", r.status)); }
        log("Ubisoft saves: made this game's first list of cloud saves"); Ok(true)
    }
    fn write_list(&mut self, e: &Value) -> Result<(), String> {
        let id = e["entityId"].as_str().filter(|i| i.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')).ok_or("Ubisoft's list of cloud saves has no number.")?; let auth = format!("Ubi_v1 t={}", self.session.ticket);
        let body = json!({"revision": e["revision"], "name": e["name"], "type": e["type"], "spaceId": e["spaceId"], "tags": e["tags"], "obj": e["obj"]}).to_string();
        match self.http.put_bytes(&format!("{API}/entities/{id}"), &[("Ubi-AppId", crate::ubisoft_account::APP_ID), ("Ubi-SessionId", &self.session.session_id), ("Authorization", &auth), ("Content-Type", "application/json")], body.as_bytes(), WAIT) {
            Ok(200..=299) => Ok(()), Ok(c) => Err(format!("Ubisoft did not take the new list of saves ({c}).")), Err(_) => Err("Could not reach Ubisoft's cloud saves.".into()) }
    }
    fn get(&mut self, slot: &str) -> Result<Option<Vec<u8>>, String> { self.cloud()?.get(slot).map_err(UbiErr::text) }
    fn put(&mut self, slot: &str, save: &[u8]) -> Result<(), String> { self.cloud()?.put(slot, save).map_err(UbiErr::text) }
}

type Files = BTreeMap<String, Vec<u8>>;
fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
/// The game's save files here (`1.save`), by slot number.
fn local(dir: &Path) -> std::io::Result<Files> {
    let mut m = Files::new(); let l = match std::fs::read_dir(dir) { Ok(l) => l, Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(m), Err(e) => return Err(e) };
    for e in l { let p = e?.path(); if let Some(n) = p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".save")).filter(|n| is_slot(n)) { let b = std::fs::read(&p)?; if !b.is_empty() { m.insert(n.to_string(), b); } } }
    Ok(m)
}
fn is_slot(n: &str) -> bool { !n.is_empty() && n.len() < 10 && n.bytes().all(|b| b.is_ascii_digit()) }
/// Slot and size of every save in the list.
fn slots(e: &Value) -> Vec<(String, u64)> { e["obj"]["slots"].as_array().map(|a| a.iter().map(|s| (s["id"].as_u64().map_or(String::new(), |i| i.to_string()), s["size"].as_u64().unwrap_or(0))).filter(|s| is_slot(&s.0)).collect()).unwrap_or_default() }

/// What was the same on both sides last time.
#[derive(Default, Clone, PartialEq, Debug)]
struct Known { revision: Option<u64>, files: BTreeMap<String, String> }
fn sums(f: &Files) -> BTreeMap<String, String> { f.iter().map(|(k, b)| (k.clone(), hex(&md5(b)))).collect() }

/// The two sides differ and neither is simply newer: when the saves here and those in the cloud were made (Unix time).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Differ { pub here: i64, pub cloud: i64 }

pub struct Saves { pub dir: PathBuf, pub state: PathBuf, pub copies: PathBuf, pub user: String }
impl Saves {
    /// `prefix` is `<games folder>/.prefixes/<game>`; copies of replaced saves go to `<games folder>/.saves/<product>`.
    pub fn of(prefix: &Path, user: &str, product: u64) -> Saves {
        let games = prefix.parent().and_then(|p| p.parent()).unwrap_or(prefix);
        Saves { dir: crate::sources::ea_install::c_drive(prefix).join(crate::ubisoft_play::LAUNCHER_DIR).join("savegames").join(user).join(product.to_string()), state: prefix.join("zest/cloud.json"), copies: games.join(".saves").join(product.to_string()), user: user.into() }
    }
    fn known(&self) -> Known {
        let v = std::fs::read_to_string(&self.state).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).filter(|v| v["user"] == self.user.as_str()).unwrap_or_default();
        Known { revision: v["revision"].as_u64(), files: v["files"].as_object().map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect()).unwrap_or_default() }
    }
    fn note(&self, k: &Known) -> Result<(), String> { self.state.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(&self.state, json!({"user": self.user, "revision": k.revision, "files": k.files}).to_string())).map_err(|e| format!("Could not note the state of the saves: {e}")) }
    /// Every save here is in the cloud as it is (asks nobody).
    pub fn safe_in_cloud(&self) -> bool { let k = self.known(); k.revision.is_some() && local(&self.dir).is_ok_and(|f| !f.is_empty() && sums(&f) == k.files) }
    /// A copy of saves that are about to be replaced; the last ten are kept.
    fn copy(&self, what: &str, f: &Files) -> Result<(), String> {
        if f.is_empty() { return Ok(()); }
        (|| { let base = format!("{}-{what}", crate::signins::now()); let mut d = self.copies.join(&base); let mut n = 1; while d.exists() { n += 1; d = self.copies.join(format!("{base}-{n}")); } std::fs::create_dir_all(&d)?; for (k, b) in f { std::fs::write(d.join(format!("{k}.save")), b)?; }
            let mut l: Vec<PathBuf> = std::fs::read_dir(&self.copies)?.filter_map(|e| Some(e.ok()?.path())).filter(|p| p.is_dir()).collect(); l.sort(); for old in l.iter().rev().skip(10) { let _ = std::fs::remove_dir_all(old); } Ok(()) })().map_err(|e: std::io::Error| format!("Could not keep a copy of the saves: {e}"))
    }
    /// Before a start: brings newer saves from the cloud, or says that a person has to choose. `choice` = their answer (true = the saves here).
    pub fn before(&self, st: &mut dyn Store, choice: Option<bool>) -> Result<Option<Differ>, String> {
        let Some(e) = st.list()? else { return Ok(None) }; let here = local(&self.dir).map_err(|e| format!("Could not read the saves: {e}"))?; let k = self.known(); let cloud = slots(&e); let revision = e["revision"].as_u64();
        let (mine, theirs) = (sums(&here) != k.files, !cloud.is_empty() && revision != k.revision);
        // what changed only here goes up after the game; with no saves here at all (deleted, a fresh folder) the cloud's come back, or the game's blank ones would go up over them
        if !theirs && choice.is_none() && !(here.is_empty() && !cloud.is_empty()) { return Ok(None); }
        if mine && !here.is_empty() && choice.is_none() {
            let made = here.keys().filter_map(|s| std::fs::metadata(self.dir.join(format!("{s}.save"))).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).max().unwrap_or(0);
            let t = &e["obj"]["timestamp"]; return Ok(Some(Differ { here: made, cloud: t.as_i64().or_else(|| t.as_str()?.parse().ok()).unwrap_or(0) }));
        }
        if choice == Some(true) { return self.send(st, &e, &here).map(|_| None); }
        if cloud.is_empty() { return Ok(None); }
        let mut new = Files::new();
        for (slot, size) in &cloud { let b = st.get(slot)?.ok_or("A cloud save is missing at Ubisoft.")?; if b.len() as u64 != *size { return Err("A cloud save does not match Ubisoft's list.".into()); } new.insert(slot.clone(), b); }
        self.copy("here", &here)?;
        (|| { std::fs::create_dir_all(&self.dir)?; for (s, b) in &new { let t = self.dir.join(format!("{s}.save.zest-part")); std::fs::write(&t, b)?; std::fs::rename(&t, self.dir.join(format!("{s}.save")))?; }
            for s in here.keys().filter(|s| !new.contains_key(*s)) { std::fs::remove_file(self.dir.join(format!("{s}.save")))?; } Ok(()) })().map_err(|e: std::io::Error| format!("Could not write the saves: {e}"))?;
        log(&format!("Ubisoft saves: {} brought from the cloud", new.len())); self.note(&Known { revision, files: sums(&new) })?; Ok(None)
    }
    /// After the game: sends what changed. A cloud that changed meanwhile is left alone (the next start asks).
    pub fn after(&self, st: &mut dyn Store) -> Result<(), String> {
        let here = local(&self.dir).map_err(|e| format!("Could not read the saves: {e}"))?; let k = self.known(); if here.is_empty() || sums(&here) == k.files { return Ok(()); }
        let e = match st.list()? { Some(e) => e, None => { if !st.create_list()? { log("Ubisoft saves: this game has no cloud saves"); return Ok(()); } st.list()?.ok_or("Ubisoft did not keep the new list of saves.")? } };
        if !slots(&e).is_empty() && e["revision"].as_u64() != k.revision { return Err("the cloud has other saves; the next start asks which to keep".into()); }
        self.send(st, &e, &here)
    }
    fn send(&self, st: &mut dyn Store, e: &Value, here: &Files) -> Result<(), String> {
        if here.is_empty() { return Err("There are no saves here to send.".into()); }
        // the launcher's own 548 bytes at the start of each save: a mark that is the same in all of them and in the list
        if here.values().any(|b| b.len() < 548 || b[..4] != 548u32.to_le_bytes()) { return Err("These saves are not in the form Ubisoft's launcher uses, so they stay on this PC.".into()); }
        let mark = hex(&crate::sources::amazon_games::random(16)?); let stamped: Files = here.iter().map(|(s, b)| { let mut b = b.clone(); b[8..40].copy_from_slice(mark.as_bytes()); (s.clone(), b) }).collect();
        let mut old = Files::new(); for (s, _) in slots(e) { if let Some(b) = st.get(&s)? { old.insert(s, b); } } self.copy("cloud", &old)?;
        let r = (|| { for (s, b) in &stamped { st.put(s, b)?; if st.get(s)?.as_ref() != Some(b) { return Err("A save did not arrive as it was sent.".to_string()); } }
            let now = crate::signins::now(); let mut n = e.clone();
            n["obj"]["slots"] = here.iter().map(|(s, b)| json!({"id": s.parse::<u64>().unwrap_or(0), "filename": s, "hash": mark, "size": b.len(), "lastModified": iso(now)})).collect(); n["obj"]["timestamp"] = json!(now.to_string()); n["obj"]["pc_name"] = json!("Zest"); st.write_list(&n) })();
        if let Err(why) = r {
            // the list still describes the old files: put them back
            for (s, b) in &old { if let Err(e) = st.put(s, b) { log(&format!("Ubisoft saves: slot {s} could not be put back ({e}); a copy is in {}", self.copies.display())); } } return Err(why);
        }
        let l = st.list()?.ok_or("Ubisoft's list of saves is gone.")?; if !slots(&l).iter().map(|s| &s.0).eq(here.keys()) { return Err("Ubisoft's list does not show the new saves.".into()); }
        log(&format!("Ubisoft saves: {} sent to the cloud", here.len())); self.note(&Known { revision: l["revision"].as_u64(), files: sums(here) })
    }
}
pub(crate) fn iso(t: i64) -> String { let (d, s) = (t.div_euclid(86400), t.rem_euclid(86400)); let (y, m, day) = civil(d); format!("{y:04}-{m:02}-{day:02}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60) }
/// Days since 1970 as a date.
fn civil(z: i64) -> (i64, i64, i64) { let z = z + 719468; let era = z.div_euclid(146097); let doe = z.rem_euclid(146097); let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); let mp = (5 * doy + 2) / 153; let m = if mp < 10 { mp + 3 } else { mp - 9 }; (yoe + era * 400 + i64::from(m <= 2), m, doy - (153 * mp + 2) / 5 + 1) }

#[cfg(test)]
mod tests {
    #[derive(Default)] struct Fake { creates: bool, files: Files, entity: Option<Value>, refuse: bool }
    impl Store for Fake {
        fn create_list(&mut self) -> Result<bool, String> { if self.creates { self.entity = Some(json!({"entityId": "e-2", "revision": 0, "name": "n", "obj": {"slots": []}})); } Ok(self.creates) }
        fn list(&mut self) -> Result<Option<Value>, String> { Ok(self.entity.clone()) }
        fn write_list(&mut self, e: &Value) -> Result<(), String> { if self.refuse { return Err("no".into()); } let mut e = e.clone(); e["revision"] = json!(e["revision"].as_u64().unwrap() + 1); self.entity = Some(e); Ok(()) }
        fn get(&mut self, s: &str) -> Result<Option<Vec<u8>>, String> { Ok(self.files.get(s).cloned()) }
        fn put(&mut self, s: &str, b: &[u8]) -> Result<(), String> { self.files.insert(s.into(), b.to_vec()); Ok(()) }
    }
    fn save(c: u8) -> Vec<u8> { let mut b = vec![0; 600]; b[..4].copy_from_slice(&548u32.to_le_bytes()); b[599] = c; b }
    fn place(tag: &str) -> (PathBuf, Saves) { let d = std::env::temp_dir().join(format!("zest_ubi_cloud_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); let mut s = Saves::of(&d.join(".prefixes/-1"), "U", 54); s.dir = d.join("saves");   // on Windows the real place is one folder of the real C:, which tests would share
        std::fs::create_dir_all(&s.dir).unwrap(); (d, s) }
    fn cloud_with(l: &[(&str, u8)]) -> Fake { Fake { creates: false, files: l.iter().map(|(s, c)| (s.to_string(), save(*c))).collect(), refuse: false, entity: Some(json!({"entityId": "e-1", "revision": 1, "name": "n", "obj": {"timestamp": "1482565627", "slots": l.iter().map(|(s, _)| json!({"id": s.parse::<u64>().unwrap(), "size": 600})).collect::<Vec<_>>()}})) } }
    #[test] fn saves_go_both_ways_and_the_replaced_ones_are_kept() {
        let (d, s) = place("ways"); let mut c = cloud_with(&[("1", 7), ("2", 8)]); let write = |n: &str, b: u8| std::fs::write(s.dir.join(format!("{n}.save")), save(b)).unwrap(); let last = |n: &str| local(&s.dir).unwrap()[n][599];
        assert_eq!(s.before(&mut c, None), Ok(None)); assert_eq!((last("1"), last("2")), (7, 8)); assert!(s.safe_in_cloud()); assert_eq!(s.after(&mut c), Ok(())); assert_eq!(c.entity.as_ref().unwrap()["revision"], 1, "nothing changed, nothing sent");
        write("1", 9); assert!(!s.safe_in_cloud()); assert_eq!(s.before(&mut c, None), Ok(None), "only this side changed"); assert_eq!(s.after(&mut c), Ok(())); assert!(s.safe_in_cloud());
        let e = c.entity.clone().unwrap(); let mark = e["obj"]["slots"][0]["hash"].as_str().unwrap().to_string(); assert_eq!((e["revision"].as_u64(), c.files["1"][599], &c.files["2"][8..40]), (Some(2), 9, mark.as_bytes())); assert_eq!(local(&s.dir).unwrap()["1"][8..40], [0; 32], "the game's own file is not touched");
        let kept: Vec<_> = std::fs::read_dir(&s.copies).unwrap().map(|x| x.unwrap().path()).collect(); assert_eq!((kept.len(), std::fs::read(kept[0].join("1.save")).unwrap()[599]), (1, 7));
        // another PC wrote: taken as it is, and a save it deleted goes here too
        c.files.insert("1".into(), save(20)); c.entity.as_mut().unwrap()["revision"] = json!(5); c.entity.as_mut().unwrap()["obj"]["slots"] = json!([{"id": 1, "size": 600}]);
        assert_eq!(s.before(&mut c, None), Ok(None)); assert_eq!((local(&s.dir).unwrap().len(), last("1")), (1, 20));
        std::fs::remove_file(s.dir.join("1.save")).unwrap(); assert_eq!(s.before(&mut c, None), Ok(None)); assert_eq!(last("1"), 20, "deleted here, the cloud unchanged: brought back"); let _ = std::fs::remove_dir_all(&d);
    }
#[test] fn a_game_that_never_sent_a_save_gets_its_first_list() {
        let (d, s) = place("first"); std::fs::write(s.dir.join("1.save"), save(3)).unwrap();
        let mut no = Fake::default(); assert_eq!(s.after(&mut no), Ok(())); assert!(no.entity.is_none() && no.files.is_empty(), "a game without cloud saves gets no list");
        let mut c = Fake { creates: true, ..Default::default() }; assert_eq!(s.before(&mut c, None), Ok(None)); assert_eq!(s.after(&mut c), Ok(())); assert_eq!((c.files["1"][599], s.safe_in_cloud()), (3, true));
        assert!(has_cloud_saves("root:\n  start_game:\n  cloud_saves: yes\n") && !has_cloud_saves("  cloud_saves: no\n")); let _ = std::fs::remove_dir_all(&d);
    }
    #[test] fn when_both_sides_changed_a_person_chooses() {
        let (d, s) = place("both"); let write = |b: u8| std::fs::write(s.dir.join("1.save"), save(b)).unwrap(); let last = || local(&s.dir).unwrap()["1"][599];
        write(1); let mut c = cloud_with(&[("1", 2), ("2", 3)]); assert_eq!(s.before(&mut c, None).unwrap().unwrap().cloud, 1482565627); assert!(s.after(&mut c).is_err()); assert_eq!((last(), c.files["1"][599]), (1, 2), "nothing moved");
        assert_eq!(s.before(&mut c, Some(false)), Ok(None)); assert_eq!(last(), 2); assert!(std::fs::read_dir(&s.copies).unwrap().any(|x| std::fs::read(x.unwrap().path().join("1.save")).unwrap()[599] == 1));
        write(4); c.entity.as_mut().unwrap()["revision"] = json!(9); assert!(s.before(&mut c, None).unwrap().is_some()); assert_eq!(s.before(&mut c, Some(true)), Ok(None)); assert_eq!((last(), c.files["1"][599], s.safe_in_cloud()), (4, 4, true)); let _ = std::fs::remove_dir_all(&d);
    }
    #[test] fn a_failed_upload_leaves_the_cloud_as_it_was() {
        let (d, s) = place("fail"); let mut c = cloud_with(&[("1", 2)]); s.before(&mut c, None).unwrap(); std::fs::write(s.dir.join("1.save"), save(5)).unwrap(); c.refuse = true;
        assert!(s.after(&mut c).is_err()); assert_eq!(c.files["1"][599], 2); assert!(!s.safe_in_cloud()); c.refuse = false; assert_eq!(s.after(&mut c), Ok(())); assert_eq!(c.files["1"][599], 5);
        std::fs::write(s.dir.join("1.save"), b"something else").unwrap(); assert!(s.after(&mut c).unwrap_err().contains("stay on this PC")); assert_eq!(c.files["1"][599], 5);
        // a short download is refused and nothing here is replaced
        c.entity.as_mut().unwrap()["revision"] = json!(40); c.files.insert("1".into(), vec![1; 9]); assert!(s.before(&mut c, Some(false)).is_err()); assert_eq!(local(&s.dir).unwrap()["1"], b"something else");
        let mut none = Fake::default(); assert_eq!((s.before(&mut none, None), s.after(&mut none)), (Ok(None), Ok(()))); assert_eq!(iso(1482565627), "2016-12-24T07:47:07Z"); let _ = std::fs::remove_dir_all(&d);
    }

    use super::*;
    use crate::ubisoft_account as ua;
    #[test] fn the_upload_check_is_md5_in_base64() {
        let hex = |b: &[u8]| md5(b).iter().map(|x| format!("{x:02x}")).collect::<String>();
        assert_eq!((hex(b"").as_str(), hex(b"abc").as_str(), hex(&[b'1'; 64]).len()), ("d41d8cd98f00b204e9800998ecf8427e", "900150983cd24fb0d6963f7d28e17f72", 32)); assert_eq!(hex(b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"), "57edf4a22be3c955ac49da2e2107b67a");
        assert_eq!((base64(b"abc"), base64(b"ab"), base64(b"a")), ("YWJj".into(), "YWI=".into(), "YQ==".into()));
    }
    /// The first upload of a game that has no list yet, through the same way a finished game takes: ZEST_UBI_PRODUCT, and ZEST_UBI_SAVES = a folder with its `.save` files (copied, never changed).
    #[test] #[ignore] fn real_ubisoft_cloud_first_upload() {
        let s = ua::tests::real_session(); let http = crate::net::UreqHttp::new(); let p: u64 = std::env::var("ZEST_UBI_PRODUCT").unwrap().parse().unwrap(); crate::net::set_logger(|m| println!("{m}"));
        let d = std::env::temp_dir().join(format!("zest_ubi_first_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); let saves = Saves::of(&d.join(".prefixes/-1"), &s.user_id, p); std::fs::create_dir_all(&saves.dir).unwrap();
        for f in std::fs::read_dir(std::env::var("ZEST_UBI_SAVES").unwrap()).unwrap().flatten() { std::fs::copy(f.path(), saves.dir.join(f.file_name())).unwrap(); }
        let owned = ua::open_owned(&s).map_err(|e| e.text()).unwrap().2; let mut c = Online::new(&http, s.clone(), p); c.has_cloud_saves = has_cloud_saves(&owned.iter().find(|g| g.product == p).unwrap().config);
        println!("has cloud saves: {}", c.has_cloud_saves); println!("result: {:?}", saves.after(&mut c)); println!("in the list: {:?}", c.list().unwrap().map(|e| slots(&e))); let _ = std::fs::remove_dir_all(&d);
    }
    /// What the account's save lists look like (no names of people or save marks are printed).
    #[test] #[ignore] fn real_ubisoft_cloud_lists() {
        let s = ua::tests::real_session(); let http = crate::net::UreqHttp::new(); let auth = format!("Ubi_v1 t={}", s.ticket);
        for g in ua::open_owned(&s).map_err(|e| e.text()).unwrap().2 { if [54, 205, 46, 1803, 5487, 5595, 80].contains(&g.product) { println!("config {}:", g.product); let l: Vec<&str> = g.config.lines().collect(); for (i, x) in l.iter().enumerate() { if x.contains("cloud_saves") || x.contains("savegames") { for y in &l[i..(i + 8).min(l.len())] { println!("    {y}"); } break; } } } }
        for p in [54u64, 205, 46, 1803, 5487] {
            let name = format!("upcCloudSaveUplayId_{p}");
            let r = http.get(&format!("{API}/{}/entities?name={name}", s.user_id), &[("Ubi-AppId", ua::APP_ID), ("Ubi-SessionId", &s.session_id), ("Authorization", &auth)], WAIT).unwrap();
            let v: Value = serde_json::from_str(&r.body).unwrap(); let e = v["entities"].as_array().and_then(|a| a.iter().find(|e| e["name"] == name.as_str()).cloned());
            match e { None => println!("{p}: none ({})", r.status), Some(e) => println!("{p}: keys {:?}\n   type {} space {} tags {} revision {} obj keys {:?}", e.as_object().map(|o| o.keys().collect::<Vec<_>>()), e["type"], e["spaceId"], e["tags"], e["revision"], e["obj"].as_object().map(|o| o.keys().collect::<Vec<_>>())) }
        }
    }
    /// Sends a copy of a save to a slot no game uses, reads it back, and deletes it. The account's list of saves and its real slots stay as they are. ZEST_UBI_SAVE = the file, ZEST_UBI_PRODUCT = the game.
    #[test] #[ignore] fn real_ubisoft_cloud_round_trip() {
        const SLOT: &str = "9471"; let s = ua::tests::real_session(); let http = crate::net::UreqHttp::new(); let p: u64 = std::env::var("ZEST_UBI_PRODUCT").unwrap().parse().unwrap(); let save = std::fs::read(std::env::var("ZEST_UBI_SAVE").unwrap()).unwrap();
        let (d, own, _) = ua::open_owned(&s).map_err(|e| e.text()).unwrap(); let mut c = Cloud::open(&http, &s, d, own, p).map_err(|e| e.text()).unwrap();
        assert!(c.get(SLOT).map_err(|e| e.text()).unwrap().is_none(), "the slot is not empty: nothing was sent"); println!("the spare slot is empty");
        let sent = c.put(SLOT, &save).map_err(|e| e.text()); println!("sent {} bytes: {sent:?}", save.len()); let back = c.get(SLOT).map_err(|e| e.text()); println!("came back the same: {:?}", back.as_ref().map(|b| b.as_deref() == Some(&save[..])));
        let u = c.address(3, SLOT, None).map_err(|e| e.text()).unwrap(); let gone = ureq::delete(&u).call().map(|r| r.status()).map_err(|e| match e { ureq::Error::Status(c, _) => c.to_string(), _ => "no answer".into() }); println!("deleted: {gone:?}; empty again: {:?}", c.get(SLOT).map_err(|e| e.text()).map(|b| b.is_none()));
        assert!(sent.is_ok());
    }
}
