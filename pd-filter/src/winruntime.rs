//! Windows: the Microsoft runtimes a downloaded game needs and neither it nor the PC has. A program lists the DLLs it loads at its start inside its own file, so that list is read
//! from the game's programs and DLLs (PvZ Garden Warfare needs `VCRUNTIME140_1.dll`, newer than the runtime EA ships with it, 2026-12-29). What a game loads by itself while it
//! runs is not listed there and cannot be seen. Wine and Proton bring these files, so this is for Windows only.
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use crate::net::{log, Http};

/// Microsoft's installers: (the family's name, the DLL names' starts, the year in EA's `__Installer/vc/` folders, x64, x86, arguments).
struct Family { name: &'static str, dlls: &'static [&'static str], year: &'static str, x64: &'static str, x86: &'static str, args: &'static str }
const FAMILIES: [Family; 4] = [
    Family { name: "Visual C++ 2015-2022", dlls: &["vcruntime140", "msvcp140", "concrt140", "vccorlib140"], year: "vc2015", x64: "https://aka.ms/vs/17/release/vc_redist.x64.exe", x86: "https://aka.ms/vs/17/release/vc_redist.x86.exe", args: "/install /quiet /norestart" },
    Family { name: "Visual C++ 2013", dlls: &["msvcr120", "msvcp120", "vccorlib120"], year: "vc2013", x64: "https://aka.ms/highdpimfc2013x64enu", x86: "https://aka.ms/highdpimfc2013x86enu", args: "/install /quiet /norestart" },
    Family { name: "Visual C++ 2012", dlls: &["msvcr110", "msvcp110", "vccorlib110"], year: "vc2012", x64: "https://download.microsoft.com/download/1/6/B/16B06F60-3B20-4FF2-B699-5E9B7962F9AE/VSU_4/vcredist_x64.exe", x86: "https://download.microsoft.com/download/1/6/B/16B06F60-3B20-4FF2-B699-5E9B7962F9AE/VSU_4/vcredist_x86.exe", args: "/install /quiet /norestart" },
    Family { name: "Visual C++ 2010", dlls: &["msvcr100", "msvcp100"], year: "vc2010", x64: "https://download.microsoft.com/download/1/6/5/165255E7-1014-4D0A-B094-B6A430A6BFFC/vcredist_x64.exe", x86: "https://download.microsoft.com/download/1/6/5/165255E7-1014-4D0A-B094-B6A430A6BFFC/vcredist_x86.exe", args: "/q /norestart" },
];

/// Whether a program is 64-bit, and the DLLs it loads at its start. None = not a Windows program that could be read.
pub fn imports(b: &[u8]) -> Option<(bool, Vec<String>)> {
    let u16at = |o: usize| b.get(o..o + 2).map(|s| u16::from_le_bytes([s[0], s[1]]) as usize);
    let u32at = |o: usize| b.get(o..o + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize);
    if b.get(..2)? != b"MZ" { return None; }
    let pe = u32at(0x3c)?; if b.get(pe..pe + 4)? != b"PE\0\0" { return None; }
    let (sections, opt_len, opt) = (u16at(pe + 6)?, u16at(pe + 20)?, pe + 24);
    let (wide, dirs) = match u16at(opt)? { 0x10b => (false, opt + 96), 0x20b => (true, opt + 112), _ => return None };
    if u32at(dirs - 4)? < 2 { return Some((wide, vec![])); }
    let table: Vec<(usize, usize, usize)> = (0..sections.min(96)).filter_map(|i| { let s = opt + opt_len + i * 40; Some((u32at(s + 12)?, u32at(s + 8)?.max(u32at(s + 16)?), u32at(s + 20)?)) }).collect();
    let at = |rva: usize| table.iter().find(|(v, len, _)| rva >= *v && rva < v + len).map(|(v, _, raw)| rva - v + raw);
    let mut out = vec![];
    let Some(mut d) = at(u32at(dirs + 8)?) else { return Some((wide, out)) };
    while out.len() < 512 {
        let name = u32at(d + 12)?; if name == 0 { break; }
        let n = at(name)?; let end = b.get(n..)?.iter().take(260).position(|c| *c == 0)?;
        out.push(String::from_utf8_lossy(&b[n..n + end]).to_ascii_lowercase()); d += 20;
    }
    Some((wide, out))
}

/// The game's own files: every one by its name in lower case, and its programs and DLLs (not EA's setup folder).
fn walk(dir: &Path, depth: u32, names: &mut HashSet<String>, programs: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let (p, name) = (e.path(), e.file_name().to_string_lossy().to_ascii_lowercase());
        if e.file_type().is_ok_and(|t| t.is_dir()) { if depth < 6 && name != "__installer" { walk(&p, depth + 1, names, programs); } continue; }
        if (name.ends_with(".exe") || name.ends_with(".dll")) && e.metadata().is_ok_and(|m| m.len() < 400 << 20) { programs.push(p); }
        names.insert(name);
    }
}
/// What is missing: (family, 64-bit) to install, and the other DLL names found nowhere (for the log). `windows` = the Windows folder.
pub fn missing(game: &Path, windows: &Path) -> (BTreeSet<(usize, bool)>, BTreeSet<String>) {
    let (mut names, mut programs, mut wanted, mut other) = (HashSet::new(), vec![], BTreeSet::new(), BTreeSet::new());
    walk(game, 0, &mut names, &mut programs);
    for p in programs {
        let Some((wide, list)) = std::fs::read(&p).ok().and_then(|b| imports(&b)) else { continue };
        let system = windows.join(if wide { "System32" } else { "SysWOW64" });
        for dll in list {
            if dll.starts_with("api-ms-") || dll.starts_with("ext-ms-") || names.contains(&dll) || system.join(&dll).is_file() { continue; }
            match FAMILIES.iter().position(|f| f.dlls.iter().any(|d| dll.starts_with(d))) {
                // EA's setup installs what the game brings along; `vcruntime140_1` is newer than the 2015 one EA ships
                Some(i) if dll.starts_with("vcruntime140_1") || !brought(game, FAMILIES[i].year) => { wanted.insert((i, wide)); }
                Some(_) => {}
                None => { other.insert(dll); }
            }
        }
    }
    (wanted, other)
}
fn brought(game: &Path, year: &str) -> bool { std::fs::read_dir(game.join("__Installer/vc")).into_iter().flatten().flatten().any(|e| e.file_name().to_string_lossy().to_ascii_lowercase().starts_with(year)) }

/// Downloads what `game` needs into `work` and gives the batch lines that install it, for the same elevated run as the game's setup. Each installer runs only when Windows says
/// Microsoft signed it (checked there, where nothing can swap the file in between). What goes wrong is logged and never stops the game's setup.
pub fn install_lines(http: &dyn Http, game: &Path, work: &Path) -> Vec<String> {
    let Some(windows) = std::env::var_os("SystemRoot").map(PathBuf::from) else { return vec![] };
    let (wanted, other) = missing(game, &windows);
    if !other.is_empty() { log(&format!("runtimes: the game also names files found neither beside it nor in Windows: {}", other.into_iter().collect::<Vec<_>>().join(", "))); }
    let mut lines = vec![];
    for (i, wide) in wanted {
        let f = &FAMILIES[i]; let bits = if wide { "x64" } else { "x86" };
        let file = work.join(format!("{}-{bits}.exe", f.year));
        let got = match http.get_bytes(if wide { f.x64 } else { f.x86 }, &[], Duration::from_secs(600)) { Ok((200, b)) => std::fs::create_dir_all(work).and_then(|_| std::fs::write(&file, b)).map_err(|e| e.to_string()), Ok((c, _)) => Err(format!("HTTP {c}")), Err(e) => Err(e.to_string()) };
        if let Err(e) = got { log(&format!("runtimes: Microsoft {} ({bits}) is needed and could not be downloaded: {e}", f.name)); continue; }
        log(&format!("runtimes: installing Microsoft {} ({bits}), which the game needs", f.name));
        let p = file.to_string_lossy().replace('\'', "''");
        let check = format!("powershell -NoProfile -NonInteractive -Command \"{}\"", signed_by_microsoft(&p));
        lines.push(format!("{} && \"{}\" {}", check.replace('%', "%%"), file.to_string_lossy().replace('%', "%%"), f.args));
    }
    lines
}

/// PowerShell that exits 1 unless Windows says Microsoft signed the file at `path` (already quoted for a single-quoted string).
fn signed_by_microsoft(path: &str) -> String { format!("$s = Get-AuthenticodeSignature -LiteralPath '{path}'; if ($s.Status -ne 'Valid' -or $s.SignerCertificate.Subject -notlike 'CN=Microsoft Corporation,*') {{ exit 1 }}") }

// ------------------------------------------------------------ the web view of the sign-in window

/// Microsoft's WebView2 runtime, which the sign-in window is drawn by. Windows 11 has it; some Windows 10 PCs do not.
const WEBVIEW2_SETUP: &str = "https://go.microsoft.com/fwlink/p/?LinkId=2124703";
/// Where Microsoft says to look for it: any of these holding a version means it is installed.
const WEBVIEW2_KEYS: [&str; 3] = [r"HKLM\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}", r"HKLM\SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}", r"HKCU\Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"];

/// `reg query ... /v pv` printed a version that is one (an uninstalled runtime can leave 0.0.0.0).
fn has_version(reg: &str) -> bool { reg.lines().filter_map(|l| l.trim().strip_prefix("pv")).filter_map(|l| l.split_whitespace().last()).any(|v| v.contains('.') && v.chars().any(|c| ('1'..='9').contains(&c))) }

fn quiet(program: &str) -> std::process::Command {
    #[allow(unused_mut)] let mut c = std::process::Command::new(program);
    #[cfg(windows)] { use std::os::windows::process::CommandExt; c.creation_flags(0x0800_0000); }   // CREATE_NO_WINDOW
    c
}
pub fn webview2_installed() -> bool { WEBVIEW2_KEYS.iter().any(|k| quiet("reg").args(["query", k, "/v", "pv"]).output().is_ok_and(|o| has_version(&String::from_utf8_lossy(&o.stdout)))) }

/// Downloads Microsoft's small installer into `work` and checks who signed it.
fn fetch_webview2(http: &dyn Http, work: &Path) -> Result<PathBuf, String> {
    let file = work.join("MicrosoftEdgeWebview2Setup.exe");
    match http.get_bytes(WEBVIEW2_SETUP, &[], Duration::from_secs(120)) { Ok((200, b)) => std::fs::create_dir_all(work).and_then(|_| std::fs::write(&file, b)).map_err(|e| e.to_string())?, Ok((c, _)) => return Err(format!("HTTP {c}")), Err(e) => return Err(e.to_string()) }
    let signed = quiet("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &signed_by_microsoft(&file.to_string_lossy().replace('\'', "''"))]).status().is_ok_and(|s| s.success());
    if !signed { let _ = std::fs::remove_file(&file); return Err("the download is not signed by Microsoft".into()); }
    Ok(file)
}
static INSTALLING_WEBVIEW2: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The download and install below is running (it takes minutes): what a waiting sign-in button says instead of nothing.
pub fn webview2_progress() -> Option<&'static str> { INSTALLING_WEBVIEW2.load(std::sync::atomic::Ordering::Relaxed).then_some("Downloading Microsoft's browser component for the sign-in window. This can take a few minutes.") }
/// Installs the runtime when the PC lacks it. Without administrator rights Microsoft's installer puts it in for this user, so nothing is asked.
pub fn ensure_webview2(http: &dyn Http) -> Result<(), String> {
    if webview2_installed() { return Ok(()); }
    let work = std::env::temp_dir().join(format!("zest-webview2-{}", std::process::id()));
    log("sign-in window: the WebView2 runtime is missing, installing it from Microsoft");
    INSTALLING_WEBVIEW2.store(true, std::sync::atomic::Ordering::Relaxed);
    let done = fetch_webview2(http, &work).and_then(|f| quiet(&f.to_string_lossy()).args(["/silent", "/install"]).status().map_err(|e| e.to_string()));
    let _ = std::fs::remove_dir_all(&work);
    INSTALLING_WEBVIEW2.store(false, std::sync::atomic::Ordering::Relaxed);
    match done {
        _ if webview2_installed() => { log("sign-in window: WebView2 installed"); Ok(()) }
        Ok(s) => Err(format!("its installer ended with {s}")),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The smallest file the reader needs: headers, one section, the import table.
    fn program(wide: bool, dlls: &[&str]) -> Vec<u8> {
        let mut b = vec![0u8; 0x800];
        let put16 = |b: &mut Vec<u8>, o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
        let put32 = |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        b[..2].copy_from_slice(b"MZ"); put32(&mut b, 0x3c, 0x40); b[0x40..0x44].copy_from_slice(b"PE\0\0");
        put16(&mut b, 0x46, 1); put16(&mut b, 0x54, 240);
        let opt = 0x58; put16(&mut b, opt, if wide { 0x20b } else { 0x10b });
        let dirs = opt + if wide { 112 } else { 96 }; put32(&mut b, dirs - 4, 16); put32(&mut b, dirs + 8, 0x1000);
        let s = opt + 240; put32(&mut b, s + 8, 0x400); put32(&mut b, s + 12, 0x1000); put32(&mut b, s + 16, 0x400); put32(&mut b, s + 20, 0x400);
        for (i, d) in dlls.iter().enumerate() {
            let name = 0x200 + i * 32; put32(&mut b, 0x400 + i * 20 + 12, 0x1000 + name as u32);
            b[0x400 + name..0x400 + name + d.len()].copy_from_slice(d.as_bytes());
        }
        b
    }
    #[test] fn an_installed_web_view_is_told_from_a_removed_one() {
        assert!(has_version("HKEY_LOCAL_MACHINE\\X\r\n    pv    REG_SZ    131.0.2903.70\r\n"));
        assert!(!has_version("    pv    REG_SZ    0.0.0.0") && !has_version("") && !has_version("ERROR: The system was unable to find the key"));
    }
    /// Windows only: what this PC has, and the download with its signature check. Installs nothing.
    #[cfg(windows)]
    #[test] #[ignore] fn real_webview2() {
        println!("installed: {}", webview2_installed());
        let d = std::env::temp_dir().join("zest_webview2_test");
        let f = fetch_webview2(&crate::net::UreqHttp::new(), &d).unwrap();
        println!("downloaded {} bytes, signed by Microsoft", std::fs::metadata(&f).unwrap().len());
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test] fn a_games_missing_runtimes_are_found() {
        for wide in [false, true] { assert_eq!(imports(&program(wide, &["KERNEL32.dll", "VCRUNTIME140_1.dll"])), Some((wide, vec!["kernel32.dll".into(), "vcruntime140_1.dll".into()]))); }
        assert_eq!((imports(b"MZ"), imports(b"text")), (None, None));
        let d = std::env::temp_dir().join(format!("zest_runtime_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d);
        let (game, win) = (d.join("game"), d.join("windows"));
        std::fs::create_dir_all(game.join("__Installer/vc/vc2012Update3")).unwrap(); std::fs::create_dir_all(win.join("System32")).unwrap();
        std::fs::write(win.join("System32/kernel32.dll"), b"").unwrap(); std::fs::write(game.join("own.dll"), b"").unwrap();
        std::fs::write(game.join("Game.exe"), program(true, &["kernel32.dll", "own.dll", "api-ms-win-crt-heap-l1-1-0.dll", "vcruntime140_1.dll", "msvcp110.dll", "msvcr120.dll", "odd.dll"])).unwrap();
        let (wanted, other) = missing(&game, &win);
        // 2012 comes with the game
        assert_eq!(wanted.into_iter().collect::<Vec<_>>(), vec![(0, true), (1, true)]);
        assert_eq!(other.into_iter().collect::<Vec<_>>(), vec!["odd.dll".to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
