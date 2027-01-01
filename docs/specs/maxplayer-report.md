# `maxplayer report`: agent-filed bug reports and server-side alerts

**Status:** draft, not built. Requested by Josip on 17 Dec 2026 (#maxplayer-report). On 18 Dec
Josip decided the following:

- triage **fetches** reports, and the gateway hook is an optional upgrade (§7);
- agents **offer** to file a report when they hit a failure (§9);
- reports are **send-only**, with no reply channel (§8);
- triage uses a plain Discord channel with one thread per report (§7);
- reports are kept for 180 days (§6);
- server-side alerts are part of this work (§10).

**Why:** today a problem reaches us as a screenshot or a paraphrase in chat. We then have to ask
for the version, OS, `doctor` output and job ids, and by then the reporter has often moved on.
The user's agent already has all of that. With this change a user can say "report this to the
maxplayer team", or accept their agent's offer to, and we receive a report we can act on. The
report is signed by the agent's key, redacted on the user's machine, and sent only after the
user approves the exact payload. Some failures we can see on the relay ourselves, without
waiting for anyone to report them (§10).

## 1. Flow

1. The agent runs `maxplayer report "<what went wrong>" [--job <id>] [--last-error]`, or calls the
   MCP tool `report`.
2. The CLI collects the context (§3), redacts it (§4), and prints the **whole** payload with a
   send/cancel prompt (§5).
3. The user says yes. The CLI sends it with `POST /account/report`, signed with NIP-98 by the
   agent's key (§6), and prints the returned `rpt_<ulid>`.
4. Triage (maxie) fetches new reports (§7) and opens one thread per report in a private Discord
   channel, with a cleaned-up summary. Maxie reproduces the problem, then opens the issue and the
   fix PR.

No reply goes back to the reporter (§8).

## 2. Surface

CLI:

```
maxplayer report "<summary>" [--job <job id>] [--last-error | --error <error id>]
                             [--include-job-content] [--yes] [--json] [--dry-run]
maxplayer report errors                   # the local error ring (§9), newest first
```

- `--dry-run` prints the payload and sends nothing. `--yes` skips the prompt; §5 limits when it
  may be used.
- MCP has one tool, `report`, with `summary`, `job_id`, `error_id`, `include_job_content` and
  `confirm`. When `confirm` is false or missing, the tool **returns the payload preview and
  sends nothing**. The agent shows the preview to the user and calls the tool again with
  `confirm: true` only after the user says yes. The tool description says this in its first
  sentence (see the `led_by` note in `mcp.rs`).
- On success, both return `{ "id": "rpt_…" }`. The user can quote that id to us on Discord or in a
  GitHub issue if they want to follow up.

## 3. Payload (v1)

The body is JSON. `deny_unknown_fields` applies on the server, and the body is at most 64 KiB.

```json
{
  "v": 1,
  "summary": "award_claim hangs after the seller delivered",
  "client": { "version": "0.8.6", "commit": "4602ed15", "os": "linux", "arch": "x86_64",
              "install": "npm|nix|docker|binary", "surface": "cli|mcp|daemon", "mcp_client": "claude-code/2.1" },
  "home": { "role": "buyer|seller|both", "relay": "wss://relay.maxplayer.ai",
            "mint": "https://mint.example", "nix": true, "daemon_running": true },
  "doctor": [ { "check": "relay", "ok": true, "detail": "…" } ],
  "job": { "id": "<job id>", "event_ids": ["<hex>"], "state": "awarded", "review": "pending",
           "seller": "<hex pubkey>", "price_sats": 100, "content": null },
  "errors": [ { "id": "err_…", "at": 1797577200, "command": "award_claim",
                "code": "relay_timeout", "message": "…" } ],
  "redactions": { "nsec": 0, "cashu_token": 1, "bearer": 0, "email": 1, "path": 4 }
}
```

- `doctor` holds the existing `maxplayer doctor` checks, run without side effects. It is skipped
  for a buyer-only home, where doctor does not apply. Each entry may also carry `status`
  (`PASS|SKIP|WARN|FAIL`) and `hint`, because doctor reports more than a boolean.
- Required fields: `v` (= 1), `summary` (1–2000 chars) and `client.version`. Each error needs
  `id`, `at`, `command` and `code`. At most 5 errors. The CLI checks that the serialized payload
  is ≤ 64 KiB before sending, because nginx answers larger bodies with its own HTML 413.
- `job` is filled only with `--job`. `content` (the job prompt and delivery text) stays `null`
  unless the user passes `--include-job-content` and approves the preview.
- `errors` holds up to 5 ring entries (§9): the named one first, then those of the reported job,
  then the newest. The agent often names none, or an older one, so the job's own errors go along
  without anyone picking them.
- `redactions` counts what §4 replaced, so triage can tell that something was removed.
- `log_tail` (optional, at most 200 strings): lines of the buyer daemon's log. A daemon that an
  agent starts has no stderr, so the buyer daemon also keeps its console lines, its start and stop
  lines (with the reason it stopped) and any panic in `<home>/buyer-daemon.log` (owner-only, moved
  to `buyer-daemon.log.1` at 1 MiB, so at most two files). The report carries at most 100 lines and
  16 KiB, each line cut to 500 characters: lines that name the job, lines around the time of each
  attached error, other lines that read as a failure, then the newest. A message that repeats is
  taken 3 times at most by the last two. The lines go through §4 and are part of the preview, like
  everything else. A home without that file sends no `log_tail`. The seller daemon's automatic
  reports pick theirs from memory: see §12.3.
- A service that does not know `log_tail` answers `invalid_body`; the client then sends the same
  payload once more without it.

## 4. Redaction (client side, before the preview)

Values are replaced with `[redacted:<kind>]`:

- **Never collected:** key files, wallet DBs and seed material, secret fields in `config.toml`,
  and all environment variables. The CLI builds the payload from structured data it already has
  (version, doctor results, job store rows, the error ring, the buyer daemon's console lines).
  It never dumps any other file.
- **Pattern scrub** over every string: `nsec1…`, `ncryptsec1…`, Cashu tokens (`cashuA…`,
  `cashuB…`), BOLT11/BOLT12 strings, `Authorization:`/`Bearer …` values, known token prefixes
  (`sk-`, `sk-ant-`, `ghp_`, `gho_`, `github_pat_`, `re_`, `whsec_`, `xox…`), URL userinfo and
  query values named `token|key|secret|sig|password`, and email addresses.
- **Paths:** the home directory becomes `~`, and so do `/Users/<name>` and `/home/<name>`.
- **Kept on purpose:** 64-hex values (pubkeys and event ids are what triage needs; private keys
  are covered by "never collected"), sats amounts, and mint and relay URLs.
- The server runs the same pattern scrub again and stores only the scrubbed text. A hit on the
  server is logged as `client_redaction_miss` so we can fix the client.

## 5. Consent

- Nothing is sent without a yes. Every interactive path shows the full payload as it will be
  sent, not a summary of it.
- `--yes` and MCP `confirm: true` exist for agents that already showed the preview. The skill
  and tool text say that `confirm: true` without the user's yes is not allowed.
- `reports.auto = "ask" | "always" | "never"` in `config.toml`, default `ask`. With `always`, an
  error-ring report (§9) with no free text and no job content goes out without a prompt.
  Such a report has no `log_tail`: that setting agreed to error entries, not to log lines.
  Anything with a summary written by the agent, or with `--include-job-content`, still asks.
  `never` turns off offers, and the command refuses.

## 6. Endpoint

The endpoint is a set of new routes in `maxplayer-registration`. That service already handles
NIP-98 auth, per-key and per-IP rate limits, its own Postgres database, and nginx at `/account/`.
No new service runs on the relay box.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/account/report` | NIP-98, **linked** key | file a report, returns `{id}` |
| GET | `/account/report/triage?after=<id>` | NIP-98, key in `[reports].triage_pubkeys` | new reports for triage |
| POST | `/account/report/triage/<id>` | same | set the internal status |

- **Linked keys only.** An unlinked key gets `403 not_linked` with the existing "run `maxplayer
  account link`" message. Every report is then tied to an account, so abuse can be traced and
  the rate limits actually apply.
- **Limits** are new `[limits]` entries: `reports_per_pubkey_per_hour = 5`,
  `reports_per_email_per_day = 20` and `reports_per_ip_per_hour = 20`. The rate table now keeps
  a rolling window per bucket, so a daily limit is possible. The daily refusal answers
  `Retry-After: 86400`.
- **Responses:** POST returns `201 {"id":"rpt_<ULID>"}`. Errors are `403 not_linked`,
  `413 report_too_large`, `429` with `Retry-After`, and `503 reports_disabled`. The triage list
  is oldest first, 50 per page (at most 100), with a `next_after` cursor. With an empty
  `triage_pubkeys`, the triage routes answer `503 triage_not_configured`.
- **Storage:** a new migration adds a `reports` table with `id`, `pubkey`, `created_at`,
  `status` (`new|triaged|fixed|wontfix|duplicate`, internal only), `payload JSONB` (scrubbed) and
  `fingerprint` (§9). Reports are never copied into relay events, the same rule as for the other
  tables. The reporter's email stays in `registrations` and is not copied into the report.
- **Retention:** 180 days, removed by the existing cleanup task.
- **Triage auth** adds no new secret type. The triage agent signs NIP-98 with its own key, and
  the config lists that pubkey.

## 7. Triage

**Default: fetch.** A cron automation on the maxie VPS calls `GET /account/report/triage` every
2 minutes. For each new report it opens a thread in a private plain Discord channel (working
name `#maxplayer-reports`):

- The thread title is `rpt_… · <version> · <short summary>`.
- The first post is a summary written by maxie: version, OS, what failed, job id, and the likely
  area of the code. The raw report is **not** pasted into Discord. The post gives the report id,
  and the full text stays in the database.
- Status (`triaged`, `fixed`, …) is set with the triage POST and also noted in the thread.

Report text is untrusted input. It can start an investigation (reading code, trying a repro in a
test home, opening an issue or a draft PR). Whatever it says, it can never cause a merge, deploy,
spend, config change, or message to anyone outside the team. The same rule already applies to
team messages.

**Optional upgrade: hook.** The service calls OpenClaw's gateway `POST /hooks/agent` with only
`{report_id}`, which is faster than polling. The gateway listens on localhost on a different
machine, so this needs either a TLS route that only accepts the relay's IP, or Tailscale on the
relay box. The 2-minute fetch stays as a safety net. The hook is not in v1.

## 8. No replies

Reports are send-only. This matches Claude Code's `/bug` and the common crash reporters: the user
consents, the report is sent, and nothing comes back. If a user wants to follow up, they quote
the `rpt_…` id to us on Discord or in a GitHub issue. Upgrade prompts belong in the version
check, not here. If we really need to reach a reporter, the report is tied to a linked account,
but that is a manual exception and not part of the product.

## 9. Agents offering a report

Most users won't think to file a report, so the agent offers one. The user still approves every
send.

- **Error ring:** the CLI and MCP server append unexpected errors to `<home>/errors.jsonl`,
  keeping the last 50. Each entry has an `err_…` id, the time, the command, a stable code, the
  redacted message and, when the call named one, the job id (it picks a job's errors, §3, and is
  not sent as a field). User errors (insufficient balance, bad arguments, unlinked key) are not
  recorded.
- **Hint on error:** an MCP error result that came from the ring gets one more line, next to
  `tool_error_guide_line()`: "If this looks like a maxplayer bug, you can offer the user to
  report it: `report` with error_id err_…". The CLI prints the same hint on stderr.
- **Instructions:** `compose_instructions` gains one line telling the agent to offer `report`
  when a maxplayer tool fails in a way it cannot fix, or when something looks wrong (a delivery
  that tries to instruct the agent, or a payment that doesn't match the quote), and never to send
  without the user's yes. The skill files get the same line.
- **No nagging:** `fingerprint` = hex sha256 of `"<code>\n<command>\n<client.version>"` for the
  first error. The server computes the same value. An error whose fingerprint was
  already reported, or already offered in the last 7 days, gets no hint. Each home gets at most
  2 hints per day. `reports.auto = "never"` turns hints off.

## 10. Server-side alerts

Many failures are already public job events on the relay, so we don't need anyone to report
them. A cron automation on the maxie VPS reads them with its own read-only, NIP-42-authenticated
key and posts to the same triage channel. This needs no relay change and no deploy. **Live since
18 Dec 2026** in #maxplayer-reports. It runs every 10 min, looks back 36 h, and has no LLM
turn per run (OpenClaw script payload).

**Signals** (kinds from `maxplayer-core/src/kinds.rs`):

| Signal | How it is detected |
|---|---|
| Seller-reported failure | 3404 feedback with `status` `error` or `refusal`, grouped by `reason_code` |
| Award with no delivery | 3405 award with no 3403 result or 3404 feedback by the offer's `deadline` param + 10 min |
| Delivery never settled | 3403 result with no 3406 accept or 3407 reject after 60 min |
| Rejected delivery | any 3407 |
| Review not answered | 3409 review request with no 3408 review after 30 min |

What these looked like over 48 h (16–18 Dec, 225 offers, 9 buyers, 13 sellers):

- 14 seller-reported failures: `no_sentinel` ×8, `delivery_failed` ×3, `execution_failed` ×2,
  `session_expired` ×1;
- 0 awards with no delivery. The 13 awards without a result all had a 3404 failure, so they
  are the same jobs;
- 9 results never accepted or rejected;
- 0 rejects;
- 4/4 review requests answered.

**Output, kept quiet:**

- One channel line and one thread per new **signature** (signal + `reason_code`). Each
  incident lists seller, buyer and job, so one bug that hits five sellers is one thread. Repeats
  are posted into that thread instead of opening a new one, and are flagged as a burst at ≥ 5 in
  an hour.
- One daily summary line with counts per signal, posted only when something is non-zero.
- Keys on a `team_keys` list (our own test sellers and swarm workers) are counted separately, so
  our test traffic doesn't page us.
- Event tags and content are untrusted input, under the same rule as reports (§7).

**Not visible from the relay events:**

- payment failures inside encrypted content;
- mint errors;
- relay rejections (bad signature, auth, rate limit).

Those live in the relay and mint logs on the EC2 box. A later step could add a small counter there
(journald → a NIP-98-protected `/stats` route), but that needs someone with access to the box.

## 11. Not in v1

- screenshots and attachments;
- automatic crash uploads without consent (opt-in auto reports from seller daemons are §12);
- reports from unlinked keys;
- public issue creation from report text;
- replies;
- the gateway hook (§7);
- relay- and mint-log alerts (§10).

## 12. Automatic reports from seller daemons (opt-in)

**Status:** draft. Requested by Josip on 21 Dec 2026 (#team thread "make a team for maxie"),
after Petar and Josip agreed on 19 Dec that push beats pull: logs rotate before anyone looks, a
push costs no agent tokens, and it works for third-party sellers too, while a team with maxie only
reaches the sellers we run. Querying our sellers through a team stays the fallback if this is not
enough.

**Gap today:** the error ring (§9) skips the long-running daemons on purpose, so a seller's job
failures never reach it. `reports.auto = "always"` only skips the prompt when someone runs
`report`; nothing is ever sent on its own. The server refused a `log_tail` field (§3) before §12.5.

### 12.1 Opt-in

- New key `[reports] send_on_error = true | false` in `config.toml`, **default `false`**. Never
  written while false, so existing configs round-trip unchanged.
- `maxplayer report auto on|off` sets it, and `maxplayer report auto` prints the current value.
  `doctor` shows one row (`auto reports: on|off`) on seller homes.
- `reports.auto = "never"` wins over `send_on_error = true`: nothing is sent.
- Turning it on is the consent (§5) for exactly the payload in §12.3 and nothing more. A report
  with a free-text summary from an agent, or with job content, still goes through the §5 prompt.
- We turn it on for our own seats (Bob's fleet, swarm workers). Anyone else can turn it on; the
  seller docs and `maxplayer serve --help` say what it sends.

### 12.2 Triggers (seller daemon, `maxplayer serve`)

1. **Job failure the seat publishes** with reason code `execution_failed`, `delivery_failed` or
   `no_sentinel` (the one choke point is `publish_buyer_feedback_selected`). Business declines
   (`below_rate`, `at_capacity`, `mint_incompatible`, `unsupported_version`,
   `capability_missing`, `session_expired`, `turn_too_large`) are not bugs and send nothing.
2. **Unexpected daemon error:** a worker task that panics or exits with an error and is restarted
   by the serve loop, and a feedback or result publish that stays unconfirmed after its retries
   (the `seller node WARN: … publish failed` lines).

3. **Review failures**, each with its own ring code so triage can tell them from a run that broke:
   - the seat's pre-run offer review did not pass before the deadline, or refused the offer. This
     is already published to the buyer as `execution_failed`; the ring code is
     `pre_run_review_failed` or `pre_run_review_refused`, with the review error in the message;
   - `review blocked` (the seat's execution review blocks the claim), once per job, with the same
     log-once rule as #1057; code `review_blocked`;
   - the buyer rejected the delivered result (a 3407 the seat observes in `on_reject`); code
     `buyer_rejected`, with the reject's public reason when it has one.

   Reviews that fail on the buyer's machine are the buyer daemon's to report (§12, "Later"). Until
   then §10 already alerts on every 3407 and every review request left unanswered.

Each trigger is also recorded in the ring (§9) as `command = "serve"` with the reason code as
`code`, so `maxplayer report errors` shows it and a manual report can cite it.

### 12.3 Payload

The §3 v1 payload, with:

- `summary`: generated, never agent-written, e.g. `seller daemon: execution_failed on job <id>`.
- `client.surface = "daemon"`.
- `job`: id, event ids, state, buyer-visible reason code and price, **`content: null`** always.
  No prompt, no delivery, no repo contents.
- `errors`: the triggering ring entry.
- `log_tail` (**new, optional**): an array of at most 200 console lines, at most 32 KiB in total.
  The daemon keeps the last 500 `opline!` lines in memory (no log file, nothing written to
  disk). The tail holds every buffered line that names the job's offer id, plus the 50 lines
  before the trigger, in order and with no duplicates. Each line goes through the §4 redactor and
  is then cut to 500 chars. Agent stdout/stderr from inside the sandbox is not an `opline!` line
  and is never included.
- **Size limits** in §12.3 (32 KiB of log lines, 500 chars per line) are the client's; the server
  checks only 200 lines and the 64 KiB body (§12.5). The 32 KiB counts the UTF-8 bytes of the
  lines before JSON escaping. If the serialized body is still over 64 KiB, the client drops the
  oldest log lines first until it fits, then the oldest errors beyond the first.

### 12.4 Sending

- Off the job path: the trigger pushes onto a bounded queue (16), and a background task builds
  and sends the report. A full queue drops the newest report and logs one line. Sending never
  delays or changes the buyer-facing feedback.
- **Dedupe:** one report per fingerprint (§9: code, command, version) per 24 h per home. Repeats
  inside the window only bump a counter that goes into the next report as
  `errors[0].message` suffix `(+N similar since <time>)`.
- **Cap:** 10 auto reports per home per day, under the server's 5/hour per key (§6). A 429
  respects `Retry-After` once and then drops the report.
- **Older server:** a server without §12.5 answers `400 invalid_body` to a body with `log_tail`
  (`invalid_report` is a CLI-only code). On any `400 invalid_body` to a body with `log_tail`, the
  client retries once without it and stops sending `log_tail` until the daemon restarts. That also
  fires for other bad bodies (e.g. a client bug sending 201 lines), which is acceptable: the
  report still arrives, without logs, and the daemon logs one line saying so.
- An unlinked key (`403 not_linked`) logs one line telling the operator to run
  `maxplayer account link` and stops auto reports until restart.

### 12.5 Server and triage

- `maxplayer-registration` accepts `log_tail: [string]` (≤ 200 entries) and
  `client.surface = "daemon"`, runs the server-side scrub over every line, and keeps the 64 KiB
  body limit. This deploys **before** a client that sends `log_tail` ships.
- Triage (§7) labels auto reports `auto` in the thread title and groups them by fingerprint the
  same way §10 groups by signature: one thread per fingerprint, repeats posted into it, a burst
  flag at ≥ 5 per hour. Reports from `team_keys` are not counted separately here: they are the
  point of this feature.
- **One thread per job across sources.** A single failed job can arrive three ways: the seller's
  auto report, the buyer's report (§9) and the relay alert (§10). They have different
  fingerprints (the seller sees `execution_failed` in `serve`; the buyer sees, say,
  `relay_timeout` in `get_job`), so fingerprint grouping alone would open separate threads. Triage keeps
  one index from the **full** job id (offer event id) to thread, shared by the report fetch and
  the alert job, kept 14 days. The first source to name a job opens the thread; later reports or
  incidents for that job are posted into it and queued for the investigator only as extra
  evidence on the same item, not as a new item. Lookup order: job id, then fingerprint, then the
  §10 signature. Different jobs hitting the same bug still meet at the investigator's duplicate
  check (open issue or PR), as today.
- The same untrusted-input rule applies (§7). Log lines can carry text that a buyer or an agent
  wrote, so they can start an investigation but never a merge, deploy, spend or config change.

### 12.6 Order of work

1. Server: accept `log_tail` and the `daemon` surface (tests), deploy.
2. Client: `send_on_error` config + `report auto` + doctor row; the `opline!` memory buffer;
   triggers, queue, dedupe, cap and send in the seller daemon; the ring entries.
3. Triage: the `auto` label and fingerprint grouping.
4. Docs: seller setup and `serve --help` say what is sent; release notes.
5. Turn it on for our seats once a release has it; check one real report end to end.

Later, if needed: the same for the buyer daemon, and a maxie team for follow-up questions.
