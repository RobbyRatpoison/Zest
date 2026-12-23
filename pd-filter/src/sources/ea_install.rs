//! Downloads an EA game without the EA App and sets it up in a Wine prefix of its own (Linux; opt-in). EA hands out each build as one zip on its servers, read here with ranged
//! requests, several files at a time. Then EA's own setup step (`__Installer/Touchup.exe`) runs once: it puts the chosen language's files in place and writes the game's registry
//! entries. What was installed and how to start it is kept in the game's folder (`MARKER`); `ea_play.rs` starts it. Worked out against real games in December 2026.
use super::ea_manifest::{case_insensitive_join, manifest_text};
use super::Action;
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
    pub exe: String, pub args: String }
pub fn read_marker(dir: &Path) -> Option<Marker> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(MARKER)).ok()?).ok()?;
    let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
    let m = Marker { offer: s("offer"), content: s("content"), title: s("title"), version: s("version"), build: s("build"), exe: s("exe"), args: s("args") };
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
    let mut first = Remote::open(http, address)?;
    let entries = zip_entries(&mut first)?;
    if anti_cheat(&entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>()) { return Err("This game's anti-cheat needs the EA App. Install it with the EA App instead.".into()); }
    let todo = targets(&entries);
    let same = std::fs::read_to_string(dir.join(PARTIAL)).is_ok_and(|b| b == build) || read_marker(dir).is_some_and(|m| m.build == build);
    let there = |i: usize, p: &Path| same && std::fs::metadata(dir.join(p)).is_ok_and(|m| m.is_file() && m.len() == entries[i].size);
    let total: u64 = todo.iter().map(|(i, _)| entries[*i].size).sum();
    let (have, left): (Vec<_>, Vec<_>) = todo.into_iter().partition(|(i, p)| there(*i, p));
    let done = AtomicU64::new(have.iter().map(|(i, _)| entries[*i].size).sum());
    crate::installdir::check_disk_space(dir, total.saturating_sub(done.load(Ordering::Relaxed)))?;
    std::fs::create_dir_all(dir).and_then(|_| std::fs::write(dir.join(PARTIAL), build)).map_err(|e| format!("Could not write to {}: {e}", dir.display()))?;
    let (left, stop, problem) = (Mutex::new(jobs(&entries, left)), AtomicBool::new(false), Mutex::new(None::<String>));
    let work = |mut r: Remote| loop {
        let Some(job) = left.lock().unwrap().pop() else { return };
        r.until = job.last().map_or(r.len, |(i, _)| entries[*i].offset + entries[*i].comp + 65_536);   // the file's own header (its name again) comes before its data
        for (i, rel) in job {
            if stop.load(Ordering::Relaxed) { return; }
            let to = dir.join(&rel); let mut part = to.clone().into_os_string(); part.push(".zest-part"); let part = PathBuf::from(part);
            let got = extract_checked(&mut r, &entries[i], &part, &|n| { done.fetch_add(n, Ordering::Relaxed); !stop.load(Ordering::Relaxed) })
                .and_then(|_| std::fs::rename(&part, &to).map_err(|e| format!("Could not write {}: {e}", to.display())));
            if let Err(e) = got { let _ = std::fs::remove_file(&part); stop.store(true, Ordering::Relaxed); problem.lock().unwrap().get_or_insert(e); return; }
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
/// The download is complete and set up: `dir` now counts as an installed game.
pub fn finish(dir: &Path, m: &Marker) -> Result<(), String> {
    std::fs::write(dir.join(MARKER), serde_json::to_string_pretty(&json!({"offer": m.offer, "content": m.content, "title": m.title, "version": m.version, "build": m.build, "exe": m.exe, "args": m.args})).unwrap_or_default()).map_err(|e| format!("Could not finish the install: {e}"))?;
    let _ = std::fs::remove_file(dir.join(PARTIAL));
    Ok(())
}

// ---------------------------------------------------------------- the setup step, in the game's own prefix

/// A path of this machine as the prefix sees it (Wine's `Z:` is the whole disk).
pub fn win_path(p: &Path) -> String { format!("Z:{}", p.to_string_lossy().replace('/', "\\")) }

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
    while crate::wine::prefix_has_running_process(prefix) {
        if t.elapsed() > Duration::from_secs(20) { let _ = crate::wine::end_session(prefix); break; }
        std::thread::sleep(Duration::from_millis(100));
    }
    r
}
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
    let _aside = DxAside::new(dir);
    let mut lines = vec![import.clone()];
    if let Some((exe, args)) = &s.touchup {
        let exe = case_insensitive_join(dir, exe);
        if exe.is_file() { lines.push(format!("\"{}\" {}", bat_quote(&win_path(&exe)), bat_quote(&touchup_args(args, dir)))); } else { log("EA install: the setup program is missing from the download"); }
    }
    lines.push(import);
    let r = run_batch(prefix, &lines, Duration::from_secs(600));
    place_stub(prefix)?;
    r.map_err(|e| format!("The game's own setup did not finish: {e}"))
}
pub fn place_stub(prefix: &Path) -> Result<(), String> {
    let p = crate::wine::c_drive(prefix).join("Program Files (x86)/Origin");
    if std::fs::read(p.join("Origin.exe")).is_ok_and(|b| b == STUB) { return Ok(()); }
    std::fs::create_dir_all(&p).and_then(|_| std::fs::write(p.join("Origin.exe"), STUB)).map_err(|e| format!("Could not prepare the game's Wine prefix: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{NetError, Raw, Response};
    use crate::zipwrite::ZipOut;

    fn tmpdir(tag: &str) -> PathBuf { let d = std::env::temp_dir().join(format!("zest_eai_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); d }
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
    const NEW: &str = r#"<?xml version='1.0' encoding='utf-8'?><DiPManifest version="4.0"><buildMetaData><gameVersion version="1.0.3.1" /></buildMetaData><runtime>
        <launcher uid="1"><filePath>[HKEY_LOCAL_MACHINE\SOFTWARE\EA Games\Some Game\Install Dir]GameTrial.exe</filePath><parameters /><trial>1</trial></launcher>
        <launcher uid="2"><filePath>[HKEY_LOCAL_MACHINE\SOFTWARE\EA Games\Some Game\Install Dir]bin\Game.exe</filePath><parameters>-conf &quot;..\a.conf&quot;</parameters><trial>0</trial></launcher></runtime>
        <touchup><filePath>/__Installer/touchup.exe</filePath><parameters>install -locale {locale} -installPath "{installLocation}" -autologging</parameters></touchup></DiPManifest>"#;
    #[test] fn the_games_own_file_says_how_it_starts_and_the_service_fills_in_for_old_ones() {
        let s = read_setup(NEW.as_bytes(), "[X\\Y]other.exe", "").unwrap();
        assert_eq!((s.exe.as_str(), s.args.as_str(), s.version.as_str()), ("bin/Game.exe", "-conf \"..\\a.conf\"", "1.0.3.1"));
        assert_eq!(s.registry, Some(("EA Games\\Some Game".into(), "Install Dir".into())));
        assert_eq!(touchup_args(&s.touchup.unwrap().1, Path::new("/g/Some Game")), "install -locale en_US -installPath \"Z:\\g\\Some Game\" -autologging");
        let old = "<game gameVersion=\"1.2\"><metadata/></game>";
        let s = read_setup(old.as_bytes(), "[HKEY_LOCAL_MACHINE\\SOFTWARE\\PopCap\\Peggle\\InstallDir]\\Peggle.exe", " -x ").unwrap();
        assert_eq!((s.exe.as_str(), s.args.as_str(), s.version.as_str(), s.touchup.is_none()), ("Peggle.exe", "-x", "1.2", true));
        for bad in ["http://battlelog.battlefield.com/bf3/", "", "[A\\B]..\\..\\evil.exe"] { assert!(read_setup(old.as_bytes(), bad, "").unwrap_err().contains("EA App"), "{bad}"); }
    }
    #[test] fn the_registry_names_the_launcher_and_the_folder_in_both_views() {
        let m = Marker { content: "123".into(), title: "Some \"Game\"".into(), ..Default::default() };
        let b = registry_file(&m, Path::new("/g/Some Game"), Some(&("EA Games\\Some Game".into(), "Install Dir".into())));
        let t = String::from_utf16(&b[2..].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()).unwrap();
        for k in ["[HKEY_LOCAL_MACHINE\\SOFTWARE\\EA Games\\Some Game]", "[HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\EA Games\\Some Game]", "[HKEY_LOCAL_MACHINE\\SOFTWARE\\Origin Games\\123]", "\"ClientPath\"=\"C:\\\\Program Files (x86)\\\\Origin\\\\Origin.exe\"", "\"Install Dir\"=\"Z:\\\\g\\\\Some Game\\\\\"", "\"DisplayName\"=\"Some \\\"Game\\\"\""] { assert!(t.contains(k), "{k}"); }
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
