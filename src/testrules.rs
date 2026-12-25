//! Test-data rules: events that arrive as live but come from a known test user or test device (e.g. a store's review
//! robots) count as test data. A rule names one user, or a device model with an optional screen resolution.
//!
//! `signal.is_test` stays the only thing queries look at. `signal.test_by_rule` = 1 means a rule set it and the client
//! itself said "live", so removing the rule can turn exactly those events back.

use crate::db::Signal;
use rusqlite::{Connection, OptionalExtension, params};

/// Sent by the TelemetryDeck Kotlin SDK. The Swift SDK's screen parameters are dropped as noise (see `ingest::TD_DIMS`).
pub const SCREEN_KEY: &str = "TelemetryDeck.Device.Screens.Primary.resolution";
/// The same parameter as an SQL expression over `signal`.
pub const SCREEN_SQL: &str = "json_extract(payload, '$.\"TelemetryDeck.Device.Screens.Primary.resolution\"')";
/// `signal s` matches `test_rule r`; must agree with `Rule::matches`.
pub const MATCH_SQL: &str = "r.app_id = s.app_id AND ((r.user_hash IS NOT NULL AND r.user_hash = s.user_hash)
  OR (r.device_model IS NOT NULL AND r.device_model = s.device_model
      AND (r.screen IS NULL OR r.screen = json_extract(s.payload, '$.\"TelemetryDeck.Device.Screens.Primary.resolution\"'))))";
pub const MAX_RULES: i64 = 500;

pub struct Rule {
    app_id: String,
    user_hash: Option<String>,
    device_model: Option<String>,
    screen: Option<String>,
}

impl Rule {
    fn matches(&self, s: &Signal) -> bool {
        if self.app_id != s.app_id { return false; }
        if self.user_hash.is_some() && self.user_hash == s.user_hash { return true; }
        self.device_model.is_some() && self.device_model == s.device_model && self.screen.as_ref().is_none_or(|want| {
            serde_json::from_str::<serde_json::Value>(&s.payload).is_ok_and(|p| p[SCREEN_KEY].as_str() == Some(want))
        })
    }
}

pub fn load(c: &Connection) -> rusqlite::Result<Vec<Rule>> {
    let mut st = c.prepare_cached("SELECT app_id, user_hash, device_model, screen FROM test_rule")?;
    st.query_map([], |r| Ok(Rule { app_id: r.get(0)?, user_hash: r.get(1)?, device_model: r.get(2)?, screen: r.get(3)? }))?.collect()
}

/// (is_test, test_by_rule) of a new event.
pub fn flags(rules: &[Rule], s: &Signal) -> (bool, bool) {
    let by_rule = !s.is_test && rules.iter().any(|r| r.matches(s));
    (s.is_test || by_rule, by_rule)
}

/// Adds a rule for a user or for a device; the same rule twice is one rule. Returns false when the app has too many.
pub fn add(c: &Connection, app_id: &str, user_hash: Option<&str>, device_model: Option<&str>, screen: Option<&str>) -> rusqlite::Result<bool> {
    let known: Option<i64> = c.query_row(
        "SELECT 1 FROM test_rule WHERE app_id=? AND user_hash IS ? AND device_model IS ? AND screen IS ?",
        params![app_id, user_hash, device_model, screen], |r| r.get(0)).optional()?;
    if known.is_some() { return Ok(true); }
    let n: i64 = c.query_row("SELECT COUNT(*) FROM test_rule WHERE app_id=?", [app_id], |r| r.get(0))?;
    if n >= MAX_RULES { return Ok(false); }
    c.execute("INSERT INTO test_rule(app_id,user_hash,device_model,screen,created_at) VALUES(?,?,?,?,?)",
        params![app_id, user_hash, device_model, screen, crate::db::now_ms()])?;
    Ok(true)
}

/// Makes stored events agree with the app's current rules, after a rule was added or removed. The writer applies the
/// committed rules to new events, so only older ones are left to do; they are updated in small steps so that the writer
/// never waits long. Returns the number of changed events.
pub fn resync(c: &Connection, app_id: &str) -> rusqlite::Result<usize> {
    let sql = format!("SELECT s.id FROM signal s WHERE s.app_id = ?1 AND (s.is_test = 0 OR s.test_by_rule = 1)
        AND s.test_by_rule <> EXISTS (SELECT 1 FROM test_rule r WHERE {MATCH_SQL})");
    let ids: Vec<i64> = c.prepare_cached(&sql)?.query_map([app_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for chunk in ids.chunks(5000) {
        let list = serde_json::Value::from(chunk.to_vec()).to_string();
        // Both right-hand sides see the old values: live (0,0) <-> test by rule (1,1).
        c.execute("UPDATE signal SET is_test = 1 - is_test, test_by_rule = 1 - test_by_rule WHERE id IN (SELECT value FROM json_each(?))", [list])?;
    }
    Ok(ids.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        crate::db::init(&c).unwrap();
        c.execute_batch("INSERT INTO app(id,name,created_at) VALUES('a','A',1),('b','B',1)").unwrap();
        c
    }

    fn sig(app: &str, user: &str, model: &str, screen: Option<&str>, is_test: bool) -> Signal {
        let payload = screen.map_or("{}".into(), |s| serde_json::json!({ SCREEN_KEY: s }).to_string());
        Signal { app_id: app.into(), kind: "e".into(), user_hash: Some(user.into()), device_model: Some(model.into()), payload, is_test, ..Default::default() }
    }

    fn store(c: &Connection, s: &Signal) {
        c.execute("INSERT INTO signal(app_id,ts,received_at,type,user_hash,device_model,payload,is_test) VALUES(?,1,1,'e',?,?,?,?)",
            params![s.app_id, s.user_hash, s.device_model, s.payload, s.is_test]).unwrap();
    }

    fn state(c: &Connection) -> Vec<(i64, i64)> {
        let mut st = c.prepare("SELECT is_test, test_by_rule FROM signal ORDER BY id").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    }

    #[test]
    fn old_and_new_events_get_the_same_flags_and_removal_restores_only_live_ones() {
        let c = db();
        let all = [
            sig("a", "u1", "Fake", Some("288,480"), false),
            sig("a", "u1", "Fake", Some("288,480"), true), // a debug build: stays test whatever the rules say
            sig("a", "u2", "Fake", Some("1440,3168"), false),
            sig("a", "u3", "Fake", None, false),
            sig("a", "u4", "Pixel", None, false),
            sig("b", "u1", "Fake", Some("288,480"), false), // another app
        ];
        all.iter().for_each(|s| store(&c, s));
        let before = state(&c);
        assert!(add(&c, "a", None, Some("Fake"), Some("288,480")).unwrap());
        assert!(add(&c, "a", Some("u4"), None, None).unwrap());
        assert_eq!(resync(&c, "a").unwrap(), 2);
        let want = vec![(1, 1), (1, 0), (0, 0), (0, 0), (1, 1), (0, 0)];
        assert_eq!(state(&c), want);
        let rules = load(&c).unwrap();
        let new: Vec<(i64, i64)> = all.iter().map(|s| flags(&rules, s)).map(|(t, r)| (t.into(), r.into())).collect();
        assert_eq!(new, want, "the writer and resync must agree");
        assert_eq!(resync(&c, "a").unwrap(), 0);
        c.execute("DELETE FROM test_rule", []).unwrap();
        assert_eq!(resync(&c, "a").unwrap(), 2);
        assert_eq!(state(&c), before);
    }

    #[test]
    fn an_event_stays_test_while_another_rule_matches() {
        let c = db();
        store(&c, &sig("a", "u1", "Fake", None, false));
        add(&c, "a", Some("u1"), None, None).unwrap();
        add(&c, "a", None, Some("Fake"), None).unwrap();
        add(&c, "a", None, Some("Fake"), None).unwrap(); // the same rule again
        assert_eq!(load(&c).unwrap().len(), 2);
        resync(&c, "a").unwrap();
        c.execute("DELETE FROM test_rule WHERE user_hash IS NOT NULL", []).unwrap();
        assert_eq!(resync(&c, "a").unwrap(), 0);
        assert_eq!(state(&c), [(1, 1)]);
    }
}
