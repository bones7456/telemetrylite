# User manual

English | [简体中文](MANUAL.zh-CN.md)

TelemetryLite is your app's data backend on your own server: it takes the place of **TelemetryDeck** for usage analytics and of **Airtable** for feedback, ratings and survey answers. You rarely write code for it yourself: **an AI coding agent connects your app, and an AI agent answers your questions about the data.** You copy two prompts from the admin UI; that is all.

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
- Doing it by hand instead: [AGENT_PROMPT.md](AGENT_PROMPT.md) has the same prompt with placeholders.

## 3. Collect feedback, ratings and surveys (instead of Airtable)

1. **Send it.** When you paste the prompt from step 2, add a sentence such as *"also add a feedback form with a 1–5 rating and a comment"* or *"move our Airtable feedback to this server"*. The agent posts records with the same write key, in Airtable's format; a table and its fields appear with the first record. If the app already uses Airtable, it only changes the URL and the token; run the [import script](RECORDS.md#copying-existing-data-scriptsimport_airtablepy) once to bring the old records along.
2. **Work with it.** App → **Tables**: on **Fields**, set the types (a rating, the options of a select), add an admin-only field such as *Status* for triage, and lock the table once the fields are right. In **Records**, filter by a field, set the status, and click a user to see what they did in the app. **Summary** shows averages, trends, NPS and shares; **Export CSV** gives everything to a spreadsheet.
3. **Ask about it** with the agent from step 4: *"Summarize this week's feedback and group it by topic."*

What carries over from Airtable and what does not: [RECORDS.md](RECORDS.md#compared-with-airtable).

## 4. Let an agent answer your questions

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

## 5. Looking yourself

The admin UI has the same data at a glance: **Overview** (users, events, retention, versions, breakdowns), **Users**, **Events** (raw events), **Event types**, **Errors**, **Tables** (feedback and survey records with summaries, filters and CSV export; see [RECORDS.md](RECORDS.md)) and **Settings**. Every page has a time range, live vs test data, and a platform filter when the app has several platforms.

To tell kinds of users apart on the **Events** page (free vs paid, say), set a **mark parameter** in Settings: the name of a custom parameter your app sends with every event (e.g. `tier`), its common value (e.g. `free`), and optionally letters such as `purchased=P, grandfathered=G`. Each event then shows its value as a letter in the user's coloured square (none for the common value or when the event lacks the parameter), with a legend and a filter by value.

To keep an eye on a few events that matter most (a purchase, say), list them under **Watched events** in Settings, one per line (exact event names, up to 20). **Top events** on the overview always shows them in bold orange, even when they fall outside the top 20 or have no events yet; **Event types** shows them in bold orange too; on the **Events** page their rows are highlighted.

## Tips

- **Keys are shown once.** If one is lost, issue a new one and revoke the old one. A write key ends up inside your app, so treat it as public: it can only send data. Keep read keys private.
- **Test data stays apart.** Debug builds send test events and records; switch to "Test data" to see them. **Events** shows both at first (🧪 marks test data), with a choice to leave test data out or show only that.
- **Robots and test devices in the live data?** On **Events**, click the user's square, then **Mark as test user**. That user's events, old and new, count as test data; tick **Also mark every identical device** to cover a whole fleet (same model and screen resolution), e.g. the devices an app store runs automatic checks on. **Settings → Test data** lists the rules and removes them.
- **Privacy.** IP addresses are never stored and users are anonymous hashes; don't put personal data into event parameters.
- **Something doesn't arrive?** Ask the agent that integrated it to check the HTTP status of the test request (`401` wrong key, `503` busy, retry), or see [Troubleshooting](DEPLOY.md#troubleshooting).
