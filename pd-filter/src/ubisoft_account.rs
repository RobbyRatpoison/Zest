//! A Ubisoft account without Ubisoft Connect: the session the user's own sign-in on Ubisoft's page gives, and the ownership service that lists what that account owns.
//! The session API is plain HTTPS. The rest goes over "Demux", the launcher's own protocol: TLS to one server, each message a 4-byte length (big endian) and protobuf, services
//! opened as numbered connections inside it. Message layouts: the MIT licensed `YoobieRE/ubisoft-demux-node`. Ownership is always Ubisoft's answer for the signed-in account.
//! Tickets, session ids and activation keys are never logged.
use std::io::{Read, Write};
use std::time::Duration;
use serde_json::{json, Value};
use crate::net::Http;

const SESSIONS: &str = "https://public-ubiservices.ubi.com/v3/profiles/sessions";
/// Ubisoft Connect for PC, whose services the session is for.
pub const APP_ID: &str = "f68a4bb5-608a-4ff2-8123-be8ef797e0a6";
/// The website's own sign-in page.
pub const LOGIN_URL: &str = "https://connect.ubisoft.com/login?appId=82b650c0-6cb3-40c0-9f41-25a53b62b206&genomeId=42d07c95-9914-4450-8b38-267c4e462b21&lang=en-US&nextUrl=https:%2F%2Fconnect.ubisoft.com%2Fready";
const HOST: &str = "dmx.upc.ubisoft.com";
/// The launcher version named when the service does not say which one is current (old ones are refused).
const CLIENT_VERSION: u64 = 13423;
const WAIT: Duration = Duration::from_secs(20);
const MAX_MESSAGE: usize = 64 << 20;

#[derive(Debug, PartialEq)]
pub enum UbiErr { /// Ubisoft refused the sign-in.
    Auth(String), Other(String) }
impl UbiErr { pub fn text(self) -> String { match self { UbiErr::Auth(m) | UbiErr::Other(m) => m } } }
fn other(m: impl Into<String>) -> UbiErr { UbiErr::Other(m.into()) }

/// What the sign-in window waits for: the login the page keeps for itself.
pub fn login_done() -> Value { json!({"kind": "storage", "origin": "https://connect.ubisoft.com", "need": ["ticket", "sessionId"], "also": ["rememberMeTicket", "userId", "nameOnPlatform"]}) }

// ------------------------------------------------------------------ the session

#[derive(Clone, Default, PartialEq)]
pub struct Session { pub ticket: String, pub session_id: String, pub remember: String, pub user_id: String, pub name: String, /// Unix time the ticket ends.
    pub ends: i64 }
impl std::fmt::Debug for Session { fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { write!(f, "Session(ends {})", self.ends) } }
impl Session {
    pub fn to_json(&self) -> Value { json!({"ticket": self.ticket, "session_id": self.session_id, "remember": self.remember, "user_id": self.user_id, "name": self.name, "ends": self.ends}) }
    pub fn from_json(v: &Value) -> Option<Session> {
        let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
        Some(Session { ticket: s("ticket"), session_id: s("session_id"), remember: s("remember"), user_id: s("user_id"), name: s("name"), ends: v["ends"].as_i64().unwrap_or(0) }).filter(|s| !s.ticket.is_empty())
    }
}

fn ask(http: &dyn Http, authorization: &str, before: &Session, now: i64) -> Result<Session, UbiErr> {
    let headers = [("Authorization", authorization), ("Ubi-AppId", APP_ID), ("Ubi-RequestedPlatformType", "uplay"), ("Content-Type", "application/json"), ("User-Agent", "Zest")];
    let r = http.post(SESSIONS, &headers, r#"{"rememberMe":true}"#, WAIT).map_err(|_| other("Could not reach Ubisoft."))?;
    crate::net::log(&format!("Ubisoft account: session answered {}", r.status));
    match r.status {
        200..=299 => {}
        408 | 429 | 500.. => return Err(other(format!("Ubisoft did not answer properly (HTTP {}). Try again later.", r.status))),
        s => return Err(UbiErr::Auth(format!("Ubisoft did not accept the sign-in (HTTP {s}). Sign in again."))),
    }
    let j: Value = serde_json::from_str(&r.body).map_err(|_| other("Ubisoft's answer was not readable."))?;
    let or = |k: &str, old: &str| j[k].as_str().filter(|s| !s.is_empty()).unwrap_or(old).to_string();
    let time = |k: &str| j[k].as_str().and_then(crate::sources::xbox::parse_iso_ts);
    // by the server's own clock, so a wrong clock here does not matter
    let ends = now + time("expiration").zip(time("serverTime")).map_or(3600, |(e, s)| (e - s).max(0));
    let s = Session { ticket: or("ticket", ""), session_id: or("sessionId", &before.session_id), remember: or("rememberMeTicket", &before.remember), user_id: or("userId", &before.user_id), name: or("nameOnPlatform", &before.name), ends };
    if s.ticket.is_empty() { return Err(UbiErr::Auth("Ubisoft wants another step to sign in. Sign in again.".into())); }
    Ok(s)
}
/// The website's login (the sign-in window's answer) traded for a session of the PC launcher's kind.
pub fn sign_in(http: &dyn Http, page: &str, now: i64) -> Result<Session, UbiErr> {
    let j: Value = serde_json::from_str(page).map_err(|_| other("That is not a Ubisoft sign-in."))?;
    let s = |k: &str| j[k].as_str().unwrap_or("").to_string();
    let web = Session { ticket: s("ticket"), session_id: s("sessionId"), remember: s("rememberMeTicket"), user_id: s("userId"), name: s("nameOnPlatform"), ends: 0 };
    if web.ticket.is_empty() { return Err(other("That is not a Ubisoft sign-in.")); }
    ask(http, &format!("Ubi_v1 t={}", web.ticket), &web, now)
}
/// A new ticket from the remember-me one (tickets last about three hours).
pub fn renew(http: &dyn Http, old: &Session, now: i64) -> Result<Session, UbiErr> {
    if old.remember.is_empty() { return Err(UbiErr::Auth("The Ubisoft sign-in has ended. Sign in again.".into())); }
    ask(http, &format!("rm_v1 t={}", old.remember), old, now)
}

// ------------------------------------------------------------------ protobuf

#[derive(Clone, Default)] pub struct Out(Vec<u8>);
impl Out {
    fn varint(&mut self, mut v: u64) { loop { let b = (v & 0x7f) as u8; v >>= 7; if v == 0 { self.0.push(b); return; } self.0.push(b | 0x80); } }
    pub fn int(mut self, field: u64, v: u64) -> Self { self.varint(field << 3); self.varint(v); self }
    pub fn bytes(mut self, field: u64, v: &[u8]) -> Self { self.varint(field << 3 | 2); self.varint(v.len() as u64); self.0.extend_from_slice(v); self }
    pub fn float(mut self, field: u64, v: f32) -> Self { self.varint(field << 3 | 5); self.0.extend_from_slice(&v.to_le_bytes()); self }
    pub fn text(self, field: u64, v: &str) -> Self { self.bytes(field, v.as_bytes()) }
    pub fn msg(self, field: u64, v: Out) -> Self { self.bytes(field, &v.0) }
    pub fn done(self) -> Vec<u8> { self.0 }
}
/// A message's fields in order: number, integer value, bytes (for text and messages).
#[derive(Default)] pub struct In<'a>(Vec<(u64, u64, Option<&'a [u8]>)>);
impl<'a> In<'a> {
    pub fn parse(mut b: &'a [u8]) -> Option<In<'a>> {
        fn varint(b: &mut &[u8]) -> Option<u64> { let mut v = 0u64; for i in 0..10 { let (c, rest) = b.split_first()?; *b = rest; v |= u64::from(c & 0x7f) << (7 * i); if c & 0x80 == 0 { return Some(v); } } None }
        fn take<'a>(b: &mut &'a [u8], n: usize) -> Option<&'a [u8]> { if n > b.len() { return None; } let (x, rest) = b.split_at(n); *b = rest; Some(x) }
        let mut f = vec![];
        while !b.is_empty() {
            let tag = varint(&mut b)?;
            match tag & 7 { 0 => { let v = varint(&mut b)?; f.push((tag >> 3, v, None)); } 1 => { take(&mut b, 8)?; } 5 => { take(&mut b, 4)?; }
                2 => { let n = usize::try_from(varint(&mut b)?).ok()?; f.push((tag >> 3, 0, Some(take(&mut b, n)?))); } _ => return None }
        }
        Some(In(f))
    }
    pub fn int(&self, n: u64) -> u64 { self.0.iter().find(|f| f.0 == n && f.2.is_none()).map_or(0, |f| f.1) }
    pub fn bytes(&self, n: u64) -> Option<&'a [u8]> { self.0.iter().find_map(|f| f.2.filter(|_| f.0 == n)) }
    pub fn fields(&self) -> Vec<(u64, Option<&'a [u8]>)> { self.0.iter().map(|f| (f.0, f.2)).collect() }
    pub fn has(&self, n: u64) -> bool { self.0.iter().any(|f| f.0 == n) }
    /// A repeated number, written one by one or packed together.
    pub fn ints(&self, n: u64) -> Vec<u64> {
        let mut out = vec![];
        for f in self.0.iter().filter(|f| f.0 == n) { match f.2 { None => out.push(f.1), Some(b) => { let (mut v, mut shift) = (0u64, 0); for c in b { if shift < 64 { v |= u64::from(c & 0x7f) << shift; } shift += 7; if c & 0x80 == 0 { out.push(v); v = 0; shift = 0; } } } } }
        out
    }
    pub fn text(&self, n: u64) -> String { self.bytes(n).map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default() }
    pub fn msg(&self, n: u64) -> Option<In<'a>> { In::parse(self.bytes(n)?) }
    pub fn all(&self, n: u64) -> Vec<&'a [u8]> { self.0.iter().filter(|f| f.0 == n).filter_map(|f| f.2).collect() }
}

// ------------------------------------------------------------------ Demux

pub trait Wire: Read + Write + Send {}
impl<T: Read + Write + Send> Wire for T {}
pub struct Demux { wire: Box<dyn Wire>, next: u64 }
impl Demux {
    pub fn connect(s: &Session) -> Result<Demux, UbiErr> {
        let fail = |e: String| { crate::net::log(&format!("Ubisoft: no connection to the launcher service: {e}")); other("Could not reach Ubisoft's launcher service.") };
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        let config = rustls::ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into()).with_safe_default_protocol_versions().map_err(|e| fail(e.to_string()))?.with_root_certificates(roots).with_no_client_auth();
        let tls = rustls::ClientConnection::new(config.into(), HOST.try_into().expect("a host name")).map_err(|e| fail(e.to_string()))?;
        let addr = std::net::ToSocketAddrs::to_socket_addrs(&(HOST, 443)).ok().and_then(|mut a| a.next()).ok_or_else(|| fail("no address".into()))?;
        let tcp = std::net::TcpStream::connect_timeout(&addr, WAIT).map_err(|e| fail(e.to_string()))?;
        let _ = (tcp.set_read_timeout(Some(WAIT)), tcp.set_write_timeout(Some(WAIT)));
        Self::start(Box::new(rustls::StreamOwned::new(tls, tcp)), &s.ticket)
    }
    /// Asks for the launcher's current version and gives it as this client's, then says who the user is.
    fn start(wire: Box<dyn Wire>, ticket: &str) -> Result<Demux, UbiErr> {
        let mut d = Demux { wire, next: 1 };
        let latest = d.request(5, Out::default().text(1, "DEFAULT").int(2, 0).int(3, 0)).ok().and_then(|p| In::parse(&p).map(|p| p.int(5))).filter(|v| *v > 0);
        crate::net::log(&format!("Ubisoft: launcher version {latest:?}"));
        d.send(&Out::default().msg(2, Out::default().msg(4, Out::default().int(1, latest.unwrap_or(CLIENT_VERSION)))).done())?;
        let a = d.request(2, Out::default().msg(1, Out::default().text(3, ticket)).text(2, "uplay_pc").int(4, 0))?;
        let a = In::parse(&a).unwrap_or_default();
        if a.int(3) != 0 { return Err(UbiErr::Auth("Ubisoft says this account is blocked.".into())); }
        if a.int(1) == 0 { return Err(UbiErr::Auth("The Ubisoft sign-in has ended. Sign in again.".into())); }
        Ok(d)
    }
    fn send(&mut self, m: &[u8]) -> Result<(), UbiErr> {
        let mut b = (m.len() as u32).to_be_bytes().to_vec(); b.extend_from_slice(m);
        self.wire.write_all(&b).and_then(|_| self.wire.flush()).map_err(|e| other(format!("The connection to Ubisoft broke ({}).", e.kind())))
    }
    fn receive(&mut self) -> Result<Vec<u8>, UbiErr> {
        let broke = |e: std::io::Error| other(format!("Ubisoft's launcher service did not answer ({}).", e.kind()));
        let mut n = [0u8; 4]; self.wire.read_exact(&mut n).map_err(broke)?;
        let n = u32::from_be_bytes(n) as usize; if n > MAX_MESSAGE { return Err(other("Ubisoft sent an answer that is too large.")); }
        let mut b = vec![0u8; n]; self.wire.read_exact(&mut b).map_err(broke)?; Ok(b)
    }
    /// One request of Demux itself; the answer's own part (its field has the request's number).
    fn request(&mut self, field: u64, body: Out) -> Result<Vec<u8>, UbiErr> {
        let id = self.next; self.next += 1;
        self.send(&Out::default().msg(1, Out::default().int(1, id).msg(field, body)).done())?;
        for _ in 0..200 {
            let b = self.receive()?; let Some(m) = In::parse(&b) else { continue };
            if m.msg(2).is_some_and(|p| p.bytes(5).is_some()) { return Err(other("Ubisoft no longer accepts this version of its launcher protocol. Zest needs an update.")); }
            if let Some(r) = m.msg(1).filter(|r| r.int(1) == id) { return Ok(r.bytes(field).unwrap_or(&[]).to_vec()); }
        }
        Err(other("Ubisoft's launcher service gave no answer."))
    }
    /// Opens a service ("ownership_service", "download_service").
    pub fn open(&mut self, service: &str) -> Result<Service, UbiErr> {
        let r = self.request(3, Out::default().text(2, service))?; let r = In::parse(&r).unwrap_or_default();
        if r.int(2) == 0 { return Err(other(format!("Ubisoft did not open its {service}."))); }
        Ok(Service { id: r.int(1), next: 1 })
    }
    /// One request to a service whose messages go without the outer wrapper the others have (`achievements_service`).
    pub fn call_bare(&mut self, s: &mut Service, build: impl FnOnce(Out) -> Out) -> Result<Vec<u8>, UbiErr> {
        let id = s.next; s.next += 1; let m = build(Out::default().int(1, id)).done(); let mut framed = (m.len() as u32).to_be_bytes().to_vec(); framed.extend_from_slice(&m);
        self.send(&Out::default().msg(2, Out::default().msg(1, Out::default().int(1, s.id).bytes(2, &framed))).done())?;
        for _ in 0..200 {
            let b = self.receive()?; let Some(push) = In::parse(&b).and_then(|m| m.msg(2)) else { continue };
            if push.msg(2).is_some_and(|c| c.int(1) == s.id) { return Err(other("Ubisoft closed the connection.")); }
            let Some(data) = push.msg(1).filter(|d| d.int(1) == s.id).and_then(|d| d.bytes(2)).filter(|d| d.len() >= 4) else { continue };
            if In::parse(&data[4..]).is_some_and(|x| x.int(1) == id) { return Ok(data[4..].to_vec()); }
        }
        Err(other("Ubisoft's service gave no answer."))
    }
    /// One request to a service: `build` gets a request holding its number. The answer is the service's response message.
    pub fn call(&mut self, s: &mut Service, build: impl FnOnce(Out) -> Out) -> Result<Vec<u8>, UbiErr> {
        let id = s.next; s.next += 1;
        let m = Out::default().msg(1, build(Out::default().int(1, id))).done();
        let mut framed = (m.len() as u32).to_be_bytes().to_vec(); framed.extend_from_slice(&m);
        self.send(&Out::default().msg(2, Out::default().msg(1, Out::default().int(1, s.id).bytes(2, &framed))).done())?;
        for _ in 0..200 {
            let b = self.receive()?; let Some(push) = In::parse(&b).and_then(|m| m.msg(2)) else { continue };
            if push.msg(2).is_some_and(|c| c.int(1) == s.id) { return Err(other("Ubisoft closed the connection.")); }
            let Some(data) = push.msg(1).filter(|d| d.int(1) == s.id).and_then(|d| d.bytes(2)).filter(|d| d.len() >= 4) else { continue };
            if let Some(r) = In::parse(&data[4..]).and_then(|m| m.bytes(1)) { if In::parse(r).is_some_and(|x| x.int(1) == id) { return Ok(r.to_vec()); } }
        }
        Err(other("Ubisoft's service gave no answer."))
    }
}
pub struct Service { id: u64, next: u64 }

// ------------------------------------------------------------------ what the account owns

#[derive(Clone, PartialEq)]
pub struct Owned { pub product: u64, pub uplay: u64, pub kind: u64, pub state: u64, pub space_id: String, pub app_id: String, /// The build's name; empty = nothing to download.
    pub manifest: String, /// The game's own activation key, for the few that ask the launcher for it.
    pub cd_key: String, /// The launcher's YAML about the game.
    pub config: String, pub suspended: bool, /// The products it is tied to (an add-on's game, a game's add-ons).
    pub part_of: Vec<u64>, /// How it is owned, in the words of the messages to a game: 1 = bought, 2 = trial, 3 = subscription.
    pub activation: u64 }
impl Owned { /// A game itself (not an add-on, a trial or a bundle) that can be downloaded.
    pub fn is_game(&self) -> bool { self.kind == 0 && self.state != 4 && !self.suspended && !self.manifest.is_empty() } }

pub fn owned(d: &mut Demux, own: &mut Service, s: &Session) -> Result<Vec<Owned>, UbiErr> {
    let r = d.call(own, |q| q.msg(2, Out::default().int(2, 1).int(3, 7)).text(30, &s.ticket).text(31, &s.session_id))?;
    let r = In::parse(&r).and_then(|r| r.msg(2)).filter(|r| r.int(1) != 0).ok_or_else(|| other("Ubisoft did not give the list of owned games."))?;
    Ok(r.msg(2).map(|l| l.all(1)).unwrap_or_default().into_iter().filter_map(In::parse).filter(|g| g.int(20) != 0).map(|g| Owned {
        product: g.int(1), uplay: Some(g.int(19)).filter(|u| *u != 0).unwrap_or(g.int(1)), kind: g.int(8), state: g.int(13), space_id: g.text(30), app_id: g.text(31), cd_key: g.text(2), manifest: g.text(21).trim().to_string(),
        config: g.text(17), part_of: g.ints(16), activation: if g.int(33) == 1 { 2 } else if g.int(36) == 2 { 3 } else { 1 }, suspended: g.int(34) != 0 || g.int(33) == 2 || g.int(37) != 0 }).collect())
}

/// A connection that has the account's list: (connection, ownership service, everything owned). Ubisoft drops connections now and then, more so when asked often: tried again, further apart.
pub fn open_owned(s: &Session) -> Result<(Demux, Service, Vec<Owned>), UbiErr> {
    for wait in [1000, 3000, 8000, 0u64] {
        match (|| { let mut d = Demux::connect(s)?; let mut own = d.open("ownership_service")?; let l = owned(&mut d, &mut own, s)?; Ok((d, own, l)) })() {
            Err(UbiErr::Other(e)) if wait > 0 => { crate::net::log(&format!("Ubisoft: connecting again: {e}")); std::thread::sleep(Duration::from_millis(wait)); }
            r => return r,
        }
    }
    unreachable!("the last try returns")
}
/// Ubisoft's word that the account owns `product`, which its download service asks for.
pub fn ownership_token(d: &mut Demux, own: &mut Service, s: &Session, product: u64) -> Result<String, UbiErr> {
    let r = d.call(own, |q| q.msg(28, Out::default().int(1, product)).text(30, &s.ticket).text(31, &s.session_id))?;
    In::parse(&r).and_then(|r| r.msg(28).or_else(|| r.msg(27))).filter(|t| t.int(1) != 0).map(|t| t.text(2)).filter(|t| !t.is_empty()).ok_or_else(|| other("Ubisoft did not confirm that this account owns the game."))
}

/// The ticket a game shows Ubisoft: Ubisoft's own, for this account and this game. Refused for a game the account does not own.
pub fn game_ticket(d: &mut Demux, own: &mut Service, s: &Session, uplay: u64) -> Result<String, UbiErr> {
    let r = d.call(own, |q| q.msg(14, Out::default().int(1, uplay)).text(30, &s.ticket).text(31, &s.session_id))?;
    let r = In::parse(&r).and_then(|r| r.msg(13)).unwrap_or_default();
    if r.int(1) != 0 && !r.text(2).is_empty() { return Ok(r.text(2)); }
    Err(other(match r.int(3) { 2 => "Ubisoft says this account does not own the game.".into(), 3 | 4 => "Ubisoft has suspended this game for the account.".to_string(), 5 => "This game is not released yet.".into(), _ => "Ubisoft gave no ticket for this game.".into() }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::net::{NetError, Response};
    use std::sync::{Arc, Mutex};

    struct Site(u16, Mutex<Vec<String>>);
    impl Http for Site {
        fn get(&self, _: &str, _: &[(&str, &str)], _: Duration) -> Result<Response, NetError> { panic!("no GET") }
        fn post(&self, u: &str, h: &[(&str, &str)], _: &str, _: Duration) -> Result<Response, NetError> {
            assert_eq!(u, SESSIONS); self.1.lock().unwrap().push(h.iter().find(|x| x.0 == "Authorization").unwrap().1.into());
            Ok(Response { status: self.0, retry_after: None, body: json!({"ticket": "PC", "sessionId": "S2", "rememberMeTicket": "R2", "userId": "u", "nameOnPlatform": "Player", "expiration": "2026-12-24T23:00:00.0000000Z", "serverTime": "2026-12-24T20:00:00.0000000Z"}).to_string() })
        }
    }
    #[test] fn the_pages_login_becomes_a_session_that_renews_itself() {
        let site = Site(200, Mutex::default());
        let s = sign_in(&site, r#"{"ticket":"WEB","sessionId":"S1"}"#, 1000).unwrap();
        assert_eq!((s.ticket.as_str(), s.remember.as_str(), s.ends), ("PC", "R2", 1000 + 3 * 3600)); assert_eq!(Session::from_json(&s.to_json()), Some(s.clone()));
        renew(&site, &s, 0).unwrap(); assert_eq!(*site.1.lock().unwrap(), ["Ubi_v1 t=WEB", "rm_v1 t=R2"]);
        assert!(!format!("{s:?}").contains("PC"));
        assert!(matches!(renew(&Site(401, Mutex::default()), &s, 0), Err(UbiErr::Auth(_)))); assert!(matches!(renew(&Site(503, Mutex::default()), &s, 0), Err(UbiErr::Other(_))));
    }

    /// The launcher service, answering from a script: each write is read as one message and answered at once.
    struct Fake { out: std::collections::VecDeque<u8>, ok: bool, seen: Arc<Mutex<Vec<u64>>> }
    impl Read for Fake { fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> { let n = b.len().min(self.out.len()); for x in &mut b[..n] { *x = self.out.pop_front().unwrap(); } Ok(n) } }
    impl Write for Fake {
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            let mut say = |m: Vec<u8>| { self.out.extend((m.len() as u32).to_be_bytes()); self.out.extend(m); };
            let m = In::parse(&b[4..]).unwrap();
            if let Some(r) = m.msg(1) {
                let id = r.int(1);
                if let Some(p) = r.msg(5) { assert_eq!(p.text(1), "DEFAULT"); say(Out::default().msg(1, Out::default().int(1, id).msg(5, Out::default().int(1, 1).int(5, 20000))).done()); }
                if let Some(a) = r.msg(2) { assert_eq!(a.msg(1).unwrap().text(3), "PC"); say(Out::default().msg(1, Out::default().int(1, id).msg(2, Out::default().int(1, self.ok as u64))).done()); }
                if let Some(o) = r.msg(3) { assert_eq!(o.text(2), "ownership_service"); say(Out::default().msg(2, Out::default().msg(3, Out::default())).done()); say(Out::default().msg(1, Out::default().int(1, id).msg(3, Out::default().int(1, 77).int(2, 1))).done()); }
            } else if let Some(v) = m.msg(2).and_then(|p| p.msg(4)) { assert_eq!(v.int(1), 20000, "the version the service named");
            } else if let Some(d) = m.msg(2).and_then(|p| p.msg(1)) {
                assert_eq!(d.int(1), 77); let q = In::parse(&d.bytes(2).unwrap()[4..]).unwrap().msg(1).unwrap(); self.seen.lock().unwrap().push(q.int(1)); assert_eq!((q.text(30), q.text(31)), ("PC".into(), "S".into()));
                let game = |p: u64, kind: u64, owned: u64, man: &str| Out::default().int(1, p).int(8, kind).int(13, 3).int(20, owned).text(21, man).text(30, "space").text(17, "root:\n  name: X\n");
                let list = Out::default().msg(1, game(5, 0, 1, "M")).msg(1, game(6, 1, 1, "M")).msg(1, game(7, 0, 0, "M")).msg(1, game(8, 0, 1, ""));
                let a = Out::default().msg(1, Out::default().int(1, q.int(1)).msg(2, Out::default().int(1, 1).msg(2, list))).done();
                let mut f = (a.len() as u32).to_be_bytes().to_vec(); f.extend(a); say(Out::default().msg(2, Out::default().msg(1, Out::default().int(1, 77).bytes(2, &f))).done());
            }
            Ok(b.len())
        }
    }
    #[test] fn the_owned_games_come_from_the_ownership_service() {
        let seen = Arc::new(Mutex::new(vec![]));
        let mut d = Demux::start(Box::new(Fake { out: Default::default(), ok: true, seen: seen.clone() }), "PC").unwrap();
        let mut own = d.open("ownership_service").unwrap();
        let g = owned(&mut d, &mut own, &Session { ticket: "PC".into(), session_id: "S".into(), ..Default::default() }).unwrap();
        assert_eq!(g.iter().map(|g| (g.product, g.uplay, g.is_game())).collect::<Vec<_>>(), [(5, 5, true), (6, 6, false), (8, 8, false)], "what is not owned is left out");
        assert_eq!(*seen.lock().unwrap(), [1]);
        assert!(matches!(Demux::start(Box::new(Fake { out: Default::default(), ok: false, seen }), "PC"), Err(UbiErr::Auth(_))));
    }
    #[test] fn broken_messages_are_refused_not_a_crash() { for b in [&[0x0a, 0xff][..], &[0x0a, 5, 1], &[0xff; 12], &[0x0b]] { assert!(In::parse(b).is_none()); } assert!(In::parse(&[]).is_some()); }

    /// With the real account: opens the sign-in window when nothing is kept yet (`ZEST_LOGIN_HELPER`), keeps the session in the keyring under a name of its own, lists the owned games.
    #[test] #[ignore] fn real_ubisoft_library() {
        let s = real_session();
        let mut d = Demux::connect(&s).expect("connect"); let mut own = d.open("ownership_service").expect("open"); let g = owned(&mut d, &mut own, &s).expect("owned");
        println!("owned: {} entries, {} games to download", g.len(), g.iter().filter(|g| g.is_game()).count());
        for g in g.iter().filter(|g| g.kind != 0) { let name = |k: &str| g.config.lines().find_map(|l| l.trim().strip_prefix(k).map(|v| v.trim().to_string())).unwrap_or_default();
            println!("add-on {:>6} kind {} state {} build {} part of {:?}: {:?} / {:?}", g.product, g.kind, g.state, !g.manifest.is_empty(), g.part_of, name("name:"), name("l1:")); }
        for g in g.iter().filter(|g| g.kind == 0) { let e = crate::sources::ubisoft::parse_entry(g.product, g.uplay, g.config.as_bytes());
            println!("{:>6} {:>6} state {} build {} {} {:?}", g.product, g.uplay, g.state, g.manifest, e.as_ref().map_or("?", |e| &e.name), e.as_ref().and_then(|e| e.third_party_platform.clone())); }
    }
    /// What Ubisoft has on record, for every game with achievements (only reads: nothing waits in the empty folder it uses).
    #[test] #[ignore] fn real_ubisoft_achievements() {
        let s = real_session(); let (d, _own, l) = open_owned(&s).expect("connect"); drop(d); let http = crate::net::UreqHttp::new(); crate::net::set_logger(|m| println!("{m}"));
        for g in l.iter().filter(|g| g.is_game()) { let dir = std::env::temp_dir().join(format!("zest_ubi_ach_live_{}_{}", std::process::id(), g.product));
            if let Some(a) = crate::ubisoft_achievements::Achievements::of(&http, &s, &g.config, &dir) { a.sync(); let all = |only| In::parse(&a.answer(&In::parse(&Out::default().msg(1, Out::default().int(1, 1).int(2, only)).done()).unwrap()).unwrap().done()).unwrap().msg(1).unwrap().all(3).into_iter().map(|x| { let x = In::parse(x).unwrap(); (x.text(2), x.int(5)) }).collect::<Vec<_>>();
                println!("{:>6}: {} of {} earned {:?}", g.product, all(1).len(), all(0).len(), all(1)); }
            let _ = std::fs::remove_dir_all(&dir); }
    }
    /// Which games have saves in Ubisoft's cloud? Only reads the list (slots, sizes, times).
    #[test] #[ignore] fn real_ubisoft_cloud_saves() {
        let s = real_session(); let http = crate::net::UreqHttp::new(); let (d, _own, l) = open_owned(&s).expect("connect"); drop(d); let auth = format!("Ubi_v1 t={}", s.ticket);
        for g in l.iter().filter(|g| g.is_game()) {
            let u = format!("https://public-ubiservices.ubi.com/v1/profiles/{}/entities?name=upcCloudSaveUplayId_{}", s.user_id, g.product);
            let r = crate::net::Http::get(&http, &u, &[("Ubi-AppId", APP_ID), ("Ubi-SessionId", &s.session_id), ("Authorization", &auth)], Duration::from_secs(15));
            match r { Err(e) => println!("{}: {}", g.product, e.0), Ok(r) => { let v: Value = serde_json::from_str(&r.body).unwrap_or_default(); let e = v["entities"].as_array().cloned().unwrap_or_default();
                println!("{:>6} {}: {}", g.product, r.status, e.iter().map(|e| format!("revision {} on {}: {}", e["revision"], e["obj"]["timestamp"], e["obj"]["slots"])).collect::<Vec<_>>().join(" | ")); } }
        }
    }
    /// Downloads the cloud saves of ZEST_UBI_PRODUCTS (numbers with commas) into ZEST_OUT and prints how each file starts next to what the list says of it. Changes nothing at Ubisoft.
    #[test] #[ignore] fn real_ubisoft_cloud_download() {
        use std::io::Read; let s = real_session(); let http = crate::net::UreqHttp::new(); let out = std::path::PathBuf::from(std::env::var("ZEST_OUT").unwrap()); let (mut d, mut own, _) = open_owned(&s).expect("connect"); let mut cloud = d.open("cloudsave_service").map_err(|e| e.text()).expect("service");
        for p in std::env::var("ZEST_UBI_PRODUCTS").unwrap().split(',').map(|p| p.parse::<u64>().unwrap()) {
            let u = format!("https://public-ubiservices.ubi.com/v1/profiles/{}/entities?name=upcCloudSaveUplayId_{p}", s.user_id); let auth = format!("Ubi_v1 t={}", s.ticket);
            let r = crate::net::Http::get(&http, &u, &[("Ubi-AppId", APP_ID), ("Ubi-SessionId", &s.session_id), ("Authorization", &auth)], Duration::from_secs(15)).unwrap(); let v: Value = serde_json::from_str(&r.body).unwrap();
            let token = ownership_token(&mut d, &mut own, &s, p).map_err(|e| e.text()).unwrap();
            for slot in v["entities"][0]["obj"]["slots"].as_array().cloned().unwrap_or_default() { let id = slot["id"].to_string();
                let r = d.call(&mut cloud, |q| q.msg(2, Out::default().text(1, &token).int(2, p).int(3, 2).msg(4, Out::default().text(1, &id)))).map_err(|e| e.text()).unwrap(); let r = In::parse(&r).and_then(|r| r.msg(2)).unwrap_or_default();
                let Some(url) = r.msg(2).map(|h| h.text(2)).filter(|u| u.starts_with("https://")) else { println!("{p}/{id}: status {} and no address", r.int(1)); continue };
                match http.get_bytes(&url, &[], Duration::from_secs(30)) { Err(e) => println!("{p}/{id}: {}", e.0), Ok((c, b)) => { let mut t = vec![]; let z = flate2::read::ZlibDecoder::new(&b[..]).take(64 << 20).read_to_end(&mut t);
                    println!("{p}/{id}: HTTP {c}, {} bytes, unpacked {z:?}; list says {} bytes, {}", b.len(), slot["size"], slot["hash"]); if c == 200 { std::fs::write(out.join(format!("{p}-{id}.save")), if z.is_ok() { &t } else { &b }).unwrap(); } } } }
        }
    }
    pub(crate) fn real_session() -> Session {
        let (http, v, now) = (crate::net::UreqHttp::new(), crate::secrets::platform_vault().expect("a keyring"), crate::signins::now());
        const NAME: &str = "dev/ubisoft-session";
        let kept = v.get(NAME).and_then(|t| serde_json::from_str(&t).ok()).and_then(|j: Value| Session::from_json(&j));
        let s = match kept { Some(s) if s.ends > now + 600 => s, Some(s) => renew(&http, &s, now).expect("renew"),
            None => { let h = crate::weblogin::helper_path().expect("ZEST_LOGIN_HELPER"); sign_in(&http, &crate::weblogin::run(&h, "Sign in to Ubisoft", LOGIN_URL, &login_done(), 600).expect("the window"), now).expect("sign in") } };
        println!("session: {} minutes left, remember-me {}", (s.ends - now) / 60, !s.remember.is_empty()); assert!(v.put(NAME, &s.to_json().to_string()));
        s
    }
}
