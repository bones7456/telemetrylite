# User manual

English | [简体中文](MANUAL.zh-CN.md)

TelemetryLite collects your app's usage events (and, if you want, feedback, ratings and survey answers) on your own server. You rarely write code for it yourself: **an AI coding agent connects your app, and an AI agent answers your questions about the data.** You copy two prompts from the admin UI; that is all.

## 1. Install and log in (once)

```sh
curl -fsSL https://github.com/bones7456/telemetrylite/releases/latest/download/install.sh -o install.sh
sh install.sh --domain telemetry.example.com --email you@example.com
```

The script prints the admin password **once**: save it. Open `https://telemetry.example.com/`, log in, and create an app. (Options, upgrades, backups: [DEPLOY.md](DEPLOY.md).)

## 2. Let an agent connect your app

1. In the admin UI open the app → **Settings** → **Issue new key** (the write key, shown only once).
2. Scroll to **Integrate with an AI agent**: the prompt already contains the server URL, the app id and the new key. Press **Copy prompt**.
3. Open Claude Code, Codex, Cursor or another coding agent **in the root of your app's repository** and paste it.

The agent finds your platform, adds the SDK, points it at your server, builds the project and sends a test event. Check that it arrived: app → **Events** (🧪 marks test data from debug builds).

Good to know:

- **One app for all platforms.** Paste the same prompt into the iOS and the Android repository; the UI tells the platforms apart.
- **Want feedback, ratings or a survey too?** Add a sentence when you paste, for example *"also add a feedback form with a 1–5 rating and a comment"*. The prompt tells the agent how to send records to this server. If the app already sends feedback to Airtable, the agent only changes the URL and the token. To bring the old Airtable data along, run the [import script](RECORDS.md#copying-existing-data-scriptsimport_airtablepy) once.
- Doing it by hand instead: [AGENT_PROMPT.md](AGENT_PROMPT.md) has the same prompt with placeholders.

## 3. Let an agent answer your questions

1. App → **Settings** → **Issue new read key** (read-only, shown only once).
2. Under **Analyze with an AI agent**, write your question in the box and press **Copy prompt**.
3. Paste it into any agent that can run `curl` (Claude Code, Codex, …).

The agent reads `/r/v1/`, which describes your data and how to query it, then runs the queries and answers with numbers. Questions that work well:

- *How many people used the app each day in the last 30 days, and which versions are they on?*
- *How many users who installed in October are still active, compared with September?*
- *Which errors grew this week, and on which devices?*
- *Summarize the 1-star feedback from this month. What did those users do in the app before writing it?*
- *What is the average rating per app version, and is NPS trending up?*

Ask follow-up questions in the same session; the agent keeps the key and the context. The read key can only read this one app; revoke it in Settings when you are done. (API details: [READ_API.md](READ_API.md).)

## 4. Looking yourself

The admin UI has the same data at a glance: **Overview** (users, events, retention, versions, breakdowns), **Users**, **Events** (raw events), **Event types**, **Errors**, **Tables** (feedback and survey records with summaries, filters and CSV export; see [RECORDS.md](RECORDS.md)) and **Settings**. Every page has a time range, live vs test data, and a platform filter when the app has several platforms.

## Tips

- **Keys are shown once.** If one is lost, issue a new one and revoke the old one. A write key ends up inside your app, so treat it as public: it can only send data. Keep read keys private.
- **Test data stays apart.** Debug builds send test events and records; switch to "Test data" to see them.
- **Privacy.** IP addresses are never stored and users are anonymous hashes; don't put personal data into event parameters.
- **Something doesn't arrive?** Ask the agent that integrated it to check the HTTP status of the test request (`401` wrong key, `503` busy, retry), or see [Troubleshooting](DEPLOY.md#troubleshooting).
