//! `zest --epic-play`: starts an Epic game that has cloud saves. Newer saves come down first, changed ones go up when the game has ended. Games without cloud saves are started directly.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use serde_json::{json, Value};
use crate::epic_cloud::{Differ, Online, Saves, Spec, Store};
use crate::net::{log, UreqHttp};
use crate::sources::Action;

pub const ARG: &str = "--epic-play";
/// What to start, in the environment.
pub const ORDER_VAR: &str = "ZEST_EPIC_PLAY";
pub struct Order { pub name: String, pub dir: String, pub prefix: String, pub config: String, pub db: String, pub token: String, /// When the token ends (Unix time).
    pub until: i64, pub user: String, pub namespace: String, pub catalog: String, pub app: String, pub spec: Spec, /// The game itself (`Action::Spawn`).
    pub start: Action }
impl Order {
    pub fn to_text(&self) -> String {
        let Action::Spawn { program, args, dir, env } = &self.start else { return String::new() };
        json!({"name": self.name, "dir": self.dir, "prefix": self.prefix, "config": self.config, "db": self.db, "token": self.token, "until": self.until, "user": self.user, "namespace": self.namespace, "catalog": self.catalog, "app": self.app,
            "spec": self.spec.to_json(), "start": {"program": program, "args": args, "dir": dir, "env": env}}).to_string()
    }
    pub fn from_text(t: &str) -> Option<Order> {
        let v: Value = serde_json::from_str(t).ok()?; let s = |k: &str| v[k].as_str().map(String::from); let g = &v["start"];
        let start = Action::Spawn { program: g["program"].as_str()?.into(), args: serde_json::from_value(g["args"].clone()).ok()?, dir: serde_json::from_value(g["dir"].clone()).ok()?, env: serde_json::from_value(g["env"].clone()).ok()? };
        Some(Order { name: s("name")?, dir: s("dir")?, prefix: s("prefix")?, config: s("config")?, db: s("db")?, token: s("token")?, until: v["until"].as_i64()?, user: s("user")?, namespace: s("namespace")?, catalog: s("catalog")?, app: s("app")?, spec: Spec::from_json(&v["spec"])?, start })
    }
}
/// Starts the game and waits for its end. Some = it did not start because the person has to choose first: the saves here and those in Epic's cloud both changed.
pub fn play(o: Order) -> Result<Option<Differ>, String> {
    let http = UreqHttp::new(); let prefix = PathBuf::from(&o.prefix);
    // a prefix that was never used has no folders yet (Windows uses the person's own)
    if !cfg!(windows) && !crate::wine::c_drive(&prefix).join("users").is_dir() { log(&format!("{}setting up for the first time", crate::cloud_sync::STEP)); if let Err(e) = crate::sources::ea_install::run_batch(&prefix, &["ver".into()], Duration::from_secs(180)) { log(&format!("Epic saves: the prefix is not ready: {e}")); } }
    play_with(&o, &mut |first| {
        let token = if first || crate::signins::now() < o.until { o.token.clone() } else {
            // a long session: renewed as the app does it, and kept for it
            if std::env::var_os("ZEST_NO_KEYRING").is_none() { crate::secrets::install(crate::secrets::of_app(Path::new(&o.config))); }
            crate::sources::epic::EpicSource::new(std::sync::Arc::new(UreqHttp::new()), PathBuf::from(&o.config), PathBuf::from(&o.db)).play_token()?.0
        };
        Ok(Box::new(Online::new(&http, token, &o.user, &o.app)?))
    })
}
type Open<'a> = dyn FnMut(bool) -> Result<Box<dyn Store + 'a>, String> + 'a;
fn play_with(o: &Order, open: &mut Open) -> Result<Option<Differ>, String> {
    // nothing may replace the saves of a game that is running
    if cfg!(windows) && crate::sources::ea_play::running_under(Path::new(&o.dir)) { return Err(format!("{} is already running.", o.name)); }
    let prefix = Path::new(&o.prefix); let file = crate::ubisoft_play::choice_file(prefix); let choice = std::fs::read_to_string(&file).ok().map(|t| t == "here"); let _ = std::fs::remove_file(&file);
    // what goes wrong with saves never keeps a game from starting
    let saves = Saves::of(o.spec.clone(), prefix, Path::new(&o.dir), &o.user, (&o.namespace, &o.catalog, &o.app)).map_err(|e| { log(&format!("Epic saves: {e}")); log(crate::cloud_sync::NOT_FETCHED) }).ok();
    if saves.is_some() { log(&format!("{}getting cloud saves", crate::cloud_sync::STEP)); }
    if let Some(s) = &saves { match open(true).and_then(|mut c| s.before(c.as_mut(), choice)) { Ok(None) => {} Ok(d) => return Ok(d), Err(e) if choice.is_some() => return Err(format!("The saves were not changed: {e}")), Err(e) => { log(&format!("Epic saves: {e}")); log(crate::cloud_sync::NOT_FETCHED) } } }
    log(crate::cloud_sync::STARTED);
    let t = Instant::now(); let st = crate::sources::ea_install::command(&o.start)?.spawn().and_then(|mut c| c.wait()).map_err(|e| format!("Could not start {}: {e}", o.name))?;
    log(&format!("Epic play: {} ended ({:?})", o.name, st.code())); if !st.success() && t.elapsed() < Duration::from_millis(1500) { return Err(format!("{} exited at once (code {})", o.name, st.code().map_or("?".into(), |c| c.to_string()))); }
    // a game can go on after the program that started it
    while crate::wine::prefix_in_use(prefix) { std::thread::sleep(Duration::from_secs(2)); }
    if cfg!(windows) && saves.is_some() { loop { std::thread::sleep(Duration::from_secs(5)); if !crate::sources::ea_play::running_under(Path::new(&o.dir)) { break; } } }
    if let Some(s) = &saves { if let Err(e) = open(false).and_then(|mut c| s.after(c.as_mut())) { log(&format!("Epic saves: not sent: {e}")); log(crate::cloud_sync::NOT_SENT); } }
    Ok(None)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::epic_cloud::tests::Fake;
    fn order(d: &Path, script: &str) -> Order {
        let p = d.join(".prefixes/-1"); std::fs::create_dir_all(crate::wine::c_drive(&p).join("users/steamuser/AppData/Local/G")).unwrap(); let t = |p: &Path| p.to_string_lossy().to_string();
        Order { name: "G".into(), dir: t(&d.join("Game")), prefix: t(&p), config: "c".into(), db: "d".into(), token: "T".into(), until: 5, user: "ME".into(), namespace: "n".into(), catalog: "c".into(), app: "App".into(), spec: Spec { folder: "{AppData}/G/".into(), include: vec!["*.sav".into()], exclude: vec![] },
            start: Action::Spawn { program: "sh".into(), args: vec!["-c".into(), script.into()], dir: Some(t(&crate::wine::c_drive(&p).join("users/steamuser/AppData/Local/G"))), env: vec![("A".into(), Some("b".into())), ("X".into(), None)] } }
    }
    #[test] fn saves_are_there_before_the_game_and_leave_after_it() {
        let d = std::env::temp_dir().join(format!("zest_epic_play_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); let o = order(&d, "test \"$A\" = b && cat a.sav > seen.txt; echo new > a.sav");
        let o = Order::from_text(&o.to_text()).unwrap(); assert_eq!((o.until, o.spec.include.len(), o.token.as_str()), (5, 1, "T")); let shared = std::rc::Rc::new(std::cell::RefCell::new(Fake::default())); crate::epic_cloud::tests::set(&mut shared.borrow_mut(), "1", &[("a.sav", b"cloud")]);
        let go = |o: &Order| { let s = shared.clone(); play_with(o, &mut move |_| Ok(Box::new(s.clone()))) }; let g = crate::wine::c_drive(Path::new(&o.prefix)).join("users/steamuser/AppData/Local/G");
        assert_eq!(go(&o), Ok(None)); assert_eq!(std::fs::read(g.join("seen.txt")).unwrap(), b"cloud"); assert_eq!(shared.borrow().order.iter().filter(|n| n.starts_with("man")).count(), 2);
        // both changed: the game does not start until the person chose
        std::fs::remove_file(g.join("seen.txt")).unwrap(); std::fs::write(g.join("a.sav"), "mine").unwrap(); crate::epic_cloud::tests::set(&mut shared.borrow_mut(), "99", &[("a.sav", b"else")]); assert!(matches!(go(&o), Ok(Some(_)))); assert!(!g.join("seen.txt").exists());
        std::fs::write(crate::ubisoft_play::choice_file(Path::new(&o.prefix)), "cloud").unwrap(); assert_eq!(go(&o), Ok(None)); assert_eq!(std::fs::read(g.join("seen.txt")).unwrap(), b"else");
        // no answer from Epic: the game starts all the same; one that dies at once is told about
        std::fs::remove_file(g.join("seen.txt")).unwrap(); assert_eq!(play_with(&o, &mut |_| Err("offline".into())), Ok(None)); assert!(g.join("seen.txt").exists()); assert!(play_with(&order(&d, "exit 3"), &mut |_| Err("offline".into())).unwrap_err().contains("code 3")); let _ = std::fs::remove_dir_all(&d);
    }
}
