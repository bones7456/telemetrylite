# Tables and records: a replacement for Airtable

English | [简体中文](RECORDS.zh-CN.md)

Many apps use Airtable as the place where in-app feedback, star ratings and survey answers end up. TelemetryLite takes over that role: these are **records** in **tables**, sent with **the same write key** as the app's telemetry, through **Airtable's records API** (create, list, update, upsert, with the same paths and bodies). A client that talks to Airtable today switches by changing the base URL and the token, and `scripts/import_airtable.py` brings the existing data along. On top, each record can be linked to what the same user did in the app, and an AI agent can read and summarize it.

- [Compared with Airtable](#compared-with-airtable)
- [Quick start](#quick-start)
- [Writing records](#writing-records): create, update, upsert, optional headers, errors
- [Tables and fields](#tables-and-fields): automatic creation, field types, locking a table
- [Keys and security](#keys-and-security)
- [The Tables page](#the-tables-page)
- [Reading records](#reading-records)
- [Migrating from Airtable](#migrating-from-airtable), including the import script
- [Limits](#limits)

## Compared with Airtable

| Airtable | TelemetryLite |
|---|---|
| Create, list, update and upsert records through the API | Same requests and answers (an upsert also needs `X-TL-User`) |
| Delete or read one record through the API, the meta API | Not available |
| `filterByFormula`, views in a list request | Not available; filter in the Tables page or ask through the read API |
| Text, number, rating, select, checkbox, date, email and URL fields | Same, set on the Fields tab |
| Attachments, linked records, formulas, lookups, collaborator fields | Not available (imported as text) |
| Editing any cell by hand, adding rows, creating tables in the UI | Clients write the records; the admin edits only admin-only fields (status, notes) and the table definition. Tables appear with their first record |
| Grid, filters, interfaces and charts | Records grid with a filter, per-field summaries (averages, weekly trends, distributions, NPS, shares), CSV export |
| AI fields, automations | An AI agent with a read key summarizes, groups and compares |
| Several collaborators | One admin |
| — | Each record linked to the same user's usage events |
| Plans priced by seats and records | Your own server; the quota is yours to set |

## Quick start

1. In the admin UI, open the app → Settings and issue a **write key** (`tl_…`, the one telemetry uses) and, to list records from code, a **read key** (`tlr_…`).
2. Send a record. The table and its fields are created by the first record:

   ```sh
   curl -X POST "https://telemetry.example.com/v0/myapp/Feedback" \
     -H "Authorization: Bearer tl_…" -H "Content-Type: application/json" \
     -d '{"fields": {"Rating": 5, "Comment": "Love it", "AppVersion": "3.1.2"}}'
   # → {"id": "recXXXXXXXXXXXXXX", "createdTime": "2026-12-06T08:00:00.000Z", "fields": {...}}
   ```

3. Open the app → **Tables** → Feedback to see the records, a summary per field, and to set field types.

The path is `/v0/{base}/{table}`, as in Airtable. `base` is just a name that groups tables inside the app (any string except `meta`; a migrated client keeps its `app…` id); the key decides the app.

## Writing records

All writes take a **write key** in `Authorization: Bearer tl_…` and a JSON body (optionally gzip-compressed with `Content-Encoding: gzip`). A request is all or nothing: if one record is invalid, nothing is stored and the error says which record (`record 2: …`).

### Create: `POST /v0/{base}/{table}`

```json
{"fields": {"Rating": 4, "Comment": "…"}}                              // one record → the record
{"records": [{"fields": {...}}, {"fields": {...}}], "typecast": true}  // up to 100 → {"records": [...]}
```

The answer is `200` only after the records are stored. `typecast: true` converts values where it can (see [field types](#field-types)), as in Airtable.

### Update: `PATCH` / `PUT`

```json
PATCH /v0/{base}/{table}/{recordId}   {"fields": {"Status": "fixed"}}                 → the record
PATCH /v0/{base}/{table}              {"records": [{"id": "rec…", "fields": {...}}]}  → {"records": [...]}
```

- `PATCH` changes the fields it sends and keeps the others; `PUT` also clears the client's fields it leaves out.
- A field sent as `null`, `""`, `[]` or `false` is cleared.
- The record keeps its id and `createdTime`; values are checked as in a create, and `required` fields must still have a value afterwards.
- Fields set by the admin (`admin_only`, such as a status) cannot be sent, and `PUT` leaves them alone.
- An unknown id is `404`. An update never creates a table.

### Upsert: `performUpsert`

```json
PATCH /v0/{base}/{table}
X-TL-User: user-123
{"performUpsert": {"fieldsToMergeOn": ["Question"]},
 "records": [{"fields": {"Question": "nps", "Score": 9}}]}
→ {"records": [...], "createdRecords": ["rec…"], "updatedRecords": []}
```

A record without an id updates **this user's** record whose `fieldsToMergeOn` fields (1 to 3) have the same values, or is created when there is none; two matches are `422`. Unlike Airtable, **an upsert needs the `X-TL-User` header** (`422` without it): the write key is public, and matching across everyone's records would let anyone overwrite a record by guessing a value.

### Optional headers

| Header | Effect |
|---|---|
| `X-TL-User: <id>` | The user who sent the record, stored as a salted hash exactly like the telemetry user. Send the **same id your telemetry SDK uses** (with the TelemetryDeck SDK, set the user explicitly), and the record links to that user's events in the admin UI and the read API. It also protects the record: only a request with the same `X-TL-User` can update it. |
| `X-TL-Session: <id>` | A session id, stored with the record. |
| `X-TL-Test: 1` | Test data: hidden unless "Test data" is selected, like test events. Send it from debug builds. |
| `Idempotency-Key: <id>` | For creates: a retry with the same key within 24 hours returns the records stored the first time instead of storing them again (for example a UUID kept with the pending submission). The same key with a different body is `422 IDEMPOTENCY_KEY_REUSED`. Updates and upserts are idempotent by themselves. |

All four are TelemetryLite's own; a request without them is a plain Airtable request. Requests from browsers work from any origin (CORS for `GET`, `POST`, `PATCH`, `PUT` and these headers).

### Client snippets

Swift:

```swift
var req = URLRequest(url: URL(string: "https://telemetry.example.com/v0/myapp/Feedback")!)
req.httpMethod = "POST"
req.setValue("Bearer tl_…", forHTTPHeaderField: "Authorization")
req.setValue("application/json", forHTTPHeaderField: "Content-Type")
req.setValue(userID, forHTTPHeaderField: "X-TL-User")          // the id your telemetry uses, if any
req.httpBody = try JSONSerialization.data(withJSONObject: ["fields": ["Rating": rating, "Comment": text]])
let (_, response) = try await URLSession.shared.data(for: req)  // 200 = stored
```

Kotlin (OkHttp):

```kotlin
val body = JSONObject(mapOf("fields" to mapOf("Rating" to rating, "Comment" to text))).toString()
val req = Request.Builder().url("https://telemetry.example.com/v0/myapp/Feedback")
    .header("Authorization", "Bearer tl_…").header("X-TL-User", userId)
    .post(body.toRequestBody("application/json".toMediaType())).build()
client.newCall(req).execute().use { check(it.code == 200) }
```

Browser:

```js
await fetch("https://telemetry.example.com/v0/myapp/Survey", {
  method: "POST",
  headers: { Authorization: "Bearer tl_…", "Content-Type": "application/json" },
  body: JSON.stringify({ records: answers.map(fields => ({ fields })), typecast: true }),
});
```

### Errors

Errors have Airtable's shape, `{"error": {"type": "…", "message": "…"}}`, so existing error handling keeps working. The message says what to fix.

| Status | Type | When |
|---|---|---|
| 401 | `AUTHENTICATION_REQUIRED` | no key, or an unknown or revoked key |
| 403 | `INVALID_PERMISSIONS_OR_MODEL_NOT_FOUND` | a read key writes or a write key lists; an update without the record's `X-TL-User` |
| 404 | `NOT_FOUND` | the table does not exist (and automatic creation is off, or the table limit is reached); an unknown record id |
| 405 | `METHOD_NOT_ALLOWED` | `DELETE` (records cannot be deleted through the API) |
| 413 | `INVALID_REQUEST_UNKNOWN` | the body is over 2 MB |
| 422 | `INVALID_VALUE_FOR_COLUMN`, `UNKNOWN_FIELD_NAME`, `INVALID_RECORDS`, `INVALID_REQUEST_UNKNOWN` | a value does not fit its field, a field is unknown in a locked table, a malformed request |
| 422 | `RECORD_LIMIT_REACHED` | the app's record quota is full (the admin can raise it) |
| 422 | `IDEMPOTENCY_KEY_REUSED` | an `Idempotency-Key` reused for a different request |
| 429 | `RATE_LIMIT_REACHED` | more than 120 records per minute from one client (`Retry-After` says when to retry) |
| 503 | `SERVER_BUSY` | the server is busy (`Retry-After`); retry later |

A client that keeps a record and retries on anything but `200` loses nothing.

## Tables and fields

### Automatic creation and names

- The first write to an unknown `/{base}/{table}` creates the table (Settings → Records can turn this off; then unknown tables are `404`). An app has at most 50 tables.
- The same table name in two bases is two tables. If clients address one table in two ways (Airtable's `tbl…` id and its name, say), each spelling first creates its own table: on the Tables page add the second spelling as another name of the table (Manage → Names), or merge two tables created by mistake.

### Open and locked tables

A new table is **open**: a field that does not exist yet is added with a type guessed from its first value (text, long text over 1 KB, number, checkbox, or a multi select for a list of strings), and a text field that receives longer text grows into long text. Once the fields are right, **lock** the table (the button in the table list): unknown fields are then refused, which keeps junk from a public key out. Field names are 1 to 255 bytes, without quotes, backslashes or control characters.

### Field types

Set a field's type on the Fields tab. The rules apply to every write after the change; stored values are not rewritten.

| Type | Accepts | With `typecast` also |
|---|---|---|
| `text` | a string, up to 1 KB (or the field's max length) | a number or `true`/`false`, as text |
| `long_text` | a string, up to 10 KB | as `text` |
| `number` | a number, optionally between min and max | a numeric string |
| `rating` | a whole number on the field's scale (default 1–5; 0–10 gives NPS in the summary) | a numeric string |
| `checkbox` | `true` / `false` | `"true"`, `"false"`, `"1"`, `"0"`, numbers |
| `single_select` | one string; if the field has options, one of them | a number, as text |
| `multi_select` | a list of strings (up to 100); if the field has options, each one of them | a comma-separated string |
| `date` | `YYYY-MM-DD` (a real calendar day) or an RFC 3339 timestamp | |
| `email` | an email address | |
| `url` | an `http://` or `https://` URL | |

A field can be **required** (every record must have it) or **admin only** (clients cannot send it; the admin sets it in the records grid, for example a status, tags or notes). Empty values (`null`, `""`, `[]`, `false`) are not stored. A record has at most 50 non-empty fields, a table at most 100 fields.

## Keys and security

- A **write key** ends up in apps and web pages, so treat it as public. It can create records, and update a record only when it names the record's id (random, returned only to the client that created it and to read keys) and, for a record sent with `X-TL-User`, sends the same `X-TL-User`. It can never list, read or delete records.
- A **read key** is private: give it to scripts and AI agents. It lists records (`GET /v0/…`) and reads the [read API](READ_API.md), and cannot write.
- Revoking a key in Settings takes effect at once.
- IP addresses are only used for the country and city and are never stored; users are salted hashes. Anything a client puts into fields is stored as sent, so ask for personal data only where you mean to.

## The Tables page

App → **Tables** lists the tables with their names, fields, record counts and last record, the app's usage against its quota, and the lock button. Open a table for four tabs:

- **Records**: newest first. Filter by one field (text contains the value, a number or option equals it, a checkbox is ticked or not). The **User** column links to that user's events. `admin_only` fields are edited in place.
- **Summary**: per field: average and weekly trend for numbers and ratings, plus the distribution for a rating (and NPS on a 0–10 scale), shares for selects, checkboxes and short repeated text, the latest entries for other text. Click a share to see its records.
- **Fields**: type, display name, options, range, max length, required, admin only; add or delete a field (deleting removes its values from every record).
- **Manage**: names, merging another table into this one, retention (records older than N days are deleted; 0 keeps them), deleting the table.

**Export CSV** downloads the selected data (live or test) as UTF-8 with a BOM, so spreadsheets read non-ASCII text correctly; text that a spreadsheet would run as a formula gets a leading `'`. Settings → Records holds the quota (records and MB) and automatic table creation.

## Reading records

- **Airtable's list**, with a read key: `GET /v0/{base}/{table}` with `pageSize` (up to 100), `offset` (from the previous page), `fields[]` and `sort[0][field]` / `sort[0][direction]`. The default order is oldest first. `filterByFormula`, `view` and other parameters are refused with a hint rather than ignored. Shares the read key's limit of 120 requests per minute.
- **For analysis and AI agents**, the read API lists the tables in `/r/v1/`, returns records with one column per field (`/r/v1/records?table=…`, also as `md` or `csv`), and aggregates them (`/r/v1/query?table=…&metric=avg(fields.Rating)&interval=week`). `where=user:<user>` on `/r/v1/events` shows what the person behind a record did. See [READ_API.md](READ_API.md).

## Migrating from Airtable

1. Change the base URL from `https://api.airtable.com` to your server and keep the paths (`/v0/{base}/{table}`).
2. Replace the Airtable token: a token that writes with a write key, one that reads with a read key. A client that writes and lists with one token needs both keys, one per call.
3. If clients address one table both by `tbl…` id and by name, add the second spelling as a name of the same table.
4. Optional: set field types and lock the table; send `X-TL-User` (needed for upserts), and `Idempotency-Key` from clients that retry.

Works unchanged: create (single, batch, `typecast`), list (`pageSize`, `offset`, `fields[]`, `sort`), update by id (`PATCH` / `PUT`, single or batch). Needs a change: upsert (add `X-TL-User`). Not available: deleting records, reading one record by id, filtering lists with `filterByFormula` or a `view` (read pages and filter on the client, or use the read API), the meta API, attachments.

### Copying existing data: `scripts/import_airtable.py`

```sh
AIRTABLE_TOKEN=pat… TL_ADMIN_PASSWORD=… python3 scripts/import_airtable.py \
  --server https://telemetry.example.com --app <app id> --base appXXXXXXXXXXXXXX --table Feedback
```

It needs only Python 3 and an Airtable token with `data.records:read` on the base. It reads the table (all of it, or `--view <name>`) and writes into the same `{base}/{table}` of the app (`--to-base` / `--to-table` choose another), so clients keep working after you switch them. Records keep their `rec…` id (imported a second time into another table or app, they get ids derived from it) and `createdTime`, so **running it again adds only new records**, which lets you import, switch the clients, and import once more to catch what arrived in between. Values Airtable returns as objects become text (an attachment its URL, a collaborator their name or email); lists of strings stay lists. The import counts towards the quota and may set `admin_only` fields. The app id is in the admin UI's address bar (`#/app/<id>/…`).

## Limits

| Limit | Value |
|---|---|
| Records per request | 100 (Airtable: 10) |
| Request body | 2 MB, 8 MB after gzip decompression |
| Writes per client | 120 records per minute per write key and IP |
| Reads (`GET /v0`, `/r/v1`) | 120 requests per minute per read key |
| Tables per app | 50 |
| Fields per table / non-empty fields per record | 100 / 50 |
| Text / long text | 1 KB / 10 KB per value |
| Options per multi select value | 100 |
| Quota per app (default, adjustable in Settings) | 100,000 records and 200 MB |
| `Idempotency-Key` memory | 24 hours |
