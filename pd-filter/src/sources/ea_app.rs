//! EA App as a library source (port of PlayDate's `plugins/ea_app/ea.py`). Sign-in is a pasted access token (EA's token page, a redirect address or the bare token); the library is
//! the account's owned PC base games from EA's Juno GraphQL service, named with their store slug, content id (a game granted under two offer ids is imported once) and art,
//! with the date each was granted from the identity gateway. The website's token lasts about four hours and cannot be renewed, so it is traded once for the EA App's own kind of
//! sign-in (`renewable`): three days, renewed quietly with a token that lasts 60 days and is replaced at every renewal. When EA refuses the trade, the four-hour token is used as before.
//! Install, launch and uninstall open the EA App, unless Zest downloads EA games itself (Linux and macOS, opt-in: `ea_install.rs`, `ea_play.rs`); install detection reads the Wine prefix's registry and
//! `installerdata.xml` files (`ea_manifest.rs`). The install watcher is not built: the scan runs at start and after a sync.
use super::{Action, AuthBegin, AuthStatus, Caps, DlcOffer, GameRef, Installed, InstalledRow, Launch, LibrarySource, SourceCtx};
use super::ea_install as ei;
use crate::importer::GameRecord;
use crate::net::{log, Cancel, Http};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const IDENTITY_URL: &str = "https://gateway.ea.com/proxy/identity/pids/me";
const JUNO_API: &str = "https://service-aggregation-layer.juno.ea.com/graphql";
const TOKEN_PAGE: &str = "https://accounts.ea.com/connect/auth?client_id=ORIGIN_JS_SDK&response_type=token&redirect_uri=nucleus:rest";   // no prompt=none: a signed-out browser gets EA's sign-in page and then the token, not a login_required answer
/// Where ea.com itself sends someone to sign in (its home page asks the same address with `prompt=none`). The older `www.ea.com/login` stopped existing in December 2026.
const WEB_LOGIN: &str = "https://accounts.ea.com/connect/auth?client_id=DX_DROP_JS_WEB_APP&response_type=token&redirect_uri=https%3A%2F%2Fwww.ea.com%2Fstatic-pages%2Fauth.html";
/// The EA App's own public client, the one other open-source EA launchers use too (the secret ships inside the EA App and inside EA's games, so it protects nothing).
pub(super) const APP_CLIENT: &str = "JUNO_PC_CLIENT";
const APP_SECRET: &str = "4mRLtYMb6vq9qglomWEaT4ChxsXWcyqbQpuBNfMPOYOiDmYYQmjuaBsF2Zp0RyVeWkfqhE9TuGgAw7te";
const APP_REDIRECT: &str = "qrc:///html/login_successful.html";
pub(super) const AUTH_URL: &str = "https://accounts.ea.com/connect/auth";
const TOKEN_URL: &str = "https://accounts.ea.com/connect/token";
/// A sign-in with less than this left is renewed (it lasts three days). Until it runs out it still works, so a renewal that fails for want of a network costs nothing.
const RENEW_BEFORE: i64 = 24 * 3600;
pub(super) const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 QtWebEngine/5.8.0";

const ENTITLEMENTS_QUERY: &str = "query getEntitlements($limit: Int, $next: String) { me { ownedGameProducts(locale: \"DEFAULT\" entitlementEnabled: true storefronts: [EA] type: [DIGITAL_FULL_GAME, PACKAGED_FULL_GAME] platforms: [PC] paging: { limit: $limit, next: $next }) { next items { originOfferId product { baseItem { gameType } } } } } }";
const DLC_QUERY: &str = "query getExtras($limit: Int, $next: String) { me { ownedGameProducts(locale: \"DEFAULT\" entitlementEnabled: true type: [DIGITAL_EXTRA_CONTENT] platforms: [PC] paging: { limit: $limit, next: $next }) { next items { originOfferId } } } }";
/// Asked for the extras and the game together: an extra names its game by the game's slug.
const DLC_DETAILS_QUERY: &str = "query getExtraOffers($offerIds: [String!]!) { legacyOffers(offerIds: $offerIds, locale: \"DEFAULT\") { offerId: id displayName displayType isDownloadable } gameProducts(offerIds: $offerIds, locale: \"DEFAULT\") { items { originOfferId name gameSlug baseItem { baseGameSlug } } } }";
const GAMES_QUERY: &str = "query getOffers($offerIds: [String!]!) { legacyOffers(offerIds: $offerIds, locale: \"DEFAULT\") { offerId: id contentId } gameProducts(offerIds: $offerIds, locale: \"DEFAULT\") { items { id originOfferId gameSlug baseItem { title keyArt { largestImage { path } } packArt { largestImage { path } } } } } }";

fn now() -> i64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) }
fn text<'a>(v: &'a Value, k: &str) -> &'a str { v.get(k).and_then(|x| x.as_str()).unwrap_or("") }

// ---------------------------------------------------------------- pure parts (checked against the Python)

/// `_parse_token_input`: the access token and its life in seconds out of whatever was pasted (a bare token, EA's JSON, a redirect address or fragment).
pub fn parse_token_input(raw: &str) -> (Option<String>, Option<i64>) {
    static A: OnceLock<Regex> = OnceLock::new(); static E: OnceLock<Regex> = OnceLock::new(); static J: OnceLock<Regex> = OnceLock::new(); static B: OnceLock<Regex> = OnceLock::new(); static C: OnceLock<Regex> = OnceLock::new();
    let raw = raw.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    if raw.starts_with('{') {
        if let Ok(o) = serde_json::from_str::<Value>(raw) {
            let tok = o.get("access_token").and_then(|t| t.as_str()).unwrap_or("");
            let exp = o.get("expires_in").and_then(|e| e.as_i64().or_else(|| e.as_str().and_then(|s| s.parse().ok())));
            return ((!tok.is_empty()).then(|| tok.to_string()), exp);
        }
    }
    if let Some(m) = A.get_or_init(|| Regex::new(r#"(?:^|[#?&\s"])access_token=([^&\s"']+)"#).unwrap()).captures(raw) {
        let exp = E.get_or_init(|| Regex::new(r"(?:^|[#?&\s])expires_in=(\d+)").unwrap()).captures(raw).and_then(|c| c[1].parse().ok());
        return (Some(m[1].to_string()), exp);
    }
    if let Some(m) = J.get_or_init(|| Regex::new(r#""access_token"\s*:\s*"([^"]+)""#).unwrap()).captures(raw) { return (Some(m[1].to_string()), None); }
    let has_ws = B.get_or_init(|| Regex::new(r"\s").unwrap()).is_match(raw);
    let has_sym = C.get_or_init(|| Regex::new(r"[={}:/?]").unwrap()).is_match(raw);
    if !raw.is_empty() && !has_ws && !has_sym { return (Some(raw.to_string()), None); }
    (None, None)
}

/// `_resolve_ea_store_slug`'s candidates: the short slug, then each franchise prefix (`need-for-speed/need-for-speed-heat`, `need-for/...`), longest first.
pub fn slug_candidates(short: &str) -> Vec<String> {
    if short.is_empty() || short.contains('/') { return vec![]; }
    let parts: Vec<&str> = short.split('-').collect();
    let mut v = vec![short.to_string()];
    for i in (1..parts.len()).rev() { v.push(format!("{}/{short}", parts[..i].join("-"))); }
    v
}

/// An address an earlier sync stored whose page EA has since taken down (Generals and Zero Hour): searched for instead.
const GONE: &str = "command-and-conquer/command-and-conquer-generals";

/// A game's page from the slug the sync stored: the listed one, else a slug that already names a series (the sync saw that page answer).
/// A short slug that is not listed may lead nowhere, so such a game is searched for instead.
pub fn game_page(slug: &str) -> Option<String> {
    let name = slug.rsplit('/').next().filter(|n| !n.is_empty())?;
    let path = crate::store_pages::ea_path(name).or_else(|| (slug.contains('/') && slug != GONE).then(|| slug.to_string()))?;
    Some(format!("https://www.ea.com/games/{path}"))
}

/// The offer ids of owned base games out of one page of the entitlements answer, and the cursor for the next page.
pub fn entitlement_page(data: &Value) -> (Vec<String>, Option<String>) {
    let products = &data["me"]["ownedGameProducts"];
    let ids = products["items"].as_array().map(|a| a.as_slice()).unwrap_or(&[]).iter().filter_map(|i| {
        let id = text(i, "originOfferId"); if id.is_empty() { return None; }
        (i["product"]["baseItem"]["gameType"].as_str() == Some("BASE_GAME")).then(|| id.to_string())
    }).collect();
    (ids, products["next"].as_str().filter(|n| !n.is_empty()).map(String::from))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Detail { pub offer_id: String, pub content_id: String, pub name: String, pub slug: String, pub horiz_url: String, pub vert_url: String }

/// `_fetch_games_detail`'s joining of the two answers: each legacy offer with its product (by offer id, else content id, else offer id as product id).
pub fn details(data: &Value) -> Vec<Detail> {
    let items = data["gameProducts"]["items"].as_array().cloned().unwrap_or_default();
    let by = |key: &str, k: &str| items.iter().find(|p| !text(p, key).is_empty() && text(p, key) == k).cloned();
    let mut out = vec![];
    for lo in data["legacyOffers"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
        if !lo.is_object() { continue; }
        let (offer, content) = (text(lo, "offerId"), text(lo, "contentId"));
        let Some(p) = by("originOfferId", offer).or_else(|| by("id", content)).or_else(|| by("id", offer)) else { continue };
        let base = &p["baseItem"];
        let img = |k: &str| base[k]["largestImage"]["path"].as_str().unwrap_or("").to_string();
        out.push(Detail { offer_id: offer.into(), content_id: content.into(), name: Some(text(base, "title").trim()).filter(|n| !n.is_empty()).unwrap_or(offer).into(), slug: text(&p, "gameSlug").trim().into(), horiz_url: img("keyArt"), vert_url: img("packArt") });
    }
    out
}

/// `_fetch_entitlement_dates`: the earliest grant time per offer among the ACTIVE entitlements.
pub fn entitlement_dates(body: &Value) -> std::collections::HashMap<String, i64> {
    let ents = match &body["entitlements"]["entitlement"] { Value::Array(a) => a.clone(), o @ Value::Object(_) => vec![o.clone()], _ => vec![] };
    let mut out = std::collections::HashMap::new();
    for e in ents {
        let (offer, granted) = (text(&e, "productId"), text(&e, "grantDate"));
        if offer.is_empty() || granted.is_empty() || text(&e, "status") != "ACTIVE" { continue; }
        // `%Y-%m-%dT%H:%MZ`; anything else is skipped, as the Python's strptime did
        static R: OnceLock<Regex> = OnceLock::new();
        let Some(c) = R.get_or_init(|| Regex::new(r"^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})Z$").unwrap()).captures(granted) else { continue };
        let n = |i: usize| c[i].parse::<i64>().unwrap_or(0);
        let Some(ts) = super::itch_io::utc_ts(n(1), n(2), n(3), n(4), n(5), 0) else { continue };
        out.entry(offer.to_string()).and_modify(|t: &mut i64| *t = (*t).min(ts)).or_insert(ts);
    }
    out
}

/// A value in the address EA redirects to (`qrc:///html/login_successful.html?code=...`, `#access_token=...`). EA's sign-in page instead means there is none.
pub(super) fn redirect_value(location: &str, name: &str) -> Option<String> {
    let q = location.split_once(['?', '#'])?.1;
    let v = q.split(['&', '#', '?']).find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == name).map(|(_, v)| v))?;
    let v = super::epic::percent_decode(v);
    (!v.is_empty()).then_some(v)
}
/// A signed-in session of the EA App's kind, as `connect/token` answers it.
/// The extras that belong to `game` and have a download, as (offer id, name), out of the answers to `DLC_DETAILS_QUERY`. The game's other editions are in EA's list of extras too: they are no DLC.
fn extras_of(game: &str, answers: &[Value]) -> Vec<(String, String)> {
    let products: Vec<&Value> = answers.iter().filter_map(|d| d["gameProducts"]["items"].as_array()).flatten().collect();
    let Some(slug) = products.iter().find(|p| text(p, "originOfferId") == game).map(|p| text(p, "gameSlug")).filter(|s| !s.is_empty()) else { return vec![] };
    let (mut seen, mut out) = (HashSet::new(), vec![]);
    for o in answers.iter().filter_map(|d| d["legacyOffers"].as_array()).flatten() {
        let id = text(o, "offerId");
        if id == game || o["isDownloadable"] != json!(true) || text(o, "displayType") == "FullGame" { continue; }
        let Some(p) = products.iter().find(|p| text(p, "originOfferId") == id && text(&p["baseItem"], "baseGameSlug") == slug) else { continue };
        let name = [text(o, "displayName"), text(p, "name")].into_iter().find(|n| !n.is_empty()).unwrap_or(id).trim().to_string();
        if seen.insert(id.to_string()) { out.push((id.to_string(), name)); }
    }
    out
}

struct Session { access: String, refresh: String, life: i64 }
fn session(body: &str) -> Option<Session> {
    let v: Value = serde_json::from_str(body).ok()?;
    let (access, refresh) = (text(&v, "access_token").to_string(), text(&v, "refresh_token").to_string());
    let life = v["expires_in"].as_i64().or_else(|| v["expires_in"].as_str()?.parse().ok()).unwrap_or(3600);
    (!access.is_empty()).then_some(Session { access, refresh, life })
}

// ---------------------------------------------------------------- the source

/// `_find_wine_exe`: `EADesktop.exe` (or another program) inside the EA App's folder in the prefix: the non-versioned `EA Desktop/EA Desktop/` first, then the newest versioned folder except `compatibility32`; one with "-" in its name is a downloaded update that was not installed and comes last.
pub fn find_in_ea_folder(prefix: &Path, exe: &str) -> Option<PathBuf> {
    let base = prefix.join("drive_c/Program Files/Electronic Arts/EA Desktop");
    if !base.is_dir() { return None; }
    let preferred = base.join("EA Desktop").join(exe);
    if preferred.is_file() { return Some(preferred); }
    fn walk(d: &Path, exe: &str) -> Option<PathBuf> {
        let mut subs: Vec<PathBuf> = vec![];
        let mut files = vec![];
        for e in std::fs::read_dir(d).ok()?.flatten() { let p = e.path(); if p.is_dir() { if !e.file_name().to_string_lossy().eq_ignore_ascii_case("compatibility32") { subs.push(p); } } else { files.push(e.file_name()); } }
        if files.iter().any(|f| f.to_string_lossy() == exe) { return Some(d.join(exe)); }
        let rank = |p: &PathBuf| { let n = p.file_name().unwrap_or_default().to_string_lossy().to_string(); let v: Vec<u64> = n.split('-').next().unwrap_or("").split('.').map_while(|x| x.parse().ok()).collect(); (!n.contains('-'), v) };
        subs.sort_by(|a, b| rank(b).cmp(&rank(a)).then_with(|| a.cmp(b)));
        subs.iter().find_map(|s| walk(s, exe))
    }
    walk(&base, exe)
}
fn wine_launcher(prefix: &Path) -> Option<PathBuf> { find_in_ea_folder(prefix, "EADesktop.exe") }
/// `_find_native_launcher`: the EA App on Windows, in its usual folders (the registry lookup PlayDate tried first is not used).
fn native_launcher() -> Option<PathBuf> {
    ["PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMW6432", "LOCALAPPDATA"].iter().filter_map(|e| std::env::var_os(e)).map(PathBuf::from)
        .flat_map(|b| [b.join("Electronic Arts/EA Desktop/EA Desktop/EADesktop.exe"), b.join("Electronic Arts/EA Desktop/EADesktop.exe"), b.join("EA Desktop/EADesktop.exe")]).find(|p| p.is_file())
}
/// Whether the EA App itself is among the prefix's running programs (PlayDate asked whether its local service had bound port 3216).
pub fn app_running(procs: &[(u32, String)]) -> bool {
    procs.iter().any(|(_, prog)| { let l = prog.to_lowercase(); l.contains("eadesktop.exe") || l.contains("ealocalhostsvc") || l.contains("eabackgroundservice") })
}

/// An id that can name a file, a registry key and a part of an address (`1002980`, `71715_pc`).
fn content_ok(id: &str) -> bool { !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') }

pub struct EaSource { http: Arc<dyn Http>, config_dir: PathBuf, db: PathBuf, /// When a renewal last failed: not asked again for a while (every cover download wants a token).
    renewal_failed: Mutex<i64> }

impl EaSource {
    pub fn new(http: Arc<dyn Http>, config_dir: PathBuf, db: PathBuf) -> Self { EaSource { http, config_dir, db, renewal_failed: Mutex::new(0) } }
    fn get(&self, key: &str) -> Option<String> { crate::account::plugin_secret_get(&self.config_dir, "ea_app", key).filter(|v| !v.is_empty()) }
    fn expires_at(&self) -> i64 {
        std::fs::read_to_string(self.config_dir.join("config.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v["ea_app"]["expires_at"].as_i64()).unwrap_or(0)
    }
    /// The saved token while it is good.
    fn saved_token(&self) -> Option<String> { let t = self.get("access_token")?; (now() < self.expires_at() - 60).then_some(t) }
    /// Signed in, as far as the files say (no network): a token that is good, or the means to renew it.
    fn connected(&self) -> bool { self.saved_token().is_some() || self.get("refresh_token").is_some() }
    /// A good token, renewed first when its time is nearly up (asks EA, so not on the window's thread), else None.
    fn token(&self) -> Option<String> {
        let fresh = || self.saved_token().filter(|_| self.expires_at() - now() > RENEW_BEFORE);
        if let Some(t) = fresh() { return Some(t); }
        // one renewal at a time: each replaces the token the next one needs
        static RENEWING: Mutex<()> = Mutex::new(());
        let _g = RENEWING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = fresh() { return Some(t); }
        let saved = self.saved_token();
        if now() - *self.renewal_failed.lock().unwrap_or_else(|e| e.into_inner()) < 600 { return saved; }
        let renewed = match (self.get("refresh_token"), &saved) {
            (Some(refresh), _) => match self.app_token(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)]) {
                Ok(mut n) => {
                    if self.get("refresh_token").as_deref() != Some(refresh.as_str()) { return self.saved_token(); }   // signed out, or in again, meanwhile
                    if n.refresh.is_empty() { n.refresh = refresh; }
                    log("EA: sign-in renewed");
                    Some(n)
                }
                // refused (not merely unreachable): this renewal token is no good any more, so EA shows as signed out once the current token ends
                Err(Some(status)) if matches!(status, 400 | 401 | 403) => {
                    // another process of Zest (a game's end) was first: its new token stays
                    if self.get("refresh_token").as_deref() != Some(refresh.as_str()) { return self.saved_token(); }
                    log(&format!("EA: the sign-in could not be renewed (HTTP {status})")); let _ = self.set("refresh_token", ""); None
                }
                Err(e) => { log(&format!("EA: the sign-in was not renewed now ({})", e.map_or("no answer".into(), |s| format!("HTTP {s}")))); None }
            },
            // a sign-in from before Zest could renew them, still good: traded without asking for a new sign-in
            (None, Some(t)) => self.renewable(t).filter(|_| self.get("access_token").as_deref() == Some(t.as_str())),
            (None, None) => return None,
        };
        let Some(n) = renewed else { *self.renewal_failed.lock().unwrap_or_else(|e| e.into_inner()) = now(); return saved };
        if self.save_session(&n).is_err() { log("EA: the renewed sign-in could not be saved"); }
        Some(n.access)
    }
    fn set(&self, k: &str, v: &str) -> Result<(), String> { crate::account::plugin_secret_set(&self.config_dir, "ea_app", k, Some(v)).map_err(|_| "Could not save the sign-in".to_string()) }
    fn save_session(&self, n: &Session) -> Result<(), String> {
        self.set("refresh_token", &n.refresh)?; self.set("access_token", &n.access)?;
        crate::account::plugin_number_set(&self.config_dir, "ea_app", "expires_at", now() + n.life).map_err(|_| "Could not save the sign-in".to_string())
    }
    /// `connect/token` as the EA App asks it. Err(Some(status)) = EA refused, Err(None) = no usable answer.
    fn app_token(&self, form: &[(&str, &str)]) -> Result<Session, Option<u16>> {
        let mut f = form.to_vec(); f.extend([("client_id", APP_CLIENT), ("client_secret", APP_SECRET)]);
        let r = self.http.post_form_raw(TOKEN_URL, &[("User-Agent", UA)], &f, Duration::from_secs(20)).map_err(|_| None)?;
        if r.status != 200 { return Err(Some(r.status)); }
        session(&r.body).ok_or(None)
    }
    /// The website's token traded for a sign-in that can be renewed: a one-time code for the EA App's client, then its token. EA asks for no details of this PC for it.
    fn renewable(&self, token: &str) -> Option<Session> {
        use super::amazon_games::{b64url, random};
        let verifier = b64url(&random(32).ok()?);
        let challenge = b64url(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref());
        let url = format!("{AUTH_URL}?client_id={APP_CLIENT}&response_type=code&locale=en_US&code_challenge={challenge}&code_challenge_method=S256&access_token={}", crate::net::enc(token));
        let r = self.http.get_raw(&url, &[("User-Agent", UA)], Duration::from_secs(20)).ok()?;
        let Some(code) = r.header_all("location").first().and_then(|l| redirect_value(l, "code")) else { log(&format!("EA: no renewable sign-in (HTTP {})", r.status)); return None };
        let form = [("grant_type", "authorization_code"), ("code", code.as_str()), ("code_verifier", verifier.as_str()), ("redirect_uri", APP_REDIRECT), ("token_format", "JWS")];
        match self.app_token(&form) { Ok(n) if !n.refresh.is_empty() => Some(n), Ok(_) => None, Err(e) => { log(&format!("EA: no renewable sign-in ({})", e.map_or("no answer".into(), |s| format!("HTTP {s}")))); None } }
    }
    fn headers<'a>(token: &'a str, auth: &'a [String; 3]) -> Vec<(&'a str, &'a str)> {
        let _ = token;
        vec![("Accept", "application/json"), ("X-Origin-Platform", "Win32"), ("Origin", "https://www.ea.com"), ("User-Agent", UA), ("Authorization", &auth[0]), ("AuthToken", &auth[1]), ("X-AuthToken", &auth[2])]
    }
    fn authed(token: &str) -> [String; 3] { [format!("Bearer {token}"), token.to_string(), token.to_string()] }
    fn juno(&self, token: &str, query: &str, vars: Value) -> Result<Value, String> {
        let a = Self::authed(token); let mut h = Self::headers(token, &a); h.push(("Content-Type", "application/json"));
        let r = self.http.post(JUNO_API, &h, &json!({"query": query, "variables": vars}).to_string(), Duration::from_secs(30)).map_err(|e| e.to_string())?;
        if r.status >= 400 { return Err(format!("EA answered HTTP {}", r.status)); }
        let v: Value = serde_json::from_str(&r.body).map_err(|_| "EA sent an answer Zest could not read".to_string())?;
        Ok(v.get("data").cloned().unwrap_or(Value::Null))
    }
    fn entitlements(&self, token: &str) -> Result<Vec<String>, String> {
        let (mut ids, mut next) = (vec![], None::<String>);
        loop {
            let data = self.juno(token, ENTITLEMENTS_QUERY, json!({"limit": 100, "next": next}))?;
            let (page, n) = entitlement_page(&data);
            ids.extend(page);
            match n { Some(n) => next = Some(n), None => break }
        }
        Ok(ids)
    }
    fn details_for(&self, token: &str, offers: &[String]) -> Vec<Detail> {
        let mut out = vec![];
        for chunk in offers.chunks(100) {
            match self.juno(token, GAMES_QUERY, json!({"offerIds": chunk})) { Ok(d) => out.extend(details(&d)), Err(e) => log(&format!("EA: game details failed for a chunk: {e}")) }
        }
        out
    }
    fn dates(&self, token: &str, pid: &str) -> std::collections::HashMap<String, i64> {
        if pid.is_empty() { return Default::default(); }
        let a = Self::authed(token); let mut h = Self::headers(token, &a); h.push(("X-Expand-Results", "true"));
        match self.http.get(&format!("https://gateway.ea.com/proxy/identity/pids/{pid}/entitlements"), &h, Duration::from_secs(40)) {
            Ok(r) if r.status < 400 => serde_json::from_str::<Value>(&r.body).map(|v| entitlement_dates(&v)).unwrap_or_default(),
            _ => { log("EA: the entitlement dates could not be read"); Default::default() }
        }
    }
    /// The slug as ea.com wants it: the short one when its page exists, else the first franchise-prefixed one that does.
    fn resolve_slug(&self, short: &str) -> String {
        for c in slug_candidates(short) {
            if let Ok((r, _)) = self.http.get_final(&format!("https://www.ea.com/games/{c}"), &[("User-Agent", UA)], Duration::from_secs(8)) { if r.status == 200 { return c; } }
        }
        short.to_string()
    }
    /// Where Zest can download EA games itself.
    const NATIVE: bool = cfg!(any(target_os = "linux", target_os = "macos", windows));
    /// Does it? Only when chosen.
    fn native_on(&self) -> bool { Self::NATIVE && crate::installdir::plugin_flag(&self.config_dir, "ea_app", "native_install").unwrap_or(false) }
    fn native_dir(&self) -> PathBuf { crate::installdir::games_dir(&self.config_dir, "ea_app", crate::installdir::default_dir("EA Games", "EA Games")) }
    fn native_prefix(&self, appid: i64) -> PathBuf { self.native_dir().join(".prefixes").join(appid.to_string()) }
    /// The folder of a game Zest downloaded, by what Zest left in it.
    fn native_game(g: &GameRef) -> Option<PathBuf> { let d = PathBuf::from(g.install_path.as_deref().filter(|p| !p.is_empty())?); ei::read_marker(&d).map(|_| d) }
    /// The build EA offers for one offer id.
    fn build_of(&self, token: &str, id: &str) -> Result<Option<String>, String> {
        let b = self.juno(token, "query q($offerId: String!) { availableBuilds(offerId: $offerId) { buildId downloadType gameVersion } }", json!({"offerId": id}))?;
        Ok(b["availableBuilds"].as_array().and_then(|b| b.iter().find(|b| text(b, "downloadType") == "LIVE")).map(|b| text(b, "buildId").to_string()))
    }
    fn build_address(&self, token: &str, id: &str, build: &str) -> Result<String, String> {
        let u = self.juno(token, "query q($offerId: String!, $buildId: String) { downloadUrl(offerId: $offerId, buildId: $buildId) { url } }", json!({"offerId": id, "buildId": build}))?;
        Some(text(&u["downloadUrl"], "url").to_string()).filter(|u| u.starts_with("https://") || u.starts_with("http://")).ok_or_else(|| "EA gave no address for the download".to_string())
    }
    /// The DLC the account owns for a game: (offer id, name).
    fn owned_dlc(&self, token: &str, game: &str) -> Result<Vec<(String, String)>, String> {
        let (mut ids, mut next) = (vec![], None::<String>);
        loop {
            let d = self.juno(token, DLC_QUERY, json!({"limit": 100, "next": next}))?; let p = &d["me"]["ownedGameProducts"];
            for i in p["items"].as_array().into_iter().flatten() { let id = text(i, "originOfferId").to_string(); if !id.is_empty() && id != game && !ids.contains(&id) { ids.push(id); } }
            match p["next"].as_str().filter(|n| !n.is_empty()) { Some(n) => next = Some(n.into()), None => break }
        }
        let mut answers = vec![self.juno(token, DLC_DETAILS_QUERY, json!({"offerIds": [game]}))?];
        for chunk in ids.chunks(100) { answers.push(self.juno(token, DLC_DETAILS_QUERY, json!({"offerIds": chunk}))?); }
        Ok(extras_of(game, &answers))
    }
    /// Adds the chosen DLC to a game that is in place. What went wrong, for the person; the game itself stays as it is.
    fn add_dlc(&self, token: &str, g: &GameRef, dir: &Path, m: &mut ei::Marker, keys: &[String], progress: &mut dyn FnMut(&str, u64, u64), cancel: &Cancel) -> Option<String> {
        progress(&format!("{}: asking EA for its DLC", g.name), 0, 0);
        let wanted: Vec<(String, String)> = match self.owned_dlc(token, &m.offer) { Ok(l) => l.into_iter().filter(|(k, _)| keys.contains(k) && !m.dlc.iter().any(|d| d.offer == *k)).collect(), Err(e) => return Some(format!("its DLC could not be downloaded: {e}")) };
        let (mut done, mut steps, mut failed) = (vec![], vec![], vec![]);
        for (n, (id, name)) in wanted.iter().enumerate() {
            let of = if wanted.len() > 1 { format!(" (DLC {} of {})", n + 1, wanted.len()) } else { String::new() };
            let got = self.build_of(token, id).and_then(|b| b.ok_or_else(|| "EA has no download of it for this account".to_string())).and_then(|build| {
                let d = ei::Dlc { offer: id.clone(), name: name.clone(), build };
                ei::download_dlc(&*self.http, &|| self.build_address(token, id, &d.build), dir, &d, &|| cancel.is_set(), &mut |a, b| progress(&format!("Downloading {name}{of}: {}", super::folder::progress_of(a, b)), a, b)).map(|s| (d, s))
            });
            match got {
                Ok((d, s)) => { log(&format!("EA install: DLC {name:?} downloaded")); done.push(d); steps.extend(s); }
                Err(e) if e == "Cancelled" => { failed.push(format!("{name} was cancelled")); break; }
                Err(e) => { log(&format!("EA install: DLC {name:?}: {e}")); failed.push(format!("{name}: {e}")); }
            }
        }
        if !steps.is_empty() { progress(&format!("{}: setting up its DLC", g.name), 0, 0); }
        if let Err(e) = ei::set_up_dlc(&self.native_prefix(g.appid), dir, &steps) { log(&format!("EA install: {:?}: {e}", g.name)); failed.push(e); }
        m.dlc.extend(done.iter().cloned());
        if let Err(e) = ei::finish(dir, m) { failed.push(e); } else { for d in &done { ei::dlc_finished(dir, &d.offer); } }
        (!failed.is_empty()).then(|| failed.join(". "))
    }
    fn native_install(&self, g: &GameRef, progress: &mut dyn FnMut(&str, u64, u64), cancel: &Cancel) -> Result<Installed, String> {
        let token = self.token().ok_or("Connect your EA account (Game Sources) to download EA games")?;
        let name = g.name.clone();
        let dlc = super::take_dlc_choice(g.appid);
        if let (Some(keys), Some((dir, mut m))) = (&dlc, Self::native_game(g).and_then(|d| ei::read_marker(&d).map(|m| (d, m)))) {
            if crate::wine::prefix_in_use(&self.native_prefix(g.appid)) || (cfg!(windows) && super::ea_play::running_under(&dir)) { return Err(format!("{name} is running. Close it to add DLC.")); }
            crate::installdir::check_writable(&dir)?;
            let before = m.dlc.len();
            let problem = self.add_dlc(&token, g, &dir, &mut m, keys, progress, cancel);
            let n = m.dlc.len() - before;
            if n == 0 { return Err(problem.unwrap_or_else(|| "Nothing to add".into())); }
            let note = format!("Added {n} DLC to {name}{}", problem.map(|p| format!(", but {p}")).unwrap_or_default());
            return Ok(Installed { install_path: dir.to_string_lossy().to_string(), executable: Some(m.exe), note: Some(note) });
        }
        // a Mac without Wine gets the build Zest offers for launchers too, before anything big is downloaded
        if cfg!(target_os = "macos") && crate::wine::resolve_system().is_err() { crate::macwine::install(&*self.http, cancel, &mut |_, detail| progress(&format!("{name}: {detail}"), 0, 0))?; }
        // the setup step writes the registry entries the EA App keeps for itself
        if cfg!(windows) && native_launcher().is_some() { return Err(format!("The EA App is installed on this PC. Install {name} with it, or remove it to use Zest's download.")); }
        progress(&format!("{name}: asking EA for the download"), 0, 0);
        let id = g.platform_id.as_str();
        let d = self.juno(&token, "query q($offerIds: [String!]!) { legacyOffers(offerIds: $offerIds, locale: \"DEFAULT\") { contentId displayName executePathOverride executeParameters } }", json!({"offerIds": [id]}))?;
        let offer = d["legacyOffers"].get(0).cloned().unwrap_or(Value::Null);
        let content = Some(text(&offer, "contentId")).filter(|c| !c.is_empty()).unwrap_or(&g.appname).to_string();
        if !content_ok(&content) { return Err(format!("EA does not say enough about {name} to install it here. Install it with the EA App instead.")); }
        // Battlelog's games start from a website, which starts the EA App
        if text(&offer, "executePathOverride").contains("://") { return Err(format!("{name} starts through a website that needs the EA App. Install it with the EA App instead.")); }
        let build = self.build_of(&token, id)?.ok_or_else(|| format!("EA has no download of {name} for this account"))?;
        let address = || self.build_address(&token, id, &build);
        let dir = Self::native_game(g).unwrap_or_else(|| super::folder::install_folder(&self.db, &self.native_dir(), g.appid, &g.name, &g.appname));
        crate::installdir::check_writable(&dir)?;
        let fresh = ei::read_marker(&dir).is_none();
        log(&format!("EA install: {name:?} into {}", dir.display()));
        let t = std::time::Instant::now();
        match ei::download(&*self.http, &address, &dir, &build, &|| cancel.is_set(), &mut |a, b| progress(&format!("Downloading {name}: {}", super::folder::progress_of(a, b)), a, b)) {
            Ok(()) => log(&format!("EA install: {name:?} downloaded in {} s", t.elapsed().as_secs())),
            // a cancel removes what was downloaded (never an installed game); any other stop keeps it, so installing again continues
            Err(e) if e == "Cancelled" => { if fresh { let _ = std::fs::remove_dir_all(&dir); } return Err(e); }
            Err(e) if e.contains("EA App") => { if fresh { let _ = std::fs::remove_dir(&dir); } return Err(e); }
            Err(e) => return Err(format!("{e}. Install again to continue where it stopped.")),
        }
        let xml = std::fs::read(super::ea_manifest::manifest_path(&dir.to_string_lossy())).map_err(|_| "The download has no setup file".to_string())?;
        let s = ei::read_setup(&xml, text(&offer, "executePathOverride"), text(&offer, "executeParameters"))?;
        let title = Some(text(&offer, "displayName").to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| name.clone());
        let mut m = ei::Marker { offer: id.into(), content, title, version: s.version.clone(), build: build.clone(), dlc: ei::read_marker(&dir).map(|m| m.dlc).unwrap_or_default(), exe: s.exe.clone(), args: s.args.clone() };
        progress(&format!("{name}: running the game's own setup (this can take a few minutes)"), 0, 0);
        let prefix = self.native_prefix(g.appid);
        let note = ei::set_up(&prefix, &dir, &m, &s).err().map(|e| { log(&format!("EA install: {name:?}: {e}")); format!("Installed {name}, but {} It may not start.", e.replacen("The game's own setup", "its setup", 1) + ".") });
        let note = match ei::physx(&*self.http, &prefix, &super::ea_manifest::case_insensitive_join(&dir, &m.exe)) { Err(e) if note.is_none() => { log(&format!("EA install: {name:?}: {e}")); Some(format!("Installed {name}. {e}. Zest tries again when you launch it.")) } _ => note };
        ei::finish(&dir, &m)?;
        let missing = dlc.filter(|k| !k.is_empty()).and_then(|k| self.add_dlc(&token, g, &dir, &mut m, &k, progress, cancel)).map(|p| format!("Installed {name}, but {p}"));
        let note = match (note, missing) { (Some(a), Some(b)) => Some(format!("{a} {b}")), (a, b) => a.or(b) };
        log(&format!("EA install: {name:?} done ({} s in all)", t.elapsed().as_secs()));
        Ok(Installed { install_path: dir.to_string_lossy().to_string(), executable: Some(s.exe), note })
    }
    /// What a game has with EA: which files are kept in its cloud, and its achievements for this player. None = none.
    #[allow(clippy::type_complexity)]
    fn extras_of(&self, token: &str, offer: &str) -> Result<(Option<crate::ea_cloud::Spec>, Option<crate::ea_achievements::Whose>), String> {
        let d = self.juno(token, "query q($offerIds: [String!]!) { me { player { psd } } legacyOffers(offerIds: $offerIds, locale: \"DEFAULT\") { offerId: id primaryMasterTitleId multiplayerId achievementSetOverride cloudSaveConfigurationOverride } }", json!({"offerIds": [offer]}))?;
        let o = d["legacyOffers"].as_array().and_then(|l| l.first()).cloned().unwrap_or_default();
        Ok((crate::ea_cloud::Spec::of(&o), crate::ea_achievements::Whose::new(text(&d["me"]["player"], "psd"), text(&o, "achievementSetOverride"))))
    }
    /// Starts a game Zest downloaded, through a process of Zest's own that answers the game while it runs (`ea_play.rs`).
    fn native_launch(&self, g: &GameRef, dir: &Path) -> Result<Launch, String> {
        let chosen = self.launcher_choice(g);
        if chosen == Some(true) { return self.launch_with_app(g, dir); }
        let prefix = self.native_prefix(g.appid);
        if if cfg!(windows) { super::ea_play::running_under(dir) } else { crate::wine::prefix_in_use(&prefix) } { return Err(format!("{} is already running.", g.name)); }
        if !cfg!(windows) { crate::wine::resolve_system()?; }
        let token = self.token().ok_or("Connect your EA account (Game Sources) to play EA games Zest downloaded")?;
        let user = self.get("pid").unwrap_or_default();
        // offline or no answer: what was noted last time
        let (saves, achievements) = match ei::read_marker(dir).ok_or(()).and_then(|m| self.extras_of(&token, &m.offer).map_err(|e| log(&format!("EA saves and achievements: {e}")))) { Ok(s) => s, Err(()) => (crate::ea_cloud::Saves::noted(&prefix, dir, &user).map(|s| s.spec), None) };
        // cloud saves on Windows are not done yet: the paths are a prefix's
        let saves = saves.filter(|_| !cfg!(windows));
        // there is no EA App for Mac, so nothing to ask there
        if cfg!(target_os = "linux") && chosen.is_none() && achievements.is_some() { return Ok(Launch { action: Action::AskLauncher { separate_saves: saves.is_none() }, record: false }); }
        let order = super::ea_play::Order { dir: dir.to_string_lossy().into(), prefix: prefix.to_string_lossy().into(), token, pid: user, name: self.get("display_name").unwrap_or_default(), config: self.config_dir.to_string_lossy().into(), db: self.db.to_string_lossy().into(), saves, achievements };
        let me = super::own_program()?;
        let env = vec![(super::ea_play::ORDER_VAR.to_string(), Some(order.to_text()))];
        let spawn = Action::Spawn { program: me.to_string_lossy().to_string(), args: vec!["--ea-play".into()], dir: None, env };
        Ok(Launch { action: Action::Many(vec![Action::Message(format!("Starting {}...", g.name)), spawn]), record: true })
    }
    /// Playing through the EA App: a process of Zest's own puts the game there (`ea_install::lend_to_ea_app`, which can take a while) and then opens the app.
    fn launch_with_app(&self, g: &GameRef, dir: &Path) -> Result<Launch, String> {
        let app = self.app_prefix()?;
        let env = vec![(APP_VAR.to_string(), Some(json!({"app": app, "dir": dir, "config": self.config_dir, "db": self.db, "name": g.name}).to_string()))];
        let spawn = Action::Spawn { program: super::own_program()?.to_string_lossy().to_string(), args: vec![APP_ARG.into()], dir: None, env };
        Ok(Launch { action: Action::Many(vec![Action::Message(format!("Starting {} in the EA App...", g.name)), spawn]), record: true })
    }
    /// The EA App's prefix, when the app is in it.
    fn app_prefix(&self) -> Result<PathBuf, String> {
        self.prefix().filter(|p| wine_launcher(p).is_some()).ok_or_else(|| "The EA App is not set up. Use START LAUNCHER on its card in Game Sources first".into())
    }
    /// Has the EA App start a game it has: a launch link, which the app takes whether it is open or not. It reads `offerIds` as content ids.
    fn app_start(&self, app: &Path, content: &str) -> Result<Action, String> {
        let exe = find_in_ea_folder(app, "EALauncher.exe").ok_or("The EA App is not set up. Use START LAUNCHER on its card in Game Sources first")?;
        let link = [format!("origin2://game/launch?offerIds={content}")];
        if !app_running(&crate::wine::prefix_processes(app)) { return crate::wine::launch_action_full(&exe, app, &link, None, &app_env()); }
        let mut a = crate::wine::session_action(&exe, app, &link)?;
        if let Action::Spawn { env, .. } = &mut a { env.extend(app_env().into_iter().map(|(k, v)| (k, Some(v)))); }
        Ok(a)
    }
    /// Play for a game the EA App installed: started by link. None = only the app can be opened (Windows and Mac, the app not set up, or no content id known for the game).
    fn start_in_app(&self, g: &GameRef) -> Result<Option<Launch>, String> {
        if !cfg!(target_os = "linux") { return Ok(None); }
        let Ok(app) = self.app_prefix() else { return Ok(None) };
        if find_in_ea_folder(&app, "EALauncher.exe").is_none() { return Ok(None); }
        let content: Option<String> = rusqlite::Connection::open_with_flags(&self.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()
            .and_then(|c| c.query_row("SELECT platform_appname FROM games WHERE appid = ?1", [g.appid], |r| r.get(0)).ok());
        let Some(content) = content.filter(|c| content_ok(c)) else { return Ok(None) };
        let start = self.app_start(&app, &content)?;
        Ok(Some(Launch { action: Action::Many(vec![Action::Message(format!("Starting {} in the EA App...", g.name)), start]), record: true }))
    }
    /// For a game the EA App installed (Linux): (the app's prefix, EA's uninstaller for it, its arguments).
    fn own_uninstaller(&self, g: &GameRef) -> Option<(PathBuf, PathBuf, Vec<String>)> {
        if !cfg!(target_os = "linux") || Self::native_game(g).is_some() { return None; }
        let (app, dir) = (self.prefix()?, g.install_path.as_deref().filter(|p| !p.is_empty())?);
        let (exe, args) = super::ea_manifest::uninstaller(&app, &super::ea_manifest::load_registry(&app), dir)?;
        Some((app, exe, args))
    }
    /// Copies the saves a game keeps in its own folder to `<games dir>/.saves`, before EA's uninstaller takes the folder.
    fn keep_folder_saves(&self, g: &GameRef, app: &Path) -> Result<(), String> {
        use crate::cloud_sync::Place;
        let token = self.token().ok_or("Connect your EA account (Game Sources) first: Zest asks EA where this game keeps its saves")?;
        let spec = self.extras_of(&token, &g.platform_id).map_err(|e| format!("Could not ask EA where this game keeps its saves: {e}"))?.0;
        let (Some(spec), Some(dir)) = (spec, g.install_path.as_deref()) else { return Ok(()) };
        let keep = self.native_dir().join(".saves").join(&spec.id);
        let saves = crate::ea_cloud::Saves { spec, prefix: app.to_path_buf(), install: PathBuf::from(dir), user: self.get("pid").unwrap_or_default() };
        let mut files = saves.read()?; files.retain(|n, _| n.to_lowercase().starts_with("%installdir%"));
        if !files.is_empty() { crate::cloud_sync::keep_copy(&keep, "uninstalled", &files)?; }
        Ok(())
    }
    fn choice_key(g: &GameRef) -> Option<String> { Some(format!("with_app:{}", ei::read_marker(&Self::native_game(g)?)?.content)) }
    fn prefix(&self) -> Option<PathBuf> { super::rockstar::prefix_setting(&self.config_dir, "ea_app") }
    /// `_open_ea_app`: start the EA App (natively on Windows, in its Wine prefix on Linux) and tell the user to finish there. An app that is already open is not started again.
    fn open_app(&self, verb: &str, name: &str) -> Result<Action, String> {
        let say = format!("EA App: {} \"{name}\" there.", verb.to_lowercase());
        if cfg!(windows) {
            let exe = native_launcher().ok_or("EA App is not installed")?;
            return Ok(Action::Many(vec![Action::Message(say), Action::Spawn { program: exe.to_string_lossy().to_string(), args: vec![], dir: None, env: vec![] }]));
        }
        if cfg!(target_os = "macos") { return Err(if self.native_on() { format!("\"{name}\" was not installed by Zest") } else { "There is no EA App for Mac. Turn on \"Download games with Zest\" for the EA App in Game Sources to play EA games here.".into() }); }
        let prefix = self.prefix().ok_or("EA App not configured. In Game Sources, set up its Wine prefix or turn on \"Download games with Zest\".")?;
        let exe = wine_launcher(&prefix).ok_or("The EA App is not installed. In Game Sources, install it or turn on \"Download games with Zest\".")?;
        if app_running(&crate::wine::prefix_processes(&prefix)) { return Ok(Action::Message(format!("EA App is already open: {} \"{name}\" there.", verb.to_lowercase()))); }
        let env = app_env();
        let spawn = crate::wine::launch_action_full(&exe, &prefix, &["-ls=Launcher".to_string()], None, &env)?;
        Ok(Action::Many(vec![Action::Message(say), spawn]))
    }
    fn existing(&self) -> (HashSet<String>, HashSet<String>, HashSet<String>, HashSet<String>) {
        let (mut offers, mut content, mut slugs, mut black) = (HashSet::new(), HashSet::new(), HashSet::new(), HashSet::new());
        if let Ok(c) = rusqlite::Connection::open_with_flags(&self.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) {
            if let Ok(mut st) = c.prepare("SELECT COALESCE(platform_id,''), COALESCE(platform_appname,''), COALESCE(platform_slug,'') FROM games WHERE platform = 'ea_app'") {
                for (o, a, s) in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).into_iter().flatten().flatten() {
                    offers.insert(o); if !a.is_empty() { content.insert(a); } if !s.is_empty() { slugs.insert(s); }
                }
            }
            black = crate::blacklist::store_ids(&c, "ea_app");
        }
        (offers, content, slugs, black)
    }
}

impl LibrarySource for EaSource {
    fn id(&self) -> &str { "ea_app" }
    fn label(&self) -> &str { "EA App" }
    fn caps(&self) -> Caps { Caps { auth: true, sync: true, art: true, store_page: true, purchase_dates: true, launch: true, uninstall: true, installed_scan: true, install: self.native_on(), ..Default::default() } }
    fn native_install_choice(&self) -> Option<bool> { Self::NATIVE.then(|| self.native_on()) }
    fn set_native_install(&self, on: bool) -> Result<(), String> { crate::installdir::set_plugin_flag(&self.config_dir, "ea_app", "native_install", on) }
    fn risk_note(&self) -> Option<&'static str> { Some("EA has not approved Zest, and its terms allow it to suspend or close accounts that use unauthorized programs. You could lose your games. Use this at your own risk.") }
    fn risk_accepted(&self) -> bool { crate::installdir::plugin_flag(&self.config_dir, "ea_app", "risk_accepted") == Some(true) }
    fn accept_risk(&self) -> Result<(), String> { crate::installdir::set_plugin_flag(&self.config_dir, "ea_app", "risk_accepted", true) }
    fn games_dir(&self) -> Option<PathBuf> { self.native_on().then(|| self.native_dir()) }
    fn has_dlc(&self, g: &GameRef) -> bool { self.native_on() && (!g.installed || Self::native_game(g).is_some()) }
    fn dlc_offers(&self, g: &GameRef) -> Result<Vec<DlcOffer>, String> {
        let token = self.token().ok_or("Connect your EA account (Game Sources) to download EA games")?;
        let have = Self::native_game(g).and_then(|d| ei::read_marker(&d)).map(|m| m.dlc).unwrap_or_default();
        let owned = self.owned_dlc(&token, &g.platform_id)?;
        // the sizes are asked one by one, several at a time; what EA then has no download for is left out
        let next = std::sync::atomic::AtomicUsize::new(0); let out = Mutex::new(vec![]);
        std::thread::scope(|s| for _ in 0..6 { s.spawn(|| while let Some((id, name)) = owned.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
            let i = owned.iter().position(|(o, _)| o == id).unwrap_or(0);
            match self.build_of(&token, id).and_then(|b| b.ok_or_else(|| "no build".to_string())).and_then(|b| ei::look_at_dlc(&*self.http, &|| self.build_address(&token, id, &b))) {
                Ok((bytes, sign_in)) => out.lock().unwrap().push((i, DlcOffer { key: id.clone(), name: name.clone(), bytes, installed: have.iter().any(|d| d.offer == *id), sign_in })),
                Err(e) => log(&format!("EA: DLC {name:?} has no download: {e}")),
            }
        }); });
        let mut l = out.into_inner().unwrap(); l.sort_by_key(|(i, _)| *i);
        // one DLC granted under two offers is the same download to the byte
        let mut sizes: Vec<u64> = vec![]; let mut l: Vec<DlcOffer> = l.into_iter().map(|(_, d)| d).collect(); l.sort_by_key(|d| !d.installed);
        l.retain(|d| { let new = !sizes.contains(&d.bytes); sizes.push(d.bytes); new });
        l.sort_by_key(|d| d.name.to_lowercase());
        Ok(l)
    }
    fn install(&self, _cx: &SourceCtx, g: &GameRef, progress: &mut dyn FnMut(&str, u64, u64), cancel: &Cancel) -> Result<Installed, String> { self.native_install(g, progress, cancel) }
    fn purchase_dates(&self, cx: &SourceCtx, appids: &[i64]) -> Result<Vec<(i64, Option<i64>)>, String> {
        let token = self.token().ok_or("Not connected to EA: please connect again")?;
        let dates = self.dates(&token, &self.get("pid").unwrap_or_default());
        if dates.is_empty() { return Err("Could not read your EA entitlements. Reconnect EA and try again.".into()); }
        Ok(super::platform_rows(&cx.db, appids).into_iter().map(|(id, pid, _)| (id, dates.get(&pid).copied())).collect())
    }

    fn keep_signed_in(&self) -> Option<bool> {
        self.get("access_token")?;
        if self.token().is_some() { return Some(true); }
        (!self.connected()).then_some(false)   // still holding the means to renew: EA was only out of reach
    }
    fn auth_status(&self) -> Result<AuthStatus, String> {
        let ok = self.connected();
        Ok(AuthStatus { connected: ok, username: ok.then(|| self.get("display_name").unwrap_or_else(|| "EA Account".into())) })
    }
    /// The sign-in window opens ea.com's own login (what Playnite's EA plugin does; the token page's login is the one EA's bot check refused in an embedded browser). Once signed in,
    /// the window hands back accounts.ea.com's cookies and `auth_complete` asks the token page for the token with them.
    fn paste_login_kept(&self) -> bool { false }   // the sign-in window works (confirmed live 2026-11-22)
    fn web_login_url(&self) -> Option<String> { Some(WEB_LOGIN.into()) }
    fn web_login_done(&self) -> Option<serde_json::Value> {
        // part one: ea.com's own sign-in ends on a blank page of its own (`auth.html`; which cookies it leaves differs, so any do); part two: the same window asks the token
        // page, which answers with the token as text. Asked without `prompt=none`, so a session EA does not accept there shows its sign-in form, not a dead end
        Some(serde_json::json!({"kind": "cookies", "url": "https://accounts.ea.com/", "names": ["*"], "url_contains": "www.ea.com/static-pages/auth.html",
            "then": {"url": TOKEN_PAGE, "done": {"kind": "body", "url_contains": "accounts.ea.com/connect/auth", "text_contains": "access_token"}}}))
    }
    fn auth_begin(&self) -> Result<AuthBegin, String> {
        Ok(AuthBegin { url: TOKEN_PAGE.into(), placeholder: "Paste the access_token (or the whole page text)".into(), instructions: vec![
            "Sign in at ea.com in your browser first.".into(),
            "The page that opens shows a short piece of text with an access_token in it. Copy all of it (or just the token).".into(),
            "Paste it below.".into()] })
    }
    fn auth_complete(&self, value: &str) -> Result<AuthStatus, String> {
        let (tok, exp) = parse_token_input(value);
        let Some(tok) = tok else {
            return Err(if value.contains("login_required") { "EA says you are not signed in. Sign in at ea.com in the same browser first, then open the token page again".into() } else { "Could not extract an access token from the input".into() });
        };
        let mut life = exp.unwrap_or(3600);
        // EA reports the token's true remaining life; a pasted token carries none
        if let Ok(r) = self.http.get(&format!("https://accounts.ea.com/connect/tokeninfo?access_token={}", crate::net::enc(&tok)), &[], Duration::from_secs(10)) {
            if r.status == 200 { if let Some(e) = serde_json::from_str::<Value>(&r.body).ok().and_then(|v| v["expires_in"].as_i64()).filter(|e| *e != 0) { life = e; } }
        }
        let a = Self::authed(&tok);
        let mut h = Self::headers(&tok, &a); h.push(("X-Expand-Results", "true"));
        let r = self.http.get(IDENTITY_URL, &h, Duration::from_secs(10)).map_err(|_| "Could not reach EA to verify the token. Check your connection and try again".to_string())?;
        if matches!(r.status, 400 | 401 | 403) { return Err("EA rejected that token. Make sure you are signed in to ea.com, open the token page again and paste the access_token it shows".into()); }
        let profile = if r.status == 200 { serde_json::from_str::<Value>(&r.body).ok().map(|v| v["pid"].clone()).unwrap_or(Value::Null) } else { Value::Null };
        let pid = match &profile["pidId"] { Value::String(s) => s.clone(), Value::Number(n) => n.to_string(), _ => String::new() };
        if pid.is_empty() { return Err("EA did not recognize that token. Paste the access_token value from the token page".into()); }
        let mut name = text(&profile, "displayName").to_string();
        if name.is_empty() {
            // the identity answer omits it: the first persona has it
            let get = |u: &str| self.http.get(u, &Self::headers(&tok, &a), Duration::from_secs(10)).ok().filter(|r| r.status == 200).and_then(|r| serde_json::from_str::<Value>(&r.body).ok());
            name = get(&format!("https://gateway.ea.com/proxy/identity/pids/{pid}/personas")).and_then(|v| v["personas"]["personaUri"][0].as_str().map(String::from))
                .and_then(|uri| get(&format!("https://gateway.ea.com/proxy/identity{uri}"))).and_then(|v| v["persona"]["displayName"].as_str().map(String::from)).unwrap_or_default();
        }
        if name.is_empty() { name = pid.clone(); }
        let kept = self.renewable(&tok);
        log(if kept.is_some() { "EA: connected" } else { "EA: connected, for this token's own life only" });
        self.save_session(&kept.unwrap_or(Session { access: tok, refresh: String::new(), life }))?;
        self.set("display_name", &name)?; self.set("pid", &pid)?;
        self.auth_status()
    }
    fn auth_disconnect(&self) -> Result<(), String> { crate::account::plugin_remove(&self.config_dir, "ea_app").map_err(|_| "Could not save".to_string()) }

    fn sync(&self, _cx: &SourceCtx, sink: &mut dyn FnMut(Vec<GameRecord>), cancel: &Cancel) -> Result<usize, String> {
        let token = self.token().ok_or("Not connected to EA: please connect again")?;
        let offers = self.entitlements(&token).map_err(|e| format!("Failed to fetch EA library: {e}"))?;
        log(&format!("EA sync: {} owned game offer ids", offers.len()));
        let dates = self.dates(&token, &self.get("pid").unwrap_or_default());
        let (known, mut seen_content, mut seen_slugs, black) = self.existing();
        let new: Vec<String> = offers.iter().filter(|o| !known.contains(*o) && !black.contains(*o)).cloned().collect();
        let detail = self.details_for(&token, &new);
        let mut records = vec![];
        for offer in &new {
            if cancel.is_set() { break; }
            let d = detail.iter().find(|d| &d.offer_id == offer).cloned().unwrap_or_default();
            // EA grants one game under two offer ids (a legacy SKU and a reissue): the second is skipped
            if (!d.content_id.is_empty() && seen_content.contains(&d.content_id)) || (d.content_id.is_empty() && !d.slug.is_empty() && seen_slugs.contains(&d.slug)) { continue; }
            if !d.content_id.is_empty() { seen_content.insert(d.content_id.clone()); }
            if !d.slug.is_empty() { seen_slugs.insert(d.slug.clone()); }
            let slug = if d.slug.is_empty() { None } else { Some(self.resolve_slug(&d.slug)) };
            records.push(GameRecord { platform_id: offer.clone(), name: if d.name.is_empty() { offer.clone() } else { d.name.clone() }, slug, appname: Some(d.content_id.clone()).filter(|c| !c.is_empty()), date_added: dates.get(offer).copied(), ..Default::default() });
        }
        let n = records.len();
        log(&format!("EA sync: {n} new games"));
        sink(records);
        Ok(n)
    }

    fn art_urls(&self, g: &GameRef) -> Vec<(String, String)> {
        let Some(token) = self.token() else { return vec![] };
        if g.platform_id.is_empty() { return vec![]; }
        let mut v = vec![];
        if let Some(d) = self.details_for(&token, std::slice::from_ref(&g.platform_id)).into_iter().next() {
            if !d.vert_url.is_empty() { v.push(("vertical".to_string(), d.vert_url)); }
            if !d.horiz_url.is_empty() { v.push(("horizontal".to_string(), d.horiz_url)); }
        }
        v
    }
    fn store_url(&self, g: &GameRef) -> Option<String> { game_page(&g.slug) }

    fn installed_scan(&self) -> Option<Vec<InstalledRow>> {
        let c = rusqlite::Connection::open_with_flags(&self.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
        let mut st = c.prepare("SELECT platform_id, COALESCE(name,''), COALESCE(install_path,''), COALESCE(platform_executable,''), COALESCE(platform_appname,''), COALESCE(installed,0) FROM games WHERE platform = 'ea_app' AND platform_id IS NOT NULL").ok()?;
        let rows: Vec<(String, String, String, String, String, i64)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))).ok()?.flatten().collect();
        let prefix = self.prefix();
        let reg = prefix.as_deref().map(super::ea_manifest::load_registry);
        let mut out = vec![];
        for (id, name, path, exe, content_id, installed) in rows {
            if !path.is_empty() {
                // a recorded folder: still there, or EA's Cleanup.exe gutted it (the empty shell it leaves does not count); a gone one also forgets its path so a reinstall elsewhere is found
                if super::ea_manifest::install_present(&path, Some(&exe)) { out.push(InstalledRow { platform_id: id, installed: true, install_path: None }); }
                else { out.push(InstalledRow { platform_id: id, installed: false, install_path: Some(String::new()) }); }
            } else if let (Some(p), Some(reg), 0) = (&prefix, &reg, installed) {
                // no folder on record: the exact content id first, then the manifest title
                let found = (!content_id.is_empty()).then(|| super::ea_manifest::find_by_content_id(p, reg, &content_id).map(|m| m.0)).flatten()
                    .or_else(|| super::ea_manifest::find_by_name(p, reg, &name));
                if let Some(dir) = found { crate::net::log(&format!("EA install scan: {name:?} is installed in {dir}")); out.push(InstalledRow { platform_id: id, installed: true, install_path: Some(dir) }); }
            }
        }
        Some(out)
    }

    /// EA's Cleanup.exe guts a game folder and leaves the folder itself, so the whole subtree is watched (PlayDate's watcher did the same).
    fn watch_paths(&self) -> Vec<(PathBuf, bool)> { if cfg!(windows) { vec![] } else { self.prefix().map(|p| vec![(p.join("drive_c/Program Files/EA Games"), true)]).unwrap_or_default() } }

    /// A game Zest downloaded is Zest's own business; for all others install, launch and uninstall are "open the EA App" (the same approach as Lutris).
    fn launcher_choice(&self, g: &GameRef) -> Option<bool> { crate::installdir::plugin_flag(&self.config_dir, "ea_app", &Self::choice_key(g)?) }
    fn choose_launcher(&self, g: &GameRef, with: bool) -> Result<(), String> {
        if with { self.app_prefix()?; }
        crate::installdir::set_plugin_flag(&self.config_dir, "ea_app", &Self::choice_key(g).ok_or("Zest did not install this game")?, with)
    }
    fn choose_saves(&self, g: &GameRef, here: bool) -> Result<(), String> { std::fs::write(crate::ubisoft_play::choice_file(&self.native_prefix(g.appid)), if here { "here" } else { "cloud" }).map_err(|e| format!("Could not save the choice: {e}")) }
    fn own_prefix(&self, g: &GameRef) -> Option<PathBuf> { Self::native_game(g).map(|_| self.native_prefix(g.appid)) }
    fn launch(&self, g: &GameRef) -> Result<Launch, String> {
        if let Some(dir) = Self::native_game(g).filter(|_| g.installed) { return self.native_launch(g, &dir); }
        if g.installed { if let Some(l) = self.start_in_app(g)? { return Ok(l); } }
        self.open_app(if g.installed { "Play" } else { "Install" }, &g.name).map(|action| Launch { action, record: false })
    }
    fn uninstall(&self, g: &GameRef) -> Result<Action, String> {
        if let Some(dir) = Self::native_game(g) {
            let prefix = self.native_prefix(g.appid); if crate::wine::prefix_in_use(&prefix) || (cfg!(windows) && super::ea_play::running_under(&dir)) { return Err(format!("{} is running. Close it first.", g.name)); }
            if let (Some(app), Some(m)) = (self.prefix(), ei::read_marker(&dir)) { ei::take_back(&app, &m.content)?; }
            let (delete, at) = (crate::installdir::is_inside(&dir, &self.native_dir()), dir.to_string_lossy().to_string()); let remove = Action::RemoveInstall { delete, dir: at.clone() };
            // the game's prefix goes only when its saves are in EA's cloud, as for Epic
            let saves = self.get("pid").filter(|_| delete).and_then(|u| crate::ea_cloud::Saves::noted(&prefix, &dir, &u));
            if saves.as_ref().is_some_and(|s| s.rules().safe_in_cloud()) { return Ok(Action::Many(vec![remove, Action::ClearPrefix { game: at, prefix: prefix.to_string_lossy().to_string(), keep: false }])); }
            // old games save in their own folder, which is about to go
            if let Some(s) = saves { use crate::cloud_sync::Place; let mut f = s.read()?; f.retain(|n, _| n.to_lowercase().starts_with("%installdir%")); crate::cloud_sync::keep_copy(&s.copies(), "uninstalled", &f)?; }
            return Ok(remove);
        }
        if let Some((app, exe, args)) = self.own_uninstaller(g) {
            if crate::wine::prefix_in_use(&app) { return Err("Close the EA App and its games first".into()); }
            self.keep_folder_saves(g, &app)?;
            let run = crate::wine::launch_action_full(&exe, &app, &args, None, &app_env())?;
            return Ok(Action::Many(vec![Action::Message(format!("Uninstalling {}...", g.name)), run]));
        }
        self.open_app("Uninstall", &g.name)
    }
    fn uninstall_question(&self, g: &GameRef) -> Option<String> {
        if cfg!(windows) && Self::native_game(g).is_some() { return Some("This removes the game's folder. Some older games keep their saves inside it, and those are deleted too.".to_string()); }
        self.own_uninstaller(g).map(|_| "EA's uninstaller removes the game. Some older games keep saves in their own folder: Zest first copies the ones EA's cloud settings name, but any others there may be lost.".to_string())
    }
}

/// The sign-in for sending saves after a game: the one it started with, or after a long session a renewed one, kept for the app too.
/// What the EA App needs to run in Wine.
fn app_env() -> Vec<(String, String)> {
    // winegstreamer off (it aborts the app's web view), DXVK settings for its GPU process; the app runs directly, not in a virtual desktop
    let mut env: Vec<(String, String)> = [("WINEDEBUG", "-all"), ("WINEDLLOVERRIDES", "winegstreamer="), ("DXVK_ASYNC", "1"), ("DXVK_LOG_LEVEL", "none"), ("WINEFSYNC", "1"), ("WINEESYNC", "1")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let icd = "/usr/share/vulkan/icd.d/nvidia_icd.x86_64.json";
    if Path::new(icd).exists() { env.push(("VK_ICD_FILENAMES".into(), icd.into())); }
    env
}
pub const APP_ARG: &str = "--ea-app";
pub const APP_VAR: &str = "ZEST_EA_APP";
/// `zest --ea-app`: puts the game in the EA App and has the app start it. What to do is in `APP_VAR`.
pub fn play_with_app(http: Arc<dyn Http>, order: &str) -> Result<(), String> {
    let v: Value = serde_json::from_str(order).map_err(|_| "nothing to start".to_string())?;
    let path = |k: &str| PathBuf::from(text(&v, k));
    let (app, dir) = (path("app"), path("dir"));
    ei::lend_to_ea_app(&app, &dir)?;
    let m = ei::read_marker(&dir).ok_or("This game's folder is missing what Zest wrote when it installed it")?;
    let action = EaSource::new(http, path("config"), path("db")).app_start(&app, &m.content)?;
    ei::command(&action)?.spawn().map_err(|e| format!("Could not start the EA App: {e}"))?.wait().map_err(|e| e.to_string())?;
    Ok(())
}
pub(crate) fn play_token(http: Arc<dyn Http>, o: &super::ea_play::Order) -> Result<String, String> {
    if std::env::var_os("ZEST_NO_KEYRING").is_none() { crate::secrets::install(crate::secrets::of_app(Path::new(&o.config))); }
    EaSource::new(http, PathBuf::from(&o.config), PathBuf::from(&o.db)).token().ok_or_else(|| "the EA sign-in has ended".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{NetError, Response};
    fn tmpdir(tag: &str) -> PathBuf { let d = std::env::temp_dir().join(format!("zest_ea_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap(); std::fs::write(d.join("config.json"), "{\"other\": 1}").unwrap(); d }
    fn cx(d: &PathBuf) -> SourceCtx { let h: Arc<dyn Http> = Arc::new(crate::net::UreqHttp::new()); SourceCtx { http: h.clone(), steam: Arc::new(crate::steamclient::Steam::new(h, None, 10.0)), root: d.clone(), db: d.join("games.db"), today: "2026-11-04".into(), appinfo: Arc::new(|_| Default::default()), account_id: None } }
    #[test] fn a_content_id_may_hold_an_underscore_but_no_path() { assert!(content_ok("1002980") && content_ok("71715_pc") && !["", "../x", "a\\b", "a b", "a%b", "a.b"].iter().any(|i| content_ok(i))); }
    #[test] fn zest_downloads_ea_games_only_when_chosen_and_starts_only_its_own() {
        let d = std::env::temp_dir().join(format!("zest_ea_native_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(d.join("Games/Mine")).unwrap(); std::fs::create_dir_all(d.join("Theirs")).unwrap();
        let s = EaSource::new(Arc::new(crate::net::UreqHttp::new()), d.clone(), d.join("games.db"));
        assert!(!s.caps().install && s.games_dir().is_none(), "off until chosen");
        s.set_native_install(true).unwrap(); crate::installdir::set_games_dir(&d, "ea_app", &d.join("Games").to_string_lossy()).unwrap();
        assert_eq!((s.caps().install, s.native_install_choice()), if EaSource::NATIVE { (true, Some(true)) } else { (false, None) });
        let g = |p: &str| GameRef { appid: -5, name: "Mine".into(), installed: true, install_path: Some(d.join(p).to_string_lossy().into()), ..Default::default() };
        assert!(EaSource::native_game(&g("Games/Mine")).is_none(), "a folder without Zest's marker is the EA App's");
        ei::finish(&d.join("Games/Mine"), &ei::Marker { content: "1".into(), exe: "a.exe".into(), ..Default::default() }).unwrap();
        assert_eq!(EaSource::native_game(&g("Games/Mine")), Some(d.join("Games/Mine"))); assert!(EaSource::native_game(&g("Theirs")).is_none());
        #[cfg(any(target_os = "linux", target_os = "macos"))] assert!(matches!(s.uninstall(&g("Games/Mine")), Ok(Action::RemoveInstall { delete: true, .. })));
        // still Zest's when the choice is taken back
        s.set_native_install(false).unwrap(); assert!(!s.caps().install && EaSource::native_game(&g("Games/Mine")).is_some());
        let _ = std::fs::remove_dir_all(&d);
    }
    /// Against a real account: downloads, sets up and starts one game, all in `ZEST_EA_GAMES` (run it under a display of its own). `ZEST_REAL_DIR` as below; `ZEST_EA_NAME` = the game;
    /// `ZEST_EA_SECONDS` = how long it may stay open (0 = install only).
    #[test] #[ignore] fn real_ea_install() {
        let v = |k: &str| std::env::var(k).expect(k);
        let (dir, games) = (PathBuf::from(v("ZEST_REAL_DIR")), PathBuf::from(v("ZEST_EA_GAMES")));
        assert!(dir.starts_with(std::env::temp_dir()), "only on a copy in the temp folder");
        let real = crate::secrets::platform_vault().and_then(|v| v.get("plugin/ea_app")).expect("an EA sign-in in the keyring");
        let mem: Arc<dyn crate::secrets::Vault> = Arc::new(crate::secrets::MemVault::default()); mem.put("plugin/ea_app", &real); crate::secrets::install(mem);
        crate::net::set_logger(|m| println!("{m}"));
        let db = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.starts_with("games_") && n.ends_with(".db"))).expect("a games_*.db");
        let http: Arc<dyn Http> = Arc::new(crate::net::UreqHttp::new());
        let s = EaSource::new(http.clone(), dir.clone(), db.clone());
        std::fs::create_dir_all(&games).unwrap();
        crate::installdir::set_plugin_flag(&dir, "ea_app", "native_install", true).unwrap(); crate::installdir::set_games_dir(&dir, "ea_app", &games.to_string_lossy()).unwrap();
        assert!(s.caps().install && s.games_dir().as_deref() == Some(games.as_path()));
        let c = rusqlite::Connection::open(&db).unwrap();
        let mut g = c.query_row("SELECT appid, name, platform_id, COALESCE(platform_appname,'') FROM games WHERE platform='ea_app' AND name LIKE ?1", [v("ZEST_EA_NAME")], |r| Ok(GameRef { appid: r.get(0)?, name: r.get(1)?, platform_id: r.get(2)?, appname: r.get(3)?, ..Default::default() })).unwrap();
        let mut last = String::new();
        let i = s.install(&cx(&dir), &g, &mut |m, _, _| if last != m { last = m.into(); }, &Cancel::new()).unwrap();
        println!("last progress: {last}\ninstalled {} ({:?}), note {:?}", i.install_path, i.executable, i.note);
        if v("ZEST_EA_SECONDS") == "0" { return; }
        g.installed = true; g.install_path = Some(i.install_path.clone());
        play(http, &s, &g);
    }
    /// The game in `ZEST_EA_GAMES`/`ZEST_EA_FOLDER`, started as it is there (a display of its own, as above).
    #[test] #[ignore] fn real_ea_play() {
        let v = |k: &str| std::env::var(k).expect(k);
        let (dir, games) = (PathBuf::from(v("ZEST_REAL_DIR")), PathBuf::from(v("ZEST_EA_GAMES")));
        assert!(dir.starts_with(std::env::temp_dir()), "only on a copy in the temp folder");
        let real = crate::secrets::platform_vault().and_then(|v| v.get("plugin/ea_app")).expect("an EA sign-in in the keyring");
        let mem: Arc<dyn crate::secrets::Vault> = Arc::new(crate::secrets::MemVault::default()); mem.put("plugin/ea_app", &real); crate::secrets::install(mem);
        crate::net::set_logger(|m| println!("{m}"));
        let db = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.starts_with("games_") && n.ends_with(".db"))).expect("a games_*.db");
        let http: Arc<dyn Http> = Arc::new(crate::net::UreqHttp::new());
        let s = EaSource::new(http.clone(), dir.clone(), db.clone());
        crate::installdir::set_plugin_flag(&dir, "ea_app", "native_install", true).unwrap(); crate::installdir::set_games_dir(&dir, "ea_app", &games.to_string_lossy()).unwrap();
        let c = rusqlite::Connection::open(&db).unwrap();
        let mut g = c.query_row("SELECT appid, name, platform_id FROM games WHERE platform='ea_app' AND name LIKE ?1", [v("ZEST_EA_NAME")], |r| Ok(GameRef { appid: r.get(0)?, name: r.get(1)?, platform_id: r.get(2)?, ..Default::default() })).unwrap();
        g.installed = true; g.install_path = Some(games.join(v("ZEST_EA_FOLDER")).to_string_lossy().into());
        play(http, &s, &g);
    }
    /// A whole trial on another machine, without its keyring: installs a game and starts it with the real program. `ZEST_EA_TRIAL` = a folder that holds `trial.json` (`token`, `pid`, `name`,
    /// `expires_at`, `appid`, `game`, `offer`, `content`) and gets the game; `ZEST_EA_PROGRAM` = the built Zest; `ZEST_EA_SECONDS` = how long the game may stay open. The token is only kept in memory.
    #[test] #[ignore] fn real_ea_trial() {
        let v = |k: &str| std::env::var(k).expect(k);
        let dir = PathBuf::from(v("ZEST_EA_TRIAL"));
        let t: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("trial.json")).unwrap()).unwrap();
        crate::secrets::install(Arc::new(crate::secrets::MemVault::default()));
        crate::net::set_logger(|m| println!("{m}"));
        std::fs::write(dir.join("config.json"), json!({"ea_app": {"expires_at": t["expires_at"], "native_install": true, "games_dir": dir.join("EA Games")}}).to_string()).unwrap();
        let http: Arc<dyn Http> = Arc::new(crate::net::UreqHttp::new());
        let s = EaSource::new(http, dir.clone(), dir.join("games.db"));
        for (k, f) in [("access_token", "token"), ("pid", "pid"), ("display_name", "name")] { s.set(k, text(&t, f)).unwrap(); }
        assert!(s.expires_at() - now() > RENEW_BEFORE, "a pass that needs no renewal");
        assert!(s.caps().install && s.native_dir() == dir.join("EA Games"));
        let mut g = GameRef { appid: t["appid"].as_i64().unwrap(), name: text(&t, "game").into(), platform: "ea_app".into(), platform_id: text(&t, "offer").into(), appname: text(&t, "content").into(), ..Default::default() };
        let mut last = String::new();
        let i = s.install(&cx(&dir), &g, &mut |m, _, _| { let m = m.split(':').next().unwrap_or(m).to_string(); if last != m { println!("{m}"); last = m; } }, &Cancel::new()).unwrap();
        println!("installed {} ({:?}), note {:?}", i.install_path, i.executable, i.note);
        g.installed = true; g.install_path = Some(i.install_path);
        let Action::Many(l) = s.launch(&g).unwrap().action else { panic!() };
        let Some(Action::Spawn { args, env, .. }) = l.into_iter().last() else { panic!() };
        let prefix = s.native_prefix(g.appid);
        let mut c = std::process::Command::new(v("ZEST_EA_PROGRAM")); c.args(args); for (k, x) in &env { if let Some(x) = x { c.env(k, x); } }
        let mut c = c.spawn().unwrap();
        let (secs, start) = (v("ZEST_EA_SECONDS").parse::<u64>().unwrap(), std::time::Instant::now());
        let mut ended = None;
        while start.elapsed().as_secs() < secs && ended.is_none() { std::thread::sleep(Duration::from_millis(500)); ended = c.try_wait().unwrap(); }
        println!("after {} s: ended {ended:?}, prefix in use {}, a second start says {:?}", start.elapsed().as_secs(), crate::wine::prefix_in_use(&prefix), s.launch(&g).err());
        let _ = std::fs::write(dir.join("running"), "");
        if ended.is_none() { let hold = std::time::Instant::now(); while hold.elapsed().as_secs() < 600 && !dir.join("stop").exists() && c.try_wait().unwrap().is_none() { std::thread::sleep(Duration::from_millis(500)); } let _ = crate::wine::end_session(&prefix); println!("the program then ended with {:?}", c.wait().unwrap()); }
    }
    fn play(http: Arc<dyn Http>, s: &EaSource, g: &GameRef) {
        let v = |k: &str| std::env::var(k).expect(k);
        let Action::Many(l) = s.launch(g).unwrap().action else { panic!() };
        let Some(Action::Spawn { args, env, .. }) = l.into_iter().last() else { panic!() };
        assert_eq!(args, ["--ea-play"]);
        let order = super::super::ea_play::Order::from_text(env[0].1.as_deref().unwrap()).unwrap();
        let prefix = PathBuf::from(&order.prefix);
        let t = std::thread::spawn(move || super::super::ea_play::run(http, order));
        let secs: u64 = v("ZEST_EA_SECONDS").parse().unwrap(); let start = std::time::Instant::now();
        while start.elapsed().as_secs() < secs && !t.is_finished() { std::thread::sleep(std::time::Duration::from_millis(500)); }
        println!("still running after {} s: {}", start.elapsed().as_secs(), !t.is_finished());
        for (_, p) in crate::wine::prefix_processes(&prefix) { println!("  {p}"); }
        if !t.is_finished() { crate::wine::end_session(&prefix).unwrap(); }
        println!("the run said {:?}", t.join().unwrap());
        assert!(matches!(s.uninstall(g), Ok(Action::RemoveInstall { delete: true, .. } | Action::Many(_))));
    }
    /// Against a real account: lists a game's DLC (`ZEST_EA_NAME`), then adds the ones whose name holds a word of `ZEST_EA_DLC` (split by |; empty = only list) to the copy of the game in
    /// `ZEST_EA_GAMES`/`ZEST_EA_FOLDER`. `ZEST_REAL_DIR` as above.
    #[test] #[ignore] fn real_ea_dlc() {
        let v = |k: &str| std::env::var(k).expect(k);
        let (dir, games) = (PathBuf::from(v("ZEST_REAL_DIR")), PathBuf::from(v("ZEST_EA_GAMES")));
        assert!(dir.starts_with(std::env::temp_dir()), "only on a copy in the temp folder");
        let real = crate::secrets::platform_vault().and_then(|v| v.get("plugin/ea_app")).expect("an EA sign-in in the keyring");
        let mem: Arc<dyn crate::secrets::Vault> = Arc::new(crate::secrets::MemVault::default()); mem.put("plugin/ea_app", &real); crate::secrets::install(mem);
        crate::net::set_logger(|m| println!("{m}"));
        let db = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.starts_with("games_") && n.ends_with(".db"))).expect("a games_*.db");
        let s = EaSource::new(Arc::new(crate::net::UreqHttp::new()), dir.clone(), db.clone());
        crate::installdir::set_plugin_flag(&dir, "ea_app", "native_install", true).unwrap(); crate::installdir::set_games_dir(&dir, "ea_app", &games.to_string_lossy()).unwrap();
        let c = rusqlite::Connection::open(&db).unwrap();
        let mut g = c.query_row("SELECT appid, name, platform_id, COALESCE(platform_appname,'') FROM games WHERE platform='ea_app' AND name LIKE ?1", [v("ZEST_EA_NAME")], |r| Ok(GameRef { appid: r.get(0)?, name: r.get(1)?, platform_id: r.get(2)?, appname: r.get(3)?, ..Default::default() })).unwrap();
        if let Ok(f) = std::env::var("ZEST_EA_FOLDER") { g.installed = true; g.install_path = Some(games.join(f).to_string_lossy().into()); }
        let t = std::time::Instant::now(); let l = s.dlc_offers(&g).unwrap();
        println!("{} DLC in {} ms", l.len(), t.elapsed().as_millis()); for d in &l { println!("  {} | {} | {:.1} MB | installed: {} | sign-in: {}", d.key, d.name, d.bytes as f64 / 1e6, d.installed, d.sign_in); }
        let want = v("ZEST_EA_DLC"); if want.is_empty() { return; }
        assert!(EaSource::native_game(&g).is_some(), "the copy is there");
        let keys: Vec<String> = l.iter().filter(|d| want.split('|').any(|w| d.name.contains(w))).map(|d| d.key.clone()).collect();
        crate::sources::set_dlc_choice(g.appid, keys);
        let i = s.install(&cx(&dir), &g, &mut |_, _, _| {}, &Cancel::new()).unwrap();
        println!("{:?} in {} s\n{:?}", i.note, t.elapsed().as_secs(), ei::read_marker(&games.join(v("ZEST_EA_FOLDER"))).unwrap().dlc);
    }
    /// Against a real account: does the whole library still sync, with art and grant dates? `ZEST_REAL_DIR` = a COPY of the data folder, whose EA games are removed first so all count as new.
    /// `cargo test -p pd-filter real_ea_sync -- --ignored --nocapture`
    #[test] #[ignore] fn real_ea_sync() {
        let dir = PathBuf::from(std::env::var("ZEST_REAL_DIR").expect("ZEST_REAL_DIR"));
        assert!(dir.starts_with(std::env::temp_dir()), "only on a copy in the temp folder");
        // the sign-in is read from the keyring and kept in memory from there: a renewal here must not replace the one the real app uses
        let real = crate::secrets::platform_vault().and_then(|v| v.get("plugin/ea_app")).expect("an EA sign-in in the keyring");
        let mem: Arc<dyn crate::secrets::Vault> = Arc::new(crate::secrets::MemVault::default()); mem.put("plugin/ea_app", &real); crate::secrets::install(mem);
        let db = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.starts_with("games_") && n.ends_with(".db"))).expect("a games_*.db");
        let s = EaSource::new(Arc::new(crate::net::UreqHttp::new()), dir.clone(), db.clone());
        println!("signed in: {}", s.auth_status().map(|a| a.connected).unwrap_or(false));
        println!("usable for {} h; renewable: {}", { let _ = s.token(); (s.expires_at() - now()) / 3600 }, s.get("refresh_token").is_some());
        let c = rusqlite::Connection::open(&db).unwrap();
        let had: Vec<(String, String)> = c.prepare("SELECT platform_id, name FROM games WHERE platform = 'ea_app'").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().flatten().collect();
        c.execute("DELETE FROM games WHERE platform = 'ea_app'", []).unwrap();
        let mut x = cx(&dir); x.db = db;
        let mut got: Vec<GameRecord> = vec![];
        println!("sync: {:?}", s.sync(&x, &mut |r| got.extend(r), &Cancel::new()));
        for (id, n) in &had { if !got.iter().any(|g| &g.platform_id == id) { println!("  in the library, not in the answer: {n} [{id}]"); } }
        for g in &got { if !had.iter().any(|(id, _)| id == &g.platform_id) { println!("  new: {} [{}]", g.name, g.platform_id); } }
        println!("library {}, answer {}, without a slug {}", had.len(), got.len(), got.iter().filter(|g| g.slug.is_none()).count());
        let token = s.token().unwrap();
        let ids: Vec<String> = got.iter().map(|g| g.platform_id.clone()).collect();
        let d = s.details_for(&token, &ids);
        println!("art: {} of {} tall, {} wide", d.iter().filter(|d| !d.vert_url.is_empty()).count(), d.len(), d.iter().filter(|d| !d.horiz_url.is_empty()).count());
        let dates = s.dates(&token, &s.get("pid").unwrap_or_default());
        println!("dates: {} of {}", ids.iter().filter(|i| dates.contains_key(*i)).count(), ids.len());
    }
    /// Read-only, against a real account: what EA's service says about starting and downloading each EA game of the library (the program to start, the
    /// builds, whether it hands out a download address). `ZEST_REAL_DIR` = a COPY of the data folder; the token is read from the keyring and never printed.
    /// `cargo test -p pd-filter real_ea_launch_facts -- --ignored --nocapture`
    /// Reads (nothing is changed): which games have cloud saves and achievements, and how many of those the account has. ZEST_REAL_DIR = the data folder.
    #[test] #[ignore] fn real_ea_saves_and_achievements() {
        let dir = PathBuf::from(std::env::var("ZEST_REAL_DIR").expect("ZEST_REAL_DIR"));
        let real = crate::secrets::platform_vault().and_then(|v| v.get("plugin/ea_app")).expect("an EA sign-in in the keyring"); let mem: Arc<dyn crate::secrets::Vault> = Arc::new(crate::secrets::MemVault::default()); mem.put("plugin/ea_app", &real); crate::secrets::install(mem);
        let db = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.starts_with("games_") && n.ends_with(".db"))).expect("a games_*.db");
        let s = EaSource::new(Arc::new(crate::net::UreqHttp::new()), dir, db.clone()); let token = s.token().expect("signed in"); let c = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let ids: Vec<String> = c.prepare("SELECT platform_id FROM games WHERE platform = 'ea_app' ORDER BY name").unwrap().query_map([], |r| r.get(0)).unwrap().flatten().collect();
        let me = s.juno(&token, "query q { me { player { psd pd } } }", json!({})); let psd = me.as_ref().map(|m| text(&m["me"]["player"], "psd").to_string()).unwrap_or_default(); println!("player: {}", if psd.is_empty() { format!("{:?}", me.err()) } else { "known".into() });
        let d = s.juno(&token, "query q($offerIds: [String!]!) { legacyOffers(offerIds: $offerIds, locale: \"DEFAULT\") { offerId: id displayName primaryMasterTitleId multiplayerId achievementSetOverride cloudSaveConfigurationOverride } }", json!({"offerIds": ids})).unwrap();
        for o in d["legacyOffers"].as_array().unwrap() {
            let id = text(o, "offerId"); println!("{} [{id}] title {} mp {} set {}", text(o, "displayName"), o["primaryMasterTitleId"], o["multiplayerId"], o["achievementSetOverride"]); let cs = text(o, "cloudSaveConfigurationOverride"); if !cs.is_empty() { println!("   saves: {}", cs.split_whitespace().collect::<Vec<_>>().join(" ")); }
            match s.juno(&token, "query q($offerId: String!, $playerPsd: String!) { achievements(offerId: $offerId, playerPsd: $playerPsd, locale: \"en\") { id achievements { id: cacheKey name description howTo awardCount } } }", json!({"offerId": id, "playerPsd": psd})) {
                Ok(a) => for g in a["achievements"].as_array().into_iter().flatten() { let l = g["achievements"].as_array().cloned().unwrap_or_default(); println!("   achievements {}: {} of {} {:?}", g["id"], l.iter().filter(|x| x["awardCount"].as_i64().unwrap_or(0) > 0).count(), l.len(), l.first().map(|x| (x["id"].to_string(), x["name"].to_string())));
                    if !l.is_empty() { if let Ok(Some(b)) = s.build_of(&token, id) { let mut n = None; let u = s.juno(&token, "query q($offerId: String!, $buildId: String) { downloadUrl(offerId: $offerId, buildId: $buildId) { url } }", json!({"offerId": id, "buildId": b})).map(|u| text(&u["downloadUrl"], "url").to_string()).unwrap_or_default(); let _ = s.http.get_stream(&u, &[], &mut |_, len| { n = len; false }, &mut |_| false); println!("   download: {:.1} GB", n.unwrap_or(0) as f64 / 1e9); } }
                    if std::env::var_os("ZEST_LIST").is_some() { for x in l.iter().filter(|x| x["awardCount"].as_i64().unwrap_or(0) == 0) { println!("     - {}: {} {}", text(x, "name"), text(x, "description"), text(x, "howTo")); } } }, Err(e) => println!("   achievements: {e}") }
        }
    }
    /// Lists the cloud saves of ZEST_EA_IDS (offer ids, comma-separated; "all"): a read lock on one game at a time, its list, and the lock released again. No save is changed.
    #[test] #[ignore] fn real_ea_cloud_list() {
        const API: &str = "https://cloudsync.juno.ea.com"; let dir = PathBuf::from(std::env::var("ZEST_REAL_DIR").expect("ZEST_REAL_DIR")); let want = std::env::var("ZEST_EA_IDS").unwrap();
        let real = crate::secrets::platform_vault().and_then(|v| v.get("plugin/ea_app")).expect("an EA sign-in in the keyring"); let mem: Arc<dyn crate::secrets::Vault> = Arc::new(crate::secrets::MemVault::default()); mem.put("plugin/ea_app", &real); crate::secrets::install(mem);
        let db = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.starts_with("games_") && n.ends_with(".db"))).expect("a games_*.db");
        let s = EaSource::new(Arc::new(crate::net::UreqHttp::new()), dir, db.clone()); let token = s.token().expect("signed in"); let pid = s.get("pid").expect("the account's number"); let c = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let ids: Vec<String> = c.prepare("SELECT platform_id FROM games WHERE platform = 'ea_app' ORDER BY name").unwrap().query_map([], |r| r.get(0)).unwrap().flatten().filter(|i: &String| want == "all" || want.split(',').any(|w| w == i)).collect();
        let d = s.juno(&token, "query q($offerIds: [String!]!) { legacyOffers(offerIds: $offerIds, locale: \"DEFAULT\") { offerId: id displayName primaryMasterTitleId multiplayerId cloudSaveConfigurationOverride } }", json!({"offerIds": ids})).unwrap();
        let hide = |t: &str| t.replace(&pid, "ME").split('?').next().unwrap_or("").to_string(); let say = |r: Result<ureq::Response, ureq::Error>| match r { Ok(r) | Err(ureq::Error::Status(_, r)) => Some(r), Err(_) => None };
        for o in d["legacyOffers"].as_array().unwrap().iter().filter(|o| !text(o, "cloudSaveConfigurationOverride").is_empty()) {
            let id = format!("{}_{}", text(o, "primaryMasterTitleId"), text(o, "multiplayerId")); let Some(r) = say(ureq::post(&format!("{API}/lock/read/{pid}/{id}")).set("X-Origin-AuthToken", &token).set("Content-Length", "0").timeout(Duration::from_secs(20)).call()) else { println!("{}: no answer", text(o, "displayName")); return };
            let (st, lock) = (r.status(), r.header("x-origin-sync-lock").map(String::from)); let body = r.into_string().unwrap_or_default(); println!("{} [{id}]: HTTP {st}, lock {}, {}", text(o, "displayName"), lock.is_some(), hide(&body).chars().take(if lock.is_some() { 160 } else { 300 }).collect::<String>());
            let Some(lock) = lock else { continue };
            if let Some(u) = roxmltree::Document::parse(&body).ok().and_then(|d| d.descendants().find(|n| n.has_tag_name("manifest") || n.tag_name().name() == "manifest").and_then(|n| n.text().map(String::from))) { if let Some(m) = say(ureq::get(&u).timeout(Duration::from_secs(20)).call()) { let st = m.status(); let t = m.into_string().unwrap_or_default(); println!("   manifest: HTTP {st} {}", t.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(1500).collect::<String>()); } }
            let gone = (0..3).find_map(|_| say(ureq::delete(&format!("{API}/lock/delete/{pid}")).set("X-Origin-AuthToken", &token).set("X-Origin-Sync-Lock", &lock).set("Content-Length", "0").timeout(Duration::from_secs(20)).call()).map(|r| r.status()).filter(|s| *s < 300)); println!("   released: {gone:?}"); if gone.is_none() { println!("   STOPPED: the lock was not released"); return; }
        }
    }
    /// Reads (nothing is changed) one achievement set (ZEST_EA_SET) from the achievements service: whether it takes Zest's sign-in, and how it numbers them.
    #[test] #[ignore] fn real_ea_achievement_set() {
        let dir = PathBuf::from(std::env::var("ZEST_REAL_DIR").expect("ZEST_REAL_DIR")); let set = std::env::var("ZEST_EA_SET").expect("ZEST_EA_SET");
        let real = crate::secrets::platform_vault().and_then(|v| v.get("plugin/ea_app")).expect("an EA sign-in in the keyring"); let mem: Arc<dyn crate::secrets::Vault> = Arc::new(crate::secrets::MemVault::default()); mem.put("plugin/ea_app", &real); crate::secrets::install(mem);
        let s = EaSource::new(Arc::new(crate::net::UreqHttp::new()), dir.clone(), dir.join("none.db")); let token = s.token().expect("signed in"); let pid = s.get("pid").unwrap(); let me = s.juno(&token, "query q { me { player { psd pd } } }", json!({})).unwrap(); let (psd, pd) = (text(&me["me"]["player"], "psd").to_string(), text(&me["me"]["player"], "pd").to_string());
        println!("pd is pid: {}, psd is pid: {}", pd == pid, psd == pid);
        for (who, id) in [("pid", &pid), ("psd", &psd)] {
            let r = s.http.get(&format!("https://achievements.gameservices.ea.com/achievements/personas/{id}/{set}/all?lang=en_US&metadata=true&fullset=true"), &[("X-AuthToken", &token), ("X-Api-Version", "1")], Duration::from_secs(20)).unwrap(); let hide = |t: &str| t.replace(&pid, "ME").replace(&psd, "PSD");
            println!("{who}: HTTP {} {}", r.status, hide(&r.body).chars().take(700).collect::<String>()); if let Ok(v) = serde_json::from_str::<Value>(&r.body) { println!("   number 27: {}", hide(&v["achievements"]["27"].to_string())); }
        }
    }
    /// Reads the real cloud saves of every game that has them through `ea_cloud`, checked against EA's checksums, and writes them to ZEST_OUT. Nothing is sent.
    #[test] #[ignore] fn real_ea_cloud_download() {
        use crate::cloud_sync::{Cloud, Place}; let dir = PathBuf::from(std::env::var("ZEST_REAL_DIR").expect("ZEST_REAL_DIR")); let out = PathBuf::from(std::env::var("ZEST_OUT").expect("ZEST_OUT"));
        let real = crate::secrets::platform_vault().and_then(|v| v.get("plugin/ea_app")).expect("an EA sign-in in the keyring"); let mem: Arc<dyn crate::secrets::Vault> = Arc::new(crate::secrets::MemVault::default()); mem.put("plugin/ea_app", &real); crate::secrets::install(mem);
        let db = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.starts_with("games_") && n.ends_with(".db"))).expect("a games_*.db");
        let http = Arc::new(crate::net::UreqHttp::new()); let s = EaSource::new(http.clone(), dir, db.clone()); let token = s.token().expect("signed in"); let pid = s.get("pid").unwrap(); let c = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let l: Vec<(String, String)> = c.prepare("SELECT platform_id, name FROM games WHERE platform = 'ea_app' ORDER BY name").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().flatten().collect(); let mut found = 0;
        for (id, name) in l {
            let Some(spec) = s.extras_of(&token, &id).unwrap().0 else { println!("{name}: no cloud saves"); continue }; let home = out.join(&spec.id); let prefix = home.join(".prefixes/-1"); std::fs::create_dir_all(crate::wine::c_drive(&prefix).join("users/steamuser")).unwrap(); let sv = crate::ea_cloud::Saves { spec, prefix, install: home.join("Game"), user: pid.clone() };
            let mut on = sv.online(&*http, &token); let Some((set, t)) = on.newest().unwrap() else { println!("{name}: none in the cloud"); continue }; let f = on.fetch(&set).unwrap(); found += 1;
            println!("{name}: {} files, {} bytes, from {}, outside its folders: {:?}", f.len(), f.values().map(Vec::len).sum::<usize>(), crate::ubisoft_cloud::iso(t), f.keys().filter(|n| sv.path(n).is_none()).collect::<Vec<_>>());
            assert_eq!(sv.rules().before(&mut on, None), Ok(None)); assert!(sv.rules().safe_in_cloud(), "{name}: what was written is what the cloud has");
        }
        assert!(found > 0);
    }
    #[test] fn the_newest_ea_app_is_the_one_that_starts() {
        let p = std::env::temp_dir().join(format!("zest_ea_newest_{}", std::process::id())); let _ = std::fs::remove_dir_all(&p); let base = p.join("drive_c/Program Files/Electronic Arts/EA Desktop");
        for v in ["13.99.0.1", "13.847.2.6362", "13.900.0.1-1798169877"] { for d in ["EA Desktop", "EA Desktop/compatibility32"] { std::fs::create_dir_all(base.join(v).join(d)).unwrap(); std::fs::write(base.join(v).join(d).join("EADesktop.exe"), "").unwrap(); } }
        assert_eq!(find_in_ea_folder(&p, "EADesktop.exe"), Some(base.join("13.847.2.6362/EA Desktop/EADesktop.exe"))); let _ = std::fs::remove_dir_all(&p);
    }
    #[test] #[ignore] fn real_ea_launch_facts() {
        let dir = PathBuf::from(std::env::var("ZEST_REAL_DIR").expect("ZEST_REAL_DIR"));
        if let Some(v) = crate::secrets::platform_vault() { crate::secrets::install(v); }
        let db = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.starts_with("games_") && n.ends_with(".db"))).expect("a games_*.db");
        let s = EaSource::new(Arc::new(crate::net::UreqHttp::new()), dir, db.clone());
        let Some(token) = s.token() else { println!("not signed in to EA (or the sign-in has expired)"); return };
        let c = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let ids: Vec<String> = c.prepare("SELECT platform_id FROM games WHERE platform = 'ea_app' ORDER BY name").unwrap().query_map([], |r| r.get(0)).unwrap().flatten().collect();
        let q = "query q($offerIds: [String!]!) { legacyOffers(offerIds: $offerIds, locale: \"DEFAULT\") { offerId: id contentId displayName isDownloadable executePathOverride executeParameters installCheckOverride installationDirectory dipManifestRelativePath gameLauncherURL downloadPackageType downloads { downloadType version buildLiveDate } } }";
        let d = match s.juno(&token, q, json!({"offerIds": ids})) { Ok(d) => d, Err(e) => { println!("offers: {e}"); return } };
        for o in d["legacyOffers"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
            let id = text(o, "offerId");
            println!("\n{} [{id}] content {} downloadable {}", text(o, "displayName"), text(o, "contentId"), o["isDownloadable"]);
            for k in ["executePathOverride", "executeParameters", "installCheckOverride", "installationDirectory", "dipManifestRelativePath", "gameLauncherURL", "downloadPackageType"] { if !text(o, k).is_empty() { println!("  {k}: {}", text(o, k)); } }
            let builds = s.juno(&token, "query q($offerId: String!) { availableBuilds(offerId: $offerId) { buildId downloadType gameVersion buildLiveDate } }", json!({"offerId": id})).unwrap_or(Value::Null);
            let live = builds["availableBuilds"].as_array().and_then(|b| b.iter().find(|b| text(b, "downloadType") == "LIVE"));
            println!("  live build: {}", live.map_or("none".into(), |b| format!("{} ({})", text(b, "gameVersion"), text(b, "buildLiveDate"))));
            let url = live.and_then(|b| s.juno(&token, "query q($offerId: String!, $buildId: String) { downloadUrl(offerId: $offerId, buildId: $buildId) { url } }", json!({"offerId": id, "buildId": text(b, "buildId")})).ok());
            println!("  download address: {}", url.is_some_and(|u| !text(&u["downloadUrl"], "url").is_empty()));   // the address is signed: say only that there is one
        }
    }
    #[test] fn a_games_dlc_is_what_names_it_and_has_a_download() {
        let offer = |id: &str, name: &str, ty: Value, dl: bool| json!({"offerId": id, "displayName": name, "displayType": ty, "isDownloadable": dl});
        let product = |id: &str, slug: &str, base: Value| json!({"originOfferId": id, "name": "P", "gameSlug": slug, "baseItem": {"baseGameSlug": base}});
        let game = json!({"legacyOffers": [offer("G", "Game", json!("FullGame"), true)], "gameProducts": {"items": [product("G", "game-2", Value::Null)]}});
        let extras = json!({"legacyOffers": [offer("A", "Legacy ", json!("Addon"), true), offer("B", "Sword", json!("Addon"), false), offer("C", "Other game's", json!("Addon"), true), offer("D", "Game Deluxe", json!("FullGame"), true), offer("E", "", Value::Null, true), offer("A", "Legacy", json!("Addon"), true), offer("F", "Nameless game", Value::Null, true)],
            "gameProducts": {"items": [product("A", "legacy", json!("game-2")), product("B", "sword", json!("game-2")), product("C", "c", json!("game-1")), product("D", "d", json!("game-2")), product("E", "e", json!("game-2")), product("F", "f", Value::Null)]}});
        assert_eq!(extras_of("G", &[game.clone(), extras.clone()]), [("A".to_string(), "Legacy".to_string()), ("E".to_string(), "P".to_string())]);
        assert!(extras_of("G", &[extras]).is_empty(), "EA does not know the game: nothing is guessed");
    }
    fn golden() -> Value { serde_json::from_str(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/ea_golden.json")).unwrap()).unwrap() }
    fn ok(body: Value) -> Result<Response, NetError> { Ok(Response { status: 200, retry_after: None, body: body.to_string() }) }

    #[test] fn pasted_tokens_and_slug_candidates_agree_with_the_real_python() {
        let g = golden();
        for t in g["tokens"].as_array().unwrap() {
            let (raw, want) = (t[0].as_str().unwrap(), &t[1]);
            let (tok, exp) = parse_token_input(raw);
            assert_eq!((json!(tok), json!(exp)), (want[0].clone(), want[1].clone()), "{raw:?}");
        }
        for (slug, w) in g["slugs"].as_object().unwrap() {
            let want: Vec<String> = w["probed"].as_array().unwrap().iter().map(|u| u.as_str().unwrap().trim_start_matches("https://www.ea.com/games/").to_string()).collect();
            assert_eq!(slug_candidates(slug), want, "{slug:?}");
        }
    }
    #[test] fn answers_become_offers_details_and_dates() {
        let page = json!({"me": {"ownedGameProducts": {"next": "c2", "items": [
            {"originOfferId": "O1", "product": {"baseItem": {"gameType": "BASE_GAME"}}}, {"originOfferId": "O2", "product": {"baseItem": {"gameType": "DLC"}}}, {"product": {}}]}}});
        assert_eq!(entitlement_page(&page), (vec!["O1".to_string()], Some("c2".to_string())));
        let d = details(&json!({"legacyOffers": [{"offerId": "O1", "contentId": "C1"}, {"offerId": "O9", "contentId": "C9"}, "x"],
            "gameProducts": {"items": [{"id": "P1", "originOfferId": "O1", "gameSlug": "battlefield-1", "baseItem": {"title": " Battlefield 1 ", "keyArt": {"largestImage": {"path": "http://k"}}, "packArt": {"largestImage": {"path": "http://p"}}}}]}}));
        assert_eq!(d, vec![Detail { offer_id: "O1".into(), content_id: "C1".into(), name: "Battlefield 1".into(), slug: "battlefield-1".into(), horiz_url: "http://k".into(), vert_url: "http://p".into() }]);
        let dates = entitlement_dates(&json!({"entitlements": {"entitlement": [
            {"productId": "O1", "grantDate": "2020-05-01T12:30Z", "status": "ACTIVE"}, {"productId": "O1", "grantDate": "2019-01-01T00:00Z", "status": "ACTIVE"},
            {"productId": "O2", "grantDate": "2019-01-01T00:00Z", "status": "DISABLED"}, {"productId": "O3", "grantDate": "bad", "status": "ACTIVE"}]}}));
        assert_eq!(dates.len(), 1); assert_eq!(dates["O1"], 1546300800);
    }

    struct Fake;
    impl Http for Fake {
        fn get(&self, url: &str, _h: &[(&str, &str)], _t: Duration) -> Result<Response, NetError> {
            if url.contains("tokeninfo") { return ok(json!({"expires_in": 14400})); }
            if url.ends_with("/pids/me") { return ok(json!({"pid": {"pidId": 777}})); }
            if url.ends_with("/personas") { return ok(json!({"personas": {"personaUri": ["/pids/777/personas/5"]}})); }
            if url.ends_with("/personas/5") { return ok(json!({"persona": {"displayName": "Rob"}})); }
            if url.ends_with("/entitlements") { return ok(json!({"entitlements": {"entitlement": [{"productId": "O1", "grantDate": "2020-05-01T12:30Z", "status": "ACTIVE"}]}})); }
            if url.contains("ea.com/games/") { return Ok(Response { status: if url.ends_with("battlefield/battlefield-1") { 200 } else { 404 }, retry_after: None, body: String::new() }); }
            Err(NetError(format!("unexpected {url}")))
        }
        fn post(&self, _u: &str, _h: &[(&str, &str)], body: &str, _t: Duration) -> Result<Response, NetError> {
            if body.contains("getEntitlements") { return ok(json!({"data": {"me": {"ownedGameProducts": {"next": null, "items": [
                {"originOfferId": "O1", "product": {"baseItem": {"gameType": "BASE_GAME"}}}, {"originOfferId": "O1b", "product": {"baseItem": {"gameType": "BASE_GAME"}}}, {"originOfferId": "OOLD", "product": {"baseItem": {"gameType": "BASE_GAME"}}}]}}}})); }
            ok(json!({"data": {"legacyOffers": [{"offerId": "O1", "contentId": "C1"}, {"offerId": "O1b", "contentId": "C1"}],
                "gameProducts": {"items": [{"originOfferId": "O1", "gameSlug": "battlefield-1", "baseItem": {"title": "Battlefield 1"}}, {"originOfferId": "O1b", "gameSlug": "battlefield-1", "baseItem": {"title": "Battlefield 1 (reissue)"}}]}}}))
        }
    }

    #[test] fn a_pasted_token_signs_in_and_sync_adds_new_games_once_with_dates_and_slugs() {
        let d = tmpdir("flow"); let db = d.join("games_1.db");
        rusqlite::Connection::open(&db).unwrap().execute_batch("CREATE TABLE games (platform TEXT, platform_id TEXT, platform_appname TEXT, platform_slug TEXT); CREATE TABLE blacklist (platform_id TEXT, platform TEXT); INSERT INTO games VALUES ('ea_app','OOLD','COLD','old');").unwrap();
        let s = EaSource::new(Arc::new(Fake), d.clone(), db);
        assert!(!s.auth_status().unwrap().connected && s.sync(&cx(&d), &mut |_| {}, &Cancel::new()).unwrap_err().contains("connect again"));
        assert!(s.auth_complete("two words").unwrap_err().contains("Could not extract") && s.auth_complete("error=login_required&x").unwrap_err().contains("not signed in"));
        let st = s.auth_complete("nucleus:rest#access_token=abc&expires_in=100").unwrap();
        assert_eq!((st.connected, st.username.as_deref()), (true, Some("Rob")));
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(d.join("config.json")).unwrap()).unwrap();
        assert_eq!((cfg["ea_app"]["pid"].as_str(), cfg["ea_app"]["access_token"].as_str(), cfg["other"].as_i64()), (Some("777"), Some("abc"), Some(1)));
        assert!(cfg["ea_app"]["expires_at"].as_i64().unwrap() > now() + 14000, "EA's own report of the token's life wins");
        let mut got = vec![]; assert_eq!(s.sync(&cx(&d), &mut |b| got.extend(b), &Cancel::new()).unwrap(), 1);
        let r = &got[0];
        assert_eq!((r.platform_id.as_str(), r.name.as_str(), r.slug.as_deref(), r.appname.as_deref(), r.date_added), ("O1", "Battlefield 1", Some("battlefield/battlefield-1"), Some("C1"), Some(1588336200)));
        let g = GameRef { platform_id: "O1".into(), slug: "battlefield/battlefield-1".into(), ..Default::default() };
        assert_eq!(s.store_url(&g).as_deref(), Some("https://www.ea.com/games/battlefield/battlefield-1"));
        assert_eq!(s.art_urls(&g).len(), 0, "this fake offers no art");
        s.auth_disconnect().unwrap(); assert!(!s.auth_status().unwrap().connected);
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(d.join("config.json")).unwrap()).unwrap(); assert!(cfg.get("ea_app").is_none() && cfg["other"] == 1);
    }
    /// EA's sign-in service: a code for a good token, a session for the code, a new one for each renewal.
    struct Renewing { calls: std::sync::Mutex<Vec<String>>, refuse: std::sync::atomic::AtomicU16 }
    impl Http for Renewing {
        fn get(&self, url: &str, h: &[(&str, &str)], t: Duration) -> Result<Response, NetError> { Fake.get(url, h, t) }
        fn get_raw(&self, url: &str, _h: &[(&str, &str)], _t: Duration) -> Result<crate::net::Raw, NetError> {
            assert!(url.starts_with(AUTH_URL) && url.contains("code_challenge=") && !url.contains("pc_sign"), "no details of this PC are sent");
            Ok(crate::net::Raw { status: 302, headers: vec![("Location".into(), "qrc:///html/login_successful.html?code=one%2Dtime&x=1".into())], body: String::new() })
        }
        fn post_form_raw(&self, _u: &str, _h: &[(&str, &str)], form: &[(&str, &str)], _t: Duration) -> Result<crate::net::Raw, NetError> {
            let f = |k: &str| form.iter().find(|(n, _)| *n == k).map_or("", |(_, v)| *v).to_string();
            let mut c = self.calls.lock().unwrap(); c.push(if f("grant_type") == "refresh_token" { f("refresh_token") } else { f("code") });
            let status = self.refuse.load(std::sync::atomic::Ordering::SeqCst);
            if status == 1 { return Err(NetError("offline".into())); }
            if status > 1 { return Ok(crate::net::Raw { status, headers: vec![], body: "{}".into() }); }
            Ok(crate::net::Raw { status: 200, headers: vec![], body: json!({"access_token": format!("app{}", c.len()), "refresh_token": format!("renew{}", c.len()), "expires_in": 259199}).to_string() })
        }
    }
    #[test] fn a_sign_in_is_renewed_without_asking_again() {
        let d = tmpdir("renew"); let http = Arc::new(Renewing { calls: Default::default(), refuse: 0.into() });
        let ends = |at: i64| crate::account::plugin_number_set(&d, "ea_app", "expires_at", now() + at).unwrap();
        let s = EaSource::new(http.clone(), d.clone(), d.join("g.db"));
        assert!(s.auth_complete("abc").unwrap().connected);
        assert_eq!((s.token().as_deref(), s.expires_at() > now() + 250_000), (Some("app1"), true), "the website's four-hour token was traded");
        ends(3600); assert_eq!((s.token().as_deref(), s.token().as_deref()), (Some("app2"), Some("app2")), "renewed once, with the token the last answer gave");
        ends(-10); assert!(s.auth_status().unwrap().connected, "can still be renewed"); assert_eq!(s.token().as_deref(), Some("app3"));
        assert_eq!(*http.calls.lock().unwrap(), ["one-time", "renew1", "renew2"]);
        // no network: the token that still works is used, and EA is not asked again at once
        http.refuse.store(1, std::sync::atomic::Ordering::SeqCst); ends(3600);
        assert_eq!((s.token().as_deref(), s.token().as_deref(), http.calls.lock().unwrap().len()), (Some("app3"), Some("app3"), 4));
        assert!(s.get("refresh_token").is_some());
        // EA refuses: signed out once the token has run out
        let s = EaSource::new(http.clone(), d.clone(), d.join("g.db")); http.refuse.store(400, std::sync::atomic::Ordering::SeqCst); ends(-10);
        assert!(s.token().is_none() && !s.auth_status().unwrap().connected);
        // a sign-in saved by an older Zest is traded the first time it is used
        http.refuse.store(0, std::sync::atomic::Ordering::SeqCst); let s = EaSource::new(http.clone(), d.clone(), d.join("g.db"));
        s.set("access_token", "old").unwrap(); ends(9000);
        assert_eq!((s.token().as_deref().map(|t| t.starts_with("app")), s.get("refresh_token").is_some()), (Some(true), true));
    }
    #[test] fn an_expired_token_is_not_a_connection() {
        let d = tmpdir("exp"); let s = EaSource::new(Arc::new(Fake), d.clone(), d.join("g.db"));
        crate::account::plugin_secret_set(&d, "ea_app", "access_token", Some("old")).unwrap(); crate::account::plugin_number_set(&d, "ea_app", "expires_at", now() - 10).unwrap();
        assert!(!s.auth_status().unwrap().connected);
    }
    #[cfg(unix)]   // the fixture prefix's drive links are Unix symlinks
    #[test] fn the_install_scan_finds_installs_and_forgets_gutted_ones() {
        let d = tmpdir("scan"); let db = d.join("games.db");
        let fixture = crate::sources::ea_manifest::fixture_prefix();
        let root = std::fs::canonicalize(&fixture).unwrap();
        let bej = root.join("drive_c/Program Files (x86)/Origin Games/Bejeweled 3");
        let hospital = root.join("drive_c/Program Files/EA Games/Theme Hospital");
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch("CREATE TABLE games (appid INTEGER, name TEXT, platform TEXT, platform_id TEXT, install_path TEXT, platform_executable TEXT, platform_appname TEXT, installed INTEGER);").unwrap();
        let ins = "INSERT INTO games VALUES (?1, ?2, 'ea_app', ?3, ?4, ?5, ?6, ?7)";
        c.execute(ins, rusqlite::params![-1, "Bejeweled 3", "O-bej", None::<String>, None::<String>, "70619", 0]).unwrap();                         // matched by content id
        c.execute(ins, rusqlite::params![-2, "Battlefield V", "O-bfv", None::<String>, None::<String>, None::<String>, 0]).unwrap();              // matched by its manifest title
        c.execute(ins, rusqlite::params![-3, "Theme Hospital", "O-th", hospital.to_string_lossy().to_string(), None::<String>, None::<String>, 1]).unwrap();  // gutted by Cleanup.exe
        c.execute(ins, rusqlite::params![-4, "Dungeon Keeper", "O-dk", "/no/such/folder", None::<String>, None::<String>, 1]).unwrap();           // folder gone
        c.execute(ins, rusqlite::params![-5, "Unknown Game", "O-unk", None::<String>, None::<String>, None::<String>, 0]).unwrap();               // nothing found: untouched
        c.execute(ins, rusqlite::params![-6, "Still There", "O-st", bej.to_string_lossy().to_string(), None::<String>, None::<String>, 1]).unwrap();
        drop(c);
        let s = EaSource::new(Arc::new(Fake), d.clone(), db.clone());
        // no prefix: only the recorded folders are judged
        let rows = s.installed_scan().unwrap();
        let get = |rows: &[InstalledRow], id: &str| rows.iter().find(|r| r.platform_id == id).cloned();
        assert!(get(&rows, "O-bej").is_none() && get(&rows, "O-unk").is_none());
        assert_eq!(get(&rows, "O-th"), Some(InstalledRow { platform_id: "O-th".into(), installed: false, install_path: Some(String::new()) }));
        assert_eq!(get(&rows, "O-dk").map(|r| r.installed), Some(false));
        assert_eq!(get(&rows, "O-st"), Some(InstalledRow { platform_id: "O-st".into(), installed: true, install_path: None }));
        crate::account::plugin_secret_set(&d, "ea_app", "prefix", Some(&root.to_string_lossy())).unwrap();
        let rows = s.installed_scan().unwrap();
        assert_eq!(get(&rows, "O-bej"), Some(InstalledRow { platform_id: "O-bej".into(), installed: true, install_path: Some(bej.to_string_lossy().to_string()) }));
        assert_eq!(get(&rows, "O-bfv").and_then(|r| r.install_path), Some(root.join("drive_e/Games/Battlefield V").to_string_lossy().to_string()));
        assert!(get(&rows, "O-unk").is_none(), "a game nothing matches is left alone");
        assert!(s.caps().launch && s.caps().uninstall && s.caps().installed_scan && !s.caps().install);
    }
    // Linux only: the EA App has no macOS version (launch says so there)
    #[cfg(target_os = "linux")]
    #[test] fn launch_and_uninstall_open_the_app_in_its_prefix_unless_it_is_already_open() {
        let d = tmpdir("launch"); let pfx = d.join("pfx");
        let s = EaSource::new(Arc::new(Fake), d.clone(), d.join("g.db"));
        let g = GameRef { appid: -1, name: "Bejeweled 3".into(), platform: "ea_app".into(), platform_id: "O1".into(), installed: true, ..Default::default() };
        assert!(s.launch(&g).unwrap_err().contains("not configured"));
        std::fs::create_dir_all(pfx.join("drive_c")).unwrap();
        crate::account::plugin_secret_set(&d, "ea_app", "prefix", Some(&pfx.to_string_lossy())).unwrap();
        assert!(s.launch(&g).unwrap_err().contains("not installed"));
        // the versioned folder is found, compatibility32 is skipped, the plain folder is preferred
        let base = pfx.join("drive_c/Program Files/Electronic Arts/EA Desktop");
        std::fs::create_dir_all(base.join("compatibility32")).unwrap(); std::fs::write(base.join("compatibility32/EADesktop.exe"), "x").unwrap();
        assert_eq!(find_in_ea_folder(&pfx, "EADesktop.exe"), None);
        std::fs::create_dir_all(base.join("13.0.1")).unwrap(); std::fs::write(base.join("13.0.1/EADesktop.exe"), "x").unwrap();
        assert_eq!(find_in_ea_folder(&pfx, "EADesktop.exe"), Some(base.join("13.0.1/EADesktop.exe")));
        std::fs::create_dir_all(base.join("EA Desktop")).unwrap(); std::fs::write(base.join("EA Desktop/EADesktop.exe"), "x").unwrap();
        let exe = base.join("EA Desktop/EADesktop.exe");
        assert_eq!(find_in_ea_folder(&pfx, "EADesktop.exe"), Some(exe.clone()));
        crate::wine::TEST_RUNTIME.with(|t| *t.borrow_mut() = Some(Ok(crate::wine::Runtime::Wine { wine: "/usr/bin/wine".into() })));
        let l = s.launch(&g).unwrap();
        assert!(!l.record, "opening the launcher is not playing the game");
        match &l.action {
            Action::Many(v) => {
                assert!(matches!(&v[0], Action::Message(m) if m.contains("play") && m.contains("Bejeweled 3")));
                match &v[1] { Action::Spawn { args, env, .. } => {
                    assert_eq!(args, &vec![exe.to_string_lossy().to_string(), "-ls=Launcher".to_string()]);
                    assert!(env.contains(&("WINEDLLOVERRIDES".into(), Some("winegstreamer=".into()))) && env.contains(&("WINEPREFIX".into(), Some(pfx.to_string_lossy().to_string()))));
                } a => panic!("{a:?}") }
            }
            a => panic!("{a:?}"),
        }
        let notinst = GameRef { installed: false, ..g.clone() };
        match s.launch(&notinst).unwrap().action { Action::Many(v) => assert!(matches!(&v[0], Action::Message(m) if m.contains("install"))), a => panic!("{a:?}") }
        match s.uninstall(&g).unwrap() { Action::Many(v) => assert!(matches!(&v[0], Action::Message(m) if m.contains("uninstall"))), a => panic!("{a:?}") }
        assert!(app_running(&[(1, "C:\\Program Files\\EA\\EADesktop.exe".into())]) && app_running(&[(2, "EALocalHostSvc.exe".into())]));
        assert!(!app_running(&[(3, "C:\\Games\\Bejeweled3.exe".into())]) && !app_running(&[]));
    }
}

#[cfg(test)]
mod page_tests {
    use super::game_page;
    #[test]
    fn a_short_slug_finds_the_page_under_its_series() {
        assert_eq!(game_page("dragon-age-2").as_deref(), Some("https://www.ea.com/games/dragon-age/dragon-age-2"));
        assert_eq!(game_page("titanfall"), None, "a page EA took down is searched for");
        assert_eq!(game_page("peggle"), None);
        assert_eq!(game_page("new-series/new-game").as_deref(), Some("https://www.ea.com/games/new-series/new-game"));
        assert_eq!(game_page("theme-hospital").as_deref(), Some("https://www.ea.com/games/theme/theme-hospital"));
        assert_eq!(game_page("dead-space-classic").as_deref(), Some("https://www.ea.com/games/dead-space/dead-space-classic"));
        assert_eq!(game_page("steamworld-dig"), None);
        assert_eq!(game_page(super::GONE), None);
        assert_eq!(game_page(""), None);
    }
}
