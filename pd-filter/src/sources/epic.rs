//! Epic Games as a library source (port of PlayDate's `epic_games` plugin: `epic.py`, listing half). Sign-in is the pasted `authorizationCode` (Epic's own public launcher
//! credentials, the same ones Legendary uses); the library is the launcher's assets list, each item enriched from the catalog and the store's GraphQL API. Tokens live in
//! `config.json["epic_games"]` exactly as PlayDate keeps them, so an existing login carries over. Tokens and codes are never logged. Not ported: Wine/launcher setup (a
//! native Linux launcher exists now), install watching, uninstall, the one-time listing repair of PlayDate's own database, art download (core's job).
use super::{Action, AuthBegin, AuthStatus, Caps, DlcOffer, GameRef, Installed, InstalledRow, Launch, LibrarySource, SourceCtx};
use crate::importer::GameRecord;
use crate::jobs::Update;
use crate::net::{enc, log, Cancel, Http};
use crate::steamclient::{Fetch, RateLimited};
use regex::Regex;
use rusqlite::types::Value as Sql;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const BASIC: &str = "Basic MzRhMDJjZjhmNDQxNGUyOWIxNTkyMTg3NmRhMzZmOWE6ZGFhZmJjY2M3Mzc3NDUwMzlkZmZlNTNkOTRmYzc2Y2Y=";
const TOKEN_URL: &str = "https://account-public-service-prod.ol.epicgames.com/account/api/oauth/token";
const AUTH_URL: &str = "https://www.epicgames.com/id/login?redirectUrl=https%3A%2F%2Fwww.epicgames.com%2Fid%2Fapi%2Fredirect%3FclientId%3D34a02cf8f4414e29b15921876da36f9a%26responseType%3Dcode";
const ASSETS_URL: &str = "https://launcher-public-service-prod06.ol.epicgames.com/launcher/api/public/assets/Windows?label=Live";
const CATALOG_URL: &str = "https://catalog-public-service-prod06.ol.epicgames.com/catalog/api/shared/namespace";
const ENTITLEMENTS_URL: &str = "https://entitlement-public-service-prod08.ol.epicgames.com/entitlement/api/account";
pub(crate) const GRAPHQL: &str = "https://store.epicgames.com/graphql";
/// Zest says what it is: Epic's store refused these requests when they claimed to be a browser.
pub(crate) const GQL_HEADERS: &[(&str, &str)] = &[("User-Agent", "Zest"), ("Content-Type", "application/json")];
const EXPIRED: &str = "Epic Games session expired, please connect again.";
/// Written into a game folder Zest downloaded (rather than Epic's launcher): what the game is and how it starts.
pub const NATIVE_MARKER: &str = ".zest-epic.json";
/// The installed build's manifest, kept beside the game so an update knows which files the new build dropped.
pub const NATIVE_MANIFEST: &str = ".zest-epic.manifest";
/// The manifest of an installed DLC, kept for the same reason.
fn dlc_manifest(dir: &std::path::Path, app: &str) -> PathBuf { dir.join(format!(".zest-epic-dlc-{}.manifest", app.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>())) }
/// A DLC the account owns, and how it is asked for. In a game's marker: what is installed.
#[derive(Clone, Debug, PartialEq, Default)]
struct Dlc { cid: String, app: String, name: String, version: String }
impl Dlc {
    fn read(marker: &Value) -> Vec<Dlc> { marker["dlc"].as_array().into_iter().flatten().map(|d| { let t = |k: &str| sv(d, k).unwrap_or("").to_string(); Dlc { cid: t("catalog_id"), app: t("app_name"), name: t("name"), version: t("build_version") } }).filter(|d| !d.app.is_empty()).collect() }
    fn write(l: &[Dlc]) -> Value { l.iter().map(|d| json!({"catalog_id": d.cid, "app_name": d.app, "name": d.name, "build_version": d.version})).collect() }
}
/// The catalog items of `catalog` that name `game` as their main game, as DLC; `assets` says what each is called and which build is out.
fn dlc_of(game: &str, assets: &[&Value], catalog: &Value) -> Vec<Dlc> {
    let mut out: Vec<Dlc> = vec![];
    for a in assets {
        let (Some(cid), Some(app)) = (sv(a, "catalogItemId"), sv(a, "appName").filter(|n| !n.is_empty())) else { continue };
        let Some(e) = catalog.get(cid) else { continue };
        let main = |m: &Value| sv(m, "id") == Some(game);
        if cid == game || !(main(&e["mainGameItem"]) || e["mainGameItemList"].as_array().is_some_and(|l| l.iter().any(main))) { continue; }
        let d = Dlc { cid: cid.into(), app: app.into(), name: sv(e, "title").filter(|t| !t.is_empty()).unwrap_or(app).trim().to_string(), version: sv(a, "buildVersion").unwrap_or("").into() };
        // an item can have a second asset that is only an entitlement: the one with a build is the download
        match out.iter_mut().find(|o| o.cid == d.cid) { Some(o) => if o.version.is_empty() { *o = d }, None => out.push(d) }
    }
    out
}
const EXCHANGE_URL: &str = "https://account-public-service-prod.ol.epicgames.com/account/api/oauth/exchange";
const OWNERSHIP_URL: &str = "https://ecommerceintegration-public-service-ecomprod02.ol.epicgames.com/ecommerceintegration/api/public/platforms/EPIC/identities";

const RATINGS_QUERY: &str = "query getProductResult($sandboxId: String!, $locale: String!) { RatingsPolls { getProductResult(sandboxId: $sandboxId, locale: $locale) { averageRating pollResult { id total } } } }";
const ELEMENT: &str = "title namespace offerType productSlug urlSlug description tags { id } pcReleaseDate releaseDate offerMappings { pageSlug pageType } catalogNs { mappings(pageType: \"productHome\") { pageSlug pageType } }";
const TAGS_QUERY: &str = "query catalogTags($namespace: String!) { Catalog { tags(namespace: $namespace, start: 0, count: 999) { elements { id name } } } }";

fn sv<'a>(v: &'a Value, k: &str) -> Option<&'a str> { v.get(k).and_then(|x| x.as_str()) }
fn search_query() -> String { format!("query searchStoreQuery($namespace: String, $country: String!, $locale: String) {{ Catalog {{ searchStore(namespace: $namespace, country: $country, locale: $locale) {{ elements {{ {ELEMENT} }} }} }} }}") }
fn keyword_query() -> String { format!("query keywordStoreQuery($keywords: String!, $country: String!, $locale: String) {{ Catalog {{ searchStore(keywords: $keywords, country: $country, locale: $locale, count: 20) {{ elements {{ {ELEMENT} }} }} }} }}") }

// ---------------------------------------------------------------- pure helpers (identical to epic.py, see tests/epic_golden.rs)

pub(super) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes(); let mut out = vec![]; let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => { out.push(b' '); i += 1; }
            b'%' if i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit() => { out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap_or(b'?')); i += 3; }
            c => { out.push(c); i += 1; }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `_extract_auth_code`: the bare code, the JSON body Epic shows, or an address with `?code=`. Empty when nothing is found.
pub fn extract_auth_code(raw: &str) -> String {
    let raw = raw.trim();
    if raw.starts_with('{') {
        if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(raw) {
            let pick = |k: &str| o.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty());
            return pick("authorizationCode").or_else(|| pick("code")).unwrap_or("").trim().to_string();
        }
    }
    if raw.contains("code=") {
        let no_frag = raw.split('#').next().unwrap_or("");
        let query = no_frag.split_once('?').map(|(_, q)| q).unwrap_or("");
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') { if percent_decode(k) == "code" { return percent_decode(v).trim().to_string(); } }
        }
        return String::new();
    }
    raw.to_string()
}

/// `_clean_epic_slug`: only the bare product slug (Epic sometimes appends "/home").
pub fn clean_slug(slug: Option<&str>) -> String { let s = slug.unwrap_or("").trim().trim_matches('/'); s.split('/').next().unwrap_or("").to_string() }
fn hex_id(s: &str) -> bool { s.len() == 32 && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) }

/// `_store_page_slug`: the real store page slug from a searchStore element ('' when there is none, or only an internal id).
pub fn store_page_slug(el: &Value) -> String {
    let mut maps: Vec<&Value> = el.pointer("/catalogNs/mappings").and_then(|m| m.as_array()).map(|a| a.iter().collect()).unwrap_or_default();
    maps.extend(el.get("offerMappings").and_then(|m| m.as_array()).into_iter().flatten());
    for m in maps { if sv(m, "pageType") == Some("productHome") { let s = clean_slug(sv(m, "pageSlug")); if !s.is_empty() { return s; } } }
    let pick = ["productSlug", "urlSlug"].iter().filter_map(|k| sv(el, k)).find(|s| !s.is_empty());
    let s = clean_slug(pick);
    if hex_id(&s) { String::new() } else { s }
}

fn truthy(v: Option<&Value>) -> bool { match v { None | Some(Value::Null) => false, Some(Value::Bool(b)) => *b, Some(Value::String(s)) => !s.is_empty(), Some(Value::Number(n)) => n.as_f64() != Some(0.0), Some(Value::Array(a)) => !a.is_empty(), Some(Value::Object(o)) => !o.is_empty() } }

const NON_GAME: &[&str] = &["addons", "digitalextras", "software"];
fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex { cell.get_or_init(|| Regex::new(pat).unwrap()) }

/// `_is_dlc_or_extra`: DLC, a digital extra, a non-game application or a dev kit rather than a standalone game.
pub fn is_dlc_or_extra(entry: &Value, name: &str) -> bool {
    static BONUS: OnceLock<Regex> = OnceLock::new(); static KIT: OnceLock<Regex> = OnceLock::new();
    if truthy(entry.get("mainGameItem")) { return true; }
    let cats: HashSet<&str> = entry.get("categories").and_then(|c| c.as_array()).into_iter().flatten().filter_map(|c| sv(c, "path")).collect();
    if cats.iter().any(|c| NON_GAME.contains(c)) { return true; }
    if cats.contains("engines") && re(&KIT, r"(?i)\b(dev\s?kit|mod\s?kit|sdk|editor)\b").is_match(name) { return true; }
    re(&BONUS, r"(?i)\b(soundtrack|art\s*book|ost)\b").is_match(name)
}

/// The reason shown by the junk scan for an entry `is_dlc_or_extra` flags.
pub fn junk_reason(entry: &Value) -> &'static str {
    let cats: HashSet<&str> = entry.get("categories").and_then(|c| c.as_array()).into_iter().flatten().filter_map(|c| sv(c, "path")).collect();
    if truthy(entry.get("mainGameItem")) || cats.contains("addons") { "DLC / add-on" } else if cats.contains("digitalextras") { "digital extra (soundtrack / artbook)" }
    else if cats.contains("software") { "application, not a game" } else if cats.contains("engines") { "dev kit" } else { "not a standalone game" }
}

pub fn title_key(t: &str) -> String { t.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect() }
/// `_title_matches`: one title contains the other ("Halcyon 6" and "Halcyon 6 Starbase Commander").
pub fn title_matches(name: &str, title: &str) -> bool { let (a, b) = (title_key(name), title_key(title)); !a.is_empty() && !b.is_empty() && (b.contains(&a) || a.contains(&b)) }

/// `_pick_store_element`: the searchStore element for the game itself (the base game's offer, titled like it when a name is given).
pub fn pick_store_element<'a>(elements: &'a [Value], namespace: &str, name: Option<&str>) -> Option<&'a Value> {
    let base: Vec<&Value> = elements.iter().filter(|e| sv(e, "offerType") == Some("BASE_GAME") && e.get("namespace").map_or(true, |n| n.is_null() || n.as_str() == Some(namespace))).collect();
    match name {
        None => base.first().copied().or_else(|| elements.first()),
        Some(n) => base.into_iter().find(|e| title_matches(n, sv(e, "title").unwrap_or(""))),
    }
}

/// `_parse_pc_release` with the clock given: Epic's date as a Unix time; a date more than a year ahead (a 2099 placeholder) is ignored.
pub fn parse_pc_release_at(value: Option<&str>, now: i64) -> Option<i64> {
    let ts = super::playstation::parse_time(value.filter(|v| !v.is_empty())?)?;
    (ts <= now + 365 * 86400).then_some(ts)
}
fn now_ts() -> i64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) }

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CatalogMeta { pub developers: Option<String>, pub publishers: Option<String>, pub genres: Option<String>, pub slug: Option<String> }

/// `_extract_metadata`: developer, publisher, genres and slug from a catalog entry (no release date on purpose: the catalog's dates are listing dates).
pub fn extract_metadata(entry: &Value) -> CatalogMeta {
    let custom = |k: &str| -> String { entry.pointer(&format!("/customAttributes/{k}/value")).and_then(|v| v.as_str()).unwrap_or("").to_string() };
    let top = |k: &str| sv(entry, k).unwrap_or("").to_string();
    let first = |xs: [String; 3]| xs.into_iter().find(|s| !s.is_empty()).unwrap_or_default();
    let devs = first([custom("developerName"), custom("developerDisplayName"), top("developer")]).trim().to_string();
    let publisher = first([custom("publisherName"), custom("publisherDisplayName"), top("publisher")]); let publisher = if publisher.trim().is_empty() { devs.clone() } else { publisher.trim().to_string() };
    let genres = custom("genres").trim().to_string();
    let slug = clean_slug(sv(entry, "urlSlug"));
    let some = |s: String| Some(s).filter(|s| !s.is_empty());
    CatalogMeta { developers: some(devs), publishers: some(publisher), genres: some(genres), slug: some(slug).filter(|s| !hex_id(s)) }
}

/// What `_fetch_epic_store_data` finds on the store page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StoreData { pub tags: Option<String>, pub slug: Option<String>, pub description: Option<String>, pub release: Option<i64> }

/// `_apply_store_data` + `_extract_metadata` as column updates: store tags and slug win; Epic's release date only when the game has none or Epic's is earlier.
pub fn merge_store(meta: &CatalogMeta, store: &StoreData, current_release: Option<i64>) -> Vec<(&'static str, Sql)> {
    let mut out = vec![];
    let t = |s: &Option<String>| s.clone().map(Sql::Text);
    for (k, v) in [("developers", &meta.developers), ("publishers", &meta.publishers), ("genres", &meta.genres)] { if let Some(v) = t(v) { out.push((k, v)); } }
    if let Some(v) = t(&store.tags) { out.push(("tags", v)); }
    if let Some(v) = t(&store.slug).or_else(|| t(&meta.slug)) { out.push(("platform_slug", v)); }
    if let Some(ts) = store.release { if current_release.map_or(true, |c| c == 0 || ts < c) { out.push(("release_date", Sql::Integer(ts))); } }
    out
}

/// `utils.review_score_label`.
pub fn review_score_label(percent: i64, total: i64) -> &'static str {
    if total == 0 { return "No Reviews"; } if total < 10 { return "Not Enough Reviews"; }
    if percent >= 95 && total >= 500 { "Overwhelmingly Positive" } else if percent >= 80 && total >= 50 { "Very Positive" } else if percent >= 80 { "Positive" }
    else if percent >= 70 { "Mostly Positive" } else if percent >= 40 { "Mixed" } else if percent >= 20 { "Mostly Negative" }
    else if total >= 500 { "Overwhelmingly Negative" } else if total >= 50 { "Very Negative" } else { "Negative" }
}

/// `_fetch_epic_ratings`' arithmetic: the store's average (out of 5) and poll totals as the review columns. None when there is no average.
pub fn ratings_columns(result: &Value) -> Option<Vec<(&'static str, Sql)>> {
    let avg = result.get("averageRating").and_then(|a| a.as_f64())?;
    let pct = (avg / 5.0 * 100.0).round_ties_even() as i64;
    let total: i64 = result.get("pollResult").and_then(|p| p.as_array()).into_iter().flatten().map(|p| p.get("total").and_then(|t| t.as_i64()).unwrap_or(0)).sum();
    let p = avg / 5.0;
    let weighted = ((p - (p - 0.5) * 2f64.powf(-((total + 1) as f64).log10())) * 100.0).round_ties_even() as i64;
    Some(vec![("review_percentage", Sql::Integer(pct)), ("review_score", Sql::Text(review_score_label(pct, total).into())), ("total_reviews", Sql::Integer(total)), ("weighted_percentage", Sql::Integer(weighted))])
}

/// `_fetch_entitlement_date_maps`: the earliest grant time by namespace (never the platform-wide `epic` one) and by catalog item id.
pub fn entitlement_date_maps(ents: &[Value]) -> (HashMap<String, i64>, HashMap<String, i64>) {
    let (mut by_ns, mut by_cid): (HashMap<String, i64>, HashMap<String, i64>) = Default::default();
    for e in ents {
        let raw = ["grantDate", "createdDate", "created"].iter().filter_map(|k| sv(e, k)).find(|s| !s.is_empty());
        let Some(ts) = raw.and_then(super::playstation::parse_time) else { continue };
        let (ns, cid) = (sv(e, "namespace").unwrap_or(""), sv(e, "catalogItemId").unwrap_or(""));
        if !ns.is_empty() && ns != "epic" { let x = by_ns.entry(ns.to_string()).or_insert(ts); if ts < *x { *x = ts; } }
        if !cid.is_empty() { let x = by_cid.entry(cid.to_string()).or_insert(ts); if ts < *x { *x = ts; } }
    }
    (by_ns, by_cid)
}

/// What the sync does with the assets list: catalog items to fetch per namespace (in the order met), and the launch name chosen for each item.
#[derive(Debug, Default, PartialEq)]
pub struct Plan { pub by_ns: Vec<(String, Vec<(String, String)>)>, pub best: HashMap<String, String> }

/// The planning part of `_do_sync_library`. Epic lists a game several times (entitlement and installable); the first record with a build version is the one to launch.
pub fn plan_sync(assets: &[Value], existing: &HashSet<String>, blacklisted: &HashSet<String>) -> Plan {
    let mut p = Plan::default(); let mut names: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for a in assets {
        if sv(a, "namespace") == Some("ue") { continue; }
        let ns = sv(a, "namespace").unwrap_or("fn").to_string();
        let (cid, aname) = (sv(a, "catalogItemId").unwrap_or(""), sv(a, "appName").unwrap_or(""));
        if cid.is_empty() || aname.is_empty() || existing.contains(cid) || blacklisted.contains(cid) { continue; }
        names.entry(cid.to_string()).or_default().push((aname.to_string(), sv(a, "buildVersion").unwrap_or("").to_string()));
        match p.by_ns.iter_mut().find(|(n, _)| *n == ns) { Some((_, v)) => v.push((cid.to_string(), aname.to_string())), None => p.by_ns.push((ns, vec![(cid.to_string(), aname.to_string())])) }
    }
    for (cid, entries) in names { let best = entries.iter().find(|(_, b)| !b.is_empty()).unwrap_or(&entries[0]).0.clone(); p.best.insert(cid, best); }
    p
}

/// `_download_epic_art`'s choice: the catalog's own tall and wide key images.
pub fn art_urls(entry: &Value) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = vec![];
    for img in entry.get("keyImages").and_then(|k| k.as_array()).into_iter().flatten() {
        let (t, u) = (sv(img, "type").unwrap_or(""), sv(img, "url").unwrap_or(""));
        for (kind, want) in [("vertical", "DieselGameBoxTall"), ("horizontal", "DieselGameBox"), ("hero", "DieselGameBox")] { if t == want && !u.is_empty() && !out.iter().any(|(k, _)| *k == kind) { out.push((kind, u.to_string())); } }
    }
    out
}

// ---------------------------------------------------------------- the source

enum EpicErr { Auth(String), Other(String) }
impl EpicErr { fn text(self) -> String { match self { EpicErr::Auth(m) | EpicErr::Other(m) => m } } }

/// The folder of `.item` manifests Epic's launcher keeps for installed games: ProgramData on Windows, Application Support on macOS, inside the Wine prefix on Linux.
pub fn manifests_dir(prefix: Option<&std::path::Path>) -> Option<PathBuf> {
    let d = if cfg!(windows) { PathBuf::from(std::env::var_os("PROGRAMDATA").unwrap_or_else(|| "C:\\ProgramData".into())).join("Epic/EpicGamesLauncher/Data/Manifests") }
        else if cfg!(target_os = "macos") { crate::installdir::home().join("Library/Application Support/Epic/EpicGamesLauncher/Data/Manifests") }
        else { prefix?.join("drive_c/ProgramData/Epic/EpicGamesLauncher/Data/Manifests") };
    d.is_dir().then_some(d)
}
/// `{AppName: InstallLocation}` from every `.item` manifest in the folder.
pub fn read_manifests(dir: &std::path::Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if !e.file_name().to_string_lossy().ends_with(".item") { continue; }
        let Some(v) = std::fs::read_to_string(e.path()).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { continue };
        let name = v["AppName"].as_str().unwrap_or("");
        if !name.is_empty() { out.insert(name.to_string(), v["InstallLocation"].as_str().unwrap_or("").to_string()); }
    }
    out
}
/// A manifest's install folder as a path on this machine: inside a Wine prefix the Windows path is translated, elsewhere it is already real.
fn host_install_path(prefix: Option<&std::path::Path>, loc: &str) -> String {
    match prefix { Some(p) if cfg!(target_os = "linux") => super::legacy_games::win_path_to_host(p, loc), _ => loc.to_string() }
}

pub struct EpicSource { http: Arc<dyn Http>, config_dir: PathBuf, db: PathBuf, token: Mutex<Option<(String, Instant)>>, tags: Mutex<HashMap<String, String>>,
    /// The store's GraphQL refusing in a row (HTTP 403), and until when it is left alone after too many: a sync asks once per game, and 650 refused requests
    /// helped nobody (seen 2026-11-30 on Windows and macOS).
    store_refused: Mutex<(u32, Option<Instant>)>,
    /// Set when a store request got no answer because the store refused it or could not be reached (the catch-up stops on it).
    store_unanswered: std::sync::atomic::AtomicBool }
/// Refusals in a row before the store is left alone, and for how long.
const STORE_REFUSALS: u32 = 5;
const STORE_PAUSE: Duration = Duration::from_secs(600);

impl EpicSource {
    pub fn new(http: Arc<dyn Http>, config_dir: PathBuf, db: PathBuf) -> Self { EpicSource { http, config_dir, db, token: Mutex::new(None), tags: Mutex::new(HashMap::new()), store_refused: Mutex::new((0, None)), store_unanswered: Default::default() } }

    // ---- native install (epic_install.rs does the files; these are the signed-in calls it needs)

    /// Where a game's current build is: the v2 assets answer for one platform (`Windows` or `Mac`).
    pub fn native_build(&self, platform: &str, namespace: &str, catalog_id: &str, app_name: &str) -> Result<super::epic_install::BuildInfo, String> {
        let r = self.api_get(&super::epic_install::assets_url(platform, namespace, catalog_id, app_name), 30).map_err(|e| e.text())?;
        if r.status == 404 { return Err(format!("Epic has no {platform} download for this game")); }
        if r.status != 200 { return Err(format!("Epic did not say where the game's files are (HTTP {})", r.status)); }
        super::epic_install::parse_assets(&r.body)
    }
    /// The game's catalog entry (custom attributes say whether it needs an ownership token, and give cloud-save folders and the like).
    pub fn catalog_item(&self, namespace: &str, catalog_id: &str) -> Option<Value> {
        let u = format!("{CATALOG_URL}/{}/bulk/items?id={}&country=US&locale=en&includeMainGameDetails=true", enc(namespace), enc(catalog_id));
        let r = self.api_get(&u, 25).ok().filter(|r| r.status == 200)?;
        serde_json::from_str::<Value>(&r.body).ok()?.get(catalog_id).cloned().filter(|v| !v.is_null())
    }
    /// A one-time code the game trades for its own Epic session (games that use Epic's online services refuse to start without one).
    pub fn exchange_code(&self) -> Result<String, String> {
        let r = self.api_get(EXCHANGE_URL, 15).map_err(|e| e.text())?;
        if r.status != 200 { return Err(format!("Epic did not hand out a login code for the game (HTTP {})", r.status)); }
        serde_json::from_str::<Value>(&r.body).ok().and_then(|v| sv(&v, "code").filter(|c| !c.is_empty()).map(String::from)).ok_or_else(|| "Epic's login code answer was not readable".to_string())
    }
    /// The ownership token some DRM-protected games read from a file at start.
    pub fn ownership_token(&self, namespace: &str, catalog_id: &str) -> Result<String, String> {
        let account = self.secret("account_id").ok_or("Epic Games account not connected.")?;
        let at = self.access_token().map_err(|e| e.text())?;
        let body = format!("nsCatalogItemId={}", enc(&format!("{namespace}:{catalog_id}")));
        let r = self.http.post(&format!("{OWNERSHIP_URL}/{}/ownershipToken", enc(&account)), &[("Authorization", &format!("Bearer {at}")), ("Content-Type", "application/x-www-form-urlencoded")], &body, Duration::from_secs(20))
            .map_err(|e| { log(&format!("Epic: {e}")); "Could not reach Epic.".to_string() })?;
        if r.status != 200 || r.body.is_empty() { return Err(format!("Epic did not hand out the game's ownership token (HTTP {})", r.status)); }
        Ok(r.body)
    }
    /// (namespace, catalog id, app name) of a game, as the library stores them.
    fn ids_of(&self, g: &GameRef) -> Result<(String, String, String), String> {
        let c = rusqlite::Connection::open_with_flags(&self.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| e.to_string())?;
        let (ns, cid, app): (String, String, String) = c.query_row("SELECT COALESCE(platform_ns,''), COALESCE(platform_id,''), COALESCE(NULLIF(platform_appname,''), platform_slug, '') FROM games WHERE appid = ?", [g.appid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|_| format!("{} is not in the library", g.name))?;
        if ns.is_empty() || cid.is_empty() || app.is_empty() { return Err(format!("{} is missing Epic's ids; sync the Epic library again", g.name)); }
        Ok((ns, cid, app))
    }
    /// Does Zest download Epic games itself instead of handing them to Epic's launcher? Only when chosen (Game Sources).
    fn native_on(&self) -> bool { crate::installdir::plugin_flag(&self.config_dir, "epic_games", "native_install").unwrap_or(false) }
    /// Until v2026.12.9 this was on by itself outside Windows. Whoever has a game Zest downloaded and never chose keeps it on (run once per start; a choice, once written, stays).
    pub fn settle_native_default(&self) {
        if cfg!(windows) || crate::installdir::plugin_flag(&self.config_dir, "epic_games", "native_install").is_some() { return; }
        let ours = |d: &std::path::Path| std::fs::read_dir(d).into_iter().flatten().flatten().any(|f| f.file_name().to_string_lossy().starts_with(".zest-epic"));
        let in_folder = std::fs::read_dir(self.native_dir()).into_iter().flatten().flatten().any(|d| ours(&d.path()));
        let in_library = || rusqlite::Connection::open_with_flags(&self.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok().is_some_and(|c|
            c.prepare("SELECT install_path FROM games WHERE platform = 'epic_games' AND install_path IS NOT NULL AND install_path != ''").and_then(|mut st| st.query_map([], |r| r.get::<_, String>(0)).map(|rows| rows.flatten().any(|p| ours(std::path::Path::new(&p))))).unwrap_or(false));
        if in_folder || in_library() { if let Err(e) = self.set_native_install(true) { log(&format!("Epic: the download choice was not saved: {e}")); } }
    }
    fn native_dir(&self) -> PathBuf { crate::installdir::games_dir(&self.config_dir, "epic_games", crate::installdir::default_dir("Epic Games", "Epic Games")) }
    fn native_prefix(&self, appid: i64) -> PathBuf { self.native_dir().join(".prefixes").join(appid.to_string()) }
    /// The marker of a game Zest downloaded, when the game's folder has one.
    fn native_marker(g: &GameRef) -> Option<(PathBuf, Value)> {
        let dir = PathBuf::from(g.install_path.as_deref().filter(|p| !p.is_empty())?);
        let v: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(NATIVE_MARKER)).ok()?).ok()?;
        Some((dir, v))
    }
    /// Starts a game Zest downloaded: the manifest's program with what Epic's launcher would pass (a fresh login code, the ownership token file when the game needs one),
    /// in the game's own Wine prefix (Proton through umu-run when it is there) outside Windows.
    /// Everything the account owns for one platform, as the launcher lists it.
    fn assets(&self, platform: &str) -> Result<Vec<Value>, String> {
        let r = self.api_get(&ASSETS_URL.replace("/Windows?", &format!("/{platform}?")), 20).map_err(|e| e.text())?;
        serde_json::from_str::<Value>(&r.body).ok().and_then(|v| v.as_array().cloned()).filter(|_| r.status == 200).ok_or_else(|| format!("Epic did not list your library (HTTP {})", r.status))
    }
    /// The DLC the account owns for a game, for the platform the game is (or would be) installed as.
    fn owned_dlc(&self, ns: &str, cid: &str, platform: Option<&str>) -> Result<(&'static str, Vec<Dlc>), String> {
        let order: Vec<&'static str> = match platform { Some(p) => vec![if p == "Mac" { "Mac" } else { "Windows" }], None => super::epic_install::native_platforms(cfg!(target_os = "macos")) };
        for (i, p) in order.iter().enumerate() {
            let all = self.assets(p)?;
            if i + 1 < order.len() && !all.iter().any(|a| sv(a, "catalogItemId") == Some(cid)) { continue; }
            let mine: Vec<&Value> = all.iter().filter(|a| sv(a, "namespace") == Some(ns) && sv(a, "catalogItemId") != Some(cid)).collect();
            let mut ids: Vec<&str> = mine.iter().filter_map(|a| sv(a, "catalogItemId")).collect(); ids.sort(); ids.dedup();
            let mut out = vec![];
            for chunk in ids.chunks(50) {
                let r = self.api_get(&Self::catalog_url(ns, chunk, true), 20).map_err(|e| e.text())?;
                if r.status != 200 { return Err(format!("Epic did not describe the DLC (HTTP {})", r.status)); }
                out.extend(dlc_of(cid, &mine.iter().copied().filter(|a| sv(a, "catalogItemId").is_some_and(|c| chunk.contains(&c))).collect::<Vec<_>>(), &serde_json::from_str(&r.body).unwrap_or(Value::Null)));
            }
            return Ok((p, out));
        }
        Ok(("Windows", vec![]))
    }
    /// A file from Epic's servers (manifests and chunks).
    fn cdn_get(&self, u: &str) -> Result<Vec<u8>, String> {
        let (st, b) = self.http.get_bytes(u, &[("User-Agent", "EpicGamesLauncher/16.0.0")], Duration::from_secs(60)).map_err(|e| e.to_string())?;
        if st != 200 { return Err(format!("HTTP {st}")); }
        Ok(b)
    }
    /// Brings DLC of an installed game up to date: `wanted` holds new ones and installed ones alike, each checked file by file. `marker` lists what is installed afterwards.
    /// Returns what went wrong, for the person.
    fn put_dlc(&self, ns: &str, platform: &str, dir: &std::path::Path, marker: &mut Value, wanted: &[Dlc], progress: &mut dyn FnMut(&str, u64, u64), cancel: &Cancel) -> Option<String> {
        use super::epic_install as ei;
        let kept = |p: PathBuf| std::fs::read(p).ok().and_then(|b| ei::parse_manifest(&b).ok());
        let game = kept(dir.join(NATIVE_MANIFEST));
        let mut failed: Vec<String> = vec![];
        for (n, d) in wanted.iter().enumerate() {
            let of = if wanted.len() > 1 { format!(" (DLC {} of {})", n + 1, wanted.len()) } else { String::new() };
            let have = Dlc::read(marker);
            let old = have.iter().any(|h| h.app == d.app).then(|| kept(dlc_manifest(dir, &d.app))).flatten();
            let others: Vec<ei::Manifest> = have.iter().filter(|h| h.app != d.app).filter_map(|h| kept(dlc_manifest(dir, &h.app))).collect();
            let rest: Vec<&ei::Manifest> = game.iter().chain(&others).collect();
            let name = &d.name;
            progress(&format!("{name}{of}: reading the file list"), 0, 0);
            let fetch = |u: &str| self.cdn_get(u);
            let r = self.native_build(platform, ns, &d.cid, &d.app).and_then(|b| ei::fetch_manifest(&b, &fetch).map(|m| (b, m))).and_then(|(b, (m, base, raw))| {
                let there = ei::on_disk(dir, &m);
                crate::installdir::check_disk_space(dir, m.install_size().saturating_sub(there))?;
                match ei::download(dir, &m, &base, &fetch, &|| cancel.is_set(), &mut |a, t| progress(&format!("Downloading {name}{of}: {}", super::folder::progress_of(a, t)), a, t)) {
                    Ok(_) => {}
                    // a cancelled new DLC leaves nothing behind; one that was installed stays as far as it got, and the next update goes on
                    Err(e) => { if e == "Cancelled" && old.is_none() { ei::remove_files(dir, &ei::not_in(m.files.iter().flat_map(|f| [f.filename.clone(), format!("{}.zest-part", f.filename)]).collect(), &rest)); } return Err(e); }
                }
                if let Some(o) = &old { ei::remove_files(dir, &ei::not_in(ei::update_plan(o, &m).0, &rest)); }
                std::fs::write(dlc_manifest(dir, &d.app), &raw).map_err(|e| format!("Could not finish the install: {e}"))?;
                Ok(b.build_version)
            });
            match r {
                Ok(version) => {
                    let mut l = have; l.retain(|h| h.app != d.app); l.push(Dlc { version, ..d.clone() });
                    marker["dlc"] = Dlc::write(&l);
                    if let Err(e) = std::fs::write(dir.join(NATIVE_MARKER), serde_json::to_string_pretty(marker).unwrap_or_default()) { failed.push(format!("{name}: {e}")); }
                    log(&format!("Epic install: DLC {name:?} done"));
                }
                Err(e) if e == "Cancelled" => { failed.push(format!("{name} was cancelled")); break; }
                Err(e) => { log(&format!("Epic install: DLC {name:?}: {e}")); failed.push(format!("{name}: {e}")); }
            }
        }
        (!failed.is_empty()).then(|| failed.join(". "))
    }
    /// The installed DLC of a game that has a newer build out.
    fn stale_dlc(&self, marker: &Value) -> Vec<Dlc> {
        let have = Dlc::read(marker);
        if have.is_empty() { return vec![]; }
        let all = self.assets(if sv(marker, "platform") == Some("Mac") { "Mac" } else { "Windows" }).unwrap_or_default();
        have.into_iter().filter(|h| all.iter().any(|a| sv(a, "appName") == Some(&h.app) && sv(a, "buildVersion").is_some_and(|v| !v.is_empty() && v != h.version))).collect()
    }
    fn native_launch(&self, g: &GameRef, dir: &std::path::Path, marker: &Value) -> Result<Launch, String> {
        use super::epic_install as ei;
        let s = |k: &str| marker.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let exe = ei::launch_exe_path(dir, &s("launch_exe")).ok_or_else(|| format!("{} is missing from the game folder; install the game again", s("launch_exe")))?;
        let code = self.exchange_code()?;   // first: it refreshes the sign-in, which also restores a lost account id
        let (account, display) = self.account().ok_or("Connect your Epic Games account (Game Sources) to play games Zest downloaded")?;
        let ovt = if marker.get("ownership_token").and_then(|v| v.as_bool()) == Some(true) {
            let tok = self.ownership_token(&s("namespace"), &s("catalog_id"))?;
            let file = dir.join(".zest-epic.ovt");
            std::fs::write(&file, tok.as_bytes()).map_err(|e| format!("Could not save the game's ownership token: {e}"))?;
            Some(if cfg!(windows) { file.to_string_lossy().to_string() } else { format!("Z:{}", file.to_string_lossy().replace('/', "\\")) })
        } else { None };
        let args = ei::launch_args(&s("launch_command"), &s("app_name"), &s("namespace"), &account, &display, &code, ovt.as_deref());
        let cwd = exe.parent().map(PathBuf::from).unwrap_or_else(|| dir.to_path_buf());
        if crate::wine::prefix_in_use(&self.native_prefix(g.appid)) { return Err(format!("{} is already running.", g.name)); }
        log(&format!("Epic: starting {} ({}) from {}", g.name, s("app_name"), exe.display()));
        // a native build (the Mac build on a Mac) runs as it is; a Windows build outside Windows runs in the game's own prefix
        let native = cfg!(windows) || (s("platform") == "Mac" && cfg!(target_os = "macos"));
        let action = if native {
                let a = Action::Spawn { program: exe.to_string_lossy().to_string(), args, dir: Some(cwd.to_string_lossy().to_string()), env: vec![] };
                if cfg!(windows) { self.with_saves(g, dir, marker, &account, a) } else { a }
            }
            else { let a = crate::wine::launch_action_full(&exe, &self.native_prefix(g.appid), &args, Some(&cwd), &[])?; self.with_saves(g, dir, marker, &account, a) };
        Ok(Launch { action, record: true })
    }
    /// A game with cloud saves starts through `zest --epic-play`, which brings and sends them. Anything unclear: the start as it is.
    fn with_saves(&self, g: &GameRef, dir: &std::path::Path, marker: &Value, user: &str, start: Action) -> Action {
        let s = |k: &str| marker[k].as_str().unwrap_or("").to_string(); let Some(spec) = self.catalog_item(&s("namespace"), &s("catalog_id")).as_ref().and_then(crate::epic_cloud::spec) else { return start };
        let (Ok((token, left)), Ok(me)) = (self.play_token(), super::own_program()) else { return start }; let t = |p: &std::path::Path| p.to_string_lossy().to_string();
        let o = crate::epic_play::Order { name: g.name.clone(), dir: t(dir), prefix: t(&self.native_prefix(g.appid)), config: t(&self.config_dir), db: t(&self.db), token, until: crate::signins::now() + left, user: user.into(), namespace: s("namespace"), catalog: s("catalog_id"), app: s("app_name"), spec, start };
        Action::Spawn { program: t(&me), args: vec![crate::epic_play::ARG.into()], dir: None, env: vec![(crate::epic_play::ORDER_VAR.to_string(), Some(o.to_text()))] }
    }
    /// A valid access token and for how many seconds it is good.
    pub(crate) fn play_token(&self) -> Result<(String, i64), String> { let t = self.access_token().map_err(|e| e.text())?; let left = self.token.lock().unwrap().as_ref().map_or(0, |x| x.1.saturating_duration_since(Instant::now()).as_secs() as i64); Ok((t, left)) }
    /// Windows: what Epic's launcher installs before a game's first start. The Visual C++ runtime once per PC (when System32 lacks it), then the game's own
    /// prerequisite installer when its manifest lists one and it has not run for these prerequisites yet. Both ask for administrator rights (one prompt each).
    /// None = all done; Some(text) = what is missing, for the end-of-install message (the install itself still counts).
    fn windows_prerequisites(&self, dir: &std::path::Path, m: &super::epic_install::Manifest, old_marker: Option<Value>, name: &str, progress: &mut dyn FnMut(&str, u64, u64)) -> Option<String> {
        use super::epic_install as ei;
        let mut missing = vec![];
        let run = |exe: &std::path::Path, args: Vec<String>| -> Result<i32, String> {
            let st = std::process::Command::new("powershell").args(ei::runas_command(exe, &args)).status().map_err(|e| e.to_string())?;
            Ok(st.code().unwrap_or(-1))
        };
        let sys32 = std::path::PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into())).join("System32");
        if !ei::vc_runtime_present(&sys32) {
            progress(&format!("{name}: installing the Microsoft Visual C++ runtime (Windows asks for permission)"), 0, 0);
            let file = std::env::temp_dir().join("zest_vc_redist.x64.exe");
            let got = self.http.get_bytes(ei::VC_REDIST_URL, &[("User-Agent", "Zest")], Duration::from_secs(120)).map_err(|e| e.to_string())
                .and_then(|(st, b)| if st == 200 && b.len() > 1_000_000 { std::fs::write(&file, b).map_err(|e| e.to_string()) } else { Err(format!("HTTP {st}")) });
            match got.and_then(|_| run(&file, ei::VC_REDIST_ARGS.iter().map(|s| s.to_string()).collect())) {
                // 0 done, 3010 done but wants a restart, 1638 a newer one is already there
                Ok(0) | Ok(3010) | Ok(1638) => log("Epic install: Visual C++ runtime installed"),
                Ok(c) => { log(&format!("Epic install: Visual C++ runtime installer ended with code {c}")); missing.push("the Microsoft Visual C++ runtime"); }
                Err(e) => { log(&format!("Epic install: Visual C++ runtime not installed: {e}")); missing.push("the Microsoft Visual C++ runtime"); }
            }
            let _ = std::fs::remove_file(&file);
        }
        let done_ids = old_marker.as_ref().and_then(|mk| mk.get("prereqs").and_then(|p| p.as_str()).map(String::from));
        if !m.prereq_path.is_empty() && done_ids.as_deref() != Some(m.prereq_ids.join(",").as_str()) {
            match ei::launch_exe_path(dir, &m.prereq_path) {
                Some(exe) => {
                    progress(&format!("{name}: running its prerequisites installer (Windows asks for permission)"), 0, 0);
                    match run(&exe, ei::split_command(&m.prereq_args)) {
                        Ok(0) | Ok(3010) | Ok(1638) => log(&format!("Epic install: {name:?} prerequisites ({}) installed", m.prereq_name)),
                        Ok(c) => { log(&format!("Epic install: {name:?} prerequisites ({}) ended with code {c}", m.prereq_name)); missing.push("its prerequisites"); }
                        Err(e) => { log(&format!("Epic install: {name:?} prerequisites not run: {e}")); missing.push("its prerequisites"); }
                    }
                }
                None => log(&format!("Epic install: {name:?} lists prerequisites at {:?}, which is not in the download", m.prereq_path)),
            }
        }
        (!missing.is_empty()).then(|| format!("Not installed: {} (the game may not start). Install the game again to retry.", missing.join(" and ")))
    }
    /// (account id, display name) of the connected account, for the game's own login.
    pub fn account(&self) -> Option<(String, String)> { Some((self.secret("account_id")?, self.secret("display_name").unwrap_or_default())) }
    /// Hands a launcher link to the system: Windows and macOS open it; on Linux the launcher runs in its Wine prefix, which takes the link through `wine start`.
    fn send(&self, url: String) -> Result<Action, String> {
        if !cfg!(target_os = "linux") { return Ok(Action::OpenUrl(url)); }
        let prefix = super::rockstar::prefix_setting(&self.config_dir, "epic_games").ok_or("Epic launcher not set up. In Game Sources, install it (INSTALL LAUNCHER) or turn on \"Download games with Zest\".")?;
        // a live launcher takes the link itself; winegstreamer is switched off as PlayDate does (it crashes the launcher's web view)
        crate::wine::protocol_action(&url, &prefix, false, &[("WINEDLLOVERRIDES", "winegstreamer=")], &|_| None)
    }
    fn secret(&self, k: &str) -> Option<String> { crate::account::plugin_secret_get(&self.config_dir, "epic_games", k).filter(|v| !v.is_empty()) }
    fn set(&self, k: &str, v: Option<&str>) { let _ = crate::account::plugin_secret_set(&self.config_dir, "epic_games", k, v); }
    fn connected(&self) -> bool { self.secret("access_token").is_some() && self.secret("refresh_token").is_some() }

    fn token_post(&self, body: &str) -> Result<Value, EpicErr> {
        let r = self.http.post(TOKEN_URL, &[("Authorization", BASIC), ("Content-Type", "application/x-www-form-urlencoded"), ("Accept", "application/json")], body, Duration::from_secs(15))
            .map_err(|e| { log(&format!("Epic: {e}")); EpicErr::Other("Could not reach Epic.".into()) })?;
        let j: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
        if r.status != 200 || sv(&j, "access_token").map_or(true, str::is_empty) {
            let why = sv(&j, "errorMessage").map(|m| format!(": {}", m.chars().take(200).collect::<String>())).unwrap_or_default();   // Epic's own message, never the request
            return Err(EpicErr::Auth(format!("Epic did not accept the login (HTTP {}){why}", r.status)));
        }
        Ok(j)
    }
    /// A valid access token. Epic's refresh tokens rotate, so the new one is saved at once; the access token is cached in memory for its lifetime.
    fn access_token(&self) -> Result<String, EpicErr> {
        if let Some((t, until)) = self.token.lock().unwrap().as_ref() { if Instant::now() < *until { return Ok(t.clone()); } }
        let refresh = self.secret("refresh_token").filter(|_| self.secret("access_token").is_some()).ok_or_else(|| EpicErr::Auth("Epic Games account not connected.".into()))?;
        let j = self.token_post(&format!("grant_type=refresh_token&refresh_token={}", enc(&refresh))).map_err(|e| match e { EpicErr::Auth(_) => EpicErr::Auth(EXPIRED.into()), o => o })?;
        let at = sv(&j, "access_token").unwrap_or("").to_string();
        self.set("access_token", Some(&at));
        // the account id and name live in config.json, the tokens in the keyring: a config.json replaced since the sign-in (a restore, a copied folder) loses only them,
        // and a game Zest downloaded cannot start without the id. Every refresh answers with both, so they are put back here.
        if self.secret("account_id").is_none() { if let Some(a) = sv(&j, "account_id").filter(|a| !a.is_empty()) { self.set("account_id", Some(a)); } }
        if self.secret("display_name").is_none() { if let Some(n) = sv(&j, "displayName").filter(|n| !n.is_empty()) { self.set("display_name", Some(n)); } }
        if let Some(rt) = sv(&j, "refresh_token").filter(|r| !r.is_empty()) { self.set("refresh_token", Some(rt)); }
        let secs = j.get("expires_in").and_then(|e| e.as_i64().or_else(|| e.as_str()?.parse().ok())).unwrap_or(7200);
        *self.token.lock().unwrap() = Some((at.clone(), Instant::now() + Duration::from_secs((secs - 60).max(0) as u64)));
        Ok(at)
    }
    fn api_get(&self, url: &str, timeout: u64) -> Result<crate::net::Response, EpicErr> {
        let at = self.access_token()?;
        let r = self.http.get(url, &[("Authorization", &format!("Bearer {at}"))], Duration::from_secs(timeout)).map_err(|e| { log(&format!("Epic: {e}")); EpicErr::Other("Could not reach Epic.".into()) })?;
        if r.status == 401 { *self.token.lock().unwrap() = None; return Err(EpicErr::Auth(EXPIRED.into())); }
        Ok(r)
    }
    fn gql(&self, query: &str, vars: Value, timeout: u64) -> Option<Value> {
        let unanswered = || self.store_unanswered.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(until) = self.store_refused.lock().unwrap().1 { if Instant::now() < until { unanswered(); return None; } }
        let body = json!({"query": query, "variables": vars}).to_string();
        match self.http.post(GRAPHQL, GQL_HEADERS, &body, Duration::from_secs(timeout)) {
            Ok(r) if r.status == 200 => { *self.store_refused.lock().unwrap() = (0, None); serde_json::from_str(&r.body).ok() }
            Ok(r) if r.status == 403 || r.status == 429 => {
                unanswered();
                let mut g = self.store_refused.lock().unwrap();
                g.0 += 1;
                if g.0 >= STORE_REFUSALS {
                    g.1 = Some(Instant::now() + STORE_PAUSE); g.0 = 0;
                    log(&format!("Epic store: refused {STORE_REFUSALS} requests in a row (HTTP {}); store tags, descriptions and release dates are skipped for {} minutes (the catalog's details still come in)", r.status, STORE_PAUSE.as_secs() / 60));
                } else { log(&format!("Epic store: HTTP {}", r.status)); }
                None
            }
            Ok(r) => { log(&format!("Epic store: HTTP {}", r.status)); None }
            Err(e) => { log(&format!("Epic store: not reachable ({e})")); unanswered(); None }
        }
    }
    fn tag_names(&self) -> HashMap<String, String> {
        { let g = self.tags.lock().unwrap(); if !g.is_empty() { return g.clone(); } }
        let mut map = HashMap::new();
        if let Some(b) = self.gql(TAGS_QUERY, json!({"namespace": "epic"}), 15) {
            for el in b.pointer("/data/Catalog/tags/elements").and_then(|e| e.as_array()).into_iter().flatten() { if let (Some(i), Some(n)) = (sv(el, "id").filter(|s| !s.is_empty()), sv(el, "name").filter(|s| !s.is_empty())) { map.insert(i.to_string(), n.to_string()); } }
        }
        *self.tags.lock().unwrap() = map.clone(); map
    }
    fn store_elements(&self, query: &str, mut vars: Value) -> Vec<Value> {
        vars["country"] = json!("US"); vars["locale"] = json!("en-US");
        self.gql(query, vars, 10).and_then(|b| b.pointer("/data/Catalog/searchStore/elements").and_then(|e| e.as_array().cloned())).unwrap_or_default()
    }
    /// `_fetch_epic_store_data`: tags, slug, description and release date from the store's offer for the game ({} when no offer fits, e.g. a delisted game).
    pub fn store_data(&self, namespace: &str, name: Option<&str>) -> StoreData {
        let els = self.store_elements(&search_query(), json!({"namespace": namespace}));
        let mut el = pick_store_element(&els, namespace, name).cloned();
        if el.is_none() { if let Some(n) = name.filter(|n| !n.is_empty()) {
            let hits: Vec<Value> = self.store_elements(&keyword_query(), json!({"keywords": n})).into_iter().filter(|h| sv(h, "namespace") == Some(namespace)).collect();
            el = pick_store_element(&hits, namespace, name).cloned();
        } }
        let Some(el) = el else { return StoreData::default() };
        let ids: Vec<&str> = el.get("tags").and_then(|t| t.as_array()).into_iter().flatten().filter_map(|t| sv(t, "id")).filter(|s| !s.is_empty()).collect();
        let tags = if ids.is_empty() { None } else { let m = self.tag_names(); Some(ids.iter().filter_map(|i| m.get(*i).cloned()).collect::<Vec<_>>()).filter(|v| !v.is_empty()).map(|v| v.join(",")) };
        let now = now_ts();
        StoreData { tags, slug: Some(store_page_slug(&el)).filter(|s| !s.is_empty()), description: sv(&el, "description").map(|d| d.trim().to_string()).filter(|d| !d.is_empty()), release: parse_pc_release_at(sv(&el, "pcReleaseDate"), now) }
    }
    fn ratings(&self, namespace: &str) -> Vec<(&'static str, Sql)> {
        self.gql(RATINGS_QUERY, json!({"sandboxId": namespace, "locale": "en-US"}), 10).and_then(|b| b.pointer("/data/RatingsPolls/getProductResult").cloned()).and_then(|r| ratings_columns(&r)).unwrap_or_default()
    }
    /// Fills what one game is missing from the store, writing only into blanks. `Ok(true)` = something was filled; `Err` = the store did not answer.
    fn fill_blanks(&self, conn: &rusqlite::Connection, appid: i64) -> Result<bool, RateLimited> {
        let blank = |c: &str| format!("COALESCE({c}, '') IN ('', 0, '0')");
        let sql = format!("SELECT COALESCE(name, ''), COALESCE(platform_ns, ''), {}, {}, {}, {}, review_percentage IS NULL AND COALESCE(review_score, '') = '' FROM games WHERE appid = ? AND platform = 'epic_games'",
            blank("tags"), blank("platform_slug"), blank("release_date"), blank("short_description"));
        let Ok((name, ns, tags, slug, release, desc, rating)) = conn.query_row(&sql, [appid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?, r.get::<_, bool>(3)?, r.get::<_, bool>(4)?, r.get::<_, bool>(5)?, r.get::<_, bool>(6)?))) else { return Ok(false) };
        if ns.is_empty() { return Ok(false); }
        self.store_unanswered.store(false, std::sync::atomic::Ordering::Relaxed);
        let mut out: Update = vec![];
        if tags || slug || release || desc {
            let d = self.store_data(&ns, Some(&name));
            if let Some(v) = d.tags.filter(|_| tags) { out.push(("tags", Sql::Text(v))); }
            if let Some(v) = d.slug.filter(|_| slug) { out.push(("platform_slug", Sql::Text(v))); }
            if let Some(v) = d.release.filter(|_| release) { out.push(("release_date", Sql::Integer(v))); }
            if let Some(v) = d.description.filter(|_| desc).map(|v| crate::steamweb::clean_description(&v)).filter(|v| !v.is_empty()) { out.push(("short_description", Sql::Text(v))); }
        }
        if rating { out.extend(self.ratings(&ns)); }
        // what did arrive is kept even when a later request went unanswered
        if let Err(e) = crate::jobs::apply(conn, appid, &out) { log(&format!("Epic details: database update failed for {appid}: {e}")); }
        if self.store_unanswered.load(std::sync::atomic::Ordering::Relaxed) { return Err(RateLimited(None)); }
        Ok(!out.is_empty())
    }
    fn catalog_url(ns: &str, ids: &[&str], dlc: bool) -> String {
        let mut u = format!("{CATALOG_URL}/{}/bulk/items?", enc(ns));
        for i in ids { u.push_str(&format!("id={}&", enc(i))); }
        u.push_str(if dlc { "country=US&locale=en&includeDLCDetails=true&includeMainGameDetails=true" } else { "country=US&locale=en&includeDLCDetails=false" }); u
    }
    fn catalog_entry(&self, ns: &str, cid: &str) -> Result<Option<Value>, RateLimited> {
        match self.api_get(&Self::catalog_url(ns, &[cid], false), 15) {
            Ok(r) if r.status == 429 => Err(RateLimited(r.retry_after)),
            Ok(r) if r.status == 200 => Ok(serde_json::from_str::<Value>(&r.body).ok().and_then(|b| b.get(cid).cloned()).filter(|e| !e.is_null())),
            Ok(r) => { log(&format!("Epic catalog fetch: HTTP {}", r.status)); Ok(None) }
            Err(e) => { log(&format!("Epic catalog fetch: {}", e.text())); Ok(None) }
        }
    }
    fn game_row(&self, appid: i64) -> (String, Option<i64>) {
        rusqlite::Connection::open_with_flags(&self.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()
            .and_then(|c| c.query_row("SELECT COALESCE(platform_ns,''), release_date FROM games WHERE appid = ?", [appid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))).ok()).unwrap_or_default()
    }
    /// platform_id -> name for the Epic games already in the library.
    fn known_names(&self) -> HashMap<String, String> {
        let Ok(c) = rusqlite::Connection::open_with_flags(&self.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else { return Default::default() };
        c.prepare("SELECT platform_id, name FROM games WHERE platform = 'epic_games' AND platform_id IS NOT NULL AND name IS NOT NULL").ok()
            .map(|mut s| s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map(|it| it.flatten().collect()).unwrap_or_default()).unwrap_or_default()
    }
    fn ids(&self) -> (HashSet<String>, HashSet<String>) {
        let Ok(c) = rusqlite::Connection::open_with_flags(&self.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else { return Default::default() };
        let col = |sql: &str| -> HashSet<String> { c.prepare(sql).ok().map(|mut s| s.query_map([], |r| r.get::<_, Option<String>>(0)).map(|it| it.flatten().flatten().collect()).unwrap_or_default()).unwrap_or_default() };
        (col("SELECT platform_id FROM games WHERE platform = 'epic_games'"), crate::blacklist::store_ids(&c, "epic_games"))
    }
    fn entitlement_dates(&self) -> (HashMap<String, i64>, HashMap<String, i64>) {
        let Some(account) = self.secret("account_id") else { return Default::default() };
        match self.api_get(&format!("{ENTITLEMENTS_URL}/{}/entitlements?count=5000", enc(&account)), 30) {
            Ok(r) if r.status == 200 => serde_json::from_str::<Value>(&r.body).ok().and_then(|v| v.as_array().map(|a| entitlement_date_maps(a))).unwrap_or_default(),
            _ => { log("Epic: purchase dates unavailable, new games get today's date"); Default::default() }
        }
    }
    /// `_disambiguate_same_names`, for the games of this sync: two products under one title (a base game and a standalone expansion) are renamed from their own store page.
    fn disambiguate(&self, recs: &mut [GameRecord]) {
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, r) in recs.iter().enumerate() { groups.entry(title_key(&r.name)).or_default().push(i); }
        let mut taken: HashSet<String> = groups.keys().cloned().collect();
        let mut keys: Vec<&String> = groups.keys().collect(); keys.sort();
        let plan: Vec<(String, Vec<usize>)> = keys.into_iter().map(|k| (k.clone(), groups[k].clone())).collect();
        for (key, idx) in plan {
            let nss: HashSet<&Option<String>> = idx.iter().map(|i| &recs[*i].namespace).collect();
            if key.is_empty() || idx.len() < 2 || nss.len() < 2 { continue; }
            for i in idx {
                let Some(ns) = recs[i].namespace.clone() else { continue };
                let els = self.store_elements(&search_query(), json!({"namespace": ns}));
                let title = pick_store_element(&els, &ns, None).and_then(|e| sv(e, "title")).unwrap_or("").trim().to_string();
                let tk = title_key(&title);
                if tk.is_empty() || tk == key || taken.contains(&tk) { continue; }
                log(&format!("Epic names: {:?} shares its name with another Epic game, renamed {:?}", recs[i].name, title));
                recs[i].name = title; taken.insert(tk);
            }
        }
    }
}

impl LibrarySource for EpicSource {
    fn id(&self) -> &str { "epic_games" }
    fn label(&self) -> &str { "Epic Games" }
    /// Epic's own tall and wide key images from the game's catalog entry (the Artwork Sources "Store" option); `[]` when signed out or the entry has none. Epic has no icon art.
    fn art_urls(&self, g: &GameRef) -> Vec<(String, String)> {
        let (ns, _) = self.game_row(g.appid);
        if ns.is_empty() || g.platform_id.is_empty() { return vec![]; }
        match self.catalog_entry(&ns, &g.platform_id) { Ok(Some(e)) => art_urls(&e).into_iter().map(|(k, v)| (k.to_string(), v)).collect(), _ => vec![] }
    }
    fn caps(&self) -> Caps { Caps { auth: true, sync: true, rescrape: true, launch: true, installed_scan: true, description: true, art: true, store_page: true, purchase_dates: true, install: self.native_on(), uninstall: true, ..Default::default() } }
    fn native_install_choice(&self) -> Option<bool> { Some(self.native_on()) }
    fn choose_saves(&self, g: &GameRef, here: bool) -> Result<(), String> { crate::ubisoft_play::choose(&self.native_prefix(g.appid), here) }
    fn own_prefix(&self, g: &GameRef) -> Option<PathBuf> { Self::native_marker(g).map(|_| self.native_prefix(g.appid)) }
    fn updates_itself(&self, g: &GameRef) -> bool { g.installed && Self::native_marker(g).is_some() }
    fn update_available(&self, g: &GameRef) -> Result<Option<super::GameUpdate>, String> {
        use super::epic_install as ei;
        let Some((dir, marker)) = Self::native_marker(g) else { return Ok(None) };
        let s = |k: &str| marker.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let platform = if s("platform") == "Mac" { "Mac" } else { "Windows" };
        let build = self.native_build(platform, &s("namespace"), &s("catalog_id"), &s("app_name"))?;
        if build.build_version.is_empty() || build.build_version == s("build_version") {
            // the game is current: is its DLC?
            let stale = self.stale_dlc(&marker);
            let Some(first) = stale.first() else { return Ok(None) };
            let (mut to, mut bytes) = (String::new(), 0);
            for d in &stale {
                let b = self.native_build(platform, &s("namespace"), &d.cid, &d.app)?;
                let (new, _, _) = ei::fetch_manifest(&b, &|u: &str| self.cdn_get(u))?;
                bytes += match std::fs::read(dlc_manifest(&dir, &d.app)).ok().and_then(|b| ei::parse_manifest(&b).ok()) { Some(old) => ei::update_plan(&old, &new).1, None => new.download_size() };
                if to.is_empty() { to = b.build_version; }
            }
            let more = if stale.len() > 1 { format!(" and {} more DLC", stale.len() - 1) } else { String::new() };
            return Ok(Some(super::GameUpdate { from: first.version.clone(), to: format!("{to} of {}{more}", first.name), bytes }));
        }
        let fetch = |u: &str| self.cdn_get(u);
        let (new, _, _) = ei::fetch_manifest(&build, &fetch)?;
        let bytes = match std::fs::read(dir.join(NATIVE_MANIFEST)).ok().and_then(|b| ei::parse_manifest(&b).ok()) { Some(old) => ei::update_plan(&old, &new).1, None => new.download_size() };
        Ok(Some(super::GameUpdate { from: s("build_version"), to: build.build_version, bytes }))
    }
    fn set_native_install(&self, on: bool) -> Result<(), String> { crate::installdir::set_plugin_flag(&self.config_dir, "epic_games", "native_install", on) }
    fn risk_note(&self) -> Option<&'static str> { Some("Epic has not approved Zest. Use this at your own risk.") }
    fn risk_accepted(&self) -> bool { crate::installdir::plugin_flag(&self.config_dir, "epic_games", "risk_accepted") == Some(true) }
    fn accept_risk(&self) -> Result<(), String> { crate::installdir::set_plugin_flag(&self.config_dir, "epic_games", "risk_accepted", true) }
    fn games_dir(&self) -> Option<PathBuf> { self.native_on().then(|| self.native_dir()) }
    fn has_dlc(&self, g: &GameRef) -> bool { if g.installed { Self::native_marker(g).is_some() } else { self.native_on() } }
    fn dlc_offers(&self, g: &GameRef) -> Result<Vec<DlcOffer>, String> {
        use super::epic_install as ei;
        let (ns, cid, _) = self.ids_of(g)?;
        let marker = Self::native_marker(g).map(|(_, m)| m);
        let have = marker.as_ref().map(Dlc::read).unwrap_or_default();
        let (platform, owned) = self.owned_dlc(&ns, &cid, marker.as_ref().and_then(|m| sv(m, "platform")))?;
        // each file list is read for its size, several at a time; a DLC without files only unlocks what the game has already
        let next = std::sync::atomic::AtomicUsize::new(0); let out = Mutex::new(vec![]);
        std::thread::scope(|s| for _ in 0..6 { s.spawn(|| while let Some(d) = owned.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
            match self.native_build(platform, &ns, &d.cid, &d.app).and_then(|b| ei::fetch_manifest(&b, &|u: &str| self.cdn_get(u))) {
                Ok((m, _, _)) if m.install_size() > 0 => out.lock().unwrap().push(DlcOffer { key: d.cid.clone(), name: d.name.clone(), bytes: m.download_size(), installed: have.iter().any(|h| h.app == d.app), sign_in: false }),
                Ok(_) => {}
                Err(e) => log(&format!("Epic: DLC {:?} has no download: {e}", d.name)),
            }
        }); });
        let mut l = out.into_inner().unwrap(); l.sort_by_key(|d| d.name.to_lowercase());
        Ok(l)
    }
    fn install(&self, _cx: &SourceCtx, g: &GameRef, progress: &mut dyn FnMut(&str, u64, u64), cancel: &Cancel) -> Result<Installed, String> {
        use super::epic_install as ei;
        let (ns, cid, app) = self.ids_of(g)?;
        let picked = super::take_dlc_choice(g.appid);
        progress(&format!("{}: asking Epic for the download", g.name), 0, 0);
        let mut unlisted = None;
        // what was picked, as Epic lists it
        let mut new_dlc = match &picked {
            Some(keys) if !keys.is_empty() => match self.owned_dlc(&ns, &cid, Self::native_marker(g).as_ref().and_then(|(_, m)| sv(m, "platform"))) {
                Ok((_, l)) => l.into_iter().filter(|d| keys.contains(&d.cid)).collect(),
                Err(e) => { unlisted = Some(format!("its DLC could not be downloaded: {e}")); vec![] }
            },
            _ => vec![],
        };
        // only DLC for a game that is in place: picked from its menu, or an update that is the DLC's alone
        if let Some((dir, mut marker)) = Self::native_marker(g).filter(|_| g.installed) {
            let text = |k: &str| sv(&marker, k).unwrap_or("").to_string();
            let (platform, version) = (text("platform"), text("build_version"));
            let current = || self.native_build(&platform, &ns, &cid, &app).is_ok_and(|b| b.build_version == version);
            let (adding, n0) = (picked.is_some(), Dlc::read(&marker).len());
            if !adding && n0 > 0 && current() { new_dlc = self.stale_dlc(&marker); }
            if adding || !new_dlc.is_empty() {
                crate::installdir::check_writable(&dir)?;
                let problem = unlisted.or(self.put_dlc(&ns, &platform, &dir, &mut marker, &new_dlc, progress, cancel));
                let n = Dlc::read(&marker).len() - n0;
                let note = match (adding, problem) {
                    (true, p) if n == 0 => return Err(p.unwrap_or_else(|| "Nothing to add".into())),
                    (false, Some(p)) => return Err(p),
                    (true, p) => format!("Added {n} DLC to {}{}", g.name, p.map(|p| format!(", but {p}")).unwrap_or_default()),
                    (false, None) => format!("Updated the DLC of {}. Launch it again to play.", g.name),
                };
                return Ok(Installed { install_path: dir.to_string_lossy().to_string(), executable: g.executable.clone(), note: Some(note) });
            }
        }
        // a Mac takes the game's own Mac build when Epic has one (Wine on macOS cannot draw most DirectX 11 games); everything else takes the Windows build.
        // An installed game keeps the build it has.
        let installed_platform = Self::native_marker(g).and_then(|(_, m)| m.get("platform").and_then(|p| p.as_str()).map(String::from));
        let order: Vec<&str> = match installed_platform.as_deref() { Some(p) => vec![if p == "Mac" { "Mac" } else { "Windows" }], None => ei::native_platforms(cfg!(target_os = "macos")) };
        let mut last_err = String::new();
        let mut found = None;
        for p in &order { match self.native_build(p, &ns, &cid, &app) { Ok(b) => { found = Some((*p, b)); break; } Err(e) => last_err = e } }
        let (platform, build) = found.ok_or(last_err)?;
        let fetch = |u: &str| self.cdn_get(u);
        progress(&format!("{}: reading the file list", g.name), 0, 0);
        let (m, base, raw) = ei::fetch_manifest(&build, &fetch)?;
        // an installed game is updated where it is; a new one goes in the games folder
        let dir = Self::native_marker(g).map(|(d, _)| d).unwrap_or_else(|| super::folder::install_folder(&self.db, &self.native_dir(), g.appid, &g.name, &g.appname));
        let old = std::fs::read(dir.join(NATIVE_MANIFEST)).ok().and_then(|b| ei::parse_manifest(&b).ok());
        crate::installdir::check_writable(&dir)?;
        // what is already there (an install that stopped) does not need the space again
        let have = ei::on_disk(&dir, &m);
        crate::installdir::check_disk_space(&dir, m.install_size().saturating_sub(have))?;
        log(&format!("Epic install: {:?} build {} ({} files, {:.1} MB to download, {:.1} MB installed) into {}", g.name, m.build_version, m.files.len(), m.download_size() as f64 / 1e6, m.install_size() as f64 / 1e6, dir.display()));
        let name = g.name.clone();
        let r = ei::download(&dir, &m, &base, &fetch, &|| cancel.is_set(), &mut |d, t| progress(&format!("Downloading {name}: {}", super::folder::progress_of(d, t)), d, t));
        match r {
            Ok(o) => log(&format!("Epic install: {:?} done ({:.1} MB written, {} files already there, {} links skipped)", g.name, o.written as f64 / 1e6, o.already_there, o.symlinks_skipped)),
            // a cancel removes what was downloaded; any other stop keeps it, so installing again continues where it stopped (games can be tens of GB)
            // (an update that is cancelled keeps the game: only a new install is removed)
            Err(e) if e == "Cancelled" => { if old.is_none() { let _ = std::fs::remove_dir_all(&dir); } return Err(e); }
            Err(e) => return Err(format!("{e}. Install again to continue where it stopped.")),
        }
        let have = Self::native_marker(g).map(|(_, m)| Dlc::read(&m)).unwrap_or_default();
        if let Some(old) = &old {
            let theirs: Vec<ei::Manifest> = have.iter().filter_map(|d| ei::parse_manifest(&std::fs::read(dlc_manifest(&dir, &d.app)).ok()?).ok()).collect();
            let n = ei::remove_files(&dir, &ei::not_in(ei::update_plan(old, &m).0, &theirs.iter().collect::<Vec<_>>()));
            log(&format!("Epic update: {:?} {} -> {}, {n} files the new build no longer has removed", g.name, old.build_version, m.build_version));
        }
        let _ = std::fs::write(dir.join(NATIVE_MANIFEST), &raw);
        let prereq_note = if platform == "Windows" && cfg!(windows) { self.windows_prerequisites(&dir, &m, Self::native_marker(g).map(|(_, mk)| mk), &g.name, progress) } else { None };
        let ownership = self.catalog_item(&ns, &cid).map_or(false, |e| ei::needs_ownership_token(&e));
        let prereqs_ran = !m.prereq_path.is_empty() && prereq_note.is_none();
        let mut marker = json!({"dlc": Dlc::write(&have), "app_name": app, "namespace": ns, "catalog_id": cid, "platform": platform, "prereqs": if prereqs_ran { json!(m.prereq_ids.join(",")) } else { Value::Null }, "build_version": build.build_version, "launch_exe": m.launch_exe, "launch_command": m.launch_command, "ownership_token": ownership});
        std::fs::write(dir.join(NATIVE_MARKER), serde_json::to_string_pretty(&marker).unwrap_or_default()).map_err(|e| format!("Could not finish the install: {e}"))?;
        let note = if m.launch_exe.to_lowercase().contains("uplaylaunch") { Some(format!("Installed {}. It starts through Ubisoft Connect, which needs to be installed too.", g.name)) }
            else if old.is_some() { Some(format!("Updated {} to {}. Launch it again to play.", g.name, build.build_version)) } else { None };
        let note = match (note, prereq_note) { (n, None) => n, (Some(n), Some(p)) => Some(format!("{n} {p}")), (None, Some(p)) => Some(format!("Installed {}. {p}", g.name)) };
        // the DLC goes over the game: what was picked, and after an update what was there (the new build may have put its own files back)
        let all: Vec<Dlc> = have.into_iter().filter(|h| !new_dlc.iter().any(|d| d.app == h.app)).chain(new_dlc.iter().cloned()).collect();
        let problem = unlisted.or(self.put_dlc(&ns, platform, &dir, &mut marker, &all, progress, cancel)).map(|p| format!("{} {}, but {p}", if old.is_some() { "Updated" } else { "Installed" }, g.name));
        let note = match (note, problem) { (Some(a), Some(b)) => Some(format!("{a} {b}")), (a, b) => a.or(b) };
        Ok(Installed { install_path: dir.to_string_lossy().to_string(), executable: Some(m.launch_exe.replace('\\', "/")), note })
    }
    fn uninstall(&self, g: &GameRef) -> Result<Action, String> {
        if let Some((dir, k)) = Self::native_marker(g) {
            let prefix = self.native_prefix(g.appid); if crate::wine::prefix_in_use(&prefix) { return Err(format!("{} is running. Close it first.", g.name)); }
            let (delete, s) = (crate::installdir::is_inside(&dir, &self.native_dir()), |x: &str| k[x].as_str().unwrap_or("").to_string()); let (ns, cid, app) = (s("namespace"), s("catalog_id"), s("app_name")); let at = dir.to_string_lossy().to_string(); let remove = Action::RemoveInstall { delete, dir: at.clone() };
            // the game's prefix goes only when its saves are in Epic's cloud: a game without cloud saves can keep them anywhere in it, the registry too
            let safe = delete && self.secret("account_id").and_then(|u| crate::epic_cloud::Saves::noted(&prefix, &dir, &u, (&ns, &cid, &app))).is_some_and(|s| s.safe_in_cloud());
            return Ok(if safe { Action::Many(vec![remove, Action::ClearPrefix { game: at, prefix: prefix.to_string_lossy().to_string(), keep: false }]) } else { remove });
        }
        if cfg!(windows) { crate::winuninstall::action(g) } else { Err("Uninstall this game in the Epic Games Launcher".into()) }
    }
    fn purchase_dates(&self, cx: &SourceCtx, appids: &[i64]) -> Result<Vec<(i64, Option<i64>)>, String> {
        if self.secret("account_id").is_none() { return Err("Epic Games is not connected. Connect it and try again.".into()); }
        let (ns, cid) = self.entitlement_dates();
        if ns.is_empty() && cid.is_empty() { return Err("Could not read your Epic entitlements. Reconnect Epic and try again.".into()); }
        Ok(super::platform_rows(&cx.db, appids).into_iter().map(|(id, pid, pns)| (id, cid.get(&pid).or_else(|| ns.get(&pns)).copied())).collect())
    }
    fn store_url(&self, g: &GameRef) -> Option<String> {
        let ns: Option<String> = rusqlite::Connection::open_with_flags(&self.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()
            .and_then(|c| c.query_row("SELECT COALESCE(platform_ns,'') FROM games WHERE appid = ?", [g.appid], |r| r.get(0)).ok());
        crate::store_pages::epic_slug(ns.as_deref().unwrap_or(""), &g.slug).map(|s| format!("https://store.epicgames.com/p/{s}"))
    }

    fn keep_signed_in(&self) -> Option<bool> {
        let used = self.secret("refresh_token").filter(|_| self.connected())?;
        // refused while something else renewed it: the token it was refused for is not the saved one any more
        match self.access_token() { Ok(_) => Some(true), Err(EpicErr::Auth(_)) if self.secret("refresh_token").as_deref() == Some(used.as_str()) => Some(false), Err(_) => None }
    }
    fn auth_status(&self) -> Result<AuthStatus, String> { Ok(AuthStatus { connected: self.connected(), username: self.connected().then(|| self.secret("display_name")).flatten() }) }
    fn web_login_done(&self) -> Option<serde_json::Value> { Some(serde_json::json!({"kind": "body", "url_contains": "/id/api/redirect", "text_contains": "authorizationCode"})) }
    fn paste_login_kept(&self) -> bool { false }   // the sign-in window works (confirmed live 2026-11-22)
    fn auth_begin(&self) -> Result<AuthBegin, String> {
        Ok(AuthBegin { url: AUTH_URL.into(), placeholder: "Paste the authorizationCode value".into(), instructions: vec![
            "Zest opens the Epic login page in your browser. Log in to your Epic Games account.".into(),
            "You land on a page showing a code. Copy the value next to authorizationCode (the whole page text also works) and paste it below.".into(),
            "If the page is blocked by a verification check, sign in with your regular browser; Zest never needs your password.".into()] })
    }
    fn auth_complete(&self, value: &str) -> Result<AuthStatus, String> {
        let code = extract_auth_code(value);
        if code.is_empty() { return Err("Could not extract an authorization code from the input".into()); }
        let j = self.token_post(&format!("grant_type=authorization_code&code={}", enc(&code))).map_err(EpicErr::text)?;
        let name = sv(&j, "displayName").unwrap_or("").to_string();
        for (k, v) in [("access_token", sv(&j, "access_token")), ("refresh_token", sv(&j, "refresh_token")), ("account_id", sv(&j, "account_id"))] {
            match v.filter(|s| !s.is_empty()) { Some(v) => self.set(k, Some(v)), None => if k != "account_id" { return Err("Unexpected token response from Epic.".into()) } }
        }
        self.set("display_name", Some(&name)); self.set("expires_at", None);
        *self.token.lock().unwrap() = None;
        log(&format!("Epic: connected as {name:?}"));
        Ok(AuthStatus { connected: true, username: Some(name) })
    }
    fn auth_disconnect(&self) -> Result<(), String> { for k in ["access_token", "refresh_token", "expires_at", "account_id", "display_name"] { self.set(k, None); } *self.token.lock().unwrap() = None; Ok(()) }

    fn launch(&self, g: &GameRef) -> Result<Launch, String> {
        if g.installed { if let Some((dir, marker)) = Self::native_marker(g) { return self.native_launch(g, &dir, &marker); } }
        let name = if !g.appname.trim().is_empty() { g.appname.trim() } else { g.slug.trim() };
        if name.is_empty() { return Err("Epic game has no app name, try syncing the library again".into()); }
        let url = if g.installed { format!("com.epicgames.launcher://apps/{name}?action=launch&silent=true") } else { format!("com.epicgames.launcher://apps/{name}?action=install") };
        Ok(Launch { action: self.send(url)?, record: g.installed })
    }
    fn scan_junk(&self) -> Result<Vec<super::JunkHit>, String> {
        if !self.connected() { return Ok(vec![]); }
        let rows: Vec<(i64, String, String, String)> = {
            let Ok(c) = rusqlite::Connection::open_with_flags(&self.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else { return Ok(vec![]) };
            let mut st = c.prepare("SELECT appid, COALESCE(name,''), platform_id, platform_ns FROM games WHERE platform='epic_games' AND platform_id IS NOT NULL AND platform_ns IS NOT NULL AND platform_ns != '' AND COALESCE(playtime_forever,0)=0 AND COALESCE(installed,0)=0 AND COALESCE(completion_status,'Never Played')='Never Played' AND (duplicate_of IS NULL OR duplicate_auto=1)").map_err(|e| e.to_string())?;
            let v: Vec<_> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).map_err(|e| e.to_string())?.flatten().collect();
            v
        };
        let mut by_ns: std::collections::BTreeMap<String, Vec<(i64, String, String)>> = Default::default();
        for (id, name, cid, ns) in rows { by_ns.entry(ns).or_default().push((id, name, cid)); }
        let mut out = Vec::new();
        for (ns, group) in by_ns {
            let mut entries: HashMap<String, Value> = HashMap::new();
            for chunk in group.chunks(50) {
                let mut u = format!("{CATALOG_URL}/{}/bulk/items?", enc(&ns));
                for (_, _, cid) in chunk { u.push_str(&format!("id={}&", enc(cid))); }
                u.push_str("country=US&locale=en&includeMainGameDetails=true");
                match self.api_get(&u, 25) {
                    Ok(r) if r.status == 200 => { if let Some(o) = serde_json::from_str::<Value>(&r.body).ok().and_then(|v| v.as_object().cloned()) { entries.extend(o); } }
                    Ok(r) => log(&format!("Epic scan_junk catalog fetch [{ns}]: HTTP {}", r.status)),
                    Err(e) => log(&format!("Epic scan_junk catalog fetch [{ns}]: {}", e.text())),
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            for (appid, name, cid) in group {
                let Some(e) = entries.get(&cid).filter(|e| !e.is_null()) else { continue };
                let title = sv(e, "title").filter(|t| !t.is_empty()).unwrap_or(&name).to_string();
                if is_dlc_or_extra(e, &title) { out.push(super::JunkHit { appid, name, reason: junk_reason(e).to_string() }); }
            }
        }
        Ok(out)
    }
    fn installed_scan(&self) -> Option<Vec<InstalledRow>> {
        let c = rusqlite::Connection::open_with_flags(&self.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
        let mut st = c.prepare("SELECT platform_id, COALESCE(NULLIF(platform_appname, ''), platform_slug, ''), COALESCE(install_path, '') FROM games WHERE platform = 'epic_games' AND platform_id IS NOT NULL").ok()?;
        let all: Vec<(String, String, String)> = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).ok()?.flatten().collect();
        // a game Zest downloaded is installed while its folder (with the marker) is there, whatever the launcher says
        let (native, rows): (Vec<_>, Vec<_>) = all.into_iter().partition(|(_, _, p)| !p.is_empty() && std::path::Path::new(p).join(NATIVE_MARKER).is_file());
        let native: Vec<InstalledRow> = native.into_iter().map(|(id, _, p)| InstalledRow { installed: true, install_path: Some(p), platform_id: id }).collect();
        let rows: Vec<(String, String)> = rows.into_iter().map(|(id, n, _)| (id, n)).collect();
        let prefix = super::rockstar::prefix_setting(&self.config_dir, "epic_games");
        let dir = manifests_dir(prefix.as_deref());
        // no manifest folder (no launcher or no prefix): nothing is installed, so stale flags are cleared (as PlayDate)
        let installed = dir.as_deref().map(read_manifests).unwrap_or_default();
        Some(rows.into_iter().map(|(id, name)| match installed.get(name.trim()).filter(|_| !name.trim().is_empty()) {
            Some(loc) => InstalledRow { installed: true, install_path: Some(host_install_path(prefix.as_deref(), loc)), platform_id: id },
            None => InstalledRow { installed: false, install_path: Some(String::new()), platform_id: id },
        }).chain(native).collect())
    }

    fn sync(&self, _cx: &SourceCtx, sink: &mut dyn FnMut(Vec<GameRecord>), cancel: &Cancel) -> Result<usize, String> {
        if !self.connected() { return Err("Not connected".into()); }
        crate::net::set_activity("Epic Games: reading your library");
        let r = self.api_get(ASSETS_URL, 20).map_err(EpicErr::text)?;
        let assets = match serde_json::from_str::<Value>(&r.body).ok().and_then(|v| v.as_array().cloned()).filter(|_| r.status == 200) { Some(a) => a, None => return Err(format!("Failed to fetch Epic library (HTTP {})", r.status)) };
        let (existing, blacklisted) = self.ids();
        let plan = plan_sync(&assets, &existing, &blacklisted);
        let total: usize = plan.best.len();
        let mut sent = 0usize;
        // Games already in the library are listed too (a bare record: the importer only refreshes what a record carries), so the sync says how many Epic has, as the other sources do.
        let names = self.known_names(); let mut listed: HashSet<&str> = HashSet::new();
        let known: Vec<GameRecord> = assets.iter().filter(|a| sv(a, "namespace") != Some("ue") && !sv(a, "appName").unwrap_or("").is_empty()).filter_map(|a| sv(a, "catalogItemId")).filter(|c| existing.contains(*c) && listed.insert(c))
            .filter_map(|c| names.get(c).map(|n| GameRecord { platform_id: c.to_string(), name: n.clone(), ..Default::default() })).collect();
        sent += known.len(); if !known.is_empty() { sink(known); }
        log(&format!("Epic sync: {} assets, {} already in the library, {total} new games to process", assets.len(), sent));
        if total == 0 { crate::net::set_activity(""); return Ok(sent); }
        let (ns_dates, cid_dates) = self.entitlement_dates();
        let mut done = 0usize;
        let mut seen: HashSet<String> = HashSet::new();
        let mut store_cache: HashMap<(String, String), StoreData> = HashMap::new();
        for (ns, items) in &plan.by_ns {
            let cids: Vec<&str> = items.iter().map(|(c, _)| c.as_str()).collect();
            for chunk in cids.chunks(50) {
                if cancel.is_set() { crate::net::set_activity(""); return Ok(sent); }
                crate::net::set_activity(&format!("Epic Games: reading catalog ({}/{total})", done.min(total)));
                let catalog: Value = match self.api_get(&Self::catalog_url(ns, chunk, true), 20) {
                    Ok(r) if r.status == 200 => serde_json::from_str(&r.body).unwrap_or(Value::Null),
                    Ok(r) => { log(&format!("Epic catalog batch: HTTP {}", r.status)); Value::Null }
                    Err(EpicErr::Auth(m)) => return Err(m),
                    Err(EpicErr::Other(m)) => { log(&format!("Epic catalog batch: {m}")); Value::Null }
                };
                let mut batch: Vec<GameRecord> = vec![];
                for cid in chunk {
                    if !seen.insert(cid.to_string()) { continue; }
                    done += 1;
                    let entry = catalog.get(*cid).cloned().filter(|e| e.is_object()).unwrap_or_else(|| json!({}));
                    let appname = plan.best.get(*cid).cloned().unwrap_or_default();
                    let name = sv(&entry, "title").filter(|t| !t.is_empty()).map(String::from).unwrap_or_else(|| appname.clone());
                    if is_dlc_or_extra(&entry, &name) { log(&format!("Epic sync: skipping {name:?} (DLC / digital extra / non-game app)")); continue; }
                    let key = (ns.clone(), name.clone());
                    if !store_cache.contains_key(&key) { let d = self.store_data(ns, Some(&name)); store_cache.insert(key.clone(), d); }
                    let store = &store_cache[&key];
                    let meta = extract_metadata(&entry);
                    let catalog_desc = sv(&entry, "description").map(|d| d.trim().to_string()).filter(|d| !d.is_empty() && d != &name);
                    batch.push(GameRecord {
                        platform_id: cid.to_string(), name, slug: store.slug.clone().or(meta.slug.clone()), appname: Some(appname).filter(|a| !a.is_empty()), namespace: Some(ns.clone()),
                        date_added: cid_dates.get(*cid).or_else(|| ns_dates.get(ns)).copied(), release_date: store.release,
                        developers: meta.developers, publishers: meta.publishers, genres: meta.genres, tags: store.tags.clone(),
                        // the catalog's own short description when the store gave none (the store refused, or the game is not on it)
                        description: store.description.clone().or(catalog_desc), ..Default::default()
                    });
                }
                self.disambiguate(&mut batch);
                sent += batch.len(); if !batch.is_empty() { sink(batch); }
                std::thread::sleep(Duration::from_millis(if cfg!(test) { 0 } else { 300 }));
            }
        }
        crate::net::set_activity("");
        Ok(sent)
    }

    /// `scrape_single`: catalog entry, store tags and slug, release date (only if earlier), ratings. Art is core's job.
    fn rescrape(&self, cx: &SourceCtx, g: &GameRef) -> Fetch<Option<Update>> {
        if !self.connected() { log("Epic rescrape: not connected"); return Ok(None); }
        let (ns, release) = self.game_row(g.appid);
        if ns.is_empty() { return Ok(None); }
        let Some(entry) = self.catalog_entry(&ns, &g.platform_id)? else { return Ok(None) };
        let mut out: Update = vec![("meta_fetched", Sql::Text(cx.today.clone()))];
        out.extend(merge_store(&extract_metadata(&entry), &self.store_data(&ns, Some(&g.name)), release));
        out.extend(self.ratings(&ns));
        Ok(Some(out))
    }
    fn description(&self, _cx: &SourceCtx, g: &GameRef) -> Option<String> {
        let (ns, _) = self.game_row(g.appid);
        if ns.is_empty() { return None; }
        // the store's description, else the catalog's own (the store sits behind a browser check that refuses Zest at times)
        self.store_data(&ns, Some(&g.name)).description.or_else(|| {
            self.catalog_item(&ns, &g.platform_id).and_then(|e| sv(&e, "description").map(|d| d.trim().to_string())).filter(|d| !d.is_empty() && d != &g.name)
        })
    }
}

/// `state.json`: the one-time catch-up has been queued.
const CAUGHT_UP_KEY: &str = "epic_details_checked";

/// Epic games of a library that lack something the store would have filled in.
fn lacking(db: &std::path::Path) -> Vec<i64> {
    let Ok(c) = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else { return vec![] };
    let blank = |c: &str| format!("COALESCE({c}, '') IN ('', 0, '0')");
    let sql = format!("SELECT appid FROM games WHERE platform = 'epic_games' AND COALESCE(platform_ns, '') <> '' AND ({} OR {} OR {} OR {} OR (review_percentage IS NULL AND COALESCE(review_score, '') = '')) ORDER BY appid",
        blank("tags"), blank("platform_slug"), blank("release_date"), blank("short_description"));
    let Ok(mut q) = c.prepare(&sql) else { return vec![] };
    let Ok(rows) = q.query_map([], |r| r.get::<_, i64>(0)) else { return vec![] };
    rows.filter_map(|r| r.ok()).collect()
}

/// Once per data folder: Epic's store refused Zest for a while, so games synced then lack details. They get a queued job, which the start resumes.
pub fn queue_catch_up_once(root: &std::path::Path) {
    let state = root.join("state.json");
    let Some(mut v) = std::fs::read_to_string(&state).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).filter(|v| v.is_object()) else { return };
    if v[CAUGHT_UP_KEY].as_bool() == Some(true) { return; }
    for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let db = e.path();
        if !db.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("games_") && n.ends_with(".db")) { continue; }
        let games = lacking(&db);
        if games.is_empty() { continue; }
        log(&format!("Epic details: {} game(s) lack something from the store, queued", games.len()));
        crate::pending_jobs::add(&db, "epic_details", "Epic details", None, &games);
    }
    v[CAUGHT_UP_KEY] = Value::Bool(true);
    let _ = crate::account::write_json(&state, &v);
}

/// The catch-up job: one game at a time with `gap` between them. A game the store has nothing for counts as done. The first request the store does
/// not answer ends the job as aborted, so what is left is tried again at the next start.
pub fn catch_up(http: Arc<dyn Http>, config_dir: PathBuf, db: PathBuf, appids: Vec<i64>, gap: Duration, cancel: Cancel, on_event: Arc<dyn Fn(crate::jobs::Event) + Send + Sync>) -> crate::jobs::Counts {
    let source = EpicSource::new(http, config_dir, db.clone());
    let total = appids.len();
    let mut c = crate::jobs::Counts::default();
    let mut filled = 0;
    for appid in appids {
        if cancel.is_set() { break; }
        let Ok(conn) = rusqlite::Connection::open(&db) else { c.aborted = true; break };
        let _ = conn.busy_timeout(Duration::from_secs(10));
        match source.fill_blanks(&conn, appid) {
            Ok(got) => { filled += got as usize; c.done += 1; on_event(crate::jobs::Event::Done { appid, total }); }
            Err(_) => { c.aborted = true; break; }
        }
        let end = Instant::now() + gap;
        while !cancel.is_set() && Instant::now() < end { std::thread::sleep(Duration::from_millis(50)); }
    }
    c.cancelled = cancel.is_set();
    log(&format!("Epic details: looked at {} of {total}, filled something in {filled}{}", c.done, if c.aborted { "; the store did not answer, the rest waits for the next start" } else { "" }));
    c
}

#[cfg(test)]
mod behaviour {
    use super::*;
    use crate::net::{NetError, Response};

    /// A fake Epic: token endpoint, launcher assets, catalog, entitlements and store GraphQL. Records what was asked.
    struct Site { token_ok: bool, refresh_ok: bool, assets_status: u16, gql_status: u16, token_posts: Mutex<Vec<String>>, asked: Mutex<Vec<String>> }
    fn site() -> Site { Site { token_ok: true, refresh_ok: true, assets_status: 200, gql_status: 200, token_posts: Mutex::new(vec![]), asked: Mutex::new(vec![]) } }
    fn r(s: u16, b: Value) -> Result<Response, NetError> { Ok(Response { status: s, retry_after: None, body: b.to_string() }) }
    fn q_vars_ns(q: &Value) -> String { q["variables"]["namespace"].as_str().unwrap_or("").to_string() }
    fn offer() -> Value { json!({"title": "Game One", "namespace": "ns1", "offerType": "BASE_GAME", "description": "Blurb", "tags": [{"id": "t1"}], "pcReleaseDate": "2020-01-02T00:00:00Z",
        "catalogNs": {"mappings": [{"pageType": "productHome", "pageSlug": "game-one-ab12/home"}]}}) }
    impl Http for Site {
        fn get_bytes(&self, u: &str, _h: &[(&str, &str)], _t: Duration) -> Result<(u16, Vec<u8>), NetError> {
            self.asked.lock().unwrap().push(u.to_string());
            let (m, chunks) = cdn();
            if u == "https://cdn.test/Builds/x/default/Real1.manifest?t=1" { return Ok((200, m.clone())); }
            Ok(chunks.get(u.trim_start_matches("https://cdn.test/Builds/x/default/")).map(|b| (200, b.clone())).unwrap_or((404, vec![])))
        }
        fn post(&self, u: &str, h: &[(&str, &str)], body: &str, _t: Duration) -> Result<Response, NetError> {
            if u == TOKEN_URL {
                assert!(h.iter().any(|(k, v)| *k == "Authorization" && *v == BASIC));
                self.token_posts.lock().unwrap().push(body.to_string());
                let ok = if body.contains("authorization_code") { self.token_ok && body.contains("code=GOODCODE") } else { self.refresh_ok && body.contains("refresh_token=RT1") };
                return if ok { r(200, json!({"access_token": "AT2", "refresh_token": "RT2", "expires_in": 7200, "account_id": "acc", "displayName": "Rob"})) } else { r(400, json!({"errorMessage": "bad grant"})) };
            }
            let q0: Value = serde_json::from_str(body).unwrap(); let q = q0["query"].as_str().unwrap();
            self.asked.lock().unwrap().push(format!("gql:{}", q.split_whitespace().nth(1).unwrap_or("")));
            if self.gql_status != 200 { return Ok(Response { status: self.gql_status, retry_after: None, body: "<html>cf_challenge</html>".into() }); }
            if q.contains("catalogTags") { return r(200, json!({"data": {"Catalog": {"tags": {"elements": [{"id": "t1", "name": "Co-op"}]}}}})); }
            if q.contains("getProductResult") { return r(200, json!({"data": {"RatingsPolls": {"getProductResult": {"averageRating": 4.5, "pollResult": [{"total": 100}]}}}})); }
            let ns = q_vars_ns(&q0);
            let mut o = offer(); if ns == "nsB" { o["title"] = json!("Game One - Aiko's Choice"); o["namespace"] = json!("nsB"); }
            r(200, json!({"data": {"Catalog": {"searchStore": {"elements": [o]}}}}))
        }
        fn get(&self, u: &str, h: &[(&str, &str)], _t: Duration) -> Result<Response, NetError> {
            self.asked.lock().unwrap().push(u.to_string());
            assert!(h.iter().any(|(k, v)| *k == "Authorization" && *v == "Bearer AT2"), "api calls carry the refreshed access token: {u}");
            if u.starts_with(ASSETS_URL.split('?').next().unwrap()) {
                if self.assets_status != 200 { return r(self.assets_status, json!({})); }
                return r(200, json!([
                    {"namespace": "ns1", "catalogItemId": "c1", "appName": "Entitle1", "buildVersion": ""}, {"namespace": "ns1", "catalogItemId": "c1", "appName": "Real1", "buildVersion": "1.0"},
                    {"namespace": "ns2", "catalogItemId": "c2", "appName": "Ost", "buildVersion": "1"}, {"namespace": "ue", "catalogItemId": "cu", "appName": "UE", "buildVersion": "1"},
                    {"namespace": "ns3", "catalogItemId": "c3", "appName": "Known", "buildVersion": "1"}, {"namespace": "ns4", "catalogItemId": "c4", "appName": "Removed", "buildVersion": "1"}]));
            }
            if u.starts_with(super::super::epic_install::ASSETS_V2) {
                let (m, _) = cdn();
                return r(200, json!({"elements": [{"appName": "Real1", "buildVersion": "1.0-CL-1", "hash": super::super::epic_install::hex(ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, m).as_ref()),
                    "manifests": [{"uri": "https://cdn.test/Builds/x/default/Real1.manifest", "queryParams": [{"name": "t", "value": "1"}]}]}]}));
            }
            if u == EXCHANGE_URL { return r(200, json!({"code": "EX1", "expiresInSeconds": 300})); }
            if u.contains("/entitlements") { return r(200, json!([{"namespace": "ns1", "catalogItemId": "x", "grantDate": "2021-03-04T05:06:07Z"}])); }
            if u.contains("/ns1/bulk/items") { return r(200, json!({"c1": {"title": "Game One", "description": "Catalog blurb", "urlSlug": "game-one/home", "customAttributes": {"developerName": {"value": "Dev"}, "genres": {"value": "Action,RPG"}}}})); }
            if u.contains("/ns2/bulk/items") { return r(200, json!({"c2": {"title": "Game Two Soundtrack", "categories": [{"path": "digitalextras"}]}})); }
            r(404, json!({}))
        }
    }
    /// The fake CDN: one game's manifest and its chunks (built by the manifest tests' writer).
    fn cdn() -> &'static (Vec<u8>, HashMap<String, Vec<u8>>) {
        static C: std::sync::OnceLock<(Vec<u8>, HashMap<String, Vec<u8>>)> = std::sync::OnceLock::new();
        C.get_or_init(|| super::super::epic_install::tests::build(&[("Bin/Game.exe", b"MZ game", 0), ("Data/a.pak", &[7u8; 3000], 0)], 1024, true, &[]))
    }
    fn setup(tag: &str, site: Site, tokens: bool) -> (EpicSource, Arc<Site>, PathBuf) {
        let d = std::env::temp_dir().join(format!("zest_epic_{tag}_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("config.json"), "{}").unwrap();
        if tokens { for (k, v) in [("access_token", "AT1"), ("refresh_token", "RT1"), ("account_id", "acc"), ("display_name", "Rob")] { crate::account::plugin_secret_set(&d, "epic_games", k, Some(v)).unwrap(); } }
        let db = d.join("games_1.db");
        rusqlite::Connection::open(&db).unwrap().execute_batch("CREATE TABLE games (appid INTEGER PRIMARY KEY, name TEXT, platform TEXT, platform_id TEXT, platform_slug TEXT, platform_ns TEXT, release_date INTEGER, platform_appname TEXT, install_path TEXT); CREATE TABLE blacklist (appid INTEGER, platform_id TEXT, platform TEXT);").unwrap();
        let s = Arc::new(site); (EpicSource::new(s.clone(), d.clone(), db), s, d)
    }
    fn cx(d: &PathBuf, s: Arc<Site>) -> SourceCtx { let h: Arc<dyn Http> = s; SourceCtx { http: h.clone(), steam: Arc::new(crate::steamclient::Steam::new(h, None, 10.0)), root: d.clone(), db: d.join("games_1.db"), today: "2026-11-01".into(), appinfo: Arc::new(|_| Default::default()), account_id: None } }
    fn config_text(d: &PathBuf) -> String { std::fs::read_to_string(d.join("config.json")).unwrap() }

    /// Epic with one game and its DLC; each app's build is what `builds` holds now: (app, version, files).
    struct Shop { builds: Mutex<Vec<(&'static str, &'static str, Vec<(&'static str, &'static [u8], u8)>)>>, stop_at: Mutex<Option<(&'static str, Cancel)>> }
    impl Shop {
        fn set(&self, app: &'static str, v: &'static str, files: &[(&'static str, &'static [u8])]) { let mut b = self.builds.lock().unwrap(); b.retain(|x| x.0 != app); b.push((app, v, files.iter().map(|(n, d)| (*n, *d, 0)).collect())); }
        fn built(&self, app: &str) -> Option<(&'static str, Vec<u8>, HashMap<String, Vec<u8>>)> { self.builds.lock().unwrap().iter().find(|b| b.0 == app).map(|b| { let (m, c) = super::super::epic_install::tests::build(&b.2, 1024, true, &[]); (b.1, m, c) }) }
    }
    impl Http for Shop {
        fn post(&self, _u: &str, _h: &[(&str, &str)], _b: &str, _t: Duration) -> Result<Response, NetError> { r(200, json!({"access_token": "AT2", "refresh_token": "RT2", "expires_in": 7200})) }
        fn get_bytes(&self, u: &str, _h: &[(&str, &str)], _t: Duration) -> Result<(u16, Vec<u8>), NetError> {
            let (app, rest) = u.trim_start_matches("https://cdn.test/").split_once('/').unwrap(); let (_, m, c) = self.built(app).unwrap();
            if rest == "m.manifest" { return Ok((200, m)); }
            if let Some((a, cancel)) = &*self.stop_at.lock().unwrap() { if *a == app { cancel.cancel(); } }
            Ok(c.get(rest).map_or((404, vec![]), |b| (200, b.clone())))
        }
        fn get(&self, u: &str, _h: &[(&str, &str)], _t: Duration) -> Result<Response, NetError> {
            // the same list for every platform: a Mac asks for its own builds first
            if u.replace("/Mac?", "/Windows?") == ASSETS_URL { return r(200, json!([("G", "g"), ("D1", "d1"), ("D2", "d2"), ("D3", "d3"), ("O", "o")].iter().map(|(app, c)| json!({"namespace": "ns", "catalogItemId": c, "appName": app, "buildVersion": self.built(app).map_or("", |b| b.0)})).chain([json!({"namespace": "ns", "catalogItemId": "d1", "appName": "D1Entitlement", "buildVersion": ""})]).collect::<Vec<_>>())); }
            if u.contains("/bulk/items") { let m = |t: &str, g: &str| json!({"title": t, "mainGameItem": {"id": g}}); return r(200, json!({"d1": m("Maps", "g"), "d2": {"title": "Hats", "mainGameItemList": [{"id": "g"}]}, "d3": m("Unlock", "g"), "o": m("Other game's", "z")})); }
            if u.starts_with(super::super::epic_install::ASSETS_V2) {
                let app = u.split("/app/").nth(1).unwrap().split('/').next().unwrap(); let (v, m, _) = self.built(app).unwrap();
                return r(200, json!({"elements": [{"buildVersion": v, "hash": super::super::epic_install::hex(ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &m).as_ref()), "manifests": [{"uri": format!("https://cdn.test/{app}/m.manifest")}]}]}));
            }
            r(404, json!({}))
        }
    }
    #[test] fn dlc_is_installed_with_the_game_added_later_and_survives_updates() {
        let (_, site, d) = setup("dlc", site(), true);
        let shop = Arc::new(Shop { builds: Default::default(), stop_at: Default::default() });
        shop.set("G", "1", &[("game.exe", b"MZ"), ("Data/common.txt", b"game's"), ("Data/gone.txt", b"x")]); shop.set("D1", "1", &[("Data/map.txt", b"map"), ("Data/common.txt", b"maps'")]); shop.set("D2", "1", &[("Hats/hat.txt", b"hat"), ("Hats/old.txt", b"old")]); shop.set("D3", "1", &[]); shop.set("O", "1", &[("o", b"o")]);
        let s = EpicSource::new(shop.clone(), d.clone(), d.join("games_1.db")); let cx = cx(&d, site);
        crate::installdir::set_plugin_flag(&d, "epic_games", "native_install", true).unwrap(); crate::installdir::set_games_dir(&d, "epic_games", &d.join("Games").to_string_lossy()).unwrap();
        rusqlite::Connection::open(d.join("games_1.db")).unwrap().execute("INSERT INTO games (appid, name, platform, platform_id, platform_ns, platform_appname) VALUES (-77, 'Game', 'epic_games', 'g', 'ns', 'G')", []).unwrap();
        let mut g = GameRef { appid: -77, name: "Game".into(), platform_id: "g".into(), ..Default::default() };
        let offers = |g: &GameRef| s.dlc_offers(g).unwrap().into_iter().map(|o| (o.name, o.installed)).collect::<Vec<_>>();
        assert!(s.has_dlc(&g)); assert_eq!(offers(&g), [("Hats".to_string(), false), ("Maps".to_string(), false)], "no unlock without files, no other game's");
        let run = |g: &GameRef, c: &Cancel| s.install(&cx, g, &mut |_, _, _| {}, c);
        crate::sources::set_dlc_choice(-77, vec!["d1".into()]);
        let i = run(&g, &Cancel::new()).unwrap(); let dir = PathBuf::from(&i.install_path); let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
        assert_eq!((i.note, read("Data/map.txt").as_str(), read("Data/common.txt").as_str()), (None, "map", "maps'"), "the DLC goes over the game");
        g.installed = true; g.install_path = Some(i.install_path);
        // cancelled while adding: nothing of it stays, the rest does
        let c = Cancel::new(); *shop.stop_at.lock().unwrap() = Some(("D2", c.clone())); crate::sources::set_dlc_choice(-77, vec!["d2".into()]);
        assert!(run(&g, &c).unwrap_err().contains("cancelled")); assert!(!dir.join("Hats").exists() && read("Data/map.txt") == "map");
        *shop.stop_at.lock().unwrap() = None; crate::sources::set_dlc_choice(-77, vec!["d2".into()]);
        assert_eq!(run(&g, &Cancel::new()).unwrap().note.as_deref(), Some("Added 1 DLC to Game")); assert_eq!(offers(&g), [("Hats".to_string(), true), ("Maps".to_string(), true)]);
        assert_eq!(s.update_available(&g).unwrap(), None);
        // a newer DLC alone is an update too, and takes along what the DLC dropped
        shop.set("D2", "2", &[("Hats/hat.txt", b"new hat")]);
        let u = s.update_available(&g).unwrap().unwrap(); assert_eq!((u.from.as_str(), u.to.as_str()), ("1", "2 of Hats"));
        assert!(run(&g, &Cancel::new()).unwrap().note.unwrap().contains("Updated the DLC")); assert!(read("Hats/hat.txt") == "new hat" && !dir.join("Hats/old.txt").exists());
        assert_eq!(s.update_available(&g).unwrap(), None);
        // the game drops a file the DLC has: it stays, and the DLC's version of a shared file is back on top
        shop.set("G", "2", &[("game.exe", b"MZ2")]); assert!(s.update_available(&g).unwrap().is_some()); run(&g, &Cancel::new()).unwrap();
        assert_eq!((read("game.exe").as_str(), read("Data/common.txt").as_str(), read("Data/map.txt").as_str(), read("Hats/hat.txt").as_str(), dir.join("Data/gone.txt").exists()), ("MZ2", "maps'", "map", "new hat", false));
        shop.set("G", "3", &[("game.exe", b"MZ3"), ("Data/common.txt", b"newer")]); run(&g, &Cancel::new()).unwrap(); assert_eq!(read("Data/common.txt"), "maps'");
        assert_eq!(Dlc::read(&EpicSource::native_marker(&g).unwrap().1).len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }
    /// Against a real account, with the sign-in as it is (never renewed: that would sign the real app out). `ZEST_REAL_DIR` = a copy of the data folder in the temp folder. Lists the DLC of every game
    /// that has some and says which files it shares with the game. `ZEST_EPIC_NAME` + `ZEST_EPIC_DLC` (words split by |) + `ZEST_EPIC_GAMES` = also installs that game with that DLC there.
    #[test] #[ignore] fn real_epic_dlc() {
        use super::super::epic_install as ei;
        let dir = PathBuf::from(std::env::var("ZEST_REAL_DIR").expect("ZEST_REAL_DIR")); assert!(dir.starts_with(std::env::temp_dir()), "only on a copy in the temp folder");
        let real = crate::secrets::platform_vault().and_then(|v| v.get("plugin/epic_games")).expect("an Epic sign-in in the keyring");
        let mem: Arc<dyn crate::secrets::Vault> = Arc::new(crate::secrets::MemVault::default()); mem.put("plugin/epic_games", &real); crate::secrets::install(mem);
        crate::net::set_logger(|m| println!("{m}"));
        let db = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("games_") && n.ends_with(".db"))).expect("a games_*.db");
        let http: Arc<dyn Http> = Arc::new(crate::net::UreqHttp::new());
        let s = EpicSource::new(http.clone(), dir.clone(), db.clone());
        *s.token.lock().unwrap() = Some((s.secret("access_token").unwrap(), Instant::now() + Duration::from_secs(3600)));
        let c = rusqlite::Connection::open(&db).unwrap();
        let mut q = c.prepare("SELECT appid, name, platform_id FROM games WHERE platform='epic_games'").unwrap();
        let games: Vec<GameRef> = q.query_map([], |r| Ok(GameRef { appid: r.get(0)?, name: r.get(1)?, platform_id: r.get(2)?, ..Default::default() })).unwrap().flatten().collect();
        if let Ok(name) = std::env::var("ZEST_EPIC_NAME") {
            let g = games.iter().find(|g| g.name.contains(&name)).unwrap(); let into = PathBuf::from(std::env::var("ZEST_EPIC_GAMES").unwrap()); std::fs::create_dir_all(&into).unwrap();
            crate::installdir::set_plugin_flag(&dir, "epic_games", "native_install", true).unwrap(); crate::installdir::set_games_dir(&dir, "epic_games", &into.to_string_lossy()).unwrap();
            let t = Instant::now(); let l = s.dlc_offers(g).unwrap(); println!("{l:?} in {} ms", t.elapsed().as_millis());
            let want = std::env::var("ZEST_EPIC_DLC").unwrap(); crate::sources::set_dlc_choice(g.appid, l.iter().filter(|d| want.split('|').any(|w| d.name.contains(w))).map(|d| d.key.clone()).collect());
            let i = s.install(&SourceCtx { http: http.clone(), steam: Arc::new(crate::steamclient::Steam::new(http, None, 10.0)), root: dir.clone(), db: db.clone(), today: String::new(), appinfo: Arc::new(|_| Default::default()), account_id: None }, g, &mut |_, _, _| {}, &Cancel::new()).unwrap();
            println!("{i:?} in {} s", t.elapsed().as_secs()); return;
        }
        let assets = s.assets("Windows").unwrap(); let many = |ns: &str| assets.iter().filter(|a| sv(a, "namespace") == Some(ns)).count() > 1;
        for g in &games {
            let Ok((ns, cid, app)) = s.ids_of(g) else { continue }; if !many(&ns) { continue; }
            let (p, l) = s.owned_dlc(&ns, &cid, None).unwrap(); if l.is_empty() { continue; }
            let get = |cid: &str, app: &str| s.native_build(p, &ns, cid, app).and_then(|b| ei::fetch_manifest(&b, &|u: &str| s.cdn_get(u))).map(|x| x.0);
            let Ok(gm) = get(&cid, &app) else { println!("{}: no build", g.name); continue };
            println!("{} ({:.1} GB)", g.name, gm.download_size() as f64 / 1e9);
            for d in &l { match get(&d.cid, &d.app) { Ok(m) => { let names: Vec<String> = m.files.iter().map(|f| f.filename.clone()).collect(); let own = ei::not_in(names.clone(), &[&gm]).len(); println!("   {} | {:.1} MB | {} files, {} shared with the game | e.g. {:?}", d.name, m.download_size() as f64 / 1e6, names.len(), names.len() - own, names.first()) } Err(e) => println!("   {} | {e}", d.name) } }
        }
    }
    #[test] fn signing_in_exchanges_the_pasted_code_and_never_stores_it() {
        let (s, site, d) = setup("signin", site(), false);
        assert_eq!(s.auth_status().unwrap(), AuthStatus { connected: false, username: None });
        let st = s.auth_complete(r#"{"authorizationCode":"GOODCODE","redirectUrl":"x"}"#).unwrap();
        assert_eq!(st, AuthStatus { connected: true, username: Some("Rob".into()) });
        let cfg = config_text(&d);
        assert!(cfg.contains("AT2") && cfg.contains("RT2") && cfg.contains("acc") && cfg.contains("Rob") && !cfg.contains("GOODCODE"));
        assert_eq!(site.token_posts.lock().unwrap().len(), 1);
        s.auth_disconnect().unwrap();
        assert!(!config_text(&d).contains("RT2")); assert_eq!(s.auth_status().unwrap().connected, false);
    }
    #[test] fn a_rejected_code_saves_nothing_and_says_why() {
        let (s, _, d) = setup("reject", Site { token_ok: false, ..site() }, false);
        let e = s.auth_complete("GOODCODE").unwrap_err(); assert!(e.contains("HTTP 400") && e.contains("bad grant"), "{e}");
        assert!(!config_text(&d).contains("access_token"));
        assert!(s.auth_complete("   ").unwrap_err().contains("authorization code"));
    }
    #[test] fn the_rotating_refresh_token_is_saved_and_the_access_token_reused() {
        let (s, site, d) = setup("rotate", site(), true);
        rusqlite::Connection::open(d.join("games_1.db")).unwrap().execute("INSERT INTO games (appid, name, platform, platform_id, platform_ns) VALUES (-1, 'Game One', 'epic_games', 'c1', 'ns1')", []).unwrap();
        let g = GameRef { appid: -1, name: "Game One".into(), platform_id: "c1".into(), ..Default::default() };
        let _ = (s.rescrape(&cx(&d, site.clone()), &g), s.rescrape(&cx(&d, site.clone()), &g));
        let posts = site.token_posts.lock().unwrap();
        assert_eq!(posts.len(), 1, "one refresh serves later calls"); assert!(posts[0].contains("grant_type=refresh_token") && posts[0].contains("refresh_token=RT1"));
        let cfg = config_text(&d); assert!(cfg.contains("RT2") && !cfg.contains("RT1") && cfg.contains("AT2"));
    }
    #[test] fn a_dead_refresh_token_asks_to_connect_again() {
        let (s, site, d) = setup("dead", Site { refresh_ok: false, ..site() }, true);
        let e = s.sync(&cx(&d, site.clone()), &mut |_| {}, &Cancel::new()).unwrap_err(); assert!(e.contains("expired"), "{e}");
        let (s, site, d) = setup("noconn", self::site(), false);
        assert_eq!(s.sync(&cx(&d, site), &mut |_| {}, &Cancel::new()).unwrap_err(), "Not connected");
    }
    #[test] fn sync_adds_only_new_non_dlc_games_with_dates_and_store_data() {
        let (s, site, d) = setup("sync", site(), true);
        let c = rusqlite::Connection::open(d.join("games_1.db")).unwrap();
        c.execute("INSERT INTO games (appid, name, platform, platform_id) VALUES (-1, 'Known', 'epic_games', 'c3')", []).unwrap();
        c.execute("INSERT INTO blacklist VALUES (-9, 'c4', 'epic_games')", []).unwrap();
        let mut got = vec![]; let n = s.sync(&cx(&d, site.clone()), &mut |b| got.extend(b), &Cancel::new()).unwrap();
        assert_eq!(n, 2, "the known game is counted as listed, and the one new game");
        assert_eq!(got.len(), 2, "c2 is a soundtrack, c4 was removed, `ue` is Unreal's own");
        assert_eq!((got[0].platform_id.as_str(), got[0].name.as_str(), got[0].appname.clone(), got[0].developers.clone()), ("c3", "Known", None, None), "a known game is a bare record, nothing to overwrite");
        let g = &got[1];
        assert_eq!((g.platform_id.as_str(), g.name.as_str(), g.appname.as_deref(), g.namespace.as_deref()), ("c1", "Game One", Some("Real1"), Some("ns1")), "the installable record names the launch");
        assert_eq!(g.slug.as_deref(), Some("game-one-ab12"), "the store page slug beats urlSlug");
        assert_eq!((g.developers.as_deref(), g.genres.as_deref(), g.tags.as_deref(), g.description.as_deref()), (Some("Dev"), Some("Action,RPG"), Some("Co-op"), Some("Blurb")));
        assert_eq!((g.date_added, g.release_date), (Some(1614834367), Some(1577923200)));
        let asked = site.asked.lock().unwrap();
        assert!(!asked.iter().any(|u| u.contains("ns3") || u.contains("ns4")), "no catalog calls for games already known or removed");
    }
    #[test] fn a_cancelled_sync_stops_before_the_catalog_and_a_bad_assets_answer_is_reported() {
        let (s, site, d) = setup("cancel", site(), true);
        let cancel = Cancel::new(); cancel.cancel();
        let mut got = vec![]; s.sync(&cx(&d, site.clone()), &mut |b| got.extend(b), &cancel).unwrap(); assert!(got.iter().all(|r| r.developers.is_none()), "nothing new was read");
        assert!(!site.asked.lock().unwrap().iter().any(|u| u.contains("/bulk/items")));
        let (s, site, d) = setup("assets500", Site { assets_status: 500, ..self::site() }, true);
        assert!(s.sync(&cx(&d, site), &mut |_| {}, &Cancel::new()).unwrap_err().contains("HTTP 500"));
    }
    #[test] fn the_catch_up_fills_only_blanks_runs_once_and_waits_when_refused() {
        let (_, site, d) = setup("catchup", self::site(), false);
        let db = d.join("games_1.db");
        let make = || { let c = rusqlite::Connection::open(&db).unwrap(); c.execute_batch("DROP TABLE IF EXISTS games; CREATE TABLE games (appid INTEGER PRIMARY KEY, name TEXT, platform TEXT, platform_ns TEXT, platform_slug TEXT, tags TEXT, release_date INTEGER, short_description TEXT, review_score TEXT, review_percentage INT, weighted_percentage INT, total_reviews INT);
            INSERT INTO games (appid, name, platform, platform_ns, tags) VALUES (-1, 'Game One', 'epic_games', 'ns1', 'Mine'); INSERT INTO games (appid, name, platform) VALUES (5, 'Other', 'steam');").unwrap(); c };
        let c = make();
        std::fs::write(d.join("state.json"), "{}").unwrap();
        queue_catch_up_once(&d);
        let pending = crate::pending_jobs::path_for(&db);
        assert!(std::fs::read_to_string(&pending).unwrap().contains("epic_details"));
        let _ = std::fs::remove_file(&pending); queue_catch_up_once(&d); assert!(!pending.exists(), "runs once");
        let run = |site: Arc<Site>| catch_up(site, d.clone(), db.clone(), vec![-1], Duration::ZERO, Cancel::new(), Arc::new(|_| {}));
        let counts = run(site.clone());
        assert_eq!((counts.done, counts.aborted), (1, false));
        let r: (String, String, String) = c.query_row("SELECT tags, platform_slug, short_description FROM games WHERE appid = -1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((r.0.as_str(), r.2.as_str()), ("Mine", "Blurb"), "what was there stays");
        assert!(r.1.starts_with("game-one"));
        let c = make();
        let (_, refusing, _) = setup("catchup_refused", Site { gql_status: 403, ..self::site() }, false);
        let counts = run(refusing);
        assert_eq!((counts.done, counts.aborted), (0, true));
        assert_eq!(c.query_row("SELECT COALESCE(short_description, '') FROM games WHERE appid = -1", [], |r| r.get::<_, String>(0)).unwrap(), "");
    }
    #[test] fn rescrape_reads_catalog_store_and_ratings_and_keeps_an_earlier_release_date() {
        let (s, site, d) = setup("rescrape", site(), true);
        let c = rusqlite::Connection::open(d.join("games_1.db")).unwrap();
        c.execute("INSERT INTO games (appid, name, platform, platform_id, platform_ns, release_date) VALUES (-1, 'Game One', 'epic_games', 'c1', 'ns1', 1500000000)", []).unwrap();
        let g = GameRef { appid: -1, name: "Game One".into(), platform: "epic_games".into(), platform_id: "c1".into(), ..Default::default() };
        let u = s.rescrape(&cx(&d, site.clone()), &g).unwrap().unwrap();
        let get = |k: &str| u.iter().find(|(c, _)| *c == k).map(|(_, v)| v.clone());
        assert_eq!(get("meta_fetched"), Some(Sql::Text("2026-11-01".into()))); assert_eq!(get("developers"), Some(Sql::Text("Dev".into())));
        assert_eq!(get("platform_slug"), Some(Sql::Text("game-one-ab12".into()))); assert_eq!(get("tags"), Some(Sql::Text("Co-op".into())));
        assert_eq!(get("release_date"), None, "Epic's 2020 date is later than the 2017 one the game has");
        assert_eq!((get("review_percentage"), get("review_score")), (Some(Sql::Integer(90)), Some(Sql::Text("Very Positive".into()))));
        c.execute("UPDATE games SET release_date = NULL", []).unwrap();
        assert_eq!(s.rescrape(&cx(&d, site.clone()), &g).unwrap().unwrap().iter().find(|(c, _)| *c == "release_date").map(|(_, v)| v.clone()), Some(Sql::Integer(1577923200)));
        assert_eq!(s.description(&cx(&d, site), &g).as_deref(), Some("Blurb"));
    }
    #[test] fn store_art_is_the_catalogs_tall_and_wide_key_images_first_of_each_and_nothing_when_signed_out() {
        let e = json!({"keyImages": [{"type": "Thumbnail", "url": "t"}, {"type": "DieselGameBoxTall", "url": "tall1"}, {"type": "DieselGameBox", "url": "wide"}, {"type": "DieselGameBoxTall", "url": "tall2"}, {"type": "DieselGameBox", "url": ""}]});
        assert_eq!(art_urls(&e), vec![("vertical", "tall1".to_string()), ("horizontal", "wide".to_string()), ("hero", "wide".to_string())]);
        assert!(art_urls(&json!({})).is_empty());
        let d = std::env::temp_dir().join(format!("zest_epic_storeart_unit_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap();
        let s = EpicSource::new(Arc::new(crate::net::UreqHttp::new()), d.clone(), d.join("games.db"));
        assert!(LibrarySource::art_urls(&s, &GameRef { appid: 1, platform_id: "cid".into(), ..Default::default() }).is_empty(), "no namespace on record");
        assert!(s.caps().art);
    }
    #[cfg(not(target_os = "linux"))]
    #[test] fn launch_and_links() {
        let (s, _, _) = setup("launch", site(), false);
        let g = GameRef { appname: "Real1".into(), installed: true, slug: "game-one".into(), ..Default::default() };
        assert_eq!(s.launch(&g).unwrap(), Launch { action: Action::OpenUrl("com.epicgames.launcher://apps/Real1?action=launch&silent=true".into()), record: true });
        assert!(s.launch(&GameRef::default()).is_err());
        assert_eq!(s.store_url(&g).as_deref(), Some("https://store.epicgames.com/p/game-one")); assert_eq!(s.store_url(&GameRef::default()), None);
    }
    #[cfg(target_os = "linux")]
    #[test] fn launch_goes_through_the_wine_prefix_and_the_scan_reads_the_manifests() {
        let (s, _, d) = setup("launch", site(), false);
        let g = GameRef { appname: "Real1".into(), installed: true, slug: "game-one".into(), ..Default::default() };
        assert!(s.launch(&g).unwrap_err().contains("not set up"));
        assert!(s.launch(&GameRef::default()).is_err());
        assert_eq!(s.store_url(&g).as_deref(), Some("https://store.epicgames.com/p/game-one")); assert_eq!(s.store_url(&GameRef::default()), None);
        let pfx = d.join("pfx"); let man = pfx.join("drive_c/ProgramData/Epic/EpicGamesLauncher/Data/Manifests"); std::fs::create_dir_all(&man).unwrap();
        crate::account::plugin_secret_set(&d, "epic_games", "prefix", Some(&pfx.to_string_lossy())).unwrap();
        crate::wine::TEST_RUNTIME.with(|t| *t.borrow_mut() = Some(Ok(crate::wine::Runtime::Wine { wine: "/usr/bin/wine".into() })));
        match s.launch(&g).unwrap() { Launch { action: Action::Spawn { args, env, .. }, record: true } => { assert_eq!(args, vec!["start".to_string(), "com.epicgames.launcher://apps/Real1?action=launch&silent=true".to_string()]); assert!(env.contains(&("WINEDLLOVERRIDES".into(), Some("winegstreamer=".into())))); } l => panic!("{l:?}") }
        match s.launch(&GameRef { installed: false, ..g.clone() }).unwrap() { Launch { action: Action::Spawn { args, .. }, record: false } => assert!(args[1].ends_with("?action=install")), l => panic!("{l:?}") }
        // the scan: a manifest with a matching AppName is installed, at its translated folder
        std::fs::write(man.join("A.item"), r#"{"AppName": "Real1", "InstallLocation": "C:\\Program Files\\Epic Games\\GameOne"}"#).unwrap();
        std::fs::write(man.join("junk.txt"), "x").unwrap(); std::fs::write(man.join("B.item"), "not json").unwrap();
        let c = rusqlite::Connection::open(d.join("games_1.db")).unwrap();
        let nat = d.join("native game"); std::fs::create_dir_all(&nat).unwrap(); std::fs::write(nat.join(NATIVE_MARKER), "{}").unwrap();
        c.execute_batch(&format!("DROP TABLE IF EXISTS games; CREATE TABLE games (platform TEXT, platform_id TEXT, platform_appname TEXT, platform_slug TEXT, install_path TEXT); INSERT INTO games VALUES ('epic_games','1','Real1','a',NULL),('epic_games','2','Other','b',''),('epic_games','3','','',NULL),('epic_games','4','Nat','','{}'),('epic_games','5','Gone','','/no/such/folder');", nat.to_string_lossy())).unwrap();
        let rows = s.installed_scan().unwrap();
        // a folder Zest downloaded counts whatever the launcher says; one whose folder is gone does not
        assert_eq!(rows.iter().map(|r| (r.platform_id.as_str(), r.installed)).collect::<Vec<_>>(), vec![("1", true), ("2", false), ("3", false), ("5", false), ("4", true)]);
        assert_eq!(rows[0].install_path.as_deref(), Some(&*pfx.join("drive_c/Program Files/Epic Games/GameOne").to_string_lossy()));
    }
    #[test] fn with_the_store_refusing_a_sync_still_brings_the_catalog_details_and_description() {
        let (s, site, d) = setup("sync403", Site { gql_status: 403, ..site() }, true);
        let mut got = vec![]; s.sync(&cx(&d, site.clone()), &mut |b| got.extend(b), &Cancel::new()).unwrap();
        let g = got.iter().find(|g| g.platform_id == "c1").expect("the new game");
        assert_eq!((g.developers.as_deref(), g.genres.as_deref(), g.description.as_deref(), g.tags.as_deref()), (Some("Dev"), Some("Action,RPG"), Some("Catalog blurb"), None));
    }
    #[test] fn a_store_that_refuses_is_left_alone_after_a_few_tries() {
        // Cloudflare in front of the store answers a challenge page (HTTP 403) to Zest's client (2026-11-30): a sync must not ask 650 more times
        let (s, site, _) = setup("refused", Site { gql_status: 403, ..site() }, true);
        for _ in 0..8 { assert_eq!(s.store_data("ns1", Some("Game One")), StoreData::default()); }
        let asked = site.asked.lock().unwrap().iter().filter(|a| a.starts_with("gql:")).count();
        assert_eq!(asked, STORE_REFUSALS as usize, "after {STORE_REFUSALS} refusals in a row nothing more is asked");
    }
    #[test] fn a_lost_account_id_comes_back_with_the_next_token_refresh() {
        // the tokens survived in the keyring but config.json lost the id and name (a restore, a copied folder): a launch would refuse without the id
        let (s, _, d) = setup("lostid", site(), true);
        for k in ["account_id", "display_name"] { crate::account::plugin_secret_set(&d, "epic_games", k, None).unwrap(); }
        assert_eq!(s.account(), None);
        assert_eq!(s.exchange_code().unwrap(), "EX1");
        assert_eq!(s.account(), Some(("acc".to_string(), "Rob".to_string())));
    }
    #[test] fn zest_downloads_starts_and_removes_a_game_itself() {
        let (s, site, d) = setup("native", site(), true);
        assert_eq!((s.caps().install, s.games_dir(), s.native_install_choice(), s.risk_accepted()), (false, None, Some(false), false), "off until chosen");
        crate::installdir::set_games_dir(&d, "epic_games", &d.join("Own").to_string_lossy()).unwrap();
        s.settle_native_default(); assert_eq!(s.native_install_choice(), Some(false), "nothing downloaded: still off");
        std::fs::create_dir_all(s.native_dir().join("Game")).unwrap(); std::fs::write(s.native_dir().join("Game/.zest-epic.json"), "{}").unwrap();
        s.settle_native_default(); assert_eq!(s.native_install_choice(), Some(!cfg!(windows)), "a game Zest downloaded keeps it on");
        s.accept_risk().unwrap(); assert!(s.risk_accepted());
        s.set_native_install(false).unwrap();
        assert_eq!((s.caps().install, s.games_dir(), s.native_install_choice()), (false, None, Some(false)), "a choice to leave it off is kept");
        s.set_native_install(true).unwrap();
        let games = d.join("games"); crate::installdir::set_games_dir(&d, "epic_games", &games.to_string_lossy()).unwrap();
        assert_eq!((s.caps().install, s.games_dir()), (true, Some(games.clone())));
        rusqlite::Connection::open(d.join("games_1.db")).unwrap().execute("INSERT INTO games (appid, name, platform, platform_id, platform_ns, platform_appname) VALUES (-1, 'Game One', 'epic_games', 'c1', 'ns1', 'Real1')", []).unwrap();
        let g = GameRef { appid: -1, name: "Game One".into(), platform: "epic_games".into(), platform_id: "c1".into(), appname: "Real1".into(), ..Default::default() };
        let mut says = vec![];
        let done = s.install(&cx(&d, site.clone()), &g, &mut |m, _, _| says.push(m.to_string()), &Cancel::new()).unwrap();
        let dir = games.join("Game One");
        assert_eq!((done.install_path.as_str(), done.executable.as_deref()), (dir.to_str().unwrap(), Some("Bin/Game.exe")));
        assert_eq!(std::fs::read(dir.join("Bin/Game.exe")).unwrap(), b"MZ game"); assert_eq!(std::fs::read(dir.join("Data/a.pak")).unwrap(), vec![7u8; 3000]);
        assert!(says.iter().any(|m| m.starts_with("Downloading Game One")));
        let marker: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(NATIVE_MARKER)).unwrap()).unwrap();
        assert_eq!((marker["app_name"].as_str(), marker["namespace"].as_str(), marker["launch_exe"].as_str(), marker["ownership_token"].as_bool()), (Some("Real1"), Some("ns1"), Some("Bin/Game.exe"), Some(false)));
        // launch: the manifest's program with the login code, without Epic's launcher
        let inst = GameRef { installed: true, install_path: Some(dir.to_string_lossy().into()), ..g.clone() };
        crate::wine::TEST_RUNTIME.with(|t| *t.borrow_mut() = Some(Ok(crate::wine::Runtime::Wine { wine: "/usr/bin/wine".into() })));
        let l = s.launch(&inst).unwrap(); assert!(l.record);
        let Action::Spawn { program, args, .. } = l.action else { panic!("not a spawn") };
        let all = format!("{program} {}", args.join(" ")).replace('\\', "/");   // Windows paths use backslashes
        assert!(all.contains("Bin/Game.exe") && all.contains("-AUTH_PASSWORD=EX1") && all.contains("-epicapp=Real1") && all.contains("-epicuserid=acc") && !all.contains("-epicovt"), "{all}");
        // updates: none while the installed build is the store's; a different store build is offered, with its download size, and installs in place
        assert!(s.updates_itself(&inst) && !s.updates_itself(&GameRef { installed: false, ..inst.clone() }));
        assert_eq!(s.update_available(&inst).unwrap(), None);
        let mut mk = marker.clone(); mk["build_version"] = json!("0.9"); std::fs::write(dir.join(NATIVE_MARKER), mk.to_string()).unwrap();
        let u = s.update_available(&inst).unwrap().unwrap();
        assert_eq!((u.from.as_str(), u.to.as_str(), u.bytes), ("0.9", "1.0-CL-1", 0), "same files: nothing to download");
        std::fs::write(dir.join("save.sav"), b"keep me").unwrap();
        let again = s.install(&cx(&d, site.clone()), &inst, &mut |_, _, _| {}, &Cancel::new()).unwrap();
        assert_eq!(again.install_path, dir.to_string_lossy()); assert!(again.note.unwrap().starts_with("Updated Game One"));
        assert_eq!(std::fs::read(dir.join("save.sav")).unwrap(), b"keep me"); assert!(dir.join(NATIVE_MANIFEST).is_file());
        assert_eq!(s.update_available(&inst).unwrap(), None, "the marker now names the store's build");
        // the choice turned off later: the downloaded game still starts by itself; uninstall removes its folder (inside the games folder)
        s.set_native_install(false).unwrap();
        assert!(!s.caps().install); assert!(s.launch(&inst).is_ok());
        assert_eq!(s.uninstall(&inst).unwrap(), Action::RemoveInstall { delete: true, dir: dir.to_string_lossy().to_string() });
        if !cfg!(windows) { assert!(s.uninstall(&GameRef { install_path: None, ..inst.clone() }).unwrap_err().contains("Epic Games Launcher")); }
        // a game with no ids says what to do; a cancelled install leaves nothing behind
        let bare = GameRef { appid: -9, name: "Bare".into(), ..g.clone() };
        assert!(s.install(&cx(&d, site.clone()), &bare, &mut |_, _, _| {}, &Cancel::new()).unwrap_err().contains("not in the library"));
        s.set_native_install(true).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let c = Cancel::new(); c.cancel();
        assert_eq!(s.install(&cx(&d, site.clone()), &g, &mut |_, _, _| {}, &c).unwrap_err(), "Cancelled");
        assert!(!dir.exists());
    }
    #[test] fn two_products_under_one_title_are_renamed_from_their_store_titles() {
        let (s, _, _) = setup("names", site(), true);
        let mk = |id: &str, ns: &str| GameRecord { platform_id: id.into(), name: "Game One".into(), namespace: Some(ns.into()), ..Default::default() };
        let mut same = vec![mk("1", "ns1"), mk("2", "ns1")];   // one namespace listed twice (entitlement + installable) is not a collision
        s.disambiguate(&mut same); assert_eq!((same[0].name.as_str(), same[1].name.as_str()), ("Game One", "Game One"));
        let mut two = vec![mk("1", "ns1"), mk("2", "nsB")];
        s.disambiguate(&mut two); assert_eq!((two[0].name.as_str(), two[1].name.as_str()), ("Game One", "Game One - Aiko's Choice"), "only the one whose own title differs is renamed");
    }
}

#[cfg(test)]
mod deep_scan_tests {
    use super::*;
    use crate::net::{NetError, Response};
    use std::sync::Mutex;
    /// A fake Epic: the token endpoint and the catalog's bulk lookup (one namespace); records the catalog URLs asked.
    struct Site { catalog: Value, asked: Mutex<Vec<String>> }
    impl Http for Site {
        fn get(&self, u: &str, h: &[(&str, &str)], _t: Duration) -> Result<Response, NetError> {
            assert!(h.iter().any(|(k, v)| *k == "Authorization" && v.starts_with("Bearer ")), "the bearer token is sent");
            self.asked.lock().unwrap().push(u.to_string());
            Ok(Response { status: 200, retry_after: None, body: self.catalog.to_string() })
        }
        fn post(&self, _u: &str, _h: &[(&str, &str)], _b: &str, _t: Duration) -> Result<Response, NetError> {
            Ok(Response { status: 200, retry_after: None, body: json!({"access_token": "AT", "refresh_token": "RT2", "expires_in": 7200}).to_string() })
        }
    }
    /// Reads (nothing is changed): the account's cloud saves, the save folders of games with some and of installed ones, and their achievements. ZEST_REAL_DIR = the data folder.
    #[test] #[ignore] fn real_epic_account_saves_and_achievements() {
        let dir = PathBuf::from(std::env::var("ZEST_REAL_DIR").unwrap()); let db = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().unwrap().to_string_lossy().starts_with("games_") && p.extension().is_some_and(|x| x == "db")).unwrap();
        crate::net::set_logger(|m| println!("{m}")); let s = EpicSource::new(Arc::new(crate::net::UreqHttp::new()), dir.clone(), db.clone()); let me = s.secret("account_id").expect("signed in");
        // the app's current token as it is: a renewal here would replace the one the app keeps
        let v = crate::secrets::platform_vault().expect("a keyring"); let at = crate::account::plugin_secret_in(v.as_ref(), &dir, "epic_games", "access_token").expect("a sign-in"); *s.token.lock().unwrap() = Some((at, Instant::now() + Duration::from_secs(600)));
        let r = s.api_get(&format!("https://datastorage-public-service-liveegs.live.use1a.on.epicgames.com/api/v1/access/egstore/savesync/{me}/"), 30).map_err(|e| e.text()).unwrap(); println!("list: HTTP {}, {} bytes", r.status, r.body.len());
        let v: Value = serde_json::from_str(&r.body).unwrap_or_default(); let mut apps: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for (name, f) in v["files"].as_object().into_iter().flatten() {
            let p: Vec<&str> = name.split('/').collect(); let i = p.iter().position(|x| *x == me).map_or(0, |i| i + 1);
            let mut keys: Vec<&str> = f.as_object().into_iter().flatten().map(|(k, _)| k.as_str()).collect(); keys.sort();
            apps.entry(p.get(i).unwrap_or(&"").to_string()).or_default().push(format!("{} {} {:?}", p[(i + 1).min(p.len())..].join("/"), f["lastModified"], keys));
        }
        // ZEST_OUT = a folder: every game's newest save is unpacked there
        if let Ok(out) = std::env::var("ZEST_OUT") {
            use super::super::epic_install as ei; let files = v["files"].as_object().unwrap(); let link = |n: &str| files[n]["readLink"].as_str().map(String::from);
            for app in apps.keys() {
                let pre = |n: &str| n.contains(&format!("/{app}/")) || n.starts_with(&format!("{app}/")); let Some(newest) = files.keys().filter(|n| pre(n) && n.ends_with(".manifest")).max_by_key(|n| files[*n]["lastModified"].as_str().unwrap_or("").to_string()) else { println!("{app}: no manifest"); continue };
                let (_, b) = s.http.get_bytes(&link(newest).unwrap(), &[], Duration::from_secs(30)).unwrap(); let m = match ei::parse_manifest(&b) { Ok(m) => m, Err(e) => { println!("{app}: {e}"); continue } };
                println!("{app}: {} binary {} | {} files, {} chunks | feature {} | app {} build {} exe {:?} cmd {:?} custom {:?}", newest.rsplit('/').next().unwrap(), b[0] != b'{', m.files.len(), m.chunks.len(), m.feature_level, m.app_name, m.build_version, m.launch_exe, m.launch_command, m.custom.keys().collect::<Vec<_>>());
                let root = PathBuf::from(&out).join(app); std::fs::create_dir_all(&root).unwrap(); std::fs::write(PathBuf::from(&out).join(format!("{app}.manifest")), &b).unwrap(); let base = "x:"; let http = &s.http;
                let fetch = |u: &str| -> Result<Vec<u8>, String> { let t = u.trim_start_matches("x:").trim_start_matches('/'); let n = files.keys().find(|n| pre(n) && n.ends_with(t)).ok_or(format!("no {t}"))?; http.get_bytes(&link(n).unwrap(), &[], Duration::from_secs(30)).map(|x| x.1).map_err(|e| e.to_string()) };
                println!("   {:?}", ei::download(&root, &m, base, &fetch, &|| false, &mut |_, _| {})); for f in m.files.iter().take(8) { println!("   {} {}", f.filename.replace(&me, "ME"), f.size()); }
            }
            return;
        }
        // achievement records, with and without the sign-in, on Epic's two addresses (ZEST_EPIC_NS = a game's namespace)
        if let Ok(ns) = std::env::var("ZEST_EPIC_NS") {
            let at = s.access_token().map_err(|e| e.text()).unwrap(); let auth = format!("Bearer {at}");
            let q = json!({"query": "query p($e: String!, $s: String!) { PlayerAchievement { playerAchievementGameRecordsBySandbox(epicAccountId: $e, sandboxId: $s) { records { totalUnlocked playerAchievements { playerAchievement { achievementName unlocked unlockDate } } } } } }", "variables": {"e": me, "s": ns}}).to_string();
            for u in [GRAPHQL, "https://launcher.store.epicgames.com/graphql"] { for signed in [false, true] { let mut h = GQL_HEADERS.to_vec(); if signed { h.push(("Authorization", &auth)); } match s.http.post(u, &h, &q, Duration::from_secs(20)) { Ok(r) => println!("{u} signed {signed}: HTTP {} {}", r.status, r.body.replace(&me, "ME").chars().take(500).collect::<String>()), Err(e) => println!("{u}: {e}") } } }
            return;
        }
        let c = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mut q = c.prepare("SELECT name, COALESCE(platform_ns,''), COALESCE(platform_id,''), COALESCE(NULLIF(platform_appname,''), platform_slug, ''), COALESCE(installed,0) FROM games WHERE platform = 'epic_games'").unwrap();
        let games: Vec<(String, String, String, String, i64)> = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap().flatten().collect();
        for a in apps.keys().filter(|a| !games.iter().any(|g| g.3 == **a)) { println!("not in the library: {a}, {} files", apps[a].len()); }
        for (name, ns, cid, app, inst) in &games {
            let files = apps.get(app); if files.is_none() && *inst == 0 { continue; }
            let item = s.catalog_item(ns, cid).unwrap_or_default(); let attr: Vec<String> = item["customAttributes"].as_object().into_iter().flatten().filter(|(k, _)| k.to_lowercase().contains("cloud") || k.to_lowercase().contains("save")).map(|(k, v)| format!("{k}={}", v["value"])).collect();
            println!("{name} [{app}] installed {inst}\n   folder: {attr:?}"); for f in files.into_iter().flatten().take(6) { println!("   {f}"); } if let Some(n) = files.map(|f| f.len()).filter(|n| *n > 6) { println!("   ... {n} files"); }
            let a = s.gql("query a($s: String!, $l: String!) { Achievement { productAchievementsRecordBySandbox(sandboxId: $s, locale: $l) { totalAchievements } } }", json!({"s": ns, "l": "en"}), 20).unwrap_or_default();
            let b = s.gql("query p($e: String!, $s: String!) { PlayerAchievement { playerAchievementGameRecordsBySandbox(epicAccountId: $e, sandboxId: $s) { records { totalUnlocked playerAchievements { playerAchievement { achievementName unlocked unlockDate } } } } } }", json!({"e": me, "s": ns}), 20).unwrap_or_default();
            println!("   achievements: {} ; mine: {}", a.to_string().chars().take(200).collect::<String>(), b.to_string().replace(&me, "ME").chars().take(300).collect::<String>());
        }
    }
    #[test] fn the_deep_scan_flags_untouched_dlc_and_extras_only() {
        let d = std::env::temp_dir().join(format!("zest_epic_scan_{}", std::process::id())); let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("config.json"), "{}").unwrap();
        crate::account::plugin_secret_set(&d, "epic_games", "access_token", Some("old")).unwrap(); crate::account::plugin_secret_set(&d, "epic_games", "refresh_token", Some("RT")).unwrap();
        let db = d.join("games_1.db");
        rusqlite::Connection::open(&db).unwrap().execute_batch("CREATE TABLE games (appid INTEGER, name TEXT, platform TEXT, platform_id TEXT, platform_ns TEXT, playtime_forever INTEGER, installed INTEGER, completion_status TEXT, duplicate_of TEXT, duplicate_auto INTEGER);
            INSERT INTO games VALUES (1, 'Real Game', 'epic_games', 'c1', 'ns', 0, 0, 'Never Played', NULL, 0);
            INSERT INTO games VALUES (2, 'Real Game Season Pass', 'epic_games', 'c2', 'ns', 0, 0, 'Never Played', NULL, 0);
            INSERT INTO games VALUES (3, 'Real Game Soundtrack', 'epic_games', 'c3', 'ns', 0, 0, 'Never Played', NULL, 0);
            INSERT INTO games VALUES (4, 'Played DLC', 'epic_games', 'c4', 'ns', 90, 0, 'Never Played', NULL, 0);
            INSERT INTO games VALUES (5, 'Dev Kit', 'epic_games', 'c5', 'ns', 0, 0, 'Never Played', NULL, 0);").unwrap();
        let site = Arc::new(Site { asked: Mutex::new(vec![]), catalog: json!({
            "c1": {"title": "Real Game", "categories": [{"path": "games"}, {"path": "applications"}]},
            "c2": {"title": "Real Game Season Pass", "mainGameItem": {"id": "c1"}, "categories": [{"path": "addons"}]},
            "c3": {"title": "Real Game Soundtrack", "categories": [{"path": "digitalextras"}]},
            "c4": {"title": "Played DLC", "mainGameItem": {"id": "c1"}, "categories": [{"path": "addons"}]},
            "c5": {"title": "Dev Kit", "categories": [{"path": "engines"}]}}) });
        let s = EpicSource::new(site.clone(), d.clone(), db);
        let got: Vec<(i64, String)> = s.scan_junk().unwrap().into_iter().map(|h| (h.appid, h.reason)).collect();
        assert_eq!(got, vec![(2, "DLC / add-on".to_string()), (3, "digital extra (soundtrack / artbook)".to_string()), (5, "dev kit".to_string())], "{got:?}");
        let asked = site.asked.lock().unwrap();
        assert_eq!(asked.len(), 1, "one namespace, one request: {asked:?}");
        assert!(asked[0].contains("id=c1") && asked[0].contains("includeMainGameDetails=true") && !asked[0].contains("c4"), "the played game is not asked about: {}", asked[0]);
    }
}
