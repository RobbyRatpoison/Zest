//! Starts a Ubisoft game that Zest downloaded, without Ubisoft Connect. A game asks the running launcher, over local named pipes, who is signed in and what they own; here a small
//! program in the game's prefix (`assets/ubi-pipes.c`) passes those pipes on to Zest, which answers with the user's own session and Ubisoft's own ticket for the game.
//! The game and Ubisoft's DLLs stay as Ubisoft made them. A game with Denuvo also asks for its activation (`ubisoft_denuvo`).
//! Message layouts: `YoobieRE/ubisoft-demux-node` (MIT); the order of a start: DroidDeck's description of it and `Foxtrot47/Ubisoft-Connect-RE`.
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use crate::net::log;
use crate::proc::Hide;
use crate::sources::ea_install::{bat_quote, c_drive, command, run_admin, run_batch, win_path};
use crate::ubisoft_account::{In, Out};

const PIPES: &[u8] = include_bytes!("../assets/ubi-pipes.exe");
pub const LAUNCHER_DIR: &str = "Program Files (x86)/Ubisoft/Ubisoft Game Launcher";
/// Ubisoft's own files a game needs from the launcher's folder.
pub const RUNTIME: [&str; 16] = ["uplay_r1.dll", "uplay_r164.dll", "uplay_aux_r1.dll", "uplay_aux_r164.dll", "uplay_r2.dll", "uplay_r264.dll", "ubiorbitapi_r2.dll", "ubiorbitapi_r264.dll",
    "UbisoftGameLauncher.exe", "UbisoftGameLauncher64.exe", "discord-rpc.x86.dll", "discord-rpc.x64.dll", "steam_api.dll", "steam_api64.dll", "overlay.dll", "overlay64.dll"];
const MAX: usize = 4 << 20;

/// Something the account owns, as a game is told of it.
#[derive(Clone, Default)]
pub struct Item { pub product: u64, pub addon: bool, pub activation: u64, /// The game's own activation key, if it has one.
    pub key: String }
fn items(all: &[crate::ubisoft_account::Owned]) -> Vec<Item> { all.iter().filter(|g| g.kind < 2 && matches!(g.state, 0 | 3) && !g.suspended).map(|g| Item { product: g.product, addon: g.kind == 1, activation: g.activation, key: g.cd_key.clone() }).collect() }

/// Everything the answers are made of.
#[derive(Clone, Default)]
pub struct Desk { pub product: u64, pub owned: Vec<Item>, pub user_id: String, pub name: String, pub ticket: String, pub app_id: String, /// The game's folder as Windows writes it, with `/` and a `/` at the end.
    pub root: String, /// The program under it, with `/`.
    pub exe: String, /// The folder it runs in, below `root` (empty = `root` itself).
    pub folder: String, pub language: String, pub chunks: Vec<u64>, /// None = the game has none.
    pub achievements: Option<Arc<crate::ubisoft_achievements::Achievements>>, /// For a game with Denuvo, which asks.
    pub activation: Option<Arc<crate::ubisoft_denuvo::Activation>> }
impl Desk {
    fn saves(&self) -> String { format!("C:/{LAUNCHER_DIR}/savegames/{}/{}/", self.user_id, self.product) }
    /// The answer to one message on one pipe (numbers as in `ubi-pipes.c`), None = nothing to say.
    pub fn answer(&self, pipe: u8, m: &[u8]) -> Option<Vec<u8>> {
        let m = In::parse(m)?; let e = Out::default;
        match pipe {
            // Ubisoft's starter: which program to run. It wraps its messages once more than the rest
            0 => { m.msg(1)?.msg(1).filter(|s| s.has(2))?;
                let key = |t: u64, code: u64| e().int(1, t).int(2, code).int(3, 0).int(4, u64::from(t == 1)).int(5, 0);
                Some(e().msg(2, e().msg(1, e().int(1, 0).int(2, 0).text(3, &format!("{}{}", self.root, self.exe)).text(4, &if self.folder.is_empty() { self.root.clone() } else { format!("{}{}/", self.root, self.folder) }).int(8, 3).msg(9, e().msg(1, key(1, 113)).msg(1, key(3, 123))))).done()) }
            1 => { m.msg(2)?; Some(e().msg(13, e().int(1, 1).int(3, 0).int(4, 3).int(6, 0)).done()) }
            2 => self.uplay(&m),
            3 => self.activation.as_ref()?.answer(&m),
            5 => { let id = m.int(1); let r = e().int(1, id);
                if m.has(12) { Some(r.msg(12, e().text(1, &self.saves()).int(2, 1)).done()) } else if m.has(2) { Some(r.msg(2, e().text(1, &self.name).text(2, "").text(3, "")).done()) } else if m.has(3) { Some(r.msg(3, e().int(2, 1)).done()) } else { None } }
            _ => None,
        }
    }
    fn uplay(&self, m: &In) -> Option<Vec<u8>> {
        let e = Out::default;
        if let Some(q) = m.msg(1) {
            // a game that names the parts it uses gets only those: Ubisoft's DLL stumbles over the others
            let named = (4..=11).any(|n| q.int(n) != 0); let has = |n: u64| !named || q.int(n) != 0;
            let mut r = e().int(1, 1).msg(2, e().text(1, &self.user_id).text(2, &self.name).text(3, &self.name).text(4, "").text(5, "")).int(3, 1).int(4, self.product);
            for i in &self.owned { r = r.int(5, i.product); }
            r = r.msg(6, e().int(1, self.product).text(2, self.owned.iter().find(|o| o.product == self.product).map_or("", |o| &o.key))).int(7, 0).text(8, &self.ticket).msg(11, e().int(1, 0)).int(12, 0);
            if has(8) { r = r.msg(14, e().int(1, 1).msg(2, self.chunk_list()).text(3, &self.language)); }
            r = r.msg(15, e().int(1, 0).int(2, 3)).msg(16, e().int(1, 6211).int(2, 22395).float(3, 1.0));
            if has(7) { r = r.msg(17, e().text(1, &self.saves())); }
            r = r.msg(18, e()).msg(19, e().int(1, 1).int(2, 1));
            if named { r = r.msg(20, e()); }
            r = r.msg(21, e().int(2, 1));
            if !self.app_id.is_empty() { r = r.msg(22, e().text(1, &self.app_id)); }
            return Some(e().msg(1, r).done());
        }
        if m.msg(13).is_some_and(|i| i.has(1)) { return Some(e().msg(10, e().msg(1, e().int(1, 1).msg(2, self.chunk_list()).text(3, &self.language))).done()); }
        if let Some(c) = m.msg(11).and_then(|u| u.msg(1)) { return Some(e().msg(8, e().msg(1, e().int(1, c.int(1)).text(2, &self.name).text(3, "").text(4, &self.user_id).text(5, ""))).done()); }
        // everything owned: games and add-ons, all playable
        if let Some(q) = m.msg(23).and_then(|p| p.msg(1)) {
            let l = self.owned.iter().fold(e().int(1, q.int(1)).int(2, 1), |r, i| r.msg(3, e().int(1, i.product).int(2, if i.addon { 2 } else { 1 }).int(3, 1).int(4, 3).int(6, i.activation)));
            return Some(e().msg(15, e().msg(1, l)).done());
        }
        // achievements; where there are none "unavailable", so that a game does not wait for them
        if let Some(a) = m.msg(8) { if let Some(r) = self.achievements.as_ref().and_then(|x| x.answer(&a)) { return Some(e().msg(5, r).done()); } for n in [1, 3] { if let Some(q) = a.msg(n) { return Some(e().msg(5, e().msg(n, e().int(1, q.int(1)).int(2, 8))).done()); } } }
        // not a streamed game; the rest of what a streaming service would know is "not found"
        if let Some(s) = m.msg(27) { let r = e().int(1, s.int(1)); return Some(e().msg(20, if s.has(3) { r.int(2, 1).msg(4, e().int(1, 0)) } else { r.int(2, 4) }).done()); }
        None
    }
    fn chunk_list(&self) -> Out { self.chunks.iter().fold(Out::default(), |o, c| o.int(1, *c)) }
    fn serve(&self, mut c: TcpStream, key: &[u8; 32]) -> Option<()> {
        // only the program Zest started knows the key: what is answered here is the user's session
        let _ = c.set_read_timeout(Some(Duration::from_secs(10)));
        let mut head = [0u8; 37]; c.read_exact(&mut head).ok()?; if head[..32].iter().zip(key).fold(0, |d, (a, b)| d | (a ^ b)) != 0 { return None; }
        let _ = c.set_read_timeout(None); let pipe = head[32];
        log(&format!("Ubisoft play: pipe {pipe} opened by process {}", u32::from_le_bytes(head[33..].try_into().ok()?)));
        if pipe == 4 { let _ = std::io::copy(&mut c, &mut std::io::sink()); return Some(()); }
        loop {
            let mut n = [0u8; 4]; c.read_exact(&mut n).ok()?; let n = u32::from_be_bytes(n) as usize; if n > MAX { return None; }
            let mut b = vec![0u8; n]; c.read_exact(&mut b).ok()?;
            let a = self.answer(pipe, &b);
            log(&format!("Ubisoft play: pipe {pipe} asked {} ({})", shape(&b, 3), if a.is_some() { "answered" } else { "no answer" }));
            if let Some(a) = a { let mut f = (a.len() as u32).to_be_bytes().to_vec(); f.extend(a); c.write_all(&f).ok()?; }
        }
    }
}
/// Which fields a message has, never what is in them.
fn shape(b: &[u8], depth: u32) -> String {
    let Some(m) = In::parse(b) else { return "?".into() };
    let l: Vec<String> = m.fields().into_iter().map(|(n, b)| match b { Some(b) if depth > 0 && !b.is_empty() && In::parse(b).is_some() => format!("{n}{}", shape(b, depth - 1)), _ => n.to_string() }).collect();
    format!("{{{}}}", l.join(","))
}

/// Where the launcher and the game are, as Ubisoft Connect writes it.
fn registry_file(product: u64, root: &str, own: &[(String, String, Result<String, u64>)]) -> Vec<u8> {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let mut t = String::from("Windows Registry Editor Version 5.00\r\n\r\n");
    for view in ["SOFTWARE\\", "SOFTWARE\\WOW6432Node\\"] {
        t.push_str(&format!("[HKEY_LOCAL_MACHINE\\{view}Ubisoft\\Launcher]\r\n\"InstallDir\"=\"C:\\\\{}\\\\\"\r\n\r\n", LAUNCHER_DIR.replace('/', "\\\\")));
        t.push_str(&format!("[HKEY_LOCAL_MACHINE\\{view}Ubisoft\\Launcher\\Installs\\{product}]\r\n\"InstallDir\"=\"{}\"\r\n\r\n", esc(root)));
        for (key, name, v) in own { let v = match v { Ok(s) => format!("\"{}\"", esc(s)), Err(n) => format!("dword:{n:08x}") }; t.push_str(&format!("[HKEY_LOCAL_MACHINE\\{view}{}]\r\n\"{}\"={v}\r\n\r\n", key.trim_start_matches(view), esc(name))); }
    }
    [0xFFu8, 0xFE].into_iter().chain(t.encode_utf16().flat_map(|u| u.to_le_bytes())).collect()
}
/// The registry values a build's manifest asks for, for one language: (key below SOFTWARE, name, value).
pub fn own_registry(m: &crate::ubisoft_install::Manifest, dir: &Path, language: &str) -> Vec<(String, String, Result<String, u64>)> {
    let d = win_path(dir);
    m.registry.iter().filter(|r| r.language.is_empty() || r.language.eq_ignore_ascii_case(language)).filter_map(|r| {
        let k = r.key.replace('/', "\\"); let k = k.strip_prefix("HKEY_LOCAL_MACHINE\\").or(k.strip_prefix("HKLM\\"))?;
        let k = if k.to_ascii_lowercase().starts_with("software\\") { &k[9..] } else { return None };
        let (key, name) = k.rsplit_once('\\')?;
        Some((key.to_string(), name.to_string(), match (&r.text, r.number) { (Some(t), _) => Ok(t.replace("$INSTALL_DIR", &d)), (None, n) => Err(n?) }))
    }).collect()
}
fn write(p: &Path, b: &[u8]) -> Result<(), String> { p.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(p, b)).map_err(|e| format!("Could not prepare the game's Wine prefix: {e}")) }

/// Windows: whether Ubisoft Connect itself is on this PC. Zest's files and registry entries would go over its own, and its pipes are the ones the stand-in needs.
pub fn connect_installed() -> bool {
    let default = c_drive(Path::new("")).join(LAUNCHER_DIR);
    let named = registry_on_windows("Software\\Ubisoft\\Launcher\\InstallDir").map(PathBuf::from);
    named.into_iter().chain([default]).any(|d| ["upc.exe", "UbisoftConnect.exe"].iter().any(|f| d.join(f).is_file()))
}
/// Windows: one value of the real registry, `Key\Path\Name` with or without its hive, from either view.
fn registry_on_windows(key: &str) -> Option<String> {
    let mut k = key;
    for hive in ["HKEY_LOCAL_MACHINE\\", "HKEY_CURRENT_USER\\"] { if k.len() > hive.len() && k[..hive.len()].eq_ignore_ascii_case(hive) { k = &k[hive.len()..]; break; } }
    let (path, name) = k.rsplit_once('\\')?;
    for (hive, view) in [("HKLM", "/reg:32"), ("HKLM", "/reg:64"), ("HKCU", "/reg:64")] {
        let Ok(o) = std::process::Command::new("reg").hidden().args(["query", &format!("{hive}\\{path}"), "/v", name, view]).output() else { return None };
        if let Some(v) = String::from_utf8_lossy(&o.stdout).lines().find_map(|l| l.split_once("REG_SZ").map(|(_, v)| v.trim().to_string())).filter(|v| !v.is_empty()) { return Some(v); }
    }
    None
}
/// Windows: what needs administrator rights before a game can start, beside its registry entries: Ubisoft's files in the launcher's folder, and a save folder every user may write.
fn windows_lines(prefix: &Path) -> Vec<String> {
    let store = prefix.parent().unwrap_or(prefix).join("ubisoft-files"); let to = c_drive(prefix).join(LAUNCHER_DIR); let saves = to.join("savegames");
    let mut l = vec![format!("if not exist \"{0}\" mkdir \"{0}\"", win_path(&saves))];
    l.extend(RUNTIME.iter().map(|f| format!("copy /y \"{}\" \"{}\"", bat_quote(&win_path(&store.join(f))), win_path(&to.join(f)))));
    l.push(format!("icacls \"{}\" /grant *S-1-5-32-545:(OI)(CI)M", win_path(&saves)));
    l
}

/// Has Ubisoft Connect (in `prefix`) see the game at `dir` as installed.
pub fn tell_connect(prefix: &Path, dir: &Path, ids: &[u64]) -> Result<(), String> {
    let mut t = String::from("Windows Registry Editor Version 5.00\r\n\r\n"); let root = root_of(dir).replace('\\', "\\\\").replace('"', "\\\"");
    for view in ["SOFTWARE\\", "SOFTWARE\\WOW6432Node\\"] { for id in ids { t.push_str(&format!("[HKEY_LOCAL_MACHINE\\{view}Ubisoft\\Launcher\\Installs\\{id}]\r\n\"InstallDir\"=\"{root}\"\r\n\r\n")); } }
    let at = prefix.join("zest-connect.reg"); write(&at, &[0xFFu8, 0xFE].into_iter().chain(t.encode_utf16().flat_map(|u| u.to_le_bytes())).collect::<Vec<u8>>())?;
    run_batch(prefix, &[format!("regedit /S \"{}\"", bat_quote(&win_path(&at)))], Duration::from_secs(180)).map_err(|e| format!("Could not tell Ubisoft Connect where the game is: {e}"))
}

/// What Proton needs to run a game's anti-cheat: the variables naming Steam's runtimes for it, and the name of one the game needs that is not installed.
pub fn anticheat_runtimes(dir: &Path) -> (Vec<(String, String)>, Option<&'static str>) {
    let (mut env, mut missing) = (vec![], None);
    for (folder, var, name) in [("BattlEye", "PROTON_BATTLEYE_RUNTIME", "Proton BattlEye Runtime"), ("EasyAntiCheat", "PROTON_EAC_RUNTIME", "Proton EasyAntiCheat Runtime")] {
        if !cfg!(target_os = "linux") || !dir.join(folder).is_dir() { continue; }
        match crate::wine::steam_app_dir(name) { Some(p) => env.push((var.to_string(), p.to_string_lossy().to_string())), None => missing = Some(name) }
    }
    (env, missing)
}

/// Everything a game's prefix needs before its first start: the registry, the build's own setup steps, and the program to start when only the game itself can say.
pub fn set_up(prefix: &Path, dir: &Path, product: u64, m: &crate::ubisoft_install::Manifest, plan: &crate::ubisoft_install::Plan) -> Result<Option<(String, String)>, String> {
    use crate::sources::ubisoft::{load_registry, registry_value};
    let reg = registry_file(product, &root_of(dir), &own_registry(m, dir, crate::ubisoft_install::LANGUAGE)); let at = prefix.join("zest/ubisoft.reg"); write(&at, &reg)?;
    let import = format!("regedit /S \"{}\"", bat_quote(&win_path(&at))); let d = win_path(dir);
    let mut lines = vec![import.clone(), format!("cd /d \"{}\"", bat_quote(&d))];
    let run = |rel: &str, args: &str| format!("{}\"{}\" {} <nul", if rel.to_lowercase().ends_with(".bat") { "call " } else { "" }, bat_quote(&format!("{d}\\{}", rel.replace('/', "\\"))), bat_quote(&args.replace("$INSTALL_DIR", &d)));
    for (rel, args) in crate::ubisoft_install::setup_steps(m) { lines.push(run(&rel, &args)); }
    if let Some((helper, args, ..)) = &plan.asks { lines.push(run(helper, args)); }
    lines.push(import);
    if cfg!(windows) { lines.splice(0..0, windows_lines(prefix)); lines.extend(crate::winruntime::install_lines(&crate::net::UreqHttp::new(), dir, &prefix.join("zest/runtimes"))); }
    let r = run_admin(prefix, &lines, Duration::from_secs(600)).map_err(|e| format!("the game's own setup did not finish: {e}"));
    // without permission nothing was written: forgotten, so that the next start asks again
    if cfg!(windows) && r.is_err() { let _ = std::fs::remove_file(&at); }
    if let Some((_, _, exe, args)) = &plan.asks {
        let reg = if cfg!(windows) { Default::default() } else { load_registry(crate::wine::c_drive(prefix).parent().unwrap_or(prefix)) };
        let value = |k: &str| if cfg!(windows) { registry_on_windows(k) } else { registry_value(&reg, k) };
        if let Some(e) = value(exe).filter(|e| !e.is_empty()) {
            let e = e.replace('\\', "/"); let root = root_of(dir); let e = if e.to_lowercase().starts_with(&root.to_lowercase()) { e[root.len()..].to_string() } else { e };
            if let Some(rel) = crate::sources::gog_install::safe_rel(&e) { return Ok(Some((rel, value(args).unwrap_or_default()))); }
        }
    }
    r.map(|_| None)
}
/// A folder as the launcher writes it: with `/`, and one at the end.
fn root_of(dir: &Path) -> String { format!("{}/", win_path(dir).replace('\\', "/")) }

/// Puts Ubisoft's own files into the prefix. They come once from Ubisoft's installer, run in a Wine prefix of its own that is deleted again, and are kept in `store`.
pub fn place_runtime(http: &dyn crate::net::Http, store: &Path, prefix: &Path, cancel: &crate::net::Cancel, progress: &mut dyn FnMut(&str, u64, u64)) -> Result<(), String> {
    let all = |d: &Path| RUNTIME.iter().all(|f| d.join(f).is_file());
    // on Windows they are copied into the launcher's folder by the setup, which has the rights to
    let to = c_drive(prefix).join(LAUNCHER_DIR); if all(&to) || (cfg!(windows) && all(store)) { return Ok(()); }
    let io = |e: std::io::Error| format!("Could not save Ubisoft's files: {e}");
    if !all(store) {
        let work = store.with_extension("setup"); let _ = std::fs::remove_dir_all(&work); std::fs::create_dir_all(&work).map_err(io)?;
        let r = (|| { let exe = work.join("UbisoftConnectInstaller.exe"); let cfg = crate::launcher_installer::installer_for("ubisoft").ok_or("no installer")?;
            crate::sources::folder::download(http, cfg.url, &exe, cancel, &mut |a, b| progress("Downloading the files Ubisoft games need", a, b))?;
            if cancel.is_set() { return Err("Cancelled".to_string()); }
            progress("Unpacking the files Ubisoft games need", 0, 0);
            if cfg!(windows) { return runtime_on_windows(&exe, &work, store); }
            let pfx = work.join("prefix"); run_batch(&pfx, &[format!("\"{}\" /S", bat_quote(&win_path(&exe)))], Duration::from_secs(300))?;
            let from = crate::wine::c_drive(&pfx).join(LAUNCHER_DIR);
            if let Some(f) = RUNTIME.iter().find(|f| !from.join(f).is_file()) { return Err(format!("Ubisoft's installer did not bring {f}.")); }
            std::fs::create_dir_all(store).map_err(io)?; for f in RUNTIME { std::fs::copy(from.join(f), store.join(f)).map_err(io)?; } Ok(()) })();
        let _ = std::fs::remove_dir_all(&work); r?;
        log("Ubisoft install: the files games need came from Ubisoft's installer");
    }
    if cfg!(windows) { return Ok(()); }
    std::fs::create_dir_all(&to).map_err(io)?; for f in RUNTIME { std::fs::copy(store.join(f), to.join(f)).map_err(io)?; } Ok(())
}
/// Windows has no throwaway prefix: Ubisoft's installer runs into a folder of Zest's, the files are taken, and its own uninstaller removes it again. One permission prompt.
/// Only reached when Ubisoft Connect is not installed (`connect_installed`), so what it closes and removes is what it just brought.
fn runtime_on_windows(installer: &Path, work: &Path, store: &Path) -> Result<(), String> {
    let at = work.join("connect"); std::fs::create_dir_all(store).map_err(|e| format!("Could not save Ubisoft's files: {e}"))?;
    let q = |p: &Path| format!("\"{}\"", bat_quote(&win_path(p)));
    // `/D=` and `_?=` take the rest of the line, unquoted
    let mut lines = vec![format!("{} /S /D={}", q(installer), bat_quote(&win_path(&at))), "taskkill /f /im upc.exe /im UbisoftConnect.exe >nul 2>&1".into()];
    lines.extend(RUNTIME.iter().map(|f| format!("copy /y {} {}", q(&at.join(f)), q(&store.join(f)))));
    lines.push(format!("if exist {} {} /S _?={}", q(&at.join("Uninstall.exe")), q(&at.join("Uninstall.exe")), bat_quote(&win_path(&at))));
    run_admin(work, &lines, Duration::from_secs(600))?;
    match RUNTIME.iter().find(|f| !store.join(f).is_file()) { Some(f) => Err(format!("Ubisoft's installer did not bring {f}.")), None => Ok(()) }
}

/// What `zest --ubi-play` gets, in the environment.
pub struct Order { pub dir: String, pub prefix: String, pub session: crate::ubisoft_account::Session }
pub const ORDER_VAR: &str = "ZEST_UBI_PLAY";
impl Order {
    pub fn to_text(&self) -> String { serde_json::json!({"dir": self.dir, "prefix": self.prefix, "session": self.session.to_json()}).to_string() }
    pub fn from_text(t: &str) -> Option<Order> { let v: serde_json::Value = serde_json::from_str(t).ok()?; let s = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(String::from); Some(Order { dir: s("dir")?, prefix: s("prefix")?, session: crate::ubisoft_account::Session::from_json(&v["session"])? }) }
}
/// Where the answer to "which saves?" waits for the next start.
pub fn choice_file(prefix: &Path) -> PathBuf { prefix.join("zest/cloud-choice") }
/// The person's answer to "which saves?", for the next start.
pub fn choose(prefix: &Path, here: bool) -> Result<(), String> {
    let f = choice_file(prefix);
    f.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(&f, if here { "here" } else { "cloud" })).map_err(|e| format!("Could not save the choice: {e}"))
}
/// `zest --ubi-play`: asks Ubisoft for the game's ticket, starts the game and answers it until it ends. Err = why it did not start, for the person. Some = it did not start because the
/// person has to choose first: the saves here and those in Ubisoft's cloud both changed.
pub fn play(o: Order) -> Result<Option<crate::ubisoft_cloud::Differ>, String> {
    use crate::ubisoft_account as ua; let dir = PathBuf::from(&o.dir);
    let again = "Install the game again."; let k = crate::ubisoft_install::read_marker(&dir).ok_or(format!("This game's folder is missing what Zest wrote when it installed it. {again}"))?;
    let m = crate::ubisoft_install::kept_manifest(&dir).ok_or(format!("This game's folder is missing what Zest wrote when it installed it. {again}"))?;
    if !dir.join(&k.exe).is_file() { return Err(format!("{} is missing from the game folder. {again}", k.exe)); }
    log(&format!("{}signing in to Ubisoft", crate::cloud_sync::STEP));
    let (g, all, ticket) = (|| { let (mut d, mut own, l) = ua::open_owned(&o.session)?;
        let g = l.iter().find(|g| g.product == k.product).cloned().ok_or(ua::UbiErr::Other("Ubisoft says this account does not own the game.".into()))?; let t = ua::game_ticket(&mut d, &mut own, &o.session, g.uplay)?; Ok((g, l, t)) })().map_err(ua::UbiErr::text)?;
    let desk = Desk { product: k.product, owned: items(&all), user_id: o.session.user_id.clone(), name: o.session.name.clone(), ticket,
        app_id: g.app_id.clone(), root: root_of(&dir), exe: k.exe.clone(), folder: k.folder.clone(), language: crate::ubisoft_install::LANGUAGE.into(), chunks: k.chunks.clone(), ..Default::default() };
    let earned = crate::ubisoft_achievements::Achievements::of(&crate::net::UreqHttp::new(), &o.session, &g.config, Path::new(&o.prefix)); let desk = Desk { achievements: earned.clone(), ..desk };
    if let Some(a) = &earned { a.sync(); }
    // saves: what goes wrong here never keeps a game from starting
    let (http, prefix) = (crate::net::UreqHttp::new(), PathBuf::from(&o.prefix)); let saves = crate::ubisoft_cloud::Saves::of(&prefix, &o.session.user_id, k.product); let mut cloud = crate::ubisoft_cloud::Online::new(&http, o.session.clone(), k.product);
    let choice = std::fs::read_to_string(choice_file(&prefix)).ok().map(|t| t == "here"); let _ = std::fs::remove_file(choice_file(&prefix));
    log(&format!("{}getting cloud saves", crate::cloud_sync::STEP));
    match saves.before(&mut cloud, choice) { Ok(None) => {} Ok(d) => return Ok(d), Err(e) if choice.is_some() => return Err(format!("The saves were not changed: {e}")), Err(e) => { log(&format!("Ubisoft saves: {e}")); log(crate::cloud_sync::NOT_FETCHED) } }
    let activation = crate::ubisoft_denuvo::Activation::of(&o.session, k.product, Path::new(&o.prefix)); let desk = Desk { activation: Some(activation.clone()), ..desk };
    let registry = own_registry(&m, &dir, crate::ubisoft_install::LANGUAGE);
    run(Start { desk, prefix: PathBuf::from(&o.prefix), dir, args: k.args, registry })?;
    if let Some(a) = &earned { a.sync(); }   // waits for one being sent, and sends what is left
    // a connection opened before the game started has long been closed
    let mut later = crate::ubisoft_cloud::Online::new(&http, o.session.clone(), k.product); later.has_cloud_saves = crate::ubisoft_cloud::has_cloud_saves(&g.config);
    if let Err(e) = saves.after(&mut later) { log(&format!("Ubisoft saves: not sent: {e}")); log(crate::cloud_sync::NOT_SENT); }
    if let Some(why) = activation.failed() { return Err(why.text().into()); }
    Ok(None)
}

pub struct Start { pub desk: Desk, pub dir: PathBuf, pub prefix: PathBuf, pub args: String, pub registry: Vec<(String, String, Result<String, u64>)> }
/// Starts the game and answers it until it ends.
pub fn run(s: Start) -> Result<(), String> {
    let (dir, prefix) = (&s.dir, &s.prefix);
    let c = c_drive(prefix).join(LAUNCHER_DIR);
    // Windows: another game's removal or an installer may have taken them: put back below
    let missing = RUNTIME.iter().find(|f| !c.join(f).is_file());
    if let Some(f) = missing.filter(|_| !cfg!(windows)) { return Err(format!("Ubisoft's own file {f} is missing from the game's prefix.")); }
    log(&format!("{}setting up", crate::cloud_sync::STEP));
    let reg = registry_file(s.desk.product, &s.desk.root, &s.registry); let at = prefix.join("zest/ubisoft.reg");
    if std::fs::read(&at).ok().as_deref() != Some(&reg) || (cfg!(windows) && missing.is_some()) {
        write(&at, &reg)?;
        let mut lines = vec![format!("regedit /S \"{}\"", bat_quote(&win_path(&at)))]; if cfg!(windows) { lines.extend(windows_lines(prefix)); }
        if let Err(e) = run_admin(prefix, &lines, Duration::from_secs(180)) { let _ = std::fs::remove_file(&at); return Err(format!("Could not prepare the game's Wine prefix: {e}")); }
    }
    let saves = c_drive(prefix).join(s.desk.saves().trim_start_matches("C:/")); std::fs::create_dir_all(&saves).map_err(|e| format!("Could not make the save folder: {e}"))?;
    let helper = prefix.join("zest/ubi-pipes.exe"); if std::fs::read(&helper).ok().as_deref() != Some(PIPES) { write(&helper, PIPES)?; }
    let l = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("Could not open the local service the game needs: {e}"))?;
    let port = l.local_addr().map_err(|e| e.to_string())?.port();
    let key = crate::sources::amazon_games::random(16).map(|b| crate::sources::epic_install::hex(&b))?;
    let k: [u8; 32] = key.as_bytes().try_into().expect("32 characters");
    let desk = Arc::new(s.desk);
    { let desk = desk.clone(); std::thread::spawn(move || for c in l.incoming().flatten() { let d = desk.clone(); std::thread::spawn(move || d.serve(c, &k)); }); }
    let mut args = vec![format!("{}{}", win_path(dir), format!("\\{}", desk.exe).replace('/', "\\")), win_path(&dir.join(&desk.folder)).trim_end_matches('\\').to_string()]; if !s.args.is_empty() { args.push(s.args); }
    let mut env = vec![("ZEST_UBI_PORT".to_string(), port.to_string()), ("ZEST_UBI_KEY".into(), key)];
    env.extend(anticheat_runtimes(dir).0);
    if cfg!(windows) {
        log(&format!("Ubisoft play: starting product {}", desk.product));
        log(crate::cloud_sync::STARTED);
        // a game marked "run as administrator" would be refused by a plain start (as with EA's, see ea_play)
        let st = std::process::Command::new(&helper).hidden().args(&args).envs(env).env("__COMPAT_LAYER", "RunAsInvoker").current_dir(dir).status().map_err(|e| format!("Could not start the game: {e}"))?;
        log(&format!("Ubisoft play: product {} ended ({:?})", desk.product, st.code()));
        return match st.code() { Some(91) => Err("The game could not be answered. Close Ubisoft Connect and any other Ubisoft game, then try again.".into()), Some(92) => Err("Windows would not start the game.".into()), _ => Ok(()) };
    }
    // out of a Flatpak the environment would be on a command line every user of the PC can read
    let boxed = crate::sandbox::in_flatpak(); let mut a = crate::wine::launch_action_full(&helper, prefix, &args, Some(dir), if boxed { &[] } else { &env })?;
    if boxed { a = crate::sources::ea_play::with_env_file(a, &prefix.join("zest/env"), &env)?; }
    log(&format!("Ubisoft play: starting product {}", desk.product));
    log(crate::cloud_sync::STARTED);
    let st = command(&a)?.spawn().and_then(|mut c| c.wait()).map_err(|e| format!("Could not start Wine: {e}"))?;
    log(&format!("Ubisoft play: product {} ended ({:?})", desk.product, st.code())); Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn desk() -> Desk { Desk { product: 205, owned: vec![Item { product: 205, addon: false, activation: 1, key: "KEY".into() }, Item { product: 46, addon: true, activation: 3, key: String::new() }], user_id: "U".into(), name: "Player".into(), ticket: "T".into(), app_id: "A".into(), root: "Z:/g/".into(), exe: "bin/g.exe".into(), language: "en-US".into(), chunks: vec![0, 1], ..Default::default() } }
    #[test] fn a_game_is_told_who_is_signed_in_and_what_to_start() {
        let d = desk(); let e = Out::default;
        let a = d.answer(0, &e().msg(1, e().msg(1, e().msg(1, e().int(2, 205)))).done()); assert!(a.is_none(), "one wrapper too many is no request");
        let a = d.answer(0, &e().msg(1, e().msg(1, e().int(1, 1).int(2, 205))).done()).unwrap(); let r = In::parse(&a).unwrap().msg(2).unwrap().msg(1).unwrap(); assert_eq!((r.text(3), r.text(4)), ("Z:/g/bin/g.exe".into(), "Z:/g/".into()));
        let a = d.answer(1, &e().msg(2, e().int(2, 40).int(5, 1)).done()).unwrap(); assert_eq!(In::parse(&a).unwrap().msg(13).unwrap().int(1), 1);
        let a = d.answer(2, &e().msg(1, e().int(1, 205)).done()).unwrap(); let r = In::parse(&a).unwrap().msg(1).unwrap();
        assert_eq!((r.text(8), r.ints(5), r.msg(6).unwrap().text(2), r.msg(2).unwrap().text(1)), ("T".into(), vec![205, 46], "KEY".into(), "U".into())); assert!(r.has(14) && !r.has(20) && r.msg(17).unwrap().text(1).ends_with("/U/205/"));
        // a game that names its parts gets no others
        let a = d.answer(2, &e().msg(1, e().int(1, 205).int(5, 1)).done()).unwrap(); let r = In::parse(&a).unwrap().msg(1).unwrap(); assert!(!r.has(14) && !r.has(17) && r.has(20));
        let a = d.answer(5, &e().int(1, 9).msg(12, e().int(1, 205)).done()).unwrap(); let r = In::parse(&a).unwrap(); assert_eq!((r.int(1), r.msg(12).unwrap().int(2)), (9, 1));
        let a = d.answer(2, &e().msg(23, e().msg(1, e().int(1, 7))).done()).unwrap(); let r = In::parse(&a).unwrap().msg(15).unwrap().msg(1).unwrap(); let p: Vec<_> = r.all(3).into_iter().map(|p| { let p = In::parse(p).unwrap(); (p.int(1), p.int(2), p.int(6)) }).collect();
        assert_eq!((r.int(1), p), (7, vec![(205, 1, 1), (46, 2, 3)])); let a = d.answer(2, &e().msg(8, e().msg(1, e().int(1, 4))).done()).unwrap(); assert_eq!(In::parse(&a).unwrap().msg(5).unwrap().msg(1).unwrap().int(2), 8);
        assert!(d.answer(3, &e().int(1, 1).done()).is_none() && d.answer(2, &[0xff]).is_none()); assert_eq!(shape(&e().msg(1, e().int(2, 5)).done(), 3), "{1{2}}");
    }
    #[test] fn only_the_program_with_the_key_is_answered() {
        let ask = |key: &[u8; 32]| { let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap(); let s = l.accept().unwrap().0; let t = std::thread::spawn(move || desk().serve(s, &[b'k'; 32]));
            let q = Out::default().msg(2, Out::default().int(2, 1)).done(); let mut b = key.to_vec(); b.push(1); b.extend(7u32.to_le_bytes()); b.extend((q.len() as u32).to_be_bytes()); b.extend(q); c.write_all(&b).unwrap(); c.shutdown(std::net::Shutdown::Write).unwrap();
            let mut got = vec![]; let _ = c.read_to_end(&mut got); t.join().unwrap(); got.len() };
        assert!(ask(&[b'k'; 32]) > 4); assert_eq!(ask(&[b'x'; 32]), 0);
    }
    #[test] fn the_registry_gets_the_launcher_the_game_and_the_builds_own_values() {
        let m = crate::ubisoft_install::Manifest { registry: [("HKEY_LOCAL_MACHINE\\SOFTWARE\\Ubisoft\\G\\Dir", Some("$INSTALL_DIR"), None, ""), ("HKEY_LOCAL_MACHINE\\SOFTWARE\\Ubisoft\\G\\Lang", None, Some(3), "de-DE"), ("HKEY_LOCAL_MACHINE\\SOFTWARE\\Ubisoft\\G\\Lang", None, Some(9), "en-US")]
            .map(|(k, t, n, l)| crate::ubisoft_install::Reg { key: k.into(), text: t.map(String::from), number: n, language: l.into() }).to_vec(), ..Default::default() };
        let b = registry_file(5, "Z:/g/", &own_registry(&m, Path::new("/g"), "en-US")); let t = String::from_utf16(&b[2..].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()).unwrap();
        let dir = format!("\"Dir\"=\"{}\"", crate::sources::ea_install::win_path(Path::new("/g")).replace('\\', "\\\\"));
        for want in ["\"InstallDir\"=\"C:\\\\Program Files (x86)\\\\Ubisoft\\\\Ubisoft Game Launcher\\\\\"", "WOW6432Node\\Ubisoft\\Launcher\\Installs\\5]\r\n\"InstallDir\"=\"Z:/g/\"", dir.as_str(), "\"Lang\"=dword:00000009"] { assert!(t.contains(want), "{want} in {t}"); }
        assert!(!t.contains("dword:00000003"));
    }
    /// Starts a game `real_ubisoft_download` fetched: ZEST_UBI_PRODUCT, ZEST_UBI_DIR, ZEST_UBI_EXE, ZEST_UBI_PREFIX, and ZEST_UBI_RUNTIME (a folder with Ubisoft's own files, copied into the prefix).
    #[test] #[ignore] fn real_ubisoft_start() {
        use crate::ubisoft_account as ua; let v = |k: &str| std::env::var(k).unwrap(); let (product, dir, prefix) = (v("ZEST_UBI_PRODUCT").parse::<u64>().unwrap(), PathBuf::from(v("ZEST_UBI_DIR")), PathBuf::from(v("ZEST_UBI_PREFIX")));
        let s = ua::tests::real_session(); let mut d = ua::Demux::connect(&s).unwrap(); let mut own = d.open("ownership_service").unwrap(); let l = ua::owned(&mut d, &mut own, &s).unwrap(); let g = l.iter().find(|g| g.product == product).unwrap();
        let ticket = ua::game_ticket(&mut d, &mut own, &s, g.uplay).map_err(|e| e.text()).unwrap(); println!("ticket: {} characters", ticket.len());
        let a = crate::ubisoft_install::Addresses::new(s.clone(), product); let u = a.of(&[format!("manifests/{}.manifest", g.manifest)]).unwrap().remove(0).unwrap();
        let m = crate::ubisoft_install::read_manifest(&crate::net::Http::get_bytes(&crate::net::UreqHttp::new(), &u, &[], Duration::from_secs(60)).unwrap().1).unwrap();
        run_batch(&prefix, &["ver".into()], Duration::from_secs(180)).unwrap(); let to = crate::wine::c_drive(&prefix).join(LAUNCHER_DIR); std::fs::create_dir_all(&to).unwrap(); for f in RUNTIME { std::fs::copy(Path::new(&v("ZEST_UBI_RUNTIME")).join(f), to.join(f)).unwrap(); }
        let desk = Desk { product, owned: items(&l), user_id: s.user_id.clone(), name: s.name.clone(), ticket, app_id: g.app_id.clone(),
            root: format!("{}/", win_path(&dir).replace('\\', "/")), exe: v("ZEST_UBI_EXE"), language: "en-US".into(), chunks: m.chunks.iter().map(|c| c.id).collect(), ..Default::default() };
        let registry = own_registry(&m, &dir, "en-US"); println!("{:?}", run(Start { desk, dir, prefix, args: String::new(), registry }));
    }
}
