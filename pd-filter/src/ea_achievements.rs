//! EA achievements for a game played without the EA App: the game is shown what the account has earned. New ones are not sent: EA takes them only from its own app.
use std::sync::Arc;
use std::time::Duration;
use serde_json::{json, Value};
use crate::net::Http;

const API: &str = "https://achievements.gameservices.ea.com/achievements/personas";
const WAIT: Duration = Duration::from_secs(10);

/// Whose achievements, and which game's: the player's id at the service (`psd`) and the set's name.
#[derive(Clone, Debug, PartialEq)]
pub struct Whose { pub player: String, pub set: String }
impl Whose {
    /// None = the game has no achievements.
    pub fn new(player: &str, set: &str) -> Option<Whose> { let ok = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'); (ok(player) && ok(set)).then(|| Whose { player: player.into(), set: set.into() }) }
    pub fn to_json(&self) -> Value { json!({"player": self.player, "set": self.set}) }
    pub fn from_json(v: &Value) -> Option<Whose> { Whose::new(v["player"].as_str()?, v["set"].as_str()?) }
}
/// One achievement as the service tells it.
#[derive(Clone, Debug, Default, PartialEq)] pub struct Item { pub id: String, pub name: String, pub text: String, pub how: String, pub progress: i64, pub total: i64, pub count: i64, pub when: i64 }
fn item(id: &str, v: &Value) -> Item { let s = |k: &str| v[k].as_str().unwrap_or("").to_string(); let n = |k: &str| v[k].as_i64().unwrap_or(0); Item { id: id.into(), name: s("name"), text: s("desc"), how: s("howto"), progress: n("p"), total: n("t"), count: n("cnt"), when: n("u") } }

pub struct Achievements { http: Arc<dyn Http>, whose: Whose }
impl Achievements {
    pub fn new(http: Arc<dyn Http>, whose: Whose) -> Self { Achievements { http, whose } }
    pub fn set(&self) -> &str { &self.whose.set }
    pub fn list(&self, token: &str) -> Result<Vec<Item>, String> {
        let r = self.http.get(&format!("{API}/{}/{}/all?lang=en_US&metadata=true&fullset=true", self.whose.player, self.whose.set), &[("X-AuthToken", token), ("X-Api-Version", "1")], WAIT).map_err(|_| "EA could not be reached".to_string())?;
        if r.status != 200 { return Err(format!("EA answered {}", r.status)); } let v: Value = serde_json::from_str(&r.body).map_err(|_| "EA's answer was not readable".to_string())?;
        let mut l: Vec<Item> = v["achievements"].as_object().ok_or("EA's answer was not readable")?.iter().map(|(k, v)| item(k, v)).collect(); l.sort_by_key(|i| i.id.parse::<u32>().unwrap_or(u32::MAX)); Ok(l)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::net::{NetError, Response};
    /// EA's service. It can only be read: anything posted to it fails the test.
    pub struct Site;
    impl Http for Site {
        fn get(&self, u: &str, h: &[(&str, &str)], _: Duration) -> Result<Response, NetError> { assert!(u.starts_with(&format!("{API}/P1/9_8_7/all?")) && h.contains(&("X-AuthToken", "T"))); Ok(Response { retry_after: None, status: 200, body: json!({"achievements": {"27": {"name": "Brain & Freeze", "desc": "A Yeti", "p": 0, "t": 1, "cnt": 0, "u": 5, "img": "27"}, "3": {"name": "Three", "p": 1, "t": 1, "cnt": 1, "u": 5}}}).to_string() }) }
        fn post(&self, _u: &str, _h: &[(&str, &str)], _b: &str, _: Duration) -> Result<Response, NetError> { panic!("nothing is sent to EA's achievements") }
    }
    #[test] fn the_list_is_read_in_order() {
        let a = Achievements::new(Arc::new(Site), Whose::new("P1", "9_8_7").unwrap());
        assert_eq!(a.list("T").unwrap().iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["3", "27"]);
        assert!(Whose::new("P1", "").is_none() && Whose::new("a/b", "s").is_none()); let w = Whose::new("P1", "s").unwrap(); assert_eq!(Whose::from_json(&w.to_json()), Some(w));
    }
}
