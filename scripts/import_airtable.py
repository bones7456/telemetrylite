#!/usr/bin/env python3
"""Copy the records of one Airtable table into TelemetryLite (Python 3 standard library only).

  AIRTABLE_TOKEN=pat… TL_ADMIN_PASSWORD=… scripts/import_airtable.py \\
      --server https://telemetry.example.com --app <app id> --base appXXXXXXXXXXXXXX --table Feedback

Reads the table with an Airtable token (scope data.records:read) and writes through the admin API, so records keep
their rec… id and createdTime, and running the import again adds only records that are new. The records land in
<base>/<table> of the app, the same path a client then uses on /v0; --to-base / --to-table pick another one.

Values Airtable returns as objects become text: an attachment its URL, a collaborator their name or email, a button
its label, an AI field its generated value. Lists of linked records stay lists of rec… ids. Field types can be fixed in the admin UI afterwards.
Exit status 0 = everything was imported.
"""
import argparse, getpass, http.client, json, os, sys, time, urllib.parse

ap = argparse.ArgumentParser(description="Import one Airtable table into TelemetryLite")
ap.add_argument("--server", required=True, help="TelemetryLite URL, e.g. https://telemetry.example.com")
ap.add_argument("--app", required=True, help="the app id (admin UI → app → its URL)")
ap.add_argument("--base", required=True, help="Airtable base id (app…)")
ap.add_argument("--table", required=True, help="Airtable table name or id (tbl…)")
ap.add_argument("--to-base", help="base id in TelemetryLite (default: --base)")
ap.add_argument("--to-table", help="table name in TelemetryLite (default: --table)")
ap.add_argument("--view", help="only the records of this Airtable view")
ap.add_argument("--airtable-api", default="https://api.airtable.com", help=argparse.SUPPRESS)  # tests point this at a fake
args = ap.parse_args()
token = os.environ.get("AIRTABLE_TOKEN") or sys.exit("set AIRTABLE_TOKEN to an Airtable token that can read the table")
password = os.environ.get("TL_ADMIN_PASSWORD") or getpass.getpass("TelemetryLite admin password: ")


def call(url, method="GET", body=None, headers=None):
    u = urllib.parse.urlparse(url)
    conn = (http.client.HTTPSConnection if u.scheme == "https" else http.client.HTTPConnection)(u.netloc, timeout=60)
    h = {"content-type": "application/json", **(headers or {})} if body is not None else dict(headers or {})
    conn.request(method, u.path + (f"?{u.query}" if u.query else ""), json.dumps(body).encode() if body is not None else None, h)
    r = conn.getresponse()
    data = r.read()
    try:
        j = json.loads(data) if data else None
    except ValueError:
        j = None
    return r.status, j, r


def text(v):
    """An Airtable object as text: attachment → URL, collaborator → name/email, button → label, barcode → text,
    an AI field ({"state", "value"}) → its value (nothing while it has none)."""
    if isinstance(v, dict) and "state" in v and "value" in v:
        return text(v["value"]) if v["value"] is not None else None
    if isinstance(v, dict):
        for k in ("url", "name", "email", "label", "text"):
            if isinstance(v.get(k), str) and v[k]:
                return v[k]
        return json.dumps(v, ensure_ascii=False)
    return v


def convert(fields):
    out = {}
    for k, v in fields.items():
        if isinstance(v, list):
            # A list of strings stays a list (selects, linked records); attachments and the like become one line of text.
            out[k] = v if all(isinstance(x, str) for x in v) else ", ".join(str(text(x)) for x in v)
        elif (t := text(v)) is not None:
            out[k] = t
    return out


server = args.server.rstrip("/")
s, _, r = call(f"{server}/api/login", "POST", {"password": password})
if s != 200:
    sys.exit(f"login to {server} failed ({s})")
cookie = {"Cookie": r.getheader("set-cookie").split(";")[0]}
to_base, to_table = args.to_base or args.base, args.to_table or args.table
src = f"{args.airtable_api.rstrip('/')}/v0/{urllib.parse.quote(args.base)}/{urllib.parse.quote(args.table, safe='')}"
offset, stored, skipped, pages = None, 0, 0, 0
while True:
    q = {"pageSize": 100, **({"offset": offset} if offset else {}), **({"view": args.view} if args.view else {})}
    s, j, r = call(f"{src}?{urllib.parse.urlencode(q)}", headers={"Authorization": f"Bearer {token}"})
    if s == 429:   # Airtable allows 5 requests per second per base
        time.sleep(30)
        continue
    if s != 200:
        sys.exit(f"reading Airtable failed ({s}): {j}")
    recs = [{"id": x["id"], "createdTime": x.get("createdTime"), "fields": convert(x.get("fields", {}))} for x in j.get("records", [])]
    if recs:
        s, res, _ = call(f"{server}/api/apps/{args.app}/import", "POST", {"base_id": to_base, "table": to_table, "records": recs}, cookie)
        if s != 200:
            sys.exit(f"import stopped after {stored} records ({s}): {(res or {}).get('error', res)}")
        stored += res["stored"]
        skipped += res["skipped"]
    pages += 1
    print(f"page {pages}: {stored} imported, {skipped} already there", flush=True)
    offset = j.get("offset")
    if not offset:
        break
    time.sleep(0.25)
print(f"done: {stored} records imported into {to_base}/{to_table}, {skipped} were already there")
