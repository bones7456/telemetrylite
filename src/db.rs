use rusqlite::{Connection, params};
use std::thread::JoinHandle;
use tokio::sync::mpsc;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS app (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, created_at INTEGER NOT NULL,
  retention_days INTEGER NOT NULL DEFAULT 90
);
CREATE TABLE IF NOT EXISTS api_key (
  id TEXT PRIMARY KEY, app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  label TEXT NOT NULL, prefix TEXT NOT NULL, key_hash TEXT NOT NULL UNIQUE,
  created_at INTEGER NOT NULL, revoked_at INTEGER
);
CREATE TABLE IF NOT EXISTS signal (
  id INTEGER PRIMARY KEY,
  app_id TEXT NOT NULL, ts INTEGER NOT NULL, received_at INTEGER NOT NULL,
  type TEXT NOT NULL, user_hash TEXT, session_id TEXT, float_value REAL,
  is_test INTEGER NOT NULL DEFAULT 0,
  app_version TEXT, build TEXT, os TEXT, os_version TEXT, device_model TEXT,
  locale TEXT, sdk TEXT, country TEXT, region TEXT, city TEXT,
  payload TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS signal_app_ts ON signal(app_id, ts);
CREATE INDEX IF NOT EXISTS signal_app_type ON signal(app_id, type, ts);
";

pub fn open(path: &str) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON;",
    )?;
    Ok(conn)
}

/// Database schema version, stored in `PRAGMA user_version`.
/// Version 1 is the schema of every release up to 0.1.8; version 2 adds `api_key.kind` ('write' or 'read'); version 3 adds
/// tables and records (DESIGN.md §10); version 4 adds the app's mark parameter (`app.mark_*`, shown on the events page); version 5 adds the test-data rules (`testrules.rs`); version 6 adds the app's watched events (`app.watched_events`). To change the schema, bump this and append a
/// step to `MIGRATIONS` (step N upgrades version N to N+1); existing databases are migrated on start.
pub const SCHEMA_VERSION: i64 = 6;
const MIGRATIONS: &[&str] = &["ALTER TABLE api_key ADD COLUMN kind TEXT NOT NULL DEFAULT 'write'", RECORDS_V3, MARK_V4, TEST_RULES_V5, WATCHED_V6];

/// The mark parameter: a custom parameter (e.g. `tier`) whose value is written as a letter in the user's square on the events
/// page. `mark_common` is the value that gets no letter; `mark_letters` is "value=L, value=L" (other values use their first letter).
const MARK_V4: &str = "
ALTER TABLE app ADD COLUMN mark_key TEXT;
ALTER TABLE app ADD COLUMN mark_common TEXT;
ALTER TABLE app ADD COLUMN mark_letters TEXT;
";

/// Watched events: event types (a JSON array of strings) that the overview's top events always list and the events page
/// highlights.
const WATCHED_V6: &str = "ALTER TABLE app ADD COLUMN watched_events TEXT NOT NULL DEFAULT '[]'";

/// See `testrules.rs`. The partial index keeps counting and undoing a rule's events cheap.
const TEST_RULES_V5: &str = "
CREATE TABLE test_rule (
  id INTEGER PRIMARY KEY, app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  user_hash TEXT, device_model TEXT, screen TEXT, created_at INTEGER NOT NULL
);
ALTER TABLE signal ADD COLUMN test_by_rule INTEGER NOT NULL DEFAULT 0;
CREATE INDEX signal_by_rule ON signal(app_id) WHERE test_by_rule = 1;
";

const RECORDS_V3: &str = "
CREATE TABLE record_table (
  id TEXT PRIMARY KEY, app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  title TEXT, fields TEXT NOT NULL DEFAULT '[]', mode TEXT NOT NULL DEFAULT 'open', retention_days INTEGER,
  record_count INTEGER NOT NULL DEFAULT 0, bytes INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
  UNIQUE(app_id, id)
);
CREATE TABLE record_table_name (
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  base_id TEXT NOT NULL, name TEXT NOT NULL, table_id TEXT NOT NULL,
  PRIMARY KEY(app_id, base_id, name),
  FOREIGN KEY(app_id, table_id) REFERENCES record_table(app_id, id) ON DELETE CASCADE
);
CREATE TABLE record_request (
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  idem_key TEXT NOT NULL, fingerprint TEXT NOT NULL, record_ids TEXT NOT NULL, created_at INTEGER NOT NULL,
  PRIMARY KEY(app_id, idem_key)
);
CREATE INDEX record_request_created ON record_request(created_at);
CREATE TABLE record (
  id TEXT PRIMARY KEY, table_id TEXT NOT NULL REFERENCES record_table(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, source TEXT NOT NULL,
  user_hash TEXT, session_id TEXT, is_test INTEGER NOT NULL DEFAULT 0,
  country TEXT, region TEXT, city TEXT, fields TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX record_table_created ON record(table_id, created_at, id);
ALTER TABLE app ADD COLUMN record_limit INTEGER NOT NULL DEFAULT 100000;
ALTER TABLE app ADD COLUMN record_bytes_limit INTEGER NOT NULL DEFAULT 209715200;
ALTER TABLE app ADD COLUMN auto_create_tables INTEGER NOT NULL DEFAULT 1;
";

/// Creates missing tables and applies pending migrations. Refuses a database written by a newer
/// version, so an older binary (e.g. after a rollback) never works on a schema it does not know.
pub fn init(conn: &Connection) -> Result<(), Box<dyn std::error::Error>> {
    let have: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if have > SCHEMA_VERSION {
        return Err(format!("database schema version {have} is newer than this binary supports ({SCHEMA_VERSION}); upgrade telemetrylite").into());
    }
    conn.execute_batch(SCHEMA)?;
    // A database from before versioning has user_version 0 and the version-1 schema.
    for (i, step) in MIGRATIONS.iter().enumerate().skip(have.max(1) as usize - 1) {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(step)?;
        tx.execute_batch(&format!("PRAGMA user_version = {}", i + 2))?;
        tx.commit()?;
    }
    if have < SCHEMA_VERSION {
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
    }
    Ok(())
}

pub fn meta_get(conn: &Connection, k: &str) -> Option<String> {
    conn.query_row("SELECT v FROM meta WHERE k=?", [k], |r| r.get(0)).ok()
}

pub fn meta_set(conn: &Connection, k: &str, v: &str) -> rusqlite::Result<()> {
    conn.execute("INSERT INTO meta(k,v) VALUES(?,?) ON CONFLICT(k) DO UPDATE SET v=excluded.v", [k, v])?;
    Ok(())
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[derive(Default, Debug)]
pub struct Signal {
    pub app_id: String,
    pub ts: i64,
    pub received_at: i64,
    pub kind: String,
    pub user_hash: Option<String>,
    pub session_id: Option<String>,
    pub float_value: Option<f64>,
    pub is_test: bool,
    pub app_version: Option<String>,
    pub build: Option<String>,
    pub os: Option<String>,
    pub os_version: Option<String>,
    pub device_model: Option<String>,
    pub locale: Option<String>,
    pub sdk: Option<String>,
    pub country: Option<String>,
    pub region: Option<String>,
    pub city: Option<String>,
    pub payload: String,
}

/// What the writer thread is asked to do. Signals are fire-and-forget; records are answered once committed.
pub enum WriteMsg {
    Signals(Vec<Signal>),
    /// The permit holds the request's share of `AppState::record_budget` until the writer is done with it.
    Records(Box<crate::records::Batch>, tokio::sync::oneshot::Sender<crate::records::Outcome>, tokio::sync::OwnedSemaphorePermit),
}

/// 单线程批量写入:队列里有多少就合并成一个事务,空闲时延迟最低,繁忙时自然批量。
/// Records are handled in arrival order, after the signals that came before them have been written.
pub fn spawn_writer(path: String) -> (mpsc::Sender<WriteMsg>, JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<WriteMsg>(1024);
    let handle = std::thread::spawn(move || {
        let mut conn = open(&path).expect("writer: open db");
        while let Some(first) = rx.blocking_recv() {
            let mut batch = Vec::new();
            let mut next = Some(first);
            while let Some(msg) = next.take() {
                match msg {
                    WriteMsg::Signals(mut s) => batch.append(&mut s),
                    WriteMsg::Records(b, reply, _permit) => {
                        flush(&mut conn, &mut batch);
                        let _ = reply.send(crate::records::apply(&mut conn, *b));
                    }
                }
                if batch.len() < 2000 {
                    next = rx.try_recv().ok();
                }
            }
            flush(&mut conn, &mut batch);
        }
    });
    (tx, handle)
}

fn flush(conn: &mut Connection, batch: &mut Vec<Signal>) {
    if batch.is_empty() {
        return;
    }
    if let Err(e) = insert(conn, batch) {
        crate::i18n::log_tr!(error, "write failed, dropped {} events: {e}", "写入失败,丢弃 {} 条: {e}", batch.len());
    }
    batch.clear();
}

fn insert(conn: &mut Connection, batch: &[Signal]) -> rusqlite::Result<()> {
    // Immediate: the rules read here cannot change before these events are committed, so none slips past `testrules::resync`.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    {
        let rules = crate::testrules::load(&tx)?;
        let mut st = tx.prepare_cached(
            "INSERT INTO signal(app_id,ts,received_at,type,user_hash,session_id,float_value,is_test,
              app_version,build,os,os_version,device_model,locale,sdk,country,region,city,payload,test_by_rule)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )?;
        for s in batch {
            let (is_test, by_rule) = crate::testrules::flags(&rules, s);
            st.execute(params![
                s.app_id, s.ts, s.received_at, s.kind, s.user_hash, s.session_id, s.float_value,
                is_test, s.app_version, s.build, s.os, s.os_version, s.device_model, s.locale,
                s.sdk, s.country, s.region, s.city, s.payload, by_rule
            ])?;
        }
    }
    tx.commit()
}

/// 按各 App 的保留期分批清理过期事件。
pub fn purge_expired(conn: &Connection) -> rusqlite::Result<usize> {
    let mut total = 0;
    loop {
        let n = conn.execute(
            "DELETE FROM signal WHERE id IN (
               SELECT s.id FROM signal s JOIN app a ON a.id = s.app_id
               WHERE s.ts < ?1 - a.retention_days * 86400000 LIMIT 10000)",
            [now_ms()],
        )?;
        total += n;
        if n < 10000 {break;}
    }
    // Idempotency-Key entries are only kept for 24 hours (DESIGN.md §10.4); records by their table's retention.
    conn.execute("DELETE FROM record_request WHERE created_at < ?", [now_ms() - 86_400_000])?;
    total += crate::records::purge(conn)?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(c: &Connection) -> i64 {
        c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn fresh_database_gets_current_version() {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        init(&c).unwrap(); // idempotent
    }

    #[test]
    fn unversioned_database_from_older_release_is_accepted() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap(); // what v0.1.x created: tables, user_version 0
        c.execute("INSERT INTO app(id,name,created_at) VALUES('a','n',1)", []).unwrap();
        init(&c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let n: i64 = c.query_row("SELECT COUNT(*) FROM app", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn migration_adds_key_kind_and_old_keys_stay_write_keys() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute("INSERT INTO app(id,name,created_at) VALUES('a','n',1)", []).unwrap();
        c.execute("INSERT INTO api_key(id,app_id,label,prefix,key_hash,created_at) VALUES('k','a','l','tl_x','h',1)", []).unwrap();
        init(&c).unwrap();
        let kind: String = c.query_row("SELECT kind FROM api_key WHERE id='k'", [], |r| r.get(0)).unwrap();
        assert_eq!(kind, "write");
    }

    #[test]
    fn version_2_database_gets_record_tables_and_app_limits() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch(MIGRATIONS[0]).unwrap();
        c.execute_batch("PRAGMA user_version = 2").unwrap();
        c.execute("INSERT INTO app(id,name,created_at) VALUES('a','n',1)", []).unwrap();
        init(&c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let (limit, auto): (i64, i64) = c.query_row("SELECT record_limit, auto_create_tables FROM app", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((limit, auto), (100_000, 1));
        init(&c).unwrap(); // a restart runs no step twice
        assert_eq!(version(&c), SCHEMA_VERSION);
    }

    #[test]
    fn version_3_database_gets_an_unset_mark_parameter() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch(MIGRATIONS[0]).unwrap();
        c.execute_batch(MIGRATIONS[1]).unwrap();
        c.execute_batch("PRAGMA user_version = 3").unwrap();
        c.execute("INSERT INTO app(id,name,created_at) VALUES('a','n',1)", []).unwrap();
        init(&c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let key: Option<String> = c.query_row("SELECT mark_key FROM app", [], |r| r.get(0)).unwrap();
        assert_eq!(key, None);
    }

    #[test]
    fn version_5_database_gets_no_watched_events() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        for step in &MIGRATIONS[..4] { c.execute_batch(step).unwrap(); }
        c.execute_batch("PRAGMA user_version = 5").unwrap();
        c.execute("INSERT INTO app(id,name,created_at) VALUES('a','n',1)", []).unwrap();
        init(&c).unwrap();
        assert_eq!(version(&c), SCHEMA_VERSION);
        let w: String = c.query_row("SELECT watched_events FROM app", [], |r| r.get(0)).unwrap();
        assert_eq!(w, "[]");
    }

    #[test]
    fn a_table_name_cannot_point_at_another_apps_table() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        init(&c).unwrap();
        c.execute_batch("INSERT INTO app(id,name,created_at) VALUES('a','A',1),('b','B',1);
            INSERT INTO record_table(id,app_id,created_at) VALUES('tbl_b','b',1);").unwrap();
        let r = c.execute("INSERT INTO record_table_name(app_id,base_id,name,table_id) VALUES('a','x','t','tbl_b')", []);
        assert!(r.is_err(), "the composite foreign key must refuse it");
    }

    #[test]
    fn newer_database_is_refused() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1)).unwrap();
        let err = init(&c).unwrap_err().to_string();
        assert!(err.contains("newer than this binary"), "{err}");
    }
}

