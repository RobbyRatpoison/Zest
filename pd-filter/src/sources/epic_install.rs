//! Epic Games native download: manifest lookup, the two manifest formats (binary and the older JSON one), chunk files, and writing a game's files from them.
//!
//! Written from the format as Unreal Engine's BuildPatchServices defines it (header, then a zlib-compressed body of four sections: meta, chunk list, file list, custom
//! fields), not from any third-party client's code.
//!
//! How a game is laid out: every file is a list of parts, each part a byte range of one chunk; a chunk is a window of up to 1 MiB that may hold pieces of several small
//! files. Chunks live on Epic's CDN beside the manifest, under `ChunksV4/<group>/<hash>_<guid>.chunk`, each with its own header and usually zlib-compressed.
//! The network is a closure (`Fetch`: url -> bytes), so everything here is tested without Epic.
use ring::digest;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};

pub use super::gog_install::{safe_rel, Fetch};

const MANIFEST_MAGIC: u32 = 0x44BE_C00C;
const CHUNK_MAGIC: u32 = 0xB1FE_3AA2;
/// Decoded chunks kept for files later in the list that use them, at most this many bytes (then the oldest go and are fetched again if needed).
const CHUNK_CACHE_BYTES: usize = 256 << 20;

pub const ASSETS_V2: &str = "https://launcher-public-service-prod06.ol.epicgames.com/launcher/api/public/assets/v2/platform";

pub type Guid = [u32; 4];

/// A chunk's GUID as Epic writes it in file names and JSON manifests: four 8-digit uppercase hex numbers.
pub fn guid_hex(g: &Guid) -> String { format!("{:08X}{:08X}{:08X}{:08X}", g[0], g[1], g[2], g[3]) }
pub fn parse_guid_hex(s: &str) -> Option<Guid> {
    if s.len() != 32 || !s.chars().all(|c| c.is_ascii_hexdigit()) { return None; }
    let p = |i: usize| u32::from_str_radix(&s[i * 8..i * 8 + 8], 16).ok();
    Some([p(0)?, p(1)?, p(2)?, p(3)?])
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChunkInfo { pub guid: Guid, pub hash: u64, pub sha1: [u8; 20], pub group: u8, pub window_size: u32, pub file_size: i64,
    /// Manifests from version 22: the key a chunk is encrypted with; all zero when it is not.
    pub secret: Guid }

#[derive(Debug, Clone, PartialEq)]
pub struct ChunkPart { pub guid: Guid, pub offset: u32, pub size: u32 }

/// File flags: read-only 1, compressed 2, Unix executable 4.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FileEntry { pub filename: String, pub symlink_target: String, pub sha1: [u8; 20], pub flags: u8, pub install_tags: Vec<String>, pub parts: Vec<ChunkPart> }
impl FileEntry {
    pub fn size(&self) -> u64 { self.parts.iter().map(|p| p.size as u64).sum() }
    pub fn executable(&self) -> bool { self.flags & 4 != 0 }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Manifest {
    pub feature_level: u32,
    pub app_name: String,
    pub build_version: String,
    pub launch_exe: String,
    pub launch_command: String,
    pub prereq_ids: Vec<String>,
    pub prereq_name: String,
    pub prereq_path: String,
    pub prereq_args: String,
    pub chunks: HashMap<Guid, ChunkInfo>,
    pub files: Vec<FileEntry>,
    pub custom: HashMap<String, String>,
}
impl Manifest {
    pub fn install_size(&self) -> u64 { self.files.iter().map(|f| f.size()).sum() }
    /// Bytes to download: every chunk any file uses, once, at its stored (usually compressed) size.
    pub fn download_size(&self) -> u64 {
        let mut seen = std::collections::HashSet::new();
        self.files.iter().flat_map(|f| f.parts.iter()).filter(|p| seen.insert(p.guid)).map(|p| self.chunks.get(&p.guid).map_or(0, |c| c.file_size.max(0) as u64)).sum()
    }
    /// The CDN folder chunks are in, by the manifest's feature level.
    pub fn chunk_dir(&self) -> &'static str {
        match self.feature_level { l if l >= 22 => "ChunksV5", l if l >= 15 => "ChunksV4", l if l >= 6 => "ChunksV3", l if l >= 3 => "ChunksV2", _ => "Chunks" }
    }
    /// A chunk's address under `base` (the folder the manifest came from, no trailing slash).
    pub fn chunk_url(&self, base: &str, c: &ChunkInfo) -> String {
        let (base, dir) = (base.trim_end_matches('/'), self.chunk_dir());
        // version 22 writes the hash and GUID as URL-safe base64 of their bytes, under a folder for chunks that are not encrypted (those are refused when reading)
        if self.feature_level >= 22 {
            let guid: Vec<u8> = c.guid.iter().flat_map(|x| x.to_le_bytes()).collect();
            return format!("{base}/{dir}/plain/{:02}/{}_{}.chunk", c.group, base64url(&c.hash.to_le_bytes()), base64url(&guid));
        }
        format!("{base}/{dir}/{:02}/{:016X}_{}.chunk", c.group, c.hash, guid_hex(&c.guid))
    }
}

/// Little-endian reader over a byte slice; every read fails cleanly at the end instead of panicking.
struct Rd<'a> { b: &'a [u8], p: usize }
impl<'a> Rd<'a> {
    fn new(b: &'a [u8]) -> Self { Rd { b, p: 0 } }
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.p.checked_add(n).filter(|e| *e <= self.b.len()).ok_or("The manifest ended too early")?;
        let s = &self.b[self.p..end]; self.p = end; Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> { Ok(self.take(1)?[0]) }
    fn u32(&mut self) -> Result<u32, String> { Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap())) }
    fn i32(&mut self) -> Result<i32, String> { Ok(self.u32()? as i32) }
    fn u64(&mut self) -> Result<u64, String> { Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap())) }
    fn i64(&mut self) -> Result<i64, String> { Ok(self.u64()? as i64) }
    fn guid(&mut self) -> Result<Guid, String> { Ok([self.u32()?, self.u32()?, self.u32()?, self.u32()?]) }
    fn sha(&mut self) -> Result<[u8; 20], String> { Ok(self.take(20)?.try_into().unwrap()) }
    /// Unreal's FString: an int32 length that counts the closing NUL; positive = that many single bytes, negative = that many UTF-16 units, 0 = empty.
    fn fstring(&mut self) -> Result<String, String> {
        let n = self.i32()?;
        if n == 0 { return Ok(String::new()); }
        if n > 0 {
            let raw = self.take(n as usize)?;
            let raw = raw.strip_suffix(&[0]).unwrap_or(raw);
            return Ok(raw.iter().map(|&c| c as char).collect());
        }
        let units = (n as i64).unsigned_abs() as usize;
        let raw = self.take(units.checked_mul(2).ok_or("The manifest has a bad text length")?)?;
        let mut w: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        if w.last() == Some(&0) { w.pop(); }
        Ok(String::from_utf16_lossy(&w))
    }
    fn strings(&mut self) -> Result<Vec<String>, String> {
        let n = self.u32()?;
        if n as usize > self.b.len() { return Err("The manifest has a bad list length".into()); }
        (0..n).map(|_| self.fstring()).collect()
    }
    /// A section's start: its size field (which counts itself) and version. Returns (end offset, version).
    fn section(&mut self) -> Result<(usize, u8), String> {
        let start = self.p;
        let size = self.u32()? as usize;
        let end = start.checked_add(size).filter(|e| *e <= self.b.len() && size >= 5).ok_or("The manifest has a bad section size")?;
        Ok((end, self.u8()?))
    }
    fn count(&mut self) -> Result<usize, String> {
        let n = self.u32()? as usize;
        if n > self.b.len() { return Err("The manifest has a bad count".into()); }
        Ok(n)
    }
}

fn sha1(b: &[u8]) -> [u8; 20] { digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, b).as_ref().try_into().unwrap() }
/// URL-safe base64 without padding.
fn base64url(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for part in b.chunks(3) {
        let n = part.iter().enumerate().fold(0u32, |n, (i, x)| n | (*x as u32) << (16 - 8 * i));
        for i in 0..=part.len() { out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char); }
    }
    out
}
pub fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }

fn inflate(data: &[u8], expect: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(expect.min(64 << 20));
    flate2::read::ZlibDecoder::new(data).read_to_end(&mut out).map_err(|e| format!("Could not unpack Epic data: {e}"))?;
    Ok(out)
}

/// Either manifest format: JSON when the bytes start with `{`, else binary.
pub fn parse_manifest(bytes: &[u8]) -> Result<Manifest, String> {
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') { return parse_json_manifest(bytes); }
    parse_binary_manifest(bytes)
}

pub fn parse_binary_manifest(bytes: &[u8]) -> Result<Manifest, String> {
    let mut r = Rd::new(bytes);
    if r.u32()? != MANIFEST_MAGIC { return Err("This is not an Epic manifest".into()); }
    let header_size = r.u32()? as usize;
    let size_plain = r.u32()? as usize;
    let size_stored = r.u32()? as usize;
    let want_sha = r.sha()?;
    let stored_as = r.u8()?;
    let version = if header_size >= 41 { r.u32()? } else { 0 };
    if stored_as & 2 != 0 { return Err("This Epic manifest is encrypted".into()); }
    let body = bytes.get(header_size..header_size.checked_add(size_stored).ok_or("bad size")?).ok_or("The manifest ended too early")?;
    let body = if stored_as & 1 != 0 { inflate(body, size_plain)? } else { body.to_vec() };
    if body.len() != size_plain { return Err(format!("The manifest unpacked to {} bytes, expected {size_plain}", body.len())); }
    if sha1(&body) != want_sha { return Err("The manifest's checksum does not match".into()); }
    let mut m = Manifest { feature_level: version, ..Default::default() };
    let mut r = Rd::new(&body);

    // meta
    let (end, ver) = r.section()?;
    m.feature_level = r.u32()?;
    let _is_file_data = r.u8()?;
    let _app_id = r.u32()?;
    m.app_name = r.fstring()?;
    m.build_version = r.fstring()?;
    m.launch_exe = r.fstring()?;
    m.launch_command = r.fstring()?;
    m.prereq_ids = r.strings()?;
    m.prereq_name = r.fstring()?;
    m.prereq_path = r.fstring()?;
    m.prereq_args = r.fstring()?;
    let _ = ver;   // later versions add a build id and uninstall action after these; nothing here needs them
    r.p = end;

    // chunk list: one column per field
    let (end, _) = r.section()?;
    let n = r.count()?;
    let mut list: Vec<ChunkInfo> = (0..n).map(|_| ChunkInfo::default()).collect();
    for c in list.iter_mut() { c.guid = r.guid()?; }
    for c in list.iter_mut() { c.hash = r.u64()?; }
    for c in list.iter_mut() { c.sha1 = r.sha()?; }
    for c in list.iter_mut() { c.group = r.u8()?; }
    for c in list.iter_mut() { c.window_size = r.u32()?; }
    for c in list.iter_mut() { c.file_size = r.i64()?; }
    if m.feature_level >= 22 {
        for c in list.iter_mut() { c.secret = r.guid()?; }
        if list.iter().any(|c| c.secret != [0; 4]) { return Err("This game's download is encrypted, which Zest cannot read yet".into()); }
    }
    m.chunks = list.into_iter().map(|c| (c.guid, c)).collect();
    r.p = end;

    // file list, also by column
    let (end, _) = r.section()?;
    let n = r.count()?;
    let mut files: Vec<FileEntry> = (0..n).map(|_| FileEntry::default()).collect();
    for f in files.iter_mut() { f.filename = r.fstring()?; }
    for f in files.iter_mut() { f.symlink_target = r.fstring()?; }
    for f in files.iter_mut() { f.sha1 = r.sha()?; }
    for f in files.iter_mut() { f.flags = r.u8()?; }
    for f in files.iter_mut() { f.install_tags = r.strings()?; }
    for f in files.iter_mut() {
        let parts = r.count()?;
        for _ in 0..parts {
            let start = r.p;
            let size = r.u32()? as usize;
            let part = ChunkPart { guid: r.guid()?, offset: r.u32()?, size: r.u32()? };
            r.p = start.checked_add(size.max(28)).filter(|e| *e <= end).ok_or("The manifest has a bad chunk part")?;
            f.parts.push(part);
        }
    }
    m.files = files;
    r.p = end;

    // custom fields (absent in some old manifests)
    if r.p < body.len() {
        let (end, _) = r.section()?;
        let n = r.count()?;
        let keys: Vec<String> = (0..n).map(|_| r.fstring()).collect::<Result<_, _>>()?;
        let vals: Vec<String> = (0..n).map(|_| r.fstring()).collect::<Result<_, _>>()?;
        m.custom = keys.into_iter().zip(vals).collect();
        let _ = end;
    }
    Ok(m)
}

/// The JSON format writes numbers as "blobs": each byte as three decimal digits, least significant byte first.
pub fn blob_bytes(s: &str) -> Option<Vec<u8>> {
    if s.len() % 3 != 0 || !s.bytes().all(|c| c.is_ascii_digit()) { return None; }
    s.as_bytes().chunks(3).map(|c| std::str::from_utf8(c).ok()?.parse::<u16>().ok().filter(|v| *v <= 255).map(|v| v as u8)).collect()
}
pub fn blob_u64(s: &str) -> Option<u64> {
    let b = blob_bytes(s)?;
    if b.len() > 8 { return None; }
    Some(b.iter().rev().fold(0u64, |acc, x| (acc << 8) | *x as u64))
}

pub fn parse_json_manifest(bytes: &[u8]) -> Result<Manifest, String> {
    let v: Value = serde_json::from_slice(bytes).map_err(|e| format!("The manifest is not valid JSON: {e}"))?;
    let st = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let num = |x: &Value| -> Option<u64> { x.as_str().and_then(blob_u64).or_else(|| x.as_u64()) };
    let mut m = Manifest {
        feature_level: v.get("ManifestFileVersion").and_then(num).unwrap_or(0) as u32,
        app_name: st("AppNameString"), build_version: st("BuildVersionString"), launch_exe: st("LaunchExeString"), launch_command: st("LaunchCommand"),
        prereq_ids: v.get("PrereqIds").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default(),
        prereq_name: st("PrereqName"), prereq_path: st("PrereqPath"), prereq_args: st("PrereqArgs"),
        ..Default::default()
    };
    let map = |k: &str| v.get(k).and_then(|x| x.as_object()).cloned().unwrap_or_default();
    let (hashes, shas, groups, sizes) = (map("ChunkHashList"), map("ChunkShaList"), map("DataGroupList"), map("ChunkFilesizeList"));
    for (g, h) in &hashes {
        let guid = parse_guid_hex(g).ok_or_else(|| format!("The manifest has a bad chunk id {g}"))?;
        let mut c = ChunkInfo { guid, hash: num(h).unwrap_or(0), window_size: 1 << 20, ..Default::default() };
        if let Some(s) = shas.get(g).and_then(|x| x.as_str()) { if s.len() == 40 { for i in 0..20 { c.sha1[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap_or(0); } } }
        c.group = groups.get(g).and_then(num).unwrap_or(0) as u8;
        c.file_size = sizes.get(g).and_then(num).unwrap_or(0) as i64;
        m.chunks.insert(guid, c);
    }
    for f in v.get("FileManifestList").and_then(|x| x.as_array()).into_iter().flatten() {
        let mut e = FileEntry { filename: f.get("Filename").and_then(|x| x.as_str()).unwrap_or("").to_string(), ..Default::default() };
        if let Some(b) = f.get("FileHash").and_then(|x| x.as_str()).and_then(blob_bytes) { if b.len() == 20 { e.sha1.copy_from_slice(&b); } }
        if f.get("bIsUnixExecutable").and_then(|x| x.as_bool()) == Some(true) { e.flags |= 4; }
        if f.get("bIsReadOnly").and_then(|x| x.as_bool()) == Some(true) { e.flags |= 1; }
        e.symlink_target = f.get("SymlinkTarget").and_then(|x| x.as_str()).unwrap_or("").to_string();
        e.install_tags = f.get("InstallTags").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default();
        for p in f.get("FileChunkParts").and_then(|x| x.as_array()).into_iter().flatten() {
            let guid = p.get("Guid").and_then(|x| x.as_str()).and_then(parse_guid_hex).ok_or("The manifest has a chunk part without an id")?;
            e.parts.push(ChunkPart { guid, offset: p.get("Offset").and_then(num).unwrap_or(0) as u32, size: p.get("Size").and_then(num).unwrap_or(0) as u32 });
        }
        m.files.push(e);
    }
    if let Some(o) = v.get("CustomFields").and_then(|x| x.as_object()) { m.custom = o.iter().filter_map(|(k, x)| x.as_str().map(|s| (k.clone(), s.to_string()))).collect(); }
    Ok(m)
}

/// A downloaded chunk file -> its data. Checks the GUID, the size and (when both sides have one) the SHA-1.
pub fn decode_chunk(bytes: &[u8], want: &ChunkInfo) -> Result<Vec<u8>, String> {
    let mut r = Rd::new(bytes);
    if r.u32()? != CHUNK_MAGIC { return Err("Epic sent something that is not a chunk".into()); }
    let version = r.u32()?;
    let header_size = r.u32()? as usize;
    let stored = r.u32()? as usize;
    let guid = r.guid()?;
    let _rolling = r.u64()?;
    let stored_as = r.u8()?;
    let (mut sha, mut hash_type) = ([0u8; 20], 0u8);
    if version >= 2 { sha = r.sha()?; hash_type = r.u8()?; }
    let plain_size = if version >= 3 { Some(r.u32()? as usize) } else { None };
    if guid != want.guid { return Err(format!("Epic sent chunk {} instead of {}", guid_hex(&guid), guid_hex(&want.guid))); }
    if stored_as & 2 != 0 { return Err("An Epic chunk is encrypted".into()); }
    let body = bytes.get(header_size..header_size.checked_add(stored).ok_or("bad size")?).ok_or("An Epic chunk ended too early")?;
    let data = if stored_as & 1 != 0 { inflate(body, plain_size.unwrap_or(want.window_size as usize))? } else { body.to_vec() };
    if let Some(n) = plain_size { if data.len() != n { return Err(format!("An Epic chunk unpacked to {} bytes, expected {n}", data.len())); } }
    // hash type bit 2 = SHA-1 present; the manifest's own copy is checked too when it has one
    let got = sha1(&data);
    if hash_type & 2 != 0 && got != sha { return Err(format!("Epic chunk {} failed its checksum", guid_hex(&guid))); }
    if want.sha1 != [0u8; 20] && got != want.sha1 { return Err(format!("Epic chunk {} does not match the manifest", guid_hex(&guid))); }
    Ok(data)
}

/// Microsoft's Visual C++ runtime (2015-2022, x64): the Epic Games Launcher installs it before a game's first start, and most games (and Epic's own
/// online services library) cannot load without it. A clean Windows does not have it.
pub const VC_REDIST_URL: &str = "https://aka.ms/vs/17/release/vc_redist.x64.exe";
pub const VC_REDIST_ARGS: [&str; 3] = ["/install", "/quiet", "/norestart"];
/// Is the runtime there (its main library in System32)?
pub fn vc_runtime_present(system32: &Path) -> bool { ["vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll"].iter().all(|f| system32.join(f).is_file()) }

/// A PowerShell command that runs `exe` with `args` as administrator and waits, exiting with its exit code. Installers like the Visual C++ runtime need the
/// rights a plain start cannot ask for (Windows refuses with "elevation required"); `-Verb RunAs` shows the usual admin prompt. Every value is single-quoted.
pub fn runas_command(exe: &Path, args: &[String]) -> Vec<String> {
    let q = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let list = if args.is_empty() { String::new() } else { format!(" -ArgumentList {}", args.iter().map(|a| q(a)).collect::<Vec<_>>().join(",")) };
    vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(),
        format!("$p = Start-Process -FilePath {}{} -Verb RunAs -Wait -PassThru; exit $p.ExitCode", q(&exe.to_string_lossy()), list)]
}

/// Which of Epic's builds to try, best first. A Mac takes its own build when the game has one.
pub fn native_platforms(mac: bool) -> Vec<&'static str> { if mac { vec!["Mac", "Windows"] } else { vec!["Windows"] } }

/// The v2 assets address for one game.
pub fn assets_url(platform: &str, namespace: &str, catalog_id: &str, app_name: &str) -> String {
    let e = |s: &str| s.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.~".contains(c) { c.to_string() } else { format!("%{:02X}", c as u32) }).collect::<String>();
    format!("{ASSETS_V2}/{}/namespace/{}/catalogItem/{}/app/{}/label/Live", e(platform), e(namespace), e(catalog_id), e(app_name))
}

#[derive(Debug, Clone, PartialEq)]
pub struct ManifestSource { pub url: String, pub base: String }
#[derive(Debug, Clone, PartialEq)]
pub struct BuildInfo { pub build_version: String, pub sha1: String, pub sources: Vec<ManifestSource> }

/// The assets answer -> the build and where its manifest is (several CDNs; any one will do). `url` carries the signed query, `base` is the folder chunks are under.
pub fn parse_assets(body: &str) -> Result<BuildInfo, String> {
    let v: Value = serde_json::from_str(body).map_err(|_| "Epic's answer about the game's files was not readable")?;
    let el = v.get("elements").and_then(|e| e.get(0)).ok_or("Epic has no download for this game on this platform")?;
    let mut sources = vec![];
    for m in el.get("manifests").and_then(|x| x.as_array()).into_iter().flatten() {
        let Some(uri) = m.get("uri").and_then(|u| u.as_str()).filter(|u| u.starts_with("https://")) else { continue };
        let q: Vec<String> = m.get("queryParams").and_then(|x| x.as_array()).into_iter().flatten()
            .filter_map(|p| Some(format!("{}={}", p.get("name")?.as_str()?, p.get("value")?.as_str()?))).collect();
        let url = if q.is_empty() { uri.to_string() } else { format!("{uri}{}{}", if uri.contains('?') { "&" } else { "?" }, q.join("&")) };
        let path = uri.split('?').next().unwrap_or(uri);
        let base = path.rsplit_once('/').map(|(b, _)| b.to_string()).unwrap_or_default();
        sources.push(ManifestSource { url, base });
    }
    if sources.is_empty() { return Err("Epic gave no download address for this game".into()); }
    Ok(BuildInfo {
        build_version: el.get("buildVersion").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        sha1: el.get("hash").and_then(|x| x.as_str()).unwrap_or("").to_lowercase(),
        sources,
    })
}

/// Fetches and checks the manifest, trying each CDN in turn. Returns it with the base its chunks come from and its bytes (kept beside the game: the next update
/// compares against it to know which files the new build no longer has).
pub fn fetch_manifest(build: &BuildInfo, fetch: Fetch) -> Result<(Manifest, String, Vec<u8>), String> {
    let mut last = String::from("no address");
    for s in &build.sources {
        match fetch(&s.url) {
            Ok(b) => {
                if !build.sha1.is_empty() && hex(&sha1(&b)) != build.sha1 { last = "the manifest did not match its checksum".into(); continue; }
                return parse_manifest(&b).map(|m| (m, s.base.clone(), b));
            }
            Err(e) => last = e,
        }
    }
    Err(format!("Could not download the game's file list: {last}"))
}

/// Moving an installed build to a new one: the files the old build had and the new one does not (removed after the download, and only those: saves and
/// settings a game writes into its folder are never in a manifest, so they stay), and roughly what has to be downloaded (every chunk of a new or changed file, once).
pub fn update_plan(old: &Manifest, new: &Manifest) -> (Vec<String>, u64) {
    let key = |s: &str| s.replace('\\', "/").to_lowercase();
    let new_names: std::collections::HashSet<String> = new.files.iter().map(|f| key(&f.filename)).collect();
    let removed: Vec<String> = old.files.iter().filter(|f| !new_names.contains(&key(&f.filename))).map(|f| f.filename.clone()).collect();
    let old_hash: HashMap<String, [u8; 20]> = old.files.iter().map(|f| (key(&f.filename), f.sha1)).collect();
    let mut seen = std::collections::HashSet::new();
    let bytes = new.files.iter().filter(|f| old_hash.get(&key(&f.filename)) != Some(&f.sha1)).flat_map(|f| f.parts.iter())
        .filter(|p| seen.insert(p.guid)).map(|p| new.chunks.get(&p.guid).map_or(0, |c| c.file_size.max(0) as u64)).sum();
    (removed, bytes)
}

/// `update_plan`'s removals without the files another part of the install (the game, a DLC) has too.
pub fn not_in(files: Vec<String>, others: &[&Manifest]) -> Vec<String> {
    let key = |s: &str| s.replace('\\', "/").to_lowercase();
    let kept: std::collections::HashSet<String> = others.iter().flat_map(|m| m.files.iter()).map(|f| key(&f.filename)).collect();
    files.into_iter().filter(|f| !kept.contains(&key(f))).collect()
}

/// Deletes the listed files from `root` (only plain files inside it), then any folder they leave empty. Returns how many files went.
pub fn remove_files(root: &Path, files: &[String]) -> usize {
    let mut n = 0;
    for f in files {
        let Some(rel) = safe_rel(f) else { continue };
        let p = root.join(&rel);
        if std::fs::symlink_metadata(&p).map_or(false, |m| m.is_file()) && std::fs::remove_file(&p).is_ok() {
            n += 1;
            let mut d = p.parent().map(Path::to_path_buf);
            while let Some(dir) = d { if dir == root || std::fs::remove_dir(&dir).is_err() { break; } d = dir.parent().map(Path::to_path_buf); }
        }
    }
    n
}

/// What `download` did: bytes written, and files that were already there and correct (an install picked up after a quit).
#[derive(Debug, Default, PartialEq)]
pub struct Outcome { pub written: u64, pub already_there: usize, pub symlinks_skipped: usize }

/// Is `path` already this file, byte for byte? (Size first, then SHA-1.)
fn already_written(path: &Path, f: &FileEntry) -> bool {
    match std::fs::metadata(path) { Ok(md) if md.is_file() && md.len() == f.size() => {}, _ => return false }
    let Ok(mut fh) = std::fs::File::open(path) else { return false };
    let mut ctx = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    let mut buf = vec![0u8; 1 << 20];
    loop { match fh.read(&mut buf) { Ok(0) => break, Ok(n) => ctx.update(&buf[..n]), Err(_) => return false } }
    ctx.finish().as_ref() == f.sha1
}

/// A file whose writing was cut off: open at the end of its last whole piece but one, with the checksum so far and how many pieces are there. The checksum at the end proves it all.
fn continue_part(tmp: &Path, f: &FileEntry) -> Option<(std::fs::File, digest::Context, usize)> {
    use std::io::Seek;
    let len = std::fs::metadata(tmp).ok()?.len();
    if f.sha1 == [0u8; 20] { return None; }
    let (mut n, mut at) = (0, 0u64);
    for p in &f.parts { if at + p.size as u64 >= len { break; } at += p.size as u64; n += 1; }
    if n == 0 { return None; }
    let mut fh = std::fs::OpenOptions::new().read(true).write(true).open(tmp).ok()?;
    let mut ctx = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    let (mut buf, mut left) = (vec![0u8; 1 << 20], at);
    while left > 0 { let k = buf.len().min(left as usize); fh.read_exact(&mut buf[..k]).ok()?; ctx.update(&buf[..k]); left -= k as u64; }
    fh.set_len(at).ok()?; fh.seek(std::io::SeekFrom::Start(at)).ok()?;
    Some((fh, ctx, n))
}
/// How much of `m` is in `root` already, unfinished files included.
pub fn on_disk(root: &Path, m: &Manifest) -> u64 {
    m.files.iter().filter_map(|f| { let p = root.join(safe_rel(&f.filename)?); let len = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
        Some(if len(&p) == f.size() { f.size() } else { len(&p.with_file_name(format!("{}.zest-part", p.file_name()?.to_string_lossy()))).min(f.size()) }) }).sum()
}

/// Writes every file of `m` into `root`, fetching chunks from `base`. Files already present and correct are kept, so a second run continues an interrupted one.
/// `progress(done, total)` counts install bytes (files' sizes). Err("Cancelled") on cancel; nothing is cleaned up here.
pub fn download(root: &Path, m: &Manifest, base: &str, fetch: Fetch, cancelled: &dyn Fn() -> bool, progress: &mut dyn FnMut(u64, u64)) -> Result<Outcome, String> {
    use std::io::Write;
    let total = m.install_size();
    let mut out = Outcome::default();
    // how many more times each chunk is needed, so a decoded chunk is dropped after its last use
    let mut refs: HashMap<Guid, usize> = HashMap::new();
    for f in &m.files { for p in &f.parts { *refs.entry(p.guid).or_default() += 1; } }
    let mut cache: HashMap<Guid, Vec<u8>> = HashMap::new();
    let mut order: VecDeque<Guid> = VecDeque::new();
    let mut cached = 0usize;
    let mut done = 0u64;
    for f in &m.files {
        if cancelled() { return Err("Cancelled".into()); }
        let rel = safe_rel(&f.filename).ok_or_else(|| format!("Epic listed a file outside the game folder ({:?}); the install stopped", f.filename))?;
        if !f.symlink_target.is_empty() { out.symlinks_skipped += 1; for p in &f.parts { if let Some(n) = refs.get_mut(&p.guid) { *n -= 1; } } continue; }
        let dest: PathBuf = root.join(&rel);
        if already_written(&dest, f) {
            out.already_there += 1; done += f.size(); progress(done, total);
            for p in &f.parts { if let Some(n) = refs.get_mut(&p.guid) { *n = n.saturating_sub(1); if *n == 0 && cache.remove(&p.guid).map(|d| cached -= d.len()).is_some() { order.retain(|g| *g != p.guid); } } }
            continue;
        }
        if let Some(d) = dest.parent() { std::fs::create_dir_all(d).map_err(|e| format!("Could not make {}: {e}", d.display()))?; }
        // written under a temporary name and renamed when complete and checked, so a half-written file never passes for a finished one
        let tmp = dest.with_file_name(format!("{}.zest-part", dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
        let before = done;
        let mut again = continue_part(&tmp, f);
        loop {
        let resumed = again.is_some();
        let (file, mut ctx, skip) = match again.take() { Some(x) => x, None => (std::fs::File::create(&tmp).map_err(|e| format!("Could not write {rel}: {e}"))?, digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY), 0) };
        let mut fh = std::io::BufWriter::with_capacity(1 << 20, file);
        for p in &f.parts[..skip] {
            done += p.size as u64;
            if let Some(n) = refs.get_mut(&p.guid) { *n = n.saturating_sub(1); if *n == 0 && cache.remove(&p.guid).map(|d| cached -= d.len()).is_some() { order.retain(|g| *g != p.guid); } }
        }
        if skip > 0 { progress(done, total); }
        for p in &f.parts[skip..] {
            if cancelled() { return Err("Cancelled".into()); }
            if !cache.contains_key(&p.guid) {
                let info = m.chunks.get(&p.guid).ok_or_else(|| format!("{rel} needs chunk {} that the manifest does not list", guid_hex(&p.guid)))?;
                let data = fetch(&m.chunk_url(base, info)).and_then(|b| decode_chunk(&b, info)).map_err(|e| format!("Download failed for {rel}: {e}"))?;
                cached += data.len(); order.push_back(p.guid); cache.insert(p.guid, data);
                while cached > CHUNK_CACHE_BYTES && order.len() > 1 { if let Some(old) = order.pop_front() { if old != p.guid { if let Some(d) = cache.remove(&old) { cached -= d.len(); } } else { order.push_back(old); } } }
            }
            let data = &cache[&p.guid];
            let piece = data.get(p.offset as usize..(p.offset as usize).saturating_add(p.size as usize)).ok_or_else(|| format!("Download failed for {rel}: a chunk is shorter than the manifest says"))?;
            ctx.update(piece);
            fh.write_all(piece).map_err(|e| format!("Could not write {rel}: {e}"))?;
            done += piece.len() as u64; out.written += piece.len() as u64; progress(done, total);
            if let Some(n) = refs.get_mut(&p.guid) { *n = n.saturating_sub(1); if *n == 0 { if let Some(d) = cache.remove(&p.guid) { cached -= d.len(); order.retain(|g| *g != p.guid); } } }
        }
        fh.flush().map_err(|e| format!("Could not write {rel}: {e}"))?;
        drop(fh);
        if f.sha1 != [0u8; 20] && ctx.finish().as_ref() != f.sha1 {
            // what was there belonged to another build: this file once more, from its start
            if resumed { done = before; continue; }
            let _ = std::fs::remove_file(&tmp); return Err(format!("{rel} did not match its checksum after downloading")); }
        break;
        }
        std::fs::rename(&tmp, &dest).map_err(|e| format!("Could not write {rel}: {e}"))?;
        #[cfg(unix)] if f.executable() { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)); }
    }
    Ok(out)
}

/// The manifest's launch command as separate arguments: whitespace splits, double quotes group (and are dropped).
pub fn split_command(cmd: &str) -> Vec<String> {
    let (mut out, mut cur, mut quoted, mut have) = (vec![], String::new(), false, false);
    for c in cmd.chars() {
        match c {
            '"' => { quoted = !quoted; have = true; }
            c if c.is_whitespace() && !quoted => { if have || !cur.is_empty() { out.push(std::mem::take(&mut cur)); have = false; } }
            c => cur.push(c),
        }
    }
    if have || !cur.is_empty() { out.push(cur); }
    out
}

/// Does the catalog entry say the game reads an ownership token at start (`customAttributes.OwnershipToken` = "true")?
pub fn needs_ownership_token(catalog_entry: &Value) -> bool {
    catalog_entry.pointer("/customAttributes/OwnershipToken/value").and_then(|v| v.as_str()).map_or(false, |v| v.eq_ignore_ascii_case("true"))
}

/// What a game launched by Epic's own launcher is told: the manifest's launch command, then the login Epic's online services read (an exchange code the game trades for
/// its own session), the app and sandbox, and the ownership token file when the game needs one. `ovt` is the token file's path as the game sees it (a Windows path in Wine).
pub fn launch_args(launch_command: &str, app_name: &str, namespace: &str, account_id: &str, display_name: &str, exchange_code: &str, ovt: Option<&str>) -> Vec<String> {
    let mut a = split_command(launch_command);
    a.extend([
        "-AUTH_LOGIN=unused".to_string(), format!("-AUTH_PASSWORD={exchange_code}"), "-AUTH_TYPE=exchangecode".to_string(),
        format!("-epicapp={app_name}"), "-epicenv=Prod".to_string(), "-EpicPortal".to_string(),
        format!("-epicusername={display_name}"), format!("-epicuserid={account_id}"), "-epiclocale=en".to_string(), format!("-epicsandboxid={namespace}"),
    ]);
    if let Some(p) = ovt { a.push(format!("-epicovt={p}")); }
    a
}

/// The file the manifest says starts the game, inside `install` (None when it would leave the folder or is not there). Letter case is ignored, as on Windows: manifests
/// can name `WheelsOfAurelia.exe` for a file stored as `WheelsofAurelia.exe`.
pub fn launch_exe_path(install: &Path, launch_exe: &str) -> Option<PathBuf> {
    let mut p = install.to_path_buf();
    for part in safe_rel(launch_exe)?.split('/') {
        let exact = p.join(part);
        p = if exact.exists() { exact } else {
            std::fs::read_dir(&p).ok()?.flatten().map(|e| e.file_name()).find(|n| n.to_string_lossy().eq_ignore_ascii_case(part)).map(|n| p.join(n))?
        };
    }
    p.is_file().then_some(p)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Write;

    fn zlib(b: &[u8]) -> Vec<u8> { let mut e = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::default()); e.write_all(b).unwrap(); e.finish().unwrap() }

    /// Writes manifests and chunks the way Epic lays them out, for the tests (and for checking the parser against itself in both directions).
    #[derive(Default)]
    pub struct W(pub Vec<u8>);
    impl W {
        pub fn u8(&mut self, v: u8) -> &mut Self { self.0.push(v); self }
        pub fn u32(&mut self, v: u32) -> &mut Self { self.0.extend_from_slice(&v.to_le_bytes()); self }
        pub fn u64(&mut self, v: u64) -> &mut Self { self.0.extend_from_slice(&v.to_le_bytes()); self }
        pub fn guid(&mut self, g: &Guid) -> &mut Self { for x in g { self.u32(*x); } self }
        pub fn s(&mut self, s: &str) -> &mut Self {
            if s.is_empty() { return self.u32(0); }
            if s.is_ascii() { self.u32(s.len() as u32 + 1); self.0.extend_from_slice(s.as_bytes()); return self.u8(0); }
            let w: Vec<u16> = s.encode_utf16().chain([0]).collect();
            self.u32((-(w.len() as i32)) as u32); for u in w { self.0.extend_from_slice(&u.to_le_bytes()); } self
        }
        pub fn section(&mut self, ver: u8, body: &W) -> &mut Self { self.u32(body.0.len() as u32 + 5).u8(ver); self.0.extend_from_slice(&body.0); self }
    }

    /// A binary manifest for `files` (name, contents, flags), its chunks split at `window` bytes and packed across file boundaries as Epic does. Returns the manifest bytes
    /// and the chunk files by URL path (relative to the base).
    pub fn build(files: &[(&str, &[u8], u8)], window: usize, compress: bool, extra_tags: &[&str]) -> (Vec<u8>, HashMap<String, Vec<u8>>) {
        // one stream of every file's bytes, cut into windows: a chunk can hold the end of one file and the start of the next
        let stream: Vec<u8> = files.iter().flat_map(|f| f.1.iter().copied()).collect();
        let windows: Vec<&[u8]> = if stream.is_empty() { vec![] } else { stream.chunks(window).collect() };
        let guids: Vec<Guid> = (0..windows.len()).map(|i| [0x1000 + i as u32, 0xABCD, 0x42, i as u32 * 7]).collect();
        let mut chunk_files = HashMap::new();
        let infos: Vec<ChunkInfo> = windows.iter().enumerate().map(|(i, w)| {
            let mut c = ChunkInfo { guid: guids[i], hash: 0x1234_5678_9ABC_0000 + i as u64, sha1: sha1(w), group: (i % 100) as u8, window_size: window as u32, file_size: 0, secret: [0; 4] };
            let stored = if compress { zlib(w) } else { w.to_vec() };
            let mut ch = W::default();
            ch.u32(CHUNK_MAGIC).u32(3).u32(66).u32(stored.len() as u32).guid(&c.guid).u64(c.hash).u8(if compress { 1 } else { 0 });
            ch.0.extend_from_slice(&c.sha1); ch.u8(2).u32(w.len() as u32);
            assert_eq!(ch.0.len(), 66);
            ch.0.extend_from_slice(&stored);
            c.file_size = ch.0.len() as i64;
            chunk_files.insert(format!("ChunksV4/{:02}/{:016X}_{}.chunk", c.group, c.hash, guid_hex(&c.guid)), ch.0);
            c
        }).collect();
        // each file's parts: where its bytes fall in the windows
        let mut parts_of = vec![];
        let mut pos = 0usize;
        for f in files {
            let mut parts = vec![]; let (mut at, end) = (pos, pos + f.1.len());
            while at < end { let (w, off) = (at / window, at % window); let n = (window - off).min(end - at); parts.push((guids[w], off as u32, n as u32)); at += n; }
            parts_of.push(parts); pos = end;
        }
        let mut meta = W::default();
        meta.u32(18).u8(0).u32(0).s("TestApp").s("1.0.0-CL-1").s("Bin/Game.exe").s("-flag").u32(1).s("prereq-1").s("Redist").s("Redist/setup.exe").s("/quiet");
        let mut cl = W::default();
        cl.u32(infos.len() as u32);
        for c in &infos { cl.guid(&c.guid); } for c in &infos { cl.u64(c.hash); } for c in &infos { cl.0.extend_from_slice(&c.sha1); }
        for c in &infos { cl.u8(c.group); } for c in &infos { cl.u32(c.window_size); } for c in &infos { cl.u64(c.file_size as u64); }
        let mut fl = W::default();
        fl.u32(files.len() as u32);
        for f in files { fl.s(f.0); } for _ in files { fl.s(""); } for f in files { fl.0.extend_from_slice(&sha1(f.1)); } for f in files { fl.u8(f.2); }
        for (i, _) in files.iter().enumerate() { if i == 0 && !extra_tags.is_empty() { fl.u32(extra_tags.len() as u32); for t in extra_tags { fl.s(t); } } else { fl.u32(0); } }
        for parts in &parts_of { fl.u32(parts.len() as u32); for (g, off, n) in parts { fl.u32(28).guid(g).u32(*off).u32(*n); } }
        fl.0.extend_from_slice(&[9, 9, 9]);   // fields of a newer file-list version this parser does not read: skipped by the section size
        let mut cf = W::default();
        cf.u32(1).s("CloudSaveFolder").s("{AppData}/Test");
        let mut body = W::default();
        body.section(0, &meta).section(2, &cl).section(1, &fl).section(0, &cf);
        let stored = zlib(&body.0);
        let mut out = W::default();
        out.u32(MANIFEST_MAGIC).u32(41).u32(body.0.len() as u32).u32(stored.len() as u32); out.0.extend_from_slice(&sha1(&body.0)); out.u8(1).u32(18);
        out.0.extend_from_slice(&stored);
        (out.0, chunk_files)
    }

    fn files() -> Vec<(&'static str, Vec<u8>, u8)> {
        let big: Vec<u8> = (0..2500u32).map(|i| (i * 31 % 251) as u8).collect();
        vec![("Bin/Game.exe", big, 0), ("Content/a.pak", b"hello world".to_vec(), 0), ("Engine/run.sh", b"#!/bin/sh\necho hi\n".to_vec(), 4), ("Empty.txt", vec![], 0), ("Content/\u{00e9}t\u{00e9}.txt", b"unicode name".to_vec(), 0)]
    }

    #[test] fn a_binary_manifest_reads_back_meta_chunks_files_and_custom_fields() {
        let f = files();
        let refs: Vec<(&str, &[u8], u8)> = f.iter().map(|(n, b, fl)| (*n, b.as_slice(), *fl)).collect();
        let (bytes, chunks) = build(&refs, 1024, true, &["ondemand"]);
        let m = parse_manifest(&bytes).unwrap();
        assert_eq!((m.feature_level, m.app_name.as_str(), m.build_version.as_str(), m.launch_exe.as_str(), m.launch_command.as_str()), (18, "TestApp", "1.0.0-CL-1", "Bin/Game.exe", "-flag"));
        assert_eq!((m.prereq_ids.clone(), m.prereq_path.as_str(), m.prereq_args.as_str()), (vec!["prereq-1".to_string()], "Redist/setup.exe", "/quiet"));
        assert_eq!(m.custom.get("CloudSaveFolder").map(String::as_str), Some("{AppData}/Test"));
        assert_eq!(m.chunks.len(), chunks.len());
        assert_eq!(m.files.len(), 5);
        assert_eq!(m.files[0].size(), 2500); assert_eq!(m.files[0].install_tags, vec!["ondemand"]); assert!(m.files[2].executable() && !m.files[0].executable());
        assert_eq!(m.files[4].filename, "Content/\u{00e9}t\u{00e9}.txt", "UTF-16 names");
        assert_eq!(m.install_size(), 2500 + 11 + 18 + 12);
        assert_eq!(m.download_size(), chunks.values().map(|c| c.len() as u64).sum::<u64>());
        assert_eq!(m.chunk_dir(), "ChunksV4");
        let c = m.chunks.values().find(|c| c.group == 1).unwrap();
        assert_eq!(m.chunk_url("https://cdn/Builds/Org/x/default/", c), format!("https://cdn/Builds/Org/x/default/ChunksV4/01/{:016X}_{}.chunk", c.hash, guid_hex(&c.guid)));
        assert!(chunks.contains_key(m.chunk_url("", c).trim_start_matches('/')));
    }

    #[test] fn version_22_chunks_are_under_their_new_names() {
        let m = Manifest { feature_level: 24, ..Default::default() };
        let c = ChunkInfo { guid: [1, 2, 3, 4], hash: 0x0123_4567_89AB_CDEF, group: 5, ..Default::default() };
        assert_eq!(m.chunk_url("https://cdn/x/", &c), "https://cdn/x/ChunksV5/plain/05/782riWdFIwE_AQAAAAIAAAADAAAABAAAAA.chunk");
    }
    #[test] fn damaged_manifests_are_refused_with_a_reason_and_never_panic() {
        let f = files();
        let refs: Vec<(&str, &[u8], u8)> = f.iter().map(|(n, b, fl)| (*n, b.as_slice(), *fl)).collect();
        let (bytes, _) = build(&refs, 1024, true, &[]);
        assert!(parse_manifest(b"\x00\x01\x02\x03").unwrap_err().contains("not an Epic manifest"));
        // every truncation fails cleanly
        for n in [4, 20, 41, 60, bytes.len() - 1] { assert!(parse_manifest(&bytes[..n]).is_err(), "cut at {n}"); }
        // a flipped byte in the compressed body fails to unpack or fails the checksum
        let mut bad = bytes.clone(); let i = bad.len() - 10; bad[i] ^= 0xFF; assert!(parse_manifest(&bad).is_err());
        let mut enc = bytes.clone(); enc[36] |= 2; assert!(parse_manifest(&enc).unwrap_err().contains("encrypted"));
        // a body that is fine but lies about its counts
        let mut body = W::default(); body.u32(1_000_000).u8(0);
        let mut out = W::default(); out.u32(MANIFEST_MAGIC).u32(41).u32(body.0.len() as u32).u32(body.0.len() as u32); out.0.extend_from_slice(&sha1(&body.0)); out.u8(0).u32(18); out.0.extend_from_slice(&body.0);
        assert!(parse_manifest(&out.0).is_err());
    }

    #[test] fn launch_arguments_carry_the_command_the_login_and_the_token_file() {
        assert_eq!(split_command(r#"-dx11 -ini:Engine:[A]:b=True "-path=C:\My Games" "#), vec!["-dx11", "-ini:Engine:[A]:b=True", "-path=C:\\My Games"]);
        assert!(split_command("  ").is_empty()); assert_eq!(split_command(r#""""#), vec![""]);
        let a = launch_args("-dx11", "Escolar", "ns1", "acc", "Rob", "CODE", Some("C:\\users\\x\\t.ovt"));
        assert_eq!(a[0], "-dx11");
        for want in ["-AUTH_PASSWORD=CODE", "-AUTH_TYPE=exchangecode", "-epicapp=Escolar", "-epicuserid=acc", "-epicusername=Rob", "-epicsandboxid=ns1", "-EpicPortal", "-epicovt=C:\\users\\x\\t.ovt"] {
            assert!(a.iter().any(|x| x == want), "{want} in {a:?}");
        }
        assert!(!launch_args("", "A", "n", "a", "d", "c", None).iter().any(|x| x.starts_with("-epicovt")));
        assert_eq!(native_platforms(true), ["Mac", "Windows"], "a Mac tries the game's Mac build first");
        assert_eq!(native_platforms(false), ["Windows"]);
        let c = runas_command(Path::new(r"C:\Games\It's\setup.exe"), &["/quiet".into(), "/norestart".into()]);
        assert_eq!(c[2], "-Command");
        assert_eq!(c[3], r"$p = Start-Process -FilePath 'C:\Games\It''s\setup.exe' -ArgumentList '/quiet','/norestart' -Verb RunAs -Wait -PassThru; exit $p.ExitCode", "quotes doubled, every value single-quoted");
        assert!(!runas_command(Path::new("a.exe"), &[])[3].contains("ArgumentList"));
        let sys = root("sys32"); std::fs::create_dir_all(&sys).unwrap();
        assert!(!vc_runtime_present(&sys));
        for f in ["vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll"] { std::fs::write(sys.join(f), b"MZ").unwrap(); }
        assert!(vc_runtime_present(&sys));
        let _ = std::fs::remove_dir_all(&sys);
        assert!(needs_ownership_token(&serde_json::json!({"customAttributes": {"OwnershipToken": {"type": "STRING", "value": "true"}}})));
        assert!(!needs_ownership_token(&serde_json::json!({"customAttributes": {"OwnershipToken": {"value": "false"}}})) && !needs_ownership_token(&serde_json::json!({})));
        let d = root("exe"); std::fs::create_dir_all(d.join("Bin")).unwrap(); std::fs::write(d.join("Bin/Game.exe"), b"MZ").unwrap();
        assert_eq!(launch_exe_path(&d, "Bin\\Game.exe"), Some(d.join("Bin/Game.exe")));
        // case is ignored, as on Windows: on a case-sensitive disk the file's own spelling comes back; Windows and macOS disks find it under the manifest's spelling
        let got = launch_exe_path(&d, "bin/GAME.EXE").expect("found whatever the case");
        let norm = |p: &Path| p.to_string_lossy().to_lowercase().replace('\\', "/");
        assert!(got.is_file() && norm(&got) == norm(&d.join("Bin/Game.exe")), "{got:?}");
        assert_eq!(launch_exe_path(&d, "../x.exe"), None); assert_eq!(launch_exe_path(&d, "Missing.exe"), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test] fn json_manifests_use_blobs_for_numbers() {
        assert_eq!(blob_bytes("001002255"), Some(vec![1, 2, 255]));
        assert_eq!(blob_u64("001001000000"), Some(257));
        assert_eq!(blob_bytes("256"), None); assert_eq!(blob_bytes("12"), None);
        let sha: [u8; 20] = sha1(b"abc");
        let blob: String = sha.iter().map(|b| format!("{b:03}")).collect();
        let j = serde_json::json!({
            "ManifestFileVersion": "013000000000", "AppNameString": "Old", "BuildVersionString": "2.0", "LaunchExeString": "Game.exe", "LaunchCommand": "",
            "ChunkHashList": {"0000000A0000000B0000000C0000000D": "001000000000000000000000"},
            "ChunkShaList": {"0000000A0000000B0000000C0000000D": hex(&sha)},
            "DataGroupList": {"0000000A0000000B0000000C0000000D": "007"},
            "ChunkFilesizeList": {"0000000A0000000B0000000C0000000D": "100000000000000000000000"},
            "FileManifestList": [{"Filename": "Game.exe", "FileHash": blob, "bIsUnixExecutable": true, "FileChunkParts": [{"Guid": "0000000A0000000B0000000C0000000D", "Offset": "000000000000", "Size": "003000000000"}]}],
            "CustomFields": {"k": "v"}
        });
        let m = parse_manifest(j.to_string().as_bytes()).unwrap();
        let g = [0xA, 0xB, 0xC, 0xD];
        assert_eq!((m.feature_level, m.app_name.as_str(), m.chunk_dir()), (13, "Old", "ChunksV3"));
        assert_eq!(m.chunks[&g].group, 7); assert_eq!(m.chunks[&g].hash, 1); assert_eq!(m.chunks[&g].file_size, 100); assert_eq!(m.chunks[&g].sha1, sha);
        assert_eq!(m.files[0].sha1, sha); assert!(m.files[0].executable()); assert_eq!(m.files[0].parts, vec![ChunkPart { guid: g, offset: 0, size: 3 }]);
        assert_eq!(m.custom["k"], "v");
        assert_eq!(guid_hex(&g), "0000000A0000000B0000000C0000000D"); assert_eq!(parse_guid_hex("zz"), None);
    }

    #[test] fn the_assets_answer_gives_the_build_and_its_manifest_addresses() {
        let body = r#"{"elements":[{"appName":"Sugar","labelName":"Live-Windows","buildVersion":"1.2-CL-3","hash":"ABCDEF","manifests":[
            {"uri":"https://download.epicgames.com/Builds/Org/o-x/abc/default/Sugar.manifest","queryParams":[{"name":"ak_token","value":"t=1~h=2"}]},
            {"uri":"https://cdn2.example/Builds/Org/o-x/abc/default/Sugar.manifest","queryParams":[]},
            {"uri":"http://insecure/x.manifest"}]}]}"#;
        let b = parse_assets(body).unwrap();
        assert_eq!((b.build_version.as_str(), b.sha1.as_str(), b.sources.len()), ("1.2-CL-3", "abcdef", 2));
        assert_eq!(b.sources[0].url, "https://download.epicgames.com/Builds/Org/o-x/abc/default/Sugar.manifest?ak_token=t=1~h=2");
        assert_eq!(b.sources[0].base, "https://download.epicgames.com/Builds/Org/o-x/abc/default");
        assert_eq!(b.sources[1].url, "https://cdn2.example/Builds/Org/o-x/abc/default/Sugar.manifest");
        assert!(parse_assets(r#"{"elements":[]}"#).is_err() && parse_assets("nope").is_err());
        assert_eq!(assets_url("Windows", "ns", "cat id", "App"), format!("{ASSETS_V2}/Windows/namespace/ns/catalogItem/cat%20id/app/App/label/Live"));
        // the first CDN fails, the second has a manifest that does not match the hash, then a good one
        let f = files(); let refs: Vec<(&str, &[u8], u8)> = f.iter().map(|(n, b, fl)| (*n, b.as_slice(), *fl)).collect();
        let (good, _) = build(&refs, 1024, true, &[]);
        let build3 = BuildInfo { build_version: "x".into(), sha1: hex(&sha1(&good)), sources: vec![
            ManifestSource { url: "https://a/m".into(), base: "https://a".into() }, ManifestSource { url: "https://b/m".into(), base: "https://b".into() }, ManifestSource { url: "https://c/m".into(), base: "https://c".into() }] };
        let fetch = |u: &str| -> Result<Vec<u8>, String> { match u { "https://a/m" => Err("timeout".into()), "https://b/m" => Ok(b"tampered".to_vec()), _ => Ok(good.clone()) } };
        let (m, base, raw) = fetch_manifest(&build3, &fetch).unwrap();
        assert_eq!(raw, good);
        assert_eq!((base.as_str(), m.app_name.as_str()), ("https://c", "TestApp"));
        let only_bad = BuildInfo { sources: build3.sources[..2].to_vec(), ..build3.clone() };
        assert!(fetch_manifest(&only_bad, &fetch).unwrap_err().contains("checksum"));
    }

    #[test] fn an_update_downloads_changed_files_and_removes_only_what_the_old_build_had() {
        let v1: Vec<(&str, Vec<u8>, u8)> = vec![("Game.exe", b"v1 exe".to_vec(), 0), ("Data/old.pak", vec![1u8; 2000], 0), ("Data/same.pak", vec![2u8; 1500], 0)];
        let v2: Vec<(&str, Vec<u8>, u8)> = vec![("Game.exe", b"v2 exe!".to_vec(), 0), ("Data/same.pak", vec![2u8; 1500], 0), ("Data/new/extra.pak", vec![3u8; 900], 0)];
        let refs = |v: &Vec<(&'static str, Vec<u8>, u8)>| -> Vec<(&'static str, Vec<u8>, u8)> { v.clone() };
        let b1: Vec<(&str, &[u8], u8)> = v1.iter().map(|(n, b, f)| (*n, b.as_slice(), *f)).collect();
        let b2: Vec<(&str, &[u8], u8)> = v2.iter().map(|(n, b, f)| (*n, b.as_slice(), *f)).collect();
        let _ = refs;
        let (m1b, c1) = build(&b1, 1024, true, &[]); let (m2b, c2) = build(&b2, 1024, true, &[]);
        let (m1, m2) = (parse_manifest(&m1b).unwrap(), parse_manifest(&m2b).unwrap());
        let dir = root("upd");
        let f1 = |u: &str| -> Result<Vec<u8>, String> { c1.get(u.trim_start_matches("https://cdn/a/")).cloned().ok_or_else(|| "404".to_string()) };
        download(&dir, &m1, "https://cdn/a", &f1, &|| false, &mut |_, _| {}).unwrap();
        std::fs::write(dir.join("Data/save.sav"), b"my save").unwrap();   // the game's own file: not in any manifest
        let (removed, bytes) = update_plan(&m1, &m2);
        assert_eq!(removed, vec!["Data/old.pak".to_string()]);
        assert!(bytes > 0 && bytes < m2.download_size() + 1);
        let f2 = |u: &str| -> Result<Vec<u8>, String> { c2.get(u.trim_start_matches("https://cdn/b/")).cloned().ok_or_else(|| "404".to_string()) };
        let o = download(&dir, &m2, "https://cdn/b", &f2, &|| false, &mut |_, _| {}).unwrap();
        assert_eq!(remove_files(&dir, &removed), 1);
        assert_eq!(o.already_there, 1, "the unchanged file is kept");
        assert_eq!(std::fs::read(dir.join("Game.exe")).unwrap(), b"v2 exe!"); assert_eq!(std::fs::read(dir.join("Data/new/extra.pak")).unwrap(), vec![3u8; 900]);
        assert!(!dir.join("Data/old.pak").exists()); assert_eq!(std::fs::read(dir.join("Data/save.sav")).unwrap(), b"my save");
        assert_eq!(remove_files(&dir, &["../../etc/passwd".to_string(), "Data".to_string(), "Missing.dat".to_string()]), 0, "never outside, never a folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn root(tag: &str) -> PathBuf { let d = std::env::temp_dir().join(format!("zest_epicinst_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); d }

    #[test] fn a_game_is_written_from_its_chunks_and_a_second_run_continues_where_the_first_stopped() {
        for compress in [true, false] {
            let f = files();
            let refs: Vec<(&str, &[u8], u8)> = f.iter().map(|(n, b, fl)| (*n, b.as_slice(), *fl)).collect();
            let (bytes, chunks) = build(&refs, 1024, compress, &[]);
            let m = parse_manifest(&bytes).unwrap();
            let fetched = std::cell::RefCell::new(0usize);
            let fetch = |u: &str| -> Result<Vec<u8>, String> { *fetched.borrow_mut() += 1; chunks.get(u.trim_start_matches("https://cdn/base/")).cloned().ok_or_else(|| format!("404 {u}")) };
            let dir = root(&format!("ok{compress}"));
            let mut seen = vec![];
            let out = download(&dir, &m, "https://cdn/base", &fetch, &|| false, &mut |d, t| seen.push((d, t))).unwrap();
            for (name, data, _) in &f { assert_eq!(&std::fs::read(dir.join(name)).unwrap(), data, "{name}"); }
            assert_eq!(*fetched.borrow(), chunks.len(), "each chunk fetched once although files share them");
            assert_eq!(out.written, m.install_size()); assert_eq!(seen.last(), Some(&(m.install_size(), m.install_size())));
            #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; assert_eq!(std::fs::metadata(dir.join("Engine/run.sh")).unwrap().permissions().mode() & 0o777, 0o755); }
            // run again: everything is there and correct, nothing is fetched
            *fetched.borrow_mut() = 0;
            let again = download(&dir, &m, "https://cdn/base", &fetch, &|| false, &mut |_, _| {}).unwrap();
            assert_eq!((again.written, again.already_there, *fetched.borrow()), (0, 5, 0));
            // a damaged file and a leftover partial file: only the damaged one is fetched again
            std::fs::write(dir.join("Content/a.pak"), b"hello WORLD").unwrap();
            std::fs::write(dir.join("Bin/Game.exe.zest-part"), b"junk").unwrap();
            let fix = download(&dir, &m, "https://cdn/base", &fetch, &|| false, &mut |_, _| {}).unwrap();
            assert_eq!((fix.written, fix.already_there), (11, 4));
            assert_eq!(std::fs::read(dir.join("Content/a.pak")).unwrap(), b"hello world");
            // a big file cut off in the middle goes on from there; one whose start is another build's is written again
            let (big, data, _) = f.iter().max_by_key(|x| x.1.len()).unwrap(); let part = dir.join(format!("{big}.zest-part"));
            assert!(data.len() > 2100);
            for (start, all) in [(data[..2100].to_vec(), false), (vec![9u8; 2100], true)] {
                std::fs::remove_file(dir.join(big)).unwrap(); std::fs::write(&part, &start).unwrap();
                assert_eq!(on_disk(&dir, &m), m.install_size() - data.len() as u64 + 2100);
                let o = download(&dir, &m, "https://cdn/base", &fetch, &|| false, &mut |_, _| {}).unwrap();
                assert_eq!(&std::fs::read(dir.join(big)).unwrap(), data); assert!(!part.exists()); assert_eq!(o.written >= data.len() as u64, all, "{}", o.written);
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test] fn bad_chunks_paths_and_cancel_stop_the_install_without_a_finished_looking_file() {
        let f = files();
        let refs: Vec<(&str, &[u8], u8)> = f.iter().map(|(n, b, fl)| (*n, b.as_slice(), *fl)).collect();
        let (bytes, chunks) = build(&refs, 1024, true, &[]);
        let m = parse_manifest(&bytes).unwrap();
        let get = |u: &str| chunks.get(u.trim_start_matches("https://cdn/base/")).cloned();
        let dir = root("bad");
        // a chunk whose data was altered fails its checksum
        let tampered = |u: &str| -> Result<Vec<u8>, String> { let mut b = get(u).ok_or("404")?; let n = b.len(); b[n - 1] ^= 1; Ok(b) };
        let e = download(&dir, &m, "https://cdn/base", &tampered, &|| false, &mut |_, _| {}).unwrap_err();
        assert!(e.contains("Download failed for Bin/Game.exe"), "{e}");
        assert!(!dir.join("Bin/Game.exe").exists(), "only the .zest-part file exists after a failure");
        // a chunk that is someone else's
        let swapped = |u: &str| -> Result<Vec<u8>, String> { let other = chunks.iter().find(|(k, _)| !u.ends_with(k.as_str())).unwrap().1.clone(); Ok(other) };
        assert!(download(&dir, &m, "https://cdn/base", &swapped, &|| false, &mut |_, _| {}).unwrap_err().contains("instead of"));
        let ok = |u: &str| -> Result<Vec<u8>, String> { get(u).ok_or_else(|| "404".to_string()) };
        assert_eq!(download(&dir, &m, "https://cdn/base", &ok, &|| true, &mut |_, _| {}).unwrap_err(), "Cancelled");
        let mut evil = m.clone(); evil.files[0].filename = "../../evil.exe".into();
        assert!(download(&dir, &evil, "https://cdn/base", &ok, &|| false, &mut |_, _| {}).unwrap_err().contains("outside the game folder"));
        let mut wrong = m.clone(); wrong.files[1].sha1 = [7; 20];
        assert!(download(&dir, &wrong, "https://cdn/base", &ok, &|| false, &mut |_, _| {}).unwrap_err().contains("did not match its checksum"));
        assert!(!dir.join("Content/a.pak").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
