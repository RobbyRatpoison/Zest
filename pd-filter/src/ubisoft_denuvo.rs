//! A game with Denuvo asks the launcher for its activation: it hands over a request of its own making and waits for a game token. Zest passes the request on to Ubisoft's
//! `denuvo_service` with Ubisoft's own word that the account owns the game, and hands Ubisoft's answer back. Nothing in it is made or changed here.
//! Message layouts: `YoobieRE/ubisoft-demux-node` (MIT), `uplayauxdll` for the game's side and `denuvo_service` for Ubisoft's. First worked with Far Cry 5 on 2026-12-25.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use crate::net::log;
use crate::ubisoft_account::{open_owned, ownership_token, In, Out, Session, UbiErr};

/// Why there is no token.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Refused { TooMany, Failed, Offline, NotOwned, TimedOut, Server }
impl Refused {
    /// Ubisoft's number for it, as a game is told.
    fn code(self) -> u64 { match self { Refused::TooMany => 1, Refused::Failed => 2, Refused::Offline => 3, Refused::NotOwned => 4, Refused::TimedOut => 5, Refused::Server => 6 } }
    pub fn text(self) -> &'static str {
        match self {
            Refused::TooMany => "Ubisoft says this game has been activated too many times lately (this is Denuvo copy protection). Try again tomorrow.",
            Refused::Offline => "Zest could not reach Ubisoft to activate this game (Denuvo copy protection). Check the connection and try again.",
            Refused::NotOwned => "Ubisoft says this account does not own the game.",
            Refused::Failed | Refused::TimedOut | Refused::Server => "Ubisoft did not activate this game (Denuvo copy protection). Try again later, or play it through Ubisoft Connect.",
        }
    }
}
type Ask = Box<dyn Fn(&[u8]) -> Result<Vec<u8>, Refused> + Send + Sync>;
pub struct Activation { ask: Ask, /// The last token, in the game's prefix: each new one counts against the account's activations.
    kept: PathBuf, /// Why the last request failed. Held while asking, so that two requests never spend two activations.
    failed: Mutex<Option<Refused>> }

impl Activation {
    pub fn new(ask: Ask, prefix: &Path) -> Activation { Activation { ask, kept: prefix.join("zest/denuvo-token"), failed: Mutex::new(None) } }
    pub fn of(s: &Session, product: u64, prefix: &Path) -> Arc<Activation> {
        let s = s.clone(); Arc::new(Activation::new(Box::new(move |request| from_ubisoft(&s, product, request)), prefix))
    }
    pub fn failed(&self) -> Option<Refused> { *self.failed.lock().unwrap_or_else(|e| e.into_inner()) }
    /// The answer to one message on the game's activation pipe.
    pub fn answer(&self, m: &In) -> Option<Vec<u8>> {
        let e = Out::default; let reply = |field: u64, body: Out| Some(e().int(1, m.int(1)).msg(field, body).done());
        // "are you there": yes
        if m.has(2) { return reply(2, e().int(1, 1)); }
        let a = m.msg(3)?;
        if a.has(1) { let _ = std::fs::remove_file(&self.kept); return reply(3, e()); }
        if let Some(q) = a.msg(2) {
            return match self.token(q.bytes(2)?) {
                Ok(t) => reply(3, e().msg(2, e().int(2, 1).bytes(4, &t))),
                Err(r) => reply(3, e().msg(2, e().int(2, if r == Refused::Offline { 3 } else { 2 }).int(3, r.code()))),
            };
        }
        // the other kind of ticket, which Zest does not have: an error, so that the game does not wait for it
        if a.has(3) { log("Ubisoft Denuvo: the game asked for a ticket Zest does not have"); if !self.kept.is_file() { *self.failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(Refused::Failed); } return reply(3, e().msg(3, e().int(2, 2).int(3, Refused::Failed.code()))); }
        None
    }
    fn token(&self, request: &[u8]) -> Result<Vec<u8>, Refused> {
        let mut failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = std::fs::read(&self.kept).ok().filter(|t| !t.is_empty()) { return Ok(t); }
        let r = (self.ask)(request);
        *failed = r.as_ref().err().copied();
        match &r {
            Ok(t) => { log("Ubisoft Denuvo: activated"); if self.kept.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(&self.kept, t)).is_err() { log("Ubisoft Denuvo: could not keep the token"); } }
            Err(e) => log(&format!("Ubisoft Denuvo: not activated: {e:?}")),
        }
        r
    }
}

/// One request, not repeated when it fails: Ubisoft may have counted it.
fn from_ubisoft(s: &Session, product: u64, request: &[u8]) -> Result<Vec<u8>, Refused> {
    let offline = |e: UbiErr| { log(&format!("Ubisoft Denuvo: {}", e.text())); Refused::Offline };
    // Ubisoft hangs up on a connection that asks for proof before it has asked for the list
    let (mut d, mut own, _) = open_owned(s).map_err(offline)?;
    let proof = ownership_token(&mut d, &mut own, s, product).map_err(offline)?;
    let mut service = d.open("denuvo_service").map_err(offline)?;
    let r = d.call(&mut service, |q| q.msg(2, Out::default().text(1, &proof).bytes(2, request))).map_err(offline)?;
    token_in(&r)
}
/// The token in Ubisoft's answer, or why there is none.
fn token_in(response: &[u8]) -> Result<Vec<u8>, Refused> {
    let r = In::parse(response).ok_or(Refused::Server)?;
    match r.int(2) {
        0 => r.msg(3).and_then(|t| t.bytes(1).filter(|t| !t.is_empty()).map(<[u8]>::to_vec)).ok_or(Refused::Failed),
        1 => Err(Refused::NotOwned), 3 => Err(Refused::TooMany), 4 => Err(Refused::TimedOut), 5 => Err(Refused::Server), _ => Err(Refused::Failed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn asking(prefix: &Path, result: Result<Vec<u8>, Refused>) -> (Activation, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0)); let count = asked.clone();
        (Activation::new(Box::new(move |q| { assert_eq!(q, b"request"); count.fetch_add(1, Ordering::Relaxed); result.clone() }), prefix), asked)
    }
    fn place(tag: &str) -> PathBuf { let d = std::env::temp_dir().join(format!("zest_ubi_denuvo_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); d }
    fn say(a: &Activation, m: Out) -> Vec<u8> { a.answer(&In::parse(&m.done()).unwrap()).unwrap() }
    fn wants_token() -> Out { Out::default().int(1, 7).msg(3, Out::default().msg(2, Out::default().bytes(2, b"request"))) }

    #[test] fn ubisofts_token_reaches_the_game_and_one_activation_is_spent() {
        let t = place("spent"); let (a, asked) = asking(&t, Ok(b"token".to_vec()));
        let hello = say(&a, Out::default().int(1, 1).msg(2, Out::default().int(1, 205))); assert_eq!(In::parse(&hello).unwrap().msg(2).unwrap().int(1), 1);
        for _ in 0..2 {
            let r = say(&a, wants_token()); let r = In::parse(&r).unwrap(); assert_eq!(r.int(1), 7);
            let r = r.msg(3).unwrap().msg(2).unwrap(); assert_eq!((r.int(2), r.bytes(4)), (1, Some(&b"token"[..])));
        }
        assert_eq!(asked.load(Ordering::Relaxed), 1);
        // a token the game throws away is asked for anew
        say(&a, Out::default().int(1, 8).msg(3, Out::default().msg(1, Out::default()))); say(&a, wants_token()); assert_eq!(asked.load(Ordering::Relaxed), 2); assert_eq!(a.failed(), None);
    }
    #[test] fn a_refusal_reaches_the_game_and_nothing_is_kept() {
        let t = place("refused"); let (a, _) = asking(&t, Err(Refused::TooMany));
        let r = say(&a, wants_token()); let r = In::parse(&r).unwrap().msg(3).unwrap().msg(2).unwrap(); assert_eq!((r.int(2), r.int(3), r.has(4)), (2, 1, false));
        assert_eq!(a.failed(), Some(Refused::TooMany)); assert!(!t.join("zest/denuvo-token").exists());
    }
    /// Where Ubisoft stops listening, step by step, with a request no game made (it cannot activate anything).
    #[test] #[ignore] fn real_ubisoft_denuvo_probe() {
        let s = crate::ubisoft_account::tests::real_session(); let product = 1803;
        for bare in [false, true] {
            let (mut d, mut own, _) = open_owned(&s).map_err(UbiErr::text).expect("connect");
            let proof = ownership_token(&mut d, &mut own, &s, product).map_err(UbiErr::text).expect("ownership token"); println!("ownership token: {} characters", proof.len());
            let mut v = match d.open("denuvo_service") { Ok(v) => v, Err(e) => { println!("open: {}", e.text()); continue; } }; println!("denuvo service open");
            let body = |q: Out| q.msg(2, Out::default().text(1, &proof).bytes(2, b"not a request"));
            let r = if bare { d.call_bare(&mut v, body) } else { d.call(&mut v, body) };
            match r { Ok(r) => println!("bare={bare}: fields {:?}, result {}", In::parse(&r).map(|m| m.fields().iter().map(|f| f.0).collect::<Vec<_>>()), In::parse(&r).map_or(99, |m| m.int(2))), Err(e) => println!("bare={bare}: {}", e.text()) }
        }
    }
    #[test] fn ubisofts_answer_is_read() {
        let ok = Out::default().int(1, 1).msg(3, Out::default().text(1, "token")).done(); assert_eq!(token_in(&ok), Ok(b"token".to_vec()));
        assert_eq!(token_in(&Out::default().int(1, 1).int(2, 3).done()), Err(Refused::TooMany)); assert_eq!(token_in(&Out::default().int(1, 1).done()), Err(Refused::Failed));
    }
}
