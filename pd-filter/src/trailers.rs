//! A Steam or Epic game's trailers, each an HLS stream: a master playlist naming one H.264 video playlist per size and one AAC audio
//! playlist. Steam lists them in the store's `appdetails`, their pieces fragmented MP4 after an init piece. Epic names them on the game's public
//! product page, their pieces byte ranges of one MPEG-TS file. Zest downloads
//! the pieces itself and pipes them to ffmpeg, so ffmpeg needs no networking of its own.
use crate::net::Http;
use serde_json::Value;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);
/// Before an Epic trailer that its page names only by a media id: the store is asked for the address when the trailer is opened.
const EPIC_MEDIA: &str = "epic-media:";
const EPIC_MEDIA_QUERY: &str = "query($id: String!) { Media { getMediaRef(mediaRefId: $id) { outputs { url key } } } }";

#[derive(Clone, Debug, PartialEq)]
pub struct Trailer { pub name: String, pub playlist: String }

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Quality { Hd, Sd }
impl Quality {
    pub fn key(self) -> &'static str { match self { Quality::Hd => "hd", Quality::Sd => "sd" } }
    pub fn from_key(k: &str) -> Option<Quality> { match k { "hd" => Some(Quality::Hd), "sd" => Some(Quality::Sd), _ => None } }
}

/// One media piece: where it is, how long it plays, and which bytes of the file it is (start, length) when not all of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Piece { pub url: String, pub secs: f64, pub range: Option<(u64, u64)> }

/// One stream's pieces: the init piece (empty when the format has none) and then the media pieces.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track { pub init: String, pub pieces: Vec<Piece> }
impl Track {
    pub fn duration(&self) -> f64 { self.pieces.iter().map(|p| p.secs).sum() }
    /// The piece `at` seconds falls in and when that piece starts (seeking lands on a piece's start).
    pub fn piece_at(&self, at: f64) -> (usize, f64) {
        let mut start = 0.0;
        for (i, p) in self.pieces.iter().enumerate() {
            let len = p.secs;
            if at < start + len || i + 1 == self.pieces.len() { return (i, start); }
            start += len;
        }
        (0, 0.0)
    }
}

#[derive(Clone, Debug)]
pub struct Streams { pub video: Track, pub audio: Option<Track> }

/// The trailers in an `appdetails` answer, highlighted ones first as the store shows them.
pub fn parse_list(json: &str, appid: i64) -> Result<Vec<Trailer>, String> {
    let v: Value = serde_json::from_str(json).map_err(|_| "Steam's answer could not be read.".to_string())?;
    let app = &v[appid.to_string()];
    if app["success"] != Value::Bool(true) { return Err("Steam has no store page for this game.".into()); }
    let mut movies: Vec<&Value> = app["data"]["movies"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    movies.sort_by_key(|m| m["highlight"] != Value::Bool(true));
    Ok(movies.iter().filter_map(|m| {
        let playlist = m["hls_h264"].as_str()?.to_string();
        Some(Trailer { name: m["name"].as_str().unwrap_or("Trailer").trim().to_string(), playlist })
    }).collect())
}

pub fn list(http: &dyn Http, appid: i64) -> Result<Vec<Trailer>, String> {
    let r = http.get(&format!("https://store.steampowered.com/api/appdetails?appids={appid}&l=english"), &[], TIMEOUT).map_err(|e| format!("Steam could not be reached: {e}"))?;
    if r.status != 200 { return Err(format!("Steam answered HTTP {}.", r.status)); }
    parse_list(&r.body, appid)
}

/// The store a game's trailers come from, and what it knows the game by.
#[derive(Clone, Debug, PartialEq)]
pub enum Store { Steam(i64), Epic(String) }

impl Store {
    /// None for a platform Zest has no trailers for.
    pub fn of(platform: &str, appid: i64, slug: &str) -> Option<Store> {
        match platform {
            "steam" => Some(Store::Steam(appid)),
            "epic_games" => { let s = slug.trim(); (!s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')).then(|| Store::Epic(s.to_string())) }
            _ => None,
        }
    }
}

pub fn list_from(http: &dyn Http, store: &Store) -> Result<Vec<Trailer>, String> {
    match store { Store::Steam(appid) => list(http, *appid), Store::Epic(slug) => list_epic(http, slug) }
}

/// The HLS trailers on an Epic product page, in the page's order, each once. Many pages name theirs only by a media id (see `EPIC_MEDIA`).
pub fn parse_epic_page(json: &str) -> Result<Vec<Trailer>, String> {
    let v: Value = serde_json::from_str(json).map_err(|_| "Epic's answer could not be read.".to_string())?;
    let (mut out, mut seen) = (Vec::new(), std::collections::HashSet::new());
    let pages = v["pages"].as_array().into_iter().flatten();
    for item in pages.flat_map(|p| p.pointer("/data/carousel/items").and_then(|i| i.as_array()).into_iter().flatten()) {
        let video = &item["video"];
        let Some(recipes) = video["recipes"].as_str().and_then(|r| serde_json::from_str::<Value>(r).ok()) else { continue };
        let Some(list) = recipes.get("en-US").or_else(|| recipes.as_object().and_then(|o| o.values().next())).and_then(|l| l.as_array()) else { continue };
        let Some(hls) = list.iter().find(|r| r["recipe"] == "video-hls") else { continue };
        let manifest = hls["outputs"].as_array().into_iter().flatten().find(|o| o["key"] == "manifest").and_then(|o| o["url"].as_str()).filter(|u| u.starts_with("https://"));
        let by_id = || hls["mediaRefId"].as_str().filter(|i| !i.is_empty() && i.bytes().all(|c| c.is_ascii_alphanumeric())).map(|i| format!("{EPIC_MEDIA}{i}"));
        let Some(playlist) = manifest.map(str::to_string).or_else(by_id) else { continue };
        if !seen.insert(playlist.clone()) { continue; }
        let name = video["title"].as_str().map(str::trim).filter(|n| !n.is_empty()).map(str::to_string).unwrap_or_else(|| format!("Trailer {}", out.len() + 1));
        out.push(Trailer { name, playlist });
    }
    Ok(out)
}

fn list_epic(http: &dyn Http, slug: &str) -> Result<Vec<Trailer>, String> {
    let r = http.get(&format!("https://store-content-ipv4.ak.epicgames.com/api/en-US/content/products/{slug}"), &[], TIMEOUT).map_err(|e| format!("Epic could not be reached: {e}"))?;
    match r.status { 200 => parse_epic_page(&r.body), 404 => Ok(Vec::new()), s => Err(format!("Epic answered HTTP {s}.")) }
}

/// The playlist address Epic's store gives for a media id.
fn epic_media(http: &dyn Http, id: &str) -> Result<String, String> {
    let body = serde_json::json!({"query": EPIC_MEDIA_QUERY, "variables": {"id": id}}).to_string();
    let r = http.post(crate::sources::epic::GRAPHQL, crate::sources::epic::GQL_HEADERS, &body, TIMEOUT).map_err(|e| format!("Epic could not be reached: {e}"))?;
    if r.status != 200 { return Err(format!("Epic's store did not hand out this trailer (HTTP {}). Try again later.", r.status)); }
    let v: Value = serde_json::from_str(&r.body).map_err(|_| "Epic's answer could not be read.".to_string())?;
    v.pointer("/data/Media/getMediaRef/outputs").and_then(|o| o.as_array()).into_iter().flatten().find(|o| o["key"] == "manifest")
        .and_then(|o| o["url"].as_str()).filter(|u| u.starts_with("https://")).map(str::to_string).ok_or_else(|| "Epic's store has no video for this trailer.".to_string())
}

/// `reference` as seen from the playlist at `base`.
fn join(base: &str, reference: &str) -> String {
    if reference.starts_with("https://") || reference.starts_with("http://") { return reference.to_string(); }
    let path = base.split(['?', '#']).next().unwrap_or(base);
    if let Some(rest) = reference.strip_prefix('/') {
        let host_end = path.find("://").and_then(|i| path[i + 3..].find('/').map(|j| i + 3 + j)).unwrap_or(path.len());
        return format!("{}/{rest}", &path[..host_end]);
    }
    format!("{}/{reference}", path.rsplit_once('/').map_or(path, |p| p.0))
}

fn attribute<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let mut rest = line.split_once(':')?.1;
    while !rest.is_empty() {
        let (name, after) = rest.split_once('=')?;
        let (value, next) = match after.strip_prefix('"') {
            Some(q) => { let (v, n) = q.split_once('"')?; (v, n.strip_prefix(',').unwrap_or(n)) }
            None => after.split_once(',').unwrap_or((after, "")),
        };
        if name == key { return Some(value); }
        rest = next;
    }
    None
}

/// (video playlists as (height, address), the audio playlist) of a master playlist.
fn parse_master(text: &str, base: &str) -> (Vec<(u32, String)>, Option<String>) {
    let (mut videos, mut audio, mut height) = (Vec::new(), None, None);
    for line in text.lines().map(str::trim) {
        if line.starts_with("#EXT-X-MEDIA:") && attribute(line, "TYPE") == Some("AUDIO") {
            if let Some(uri) = attribute(line, "URI") { if audio.is_none() || attribute(line, "DEFAULT") == Some("YES") { audio = Some(join(base, uri)); } }
        } else if line.starts_with("#EXT-X-STREAM-INF:") {
            let size = attribute(line, "RESOLUTION").and_then(|r| r.split_once('x')).and_then(|(_, h)| h.parse::<u32>().ok());
            // a variant without a size that names only sound is not a picture to pick
            let sound_only = size.is_none() && attribute(line, "CODECS").is_some_and(|c| c.split(',').all(|c| c.trim().starts_with("mp4a")));
            height = (!sound_only).then(|| size.unwrap_or(0));
        } else if !line.is_empty() && !line.starts_with('#') {
            if let Some(h) = height.take() { videos.push((h, join(base, line))); }
        }
    }
    (videos, audio)
}

fn parse_media(text: &str, base: &str) -> Result<Track, String> {
    if text.contains("#EXT-X-KEY") { return Err("This trailer is encrypted.".into()); }
    let (mut track, mut length, mut range) = (Track::default(), None, None);
    // where a byte range without a start continues from
    let mut next = 0u64;
    for line in text.lines().map(str::trim) {
        if line.starts_with("#EXT-X-MAP:") { track.init = attribute(line, "URI").map(|u| join(base, u)).unwrap_or_default(); }
        else if let Some(l) = line.strip_prefix("#EXTINF:") { length = l.split(',').next().and_then(|v| v.parse::<f64>().ok()); }
        else if let Some(r) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let (len, start) = r.split_once('@').map_or((r, None), |(l, s)| (l, s.trim().parse::<u64>().ok()));
            range = len.trim().parse::<u64>().ok().filter(|l| *l > 0).map(|l| (start.unwrap_or(next), l));
        }
        else if !line.is_empty() && !line.starts_with('#') {
            if let Some(secs) = length.take() {
                let range = range.take();
                if let Some((start, len)) = range { next = start.saturating_add(len); }
                track.pieces.push(Piece { url: join(base, line), secs, range });
            }
        }
    }
    // fragmented MP4 needs its init piece; byte ranges of an MPEG-TS file stand alone
    let bare = track.init.is_empty() && !track.pieces.iter().all(|p| p.url.split(['?', '#']).next().unwrap_or("").ends_with(".ts"));
    if bare || track.pieces.is_empty() { return Err("This trailer is in a form Zest does not know.".into()); }
    Ok(track)
}

/// HD: the largest picture up to 1080 lines. SD: the largest up to 480. Failing that, the smallest there is.
fn pick(videos: &[(u32, String)], quality: Quality) -> Option<&str> {
    let limit = match quality { Quality::Hd => 1080, Quality::Sd => 480 };
    videos.iter().filter(|v| v.0 <= limit).max_by_key(|v| v.0).or_else(|| videos.iter().min_by_key(|v| v.0)).map(|v| v.1.as_str())
}

fn text(http: &dyn Http, url: &str) -> Result<String, String> {
    let r = http.get(url, &[], TIMEOUT).map_err(|e| format!("The trailer could not be reached: {e}"))?;
    if r.status == 200 { Ok(r.body) } else { Err(format!("The trailer answered HTTP {}.", r.status)) }
}

/// The pieces to play a trailer at `quality`.
pub fn open(http: &dyn Http, playlist: &str, quality: Quality) -> Result<Streams, String> {
    let found;
    let playlist = match playlist.strip_prefix(EPIC_MEDIA) { Some(id) => { found = epic_media(http, id)?; found.as_str() } None => playlist };
    let (videos, audio) = parse_master(&text(http, playlist)?, playlist);
    let video = pick(&videos, quality).ok_or("This trailer has no video Zest can play.")?;
    let video = parse_media(&text(http, video)?, video)?;
    let audio = match audio { Some(a) => Some(parse_media(&text(http, &a)?, &a)?), None => None };
    Ok(Streams { video, audio })
}

#[cfg(test)]
mod tests {
    use super::*;
    const MASTER: &str = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"Default\",AUTOSELECT=YES,DEFAULT=YES,URI=\"a.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=5800000,CODECS=\"avc1.640029,mp4a.40.2\",RESOLUTION=1920x1080,FRAME-RATE=30,AUDIO=\"audio\"\nv0.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=1400000,CODECS=\"avc1.640029,mp4a.40.2\",RESOLUTION=854x480,AUDIO=\"audio\"\nv2.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360\nv3.m3u8\n";

    #[test]
    fn a_master_playlist_gives_sizes_and_the_audio() {
        let base = "https://v.example/t/9/hls_264_master.m3u8?t=1";
        let (v, a) = parse_master(MASTER, base);
        assert_eq!(a.as_deref(), Some("https://v.example/t/9/a.m3u8"));
        assert_eq!(v.iter().map(|x| x.0).collect::<Vec<_>>(), [1080, 480, 360]);
        assert_eq!(pick(&v, Quality::Hd), Some("https://v.example/t/9/v0.m3u8"));
        assert_eq!(pick(&v, Quality::Sd), Some("https://v.example/t/9/v2.m3u8"));
        assert_eq!(pick(&[(720, "x".into()), (1440, "y".into())], Quality::Sd), Some("x"), "nothing small enough: the smallest");
    }

    #[test]
    fn a_media_playlist_gives_its_pieces_and_seeking_finds_one() {
        let t = parse_media("#EXTM3U\n#EXT-X-MAP:URI=\"d/init.m4s\"\n#EXTINF:3,\nd/c1.m4s\n#EXTINF:3,\nd/c2.m4s\n#EXTINF:1.5,\n/abs/c3.m4s\n#EXT-X-ENDLIST\n", "https://v.example/t/v0.m3u8").unwrap();
        assert_eq!(t.init, "https://v.example/t/d/init.m4s");
        assert_eq!(t.pieces[2].url, "https://v.example/abs/c3.m4s");
        assert_eq!(t.duration(), 7.5);
        assert_eq!((t.piece_at(0.0), t.piece_at(4.0), t.piece_at(99.0)), ((0, 0.0), (1, 3.0), (2, 6.0)));
        assert!(parse_media("#EXT-X-KEY:METHOD=AES-128\n", "x").is_err());
    }

    #[test]
    fn byte_ranges_of_a_transport_stream_follow_each_other() {
        let t = parse_media("#EXTM3U\n#EXTINF:6.0,\n#EXT-X-BYTERANGE:100@0\nv.ts\n#EXTINF:6.0,\n#EXT-X-BYTERANGE:50\nv.ts\n#EXTINF:2,\n#EXT-X-BYTERANGE:7@900\nv.ts\n", "https://m.example/a/high.m3u8").unwrap();
        assert!(t.init.is_empty());
        assert_eq!(t.pieces.iter().map(|p| p.range.unwrap()).collect::<Vec<_>>(), [(0, 100), (100, 50), (900, 7)]);
        assert_eq!(t.pieces[1].url, "https://m.example/a/v.ts");
        assert!(parse_media("#EXTINF:3,\nc1.m4s\n", "x").is_err(), "fragmented MP4 without its init piece");
        let (v, _) = parse_master("#EXT-X-STREAM-INF:BANDWIDTH=9,RESOLUTION=1280x720,CODECS=\"avc1.64001f,mp4a.40.2\"\nm.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2,CODECS=\"mp4a.40.2\"\na.m3u8\n", "https://m.example/x.m3u8");
        assert_eq!(v.len(), 1, "the sound-only variant is not a picture");
    }

    #[test]
    fn an_epic_page_gives_its_hls_trailers_once_each() {
        let direct = serde_json::json!({"en-US": [{"recipe": "video-webm", "mediaRefId": "w"}, {"recipe": "video-hls", "mediaRefId": "a", "outputs": [{"key": "manifest", "url": "https://m.example/a.m3u8"}]}]}).to_string();
        let by_id = serde_json::json!({"de-DE": [{"recipe": "video-hls", "mediaRefId": "b"}]}).to_string();
        let page = serde_json::json!({"pages": [{"data": {"carousel": {"items": [{"video": {"recipes": by_id, "title": " Launch "}}, {"image": {}}, {"video": {"recipes": direct}}]}}}, {"data": {"carousel": {"items": [{"video": {"recipes": direct}}]}}}]}).to_string();
        let l = parse_epic_page(&page).unwrap();
        assert_eq!(l.iter().map(|t| (t.name.as_str(), t.playlist.as_str())).collect::<Vec<_>>(), [("Launch", "epic-media:b"), ("Trailer 2", "https://m.example/a.m3u8")], "one known only by id is looked up when opened");
        assert_eq!(Store::of("epic_games", 1, "hades"), Some(Store::Epic("hades".into())));
        assert_eq!(Store::of("epic_games", 1, "../x"), None);
        assert_eq!(Store::of("gog", 1, "hades"), None);
    }

    #[test]
    fn the_stores_list_keeps_streamable_trailers_highlights_first() {
        let j = r#"{"620":{"success":true,"data":{"movies":[{"name":"B","hls_h264":"u2","highlight":false},{"name":"old","mp4":{}},{"name":" A ","hls_h264":"u1","highlight":true}]}}}"#;
        let l = parse_list(j, 620).unwrap();
        assert_eq!(l.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["A", "B"]);
        assert_eq!(parse_list(r#"{"620":{"success":true,"data":{}}}"#, 620).unwrap(), vec![]);
        assert!(parse_list(r#"{"620":{"success":false}}"#, 620).is_err());
    }
}
