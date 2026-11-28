//! The Flatpak update rollback. Inside the sandbox Zest cannot replace or supervise itself, so the OLD version prepares everything before
//! `flatpak install` and hands the watching to a shell script on the host (PlayDate's design, verified there on a Deck):
//!  1. `prepare`: the installed commit is copied into a small local OSTree repository `.rollback/repo` (+ `repo.ref`; `flatpak build-commit-from`,
//!     about 3 s, no `ostree` command needed), the data is copied (`rollback_data`), the marker written.
//!  2. after the install, `start_watchdog` runs `WATCHDOG_SH` on the host, detached from the sandbox (setsid: otherwise the old sandbox stays alive).
//!  3. The new version's first start can come from RESTART NOW, Steam (Game Mode) or the menu, so the script cannot get its exit code. Instead the new
//!     version writes a line to `.rollback/starts` early in every start (`rollback_marker::note_start`), and clears the marker once it shows its first page.
//!     A start whose instance is gone (`flatpak ps`) while the marker is still there failed. After a failed first start the script starts it once more itself;
//!     two failures: the old version is installed back from `.rollback/repo` through a temporary remote, the data restored, the old version started.
//! `--user` installs only (a system install needs a password prompt a background script cannot answer).
use std::path::Path;

/// The watchdog, run on the host: `sh watchdog.sh BASE APP LAUNCH NEW OLD`. POSIX sh, because a host is not guaranteed a python3.
pub const WATCHDOG_SH: &str = r#"#!/bin/sh
BASE="$1"; APP="$2"; LAUNCH="$3"; NEW="$4"; OLD="$5"
RB="$BASE/.rollback"; LOG="$RB/watchdog.log"
say() { printf '%s %s\n' "$(date +%s)" "$*" >> "$LOG"; }
pending() { [ -f "$RB/pending.json" ]; }
starts() { if [ -f "$RB/starts" ]; then wc -l < "$RB/starts" | tr -d ' '; else echo 0; fi; }
instances() { flatpak ps --columns=instance,application 2>/dev/null | awk -v a="$APP" '$2 == a { print $1 }'; }
new_running() { for i in $(instances); do case "$OLD_INST" in *" $i "*) ;; *) return 0 ;; esac; done; return 1; }
# a start was counted: 0 = fine (first page shown, or still starting after 180 s), 1 = its instance is gone with the marker still there
judge() {
    t=0; gone=0
    while :; do
        pending || return 0
        if new_running; then gone=0; else gone=$((gone + 1)); fi
        if [ "$gone" -ge 10 ]; then pending || return 0; return 1; fi
        [ "$t" -ge 360 ] && return 0
        sleep 0.5; t=$((t + 1))
    done
}
say "flatpak watchdog: $OLD -> $NEW"
OLD_INST=" $(instances | tr '\n' ' ') "
seen=$(starts)
# the first start: whoever makes it (RESTART NOW, Steam, the menu), within 12 hours
w=0
while [ "$(starts)" -le "$seen" ]; do
    pending || { say "marker cleared: the new version started fine"; exit 0; }
    sleep 1; w=$((w + 1))
    [ "$w" -ge 43200 ] && { say "no start within 12 hours: not watching any longer"; exit 0; }
done
seen=$(starts)
if judge; then say "start 1: fine"; exit 0; fi
say "start 1 failed"
OLD_INST=" $(instances | tr '\n' ' ') "
sh -c "$LAUNCH" >/dev/null 2>&1 &
w=0
while [ "$(starts)" -le "$seen" ]; do
    pending || { say "marker gone"; exit 0; }
    sleep 0.5; w=$((w + 1)); [ "$w" -ge 180 ] && break
done
if [ "$(starts)" -gt "$seen" ]; then
    if judge; then say "start 2: fine"; exit 0; fi
    say "start 2 failed"
else
    say "start 2 never happened"
fi
say "rolling back to $OLD"
flatpak kill "$APP" >/dev/null 2>&1
restored=0
if [ -f "$RB/repo.ref" ] && [ -d "$RB/repo" ]; then
    # flatpak refuses a commit older than the installed one ("Update is older than current version"): the old version's files are committed again,
    # unchanged, with the current time, so the way back is an update. --no-deps: the repo holds only the app; its runtime is installed, it was running
    REF="$(cat "$RB/repo.ref")"
    flatpak build-commit-from --force --timestamp=NOW --src-ref="$REF" "$RB/repo" "$REF" >> "$LOG" 2>&1 && flatpak build-update-repo "$RB/repo" >> "$LOG" 2>&1 || say "could not re-date the old version"
    flatpak remote-delete --user --force zest-rollback >/dev/null 2>&1
    if flatpak remote-add --user --no-gpg-verify zest-rollback "file://$RB/repo" >> "$LOG" 2>&1 \
       && flatpak install --user -y --noninteractive --reinstall --no-deps --no-related zest-rollback "$(cat "$RB/repo.ref")" >> "$LOG" 2>&1; then
        restored=1
    fi
    # the app now comes from this remote: it stays, disabled and unlisted like the remote a bundle install leaves (deleted, `flatpak update`
    # complains it is missing); the next bundle update moves the app to its own remote again
    flatpak remote-modify --user --disable --no-enumerate zest-rollback >> "$LOG" 2>&1
fi
if [ "$restored" != 1 ]; then
    say "the old version could not be installed back: leaving things as they are"
    rm -f "$RB/pending.json"
    exit 1
fi
data=false
if [ -d "$RB/data" ]; then
    for f in "$RB"/data/*.db; do
        [ -e "$f" ] || continue
        n=$(basename "$f"); rm -f "$BASE/$n-wal" "$BASE/$n-shm" "$BASE/$n-journal"
    done
    cp -p "$RB"/data/* "$BASE"/ && data=true && say "data restored"
fi
printf '{"failed": "%s", "back_to": "%s", "data_restored": %s, "at": %s}\n' "$NEW" "$OLD" "$data" "$(date +%s)" > "$RB/rolled_back.json"
rm -f "$RB/pending.json" "$RB/starts"
rm -rf "$RB/data" "$RB/repo" "$RB/repo.ref"
say "rolled back; starting $OLD"
sh -c "$LAUNCH" >/dev/null 2>&1 &
exit 0
"#;

fn host(args: &[&str]) -> Result<String, String> {
    let a: Vec<String> = args[1..].iter().map(|s| s.to_string()).collect();
    let (prog, a) = crate::sandbox::wrap(args[0], &a, None, &[], crate::sandbox::in_flatpak());
    let out = std::process::Command::new(prog).args(a).stdin(std::process::Stdio::null()).output().map_err(|e| format!("{}: {e}", args[0]))?;
    if !out.status.success() { return Err(format!("{} {}: {}", args[0], args.get(1).unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim())); }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// An empty archive-mode OSTree repository (what `ostree init --mode=archive` makes, without the ostree command): `flatpak build-commit-from` fills it.
pub fn make_empty_repo(path: &Path) -> std::io::Result<()> {
    for d in ["objects", "tmp", "extensions", "state", "refs/heads", "refs/mirrors", "refs/remotes"] { std::fs::create_dir_all(path.join(d))?; }
    std::fs::write(path.join("config"), "[core]\nrepo_version=1\nmode=archive-z2\n")
}

/// Before `flatpak install`: keeps the installed version in `.rollback/repo`, copies the data, writes the marker. Err = this update has no rollback
/// (the caller logs it and installs anyway); nothing half-made is left.
pub fn prepare(root: &Path, app_id: &str, to_version: &str) -> Result<(), String> {
    let rb = root.join(".rollback");
    let repo = rb.join("repo");
    let r = (|| {
        let origin = host(&["flatpak", "info", "--user", "--show-origin", app_id])?;
        let fref = host(&["flatpak", "info", "--user", "--show-ref", app_id])?;
        if origin.is_empty() || fref.is_empty() { return Err("not a --user install".to_string()); }
        let data_home = host(&["sh", "-c", "printf %s \"${XDG_DATA_HOME:-$HOME/.local/share}\""])?;
        let _ = std::fs::remove_dir_all(&repo);
        make_empty_repo(&repo).map_err(|e| e.to_string())?;
        let src = format!("--src-repo={data_home}/flatpak/repo");
        let sref = format!("--src-ref={origin}:{fref}");
        let repo_s = repo.to_string_lossy().to_string();
        host(&["flatpak", "build-commit-from", &src, &sref, &repo_s, &fref])?;
        host(&["flatpak", "build-update-repo", &repo_s])?;
        std::fs::write(rb.join("repo.ref"), &fref).map_err(|e| e.to_string())?;
        crate::rollback_marker::log(root, &format!("flatpak: kept {fref} from {origin} for a rollback"));
        let data = match crate::rollback_data::snapshot(root) { Ok(n) => { crate::rollback_marker::log(root, &format!("data snapshot: {n} file(s)")); true } Err(e) => { crate::rollback_marker::log(root, &format!("data snapshot failed: {e}")); false } };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let _ = std::fs::remove_file(rb.join("starts"));
        let pending = serde_json::json!({ "old_token": crate::rollback_marker::token(), "started": now, "to": to_version, "kind": "flatpak", "data": data });
        std::fs::write(rb.join("pending.json"), pending.to_string()).map_err(|e| e.to_string())
    })();
    if let Err(e) = &r { crate::rollback_marker::log(root, &format!("flatpak: no rollback for this update: {e}")); discard(root); }
    r
}

/// The install failed, or the watchdog could not be started: drop what `prepare` made.
pub fn discard(root: &Path) {
    let rb = root.join(".rollback");
    for f in ["pending.json", "repo.ref", "starts"] { let _ = std::fs::remove_file(rb.join(f)); }
    for d in ["repo", "data"] { let _ = std::fs::remove_dir_all(rb.join(d)); }
}

/// The command that starts this app again: through Steam when Steam started it (Game Mode), else `flatpak run`.
pub fn launch_command(app_id: &str, steam_game: Option<&str>) -> String {
    match steam_game.filter(|g| !g.is_empty() && *g != "0" && g.bytes().all(|b| b.is_ascii_digit())) { Some(g) => format!("steam steam://rungameid/{g}"), None => format!("flatpak run {app_id}") }
}

/// After a good install: writes the script and starts it on the host, detached, to watch the new version's first start.
pub fn start_watchdog(root: &Path, app_id: &str, launch: &str, to_version: &str) -> Result<(), String> {
    let script = root.join(".rollback/watchdog.sh");
    std::fs::write(&script, WATCHDOG_SH).map_err(|e| e.to_string())?;
    let args: Vec<String> = ["-c", "setsid \"$@\" >/dev/null 2>&1 </dev/null &", "sh", "sh"].iter().map(|s| s.to_string())
        .chain([script.to_string_lossy().to_string(), root.to_string_lossy().to_string(), app_id.to_string(), launch.to_string(), to_version.to_string(), crate::updater::VERSION.to_string()]).collect();
    let (prog, a) = crate::sandbox::wrap("sh", &args, None, &[], crate::sandbox::in_flatpak());
    std::process::Command::new(prog).args(a).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().map_err(|e| e.to_string())?;
    crate::rollback_marker::log(root, &format!("flatpak: watchdog started ({launch})"));
    Ok(())
}

/// The Flatpak update: keeps this version and the data (`prepare`), installs the bundle on the host for the user, then starts the watchdog. Err = not
/// installed (with what to do). A rollback that cannot be set up is logged and the update goes on without it (a missing safety net never blocks an update).
pub fn install_bundle(root: &Path, bundle: &Path, to_version: &str) -> Result<(), String> {
    let app_id = std::env::var("FLATPAK_ID").unwrap_or_else(|_| "io.github.robbyratpoison.Zest".into());
    let protected = prepare(root, &app_id, to_version).map_err(|e| crate::net::log(&format!("update: no rollback for this update ({e})"))).is_ok();
    let args = crate::updater::flatpak_install_args(bundle);
    let (prog, a) = crate::sandbox::wrap("flatpak", &args, None, &[], crate::sandbox::in_flatpak());
    let out = match std::process::Command::new(prog).args(a).stdin(std::process::Stdio::null()).output() {
        Ok(o) => o,
        Err(e) => { if protected { discard(root); } return Err(format!("Could not run flatpak: {e}")); }
    };
    if !out.status.success() {
        if protected { discard(root); }
        return Err(format!("flatpak could not install the update ({}). The file is at {}; a system-wide install needs: sudo flatpak install --system -y --reinstall {}", String::from_utf8_lossy(&out.stderr).trim(), bundle.display(), bundle.display()));
    }
    crate::net::log(&format!("update: {to_version} installed from {}", bundle.display()));
    if protected {
        let launch = launch_command(&app_id, std::env::var("SteamGameId").ok().as_deref());
        if let Err(e) = start_watchdog(root, &app_id, &launch, to_version) { crate::net::log(&format!("update: the rollback watchdog did not start ({e})")); discard(root); }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    /// A fake `flatpak` on PATH: `ps` lists the instances in `$FAKE/instances`, `install`/`kill`/remote commands are recorded in `$FAKE/calls`.
    fn fake_flatpak(d: &Path) -> PathBuf {
        let bin = d.join("bin"); std::fs::create_dir_all(&bin).unwrap();
        let f = bin.join("flatpak");
        std::fs::write(&f, format!(r#"#!/bin/sh
echo "$@" >> {d}/calls
case "$1" in
  ps) [ -f {d}/instances ] && cat {d}/instances ;;
  kill) rm -f {d}/instances ;;
esac
exit 0
"#, d = d.display())).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }
    fn setup(tag: &str) -> (PathBuf, PathBuf) {
        let d = std::env::temp_dir().join(format!("zest_fprb_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d);
        let root = d.join("root"); std::fs::create_dir_all(root.join(".rollback/repo")).unwrap();
        std::fs::write(root.join(".rollback/repo.ref"), "app/x.Zest/x86_64/master").unwrap();
        std::fs::write(root.join(".rollback/pending.json"), "{}").unwrap();
        std::fs::write(root.join("state.json"), "after").unwrap();
        crate::rollback_data::snapshot(&root).unwrap();   // holds state.json = "after" ... set the "before" content directly:
        std::fs::write(crate::rollback_data::dir(&root).join("state.json"), "before").unwrap();
        std::fs::write(d.join("instances"), "old1 x.Zest\n").unwrap();
        (d, root)
    }
    fn run(d: &Path, root: &Path, launch: &str) -> std::process::Child {
        let script = d.join("watchdog.sh"); std::fs::write(&script, WATCHDOG_SH).unwrap();
        let path = format!("{}:{}", fake_flatpak(d).display(), std::env::var("PATH").unwrap_or_default());
        std::process::Command::new("sh").arg(&script).arg(root).arg("x.Zest").arg(launch).arg("9.9.9").arg("1.0.0").env("PATH", path).spawn().unwrap()
    }
    fn wait(c: &mut std::process::Child, secs: u64) -> bool { let t = Instant::now(); while t.elapsed() < Duration::from_secs(secs) { if c.try_wait().unwrap().is_some() { return true; } std::thread::sleep(Duration::from_millis(100)); } false }
    fn start(d: &Path, root: &Path, inst: &str) { std::fs::write(d.join("instances"), format!("old1 x.Zest\n{inst} x.Zest\n")).unwrap(); use std::io::Write; let mut f = std::fs::OpenOptions::new().create(true).append(true).open(root.join(".rollback/starts")).unwrap(); writeln!(f, "tok-{inst}").unwrap(); }
    fn crash(d: &Path) { std::fs::write(d.join("instances"), "old1 x.Zest\n").unwrap(); }

    #[test] fn two_failed_starts_put_the_old_version_and_the_data_back() {
        let (d, root) = setup("fail");
        // the second start is the watchdog's own: LAUNCH records itself and "starts" an instance that crashes at once
        let launch = format!("echo launched >> {d}/launches; echo new2 x.Zest >> {d}/instances; echo tok2 >> {r}/.rollback/starts; sleep 1; printf 'old1 x.Zest\\n' > {d}/instances", d = d.display(), r = root.display());
        let mut c = run(&d, &root, &launch);
        std::thread::sleep(Duration::from_millis(1500));
        start(&d, &root, "new1"); std::thread::sleep(Duration::from_millis(1000)); crash(&d);
        assert!(wait(&mut c, 30), "the watchdog finishes");
        let calls = std::fs::read_to_string(d.join("calls")).unwrap();
        assert!(calls.contains("install --user -y --noninteractive --reinstall --no-deps --no-related zest-rollback app/x.Zest/x86_64/master"), "{calls}");
        assert!(calls.contains("remote-add --user --no-gpg-verify zest-rollback file://"));
        assert!(calls.contains("remote-modify --user --disable --no-enumerate zest-rollback"), "the remote the app now comes from is kept, disabled");
        assert!(calls.contains("build-commit-from --force --timestamp=NOW --src-ref=app/x.Zest/x86_64/master"), "the old version is re-dated before it is installed back: {calls}");
        assert_eq!(std::fs::read_to_string(root.join("state.json")).unwrap(), "before", "the data is back");
        assert!(!root.join(".rollback/pending.json").exists() && !root.join(".rollback/repo").exists());
        let n = crate::rollback_marker::take_notice(&root).unwrap();
        assert_eq!((n.failed.as_str(), n.back_to.as_str(), n.data_restored), ("9.9.9", "1.0.0", true));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(std::fs::read_to_string(d.join("launches")).unwrap().lines().count(), 2, "started once more as the second try, then the old version");
    }
    #[test] fn a_start_that_shows_its_first_page_is_left_alone() {
        let (d, root) = setup("ok");
        let mut c = run(&d, &root, &format!("echo launched >> {}/launches", d.display()));
        std::thread::sleep(Duration::from_millis(1500));
        start(&d, &root, "new1"); std::thread::sleep(Duration::from_millis(800));
        std::fs::remove_file(root.join(".rollback/pending.json")).unwrap();   // what mark_healthy does
        assert!(wait(&mut c, 15));
        assert!(!d.join("launches").exists() && root.join(".rollback/rolled_back.json").exists() == false);
        assert!(!std::fs::read_to_string(d.join("calls")).unwrap().contains("install"));
        assert!(std::fs::read_to_string(root.join(".rollback/watchdog.log")).unwrap().contains("start 1: fine"));
    }
    #[test] fn a_failed_first_start_followed_by_a_good_second_one_is_fine() {
        let (d, root) = setup("second");
        let launch = format!("echo new2 x.Zest >> {d}/instances; echo tok2 >> {r}/.rollback/starts; sleep 1; rm -f {r}/.rollback/pending.json", d = d.display(), r = root.display());
        let mut c = run(&d, &root, &launch);
        std::thread::sleep(Duration::from_millis(1500));
        start(&d, &root, "new1"); std::thread::sleep(Duration::from_millis(800)); crash(&d);
        assert!(wait(&mut c, 30));
        assert!(!std::fs::read_to_string(d.join("calls")).unwrap().contains("install"));
        assert_eq!(std::fs::read_to_string(root.join("state.json")).unwrap(), "after", "nothing restored");
    }
    #[test] fn the_launch_command_goes_through_steam_only_for_a_real_game_id() {
        assert_eq!(launch_command("a.b", Some("123")), "steam steam://rungameid/123");
        assert_eq!(launch_command("a.b", Some("0")), "flatpak run a.b");
        assert_eq!(launch_command("a.b", Some("x; rm")), "flatpak run a.b");
        assert_eq!(launch_command("a.b", None), "flatpak run a.b");
    }
}
