//! Full store descriptions for the list view's details page: fetched for one game when its page is opened, kept in the library, and turned from the store's HTML into
//! plain blocks (text, lists, pictures) the app draws. Nothing from the HTML is ever run or loaded as a page.
use crate::net::Http;
use rusqlite::{params, Connection, OptionalExtension};
use scraper::{node::Node, ElementRef, Html};
use serde_json::Value;
use std::time::Duration;

/// A stored description is asked for again after this many days (stores rewrite them).
pub const FRESH_DAYS: i64 = 30;

/// What decides where a game's description comes from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Game { pub appid: i64, pub platform: String, pub platform_id: String, /// The Steam copy of a game from another store, when it is known.
    pub steam: Option<i64> }

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Span { pub text: String, pub bold: bool, pub italic: bool, pub link: Option<String> }
#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    /// `heading`: 0 for body text, else 1 (largest) to 3. `bullet`: its depth from 1 and its mark.
    Text { spans: Vec<Span>, heading: u8, bullet: Option<(u8, String)> },
    /// `size`: as the store gives it, so the page keeps the room before the picture arrives.
    /// `clip`: the looping video this is the still of.
    Image { url: String, size: Option<(u32, u32)>, link: Option<String>, clip: Option<String> },
}

fn table(c: &Connection) -> rusqlite::Result<()> { c.execute("CREATE TABLE IF NOT EXISTS descriptions (appid INTEGER PRIMARY KEY, html TEXT NOT NULL, fetched INTEGER NOT NULL)", []).map(|_| ()) }

/// The stored description and whether it is recent enough. An empty one means the store had none.
pub fn stored(c: &Connection, appid: i64, now: i64) -> Option<(String, bool)> {
    c.query_row("SELECT html, fetched FROM descriptions WHERE appid = ?1", [appid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).optional().ok().flatten()
        .map(|(h, at)| { let fresh = now - at < FRESH_DAYS * 86400; (h, fresh) })
}
pub fn store(c: &Connection, appid: i64, html: &str, now: i64) -> rusqlite::Result<()> {
    table(c)?;
    c.execute("INSERT OR REPLACE INTO descriptions (appid, html, fetched) VALUES (?1, ?2, ?3)", params![appid, html, now]).map(|_| ())
}

/// Asks the game's own store (GOG), else Steam. `Ok("")`: the store answered and has none. `Err`: no answer, worth asking again later.
pub fn fetch(http: &dyn Http, g: &Game) -> Result<String, String> {
    let get = |url: &str| -> Result<Option<Value>, String> {
        let r = http.get(url, &[], Duration::from_secs(12)).map_err(|e| e.to_string())?;
        match r.status { 200 => serde_json::from_str(&r.body).map(Some).map_err(|e| e.to_string()), 404 => Ok(None), s => Err(format!("HTTP {s}")) }
    };
    if g.platform == "gog" && !g.platform_id.is_empty() && g.platform_id.bytes().all(|b| b.is_ascii_digit()) {
        let found = get(&format!("https://api.gog.com/products/{}?expand=description", g.platform_id));
        if let Ok(Some(j)) = &found { if let Some(t) = j.pointer("/description/full").and_then(|v| v.as_str()).filter(|t| !t.trim().is_empty()) { return Ok(t.to_string()); } }
        if g.steam.is_none() { return found.map(|_| String::new()); }
    }
    let Some(id) = (if g.appid > 0 { Some(g.appid) } else { g.steam }) else { return Ok(String::new()) };
    let j = get(&format!("https://store.steampowered.com/api/appdetails?appids={id}&l=english"))?.unwrap_or(Value::Null);
    let data = crate::steamweb::appdetails_entry(&j, id).map(|e| &e["data"]);
    Ok(data.and_then(|d| ["about_the_game", "detailed_description"].iter().find_map(|k| d[*k].as_str().filter(|t| !t.trim().is_empty()))).unwrap_or("").to_string())
}

/// An address the app may open or load: https only (`//host/x` is how GOG writes it, http is upgraded).
fn web(u: &str) -> Option<String> {
    let u = u.trim();
    let u = if let Some(r) = u.strip_prefix("//") { format!("https://{r}") } else if let Some(r) = u.strip_prefix("http://") { format!("https://{r}") } else { u.to_string() };
    (u.starts_with("https://") && u.len() > 12 && !u.contains(char::is_whitespace)).then_some(u)
}

#[derive(Clone, Default)]
struct Style { bold: bool, italic: bool, link: Option<String>, heading: u8, depth: u8 }
#[derive(Default)]
struct Build { out: Vec<Block>, spans: Vec<Span>, heading: u8, bullet: Option<(u8, String)> }
impl Build {
    /// Adds text with the page's rule for spaces: any run of them is one, none at a line's start.
    fn text(&mut self, t: &str, s: &Style) {
        let mut line = String::new();
        let mut gap = self.spans.last().map_or(true, |l| l.text.ends_with([' ', '\n']));
        for c in t.chars() { if c.is_whitespace() || c == '\u{a0}' { if !gap { line.push(' '); gap = true; } } else { line.push(c); gap = false; } }
        if line.is_empty() { return; }
        self.heading = s.heading;
        match self.spans.last_mut() {
            Some(l) if l.bold == s.bold && l.italic == s.italic && l.link == s.link => l.text.push_str(&line),
            _ => self.spans.push(Span { text: line, bold: s.bold, italic: s.italic, link: s.link.clone() }),
        }
    }
    /// Ends the line being written. An empty one leaves nothing: the app spaces paragraphs itself.
    fn flush(&mut self) {
        let mut spans = std::mem::take(&mut self.spans);
        while let Some(l) = spans.last_mut() { let n = l.text.trim_end().len(); l.text.truncate(n); if n == 0 { spans.pop(); } else { break; } }
        let heading = std::mem::take(&mut self.heading);
        if spans.is_empty() { return; }
        self.out.push(Block::Text { spans, heading, bullet: self.bullet.take() });
    }
    fn walk(&mut self, e: ElementRef, s: &Style) {
        let mut number = 0;
        for ch in e.children() {
            match ch.value() {
                Node::Text(t) => self.text(t, s),
                Node::Element(el) => {
                    let Some(c) = ElementRef::wrap(ch) else { continue };
                    let mut st = s.clone();
                    let size = || Some((el.attr("width")?.parse().ok()?, el.attr("height")?.parse().ok()?)).filter(|(w, h): &(u32, u32)| *w > 0 && *h > 0);
                    match el.name() {
                        "script" | "style" | "iframe" | "noscript" => {}
                        "br" | "hr" => self.flush(),
                        "img" => if let Some(url) = el.attr("src").and_then(web) { self.flush(); self.out.push(Block::Image { url, size: size(), link: s.link.clone(), clip: None }); },
                        // a looping clip, with its still until it plays (or if it cannot)
                        "video" => {
                            let clip = el.attr("src").into_iter().chain(c.child_elements().filter(|x| x.value().name() == "source").filter_map(|x| x.value().attr("src"))).find_map(web);
                            if let Some(url) = el.attr("poster").and_then(web).or_else(|| clip.clone()) { self.flush(); self.out.push(Block::Image { url, size: size(), link: s.link.clone(), clip }); }
                        }
                        "b" | "strong" => { st.bold = true; self.walk(c, &st); }
                        "i" | "em" => { st.italic = true; self.walk(c, &st); }
                        "a" => { st.link = el.attr("href").and_then(web); self.walk(c, &st); }
                        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => { self.flush(); st.heading = match el.name() { "h1" => 1, "h2" => 2, _ => 3 }; self.walk(c, &st); self.flush(); }
                        "ul" | "ol" => { self.flush(); st.depth += 1; self.walk(c, &st); self.flush(); }
                        "li" => {
                            self.flush(); number += 1;
                            self.bullet = Some((s.depth.max(1), if e.value().name() == "ol" { format!("{number}.") } else { "\u{2022}".into() }));
                            self.walk(c, &st); self.flush(); self.bullet = None;
                        }
                        "p" | "div" | "tr" | "table" | "blockquote" | "section" | "center" => { self.flush(); self.walk(c, &st); self.flush(); }
                        _ => self.walk(c, &st),
                    }
                }
                _ => {}
            }
        }
    }
}

/// The store's HTML as blocks, in reading order.
pub fn parse(html: &str) -> Vec<Block> {
    let doc = Html::parse_fragment(html);
    let mut b = Build::default();
    b.walk(doc.root_element(), &Style::default());
    b.flush();
    b.out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{NetError, Response};
    fn plain(b: &Block) -> String { match b { Block::Text { spans, heading, bullet } => format!("{}{}{}", "#".repeat(*heading as usize), bullet.as_ref().map(|(d, m)| format!("[{d}{m}]")).unwrap_or_default(), spans.iter().map(|s| s.text.as_str()).collect::<String>()), Block::Image { url, .. } => format!("<{url}>") } }
    fn lines(h: &str) -> Vec<String> { parse(h).iter().map(plain).collect() }

    #[test] fn a_store_page_becomes_paragraphs_headings_lists_and_pictures() {
        assert_eq!(lines("In <strong>Game</strong>,  fly.<br><br>Then\n land&amp;rest.<h2 class=\"bb_tag\">Story</h2><ul><li>One<li><i>Two</i><ul><li>Deep</li></ul></ul><ol><li>A</li><li>B</li></ol>End"),
            ["In Game, fly.", "Then land&rest.", "##Story", "[1\u{2022}]One", "[1\u{2022}]Two", "[2\u{2022}]Deep", "[11.]A", "[12.]B", "End"]);
        let b = parse("<p><a href=\"//www.gog.com/x\"><img src=\"https://items.gog.com/a.png\" width=780 height=\"439\"></a></p><video poster=\"https://s/b.avif?t=1\"><source src=\"https://s/b.webm\"></video>");
        assert_eq!(b, [Block::Image { url: "https://items.gog.com/a.png".into(), size: Some((780, 439)), link: Some("https://www.gog.com/x".into()), clip: None }, Block::Image { url: "https://s/b.avif?t=1".into(), size: None, link: None, clip: Some("https://s/b.webm".into()) }]);
    }
    #[test] fn styles_and_links_are_kept_apart() {
        let Block::Text { spans, .. } = &parse("a <b>b <i>c</i></b> <a href=\"http://x.com/y\">d</a>")[0] else { panic!() };
        let got: Vec<(&str, bool, bool, Option<&str>)> = spans.iter().map(|s| (s.text.as_str(), s.bold, s.italic, s.link.as_deref())).collect();
        assert_eq!(got, [("a ", false, false, None), ("b ", true, false, None), ("c", true, true, None), (" ", false, false, None), ("d", false, false, Some("https://x.com/y"))]);
    }
    #[test] fn only_web_addresses_are_kept_and_scripts_are_dropped() {
        let b = parse("<script>bad()</script><a href=\"javascript:x()\">click</a><img src=\"file:///etc/passwd\"><a href=\"steam://run/1\">run</a>");
        assert_eq!(b.len(), 1); let Block::Text { spans, .. } = &b[0] else { panic!() };
        assert!(spans.iter().all(|s| s.link.is_none())); assert_eq!(plain(&b[0]), "clickrun");
    }
    struct Site(Vec<(&'static str, u16, &'static str)>);
    impl Http for Site { fn get(&self, url: &str, _: &[(&str, &str)], _: Duration) -> Result<Response, NetError> { self.0.iter().find(|(u, ..)| url.contains(u)).map(|(_, s, b)| Response { status: *s, retry_after: None, body: b.to_string() }).ok_or(NetError("offline".into())) } }
    #[test] fn gog_is_asked_first_then_steam_and_no_answer_is_not_no_description() {
        let steam = ("appids=70&", 200, r#"{"70":{"success":true,"data":{"steam_appid":70,"about_the_game":"<b>S</b>"}}}"#);
        let g = |platform: &str, id: &str, appid, steam| Game { appid, platform: platform.into(), platform_id: id.into(), steam };
        assert_eq!(fetch(&Site(vec![steam]), &g("steam", "", 70, None)).unwrap(), "<b>S</b>");
        let gog = |body| Site(vec![("products/5?", 200, body), steam]);
        assert_eq!(fetch(&gog(r#"{"description":{"full":"<p>G</p>"}}"#), &g("gog", "5", -1, Some(70))).unwrap(), "<p>G</p>");
        assert_eq!(fetch(&gog(r#"{"description":{"full":""}}"#), &g("gog", "5", -1, Some(70))).unwrap(), "<b>S</b>");
        assert_eq!(fetch(&gog("{}"), &g("gog", "5", -1, None)).unwrap(), "");
        assert_eq!(fetch(&Site(vec![]), &g("custom", "", -1, None)).unwrap(), "");
        assert!(fetch(&Site(vec![]), &g("steam", "", 70, None)).is_err());
        assert!(fetch(&Site(vec![("appids", 429, "")]), &g("steam", "", 70, None)).is_err());
    }
    #[test] fn a_description_is_kept_and_goes_stale() {
        let c = Connection::open_in_memory().unwrap();
        assert_eq!(stored(&c, 1, 0), None);
        store(&c, 1, "x", 1000).unwrap(); store(&c, 1, "y", 2000).unwrap();
        assert_eq!(stored(&c, 1, 3000), Some(("y".into(), true)));
        assert_eq!(stored(&c, 1, 2000 + FRESH_DAYS * 86400), Some(("y".into(), false)));
    }
}
