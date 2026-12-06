//! Tables and records in the read API: `/r/v1/records` (raw records) and `/r/v1/query?table=…` (aggregates).
//! A record's `user` is the first 12 characters of its user hash, the same as an event's, so `where=user:…` on
//! `/r/v1/events` shows what the person who sent a record did in the app.

use super::{ApiErr, Ctx, P, RR, S, W, iso, meta, respond, run, window};
use crate::records::{FieldDef, field_match};
use axum::{Extension, extract::{Query, State}};
use rusqlite::{Connection, OptionalExtension, params_from_iter, types::Value as Sql};
use serde_json::{Map, Value, json};
use std::sync::Arc;

const COMMON: [&str; 6] = ["table", "days", "since", "until", "test", "format"];
const RECORDS_PARAMS: [&str; 3] = ["where", "limit", "cursor"];
const QUERY_PARAMS: [&str; 7] = ["where", "metric", "group_by", "interval", "order", "limit", "tz"];
/// Keys of a row besides the table's fields; a field with one of these names is shown as `fields.<name>`.
const ROW_KEYS: [&str; 6] = ["id", "time", "user", "test", "country", "city"];
const WHERE_HINT: &str = "use where=fields.<name>:<value> (text contains, number/rating/select equals, checkbox 1 or 0), where=user:<user>, where=country:<code> or where=city:<name>; repeat where= to AND several";

/// A table by its id (`tbl…`), `<base>/<name>`, or a name used in only one base.
fn find_table(c: &Connection, app: &str, t: &str) -> Result<(String, Vec<FieldDef>), ApiErr> {
    let unknown = || ApiErr::bad("unknown_table", format!("no table {t:?}"), "use a table from /r/v1/ → tables: its id, <base>/<name>, or a name");
    let by_id: Option<String> = c.query_row("SELECT id FROM record_table WHERE id=?1 AND app_id=?2", [t, app], |r| r.get(0)).optional()?;
    let id = match by_id {
        Some(id) => id,
        None => {
            let by_base: Option<String> = match t.split_once('/') {
                Some((base, name)) => c.query_row("SELECT table_id FROM record_table_name WHERE app_id=?1 AND base_id=?2 AND name=?3", [app, base, name], |r| r.get(0)).optional()?,
                None => None,
            };
            match by_base {
                Some(id) => id,
                None => {
                    let ids: Vec<String> = c.prepare("SELECT DISTINCT table_id FROM record_table_name WHERE app_id=?1 AND name=?2")?
                        .query_map([app, t], |r| r.get(0))?.collect::<Result<_, _>>()?;
                    match ids.len() {
                        0 => return Err(unknown()),
                        1 => ids.into_iter().next().unwrap(),
                        _ => return Err(ApiErr::bad("ambiguous_table", format!("{t:?} names tables in several bases"), "use <base>/<name> or the table id from /r/v1/ → tables")),
                    }
                }
            }
        }
    };
    let defs: String = c.query_row("SELECT fields FROM record_table WHERE id=?1", [&id], |r| r.get(0))?;
    Ok((id, serde_json::from_str(&defs).unwrap_or_default()))
}

/// The window for records: without `days` or `since` it covers every record (feedback comes in slowly).
fn records_window(p: &P) -> Result<W, ApiErr> {
    let mut w = window(p)?;
    if p.get("days").is_none() && p.get("since").is_none() {
        w.since = 0;
    }
    Ok(w)
}

/// `where=` conditions on records, with their parameters in order.
fn filters(p: &P, defs: &[FieldDef], args: &mut Vec<Sql>) -> Result<String, ApiErr> {
    let mut sql = String::new();
    for w in p.all("where") {
        let (f, v) = w.split_once(':').ok_or_else(|| ApiErr::bad("bad_where", format!("where={w:?}"), WHERE_HINT))?;
        let f = f.trim();
        if let Some(name) = f.strip_prefix("fields.") {
            let (cond, a) = field_match(defs, "r.fields", name, v).map_err(|e| ApiErr::bad("bad_where", e, "field names are listed in /r/v1/ → tables → fields"))?;
            sql += &format!(" AND {cond}");
            args.extend(a);
            continue;
        }
        let e = match f {
            "user" => "substr(r.user_hash, 1, 12)",
            "country" => "r.country",
            "city" => "r.city",
            _ => return Err(ApiErr::bad("unknown_field", format!("unknown field {f:?}"), WHERE_HINT)),
        };
        sql += &format!(" AND {e} = ?");
        args.push(Sql::Text(v.to_string()));
    }
    Ok(sql)
}

/// Raw records of one table, newest first, paged by `cursor`.
pub(super) async fn records(State(st): S, Extension(ctx): Extension<Ctx>, Query(raw): Query<Vec<(String, String)>>) -> RR {
    let p = P(raw);
    p.check(&[&COMMON, &RECORDS_PARAMS])?;
    let table = p.get("table").ok_or_else(|| ApiErr::bad("missing_table", "table is required", "add table=<id, base/name or name> from /r/v1/ → tables"))?.to_string();
    let w = records_window(&p)?;
    let limit = p.int("limit", 100, 1, 500)?;
    let cursor = match p.get("cursor") {
        None => None,
        Some(c) => Some(c.split_once('.').and_then(|(ts, id)| Some((ts.parse::<i64>().ok()?, id.to_string())))
            .ok_or_else(|| ApiErr::bad("bad_parameter", format!("cursor={c:?}"), "pass next_cursor exactly as returned"))?),
    };
    let (app, since, until, test, pw) = (ctx.app_id.clone(), w.since, w.until, w.test, P(p.0.clone()));
    let (rows, defs) = run(&st, move |c| {
        let (tid, defs) = find_table(c, &app, &table)?;
        let mut args: Vec<Sql> = vec![tid.into(), since.into(), until.into(), test.into(), test.into()];
        let mut sql = String::from("SELECT r.id, r.created_at, r.user_hash, r.is_test, r.country, r.city, r.fields FROM record r
            WHERE r.table_id = ? AND r.created_at >= ? AND r.created_at < ? AND (? = 2 OR r.is_test = ?)");
        sql += &filters(&pw, &defs, &mut args)?;
        if let Some((ts, id)) = cursor {
            sql += " AND (r.created_at, r.id) < (?, ?)";
            args.extend([Sql::Integer(ts), Sql::Text(id)]);
        }
        sql += " ORDER BY r.created_at DESC, r.id DESC LIMIT ?";
        args.push(Sql::Integer(limit + 1));
        let rows: Vec<(String, i64, Option<String>, bool, Option<String>, Option<String>, String)> = c.prepare(&sql)?
            .query_map(params_from_iter(args), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
            .collect::<Result<_, _>>()?;
        Ok((rows, defs))
    }).await?;
    let truncated = rows.len() as i64 > limit;
    let next = if truncated { rows.get(limit as usize - 1).map(|r| format!("{}.{}", r.1, r.0)) } else { None };
    // Fields in the table's order, so csv and md columns line up.
    let rows: Vec<Value> = rows.into_iter().take(limit as usize).map(|(id, ts, user, test, country, city, fields)| {
        let fields: Map<String, Value> = serde_json::from_str(&fields).unwrap_or_default();
        let mut o = Map::new();
        o.insert("id".into(), id.into());
        o.insert("time".into(), iso(ts).into());
        o.insert("user".into(), user.map(|u| u[..u.len().min(12)].to_string()).into());
        o.insert("test".into(), test.into());
        o.insert("country".into(), country.into());
        o.insert("city".into(), city.into());
        for f in &defs {
            if let Some(v) = fields.get(&f.name) {
                let key = if ROW_KEYS.contains(&f.name.as_str()) { format!("fields.{}", f.name) } else { f.name.clone() };
                o.insert(key, v.clone());
            }
        }
        Value::Object(o)
    }).collect();
    let mut m = meta(&ctx.app_id, &w);
    m["truncated"] = truncated.into();
    m["returned"] = rows.len().into();
    respond(&p, json!({ "meta": m, "next_cursor": next, "rows": rows }), Some("rows"))
}

/// An expression with `{v}` standing for the field's value; each `{v}` takes the field's path as a parameter.
fn with_value(template: &str, path: &str, args: &mut Vec<Sql>) -> String {
    let n = template.matches("{v}").count();
    args.extend((0..n).map(|_| Sql::Text(path.to_string())));
    template.replace("{v}", "json_extract(r.fields, ?)")
}

const NUM: &str = "(CASE WHEN typeof({v}) IN ('integer', 'real') THEN {v} END)";

/// Aggregates over one table's records: counts, users, and for numbers and ratings avg/min/max (and NPS on 0–10).
pub(super) async fn query(st: Arc<crate::AppState>, ctx: Ctx, p: P) -> RR {
    p.check(&[&COMMON, &QUERY_PARAMS])?;
    let table = p.get("table").unwrap_or_default().to_string();
    let w = records_window(&p)?;
    let limit = p.int("limit", 100, 1, 1000)?;
    let interval = p.get("interval").unwrap_or("none").to_string();
    let bucket = match interval.as_str() {
        "none" => None,
        "hour" => Some("strftime('%Y-%m-%d %H:00', r.created_at/1000 + {tz}, 'unixepoch')"),
        "day" => Some("strftime('%Y-%m-%d', r.created_at/1000 + {tz}, 'unixepoch')"),
        "week" => Some("date(r.created_at/1000 + {tz}, 'unixepoch', 'weekday 0', '-6 days')"),
        "month" => Some("strftime('%Y-%m', r.created_at/1000 + {tz}, 'unixepoch')"),
        o => return Err(ApiErr::bad("bad_interval", format!("interval={o:?}"), "use none, hour, day, week or month")),
    }.map(|b| b.replace("{tz}", &(w.tz_min * 60).to_string()));
    let metrics: Vec<String> = p.get("metric").unwrap_or("records").split(',').map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).collect();
    let groups: Vec<String> = p.get("group_by").map(|g| g.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()).unwrap_or_default();
    if metrics.is_empty() {
        return Err(ApiErr::bad("bad_metric", "metric is empty", "metric is one or more of: records, users, avg(fields.<name>), min(…), max(…), nps(fields.<0–10 rating>)"));
    }
    if groups.len() > 3 {
        return Err(ApiErr::bad("too_many_groups", "group_by takes at most 3 fields", "drop a field, or run two queries"));
    }
    let by_key = match p.get("order") {
        None => bucket.is_some(),
        Some("key") => true,
        Some("value") => false,
        Some(o) => return Err(ApiErr::bad("bad_parameter", format!("order={o:?}"), "use order=value or order=key")),
    };
    let (app, since, until, test) = (ctx.app_id.clone(), w.since, w.until, w.test);
    let (metrics2, groups2, pw) = (metrics.clone(), groups.clone(), P(p.0.clone()));
    let (rows, truncated) = run(&st, move |c| {
        let (tid, defs) = find_table(c, &app, &table)?;
        let field = |name: &str| defs.iter().find(|f| f.name == name).ok_or_else(|| ApiErr::bad("unknown_field", format!("unknown field {name:?}"), "field names are listed in /r/v1/ → tables → fields"));
        // Pieces in the order they appear in the SQL, each with its own parameters.
        let (mut select, mut sel_args, mut joins, mut join_args) = (Vec::new(), Vec::new(), String::new(), Vec::new());
        if let Some(b) = &bucket {
            select.push(format!("{b} AS t"));
        }
        for (i, g) in groups2.iter().enumerate() {
            let e = match g.as_str() {
                "user" => "substr(r.user_hash, 1, 12)".to_string(),
                "country" => "r.country".to_string(),
                "city" => "r.city".to_string(),
                "test" => "r.is_test".to_string(),
                g => {
                    let name = g.strip_prefix("fields.").ok_or_else(|| ApiErr::bad("unknown_field", format!("unknown group_by field {g:?}"), "group by fields.<name>, user, country, city or test"))?;
                    let f = field(name)?;
                    let path = format!("$.\"{name}\"");
                    if f.kind == "multi_select" {
                        // Each choice counts once: a record with two choices is in both groups.
                        joins += &format!(", json_each(r.fields, ?) AS j{i}");
                        join_args.push(Sql::Text(path));
                        format!("j{i}.value")
                    } else {
                        sel_args.push(Sql::Text(path));
                        "CAST(json_extract(r.fields, ?) AS TEXT)".to_string()
                    }
                }
            };
            select.push(format!("COALESCE(NULLIF({e}, ''), '(none)') AS g{i}"));
        }
        for (i, m) in metrics2.iter().enumerate() {
            let bad = || ApiErr::bad("bad_metric", format!("unknown metric {m:?}"), "metric is one or more of: records, users, avg(fields.<number>), min(…), max(…), nps(fields.<0–10 rating>)");
            let e = match m.as_str() {
                "records" => "COUNT(DISTINCT r.id)".to_string(),
                "users" => "COUNT(DISTINCT r.user_hash)".to_string(),
                m => {
                    let (fun, rest) = m.split_once('(').ok_or_else(bad)?;
                    let name = rest.strip_suffix(')').and_then(|r| r.strip_prefix("fields.")).ok_or_else(bad)?;
                    let f = field(name)?;
                    if f.kind != "number" && f.kind != "rating" {
                        return Err(ApiErr::bad("bad_metric", format!("{name:?} is a {}, not a number or rating", f.kind), "avg, min, max and nps take a number or rating field"));
                    }
                    let path = format!("$.\"{name}\"");
                    match fun {
                        "avg" | "min" | "max" => with_value(&format!("{}({NUM})", fun.to_uppercase()), &path, &mut sel_args),
                        "nps" if f.kind != "rating" || (f.min.unwrap_or(1.0), f.max.unwrap_or(5.0)) != (0.0, 10.0) =>
                            return Err(ApiErr::bad("bad_metric", format!("nps needs a rating on a 0–10 scale; {name:?} is a {} on {}–{}", f.kind, f.min.unwrap_or(1.0), f.max.unwrap_or(5.0)),
                                "set the field to a rating from 0 to 10 in the admin UI (Fields), or use avg")),
                        "nps" => with_value(&format!(
                            "ROUND(100.0 * (SUM({NUM} BETWEEN 9 AND 10) - SUM({NUM} BETWEEN 0 AND 6)) / NULLIF(SUM({NUM} BETWEEN 0 AND 10), 0))"), &path, &mut sel_args),
                        _ => return Err(bad()),
                    }
                }
            };
            select.push(format!("{e} AS m{i}"));
        }
        let mut args = sel_args;
        args.extend(join_args);
        args.extend([Sql::Text(tid), Sql::Integer(since), Sql::Integer(until), Sql::Integer(test), Sql::Integer(test)]);
        let extra = filters(&pw, &defs, &mut args)?;
        let keys: Vec<String> = bucket.iter().map(|_| "t".to_string()).chain((0..groups2.len()).map(|i| format!("g{i}"))).collect();
        let group = if keys.is_empty() { String::new() } else { format!(" GROUP BY {}", keys.join(", ")) };
        let order = if by_key && !keys.is_empty() { format!(" ORDER BY {}", keys.join(", ")) } else { " ORDER BY m0 DESC".to_string() };
        args.push(Sql::Integer(limit + 1));
        let sql = format!("SELECT {} FROM record r{joins} WHERE r.table_id = ? AND r.created_at >= ? AND r.created_at < ? AND (? = 2 OR r.is_test = ?){extra}{group}{order} LIMIT ?", select.join(", "));
        let mut rows = crate::admin::q(c, &sql, &args.iter().map(|a| a as &dyn rusqlite::ToSql).collect::<Vec<_>>())?;
        let truncated = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        Ok((rows, truncated))
    }).await?;
    let rows: Vec<Value> = rows.into_iter().map(|r| {
        let mut o = Map::new();
        if r.get("t").is_some() { o.insert("t".into(), r["t"].clone()); }
        for (i, g) in groups.iter().enumerate() { o.insert(g.clone(), r[format!("g{i}")].clone()); }
        for (i, m) in metrics.iter().enumerate() { o.insert(m.clone(), r[format!("m{i}")].clone()); }
        Value::Object(o)
    }).collect();
    let mut m = meta(&ctx.app_id, &w);
    m["truncated"] = truncated.into();
    m["returned"] = rows.len().into();
    m["query"] = json!({ "table": p.get("table"), "metric": metrics, "group_by": groups, "interval": interval, "where": p.all("where") });
    respond(&p, json!({ "meta": m, "rows": rows }), Some("rows"))
}

/// The app's tables for `/r/v1/`: how to address each one, its fields and how many records it has.
pub(super) fn describe(c: &Connection, app: &str) -> rusqlite::Result<Vec<Value>> {
    let rows: Vec<(String, Option<String>, String, String, i64, Option<i64>, String)> = c.prepare(
        "SELECT t.id, t.title, t.mode, t.fields, t.record_count, (SELECT max(created_at) FROM record WHERE table_id = t.id),
                (SELECT json_group_array(base_id || '/' || name) FROM record_table_name WHERE table_id = t.id)
         FROM record_table t WHERE t.app_id = ?1 ORDER BY t.created_at")?
        .query_map([app], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
        .collect::<Result<_, _>>()?;
    Ok(rows.into_iter().map(|(id, title, mode, fields, n, last, names)| {
        let fields: Vec<FieldDef> = serde_json::from_str(&fields).unwrap_or_default();
        let fields: Vec<Value> = fields.iter().map(|f| {
            let mut o = json!({ "name": f.name, "type": f.kind });
            if let Some(t) = &f.title { o["title"] = t.clone().into(); }
            if let Some(opts) = &f.options { o["options"] = opts.clone().into(); }
            if f.kind == "rating" { o["scale"] = json!([f.min.unwrap_or(1.0), f.max.unwrap_or(5.0)]); }
            if f.admin_only { o["set_by"] = "admin".into(); }
            o
        }).collect();
        json!({ "id": id, "names": serde_json::from_str::<Value>(&names).unwrap_or_default(), "title": title, "mode": mode,
                "records": n, "last_record_at": last.map(iso), "fields": fields })
    }).collect())
}
