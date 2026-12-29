//! Downloading a Ubisoft game without Ubisoft Connect: Ubisoft's download service signs the addresses, the build's manifest names every file and its pieces ("slices"), and each
//! piece is checked against the manifest before it is written. Layouts: the MIT licensed `YoobieRE/ubisoft-demux-node` and `xXJSONDeruloXx/ubi-cli-mvp`.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use crate::net::Http;
use crate::sources::gog_install::{safe_rel, zlib_decomp};
use crate::ubisoft_account::{ownership_token, Demux, In, Out, Service, Session, UbiErr};

/// The manifest file's signature block, before the compressed part.
const HEADER: usize = 356;

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Slice { /// The piece's name at Ubisoft: the SHA-1 of what is downloaded.
    pub name: [u8; 20], pub size: u64, pub packed: u64, pub offset: u64, /// The SHA-1 of the unpacked piece.
    pub sha1: Option<[u8; 20]> }
#[derive(Clone, Debug, PartialEq, Default)]
pub struct File { pub path: String, pub size: u64, pub dir: bool, pub slices: Vec<Slice> }
/// A part of the game that is installed or left out as a whole.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Chunk { pub id: u64, pub optional: bool, /// Empty = for every language.
    pub language: String, /// The products it belongs to (DLC); empty = the game itself.
    pub products: Vec<u64>, pub files: Vec<File> }
/// A program the game wants run once when installed.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Run { pub exe: String, pub dir: String, pub args: String, pub about: String, pub id: String }
/// A registry value the game wants: (key with its value's name, text or number, language).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Reg { pub key: String, pub text: Option<String>, pub number: Option<u64>, pub language: String }
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Manifest { pub version: u64, pub compression: u64, pub chunks: Vec<Chunk>, pub runs: Vec<Run>, pub registry: Vec<Reg>, pub languages: Vec<String>, pub game_version: String }

pub fn read_manifest(bytes: &[u8]) -> Result<Manifest, String> {
    let bad = || "Ubisoft's list of the game's files was not readable.".to_string();
    let body = zlib_decomp(bytes.get(HEADER..).ok_or_else(bad)?).map_err(|_| bad())?;
    let m = In::parse(&body).ok_or_else(bad)?;
    let sub = |i: &In, n: u64, f: &mut dyn FnMut(In)| -> Result<(), String> { for b in i.all(n) { f(In::parse(b).ok_or_else(bad)?); } Ok(()) };
    let mut out = Manifest { version: m.int(22), compression: if m.int(17) != 0 { m.int(21).max(1) } else { 0 }, game_version: m.text(20), ..Default::default() };
    for c in m.all(4) {
        let c = In::parse(c).ok_or_else(bad)?;
        let mut files = vec![];
        for f in c.all(3) {
            let f = In::parse(f).ok_or_else(bad)?;
            let (hashes, list) = (f.all(4), f.all(7)); let mut slices = vec![]; let mut at = 0;
            for i in 0..hashes.len().max(list.len()) {
                let s = match list.get(i) { Some(b) => In::parse(b).ok_or_else(bad)?, None => In::default() };
                let sum = |b: Option<&[u8]>| b.and_then(|b| <[u8; 20]>::try_from(b).ok());
                let (own, listed) = (sum(s.bytes(3)), sum(hashes.get(i).copied()));
                let offset = if s.has(4) && (i == 0 || s.int(4) > 0) { s.int(4) } else { at }; at = offset + s.int(1);
                slices.push(Slice { name: own.or(listed).ok_or_else(bad)?, size: s.int(1), packed: s.int(2), offset, sha1: own.and(listed) });
            }
            files.push(File { path: f.text(1), size: f.int(2), dir: f.int(3) != 0, slices });
        }
        let mut products = c.ints(8); if c.int(4) != 0 && !products.contains(&c.int(4)) { products.push(c.int(4)); }
        out.chunks.push(Chunk { id: c.int(1), optional: c.int(2) != 0, language: c.text(5), products, files });
    }
    sub(&m, 2, &mut |r| out.runs.push(Run { exe: r.text(1), dir: r.text(2), args: r.text(3), about: r.text(4), id: r.text(5) }))?;
    let mut entries = vec![]; sub(&m, 5, &mut |r| {
        for (n, number) in [(3, false), (4, true)] { for e in r.all(n).into_iter().filter_map(In::parse) {
            entries.push(Reg { key: r.text(1), text: (!number).then(|| e.text(1)), number: number.then(|| e.int(1)), language: e.text(2) }); } }
    })?; out.registry = entries;
    sub(&m, 23, &mut |l| out.languages.push(l.text(1)))?;
    Ok(out)
}

/// Where a piece is on Ubisoft's servers: in one of 32 folders picked by the name's first two digits, or in the older flat folder.
pub fn slice_path(name: &[u8; 20], flat: bool) -> String {
    let hex: String = name.iter().map(|b| format!("{b:02X}")).collect();
    if flat { return format!("slices/{hex}"); }
    let swapped = name[0].rotate_left(4);
    let i = usize::from(swapped >> 4) + if swapped % 2 == 0 { 0 } else { 16 };
    format!("slices_v3/{}/{hex}", char::from(b"0123456789abcdefghijklmnopqrstuv"[i]))
}

/// The download service for one product, connected again when the connection was dropped.
pub struct Addresses { session: Session, product: u64, open: Mutex<Option<(Demux, Service)>> }
impl Addresses {
    pub fn new(session: Session, product: u64) -> Self { Addresses { session, product, open: Mutex::new(None) } }
    /// The same over a connection that is open already.
    pub fn over(session: Session, product: u64, d: Demux, own: Service) -> Result<Self, UbiErr> { let a = Self::new(session, product); let on = a.on(d, own)?; *a.open.lock().unwrap_or_else(|p| p.into_inner()) = Some(on); Ok(a) }
    fn start(&self) -> Result<(Demux, Service), UbiErr> { let (d, own, _) = crate::ubisoft_account::open_owned(&self.session)?; self.on(d, own) }
    fn on(&self, mut d: Demux, mut own: Service) -> Result<(Demux, Service), UbiErr> {
        let token = ownership_token(&mut d, &mut own, &self.session, self.product)?;
        let mut s = d.open("download_service")?;
        let r = d.call(&mut s, |q| q.msg(2, Out::default().text(5, &token)))?;
        if In::parse(&r).and_then(|r| r.msg(2)).is_none_or(|r| r.int(1) == 0) { return Err(UbiErr::Other("Ubisoft's download service refused this account.".into())); }
        Ok((d, s))
    }
    /// The signed address of each file, in the order asked (None = Ubisoft has none).
    pub fn of(&self, paths: &[String]) -> Result<Vec<Option<String>>, String> {
        let mut open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        for wait in [500, 2000, 5000, 0u64] {
            let r = (|| { if open.is_none() { *open = Some(self.start()?); } let (d, s) = open.as_mut().expect("just opened");
                d.call(s, |q| q.msg(3, Out::default().msg(1, paths.iter().fold(Out::default().int(1, self.product), |o, p| o.text(2, p))))) })();
            match r {
                Ok(b) => {
                    let u = In::parse(&b).and_then(|r| r.msg(3)).and_then(|u| u.msg(1)).ok_or("Ubisoft gave no download addresses.")?;
                    if u.int(1) != 0 { return Err("Ubisoft says this account does not own the game.".into()); }
                    let l: Vec<_> = u.all(2).into_iter().map(|a| In::parse(a).map(|a| a.text(1)).filter(|a| a.starts_with("https://") || a.starts_with("http://"))).collect();
                    if l.len() != paths.len() { return Err("Ubisoft gave the wrong number of download addresses.".into()); }
                    return Ok(l);
                }
                Err(UbiErr::Other(e)) if wait > 0 => { crate::net::log(&format!("Ubisoft: connecting again: {e}")); *open = None; std::thread::sleep(Duration::from_millis(wait)); }
                Err(e) => { *open = None; return Err(e.text()); }
            }
        }
        unreachable!("the last try returns")
    }
}

// ---------------------------------------------------------------- the files

/// In the game's folder while a download is unfinished: the build it is of.
const PARTIAL: &str = ".zest-ubisoft-part";
const WORKERS: usize = 8;
/// Signed addresses are asked for this many pieces at a time (they expire).
const BATCH: usize = 64;
const MAX_SLICE: u64 = 256 << 20;

/// What to install: the game itself and the owned add-ons that come in the same build, for one language.
pub fn wanted<'a>(m: &'a Manifest, owned: &[u64], language: &str) -> Vec<&'a File> {
    m.chunks.iter().filter(|c| takes(c, owned, language)).flat_map(|c| &c.files).collect()
}
/// One pack can serve several languages, listed with commas (Far Cry 5's English is also its Arabic, Chinese and more).
fn takes(c: &Chunk, owned: &[u64], language: &str) -> bool { (c.language.is_empty() || c.language.split(',').any(|l| l.trim().eq_ignore_ascii_case(language))) && (c.products.is_empty() || c.products.iter().any(|p| owned.contains(p))) }
fn sha1(b: &[u8]) -> [u8; 20] { ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, b).as_ref().try_into().expect("20 bytes") }
/// A downloaded piece, checked and unpacked.
fn open_slice(s: &Slice, raw: Vec<u8>) -> Result<Vec<u8>, String> {
    if sha1(&raw) != s.name { return Err("a piece arrived damaged".into()); }
    if s.size > MAX_SLICE { return Err("a piece is too large".into()); }
    let data = if raw.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) && raw.len() as u64 != s.size { zstd::bulk::decompress(&raw, s.size as usize).map_err(|_| "a piece could not be unpacked")? }
        else if raw.len() as u64 == s.size && s.sha1.is_none_or(|h| h == s.name) { raw } else { zlib_decomp(&raw).map_err(|_| "a piece could not be unpacked")? };
    if data.len() as u64 != s.size || s.sha1.is_some_and(|h| sha1(&data) != h) { return Err("a piece does not match Ubisoft's list".into()); }
    Ok(data)
}
type Ask<'a> = &'a (dyn Fn(&[String]) -> Result<Vec<Option<String>>, String> + Sync);
/// Several tries: the network drops, and an address can expire while it waits. Newer builds keep their pieces in folders, older ones in one flat folder: `flat` = the one that worked last.
fn fetch(http: &dyn Http, ask: Ask, flat: &AtomicBool, s: &Slice, address: Option<String>) -> Result<Vec<u8>, String> {
    let (mut why, mut address, mut here, mut wait) = (String::new(), address, flat.load(Ordering::Relaxed), 0u64);
    for _ in 0..6 {
        if wait > 0 { std::thread::sleep(Duration::from_millis(if cfg!(test) { 20 } else { wait })); }
        let u = match address.take() { Some(u) => u, None => match ask(&[slice_path(&s.name, here)]) {
            Ok(l) => match l.into_iter().next().flatten() { Some(u) => u, None => { why = "Ubisoft has no address for a piece".into(); here = !here; wait = 400; continue } }, Err(e) => { why = e; wait = 2000; continue } } };
        // the address says which of the two it is (another worker may have changed `flat` since it was asked for)
        let was_flat = !u.contains("/slices_v3/");
        match http.get_bytes(&u, &[], Duration::from_secs(90)) {
            Ok((200, b)) => match open_slice(s, b) { Ok(d) => { flat.store(was_flat, Ordering::Relaxed); return Ok(d) } Err(e) => { why = e; wait = 400; } },
            Ok((404, _)) => { why = "Ubisoft's download server does not have a piece".into(); here = !was_flat; wait = 0; }
            Ok((c, _)) => { why = format!("Ubisoft's download server answered {c}"); here = was_flat; wait = 1500; } Err(_) => { why = "Ubisoft's download server did not answer".into(); here = was_flat; wait = 1500; }
        }
    }
    Err(why)
}
/// How many of a file's pieces, from the start, an unfinished `part` already holds. A piece without a checksum of its own is fetched again.
fn whole_pieces(part: &Path, slices: &[Slice]) -> usize {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(part) else { return 0 };
    let mut buf = vec![];
    slices.iter().take_while(|s| {
        let Some(want) = s.sha1 else { return false };
        buf.clear(); (&mut f).take(s.size).read_to_end(&mut buf).is_ok() && buf.len() as u64 == s.size && sha1(&buf) == want
    }).count()
}
/// Downloads `files` into `dir`. An unfinished download of the same build goes on where it stopped (whole files are kept); the caller writes its own marker after this.
/// `before` = the build that is installed there now, for an update: files that are the same in both stay.
#[allow(clippy::too_many_arguments)]
pub fn download(http: &dyn Http, ask: Ask, dir: &Path, build: &str, files: &[&File], before: Option<&Manifest>, cancelled: &dyn Fn() -> bool, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    let write = |p: &Path, e: std::io::Error| format!("Could not write {}: {e}", p.display());
    let mut all: Vec<(&File, PathBuf)> = vec![]; let mut seen = std::collections::HashSet::new();
    for f in files {
        let rel = safe_rel(&f.path).ok_or_else(|| format!("Ubisoft listed a file outside the game folder ({:?})", f.path))?;
        if f.dir { std::fs::create_dir_all(dir.join(&rel)).map_err(|e| write(&dir.join(&rel), e))?; continue; }
        let mut end = 0; for s in &f.slices { if s.offset != end { return Err(format!("Ubisoft's list for {rel} has a gap")); } end += s.size; }
        if end != f.size { return Err(format!("Ubisoft's list for {rel} is not complete")); }
        if seen.insert(rel.to_lowercase()) { all.push((f, dir.join(rel))); }
    }
    let total: u64 = all.iter().map(|(f, _)| f.size).sum();
    std::fs::create_dir_all(dir).map_err(|e| write(dir, e))?;
    let state = dir.join(PARTIAL); let same = std::fs::read_to_string(&state).is_ok_and(|t| t == build);
    let old: std::collections::HashMap<&str, &File> = before.iter().flat_map(|m| &m.chunks).flat_map(|c| &c.files).map(|f| (f.path.as_str(), f)).collect();
    let mut left: Vec<_> = all.into_iter().filter(|(f, p)| !((same || old.get(f.path.as_str()).is_some_and(|o| o.slices == f.slices)) && std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() == f.size))).collect();
    let need: u64 = left.iter().map(|(f, _)| f.size).sum();
    crate::installdir::check_disk_space(dir, need)?;
    // once the note says this build, a file of the right size is taken as whole: what another build left must be gone before
    if !same { for (_, p) in &left { if p.is_file() { std::fs::remove_file(p).map_err(|e| write(p, e))?; } } }
    std::fs::write(&state, build).map_err(|e| write(&state, e))?;
    left.sort_by_key(|(f, _)| f.size);   // the largest first (jobs are taken from the end), so no worker is left alone with one at the end
    // small files go together, so that one question gets the addresses of many: Ubisoft's service drops who asks too often
    let mut jobs: Vec<Vec<(&File, PathBuf)>> = vec![];
    for x in left { let n = x.0.slices.len(); match jobs.last_mut().filter(|j| j.iter().map(|y| y.0.slices.len()).sum::<usize>() + n <= BATCH && j.len() < 1000) { Some(j) => j.push(x), None => jobs.push(vec![x]) } }
    let (done, stop, problem, jobs) = (AtomicU64::new(total - need), AtomicBool::new(false), Mutex::new(None::<String>), Mutex::new(jobs));
    let flat = AtomicBool::new(false);
    let names = |l: &[Slice]| l.iter().map(|s| slice_path(&s.name, flat.load(Ordering::Relaxed))).collect::<Vec<_>>();
    // `ready` = the addresses of all the file's pieces, when they were asked for together with other files'
    let one = |f: &File, to: &Path, ready: Option<Vec<Option<String>>>| -> Result<(), String> {
        use std::io::Write;
        if let Some(d) = to.parent() { std::fs::create_dir_all(d).map_err(|e| write(d, e))?; }
        let mut part = to.as_os_str().to_owned(); part.push(".zest-part"); let part = PathBuf::from(part);
        let mut ready = ready;
        // pieces an earlier try left in the part, each checked by what it unpacks to, are not fetched again
        let whole = whole_pieces(&part, &f.slices);
        let kept: u64 = f.slices[..whole].iter().map(|s| s.size).sum();
        if whole > 0 { done.fetch_add(kept, Ordering::Relaxed); ready = ready.map(|u| u.into_iter().skip(whole).collect()); }
        let r = (|| { use std::io::Seek;
            let mut out = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&part).map_err(|e| write(&part, e))?;
            out.set_len(kept).and_then(|_| out.seek(std::io::SeekFrom::Start(kept))).map_err(|e| write(&part, e))?;
            for b in f.slices[whole..].chunks(BATCH) {
                if stop.load(Ordering::Relaxed) { return Err("Cancelled".to_string()); }
                // `ready` covers the whole file; a part's later batches are asked for
                let urls = match ready.take() { Some(u) => u, None => ask(&names(b))? };
                for (s, u) in b.iter().zip(urls) {
                    if stop.load(Ordering::Relaxed) { return Err("Cancelled".into()); }
                    let d = fetch(http, ask, &flat, s, u)?; out.write_all(&d).map_err(|e| write(&part, e))?; done.fetch_add(s.size, Ordering::Relaxed);
                }
            }
            drop(out); std::fs::rename(&part, to).map_err(|e| write(to, e)) })();
        // what arrived stays for the next try (a cancelled new install removes the whole folder)
        if r.is_err() && std::fs::metadata(&part).is_ok_and(|m| m.len() == 0) { let _ = std::fs::remove_file(&part); }
        r
    };
    std::thread::scope(|sc| {
        let ts: Vec<_> = (0..WORKERS).map(|_| sc.spawn(|| while !stop.load(Ordering::Relaxed) {
            let Some(job) = jobs.lock().unwrap().pop() else { return };
            let all: Vec<Slice> = job.iter().flat_map(|x| x.0.slices.iter().cloned()).collect();
            let mut urls = if job.len() > 1 && !all.is_empty() { match ask(&names(&all)) { Ok(u) => Some(u.into_iter()), Err(e) => { if !stop.swap(true, Ordering::Relaxed) { *problem.lock().unwrap() = Some(e); } return } } } else { None };
            for (f, to) in job { if stop.load(Ordering::Relaxed) { return; } let ready = urls.as_mut().map(|u| u.take(f.slices.len()).collect());
              if let Err(e) = one(f, &to, ready) { if !stop.swap(true, Ordering::Relaxed) { *problem.lock().unwrap() = Some(format!("Could not download {}: {e}", f.path)); } } }
        })).collect();
        while ts.iter().any(|t| !t.is_finished()) {
            if cancelled() { stop.store(true, Ordering::Relaxed); }
            progress(done.load(Ordering::Relaxed).min(total), total); std::thread::sleep(Duration::from_millis(100));
        }
    });
    if cancelled() { return Err("Cancelled".into()); }
    if let Some(e) = problem.into_inner().unwrap() { return Err(e); }
    progress(total, total); std::fs::remove_file(&state).map_err(|e| write(&state, e))
}

// ---------------------------------------------------------------- an installed game

pub const MARKER: &str = ".zest-ubisoft.json";
const KEPT_MANIFEST: &str = ".zest-ubisoft.manifest";
pub const LANGUAGE: &str = "en-US";
/// What Zest writes into a game's folder once it is installed.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Marker { pub product: u64, pub uplay: u64, pub build: String, /// The program under the folder, with `/`.
    pub exe: String, pub args: String, /// The folder it runs in, below the game's.
    pub folder: String, /// The parts of the build that are installed.
    pub chunks: Vec<u64> }
pub fn read_marker(dir: &Path) -> Option<Marker> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join(MARKER)).ok()?).ok()?; let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
    Some(Marker { product: v["product"].as_u64()?, uplay: v["uplay"].as_u64()?, build: s("build"), exe: s("exe"), args: s("args"), folder: s("folder"), chunks: v["chunks"].as_array().into_iter().flatten().filter_map(|c| c.as_u64()).collect() }).filter(|m| !m.exe.is_empty())
}
pub fn finish(dir: &Path, m: &Marker, manifest: &[u8]) -> Result<(), String> {
    let j = serde_json::json!({"product": m.product, "uplay": m.uplay, "build": m.build, "exe": m.exe, "args": m.args, "folder": m.folder, "chunks": m.chunks});
    std::fs::write(dir.join(KEPT_MANIFEST), manifest).and_then(|_| std::fs::write(dir.join(MARKER), j.to_string())).map_err(|e| format!("Could not write to {}: {e}", dir.display()))
}
/// Ubisoft Connect's own record of an installed game, and its copy of the build's list of files.
const CONNECT_STATE: &str = "uplay_install.state";
const CONNECT_MANIFEST: &str = "uplay_install.manifest";
/// Writes the two files Ubisoft Connect wants to see before it takes a folder for an installed game. What Connect wrote itself is left alone.
pub fn for_connect(dir: &Path, m: &Marker) -> Result<(), String> {
    if dir.join(CONNECT_STATE).exists() { return Ok(()); }
    use crate::ubisoft_account::Out; let e = Out::default;
    let mut state = e().text(1, &m.build).int(2, 0).text(3, LANGUAGE);
    for &id in &m.chunks { state = state.msg(6, e().int(1, id).int(2, 1).int(3, 1)); }
    std::fs::copy(dir.join(KEPT_MANIFEST), dir.join(CONNECT_MANIFEST)).and_then(|_| std::fs::write(dir.join(CONNECT_STATE), state.done())).map_err(|e| format!("Could not write to {}: {e}", dir.display()))
}
/// Takes Connect's record away when Zest changes the build, so it is written anew.
pub fn forget_connect(dir: &Path) { for f in [CONNECT_STATE, CONNECT_MANIFEST] { let _ = std::fs::remove_file(dir.join(f)); } }
pub fn kept_manifest(dir: &Path) -> Option<Manifest> { read_manifest(&std::fs::read(dir.join(KEPT_MANIFEST)).ok()?).ok() }
/// The parts of a build to install, by number.
pub fn wanted_chunks(m: &Manifest, owned: &[u64], language: &str) -> Vec<u64> { m.chunks.iter().filter(|c| takes(c, owned, language)).map(|c| c.id).collect() }
/// Whether a build has anti-cheat. Its online features may only work under Ubisoft Connect, so the person is asked how to play it.
pub fn anticheat(m: &Manifest) -> bool {
    m.chunks.iter().flat_map(|c| &c.files).any(|f| { let l = f.path.to_lowercase(); l.contains("easyanticheat") || l.contains("battleye") || l.contains("beservice") })
}

/// How the launcher's YAML says a game is started.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Plan { /// The program, relative to the folder (with `/`), when the YAML or the build names it.
    pub exe: Option<String>, pub args: String, /// The folder it runs in, below the game's (empty = the game's).
    pub folder: String, /// Else: a program of the game's that writes the name into the registry, its arguments, and the values it writes (program, arguments).
    pub asks: Option<(String, String, String, String)> }
/// A program's name in the YAML as a file of the build: under the folder, under the part the YAML appends, else the only file of that name.
fn find_file(m: &Manifest, name: &str, append: &str) -> Option<String> {
    let clean = |p: &str| safe_rel(p.trim_start_matches(".\\").trim_start_matches("./").trim_end_matches(['\\', '/']));
    let files: Vec<String> = m.chunks.iter().flat_map(|c| &c.files).filter(|f| !f.dir).filter_map(|f| clean(&f.path)).collect();
    let same = |want: &str| files.iter().find(|f| f.eq_ignore_ascii_case(want)).cloned();
    let name = clean(name)?;
    if let Some(f) = clean(append).and_then(|a| same(&format!("{a}/{name}"))).or_else(|| same(&name)) { return Some(f); }
    let end = format!("/{}", name.to_lowercase()); let hits: Vec<_> = files.iter().filter(|f| f.to_lowercase().ends_with(&end)).collect();
    (hits.len() == 1).then(|| hits[0].clone())
}
pub fn plan(yaml: &str, m: &Manifest) -> Plan {
    let doc: serde_yaml::Value = serde_yaml::from_str(&yaml.replace('\t', " ")).unwrap_or_default();
    let list = &doc["root"]["start_game"]["online"]["executables"]; let text = |v: &serde_yaml::Value| v.as_str().unwrap_or("").trim().to_string();
    let clean = |a: String| if a.contains("://") { String::new() } else { a };
    for e in list.as_sequence().into_iter().flatten() {
        let append = text(&e["working_directory"]["append"]); let args = clean(text(&e["arguments"]));
        if let Some(exe) = Some(text(&e["path"]["relative"])).filter(|r| !r.is_empty()).and_then(|r| find_file(m, &r, &append)) { 
            let folder = safe_rel(append.trim_end_matches(['\\', '/'])).filter(|a| exe.to_lowercase().starts_with(&format!("{}/", a.to_lowercase()))).map(|a| exe[..a.len()].to_string()).unwrap_or_default();
            return Plan { exe: Some(exe), args, folder, asks: None }; }
        let up = &e["evil_updater"]; let value = text(&e["path"]["register"]);
        if let (false, Some(helper)) = (value.is_empty(), find_file(m, &text(&up["path"]["relative"]), &append)) { return Plan { exe: None, args, folder: String::new(), asks: Some((helper, clean(text(&up["arguments"])), value, text(&e["arguments_register"]))) }; }
    }
    Plan::default()
}
/// Of the programs a build wants run once, those worth running under Wine: runtimes and the game's own small scripts. The rest talks to parts of Windows Wine does not have (the
/// firewall, the Game Explorer, system updates), opens windows, or is something Proton brings itself (DirectX).
pub fn setup_steps(m: &Manifest) -> Vec<(String, String)> {
    m.runs.iter().filter_map(|r| {
        let rel = find_file(m, r.exe.replace('/', "\\").strip_prefix("$INSTALL_DIR\\")?, "")?; let l = rel.rsplit('/').next()?.to_lowercase();
        ((l.ends_with(".exe") && ["vcredist", "vc_redist", "eax4unified", "oalinst", "physx"].iter().any(|k| l.contains(k))) || l.ends_with(".bat")).then(|| (rel, r.args.clone()))
    }).collect()
}

#[cfg(test)]
mod tests {
    use crate::net::{NetError, Response};
    use std::collections::HashMap;
    fn zlib(b: &[u8]) -> Vec<u8> { use std::io::Write; let mut e = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::default()); e.write_all(b).unwrap(); e.finish().unwrap() }
    /// A build of three files: one in two pieces (zstd, zlib), one stored as it is, one for a DLC.
    fn build() -> (Vec<u8>, HashMap<String, Vec<u8>>) {
        let mut cdn = HashMap::new();
        let mut piece = |raw: &[u8], data: &[u8], at: u64| { let n = sha1(raw); cdn.insert(slice_path(&n, false), raw.to_vec()); (sha1(data), Out::default().int(1, data.len() as u64).int(2, raw.len() as u64).bytes(3, &n).int(4, at)) };
        let (a, b) = (vec![7u8; 5000], b"second piece".to_vec());
        let (h1, s1) = piece(&zstd::bulk::compress(&a, 3).unwrap(), &a, 0); let (h2, s2) = piece(&zlib(&b), &b, 5000); let (h3, s3) = piece(b"plain", b"plain", 0); let (h4, s4) = piece(b"dlc", b"dlc", 0);
        let file = |n: &str, size: u64| Out::default().text(1, n).int(2, size).int(3, 0);
        let main = Out::default().int(1, 0).int(2, 0).msg(3, file("bin\\game.exe", 5012).bytes(4, &h1).bytes(4, &h2).msg(7, s1).msg(7, s2)).msg(3, file("data/x.dat", 5).bytes(4, &h3).msg(7, s3)).msg(3, file("data/empty", 0));
        let dlc = Out::default().int(1, 1).int(2, 0).msg(3, file("data/dlc.dat", 3).bytes(4, &h4).msg(7, s4)).int(4, 99);
        let german = Out::default().int(1, 2).int(2, 0).msg(3, file("data/de.dat", 0)).text(5, "de-DE");
        let m = Out::default().msg(4, main).msg(4, dlc).msg(4, german).int(17, 1).int(21, 3).int(22, 3).msg(2, Out::default().text(1, "$INSTALL_DIR/setup.exe").text(3, "/q")).msg(5, Out::default().text(1, "HKLM\\X\\Dir").int(2, 0).msg(3, Out::default().text(1, "$INSTALL_DIR").text(2, "en-US"))).done();
        let mut bytes = vec![0u8; HEADER]; bytes.extend(zlib(&m)); (bytes, cdn)
    }
    #[test] fn a_pack_listed_for_several_languages_is_for_each_of_them() {
        let pack = |id, language: &str| Chunk { id, language: language.into(), ..Default::default() };
        let m = Manifest { chunks: vec![pack(0, ""), pack(1, "en-US,ar-SA,zh-TW"), pack(2, "fr-FR")], ..Default::default() };
        assert_eq!((wanted_chunks(&m, &[], "en-US"), wanted_chunks(&m, &[], "zh-TW")), (vec![0, 1], vec![0, 1]));
    }
    struct Cdn(HashMap<String, Vec<u8>>, AtomicU64);
    impl Http for Cdn {
        fn get(&self, _: &str, _: &[(&str, &str)], _: Duration) -> Result<Response, NetError> { panic!("only pieces") }
        fn get_bytes(&self, u: &str, _: &[(&str, &str)], _: Duration) -> Result<(u16, Vec<u8>), NetError> { self.1.fetch_add(1, Ordering::Relaxed); Ok(self.0.get(u.trim_start_matches("https://cdn/")).map_or((404, vec![]), |b| (200, b.clone()))) }
    }
    fn ask(p: &[String]) -> Result<Vec<Option<String>>, String> { Ok(p.iter().map(|p| Some(format!("https://cdn/{p}"))).collect()) }
    #[test] fn a_build_is_put_together_from_checked_pieces_and_goes_on_where_it_stopped() {
        let (bytes, pieces) = build(); let m = read_manifest(&bytes).unwrap();
        assert_eq!((m.version, m.compression, m.runs[0].args.as_str(), m.registry[0].text.as_deref()), (3, 3, "/q", Some("$INSTALL_DIR")));
        assert_eq!(wanted(&m, &[99], "en-US").len(), 4); let files = wanted(&m, &[], "en-US"); assert_eq!(files.len(), 3, "a DLC that is not owned and another language stay out");
        let dir = std::env::temp_dir().join(format!("zest-ubi-{}", std::process::id())); let _ = std::fs::remove_dir_all(&dir);
        // a damaged piece stops it; the good files stay for the next try
        let mut bad = pieces.clone(); let name = slice_path(&m.chunks[0].files[1].slices[0].name, false); bad.insert(name, b"wrong".to_vec());
        let e = download(&Cdn(bad, AtomicU64::new(0)), &ask, &dir, "B1", &files, None, &|| false, &mut |_, _| {}).unwrap_err(); assert!(e.contains("damaged"), "{e}");
        assert!(dir.join(PARTIAL).exists() && !dir.join("data/x.dat").exists() && !dir.join("data/x.dat.zest-part").exists());
        std::fs::create_dir_all(dir.join("bin")).unwrap(); std::fs::write(dir.join("bin/game.exe"), vec![1u8; 5012]).unwrap();   // whole by its size: kept for the same build
        let cdn = Cdn(pieces.clone(), AtomicU64::new(0)); let mut last = (0, 0);
        download(&cdn, &ask, &dir, "B1", &files, None, &|| false, &mut |a, b| last = (a, b)).unwrap(); assert_eq!((last, cdn.1.load(Ordering::Relaxed)), ((5017, 5017), 1));
        std::fs::write(dir.join(PARTIAL), "older").unwrap(); download(&cdn, &ask, &dir, "B1", &files, None, &|| false, &mut |_, _| {}).unwrap();
        let g = std::fs::read(dir.join("bin/game.exe")).unwrap(); assert!(g[..5000].iter().all(|b| *b == 7) && &g[5000..] == b"second piece" && dir.join("data/empty").exists() && !dir.join(PARTIAL).exists());
        assert_eq!(download(&cdn, &ask, &dir, "B2", &files, None, &|| true, &mut |_, _| {}).unwrap_err(), "Cancelled");
        // a part left by a stop: its checked first piece is kept, only the second is fetched
        let _ = std::fs::remove_file(dir.join("bin/game.exe")); std::fs::write(dir.join("bin/game.exe.zest-part"), [vec![7u8; 5000], b"junk".to_vec()].concat()).unwrap();
        let cdn = Cdn(cdn.0, AtomicU64::new(0)); download(&cdn, &ask, &dir, "B1", &files, None, &|| false, &mut |_, _| {}).unwrap();
        let g = std::fs::read(dir.join("bin/game.exe")).unwrap(); assert!(g.len() == 5012 && &g[5000..] == b"second piece" && cdn.1.load(Ordering::Relaxed) <= 2);
        let out = File { path: "../x".into(), ..Default::default() }; assert!(download(&cdn, &ask, &dir, "B", &[&out], None, &|| false, &mut |_, _| {}).unwrap_err().contains("outside"));
        // an older build's pieces are in the flat folder: found, and asked for there from then on
        let old: HashMap<_, _> = pieces.iter().map(|(k, v)| (format!("slices/{}", k.rsplit('/').next().unwrap()), v.clone())).collect(); let _ = std::fs::remove_dir_all(&dir);
        download(&Cdn(old, AtomicU64::new(0)), &ask, &dir, "B3", &files, None, &|| false, &mut |_, _| {}).unwrap(); assert!(dir.join("bin/game.exe").exists());
        std::fs::remove_dir_all(&dir).unwrap(); assert!(read_manifest(&bytes[..300]).is_err() && read_manifest(&[0; 400]).is_err());
    }
    /// How long Ubisoft's service keeps a connection, and what one small piece costs.
    #[test] #[ignore] fn real_ubisoft_pace() {
        let s = crate::ubisoft_account::tests::real_session(); let http = crate::net::UreqHttp::new(); let mut d = Demux::connect(&s).unwrap(); let mut own = d.open("ownership_service").unwrap();
        let g = crate::ubisoft_account::owned(&mut d, &mut own, &s).unwrap().into_iter().find(|g| g.product == 2298).unwrap(); let a = Addresses::new(s, 2298);
        let u = a.of(&[format!("manifests/{}.manifest", g.manifest)]).unwrap().remove(0).unwrap(); let m = read_manifest(&http.get_bytes(&u, &[], Duration::from_secs(60)).unwrap().1).unwrap();
        let l: Vec<Slice> = m.chunks.iter().flat_map(|c| &c.files).flat_map(|f| f.slices.clone()).take(700).collect(); crate::net::set_logger(|m| println!("{m}"));
        for n in [256, 400] { let t = std::time::Instant::now(); let r = a.of(&l[..n].iter().map(|s| slice_path(&s.name, false)).collect::<Vec<_>>()); println!("{n} addresses: {:?} in {:?}", r.map(|r| r.iter().flatten().count()), t.elapsed()); }
        let u = a.of(&l[..64].iter().map(|s| slice_path(&s.name, false)).collect::<Vec<_>>()).unwrap(); println!("{}", u[0].as_ref().unwrap().split('?').next().unwrap().split('/').nth(2).unwrap());
        for i in 0..8 { let t = std::time::Instant::now(); let r = http.get_bytes(u[i].as_ref().unwrap(), &[], Duration::from_secs(9)).map(|r| (r.0, r.1.len())); println!("piece: {:?} in {:?}", r.ok(), t.elapsed()); }
        for w in [2, 5, 10, 15] { std::thread::sleep(Duration::from_secs(w)); println!("after {w} s idle:"); a.of(&[slice_path(&l[0].name, false)]).unwrap(); }
    }
    #[test] fn an_update_keeps_the_files_that_did_not_change() {
        let (bytes, pieces) = build(); let m = read_manifest(&bytes).unwrap(); let files = wanted(&m, &[], "en-US"); let mut was = m.clone(); was.chunks[0].files[0].slices[0].name = [0; 20];
        let dir = std::env::temp_dir().join(format!("zest-ubi-up-{}", std::process::id())); let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(dir.join("bin")).unwrap(); std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(dir.join("bin/game.exe"), vec![1u8; 5012]).unwrap(); std::fs::write(dir.join("data/x.dat"), "plain").unwrap();
        // stopped at once: the changed file is gone, so the next try cannot take the old one for the new
        assert!(download(&Cdn(HashMap::new(), AtomicU64::new(0)), &ask, &dir, "B2", &files, Some(&was), &|| false, &mut |_, _| {}).is_err()); assert!(!dir.join("bin/game.exe").exists() && dir.join("data/x.dat").exists());
        let cdn = Cdn(pieces, AtomicU64::new(0)); download(&cdn, &ask, &dir, "B2", &files, Some(&was), &|| false, &mut |_, _| {}).unwrap(); assert_eq!(cdn.1.load(Ordering::Relaxed), 2, "only the changed file's two pieces");
        let k = Marker { product: 5, uplay: 6, build: "B2".into(), exe: "bin/game.exe".into(), args: "-x".into(), folder: "bin".into(), chunks: vec![0] }; finish(&dir, &k, &bytes).unwrap(); assert_eq!((read_marker(&dir), kept_manifest(&dir)), (Some(k), Some(m)));
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test] fn the_launchers_yaml_says_what_to_start() {
        let with = |l: &[&str]| Manifest { chunks: vec![Chunk { files: l.iter().map(|p| File { path: p.to_string(), ..Default::default() }).collect(), ..Default::default() }], ..Default::default() };
        let y = |e: &str| format!("root:\n  start_game:\n    online:\n      executables:\n{e}");
        let m = with(&["src\\system\\Conviction_game.exe", "gu.exe"]);
        assert_eq!(plan(&y("      - path:\n          relative: Conviction_game.exe\n        working_directory:\n          append: src\\system\\\n        arguments: -a\n"), &m), Plan { exe: Some("src/system/Conviction_game.exe".into()), args: "-a".into(), folder: "src/system".into(), asks: None });
        assert_eq!(plan(&y("      - path:\n          relative: conviction_game.exe\n"), &m).exe.as_deref(), Some("src/system/Conviction_game.exe"), "found by its name alone");
        let p = plan(&y("      - path:\n          register: HKEY_CURRENT_USER\\X\\Exe\n        arguments_register: HKEY_CURRENT_USER\\X\\Args\n        evil_updater:\n          arguments: -write_registry\n          path:\n            relative: bin\\Up.exe\n"), &with(&["bin/Up.exe"]));
        assert_eq!(p.asks, Some(("bin/Up.exe".into(), "-write_registry".into(), "HKEY_CURRENT_USER\\X\\Exe".into(), "HKEY_CURRENT_USER\\X\\Args".into())));
        assert_eq!(plan("junk: [", &m), Plan::default()); assert!(!anticheat(&m) && anticheat(&with(&["EasyAntiCheat\\Settings.json"])));
        let mut m = with(&["s/vcredist_x86.exe", "s/DXSETUP.exe", "s/set_lang.bat", "s/FirewallInstall.exe"]); m.runs = ["$INSTALL_DIR/s/vcredist_x86.exe", "$INSTALL_DIR\\s\\DXSETUP.exe", "$INSTALL_DIR\\s\\set_lang.bat", "$INSTALL_DIR/s/FirewallInstall.exe", "$INSTALL_DIR/gone.bat"].map(|e| Run { exe: e.into(), args: "/q".into(), ..Default::default() }).to_vec();
        assert_eq!(setup_steps(&m).iter().map(|s| s.0.as_str()).collect::<Vec<_>>(), ["s/vcredist_x86.exe", "s/set_lang.bat"]);
    }
    /// Downloads one owned game for real: ZEST_UBI_PRODUCT into ZEST_UBI_DIR.
    #[test] #[ignore] fn real_ubisoft_download() {
        let (product, dir) = (std::env::var("ZEST_UBI_PRODUCT").unwrap().parse::<u64>().unwrap(), PathBuf::from(std::env::var("ZEST_UBI_DIR").unwrap()));
        let s = crate::ubisoft_account::tests::real_session(); let http = crate::net::UreqHttp::new();
        let mut d = Demux::connect(&s).unwrap(); let mut own = d.open("ownership_service").unwrap(); let l = crate::ubisoft_account::owned(&mut d, &mut own, &s).unwrap();
        let g = l.iter().find(|g| g.product == product).unwrap(); let a = Addresses::new(s, product);
        let u = a.of(&[format!("manifests/{}.manifest", g.manifest)]).unwrap().remove(0).unwrap(); let m = read_manifest(&http.get_bytes(&u, &[], Duration::from_secs(60)).unwrap().1).unwrap();
        let files = wanted(&m, &l.iter().map(|g| g.product).collect::<Vec<_>>(), "en-US"); let t = std::time::Instant::now(); let mut shown = 0;
        download(&http, &|p| a.of(p), &dir, &g.manifest, &files, None, &|| false, &mut |x, n| if t.elapsed().as_secs() / 10 > shown { shown = t.elapsed().as_secs() / 10; println!("{} of {} MB", x / 1_000_000, n / 1_000_000) }).unwrap();
        println!("done: {} files in {} s", files.len(), t.elapsed().as_secs()); println!("{}", g.config);
    }

    use super::*;
    /// Every owned game's manifest: what a downloader has to handle. Downloads only the manifests.
    #[test] #[ignore] fn real_ubisoft_manifests() {
        let s = crate::ubisoft_account::tests::real_session(); let http = crate::net::UreqHttp::new();
        let mut d = Demux::connect(&s).unwrap(); let mut own = d.open("ownership_service").unwrap();
        for g in crate::ubisoft_account::owned(&mut d, &mut own, &s).unwrap().into_iter().filter(|g| g.is_game()) {
            let a = Addresses::new(s.clone(), g.product);
            let r = a.of(&[format!("manifests/{}.manifest", g.manifest)]).and_then(|u| u[0].clone().ok_or("no address".to_string())).and_then(|u| http.get_bytes(&u, &[], std::time::Duration::from_secs(30)).map_err(|_| "no answer".to_string()))
                .and_then(|(c, b)| if c == 200 { read_manifest(&b) } else { Err(format!("HTTP {c}")) });
            if std::env::var("ZEST_UBI_FACTS").is_ok() { if let Ok(m) = &r {
                let e = crate::sources::ubisoft::parse_entry(g.product, g.uplay, g.config.as_bytes()); println!("== {} {:?} space {:?}", g.product, e.as_ref().map(|e| &e.name), e.as_ref().map(|e| &e.space_id));
                let y = &g.config; if let Some(i) = y.find("start_game:") { for l in y[i..].lines().take(34) { println!("{l}"); } }
                for c in &m.chunks { for f in &c.files { let l = f.path.to_lowercase(); if ["anticheat", "battleye", "dbdata", "aux_r1", "denuvo", "uplay_r", "ubiorbit", "upc_r"].iter().any(|k| l.contains(k)) { println!("   file {}", f.path); } } }
                for r in &m.runs { println!("   run {} {}", r.exe, r.args); } } continue; }
            match r { Err(e) => println!("{:>6} {e}", g.product), Ok(m) => {
                let sum = |f: &dyn Fn(&Slice) -> u64| m.chunks.iter().flat_map(|c| &c.files).flat_map(|f| &f.slices).map(f).sum::<u64>() / 1_000_000;
                println!("{:>6} v{} comp {} {} files {} -> {} MB, langs {:?}, unnamed {}, no sha {}", g.product, m.version, m.compression, m.chunks.iter().map(|c| c.files.len()).sum::<usize>(), sum(&|s| s.packed), sum(&|s| s.size), m.languages.len(),
                    m.chunks.iter().flat_map(|c| &c.files).filter(|f| f.slices.is_empty() && f.size > 0).count(), sum(&|s| if s.sha1.is_none() { 1_000_000 } else { 0 }));
                for c in &m.chunks { println!("         chunk {} opt {} {:?} {:?} {} files", c.id, c.optional, c.language, c.products, c.files.len()); }
                for r in m.runs.iter().take(4) { println!("         run {} {}", r.exe, r.args); } for r in m.registry.iter().take(4) { println!("         reg {} = {:?}{:?} {}", r.key, r.text, r.number, r.language); }
            } }
        }
    }
}
