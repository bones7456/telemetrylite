#!/usr/bin/env python3
"""Black-box regression test for TelemetryLite (Python 3 standard library only).

  scripts/regress.py --spawn target/release/telemetrylite          # start the binary on a free port, test it, clean up
  scripts/regress.py --base http://127.0.0.1:8888 --password PW    # test an instance that is already running

Options: --host HEADER   send this Host header (testing through nginx)
         --geoip-db PATH --spawn: also run the GeoIP checks with this mmdb file (IP2Location LITE DB11 or DB-IP City Lite)
         --geo           with --base: run the GeoIP checks (the server needs GeoIP and must trust this client)
         --nginx         with --base: run the checks that only make sense behind the nginx the installer sets up
Exit status 0 = all checks passed.
"""
import argparse, re, gzip, http.client, http.server, json, os, socket, sqlite3, subprocess, sys, tempfile, threading, time, urllib.parse, urllib.request

ap = argparse.ArgumentParser()
ap.add_argument("--spawn"); ap.add_argument("--base"); ap.add_argument("--password", default="regress-pw")
ap.add_argument("--host"); ap.add_argument("--expect-version", help="the version the binary and the page must report (e.g. 0.1.7)"); ap.add_argument("--geoip-db"); ap.add_argument("--geo", action="store_true"); ap.add_argument("--nginx", action="store_true")
args = ap.parse_args()
if bool(args.spawn) == bool(args.base):
    ap.error("give exactly one of --spawn BINARY or --base URL")

proc, tmp, db_path = None, None, None
if args.spawn:
    tmp = tempfile.TemporaryDirectory(prefix="tl-regress-")
    s = socket.socket(); s.bind(("127.0.0.1", 0)); port = s.getsockname()[1]; s.close()
    db_path = os.path.join(tmp.name, "t.db")
    env = {**os.environ, "TL_LISTEN": f"127.0.0.1:{port}", "TL_DB_PATH": db_path, "TL_ADMIN_PASSWORD": args.password, "TL_LANG": "en"}
    if args.geoip_db: env["TL_GEOIP_DB"] = args.geoip_db
    base = f"http://127.0.0.1:{port}"
    def start():
        global proc
        proc = subprocess.Popen([os.path.abspath(args.spawn)], env=env, cwd=tmp.name, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        for _ in range(100):
            try:
                if urllib.request.urlopen(base + "/", timeout=1).status == 200: return
            except Exception: time.sleep(0.1)
        proc.kill(); sys.exit("server did not start: " + proc.stderr.read().decode(errors="replace"))
    start()
    GEO = bool(args.geoip_db); NGINX = False
else:
    base, GEO, NGINX = args.base, args.geo, args.nginx
pw = args.password
u = urllib.parse.urlparse(base)
cookie = {"v": None}

def req(method, path, body=None, headers=None, raw=None):
    c = http.client.HTTPConnection(u.hostname, u.port, timeout=20)
    h = dict(headers or {})
    if args.host: h["Host"] = args.host
    if cookie["v"]: h["Cookie"] = cookie["v"]
    data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
    if body is not None and "content-type" not in h: h["content-type"] = "application/json"
    c.request(method, path, data, h); r = c.getresponse(); b = r.read()
    if r.getheader("set-cookie"): cookie["v"] = r.getheader("set-cookie").split(";")[0]
    try: j = json.loads(b) if b else None
    except Exception: j = None
    return r.status, j, b, r

ok = bad = 0
def check(name, cond, detail=""):
    global ok, bad
    if cond: ok += 1; print(f"  PASS  {name}")
    else: bad += 1; print(f"  FAIL  {name}  {detail}")

def run():
    print("== UI and login")
    s, _, b, _ = req("GET", "/"); check("GET / is 200 and serves the UI", s == 200 and b"TelemetryLite" in b)
    m = re.search(rb"TelemetryLite(?:</a>)? v(\d+\.\d+\.\d+[\w.-]*)", b)
    check("the page footer shows the running version (placeholder replaced)", m is not None and b"__VERSION__" not in b)
    if args.spawn:
        out = subprocess.run([os.path.abspath(args.spawn), "--version"], capture_output=True, text=True).stdout.strip()
        check("--version prints the version and the schema", out.startswith(f"telemetrylite {m.group(1).decode()}\nschema ") if m else False, out)
    if args.expect_version:
        check(f"the reported version is {args.expect_version}", m is not None and m.group(1).decode() == args.expect_version, m.group(1).decode() if m else "none")
    check("UI contains the AI prompt, refresh and analytics pages", b"agentPrompt" in b and b"autoRefresh" in b and b"retentionTitle" in b)
    check("API without a session is 401", req("GET", "/api/apps")[0] == 401)
    check("wrong password is 401", req("POST", "/api/login", {"password": "nope"})[0] == 401)
    s, _, _, r = req("POST", "/api/login", {"password": pw}); check("right password is 200", s == 200)
    sc = r.getheader("set-cookie") or ""
    check("session cookie is HttpOnly + SameSite=Strict", "HttpOnly" in sc and "SameSite=Strict" in sc)

    print("== apps and keys")
    s, j, _, _ = req("POST", "/api/apps", {"name": "Regression", "retention_days": 30}); app = j["id"]; check("create app", s == 200 and len(app) == 36)
    s, j, _, _ = req("POST", f"/api/apps/{app}/keys", {"label": "reg"}); key = j["key"]; check("issue key (tl_ prefix)", s == 200 and key.startswith("tl_"))
    key2 = req("POST", f"/api/apps/{app}/keys", {"label": "temp"})[1]["key"]
    check("key list never exposes the key", all("key" not in k for k in req("GET", f"/api/apps/{app}/keys")[1]))
    for bad_label, why in [({}, "missing"), ({"label": ""}, "empty"), ({"label": "   "}, "blank"), ({"label": "x" * 101}, "too long")]:
        check(f"issuing a key with a {why} name is rejected (400)", req("POST", f"/api/apps/{app}/keys", bad_label)[0] == 400)
    check("the name is trimmed and stored", req("POST", f"/api/apps/{app}/keys", {"label": "  trimmed  "})[0] == 200 and any(k["label"] == "trimmed" for k in req("GET", f"/api/apps/{app}/keys")[1]))
    check("empty app name is rejected", req("POST", "/api/apps", {"name": " "})[0] == 400)

    print("== TelemetryDeck ingest")
    now = time.strftime("%Y-%m-%dT%H:%M:%S+0000", time.gmtime())
    def td(sig, k=None, extra=None): return req("POST", f"/k/{k or key}/v2/", sig, extra)[0]
    check("wrong key is 401", td([], "tl_wrong") == 401)
    check("empty array is 200", td([]) == 200)
    check("malformed JSON is 400", req("POST", f"/k/{key}/v2/", raw=b"{oops", headers={"content-type": "application/json"})[0] == 400)
    noise = {f"TelemetryDeck.Calendar.n{i}": "x" for i in range(60)}
    payload = {"TelemetryDeck.AppInfo.version": "2.0.1", "appVersion": "2.0.1", "TelemetryDeck.Device.operatingSystem": "iOS", "TelemetryDeck.Device.systemVersion": "iOS 18.2.0",
               "TelemetryDeck.Device.modelName": "iPhone16,2", "TelemetryDeck.RunContext.locale": "zh_CN", "TelemetryDeck.SDK.nameAndVersion": "SwiftSDK 2.14.2",
               "TelemetryDeck.Accessibility.isBoldTextEnabled": "false", "TelemetryDeck.RunContext.isTestFlight": "false", "plan": "yearly", **noise}
    check("SDK-format signal is 200", td([{"receivedAt": now, "appID": "x", "clientUser": "u-1", "sessionID": "s-1", "type": "Purchase.completed", "floatValue": 29.99, "payload": payload, "isTestMode": "false"}]) == 200)
    check("boolean isTestMode and RFC 3339 time are accepted", td([{"receivedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "clientUser": "u-2", "sessionID": "s-2", "type": "Bool.test", "payload": {}, "isTestMode": True}]) == 200)
    check("test-mode signal is 200", td([{"receivedAt": now, "clientUser": "u-3", "sessionID": "s-3", "type": "Debug.event", "payload": {}, "isTestMode": "true"}]) == 200)
    for i in range(3):
        td([{"receivedAt": now, "clientUser": f"err-{i}", "sessionID": f"e{i}", "type": "TelemetryDeck.Error.occurred", "isTestMode": "false",
             "payload": {"TelemetryDeck.Error.id": "NetworkTimeout", "TelemetryDeck.Error.category": "thrown-exception", "TelemetryDeck.Error.message": "Request timed out"}}])
    check("a 1500-signal batch is accepted", td([{"clientUser": "bulk", "type": "Bulk.event", "payload": {}} for _ in range(1500)]) == 200)
    far = time.strftime("%Y-%m-%dT%H:%M:%S+0000", time.gmtime(time.time() - 30 * 86400))
    td([{"receivedAt": far, "clientUser": "u-old", "sessionID": "so", "type": "Old.event", "payload": {}}])

    print("== OTLP ingest")
    otlp = {"resourceLogs": [{"resource": {"attributes": [{"key": "service.version", "value": {"stringValue": "9.9"}}, {"key": "os.name", "value": {"stringValue": "Android"}}]},
            "scopeLogs": [{"logRecords": [{"timeUnixNano": str(int(time.time() * 1e9)), "eventName": "Otlp.json", "attributes": [{"key": "user.id", "value": {"stringValue": "o-1"}}, {"key": "n", "value": {"intValue": "3"}}]}]}]}]}
    s, j, _, _ = req("POST", "/v1/logs", otlp, {"authorization": f"Bearer {key}"}); check("OTLP JSON with Bearer is 200 and returns {}", s == 200 and j == {})
    check("OTLP with x-api-key is 200", req("POST", "/v1/logs", otlp, {"x-api-key": key})[0] == 200)
    check("OTLP with the key in the path is 200", req("POST", f"/k/{key}/v1/logs", otlp)[0] == 200)
    check("OTLP without a key is 401", req("POST", "/v1/logs", otlp)[0] == 401)
    def varint(n):
        o = b""
        while True:
            x = n & 0x7f; n >>= 7
            if n: o += bytes([x | 0x80])
            else: return o + bytes([x])
    ld = lambda tag, b: bytes([tag << 3 | 2]) + varint(len(b)) + b
    kv = lambda k, v: ld(1, k.encode()) + ld(2, ld(1, v.encode()))
    rec = bytes([1 << 3 | 1]) + int(time.time() * 1e9).to_bytes(8, "little") + ld(12, b"Otlp.proto.gzip") + ld(6, kv("user.id", "o-2"))
    pb = gzip.compress(ld(1, ld(1, ld(1, kv("service.version", "9.9"))) + ld(2, ld(2, rec))))
    check("OTLP protobuf + gzip is 200", req("POST", "/v1/logs", raw=pb, headers={"authorization": f"Bearer {key}", "content-type": "application/x-protobuf", "content-encoding": "gzip"})[0] == 200)
    check("garbage protobuf is 400", req("POST", "/v1/logs", raw=b"zzzz", headers={"authorization": f"Bearer {key}", "content-type": "application/x-protobuf"})[0] == 400)
    check("OTLP metrics/traces are accepted and discarded", req("POST", "/v1/metrics", raw=b"", headers={"authorization": f"Bearer {key}"})[0] == 200 and req("POST", "/v1/traces", raw=b"")[0] == 200)
    time.sleep(1.5)

    print("== stored events")
    def ev(t):   # newest event with this exact name (the bulk test above floods the newest-500 window)
        r = req("GET", f"/api/apps/{app}/events?limit=1&type={t}")[1]
        return r[0] if r else None
    p = ev("Purchase.completed"); pj = json.loads(p["payload"]) if p else {}
    check("dimension columns are extracted", p and p["app_version"] == "2.0.1" and p["os"] == "iOS" and p["os_version"] == "iOS 18.2.0" and p["device_model"] == "iPhone16,2" and p["locale"] == "zh_CN" and p["float_value"] == 29.99, str(p))
    check("SDK noise is dropped; custom and useful parameters are kept", pj == {"TelemetryDeck.RunContext.isTestFlight": "false", "plan": "yearly"}, str(pj))
    check("user id is hashed (64 hex chars)", p and len(p["user_hash"]) == 64 and "u-1" not in p["user_hash"])
    check("test-mode signals are flagged", (ev("Debug.event") or {}).get("is_test") == 1 and (ev("Bool.test") or {}).get("is_test") == 1)
    check("a timestamp more than 7 days old is replaced by the receive time", abs(ev("Old.event")["ts"] / 1000 - time.time()) < 60)
    types = {t["type"]: t for t in req("GET", f"/api/apps/{app}/event-types?days=7&test=0")[1]}
    check("a 1500-signal batch stores at most 1000", types.get("Bulk.event", {}).get("events") == 1000, str(types.get("Bulk.event")))
    o = ev("Otlp.json"); check("OTLP mapping: name, version, OS, parameters", o and o["app_version"] == "9.9" and o["os"] == "Android" and json.loads(o["payload"]) == {"n": "3"}, str(o))
    check("OTLP protobuf + gzip event is stored", ev("Otlp.proto.gzip") is not None)

    print("== statistics")
    q = "days=7&test=0&tz=480"
    s, st, _, _ = req("GET", f"/api/apps/{app}/stats?{q}")
    check("stats is 200 with all fields", s == 200 and all(k in st for k in ["totals", "series", "top", "dims", "last_hour_users", "other_events"]), str(st)[:160])
    check("live view hides test events and counts the hidden ones", st["other_events"] == 2 and all(t["type"] != "Debug.event" for t in st["top"]), f'other={st["other_events"]}')
    check("users in the last hour > 0", st["last_hour_users"] > 0)
    check("version breakdown has 2.0.1 and 9.9", {"2.0.1", "9.9"} <= {r["v"] for r in st["dims"]["app_version"]})
    check("OS breakdown does not repeat the platform name", "iOS 18.2.0" in {r["v"] for r in st["dims"]["os_version"]} and not any(r["v"].startswith("iOS iOS") for r in st["dims"]["os_version"]))
    s, sm, _, _ = req("GET", f"/api/apps/{app}/summary"); check("summary: users, SDK, errors", s == 200 and sm["users"] > 0 and sm["sdk"] == "SwiftSDK 2.14.2" and sm["errors"] == 3, str(sm))
    s, et, _, _ = req("GET", f"/api/apps/{app}/event-types?{q}"); check("event-types has users/events/last_ts", s == 200 and et and {"type", "users", "events", "last_ts"} <= set(et[0]))
    s, us, _, _ = req("GET", f"/api/apps/{app}/users?{q}"); check("users: new and active", s == 200 and sum(x["users"] for x in us["new"]) >= 5 and us["active"])
    s, rt, _, _ = req("GET", f"/api/apps/{app}/retention?{q}"); check("retention: cohorts start at week 0", s == 200 and rt["rows"] and any(r["n"] == 0 for r in rt["rows"]), str(rt)[:160])
    s, vs, _, _ = req("GET", f"/api/apps/{app}/versions?{q}"); check("versions over time", s == 200 and vs)
    s, er, _, _ = req("GET", f"/api/apps/{app}/errors?{q}")
    check("errors are grouped by id and category", s == 200 and len(er["top"]) == 1 and er["top"][0]["err_id"] == "NetworkTimeout" and er["top"][0]["events"] == 3 and er["top"][0]["users"] == 3, str(er)[:200])
    st_t = req("GET", f"/api/apps/{app}/stats?days=7&test=1&tz=0")[1]; check("test view contains only test events", st_t["totals"]["events"] == 2 and st_t["other_events"] > 0)
    check("event-name filter", all(e["type"] == "Purchase.completed" for e in req("GET", f"/api/apps/{app}/events?type=Purchase.completed")[1]))
    check("save watched events (trimmed, without blanks or repeats)", req("PATCH", f"/api/apps/{app}", {"watched_events": [" Purchase.completed ", "", "Never.sent", "Purchase.completed"]})[0] == 200
          and req("GET", f"/api/apps/{app}")[1]["watched_events"] == ["Purchase.completed", "Never.sent"])
    check("more than 20 watched events are refused", req("PATCH", f"/api/apps/{app}", {"watched_events": [f"E{i}" for i in range(21)]})[0] == 400)
    top = {r["type"]: r for r in req("GET", f"/api/apps/{app}/stats?days=7&tz=0")[1]["top"]}
    check("top events always list watched events, with zero when there are none", top.get("Never.sent", {}).get("events") == 0 and top["Never.sent"].get("watched")
          and top.get("Purchase.completed", {}).get("watched") and not any(r.get("watched") for k, r in top.items() if k not in ("Never.sent", "Purchase.completed")), str(top))

    print("== security and privacy")
    check("hostile version string is stored as data", td([{"clientUser": "x", "type": "Xss.test", "payload": {"TelemetryDeck.AppInfo.version": "<img src=x onerror=1>"}}]) == 200)
    saved = cookie["v"]; cookie["v"] = None
    check("admin API rejects writes without a session", req("POST", "/api/apps", {"name": "x"})[0] == 401)
    cookie["v"] = saved
    if db_path:
        td([{"clientUser": "ip-test", "sessionID": "ip", "type": "Ip.privacy", "payload": {"note": "x"}}], extra={"x-forwarded-for": "8.8.8.8"})
        time.sleep(1.5)
        raw = b"".join(open(f, "rb").read() for f in (db_path, db_path + "-wal") if os.path.exists(f))
        check("no raw IP address is written to the database", b"8.8.8.8" not in raw and b"127.0.0.1" not in raw)
        v = sqlite3.connect(db_path).execute("PRAGMA user_version").fetchone()[0]
        check("database schema version is set", v >= 1, str(v))

    print("== key revocation and management")
    kid = [k for k in req("GET", f"/api/apps/{app}/keys")[1] if k["label"] == "temp"][0]["id"]
    check("key works before revocation", td([], key2) == 200)
    check("revoke the key", req("DELETE", f"/api/keys/{kid}")[0] == 200)
    check("revoked key is rejected immediately", td([], key2) == 401)
    check("other keys are unaffected", td([]) == 200)
    check("rename app and change retention", req("PATCH", f"/api/apps/{app}", {"name": "Regression 2", "retention_days": 45})[0] == 200 and req("GET", f"/api/apps/{app}")[1]["retention_days"] == 45)
    check("app list has the 24h event count", any(a["id"] == app and a["events_24h"] > 0 for a in req("GET", "/api/apps")[1]))
    check("delete app removes its keys and data", req("DELETE", f"/api/apps/{app}")[0] == 200 and td([], key) == 401 and all(a["id"] != app for a in req("GET", "/api/apps")[1]))
    app = key = None

    print("== platform filter (one app, iOS + Android)")
    pa = req("POST", "/api/apps", {"name": "Platforms"})[1]["id"]; pk = req("POST", f"/api/apps/{pa}/keys", {"label": "plat"})[1]["key"]
    nowp = time.strftime("%Y-%m-%dT%H:%M:%S+0000", time.gmtime())
    def sig(user, typ, os_name, ver, extra=None, model="m"):
        pl = {"TelemetryDeck.AppInfo.version": ver, "TelemetryDeck.Device.operatingSystem": os_name, "TelemetryDeck.Device.systemVersion": f"{os_name} 1.0", "TelemetryDeck.Device.modelName": model}; pl.update(extra or {})
        return {"receivedAt": nowp, "clientUser": user, "sessionID": user + "s", "type": typ, "payload": pl, "isTestMode": "false"}
    err = lambda u, os_name, ver: sig(u, "TelemetryDeck.Error.occurred", os_name, ver, {"TelemetryDeck.Error.id": "NetworkTimeout", "TelemetryDeck.Error.category": "thrown-exception"})
    batch = [sig("i1", "Ios.only", "iOS", "3.0"), sig("i2", "Ios.only", "iOS", "3.0"), sig("i1", "Shared.event", "iOS", "3.0"), err("i1", "iOS", "3.0"),
             sig("a1", "Android.only", "android", "7.0"), sig("a2", "Android.only", "ANDROID", "7.0"), sig("a3", "Android.only", "Android", "7.1"),
             sig("a1", "Shared.event", "Android", "7.0"), err("a1", "Android", "7.0"), err("a2", "Android", "7.0")]
    check("mixed iOS/Android batch is accepted", req("POST", f"/k/{pk}/v2/", batch)[0] == 200); time.sleep(1.5)
    g = lambda ep, plat="", extra="": req("GET", f"/api/apps/{pa}/{ep}?days=7&test=0&tz=0&platform={urllib.parse.quote(plat)}{extra}")[1]
    pl = {x["os"]: x for x in req("GET", f"/api/apps/{pa}/platforms")[1]}
    check("platforms lists iOS and Android (case normalized, no duplicates)", set(pl) == {"iOS", "Android"} and pl["iOS"]["users"] == 2 and pl["Android"]["users"] == 3, str(pl))
    check("no platform = everything (5 users)", g("stats")["totals"]["users"] == 5)
    a, i = g("stats", "Android"), g("stats", "iOS")
    check("stats?platform=Android counts only Android", a["totals"]["users"] == 3 and {t["type"] for t in a["top"]} == {"Android.only", "Shared.event", "TelemetryDeck.Error.occurred"}, str(a["top"]))
    check("stats?platform=iOS counts only iOS", i["totals"]["users"] == 2 and "Android.only" not in {t["type"] for t in i["top"]})
    check("series and breakdowns follow the filter", sum(x["users"] for x in a["series"]) == 3 and {r["v"] for r in a["dims"]["app_version"]} == {"7.0", "7.1"} and all(r["v"].lower().startswith("android") for r in a["dims"]["os_version"]))
    check("event-types follows the filter", {t["type"] for t in g("event-types", "iOS")} == {"Ios.only", "Shared.event", "TelemetryDeck.Error.occurred"})
    ua = g("users", "Android"); check("users: new and active follow the filter", sum(x["users"] for x in ua["new"]) == 3 and sum(x["users"] for x in ua["active"]) == 3, str(ua))
    check("versions follow the filter", {r["v"] for r in g("versions", "Android")} == {"7.0", "7.1"} and {r["v"] for r in g("versions", "iOS")} == {"3.0"})
    check("errors follow the filter", g("errors", "Android")["top"][0]["events"] == 2 and g("errors", "iOS")["top"][0]["events"] == 1 and g("errors")["top"][0]["events"] == 3)
    ra, ri = g("retention", "Android"), g("retention", "iOS"); check("retention follows the filter", sum(x["users"] for x in ra["rows"] if x["n"] == 0) == 3 and sum(x["users"] for x in ri["rows"] if x["n"] == 0) == 2, str(ra["rows"]))
    ev = req("GET", f"/api/apps/{pa}/events?limit=50&platform=Android")[1]; check("events follow the filter", ev and all(e["os"] == "Android" for e in ev) and len(ev) == 6, str(len(ev)))
    check("an unknown platform gives empty results", g("stats", "Symbian")["totals"]["users"] == 0)
    evil = "x' OR '1'='1"; check("a hostile platform value is only data (no SQL injection)", g("stats", evil)["totals"]["users"] == 0 and g("stats")["totals"]["users"] == 5)
    req("DELETE", f"/api/apps/{pa}")

    print("== mark parameter (letter in the user's square, filter by value)")
    ma = req("POST", "/api/apps", {"name": "Marks"})[1]["id"]; mk = req("POST", f"/api/apps/{ma}/keys", {"label": "mark"})[1]["key"]
    check("no mark parameter = no values", req("GET", f"/api/apps/{ma}/mark-values")[1] == [])
    mb = [sig("f1", "E", "iOS", "1", {"tier": "free"}), sig("f2", "E", "iOS", "1", {"tier": "free"}), sig("p1", "E", "iOS", "1", {"tier": "purchased"}),
          sig("g1", "E", "iOS", "1", {"tier": "grandfathered"}), sig("o1", "E", "iOS", "1"), sig("n1", "E", "iOS", "1", {"tier": 3})]
    check("signals with a tier are accepted", req("POST", f"/k/{mk}/v2/", mb)[0] == 200); time.sleep(1.5)
    check("a key with a quote is refused", req("PATCH", f"/api/apps/{ma}", {"mark_key": 'ti"er'})[0] == 400)
    check("mark settings are saved", req("PATCH", f"/api/apps/{ma}", {"mark_key": " tier ", "mark_common": "free", "mark_letters": "grandfathered=G"})[0] == 200
          and {k: req("GET", f"/api/apps/{ma}")[1][k] for k in ("mark_key", "mark_common", "mark_letters")} == {"mark_key": "tier", "mark_common": "free", "mark_letters": "grandfathered=G"})
    mv = {x["v"]: x["users"] for x in req("GET", f"/api/apps/{ma}/mark-values")[1]}
    check("mark-values lists each value with its users (numbers as text, no empty value)", mv == {"free": 2, "purchased": 1, "grandfathered": 1, "3": 1}, str(mv))
    mev = lambda v: {e["user_hash"] for e in req("GET", f"/api/apps/{ma}/events?limit=50&mark={urllib.parse.quote(v)}")[1]}
    check("events?mark= filters by value", len(mev("purchased")) == 1 and len(mev("free")) == 2 and len(mev("3")) == 1)
    check("a hostile mark value is only data", mev("x' OR '1'='1") == set() and len(mev("")) == 6)
    check("clearing the parameter turns the filter off", req("PATCH", f"/api/apps/{ma}", {"mark_key": ""})[0] == 200 and req("GET", f"/api/apps/{ma}")[1]["mark_key"] is None
          and len(mev("purchased")) == 6 and req("GET", f"/api/apps/{ma}/mark-values")[1] == [])
    req("DELETE", f"/api/apps/{ma}")

    print("== test-data rules")
    ta = req("POST", "/api/apps", {"name": "TestRules"})[1]["id"]; tk = req("POST", f"/api/apps/{ta}/keys", {"label": "t"})[1]["key"]
    def tsig(user, model, screen=None, test="false"):
        pl = {"TelemetryDeck.Device.operatingSystem": "Android", "TelemetryDeck.Device.modelName": model}
        if screen: pl["TelemetryDeck.Device.Screens.Primary.resolution"] = screen
        return {"receivedAt": now, "clientUser": user, "sessionID": "s-" + user, "type": "E.x", "payload": pl, "isTestMode": test}
    def tsend(*sigs):
        s = req("POST", f"/k/{tk}/v2/", list(sigs))[0]; time.sleep(1.0); return s
    tflags = lambda: {(e["user_hash"], e["id"]): e["is_test"] for e in req("GET", f"/api/apps/{ta}/events?limit=100")[1]}
    tlive = lambda: sum(1 for v in tflags().values() if v == 0)
    check("signals for the rule test are accepted", tsend(tsig("bot1", "Fake", "288,480"), tsig("bot2", "Fake", "288,480"), tsig("bot2", "Fake", "288,480", "true"),
          tsig("real", "Fake", "1440,3168"), tsig("rev", "Pixel 6")) == 200 and tlive() == 4)
    evs = req("GET", f"/api/apps/{ta}/events?limit=100")[1]
    hash_of = lambda model, screen=None: next(e["user_hash"] for e in evs if e["device_model"] == model and (not screen or screen in e["payload"]))
    bot, rev = hash_of("Fake", "288,480"), hash_of("Pixel 6")
    s, j, _, _ = req("GET", f"/api/apps/{ta}/test-user/{bot[:8]}")
    check("test-user previews the user and its device", s == 200 and j["user_hash"] == bot and j["live_events"] == 1 and j["rules"] == []
          and j["device"] == {"model": "Fake", "screen": "288,480", "users": 2, "events": 2}, str(j))
    check("a device without a screen resolution says so", req("GET", f"/api/apps/{ta}/test-user/{rev}")[1]["device"] == {"model": "Pixel 6", "screen": None, "users": 1, "events": 1})
    check("unknown and malformed users are refused", req("GET", f"/api/apps/{ta}/test-user/{'0' * 64}")[0] == 404 and req("GET", f"/api/apps/{ta}/test-user/xyz")[0] == 400
          and req("POST", f"/api/apps/{ta}/test-rules", {"user": bot[:8]})[0] == 400)
    s, j, _, _ = req("POST", f"/api/apps/{ta}/test-rules", {"user": rev}); check("marking a user turns its events into test data", s == 200 and j["changed"] == 1 and tlive() == 3)
    s, j, _, _ = req("POST", f"/api/apps/{ta}/test-rules", {"user": bot, "device_model": "Fake", "screen": "288,480"})
    check("marking identical devices covers all of them, not the real phone", s == 200 and j["changed"] == 2 and tlive() == 1, str(j))
    tsend(tsig("bot3", "Fake", "288,480"), tsig("rev", "Pixel 6"), tsig("other", "Pixel 6"))
    check("new events follow the rules", tlive() == 2, str(tflags()))
    rl = req("GET", f"/api/apps/{ta}/test-rules")[1]
    check("the rules are listed with users and events", [(r["device_model"], r["users"], r["events"]) for r in rl] == [("Fake", 3, 3), (None, 1, 2)] and rl[1]["user_device"] == "Pixel 6", str(rl))
    split = lambda t: [e["is_test"] for e in req("GET", f"/api/apps/{ta}/events?limit=100{t}")[1]]
    check("events filter by live and test data", split("&test=0") == [0] * 2 and split("&test=1") == [1] * 6 and len(split("")) == len(split("&test=")) == 8, str(split("")))
    check("statistics leave them out", req("GET", f"/api/apps/{ta}/stats?days=7")[0] == 200 and sum(x["events"] for x in req("GET", f"/api/apps/{ta}/event-types?days=7")[1]) == 2)
    check("another app cannot remove a rule", req("DELETE", f"/api/apps/{app}/test-rules/{rl[0]['id']}")[0] == 200 and len(req("GET", f"/api/apps/{ta}/test-rules")[1]) == 2)
    for r in rl: req("DELETE", f"/api/apps/{ta}/test-rules/{r['id']}")
    check("removing the rules restores the live events only", sorted(tflags().values()) == [0] * 7 + [1] and req("GET", f"/api/apps/{ta}/test-rules")[1] == [], str(tflags()))
    check("the rule API needs a session", (lambda c: (cookie.update(v=None), req("GET", f"/api/apps/{ta}/test-rules")[0], cookie.update(v=c))[1])(cookie["v"]) == 401)
    req("DELETE", f"/api/apps/{ta}")

    print("== read API (read keys, /r/v1)")
    def rd(path, k, method="GET", extra=None):   # no session cookie: only the read key authenticates
        c = http.client.HTTPConnection(u.hostname, u.port, timeout=20)
        h = dict(extra or {})
        if k: h["Authorization"] = f"Bearer {k}"
        if args.host: h["Host"] = args.host
        c.request(method, path, None, h); r = c.getresponse(); b = r.read()
        try: j = json.loads(b)
        except Exception: j = None
        return r.status, j, b, r
    ra_app = req("POST", "/api/apps", {"name": "ReadA"})[1]["id"]; rb_app = req("POST", "/api/apps", {"name": "ReadB"})[1]["id"]
    wkey = req("POST", f"/api/apps/{ra_app}/keys", {"label": "w"})[1]["key"]; wkey_b = req("POST", f"/api/apps/{rb_app}/keys", {"label": "wb"})[1]["key"]
    s, j, _, _ = req("POST", f"/api/apps/{ra_app}/keys", {"label": "agent", "kind": "read"}); rkey = j["key"]
    check("issue a read key (tlr_ prefix)", s == 200 and rkey.startswith("tlr_"))
    check("an unknown key kind is rejected (400)", req("POST", f"/api/apps/{ra_app}/keys", {"label": "x", "kind": "admin"})[0] == 400)
    kl = req("GET", f"/api/apps/{ra_app}/keys")[1]
    check("key list tells the kinds apart and never exposes keys", {k["kind"] for k in kl} == {"write", "read"} and all("key" not in k for k in kl))
    rkey_b = req("POST", f"/api/apps/{rb_app}/keys", {"label": "agent-b", "kind": "read"})[1]["key"]

    def rtd(user, typ, plan=None, os_name="iOS", test="false", k=None):
        pl = {"TelemetryDeck.Device.operatingSystem": os_name, "TelemetryDeck.AppInfo.version": "5.0"}
        if plan: pl["plan"] = plan
        return req("POST", f"/k/{k or wkey}/v2/", [{"receivedAt": now, "clientUser": user, "sessionID": "s-" + user, "type": typ, "payload": pl, "isTestMode": test}])[0]
    rtd("r1", "Purchase.completed", "yearly"); rtd("r2", "Purchase.completed", "yearly"); rtd("r3", "Purchase.completed", "monthly"); rtd("r4", "Purchase.completed", "yearly", "Android")
    for _ in range(5): rtd("r1", "Page.view")
    rtd("r9", "Debug.event", test="true"); rtd("b1", "Other.app", k=wkey_b)
    time.sleep(1.0)

    print("-- authentication and isolation")
    s, j, _, _ = rd("/r/v1/", None); check("no key is 401 missing_key with a hint", s == 401 and j["error"] == "missing_key" and "Bearer" in j["hint"], str(j))
    s, j, _, _ = rd("/r/v1/", "tlr_wrong"); check("wrong key is 401 invalid_key", s == 401 and j["error"] == "invalid_key")
    s, j, _, _ = rd("/r/v1/", wkey); check("a write key cannot read (403 wrong_key_type)", s == 403 and j["error"] == "wrong_key_type" and "tlr_" in j["hint"])
    check("a read key cannot write: TelemetryDeck path (403)", td([{"clientUser": "x", "type": "Hack"}], rkey) == 403)
    check("a read key cannot write: OTLP bearer (403)", req("POST", "/v1/logs", {"resourceLogs": []}, {"Authorization": f"Bearer {rkey}"})[0] == 403)
    check("a read key does not open the admin API (401)", rd("/api/apps", rkey)[0] == 401 and rd(f"/api/apps/{ra_app}/keys", rkey)[0] == 401)
    check("x-api-key header works too", rd("/r/v1/", None, extra={"x-api-key": rkey})[0] == 200)
    check("POST is not allowed on the read API (405)", rd("/r/v1/overview", rkey, "POST")[0] == 405)

    print("-- describe")
    s, d, _, _ = rd("/r/v1/", rkey); check("GET /r/v1/ is 200", s == 200 and d["service"] == "TelemetryLite")
    check("describe: the app comes from the key", d["app"]["id"] == ra_app and d["app"]["name"] == "ReadA" and d["app"]["retention_days"] == 90)
    check("describe lists event types of live data only", {t["type"] for t in d["event_types"]["rows"]} == {"Purchase.completed", "Page.view"}, str(d["event_types"]))
    check("describe lists platforms and custom parameters", {p["platform"] for p in d["platforms"]} == {"iOS", "Android"} and "plan" in {p["key"] for p in d["custom_parameters"]["rows"]})
    check("describe documents all endpoints with parameters", {e["path"] for e in d["endpoints"]} == {"/r/v1/", "/r/v1/overview", "/r/v1/events", "/r/v1/query", "/r/v1/records", "/r/v1/query?table=…"} and "group_by" in next(e for e in d["endpoints"] if e["path"].endswith("query"))["params"])
    check("describe carries the guidance for agents (so the prompt can stay short)", len(d["guide_for_agents"]) >= 3 and "overview" in d["guide_for_agents"][0])
    ex = d["examples"]["rows"]; runnable = [e["path"] for e in ex if "<" not in e["path"] and "→" not in e["path"]]
    check("describe: every example without a placeholder runs (200)", len(ex) >= 6 and all(rd(x, rkey)[0] == 200 for x in runnable), str([x for x in runnable if rd(x, rkey)[0] != 200]))
    check("describe: /r/v1 without the slash works", rd("/r/v1", rkey)[0] == 200)
    check("describe: first/last event are ISO timestamps", d["data"]["last_event_at"].endswith("Z") and d["data"]["first_event_at"].endswith("Z"))

    print("-- overview")
    s, o, _, _ = rd("/r/v1/overview?days=7", rkey); check("overview is 200", s == 200)
    check("overview totals: live events and users (test data hidden)", o["totals"]["events"]["value"] == 9 and o["totals"]["users"]["value"] == 4 and o["totals"]["sessions"]["value"] == 4, str(o["totals"]))
    check("overview: previous period and change", o["totals"]["events"]["previous"] == 0 and o["totals"]["events"]["change_pct"] is None and o["totals"]["new_users"] == 4)
    check("overview: meta states the window and data kind", o["meta"]["data"] == "live" and o["meta"]["app_id"] == ra_app and o["meta"]["window"]["since"].endswith("Z"))
    check("overview: top events and series", o["top_events"][0]["type"] == "Page.view" and o["top_events"][0]["events"] == 5 and sum(x["events"] for x in o["series"]) == 9)
    check("overview: breakdowns carry a share", {r["value"] for r in o["breakdowns"]["app_version"]} == {"5.0"} and o["breakdowns"]["app_version"][0]["share"] == 1.0)
    check("overview: retention cohorts are present", o["retention"]["basis"] == "live" and o["retention"]["cohorts"] and o["retention"]["cohorts"][-1]["users"] == 4, str(o["retention"]))
    check("overview: errors section exists", isinstance(o["errors"], list))
    check("overview?test=all includes test data", rd("/r/v1/overview?test=all", rkey)[1]["totals"]["events"]["value"] == 10)
    check("overview?test=1 is test data only", rd("/r/v1/overview?test=1", rkey)[1]["totals"]["events"]["value"] == 1)
    ov = rd("/r/v1/overview?platform=android", rkey)[1]; check("overview?platform= filters (case-insensitive)", ov["totals"]["events"]["value"] == 1 and ov["totals"]["users"]["value"] == 1)
    check("overview?days=1 buckets by hour", rd("/r/v1/overview?days=1", rkey)[1]["meta"]["series_bucket"] == "hour")
    check("overview?tz shifts the buckets", rd("/r/v1/overview?days=3&tz=480", rkey)[1]["meta"]["tz_minutes"] == 480)
    check("overview with a window in the past is empty", rd("/r/v1/overview?since=2020-01-01&until=2020-02-01", rkey)[1]["totals"]["events"]["value"] == 0)

    print("-- events")
    s, e, _, _ = rd("/r/v1/events?type=Purchase.completed", rkey); rows = e["rows"]
    check("events: filter by type", s == 200 and len(rows) == 4 and all(r["type"] == "Purchase.completed" for r in rows))
    r0 = rows[0]
    check("events: ISO time, short user, params as an object, no null fields", r0["time"].endswith("Z") and len(r0["user"]) == 12 and isinstance(r0["params"], dict) and "plan" in r0["params"] and all(v is not None for v in r0.values()), str(r0))
    check("events: where=payload.plan:yearly", len(rd("/r/v1/events?type=Purchase.completed&where=payload.plan:yearly", rkey)[1]["rows"]) == 3)
    check("events: where on a dimension and two where= are ANDed", len(rd("/r/v1/events?where=platform:Android&where=payload.plan:yearly", rkey)[1]["rows"]) == 1)
    p1 = rd("/r/v1/events?type=Page.view&limit=2", rkey)[1]
    check("events: limit truncates and gives next_cursor", len(p1["rows"]) == 2 and p1["meta"]["truncated"] is True and p1["next_cursor"])
    p2 = rd(f"/r/v1/events?type=Page.view&limit=2&cursor={p1['next_cursor']}", rkey)[1]
    check("events: cursor pages without overlap", len(p2["rows"]) == 2 and not ({r["id"] for r in p1["rows"]} & {r["id"] for r in p2["rows"]}))
    p3 = rd(f"/r/v1/events?type=Page.view&limit=2&cursor={p2['next_cursor']}", rkey)[1]
    check("events: the last page is not truncated and has no cursor", len(p3["rows"]) == 1 and p3["meta"]["truncated"] is False and p3["next_cursor"] is None)
    check("events: test data is hidden by default and shown with test=1", all(r["type"] != "Debug.event" for r in rd("/r/v1/events?limit=500", rkey)[1]["rows"]) and rd("/r/v1/events?test=1", rkey)[1]["rows"][0]["test"] is True)
    s, _, b, r = rd("/r/v1/events?type=Purchase.completed&format=csv", rkey)
    check("events: format=csv", s == 200 and "text/csv" in r.getheader("content-type") and b.decode().splitlines()[0].startswith("id,") and len(b.decode().splitlines()) == 5)
    check("events: limit above the maximum is rejected (400)", rd("/r/v1/events?limit=9999", rkey)[0] == 400)

    print("-- query")
    s, qd, _, _ = rd("/r/v1/query?type=Purchase.completed&metric=events,users&group_by=payload.plan", rkey)
    got = {x["payload.plan"]: (x["events"], x["users"]) for x in qd["rows"]}
    check("query: group by a custom parameter with two metrics", s == 200 and got == {"yearly": (3, 3), "monthly": (1, 1)}, str(qd))
    check("query: default order is by the first metric, descending", qd["rows"][0]["payload.plan"] == "yearly")
    check("query: meta echoes the query", qd["meta"]["query"]["metric"] == ["events", "users"] and qd["meta"]["query"]["group_by"] == ["payload.plan"])
    qd = rd("/r/v1/query?metric=users&group_by=platform", rkey)[1]; check("query: group_by=platform", {x["platform"]: x["users"] for x in qd["rows"]} == {"iOS": 3, "Android": 1}, str(qd))
    qd = rd("/r/v1/query?interval=day&metric=events", rkey)[1]; check("query: interval=day adds t and sums to the total", sum(x["events"] for x in qd["rows"]) == 9 and all("t" in x for x in qd["rows"]))
    qd = rd("/r/v1/query?interval=week&group_by=type&days=14", rkey)[1]; check("query: interval=week with a group", len(qd["rows"]) == 2 and len(qd["rows"][0]["t"]) == 10, str(qd["rows"]))
    check("query: interval=month", len(rd("/r/v1/query?interval=month", rkey)[1]["rows"][0]["t"]) == 7)
    qd = rd("/r/v1/query", rkey)[1]; check("query: no grouping gives one total row", qd["rows"] == [{"events": 9}], str(qd["rows"]))
    qd = rd("/r/v1/query?group_by=type&limit=1", rkey)[1]; check("query: limit truncates and says so", len(qd["rows"]) == 1 and qd["meta"]["truncated"] is True and "truncated_hint" in qd["meta"])
    qd = rd("/r/v1/query?group_by=payload.plan&where=type:Purchase.completed&where=platform:iOS&order=key", rkey)[1]; check("query: where + order=key", [x["payload.plan"] for x in qd["rows"]] == ["monthly", "yearly"], str(qd["rows"]))
    qd = rd("/r/v1/query?group_by=payload.missing&metric=sessions", rkey)[1]; check("query: a missing parameter groups as (none)", qd["rows"] == [{"payload.missing": "(none)", "sessions": 4}], str(qd["rows"]))
    s, _, b, _ = rd("/r/v1/query?group_by=type&format=md", rkey)
    check("query: format=md renders a table", s == 200 and b.decode().startswith("| type | events |\n| --- | --- |\n"), b.decode()[:80])
    check("query: a hostile where value is only data", rd("/r/v1/query?where=type:" + urllib.parse.quote("x' OR '1'='1"), rkey)[1]["rows"] == [{"events": 0}])
    for path, code, why in [("/r/v1/query?metric=revenue", "bad_metric", "unknown metric"), ("/r/v1/query?group_by=nope", "unknown_field", "unknown field"),
                            ("/r/v1/query?group_by=type,locale,country,city", "too_many_groups", "more than 3 groups"), ("/r/v1/query?interval=year", "bad_interval", "unknown interval"),
                            ("/r/v1/query?where=oops", "bad_where", "malformed where"), ("/r/v1/query?since=yesterday", "bad_time", "unparsable time"),
                            ("/r/v1/query?since=2026-02-01&until=2026-01-01", "bad_window", "empty window"), ("/r/v1/query?test=maybe", "bad_parameter", "bad test value"),
                            ("/r/v1/query?days=abc", "bad_parameter", "non-numeric days"), ("/r/v1/query?metirc=users", "unknown_parameter", "a typo in a parameter name"),
                            ("/r/v1/query?group_by=payload.a%22b", "bad_field", "a quote in a payload key"), ("/r/v1/overview?format=csv", "bad_format", "csv on overview"), ("/r/v1/?x=1", "unknown_parameter", "any parameter on describe")]:
        s, j, _, _ = rd(path, rkey); check(f"error: {why} -> 400 {code} with a hint", s == 400 and j["error"] == code and j["message"] and j["hint"], str(j))
    check("unknown_parameter lists the valid ones", "metric" in rd("/r/v1/query?metirc=users", rkey)[1]["hint"])
    check("SQL in a field name is rejected, not executed", rd("/r/v1/query?group_by=" + urllib.parse.quote("type; DROP TABLE signal"), rkey)[1]["error"] == "unknown_field" and rd("/r/v1/overview", rkey)[1]["totals"]["events"]["value"] == 9)

    print("-- isolation, revocation, rate limit")
    check("another app's read key sees only its own data", rd("/r/v1/", rkey_b)[1]["app"]["id"] == rb_app and rd("/r/v1/overview", rkey_b)[1]["totals"]["events"]["value"] == 1)
    check("read keys do not leak between apps (types)", {t["type"] for t in rd("/r/v1/", rkey_b)[1]["event_types"]["rows"]} == {"Other.app"})
    kid = next(k["id"] for k in req("GET", f"/api/apps/{ra_app}/keys")[1] if k["kind"] == "read" and k["prefix"] == rkey[:10])
    check("revoke the read key", req("DELETE", f"/api/keys/{kid}")[0] == 200)
    check("a revoked read key stops working immediately (401)", rd("/r/v1/", rkey)[0] == 401)
    check("the write key of the same app still works", rtd("r1", "After.revoke") == 200)
    tkey = req("POST", f"/api/apps/{ra_app}/keys", {"label": "burst", "kind": "read"})[1]["key"]
    codes = [rd("/r/v1/", tkey)[0] for _ in range(125)]
    s, j, _, r = rd("/r/v1/", tkey)
    check("rate limit: 120 requests per minute per key, then 429 with Retry-After", codes[:120] == [200] * 120 and s == 429 and j["error"] == "rate_limited" and int(r.getheader("retry-after")) >= 1, str(codes[118:]))
    check("rate limit is per key", rd("/r/v1/", rkey_b)[0] == 200)
    req("DELETE", f"/api/apps/{ra_app}"); req("DELETE", f"/api/apps/{rb_app}")

    print("== records: Airtable-compatible /v0")
    app = req("POST", "/api/apps", {"name": "Records"})[1]["id"]
    wk, wk2, wk3 = (req("POST", f"/api/apps/{app}/keys", {"label": l})[1]["key"] for l in ("rec", "rec2", "burst"))
    rk = req("POST", f"/api/apps/{app}/keys", {"label": "rec-read", "kind": "read"})[1]["key"]
    def at(method, path, body=None, k=None, extra=None, raw=None):   # no session cookie: only the bearer key authenticates
        h = {"Authorization": f"Bearer {k or wk}", **(extra or {})}
        saved, cookie["v"] = cookie["v"], None
        try: return req(method, path, body, h, raw)
        finally: cookie["v"] = saved
    iso = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    # the shapes real clients send: iOS / Android single-record feedback, a web survey in batches with typecast
    s, j, _, r = at("POST", "/v0/appBase1/tblFeedback", {"fields": {"Comment": "Love it", "DeviceModel": "iPhone (iOS 18.2)", "AppVersion": "3.1.2", "SubmissionDate": iso, "Rating": 4}})
    check("single-record create (iOS / Android shape) is 200", s == 200, str(j))
    check("the response is Airtable's: id rec…, createdTime with milliseconds, the stored fields", j and re.fullmatch(r"rec[0-9A-Za-z]{14}", j["id"]) and re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z", j["createdTime"]) and j["fields"]["Rating"] == 4, str(j))
    check("a create answers with CORS headers", r.getheader("access-control-allow-origin") == "*")
    s, j, _, _ = at("POST", "/v0/appBase1/tblFeedback", {"fields": {"Comment": "No stars", "AppVersion": "3.1.2"}})
    check("a record without the optional Rating is 200 and has no Rating", s == 200 and "Rating" not in j["fields"], str(j))
    rows = [{"fields": {"Session": "sess-1", "Sound": f"sound{i}", "Comment": "", "Lang": "en", "Score": 1 + i % 5}} for i in range(10)]
    s, j, _, _ = at("POST", "/v0/appBase1/Ratings", {"records": rows, "typecast": True})
    check("batched create with typecast (web survey shape) is 200 with 10 records", s == 200 and len(j["records"]) == 10, str(j)[:200])
    check("empty values are not stored (as in Airtable)", all("Comment" not in x["fields"] for x in j["records"]))
    s, j, _, _ = at("POST", "/v0/appBase1/Requests", {"records": [{"fields": {"Session": "sess-1", "Wish": "ocean", "Other": "", "Lang": "en", "Played": "rain, wind", "Rated": 3, "Habit": "every_night", "Playback": ""}}], "typecast": True})
    check("survey answers with empty choices are 200", s == 200 and "Playback" not in j["records"][0]["fields"], str(j))

    print("-- auth and errors")
    for path, body, k, code, typ, why in [
        ("/v0/b/t", {"fields": {"a": 1}}, "tl_wrong", 401, "AUTHENTICATION_REQUIRED", "an unknown key"),
        ("/v0/b/t", {"fields": {"a": 1}}, rk, 403, "INVALID_PERMISSIONS_OR_MODEL_NOT_FOUND", "a read key cannot create"),
        ("/v0/b/t", {"records": []}, None, 422, "INVALID_RECORDS", "an empty records list"),
        ("/v0/b/t", {"records": [{"fields": {"n": i}} for i in range(101)]}, None, 422, "INVALID_RECORDS", "more than 100 records"),
        ("/v0/b/t", {"fields": {"a": 1}, "performUpsert": {"fieldsToMergeOn": ["a"]}}, None, 422, "INVALID_REQUEST_UNKNOWN", "upsert is refused, not ignored"),
        ("/v0/b/t", {"fields": {"a": {"nested": 1}}}, None, 422, "INVALID_VALUE_FOR_COLUMN", "an object value"),
        ("/v0/meta/bases", {"fields": {}}, None, 404, "NOT_FOUND", "the meta API"),
    ]:
        s, j, _, _ = at("POST", path, body, k)
        check(f"POST error: {why} -> {code} {typ}", s == code and j and j["error"]["type"] == typ and j["error"]["message"], str(j)[:200])
    s, j, _, _ = at("POST", "/v0/b/t", raw=b"{oops", extra={"content-type": "application/json"}); check("malformed JSON -> 422 INVALID_REQUEST_UNKNOWN", s == 422 and j["error"]["type"] == "INVALID_REQUEST_UNKNOWN")
    s, j, _, _ = req("POST", "/v0/b/t", {"fields": {"a": 1}}); check("no key -> 401 AUTHENTICATION_REQUIRED", s == 401 and j["error"]["type"] == "AUTHENTICATION_REQUIRED", str(j))
    s, j, _, _ = at("POST", "/v0/appBase1/tblFeedback", {"fields": {"Rating": "four"}}); check("a wrong type without typecast -> 422 INVALID_VALUE_FOR_COLUMN", s == 422 and j["error"]["type"] == "INVALID_VALUE_FOR_COLUMN" and "Rating" in j["error"]["message"], str(j))
    for path in ("/v0/appBase1/tblFeedback", "/v0/appBase1/tblFeedback/recAAAAAAAAAAAAAA"):
        s, j, _, _ = at("DELETE", path); check(f"DELETE {path} -> 405 in Airtable's error shape", s == 405 and j["error"]["type"] == "METHOD_NOT_ALLOWED", str(j))
    s, j, _, _ = at("GET", "/v0/appBase1/tblFeedback/recAAAAAAAAAAAAAA", k=rk); check("GET of a single record -> 404 NOT_FOUND", s == 404 and j["error"]["type"] == "NOT_FOUND")
    c = http.client.HTTPConnection(u.hostname, u.port, timeout=10)
    c.request("OPTIONS", "/v0/appBase1/Ratings", headers={"Origin": "https://survey.example", "Access-Control-Request-Method": "POST", "Access-Control-Request-Headers": "authorization,content-type,idempotency-key", **({"Host": args.host} if args.host else {})})
    r = c.getresponse(); r.read()
    check("CORS preflight: 204, any origin, Idempotency-Key allowed", r.status == 204 and r.getheader("access-control-allow-origin") == "*" and "Idempotency-Key" in (r.getheader("access-control-allow-headers") or "") and "POST" in (r.getheader("access-control-allow-methods") or ""))
    check("the admin API stays without CORS", req("GET", "/api/apps")[3].getheader("access-control-allow-origin") is None)

    print("-- list")
    s, j, _, _ = at("GET", "/v0/appBase1/Ratings", k=wk); check("a write key cannot list (403)", s == 403 and j["error"]["type"] == "INVALID_PERMISSIONS_OR_MODEL_NOT_FOUND")
    s, j, _, _ = at("GET", "/v0/appBase1/Ratings", k=rk); check("list with a read key: 10 records, no offset", s == 200 and len(j["records"]) == 10 and "offset" not in j, str(j)[:200])
    ids, off, pages = [], None, 0
    while True:
        s, j, _, _ = at("GET", "/v0/appBase1/Ratings?pageSize=3" + (f"&offset={urllib.parse.quote(off)}" if off else ""), k=rk); pages += 1
        ids += [x["id"] for x in j["records"]]; off = j.get("offset")
        if not off or pages > 10: break
    check("paging with pageSize=3 and offset returns all 10 once (one batch shares a millisecond)", len(ids) == 10 and len(set(ids)) == 10 and pages == 4, f"{len(ids)} ids, {pages} pages")
    ids, off = [], None
    for _ in range(10):
        s, j, _, _ = at("GET", "/v0/appBase1/Ratings?pageSize=4&sort%5B0%5D%5Bfield%5D=Score&sort%5B0%5D%5Bdirection%5D=desc" + (f"&offset={urllib.parse.quote(off)}" if off else ""), k=rk)
        ids += [(x["id"], x["fields"]["Score"]) for x in j["records"]]; off = j.get("offset")
        if not off: break
    check("sort by a field, descending, paged: complete and ordered", len({i for i, _ in ids}) == 10 and [sc for _, sc in ids] == sorted([sc for _, sc in ids], reverse=True), str(ids))
    s, j, _, _ = at("GET", "/v0/appBase1/Ratings?fields%5B%5D=Sound&pageSize=2", k=rk); check("fields[] keeps only the named fields", s == 200 and all(set(x["fields"]) == {"Sound"} for x in j["records"]), str(j)[:200])
    for path, typ, why in [("/v0/appBase1/Ratings?filterByFormula=1", "INVALID_REQUEST_UNKNOWN", "filterByFormula is refused, not ignored"),
                           ("/v0/appBase1/Ratings?view=Grid", "INVALID_REQUEST_UNKNOWN", "a view is refused"),
                           ("/v0/appBase1/Ratings?pageSize=500", "INVALID_REQUEST_UNKNOWN", "pageSize above 100"),
                           ("/v0/appBase1/Ratings?sort%5B0%5D%5Bfield%5D=Nope", "UNKNOWN_FIELD_NAME", "sorting by an unknown field"),
                           ("/v0/appBase1/Ratings?offset=garbage", "LIST_RECORDS_ITERATOR_NOT_AVAILABLE", "a garbage offset")]:
        s, j, _, _ = at("GET", path, k=rk); check(f"list error: {why} -> 422 {typ}", s == 422 and j["error"]["type"] == typ, str(j))
    off = at("GET", "/v0/appBase1/Ratings?pageSize=3", k=rk)[1]["offset"]
    s, j, _, _ = at("GET", f"/v0/appBase1/Ratings?pageSize=3&sort%5B0%5D%5Bfield%5D=Score&offset={urllib.parse.quote(off)}", k=rk)
    check("an offset from another sort -> 422 LIST_RECORDS_ITERATOR_NOT_AVAILABLE", s == 422 and j["error"]["type"] == "LIST_RECORDS_ITERATOR_NOT_AVAILABLE")
    tables_before = len(req("GET", f"/api/apps/{app}/tables")[1]["tables"])
    s, j, _, _ = at("GET", "/v0/appBase1/NoSuchTable", k=rk)
    check("GET of an unknown table is 404 and creates nothing", s == 404 and j["error"]["type"] == "NOT_FOUND" and len(req("GET", f"/api/apps/{app}/tables")[1]["tables"]) == tables_before)

    print("-- namespaces, idempotency, locking, limits")
    at("POST", "/v0/appBase2/Ratings", {"fields": {"Sound": "other base"}})
    check("the same table name in another base is a separate table", len(at("GET", "/v0/appBase2/Ratings", k=rk)[1]["records"]) == 1 and len(at("GET", "/v0/appBase1/Ratings", k=rk)[1]["records"]) == 10)
    idem = {"Idempotency-Key": "submission-1"}
    a1 = at("POST", "/v0/appBase1/Idem", {"fields": {"Comment": "once"}}, wk2, idem)
    a2 = at("POST", "/v0/appBase1/Idem", {"fields": {"Comment": "once"}}, wk2, idem)
    check("a retry with the same Idempotency-Key returns the same record and stores it once", a1[0] == 200 and a2[0] == 200 and a1[1]["id"] == a2[1]["id"] and len(at("GET", "/v0/appBase1/Idem", k=rk)[1]["records"]) == 1, f"{a1[1]} {a2[1]}")
    for body, path, extra, why in [({"fields": {"Comment": "changed"}}, "/v0/appBase1/Idem", {}, "another body"), ({"fields": {"Comment": "once"}}, "/v0/appBase1/Idem2", {}, "another table"),
                                   ({"fields": {"Comment": "once"}}, "/v0/appBase1/Idem", {"X-TL-User": "someone"}, "another X-TL-User")]:
        s, j, _, _ = at("POST", path, body, wk2, {**idem, **extra}); check(f"the same Idempotency-Key with {why} -> 422 IDEMPOTENCY_KEY_REUSED", s == 422 and j["error"]["type"] == "IDEMPOTENCY_KEY_REUSED", str(j))
    tl = req("GET", f"/api/apps/{app}/tables")[1]
    fb = next(x for x in tl["tables"] if any(n["name"] == "tblFeedback" for n in x["names"]))
    check("admin: tables list names, inferred fields and counts", fb["record_count"] == 2 and fb["mode"] == "open" and {f["name"]: f["type"] for f in fb["fields"]}.get("Rating") == "number" and fb["names"] == [{"base_id": "appBase1", "name": "tblFeedback"}], str(fb)[:300])
    check("admin: usage counts records against the quota", tl["usage"]["records"] >= 14 and tl["usage"]["record_limit"] == 100000)
    check("admin: lock a table", req("PATCH", f"/api/apps/{app}/tables/{fb['id']}", {"mode": "strict"})[0] == 200)
    s, j, _, _ = at("POST", "/v0/appBase1/tblFeedback", {"fields": {"Comment": "ok", "Junk": "x"}}); check("a locked table refuses a new field (422 UNKNOWN_FIELD_NAME)", s == 422 and j["error"]["type"] == "UNKNOWN_FIELD_NAME", str(j))
    check("a locked table still takes a normal submission", at("POST", "/v0/appBase1/tblFeedback", {"fields": {"Comment": "still fine", "Rating": 5}})[0] == 200)
    check("admin: a bad mode is rejected (400)", req("PATCH", f"/api/apps/{app}/tables/{fb['id']}", {"mode": "frozen"})[0] == 400)
    check("admin: another app cannot touch this table (404)", req("PATCH", f"/api/apps/00000000-0000-0000-0000-000000000000/tables/{fb['id']}", {"mode": "open"})[0] == 404)
    at("POST", "/v0/appBase1/tblFeedback", {"fields": {"Comment": "from a test build"}}, extra={"X-TL-Test": "1", "X-TL-User": "u-42"})
    live = req("GET", f"/api/apps/{app}/tables/{fb['id']}/records?test=0")[1]; test = req("GET", f"/api/apps/{app}/tables/{fb['id']}/records?test=1")[1]
    check("admin: records newest first, test records apart (X-TL-Test)", len(live) == 3 and live[0]["fields"]["Comment"] == "still fine" and len(test) == 1 and test[0]["is_test"] == 1, f"{len(live)} {len(test)}")
    check("admin: records paging with before=", len(req("GET", f"/api/apps/{app}/tables/{fb['id']}/records?test=0&before={live[0]['created_at']}.{live[0]['id']}")[1]) == 2)
    check("turn automatic table creation off", req("PATCH", f"/api/apps/{app}", {"auto_create_tables": False})[0] == 200 and req("GET", f"/api/apps/{app}")[1]["auto_create_tables"] == 0)
    s, j, _, _ = at("POST", "/v0/appBase1/BrandNew", {"fields": {"a": 1}}); check("with creation off, a new table -> 404 NOT_FOUND", s == 404 and j["error"]["type"] == "NOT_FOUND", str(j))
    check("with creation off, existing tables still take records", at("POST", "/v0/appBase1/Ratings", {"fields": {"Sound": "late"}})[0] == 200)
    used = req("GET", f"/api/apps/{app}/tables")[1]["usage"]["records"]
    req("PATCH", f"/api/apps/{app}", {"record_limit": used + 1})
    check("quota: the last record that fits is 200", at("POST", "/v0/appBase1/Ratings", {"fields": {"Sound": "fits"}})[0] == 200)
    s, j, _, _ = at("POST", "/v0/appBase1/Ratings", {"fields": {"Sound": "too many"}}); check("quota: beyond the record limit -> 422 RECORD_LIMIT_REACHED", s == 422 and j["error"]["type"] == "RECORD_LIMIT_REACHED", str(j))
    if proc:   # the same binary and database, started again: the settings are read back, not reset
        proc.terminate(); proc.wait(timeout=10); start()
        req("POST", "/api/login", {"password": pw}); a = req("GET", f"/api/apps/{app}")[1]
        check("after a restart the record limit and automatic creation (off) are kept", a["record_limit"] == used + 1 and not a["auto_create_tables"], str(a))
        s, j, _, _ = at("POST", "/v0/appBase1/AfterRestart", {"fields": {"a": 1}}); check("after a restart a new table is still refused -> 404", s == 404 and j["error"]["type"] == "NOT_FOUND", str(j))
        s, j, _, _ = at("POST", "/v0/appBase1/Ratings", {"fields": {"Sound": "still too many"}}); check("after a restart the quota still applies -> 422", s == 422 and j["error"]["type"] == "RECORD_LIMIT_REACHED", str(j))
    big = json.dumps({"fields": {"Sound": "x" * (3 << 20)}}).encode()
    s, j, _, r = at("POST", "/v0/appBase1/Ratings", extra={"content-type": "application/json"}, raw=big)
    check("a body over 2 MB -> 413 in Airtable's error shape, with CORS", s == 413 and j and j["error"]["type"] == "INVALID_REQUEST_UNKNOWN" and r.getheader("access-control-allow-origin") == "*", f"{s} {j}")
    s, j, _, r = at("POST", "/v0/appBase1/Ratings", extra={"content-type": "application/json", "content-encoding": "gzip"}, raw=gzip.compress(b" " * (9 << 20)))
    check("a gzip body that inflates past 8 MB -> 422 in Airtable's error shape, with CORS", s == 422 and j and "type" in j["error"] and r.getheader("access-control-allow-origin") == "*", f"{s} {j}")
    req("PATCH", f"/api/apps/{app}", {"record_limit": 100000, "auto_create_tables": True})
    burst = {"records": [{"fields": {"n": i}} for i in range(100)]}
    s, j1, _, _ = at("POST", "/v0/appBase1/Burst", burst, wk3, {"Idempotency-Key": "burst-1"})
    s1, j2, _, _ = at("POST", "/v0/appBase1/Burst", burst, wk3, {"Idempotency-Key": "burst-1"})
    check("rate limit: retrying a stored full batch with its Idempotency-Key is not limited and returns the same ids", s == 200 and s1 == 200 and [x["id"] for x in j1["records"]] == [x["id"] for x in j2["records"]], f"{s} {s1}")
    s2, j, _, r = at("POST", "/v0/appBase1/Burst", {"records": [{"fields": {"n": i}} for i in range(21)]}, wk3)
    check("rate limit: a full batch of 100 passes, then 120 records per minute -> 429 RATE_LIMIT_REACHED with Retry-After", s == 200 and s2 == 429 and j["error"]["type"] == "RATE_LIMIT_REACHED" and int(r.getheader("retry-after")) >= 1, f"{s} {s2}")
    print("== records M2: fields, admin edits, names, merging, summaries, export")
    wk4 = req("POST", f"/api/apps/{app}/keys", {"label": "m2"})[1]["key"]
    T = lambda: {x["names"][0]["name"]: x for x in req("GET", f"/api/apps/{app}/tables")[1]["tables"]}
    at("POST", "/v0/m2/Survey", {"typecast": True, "records": [{"fields": {"Score": "8", "Comment": "=1+1"}}, {"fields": {"Score": "10", "Comment": "great, thanks"}}]}, wk4)
    sv = T()["Survey"]; sb = f"/api/apps/{app}/tables/{sv['id']}"
    check("a typecast survey stores \"8\" as text first", next(f for f in sv["fields"] if f["name"] == "Score")["type"] == "text")
    s, j, _, _ = req("PUT", f"{sb}/fields", {"name": "Score", "type": "rating", "min": 0, "max": 10})
    check("admin changes a field's type (text -> rating 0-10)", s == 200 and {"name": "Score", "type": "rating", "min": 0.0, "max": 10.0} in j["fields"], str(j))
    s, j, _, _ = at("POST", "/v0/m2/Survey", {"fields": {"Score": "9"}}, wk4); check("the new type applies to new writes (\"9\" without typecast -> 422)", s == 422 and j["error"]["type"] == "INVALID_VALUE_FOR_COLUMN", str(j))
    s, j, _, _ = at("POST", "/v0/m2/Survey", {"fields": {"Score": 11}}, wk4); check("the new range applies (11 on 0-10 -> 422)", s == 422, str(j))
    check("a valid rating is 200", at("POST", "/v0/m2/Survey", {"fields": {"Score": 3, "Comment": "meh"}}, wk4)[0] == 200)
    s, j, _, _ = req("PUT", f"{sb}/fields", {"name": "Status", "type": "single_select", "admin_only": True, "options": ["new", "done"]})
    check("admin adds an admin-only field", s == 200 and any(f["name"] == "Status" and f["admin_only"] for f in j["fields"]), str(j))
    s, j, _, _ = req("PUT", f"{sb}/fields", {"name": "Status", "type": "text", "admin_only": True, "required": True})
    check("required + admin-only is refused with a message (400)", s == 400 and "required" in j["error"], str(j))
    check("an unknown field type is refused (400)", req("PUT", f"{sb}/fields", {"name": "X", "type": "color"})[0] == 400)
    s, j, _, _ = at("POST", "/v0/m2/Survey", {"fields": {"Score": 5, "Status": "done"}}, wk4); check("a client cannot write an admin-only field (422)", s == 422 and "admin" in j["error"]["message"], str(j))
    recs = req("GET", f"{sb}/records?test=0")[1]; r0 = recs[0]
    s, j, _, _ = req("PATCH", f"{sb}/records/{r0['id']}", {"fields": {"Status": "done"}})
    check("admin sets an admin-only field on a record", s == 200 and j["fields"]["Status"] == "done" and j["fields"].get("Score") == r0["fields"].get("Score"), str(j))
    check("admin cannot edit what the client sent (400)", req("PATCH", f"{sb}/records/{r0['id']}", {"fields": {"Comment": "edited"}})[0] == 400)
    check("an option the field does not have is refused (400)", req("PATCH", f"{sb}/records/{r0['id']}", {"fields": {"Status": "lost"}})[0] == 400)
    s, j, _, _ = at("GET", "/v0/m2/Survey", k=rk)
    check("the admin's value shows in the /v0 list", s == 200 and any(x["fields"].get("Status") == "done" for x in j["records"]), str(j))
    s, j, _, _ = req("GET", f"{sb}/summary?test=0")
    sc = next(f for f in j["fields"] if f["name"] == "Score"); st_ = next(f for f in j["fields"] if f["name"] == "Status")
    check("summary: the rating's average counts the old text values, NPS on 0-10, distribution 0..10", j["records"] == 3 and abs(sc["avg"] - 7) < 1e-9 and sc["nps"] == 0 and len(sc["dist"]) == 11, str(sc))
    check("summary: shares of an admin-only select", st_["top"] == [{"v": "done", "n": 1}] and st_["total"] == 3, str(st_))
    s, _, b, r = req("GET", f"{sb}/export?test=0"); text = b.decode("utf-8")
    check("CSV export: text/csv attachment with a BOM and a header row", s == 200 and r.getheader("content-type").startswith("text/csv") and "attachment" in r.getheader("content-disposition") and text.startswith("﻿id,createdTime,Score,Comment,Status,"), text[:80])
    check("CSV export: a formula from a client is defused, commas quoted", "'=1+1" in text and '"great, thanks"' in text and len(text.strip().split("\r\n")) == 4, text)
    check("CSV export needs a session", (lambda sv_: (cookie.update(v=None), req("GET", f"{sb}/export")[0], cookie.update(v=sv_))[1])(cookie["v"]) == 401)
    check("add a second name (an Airtable table id)", req("POST", f"{sb}/names", {"base_id": "m2", "name": "tblSurveyAlias00"})[0] == 200)
    check("a write through the new name lands in the same table", at("POST", "/v0/m2/tblSurveyAlias00", {"fields": {"Score": 9}}, wk4)[0] == 200 and T()["Survey"]["record_count"] == 4)
    s, j, _, _ = req("POST", f"{sb}/names", {"base_id": "m2", "name": "tblSurveyAlias00"}); check("a name that is taken is refused with a message", s == 400 and j["error"], str(j))
    at("POST", "/v0/m2/Survey2", {"fields": {"Score": 1, "Extra": "x"}}, wk4)
    s2 = T()["Survey2"]
    check("merge another table into this one", req("POST", f"{sb}/merge", {"from": s2["id"]})[0] == 200)
    tl = T(); sv = tl["Survey"]
    check("after merging: one table, its records and names moved, fields added", "Survey2" not in tl and sv["record_count"] == 5 and {"m2/Survey2", "m2/tblSurveyAlias00"} <= {f"{n['base_id']}/{n['name']}" for n in sv["names"]} and any(f["name"] == "Extra" for f in sv["fields"]), str(sv))
    check("the merged table's old name now writes here", at("POST", "/v0/m2/Survey2", {"fields": {"Score": 2}}, wk4)[0] == 200 and T()["Survey"]["record_count"] == 6)
    check("remove a name", req("DELETE", f"{sb}/names?base_id=m2&name=Survey2")[0] == 200 and at("GET", "/v0/m2/Survey2", k=rk)[0] == 404)
    check("delete a field: its values are gone from every record", req("DELETE", f"{sb}/fields?name=Comment")[0] == 200 and not any("Comment" in x["fields"] for x in req("GET", f"{sb}/records?test=0")[1]))
    if db_path:
        with sqlite3.connect(db_path) as dbc:
            real = dbc.execute("SELECT COUNT(*), coalesce(sum(length(CAST(fields AS BLOB))), 0) FROM record WHERE table_id=?", (sv["id"],)).fetchone()
        tv = T()["Survey"]; check("counters match the records after edits, merging and field deletion", (tv["record_count"], tv["bytes"]) == real, f"{tv['record_count']},{tv['bytes']} vs {real}")
    check("set record retention", req("PATCH", sb, {"retention_days": 30})[0] == 200 and T()["Survey"]["retention_days"] == 30)
    check("retention 0 keeps records forever", req("PATCH", sb, {"retention_days": 0})[0] == 200 and T()["Survey"]["retention_days"] is None)
    other2 = req("POST", "/api/apps", {"name": "Records m2 other"})[1]["id"]
    check("another app's admin routes cannot reach this table (404)", req("PUT", f"/api/apps/{other2}/tables/{sv['id']}/fields", {"name": "x", "type": "text"})[0] == 404 and req("DELETE", f"/api/apps/{other2}/tables/{sv['id']}")[0] == 404)
    req("DELETE", f"/api/apps/{other2}")
    idem = {"Idempotency-Key": "m2-before-delete"}
    s, first, _, _ = at("POST", "/v0/m2/Survey", {"fields": {"Score": 4}}, wk4, idem)
    before = req("GET", f"/api/apps/{app}/tables")[1]["usage"]["records"]
    check("delete a table: its records leave the quota and /v0 answers 404", s == 200 and req("DELETE", sb)[0] == 200 and at("GET", "/v0/m2/Survey", k=rk)[0] == 404 and req("GET", f"/api/apps/{app}/tables")[1]["usage"]["records"] == before - 7)
    s, j, _, _ = at("POST", "/v0/m2/Survey", {"fields": {"Score": 4}}, wk4, idem)
    check("an idempotent retry after its table was deleted stores the record again (never an empty 200)", s == 200 and j and j["id"] != first["id"] and j["fields"] == {"Score": 4}, str(j))
    print("== records M3: filters, the user of a record, /r/v1")
    wk5 = req("POST", f"/api/apps/{app}/keys", {"label": "m3"})[1]["key"]; rk5 = req("POST", f"/api/apps/{app}/keys", {"label": "m3-read", "kind": "read"})[1]["key"]
    at("POST", "/v0/m3/Feedback", {"records": [{"fields": {"Comment": "Love the new widget", "Rating": 5, "Tags": ["ui"]}}, {"fields": {"Comment": "Crashes on launch", "Rating": 1, "Tags": ["bug", "ui"]}}]}, wk5, {"X-TL-User": "u-join"})
    at("POST", "/v0/m3/Feedback", {"fields": {"Comment": "meh", "Rating": 3}}, wk5)
    td([{"clientUser": "u-join", "sessionID": "s-join", "type": "Joined.before.feedback", "payload": {}}], k=wk5); time.sleep(0.5)
    fb = T()["Feedback"]; fbase = f"/api/apps/{app}/tables/{fb['id']}/records"
    n = lambda qs: len(req("GET", f"{fbase}?{qs}")[1])
    check("grid filter: text contains (any case), a number equals, a multi select has the choice", n("field=Comment&value=CRASH") == 1 and n("field=Rating&value=5") == 1 and n("field=Tags&value=ui") == 2 and n("field=Comment&value=") == 3)
    s, j, _, _ = req("GET", f"{fbase}?field=Rating&value=five"); check("grid filter: a wrong value for a number -> 400 with a message", s == 400 and "number" in j["error"], str(j))
    rows = req("GET", f"{fbase}?field=Rating&value=1")[1]; user = (rows[0].get("user_hash") or "")[:12]
    check("the grid shows the record's user (X-TL-User hashed like events)", len(user) == 12, str(rows))
    ev = req("GET", f"/api/apps/{app}/events?user={user}")[1]
    check("the events page filters by that user: the record joins the same user's events", [e["type"] for e in ev] == ["Joined.before.feedback"], str([e["type"] for e in ev]))
    s, d, _, _ = at("GET", "/r/v1/", k=rk5); tbl = next((x for x in d["tables"]["rows"] if "m3/Feedback" in x["names"]), None)
    check("/r/v1/ lists the tables with their fields and record counts", s == 200 and tbl and tbl["records"] == 3 and {f["name"]: f["type"] for f in tbl["fields"]}.get("Rating") == "number", str(tbl))
    s, j, _, _ = at("GET", "/r/v1/records?table=m3/Feedback&where=fields.Rating:1", k=rk5)
    check("/r/v1/records: one row per record, fields as columns, the 12-character user", s == 200 and len(j["rows"]) == 1 and j["rows"][0]["Comment"] == "Crashes on launch" and j["rows"][0]["user"] == user, str(j))
    p1 = at("GET", "/r/v1/records?table=Feedback&limit=2", k=rk5)[1]; p2 = at("GET", f"/r/v1/records?table=Feedback&limit=2&cursor={p1['next_cursor']}", k=rk5)[1]
    ids = [r["id"] for r in p1["rows"] + p2["rows"]]
    check("/r/v1/records pages by cursor without repeats (a name used in one base is enough)", len(ids) == 3 == len(set(ids)) and p2["next_cursor"] is None, str(ids))
    s, _, b, _ = at("GET", f"/r/v1/records?table={fb['id']}&format=md", k=rk5)
    check("/r/v1/records as markdown, by table id", s == 200 and b.decode().startswith("| id | time | user |") and "Comment" in b.decode().splitlines()[0], b[:200])
    s, j, _, _ = at("GET", "/r/v1/query?table=m3/Feedback&metric=records,users,avg(fields.Rating)", k=rk5)
    check("/r/v1/query?table=: records, users and the average rating", s == 200 and j["rows"] == [{"records": 3, "users": 1, "avg(fields.Rating)": 3.0}], str(j))
    s, j, _, _ = at("GET", "/r/v1/query?table=m3/Feedback&group_by=fields.Tags&order=key", k=rk5)
    check("/r/v1/query?table=: a multi select counts each choice", s == 200 and j["rows"] == [{"fields.Tags": "bug", "records": 1}, {"fields.Tags": "ui", "records": 2}], str(j))
    s, j, _, _ = at("GET", f"/r/v1/events?where=user:{user}&days=1", k=rk5)
    check("/r/v1/events?where=user: shows what the person behind a record did", s == 200 and [r["type"] for r in j["rows"]] == ["Joined.before.feedback"], str(j))
    for path, code in [("/r/v1/records", "missing_table"), ("/r/v1/records?table=Nope", "unknown_table"), ("/r/v1/query?table=Feedback&metric=avg(fields.Comment)", "bad_metric"),
                       ("/r/v1/records?table=Feedback&platform=iOS", "unknown_parameter"), ("/r/v1/records?table=Feedback&where=fields.Nope:1", "bad_where"),
                       ("/r/v1/query?table=Feedback&metric=nps(fields.Rating)", "bad_metric"), ("/r/v1/query?table=Feedback&metric=,", "bad_metric")]:
        s, j, _, _ = at("GET", path, k=rk5); check(f"{path} -> 400 {code} with a hint", s == 400 and j["error"] == code and j["hint"], str(j))
    check("a write key cannot read records through /r/v1 (403)", at("GET", "/r/v1/records?table=Feedback", wk5)[0] == 403)
    req("PUT", f"/api/apps/{app}/tables/{fb['id']}/fields", {"name": "Rating", "type": "rating", "min": 0, "max": 10})
    s, j, _, _ = at("GET", "/r/v1/query?table=Feedback&metric=nps(fields.Rating)", k=rk5)
    check("nps on a 0–10 rating (5, 1 and 3 are all detractors) -> -100", s == 200 and j["rows"] == [{"nps(fields.Rating)": -100.0}], str(j))
    print("== records: update and upsert (Airtable's PATCH / PUT)")
    me = {"X-TL-User": "u-update"}
    s, rec, _, _ = at("POST", "/v0/up/Profile", {"fields": {"Name": "Ann", "Rating": 3, "Note": "first"}}, wk5, me)
    s, j, _, _ = at("PATCH", f"/v0/up/Profile/{rec['id']}", {"fields": {"Rating": 5}}, wk5, me)
    check("PATCH one record: changes what it sends, keeps the rest and the creation time", s == 200 and j["id"] == rec["id"] and j["createdTime"] == rec["createdTime"] and j["fields"] == {"Name": "Ann", "Rating": 5, "Note": "first"}, str(j))
    s, j, _, _ = at("PATCH", "/v0/up/Profile", {"records": [{"id": rec["id"], "fields": {"Note": None}}]}, wk5, me)
    check("PATCH a batch: null clears a field", s == 200 and j["records"][0]["fields"] == {"Name": "Ann", "Rating": 5}, str(j))
    s, j, _, _ = at("PUT", f"/v0/up/Profile/{rec['id']}", {"fields": {"Name": "Ann B."}}, wk5, me)
    check("PUT one record replaces its fields", s == 200 and j["fields"] == {"Name": "Ann B."}, str(j))
    s, j, _, _ = at("PATCH", f"/v0/up/Profile/{rec['id']}", {"fields": {"Name": "Mallory"}}, wk5)
    check("a record sent with X-TL-User cannot be changed without it (403)", s == 403 and j["error"]["type"] == "INVALID_PERMISSIONS_OR_MODEL_NOT_FOUND", str(j))
    s, j, _, _ = at("PATCH", "/v0/up/Profile/recNOPENOPENOPENO", {"fields": {"Name": "x"}}, wk5, me)
    check("PATCH of an unknown record -> 404 NOT_FOUND", s == 404 and j["error"]["type"] == "NOT_FOUND", str(j))
    check("a read key cannot update (403)", at("PATCH", f"/v0/up/Profile/{rec['id']}", {"fields": {"Name": "x"}}, rk5)[0] == 403)
    ups = lambda v, extra=me: at("PATCH", "/v0/up/Settings", {"performUpsert": {"fieldsToMergeOn": ["Key"]}, "records": [{"fields": {"Key": "theme", "Value": v}}]}, wk5, extra)
    s1, j1, _, _ = ups("dark"); s2, j2, _, _ = ups("light")
    check("upsert: the first call creates, the second updates the same record (createdRecords / updatedRecords)",
          s1 == 200 and s2 == 200 and len(j1["createdRecords"]) == 1 and j1["updatedRecords"] == [] and j2["updatedRecords"] == j1["createdRecords"] and j2["createdRecords"] == [], f"{j1} {j2}")
    rows = at("GET", "/v0/up/Settings", k=rk5)[1]["records"]
    check("upsert leaves one record with the latest value", [r["fields"] for r in rows] == [{"Key": "theme", "Value": "light"}], str(rows))
    s, j, _, _ = ups("x", {}); check("upsert without X-TL-User -> 422 (it only merges within one user)", s == 422 and "X-TL-User" in j["error"]["message"], str(j))
    s, _, _, r = at("OPTIONS", "/v0/up/Settings", extra={"Origin": "https://example.com", "Access-Control-Request-Method": "PATCH"})
    check("CORS preflight allows PATCH and PUT", s == 204 and "PATCH" in r.getheader("access-control-allow-methods") and "PUT" in r.getheader("access-control-allow-methods"))
    # scripts/import_airtable.py against a fake Airtable: two pages, objects become text, a second run adds nothing
    pages = {None: {"records": [{"id": "recIMPORTAAAAAAA1", "createdTime": "2024-02-29T08:00:00.000Z", "fields": {"Comment": "from Airtable", "Rating": 4, "Shot": [{"url": "https://x/s.png", "filename": "s.png"}],
                      "Summary (AI)": {"state": "generated", "value": "Likes it", "isStale": False}, "Mood (AI)": {"state": "error", "errorType": "emptyDependency", "value": None, "isStale": False}}}], "offset": "p2"},
             "p2": {"records": [{"id": "recIMPORTAAAAAAA2", "createdTime": "2024-03-01T09:30:00.000Z", "fields": {"Comment": "second page", "Owner": {"id": "usr1", "email": "a@b.c", "name": "Ann"}, "Tags": ["x", "y"]}}]}}
    class Fake(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            qs = urllib.parse.parse_qs(urllib.parse.urlparse(self.path).query)
            ok = self.headers.get("Authorization") == "Bearer pat-test" and self.path.startswith("/v0/appAT/Feedback")
            body = json.dumps(pages[qs.get("offset", [None])[0]] if ok else {"error": "AUTHENTICATION_REQUIRED"}).encode()
            self.send_response(200 if ok else 401); self.send_header("content-type", "application/json"); self.end_headers(); self.wfile.write(body)
        def log_message(self, *a): pass
    fake = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fake); threading.Thread(target=fake.serve_forever, daemon=True).start()
    imp = lambda: subprocess.run([sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "import_airtable.py"), "--server", base, "--app", app, "--base", "appAT", "--table", "Feedback",
                                  "--to-base", "m3", "--to-table", "Imported", "--airtable-api", f"http://127.0.0.1:{fake.server_address[1]}"],
                                 env={**os.environ, "AIRTABLE_TOKEN": "pat-test", "TL_ADMIN_PASSWORD": pw}, capture_output=True, text=True, timeout=60)
    r1, r2 = imp(), imp(); fake.shutdown()
    rows = at("GET", "/r/v1/records?table=m3/Imported", k=rk5)[1]["rows"]
    got = {r["id"]: r for r in rows}
    check("import_airtable.py copies both pages with their ids and creation times", r1.returncode == 0 and len(rows) == 2 and got.get("recIMPORTAAAAAAA1", {}).get("time") == "2024-02-29T08:00:00Z" and got["recIMPORTAAAAAAA2"]["Comment"] == "second page", r1.stdout + r1.stderr + str(rows))
    check("import_airtable.py turns objects into text (attachment URL, collaborator name) and keeps string lists", got.get("recIMPORTAAAAAAA1", {}).get("Shot") == "https://x/s.png" and got["recIMPORTAAAAAAA1"].get("Summary (AI)") == "Likes it" and "Mood (AI)" not in got["recIMPORTAAAAAAA1"] and got.get("recIMPORTAAAAAAA2", {}).get("Owner") == "Ann" and got["recIMPORTAAAAAAA2"].get("Tags") == ["x", "y"], str(rows))
    check("running the import again adds nothing", r2.returncode == 0 and "0 records imported" in r2.stdout and "2 were already there" in r2.stdout, r2.stdout + r2.stderr)
    other = req("POST", "/api/apps", {"name": "Records other"})[1]["id"]; ork = req("POST", f"/api/apps/{other}/keys", {"label": "r", "kind": "read"})[1]["key"]
    check("another app's read key cannot see these tables (404)", at("GET", "/v0/appBase1/Ratings", k=ork)[0] == 404)
    req("DELETE", f"/api/apps/{other}")
    check("deleting the app removes its tables and records", req("DELETE", f"/api/apps/{app}")[0] == 200 and at("POST", "/v0/appBase1/Ratings", {"fields": {"a": 1}})[0] == 401)
    if db_path:
        with sqlite3.connect(db_path) as dbc:
            left = dbc.execute("SELECT (SELECT COUNT(*) FROM record_table WHERE app_id=?) + (SELECT COUNT(*) FROM record_table_name WHERE app_id=?) + (SELECT COUNT(*) FROM record_request WHERE app_id=?)", (app, app, app)).fetchone()[0]
            orphans = dbc.execute("SELECT COUNT(*) FROM record WHERE table_id NOT IN (SELECT id FROM record_table)").fetchone()[0]
        check("no tables, names, idempotency entries or orphan records are left behind", left == 0 and orphans == 0, f"{left} {orphans}")

    if GEO:
        print("== GeoIP")
        app = req("POST", "/api/apps", {"name": "Geo"})[1]["id"]; key = req("POST", f"/api/apps/{app}/keys", {"label": "geo"})[1]["key"]
        def geo(ip, hn="x-forwarded-for", t="g"):
            td([{"clientUser": f"{t}-{ip}", "sessionID": "g", "type": f"geo-{t}-{ip}", "payload": {}}], extra={hn: ip}); time.sleep(0.4)
            e = req("GET", f"/api/apps/{app}/events?limit=50&type=" + urllib.parse.quote(f"geo-{t}-{ip}"))[1]; return (e[0]["country"], e[0]["city"]) if e else None
        # DB-IP and IP2Location disagree on some cities; accept either
        for ip, want in [("8.8.8.8", ("US", {"Mountain View"})), ("114.114.114.114", ("CN", {"Jinan", "Nanjing"})), ("1.1.1.1", ("AU", {"Sydney", "Brisbane"})),
                         ("212.58.244.20", ("GB", {"London"})), ("2620:fe::fe", ("US", {"Berkeley"}))]:
            got = geo(ip); check(f"{ip} -> {want[0]}/{'|'.join(sorted(want[1]))}", bool(got) and got[0] == want[0] and got[1] in want[1], str(got))
        check("private IP gives no location", geo("10.0.0.5") == (None, None)); check("garbage header gives no location", geo("not-an-ip") == (None, None))
        check("first address of an X-Forwarded-For chain wins", (geo("1.2.4.8, 8.8.8.8") or [None])[0] == "CN")
        check("X-Real-IP is used", (geo("114.114.114.114", "x-real-ip", "r") or [None])[0] == "CN")
        req("DELETE", f"/api/apps/{app}")
    if NGINX:
        print("== behind nginx")
        app = req("POST", "/api/apps", {"name": "Nginx"})[1]["id"]; key = req("POST", f"/api/apps/{app}/keys", {"label": "nginx"})[1]["key"]
        td([{"clientUser": "spoof", "sessionID": "sp", "type": "Spoof.xff", "payload": {}}], extra={"x-forwarded-for": "8.8.8.8"}); time.sleep(0.5)
        e = req("GET", f"/api/apps/{app}/events?type=Spoof.xff")[1][0]; check("a spoofed X-Forwarded-For is overwritten by nginx (no country)", e["country"] is None)
        codes = [req("POST", "/api/login", {"password": "bad"})[0] for _ in range(15)]
        check("login is rate limited (503 after a few bad attempts)", 503 in codes and codes[0] == 401, str(codes))

try:
    run()
finally:
    if proc:
        proc.terminate()
        try: proc.wait(timeout=10)
        except Exception: proc.kill()
    if tmp: tmp.cleanup()
print(f"\nresult: {ok} passed, {bad} failed")
sys.exit(1 if bad else 0)
