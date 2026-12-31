//! Starts an EA game that Zest downloaded (`ea_install.rs`), without the EA App. Runs as a process of its own (`zest --ea-play`), which stays until the game ends, so the game keeps
//! its answers when Zest is closed. It does what the EA App does for a game:
//! - the licence: asked from EA once with the account's token and a hash of what the prefix says about this PC, and saved where the game looks. The hash is EA's own scheme and must be
//!   exactly what the game computes, or the game throws the licence away (then the next start asks for a new one). Which parts go in depends on the game's `Activation.dll`.
//! - the environment the EA App would pass, with a launch token and a one-time code;
//! - the local "LSX" service games talk to: who is signed in, one-time codes for a game's own servers, Denuvo's token.
//! No token, code, licence or detail of the PC is ever logged. Checked in December 2026 with games from activation 4.6 to 5.2, one of them in an online match.
use super::ea_app::{APP_CLIENT, AUTH_URL, UA};
use super::ea_install::{bat_quote, command, place_stub, read_marker, run_batch, win_path, Marker, LAUNCHER_WIN};
use super::ea_manifest::case_insensitive_join;
use crate::net::{enc, log, Http};
use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyInit, KeyIvInit};
use ring::digest;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const LICENSES: &str = "https://proxy.novafusion.ea.com/licenses";
/// The key EA's activation library itself uses for the licence files.
const LICENCE_KEY: [u8; 16] = [65, 50, 114, 45, 208, 130, 239, 176, 220, 100, 87, 197, 118, 104, 202, 9];
/// The first key of the local service, before the game and the service agree on one.
const FIRST_KEY: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
const LSX_PORT: u16 = 3216;

/// What the process is told, in the environment (not its arguments, which others can read).
#[derive(Clone, Default)]
pub struct Order { pub dir: String, pub prefix: String, pub token: String, pub pid: String, pub name: String, /// Zest's data folder and database, to renew the sign-in after a long session.
    pub config: String, pub db: String, /// The game's cloud saves, if it has them.
    pub saves: Option<crate::ea_cloud::Spec>, /// Its achievements, if it has them.
    pub achievements: Option<crate::ea_achievements::Whose> }
pub const ORDER_VAR: &str = "ZEST_EA_PLAY";
impl Order {
    pub fn to_text(&self) -> String { serde_json::json!({"dir": self.dir, "prefix": self.prefix, "token": self.token, "pid": self.pid, "name": self.name, "config": self.config, "db": self.db, "saves": self.saves.as_ref().map(|s| s.to_json()), "achievements": self.achievements.as_ref().map(|a| a.to_json())}).to_string() }
    pub fn from_text(t: &str) -> Option<Order> {
        let v: serde_json::Value = serde_json::from_str(t).ok()?; let s = |k: &str| v[k].as_str().map(String::from);
        Some(Order { dir: s("dir")?, prefix: s("prefix")?, token: s("token")?, pid: s("pid")?, name: s("name")?, config: s("config").unwrap_or_default(), db: s("db").unwrap_or_default(), saves: crate::ea_cloud::Spec::from_json(&v["saves"]), achievements: crate::ea_achievements::Whose::from_json(&v["achievements"]) })
    }
}

fn hex(b: &[u8]) -> String { super::epic_install::hex(b) }
fn unhex(s: &str) -> Option<Vec<u8>> { if s.len() % 2 != 0 || !s.is_ascii() { return None; } (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect() }
fn random_hex(n: usize) -> String { super::amazon_games::random(n).map(|b| hex(&b)).unwrap_or_default() }
fn ecb_enc(key: &[u8; 16], b: &[u8]) -> Vec<u8> { b.chunks(16).map(|c| c.to_vec()).chain((b.len() % 16 == 0).then(Vec::new)).flat_map(|mut c| {
    let pad = 16 - c.len(); c.resize(16, pad as u8); let mut g = *aes::Block::from_slice(&c); aes::cipher::BlockEncrypt::encrypt_block(&aes::Aes128::new(key.into()), &mut g); g.to_vec() }).collect() }
fn ecb_dec(key: &[u8; 16], b: &[u8]) -> Option<Vec<u8>> {
    if b.is_empty() || b.len() % 16 != 0 { return None; }
    let c = aes::Aes128::new(key.into());
    let mut o: Vec<u8> = b.chunks(16).flat_map(|x| { let mut g = *aes::Block::from_slice(x); aes::cipher::BlockDecrypt::decrypt_block(&c, &mut g); g.to_vec() }).collect();
    let pad = *o.last()? as usize; if pad == 0 || pad > 16 { return None; } o.truncate(o.len() - pad); Some(o)
}
fn cbc_enc(b: &[u8]) -> Vec<u8> {
    let mut o = b.to_vec(); o.resize(b.len() + 16, 0);
    let n = cbc::Encryptor::<aes::Aes128>::new(&LICENCE_KEY.into(), &[0u8; 16].into()).encrypt_padded_mut::<Pkcs7>(&mut o, b.len()).map(|x| x.len()).unwrap_or(0);
    o.truncate(n); o
}
fn cbc_dec(b: &[u8]) -> Option<Vec<u8>> { cbc::Decryptor::<aes::Aes128>::new(&LICENCE_KEY.into(), &[0u8; 16].into()).decrypt_padded_mut::<Pkcs7>(&mut b.to_vec()).ok().map(|x| x.to_vec()) }

// ---------------------------------------------------------------- the PC's hash

/// The game's activation library: its version, and whether it is the older kind that keeps the signature as text.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Activation { pub version: [u16; 3], pub text_signature: bool }
pub fn activation(dir: &Path, exe: &Path) -> Option<Activation> {
    // beside the program first (a download can hold several games, each with its own)
    [exe.parent().unwrap_or(dir), dir].iter().find_map(|d| {
        let core = case_insensitive_join(d, "Core");
        ["Activation.dll", "Activation64.dll", "awc.dll"].iter().find_map(|n| {
            let b = std::fs::read(case_insensitive_join(&core, n)).ok()?;
            // the version block every Windows program carries (VS_FIXEDFILEINFO)
            let i = b.windows(4).position(|w| w == [0xBD, 0x04, 0xEF, 0xFE])?;
            let at = |o: usize| b.get(i + o..i + o + 2).map(|x| u16::from_le_bytes([x[0], x[1]]));
            Some(Activation { version: [at(10)?, at(8)?, at(14)?], text_signature: case_insensitive_join(&core, "Activation.exe").is_file() })
        })
    })
}
/// Which scheme a version uses: 1 = no processor, graphics or disk; 2 to 4 add them, in different forms.
fn scheme(v: [u16; 3]) -> u8 { match v { [a, ..] if a >= 5 => 4, [4, b, _] if b > 7 => 3, [4, 7, c] if c >= 6 => 3, [4, 7, _] => 2, _ => 1 } }

/// What goes into the hash, as Windows programs in the prefix read it.
#[derive(Clone, Default, PartialEq)]
pub struct Pc { pub board: String, pub board_serial: String, pub bios: String, pub bios_serial: String, pub os_date: String, pub os_serial: String, pub gpu: String, pub volume: String, pub host: String,
    pub vendor: String, pub brand: String, /// CPUID leaf 1.
    pub eax: u32, pub ecx: u32, pub edx: u32 }
pub fn machine_hash(p: &Pc, version: [u16; 3]) -> Option<String> {
    let none = |s: &str| if s.is_empty() { "None".to_string() } else { s.to_string() };
    let k = scheme(version);
    let short = p.gpu.rsplit_once('\\').map_or(p.gpu.as_str(), |x| x.0).to_string();
    let mut f = vec![p.board.clone(), none(&p.board_serial)];
    if k == 1 { f.push(p.host.clone()); }
    f.extend([p.bios.clone(), none(&p.bios_serial)]);
    if k <= 2 { f.extend([p.os_date.clone(), p.os_serial.clone()]); }
    if k >= 2 { // real Windows: EA's library writes the volume's number in capitals (checked against the licenses Dungeon Keeper fetched for itself, 2026-12-29); what matches under Wine stays
        let volume = if cfg!(windows) { p.volume.to_uppercase() } else { p.volume.to_lowercase() };
        f.extend([volume, if k == 4 { p.gpu.clone() } else { short }, p.vendor.clone()]); }
    match k { 4 => f.push(format!("{:08X}{:08X}", p.edx, p.eax)), 2 | 3 => f.extend([format!("{:08x}", p.edx), format!("{:08x}", p.ecx)]), _ => {} }
    if k >= 2 { f.push(p.brand.clone()); }
    if f.iter().any(|x| x.is_empty()) { return None; }
    let d = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, latin1(&format!("{};", f.join(";"))).as_slice());
    // the older libraries print each byte without its leading zero
    Some(if k == 4 { hex(d.as_ref()) } else { d.as_ref().iter().map(|b| format!("{b:x}")).collect() })
}
fn latin1(s: &str) -> Vec<u8> { s.chars().map(|c| u8::try_from(c as u32).unwrap_or(b'?')).collect() }

/// `zest --ea-cpu`: what an Intel program sees of the processor, for the Apple Silicon half of Zest (below).
pub const CPU_ARG: &str = "--ea-cpu";
pub fn cpu_text() -> Option<String> { let mut p = Pc::default(); cpu(&mut p).then(|| serde_json::json!([p.vendor, p.brand, p.eax, p.ecx, p.edx]).to_string()) }
#[cfg_attr(not(all(target_os = "macos", target_arch = "aarch64")), allow(dead_code))]
fn cpu_from_text(t: &str, p: &mut Pc) -> bool {
    let Ok((vendor, brand, eax, ecx, edx)) = serde_json::from_str::<(String, String, u32, u32, u32)>(t.trim()) else { return false };
    (p.vendor, p.brand, p.eax, p.ecx, p.edx) = (vendor, brand, eax, ecx, edx);
    true
}
/// On Apple Silicon the game runs through Rosetta and sees the Intel processor Rosetta shows. The Intel half of Zest's own program, started the same way, sees the same one.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn cpu(p: &mut Pc) -> bool {
    let Ok(me) = std::env::current_exe() else { return false };
    std::process::Command::new("arch").arg("-x86_64").arg(me).arg(CPU_ARG).output().is_ok_and(|o| cpu_from_text(&String::from_utf8_lossy(&o.stdout), p))
}
#[cfg(target_arch = "x86_64")]
fn cpu(p: &mut Pc) -> bool {
    use std::arch::x86_64::__cpuid;
    #[allow(unused_unsafe)] let id = |l: u32| unsafe { __cpuid(l) };
    let text = |regs: &[u32]| { let b: Vec<u8> = regs.iter().flat_map(|r| r.to_le_bytes()).collect(); b.iter().take_while(|c| **c != 0).map(|c| *c as char).collect::<String>() };
    let (a, b) = (id(0), id(1));
    p.vendor = text(&[a.ebx, a.edx, a.ecx]);
    p.brand = text(&(0x8000_0002u32..=0x8000_0004).flat_map(|l| { let r = id(l); [r.eax, r.ebx, r.ecx, r.edx] }).collect::<Vec<_>>());
    (p.eax, p.ecx, p.edx) = (b.eax, b.ecx, b.edx);
    true
}
#[cfg(not(any(target_arch = "x86_64", all(target_os = "macos", target_arch = "aarch64"))))]
fn cpu(_: &mut Pc) -> bool { false }

/// `wmic ... get X` prints the name of X and then the value, in UTF-16.
fn wmic_value(b: &[u8]) -> String {
    let t = if b.starts_with(&[0xFF, 0xFE]) || b.get(1) == Some(&0) { String::from_utf16_lossy(&b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()).trim_start_matches('\u{feff}').to_string() } else { String::from_utf8_lossy(b).into_owned() };
    t.split(['\r', '\n']).map(str::trim).filter(|l| !l.is_empty()).nth(1).unwrap_or("").to_string()
}
fn volume_serial(t: &str) -> String {
    t.split_whitespace().rev().find(|w| w.len() == 9 && w.as_bytes()[4] == b'-' && w.chars().filter(|c| c.is_ascii_hexdigit()).count() == 8).map(|w| w.replace('-', "")).unwrap_or_default()
}
/// Asks the prefix what the game will see. The answers are files in the prefix for a moment, deleted as soon as they are read.
fn read_pc(prefix: &Path) -> Result<Pc, String> {
    let mut p = Pc::default();
    if !cpu(&mut p) { return Err(if cfg!(target_os = "macos") { "Zest could not read what EA's license needs to know about this Mac" } else { "EA games can only be started on a PC with an Intel or AMD processor" }.into()); }
    let dir = prefix.join("zest"); let q = [("board", "BaseBoard", "Manufacturer"), ("board_serial", "BaseBoard", "SerialNumber"), ("bios", "BIOS", "Manufacturer"), ("bios_serial", "BIOS", "SerialNumber"),
        ("os_date", "OperatingSystem", "InstallDate"), ("os_serial", "OperatingSystem", "SerialNumber"), ("gpu", "VideoController", "PNPDeviceID")];
    let file = |n: &str| dir.join(format!("{n}.txt")); let out = |n: &str| bat_quote(&win_path(&file(n)));
    let mut lines: Vec<String> = q.iter().map(|(n, c, v)| format!("wmic path Win32_{c} get {v} > \"{}\"", out(n))).collect();
    lines.extend([format!("vol C: > \"{}\"", out("volume")), format!("hostname > \"{}\"", out("host"))]);
    let r = run_batch(prefix, &lines, Duration::from_secs(120));
    let take = |n: &str| { let b = std::fs::read(file(n)).unwrap_or_default(); let _ = std::fs::remove_file(file(n)); b };
    let mut v = q.iter().map(|(n, ..)| wmic_value(&take(n))).collect::<Vec<_>>().into_iter();
    [&mut p.board, &mut p.board_serial, &mut p.bios, &mut p.bios_serial, &mut p.os_date, &mut p.os_serial, &mut p.gpu].into_iter().for_each(|f| *f = v.next().unwrap_or_default());
    if p.gpu.is_empty() { p.gpu = "None".into(); }
    p.volume = volume_serial(&String::from_utf8_lossy(&take("volume")));
    p.host = String::from_utf8_lossy(&take("host")).lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string();
    r.map(|_| p)
}

// ---------------------------------------------------------------- the licence

pub(super) fn licence_dir(prefix: &Path) -> PathBuf {
    let drive = if cfg!(windows) { PathBuf::from("C:\\") } else { crate::wine::c_drive(prefix) };
    drive.join("ProgramData").join("Electronic Arts").join("EA Services").join("License")
}
/// Windows: whether a program from this folder is running. Windows is asked directly: this is called every few seconds while a game runs, and a
/// program started for it (PowerShell, until 2026-12) made the busy cursor flicker over the game.
pub(crate) fn running_under(dir: &Path) -> bool {
    let dir = dir.to_string_lossy();
    program_paths().iter().any(|p| is_under(p, &dir))
}
fn is_under(program: &str, dir: &str) -> bool {
    let plain = |s: &str| s.replace('/', "\\").to_lowercase();
    plain(program).starts_with(&format!("{}\\", plain(dir).trim_end_matches('\\')))
}
/// The program files of the running processes that may be asked about.
#[cfg(windows)]
fn program_paths() -> Vec<String> {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn K32EnumProcesses(ids: *mut u32, bytes: u32, used: *mut u32) -> i32;
        fn OpenProcess(access: u32, inherit: i32, id: u32) -> *mut c_void;
        fn QueryFullProcessImageNameW(process: *mut c_void, flags: u32, name: *mut u16, len: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    const QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    let (mut ids, mut used) = (vec![0u32; 8192], 0u32);
    // SAFETY: the list's own size is passed in bytes
    if unsafe { K32EnumProcesses(ids.as_mut_ptr(), (ids.len() * 4) as u32, &mut used) } == 0 { return Vec::new(); }
    ids.truncate(used as usize / 4);
    ids.into_iter().filter_map(|id| {
        // SAFETY: a handle that was opened is closed; the buffer's length goes with it
        unsafe {
            let p = OpenProcess(QUERY_LIMITED_INFORMATION, 0, id);
            if p.is_null() { return None; }
            let (mut name, mut len) = ([0u16; 1024], 1024u32);
            let ok = QueryFullProcessImageNameW(p, 0, name.as_mut_ptr(), &mut len);
            CloseHandle(p);
            (ok != 0).then(|| String::from_utf16_lossy(&name[..len as usize]))
        }
    }).collect()
}
#[cfg(not(windows))]
fn program_paths() -> Vec<String> { Vec::new() }
/// Windows: the stand-in launcher beside the game, the game itself with what the EA App would pass, and a wait until nothing from its folder runs.
#[cfg(windows)]
fn play_windows(dir: &Path, exe: &Path, args: &str, env: &[(String, String)]) -> Result<Option<i32>, String> {
    use std::os::windows::process::CommandExt;
    let mut stub = std::process::Command::new(LAUNCHER_WIN).spawn().map_err(|e| format!("Could not start the stand-in launcher: {e}"))?;
    let r = std::process::Command::new(exe).raw_arg(args).current_dir(exe.parent().unwrap_or(dir)).envs(env.iter().cloned())
        // EA's setup marks some games "run as administrator" (Dungeon Keeper), which a plain start refuses (error 740); one in the user's folder needs no such right
        .env("__COMPAT_LAYER", "RunAsInvoker").spawn().and_then(|mut c| c.wait()).map_err(|e| format!("Could not start the game: {e}"));
    // the first program can hand over to another and end
    std::thread::sleep(Duration::from_secs(5));
    while running_under(dir) { std::thread::sleep(Duration::from_secs(5)); }
    let _ = stub.kill(); let _ = stub.wait();
    r.map(|st| st.code())
}
#[cfg(not(windows))]
fn play_windows(_: &Path, _: &Path, _: &str, _: &[(String, String)]) -> Result<Option<i32>, String> { Err("only on Windows".into()) }
fn xml_field(doc: &str, name: &str) -> String {
    roxmltree::Document::parse(doc).ok().and_then(|d| d.descendants().find(|n| n.is_element() && n.tag_name().name() == name).and_then(|n| n.text()).map(String::from)).unwrap_or_default()
}
/// EA's answer to a licence request: the licence as text and its signature. `extra` = a Denuvo ticket.
fn ask_licence(http: &dyn Http, token: &str, content: &str, hash: &str, extra: &[(&str, &str)]) -> Result<(String, String), String> {
    let mut url = format!("{LICENSES}?contentId={}&machineHash={hash}&nonce={}&ea_eadmtoken={}", enc(content), random_hex(4), enc(token));
    for (k, v) in extra { url.push_str(&format!("&{k}={}", enc(v))); }
    let h = [("X-Requester-Id", "Origin Online Activation"), ("User-Agent", "EACTransaction")];
    let r = http.get_bytes_raw(&url, &h, Duration::from_secs(30)).map_err(|e| format!("Could not reach EA for the game's license: {e}"))?;
    if r.0 != 200 { return Err(if r.0 == 401 || r.0 == 403 { "EA refused this game's license. Check that the connected EA account owns it.".into() } else { format!("EA did not give a license for this game (HTTP {})", r.0) }); }
    let text = cbc_dec(&r.2).and_then(|b| String::from_utf8(b).ok()).ok_or("EA's license could not be read")?;
    let sig = r.1.iter().find(|(k, _)| k.eq_ignore_ascii_case("x-signature")).map(|(_, v)| v.clone()).ok_or("EA's license came without its signature")?;
    Ok((text, sig))
}
/// The licence file as the game expects it: the signature in a 65-byte slot, then the licence, encrypted.
fn licence_file(text: &str, signature: &str, text_signature: bool) -> Option<Vec<u8>> {
    let mut out = if text_signature { signature.as_bytes().to_vec() } else { b64(signature)? };
    if out.len() > 65 { return None; }
    out.resize(65, 0);
    out.extend(cbc_enc(text.replace("<GameToken/>", "").replace("<GameToken />", "").replace("<GameToken></GameToken>", "").as_bytes()));
    Some(out)
}
fn b64(s: &str) -> Option<Vec<u8>> {
    let (mut n, mut bits, mut out) = (0u32, 0, vec![]);
    for c in s.trim().trim_end_matches('=').bytes() {
        let v = match c { b'A'..=b'Z' => c - b'A', b'a'..=b'z' => c - b'a' + 26, b'0'..=b'9' => c - b'0' + 52, b'+' | b'-' => 62, b'/' | b'_' => 63, _ => return None };
        n = n << 6 | v as u32; bits += 6;
        if bits >= 8 { bits -= 8; out.push((n >> bits) as u8); }
    }
    Some(out)
}

// ---------------------------------------------------------------- tokens for the game

/// A value EA puts in the address it redirects to: a one-time `code` or an `access_token` for `client`.
pub(super) fn mint(http: &dyn Http, token: &str, client: &str, kind: &str, more: &[(&str, &str)]) -> Option<String> {
    let mut url = format!("{AUTH_URL}?client_id={}&response_type={kind}&locale=en_US&access_token={}&nonce={}", enc(client), enc(token), u32::from_str_radix(&random_hex(4), 16).unwrap_or(1) >> 2);
    for (k, v) in more { url.push_str(&format!("&{k}={}", enc(v))); }
    let r = http.get_raw(&url, &[("User-Agent", UA)], Duration::from_secs(20)).ok()?;
    let v = r.header_all("location").first().and_then(|l| super::ea_app::redirect_value(l, if kind == "token" { "access_token" } else { "code" }));
    if v.is_none() { log(&format!("EA play: no {kind} for {client} (HTTP {})", r.status)); }
    v
}
pub(super) const LAUNCH_SCOPES: &str = "basic.commerce.cartv2 service.atom dp.client.default signin social_recommendation_user basic.optin.write basic.commerce.cartv2.write basic.billing external.social_information_ups_admin";

/// EA's "released to play" check: the day as a number, in EA's own mix.
fn day_code(year: u32, month: u32, day: u32) -> u32 { let t = 104_729u32.wrapping_mul(year) ^ month.wrapping_mul(224_737) ^ day.wrapping_mul(350_377); t ^ (t << 16) ^ (t >> 16) }
fn today() -> (u32, u32, u32) {
    let z = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64 / 86_400).unwrap_or(0) + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((yoe + era * 400 + i64::from(m <= 2)) as u32, m as u32, (doy - (153 * mp + 2) / 5 + 1) as u32)
}

// ---------------------------------------------------------------- the local service

/// What the service needs to answer a game.
struct Desk { http: Arc<dyn Http>, token: String, launch_token: String, pid: String, name: String, game: Marker, hash: Box<dyn Fn() -> Option<String> + Send + Sync>, game_token: Mutex<Option<String>>, achievements: Option<Arc<crate::ea_achievements::Achievements>> }

fn esc(s: &str) -> String { s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#x27;") }
fn tag(name: &str, body: Option<&str>, a: &[(&str, &str)]) -> String {
    let at: String = a.iter().map(|(k, v)| format!(" {k}=\"{}\"", esc(v))).collect();
    match body { Some(b) => format!("<{name}{at}>{b}</{name}>"), None => format!("<{name}{at}/>") }
}
/// An achievement as the EA App tells games.
fn achievement(i: &crate::ea_achievements::Item, image: &str) -> String { tag("Achievement", None, &[("Id", &i.id), ("Name", &i.name), ("Progress", &i.progress.to_string()), ("Total", &i.total.to_string()), ("Count", &i.count.to_string()), ("Description", &i.text), ("HowTo", &i.how), ("ImageId", image), ("GrantDate", crate::ubisoft_cloud::iso(i.when).trim_end_matches('Z')), ("Expiration", "0000-00-00T00:00:00")]) }
/// The key both sides switch to after the challenge, from two characters of the answer (Windows' `rand()` seeded with them).
fn session_key(seed: u32) -> [u8; 16] {
    if seed == 0 { return FIRST_KEY; }
    let mut s = 7u32; let mut next = || { s = s.wrapping_mul(214_013).wrapping_add(2_531_011); (s >> 16) & 0xffff };
    let first = next();
    let mut s = first.wrapping_add(seed); let mut next = || { s = s.wrapping_mul(214_013).wrapping_add(2_531_011); (s >> 16) & 0xffff };
    std::array::from_fn(|_| next() as u8)
}

impl Desk {
    /// The answer to one request, and the key to use after it when the request settles one.
    fn answer(&self, m: &roxmltree::Node) -> (String, Option<[u8; 16]>) {
        let a = |k: &str| m.attribute(k).unwrap_or("");
        let n = m.tag_name().name();
        let ok = |x: String| (x, None);
        match n {
            "ChallengeResponse" => {
                let r = hex(&ecb_enc(&FIRST_KEY, a("key").as_bytes())); let b = r.as_bytes();
                let seed = if a("version") == "3" { (b[0] as u32) << 8 | b[1] as u32 } else { 0 };
                (tag("ChallengeAccepted", None, &[("response", &r)]), Some(session_key(seed)))
            }
            "GetProfile" => ok(tag("GetProfileResponse", None, &[("Persona", &self.name), ("SubscriberLevel", "0"), ("CommerceCurrency", "USD"), ("IsTrialSubscriber", "false"), ("Country", "US"), ("UserId", &self.pid),
                ("GeoCountry", "US"), ("AvatarId", ""), ("IsSubscriber", "false"), ("IsSteamSubscriber", "false"), ("PersonaId", &self.pid), ("IsUnderAge", "false"), ("UserIndex", "0")])),
            "GetSetting" => ok(tag("GetSettingResponse", None, &[("Setting", match a("SettingId") { "ENVIRONMENT" => "production", "LANGUAGE" => "en_US", _ => "false" })])),
            "GetGameInfo" => ok(tag("GetGameInfoResponse", None, &[("GameInfo", match a("GameInfoId") { "FREETRIAL" => "false", "LANGUAGES" | "INSTALLED_LANGUAGE" => "en_US", "INSTALLED_VERSION" | "AVAILABLE_VERSION" => &self.game.version, _ => "" })])),
            "GetConfig" => ok(tag("GetConfigResponse", Some(&["SDK", "PROFILE", "UTILITY", "CONTENT", "PERMISSION"].map(|f| tag("Service", None, &[("Name", "EbisuSDK"), ("Facility", f)])).concat()), &[])),
            "GetInternetConnectedState" => ok(tag("InternetConnectedState", None, &[("connected", "1")])),
            "GetAuthToken" => ok(tag("AuthToken", None, &[("value", &self.launch_token)])),
            "GetAuthCode" => {
                let scope = a("Scope"); let more: Vec<(&str, &str)> = if scope.is_empty() { vec![] } else { vec![("scope", scope)] };
                ok(tag("AuthCode", None, &[("value", &mint(&*self.http, &self.token, a("ClientId"), "code", &more).unwrap_or_else(|| "invalid".into()))]))
            }
            "RequestLicense" => ok(tag("RequestLicenseResponse", None, &[("License", &self.denuvo(a("RequestTicket"), a("TicketEngine")))])),
            "AreChunksInstalled" => { let b: String = m.children().filter(|c| c.is_element()).map(|c| tag(c.tag_name().name(), Some(&esc(c.text().unwrap_or(""))), &[])).collect(); ok(tag("AreChunksInstalledResponse", Some(&b), &[("ItemId", a("ItemId")), ("Installed", "true")])) }
            "GetPresence" => ok(tag("GetPresenceResponse", None, &[("UserId", &self.pid), ("Presence", "INGAME")])),
            "QueryEntitlements" | "QueryPresence" | "QueryFriends" | "QueryOffers" => ok(tag(&format!("{n}Response"), Some(""), &[])),
            "GetBlockList" => ok(tag("GetBlockListResponse", Some(""), &[("Return", "Success")])),
            "QueryImage" => ok(tag("QueryImageResponse", Some(""), &[("Result", "0")])),
            "GetVoipStatus" => ok(tag("GetVoipStatusResponse", None, &[("Available", "false"), ("Active", "false")])),
            "QueryAchievements" => match self.achievements.as_ref().map(|a| (a.set(), a.list(&self.token))) {
                Some((set, Ok(l))) => { let b: String = l.iter().map(|i| achievement(i, &format!("{set}-{}", i.id))).collect(); ok(tag("AchievementSets", Some(&tag("AchievementSet", Some(&b), &[("Name", set), ("GameName", &self.game.title)])), &[])) }
                r => { if let Some((_, Err(e))) = r { log(&format!("EA achievements: {e}")); } ok(tag("ErrorSuccess", None, &[("Code", "0"), ("Description", "")])) }
            },
            _ => {
                // once per kind; whole only for achievements, without the account's number
                static SEEN: Mutex<Vec<String>> = Mutex::new(vec![]); let whole = n.to_lowercase().contains("achievement"); let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                if whole || !seen.iter().any(|s| s == n) { seen.push(n.to_string()); log(&format!("EA play: the game sent {}", if whole { m.document().input_text()[m.range()].replace(&self.pid, "").chars().take(2000).collect::<String>() } else { format!("{n:?}, which Zest does not know") })); }
                ok(tag("ErrorSuccess", None, &[("Code", "0"), ("Description", "")]))
            }
        }
    }
    /// Denuvo's ticket goes to EA with the licence request and a game token comes back. Asked once per start: Denuvo counts activations.
    fn denuvo(&self, ticket: &str, engine: &str) -> String {
        let mut kept = self.game_token.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = &*kept { return t.clone(); }
        let mut extra = vec![]; if !ticket.is_empty() { extra.push(("requestToken", ticket)); } if !engine.is_empty() { extra.push(("requestType", engine)); }
        let t = (self.hash)().and_then(|h| ask_licence(&*self.http, &self.token, &self.game.content, &h, &extra).map_err(|e| log(&format!("EA play: {e}"))).ok()).map(|(x, _)| xml_field(&x, "GameToken")).unwrap_or_default();
        log(&format!("EA play: the copy protection's token {}", if t.is_empty() { "was not given" } else { "was given" }));
        *kept = Some(t.clone()); t
    }
    fn serve(&self, mut c: std::net::TcpStream) -> Option<()> {
        let mut key: Option<[u8; 16]> = None;
        let first = tag("LSX", Some("<Event sender=\"EALS\"><Challenge build=\"release\" key=\"cacf897a20b6d612ad0c05e011df52bb\" version=\"10,5,30,15625\"/></Event>"), &[]);
        c.write_all(first.as_bytes()).ok()?; c.write_all(&[0]).ok()?;
        let (mut buf, mut piece) = (vec![], [0u8; 16_384]);
        loop {
            let n = c.read(&mut piece).ok().filter(|n| *n > 0)?;
            buf.extend_from_slice(&piece[..n]);
            if buf.len() > 4 << 20 { return None; }
            while let Some(i) = buf.iter().position(|b| *b == 0) {
                let f: Vec<u8> = buf.drain(..=i).collect(); let t = String::from_utf8_lossy(&f[..i]).trim().to_string();
                if t.is_empty() { continue; }
                let t = if t.starts_with('<') { t } else { String::from_utf8(ecb_dec(&key.unwrap_or(FIRST_KEY), &unhex(&t)?)?).ok()? };
                let doc = roxmltree::Document::parse(&t).ok()?;
                let Some(rq) = doc.descendants().find(|n| n.has_tag_name("Request")) else { continue };
                let Some(m) = rq.children().find(|n| n.is_element()) else { continue };
                let (r, new) = self.answer(&m);
                let r = tag("LSX", Some(&tag("Response", Some(&r), &[("sender", rq.attribute("recipient").unwrap_or("")), ("id", rq.attribute("id").unwrap_or(""))])), &[]);
                let r = match &key { Some(k) => hex(&ecb_enc(k, r.as_bytes())), None => r };
                c.write_all(r.as_bytes()).ok()?; c.write_all(&[0]).ok()?;
                if new.is_some() { key = new; }
            }
        }
    }
}

// ---------------------------------------------------------------- one start, from beginning to end

/// `zest --ea-play`: gets everything ready, brings newer cloud saves, starts the game, answers it until it ends and sends changed saves. Err = why the game did not start, for the person.
/// Some = it did not start because the person has to choose first: the saves here and those in EA's cloud both changed.
pub fn run(http: Arc<dyn Http>, o: Order) -> Result<Option<crate::cloud_sync::Differ>, String> {
    let (dir, prefix) = (PathBuf::from(&o.dir), PathBuf::from(&o.prefix));
    let m = read_marker(&dir).ok_or("This game's folder is missing what Zest wrote when it installed it. Install the game again.")?;
    let exe = case_insensitive_join(&dir, &m.exe);
    if !exe.is_file() { return Err(format!("{} is missing from the game folder. Install the game again.", m.exe)); }
    // a second copy would find the first one holding the port games expect the EA App on, and its saves must not be replaced under it
    if cfg!(windows) && running_under(&dir) { return Err("This game is already running. Close it first, and any error window it left.".into()); }
    let saves = o.saves.clone().map(|spec| crate::ea_cloud::Saves { spec, prefix: prefix.clone(), install: dir.clone(), user: o.pid.clone() });
    if let Some(s) = &saves {
        let file = crate::ubisoft_play::choice_file(&prefix); let choice = std::fs::read_to_string(&file).ok().map(|t| t == "here"); let _ = std::fs::remove_file(&file);
        // what goes wrong with saves never keeps a game from starting
        log(&format!("{}getting cloud saves", crate::cloud_sync::STEP));
        match s.rules().before(&mut s.online(&*http, &o.token), choice) { Ok(None) => {} Ok(d) => return Ok(d), Err(e) if choice.is_some() => return Err(format!("The saves were not changed: {e}")), Err(e) => { log(&format!("EA saves: {e}")); log(crate::cloud_sync::NOT_FETCHED) } }
    }
    log(&format!("{}setting up", crate::cloud_sync::STEP));
    place_stub(&prefix)?;
    super::ea_install::physx(&*http, &prefix, &exe)?;
    let act = activation(&dir, &exe);
    let hash = { let prefix = prefix.clone(); move |a: Activation| -> Result<String, String> { machine_hash(&read_pc(&prefix)?, a.version).ok_or_else(|| "Wine did not say enough about this PC for EA's license".into()) } };
    // the prefix cannot be asked while the game runs, and Denuvo asks then: the hash (never the details) is kept beside the prefix's own files
    let kept = prefix.join("zest/pc");
    let mut known = std::fs::read_to_string(&kept).ok().filter(|h| !h.is_empty());
    if let Some(a) = act {
        let file = licence_dir(&prefix).join(format!("{}.dlf", m.content));
        if !file.is_file() {
            log(&format!("{}getting the game's license", crate::cloud_sync::STEP));
            let h = hash(a)?;
            let (text, sig) = ask_licence(&*http, &o.token, &m.content, &h, &[])?;
            let b = licence_file(&text, &sig, a.text_signature).ok_or("EA's license could not be read")?;
            std::fs::create_dir_all(licence_dir(&prefix)).and_then(|_| std::fs::write(&file, &b)).and_then(|_| std::fs::write(licence_dir(&prefix).join(format!("{}_cached.dlf", m.content)), &b)).map_err(|e| format!("Could not save the game's license: {e}"))?;
            log(&format!("EA play: license received for {:?} (activation {}.{}.{})", m.title, a.version[0], a.version[1], a.version[2]));
            let _ = std::fs::write(&kept, &h);
            known = Some(h);
        }
    }
    let launch_token = mint(&*http, &o.token, APP_CLIENT, "token", &[("token_format", "OPAQUE"), ("expires_in", "14400"), ("scope", LAUNCH_SCOPES)]).unwrap_or_else(|| o.token.clone());
    let code = mint(&*http, &o.token, APP_CLIENT, "code", &[]).unwrap_or_else(|| "unavailable".into());
    // the EA App's usual port, or any free one when something (the EA App) has it: games are told which
    let l = std::net::TcpListener::bind(("127.0.0.1", LSX_PORT)).or_else(|_| std::net::TcpListener::bind(("127.0.0.1", 0))).map_err(|e| format!("Could not open the local service the game needs: {e}"))?;
    let port = l.local_addr().map(|a| a.port()).unwrap_or(LSX_PORT);
    let achievements = o.achievements.clone().map(|w| Arc::new(crate::ea_achievements::Achievements::new(http.clone(), w)));
    let desk = Arc::new(Desk { achievements, http: http.clone(), token: o.token.clone(), launch_token: launch_token.clone(), pid: o.pid.clone(), name: o.name.clone(), game: m.clone(), hash: Box::new(move || known.clone()), game_token: Mutex::new(None) });
    std::thread::spawn(move || for c in l.incoming().flatten() { let d = desk.clone(); std::thread::spawn(move || d.serve(c)); });
    let (y, mo, d) = today();
    let env: Vec<(String, String)> = [("EAAuthCode", code), ("EAEgsProxyIpcPort", "0".into()), ("EAEntitlementSource", "EA".into()), ("EAExternalSource", "EA".into()), ("EAFreeTrialGame", "false".into()), ("EAGameLocale", "en_US".into()),
        ("EAGenericAuthToken", o.token.clone()), ("EALaunchCode", "unavailable".into()), ("EALaunchOwner", "EA".into()), ("EALaunchEAID", o.name.clone()), ("EALaunchEnv", "production".into()), ("EALaunchOfflineMode", "false".into()),
        ("EALsxPort", port.to_string()), ("EARtPLaunchCode", day_code(y, mo, d).to_string()), ("EASecureLaunchTokenTemp", o.pid.clone()), ("EASteamProxyIpcPort", "0".into()), ("OriginSessionKey", session_id()), ("ContentId", m.content.clone()),
        ("EAOnErrorExitRetCode", "1".into()), ("EAConnectionId", m.offer.clone()), ("EALicenseToken", m.offer.clone()), ("EAAccessTokenJWS", o.token.clone()), ("EALaunchUserAuthToken", launch_token)].into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    let code = if cfg!(windows) {
        log(&format!("EA play: starting {:?}", m.title));
        log(crate::cloud_sync::STARTED);
        play_windows(&dir, &exe, &m.args, &env)?
    } else {
    // the stand-in launcher runs beside the game and is ended after it, so the prefix is free again
    let bat = prefix.join("zest/play.bat");
    let text = format!("@echo off\r\nstart \"\" \"{LAUNCHER_WIN}\"\r\n\"{}\" {}\r\ntaskkill /f /im Origin.exe\r\n", bat_quote(&win_path(&exe)), bat_quote(&m.args));
    std::fs::create_dir_all(prefix.join("zest")).and_then(|_| std::fs::write(&bat, text)).map_err(|e| format!("Could not prepare the game's start: {e}"))?;
    // out of a Flatpak the environment would be on a command line every user of the PC can read: it goes in a private file instead, which the shell reads and deletes first
    let boxed = crate::sandbox::in_flatpak();
    let mut a = crate::wine::launch_action_full(Path::new("cmd.exe"), &prefix, &["/d".into(), "/c".into(), win_path(&bat)], exe.parent(), if boxed { &[] } else { &env })?;
    if boxed { a = with_env_file(a, &prefix.join("zest/env"), &env)?; }
    log(&format!("EA play: starting {:?}", m.title));
    log(crate::cloud_sync::STARTED);
    command(&a)?.spawn().and_then(|mut c| c.wait()).map_err(|e| format!("Could not start Wine: {e}"))?.code()
    };
    log(&format!("EA play: {:?} ended ({:?})", m.title, code));
    if let Some(s) = &saves {
        // a game can go on after the program that started it
        while crate::wine::prefix_in_use(&prefix) { std::thread::sleep(Duration::from_secs(2)); }
        if let Err(e) = super::ea_app::play_token(http.clone(), &o).and_then(|t| s.rules().after(&mut s.online(&*http, &t))) { log(&format!("EA saves: not sent: {e}")); log(crate::cloud_sync::NOT_SENT); }
    }
    if act.is_some() && !licence_dir(&prefix).join(format!("{}.dlf", m.content)).is_file() { return Err(format!("{} did not accept its license. Start it again to get a new one.", m.title)); }
    Ok(None)
}
/// The same start through a shell that takes `env` from a file only this user can read, and deletes it.
pub(crate) fn with_env_file(a: crate::sources::Action, file: &Path, env: &[(String, String)]) -> Result<crate::sources::Action, String> {
    let crate::sources::Action::Spawn { program, args, dir, env: own } = a else { return Err("nothing to start".into()) };
    let text: String = env.iter().map(|(k, v)| format!("export {k}='{}'\n", v.replace('\'', "'\\''"))).collect();
    let _ = std::fs::remove_file(file);
    let mut o = std::fs::OpenOptions::new(); o.write(true).create_new(true);
    #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; o.mode(0o600); }
    o.open(file).and_then(|mut f| f.write_all(text.as_bytes())).map_err(|e| format!("Could not prepare the game's start: {e}"))?;
    let sh = vec!["-c".to_string(), ". \"$1\"; rm -f \"$1\"; shift; exec \"$@\"".into(), "sh".into(), file.to_string_lossy().into(), program];
    Ok(crate::sources::Action::Spawn { program: "sh".into(), args: sh.into_iter().chain(args).collect(), dir, env: own })
}
fn session_id() -> String { let h = random_hex(16); if h.len() < 32 { return h; } format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]) }

#[cfg(test)]
mod tests {
    #[test] fn a_program_belongs_to_a_folder_by_its_whole_path() {
        let dir = "C:\\Games/EA Games\\Peggle";
        assert!(super::is_under("c:\\games\\ea games\\peggle\\bin\\Peggle.exe", dir));
        assert!(!super::is_under("C:\\Games\\EA Games\\Peggle Deluxe\\Peggle.exe", dir));
    }
    /// Whether this PC's Wine says everything the license needs, without asking EA (prints only which answers came). `ZEST_EA_PREFIX` = the prefix to make; on a Mac Wine is fetched when missing.
    #[test] #[ignore] fn real_wine_answers() {
        let prefix = PathBuf::from(std::env::var("ZEST_EA_PREFIX").expect("ZEST_EA_PREFIX"));
        if cfg!(target_os = "macos") { crate::macwine::install(&crate::net::UreqHttp::new(), &Default::default(), &mut |_, d| println!("{d}")).unwrap(); }
        let t = std::time::Instant::now();
        let used = { let p = prefix.clone(); std::thread::spawn(move || (0..600).any(|_| { std::thread::sleep(Duration::from_millis(100)); crate::wine::prefix_in_use(&p) })) };
        let p = read_pc(&prefix).unwrap();
        println!("asked in {} s; in use seen: {}; still in use: {}", t.elapsed().as_secs(), used.join().unwrap(), crate::wine::prefix_in_use(&prefix));
        for (n, v) in [("board", &p.board), ("board_serial", &p.board_serial), ("bios", &p.bios), ("bios_serial", &p.bios_serial), ("os_date", &p.os_date), ("os_serial", &p.os_serial), ("gpu", &p.gpu), ("volume", &p.volume), ("host", &p.host), ("vendor", &p.vendor), ("brand", &p.brand)] { println!("{n}: {}", if v.is_empty() { "EMPTY" } else if v == "None" { "none" } else { "ok" }); }
        for v in [[4, 6, 0], [4, 7, 0], [4, 8, 0], [5, 2, 0]] { println!("hash for {v:?}: {}", machine_hash(&p, v).is_some()); }
    }
    #[test] fn the_processor_survives_being_passed_as_text() {
        let mut p = Pc::default();
        if let Some(t) = cpu_text() { let mut q = Pc::default(); assert!(cpu(&mut q) && cpu_from_text(&t, &mut p)); assert!(p.vendor == q.vendor && p.brand == q.brand && (p.eax, p.edx) == (q.eax, q.edx)); }
        assert!(!cpu_from_text("", &mut p) && !cpu_from_text("[1]", &mut p));
    }
    use super::*;
    use crate::net::{NetError, Raw, Response};

    /// Expected values from the Python that real games accepted.
    #[test] fn hashes_keys_and_the_day_code_are_eas() {
        let p = Pc { board: "Board Co".into(), bios: "Bios Co".into(), bios_serial: "S-77".into(), os_date: "20261222220000.000000-300".into(), os_serial: "00330-1".into(), gpu: "PCI\\VEN_10DE&DEV_1E87&SUBSYS_1&REV_00\\4&1&0&0".into(),
            volume: volume_serial(" Volume Serial Number is 4300-00AB"), host: "mypc".into(), vendor: "GenuineIntel".into(), brand: "Some CPU @ 3.60GHz".into(), eax: 0x906ea, ecx: 0x7ffafbff, edx: 0xbfebfbff, ..Default::default() };
        for (v, want) in [([4, 6, 0], "9d13c474ac106345871ed01cd2c9d13615eed07b"), ([4, 7, 1], "28fad69a74ae090229ebd50864a73d2d88cf35"), ([4, 11, 1], "1658d45378b3f4172e48d31d31c67b196029fd"), ([5, 2, 21], "ab7310dc3e97add6e077237dd3a50433a8e3f8b8")] {
            if cfg!(windows) && scheme(v) >= 2 { continue; }   // these were made under Wine: the volume's number is in capitals on Windows
            assert_eq!(machine_hash(&p, v).as_deref(), Some(want), "{v:?}");
        }
        assert!(machine_hash(&Pc { bios: String::new(), ..p }, [5, 2, 21]).is_none(), "nothing is sent when Wine left something out");
        assert_eq!(hex(&session_key(0x3132)), "9482289812735166117f5427a6759154");
        assert_eq!(day_code(2026, 12, 23), 1_116_684_943);
        assert_eq!([[4, 7, 5], [4, 7, 6], [4, 10, 0], [3, 2, 4]].map(scheme), [2, 3, 3, 1]);
    }
    #[test] fn wmic_answers_are_read_from_utf16() {
        let b: Vec<u8> = [0xFF, 0xFE].into_iter().chain("SerialNumber  \r\r\nAB 12  \r\r\n\r\r\n".encode_utf16().flat_map(|u| u.to_le_bytes())).collect();
        assert_eq!((wmic_value(&b), wmic_value(b"Name\r\n\r\n")), ("AB 12".into(), String::new()));
    }
    #[test] fn a_licence_file_has_the_signature_slot_and_the_encrypted_licence() {
        let f = licence_file("<License><ContentId>1</ContentId><GameToken/></License>", "AQID", false).unwrap();
        assert_eq!((&f[..4], f[4..65].iter().all(|b| *b == 0)), (&[1u8, 2, 3, 0][..], true));
        assert_eq!(cbc_dec(&f[65..]).unwrap(), b"<License><ContentId>1</ContentId></License>");
        assert_eq!(&licence_file("x", "AQID", true).unwrap()[..4], b"AQID");
        assert!(licence_file("x", &"A".repeat(200), false).is_none());
        for n in [0, 5, 16, 33] { let b = vec![7u8; n]; assert_eq!(ecb_dec(&FIRST_KEY, &ecb_enc(&FIRST_KEY, &b)), Some(b)); }
    }

    #[cfg(unix)] #[test] fn the_environment_can_come_from_a_private_file_that_is_deleted() {
        let f = std::env::temp_dir().join(format!("zest_eap_env_{}", std::process::id()));
        let a = crate::sources::Action::Spawn { program: "sh".into(), args: vec!["-c".into(), "printf '%s|%s' \"$A\" \"$1\"".into(), "x".into(), "an arg".into()], dir: None, env: vec![] };
        let crate::sources::Action::Spawn { program, args, .. } = with_env_file(a, &f, &[("A".into(), "it's $HOME".into())]).unwrap() else { panic!() };
        use std::os::unix::fs::PermissionsExt; assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!args.iter().any(|a| a.contains("it's")));
        assert_eq!(std::process::Command::new(program).args(args).output().unwrap().stdout, b"it's $HOME|an arg"); assert!(!f.exists());
    }
    /// Against a prefix whose game EA's own App activated: is the hash the same? `ZEST_EA_PREFIX`, `ZEST_EA_GAME` (its folder), `ZEST_EA_CONTENT`. Starts Wine, opens nothing.
    #[test] #[ignore] fn real_hash_matches_eas_own_licence() {
        let v = |k: &str| PathBuf::from(std::env::var(k).expect(k));
        let (prefix, game) = (v("ZEST_EA_PREFIX"), v("ZEST_EA_GAME"));
        let a = activation(&game, &game.join("x.exe")).expect("an activation library");
        let mine = machine_hash(&read_pc(&prefix).unwrap(), a.version).unwrap();
        for e in std::fs::read_dir(licence_dir(&prefix)).unwrap().flatten() { let b = std::fs::read(e.path()).unwrap_or_default(); if b.len() < 66 { continue; }
            let x = String::from_utf8(cbc_dec(&b[65..]).unwrap_or_default()).unwrap_or_default();
            println!("activation {:?}: a licence of {}: same hash {}", a.version, xml_field(&x, "ContentId"), xml_field(&x, "MachineHash").eq_ignore_ascii_case(&mine)); }
        println!("probe files left: {}", std::fs::read_dir(prefix.join("zest")).unwrap().count());
    }

    struct Ea(Mutex<Vec<String>>);
    impl Http for Ea {
        fn get(&self, _u: &str, _h: &[(&str, &str)], _t: Duration) -> Result<Response, NetError> { Err(NetError("no".into())) }
        fn get_raw(&self, u: &str, _h: &[(&str, &str)], _t: Duration) -> Result<Raw, NetError> { self.0.lock().unwrap().push(u.into()); Ok(Raw { status: 302, headers: vec![("location".into(), "http://127.0.0.1/success?code=ONE".into())], body: String::new() }) }
        fn get_bytes_raw(&self, u: &str, _h: &[(&str, &str)], _t: Duration) -> Result<(u16, Vec<(String, String)>, Vec<u8>), NetError> { self.0.lock().unwrap().push(u.into()); Ok((200, vec![("X-Signature".into(), "AQID".into())], cbc_enc(b"<License><GameToken>DENUVO</GameToken></License>"))) }
    }
    #[test] fn a_game_gets_its_answers_over_the_local_service() {
        let ea = Arc::new(Ea(Default::default()));
        let achievements = Some(Arc::new(crate::ea_achievements::Achievements::new(Arc::new(crate::ea_achievements::tests::Site), crate::ea_achievements::Whose::new("P1", "9_8_7").unwrap())));
        let desk = Desk { achievements, http: ea.clone(), token: "T".into(), launch_token: "PASS".into(), pid: "777".into(), name: "A & B".into(), game: Marker { content: "1".into(), version: "1.2".into(), ..Default::default() }, hash: Box::new(|| Some("ab".into())), game_token: Mutex::new(None) };
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap(); let at = l.local_addr().unwrap();
        std::thread::spawn(move || { let c = l.accept().unwrap().0; desk.serve(c) });
        let mut s = std::net::TcpStream::connect(at).unwrap(); s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut read = { let mut s = s.try_clone().unwrap(); move || { let mut v = vec![]; let mut b = [0u8]; loop { s.read_exact(&mut b).unwrap(); if b[0] == 0 { return String::from_utf8(v).unwrap(); } v.push(b[0]); } } };
        assert!(read().contains("<Challenge "));
        s.write_all(b"<LSX><Request recipient=\"EbisuSDK\" id=\"1\"><ChallengeResponse key=\"00112233445566778899aabbccddeeff\" version=\"3\"/></Request></LSX>\0").unwrap();
        let r = read(); let resp = r.split("response=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
        assert_eq!(resp, hex(&ecb_enc(&FIRST_KEY, b"00112233445566778899aabbccddeeff")));
        let b = resp.as_bytes(); let key = session_key((b[0] as u32) << 8 | b[1] as u32);
        let mut ask = |x: &str| { let t = format!("<LSX><Request recipient=\"R\" id=\"9\">{x}</Request></LSX>"); s.write_all(format!("{}\0", hex(&ecb_enc(&key, t.as_bytes()))).as_bytes()).unwrap(); String::from_utf8(ecb_dec(&key, &unhex(&read()).unwrap()).unwrap()).unwrap() };
        assert!(ask("<GetProfile/>").starts_with("<LSX><Response sender=\"R\" id=\"9\"><GetProfileResponse Persona=\"A &amp; B\""));
        assert!(ask("<GetGameInfo GameInfoId=\"INSTALLED_VERSION\"/>").contains("GameInfo=\"1.2\"") && ask("<GetAuthToken/>").contains("value=\"PASS\"") && ask("<SomethingNew/>").contains("ErrorSuccess"));
        let all = ask("<QueryAchievements UserId=\"777\" PersonaId=\"777\" All=\"true\"/>"); assert!(all.contains("<AchievementSets><AchievementSet Name=\"9_8_7\"") && all.contains("<Achievement Id=\"27\" Name=\"Brain &amp; Freeze\" Progress=\"0\" Total=\"1\" Count=\"0\""));
        // a grant is answered, and nothing goes to EA (`Site` fails the test on a post)
        assert!(ask("<GrantAchievement UserId=\"777\" PersonaId=\"777\" AchievementId=\"27\" Progress=\"1\" AchievementCode=\"{K}\"/>").contains("ErrorSuccess"));
        assert!(ask("<GetAuthCode ClientId=\"GOS\" Scope=\"a b\"/>").contains("<AuthCode value=\"ONE\"/>"));
        assert!(ask("<RequestLicense RequestTicket=\"t+k\" TicketEngine=\"denuvo\"/>").contains("License=\"DENUVO\"") && ask("<RequestLicense RequestTicket=\"t2\"/>").contains("DENUVO"));
        let u = ea.0.lock().unwrap().clone();
        assert!(u.len() == 2 && u[0].contains("client_id=GOS&response_type=code") && u[1].contains("machineHash=ab") && u[1].contains("requestToken=t%2Bk"), "Denuvo is asked once per start");
    }
}
