//! Tables and records (DESIGN.md §10): an Airtable-compatible API under `/v0`.
//!
//! `POST /v0/{baseId}/{table}` creates records with a write key, `GET` lists them with a read key. Validation, table
//! creation and the insert run on the writer thread in one transaction (`apply`), so a `200` means the records are stored.

use crate::{AppState, KeyInfo, db::{WriteMsg, now_ms}, ingest::{client_ip, decode_body, header_key, sha256_hex}};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{ConnectInfo, Path, Query, Request, State, rejection::BytesRejection},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, patch},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, params_from_iter, types::Value as Sql};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, net::SocketAddr, sync::Arc};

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
/// KB of `/v0` request bodies that may be parsed or queued for the writer at once; past it a create gets 503.
pub const QUEUE_KB: usize = 32 * 1024;
const IDEM_MS: i64 = 86_400_000;

// ---------- errors (Airtable's shape) ----------

#[derive(Debug)]
pub struct AtErr {
    status: StatusCode,
    kind: &'static str,
    message: String,
}

impl AtErr {
    /// Prefixes the message with the record it is about ("record 2: …") in a batch.
    fn at(mut self, f: impl Fn(String) -> String) -> Self {
        self.message = f(self.message);
        self
    }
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

/// `YYYY-MM-DD` (a real calendar day: no 2024-02-31) or an RFC 3339 timestamp.
fn is_date(s: &str) -> bool {
    let b = s.as_bytes();
    let ymd = b.len() == 10 && b[4] == b'-' && b[7] == b'-' && s.bytes().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit()) && {
        let n = |r: std::ops::Range<usize>| s[r].parse::<u8>().unwrap_or(0);
        time::Month::try_from(n(5..7)).is_ok_and(|m| time::Date::from_calendar_date(s[..4].parse().unwrap_or(0), m, n(8..10)).is_ok())
    };
    ymd || time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).is_ok()
}

/// One rule for field names, wherever a field is created: every name can be used in `sort` (a JSON path) and in CSV.
fn name_error(name: &str) -> Option<&'static str> {
    (name.trim().is_empty() || name.len() > 255 || name.contains(['"', '\\']) || name.chars().any(char::is_control))
        .then_some("field names must be 1 to 255 bytes, not blank, without quotes, backslashes or control characters")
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
    /// Create, or update / upsert (`PATCH` / `PUT`); `ids` goes with `records` for an update.
    pub op: Op,
    pub ids: Vec<Option<String>>,
    /// An admin import (§10.7): the id and creation time of each record, kept from the source. It may create a table
    /// even with automatic creation off and set `admin_only` fields; the quota still applies.
    pub import: Option<Vec<(String, i64)>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Create,
    /// `replace`: `PUT` clears the fields the request leaves out (except `admin_only` ones); `PATCH` keeps them.
    Update { replace: bool },
    /// Airtable's `performUpsert`: a record without an id updates the one of the same user whose `merge_on` fields
    /// are equal, or is created when there is none.
    Upsert { replace: bool, merge_on: Vec<String> },
}

#[derive(Debug)]
pub struct Created {
    pub id: String,
    pub created_at: i64,
    pub fields: Map<String, Value>,
    /// false for a record an update or upsert changed
    pub new: bool,
}

pub type Outcome = Result<Vec<Created>, AtErr>;

/// `rec` / `tbl` + 14 base62 characters, Airtable's id format.
const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

fn new_id(prefix: &str) -> String {
    let r: [u8; 14] = rand::random();
    format!("{prefix}{}", r.iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect::<String>())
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
    if !auto && b.import.is_none() {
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
            out.push(Created { id: id.clone(), created_at, fields: parse_map(&f), new: true });
        }
    }
    Ok(out)
}

/// Checks one record's fields against the table and converts them; in open mode it adds the fields the table does not
/// have yet. Returns the non-empty values and the names sent empty (an update clears those).
fn clean(defs: &mut Vec<FieldDef>, strict: bool, typecast: bool, admin: bool, rec: Map<String, Value>) -> Result<(Map<String, Value>, Vec<String>), AtErr> {
    let (mut stored, mut cleared) = (Map::new(), Vec::new());
    for (name, v) in rec {
        let idx = match defs.iter().position(|f| f.name == name) {
            Some(idx) => idx,
            None if strict => return Err(AtErr::invalid("UNKNOWN_FIELD_NAME", format!("Unknown field name: {name:?} (the table is locked; add the field in the admin UI first)"))),
            None if is_empty(&v) => continue,
            None => {
                if let Some(e) = name_error(&name) {
                    return Err(AtErr::bad(e));
                }
                if defs.len() >= MAX_FIELDS {
                    return Err(AtErr::invalid("INVALID_RECORDS", format!("the table already has the maximum of {MAX_FIELDS} fields; {name:?} cannot be added")));
                }
                let f = infer(&name, &v).ok_or_else(|| AtErr::invalid("INVALID_VALUE_FOR_COLUMN", format!("Field {name:?} cannot store a JSON object or a list of non-strings")))?;
                defs.push(f);
                defs.len() - 1
            }
        };
        let f = &mut defs[idx];
        if f.admin_only && !admin {
            return Err(AtErr::invalid("INVALID_VALUE_FOR_COLUMN", format!("Field {name:?} can only be set in the admin UI")));
        }
        if is_empty(&v) {
            cleared.push(name);
            continue;
        }
        // Open mode only ever widens a type: text that receives a longer string becomes long_text.
        if !strict && f.kind == "text" && f.max_len.is_none() && v.as_str().is_some_and(|s| s.len() > TEXT_MAX && s.len() <= LONG_TEXT_MAX) {
            f.kind = "long_text".into();
        }
        let val = check(f, &v, typecast).map_err(|m| AtErr::invalid("INVALID_VALUE_FOR_COLUMN", format!("Field {name:?} {m}")))?;
        if is_empty(&val) {
            cleared.push(name);
        } else {
            stored.insert(name, val);
        }
    }
    Ok((stored, cleared))
}

/// A record as stored must fit the field limit and have every required field.
fn complete(defs: &[FieldDef], fields: &Map<String, Value>) -> Result<(), AtErr> {
    if fields.len() > MAX_RECORD_FIELDS {
        return Err(AtErr::invalid("INVALID_RECORDS", format!("a record can have at most {MAX_RECORD_FIELDS} non-empty fields")));
    }
    match defs.iter().find(|f| f.required && !f.admin_only && !fields.contains_key(&f.name)) {
        Some(f) => Err(AtErr::invalid("INVALID_VALUE_FOR_COLUMN", format!("Field {:?} is required", f.name))),
        None => Ok(()),
    }
}

/// `PATCH` / `PUT`: updates records by id, or upserts. Runs in the transaction `apply` opened, record by record, so a
/// later record of the batch sees what an earlier one did; any error rolls back the whole batch.
#[allow(clippy::too_many_arguments)]
fn update(tx: rusqlite::Transaction, b: Batch, table_id: String, mut defs: Vec<FieldDef>, before: Vec<FieldDef>, strict: bool, now: i64) -> Outcome {
    let (replace, merge_on) = match &b.op {
        Op::Update { replace } => (*replace, None),
        Op::Upsert { replace, merge_on } => (*replace, Some(merge_on.clone())),
        Op::Create => unreachable!(),
    };
    let n = b.records.len();
    let (mut out, mut add, mut created) = (Vec::with_capacity(n), 0i64, 0i64);
    for (i, (rec, id)) in b.records.into_iter().zip(b.ids).enumerate() {
        let at = |m: String| if n > 1 { format!("record {i}: {m}") } else { m };
        let (stored, cleared) = clean(&mut defs, strict, b.typecast, false, rec).map_err(|e| e.at(at))?;
        // The record to change: by id, or (upsert) the one of this user whose merge fields are equal.
        let target: Option<(String, i64, String, Option<String>)> = match (&id, &merge_on) {
            (Some(id), _) => {
                let row = tx.query_row("SELECT id, created_at, fields, user_hash FROM record WHERE id=? AND table_id=?", [id, &table_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional()?;
                Some(row.ok_or_else(|| AtErr::new(StatusCode::NOT_FOUND, "NOT_FOUND", at(format!("record {id} does not exist in this table"))))?)
            }
            (None, Some(keys)) => {
                let Some(user) = &b.user_hash else {
                    return Err(AtErr::invalid("INVALID_REQUEST_UNKNOWN", "performUpsert needs the X-TL-User header: an upsert only merges with records of the same user, so one client can never overwrite another's"));
                };
                let mut want = Vec::new();
                for k in keys {
                    want.push(stored.get(k).cloned().ok_or_else(|| AtErr::invalid("INVALID_RECORDS", at(format!("Field {k:?} in fieldsToMergeOn has no value in this record"))))?);
                }
                let mut st = tx.prepare("SELECT id, created_at, fields, user_hash FROM record WHERE table_id=? AND user_hash=?")?;
                let mut hits = Vec::new();
                for row in st.query_map([&table_id, user], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?)))? {
                    let row = row?;
                    let m = parse_map(&row.2);
                    if keys.iter().zip(&want).all(|(k, v)| m.get(k) == Some(v)) {
                        hits.push(row);
                    }
                }
                if hits.len() > 1 {
                    return Err(AtErr::invalid("INVALID_RECORDS", at(format!("the fieldsToMergeOn values match {} records of this user; make them unique", hits.len()))));
                }
                hits.pop()
            }
            (None, None) => unreachable!(),
        };
        match target {
            Some((rid, created_at, old_text, owner)) => {
                // A record sent with X-TL-User belongs to that user: only the same user may change it.
                if owner.is_some() && owner != b.user_hash {
                    return Err(AtErr::new(StatusCode::FORBIDDEN, "INVALID_PERMISSIONS_OR_MODEL_NOT_FOUND", at(format!("record {rid} was sent by another user (X-TL-User); it can only be changed with the same X-TL-User"))));
                }
                let old = parse_map(&old_text);
                let mut fields = if replace {
                    old.into_iter().filter(|(k, _)| defs.iter().any(|f| &f.name == k && f.admin_only)).collect()
                } else {
                    old
                };
                for k in &cleared {
                    fields.remove(k);
                }
                fields.extend(stored);
                complete(&defs, &fields).map_err(|e| e.at(at))?;
                let text = Value::Object(fields.clone()).to_string();
                add += text.len() as i64 - old_text.len() as i64;
                tx.execute("UPDATE record SET fields=?, updated_at=max(?, updated_at + 1) WHERE id=?", params![text, now, rid])?;
                out.push(Created { id: rid, created_at, fields, new: false });
            }
            None => {
                complete(&defs, &stored).map_err(|e| e.at(at))?;
                let text = Value::Object(stored.clone()).to_string();
                let rid = new_id("rec");
                tx.execute(
                    "INSERT INTO record(id, table_id, created_at, updated_at, source, user_hash, session_id, is_test, country, region, city, fields)
                     VALUES(?,?,?,?,'client',?,?,?,?,?,?,?)",
                    params![rid, table_id, now, now, b.user_hash, b.session_id, b.is_test, b.place.0, b.place.1, b.place.2, text])?;
                add += text.len() as i64;
                created += 1;
                out.push(Created { id: rid, created_at: now, fields: stored, new: true });
            }
        }
    }
    // Growth only: an update that makes records smaller always passes, even over the quota.
    if created > 0 || add > 0 {
        let (limit, bytes_limit): (i64, i64) = tx.query_row("SELECT record_limit, record_bytes_limit FROM app WHERE id=?", [&b.app_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let (count, bytes): (i64, i64) = tx.query_row(
            "SELECT coalesce(sum(record_count), 0), coalesce(sum(bytes), 0) FROM record_table WHERE app_id=?", [&b.app_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if count + created > limit || bytes + add > bytes_limit {
            return Err(AtErr::invalid("RECORD_LIMIT_REACHED", format!(
                "this app has reached its record quota ({count} of {limit} records, {bytes} of {bytes_limit} bytes); the admin can raise it in the app's settings")));
        }
    }
    let defs_json = (defs != before).then(|| serde_json::to_string(&defs).unwrap_or_default());
    tx.execute("UPDATE record_table SET record_count = record_count + ?, bytes = bytes + ?, fields = coalesce(?, fields) WHERE id = ?",
        params![created, add, defs_json, table_id])?;
    tx.commit()?;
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
            let ids: Vec<String> = serde_json::from_str(&ids).unwrap_or_default();
            let out = load(&tx, &ids)?;
            if out.len() == ids.len() {
                return Ok(out);
            }
            // The records are gone (their table was deleted, or retention purged them): a 200 with nothing in it would
            // tell the client its submission is stored. Forget the key and handle the retry as a new request.
            tx.execute("DELETE FROM record_request WHERE app_id=? AND idem_key=?", params![b.app_id, key])?;
        }
    }
    let table_id = match resolve(&tx, &b.app_id, &b.base_id, &b.table)? {
        Some(t) => t,
        // Updating by id needs records, so a missing table is just missing; an upsert may create it like a create.
        None if matches!(b.op, Op::Update { .. }) => return Err(AtErr::new(StatusCode::NOT_FOUND, "NOT_FOUND", "no such table")),
        None => create_table(&tx, &b, now)?,
    };
    let (defs_json, mode): (String, String) = tx.query_row("SELECT fields, mode FROM record_table WHERE id=?", [&table_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let mut defs: Vec<FieldDef> = serde_json::from_str(&defs_json).unwrap_or_default();
    let before = defs.clone();
    let strict = mode == "strict";
    if b.op != Op::Create {
        return update(tx, b, table_id, defs, before, strict, now);
    }
    let n = b.records.len();
    let mut rows = Vec::with_capacity(n);
    for (i, rec) in b.records.into_iter().enumerate() {
        let at = |m: String| if n > 1 { format!("record {i}: {m}") } else { m };
        let (stored, _) = clean(&mut defs, strict, b.typecast, b.import.is_some(), rec).map_err(|e| e.at(at))?;
        complete(&defs, &stored).map_err(|e| e.at(at))?;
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
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?)")?;
        let source = if b.import.is_some() { "import" } else { "client" };
        for (i, (fields, text)) in rows.into_iter().zip(texts).enumerate() {
            let (id, at) = match &b.import {
                Some(keep) => keep[i].clone(),
                None => (new_id("rec"), now),
            };
            st.execute(params![id, table_id, at, at, source, b.user_hash, b.session_id, b.is_test, b.place.0, b.place.1, b.place.2, text])?;
            out.push(Created { id, created_at: at, fields, new: true });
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

// ---------- admin side (M2): field definitions, admin edits, names, merging, summaries, export, retention ----------

const KINDS: [&str; 10] = ["text", "long_text", "number", "rating", "single_select", "multi_select", "checkbox", "date", "email", "url"];

#[derive(Debug)]
pub enum AdminErr {
    NotFound,
    Bad(String),
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for AdminErr {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e)
    }
}

pub type AdminResult<T> = Result<T, AdminErr>;

fn bad<T>(m: impl Into<String>) -> AdminResult<T> {
    Err(AdminErr::Bad(m.into()))
}

/// Admin changes run on the admin connection; `BEGIN IMMEDIATE` serialises them with the writer thread,
/// so an automatic field addition and an admin edit can never overwrite each other (DESIGN.md §10.2).
fn immediate(c: &Connection) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    rusqlite::Transaction::new_unchecked(c, TransactionBehavior::Immediate)
}

pub fn table_defs(c: &Connection, app: &str, tid: &str) -> AdminResult<Vec<FieldDef>> {
    let s: String = c.query_row("SELECT fields FROM record_table WHERE id=? AND app_id=?", [tid, app], |r| r.get(0)).optional()?.ok_or(AdminErr::NotFound)?;
    Ok(serde_json::from_str(&s).unwrap_or_default())
}

fn save_defs(c: &Connection, tid: &str, defs: &[FieldDef]) -> rusqlite::Result<()> {
    c.execute("UPDATE record_table SET fields=? WHERE id=?", params![serde_json::to_string(defs).unwrap_or_default(), tid]).map(|_| ())
}

/// A condition on a record's `fields` column (`col`) for filtering by one field: text contains the value (ignoring
/// ASCII case), a number or rating equals it, a select has it (one of the choices, for a multi select), a checkbox is
/// ticked for "1" or "true" and not ticked for "0" or "false". Returns the SQL and its two parameters (path, value).
pub fn field_match(defs: &[FieldDef], col: &str, name: &str, value: &str) -> Result<(String, [Sql; 2]), String> {
    let f = defs.iter().find(|f| f.name == name).ok_or_else(|| format!("unknown field {name:?}"))?;
    let path = Sql::Text(format!("$.\"{name}\""));
    let each = |cond: &str| format!("EXISTS (SELECT 1 FROM json_each({col}, ?) WHERE {cond})");
    Ok(match f.kind.as_str() {
        "number" | "rating" => {
            let x: f64 = value.trim().parse().ok().filter(|x: &f64| x.is_finite()).ok_or_else(|| format!("{name:?} is a number; {value:?} is not"))?;
            (each("typeof(value) IN ('integer', 'real') AND value = ?"), [path, Sql::Real(x)])
        }
        "single_select" | "multi_select" => (each("value = ?"), [path, Sql::Text(value.into())]),
        "checkbox" => match value.trim() {
            "1" | "true" => (format!("json_extract({col}, ?) = ?"), [path, Sql::Integer(1)]),
            "0" | "false" => (format!("coalesce(json_extract({col}, ?), 0) = ?"), [path, Sql::Integer(0)]),
            _ => return Err(format!("{name:?} is a checkbox; use 1 or 0")),
        },
        _ => (each("instr(lower(CAST(value AS TEXT)), lower(?)) > 0"), [path, Sql::Text(value.into())]),
    })
}

/// Recomputes a table's counters from its records, after changes that touch many records at once.
fn recount(c: &Connection, tid: &str) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE record_table SET record_count = (SELECT COUNT(*) FROM record WHERE table_id = ?1),
           bytes = (SELECT coalesce(sum(length(CAST(fields AS BLOB))), 0) FROM record WHERE table_id = ?1) WHERE id = ?1",
        [tid]).map(|_| ())
}

/// Checks a definition from the admin and drops the options that do not apply to its type.
fn normalize(mut f: FieldDef) -> AdminResult<FieldDef> {
    if let Some(e) = name_error(&f.name) {
        return bad(e);
    }
    if !KINDS.contains(&f.kind.as_str()) {
        return bad(format!("unknown field type {:?}", f.kind));
    }
    if f.required && f.admin_only {
        return bad("a field cannot be both required and admin-only: clients could never write the table");
    }
    f.title = f.title.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    if f.title.as_ref().is_some_and(|t| t.chars().count() > 100) {
        return bad("titles are at most 100 characters");
    }
    let k = f.kind.as_str();
    if !matches!(k, "text" | "long_text" | "email" | "url") {
        f.max_len = None;
    }
    let cap = if k == "long_text" { LONG_TEXT_MAX } else { TEXT_MAX };
    if f.max_len.is_some_and(|n| n == 0 || n > cap) {
        return bad(format!("max_len must be from 1 to {cap}"));
    }
    if !matches!(k, "number" | "rating") {
        (f.min, f.max) = (None, None);
    }
    if f.min.is_some_and(|x| !x.is_finite()) || f.max.is_some_and(|x| !x.is_finite()) || matches!((f.min, f.max), (Some(a), Some(b)) if a > b) {
        return bad("min and max must be numbers with min ≤ max");
    }
    if !matches!(k, "single_select" | "multi_select") {
        f.options = None;
    }
    if let Some(o) = &mut f.options {
        o.iter_mut().for_each(|s| *s = s.trim().to_string());
        o.retain(|s| !s.is_empty());
        let mut seen = std::collections::HashSet::new();
        if o.len() > MAX_OPTIONS || o.iter().any(|s| s.len() > TEXT_MAX || !seen.insert(s.clone())) {
            return bad(format!("at most {MAX_OPTIONS} distinct options of up to {TEXT_MAX} bytes"));
        }
        if o.is_empty() {
            f.options = None;
        }
    }
    Ok(f)
}

/// Adds a field or replaces the definition of the field with the same name; applies to future writes only.
pub fn put_field(c: &Connection, app: &str, tid: &str, f: FieldDef) -> AdminResult<Vec<FieldDef>> {
    let f = normalize(f)?;
    let tx = immediate(c)?;
    let mut defs = table_defs(&tx, app, tid)?;
    match defs.iter().position(|d| d.name == f.name) {
        Some(i) => defs[i] = f,
        None if defs.len() >= MAX_FIELDS => return bad(format!("a table has at most {MAX_FIELDS} fields")),
        None => defs.push(f),
    }
    save_defs(&tx, tid, &defs)?;
    tx.commit()?;
    Ok(defs)
}

/// Removes a field and its values from every record of the table.
pub fn delete_field(c: &Connection, app: &str, tid: &str, name: &str) -> AdminResult<()> {
    let tx = immediate(c)?;
    let mut defs = table_defs(&tx, app, tid)?;
    let n = defs.len();
    defs.retain(|d| d.name != name);
    if defs.len() == n {
        return Err(AdminErr::NotFound);
    }
    save_defs(&tx, tid, &defs)?;
    // One statement, so a large table is never read into memory; field names never contain '"' or '\\' (name_error).
    let path = format!("$.\"{name}\"");
    tx.execute("UPDATE record SET fields=json_remove(fields, ?1) WHERE table_id=?2 AND json_type(fields, ?1) IS NOT NULL", params![path, tid])?;
    recount(&tx, tid)?;
    tx.commit()?;
    Ok(())
}

/// The admin sets or clears `admin_only` fields of one record (status, tags, notes). Never refused by the quota,
/// but the difference in size counts towards it. Returns the record's new fields.
pub fn edit_record(c: &Connection, app: &str, tid: &str, rid: &str, changes: Map<String, Value>) -> AdminResult<Map<String, Value>> {
    let tx = immediate(c)?;
    let defs = table_defs(&tx, app, tid)?;
    let old: String = tx.query_row("SELECT fields FROM record WHERE id=? AND table_id=?", [rid, tid], |r| r.get(0)).optional()?.ok_or(AdminErr::NotFound)?;
    let mut m = parse_map(&old);
    for (name, v) in changes {
        let Some(f) = defs.iter().find(|d| d.name == name) else { return bad(format!("unknown field {name:?}")) };
        if !f.admin_only {
            return bad(format!("{name:?} was written by the client and cannot be edited; only admin-only fields can"));
        }
        let val = if is_empty(&v) { Value::Null } else { check(f, &v, true).map_err(|e| AdminErr::Bad(format!("{name:?} {e}")))? };
        if is_empty(&val) { m.remove(&name); } else { m.insert(name, val); }
    }
    let text = Value::Object(m.clone()).to_string();
    // Always moves forward, even within one millisecond: list offsets use it to notice the edit.
    tx.execute("UPDATE record SET fields=?, updated_at=max(?, updated_at + 1) WHERE id=?", params![text, now_ms(), rid])?;
    tx.execute("UPDATE record_table SET bytes = bytes + ? WHERE id=?", params![text.len() as i64 - old.len() as i64, tid])?;
    tx.commit()?;
    Ok(m)
}

/// Another (base id, name) under which clients reach the same table.
pub fn add_name(c: &Connection, app: &str, tid: &str, base: &str, name: &str) -> AdminResult<()> {
    let (base, name) = (base.trim(), name.trim());
    if base.is_empty() || name.is_empty() || base.len() > 255 || name.len() > 255 || base == "meta" {
        return bad("base id and name must be 1 to 255 bytes (and the base id cannot be \"meta\")");
    }
    let tx = immediate(c)?;
    table_defs(&tx, app, tid)?;
    if let Some(other) = resolve(&tx, app, base, name)? {
        return bad(if other == tid { "the table already has this name" } else { "this name already belongs to another table; merge the two tables instead" });
    }
    tx.execute("INSERT INTO record_table_name(app_id, base_id, name, table_id) VALUES(?,?,?,?)", [app, base, name, tid])?;
    tx.commit()?;
    Ok(())
}

pub fn remove_name(c: &Connection, app: &str, tid: &str, base: &str, name: &str) -> AdminResult<()> {
    let tx = immediate(c)?;
    let n: i64 = tx.query_row("SELECT COUNT(*) FROM record_table_name WHERE table_id=? AND app_id=?", [tid, app], |r| r.get(0))?;
    if n <= 1 {
        return bad("a table keeps at least one name; delete the table instead");
    }
    if tx.execute("DELETE FROM record_table_name WHERE app_id=? AND base_id=? AND name=? AND table_id=?", [app, base, name, tid])? == 0 {
        return Err(AdminErr::NotFound);
    }
    tx.commit()?;
    Ok(())
}

/// Moves the records and names of `from` into `into` and deletes `from`. Fields of `into` keep their definitions;
/// fields only `from` has are added.
pub fn merge(c: &Connection, app: &str, into: &str, from: &str) -> AdminResult<()> {
    if into == from {
        return bad("pick another table to merge");
    }
    let tx = immediate(c)?;
    let mut defs = table_defs(&tx, app, into)?;
    for f in table_defs(&tx, app, from)? {
        if !defs.iter().any(|d| d.name == f.name) {
            defs.push(f);
        }
    }
    if defs.len() > MAX_FIELDS {
        return bad(format!("the merged table would have more than {MAX_FIELDS} fields; delete unused fields first"));
    }
    save_defs(&tx, into, &defs)?;
    tx.execute("UPDATE record SET table_id=? WHERE table_id=?", [into, from])?;
    tx.execute("UPDATE record_table_name SET table_id=? WHERE table_id=?", [into, from])?;
    tx.execute("DELETE FROM record_table WHERE id=?", [from])?;
    recount(&tx, into)?;
    tx.commit()?;
    Ok(())
}

pub fn delete_table(c: &Connection, app: &str, tid: &str) -> AdminResult<()> {
    let tx = immediate(c)?;
    if tx.execute("DELETE FROM record_table WHERE id=? AND app_id=?", [tid, app])? == 0 {
        return Err(AdminErr::NotFound);
    }
    tx.commit()?;
    Ok(())
}

/// Hourly: deletes records older than their table's `retention_days`. Returns the number deleted.
pub fn purge(c: &Connection) -> rusqlite::Result<usize> {
    let tables: Vec<String> = c.prepare("SELECT id FROM record_table WHERE retention_days IS NOT NULL")?
        .query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let mut total = 0;
    for tid in tables {
        let tx = immediate(c)?;
        // Read again under the lock: the admin may have changed or turned off retention since the list above.
        let Some(days) = tx.query_row("SELECT retention_days FROM record_table WHERE id=?", [&tid], |r| r.get::<_, Option<i64>>(0)).optional()?.flatten() else { continue };
        let n = tx.execute("DELETE FROM record WHERE table_id=? AND created_at < ?", params![tid, now_ms() - days * 86_400_000])?;
        if n > 0 {
            recount(&tx, &tid)?;
        }
        tx.commit()?;
        total += n;
    }
    Ok(total)
}

/// One record of an admin import: Airtable's list shape (`id` and `createdTime` are optional).
#[derive(Deserialize)]
pub struct ImportRecord {
    pub id: Option<String>,
    #[serde(rename = "createdTime")]
    pub created_time: Option<String>,
    pub fields: Map<String, Value>,
}

fn is_record_id(s: &str) -> bool {
    s.len() == 17 && s.starts_with("rec") && s[3..].bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Admin import of up to `MAX_BATCH` records into `<base>/<table>` (created if needed), validated like a client write
/// with typecast. Records keep their `rec…` id and creation time, and one whose id is already stored is skipped, so
/// running an import again adds only what is new. Returns (stored, skipped).
pub fn import(conn: &mut Connection, app: &str, base: &str, table: &str, recs: Vec<ImportRecord>) -> AdminResult<(usize, usize)> {
    if recs.len() > MAX_BATCH {
        return bad(format!("at most {MAX_BATCH} records per request"));
    }
    if base.is_empty() || base == "meta" || base.len() > 64 || table.is_empty() || table.len() > 255 {
        return bad("base_id is 1 to 64 characters (not \"meta\") and table 1 to 255");
    }
    let now = now_ms();
    let (mut keep, mut records, mut skipped) = (Vec::new(), Vec::new(), 0);
    let mut seen = std::collections::HashSet::new();
    // Record ids are unique across the server, so the same Airtable data imported into a second table (another app,
    // say) gets ids derived from the source id and the target; a rerun derives the same ids and skips them too.
    let target = resolve(conn, app, base, table)?;
    let derived = |src: &str| {
        let h = Sha256::digest(format!("{app}/{base}/{table}/{src}").as_bytes());
        let tail: String = h.iter().take(14).map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect();
        format!("rec{tail}")
    };
    for r in recs {
        let id = match r.id.filter(|id| is_record_id(id)) {
            Some(src) => {
                let in_table = |c: &Connection, id: &str| -> rusqlite::Result<Option<bool>> {
                    let t: Option<String> = c.query_row("SELECT table_id FROM record WHERE id=?", [id], |r| r.get(0)).optional()?;
                    Ok(t.map(|t| Some(&t) == target.as_ref()))
                };
                let id = match in_table(conn, &src)? {
                    None => Some(src.clone()),
                    Some(true) => None,
                    Some(false) => {
                        let d = derived(&src);
                        match in_table(conn, &d)? {
                            None => Some(d),
                            Some(true) => None,
                            Some(false) => Some(new_id("rec")),
                        }
                    }
                };
                match id {
                    Some(id) if seen.insert(src) => id,
                    _ => {
                        skipped += 1;
                        continue;
                    }
                }
            }
            None => new_id("rec"),
        };
        let at = match r.created_time {
            None => now,
            Some(t) => time::OffsetDateTime::parse(&t, &time::format_description::well_known::Rfc3339)
                .map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64)
                .map_err(|_| AdminErr::Bad(format!("createdTime {t:?} is not an RFC 3339 time")))?,
        };
        keep.push((id, at));
        records.push(r.fields);
    }
    if records.is_empty() {
        return Ok((0, skipped));
    }
    let b = Batch {
        app_id: app.into(), base_id: base.into(), table: table.into(), records, typecast: true,
        user_hash: None, session_id: None, is_test: false, place: Default::default(), idem: None, import: Some(keep), op: Op::Create, ids: vec![],
    };
    match apply(conn, b) {
        Ok(out) => Ok((out.len(), skipped)),
        Err(e) => Err(AdminErr::Bad(e.message)),
    }
}

/// A number from a value written before the field's type changed, too ("8" in a field that is now a number).
fn as_num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }.filter(|x: &f64| x.is_finite())
}

const WEEK_MS: i64 = 7 * 86_400_000;
/// 1970-01-05, the first Monday: weeks in summaries start on Monday (UTC).
const MONDAY_MS: i64 = 4 * 86_400_000;

/// Distinct values a summary counts per field; a select has at most `MAX_OPTIONS`, so only open text goes past it.
const SHARE_CAP: usize = 1000;

/// One field's running totals, so a summary reads each record once and never holds the table in memory.
#[derive(Default)]
struct Acc {
    count: usize,
    n: usize,
    sum: f64,
    min: f64,
    max: f64,
    /// rounded ratings inside the scale -> count
    dist: std::collections::BTreeMap<i64, usize>,
    weeks: std::collections::BTreeMap<i64, (f64, i64)>,
    /// value -> (count, order of first appearance); `None` once text turns out to have too many distinct values
    shares: Option<HashMap<String, (usize, usize)>>,
    latest: Vec<(i64, Value)>,
}

/// Per-field summaries by type for the Tables page: averages, distributions and weekly trends for numbers and
/// ratings (NPS for 0–10), shares for selects and checkboxes, latest entries for text.
pub fn summary(c: &Connection, app: &str, tid: &str, test: bool) -> AdminResult<Value> {
    let defs = table_defs(c, app, tid)?;
    let mut accs: Vec<Acc> = defs.iter().map(|_| Acc { shares: Some(HashMap::new()), min: f64::INFINITY, max: f64::NEG_INFINITY, ..Default::default() }).collect();
    let mut records = 0usize;
    let mut st = c.prepare("SELECT created_at, fields FROM record WHERE table_id=? AND is_test=? ORDER BY created_at DESC, id DESC")?;
    let mut rows = st.query(params![tid, test])?;
    while let Some(r) = rows.next()? {
        records += 1;
        let ts: i64 = r.get(0)?;
        let m = parse_map(&r.get::<_, String>(1)?);
        for (f, a) in defs.iter().zip(&mut accs) {
            let Some(v) = m.get(&f.name).filter(|v| !is_empty(v)) else { continue };
            a.count += 1;
            if a.latest.len() < 5 {
                a.latest.push((ts, v.clone()));
            }
            match f.kind.as_str() {
                "number" | "rating" => {
                    if let Some(x) = as_num(v) {
                        (a.n, a.sum, a.min, a.max) = (a.n + 1, a.sum + x, a.min.min(x), a.max.max(x));
                        let w = a.weeks.entry((ts - MONDAY_MS).div_euclid(WEEK_MS) * WEEK_MS + MONDAY_MS).or_default();
                        w.0 += x;
                        w.1 += 1;
                        // Values outside the scale (written before the type or range changed) stay out of the distribution and NPS.
                        let (lo, hi) = (f.min.unwrap_or(1.0) as i64, f.max.unwrap_or(5.0) as i64);
                        if f.kind == "rating" && hi - lo <= 20 && (lo..=hi).contains(&(x.round() as i64)) {
                            *a.dist.entry(x.round() as i64).or_default() += 1;
                        }
                    }
                }
                "single_select" | "multi_select" | "checkbox" | "text" => {
                    let Some(shares) = &mut a.shares else { continue };
                    let mut varied = false;
                    let items = match v {
                        Value::Array(x) => x.iter().map(|x| x.as_str().map_or_else(|| x.to_string(), String::from)).collect(),
                        Value::String(s) => vec![s.clone()],
                        other => vec![other.to_string()],
                    };
                    for s in items {
                        let next = shares.len();
                        match shares.get_mut(&s) {
                            Some(e) => e.0 += 1,
                            // Text with more than 20 distinct values is shown as latest entries, so stop counting it.
                            None if f.kind == "text" && next == 20 => { varied = true; break }
                            None if next < SHARE_CAP => { shares.insert(s, (1, next)); }
                            None => {}
                        }
                    }
                    if varied {
                        a.shares = None;
                    }
                }
                _ => {}
            }
        }
    }
    let fields: Vec<Value> = defs.iter().zip(accs).map(|(f, a)| {
        let mut out = json!({ "name": f.name, "type": f.kind, "title": f.title, "count": a.count });
        match f.kind.as_str() {
            "number" | "rating" => {
                if a.n > 0 {
                    out["avg"] = json!(a.sum / a.n as f64);
                    out["min"] = json!(a.min);
                    out["max"] = json!(a.max);
                }
                out["weeks"] = a.weeks.iter().rev().take(12).rev().map(|(w, (s, n))| json!({ "week": w, "avg": s / *n as f64, "n": n })).collect();
                if f.kind == "rating" {
                    let (lo, hi) = (f.min.unwrap_or(1.0) as i64, f.max.unwrap_or(5.0) as i64);
                    let dist = a.dist;
                    let n: usize = dist.values().sum();
                    if hi - lo <= 20 {
                        out["dist"] = (lo..=hi).map(|v| json!({ "v": v, "n": dist.get(&v).copied().unwrap_or(0) })).collect();
                    }
                    if (lo, hi) == (0, 10) && n > 0 {
                        let share = |p: fn(&i64) -> bool| dist.iter().filter(|(v, _)| p(v)).map(|(_, c)| c).sum::<usize>() as f64 * 100.0 / n as f64;
                        out["nps"] = json!((share(|x| *x >= 9) - share(|x| *x <= 6)).round());
                    }
                }
            }
            // Short text with few distinct, repeated values (platform, version, language) reads better as shares too.
            "single_select" | "multi_select" | "checkbox" | "text" if a.shares.as_ref().is_some_and(|s| f.kind != "text" || s.len() * 2 <= a.count) => {
                let mut n: Vec<(String, (usize, usize))> = a.shares.unwrap_or_default().into_iter().collect();
                n.sort_by(|x, y| y.1.0.cmp(&x.1.0).then(x.1.1.cmp(&y.1.1)));
                out["top"] = n.iter().take(20).map(|(v, (n, _))| json!({ "v": v, "n": n })).collect();
                out["total"] = records.into();
            }
            _ => out["latest"] = a.latest.into_iter().map(|(ts, v)| json!({ "ts": ts, "v": v })).collect(),
        }
        out
    }).collect();
    Ok(json!({ "records": records, "fields": fields }))
}

fn csv_cell(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_string() }
}

/// Text comes from public clients, so text that a spreadsheet would run as a formula gets a leading '.
fn defuse(s: &str) -> String {
    if s.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{s}") } else { s.to_string() }
}

/// CSV with a UTF-8 BOM (so spreadsheets read non-ASCII text correctly): id, created time, the fields, location.
/// Hands the file to `emit` in chunks of about 64 KB, so a large table is never held in memory; stops when `emit`
/// returns false (the download was cancelled).
pub fn export_csv(c: &Connection, app: &str, tid: &str, test: bool, mut emit: impl FnMut(String) -> bool) -> AdminResult<()> {
    let defs = table_defs(c, app, tid)?;
    let mut out = String::from("\u{feff}");
    let head: Vec<String> = ["id", "createdTime"].into_iter().map(String::from).chain(defs.iter().map(|f| defuse(&f.name))).chain(["country".into(), "city".into()]).collect();
    out += &head.iter().map(|s| csv_cell(s)).collect::<Vec<_>>().join(",");
    out += "\r\n";
    let mut st = c.prepare("SELECT id, created_at, fields, country, city FROM record WHERE table_id=? AND is_test=? ORDER BY created_at, id")?;
    let mut rows = st.query(params![tid, test])?;
    while let Some(r) = rows.next()? {
        let m = parse_map(&r.get::<_, String>(2)?);
        let mut line = vec![r.get::<_, String>(0)?, iso_ms(r.get(1)?)];
        line.extend(defs.iter().map(|f| match m.get(&f.name) {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => defuse(s),
            Some(Value::Array(a)) => defuse(&a.iter().map(|x| x.as_str().map_or_else(|| x.to_string(), String::from)).collect::<Vec<_>>().join(", ")),
            Some(v) => v.to_string(),
        }));
        line.push(r.get::<_, Option<String>>(3)?.unwrap_or_default());
        line.push(r.get::<_, Option<String>>(4)?.unwrap_or_default());
        out += &line.iter().map(|s| csv_cell(s)).collect::<Vec<_>>().join(",");
        out += "\r\n";
        if out.len() >= 64 * 1024 && !emit(std::mem::take(&mut out)) {
            return Ok(());
        }
    }
    if !out.is_empty() {
        emit(out);
    }
    Ok(())
}

// ---------- HTTP ----------

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v0/{base}/{table}", get(list).post(write).patch(write).put(write).delete(unsupported))
        .route("/v0/{base}/{table}/{rid}", patch(write_one).put(write_one).delete(unsupported).fallback(not_found))
        .route("/v0/{base}/{table}/{rid}/{*rest}", any(not_found))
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
    h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST, PATCH, PUT"));
    h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("Authorization, Content-Type, Idempotency-Key, X-TL-User, X-TL-Session, X-TL-Test"));
    h.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400"));
    r
}

async fn not_found() -> AtErr {
    AtErr::new(StatusCode::NOT_FOUND, "NOT_FOUND", "only /v0/{baseId}/{tableIdOrName} (create, list, update, upsert) and PATCH / PUT of /v0/{baseId}/{tableIdOrName}/{recordId} exist here; reading one record and the meta API are not available")
}

async fn unsupported() -> AtErr {
    AtErr::new(StatusCode::METHOD_NOT_ALLOWED, "METHOD_NOT_ALLOWED", "records cannot be deleted through the API; POST creates, GET lists, PATCH / PUT update")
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

fn take_typecast(o: &mut Map<String, Value>) -> Result<bool, AtErr> {
    match o.remove("typecast") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(b),
        Some(_) => Err(AtErr::bad("typecast must be true or false")),
    }
}

/// Airtable's update forms: `{"fields": {}}` for `/{recordId}`, or `{"records": [{"id", "fields"}]}`, where an upsert
/// (`performUpsert: {fieldsToMergeOn: [...]}`) may leave out the ids. Returns (records, ids, single, typecast, op).
#[allow(clippy::type_complexity)]
fn parse_update(v: Value, rid: Option<String>, replace: bool) -> Result<(Vec<Map<String, Value>>, Vec<Option<String>>, bool, bool, Op), AtErr> {
    let Value::Object(mut o) = v else { return Err(AtErr::bad("the request body must be a JSON object")) };
    let typecast = take_typecast(&mut o)?;
    let upsert = o.remove("performUpsert");
    if let Some(rid) = rid {
        if upsert.is_some() {
            return Err(AtErr::bad("performUpsert belongs in a PATCH or PUT to /v0/{baseId}/{tableIdOrName}, not to one record"));
        }
        let Some(Value::Object(f)) = o.remove("fields") else { return Err(AtErr::bad("the body needs a fields object")) };
        if let Some(k) = o.keys().next() {
            return Err(AtErr::bad(format!("{k:?} is not supported; only fields and typecast are")));
        }
        return Ok((vec![f], vec![Some(rid)], true, typecast, Op::Update { replace }));
    }
    let merge_on = match upsert {
        None | Some(Value::Null) => None,
        Some(Value::Object(mut u)) => {
            let keys: Vec<String> = match u.remove("fieldsToMergeOn") {
                Some(Value::Array(a)) => a.into_iter().map(|k| k.as_str().map(String::from)).collect::<Option<_>>().unwrap_or_default(),
                _ => vec![],
            };
            if keys.is_empty() || keys.len() > 3 || !u.is_empty() {
                return Err(AtErr::bad("performUpsert is {\"fieldsToMergeOn\": [1 to 3 field names]}"));
            }
            Some(keys)
        }
        Some(_) => return Err(AtErr::bad("performUpsert must be an object")),
    };
    let Some(Value::Array(list)) = o.remove("records") else { return Err(AtErr::bad("the body needs records (a list of {\"id\": …, \"fields\": …})")) };
    if let Some(k) = o.keys().next() {
        return Err(AtErr::bad(format!("{k:?} is not supported; only records, typecast and performUpsert are")));
    }
    if list.is_empty() || list.len() > MAX_BATCH {
        return Err(AtErr::invalid("INVALID_RECORDS", format!("send 1 to {MAX_BATCH} records per request")));
    }
    let (mut records, mut ids) = (Vec::with_capacity(list.len()), Vec::with_capacity(list.len()));
    for r in list {
        let Value::Object(mut r) = r else { return Err(AtErr::invalid("INVALID_RECORDS", "every record must be an object {\"id\": …, \"fields\": …}")) };
        let id = match r.remove("id") {
            Some(Value::String(id)) => Some(id),
            None if merge_on.is_some() => None,
            _ => return Err(AtErr::invalid("INVALID_RECORDS", "every record needs its id (or use performUpsert)")),
        };
        let Some(Value::Object(f)) = r.remove("fields") else { return Err(AtErr::invalid("INVALID_RECORDS", "every record needs a fields object")) };
        if let Some(k) = r.keys().next() {
            return Err(AtErr::invalid("INVALID_RECORDS", format!("{k:?} is not supported in a record; only id and fields are")));
        }
        records.push(f);
        ids.push(id);
    }
    let op = match merge_on {
        Some(merge_on) => Op::Upsert { replace, merge_on },
        None => Op::Update { replace },
    };
    Ok((records, ids, false, typecast, op))
}

/// Both of Airtable's create forms: `{"fields": {}}` (one record) and `{"records": [{"fields": {}}]}`. Returns (records, single, typecast).
fn parse_body(v: Value) -> Result<(Vec<Map<String, Value>>, bool, bool), AtErr> {
    let Value::Object(mut o) = v else { return Err(AtErr::bad("the request body must be a JSON object")) };
    let typecast = take_typecast(&mut o)?;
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

/// Whether a create is a retry of a submission stored in the last 24 hours (same key and fingerprint).
fn is_replay(c: &Connection, app: &str, key: &str, fp: &str) -> bool {
    c.query_row("SELECT 1 FROM record_request WHERE app_id=? AND idem_key=? AND fingerprint=? AND created_at > ?",
        params![app, key, fp, now_ms() - IDEM_MS], |_| Ok(())).optional().ok().flatten().is_some()
}

fn busy() -> Response {
    let mut r = AtErr::new(StatusCode::SERVICE_UNAVAILABLE, "SERVER_BUSY", "the server is busy; retry in a few seconds").into_response();
    r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    r
}

fn too_many(secs: i64, message: String) -> Response {
    let mut r = AtErr::new(StatusCode::TOO_MANY_REQUESTS, "RATE_LIMIT_REACHED", message).into_response();
    r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(secs));
    r
}

/// `POST` creates; `PATCH` / `PUT` update by id or upsert (`/v0/{base}/{table}`).
async fn write(State(st): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, method: Method, Path((base, table)): Path<(String, String)>, h: HeaderMap, body: Result<Bytes, BytesRejection>) -> Response {
    write_any(st, peer, method, base, table, None, h, body).await
}

/// `PATCH` / `PUT /v0/{base}/{table}/{recordId}`: one record.
async fn write_one(State(st): S, ConnectInfo(peer): ConnectInfo<SocketAddr>, method: Method, Path((base, table, rid)): Path<(String, String, String)>, h: HeaderMap, body: Result<Bytes, BytesRejection>) -> Response {
    write_any(st, peer, method, base, table, Some(rid), h, body).await
}

#[allow(clippy::too_many_arguments)]
async fn write_any(st: Arc<AppState>, peer: SocketAddr, method: Method, base: String, table: String, rid: Option<String>, h: HeaderMap, body: Result<Bytes, BytesRejection>) -> Response {
    // A body over the 2 MB limit gets an error in Airtable's shape too, not axum's plain-text rejection.
    let body = match body {
        Ok(b) => b,
        Err(e) => return AtErr::new(e.status(), "INVALID_REQUEST_UNKNOWN", format!("the request body could not be read: {}", e.body_text())).into_response(),
    };
    write_inner(st, peer, method, base, table, rid, h, body).await.unwrap_or_else(IntoResponse::into_response)
}

#[allow(clippy::too_many_arguments)]
async fn write_inner(st: Arc<AppState>, peer: SocketAddr, method: Method, base: String, table: String, rid: Option<String>, h: HeaderMap, body: Bytes) -> Result<Response, AtErr> {
    let (hash, info) = key_info(&st, &h)?;
    if info.read {
        return Err(AtErr::new(StatusCode::FORBIDDEN, "INVALID_PERMISSIONS_OR_MODEL_NOT_FOUND", "this is a read key (tlr_…); writing records needs a write key (tl_…)"));
    }
    check_path(&base, &table)?;
    // Taken before decompressing and released by the writer, so many large requests at once cannot fill memory;
    // a gzip body is charged what it may inflate to (8 MB).
    let gz = h.get(header::CONTENT_ENCODING).is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"gzip"));
    let kb = if gz { 8 * 1024 } else { body.len().div_ceil(1024).max(1) };
    let Ok(permit) = st.record_budget.clone().try_acquire_many_owned(kb as u32) else {
        return Ok(busy());
    };
    let raw = decode_body(&h, body).map_err(|_| AtErr::bad("the request body is not valid gzip"))?;
    let v: Value = serde_json::from_slice(&raw).map_err(|_| AtErr::bad("the request body is not valid JSON"))?;
    let (records, ids, single, typecast, op) = if method == Method::POST {
        let (records, single, typecast) = parse_body(v)?;
        (records, vec![], single, typecast, Op::Create)
    } else {
        parse_update(v, rid, method == Method::PUT)?
    };
    // Updates and upserts are idempotent by themselves (the same request leaves the same records), so the header only
    // applies to creates.
    let idem = match h.get("idempotency-key").filter(|_| op == Op::Create) {
        None => None,
        Some(v) => Some(v.to_str().ok().filter(|s| !s.is_empty() && s.len() <= 128).map(String::from)
            .ok_or_else(|| AtErr::bad("Idempotency-Key must be 1 to 128 visible ASCII characters"))?),
    };
    let tl = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let (user, session, test) = (tl("x-tl-user"), tl("x-tl-session"), tl("x-tl-test"));
    let ip = client_ip(&st, peer, &h);
    // Everything that decides what gets stored, so a reused key can never swallow a different submission.
    let mut fp = Sha256::new();
    for part in ["POST", &base, &table, user.as_deref().unwrap_or(""), session.as_deref().unwrap_or(""), test.as_deref().unwrap_or("")] {
        fp.update(part.as_bytes());
        fp.update([0]);
    }
    fp.update(&raw);
    let idem = idem.map(|k| (k, hex::encode(fp.finalize())));
    // A retry of a stored submission only replays its ids, so it does not count towards the rate limit: a client
    // that lost the response to a full batch can confirm it at once.
    let replay = match &idem {
        Some((k, fp)) => {
            let (st, app, k, fp) = (st.clone(), info.app_id.clone(), k.clone(), fp.clone());
            tokio::task::spawn_blocking(move || is_replay(&st.db.lock().unwrap(), &app, &k, &fp)).await.unwrap_or(false)
        }
        None => false,
    };
    if !replay {
        if let Some(secs) = crate::read::window_hit(&st.record_rate, format!("{hash}/{ip}"), records.len() as u32, RECORDS_PER_MIN) {
            return Ok(too_many(secs, format!("more than {RECORDS_PER_MIN} records per minute from this client")));
        }
    }
    let upsert = matches!(op, Op::Upsert { .. });
    let batch = Batch {
        user_hash: user.map(|u| sha256_hex(&format!("{}{}{}", st.salt, info.app_id, u))),
        session_id: session.map(|s| s.chars().take(256).collect()),
        is_test: matches!(test.as_deref(), Some("1" | "true")),
        place: st.geo.lookup(ip),
        idem,
        import: None,
        op,
        ids,
        app_id: info.app_id,
        base_id: base,
        table,
        records,
        typecast,
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    if st.tx.try_send(WriteMsg::Records(Box::new(batch), tx, permit)).is_err() {
        return Ok(busy());
    }
    let created = rx.await.map_err(|_| AtErr::new(StatusCode::INTERNAL_SERVER_ERROR, "SERVER_ERROR", "the writer stopped; retry"))??;
    let mut body = if single {
        created.first().map(|c| record_json(&c.id, c.created_at, &c.fields)).unwrap_or(Value::Null)
    } else {
        json!({ "records": created.iter().map(|c| record_json(&c.id, c.created_at, &c.fields)).collect::<Vec<_>>() })
    };
    if upsert {
        let ids = |new: bool| created.iter().filter(|c| c.new == new).map(|c| c.id.clone()).collect::<Vec<_>>();
        body["createdRecords"] = ids(true).into();
        body["updatedRecords"] = ids(false).into();
    }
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

/// Keyset paging: every order ends with the record id, and `offset` is "<last record id>.<hash of the sort>". When the
/// sort is a field, the hash also covers when that record was last changed: if the admin edits it between two pages,
/// its sort value is no longer where the first page ended, so the offset is refused instead of skipping or repeating.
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
    let spec = |updated: i64| sha256_hex(&format!("{:?}/{}/{}", a.sort, a.desc, if path.is_some() { updated } else { 0 }))[..8].to_string();
    let (cmp, ord) = if a.desc { ("<", "DESC") } else { (">", "ASC") };
    let path_arg = || path.clone().map(Sql::Text);
    let mut sql = String::from("SELECT id, created_at, fields, updated_at FROM record WHERE table_id = ?");
    let mut args: Vec<Sql> = vec![Sql::Text(tid.clone())];
    if let Some(off) = &a.offset {
        let gone = || AtErr::invalid("LIST_RECORDS_ITERATOR_NOT_AVAILABLE", "this offset is no longer valid (its record was deleted or the sort changed); list again without offset");
        let (rid, h) = off.split_once('.').ok_or_else(gone)?;
        let lookup: Vec<Sql> = path_arg().into_iter().chain([Sql::Text(rid.into()), Sql::Text(tid.clone())]).collect();
        let (at, updated): (Sql, i64) = c.query_row(&format!("SELECT {key}, updated_at FROM record WHERE id = ? AND table_id = ?"), params_from_iter(lookup), |r| Ok((r.get(0)?, r.get(1)?))).optional()?.ok_or_else(gone)?;
        if h != spec(updated) {
            return Err(gone());
        }
        sql += &format!(" AND ({key}, id) {cmp} (?, ?)");
        args.extend(path_arg());
        args.extend([at, Sql::Text(rid.into())]);
    }
    sql += &format!(" ORDER BY {key} {ord}, id {ord} LIMIT ?");
    args.extend(path_arg());
    args.push(Sql::Integer(a.page + 1));
    let mut st = c.prepare(&sql)?;
    let mut rows: Vec<(String, i64, String, i64)> = st.query_map(params_from_iter(args), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_, _>>()?;
    let more = rows.len() as i64 > a.page;
    rows.truncate(a.page as usize);
    let records: Vec<Value> = rows.iter().map(|(id, ts, f, _)| {
        let mut m = parse_map(f);
        if !a.only.is_empty() {
            m.retain(|k, _| a.only.contains(k));
        }
        record_json(id, *ts, &m)
    }).collect();
    let mut out = json!({ "records": records });
    if let (true, Some(last)) = (more, rows.last()) {
        out["offset"] = format!("{}.{}", last.0, spec(last.3)).into();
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
        Batch { app_id: "a".into(), base_id: "b".into(), table: table.into(), records, typecast: false, user_hash: None, session_id: None, is_test: false, place: Default::default(), idem: None, import: None, op: Op::Create, ids: vec![] }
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
    fn tid(c: &Connection, table: &str) -> String {
        resolve(c, "a", "b", table).unwrap().unwrap()
    }

    fn counters(c: &Connection, t: &str) -> (i64, i64) {
        c.query_row("SELECT record_count, bytes FROM record_table WHERE id=?", [t], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    }

    fn real_bytes(c: &Connection, t: &str) -> i64 {
        c.query_row("SELECT coalesce(sum(length(CAST(fields AS BLOB))), 0) FROM record WHERE table_id=?", [t], |r| r.get(0)).unwrap()
    }

    #[test]
    fn field_definitions_are_checked_and_apply_to_future_writes() {
        let mut c = db();
        let mut b = batch("s", json!([{ "Score": "8" }]));
        b.typecast = true;
        apply(&mut c, b).unwrap();
        let t = tid(&c, "s");
        let f = |k: &str| FieldDef { name: "Score".into(), kind: k.into(), ..Default::default() };
        assert!(matches!(put_field(&c, "a", &t, f("color")), Err(AdminErr::Bad(_))));
        assert!(matches!(put_field(&c, "a", &t, FieldDef { required: true, admin_only: true, ..f("text") }), Err(AdminErr::Bad(_))));
        assert!(matches!(put_field(&c, "x", &t, f("number")), Err(AdminErr::NotFound)), "another app's table");
        let d = put_field(&c, "a", &t, FieldDef { options: Some(vec!["dropped".into()]), max_len: Some(5), ..f("number") }).unwrap();
        assert_eq!(d, vec![f("number")], "options that do not apply to the type are dropped");
        assert_eq!(apply(&mut c, batch("s", json!([{ "Score": "9" }]))).unwrap_err().kind, "INVALID_VALUE_FOR_COLUMN");
        apply(&mut c, batch("s", json!([{ "Score": 6 }]))).unwrap();
        let s = summary(&c, "a", &t, false).unwrap();
        assert_eq!(s["fields"][0]["avg"], json!(7.0), "the old \"8\" counts as a number: {s}");
    }

    #[test]
    fn deleting_a_field_removes_its_values_and_recounts() {
        let mut c = db();
        apply(&mut c, batch("fb", json!([{ "Keep": "a", "Junk": "xxxxxxxx" }, { "Junk": "y" }]))).unwrap();
        let t = tid(&c, "fb");
        delete_field(&c, "a", &t, "Junk").unwrap();
        assert_eq!(defs(&c, "fb").len(), 1);
        let n: i64 = c.query_row("SELECT COUNT(*) FROM record WHERE fields LIKE '%Junk%'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        assert_eq!(counters(&c, &t), (2, real_bytes(&c, &t)));
        assert!(matches!(delete_field(&c, "a", &t, "Junk"), Err(AdminErr::NotFound)));
    }

    #[test]
    fn the_admin_edits_only_admin_only_fields_and_it_counts_towards_the_quota() {
        let mut c = db();
        let rec = apply(&mut c, batch("fb", json!([{ "Comment": "hi" }]))).unwrap().remove(0);
        let t = tid(&c, "fb");
        put_field(&c, "a", &t, FieldDef { name: "Status".into(), kind: "single_select".into(), admin_only: true, options: Some(vec!["new".into(), "done".into()]), ..Default::default() }).unwrap();
        c.execute("UPDATE app SET record_limit = 1, record_bytes_limit = 1", []).unwrap();
        let edit = |m: Value| edit_record(&c, "a", &t, &rec.id, m.as_object().unwrap().clone());
        assert!(matches!(edit(json!({ "Comment": "changed" })), Err(AdminErr::Bad(_))), "client data stays as sent");
        assert!(matches!(edit(json!({ "Status": "lost" })), Err(AdminErr::Bad(_))));
        assert_eq!(Value::Object(edit(json!({ "Status": "done" })).unwrap()), json!({ "Comment": "hi", "Status": "done" }));
        assert_eq!(counters(&c, &t).1, real_bytes(&c, &t), "never refused over quota, but counted");
        edit(json!({ "Status": "" })).unwrap();
        assert_eq!(counters(&c, &t).1, real_bytes(&c, &t));
        assert!(matches!(edit_record(&c, "a", &t, "recNope", Map::new()), Err(AdminErr::NotFound)));
    }

    #[test]
    fn names_and_merging() {
        let mut c = db();
        apply(&mut c, batch("Ratings", json!([{ "Rating": 4, "A": "x" }]))).unwrap();
        apply(&mut c, batch("tblMIGRATED00000", json!([{ "Rating": "5", "B": true }, { "B": true }]))).unwrap();
        let (into, from) = (tid(&c, "Ratings"), tid(&c, "tblMIGRATED00000"));
        assert!(matches!(add_name(&c, "a", &into, "b", "tblMIGRATED00000"), Err(AdminErr::Bad(_))), "taken by the other table");
        assert!(matches!(remove_name(&c, "a", &into, "b", "Ratings"), Err(AdminErr::Bad(_))), "the last name stays");
        merge(&c, "a", &into, &from).unwrap();
        assert_eq!(c.query_row("SELECT COUNT(*) FROM record_table", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(tid(&c, "tblMIGRATED00000"), into, "the names follow the records");
        let kinds: Vec<(String, String)> = defs(&c, "Ratings").into_iter().map(|f| (f.name, f.kind)).collect();
        assert_eq!(kinds, [("Rating", "number"), ("A", "text"), ("B", "checkbox")].map(|(a, b)| (a.to_string(), b.to_string())), "the target's definitions win");
        assert_eq!(counters(&c, &into), (3, real_bytes(&c, &into)));
        add_name(&c, "a", &into, "b2", "Feedback").unwrap();
        apply(&mut c, { let mut b = batch("Feedback", json!([{ "Rating": 1 }])); b.base_id = "b2".into(); b }).unwrap();
        assert_eq!(counters(&c, &into).0, 4, "a write through the new name lands in the same table");
        remove_name(&c, "a", &into, "b2", "Feedback").unwrap();
        delete_table(&c, "a", &into).unwrap();
        assert_eq!(c.query_row("SELECT (SELECT COUNT(*) FROM record) + (SELECT COUNT(*) FROM record_table_name)", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn retention_purges_old_records_and_recounts() {
        let mut c = db();
        apply(&mut c, batch("fb", json!([{ "n": 1 }, { "n": 2 }]))).unwrap();
        let t = tid(&c, "fb");
        c.execute("UPDATE record SET created_at = created_at - 10 * 86400000 WHERE fields = '{\"n\":1}'", []).unwrap();
        assert_eq!(purge(&c).unwrap(), 0, "kept forever by default");
        c.execute("UPDATE record_table SET retention_days = 7", []).unwrap();
        assert_eq!(purge(&c).unwrap(), 1);
        assert_eq!(counters(&c, &t), (1, real_bytes(&c, &t)));
    }

    fn upd(table: &str, op: Op, user: Option<&str>, recs: Value) -> Batch {
        let list = recs.as_array().unwrap();
        let mut b = batch(table, Value::Array(list.iter().map(|r| r["fields"].clone()).collect()));
        b.ids = list.iter().map(|r| r["id"].as_str().map(String::from)).collect();
        b.user_hash = user.map(String::from);
        b.op = op;
        b
    }

    #[test]
    fn patch_merges_put_replaces_and_an_empty_value_clears() {
        let mut c = db();
        let id = apply(&mut c, batch("fb", json!([{ "Comment": "hi", "Rating": 3, "Note": "x" }]))).unwrap().remove(0).id;
        let t = tid(&c, "fb");
        put_field(&c, "a", &t, FieldDef { name: "Status".into(), kind: "text".into(), admin_only: true, ..Default::default() }).unwrap();
        edit_record(&c, "a", &t, &id, json!({ "Status": "seen" }).as_object().unwrap().clone()).unwrap();
        let r = apply(&mut c, upd("fb", Op::Update { replace: false }, None, json!([{ "id": id, "fields": { "Rating": 5, "Note": null } }]))).unwrap().remove(0);
        assert_eq!(Value::Object(r.fields), json!({ "Comment": "hi", "Rating": 5, "Status": "seen" }), "PATCH keeps what it leaves out; null clears");
        assert!(!r.new);
        let r = apply(&mut c, upd("fb", Op::Update { replace: true }, None, json!([{ "id": id, "fields": { "Rating": 1 } }]))).unwrap().remove(0);
        assert_eq!(Value::Object(r.fields), json!({ "Rating": 1, "Status": "seen" }), "PUT clears the client's other fields; the admin's stay");
        assert_eq!(counters(&c, &t), (1, real_bytes(&c, &t)));
        let e = apply(&mut c, upd("fb", Op::Update { replace: false }, None, json!([{ "id": id, "fields": { "Status": "done" } }]))).unwrap_err();
        assert_eq!(e.kind, "INVALID_VALUE_FOR_COLUMN", "admin-only fields stay the admin's");
        let e = apply(&mut c, upd("fb", Op::Update { replace: false }, None, json!([{ "id": "recNOPENOPENOPENO", "fields": {} }]))).unwrap_err();
        assert_eq!(e.status, StatusCode::NOT_FOUND);
        let e = apply(&mut c, upd("nope", Op::Update { replace: false }, None, json!([{ "id": id, "fields": {} }]))).unwrap_err();
        assert_eq!(e.status, StatusCode::NOT_FOUND, "an update never creates a table");
        assert!(resolve(&c, "a", "b", "nope").unwrap().is_none());
    }

    #[test]
    fn a_record_with_a_user_is_changed_only_by_that_user() {
        let mut c = db();
        let mut b = batch("fb", json!([{ "Comment": "mine" }]));
        b.user_hash = Some("u1".into());
        let id = apply(&mut c, b).unwrap().remove(0).id;
        let e = apply(&mut c, upd("fb", Op::Update { replace: false }, Some("u2"), json!([{ "id": id, "fields": { "Comment": "hacked" } }]))).unwrap_err();
        assert_eq!(e.status, StatusCode::FORBIDDEN);
        let e = apply(&mut c, upd("fb", Op::Update { replace: false }, None, json!([{ "id": id, "fields": { "Comment": "hacked" } }]))).unwrap_err();
        assert_eq!(e.status, StatusCode::FORBIDDEN, "nor without X-TL-User");
        assert!(apply(&mut c, upd("fb", Op::Update { replace: false }, Some("u1"), json!([{ "id": id, "fields": { "Comment": "edited" } }]))).is_ok());
    }

    #[test]
    fn an_upsert_merges_within_one_user_and_creates_otherwise() {
        let mut c = db();
        let up = |user: Option<&str>, recs: Value| upd("srv", Op::Upsert { replace: false, merge_on: vec!["Q".into()] }, user, recs);
        let first = apply(&mut c, up(Some("u1"), json!([{ "fields": { "Q": "nps", "Score": 7 } }, { "fields": { "Q": "nps", "Score": 9 } }]))).unwrap();
        assert!(first[0].new && !first[1].new && first[0].id == first[1].id, "the second record of the batch updates the first");
        let again = apply(&mut c, up(Some("u1"), json!([{ "fields": { "Q": "nps", "Score": 10 } }]))).unwrap().remove(0);
        assert!(!again.new && again.id == first[0].id && again.fields["Score"] == json!(10));
        let other = apply(&mut c, up(Some("u2"), json!([{ "fields": { "Q": "nps", "Score": 1 } }]))).unwrap().remove(0);
        assert!(other.new, "another user's record is never merged");
        let t = tid(&c, "srv");
        assert_eq!(counters(&c, &t), (2, real_bytes(&c, &t)));
        assert_eq!(apply(&mut c, up(None, json!([{ "fields": { "Q": "nps" } }]))).unwrap_err().kind, "INVALID_REQUEST_UNKNOWN", "needs X-TL-User");
        assert_eq!(apply(&mut c, up(Some("u1"), json!([{ "fields": { "Score": 3 } }]))).unwrap_err().kind, "INVALID_RECORDS", "the merge field needs a value");
        c.execute("UPDATE record SET user_hash = 'u1'", []).unwrap();
        assert_eq!(apply(&mut c, up(Some("u1"), json!([{ "fields": { "Q": "nps" } }]))).unwrap_err().kind, "INVALID_RECORDS", "two matches are refused");
        c.execute("UPDATE app SET record_limit = 2", []).unwrap();
        assert_eq!(apply(&mut c, up(Some("u3"), json!([{ "fields": { "Q": "new" } }]))).unwrap_err().kind, "RECORD_LIMIT_REACHED");
        assert_eq!(counters(&c, &t).0, 2, "nothing of a refused batch is kept");
    }

    #[test]
    fn an_import_keeps_ids_and_times_and_runs_again_safely() {
        let mut c = db();
        c.execute("UPDATE app SET auto_create_tables = 0", []).unwrap();
        let recs = || serde_json::from_value::<Vec<ImportRecord>>(json!([
            { "id": "recAAAAAAAAAAAAAA", "createdTime": "2024-02-29T08:00:00.000Z", "fields": { "Comment": "old", "Rating": "4" } },
            { "fields": { "Comment": "no id" } },
        ])).unwrap();
        assert_eq!(import(&mut c, "a", "b", "Imported", recs()).unwrap(), (2, 0), "creates the table although automatic creation is off");
        let (at, src, fields): (i64, String, String) = c.query_row("SELECT created_at, source, fields FROM record WHERE id = 'recAAAAAAAAAAAAAA'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((iso_ms(at).as_str(), src.as_str(), fields.as_str()), ("2024-02-29T08:00:00.000Z", "import", r#"{"Comment":"old","Rating":"4"}"#));
        assert_eq!(import(&mut c, "a", "b", "Imported", recs()).unwrap(), (1, 1), "the record with an id is skipped; one without an id cannot be recognised");
        assert_eq!(import(&mut c, "a", "b", "Copy", recs()).unwrap(), (2, 0), "the same data into another table is stored, under a derived id");
        assert_eq!(import(&mut c, "a", "b", "Copy", recs()).unwrap(), (1, 1), "and a rerun there skips it too");
        let t = tid(&c, "Imported");
        assert_eq!(counters(&c, &t), (3, real_bytes(&c, &t)));
        let copy: String = c.query_row("SELECT r.id FROM record r WHERE r.table_id = ? AND r.fields LIKE '%old%'", [tid(&c, "Copy")], |r| r.get(0)).unwrap();
        assert!(copy != "recAAAAAAAAAAAAAA" && is_record_id(&copy), "{copy}");
        put_field(&c, "a", &t, FieldDef { name: "Status".into(), kind: "text".into(), admin_only: true, ..Default::default() }).unwrap();
        let more = serde_json::from_value::<Vec<ImportRecord>>(json!([{ "fields": { "Status": "done" } }])).unwrap();
        assert_eq!(import(&mut c, "a", "b", "Imported", more).unwrap(), (1, 0), "an import may set admin-only fields");
        let bad_time = serde_json::from_value::<Vec<ImportRecord>>(json!([{ "createdTime": "yesterday", "fields": {} }])).unwrap();
        assert!(matches!(import(&mut c, "a", "b", "Imported", bad_time), Err(AdminErr::Bad(_))));
    }

    #[test]
    fn filtering_by_a_field_follows_its_type() {
        let mut c = db();
        apply(&mut c, batch("fb", json!([
            { "Comment": "Love the NEW widget", "Rating": 5, "Tags": ["ui", "bug"], "Done": true },
            { "Comment": "crashes", "Rating": 2, "Tags": ["bug"] },
        ]))).unwrap();
        let t = tid(&c, "fb");
        put_field(&c, "a", &t, FieldDef { name: "Tags".into(), kind: "multi_select".into(), ..Default::default() }).unwrap();
        let defs = table_defs(&c, "a", &t).unwrap();
        let n = |field: &str, value: &str| {
            let (cond, args) = field_match(&defs, "fields", field, value).unwrap();
            let [a, b] = args;
            c.query_row(&format!("SELECT COUNT(*) FROM record WHERE table_id = ? AND {cond}"), params![t, a, b], |r| r.get::<_, i64>(0)).unwrap()
        };
        assert_eq!(n("Comment", "new"), 1, "text contains, ignoring case");
        assert_eq!((n("Rating", "5"), n("Rating", "5.0"), n("Rating", "4")), (1, 1, 0), "a number equals");
        assert_eq!(n("Tags", "bug"), 2, "a multi select has the choice");
        assert_eq!(n("Tags", "b"), 0, "a choice matches whole");
        assert_eq!((n("Done", "1"), n("Done", "0")), (1, 1));
        assert!(field_match(&defs, "fields", "Rating", "five").is_err());
        assert!(field_match(&defs, "fields", "Nope", "x").is_err());
    }

    #[test]
    fn an_offset_is_refused_once_its_boundary_record_is_edited() {
        let mut c = db();
        apply(&mut c, batch("fb", json!([{ "n": 1 }, { "n": 2 }, { "n": 3 }, { "n": 4 }]))).unwrap();
        let t = tid(&c, "fb");
        put_field(&c, "a", &t, FieldDef { name: "Status".into(), kind: "text".into(), admin_only: true, ..Default::default() }).unwrap();
        let ids: Vec<String> = c.prepare("SELECT id FROM record ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
        for (id, s) in ids.iter().zip(["a", "b", "c", "d"]) {
            edit_record(&c, "a", &t, id, json!({ "Status": s }).as_object().unwrap().clone()).unwrap();
        }
        let list = |offset: Option<String>| list_query(&c, "a", "b", "fb", ListArgs { page: 2, offset, only: vec![], sort: Some("Status".into()), desc: false });
        let off = list(None).unwrap()["offset"].as_str().unwrap().to_string();
        edit_record(&c, "a", &t, &ids[3], json!({ "Status": "e" }).as_object().unwrap().clone()).unwrap();
        assert_eq!(list(Some(off.clone())).unwrap()["records"].as_array().unwrap().len(), 2, "an edit elsewhere keeps the offset");
        edit_record(&c, "a", &t, &ids[1], json!({ "Status": "z" }).as_object().unwrap().clone()).unwrap();
        assert_eq!(list(Some(off)).unwrap_err().kind, "LIST_RECORDS_ITERATOR_NOT_AVAILABLE", "the boundary moved, so the next page would skip or repeat");
    }

    #[test]
    fn rating_summary_and_csv() {
        let mut c = db();
        apply(&mut c, batch("nps", json!([{ "Score": 10, "Note": "=HYPERLINK(\"x\")" }, { "Score": 9 }, { "Score": 3, "Note": "a, b" }, { "Score": -1 }]))).unwrap();
        let t = tid(&c, "nps");
        put_field(&c, "a", &t, FieldDef { name: "Score".into(), kind: "rating".into(), min: Some(0.0), max: Some(10.0), ..Default::default() }).unwrap();
        let s = summary(&c, "a", &t, false).unwrap();
        let score = &s["fields"][0];
        assert_eq!(score["dist"].as_array().unwrap().len(), 11);
        assert_eq!(score["nps"], json!(33.0), "2 promoters and 1 detractor of 3; -1 is outside the scale: {score}");
        assert_eq!(s["fields"][1]["latest"].as_array().unwrap().len(), 2, "distinct notes stay a list");
        apply(&mut c, batch("p", json!([{ "Platform": "iOS" }, { "Platform": "iOS" }, { "Platform": "Android" }, { "Platform": "iOS" }]))).unwrap();
        let p = summary(&c, "a", &tid(&c, "p"), false).unwrap();
        assert_eq!(p["fields"][0]["top"], json!([{ "v": "iOS", "n": 3 }, { "v": "Android", "n": 1 }]), "repeated short text becomes shares: {p}");
        let csv = { let mut csv = String::new(); export_csv(&c, "a", &t, false, |chunk| { csv += &chunk; true }).unwrap(); csv };
        assert!(csv.starts_with("\u{feff}id,createdTime,Score,Note,country,city\r\n"), "{csv}");
        assert!(csv.contains(",10,\"'=HYPERLINK(\"\"x\"\")\",,"), "{csv}");
        assert!(csv.contains(",-1,,,"), "numbers are not defused: {csv}");
        assert!(csv.contains(",3,\"a, b\",,"), "{csv}");
        // Text with more than 20 distinct values stays a list of the latest entries.
        apply(&mut c, batch("v", Value::Array((0..30).map(|i| json!({ "Name": format!("n{i}") })).chain((0..30).map(|_| json!({ "Name": "same" }))).collect()))).unwrap();
        let v = summary(&c, "a", &tid(&c, "v"), false).unwrap();
        assert!(v["fields"][0].get("top").is_none() && v["fields"][0]["latest"].as_array().unwrap().len() == 5, "{v}");
    }
    #[test]
    fn a_large_export_arrives_in_chunks() {
        let mut c = db();
        apply(&mut c, batch("big", Value::Array((0..3000).map(|i| json!({ "Note": format!("{i:0>40}") })).collect()))).unwrap();
        let mut chunks = Vec::new();
        export_csv(&c, "a", &tid(&c, "big"), false, |chunk| { chunks.push(chunk); true }).unwrap();
        assert!(chunks.len() > 1 && chunks.concat().matches("\r\n").count() == 3001, "{} chunks", chunks.len());
        let mut n = 0;
        export_csv(&c, "a", &tid(&c, "big"), false, |_| { n += 1; false }).unwrap();
        assert_eq!(n, 1, "a cancelled download stops reading");
    }
    #[test]
    fn a_retry_after_its_records_are_gone_is_stored_again() {
        let mut c = db();
        let with = |table: &str| { let mut b = batch(table, json!([{ "n": 1 }, { "n": 2 }])); b.idem = Some(("k".into(), "fp".into())); b };
        let first = apply(&mut c, with("fb")).unwrap();
        delete_table(&c, "a", &tid(&c, "fb")).unwrap();
        let again = apply(&mut c, with("fb")).unwrap();
        assert_eq!(again.len(), 2, "never a 200 with nothing in it");
        assert_ne!(first[0].id, again[0].id);
        assert_eq!(apply(&mut c, with("fb")).unwrap()[0].id, again[0].id, "the new records replay from now on");
        assert_eq!(c.query_row("SELECT COUNT(*) FROM record", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
    }

    #[test]
    fn dates_are_real_calendar_days() {
        for ok in ["2024-02-29", "2026-04-30", "2026-12-31", "2026-11-24T08:00:00Z", "2026-11-24T08:00:00.123+08:00"] {
            assert!(is_date(ok), "{ok}");
        }
        for bad in ["2023-02-29", "2024-02-30", "2026-04-31", "2026-13-01", "2026-00-10", "2026-1-01", "26-11-24", "2026-11-24T25:00:00Z"] {
            assert!(!is_date(bad), "{bad}");
        }
    }

    #[test]
    fn field_names_that_cannot_be_sorted_are_refused_everywhere() {
        let mut c = db();
        for name in ["a\"b", "a\\b", "a\nb", " "] {
            let mut rec = Map::new();
            rec.insert(name.into(), json!(1));
            assert_eq!(apply(&mut c, batch("fb", Value::Array(vec![Value::Object(rec)]))).unwrap_err().kind, "INVALID_REQUEST_UNKNOWN", "{name:?}");
        }
        apply(&mut c, batch("fb", json!([{ "Ok name: 评分 (1-5)": 3 }]))).unwrap();
        let t = tid(&c, "fb");
        assert!(matches!(put_field(&c, "a", &t, FieldDef { name: "x\"y".into(), kind: "text".into(), ..Default::default() }), Err(AdminErr::Bad(_))));
        let page = list_query(&c, "a", "b", "fb", ListArgs { page: 10, offset: None, only: vec![], sort: Some("Ok name: 评分 (1-5)".into()), desc: true }).unwrap();
        assert_eq!(page["records"].as_array().unwrap().len(), 1, "every name that can be created can be sorted by");
    }
}
