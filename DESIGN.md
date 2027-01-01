# TelemetryLite — design

English | [简体中文](DESIGN.zh-CN.md)

> Status: implemented and released (see the Releases page). This document describes the system **as built**; the last section lists what is deliberately not implemented yet.
> Goal: a lightweight, self-hosted data backend for iOS / Android and similar apps — one Rust binary plus SQLite — that replaces **TelemetryDeck** for usage analytics (its SDKs and **OTLP/HTTP Logs** send here) and **Airtable** for what people write in the app (Airtable's records API, §10).

## 1. Decisions

| Topic | Decision |
|---|---|
| OTLP scope | **Logs only**; a LogRecord is an "event". Metrics and traces are accepted and discarded (§4.2) |
| Internal data model | A TelemetryDeck-style **signal** wide table; OTLP LogRecords are mapped into it |
| Accounts | One admin, many apps; each app can issue several write keys and several read keys |
| Scale | Self-hosted single machine, up to about 1 M events per day |
| Privacy | Never store IPs; GeoIP is resolved in memory and only country / region / city are kept |
| Onboarding | **AI-assisted integration**: the UI generates a per-app prompt (server URL, app id, key filled in) that a coding agent follows to integrate the SDK |
| UI languages | English (default) and Chinese, switchable in the page; docs and CLI output are bilingual too |
| Records | Surveys, ratings and feedback as tables and records, written with the same write key through an **Airtable-compatible** API (§10) |

## 2. Architecture

```
 iOS / Android app                              browser
 ├─ TelemetryDeck SDK ──POST /k/<key>/v2/──┐      │
 └─ OTel SDK ──POST /v1/logs ──────────────┤      │ /api/*  (cookie session)
                                           ▼      ▼
                    ┌────────────────────────────────────────────┐
                    │  axum HTTP server (single process)          │
                    │  ingest: auth → decode → normalize → limits │
                    │        │                                    │
                    │        ▼  bounded mpsc channel              │
                    │  writer thread: batches into one transaction│
                    │        │                                    │
                    │  SQLite (WAL) ◄── admin API (own connection)│
                    │  background: retention purge, GeoIP update  │
                    │  static page: web/index.html (include_str!) │
                    └────────────────────────────────────────────┘
```

- **Single writer**: every write goes through one thread that drains the queue into one transaction, so there is no write-lock contention. Admin/query code uses a separate connection (WAL lets readers run alongside the writer).
- **Bounded queue + backpressure**: when the queue is full the server answers `503 + Retry-After`; SDKs retry, memory stays bounded.
- **Everything embedded**: the UI is one HTML file embedded with `include_str!`, so deployment is one file.
- **Hot path never touches SQLite for auth**: write keys live in an in-memory map (SHA-256 → app id) refreshed whenever keys change.

## 3. Data model (SQLite)

```sql
CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);      -- salt, admin password hash
CREATE TABLE app (
  id TEXT PRIMARY KEY,                -- UUID (the TelemetryDeck "appID")
  name TEXT NOT NULL, created_at INTEGER NOT NULL,
  retention_days INTEGER NOT NULL DEFAULT 90
);
CREATE TABLE api_key (
  id TEXT PRIMARY KEY, app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  label TEXT NOT NULL, prefix TEXT NOT NULL,   -- first 10 chars, for display
  key_hash TEXT NOT NULL UNIQUE,               -- hex SHA-256; keys are high-entropy, no argon2 needed
  created_at INTEGER NOT NULL, revoked_at INTEGER
);
CREATE TABLE signal (
  id INTEGER PRIMARY KEY,
  app_id TEXT NOT NULL, ts INTEGER NOT NULL, received_at INTEGER NOT NULL,   -- unix ms
  type TEXT NOT NULL, user_hash TEXT, session_id TEXT, float_value REAL,
  is_test INTEGER NOT NULL DEFAULT 0,
  app_version TEXT, build TEXT, os TEXT, os_version TEXT, device_model TEXT,  -- common dimensions as columns
  locale TEXT, sdk TEXT,
  country TEXT, region TEXT, city TEXT,                                       -- from GeoIP, NULL when disabled
  payload TEXT NOT NULL DEFAULT '{}'                                           -- remaining parameters, JSON
);
CREATE INDEX signal_app_ts   ON signal(app_id, ts);
CREATE INDEX signal_app_type ON signal(app_id, type, ts);
```

- Common dimensions are real columns because charts group by them constantly; everything else stays in `payload` and can be queried with SQLite JSON functions.
- Pragmas: `journal_mode=WAL`, `synchronous=NORMAL`, `busy_timeout=5000`, `foreign_keys=ON`.
- Retention: every hour, expired rows are deleted in batches of 10,000 per app retention setting.
- **Schema versioning**: the schema version lives in `PRAGMA user_version` (1 = every release up to 0.1.8, raised by one with each schema change since; what each version added is listed at `SCHEMA_VERSION` in `db.rs`; databases from before versioning have 0 and are accepted). To change the schema, bump `SCHEMA_VERSION` in `db.rs` and append a step to `MIGRATIONS`; pending steps run on start, each in a transaction. A database with a *newer* version than the binary knows is refused with a clear error, so an older binary (for example after a rollback) never touches a schema it does not understand. `telemetrylite --version` also prints `schema N`, so `install.sh` knows when a start will migrate: it then copies the database before the restart and restores the copy on a rollback.
- Dashboard queries scan the indexed raw table directly (no pre-aggregation yet — see §11).

## 4. Ingest

### 4.1 TelemetryDeck: `POST /k/<key>/v2/`

Verified against the Swift SDK source: the SDK posts to `{baseURL}/v2/` (or `/v2/namespace/{ns}/`) with only a `Content-Type` header — **there is no auth header**, so the write key travels in the base URL path (`https://host/k/<key>/`).

- Body: array of signals with `appID`, `clientUser`, `sessionID`, `type`, `payload` (string dictionary), `floatValue`, `isTestMode` (a string `"true"/"false"`; booleans are accepted too), `receivedAt` (`yyyy-MM-dd'T'HH:mm:ssZ`, offset like `+0000`; RFC 3339 is accepted too).
- The app is determined by the key; the body's `appID` is ignored.
- New SDKs send every parameter under two names (`TelemetryDeck.AppInfo.version` and the deprecated `appVersion`). The new name wins, the old name is a fallback, and duplicates are removed from the payload.
- **System-noise filtering**: a recent SDK attaches about 50 `TelemetryDeck.*` system parameters to every signal (calendar, accessibility, screen metrics, retention counters, …), about 1.4 KB per event. About 30 of them are dropped on ingest (payload shrinks to about 350 bytes). Kept: dimensions (version, build, OS, device, locale, SDK) as columns; `RunContext.isTestFlight/isAppStore/isDebug/isSimulator`, `UserPreference.language/region`, `Device.timeZone`; and every parameter of the SDK's preset events (purchase, error, navigation, …) plus your own parameters. The filter runs before the 50-key cap so custom parameters can never be crowded out.

### 4.2 OTLP: `POST /v1/logs`

- **OTLP/HTTP** with `application/x-protobuf` or `application/json`, gzip request bodies supported. No gRPC (OTLP/HTTP is the common choice on mobile and avoids tonic).
- Auth: `Authorization: Bearer <key>`, `x-api-key`, or the path `/k/<key>/v1/logs`.
- Only the needed subset of the Logs messages is declared with `prost` (no protoc, no full `opentelemetry-proto`).
- Mapping:

| OTLP | signal |
|---|---|
| `LogRecord.event_name` (else attribute `event.name`, else string body) | `type` |
| `time_unix_nano` (else `observed_time_unix_nano`) | `ts` |
| attribute `user.id` / `enduser.id` (salted and hashed, never stored raw) | `user_hash` |
| attribute `session.id` | `session_id` |
| resource `service.version` / `os.name` / `os.version` / `device.model.*` / `telemetry.sdk.name` | dimension columns |
| other attributes | `payload` |

- `/v1/metrics` and `/v1/traces` return `200` and discard, so clients do not retry.

### 4.3 Common behavior

- Body limit 2 MB (the decompressed size is capped at 8 MB); at most 1000 signals per request; at most 50 payload keys per signal; values are cut at 1 KB.
- A timestamp more than 7 days away from now is treated as a bad client clock and replaced by the receive time.
- `user_hash = SHA-256(server salt + app id + client user)`; the salt is generated on first start and stored in `meta`.
- Never stores IPs (§4.4).

### 4.4 GeoIP (country / region / city)

- **Database: IP2Location LITE DB11 (mmdb) when `TL_IP2LOCATION_TOKEN` is set, otherwise DB-IP "IP to City Lite" (mmdb).** IP2Location publishes on the 1st and 15th, DB-IP monthly; both are read directly by the `maxminddb` crate through a memory map (idle RSS stays around 10 MB); IP2Location's mmdb uses the GeoLite2-City layout, so one lookup path serves both. DB-IP needs no account (CC BY 4.0) but is poor for China: it puts about 8% of Chinese IPv4 (whole carrier ranges registered at their headquarters) at "Jinrongjie" in Beijing and many Guangdong ranges at Guangzhou. On 687 real Chinese client IPs its city matched IP2Location only 28% of the time, while the domestic databases (qqwry, GeoCN, ip2region) matched 50–59%. IP2Location LITE needs a free account and token and is CC BY-SA 4.0. MaxMind GeoLite2 was rejected because it needs an account and a license key, its EULA imposes update obligations, and it has no city for over half of Chinese IPs.
- Size: about 92 MB (IP2Location) or 127 MB (DB-IP) unpacked. To save space point `TL_GEOIP_DB` at the Country Lite file instead; the code reads whichever of country/region/city exists.
- Default: without `TL_GEOIP_DB` or auto update, no lookup happens and the three columns are NULL.
- Auto update (`TL_GEOIP_AUTO_UPDATE=true`): IP2Location is fetched as a zip with the token (`file=DB11LITEMMDB`) and the mmdb is extracted; an invalid token or exhausted download quota returns text instead of a zip, which is reported in the warning (the token itself is never logged). Download on start if missing; after that, download when a newer release should be out, and otherwise sleep until the next one can be (the next 1st or 15th at 00:00 UTC+8, or when the DB-IP file turns 30 days old), logging the time of the next check: IP2Location publishes on the 1st and 15th, so a database built before the latest of those dates is refreshed (dates in UTC+8, IP2Location's time zone: the 15 December 2026 release was built at 04:21 that day there, still the 14th in UTC; a build on the day before also counts); DB-IP publishes monthly, so its file is refreshed when older than 30 days. Tries are at least 6 hours apart and at most 4 per release (unlimited while the file is missing), so a late release cannot use up the IP2Location download quota. The file is downloaded to a temp name, verified to open, atomically renamed and hot-reloaded. Failures are logged as warnings and never affect ingest.
- Client IP: the TCP peer, except that `X-Forwarded-For` / `X-Real-IP` are trusted only when the peer is loopback or in `TL_TRUSTED_PROXY`. Private and loopback addresses are skipped. Location attributes sent by clients are ignored. DB-IP city names often carry a district suffix (`San Francisco (South Beach)`); it is stripped on ingest, and the city breakdown strips it for older rows too, so one city is one entry.
- Attribution: the README credits IP2Location LITE and DB-IP.com; the admin UI footer names the source in use (IP2Location LITE with a token, otherwise DB-IP) with the database build date, and shows nothing when no database is loaded.

## 5. Keys and authentication

**Write keys (for SDKs)**: `tl_<32 random bytes, base64url>`; shown once at creation, only the SHA-256 is stored. Several per app (each needs a name; the UI suggests the current time), revocable at any time, write-only for that app. Authentication is a lookup in the in-memory map.

**Read keys (for analysis tools and AI agents)**: same table (`api_key.kind = 'read'`, schema version 2; existing keys are migrated as `write`), prefix `tlr_`, bound to one app, shown once, revocable. The in-memory map is `hash → (app id, is_read)`: the ingest endpoints refuse a read key (`403`) and `/r/v1/*` refuses a write key (`403 wrong_key_type`), so neither kind can do the other's job. Read keys are sent as `Authorization: Bearer` (never in the path) and cannot reach `/api/*`.

### 5.1 Read API (`/r/v1`)

`GET /r/v1/` (self-description), `/overview` (totals with change versus the previous period, trend, top events, breakdowns, errors, weekly retention), `/events` (raw events, `where=field:value`, cursor paging), `/query` (metric × up to 3 group-by fields × interval). Full reference: [docs/READ_API.md](docs/READ_API.md).

- Built for agents: self-describing, a `meta` block on every response, unknown parameters rejected, errors as `{error, message, hint}`, ISO 8601 timestamps, optional `csv` / `md` output, nothing truncated silently (`truncated`, `next_cursor`).
- Safe by construction: no raw SQL; fields are whitelisted, `payload.<key>` is bound as a JSON path parameter, filter values are bound parameters.
- Protection of the write path: queries run on their own connection with `PRAGMA query_only`, at most 4 at a time, cancelled after 5 s via SQLite's interrupt handle; 120 requests per minute per key (in memory).

**Admin**: one admin. The password is generated on first start and logged once, or set with `TL_ADMIN_PASSWORD` (applied on every start, which is also the way to reset it); stored as an argon2 hash. A login sets an opaque random token in an `HttpOnly; SameSite=Strict` cookie (`Secure` when `X-Forwarded-Proto` is https); sessions live in memory for 30 days and are lost on restart. Failed logins are delayed 0.5 s and rate-limited by nginx. TLS terminates at nginx (§9).

## 6. Admin UI

One HTML file, plain JavaScript, inline SVG charts, light/dark by system setting.

- **Login**, **apps** list and creation.
- **Platform filter**: when an app has data from more than one platform (the `os` column: `iOS`, `Android`, … — Swift SDK sends `iOS`/`macOS`/…, Kotlin SDK sends `Android`, OTLP uses `os.name`; letter case is normalized on ingest), a *Platform* dropdown appears in the toolbar of every data page and of the Events page. Every statistics endpoint takes an optional `platform` parameter (bound as a SQL parameter, never spliced into the query); `/api/apps/{id}/platforms` lists the platforms of the last 90 days. The choice is remembered for the browser session. The header numbers always cover the whole app. One app with a filter is the recommended setup for iOS + Android; use separate apps only if you want fully separate keys, retention periods and dashboards.
- **Header**: an app switcher, and three headline numbers over the last 90 days of live data: users, most used SDK, errors.
- **Overview**: range (24 h / 7 d / 30 d / 90 d), live vs test data (a banner says how many events of the other kind are hidden, with a one-click switch), tiles (users in the last hour, active users, events, sessions), active-users line chart and events bar chart, **weekly retention cohorts** (last 8 weeks, weeks start on Monday), **app versions over time** (share of users, top 8 versions), top events with their user counts, and breakdowns by app version, OS version, device model, locale, country (shown by name in the UI language, via the browser's `Intl.DisplayNames`) and city. Charts have grid lines and a hover card like TelemetryDeck's (bold date, then one row per series with a colour dot, name and bold value; stacked charts show each series' share to two decimals and **focus the series under the pointer**: it keeps its colour in every column while the others fade, and the matching legend item and card row are emphasized; the hovered column is highlighted); the retention heatmap has its own hover card (retention to two decimals and the week, when the cohort first appeared, and the user count); missing time buckets are filled with zero and bucketed in the browser's time zone.
- **Users**: new users per day and new vs returning users. A user is new on the day their first event appears in the stored data (so after a retention purge, long-gone users can show up as new again).
- **Event types**: every event type with users, events and last-seen time; a name opens the Events page filtered to it.
- **Errors**: trend and a table grouped by error id and category, from the SDK's preset `TelemetryDeck.Error.occurred` event.
- **Events**: recent raw events (live and test together, or either alone; the choice is remembered in the browser), fuzzy event-name filter (case-insensitive substring, applied as you type), a coloured square per event derived from the user hash (same user, same colour; hover shows the hash; click to show only that user), the user's local time under each time (from the SDK's `Device.timeZone`, else guessed from the country/city and marked ≈), custom parameters inline, `TelemetryDeck.*` system parameters collapsed.
- **Test-data rules**: from the Events page a user can be marked as a test user, optionally with every identical device (model plus screen resolution, when the SDK reports one). Rules live in `test_rule`; the writer applies them to new events inside its transaction, and adding or removing a rule updates the stored ones in small steps. `signal.is_test` stays the only column queries read; `signal.test_by_rule` marks events a rule turned from live to test, so removing the rule restores exactly those and never the test events the app sent itself. Records are not affected.
- **Watched events**: per app, up to 20 event types (`app.watched_events`, a JSON array, schema version 6), set in Settings and matched exactly. The overview's top events always include them (appended with their counts, or zero, when they fall outside the top 20; the stats endpoint flags them `"watched": true`) and shows them in bold orange; Event types shows them in bold orange; the Events page gives their rows a highlighted background and a bold name. The read API (`/r/v1/overview`) is unchanged.
- **Settings**: rename, retention days, read-key management and an **analysis prompt** for AI agents (server URL and read key filled in; see §5.1), write-key management (copy-once keys with ready-made integration snippets, revoke), an **AI-agent integration prompt** (filled in with the browser's server URL, the app id and — once issued — the write key, in the UI language; the text lives in `web/index.html` and must be kept in sync with `docs/AGENT_PROMPT*.md`), delete app.
- **Refresh**: a manual Refresh button (default) and an optional auto refresh (10 s / 30 s / 1 min / 5 min, remembered in the browser). Both only re-fetch data and update the view in place; auto refresh pauses in background tabs, never overlaps requests, and the events page leaves the DOM alone when there is nothing new, so expanded parameters stay open.
- **Languages**: English by default, Chinese selectable from the header; the choice is remembered in `localStorage`.

## 7. Code layout

```
src/main.rs      startup, environment configuration, routing, graceful shutdown, retention job
src/db.rs        schema, writer thread, retention purge
src/ingest.rs    TelemetryDeck and OTLP handlers, normalization, limits
src/admin.rs     /api/*: sessions, apps, keys, and the stats / users / retention / versions / errors / event queries
src/read.rs      /r/v1/*: read-key auth, rate limit, describe / overview / events / query
src/geo.rs       mmdb loading (hot reload), download and update
src/i18n.rs      log language (English / Chinese)
web/index.html   the whole admin UI
scripts/         install.sh (server installer), deploy.sh (from source), release.sh (local cross build), regress.py (black-box regression test)
.github/workflows/ci.yml   tests on every push; release builds on v* tags
```

Main dependencies: `axum`, `tokio`, `rusqlite` (bundled), `prost`, `serde_json`, `flate2`, `argon2`, `sha2`, `maxminddb`, `ureq`, `tracing`. Release binary about 5 MB (strip + LTO), static musl.

## 8. Configuration (environment variables)

`TL_LISTEN` (default `127.0.0.1:8888`), `TL_DB_PATH` (`./telemetrylite.db`), `TL_ADMIN_PASSWORD`, `TL_GEOIP_DB`, `TL_GEOIP_AUTO_UPDATE` (default false), `TL_IP2LOCATION_TOKEN` (auto update uses IP2Location LITE instead of DB-IP), `TL_TRUSTED_PROXY` (extra trusted proxy IPs, no CIDR), `TL_LANG` (`zh` for Chinese log messages).

## 9. Deployment and release

- Put nginx in front: it terminates HTTPS, limits the body size, rate-limits `/api/login`, and passes the real client IP in `X-Forwarded-For` (overwriting, never appending). The service listens on `127.0.0.1` only.
- **`scripts/install.sh`** (served from the GitHub Release, run with `curl | sh`): detects OS, CPU (x86_64 / aarch64), privileges, downloader, systemd, port use and reverse proxy, prints a plan, verifies the binary against `SHA256SUMS`, then installs, upgrades or uninstalls. With `--domain` it writes an nginx config and requests a Let's Encrypt certificate. Output is bilingual (English default, Chinese by locale or `--lang zh`). `--dry-run` changes nothing.
- **Updates**: `install.sh` is idempotent. If a binary or service file exists it is an update: it compares the installed binary's SHA-256 with the release's `SHA256SUMS` (equal = nothing to do, `--force` overrides), keeps the old binary as `telemetrylite.prev`, restarts, waits for the service to answer, and **rolls back** to `.prev` if it does not (restoring the database from its pre-upgrade copy when the upgrade migrates it). Existing settings (port, GeoIP, language) are read back from the service file; a service file that differs from what the installer would generate is kept and reported (`--rewrite-unit` regenerates it). Without systemd only the binary is replaced.
- **CI** (`.github/workflows/ci.yml`): `test` (unit tests) and `regress` (shellcheck, `install.sh --dry-run`, a no-LTO `ci`-profile build and `scripts/regress.py --spawn`, which starts the real binary and checks ingest, statistics, privacy — including that no raw IP reaches the database — keys, the platform filter and the admin API) run in parallel. On every push to `main` and on tags, `build` also cross-compiles the x86_64 and aarch64 musl binaries in parallel with `cargo-zigbuild` (so the release path is always tested and the build cache stays warm) and **runs the regression test on the x86_64 artifact**. Only a `v*` tag runs `publish`, and only when `test`, `regress` and both builds are green: it creates the Release with the binaries, `SHA256SUMS` and `install.sh` (repository name filled in). The tag must equal the version in `Cargo.toml` (the single source of truth for the version) or the build fails. Caches (`rust-cache`) and cancelling superseded runs keep it fast.
- **From source**: `scripts/deploy.sh user@host [domain]` cross-compiles locally and runs `install.sh` remotely.

## 10. Records: surveys, ratings and feedback

> Status: released in 0.3.0 (milestones in §10.8). How to use it: [docs/RECORDS.md](docs/RECORDS.md).

Apps also need to collect structured, low-volume data that people write: in-app feedback, star ratings, survey answers. Today that usually goes to Airtable through its REST API, with a write-only token shipped in the app or on a web page. TelemetryLite adds **tables and records** next to events, reachable with **the same write key**, and its API is **compatible with the create, list, update and upsert operations of Airtable's records API**, so such a client switches by changing the base URL and the token. Deleting, reading one record and the meta API are not offered (§10.3, §10.7).

### 10.1 Why a separate model

| | signal (events) | record |
|---|---|---|
| Volume | up to ~1 M per day | a few to a few thousand per day |
| Mutable | no | yes (the admin sets status, tags, notes) |
| Retention | per-app `retention_days` | per table; kept forever by default, bounded by a per-app quota |
| Shape | wide table + `payload` | per-table field definitions |
| Text values | cut at 1 KB | `long_text` up to 10 KB |
| Write acknowledged | when queued | **when committed** (§10.4) |

Records share the app, the keys, the single writer thread, GeoIP and `user_hash` with signals. The last one is the point of keeping both in one service: feedback can be joined with the same user's events ("what did people who gave 1 star run into?").

### 10.2 Data model (schema version 3)

The SQL below is one new step appended to `MIGRATIONS` in `db.rs` (version 2 → 3), with `SCHEMA_VERSION` set to 3. `SCHEMA` (the version-1 base) does not change; a new database runs every step too, so each statement runs exactly once, inside the step's transaction together with the new `user_version`, and an older binary refuses the upgraded database as before (§3).

```sql
CREATE TABLE record_table (
  id TEXT PRIMARY KEY,                         -- tbl + 14 random base62 chars
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  title TEXT,                                  -- display name in the UI
  fields TEXT NOT NULL DEFAULT '[]',           -- JSON field definitions (below)
  mode TEXT NOT NULL DEFAULT 'open',           -- open | strict
  retention_days INTEGER,                      -- NULL = keep forever
  record_count INTEGER NOT NULL DEFAULT 0,     -- maintained in the same transaction as every insert / delete,
  bytes INTEGER NOT NULL DEFAULT 0,            --   so quota checks never scan records
  created_at INTEGER NOT NULL,
  UNIQUE(app_id, id)                           -- target of the composite key below
);
CREATE TABLE record_table_name (               -- how URLs address a table; one table can have several names
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  base_id TEXT NOT NULL,                       -- the {baseId} path segment
  name TEXT NOT NULL,                          -- the {tableIdOrName} path segment: an Airtable table id or a name
  table_id TEXT NOT NULL,
  PRIMARY KEY(app_id, base_id, name),
  FOREIGN KEY(app_id, table_id) REFERENCES record_table(app_id, id) ON DELETE CASCADE
);                                             -- a name can only point at a table of its own app
CREATE TABLE record_request (                  -- Idempotency-Key replay (§10.4), kept 24 hours
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  idem_key TEXT NOT NULL, fingerprint TEXT NOT NULL,   -- SHA-256 of the whole request (§10.4)
  record_ids TEXT NOT NULL,                    -- JSON array of the created ids; the response is rebuilt from them
  created_at INTEGER NOT NULL,
  PRIMARY KEY(app_id, idem_key)
);
CREATE INDEX record_request_created ON record_request(created_at);
CREATE TABLE record (
  id TEXT PRIMARY KEY,                         -- rec + 14 random base62 chars (Airtable's format)
  table_id TEXT NOT NULL REFERENCES record_table(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,   -- unix ms
  source TEXT NOT NULL,                        -- client | admin
  user_hash TEXT, session_id TEXT,             -- optional, same hashing as signal (§10.5)
  is_test INTEGER NOT NULL DEFAULT 0,
  country TEXT, region TEXT, city TEXT,        -- GeoIP, as for signals; no IP is stored
  fields TEXT NOT NULL DEFAULT '{}'            -- JSON object keyed by field name
);
CREATE INDEX record_table_created ON record(table_id, created_at, id);
-- per-app settings, persisted like retention_days
ALTER TABLE app ADD COLUMN record_limit INTEGER NOT NULL DEFAULT 100000;
ALTER TABLE app ADD COLUMN record_bytes_limit INTEGER NOT NULL DEFAULT 209715200;   -- 200 MB
ALTER TABLE app ADD COLUMN auto_create_tables INTEGER NOT NULL DEFAULT 1;
```

Field definition: `{"name", "type", "title"?, "required"?, "admin_only"?, …type options}`. Types:

| type | value | options |
|---|---|---|
| `text`, `long_text` | string | `max_len` (default 1 KB / 10 KB) |
| `number` | number | `min`, `max` |
| `rating` | integer | `min`, `max` (default 1–5; 0–10 for NPS) |
| `single_select`, `multi_select` | string / array of strings | `options` |
| `checkbox` | boolean | |
| `date` | `YYYY-MM-DD` (a real calendar day) or an RFC 3339 timestamp | |
| `email`, `url` | string, format-checked | |

- **open** (default): a table is created on its first write (under the request's base id and name), a field on the first value seen for it. The type is inferred from that value: string → `text`, number → `number`, boolean → `checkbox`, array of strings → `multi_select`. Later values must fit the type (with `typecast`, `"4"` is accepted for a number). Open mode only ever widens a type: a `text` field that receives a string longer than 1 KB becomes `long_text`. The admin can change a field's type or options, which applies to future writes only.
- **strict**: definitions are fixed by the admin; unknown fields, wrong types, values out of range and unknown options are rejected with `422`.
- In both modes a client-writable field marked `required` must be present and not empty (an empty string counts as missing); otherwise the request is rejected with `422`, the whole batch included. `required` and `admin_only` cannot be combined (the admin API refuses it), so a table can never become impossible to write.
- **Open mode trusts the first writer.** With a public write key, anyone can write first and fix a field's type (a rating sent as a string becomes `text`), or add junk fields up to the limit. Open mode is meant for getting started; once real data has arrived, the admin **locks the table**: one action that keeps the current fields and switches it to strict (the Tables page suggests it as soon as a table has records). Before or after locking, the admin can change a wrongly inferred type and delete junk fields (deleting removes the field's values from all records).
- `admin_only` fields (status, tags, notes) are added in the UI and can never be written by a client, so a client can never overwrite how a record was handled.
- Field names are fixed once created (records store values by name); the UI shows `title` when set. A name is 1 to 255 bytes, not blank, and has no double quote, backslash or control character, whether a client or the admin creates the field, so every field can be used in `sort`. Empty strings are treated as empty values and not stored, as Airtable does.
- Limits against a public key being abused: at most 50 tables per app, 100 fields per table, 50 fields per record. Automatic table creation is an app setting, on by default; once an app's tables exist it can be turned off, so a leaked key cannot use up the table limit.
- **Quota per app**: 100,000 records and 200 MB of field data by default, changeable in the app's settings. `record_count` / `bytes` change in the same transaction as every change to records: client inserts, admin edits (by the difference between the old and new `fields`), field deletion, merging tables, retention purges. Only client writes are checked against the quota, inside the insert transaction; a write that would exceed it is rejected as a whole with `422 RECORD_LIMIT_REACHED`. Admin edits are never refused, but they count. Records are kept forever by default, so the quota, not retention, is what bounds disk use.
- Schema changes are read-modify-write of `record_table.fields`; the writer and the admin API both do them inside `BEGIN IMMEDIATE`, so an automatic field addition and an admin edit can never overwrite each other.
- Deleting an app deletes its tables, names, records and idempotency entries (`ON DELETE CASCADE`). The hourly retention job also purges records of tables with `retention_days` (updating `record_count` / `bytes`) and `record_request` rows older than 24 hours.

### 10.3 Airtable-compatible API (`/v0`)

```
POST      /v0/{baseId}/{tableIdOrName}              create records             write key
GET       /v0/{baseId}/{tableIdOrName}              list records               read key
PATCH/PUT /v0/{baseId}/{tableIdOrName}              update records, upsert     write key
PATCH/PUT /v0/{baseId}/{tableIdOrName}/{recordId}   update one record          write key
OPTIONS   /v0/*                                     CORS preflight             no key
```

- **Auth**: `Authorization: Bearer <key>`. The key decides the app; `baseId` only names a namespace inside that app and grants nothing. A read key cannot `POST`, a write key cannot `GET` (`403`). A write key that has been shipped in an app or on a web page is public, so **it can never read, list or delete records**, and it changes only records it can name (see Update below).
- **Table**: `(baseId, tableIdOrName)` is looked up exactly in `record_table_name`, so the same table name in two bases stays two tables, as in Airtable. Both `tblXXXXXXXXXXXXXX` (an Airtable table id kept by a migrated client) and `Ratings` work. An unknown pair in a `POST` creates a new table when automatic creation is on. A `GET` never writes anything: an unknown table is `404 NOT_FOUND`. Airtable lets one table be addressed by id and by name; here each spelling first creates its own table, so when clients use both, the admin adds the second spelling as another name of the same table (the UI offers it, and merges two tables created by mistake).
- **Create, both of Airtable's forms**:
  - single: `{"fields": {...}, "typecast"?: bool}` → `200 {"id": "rec…", "createdTime": "2026-11-24T08:00:00.000Z", "fields": {...}}`
  - batch: `{"records": [{"fields": {...}}, ...], "typecast"?: bool}` → `200 {"records": [...]}`. Airtable allows 10 per request; TelemetryLite accepts up to 100.
  - A batch is all or nothing: one invalid record rejects the whole request, as in Airtable.
- **List**: `pageSize` (≤ 100, default 100), `offset` (opaque cursor from the previous page), `fields[]`, `sort[0][field]` / `sort[0][direction]`; default order is creation time ascending (Airtable's default for an API list without a view). Every order ends with the record `id` as a tie-break (records of one batch share a millisecond), and `offset` is short whatever the sort field: it names only the last record's `id` plus a hash of the sort parameters, and the server reads that record's sort value back. Paging therefore never repeats or skips a record, and no field value ever lands in a URL or a proxy log. If that record has been deleted, the sort parameters changed, or the admin edited that record while the sort is a field (its value would no longer mark where the page ended; the hash covers the record's last change), the list answers `422 LIST_RECORDS_ITERATOR_NOT_AVAILABLE` (Airtable's own error for an expired offset) and the client starts over. Response `{"records": [{"id", "createdTime", "fields"}], "offset"?}`; records sent with `X-TL-Test` are included (the Tables page shows them apart). `filterByFormula`, `view` and other unsupported parameters return `422` with a hint to use `/r/v1`; they are never ignored silently. A list runs under the same protections as `/r/v1` (§5.1): its own `query_only` connection, at most 4 queries at once, cancelled after 5 s (`504`), and the read key's 120 requests per minute, shared with `/r/v1`. Sorting by a field reads the whole table; the record quota bounds that.
- **Errors in Airtable's shape**, so existing client error handling keeps working: `{"error": {"type": "...", "message": "..."}}` with `401 AUTHENTICATION_REQUIRED`, `403 INVALID_PERMISSIONS_OR_MODEL_NOT_FOUND`, `404 NOT_FOUND` (the table does not exist and automatic creation is off or the table limit is reached), `422 INVALID_REQUEST_UNKNOWN` / `UNKNOWN_FIELD_NAME` / `INVALID_VALUE_FOR_COLUMN` / `INVALID_RECORDS`, `429 RATE_LIMIT_REACHED`, and `413 INVALID_REQUEST_UNKNOWN` for a body over 2 MB. Two types are TelemetryLite's own: `422 RECORD_LIMIT_REACHED` (quota, §10.2) and `422 IDEMPOTENCY_KEY_REUSED` (§10.4). Also `503` when the writer queue is full or more than 32 MB of create requests are being parsed or wait for the writer (clients that only accept `200` already keep the record and retry).
- **Update, Airtable's forms**: `PATCH` changes the fields it sends and keeps the others; `PUT` also clears the client's fields it leaves out (`admin_only` fields stay, they are the admin's). A field sent as `null` (or empty) is cleared. One record: `{"fields": {...}, "typecast"?}` to `/{recordId}` → the record; a batch: `{"records": [{"id", "fields"}], "typecast"?}` → `{"records": [...]}`, all or nothing, up to 100. Values are validated as in a create, `required` applies to the record as it ends up, `admin_only` fields cannot be sent, the record keeps its `createdTime`, and the growth in size counts towards the quota (an update that makes a record smaller always passes). An unknown id is `404 NOT_FOUND`; an update never creates a table.
- **Who may update**: the public write key, given a record id. Ids are random (`rec` + 14 characters) and are only ever returned to the client that created the record and to read keys, so an id works like a capability. A record sent with `X-TL-User` is moreover bound to that user: a change without the same `X-TL-User` is `403`. Clients that want their users' records safe from other holders of the key send `X-TL-User`.
- **Upsert**: `performUpsert: {"fieldsToMergeOn": [1–3 names]}` in a batch `PATCH` / `PUT`; records may leave out the id. A record without an id updates the record **of the same `X-TL-User`** whose merge fields have the same values, or is created when there is none (two matches are `422`). The answer adds `createdRecords` and `updatedRecords` (ids), as in Airtable. Upsert requires `X-TL-User` (`422` otherwise): matching across all records would let any holder of the public key overwrite anyone's record by guessing a value. Records of one batch are handled in order, so a later one can merge with one created earlier in the same request. An upsert may create the table, like a create.
- `Idempotency-Key` applies to creates only; an update or upsert sent twice leaves the same records (§10.4).
- **Not implemented**: `DELETE`, `GET /{recordId}`, the meta API; they return `405` / `404` in the same error shape.
- **CORS** only on `/v0/*`: `Access-Control-Allow-Origin: *`, methods `GET, POST, PATCH, PUT`, headers `Authorization, Content-Type, Idempotency-Key, X-TL-User, X-TL-Session, X-TL-Test`, `Access-Control-Max-Age: 86400`. Safe because these endpoints authenticate with a bearer key, not a cookie; `/api/*` stays without CORS.
- **Body limits** as in §4.3 (2 MB, gzip accepted).

### 10.4 Write path

- The writer channel carries an enum: `Signals(Vec<Signal>)` or `Records(RecordBatch, oneshot::Sender<Result<…>>)`. There is still exactly one writer thread.
- The writer validates the batch against the table definition, creates the table or fields in open mode, inserts the records, commits, and only then answers through the oneshot. **`200` therefore means the records are on disk.** Signals keep their fire-and-forget path; records are few and worth the wait.
- A commit can still succeed while the `200` is lost (connection dropped, client gave up), and a retry would then store the records twice. A client that cares sends an optional **`Idempotency-Key`** header (any string up to 128 characters, for example a UUID kept with the pending submission). The request's fingerprint is the SHA-256 of everything that decides what gets stored: method, base id, table name, the decompressed body and the `X-TL-*` headers. The writer looks the key up in `record_request` inside the same transaction: a known key with the same fingerprint returns the original response, rebuilt from the stored record ids, without writing (if those records no longer exist, because the admin deleted their table or retention purged them, the entry is dropped and the retry is handled as a new request: a `200` with nothing in it would tell the client its submission is stored); a known key with a different fingerprint (another body, table, user or test flag) returns `422 IDEMPOTENCY_KEY_REUSED`, so a reused key can never swallow a different submission; a new key is stored together with the records. Only the fingerprint and the created record ids are kept (a replay rebuilds the response from the records), and every new key creates at least one record, so the number of entries is bounded by the record quota and the rate limit. Such a replay does not count towards the per-client rate limit, so a client that lost the response to a full batch can confirm it at once. Keys are kept for 24 hours. Without the header a request behaves as in Airtable, which has no such mechanism.
- The writer prefers neither kind: a records message is handled in the order it arrives, after any signal batch already being written.
- Rate limit per key and client IP, in memory (the IP is used for the counter only and never stored): 120 records per minute, so one full batch of 100 always fits. Above it: `429`.

### 10.5 Optional extensions (headers, so the body stays Airtable's)

- `X-TL-User: <id>` → `user_hash`, hashed exactly like a signal's `clientUser` (§4.3). Records join with a user's events only when the client sends the same string its telemetry SDK uses as the user; with the TelemetryDeck SDK that means setting the user explicitly (its default is not exposed to the app).
- `X-TL-Session: <id>` → `session_id`. `X-TL-Test: 1` → `is_test`.
- All three are optional and are TelemetryLite's own; a request without them is a plain Airtable request.

### 10.6 Reading and the admin UI

- **Admin UI**, a new **Tables** page: table list, a grid of records (newest first, paging, test data hidden like events, a filter by one field: text contains the value, a number or select equals it, a checkbox is ticked or not; clicking a share in the summary opens its records; the user of a record, which opens that user's events), per-field summaries by type (number and rating: average, weekly trend, and for a rating the distribution and NPS when 0–10; select and checkbox: shares; text: shares when a few values repeat (platform, version), otherwise the latest entries; values written before a type change are counted when they convert, so a `"8"` stored as text counts once the field is a number), editing `admin_only` fields, field definitions and mode, names, merging, retention, deleting a table, CSV export (UTF-8 with a BOM; client text that a spreadsheet would run as a formula gets a leading `'`).
- **Read API** ([docs/READ_API.md](docs/READ_API.md)): `GET /r/v1/` lists the tables (ids, names, fields with types, record counts). `GET /r/v1/records?table=…` returns records with one column per field (`where=fields.<name>:<value>` with the grid's rules, `user`, `country`, `city`; cursor paging; csv and md). `GET /r/v1/query?table=…` aggregates them: `records`, `users`, `avg` / `min` / `max` of a number or rating, `nps` of a 0–10 rating, grouped by `fields.<name>` (a multi select counts each choice), `user`, `country`, `city` or `test`, per interval. Without `days` or `since` they cover every record. The join with events is the user: records and events both show `user` as the first 12 characters of the user hash, and `where=user:<user>` / `group_by=user` work on events too.
- **Agent prompts**: the integration prompt has a step for feedback, ratings and surveys, taken only when the project already sends records to Airtable (then only the base URL and the token change) or the user asks for it (a Swift snippet; Kotlin and the web send the same request); it asks for `X-TL-User` with the telemetry user id. The analysis prompt mentions feedback; `/r/v1/` explains the rest.

### 10.7 Migrating an existing Airtable client

This works without code changes only for a client that uses what §10.3 offers: `POST` create (single or batch, `typecast`), `GET` list with `pageSize`, `offset`, `fields[]` and `sort`, and `PATCH` / `PUT` updates. An upsert additionally needs the `X-TL-User` header. A client that deletes or reads single records, uses the meta API, or lists with `filterByFormula` or a `view` gets `405` / `404` / `422` and must be changed first (for lists: read everything with paging and filter on the client, or use `/r/v1`).

1. Change the base URL from `https://api.airtable.com` to the server, keep the path (`/v0/{base}/{table}`).
2. Replace the Airtable token: the write-only token with a write key, a read token with a read key. A client that both creates and lists with one token needs both keys, one per call: a write key is public and must never read (§10.3).
3. If different clients address the same table by its `tbl…` id and by its name, add the second spelling as a name of the same table (§10.3).
4. Optional: set fields that must be validated (a 1–5 rating, say) to their types in the UI, or switch the table to strict; send `Idempotency-Key` from clients that retry.

Existing Airtable data is copied with `scripts/import_airtable.py` (standard library only): it reads one table with an Airtable token and writes through the admin API (`POST /api/apps/{id}/import`, at most 100 records per request), which validates like a client write with `typecast`, may create the table and set `admin_only` fields, counts towards the quota, and keeps each record's `rec…` id and `createdTime` (`source = 'import'`); ids are unique across the server, so the same data imported into another table gets ids derived from the source id and the target. A record already imported into the target is skipped, so the script can run again to pick up what is new. Values Airtable returns as objects become text (an attachment its URL, a collaborator their name or email); lists of strings (selects, linked records) stay lists.

Regression tests (`scripts/regress.py`) must cover, as a condition for releasing M1, the shapes real clients use: a single-record feedback post from iOS / Android, a batched web survey post with `typecast`, a list with paging, the error shapes, a CORS preflight, and that a write key can neither list records nor reach `/r/v1`. Also: the same table name in two bases stays separate, a table reached by two names after aliasing, a retried request with the same `Idempotency-Key` stores its records once (and the same key with another body, table or `X-TL-User` is refused), automatic creation turned off, a `GET` of an unknown table creating nothing, a missing `required` field rejecting the whole batch, paging through 100 records created in one batch with `pageSize=10` without repeats or gaps, a name never resolving to another app's table, limits and the automatic-creation setting surviving a restart, a locked table rejecting a junk field while a normal submission still succeeds, an admin edit counting towards the quota, and the quota rejecting a write.

### 10.8 Code layout and milestones

New `src/records.rs` (the `/v0` handlers, validation, Airtable error mapping, CORS); the writer and migrations in `src/db.rs`; admin endpoints in `src/admin.rs`; `/r/v1/records` and `/r/v1/query?table=` in `src/read/records.rs`; the Tables page in `web/index.html`; the import in `scripts/import_airtable.py`.

1. **M1** (implemented): schema v3, `POST` / `GET /v0`, open mode and locking a table (strict), `required`, the `X-TL-*` headers, CORS, acknowledged writes, `Idempotency-Key`, rate limits, quota and the automatic-creation setting, a read-only Tables page with the lock action, regression tests.
2. **M2** (implemented): editing field definitions (types, options, deletion), `admin_only` fields (the admin edits only these; what a client sent is never changed), table names and merging (the target's field definitions win, fields only the other table has are added; a table keeps at least one name), deleting a table, per-field summaries, CSV export, record retention. Filtering the record grid by field value moves to M3.
3. **M3** (implemented): the user of a record and the join with that user's events (grid, events page, `user` in `/r/v1`), filtering the record grid by field value, `/r/v1/records` and `/r/v1/query?table=`, agent prompts and docs in both languages, the import script.
4. **Updates** (implemented): `PATCH` / `PUT` of records by id and `performUpsert`, from clients with the write key (§10.3).
5. **Later**: attachments (screenshots), a hosted survey page, replies visible to the user.

## 11. Not implemented yet / deliberately skipped

- Pre-aggregated daily statistics (queries scan the indexed raw table; fine for the intended scale, add a roll-up table if it gets slow).
- Per-key rate limiting on the write path (backpressure plus nginx `limit_req` cover it; the read API has its own limit), `last_used_at` on keys.
- A raw read-only SQL endpoint for agents (`/r/v1/query` covers aggregation by any field and custom parameter; add SQL only if that proves too limiting).
- Custom queries / insights (a query builder like TelemetryDeck's Playground), funnels, export, user-defined dashboards.
- Changing the admin password in the UI (restart with a new `TL_ADMIN_PASSWORD`), persistent sessions, multiple users and roles.
- CIDR support in `TL_TRUSTED_PROXY`; Metrics and Traces; gRPC; alerts; high availability.
