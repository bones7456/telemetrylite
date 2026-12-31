//! 管理端 JSON API(/api/*):登录会话、App 与写入 key 管理、统计查询。

use crate::{AppState, KeyInfo, db::now_ms, ingest::sha256_hex, records, testrules};
use argon2::{Argon2, password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash}};
use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post, put},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{Connection, OptionalExtension, ToSql, types::{Value as SqlValue, ValueRef}};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{collections::{HashMap, HashSet}, sync::Arc};

type S = State<Arc<AppState>>;
type R = Result<Json<Value>, E>;

const SESSION_MS: i64 = 30 * 86_400_000;

pub struct E(StatusCode);

impl From<rusqlite::Error> for E {
    fn from(e: rusqlite::Error) -> Self {
        tracing::error!("db: {e}");
        E(StatusCode::INTERNAL_SERVER_ERROR)
    }
}
impl IntoResponse for E {
    fn into_response(self) -> Response {
        self.0.into_response()
    }
}

pub fn hash_pw(pw: &str) -> String {
    Argon2::default().hash_password(pw.as_bytes()).expect("hash").to_string()
}

fn verify_pw(pw: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|h| Argon2::default().verify_password(pw.as_bytes(), &h).is_ok())
}

/// 在阻塞线程里用共享的只读/管理连接执行。
async fn with_db<T: Send + 'static>(st: &Arc<AppState>, f: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static) -> Result<T, E> {
    let st = st.clone();
    tokio::task::spawn_blocking(move || f(&st.db.lock().unwrap()))
        .await
        .map_err(|_| E(StatusCode::INTERNAL_SERVER_ERROR))?
        .map_err(E::from)
}

/// 查询结果直接转成 JSON 对象数组。
pub(crate) fn q(conn: &Connection, sql: &str, p: &[&dyn ToSql]) -> rusqlite::Result<Vec<Value>> {
    let mut st = conn.prepare_cached(sql)?;
    let names: Vec<String> = st.column_names().map(String::from).collect();
    st.query_map(p, |r| {
        let mut m = Map::new();
        for (i, n) in names.iter().enumerate() {
            m.insert(n.clone(), match r.get_ref(i)? {
                ValueRef::Integer(v) => v.into(),
                ValueRef::Real(v) => v.into(),
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned().into(),
                _ => Value::Null,
            });
        }
        Ok(Value::Object(m))
    })?
    .collect()
}

pub fn load_keys(conn: &Connection) -> rusqlite::Result<HashMap<String, KeyInfo>> {
    let mut st = conn.prepare("SELECT key_hash, app_id, kind FROM api_key WHERE revoked_at IS NULL")?;
    st.query_map([], |r| Ok((r.get(0)?, KeyInfo { app_id: r.get(1)?, read: r.get::<_, String>(2)? == "read" })))?.collect()
}

async fn refresh_keys(st: &Arc<AppState>) -> Result<(), E> {
    let keys = with_db(st, |c| load_keys(c)).await?;
    *st.keys.write().unwrap() = keys;
    Ok(())
}

pub fn router(st: Arc<AppState>) -> Router<Arc<AppState>> {
    let authed = Router::new()
        .route("/api/me", get(|| async { Json(json!({})) }))
        .route("/api/apps", get(apps_list).post(app_create))
        .route("/api/apps/{id}", get(app_get).patch(app_update).delete(app_delete))
        .route("/api/apps/{id}/keys", get(keys_list).post(key_create))
        .route("/api/keys/{id}", delete(key_revoke))
        .route("/api/apps/{id}/summary", get(summary))
        .route("/api/apps/{id}/platforms", get(platforms))
        .route("/api/apps/{id}/mark-values", get(mark_values))
        .route("/api/apps/{id}/stats", get(stats))
        .route("/api/apps/{id}/event-types", get(event_types))
        .route("/api/apps/{id}/users", get(users))
        .route("/api/apps/{id}/retention", get(retention))
        .route("/api/apps/{id}/versions", get(versions))
        .route("/api/apps/{id}/errors", get(errors))
        .route("/api/apps/{id}/events", get(events))
        .route("/api/apps/{id}/test-rules", get(test_rules).post(test_rule_add))
        .route("/api/apps/{id}/test-rules/{rid}", delete(test_rule_remove))
        .route("/api/apps/{id}/test-user/{user}", get(test_user))
        .route("/api/apps/{id}/tables", get(tables_list))
        .route("/api/apps/{id}/import", post(records_import))
        .route("/api/apps/{id}/tables/{tid}", patch(table_update).delete(table_delete))
        .route("/api/apps/{id}/tables/{tid}/records", get(table_records))
        .route("/api/apps/{id}/tables/{tid}/records/{rid}", patch(record_edit))
        .route("/api/apps/{id}/tables/{tid}/fields", put(field_put).delete(field_delete))
        .route("/api/apps/{id}/tables/{tid}/names", post(name_add).delete(name_remove))
        .route("/api/apps/{id}/tables/{tid}/merge", post(table_merge))
        .route("/api/apps/{id}/tables/{tid}/summary", get(table_summary))
        .route("/api/apps/{id}/tables/{tid}/export", get(table_export))
        .layer(middleware::from_fn_with_state(st, require_auth));
    Router::new().route("/api/login", post(login)).route("/api/logout", post(logout)).merge(authed)
}

// ---------- 会话 ----------

fn cookie_token(h: &HeaderMap) -> Option<String> {
    let c = h.get(header::COOKIE)?.to_str().ok()?;
    c.split(';').find_map(|p| p.trim().strip_prefix("tl_session=")).map(String::from)
}

async fn require_auth(State(st): S, req: Request, next: Next) -> Response {
    let ok = cookie_token(req.headers())
        .is_some_and(|t| st.sessions.lock().unwrap().get(&sha256_hex(&t)).is_some_and(|exp| *exp > now_ms()));
    if ok { next.run(req).await } else { StatusCode::UNAUTHORIZED.into_response() }
}

#[derive(Deserialize)]
struct Login {
    password: String,
}

async fn login(State(st): S, h: HeaderMap, Json(b): Json<Login>) -> Response {
    let hash = with_db(&st, |c| Ok(crate::db::meta_get(c, "admin_hash").unwrap_or_default())).await.unwrap_or_default();
    let ok = tokio::task::spawn_blocking(move || verify_pw(&b.password, &hash)).await.unwrap_or(false);
    if !ok {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let token = hex::encode(rand::random::<[u8; 32]>());
    {
        let mut s = st.sessions.lock().unwrap();
        let now = now_ms();
        s.retain(|_, exp| *exp > now);
        s.insert(sha256_hex(&token), now + SESSION_MS);
    }
    let secure = if h.get("x-forwarded-proto").is_some_and(|v| v == "https") { "; Secure" } else { "" };
    let cookie = format!("tl_session={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}{secure}", SESSION_MS / 1000);
    ([(header::SET_COOKIE, cookie)], Json(json!({}))).into_response()
}

async fn logout(State(st): S, h: HeaderMap) -> Response {
    if let Some(t) = cookie_token(&h) {
        st.sessions.lock().unwrap().remove(&sha256_hex(&t));
    }
    ([(header::SET_COOKIE, "tl_session=; Max-Age=0; Path=/")], Json(json!({}))).into_response()
}

// ---------- App / Key ----------

async fn apps_list(State(st): S) -> R {
    let since = now_ms() - 86_400_000;
    let rows = with_db(&st, move |c| q(c,
        "SELECT id, name, created_at, retention_days,
           (SELECT COUNT(*) FROM signal WHERE app_id = app.id AND ts >= ?) AS events_24h
         FROM app ORDER BY created_at", &[&since])).await?;
    Ok(Json(Value::Array(rows)))
}

async fn app_get(State(st): S, Path(id): Path<String>) -> R {
    let rows = with_db(&st, move |c| q(c, "SELECT id, name, created_at, retention_days, record_limit, record_bytes_limit, auto_create_tables,
        mark_key, mark_common, mark_letters, watched_events FROM app WHERE id=?", &[&id])).await?;
    let mut app = rows.into_iter().next().ok_or(E(StatusCode::NOT_FOUND))?;
    app["watched_events"] = app["watched_events"].as_str().and_then(|v| serde_json::from_str(v).ok()).unwrap_or(json!([]));
    Ok(Json(app))
}

#[derive(Deserialize)]
struct AppBody {
    name: Option<String>,
    retention_days: Option<i64>,
    /// Records (DESIGN.md §10.2): quota and whether a write may create a table.
    record_limit: Option<i64>,
    record_bytes_limit: Option<i64>,
    auto_create_tables: Option<bool>,
    /// The mark parameter (see `db::MARK_V4`); an empty string clears it.
    mark_key: Option<String>,
    mark_common: Option<String>,
    mark_letters: Option<String>,
    /// Watched events (see `db::WATCHED_V6`): the whole list, replacing the stored one.
    watched_events: Option<Vec<String>>,
}

/// Watched event types: trimmed, without empties and repeats, in the given order. At most 20, each at most 200 characters.
fn watched_setting(v: Vec<String>) -> Result<String, E> {
    let mut out: Vec<String> = vec![];
    for t in v.into_iter().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
        if t.chars().count() > 200 { return Err(E(StatusCode::BAD_REQUEST)); }
        if !out.contains(&t) { out.push(t); }
    }
    if out.len() > 20 { return Err(E(StatusCode::BAD_REQUEST)); }
    Ok(json!(out).to_string())
}

/// The app's watched event types.
fn watched(c: &Connection, app_id: &str) -> rusqlite::Result<Vec<String>> {
    let v: Option<String> = c.query_row("SELECT watched_events FROM app WHERE id=?", [app_id], |r| r.get(0)).optional()?;
    Ok(v.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default())
}

/// A mark setting: trimmed, empty = NULL. The key goes into a JSON path, so it may not contain `"` or `\`.
fn mark_setting(v: String, max: usize, is_key: bool) -> Result<Option<String>, E> {
    let v = v.trim().to_string();
    if v.chars().count() > max || (is_key && v.contains(['"', '\\'])) { return Err(E(StatusCode::BAD_REQUEST)); }
    Ok(Some(v).filter(|v| !v.is_empty()))
}

/// The JSON path of the app's mark parameter, or None when the app has none.
fn mark_path(c: &Connection, app_id: &str) -> rusqlite::Result<Option<String>> {
    let key: Option<String> = c.query_row("SELECT mark_key FROM app WHERE id=?", [app_id], |r| r.get(0)).optional()?.flatten();
    Ok(key.map(|k| format!("$.\"{k}\"")))
}

async fn app_create(State(st): S, Json(b): Json<AppBody>) -> R {
    let name = b.name.filter(|n| !n.trim().is_empty()).ok_or(E(StatusCode::BAD_REQUEST))?;
    let id = uuid::Uuid::new_v4().to_string();
    let days = b.retention_days.unwrap_or(90).clamp(1, 3650);
    let id2 = id.clone();
    with_db(&st, move |c| c.execute("INSERT INTO app(id,name,created_at,retention_days) VALUES(?,?,?,?)", rusqlite::params![id2, name, now_ms(), days])).await?;
    Ok(Json(json!({ "id": id })))
}

async fn app_update(State(st): S, Path(id): Path<String>, Json(b): Json<AppBody>) -> R {
    let marks = [("mark_key", b.mark_key.map(|v| mark_setting(v, 100, true)).transpose()?),
                 ("mark_common", b.mark_common.map(|v| mark_setting(v, 200, false)).transpose()?),
                 ("mark_letters", b.mark_letters.map(|v| mark_setting(v, 1000, false)).transpose()?)];
    let watched = b.watched_events.map(watched_setting).transpose()?;
    with_db(&st, move |c| {
        if let Some(w) = watched {
            c.execute("UPDATE app SET watched_events=? WHERE id=?", [&w, &id])?;
        }
        for (col, v) in marks {
            if let Some(v) = v {
                c.execute(&format!("UPDATE app SET {col}=? WHERE id=?"), rusqlite::params![v, id])?;
            }
        }
        if let Some(n) = b.name.filter(|n| !n.trim().is_empty()) {
            c.execute("UPDATE app SET name=? WHERE id=?", [&n, &id])?;
        }
        if let Some(d) = b.retention_days {
            c.execute("UPDATE app SET retention_days=? WHERE id=?", rusqlite::params![d.clamp(1, 3650), id])?;
        }
        if let Some(n) = b.record_limit {
            c.execute("UPDATE app SET record_limit=? WHERE id=?", rusqlite::params![n.clamp(1, 10_000_000), id])?;
        }
        if let Some(n) = b.record_bytes_limit {
            c.execute("UPDATE app SET record_bytes_limit=? WHERE id=?", rusqlite::params![n.clamp(1 << 20, 10 << 30), id])?;
        }
        if let Some(a) = b.auto_create_tables {
            c.execute("UPDATE app SET auto_create_tables=? WHERE id=?", rusqlite::params![a, id])?;
        }
        Ok(())
    }).await?;
    Ok(Json(json!({})))
}

async fn app_delete(State(st): S, Path(id): Path<String>) -> R {
    with_db(&st, move |c| {
        c.execute("DELETE FROM signal WHERE app_id=?", [&id])?;
        c.execute("DELETE FROM app WHERE id=?", [&id])
    }).await?;
    refresh_keys(&st).await?;
    Ok(Json(json!({})))
}

async fn keys_list(State(st): S, Path(id): Path<String>) -> R {
    let rows = with_db(&st, move |c| q(c,
        "SELECT id, label, prefix, kind, created_at, revoked_at FROM api_key WHERE app_id=? ORDER BY created_at DESC", &[&id])).await?;
    Ok(Json(Value::Array(rows)))
}

#[derive(Deserialize)]
struct KeyBody {
    label: Option<String>,
    /// "write" (default) or "read"
    kind: Option<String>,
}

async fn key_create(State(st): S, Path(app_id): Path<String>, Json(b): Json<KeyBody>) -> R {
    // The name is required, so every key can be told apart in the list.
    let label = b.label.map(|l| l.trim().to_string()).filter(|l| !l.is_empty() && l.chars().count() <= 100).ok_or(E(StatusCode::BAD_REQUEST))?;
    let kind = match b.kind.as_deref() { None | Some("write") => "write", Some("read") => "read", _ => return Err(E(StatusCode::BAD_REQUEST)) };
    // Read keys get their own prefix so they can never be mistaken for write keys.
    let key = format!("{}{}", if kind == "read" { "tlr_" } else { "tl_" }, URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>()));
    let (id, hash, prefix) = (uuid::Uuid::new_v4().to_string(), sha256_hex(&key), key[..10].to_string());
    with_db(&st, move |c| c.execute(
        "INSERT INTO api_key(id,app_id,label,prefix,key_hash,created_at,kind) VALUES(?,?,?,?,?,?,?)",
        rusqlite::params![id, app_id, label, prefix, hash, now_ms(), kind])).await?;
    refresh_keys(&st).await?;
    Ok(Json(json!({ "key": key })))
}

async fn key_revoke(State(st): S, Path(id): Path<String>) -> R {
    with_db(&st, move |c| c.execute("UPDATE api_key SET revoked_at=? WHERE id=? AND revoked_at IS NULL", rusqlite::params![now_ms(), id])).await?;
    refresh_keys(&st).await?;
    Ok(Json(json!({})))
}

// ---------- 查询 ----------

/// 维度名 → SQL 表达式(白名单,绝不拼接用户输入)。
pub(crate) const DIMS: [(&str, &str); 6] = [
    ("app_version", "app_version"),
    // SDK 的 systemVersion 已形如 "iOS 18.2.0";只有纯数字版本才补上系统名
    ("os_version", "CASE WHEN coalesce(os_version,'') = '' THEN os WHEN os_version GLOB '[0-9]*' THEN trim(coalesce(os,'') || ' ' || os_version) ELSE os_version END"),
    ("device_model", "device_model"),
    ("locale", "locale"),
    ("country", "country"),
    // 旧数据里的城市名可能带区县后缀("San Francisco (South Beach)"),分组时一并去掉
    ("city", "CASE WHEN instr(city, ' (') > 1 THEN substr(city, 1, instr(city, ' (') - 1) ELSE city END"),
];

/// SDK 预设错误事件的类型名。
pub(crate) const ERR_TYPE: &str = "TelemetryDeck.Error.occurred";

/// 统一解析查询窗口:`days`(时间范围)、`test`(0 正式 / 1 测试)、`tz`(浏览器相对 UTC 的分钟数,图表按本地时区分桶)。
struct Win {
    since: i64,
    test: i64,
    fmt: &'static str,
    tz_sec: i64,
    /// Optional platform filter (the `os` column, e.g. "iOS" / "Android"); bound as a parameter, never spliced into SQL.
    os: Option<String>,
}

fn platform(p: &HashMap<String, String>) -> Option<String> {
    p.get("platform").map(|s| s.trim()).filter(|s| !s.is_empty() && s.chars().count() <= 50).map(String::from)
}

fn win(p: &HashMap<String, String>) -> Win {
    let days: i64 = p.get("days").and_then(|d| d.parse().ok()).unwrap_or(7).clamp(1, 3650);
    Win {
        since: now_ms() - days * 86_400_000,
        test: i64::from(p.get("test").is_some_and(|t| t == "1")),
        fmt: if days <= 1 { "%Y-%m-%d %H:00" } else { "%Y-%m-%d" },
        tz_sec: p.get("tz").and_then(|t| t.parse::<i64>().ok()).unwrap_or(0).clamp(-840, 840) * 60,
        os: platform(p),
    }
}

/// Events, distinct users and distinct sessions of one group.
#[derive(Default)]
pub(crate) struct Tally {
    pub events: i64,
    users: HashSet<u32>,
    sessions: HashSet<u32>,
}

impl Tally {
    pub fn users(&self) -> usize {
        self.users.len()
    }
    pub fn sessions(&self) -> usize {
        self.sessions.len()
    }
}

/// The overview's breakdowns of the same events: in total, per time bucket, per type and per `DIMS` dimension.
#[derive(Default)]
pub(crate) struct Breakdown {
    pub total: Tally,
    pub series: HashMap<String, Tally>,
    pub types: HashMap<String, Tally>,
    /// In `DIMS` order; NULL and '' are both the key "".
    pub dims: Vec<HashMap<String, Tally>>,
}

impl Breakdown {
    /// The `n` largest groups of `m`: by events, or by users when `by_users`; ties by the other count, then by key.
    pub fn top(m: &HashMap<String, Tally>, by_users: bool, n: usize) -> Vec<(&str, &Tally)> {
        let mut v: Vec<(&str, &Tally)> = m.iter().map(|(k, t)| (k.as_str(), t)).collect();
        let key = |t: &Tally| if by_users { (t.users(), t.events as usize) } else { (t.events as usize, t.users()) };
        v.sort_by(|a, b| key(b.1).cmp(&key(a.1)).then(a.0.cmp(b.0)));
        v.truncate(n);
        v
    }
}

/// The 20 most frequent event types plus every watched type that is not among them (with zero counts when it has no
/// events), by events; watched rows carry `"watched": true`.
fn top_events(types: &HashMap<String, Tally>, watched: &[String]) -> Vec<Value> {
    let none = Tally::default();
    let mut top = Breakdown::top(types, false, 20);
    for w in watched {
        if !top.iter().any(|(k, _)| k == w) { top.push((w.as_str(), types.get(w).unwrap_or(&none))); }
    }
    top.sort_by(|a, b| (b.1.events, b.1.users()).cmp(&(a.1.events, a.1.users())).then(a.0.cmp(b.0)));
    top.into_iter().map(|(k, t)| {
        let mut r = json!({ "type": k, "events": t.events, "users": t.users() });
        if watched.iter().any(|w| w == k) { r["watched"] = json!(true); }
        r
    }).collect()
}

/// Builds every breakdown in one pass over the events that match `filter`, with `bucket` as the time bucket of an
/// event. One `COUNT(DISTINCT …)` query per breakdown would read (and sort) all of them ten times.
pub(crate) fn breakdown(c: &Connection, bucket: &str, filter: &str, args: &[&dyn ToSql]) -> rusqlite::Result<Breakdown> {
    let dims: Vec<&str> = DIMS.iter().map(|d| d.1).collect();
    let mut st = c.prepare(&format!("SELECT {bucket}, type, user_hash, session_id, {} FROM signal WHERE {filter}", dims.join(", ")))?;
    let mut rows = st.query(args)?;
    let mut b = Breakdown { dims: (0..DIMS.len()).map(|_| HashMap::new()).collect(), ..Default::default() };
    let (mut users, mut sessions) = (HashMap::<String, u32>::new(), HashMap::<String, u32>::new());
    // Ids instead of strings in the per-group sets; a string is copied only the first time it is seen.
    fn id(ids: &mut HashMap<String, u32>, s: Option<&str>) -> Option<u32> {
        let s = s?;
        if let Some(i) = ids.get(s) { return Some(*i); }
        let i = ids.len() as u32;
        ids.insert(s.to_string(), i);
        Some(i)
    }
    fn add(m: &mut HashMap<String, Tally>, k: &str, user: Option<u32>, session: Option<u32>) {
        let t = match m.get_mut(k) { Some(t) => t, None => m.entry(k.to_string()).or_default() };
        t.events += 1;
        if let Some(u) = user { t.users.insert(u); }
        if let Some(s) = session { t.sessions.insert(s); }
    }
    while let Some(r) = rows.next()? {
        let text = |i: usize| r.get_ref(i).and_then(|v| v.as_str_or_null().map_err(Into::into));
        let (user, session) = (id(&mut users, text(2)?), id(&mut sessions, text(3)?));
        add(&mut b.series, text(0)?.unwrap_or(""), user, session);
        add(&mut b.types, text(1)?.unwrap_or(""), user, None);
        for (i, m) in b.dims.iter_mut().enumerate() {
            add(m, text(4 + i)?.unwrap_or(""), user, None);
        }
        b.total.events += 1;
        if let Some(u) = user { b.total.users.insert(u); }
        if let Some(s) = session { b.total.sessions.insert(s); }
    }
    Ok(b)
}

async fn stats(State(st): S, Path(id): Path<String>, Query(p): Query<HashMap<String, String>>) -> R {
    let Win { since, test, fmt, tz_sec, os } = win(&p);
    let (hour_ago, other) = (now_ms() - 3_600_000, 1 - test);
    let out = with_db(&st, move |c| {
        // `n` is the number of the platform placeholder; every query binds `os` as its last parameter.
        let w = |n: usize| format!("app_id=?1 AND ts>=?2 AND is_test=?3 AND (?{n} IS NULL OR os = ?{n})");
        let b = breakdown(c, "strftime(?4, ts/1000 + ?5, 'unixepoch')", &w(6), &[&id, &since, &test, &fmt, &tz_sec, &os])?;
        let mut series: Vec<(&String, &Tally)> = b.series.iter().collect();
        series.sort_by_key(|s| s.0);
        let series: Vec<Value> = series.into_iter().map(|(t, s)| json!({ "t": t, "events": s.events, "users": s.users() })).collect();
        let top = top_events(&b.types, &watched(c, &id)?);
        let mut dims = Map::new();
        for ((name, _), m) in DIMS.iter().zip(&b.dims) {
            let rows = Breakdown::top(m, true, 8).into_iter().map(|(k, t)| json!({ "v": k, "users": t.users(), "events": t.events })).collect();
            dims.insert(name.to_string(), Value::Array(rows));
        }
        // 最近 1 小时的用户数(接入调试用);另一种数据类型(正式/测试)里有多少事件,用于提示
        let last_hour = q(c, &format!("SELECT COUNT(DISTINCT user_hash) n FROM signal WHERE {}", w(4)), &[&id, &hour_ago, &test, &os])?;
        let hidden = q(c, &format!("SELECT COUNT(*) n FROM signal WHERE {}", w(4)), &[&id, &since, &other, &os])?;
        let totals = json!({ "events": b.total.events, "users": b.total.users(), "sessions": b.total.sessions() });
        Ok(json!({ "totals": totals, "series": series, "top": top, "dims": dims,
                   "last_hour_users": last_hour[0]["n"], "other_events": hidden[0]["n"] }))
    }).await?;
    Ok(Json(out))
}

/// 页头的三个数字:用户数、最常用的 SDK、错误数(最近 90 天正式数据)。
async fn summary(State(st): S, Path(id): Path<String>) -> R {
    let since = now_ms() - 90 * 86_400_000;
    let out = with_db(&st, move |c| {
        let w = "FROM signal WHERE app_id=?1 AND ts>=?2 AND is_test=0";
        let users = q(c, &format!("SELECT COUNT(DISTINCT user_hash) n {w}"), &[&id, &since])?;
        let sdk = q(c, &format!("SELECT sdk {w} AND sdk IS NOT NULL AND sdk <> '' GROUP BY sdk ORDER BY COUNT(*) DESC LIMIT 1"), &[&id, &since])?;
        let errs = q(c, &format!("SELECT COUNT(*) n {w} AND type=?3"), &[&id, &since, &ERR_TYPE])?;
        Ok(json!({ "users": users[0]["n"], "sdk": sdk.first().map(|r| r["sdk"].clone()), "errors": errs[0]["n"] }))
    }).await?;
    Ok(Json(out))
}

/// Platforms (the `os` column) seen in the last 90 days, for the platform filter.
async fn platforms(State(st): S, Path(id): Path<String>) -> R {
    let since = now_ms() - 90 * 86_400_000;
    let rows = with_db(&st, move |c| q(c,
        "SELECT os, COUNT(DISTINCT user_hash) users, COUNT(*) events FROM signal
         WHERE app_id=?1 AND ts>=?2 AND os IS NOT NULL AND os <> '' GROUP BY os ORDER BY users DESC LIMIT 12", &[&id, &since])).await?;
    Ok(Json(Value::Array(rows)))
}

/// Values of the app's mark parameter seen in the last 90 days (live and test data), for the events page's filter and legend.
async fn mark_values(State(st): S, Path(id): Path<String>) -> R {
    let since = now_ms() - 90 * 86_400_000;
    let rows = with_db(&st, move |c| {
        let Some(path) = mark_path(c, &id)? else { return Ok(vec![]) };
        q(c, "SELECT v, COUNT(DISTINCT user_hash) users, COUNT(*) events FROM
                (SELECT CAST(json_extract(payload, ?3) AS TEXT) v, user_hash FROM signal WHERE app_id=?1 AND ts>=?2)
              WHERE v IS NOT NULL AND v <> '' GROUP BY v ORDER BY users DESC LIMIT 20", &[&id, &since, &path])
    }).await?;
    Ok(Json(Value::Array(rows)))
}

async fn event_types(State(st): S, Path(id): Path<String>, Query(p): Query<HashMap<String, String>>) -> R {
    let Win { since, test, os, .. } = win(&p);
    let rows = with_db(&st, move |c| q(c,
        "SELECT type, COUNT(DISTINCT user_hash) users, COUNT(*) events, MAX(ts) last_ts
         FROM signal WHERE app_id=?1 AND ts>=?2 AND is_test=?3 AND (?4 IS NULL OR os = ?4) GROUP BY type ORDER BY events DESC LIMIT 500",
        &[&id, &since, &test, &os])).await?;
    Ok(Json(Value::Array(rows)))
}

/// 新用户(按用户在已存储数据里的首次出现时间)与活跃用户。
async fn users(State(st): S, Path(id): Path<String>, Query(p): Query<HashMap<String, String>>) -> R {
    let Win { since, test, fmt, tz_sec, os } = win(&p);
    let out = with_db(&st, move |c| {
        let new = q(c, "SELECT strftime(?4, f/1000 + ?5, 'unixepoch') t, COUNT(*) users FROM
                (SELECT MIN(ts) f FROM signal WHERE app_id=?1 AND is_test=?3 AND user_hash IS NOT NULL AND (?6 IS NULL OR os = ?6) GROUP BY user_hash)
              WHERE f >= ?2 GROUP BY t ORDER BY t", &[&id, &since, &test, &fmt, &tz_sec, &os])?;
        let active = q(c, "SELECT strftime(?4, ts/1000 + ?5, 'unixepoch') t, COUNT(DISTINCT user_hash) users
              FROM signal WHERE app_id=?1 AND ts>=?2 AND is_test=?3 AND (?6 IS NULL OR os = ?6) GROUP BY t ORDER BY t", &[&id, &since, &test, &fmt, &tz_sec, &os])?;
        Ok(json!({ "new": new, "active": active }))
    }).await?;
    Ok(Json(out))
}

/// 按周的留存队列:最近 8 个周,每个队列在之后各周仍活跃的用户数。周从周一起算(按浏览器时区)。
async fn retention(State(st): S, Path(id): Path<String>, Query(p): Query<HashMap<String, String>>) -> R {
    let Win { test, tz_sec, os, .. } = win(&p);
    Ok(Json(with_db(&st, move |c| retention_query(c, &id, test, tz_sec, &os)).await?))
}

/// One pass over the app's events: `w` is each user's weeks (first and last event in each), and a window over a
/// user's weeks gives their first week. Do not join a per-user "first seen" set back to the events instead: SQLite
/// runs that join as a nested scan with no index, which grows with the square of the users (seconds at 20k events).
const RETENTION_SQL: &str =
    "WITH w AS (SELECT user_hash, (ts + ?3 + ?6) / ?7 AS wk, MIN(ts) t0, MAX(ts) t1 FROM signal
                WHERE app_id=?1 AND is_test=?2 AND user_hash IS NOT NULL AND (?8 IS NULL OR os = ?8) GROUP BY user_hash, wk),
          u AS (SELECT wk, t1, (MIN(t0) OVER (PARTITION BY user_hash) + ?3 + ?6) / ?7 AS cohort FROM w)
     SELECT cohort, wk - cohort AS n, COUNT(*) users FROM u
     WHERE t1 >= ?4 AND cohort >= ?5 AND wk >= cohort GROUP BY cohort, n ORDER BY cohort, n";

/// Shared with the read API (`/r/v1/overview`).
pub(crate) fn retention_query(c: &Connection, id: &str, test: i64, tz_sec: i64, os: &Option<String>) -> rusqlite::Result<Value> {
    const WEEK: i64 = 7 * 86_400_000;
    const MON: i64 = 3 * 86_400_000; // unix 纪元是周四,偏移 3 天后按周一分周
    let tz = tz_sec * 1000;
    let cur = (now_ms() + tz + MON) / WEEK;
    let first_cohort = cur - 7;
    let active_since = now_ms() - 9 * WEEK;
    let rows = q(c, RETENTION_SQL, &[&id, &test, &tz, &active_since, &first_cohort, &MON, &WEEK, &os])?;
    Ok(json!({ "rows": rows, "week_ms": WEEK, "mon_ms": MON }))
}

/// 各 App 版本的用户数随时间变化(客户端取前 8 个版本画堆叠图)。
async fn versions(State(st): S, Path(id): Path<String>, Query(p): Query<HashMap<String, String>>) -> R {
    let Win { since, test, fmt, tz_sec, os } = win(&p);
    let rows = with_db(&st, move |c| q(c,
        "SELECT strftime(?4, ts/1000 + ?5, 'unixepoch') t, COALESCE(NULLIF(app_version,''),'') v, COUNT(DISTINCT user_hash) users
         FROM signal WHERE app_id=?1 AND ts>=?2 AND is_test=?3 AND (?6 IS NULL OR os = ?6) GROUP BY t, v ORDER BY t",
        &[&id, &since, &test, &fmt, &tz_sec, &os])).await?;
    Ok(Json(Value::Array(rows)))
}

/// SDK 预设错误事件(`TelemetryDeck.Error.occurred`):趋势、按错误 id 汇总。
async fn errors(State(st): S, Path(id): Path<String>, Query(p): Query<HashMap<String, String>>) -> R {
    let Win { since, test, fmt, tz_sec, os } = win(&p);
    let out = with_db(&st, move |c| {
        let w = |n: usize| format!("FROM signal WHERE app_id=?1 AND ts>=?2 AND is_test=?3 AND type=?4 AND (?{n} IS NULL OR os = ?{n})");
        let series = q(c, &format!("SELECT strftime(?5, ts/1000 + ?6, 'unixepoch') t, COUNT(*) events, COUNT(DISTINCT user_hash) users {} GROUP BY t ORDER BY t", w(7)),
            &[&id, &since, &test, &ERR_TYPE, &fmt, &tz_sec, &os])?;
        let top = q(c, &format!("SELECT json_extract(payload,'$.\"TelemetryDeck.Error.id\"') err_id,
                json_extract(payload,'$.\"TelemetryDeck.Error.category\"') err_category,
                MAX(json_extract(payload,'$.\"TelemetryDeck.Error.message\"')) err_message,
                COUNT(*) events, COUNT(DISTINCT user_hash) users, MAX(ts) last_ts
             {} GROUP BY err_id, err_category ORDER BY events DESC LIMIT 100", w(5)), &[&id, &since, &test, &ERR_TYPE, &os])?;
        Ok(json!({ "series": series, "top": top }))
    }).await?;
    Ok(Json(out))
}

async fn events(State(st): S, Path(id): Path<String>, Query(p): Query<HashMap<String, String>>) -> R {
    // Case-insensitive substring of the event name.
    let kind = p.get("type").filter(|t| !t.is_empty()).cloned();
    let before = p.get("before").and_then(|b| b.parse::<i64>().ok());
    let limit: i64 = p.get("limit").and_then(|l| l.parse().ok()).unwrap_or(100).clamp(1, 500);
    let os = platform(&p);
    // One user's events (a hash or its first characters), e.g. from a record in the Tables page.
    let user = p.get("user").filter(|u| !u.is_empty() && u.len() <= 64 && u.bytes().all(|b| b.is_ascii_hexdigit())).map(|u| u.to_ascii_lowercase());
    // One value of the app's mark parameter; ignored when the app has none.
    let mark = p.get("mark").filter(|m| !m.is_empty() && m.chars().count() <= 200).cloned();
    // 0 = live only, 1 = test only, otherwise both.
    let test = p.get("test").and_then(|t| t.parse::<i64>().ok()).filter(|t| matches!(t, 0 | 1));
    let rows = with_db(&st, move |c| {
        let path = if mark.is_some() { mark_path(c, &id)? } else { None };
        let mark = mark.filter(|_| path.is_some());
        q(c,
        "SELECT id, ts, type, user_hash, session_id, float_value, is_test, app_version, os, os_version,
                device_model, locale, country, city, payload
         FROM signal WHERE app_id=?1 AND (?2 IS NULL OR instr(lower(type), lower(?2)) > 0) AND (?3 IS NULL OR id<?3) AND (?5 IS NULL OR os = ?5)
           AND (?6 IS NULL OR substr(user_hash, 1, length(?6)) = ?6) AND (?7 IS NULL OR CAST(json_extract(payload, ?8) AS TEXT) = ?7)
           AND (?9 IS NULL OR is_test = ?9)
         ORDER BY id DESC LIMIT ?4", &[&id, &kind, &before, &limit, &os, &user, &mark, &path, &test])
    }).await?;
    Ok(Json(Value::Array(rows)))
}

// ---------- test-data rules (testrules.rs) ----------

/// The rules, newest first, with the users and events each one covers (an event under two rules counts for both).
async fn test_rules(State(st): S, Path(id): Path<String>) -> R {
    let rows = with_db(&st, move |c| q(c, &format!(
        "SELECT r.id, r.user_hash, r.device_model, r.screen, r.created_at, COUNT(s.id) events, COUNT(DISTINCT s.user_hash) users,
           (SELECT device_model FROM signal WHERE app_id = r.app_id AND test_by_rule = 1 AND user_hash = r.user_hash ORDER BY id DESC LIMIT 1) user_device
         FROM test_rule r LEFT JOIN signal s ON s.app_id = ?1 AND s.test_by_rule = 1 AND {}
         WHERE r.app_id = ?1 GROUP BY r.id ORDER BY r.id DESC", testrules::MATCH_SQL), &[&id])).await?;
    Ok(Json(Value::Array(rows)))
}

fn is_hash(u: &str, len: std::ops::RangeInclusive<usize>) -> bool {
    len.contains(&u.len()) && u.bytes().all(|b| b.is_ascii_hexdigit())
}

/// What marking a user (a hash or its first characters) as a test user would do, and the rules that already cover it.
async fn test_user(State(st): S, Path((id, user)): Path<(String, String)>) -> R {
    if !is_hash(&user, 1..=64) { return Err(E(StatusCode::BAD_REQUEST)); }
    let out = with_db(&st, move |c| {
        let user = user.to_ascii_lowercase();
        let full: Option<String> = c.query_row("SELECT user_hash FROM signal WHERE app_id=?1 AND substr(user_hash, 1, length(?2)) = ?2 ORDER BY id DESC LIMIT 1",
            [&id, &user], |r| r.get(0)).optional()?;
        let Some(full) = full else { return Ok(None) };
        let live: i64 = c.query_row("SELECT COUNT(*) FROM signal WHERE app_id=? AND user_hash=? AND is_test=0", [&id, &full], |r| r.get(0))?;
        let device = c.query_row(&format!("SELECT device_model, CAST({} AS TEXT) FROM signal WHERE app_id=? AND user_hash=? AND device_model<>'' ORDER BY id DESC LIMIT 1", testrules::SCREEN_SQL),
            [&id, &full], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))).optional()?;
        let device = match device {
            None => Value::Null,
            Some((model, screen)) => {
                let (users, events): (i64, i64) = c.query_row(&format!("SELECT COUNT(DISTINCT user_hash), COUNT(*) FROM signal
                    WHERE app_id=?1 AND is_test=0 AND device_model=?2 AND (?3 IS NULL OR {} = ?3)", testrules::SCREEN_SQL),
                    rusqlite::params![id, model, screen], |r| Ok((r.get(0)?, r.get(1)?)))?;
                json!({ "model": model, "screen": screen, "users": users, "events": events })
            }
        };
        let rules = q(c, &format!("SELECT DISTINCT r.id, r.user_hash, r.device_model FROM test_rule r JOIN signal s ON s.app_id = ?1 AND s.user_hash = ?2 AND {}",
            testrules::MATCH_SQL), &[&id, &full])?;
        Ok(Some(json!({ "user_hash": full, "live_events": live, "device": device, "rules": rules })))
    }).await?;
    out.map(Json).ok_or(E(StatusCode::NOT_FOUND))
}

#[derive(Deserialize)]
struct TestRuleBody {
    /// The full user hash.
    user: String,
    /// Set to mark every user on this device instead of only `user`.
    device_model: Option<String>,
    screen: Option<String>,
}

async fn test_rule_add(State(st): S, Path(id): Path<String>, Json(b): Json<TestRuleBody>) -> R {
    let bad = |v: &Option<String>| v.as_ref().is_some_and(|v| v.is_empty() || v.len() > 1024);
    if !is_hash(&b.user, 64..=64) || bad(&b.device_model) || bad(&b.screen) || (b.screen.is_some() && b.device_model.is_none()) {
        return Err(E(StatusCode::BAD_REQUEST));
    }
    let changed = with_db(&st, move |c| {
        if c.query_row("SELECT 1 FROM app WHERE id=?", [&id], |_| Ok(())).optional()?.is_none() { return Ok(None); }
        let user = b.user.to_ascii_lowercase();
        let mut n = 0;
        if b.device_model.is_some() {
            if !testrules::add(c, &id, None, b.device_model.as_deref(), b.screen.as_deref())? { return Ok(None); }
            n = testrules::resync(c, &id)?;
        }
        // With a device rule the user needs its own only if some of its events come from elsewhere.
        let rest: i64 = c.query_row("SELECT COUNT(*) FROM signal WHERE app_id=? AND user_hash=? AND is_test=0", [&id, &user], |r| r.get(0))?;
        if b.device_model.is_none() || rest > 0 {
            if !testrules::add(c, &id, Some(&user), None, None)? { return Ok(None); }
            n += testrules::resync(c, &id)?;
        }
        Ok(Some(n))
    }).await?;
    changed.map(|n| Json(json!({ "changed": n }))).ok_or(E(StatusCode::BAD_REQUEST))
}

async fn test_rule_remove(State(st): S, Path((id, rid)): Path<(String, i64)>) -> R {
    let n = with_db(&st, move |c| {
        c.execute("DELETE FROM test_rule WHERE id=? AND app_id=?", rusqlite::params![rid, id])?;
        testrules::resync(c, &id)
    }).await?;
    Ok(Json(json!({ "changed": n })))
}

// ---------- tables and records (DESIGN.md §10) ----------

/// Parses the JSON text columns that SQLite hands back as strings.
fn json_cols(mut rows: Vec<Value>, cols: &[&str]) -> Vec<Value> {
    for r in &mut rows {
        for c in cols {
            if let Some(s) = r[*c].as_str() {
                r[*c] = serde_json::from_str(s).unwrap_or(Value::Null);
            }
        }
    }
    rows
}

async fn tables_list(State(st): S, Path(id): Path<String>) -> R {
    let (tables, usage) = with_db(&st, move |c| {
        let tables = q(c,
            "SELECT t.id, t.title, t.mode, t.fields, t.record_count, t.bytes, t.retention_days, t.created_at,
               (SELECT max(created_at) FROM record WHERE table_id = t.id) AS last_ts,
               (SELECT json_group_array(json_object('base_id', base_id, 'name', name)) FROM record_table_name WHERE table_id = t.id) AS names
             FROM record_table t WHERE t.app_id = ? ORDER BY t.created_at", &[&id])?;
        let usage = q(c,
            "SELECT (SELECT coalesce(sum(record_count), 0) FROM record_table WHERE app_id = app.id) AS records,
               (SELECT coalesce(sum(bytes), 0) FROM record_table WHERE app_id = app.id) AS bytes,
               record_limit, record_bytes_limit, auto_create_tables
             FROM app WHERE id = ?", &[&id])?;
        Ok((tables, usage))
    }).await?;
    let usage = usage.into_iter().next().ok_or(E(StatusCode::NOT_FOUND))?;
    Ok(Json(json!({ "tables": json_cols(tables, &["fields", "names"]), "usage": usage })))
}

#[derive(Deserialize)]
struct TableBody {
    title: Option<String>,
    /// "open" or "strict" (locking keeps the current fields)
    mode: Option<String>,
    /// days to keep records; 0 = forever
    retention_days: Option<i64>,
}

async fn table_update(State(st): S, Path((id, tid)): Path<(String, String)>, Json(b): Json<TableBody>) -> R {
    if b.mode.as_deref().is_some_and(|m| m != "open" && m != "strict") || b.title.as_ref().is_some_and(|t| t.chars().count() > 100)
        || b.retention_days.is_some_and(|d| !(0..=36500).contains(&d)) {
        return Err(E(StatusCode::BAD_REQUEST));
    }
    let n = with_db(&st, move |c| {
        let mut n = 0;
        if let Some(m) = &b.mode {
            n += c.execute("UPDATE record_table SET mode=? WHERE id=? AND app_id=?", [m, &tid, &id])?;
        }
        if let Some(t) = &b.title {
            let t = t.trim();
            n += c.execute("UPDATE record_table SET title=? WHERE id=? AND app_id=?", rusqlite::params![(!t.is_empty()).then_some(t), tid, id])?;
        }
        if let Some(d) = b.retention_days {
            n += c.execute("UPDATE record_table SET retention_days=? WHERE id=? AND app_id=?", rusqlite::params![(d > 0).then_some(d), tid, id])?;
        }
        Ok(n)
    }).await?;
    if n == 0 { Err(E(StatusCode::NOT_FOUND)) } else { Ok(Json(json!({}))) }
}

/// Newest first, 100 per page; `before=<created_at>.<id>` continues after the last row of the previous page.
/// Newest first, 100 per page. Optional filters: `field` + `value` (see `records::field_match`) and `user` (a user
/// hash or its first characters, as shown in the grid).
async fn table_records(State(st): S, Path((id, tid)): Path<(String, String)>, Query(p): Query<HashMap<String, String>>) -> RR {
    let test: i64 = p.get("test").and_then(|v| v.parse().ok()).unwrap_or(0);
    let before = p.get("before").and_then(|v| v.split_once('.')).and_then(|(ts, rid)| Some((ts.parse::<i64>().ok()?, rid.to_string())));
    let field = p.get("field").filter(|f| !f.is_empty()).cloned();
    let value = p.get("value").cloned().unwrap_or_default();
    let user = p.get("user").filter(|u| !u.is_empty()).cloned();
    if user.as_ref().is_some_and(|u| u.len() > 64 || !u.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err((StatusCode::BAD_REQUEST, Json(json!({ "error": "user is a user hash (hex)" }))).into_response());
    }
    let rows = records_op(&st, move |c| {
        let defs = records::table_defs(c, &id, &tid)?;
        let mut sql = String::from("SELECT id, created_at, is_test, user_hash, session_id, country, city, fields FROM record WHERE table_id = ? AND is_test = ?");
        let mut args: Vec<SqlValue> = vec![tid.into(), test.into()];
        if let Some(f) = field {
            let (cond, a) = records::field_match(&defs, "fields", &f, &value).map_err(records::AdminErr::Bad)?;
            sql += &format!(" AND {cond}");
            args.extend(a);
        }
        if let Some(u) = user {
            sql += " AND substr(user_hash, 1, ?) = ?";
            args.extend([SqlValue::Integer(u.len() as i64), SqlValue::Text(u.to_ascii_lowercase())]);
        }
        if let Some((ts, rid)) = before {
            sql += " AND (created_at, id) < (?, ?)";
            args.extend([SqlValue::Integer(ts), SqlValue::Text(rid)]);
        }
        sql += " ORDER BY created_at DESC, id DESC LIMIT 100";
        let refs: Vec<&dyn ToSql> = args.iter().map(|a| a as &dyn ToSql).collect();
        Ok(q(c, &sql, &refs)?)
    }).await?;
    Ok(Json(Value::Array(json_cols(rows, &["fields"]))))
}

/// Admin record operations answer validation errors with `400 {"error": "<message>"}`, which the UI shows as is.
type RR = Result<Json<Value>, Response>;

async fn records_op<T: Send + 'static>(st: &Arc<AppState>, f: impl FnOnce(&Connection) -> records::AdminResult<T> + Send + 'static) -> Result<T, Response> {
    let st = st.clone();
    let r = tokio::task::spawn_blocking(move || f(&st.db.lock().unwrap())).await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    r.map_err(admin_err)
}

fn admin_err(e: records::AdminErr) -> Response {
    match e {
        records::AdminErr::NotFound => StatusCode::NOT_FOUND.into_response(),
        records::AdminErr::Bad(m) => (StatusCode::BAD_REQUEST, Json(json!({ "error": m }))).into_response(),
        records::AdminErr::Db(e) => E::from(e).into_response(),
    }
}

/// Reads that walk a whole table (summaries, exports) get their own connection, so they never hold the shared
/// admin connection; WAL lets them run alongside the writer.
async fn records_read<T: Send + 'static>(st: &Arc<AppState>, f: impl FnOnce(&Connection) -> records::AdminResult<T> + Send + 'static) -> Result<T, Response> {
    let path = st.db_path.clone();
    let r = tokio::task::spawn_blocking(move || f(&crate::db::open(&path)?)).await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    r.map_err(admin_err)
}

#[derive(Deserialize)]
struct ImportBody {
    base_id: String,
    table: String,
    records: Vec<records::ImportRecord>,
}

/// Imports records from another service (scripts/import_airtable.py), keeping their ids and creation times.
async fn records_import(State(st): S, Path(id): Path<String>, Json(b): Json<ImportBody>) -> RR {
    let st = st.clone();
    let exists = with_db(&st, { let id = id.clone(); move |c| Ok(!q(c, "SELECT 1 FROM app WHERE id=?", &[&id])?.is_empty()) }).await.map_err(IntoResponse::into_response)?;
    if !exists {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    let r = tokio::task::spawn_blocking(move || records::import(&mut st.db.lock().unwrap(), &id, &b.base_id, &b.table, b.records))
        .await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    let (stored, skipped) = r.map_err(admin_err)?;
    Ok(Json(json!({ "stored": stored, "skipped": skipped })))
}

async fn table_delete(State(st): S, Path((id, tid)): Path<(String, String)>) -> RR {
    records_op(&st, move |c| records::delete_table(c, &id, &tid)).await?;
    Ok(Json(json!({})))
}

async fn field_put(State(st): S, Path((id, tid)): Path<(String, String)>, Json(f): Json<records::FieldDef>) -> RR {
    let fields = records_op(&st, move |c| records::put_field(c, &id, &tid, f)).await?;
    Ok(Json(json!({ "fields": fields })))
}

async fn field_delete(State(st): S, Path((id, tid)): Path<(String, String)>, Query(p): Query<HashMap<String, String>>) -> RR {
    let name = p.get("name").cloned().ok_or_else(|| StatusCode::BAD_REQUEST.into_response())?;
    records_op(&st, move |c| records::delete_field(c, &id, &tid, &name)).await?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct RecordBody {
    fields: Map<String, Value>,
}

async fn record_edit(State(st): S, Path((id, tid, rid)): Path<(String, String, String)>, Json(b): Json<RecordBody>) -> RR {
    let fields = records_op(&st, move |c| records::edit_record(c, &id, &tid, &rid, b.fields)).await?;
    Ok(Json(json!({ "fields": fields })))
}

#[derive(Deserialize)]
struct NameBody {
    base_id: String,
    name: String,
}

async fn name_add(State(st): S, Path((id, tid)): Path<(String, String)>, Json(b): Json<NameBody>) -> RR {
    records_op(&st, move |c| records::add_name(c, &id, &tid, &b.base_id, &b.name)).await?;
    Ok(Json(json!({})))
}

async fn name_remove(State(st): S, Path((id, tid)): Path<(String, String)>, Query(b): Query<NameBody>) -> RR {
    records_op(&st, move |c| records::remove_name(c, &id, &tid, &b.base_id, &b.name)).await?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct MergeBody {
    from: String,
}

async fn table_merge(State(st): S, Path((id, tid)): Path<(String, String)>, Json(b): Json<MergeBody>) -> RR {
    records_op(&st, move |c| records::merge(c, &id, &tid, &b.from)).await?;
    Ok(Json(json!({})))
}

async fn table_summary(State(st): S, Path((id, tid)): Path<(String, String)>, Query(p): Query<HashMap<String, String>>) -> RR {
    let test = p.get("test").is_some_and(|v| v == "1");
    Ok(Json(records_read(&st, move |c| records::summary(c, &id, &tid, test)).await?))
}

async fn table_export(State(st): S, Path((id, tid)): Path<(String, String)>, Query(p): Query<HashMap<String, String>>) -> Result<Response, Response> {
    let test = p.get("test").is_some_and(|v| v == "1");
    let file: String = tid.chars().filter(char::is_ascii_alphanumeric).collect();
    // The file is streamed in chunks; the first one (or the error, e.g. 404) arrives before the response starts.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<String, records::AdminErr>>(4);
    let path = st.db_path.clone();
    tokio::task::spawn_blocking(move || {
        let r = crate::db::open(&path).map_err(records::AdminErr::from).and_then(|c| records::export_csv(&c, &id, &tid, test, |chunk| tx.blocking_send(Ok(chunk)).is_ok()));
        if let Err(e) = r {
            let _ = tx.blocking_send(Err(e));
        }
    });
    let first = match rx.recv().await {
        Some(Ok(chunk)) => chunk,
        Some(Err(e)) => return Err(admin_err(e)),
        None => return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    };
    // An error after the first chunk aborts the download instead of ending it as if the file were complete.
    let rest = futures_util::stream::unfold(rx, |mut rx| async move {
        match rx.recv().await? {
            Ok(chunk) => Some((Ok(chunk), rx)),
            Err(_) => {
                tracing::error!("records export failed part-way");
                Some((Err(std::io::Error::other("export failed")), rx))
            }
        }
    });
    let body = axum::body::Body::from_stream(futures_util::StreamExt::chain(futures_util::stream::once(async { Ok::<_, std::io::Error>(first) }), rest));
    Ok(([(header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{file}{}.csv\"", if test { "-test" } else { "" }))], body).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        crate::db::init(&c).unwrap();
        c.execute("INSERT INTO app(id,name,created_at) VALUES('a','n',1)", []).unwrap();
        c
    }

    #[test]
    fn retention_counts_returning_users() {
        let c = db();
        let (now, week) = (now_ms(), 7 * 86_400_000);
        for (user, ts) in [("u1", now - week), ("u1", now), ("u2", now)] {
            c.execute("INSERT INTO signal(app_id,ts,received_at,type,user_hash) VALUES('a',?1,?1,'t',?2)", params![ts, user]).unwrap();
        }
        let rows = retention_query(&c, "a", 0, 0, &None).unwrap()["rows"].clone();
        let got: Vec<(i64, i64)> = rows.as_array().unwrap().iter().map(|r| (r["n"].as_i64().unwrap(), r["users"].as_i64().unwrap())).collect();
        // u1's cohort: week 0 and week 1; u2's cohort (this week): week 0.
        assert_eq!(got, [(0, 1), (1, 1), (0, 1)]);
    }

    /// `n` events of `users` users over the last `days` days: users join one after another (user k some time after
    /// user k-1) and come back at scattered times after that, on mixed platforms; every 7th user sends test data.
    fn fill(c: &Connection, n: i64, users: i64, days: i64) {
        c.execute(
            "WITH RECURSIVE s(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM s WHERE i < ?2 - 1),
                  e AS (SELECT i, i * 104729 % ?3 AS u FROM s)
             INSERT INTO signal(app_id,ts,received_at,type,user_hash,os,is_test)
             SELECT 'a', ?1 - (?4 * 24 - u * ?4 * 24 / ?3) * (i * 7919 % 1000) / 1000 * 3600000, ?1, 't', 'u' || u,
                    CASE u % 3 WHEN 0 THEN 'Android' ELSE 'iOS' END, (u % 7 = 0) FROM e",
            params![now_ms(), n, users, days]).unwrap();
    }

    /// The new single pass answers exactly what the straightforward join of first-seen week and active weeks does.
    #[test]
    fn retention_matches_the_join_formulation() {
        const JOIN: &str = "WITH f AS MATERIALIZED (SELECT user_hash, MIN(ts) first_ts FROM signal WHERE app_id=?1 AND is_test=?2 AND user_hash IS NOT NULL AND (?8 IS NULL OR os = ?8) GROUP BY user_hash),
              a AS (SELECT DISTINCT user_hash, (ts + ?3 + ?6) / ?7 AS wk FROM signal WHERE app_id=?1 AND is_test=?2 AND user_hash IS NOT NULL AND ts >= ?4 AND (?8 IS NULL OR os = ?8))
            SELECT (f.first_ts + ?3 + ?6) / ?7 AS cohort, a.wk - (f.first_ts + ?3 + ?6) / ?7 AS n, COUNT(*) users FROM f JOIN a USING (user_hash)
            WHERE cohort >= ?5 AND n >= 0 GROUP BY cohort, n ORDER BY cohort, n";
        let c = db();
        fill(&c, 3000, 300, 120);
        for (test, os, tz_sec) in [(0, None, 0), (1, None, 0), (0, Some("iOS".to_string()), 0), (0, None, 8 * 3600), (0, None, -5 * 3600)] {
            let got = retention_query(&c, "a", test, tz_sec, &os).unwrap();
            let (week, mon, tz) = (got["week_ms"].as_i64().unwrap(), got["mon_ms"].as_i64().unwrap(), tz_sec * 1000);
            let first_cohort = (now_ms() + tz + mon) / week - 7;
            let want = q(&c, JOIN, &[&"a", &test, &tz, &(now_ms() - 9 * week), &first_cohort, &mon, &week, &os]).unwrap();
            assert!(want.len() > 10, "{want:?}");
            assert_eq!(got["rows"], Value::Array(want), "test={test} os={os:?} tz={tz_sec}");
        }
    }

    /// Every breakdown counts what a `COUNT(DISTINCT …)` query per breakdown would.
    #[test]
    fn breakdown_matches_count_distinct() {
        let c = db();
        fill(&c, 3000, 300, 60);
        c.execute("UPDATE signal SET session_id = 's' || (id % 500), app_version = CASE id % 4 WHEN 0 THEN NULL WHEN 1 THEN '' ELSE '1.' || (id % 7) END,
                   type = 't' || (id % 13), user_hash = CASE WHEN id % 50 = 0 THEN NULL ELSE user_hash END", []).unwrap();
        let w = "app_id='a' AND is_test=0";
        let b = breakdown(&c, "strftime('%Y-%m-%d', ts/1000, 'unixepoch')", w, &[]).unwrap();
        let one = |sql: &str| -> Vec<(String, i64, i64)> {
            c.prepare(&format!("{sql} FROM signal WHERE {w} GROUP BY k")).unwrap()
                .query_map([], |r| Ok((r.get::<_, Option<String>>(0)?.unwrap_or_default(), r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect()
        };
        let mine = |m: &HashMap<String, Tally>| -> Vec<(String, i64, i64)> {
            let mut v: Vec<_> = m.iter().map(|(k, t)| (k.clone(), t.events, t.users() as i64)).collect();
            v.sort();
            v
        };
        let (e, u, s): (i64, i64, i64) = c.query_row(&format!("SELECT COUNT(*), COUNT(DISTINCT user_hash), COUNT(DISTINCT session_id) FROM signal WHERE {w}"), [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((b.total.events, b.total.users() as i64, b.total.sessions() as i64), (e, u, s));
        assert_eq!(mine(&b.series), one("SELECT strftime('%Y-%m-%d', ts/1000, 'unixepoch') k, COUNT(*), COUNT(DISTINCT user_hash)"));
        assert_eq!(mine(&b.types), one("SELECT type k, COUNT(*), COUNT(DISTINCT user_hash)"));
        for ((name, expr), m) in DIMS.iter().zip(&b.dims) {
            assert_eq!(mine(m), one(&format!("SELECT COALESCE(NULLIF({expr},''),'') k, COUNT(*), COUNT(DISTINCT user_hash)")), "{name}");
        }
        let top = Breakdown::top(&b.dims[0], true, 3);
        assert_eq!(top.len(), 3);
        assert!(top.windows(2).all(|p| (p[0].1.users(), p[0].1.events) >= (p[1].1.users(), p[1].1.events)));
    }

    /// Joining first-seen users back to their weeks took ~5 s here in debug builds; the single pass stays well under.
    #[test]
    fn retention_stays_fast_with_many_users() {
        let c = db();
        fill(&c, 60_000, 10_000, 42);
        let t = std::time::Instant::now();
        retention_query(&c, "a", 0, 0, &None).unwrap();
        assert!(t.elapsed() < std::time::Duration::from_secs(2), "{:?}", t.elapsed());
    }
}
