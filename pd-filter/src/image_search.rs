//! Web image search for the art tabs: Google's image results, read by `zest-login` in a window that is never shown (Google gives nothing to a plain request and its search API
//! closes in 2027; Playnite does the same), and DuckDuckGo's when Google gives none (a captcha, a changed page, no web view). Neither is a promise by the site: expect
//! either to break one day, which is why there are two.
use crate::artclient::{Kind, SgdbOption};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Source { Google, DuckDuckGo }
impl Source { pub fn name(self) -> &'static str { match self { Source::Google => "Google", Source::DuckDuckGo => "DuckDuckGo" } } }

/// What to search for: the game's name and what the picture is.
pub fn query(name: &str, kind: Kind) -> String {
    format!("{} {}", name.trim(), match kind { Kind::Vertical => "game cover art", Kind::Horizontal => "game banner", Kind::Icon => "game icon", Kind::Hero => "game wallpaper" })
}
fn google_url(q: &str, kind: Kind) -> String {
    let shape = match kind { Kind::Vertical => "t", Kind::Icon => "s", Kind::Horizontal | Kind::Hero => "w" };
    format!("https://www.google.com/search?udm=2&imgar={shape}&q={}", crate::net::enc(q))
}
/// macOS's web view does not say it is Safari, and Google then shows no results (seen 2026-12-30, macOS 12): it is given Safari's name, which is the engine it is.
const MAC_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.6 Safari/605.1.15";
/// The results that have the card's shape first (the SteamGridDB picker's 5% rule), each group in the search's own order: that order is what makes the first ones the right game.
fn shaped(found: Vec<(String, String, i64, i64)>, kind: Kind) -> Vec<SgdbOption> {
    let near = |w: i64, h: i64| w > 0 && h > 0 && (w as f64 / h as f64 - kind.target()).abs() / kind.target() < 0.05;
    let any = matches!(kind, Kind::Icon | Kind::Hero);
    let mut all: Vec<SgdbOption> = found.into_iter().filter(|(t, u, _, _)| t.starts_with("http") && u.starts_with("http")).map(|(thumb, url, width, height)| SgdbOption { fits: any || near(width, height), url, thumb, width, height }).collect();
    all.sort_by_key(|o| !o.fits);
    all
}
/// The helper's answer: `[[thumbnail, picture, width, height], ...]`.
fn read_results(answer: &str) -> Vec<(String, String, i64, i64)> { serde_json::from_str(answer).unwrap_or_default() }
fn duck_url(q: &str, kind: Kind) -> String {
    let shape = match kind { Kind::Vertical => "Tall", Kind::Icon => "Square", Kind::Horizontal | Kind::Hero => "Wide" };
    format!("https://duckduckgo.com/?iax=images&ia=images&q={}#{shape}", crate::net::enc(q))
}
/// Blocks for some seconds; call it off the UI thread. `helper` = `zest-login` (`weblogin::helper_path`): DuckDuckGo challenges a request from Zest's own network code too.
pub fn search(helper: Option<&Path>, q: &str, kind: Kind) -> Result<(Source, Vec<SgdbOption>), String> {
    let none = || "The image search did not work. CUSTOM URL still takes any picture's address.".to_string();
    let helper = helper.ok_or_else(none)?;
    for (source, url) in [(Source::Google, google_url(q, kind)), (Source::DuckDuckGo, duck_url(q, kind))] {
        match crate::weblogin::run_as(helper, "Image search", &url, &serde_json::json!({"kind": "images"}), 20, cfg!(target_os = "macos").then_some(MAC_AGENT)) {
            Ok(answer) => { let found = shaped(read_results(&answer), kind); if !found.is_empty() { return Ok((source, found)); } crate::net::log(&format!("image search: nothing usable from {}", source.name())); }
            Err(e) => crate::net::log(&format!("image search: {} gave nothing ({e})", source.name())),
        }
    }
    Err(none())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn the_ones_shaped_like_the_card_come_first_and_keep_their_order() {
        let f = |u: &str, w, h| (format!("https://t/{u}"), format!("https://p/{u}"), w, h);
        let found = vec![f("wide", 920, 430), f("a", 600, 900), f("near", 700, 1000), f("b", 1000, 1500), ("data:x".into(), "https://p/x".into(), 600, 900)];
        let names = |k| shaped(found.clone(), k).iter().map(|o| (o.url.rsplit('/').next().unwrap().to_string(), o.fits)).collect::<Vec<_>>();
        assert_eq!(names(Kind::Vertical), [("a".to_string(), true), ("near".into(), true), ("b".into(), true), ("wide".into(), false)]);
        assert!(names(Kind::Icon).iter().all(|n| n.1) && names(Kind::Icon)[0].0 == "wide");
    }
    #[test] fn the_helpers_answer_is_read_and_the_addresses_ask_for_the_shape() {
        assert_eq!(read_results(r#"[["https://t","https://p",600,900]]"#), [("https://t".to_string(), "https://p".to_string(), 600, 900)]);
        assert!(read_results("junk").is_empty());
        assert_eq!(duck_url("A & B", Kind::Icon), "https://duckduckgo.com/?iax=images&ia=images&q=A%20%26%20B#Square");
        assert_eq!(google_url("A & B", Kind::Vertical), "https://www.google.com/search?udm=2&imgar=t&q=A%20%26%20B");
    }
}
