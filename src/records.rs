//! Tables and records (DESIGN.md §10): an Airtable-compatible API under `/v0`.
//!
//! `POST /v0/{baseId}/{table}` creates records with a write key, `GET` lists them with a read key. Validation, table
//! creation and the insert run on the writer thread in one transaction (`apply`), so a `200` means the records are stored.

use crate::{AppState, KeyInfo, db::{WriteMsg, now_ms}, ingest::{client_ip, decode_body, header_key, sha256_hex}};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, params_from_iter, types::Value as Sql};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, sync::Arc};

type S = State<Arc<AppState>>;

const MAX_TABLES: i64 = 50;
const MAX_FIELDS: usize = 100;
const MAX_RECORD_FIELDS: usize = 50;
const MAX_BATCH: usize = 100;
const TEXT_MAX: usize = 1024;
const LONG_TEXT_MAX: usize = 10 * 1024;
const MAX_OPTIONS: usize = 100;
/// Per write key and client IP; a full batch (`MAX_BATCH`) must fit.
const RECORDS_PER_MIN: u32 = 120;
const IDEM_MS: i64 = 86_400_000;

// ---------- errors (Airtable's shape) ----------

#[derive(Debug)]
pub struct AtErr {
    status: StatusCode,
    kind: &'static str,
    message: String,
}

impl AtErr {
    fn new(status: StatusCode, kind: &'static str, message: impl Into<String>) -> Self {
        Self { status, kind, message: message.into() }
    }
    fn invalid(kind: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, kind, message)
    }
    fn bad(message: impl Into<String>) -> Self {
        Self::invalid("INVALID_REQUEST_UNKNOWN", message)
    }
}

impl From<rusqlite::Error> for AtErr {
    fn from(e: rusqlite::Error) -> Self {
        if let rusqlite::Error::SqliteFailure(f, _) = &e {
            if f.code == rusqlite::ErrorCode::OperationInterrupted {
                return Self::new(StatusCode::GATEWAY_TIMEOUT, "QUERY_TIMEOUT", "the list took too long and was cancelled; use a smaller pageSize or the default sort");
            }
        }
        tracing::error!("records db: {e}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "SERVER_ERROR", "internal error; the server log has details")
    }
}

impl IntoResponse for AtErr {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": { "type": self.kind, "message": self.message } }))).into_response()
    }
}

// ---------- fields ----------

/// One entry of `record_table.fields`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct FieldDef {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub admin_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_len: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Empty values are not stored, as in Airtable (an unchecked checkbox is empty too).
fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Bool(b) => !b,
        _ => false,
    }
}

/// Open mode: the first value seen for a field decides its type.
fn infer(name: &str, v: &Value) -> Option<FieldDef> {
    let kind = match v {
        Value::String(s) if s.len() > TEXT_MAX => "long_text",
        Value::String(_) => "text",
        Value::Number(_) => "number",
        Value::Bool(_) => "checkbox",
        Value::Array(a) if a.iter().all(Value::is_string) => "multi_select",
        _ => return None,
    };
    Some(FieldDef { name: name.into(), kind: kind.into(), ..Default::default() })
}

fn is_date(s: &str) -> bool {
    let b = s.as_bytes();
    let ymd = b.len() == 10 && b[4] == b'-' && b[7] == b'-' && s.bytes().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
        && (1..=12).contains(&s[5..7].parse::<u32>().unwrap_or(0)) && (1..=31).contains(&s[8..10].parse::<u32>().unwrap_or(0));
    ymd || time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).is_ok()
}

fn is_email(s: &str) -> bool {
    let Some((user, domain)) = s.split_once('@') else { return false };
    s.len() <= 254 && !user.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
        && !domain.contains('@') && !s.contains(char::is_whitespace)
}

/// Checks `v` against the field definition and returns the value to store; `Err` is the reason for the 422.
fn check(f: &FieldDef, v: &Value, typecast: bool) -> Result<Value, String> {
    let text = |v: &Value| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) if typecast => Some(n.to_string()),
        Value::Bool(b) if typecast => Some(b.to_string()),
        _ => None,
    };
    let num = |v: &Value| match v {
        Value::Number(n) => Some(n.clone()),
        Value::String(s) if typecast => {
            let s = s.trim();
            s.parse::<i64>().ok().map(Into::into).or_else(|| s.parse::<f64>().ok().and_then(serde_json::Number::from_f64))
        }
        _ => None,
    };
    let fits = |s: &str, default: usize| {
        let max = f.max_len.unwrap_or(default);
        if s.len() > max { Err(format!("is longer than {max} bytes")) } else { Ok(()) }
    };
    let option = |s: &str| match &f.options {
        Some(o) if !o.iter().any(|x| x == s) => Err(format!("has no option {s:?}")),
        _ => Ok(()),
    };
    match f.kind.as_str() {
        "text" | "long_text" | "email" | "url" => {
            let s = text(v).ok_or("expects text")?;
            fits(&s, if f.kind == "long_text" { LONG_TEXT_MAX } else { TEXT_MAX })?;
            if f.kind == "email" && !is_email(&s) {
                return Err("expects an email address".into());
            }
            if f.kind == "url" && (!(s.starts_with("https://") || s.starts_with("http://")) || s.contains(char::is_whitespace)) {
                return Err("expects an http(s) URL".into());
            }
            Ok(Value::String(s))
        }
        "number" => {
            let n = num(v).ok_or("expects a number")?;
            let x = n.as_f64().filter(|x| x.is_finite()).ok_or("expects a number")?;
            if f.min.is_some_and(|m| x < m) || f.max.is_some_and(|m| x > m) {
                return Err(format!("must be between {} and {}", f.min.map_or("-∞".into(), |m| m.to_string()), f.max.map_or("∞".into(), |m| m.to_string())));
            }
            Ok(Value::Number(n))
        }
        "rating" => {
            let n = num(v).ok_or("expects a whole number")?;
            let i = n.as_i64().or_else(|| n.as_f64().filter(|x| x.fract() == 0.0 && x.abs() < 1e15).map(|x| x as i64)).ok_or("expects a whole number")?;
            let (lo, hi) = (f.min.unwrap_or(1.0), f.max.unwrap_or(5.0));
            if (i as f64) < lo || (i as f64) > hi {
                return Err(format!("must be between {lo} and {hi}"));
            }
            Ok(i.into())
        }
        "checkbox" => match v {
            Value::Bool(b) => Ok(Value::Bool(*b)),
            Value::String(s) if typecast && matches!(s.as_str(), "true" | "1") => Ok(true.into()),
            Value::String(s) if typecast && matches!(s.as_str(), "false" | "0") => Ok(false.into()),
            Value::Number(n) if typecast => Ok(Value::Bool(n.as_f64() != Some(0.0))),
            _ => Err("expects true or false".into()),
        },
        "single_select" => {
            let s = text(v).ok_or("expects one option")?;
            fits(&s, TEXT_MAX)?;
            option(&s)?;
            Ok(Value::String(s))
        }
        "multi_select" => {
            let items: Vec<String> = match v {
                Value::Array(a) => a.iter().map(|x| text(x).ok_or("expects a list of options")).collect::<Result<_, _>>()?,
                Value::String(s) if typecast => s.split(',').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect(),
                _ => return Err("expects a list of options".into()),
            };
            if items.len() > MAX_OPTIONS {
                return Err(format!("takes at most {MAX_OPTIONS} options"));
            }
            for s in &items {
                fits(s, TEXT_MAX)?;
                option(s)?;
            }
            Ok(Value::Array(items.into_iter().map(Value::String).collect()))
        }
        "date" => {
            let s = text(v).ok_or("expects a date")?;
            if !is_date(&s) {
                return Err("expects a date (YYYY-MM-DD or RFC 3339)".into());
            }
            Ok(Value::String(s))
        }
        other => Err(format!("has an unknown type {other:?}")),
    }
}

// ---------- writer side ----------

/// One create request, handed to the writer thread.
pub struct Batch {
    pub app_id: String,
    pub base_id: String,
    pub table: String,
    pub records: Vec<Map<String, Value>>,
    pub typecast: bool,
    pub user_hash: Option<String>,
    pub session_id: Option<String>,
    pub is_test: bool,
    pub place: crate::geo::Place,
    /// (Idempotency-Key, fingerprint of the request)
    pub idem: Option<(String, String)>,
}

#[derive(Debug)]
pub struct Created {
    pub id: String,
    pub created_at: i64,
    pub fields: Map<String, Value>,
}

pub type Outcome = Result<Vec<Created>, AtErr>;

/// `rec` / `tbl` + 14 base62 characters, Airtable's id format.
fn new_id(prefix: &str) -> String {
    const A: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let r: [u8; 14] = rand::random();
    format!("{prefix}{}", r.iter().map(|b| A[*b as usize % A.len()] as char).collect::<String>())
}

fn parse_map(s: &str) -> Map<String, Value> {
    serde_json::from_str(s).unwrap_or_default()
}

fn resolve(c: &Connection, app: &str, base: &str, name: &str) -> rusqlite::Result<Option<String>> {
    c.query_row("SELECT table_id FROM record_table_name WHERE app_id=? AND base_id=? AND name=?", [app, base, name], |r| r.get(0)).optional()
}

fn create_table(c: &Connection, b: &Batch, now: i64) -> Result<String, AtErr> {
    let (auto, n): (bool, i64) = c.query_row(
        "SELECT auto_create_tables, (SELECT COUNT(*) FROM record_table WHERE app_id = app.id) FROM app WHERE id=?",
        [&b.app_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if !auto {
        return Err(AtErr::new(StatusCode::NOT_FOUND, "NOT_FOUND", "no such table, and automatic table creation is turned off for this app"));
    }
    if n >= MAX_TABLES {
        return Err(AtErr::new(StatusCode::NOT_FOUND, "NOT_FOUND", format!("no such table, and this app already has the maximum of {MAX_TABLES} tables")));
    }
    let id = new_id("tbl");
    c.execute("INSERT INTO record_table(id, app_id, created_at) VALUES(?,?,?)", params![id, b.app_id, now])?;
    c.execute("INSERT INTO record_table_name(app_id, base_id, name, table_id) VALUES(?,?,?,?)", params![b.app_id, b.base_id, b.table, id])?;
    Ok(id)
}

fn load(c: &Connection, ids: &[String]) -> Outcome {
    let mut out = Vec::new();
    for id in ids {
        let row: Option<(i64, String)> = c.query_row("SELECT created_at, fields FROM record WHERE id=?", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        if let Some((created_at, f)) = row {
            out.push(Created { id: id.clone(), created_at, fields: parse_map(&f) });
        }
    }
    Ok(out)
}

/// Validates and stores one batch in a single `BEGIN IMMEDIATE` transaction; nothing is written when it fails.
pub fn apply(conn: &mut Connection, b: Batch) -> Outcome {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = now_ms();
    if let Some((key, fp)) = &b.idem {
        let seen: Option<(String, String)> = tx.query_row(
            "SELECT fingerprint, record_ids FROM record_request WHERE app_id=? AND idem_key=? AND created_at > ?",
            params![b.app_id, key, now - IDEM_MS], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        if let Some((seen_fp, ids)) = seen {
            if &seen_fp != fp {
                return Err(AtErr::invalid("IDEMPOTENCY_KEY_REUSED", "this Idempotency-Key was already used for a different request (another body, table or X-TL-* header); use a new key for a new submission"));
            }
            return load(&tx, &serde_json::from_str::<Vec<String>>(&ids).unwrap_or_default());
        }
    }
    let table_id = match resolve(&tx, &b.app_id, &b.base_id, &b.table)? {
        Some(t) => t,
        None => create_table(&tx, &b, now)?,
    };
    let (defs_json, mode): (String, String) = tx.query_row("SELECT fields, mode FROM record_table WHERE id=?", [&table_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let mut defs: Vec<FieldDef> = serde_json::from_str(&defs_json).unwrap_or_default();
    let before = defs.clone();
    let strict = mode == "strict";
    let n = b.records.len();
    let mut rows = Vec::with_capacity(n);
    for (i, rec) in b.records.into_iter().enumerate() {
        let at = |m: String| if n > 1 { format!("record {i}: {m}") } else { m };
        let mut stored = Map::new();
        for (name, v) in rec {
            let idx = match defs.iter().position(|f| f.name == name) {
                Some(idx) => idx,
                None if strict => return Err(AtErr::invalid("UNKNOWN_FIELD_NAME", at(format!("Unknown field name: {name:?} (the table is locked; add the field in the admin UI first)")))),
                None if is_empty(&v) => continue,
                None => {
                    if name.trim().is_empty() || name.len() > 255 {
                        return Err(AtErr::bad(at("field names must be 1 to 255 bytes and not blank".into())));
                    }
                    if defs.len() >= MAX_FIELDS {
                        return Err(AtErr::invalid("INVALID_RECORDS", at(format!("the table already has the maximum of {MAX_FIELDS} fields; {name:?} cannot be added"))));
                    }
                    let f = infer(&name, &v).ok_or_else(|| AtErr::invalid("INVALID_VALUE_FOR_COLUMN", at(format!("Field {name:?} cannot store a JSON object or a list of non-strings"))))?;
                    defs.push(f);
                    defs.len() - 1
                }
            };
            let f = &mut defs[idx];
            if f.admin_only {
                return Err(AtErr::invalid("INVALID_VALUE_FOR_COLUMN", at(format!("Field {name:?} can only be set in the admin UI"))));
            }
            if is_empty(&v) {
                continue;
            }
            // Open mode only ever widens a type: text that receives a longer string becomes long_text.
            if !strict && f.kind == "text" && f.max_len.is_none() && v.as_str().is_some_and(|s| s.len() > TEXT_MAX && s.len() <= LONG_TEXT_MAX) {
                f.kind = "long_text".into();
            }
            let val = check(f, &v, b.typecast).map_err(|m| AtErr::invalid("INVALID_VALUE_FOR_COLUMN", at(format!("Field {name:?} {m}"))))?;
            if !is_empty(&val) {
                stored.insert(name, val);
            }
        }
        if stored.len() > MAX_RECORD_FIELDS {
            return Err(AtErr::invalid("INVALID_RECORDS", at(format!("a record can have at most {MAX_RECORD_FIELDS} non-empty fields"))));
        }
        if let Some(f) = defs.iter().find(|f| f.required && !f.admin_only && !stored.contains_key(&f.name)) {
            return Err(AtErr::invalid("INVALID_VALUE_FOR_COLUMN", at(format!("Field {:?} is required", f.name))));
        }
        rows.push(stored);
    }

    let (limit, bytes_limit): (i64, i64) = tx.query_row("SELECT record_limit, record_bytes_limit FROM app WHERE id=?", [&b.app_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let (count, bytes): (i64, i64) = tx.query_row(
        "SELECT coalesce(sum(record_count), 0), coalesce(sum(bytes), 0) FROM record_table WHERE app_id=?", [&b.app_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let texts: Vec<String> = rows.iter().map(|r| Value::Object(r.clone()).to_string()).collect();
    let add: i64 = texts.iter().map(|s| s.len() as i64).sum();
    if count + rows.len() as i64 > limit || bytes + add > bytes_limit {
        return Err(AtErr::invalid("RECORD_LIMIT_REACHED", format!(
            "this app has reached its record quota ({count} of {limit} records, {bytes} of {bytes_limit} bytes); the admin can raise it in the app's settings")));
    }

    let mut out = Vec::with_capacity(rows.len());
    {
        let mut st = tx.prepare(
            "INSERT INTO record(id, table_id, created_at, updated_at, source, user_hash, session_id, is_test, country, region, city, fields)
             VALUES(?,?,?,?,'client',?,?,?,?,?,?,?)")?;
        for (fields, text) in rows.into_iter().zip(texts) {
            let id = new_id("rec");
            st.execute(params![id, table_id, now, now, b.user_hash, b.session_id, b.is_test, b.place.0, b.place.1, b.place.2, text])?;
            out.push(Created { id, created_at: now, fields });
        }
    }
    let defs_json = (defs != before).then(|| serde_json::to_string(&defs).unwrap_or_default());
    tx.execute(
        "UPDATE record_table SET record_count = record_count + ?, bytes = bytes + ?, fields = coalesce(?, fields) WHERE id = ?",
        params![out.len() as i64, add, defs_json, table_id])?;
    if let Some((key, fp)) = &b.idem {
        let ids: Vec<&str> = out.iter().map(|c| c.id.as_str()).collect();
        tx.execute(
            "INSERT OR REPLACE INTO record_request(app_id, idem_key, fingerprint, record_ids, created_at) VALUES(?,?,?,?,?)",
            params![b.app_id, key, fp, serde_json::to_string(&ids).unwrap_or_default(), now])?;
    }
    tx.commit()?;
    Ok(out)
}

// ---------- HTTP ----------

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v0/{base}/{table}", get(list).post(create).patch(unsupported).put(unsupported).delete(unsupported))
        .route("/v0/{base}/{table}/{*rest}", any(not_found))
        .route("/v0/{base}", any(not_found))
        .route("/v0", any(not_found))
        .route("/v0/", any(not_found))
        .layer(middleware::from_fn(cors))
}

/// Bearer keys, no cookies: any origin may call `/v0`, which is what a survey page on another site needs.
async fn cors(req: Request, next: Next) -> Response {
    let mut r = if req.method() == Method::OPTIONS { StatusCode::NO_CONTENT.into_response() } else { next.run(req).await };
    let h = r.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST"));
    h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("Authorization, Content-Type, Idempotency-Key, X-TL-User, X-TL-Session, X-TL-Test"));
    h.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400"));
    r
}

async fn not_found() -> AtErr {
    AtErr::new(StatusCode::NOT_FOUND, "NOT_FOUND", "only /v0/{baseId}/{tableIdOrName} exists here (create and list); single records and the meta API are not available")
}

async fn unsupported() -> AtErr {
    AtErr::new(StatusCode::METHOD_NOT_ALLOWED, "METHOD_NOT_ALLOWED", "only POST (create) and GET (list) are supported; records cannot be updated or deleted through the API")
}

fn key_info(st: &AppState, h: &HeaderMap) -> Result<(String, KeyInfo), AtErr> {
    let key = header_key(h).ok_or_else(|| AtErr::new(StatusCode::UNAUTHORIZED, "AUTHENTICATION_REQUIRED", "send the key as  Authorization: Bearer <key>"))?;
    let hash = sha256_hex(key);
    let info = st.keys.read().unwrap().get(&hash).cloned();
    info.map(|i| (hash, i)).ok_or_else(|| AtErr::new(StatusCode::UNAUTHORIZED, "AUTHENTICATION_REQUIRED", "this key is unknown or revoked"))
}

fn check_path(base: &str, table: &str) -> Result<(), AtErr> {
    if base == "meta" {
        return Err(AtErr::new(StatusCode::NOT_FOUND, "NOT_FOUND", "the meta API is not available"));
    }
    if base.len() > 255 || table.len() > 255 {
        return Err(AtErr::bad("base ids and table names are at most 255 bytes"));
    }
    Ok(())
}

/// Unix ms → `2026-11-24T08:00:00.000Z`, Airtable's `createdTime` format.
fn iso_ms(ms: i64) -> String {
    format!("{}.{:03}Z", crate::read::iso(ms).trim_end_matches('Z'), ms.rem_euclid(1000))
}

fn record_json(id: &str, created_at: i64, fields: &Map<String, Value>) -> Value {
    json!({ "id": id, "createdTime": iso_ms(created_at), "fields": fields })
}

/// Both of Airtable's create forms: `{"fields": {}}` (one record) and `{"records": [{"fields": {}}]}`. Returns (records, single, typecast).
fn parse_body(v: Value) -> Result<(Vec<Map<String, Value>>, bool, bool), AtErr> {
    let Value::Object(mut o) = v else { return Err(AtErr::bad("the request body must be a JSON object")) };
    let typecast = match o.remove("typecast") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => b,
        Some(_) => return Err(AtErr::bad("typecast must be true or false")),
    };
    let (list, single) = match (o.remove("records"), o.remove("fields")) {
        (Some(Value::Array(a)), None) => (a, false),
        (Some(_), None) => return Err(AtErr::bad("records must be an array")),
        (None, Some(f)) => (vec![json!({ "fields": f })], true),
        (Some(_), Some(_)) => return Err(AtErr::bad("send either fields (one record) or records (a list), not both")),
        (None, None) => return Err(AtErr::bad("the body needs fields (one record) or records (a list of {\"fields\": …})")),
    };
    if let Some(k) = o.keys().next() {
        return Err(AtErr::bad(format!("{k:?} is not supported; only creating records (fields / records, typecast) is")));
    }
    if list.is_empty() || list.len() > MAX_BATCH {
        return Err(AtErr::invalid("INVALID_RECORDS", format!("send 1 to {MAX_BATCH} records per request")));
    }
    let mut out = Vec::with_capacity(list.len());
    for r in list {
        let Value::Object(mut r) = r else { return Err(AtErr::invalid("INVALID_RECORDS", "every record must be an object {\"fields\": …}")) };
        let f = match r.remove("fields") {
            Some(Value::Object(f)) => f,
            _ => return Err(AtErr::invalid("INVALID_RECORDS", "every record needs a fields object")),
        };
        if let Some(k) = r.keys().next() {
            return Err(AtErr::invalid("INVALID_RECORDS", format!("{k:?} is not supported in a record; only fields is")));
        }
        out.push(f);
    }
    Ok((out, single, typecast))
}

fn too_many(secs: i64, message: String) -> Response {
    let mut r = AtErr::new(StatusCode::TOO_MANY_REQUESTS, "RATE_LIMIT_REACHED", message).into_response();
    r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(secs));
    r
}

async fn create(State(st): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, Path((base, table)): Path<(String, String)>, h: HeaderMap, body: Bytes) -> Response {
    create_inner(st, peer, base, table, h, body).await.unwrap_or_else(IntoResponse::into_response)
}

async fn create_inner(st: Arc<AppState>, peer: SocketAddr, base: String, table: String, h: HeaderMap, body: Bytes) -> Result<Response, AtErr> {
    let (hash, info) = key_info(&st, &h)?;
    if info.read {
        return Err(AtErr::new(StatusCode::FORBIDDEN, "INVALID_PERMISSIONS_OR_MODEL_NOT_FOUND", "this is a read key (tlr_…); creating records needs a write key (tl_…)"));
    }
    check_path(&base, &table)?;
    let raw = decode_body(&h, body).map_err(|_| AtErr::bad("the request body is not valid gzip"))?;
    let v: Value = serde_json::from_slice(&raw).map_err(|_| AtErr::bad("the request body is not valid JSON"))?;
    let (records, single, typecast) = parse_body(v)?;
    let idem = match h.get("idempotency-key") {
        None => None,
        Some(v) => Some(v.to_str().ok().filter(|s| !s.is_empty() && s.len() <= 128).map(String::from)
            .ok_or_else(|| AtErr::bad("Idempotency-Key must be 1 to 128 visible ASCII characters"))?),
    };
    let tl = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let (user, session, test) = (tl("x-tl-user"), tl("x-tl-session"), tl("x-tl-test"));
    let ip = client_ip(&st, peer, &h);
    if let Some(secs) = crate::read::window_hit(&st.record_rate, format!("{hash}/{ip}"), records.len() as u32, RECORDS_PER_MIN) {
        return Ok(too_many(secs, format!("more than {RECORDS_PER_MIN} records per minute from this client")));
    }
    // Everything that decides what gets stored, so a reused key can never swallow a different submission.
    let mut fp = Sha256::new();
    for part in ["POST", &base, &table, user.as_deref().unwrap_or(""), session.as_deref().unwrap_or(""), test.as_deref().unwrap_or("")] {
        fp.update(part.as_bytes());
        fp.update([0]);
    }
    fp.update(&raw);
    let batch = Batch {
        user_hash: user.map(|u| sha256_hex(&format!("{}{}{}", st.salt, info.app_id, u))),
        session_id: session.map(|s| s.chars().take(256).collect()),
        is_test: matches!(test.as_deref(), Some("1" | "true")),
        place: st.geo.lookup(ip),
        idem: idem.map(|k| (k, hex::encode(fp.finalize()))),
        app_id: info.app_id,
        base_id: base,
        table,
        records,
        typecast,
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    if st.tx.try_send(WriteMsg::Records(Box::new(batch), tx)).is_err() {
        let mut r = AtErr::new(StatusCode::SERVICE_UNAVAILABLE, "SERVER_BUSY", "the server is busy; retry in a few seconds").into_response();
        r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
        return Ok(r);
    }
    let created = rx.await.map_err(|_| AtErr::new(StatusCode::INTERNAL_SERVER_ERROR, "SERVER_ERROR", "the writer stopped; retry"))??;
    let body = if single {
        created.first().map(|c| record_json(&c.id, c.created_at, &c.fields)).unwrap_or(Value::Null)
    } else {
        json!({ "records": created.iter().map(|c| record_json(&c.id, c.created_at, &c.fields)).collect::<Vec<_>>() })
    };
    Ok(Json(body).into_response())
}

async fn list(State(st): S, Path((base, table)): Path<(String, String)>, h: HeaderMap, Query(raw): Query<Vec<(String, String)>>) -> Response {
    list_inner(st, base, table, h, raw).await.unwrap_or_else(IntoResponse::into_response)
}

struct ListArgs {
    page: i64,
    offset: Option<String>,
    only: Vec<String>,
    sort: Option<String>,
    desc: bool,
}

async fn list_inner(st: Arc<AppState>, base: String, table: String, h: HeaderMap, raw: Vec<(String, String)>) -> Result<Response, AtErr> {
    let (hash, info) = key_info(&st, &h)?;
    if !info.read {
        return Err(AtErr::new(StatusCode::FORBIDDEN, "INVALID_PERMISSIONS_OR_MODEL_NOT_FOUND", "this is a write key (tl_…); it can only create records. Listing needs a read key (tlr_…)"));
    }
    check_path(&base, &table)?;
    if let Some(secs) = crate::read::window_hit(&st.read_rate, hash, 1, crate::read::RATE_PER_MIN) {
        return Ok(too_many(secs, format!("more than {} requests per minute for this key (shared with /r/v1)", crate::read::RATE_PER_MIN)));
    }
    let mut a = ListArgs { page: 100, offset: None, only: vec![], sort: None, desc: false };
    for (k, v) in raw {
        match k.as_str() {
            "pageSize" => a.page = v.parse().ok().filter(|n| (1..=100).contains(n)).ok_or_else(|| AtErr::bad("pageSize must be an integer from 1 to 100"))?,
            "offset" => a.offset = Some(v),
            "fields[]" | "fields" => a.only.push(v),
            "sort[0][field]" => a.sort = Some(v),
            "sort[0][direction]" => a.desc = match v.as_str() {
                "asc" => false,
                "desc" => true,
                _ => return Err(AtErr::bad("sort[0][direction] must be asc or desc")),
            },
            other => return Err(AtErr::bad(format!(
                "parameter {other:?} is not supported; supported: pageSize, offset, fields[], sort[0][field], sort[0][direction]. For filters and aggregation use the read API at /r/v1/"))),
        }
    }
    let app = info.app_id;
    let out = crate::read::run_ro(&st, move |c| list_query(c, &app, &base, &table, a)).await?;
    Ok(Json(out).into_response())
}

/// Keyset paging: every order ends with the record id, and `offset` is "<last record id>.<hash of the sort>".
fn list_query(c: &Connection, app: &str, base: &str, table: &str, a: ListArgs) -> Result<Value, AtErr> {
    let tid = resolve(c, app, base, table)?.ok_or_else(|| AtErr::new(StatusCode::NOT_FOUND, "NOT_FOUND", "no such table"))?;
    let defs: Vec<FieldDef> = serde_json::from_str(&c.query_row("SELECT fields FROM record_table WHERE id=?", [&tid], |r| r.get::<_, String>(0))?).unwrap_or_default();
    let path = match &a.sort {
        None => None,
        Some(f) if !defs.iter().any(|d| &d.name == f) => return Err(AtErr::invalid("UNKNOWN_FIELD_NAME", format!("Unknown field name: {f:?}"))),
        Some(f) if f.contains(['"', '\\']) => return Err(AtErr::bad("cannot sort by a field whose name contains a quote or a backslash")),
        Some(f) => Some(format!("$.\"{f}\"")),
    };
    // A missing value sorts as '', so the order is total and the keyset comparison never meets NULL.
    let key = if path.is_some() { "coalesce(json_extract(fields, ?), '')" } else { "created_at" };
    let spec = sha256_hex(&format!("{:?}/{}", a.sort, a.desc))[..8].to_string();
    let (cmp, ord) = if a.desc { ("<", "DESC") } else { (">", "ASC") };
    let path_arg = || path.clone().map(Sql::Text);
    let mut sql = String::from("SELECT id, created_at, fields FROM record WHERE table_id = ?");
    let mut args: Vec<Sql> = vec![Sql::Text(tid.clone())];
    if let Some(off) = &a.offset {
        let gone = || AtErr::invalid("LIST_RECORDS_ITERATOR_NOT_AVAILABLE", "this offset is no longer valid (its record was deleted or the sort changed); list again without offset");
        let (rid, h) = off.split_once('.').ok_or_else(gone)?;
        if h != spec {
            return Err(gone());
        }
        let lookup: Vec<Sql> = path_arg().into_iter().chain([Sql::Text(rid.into()), Sql::Text(tid.clone())]).collect();
        let at: Sql = c.query_row(&format!("SELECT {key} FROM record WHERE id = ? AND table_id = ?"), params_from_iter(lookup), |r| r.get(0)).optional()?.ok_or_else(gone)?;
        sql += &format!(" AND ({key}, id) {cmp} (?, ?)");
        args.extend(path_arg());
        args.extend([at, Sql::Text(rid.into())]);
    }
    sql += &format!(" ORDER BY {key} {ord}, id {ord} LIMIT ?");
    args.extend(path_arg());
    args.push(Sql::Integer(a.page + 1));
    let mut st = c.prepare(&sql)?;
    let mut rows: Vec<(String, i64, String)> = st.query_map(params_from_iter(args), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
    let more = rows.len() as i64 > a.page;
    rows.truncate(a.page as usize);
    let records: Vec<Value> = rows.iter().map(|(id, ts, f)| {
        let mut m = parse_map(f);
        if !a.only.is_empty() {
            m.retain(|k, _| a.only.contains(k));
        }
        record_json(id, *ts, &m)
    }).collect();
    let mut out = json!({ "records": records });
    if let (true, Some(last)) = (more, rows.last()) {
        out["offset"] = format!("{}.{spec}", last.0).into();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        crate::db::init(&c).unwrap();
        c.execute("INSERT INTO app(id,name,created_at) VALUES('a','A',1)", []).unwrap();
        c
    }

    fn batch(table: &str, recs: Value) -> Batch {
        let records = recs.as_array().unwrap().iter().map(|r| r.as_object().unwrap().clone()).collect();
        Batch { app_id: "a".into(), base_id: "b".into(), table: table.into(), records, typecast: false, user_hash: None, session_id: None, is_test: false, place: Default::default(), idem: None }
    }

    fn defs(c: &Connection, table: &str) -> Vec<FieldDef> {
        let tid = resolve(c, "a", "b", table).unwrap().unwrap();
        serde_json::from_str(&c.query_row("SELECT fields FROM record_table WHERE id=?", [tid], |r| r.get::<_, String>(0)).unwrap()).unwrap()
    }

    fn set_defs(c: &Connection, table: &str, d: &[FieldDef], mode: &str) {
        let tid = resolve(c, "a", "b", table).unwrap().unwrap();
        c.execute("UPDATE record_table SET fields=?, mode=? WHERE id=?", params![serde_json::to_string(d).unwrap(), mode, tid]).unwrap();
    }

    #[test]
    fn open_mode_infers_types_and_skips_empty_values() {
        let mut c = db();
        let out = apply(&mut c, batch("fb", json!([{ "Comment": "hi", "Rating": 4, "Pro": true, "Tags": ["a"], "Empty": "", "Off": false }]))).unwrap();
        assert_eq!(out.len(), 1);
        assert!(out[0].id.starts_with("rec") && out[0].id.len() == 17);
        assert_eq!(Value::Object(out[0].fields.clone()), json!({ "Comment": "hi", "Rating": 4, "Pro": true, "Tags": ["a"] }));
        let kinds: Vec<(String, String)> = defs(&c, "fb").into_iter().map(|f| (f.name, f.kind)).collect();
        assert_eq!(kinds, [("Comment", "text"), ("Rating", "number"), ("Pro", "checkbox"), ("Tags", "multi_select")].map(|(a, b)| (a.to_string(), b.to_string())));
    }

    #[test]
    fn a_wrong_type_rejects_the_whole_batch_and_typecast_converts() {
        let mut c = db();
        apply(&mut c, batch("fb", json!([{ "Rating": 4 }]))).unwrap();
        let e = apply(&mut c, batch("fb", json!([{ "Rating": 5 }, { "Rating": "five" }]))).unwrap_err();
        assert_eq!(e.kind, "INVALID_VALUE_FOR_COLUMN");
        assert!(e.message.starts_with("record 1:"), "{}", e.message);
        let n: i64 = c.query_row("SELECT COUNT(*) FROM record", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "nothing of the rejected batch is stored");
        let mut b = batch("fb", json!([{ "Rating": "3" }]));
        b.typecast = true;
        assert_eq!(apply(&mut c, b).unwrap()[0].fields["Rating"], json!(3));
    }

    #[test]
    fn text_widens_to_long_text_in_open_mode_only() {
        let mut c = db();
        apply(&mut c, batch("fb", json!([{ "Comment": "short" }]))).unwrap();
        apply(&mut c, batch("fb", json!([{ "Comment": "x".repeat(2000) }]))).unwrap();
        assert_eq!(defs(&c, "fb")[0].kind, "long_text");
        apply(&mut c, batch("st", json!([{ "Note": "short" }]))).unwrap();
        set_defs(&c, "st", &defs(&c, "st"), "strict");
        assert_eq!(apply(&mut c, batch("st", json!([{ "Note": "x".repeat(2000) }]))).unwrap_err().kind, "INVALID_VALUE_FOR_COLUMN");
    }

    #[test]
    fn strict_mode_required_and_admin_only() {
        let mut c = db();
        apply(&mut c, batch("fb", json!([{ "Rating": 4 }]))).unwrap();
        let d = vec![
            FieldDef { name: "Rating".into(), kind: "rating".into(), required: true, ..Default::default() },
            FieldDef { name: "Status".into(), kind: "single_select".into(), admin_only: true, options: Some(vec!["new".into()]), ..Default::default() },
        ];
        set_defs(&c, "fb", &d, "strict");
        assert_eq!(apply(&mut c, batch("fb", json!([{ "Junk": "x", "Rating": 3 }]))).unwrap_err().kind, "UNKNOWN_FIELD_NAME");
        let e = apply(&mut c, batch("fb", json!([{ "Rating": 3 }, { "Rating": "" }]))).unwrap_err();
        assert!(e.message.contains("is required"), "{}", e.message);
        assert!(apply(&mut c, batch("fb", json!([{ "Rating": 3, "Status": "new" }]))).unwrap_err().message.contains("admin UI"));
        assert!(apply(&mut c, batch("fb", json!([{ "Rating": 6 }]))).unwrap_err().message.contains("between 1 and 5"));
        assert!(apply(&mut c, batch("fb", json!([{ "Rating": 5 }]))).is_ok());
    }

    #[test]
    fn quota_and_counters() {
        let mut c = db();
        c.execute("UPDATE app SET record_limit = 3", []).unwrap();
        apply(&mut c, batch("fb", json!([{ "n": 1 }, { "n": 2 }]))).unwrap();
        assert_eq!(apply(&mut c, batch("other", json!([{ "n": 3 }, { "n": 4 }]))).unwrap_err().kind, "RECORD_LIMIT_REACHED");
        assert!(resolve(&c, "a", "b", "other").unwrap().is_none(), "a rejected write creates no table");
        apply(&mut c, batch("other", json!([{ "n": 3 }]))).unwrap();
        let (n, bytes): (i64, i64) = c.query_row("SELECT sum(record_count), sum(bytes) FROM record_table", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((n, bytes), (3, 3 * r#"{"n":1}"#.len() as i64));
    }

    #[test]
    fn idempotency_key_replays_and_refuses_a_different_request() {
        let mut c = db();
        let with = |fp: &str| { let mut b = batch("fb", json!([{ "n": 1 }])); b.idem = Some(("k1".into(), fp.into())); b };
        let first = apply(&mut c, with("fp")).unwrap();
        let again = apply(&mut c, with("fp")).unwrap();
        assert_eq!(first[0].id, again[0].id);
        assert_eq!(c.query_row("SELECT COUNT(*) FROM record", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(apply(&mut c, with("other")).unwrap_err().kind, "IDEMPOTENCY_KEY_REUSED");
    }

    #[test]
    fn tables_are_namespaced_by_base_and_creation_can_be_turned_off() {
        let mut c = db();
        apply(&mut c, batch("T", json!([{ "n": 1 }]))).unwrap();
        let mut other = batch("T", json!([{ "n": 2 }]));
        other.base_id = "b2".into();
        apply(&mut c, other).unwrap();
        assert_eq!(c.query_row("SELECT COUNT(*) FROM record_table", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        c.execute("UPDATE app SET auto_create_tables = 0", []).unwrap();
        assert_eq!(apply(&mut c, batch("New", json!([{ "n": 1 }]))).unwrap_err().kind, "NOT_FOUND");
        assert!(apply(&mut c, batch("T", json!([{ "n": 3 }]))).is_ok());
    }

    #[test]
    fn body_forms() {
        let (r, single, tc) = parse_body(json!({ "fields": { "a": 1 } })).unwrap();
        assert!(single && !tc && r.len() == 1);
        let (r, single, tc) = parse_body(json!({ "records": [{ "fields": { "a": 1 } }, { "fields": {} }], "typecast": true })).unwrap();
        assert!(!single && tc && r.len() == 2);
        assert!(parse_body(json!({ "records": [] })).is_err());
        assert!(parse_body(json!({ "fields": {}, "performUpsert": {} })).is_err());
        assert!(parse_body(json!({ "records": [{ "id": "rec1", "fields": {} }] })).is_err());
        assert!(iso_ms(1_794_054_896_007).ends_with("T12:34:56.007Z"), "{}", iso_ms(1_794_054_896_007));
    }

    #[test]
    fn keyset_paging_survives_identical_timestamps() {
        let mut c = db();
        let recs: Vec<Value> = (0..25).map(|i| json!({ "n": i % 3 })).collect();
        apply(&mut c, batch("fb", Value::Array(recs))).unwrap();
        for sort in [None, Some("n".to_string())] {
            for desc in [false, true] {
                let (mut seen, mut offset) = (Vec::new(), None);
                loop {
                    let page = list_query(&c, "a", "b", "fb", ListArgs { page: 4, offset: offset.take(), only: vec![], sort: sort.clone(), desc }).unwrap();
                    seen.extend(page["records"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()));
                    match page.get("offset") { Some(o) => offset = Some(o.as_str().unwrap().to_string()), None => break }
                }
                let mut uniq = seen.clone();
                uniq.sort();
                uniq.dedup();
                assert_eq!((seen.len(), uniq.len()), (25, 25), "sort {sort:?} desc {desc}");
            }
        }
        let e = list_query(&c, "a", "b", "fb", ListArgs { page: 4, offset: Some("recX.deadbeef".into()), only: vec![], sort: None, desc: false }).unwrap_err();
        assert_eq!(e.kind, "LIST_RECORDS_ITERATOR_NOT_AVAILABLE");
    }
}
