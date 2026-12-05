//! Zest replacing itself (Linux and macOS tarballs, the Windows zip; a Flatpak updates through `flatpak install`). The running program is
//! swapped for the downloaded one and a small supervisor, the *old* copy of the program started in watch mode, makes sure the new one comes up:
//!  1. the new program is taken out of the download, put next to the running one and asked its version (`--version`) before anything is touched;
//!  2. the running program is copied to `<name>-old`, replaced by the new one (the old file is renamed aside first, which Windows allows for a running image),
//!     `.rollback/pending.json` is written (the same handshake `rollback_marker` answers: the new program deletes it once its first page is drawn);
//!  3. the old copy is started as `--zest-watch` and the app quits. The watchdog starts the new program; if it exits with an error before it has deleted
//!     the marker, twice, the old program is put back, the version goes to `.rollback/failed.json` (never offered again) and the old program is started.
//!     A program that exits cleanly, or is still running three minutes later without having cleared the marker, is left alone (a slow start is not a failure).
//! The data folder is rolled back too: `rollback_data::snapshot` before the swap, `rollback_data::restore` with the old program (a new version that
//! damaged the library on its first start must not leave the old one reading the damage).
//! The Windows installer has its own supervisor (`begin_setup_update` / `watch_setup`): the old program, copied into `.rollback/code`, runs the
//! installer itself, then judges the new version the same way and on two failures puts the old program files, the uninstall entry's version and the data back.
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const ATTEMPTS: usize = 2;
pub const HANG_LIMIT: Duration = Duration::from_secs(180);

/// `<stem>-<tag><ext>` beside `exe`: `zest` -> `zest-old`, `Zest.exe` -> `Zest-old.exe`. In a macOS app the copies go in `.<App>.app-update` beside the
/// app instead: the app is re-signed while they exist, and a file inside it that is deleted later leaves its seal broken ("a sealed resource is missing").
pub fn sibling(exe: &Path, tag: &str) -> PathBuf {
    let stem = exe.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "zest".into());
    let ext = exe.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let name = format!("{stem}-{tag}{ext}");
    if let Some(dir) = bundle_keep_dir(exe) { let _ = std::fs::create_dir_all(&dir); return dir.join(name); }
    exe.with_file_name(name)
}
/// Where a macOS app's update copies are kept (see `sibling`); None outside an app.
fn bundle_keep_dir(exe: &Path) -> Option<PathBuf> {
    let app = app_bundle_of(exe)?;
    Some(app.parent()?.join(format!(".{}-update", app.file_name()?.to_string_lossy())))
}
fn marker(root: &Path) -> PathBuf { root.join(".rollback/pending.json") }
fn now() -> f64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()) }

/// Removes the leftovers of an earlier swap (`-old`, `-replaced`, `-failed`, the installer supervisor's copy in `.rollback/code`) once no update is in flight.
/// Windows refuses while the watchdog still runs: tried again next start.
pub fn cleanup(root: &Path, exe: &Path) {
    if marker(root).exists() { return; }
    for t in ["old", "replaced", "failed"] {
        let _ = std::fs::remove_file(sibling(exe, t));
        for name in companions() { let _ = std::fs::remove_file(sibling(&exe.with_file_name(name), t)); }
    }
    if let Some(d) = bundle_keep_dir(exe) { let _ = std::fs::remove_dir(d); }   // only once empty
    for d in ["code", "stage"] { let _ = std::fs::remove_dir_all(root.join(".rollback").join(d)); }
}
fn log(root: &Path, msg: &str) { crate::rollback_marker::log(root, msg); }
/// Copies the data folder for a rollback; a failure is logged and the update goes on with only the program protected (a missing safety net never blocks an update).
fn snapshot_data(root: &Path) -> bool {
    match crate::rollback_data::snapshot(root) {
        Ok(n) => { log(root, &format!("data snapshot: {n} file(s)")); true }
        Err(e) => { log(root, &format!("data snapshot failed, the update goes on without it: {e}")); false }
    }
}
fn restore_data(root: &Path) -> bool {
    match crate::rollback_data::restore(root) {
        Ok(0) => { log(root, "no data snapshot to restore"); false }
        Ok(n) => { log(root, &format!("data restored: {n} file(s)")); true }
        Err(e) => { log(root, &format!("data restore failed: {e}")); false }
    }
}

/// The sign-in helper (`zest-login`) sits next to the program and is updated with it. Name of its file.
pub fn helper_name() -> &'static str { if cfg!(windows) { "zest-login.exe" } else { "zest-login" } }
/// Where the helper lives for a program at `exe`.
pub fn helper_beside(exe: &Path) -> PathBuf { exe.with_file_name(helper_name()) }
/// The other programs that sit next to Zest and are updated and rolled back with it: the sign-in helper and the video player.
pub fn companions() -> [&'static str; 2] { [helper_name(), crate::ffmpeg::program_name()] }

fn find_named(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() { if let Some(f) = find_named(&p, names) { return Some(f); } }
        else if let Some(n) = p.file_name().map(|n| n.to_string_lossy().to_lowercase()) { if names.contains(&n.as_str()) { return Some(p); } }
    }
    None
}
fn find_program(dir: &Path) -> Option<PathBuf> { find_named(dir, &["zest", "zest.exe"]) }

/// Puts the download's copy of a companion program (`companions`) in place of the installed one (the old one is kept as `-old` for a rollback).
/// They only run while in use, so they are normally free to replace; a failure here is reported to the caller but never stops the update (the old one stays).
fn swap_companion(target: &Path, found: &Path) -> Result<(), String> {
    let name = target.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let new = sibling(target, "new");
    std::fs::copy(found, &new).map_err(|e| format!("{name}: {e}"))?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)); }
    let (old, replaced) = (sibling(target, "old"), sibling(target, "replaced"));
    let _ = std::fs::remove_file(&old);
    if target.exists() { std::fs::copy(target, &old).map_err(|e| { let _ = std::fs::remove_file(&new); format!("{name}: {e}") })?; }
    let _ = std::fs::remove_file(&replaced);
    if target.exists() { std::fs::rename(target, &replaced).map_err(|e| { let _ = std::fs::remove_file(&new); format!("{name}: {e}") })?; }
    if let Err(e) = std::fs::rename(&new, target) { let _ = std::fs::rename(&replaced, target); return Err(format!("{name}: {e}")); }
    #[cfg(unix)] { let _ = std::fs::remove_file(&replaced); }
    Ok(())
}
/// A rollback puts the old companion programs back too (those this update replaced), so they stay a set with the program.
fn restore_companions(exe: &Path) {
    for name in companions() {
        let target = exe.with_file_name(name); let old = sibling(&target, "old");
        if !old.exists() { continue; }
        let _ = std::fs::remove_file(&target);
        if std::fs::copy(&old, &target).is_ok() {
            #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)); }
        }
    }
}

/// Runs `program --version` (ten seconds at most) and returns what it printed.
pub fn ask_version(program: &Path) -> Result<String, String> {
    let mut child = { use crate::proc::Hide; Command::new(program).arg("--version").hidden().stdin(Stdio::null()) }.stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| format!("The new program would not start: {e}"))?;
    let t0 = Instant::now();
    loop {
        match child.try_wait() { Ok(Some(_)) => break, Ok(None) if t0.elapsed() < Duration::from_secs(10) => std::thread::sleep(Duration::from_millis(50)), _ => { let _ = child.kill(); return Err("The new program did not answer.".into()); } }
    }
    let mut s = String::new(); use std::io::Read; if let Some(mut o) = child.stdout.take() { let _ = o.read_to_string(&mut s); }
    Ok(s.trim().to_string())
}

/// Swaps the running program for the one in `archive` (a tar.gz or zip from a release) and starts the watchdog. On Ok the caller must quit at once.
pub fn install(root: &Path, archive: &Path, to_version: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe.canonicalize().unwrap_or(exe);
    // Windows hands back `\\?\C:\...`: fine for the system, ugly in a process list and in the paths the supervisor is given
    let exe = exe.to_string_lossy().strip_prefix(r"\\?\").map(PathBuf::from).unwrap_or(exe);
    install_at(&exe, root, archive, to_version, true)
}

/// `install` for an explicit program path; `start_watchdog` false is for tests (the watchdog is the program itself).
pub fn install_at(exe: &Path, root: &Path, archive: &Path, to_version: &str, start_watchdog: bool) -> Result<(), String> {
    let exe = exe.to_path_buf();
    let dir = exe.parent().ok_or("Zest does not know where it is installed.")?;
    let stage = root.join(".rollback/stage"); let _ = std::fs::remove_dir_all(&stage); std::fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
    crate::archive::extract(archive, &stage, &mut |_, _| {}, &|| false)?;
    let found = find_program(&stage).ok_or("The download has no Zest program in it.")?;
    let new = sibling(&exe, "new");
    std::fs::copy(&found, &new).map_err(|e| format!("Zest cannot write next to itself ({}): {e}. Install the download yourself.", dir.display()))?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)); }
    let others: Vec<(&str, PathBuf)> = companions().into_iter().filter_map(|name| {
        let found = find_named(&stage, &[name])?;
        let keep = root.join(".rollback").join(format!("{name}.new"));
        std::fs::copy(&found, &keep).is_ok().then_some((name, keep))
    }).collect();
    let _ = std::fs::remove_dir_all(&stage);
    let said = ask_version(&new).inspect_err(|_| { let _ = std::fs::remove_file(&new); })?;
    if !said.contains(to_version) { let _ = std::fs::remove_file(&new); return Err(format!("The download says it is \"{said}\", not {to_version}; nothing was changed.")); }
    log(root, &format!("update {} -> {to_version}: swapping {}", crate::updater::VERSION, exe.display()));
    let data = snapshot_data(root);
    let (old, replaced) = (sibling(&exe, "old"), sibling(&exe, "replaced"));
    std::fs::copy(&exe, &old).map_err(|e| format!("Could not keep a copy of this version: {e}"))?;
    let _ = std::fs::remove_file(&replaced);
    std::fs::rename(&exe, &replaced).map_err(|e| { let _ = std::fs::remove_file(&new); format!("Could not replace the running program: {e}") })?;
    if let Err(e) = std::fs::rename(&new, &exe) { let _ = std::fs::rename(&replaced, &exe); return Err(format!("Could not put the new program in place: {e}")); }
    #[cfg(unix)] { let _ = std::fs::remove_file(&replaced); }   // a running program's file can be deleted here; Windows leaves it for the next start (`cleanup`)
    for (name, found) in others { if let Err(e) = swap_companion(&exe.with_file_name(name), &found) { eprintln!("zest update: {e} (the old one stays)"); } let _ = std::fs::remove_file(&found); }
    resign_app_bundle(&exe);
    let _ = std::fs::create_dir_all(root.join(".rollback"));
    let pending = json!({ "old_token": crate::rollback_marker::token(), "started": now(), "to": to_version, "kind": "zest-binary", "data": data });
    std::fs::write(marker(root), pending.to_string()).map_err(|e| format!("Could not write the update marker: {e}"))?;
    if !start_watchdog { return Ok(()); }
    let mut w = Command::new(&old);
    w.arg("--zest-watch").arg(&exe).arg(&old).arg(root).arg(std::process::id().to_string()).arg(to_version).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)] { use std::os::unix::process::CommandExt; w.process_group(0); }
    #[cfg(windows)] { use std::os::windows::process::CommandExt; w.creation_flags(0x0000_0008 | 0x0800_0000); }
    w.spawn().map_err(|e| format!("Could not start the update supervisor: {e}"))?;
    Ok(())
}

#[cfg(unix)] fn alive(pid: u32) -> bool { unsafe { libc::kill(pid as i32, 0) == 0 } }
#[cfg(not(unix))] fn alive(_pid: u32) -> bool { false }

/// The `.app` folder a macOS program file sits in (`.../Zest.app/Contents/MacOS/Zest` -> `.../Zest.app`), if it is in one.
pub fn app_bundle_of(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?; let contents = macos.parent()?; let app = contents.parent()?;
    let named = |p: &Path, n: &str| p.file_name().map_or(false, |f| f == n);
    (named(macos, "MacOS") && named(contents, "Contents") && app.extension().map_or(false, |e| e.eq_ignore_ascii_case("app"))).then(|| app.to_path_buf())
}

/// macOS: Zest.app carries an ad-hoc signature that also seals the other files in the app (zest-login, Info.plist). Swapping the program files in place
/// leaves that seal out of date, which Apple Silicon may refuse to start, so the app is signed again (ad hoc, as package/make-macos-app.sh does) after a
/// swap and after a rollback. `codesign` is part of macOS. A failure is only logged: the new program file still carries its own signature.
fn resign_app_bundle(exe: &Path) {
    if !cfg!(target_os = "macos") { return; }
    let Some(app) = app_bundle_of(exe) else { return };
    match Command::new("/usr/bin/codesign").args(["--force", "--deep", "--sign", "-"]).arg(&app).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).output() {
        Ok(o) if o.status.success() => {}
        Ok(o) => eprintln!("zest update: could not re-sign {}: {}", app.display(), String::from_utf8_lossy(&o.stderr).trim()),
        Err(e) => eprintln!("zest update: could not run codesign: {e}"),
    }
}

/// Starts `exe` up to `ATTEMPTS` times and judges each start. True = fine: it cleared the marker (drew its first page), quit cleanly, or is still
/// running after `hang` (a slow start is not a failure). False = every attempt exited with an error before clearing the marker.
fn starts_ok(exe: &Path, root: &Path, hang: Duration) -> bool {
    for n in 1..=ATTEMPTS {
        let Ok(mut child) = Command::new(exe).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { log(root, &format!("start {n}: could not start {}", exe.display())); std::thread::sleep(Duration::from_millis(500)); continue };
        let started = Instant::now();
        loop {
            if !marker(root).exists() { log(root, &format!("start {n}: healthy")); return true; }   // it drew its first page
            match child.try_wait() {
                Ok(Some(st)) => { if st.success() { log(root, &format!("start {n}: quit cleanly, left alone")); return true; } log(root, &format!("start {n} failed: {st}")); break; }
                Ok(None) if started.elapsed() >= hang => { log(root, &format!("start {n}: still starting after {}s, left alone", hang.as_secs())); return true; }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => break,
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    false
}
fn wait_gone(old_pid: u32, settle: Duration) {
    let t0 = Instant::now();
    while alive(old_pid) && t0.elapsed() < settle { std::thread::sleep(Duration::from_millis(100)); }
    std::thread::sleep(Duration::from_millis(300));
}
/// After a rollback: the data back, the record written (notice + never offered again), the update marker gone, the old version started.
fn finish_rollback(exe: &Path, root: &Path, to_version: &str) {
    let data = restore_data(root);
    crate::rollback_marker::write_rolled_back(root, to_version, crate::updater::VERSION, data);
    let _ = std::fs::remove_file(marker(root));
    log(root, &format!("rolled back to {}; starting it", crate::updater::VERSION));
    let _ = Command::new(exe).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
}

/// The watchdog (`zest --zest-watch <exe> <old copy> <data folder> <old pid> <version>`): returns the process exit code. `settle` is how long to wait for the old
/// program to be gone, `hang` the point after which a program that never cleared the marker is left alone. It is the OLD program (its VERSION is the one to go back to).
pub fn watch(exe: &Path, old: &Path, root: &Path, old_pid: u32, to_version: &str, settle: Duration, hang: Duration) -> i32 {
    wait_gone(old_pid, settle);
    log(root, &format!("watching the first start of {to_version}"));
    if starts_ok(exe, root, hang) { return 0; }
    // two failures: put the old program back
    log(root, &format!("{to_version} failed to start {ATTEMPTS} times: rolling back"));
    let failed = sibling(exe, "failed");
    let _ = std::fs::remove_file(&failed);
    let _ = std::fs::rename(exe, &failed);
    if let Err(e) = std::fs::copy(old, exe) { log(root, &format!("could not put the old program back: {e}")); return 1; }
    restore_companions(exe);
    resign_app_bundle(exe);
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(exe, std::fs::Permissions::from_mode(0o755)); }
    finish_rollback(exe, root, to_version);
    0
}

/// Windows, a copy installed by Zest-Setup.exe: prepares the supervised update and starts the supervisor. The running program and its sign-in helper are
/// copied into `.rollback/code` (the supervisor runs from there, outside the files the installer replaces), the data is copied, the marker written, and
/// `.rollback/code/Zest.exe --zest-watch-setup ...` started. On Ok the caller must quit at once: the supervisor waits for it, then runs the installer.
pub fn begin_setup_update(root: &Path, installer: &Path, to_version: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe.to_string_lossy().strip_prefix(r"\\?\").map(PathBuf::from).unwrap_or(exe);
    let code = root.join(".rollback/code");
    let _ = std::fs::remove_dir_all(&code);
    std::fs::create_dir_all(&code).map_err(|e| format!("Could not make {}: {e}", code.display()))?;
    let name = exe.file_name().ok_or("Zest does not know its own file name.")?;
    std::fs::copy(&exe, code.join(name)).map_err(|e| format!("Could not keep a copy of this version: {e}"))?;
    for other in companions() {
        let p = exe.with_file_name(other);
        if p.exists() { std::fs::copy(&p, code.join(other)).map_err(|e| format!("Could not keep a copy of {other}: {e}"))?; }
    }
    log(root, &format!("update {} -> {to_version} through the installer {}", crate::updater::VERSION, installer.display()));
    let data = snapshot_data(root);
    let pending = json!({ "old_token": crate::rollback_marker::token(), "started": now(), "to": to_version, "kind": "zest-setup", "data": data });
    std::fs::write(marker(root), pending.to_string()).map_err(|e| format!("Could not write the update marker: {e}"))?;
    let mut w = Command::new(code.join(name));
    w.arg("--zest-watch-setup").arg(installer).arg(&exe).arg(root).arg(std::process::id().to_string()).arg(to_version).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)] { use std::os::unix::process::CommandExt; w.process_group(0); }
    #[cfg(windows)] { use std::os::windows::process::CommandExt; w.creation_flags(0x0000_0008 | 0x0800_0000); }
    if let Err(e) = w.spawn() { let _ = std::fs::remove_file(marker(root)); let _ = crate::rollback_data::restore(root); return Err(format!("Could not start the update supervisor: {e}")); }
    Ok(())
}

/// The uninstall entry Zest-Setup.exe writes (per user; `AppId` in package/zest.iss). A rollback sets its version back.
pub const SETUP_UNINSTALL_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\{6F3B2C1E-8A4D-4E7F-9B2A-5D1C0E9F7A36}_is1";

/// The installer supervisor (`Zest.exe --zest-watch-setup <installer> <installed exe> <data folder> <old pid> <version>`), run from `.rollback/code` by the
/// OLD program. Waits for the old program to quit, runs the installer silently (with `/NOSTART=1`: the supervisor starts Zest, not the installer), judges
/// the new version's first start and on two failures puts the old program, its helper, the uninstall entry's version and the data back.
/// `code` is the folder holding the old program files (the supervisor's own folder, `.rollback/code`).
pub fn watch_setup(installer: &Path, exe: &Path, code: &Path, root: &Path, old_pid: u32, to_version: &str, settle: Duration, hang: Duration) -> i32 {
    wait_gone(old_pid, settle);
    let mut c = Command::new(installer);
    c.args(setup_args()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    log(root, &format!("running the installer {}", installer.display()));
    match c.status() {
        Ok(st) if st.success() => log(root, "installer finished"),
        r => {
            // Inno Setup undoes a failed install itself: the old program is still in place
            log(root, &format!("the installer failed ({}); the old version stays", r.map(|s| s.to_string()).unwrap_or_else(|e| e.to_string())));
            let _ = std::fs::remove_file(marker(root)); let _ = std::fs::remove_dir_all(crate::rollback_data::dir(root));
            let _ = Command::new(exe).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
            return 0;
        }
    }
    log(root, &format!("watching the first start of {to_version}"));
    if starts_ok(exe, root, hang) { return 0; }
    log(root, &format!("{to_version} failed to start {ATTEMPTS} times: rolling back"));
    let name = exe.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    let failed = sibling(exe, "failed");
    let _ = std::fs::remove_file(&failed);
    let _ = std::fs::rename(exe, &failed);
    if let Err(e) = std::fs::copy(code.join(&name), exe) { log(root, &format!("could not put the old program back: {e}")); let _ = std::fs::rename(&failed, exe); return 1; }
    for other in companions() {
        let saved = code.join(other);
        if saved.exists() { let p = exe.with_file_name(other); let _ = std::fs::remove_file(&p); if let Err(e) = std::fs::copy(&saved, &p) { log(root, &format!("could not put the old {other} back: {e}")); } }
    }
    set_uninstall_version(root, crate::updater::VERSION);
    finish_rollback(exe, root, to_version);
    0
}
/// The installer's arguments when the supervisor runs it: silent, and `/NOSTART=1` so it does not start Zest itself.
pub fn setup_args() -> Vec<String> { let mut a = crate::updater::setup_silent_args(); a.push("/NOSTART=1".into()); a }
fn set_uninstall_version(root: &Path, version: &str) {
    if !cfg!(windows) { return; }
    let r = { use crate::proc::Hide; Command::new("reg").args(["add", SETUP_UNINSTALL_KEY, "/v", "DisplayVersion", "/d", version, "/f"]).hidden().stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status() };
    log(root, &format!("uninstall entry version set back to {version}: {}", r.map(|s| s.success().to_string()).unwrap_or_else(|e| e.to_string())));
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn tmp(tag: &str) -> PathBuf { let d = std::env::temp_dir().join(format!("zest_su_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(d.join("root/.rollback")).unwrap(); d }
    fn script(p: &Path, body: &str) { std::fs::write(p, format!("#!/bin/sh\n{body}\n")).unwrap(); std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap(); }
    fn wait_for(p: &Path) -> bool { for _ in 0..100 { if p.exists() { return true; } std::thread::sleep(Duration::from_millis(50)); } false }

    #[test] fn the_app_bundle_is_found_only_for_a_program_inside_one() {
        assert_eq!(app_bundle_of(Path::new("/Users/r/Applications/Zest.app/Contents/MacOS/Zest")), Some(PathBuf::from("/Users/r/Applications/Zest.app")));
        assert_eq!(app_bundle_of(Path::new("/home/r/.local/share/zest/app/zest")), None);
        assert_eq!(app_bundle_of(Path::new("/x/Contents/MacOS/Zest")), None, "Contents/MacOS outside an .app is not a bundle");
    }
    #[test] fn names_go_before_the_extension() {
        assert_eq!(sibling(Path::new("/a/zest"), "old"), Path::new("/a/zest-old")); assert_eq!(sibling(Path::new("C:/z/Zest.exe"), "new"), Path::new("C:/z/Zest-new.exe"));
    }
    #[test] fn a_mac_app_keeps_its_update_copies_outside_the_app() {
        // inside Zest.app they would be sealed by the re-sign, then deleted, leaving the signature broken
        let d = tmp("bundle"); let exe = d.join("Zest.app/Contents/MacOS/Zest");
        let keep = d.join(".Zest.app-update");
        assert_eq!(sibling(&exe, "old"), keep.join("Zest-old"));
        assert_eq!(sibling(&helper_beside(&exe), "old").parent(), Some(keep.as_path()), "the sign-in helper's copy too");
        assert!(keep.is_dir());
        let root = d.join("root"); std::fs::create_dir_all(&root).unwrap();
        cleanup(&root, &exe); assert!(!keep.exists(), "an empty keep folder goes with the leftovers");
    }
    #[test] fn a_new_program_that_fails_twice_is_replaced_by_the_old_one_and_never_offered_again() {
        let d = tmp("fail"); let root = d.join("root");
        let (exe, old) = (d.join("zest"), d.join("zest-old"));
        script(&exe, "exit 3");                                  // the broken new version
        script(&old, &format!("echo old > {}/ran-old", d.display()));
        // the update had replaced the sign-in helper too: its old copy is put back with the program
        script(&helper_beside(&exe), "echo new-helper"); script(&sibling(&helper_beside(&exe), "old"), "echo old-helper");
        std::fs::write(marker(&root), r#"{"old_token":"x"}"#).unwrap();
        assert_eq!(watch(&exe, &old, &root, 0, "9.9.9", Duration::from_millis(10), Duration::from_secs(5)), 0);
        assert!(wait_for(&d.join("ran-old")), "the old program was started again");
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), std::fs::read_to_string(&old).unwrap(), "the old program is back in place");
        assert!(!marker(&root).exists() && sibling(&exe, "failed").exists());
        assert_eq!(std::fs::read_to_string(root.join(".rollback/failed.json")).unwrap(), r#"["9.9.9"]"#);
        assert_eq!(crate::rollback_marker::take_notice(&root).map(|n| (n.failed, n.back_to)), Some(("9.9.9".to_string(), crate::updater::VERSION.to_string())));
        assert!(std::fs::read_to_string(helper_beside(&exe)).unwrap().contains("old-helper"), "the old sign-in helper is back");
    }
    fn library(root: &Path, name: &str) { let c = rusqlite::Connection::open(root.join("games_1.db")).unwrap(); c.execute_batch(&format!("CREATE TABLE IF NOT EXISTS games(name TEXT); DELETE FROM games; INSERT INTO games VALUES ('{name}');")).unwrap(); }
    fn library_name(root: &Path) -> String { rusqlite::Connection::open(root.join("games_1.db")).unwrap().query_row("SELECT name FROM games", [], |r| r.get(0)).unwrap() }
    /// a broken new version that damages the library before it dies (sqlite3 may be missing: then it only damages state.json)
    fn damaging(root: &Path) -> String { format!("echo broken > {r}/state.json; sqlite3 {r}/games_1.db \"UPDATE games SET name='Broken'\" 2>/dev/null; exit 3", r = root.display()) }
    #[test] fn a_rollback_also_puts_the_library_back() {
        let d = tmp("data"); let root = d.join("root");
        let (exe, old) = (d.join("zest"), d.join("zest-old"));
        library(&root, "Before"); std::fs::write(root.join("state.json"), "{}").unwrap();
        crate::rollback_data::snapshot(&root).unwrap();
        script(&exe, &damaging(&root)); script(&old, "true");
        std::fs::write(marker(&root), r#"{"old_token":"x"}"#).unwrap();
        assert_eq!(watch(&exe, &old, &root, 0, "9.9.9", Duration::from_millis(10), Duration::from_secs(5)), 0);
        assert_eq!(library_name(&root), "Before"); assert_eq!(std::fs::read_to_string(root.join("state.json")).unwrap(), "{}");
        assert_eq!(crate::rollback_marker::take_notice(&root).map(|n| n.data_restored), Some(true));
        assert!(crate::rollback_marker::take_log(&root).unwrap().contains("data restored: 2 file(s)"));
    }
    #[test] fn the_installer_supervisor_runs_the_installer_and_rolls_everything_back_when_the_new_version_fails() {
        let d = tmp("setup"); let root = d.join("root"); let code = root.join(".rollback/code"); std::fs::create_dir_all(&code).unwrap();
        let exe = d.join("Zest"); script(&exe, "echo old version");
        script(&helper_beside(&exe), "echo old helper");
        std::fs::copy(&exe, code.join("Zest")).unwrap(); std::fs::copy(helper_beside(&exe), code.join(helper_name())).unwrap();
        library(&root, "Before"); crate::rollback_data::snapshot(&root).unwrap();
        // the "installer" writes a broken program and helper over the old ones and records the arguments it was given
        let installer = d.join("setup");
        let broken = d.join("broken"); script(&broken, &damaging(&root));
        script(&installer, &format!("echo \"$@\" > {d}/args; cp {b} {e}; echo new helper > {h}", d = d.display(), b = broken.display(), e = exe.display(), h = helper_beside(&exe).display()));
        std::fs::write(marker(&root), r#"{"old_token":"x"}"#).unwrap();
        assert_eq!(watch_setup(&installer, &exe, &code, &root, 0, "9.9.9", Duration::from_millis(10), Duration::from_secs(5)), 0);
        assert!(std::fs::read_to_string(d.join("args")).unwrap().contains("/VERYSILENT") && std::fs::read_to_string(d.join("args")).unwrap().contains("/NOSTART=1"));
        assert_eq!(ask_version(&exe).unwrap(), "old version", "the old program is back");
        assert!(std::fs::read_to_string(helper_beside(&exe)).unwrap().contains("old helper"));
        assert_eq!(library_name(&root), "Before");
        assert!(!marker(&root).exists());
        assert_eq!(crate::rollback_marker::take_notice(&root).map(|n| n.failed), Some("9.9.9".into()));
        assert_eq!(crate::updater::failed_versions(&root), vec!["9.9.9".to_string()]);
    }
    #[test] fn a_failed_installer_changes_nothing_and_a_good_update_is_left_alone() {
        let d = tmp("setup2"); let root = d.join("root"); let code = root.join(".rollback/code"); std::fs::create_dir_all(&code).unwrap();
        let exe = d.join("Zest"); script(&exe, &format!("touch {}/started", d.display())); std::fs::copy(&exe, code.join("Zest")).unwrap();
        library(&root, "Before"); crate::rollback_data::snapshot(&root).unwrap();
        let installer = d.join("setup"); script(&installer, "exit 5");
        std::fs::write(marker(&root), "{}").unwrap();
        assert_eq!(watch_setup(&installer, &exe, &code, &root, 0, "9.9.9", Duration::from_millis(10), Duration::from_secs(5)), 0);
        assert!(wait_for(&d.join("started")), "the old version is started again");
        assert!(!marker(&root).exists() && crate::updater::failed_versions(&root).is_empty(), "an install that never happened is not a failed version");
        // a good new version clears the marker: nothing is rolled back
        let _ = std::fs::remove_file(d.join("started"));
        crate::rollback_data::snapshot(&root).unwrap();
        script(&installer, &format!("printf '#!/bin/sh\\nrm -f {m}; touch {d}/new-ran\\n' > {e}", m = marker(&root).display(), d = d.display(), e = exe.display()));
        std::fs::write(marker(&root), "{}").unwrap();
        assert_eq!(watch_setup(&installer, &exe, &code, &root, 0, "9.9.9", Duration::from_millis(10), Duration::from_secs(5)), 0);
        assert!(d.join("new-ran").exists() && !d.join("started").exists());
        assert!(crate::rollback_marker::take_notice(&root).is_none());
    }
    #[test] fn a_program_that_clears_the_marker_is_left_alone() {
        let d = tmp("ok"); let root = d.join("root");
        let (exe, old) = (d.join("zest"), d.join("zest-old"));
        script(&exe, &format!("rm -f {}; sleep 1", marker(&root).display()));
        script(&old, &format!("touch {}/ran-old", d.display()));
        std::fs::write(marker(&root), "{}").unwrap();
        assert_eq!(watch(&exe, &old, &root, 0, "9.9.9", Duration::from_millis(10), Duration::from_secs(5)), 0);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!d.join("ran-old").exists() && !root.join(".rollback/failed.json").exists());
    }
    #[test] fn a_clean_exit_or_a_slow_start_is_not_a_failure() {
        let d = tmp("clean"); let root = d.join("root");
        let (exe, old) = (d.join("zest"), d.join("zest-old"));
        script(&exe, "exit 0"); script(&old, &format!("touch {}/ran-old", d.display()));
        std::fs::write(marker(&root), "{}").unwrap();
        assert_eq!(watch(&exe, &old, &root, 0, "9.9.9", Duration::from_millis(10), Duration::from_secs(5)), 0);
        assert!(!d.join("ran-old").exists());
        script(&exe, "sleep 3");
        assert_eq!(watch(&exe, &old, &root, 0, "9.9.9", Duration::from_millis(10), Duration::from_millis(400)), 0);
        assert!(!d.join("ran-old").exists(), "alive past the limit with the marker still there: left alone");
    }
    #[test] fn an_update_is_taken_from_a_tarball_checked_swapped_in_and_marked() {
        let d = tmp("inst"); let root = d.join("root");
        let exe = d.join("zest"); script(&exe, "echo Zest 1.0.0");
        let pack = d.join("pack/zest-9.9.9-linux-x86_64"); std::fs::create_dir_all(&pack).unwrap(); script(&pack.join("zest"), "echo Zest 9.9.9"); script(&pack.join("zest-login"), "echo helper 9.9.9"); std::fs::write(pack.join("README.txt"), "hi").unwrap();
        script(&pack.join("zest-ffmpeg"), "echo player 2");
        script(&d.join("zest-login"), "echo helper 1.0.0");
        let tgz = d.join("zest-9.9.9-linux-x86_64.tar.gz");
        assert!(Command::new("tar").arg("-C").arg(d.join("pack")).arg("-czf").arg(&tgz).arg("zest-9.9.9-linux-x86_64").status().unwrap().success());
        // a download that is not the version the release says changes nothing
        assert!(install_at(&exe, &root, &tgz, "8.8.8", false).unwrap_err().contains("nothing was changed"));
        assert_eq!(ask_version(&exe).unwrap(), "Zest 1.0.0"); assert!(!marker(&root).exists() && !sibling(&exe, "old").exists());
        install_at(&exe, &root, &tgz, "9.9.9", false).unwrap();
        assert_eq!(ask_version(&exe).unwrap(), "Zest 9.9.9", "the new program is in place");
        assert_eq!(ask_version(&sibling(&exe, "old")).unwrap(), "Zest 1.0.0", "the old one is kept");
        assert!(marker(&root).exists()); assert!(!sibling(&exe, "new").exists());
        assert_eq!(ask_version(&helper_beside(&exe)).unwrap(), "helper 9.9.9", "the sign-in helper is updated with the program");
        assert_eq!(ask_version(&sibling(&helper_beside(&exe), "old")).unwrap(), "helper 1.0.0", "and its old copy is kept for a rollback");
        assert!(!sibling(&helper_beside(&exe), "new").exists());
        assert_eq!(ask_version(&d.join("zest-ffmpeg")).unwrap(), "player 2", "a video player the old version did not have is added");
        cleanup(&root, &exe); assert!(sibling(&helper_beside(&exe), "old").exists(), "an update still in flight keeps its rollback copies");
        std::fs::remove_file(marker(&root)).unwrap(); cleanup(&root, &exe);
        assert!(!sibling(&helper_beside(&exe), "old").exists() && !sibling(&exe, "old").exists(), "once healthy the leftovers go");
        // a download with no program in it
        let empty = d.join("empty/x"); std::fs::create_dir_all(&empty).unwrap(); std::fs::write(empty.join("a.txt"), "x").unwrap();
        let t2 = d.join("e.tar.gz"); assert!(Command::new("tar").arg("-C").arg(d.join("empty")).arg("-czf").arg(&t2).arg("x").status().unwrap().success());
        assert!(install_at(&exe, &root, &t2, "9.9.9", false).unwrap_err().contains("no Zest program"));
    }
    #[test] fn the_version_the_program_prints_is_checked_before_anything_changes() {
        let d = tmp("ver"); let p = d.join("p"); script(&p, "echo Zest 1.2.3");
        assert_eq!(ask_version(&p).unwrap(), "Zest 1.2.3");
        assert!(ask_version(&d.join("missing")).is_err());
    }
}
