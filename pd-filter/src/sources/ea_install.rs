//! Downloads an EA game without the EA App and sets it up in a Wine prefix of its own (Linux and macOS; opt-in). EA hands out each build as one zip on its servers, read here with ranged
//! requests, several files at a time. Then EA's own setup step (`__Installer/Touchup.exe`) runs once: it puts the chosen language's files in place and writes the game's registry
//! entries. What was installed and how to start it is kept in the game's folder (`MARKER`); `ea_play.rs` starts it. Worked out against real games in December 2026.
use super::ea_manifest::{case_insensitive_join, manifest_text};
use super::Action;
use crate::proc::Hide;
use crate::archive::{extract_checked, safe_rel, zip_entries, Entry};
use crate::net::{log, Http};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const MARKER: &str = ".zest-ea.json";
/// Which build a download that has not finished yet is of: files left by another build are not trusted.
const PARTIAL: &str = ".zest-ea-build";
pub const STUB: &[u8] = include_bytes!("../../assets/ea-stub.exe");
/// Where the prefix is told EA's launcher is (the stand-in, `STUB`).
pub const LAUNCHER_WIN: &str = "C:\\Program Files (x86)\\Origin\\Origin.exe";
const PIECE: u64 = 8 << 20;
const WORKERS: usize = 8;

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Marker { pub offer: String, pub content: String, pub title: String, pub version: String, pub build: String, /// The program to start, relative to the game's folder.
    pub exe: String, pub args: String, /// The DLC installed with it.
    pub dlc: Vec<Dlc> }
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Dlc { pub offer: String, pub name: String, pub build: String }
pub fn read_marker(dir: &Path) -> Option<Marker> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(MARKER)).ok()?).ok()?;
    let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
    let m = Marker { offer: s("offer"), content: s("content"), title: s("title"), version: s("version"), build: s("build"), exe: s("exe"), args: s("args"),
        dlc: v["dlc"].as_array().into_iter().flatten().map(|d| { let s = |k: &str| d[k].as_str().unwrap_or("").to_string(); Dlc { offer: s("offer"), name: s("name"), build: s("build") } }).collect() };
    (!m.content.is_empty() && !m.exe.is_empty()).then_some(m)
}

// ---------------------------------------------------------------- what the game's own files say

/// How a game is set up and started, out of its `installerdata.xml` and what EA's service adds.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Setup { pub exe: String, pub args: String, pub version: String, /// The registry value that names the install folder: (key without the root and without `SOFTWARE\`, value name).
    pub registry: Option<(String, String)>, /// EA's setup step: (program relative to the folder, arguments).
    pub touchup: Option<(String, String)> }

/// `[HKEY_LOCAL_MACHINE\SOFTWARE\Company\Game\Install Dir]bin\Game.exe` as ((key, value), `bin/Game.exe`). None = not a program of this game (a web address, say).
fn split_launch(path: &str) -> Option<(Option<(String, String)>, String)> {
    let p = path.trim();
    let (reg, rel) = match p.strip_prefix('[').and_then(|r| r.split_once(']')) {
        Some((key, rel)) => {
            let sub = key.split_once('\\').map(|(_, k)| k).unwrap_or(key);
            let sub = if sub.to_ascii_lowercase().starts_with("software\\") { &sub[9..] } else { sub };
            (sub.rsplit_once('\\').map(|(k, v)| (k.to_string(), v.to_string())), rel)
        }
        None => (None, p),
    };
    let rel = rel.replace('\\', "/"); let rel = rel.trim_start_matches('/');
    (rel.to_ascii_lowercase().ends_with(".exe") && safe_rel(rel).is_some()).then(|| (reg, rel.to_string()))
}

/// The game's own file first (its full version, not a trial, with its start options: a DOS game's lead to its settings), else the program EA's service names (older games' files name none).
pub fn read_setup(xml: &[u8], service_exe: &str, service_args: &str) -> Result<Setup, String> {
    let text = manifest_text(xml);
    let doc = roxmltree::Document::parse(&text).map_err(|_| "The game's setup file could not be read".to_string())?;
    let child = |n: &roxmltree::Node, name: &str| n.children().find(|c| c.has_tag_name(name)).and_then(|c| c.text()).unwrap_or("").trim().to_string();
    let own = doc.descendants().filter(|n| n.has_tag_name("launcher") && child(n, "trial") != "1").find_map(|n| split_launch(&child(&n, "filePath")).map(|l| (l, child(&n, "parameters"))));
    let ((registry, exe), args) = own.or_else(|| split_launch(service_exe).map(|l| (l, service_args.trim().to_string())))
        .ok_or("This game does not start by itself (it goes through a website or the EA App). Install it with the EA App instead.")?;
    let version = doc.descendants().find_map(|n| if n.has_tag_name("gameVersion") { n.attribute("version").map(String::from).or_else(|| n.text().map(|t| t.trim().to_string())) } else { n.attribute("gameVersion").map(String::from) })
        .filter(|v| !v.is_empty()).unwrap_or_else(|| "1.0.0.0".into());
    let touchup = doc.descendants().find_map(|n| {
        let p = child(&n, "filePath").replace('\\', "/"); let p = p.trim_start_matches('/');
        (p.to_ascii_lowercase().ends_with("touchup.exe") && safe_rel(p).is_some()).then(|| (p.to_string(), child(&n, "parameters")))
    });
    Ok(Setup { exe, args, version, registry, touchup })
}

/// Games that must stay with the EA App: their anti-cheat does not run without it (nor under Proton).
fn anti_cheat(names: &[&str]) -> bool { names.iter().any(|n| { let l = n.to_ascii_lowercase(); l.contains("eaanticheat") || l.contains("easyanticheat") || l.contains("battleye") }) }

// ---------------------------------------------------------------- the download

/// The build's zip on EA's server, read piece by piece. The address is signed and runs out, so a refused read asks for a new one.
struct Remote<'a> { http: &'a dyn Http, address: &'a (dyn Fn() -> Result<String, String> + Sync), url: String, len: u64, pos: u64, at: u64, buf: Vec<u8>, /// Nothing past here is wanted for now.
    until: u64 }
impl<'a> Remote<'a> {
    fn open(http: &'a dyn Http, address: &'a (dyn Fn() -> Result<String, String> + Sync)) -> Result<Self, String> {
        let url = address()?;
        let r = http.get_raw(&url, &[("Range", "bytes=0-0")], Duration::from_secs(30)).map_err(|e| e.to_string())?;
        let len = r.header_all("content-range").first().and_then(|v| v.rsplit('/').next()?.parse().ok()).ok_or_else(|| format!("EA's server refused the download (HTTP {})", r.status))?;
        Ok(Remote { http, address, url, len, pos: 0, at: 0, buf: vec![], until: len })
    }
    fn again(&self) -> Result<Self, String> { Ok(Remote { http: self.http, address: self.address, url: self.url.clone(), len: self.len, pos: 0, at: 0, buf: vec![], until: self.len }) }
    fn fetch(&mut self) -> std::io::Result<()> {
        let end = (self.pos + PIECE).min(self.until.max(self.pos + 65_536)).min(self.len) - 1;
        let mut why = String::new();
        for wait in [0u64, 2, 5, 10] {
            std::thread::sleep(Duration::from_secs(wait));
            match self.http.get_bytes(&self.url, &[("Range", &format!("bytes={}-{end}", self.pos))], Duration::from_secs(90)) {
                Ok((206, b)) if b.len() as u64 == end + 1 - self.pos => { self.at = self.pos; self.buf = b; return Ok(()); }
                Ok((s, _)) => { why = format!("EA's server answered HTTP {s}"); if let Ok(u) = (self.address)() { self.url = u; } }
                Err(e) => why = e.to_string(),
            }
        }
        Err(std::io::Error::other(why))
    }
}
impl Read for Remote<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.len || out.is_empty() { return Ok(0); }
        if self.pos < self.at || self.pos >= self.at + self.buf.len() as u64 { self.fetch()?; }
        let o = (self.pos - self.at) as usize; let n = out.len().min(self.buf.len() - o);
        out[..n].copy_from_slice(&self.buf[o..o + n]); self.pos += n as u64;
        Ok(n)
    }
}
impl Seek for Remote<'_> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let p = match to { SeekFrom::Start(p) => p as i64, SeekFrom::Current(d) => self.pos as i64 + d, SeekFrom::End(d) => self.len as i64 + d };
        self.pos = u64::try_from(p).map_err(|_| std::io::Error::other("bad position"))?; Ok(self.pos)
    }
}

/// Where each file goes. EA's archives sometimes spell one folder two ways (`DOSBOX`, `DOSBox`), which is one folder on Windows: the first spelling is used for all.
/// Names that lead outside the folder are left out, and so is a second file of the same name.
fn targets(entries: &[Entry]) -> Vec<(usize, PathBuf)> {
    let (mut seen, mut files): (HashMap<String, String>, HashSet<PathBuf>) = Default::default();
    entries.iter().enumerate().filter(|(_, e)| !e.is_dir && !e.is_link).filter_map(|(i, e)| {
        let (mut low, mut out) = (String::new(), PathBuf::new());
        for part in safe_rel(&e.name)?.components() {
            let part = part.as_os_str().to_string_lossy().to_string();
            low.push('/'); low.push_str(&part.to_lowercase());
            out.push(seen.entry(low.clone()).or_insert(part));
        }
        files.insert(out.clone()).then_some((i, out))
    }).collect()
}

/// What one thread takes at a time: a big file alone, or small files that lie next to each other in the archive (one request brings them all). The biggest come last.
fn jobs(entries: &[Entry], files: Vec<(usize, PathBuf)>) -> Vec<Vec<(usize, PathBuf)>> {
    let (mut small, big): (Vec<_>, Vec<_>) = files.into_iter().partition(|(i, _)| entries[*i].comp < 1 << 20);
    small.sort_by_key(|(i, _)| entries[*i].offset);
    let mut out: Vec<Vec<(usize, PathBuf)>> = big.into_iter().map(|f| vec![f]).collect();
    let mut from = None;
    for f in small {
        let e = &entries[f.0];
        match from { Some(a) if e.offset + e.comp - a <= PIECE - 65_536 => out.last_mut().unwrap().push(f), _ => { from = Some(e.offset); out.push(vec![f]); } }
    }
    out.sort_by_key(|j| j.iter().map(|(i, _)| entries[*i].comp).sum::<u64>());
    out
}

/// Downloads and unpacks the build into `dir`. What an earlier try of the same build finished is kept. Err("Cancelled") leaves the files for the caller to remove.
pub fn download(http: &dyn Http, address: &(dyn Fn() -> Result<String, String> + Sync), dir: &Path, build: &str, cancelled: &dyn Fn() -> bool, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    let (first, entries) = open_build(http, address)?;
    if anti_cheat(&entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>()) { return Err("This game's anti-cheat needs the EA App. Install it with the EA App instead.".into()); }
    let todo = targets(&entries);
    let same = std::fs::read_to_string(dir.join(PARTIAL)).is_ok_and(|b| b == build) || read_marker(dir).is_some_and(|m| m.build == build);
    let there = |i: usize, p: &Path| same && std::fs::metadata(dir.join(p)).is_ok_and(|m| m.is_file() && m.len() == entries[i].size);
    let (have, left): (Vec<_>, Vec<_>) = todo.into_iter().partition(|(i, p)| there(*i, p));
    let start = || std::fs::create_dir_all(dir).and_then(|_| std::fs::write(dir.join(PARTIAL), build));
    unpack(&first, &entries, dir, have, left, same, &start, cancelled, progress)
}
fn open_build<'a>(http: &'a dyn Http, address: &'a (dyn Fn() -> Result<String, String> + Sync)) -> Result<(Remote<'a>, Vec<Entry>), String> {
    let mut r = Remote::open(http, address)?; let e = zip_entries(&mut r)?; Ok((r, e))
}
/// What the picker says about a DLC before it is downloaded: its size, and whether the game wants a sign-in of its own first (BioWare's say so in a file of theirs).
pub fn look_at_dlc(http: &dyn Http, address: &(dyn Fn() -> Result<String, String> + Sync)) -> Result<(u64, bool), String> {
    let (mut r, entries) = open_build(http, address)?;
    let Some(e) = entries.iter().find(|e| { let n = e.name.to_ascii_lowercase().replace('\\', "/"); n.starts_with("addins/") && n.ends_with("/manifest.xml") && n.split('/').count() == 3 && e.size < 1 << 20 }) else { return Ok((r.len, false)) };
    r.until = e.offset + e.comp + 65_536;
    static N: AtomicU64 = AtomicU64::new(0);
    let tmp = std::env::temp_dir().join(format!("zest-ea-dlc-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let got = extract_checked(&mut r, e, &tmp, &|_| true).ok().and_then(|_| std::fs::read(&tmp).ok());
    let _ = std::fs::remove_file(&tmp);
    Ok((r.len, got.is_some_and(|b| manifest_text(&b).contains("RequiresAuthorization=\"1\""))))
}

/// The files in `left` out of the archive into `dir`; `have` is there already. `start` notes the download in the folder once there is room for it.
fn unpack(first: &Remote, entries: &[Entry], dir: &Path, have: Vec<(usize, PathBuf)>, left: Vec<(usize, PathBuf)>, resume: bool, start: &dyn Fn() -> std::io::Result<()>, cancelled: &dyn Fn() -> bool, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    let total: u64 = have.iter().chain(&left).map(|(i, _)| entries[*i].size).sum();
    let part_of = |rel: &Path| { let mut p = dir.join(rel).into_os_string(); p.push(".zest-part"); PathBuf::from(p) };
    let kept: u64 = if resume { left.iter().map(|(i, rel)| crate::archive::held(&entries[*i], &part_of(rel))).sum() } else { 0 };
    let done = AtomicU64::new(have.iter().map(|(i, _)| entries[*i].size).sum::<u64>() + kept);
    // large compressed files sit beside their unpacked copy for a moment
    let mut beside: Vec<u64> = left.iter().map(|(i, _)| crate::archive::staging(&entries[*i])).collect(); beside.sort_unstable_by(|a, b| b.cmp(a));
    crate::installdir::check_disk_space(dir, total.saturating_sub(done.load(Ordering::Relaxed)) + beside.iter().take(WORKERS).sum::<u64>())?;
    start().map_err(|e| format!("Could not write to {}: {e}", dir.display()))?;
    let (left, stop, problem) = (Mutex::new(jobs(entries, left)), AtomicBool::new(false), Mutex::new(None::<String>));
    let work = |mut r: Remote| loop {
        let Some(job) = left.lock().unwrap().pop() else { return };
        r.until = job.last().map_or(r.len, |(i, _)| entries[*i].offset + entries[*i].comp + 65_536);   // the file's own header (its name again) comes before its data
        for (i, rel) in job {
            if stop.load(Ordering::Relaxed) { return; }
            // a part that was not finished stays: the next try goes on from it
            let got = crate::archive::extract_resumable(&mut r, &entries[i], &dir.join(&rel), &part_of(&rel), resume, &|n| { done.fetch_add(n, Ordering::Relaxed); !stop.load(Ordering::Relaxed) });
            if let Err(e) = got { stop.store(true, Ordering::Relaxed); problem.lock().unwrap().get_or_insert(e); return; }
        }
    };
    let work = &work;
    std::thread::scope(|s| {
        let ts: Vec<_> = (0..WORKERS).filter_map(|_| first.again().ok()).map(|r| s.spawn(move || work(r))).collect();
        while ts.iter().any(|t| !t.is_finished()) {
            if cancelled() { stop.store(true, Ordering::Relaxed); }
            progress(done.load(Ordering::Relaxed).min(total), total);
            std::thread::sleep(Duration::from_millis(200));
        }
    });
    if cancelled() { return Err("Cancelled".into()); }
    match problem.into_inner().unwrap() { Some(e) => Err(e), None => Ok(()) }
}
// ---------------------------------------------------------------- DLC: a zip of its own, unpacked over the game

/// What a DLC's unfinished download has put in the game's folder: the build, and the files that were not there before (all a cancel may delete).
fn dlc_state(dir: &Path, offer: &str) -> PathBuf { dir.join(format!(".zest-ea-dlc-{}", offer.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>())) }
fn read_dlc_state(p: &Path) -> (String, Vec<PathBuf>) {
    let v: Value = std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    (v["build"].as_str().unwrap_or("").into(), v["new"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).filter_map(safe_rel).collect())
}
/// Takes an unfinished DLC back out of the game's folder.
fn remove_dlc_files(dir: &Path, offer: &str) {
    let state = dlc_state(dir, offer);
    for rel in read_dlc_state(&state).1 {
        let p = dir.join(&rel); let _ = std::fs::remove_file(&p);
        for tail in [".zest-part", ".zest-part.unpacked"] { let mut t = p.clone().into_os_string(); t.push(tail); let _ = std::fs::remove_file(PathBuf::from(t)); }
        // folders it leaves empty go too, never the game's own
        let mut up = p.parent(); while let Some(d) = up.filter(|d| *d != dir && d.starts_with(dir)) { if std::fs::remove_dir(d).is_err() { break; } up = d.parent(); }
    }
    let _ = std::fs::remove_file(state);
}
/// Downloads and unpacks a DLC into the game's folder `dir`. Gives its setup step, when it has one: (program relative to `dir`, arguments). Err("Cancelled") has removed the DLC again.
pub fn download_dlc(http: &dyn Http, address: &(dyn Fn() -> Result<String, String> + Sync), dir: &Path, d: &Dlc, cancelled: &dyn Fn() -> bool, progress: &mut dyn FnMut(u64, u64)) -> Result<Option<(PathBuf, String)>, String> {
    let (first, entries) = open_build(http, address)?;
    // the game's folder may spell a folder another way: on Windows it is the same one
    let todo: Vec<(usize, PathBuf)> = targets(&entries).into_iter().map(|(i, p)| { let to = case_insensitive_join(dir, &p.to_string_lossy()); (i, to.strip_prefix(dir).map(Path::to_path_buf).unwrap_or(p)) }).collect();
    let state = dlc_state(dir, &d.offer);
    let (build, mut new) = read_dlc_state(&state);
    let ours: HashSet<PathBuf> = new.iter().cloned().collect();
    new.extend(todo.iter().filter(|(_, p)| !ours.contains(p) && !dir.join(p).exists()).map(|(_, p)| p.clone()));
    let setup = todo.iter().map(|(_, p)| p).find(|p| p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("installerdata.xml"))).cloned();
    // the setup program lies beside that file, whatever path the file gives: that one can also mean the game's own
    let touchup = setup.as_ref().and_then(|x| todo.iter().map(|(_, p)| p).find(|p| p.parent() == x.parent() && p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("touchup.exe")))).cloned();
    let there = |i: usize, p: &PathBuf| build == d.build && ours.contains(p) && std::fs::metadata(dir.join(p)).is_ok_and(|m| m.is_file() && m.len() == entries[i].size);
    let (have, left): (Vec<_>, Vec<_>) = todo.iter().cloned().partition(|(i, p)| there(*i, p));
    let note = json!({"build": d.build, "new": new.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>()}).to_string();
    let r = unpack(&first, &entries, dir, have, left, build == d.build, &|| std::fs::write(&state, &note), cancelled, progress);
    if r.as_ref().is_err_and(|e| e == "Cancelled") { remove_dlc_files(dir, &d.offer); }
    r?;
    let args = setup.and_then(|x| std::fs::read(dir.join(x)).ok()).and_then(|b| {
        let t = manifest_text(&b); let doc = roxmltree::Document::parse(&t).ok()?;
        let n = doc.descendants().find(|n| n.children().any(|c| c.has_tag_name("filePath") && c.text().is_some_and(|t| t.trim().to_ascii_lowercase().ends_with("touchup.exe"))))?;
        n.children().find(|c| c.has_tag_name("parameters")).and_then(|c| c.text()).map(String::from)
    });
    Ok(touchup.zip(args))
}
/// Runs the setup steps of the DLC that has one, all in one go.
pub fn set_up_dlc(prefix: &Path, dir: &Path, steps: &[(PathBuf, String)]) -> Result<(), String> {
    if steps.is_empty() { return Ok(()); }
    let lines: Vec<String> = steps.iter().map(|(p, args)| format!("\"{}\" {}", bat_quote(&win_path(&dir.join(p))), bat_quote(&touchup_args(args, dir)))).collect();
    run_admin(prefix, &lines, Duration::from_secs(600)).map_err(|e| format!("The setup of its DLC did not finish: {e}"))
}
/// The DLC is complete: its download is no longer an unfinished one.
pub fn dlc_finished(dir: &Path, offer: &str) { let _ = std::fs::remove_file(dlc_state(dir, offer)); }

/// The download is complete and set up: `dir` now counts as an installed game.
pub fn finish(dir: &Path, m: &Marker) -> Result<(), String> {
    std::fs::write(dir.join(MARKER), serde_json::to_string_pretty(&json!({"offer": m.offer, "content": m.content, "title": m.title, "version": m.version, "build": m.build, "exe": m.exe, "args": m.args,
        "dlc": m.dlc.iter().map(|d| json!({"offer": d.offer, "name": d.name, "build": d.build})).collect::<Vec<_>>()})).unwrap_or_default()).map_err(|e| format!("Could not finish the install: {e}"))?;
    let _ = std::fs::remove_file(dir.join(PARTIAL));
    Ok(())
}

// ---------------------------------------------------------------- the setup step, in the game's own prefix

/// A path of this machine as the prefix sees it (Wine's `Z:` is the whole disk).
pub fn win_path(p: &Path) -> String { if cfg!(windows) { p.to_string_lossy().replace('/', "\\") } else { format!("Z:{}", p.to_string_lossy().replace('/', "\\")) } }
/// Where Windows programs of this game find `C:`: its prefix, or on Windows the real drive.
pub(crate) fn c_drive(prefix: &Path) -> PathBuf { if cfg!(windows) { PathBuf::from("C:\\") } else { crate::wine::c_drive(prefix) } }

/// What the EA App and its installer would have written: that the launcher is there, and where the game is.
pub fn registry_file(m: &Marker, dir: &Path, own: Option<&(String, String)>) -> Vec<u8> {
    let install = format!("{}\\", win_path(dir));
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let mut t = String::from("Windows Registry Editor Version 5.00\r\n\r\n");
    for view in ["SOFTWARE\\", "SOFTWARE\\WOW6432Node\\"] {
        let mut key = |k: &str, values: &[(&str, &str)]| {
            t.push_str(&format!("[HKEY_LOCAL_MACHINE\\{view}{k}]\r\n"));
            for (n, v) in values { t.push_str(&format!("\"{}\"=\"{}\"\r\n", esc(n), esc(v))); }
            t.push_str("\r\n");
        };
        key("Electronic Arts\\EA Desktop", &[("InstallSuccessful", "true")]);
        key("Electronic Arts\\Origin", &[("InstallSuccessful", "true"), ("ClientPath", LAUNCHER_WIN)]);
        key("Origin", &[("ClientPath", LAUNCHER_WIN)]);
        key(&format!("Origin Games\\{}", m.content), &[("DisplayName", &m.title), ("Install Dir", &install), ("Locale", "en_US")]);
        if let Some((k, v)) = own { key(k, &[("DisplayName", &m.title), (v, &install), ("Locale", "en_US")]); }
    }
    [0xFFu8, 0xFE].into_iter().chain(t.encode_utf16().flat_map(|u| u.to_le_bytes())).collect()
}

/// Runs Windows commands (a batch file) in the prefix and waits. Past `limit` the whole session is ended: an installer's error window would otherwise wait for ever.
pub fn run_batch(prefix: &Path, lines: &[String], limit: Duration) -> Result<(), String> {
    let work = prefix.join("zest"); std::fs::create_dir_all(&work).map_err(|e| format!("Could not make {}: {e}", work.display()))?;
    let bat = work.join("run.bat");
    std::fs::write(&bat, format!("@echo off\r\n{}\r\n", lines.join("\r\n"))).map_err(|e| e.to_string())?;
    if cfg!(windows) { let r = wait_for(std::process::Command::new("cmd").hidden().args(["/d", "/c"]).arg(&bat).current_dir(&work), limit); let _ = std::fs::remove_file(&bat); return r; }
    let a = crate::wine::launch_action_full(Path::new("cmd.exe"), prefix, &["/d".into(), "/c".into(), win_path(&bat)], Some(&work), &[])?;
    let mut child = command(&a)?.spawn().map_err(|e| format!("Could not start Wine: {e}"))?;
    let t = Instant::now();
    let r = loop {
        match child.try_wait() { Ok(Some(_)) => break Ok(()), Err(e) => break Err(e.to_string()), Ok(None) => {} }
        if t.elapsed() > limit { let _ = crate::wine::end_session(prefix); let _ = child.kill(); let _ = child.wait(); break Err("it took too long".into()); }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = std::fs::remove_file(&bat);
    // the session can outlive its last program for a moment, and the next start in this prefix would be refused
    let t = Instant::now();
    while crate::wine::prefix_in_use(prefix) {
        if t.elapsed() > Duration::from_secs(20) { let _ = crate::wine::end_session(prefix); break; }
        std::thread::sleep(Duration::from_millis(100));
    }
    r
}
/// Windows only: runs a command and waits; past `limit` it and everything it started is ended.
fn wait_for(c: &mut std::process::Command, limit: Duration) -> Result<(), String> {
    let mut child = c.spawn().map_err(|e| format!("Could not start it: {e}"))?;
    let t = Instant::now();
    loop {
        match child.try_wait() { Ok(Some(_)) => return Ok(()), Err(e) => return Err(e.to_string()), Ok(None) => {} }
        if t.elapsed() > limit { let _ = std::process::Command::new("taskkill").hidden().args(["/t", "/f", "/pid", &child.id().to_string()]).status(); let _ = child.wait(); return Err("it took too long".into()); }
        std::thread::sleep(Duration::from_millis(100));
    }
}
/// Commands that change the machine (its registry, Program Files). In a prefix that is any batch; on Windows they need administrator rights, so Windows asks the person once.
pub fn run_admin(prefix: &Path, lines: &[String], limit: Duration) -> Result<(), String> {
    if !cfg!(windows) { return run_batch(prefix, lines, limit); }
    let work = prefix.join("zest"); std::fs::create_dir_all(&work).map_err(|e| format!("Could not make {}: {e}", work.display()))?;
    let (bat, done) = (work.join("admin.bat"), work.join("admin.done")); let _ = std::fs::remove_file(&done);
    std::fs::write(&bat, format!("@echo off\r\n{}\r\necho done> \"{}\"\r\n", lines.join("\r\n"), bat_quote(&win_path(&done)))).map_err(|e| e.to_string())?;
    // Zest raises itself rather than cmd.exe, so that Windows' permission prompt names Zest and not "Windows Command Processor"
    let args = super::epic_install::runas_command(&super::own_program()?, &[ADMIN_ARG.into(), format!("\"{}\"", win_path(&bat))]);
    let r = wait_for(std::process::Command::new("powershell").hidden().args(args), limit);
    let ran = done.is_file(); let _ = std::fs::remove_file(&bat); let _ = std::fs::remove_file(&done);
    r.and_then(|_| if ran { Ok(()) } else { Err("Windows did not give permission".into()) })
}
/// `zest --admin-run <batch file>`: the elevated half of `run_admin`. It adds no right: each start asks the person again.
pub const ADMIN_ARG: &str = "--admin-run";
pub fn admin_run(bat: &Path) -> bool { std::process::Command::new("cmd").hidden().args(["/d", "/c"]).arg(bat).status().is_ok() }
/// A `Spawn` as a command to wait for, on the host when Zest runs in a Flatpak.
pub fn command(a: &Action) -> Result<std::process::Command, String> {
    let Action::Spawn { program, args, dir, env } = a else { return Err("nothing to start".into()) };
    let boxed = crate::sandbox::in_flatpak();
    let (p, v) = crate::sandbox::wrap(program, args, dir.as_deref(), env, boxed);
    let mut c = std::process::Command::new(p);
    c.args(v).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    if !boxed {
        if let Some(d) = dir { c.current_dir(d); }
        for (k, v) in env { match v { Some(v) => { c.env(k, v); } None => { c.env_remove(k); } } }
    }
    Ok(c)
}

/// The DirectX installer, out of the way while EA's setup runs: a program that just succeeds takes its place. Put back when this is dropped.
struct DxAside(PathBuf, PathBuf);
impl DxAside {
    fn new(dir: &Path) -> Option<Self> {
        let exe = case_insensitive_join(dir, "__Installer/directx/redist/DXSETUP.exe");
        let kept = exe.with_extension("exe.zest");
        if !exe.is_file() && !kept.is_file() { return None; }
        if !kept.is_file() { std::fs::rename(&exe, &kept).ok()?; }
        let _ = std::fs::write(&exe, STUB);
        Some(DxAside(exe, kept))
    }
}
impl Drop for DxAside { fn drop(&mut self) { let _ = std::fs::rename(&self.1, &self.0); } }

/// The arguments of EA's setup step with the game's folder and language filled in.
fn touchup_args(args: &str, dir: &Path) -> String {
    let d = win_path(dir);
    args.split_whitespace().collect::<Vec<_>>().join(" ").replace("{locale}", "en_US").replace("\"{installLocation}\"", &format!("\"{d}\"")).replace("{installLocation}", &format!("\"{d}\""))
}
/// `%` starts a variable in a batch file.
pub fn bat_quote(s: &str) -> String { s.replace('%', "%%") }

/// Prepares the prefix: the registry entries, the stand-in launcher, EA's setup step. The entries are written again afterwards, in case that step changed them.
pub fn set_up(prefix: &Path, dir: &Path, m: &Marker, s: &Setup) -> Result<(), String> {
    let reg = prefix.join("zest/game.reg");
    std::fs::create_dir_all(prefix.join("zest")).and_then(|_| std::fs::write(&reg, registry_file(m, dir, s.registry.as_ref()))).map_err(|e| format!("Could not prepare the game's Wine prefix: {e}"))?;
    let import = format!("regedit /S \"{}\"", bat_quote(&win_path(&reg)));
    let _aside = (!cfg!(windows)).then(|| DxAside::new(dir));
    let mut lines = vec![import.clone()];
    if let Some((exe, args)) = &s.touchup {
        let exe = case_insensitive_join(dir, exe);
        if exe.is_file() { lines.push(format!("\"{}\" {}", bat_quote(&win_path(&exe)), bat_quote(&touchup_args(args, dir)))); } else { log("EA install: the setup program is missing from the download"); }
    }
    lines.push(import);
    if cfg!(windows) { lines.extend(crate::winruntime::install_lines(&crate::net::UreqHttp::new(), dir, &prefix.join("zest/runtimes"))); lines.extend(windows_lines(prefix)?); }
    let r = run_admin(prefix, &lines, Duration::from_secs(600));
    if !cfg!(windows) { place_stub(prefix)?; }
    r.map_err(|e| format!("The game's own setup did not finish: {e}"))
}
/// Removes the copies of a game that Zest put in the EA App (`lend_to_ea_app`), when the game is uninstalled. A copy the EA App installed itself carries no mark and stays.
pub fn take_back(app: &Path, content: &str) -> Result<(), String> {
    for d in std::fs::read_dir(crate::wine::c_drive(app).join("Program Files/EA Games")).into_iter().flatten().flatten().map(|e| e.path()) {
        if !std::fs::read_to_string(d.join(LENT)).is_ok_and(|c| c == content) { continue; }
        if crate::wine::prefix_in_use(app) { return Err("Close the EA App first: it has a copy of this game".into()); }
        std::fs::remove_dir_all(&d).map_err(|e| format!("Could not remove the EA App's copy: {e}"))?;
    }
    Ok(())
}
const LENT: &str = ".zest-lent";
/// Puts a game Zest downloaded where the EA App in `app` keeps its games, for playing it there (achievements count only that way). The copy shares its blocks with Zest's
/// (a reflink), so it takes no space, and either can be changed or removed without the other. Then EA's setup step runs, which writes the registry entry the EA App looks for.
/// Nothing else of Zest's goes into that prefix: no stand-in launcher. A copy already there is left alone. Gives the copy's folder.
pub fn lend_to_ea_app(app: &Path, dir: &Path) -> Result<PathBuf, String> {
    let m = read_marker(dir).ok_or("This game's folder is missing what Zest wrote when it installed it")?;
    let name = dir.file_name().ok_or("The game's folder has no name")?;
    let games = crate::wine::c_drive(app).join("Program Files/EA Games");
    let to = games.join(name);
    if to.exists() { return Ok(to); }
    // the EA App can have the game already, under a folder name of its own
    let registry = super::ea_manifest::load_registry(app);
    if let Some((there, _)) = super::ea_manifest::find_by_content_id(app, &registry, &m.content) { return Ok(PathBuf::from(there)); }
    if crate::wine::prefix_in_use(app) { return Err("Close the EA App first".into()); }
    let xml = std::fs::read(super::ea_manifest::manifest_path(&dir.to_string_lossy())).map_err(|_| "The game's setup file is missing".to_string())?;
    let setup = read_setup(&xml, &m.exe, &m.args)?;
    // made under another name, so half a copy never passes for the game
    let part = games.join(".zest-copy");
    let _ = std::fs::remove_dir_all(&part);
    std::fs::create_dir_all(&games).map_err(|e| format!("Could not make the EA App's games folder: {e}"))?;
    let done = std::process::Command::new("cp").args(["-a", "--reflink=always", "--"]).arg(dir).arg(&part).output().map_err(|e| format!("Could not copy the game: {e}"))?;
    if !done.status.success() {
        let _ = std::fs::remove_dir_all(&part);
        return Err("Could not share the game with the EA App without a second copy: its folder and Zest's must be on one drive that can do that (Btrfs or XFS)".into());
    }
    let _ = std::fs::remove_file(part.join(MARKER));
    std::fs::write(part.join(LENT), &m.content).map_err(|e| format!("Could not prepare the EA App's copy: {e}"))?;
    std::fs::rename(&part, &to).map_err(|e| format!("Could not put the game in the EA App's folder: {e}"))?;
    if let Some((exe, args)) = &setup.touchup {
        let exe = case_insensitive_join(&to, exe);
        if exe.is_file() {
            let _aside = DxAside::new(&to);
            // the folder as a real install in that prefix records it (`C:`), not by where it is on this PC (`Z:`)
            let inside = format!("C:\\Program Files\\EA Games\\{}", name.to_string_lossy());
            run_batch(app, &[format!("\"{}\" {}", bat_quote(&win_path(&exe)), bat_quote(&touchup_args(args, &to).replace(&win_path(&to), &inside)))], Duration::from_secs(600)).map_err(|e| { let _ = std::fs::remove_dir_all(&to); format!("The game's own setup did not finish: {e}") })?;
        }
    }
    Ok(to)
}
/// NVIDIA's PhysX system software, which some older games expect on the PC and EA's download leaves out (Dragon Age: Origins: "Missing DLL: [NxCharacter.dll]").
const PHYSX_URL: &str = "https://us.download.nvidia.com/Windows/9.23.1019/PhysX_9.23.1019_SystemSoftware.exe";
const PHYSX_SHA256: &str = "9b42b84e881769d681e09f62a1b51532616b2e6a2d5d99d0ccae6eb5fbbc208c";
/// Whether a program in the folder of the game's exe loads PhysX that the game does not bring along.
pub fn wants_physx(exe: &Path) -> bool {
    const NAME: &[u8] = b"physxloader";
    let files: Vec<PathBuf> = exe.parent().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten().map(|e| e.path()).collect();
    let named = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    if files.iter().any(|p| named(p).starts_with("physxloader")) { return false; }
    files.iter().filter(|p| { let n = named(p); n.ends_with(".exe") || n.ends_with(".dll") }).any(|p| std::fs::read(p).is_ok_and(|b| b.windows(NAME.len()).any(|w| w[0] | 32 == b'p' && w.eq_ignore_ascii_case(NAME))))
}
/// Installs PhysX in the game's prefix when the game wants it and it is not there. Looked into once per prefix.
pub fn physx(http: &dyn Http, prefix: &Path, exe: &Path) -> Result<(), String> {
    let work = prefix.join("zest"); let checked = work.join("physx-checked");
    if checked.is_file() { return Ok(()); }
    let there = || c_drive(prefix).join("Program Files (x86)/NVIDIA Corporation/PhysX/Common/PhysXLoader.dll").is_file();
    if wants_physx(exe) && !there() {
        let get = || -> Result<(), String> {
            let (st, b) = http.get_bytes(PHYSX_URL, &[], Duration::from_secs(180)).map_err(|e| e.to_string())?;
            if st != 200 { return Err(format!("NVIDIA's server answered HTTP {st}")); }
            if ring::digest::digest(&ring::digest::SHA256, &b).as_ref().iter().map(|x| format!("{x:02x}")).collect::<String>() != PHYSX_SHA256 { return Err("the download was damaged".into()); }
            let file = work.join("physx.exe");
            std::fs::create_dir_all(&work).and_then(|_| std::fs::write(&file, &b)).map_err(|e| e.to_string())?;
            let r = run_admin(prefix, &[format!("\"{}\" /s", bat_quote(&win_path(&file)))], Duration::from_secs(180));
            let _ = std::fs::remove_file(&file);
            r?;
            if there() { Ok(()) } else { Err("its installer did not finish".into()) }
        };
        get().map_err(|e| format!("NVIDIA PhysX, which this game needs, could not be installed: {e}"))?;
        log("EA install: PhysX installed in the game's prefix");
    }
    let _ = std::fs::create_dir_all(&work).and_then(|_| std::fs::write(&checked, ""));
    Ok(())
}
/// Windows: the stand-in launcher in its place and a license folder the person can write to, as lines of the setup's administrator step.
fn windows_lines(prefix: &Path) -> Result<Vec<String>, String> {
    let from = prefix.join("zest/Origin.exe"); std::fs::write(&from, STUB).map_err(|e| format!("Could not prepare the setup: {e}"))?;
    let (to, licence) = (c_drive(prefix).join("Program Files (x86)/Origin"), super::ea_play::licence_dir(prefix));
    Ok(vec![format!("if not exist \"{0}\" mkdir \"{0}\"", win_path(&to)), format!("copy /y \"{}\" \"{}\"", bat_quote(&win_path(&from)), win_path(&to.join("Origin.exe"))),
        format!("if not exist \"{0}\" mkdir \"{0}\"", win_path(&licence)), format!("icacls \"{}\" /grant *S-1-5-32-545:(OI)(CI)M", win_path(&licence))])
}
/// Is the stand-in (or, in a prefix, at least its copy) where games look for the launcher?
pub fn place_stub(prefix: &Path) -> Result<(), String> {
    let p = c_drive(prefix).join("Program Files (x86)/Origin");
    if std::fs::read(p.join("Origin.exe")).is_ok_and(|b| b == STUB) { return Ok(()); }
    if cfg!(windows) { return Err("The game's setup is not complete. Install it again.".into()); }
    std::fs::create_dir_all(&p).and_then(|_| std::fs::write(p.join("Origin.exe"), STUB)).map_err(|e| format!("Could not prepare the game's Wine prefix: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{NetError, Raw, Response};
    use crate::zipwrite::ZipOut;

    fn tmpdir(tag: &str) -> PathBuf { let d = std::env::temp_dir().join(format!("zest_eai_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); d }
    #[test] fn a_copy_the_ea_app_already_has_is_left_alone() {
        let d = tmpdir("lend"); let (game, app) = (d.join("zest/Some Game"), d.join("app"));
        std::fs::create_dir_all(&game).unwrap(); std::fs::write(game.join(MARKER), r#"{"content":"1","exe":"g.exe"}"#).unwrap();
        let there = crate::wine::c_drive(&app).join("Program Files/EA Games/Some Game");
        std::fs::create_dir_all(&there).unwrap(); std::fs::write(there.join("save"), "kept").unwrap();
        assert_eq!(lend_to_ea_app(&app, &game).unwrap(), there);
        assert_eq!(std::fs::read_to_string(there.join("save")).unwrap(), "kept");
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test] fn uninstalling_takes_back_only_the_copy_zest_made() {
        let app = tmpdir("back"); let games = crate::wine::c_drive(&app).join("Program Files/EA Games");
        for (name, mark) in [("ours", Some("1")), ("eas", None), ("other", Some("2"))] { let d = games.join(name); std::fs::create_dir_all(&d).unwrap(); if let Some(m) = mark { std::fs::write(d.join(LENT), m).unwrap(); } }
        take_back(&app, "1").unwrap();
        assert!(!games.join("ours").exists() && games.join("eas").exists() && games.join("other").exists());
        let _ = std::fs::remove_dir_all(&app);
    }
    /// `ZEST_APP_PREFIX=<the EA App's prefix> ZEST_REAL_DIR=<a game Zest installed>`: puts it in the EA App.
    #[test] #[ignore] fn real_lend_to_ea_app() {
        let v = |k: &str| PathBuf::from(std::env::var(k).expect(k));
        println!("{}", lend_to_ea_app(&v("ZEST_APP_PREFIX"), &v("ZEST_REAL_DIR")).unwrap().display());
    }
    /// EA's server: one file, in ranges. `asked` counts them; `stale` refuses that many first (an address that has run out).
    struct Cdn { zip: Vec<u8>, asked: AtomicU64, stale: AtomicU64 }
    impl Http for Cdn {
        fn get(&self, _u: &str, _h: &[(&str, &str)], _t: Duration) -> Result<Response, NetError> { Err(NetError("no".into())) }
        fn get_raw(&self, _u: &str, _h: &[(&str, &str)], _t: Duration) -> Result<Raw, NetError> { Ok(Raw { status: 206, headers: vec![("Content-Range".into(), format!("bytes 0-0/{}", self.zip.len()))], body: "P".into() }) }
        fn get_bytes(&self, _u: &str, h: &[(&str, &str)], _t: Duration) -> Result<(u16, Vec<u8>), NetError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            if self.stale.load(Ordering::SeqCst) > 0 { self.stale.fetch_sub(1, Ordering::SeqCst); return Ok((403, vec![])); }
            let (a, b) = h[0].1.strip_prefix("bytes=").unwrap().split_once('-').unwrap(); let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
            Ok((206, self.zip[a..=b].to_vec()))
        }
    }
    fn cdn(files: &[(&str, &[u8])]) -> Cdn {
        let mut z = ZipOut::new(vec![]); for (i, (n, b)) in files.iter().enumerate() { z.add_bytes(n, b, i % 2 == 0).unwrap(); }
        Cdn { zip: z.finish().unwrap(), asked: 0.into(), stale: 0.into() }
    }
    fn get(c: &Cdn, dir: &Path, build: &str) -> Result<(), String> { download(c, &|| Ok("https://cdn/x".into()), dir, build, &|| false, &mut |_, _| {}) }

    #[test] fn a_build_is_unpacked_in_ranges_and_continues_where_it_stopped() {
        let big: Vec<u8> = (0..20_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        let files: Vec<(&str, &[u8])> = vec![("Data/Game/DOSBOX/a.txt", b"one"), ("Data/Game/DOSBox/Core/b.txt", b"two"), ("big.bin", &big), ("../out.txt", b"no"), ("zero.txt", b"")];
        let (c, d) = (cdn(&files), tmpdir("dl")); c.stale.store(1, Ordering::SeqCst);
        get(&c, &d, "b1").unwrap();
        assert_eq!((std::fs::read(d.join("Data/Game/DOSBOX/a.txt")).unwrap(), std::fs::read(d.join("Data/Game/DOSBOX/Core/b.txt")).unwrap()), (b"one".to_vec(), b"two".to_vec()), "one folder on Windows is one folder here");
        assert!(std::fs::read(d.join("big.bin")).unwrap() == big && d.join("zero.txt").is_file() && !d.parent().unwrap().join("out.txt").exists());
        // the same build again: only the directory is read; a file that is missing is fetched, one that is there is kept
        std::fs::remove_file(d.join("Data/Game/DOSBOX/a.txt")).unwrap(); let before = c.asked.load(Ordering::SeqCst);
        get(&c, &d, "b1").unwrap(); assert!(c.asked.load(Ordering::SeqCst) - before <= 3 && d.join("Data/Game/DOSBOX/a.txt").is_file());
        // another build: nothing that is there is trusted
        std::fs::write(d.join("Data/Game/DOSBOX/a.txt"), b"old").unwrap(); get(&c, &d, "b2").unwrap();
        assert_eq!(std::fs::read(d.join("Data/Game/DOSBOX/a.txt")).unwrap(), b"one");
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test] fn damaged_files_cancelling_and_anti_cheat_stop_the_download() {
        let d = tmpdir("bad"); let mut c = cdn(&[("a.bin", b"skip"), ("b.bin", b"hello world")]);
        let at = c.zip.windows(11).position(|w| w == b"hello world").unwrap(); c.zip[at] = b'j';
        assert!(get(&c, &d, "b").unwrap_err().contains("did not arrive intact") && !d.join("b.bin").exists() && !d.join("b.bin.zest-part").exists());
        assert_eq!(download(&cdn(&[("a.bin", b"x")]), &|| Ok("u".into()), &d, "b", &|| true, &mut |_, _| {}).unwrap_err(), "Cancelled");
        let d2 = tmpdir("ac"); assert!(get(&cdn(&[("EAAntiCheat.Installer.exe", b"x")]), &d2, "b").unwrap_err().contains("EA App") && !d2.exists());
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test] fn a_dlc_goes_over_the_game_and_a_cancel_takes_only_the_dlc_out() {
        let xml = b"<game><executable><filePath>/__Installer/touchup.exe</filePath><parameters>pdlcinstall -pdlcInstallPath \"{installLocation}\"</parameters></executable></game>";
        let files: Vec<(&str, &[u8])> = vec![("addins/x/a.txt", b"dlc a"), ("Data/shared.txt", b"new"), ("addins/x/__Installer/installerdata.xml", xml), ("addins/x/__Installer/Touchup.exe", b"t")];
        let d = tmpdir("dlc"); std::fs::create_dir_all(d.join("data")).unwrap(); std::fs::create_dir_all(d.join("__Installer")).unwrap();
        std::fs::write(d.join("data/shared.txt"), b"old").unwrap(); std::fs::write(d.join("__Installer/Touchup.exe"), b"the game's own").unwrap();
        let get = |c: &Cdn, build: &str, cancel: bool| { let n = AtomicU64::new(0); download_dlc(c, &|| Ok("u".into()), &d, &Dlc { offer: "OFB-A:1".into(), name: "X".into(), build: build.into() }, &|| cancel && n.fetch_add(1, Ordering::SeqCst) > 0, &mut |_, _| {}) };
        // cancelled: the game's files stay, the DLC's and the folders it made go
        assert_eq!(get(&cdn(&files), "b1", true).unwrap_err(), "Cancelled");
        // by the names in the folder: on Windows and Mac "Data" also finds "data"
        let named = |n: &str| std::fs::read_dir(&d).unwrap().flatten().any(|e| e.file_name() == n);
        assert!(!named("addins") && !named("Data") && d.join("data/shared.txt").is_file() && !dlc_state(&d, "OFB-A:1").exists());
        // the setup program is the DLC's, not the game's that its file seems to name; a folder spelled another way is the same folder
        let step = get(&cdn(&files), "b1", false).unwrap().unwrap();
        assert_eq!(step, (PathBuf::from("addins/x/__Installer/Touchup.exe"), "pdlcinstall -pdlcInstallPath \"{installLocation}\"".to_string()));
        assert_eq!((std::fs::read(d.join("data/shared.txt")).unwrap(), std::fs::read(d.join("__Installer/Touchup.exe")).unwrap()), (b"new".to_vec(), b"the game's own".to_vec()));
        // again before it was finished: only what is missing (and what the game had too) is fetched; another build trusts nothing
        std::fs::write(d.join("addins/x/a.txt"), b"DLC A").unwrap(); get(&cdn(&files), "b1", false).unwrap();
        assert_eq!(std::fs::read(d.join("addins/x/a.txt")).unwrap(), b"DLC A");
        get(&cdn(&files), "b2", false).unwrap(); assert_eq!(std::fs::read(d.join("addins/x/a.txt")).unwrap(), b"dlc a");
        dlc_finished(&d, "OFB-A:1"); assert!(!dlc_state(&d, "OFB-A:1").exists());
        // no setup step of its own is fine
        assert_eq!(download_dlc(&cdn(&[("BioGame/DLC/y.pcc", b"y")]), &|| Ok("u".into()), &d, &Dlc { offer: "2".into(), ..Default::default() }, &|| false, &mut |_, _| {}).unwrap(), None);
        let m = Marker { content: "1".into(), exe: "a.exe".into(), dlc: vec![Dlc { offer: "O".into(), name: "N".into(), build: "B".into() }], ..Default::default() };
        finish(&d, &m).unwrap(); assert_eq!(read_marker(&d), Some(m));
        let _ = std::fs::remove_dir_all(&d);
    }
    const NEW: &str = r#"<?xml version='1.0' encoding='utf-8'?><DiPManifest version="4.0"><buildMetaData><gameVersion version="1.0.3.1" /></buildMetaData><runtime>
        <launcher uid="1"><filePath>[HKEY_LOCAL_MACHINE\SOFTWARE\EA Games\Some Game\Install Dir]GameTrial.exe</filePath><parameters /><trial>1</trial></launcher>
        <launcher uid="2"><filePath>[HKEY_LOCAL_MACHINE\SOFTWARE\EA Games\Some Game\Install Dir]bin\Game.exe</filePath><parameters>-conf &quot;..\a.conf&quot;</parameters><trial>0</trial></launcher></runtime>
        <touchup><filePath>/__Installer/touchup.exe</filePath><parameters>install -locale {locale} -installPath "{installLocation}" -autologging</parameters></touchup></DiPManifest>"#;
    #[test] fn the_games_own_file_says_how_it_starts_and_the_service_fills_in_for_old_ones() {
        let s = read_setup(NEW.as_bytes(), "[X\\Y]other.exe", "").unwrap();
        assert_eq!((s.exe.as_str(), s.args.as_str(), s.version.as_str()), ("bin/Game.exe", "-conf \"..\\a.conf\"", "1.0.3.1"));
        assert_eq!(s.registry, Some(("EA Games\\Some Game".into(), "Install Dir".into())));
        assert_eq!(touchup_args(&s.touchup.unwrap().1, Path::new("/g/Some Game")), format!("install -locale en_US -installPath \"{}\" -autologging", win_path(Path::new("/g/Some Game"))));
        let old = "<game gameVersion=\"1.2\"><metadata/></game>";
        let s = read_setup(old.as_bytes(), "[HKEY_LOCAL_MACHINE\\SOFTWARE\\PopCap\\Peggle\\InstallDir]\\Peggle.exe", " -x ").unwrap();
        assert_eq!((s.exe.as_str(), s.args.as_str(), s.version.as_str(), s.touchup.is_none()), ("Peggle.exe", "-x", "1.2", true));
        for bad in ["http://battlelog.battlefield.com/bf3/", "", "[A\\B]..\\..\\evil.exe"] { assert!(read_setup(old.as_bytes(), bad, "").unwrap_err().contains("EA App"), "{bad}"); }
    }
    #[test] fn the_registry_names_the_launcher_and_the_folder_in_both_views() {
        let m = Marker { content: "123".into(), title: "Some \"Game\"".into(), ..Default::default() };
        let b = registry_file(&m, Path::new("/g/Some Game"), Some(&("EA Games\\Some Game".into(), "Install Dir".into())));
        let t = String::from_utf16(&b[2..].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()).unwrap();
        // the folder as this system writes it (Wine's `Z:`, nothing on Windows), with a registry file's doubled backslashes
        let folder = format!("\"Install Dir\"=\"{}\\\\\"", win_path(Path::new("/g/Some Game")).replace('\\', "\\\\"));
        for k in ["[HKEY_LOCAL_MACHINE\\SOFTWARE\\EA Games\\Some Game]", "[HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\EA Games\\Some Game]", "[HKEY_LOCAL_MACHINE\\SOFTWARE\\Origin Games\\123]", "\"ClientPath\"=\"C:\\\\Program Files (x86)\\\\Origin\\\\Origin.exe\"", folder.as_str(), "\"DisplayName\"=\"Some \\\"Game\\\"\""] { assert!(t.contains(k), "{k}"); }
    }
    #[test] fn physx_is_wanted_only_by_a_game_that_loads_it_and_does_not_bring_it() {
        let d = tmpdir("physx"); std::fs::create_dir_all(&d).unwrap(); let exe = d.join("game.exe");
        std::fs::write(&exe, b"MZ plain").unwrap(); assert!(!wants_physx(&exe));
        std::fs::write(d.join("nxcharacter.dll"), b"MZ..PhysXLoader.dll..").unwrap(); assert!(wants_physx(&exe));
        std::fs::write(d.join("physxloader.dll"), b"MZ").unwrap(); assert!(!wants_physx(&exe), "it brings its own");
        std::fs::remove_file(d.join("physxloader.dll")).unwrap();
        // no answer from NVIDIA: said, and tried again next time
        struct Down; impl Http for Down { fn get(&self, _u: &str, _h: &[(&str, &str)], _t: Duration) -> Result<Response, NetError> { Err(NetError("no".into())) } }
        let c = Down; let prefix = d.join("prefix"); assert!(physx(&c, &prefix, &exe).unwrap_err().contains("PhysX")); assert!(!prefix.join("zest/physx-checked").exists());
        std::fs::remove_file(d.join("nxcharacter.dll")).unwrap(); physx(&c, &prefix, &exe).unwrap(); assert!(prefix.join("zest/physx-checked").is_file());
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test] fn the_directx_installer_is_put_back() {
        let d = tmpdir("dx"); let r = d.join("__Installer/DirectX/redist"); std::fs::create_dir_all(&r).unwrap(); std::fs::write(r.join("dxsetup.exe"), b"real").unwrap();
        { let _a = DxAside::new(&d).unwrap(); assert_eq!(std::fs::read(r.join("dxsetup.exe")).unwrap(), STUB); }
        assert_eq!((std::fs::read(r.join("dxsetup.exe")).unwrap(), std::fs::read_dir(&r).unwrap().count()), (b"real".to_vec(), 1));
        // a run that was cut short left the real one aside
        std::fs::rename(r.join("dxsetup.exe"), r.join("dxsetup.exe.zest")).unwrap(); std::fs::write(r.join("dxsetup.exe"), STUB).unwrap();
        drop(DxAside::new(&d)); assert_eq!(std::fs::read(r.join("dxsetup.exe")).unwrap(), b"real");
        let m = Marker { offer: "O".into(), content: "1".into(), exe: "a.exe".into(), args: "-a \"b\"".into(), ..Default::default() };
        finish(&d, &m).unwrap(); assert_eq!(read_marker(&d), Some(m));
        let _ = std::fs::remove_dir_all(&d);
    }
}
