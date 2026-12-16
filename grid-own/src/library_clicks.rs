//! The library (platform) buttons of the Filters dialog and of a shelf's settings: a click switches one on or off, a double-click shows only that one, and all of them again when
//! it already is the only one.
use std::time::{Duration, Instant};

/// As long as egui's own double-click. Measured here because a gamepad's A and the keyboard press a button without a mouse click, and they can double-click too.
const DOUBLE: Duration = Duration::from_millis(300);

/// The last press: whose buttons (`list`: a shelf's id, or empty), which library, and what was hidden before it (None once the double-click has happened).
struct Last { list: String, library: String, at: Instant, before: Option<Vec<String>> }

#[derive(Default)]
pub struct LibraryClicks(Option<Last>);

impl LibraryClicks {
    /// Library `p`'s button was pressed at `now`. Returns the new hidden list. The first press acts at once, so the second one starts from what was hidden before it; further quick
    /// presses do nothing.
    pub fn press(&mut self, list: &str, all: &[String], hidden: &[String], p: &str, now: Instant) -> Vec<String> {
        if let Some(last) = self.0.as_mut().filter(|l| l.list == list && l.library == p && now.duration_since(l.at) <= DOUBLE) {
            last.at = now;
            return match last.before.take() { Some(before) => double(all, &before, p), None => hidden.to_vec() };
        }
        self.0 = Some(Last { list: list.to_string(), library: p.to_string(), at: now, before: Some(hidden.to_vec()) });
        let mut out: Vec<String> = hidden.iter().filter(|h| *h != p).cloned().collect();
        if out.len() == hidden.len() { out.push(p.to_string()); }
        out
    }
    /// The libraries were changed some other way: the next press is a first one.
    pub fn forget(&mut self) { self.0 = None; }
}

fn double(all: &[String], hidden: &[String], p: &str) -> Vec<String> {
    let only = all.iter().all(|x| hidden.contains(x) != (x == p));
    if only { Vec::new() } else { all.iter().filter(|x| *x != p).cloned().collect() }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Presses (list, library, milliseconds) starting from `hidden`; returns the libraries left on.
    fn run(hidden: &[&str], presses: &[(&str, &str, u64)]) -> Vec<String> {
        let all = ["steam", "gog", "epic_games"].map(String::from).to_vec();
        let (t0, mut c) = (Instant::now(), LibraryClicks::default());
        let mut h: Vec<String> = hidden.iter().map(|s| s.to_string()).collect();
        for (list, p, ms) in presses { h = c.press(list, &all, &h, p, t0 + Duration::from_millis(*ms)); }
        all.into_iter().filter(|p| !h.contains(p)).collect()
    }
    const ALL: [&str; 3] = ["steam", "gog", "epic_games"];

    #[test] fn one_press_switches_a_library_at_once() {
        assert_eq!(run(&[], &[("", "gog", 0)]), ["steam", "epic_games"]);
        assert_eq!(run(&["gog"], &[("", "gog", 0)]), ALL);
    }
    #[test] fn a_double_click_shows_only_that_library_whatever_was_on() {
        for hidden in [&[][..], &["gog"], &["gog", "epic_games"], &["steam", "gog", "epic_games"]] { assert_eq!(run(hidden, &[("", "gog", 0), ("", "gog", 200)]), ["gog"], "{hidden:?}"); }
    }
    #[test] fn a_double_click_on_the_only_one_shows_all() {
        assert_eq!(run(&["steam", "epic_games"], &[("", "gog", 0), ("", "gog", 200)]), ALL);
    }
    #[test] fn other_presses_are_single_clicks() {
        assert_eq!(run(&[], &[("", "gog", 0), ("", "gog", 200), ("", "gog", 400)]), ["gog"], "a third quick press does nothing");
        assert_eq!(run(&[], &[("", "gog", 0), ("", "steam", 100)]), ["epic_games"], "two libraries");
        assert_eq!(run(&[], &[("", "gog", 0), ("", "gog", 800)]), ALL, "too slow");
        assert_eq!(run(&[], &[("a", "gog", 0), ("b", "gog", 100)]), ALL, "two shelves");
    }
}
