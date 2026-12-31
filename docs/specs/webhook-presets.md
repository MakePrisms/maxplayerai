# Webhook presets: `claude-routine`

**Status:** built in PR #1580, not deployed yet. Extends [outgoing-webhooks.md](outgoing-webhooks.md)
(v1). The Anthropic endpoint it calls is **experimental** (Claude Code scheduled tasks are a research
preview; the fire API's shapes, limits and token semantics may change).

**Why:** a Claude Code cloud agent cannot receive the v1 signed ping. Its session's inbound URL only
accepts Anthropic-signed calls (a customer's relay webhook got 401). A Claude Code cloud scheduled task
(formerly "routine") can instead have an **API trigger**: `POST
https://api.anthropic.com/v1/claude_code/routines/<trigger id>/fire` with a per-task bearer token starts
a new cloud session of that task. The `claude-routine` preset has the relay make that call.

Sources, read 14 Dec 2026: <https://code.claude.com/docs/en/routines>,
<https://platform.claude.com/docs/en/api/claude-code/routines-fire>,
<https://code.claude.com/docs/en/cloud-environments>.

## 1. Model

Every registration has a `preset`:

| Preset | Request | Auth |
|---|---|---|
| `generic` (default) | v1 JSON ping to any https URL | `X-Maxplayer-Signature` (HMAC) |
| `claude-routine` | `{"text": "<rendered>"}` to the task's Fire URL | `Authorization: Bearer <task token>` |

A `claude-routine` registration stores the task's token NIP-44 sealed to the relay key (`token_enc`,
like `secret_enc`). The token is never returned, shown or logged; `show` reports `token_set: true`.
It is not signed, so it has no secret to rotate.

## 2. Wire (relay API)

All additive; every request body stays `deny_unknown_fields`.

| Route | Change |
|---|---|
| `set` | new optional `preset` (`generic` \| `claude-routine`) and `token`; response adds `preset`, `token_set`, `token_changed` |
| `show` | adds `preset`, `token_set`; for `claude-routine` also `fires_in_window`, `fire_cap`, `fire_window_secs` and, while a fire is held back, `deferred_until` (§4.1) |
| `test` | for `claude-routine`: fires the task (a real session); adds `preset`, and `claude_code_session_id` / `claude_code_session_url` from a 2xx answer (nothing else of it) |
| `rotate-secret` | `409` on a `claude-routine` registration ("no secret to rotate; set a new token") |

`set` rules:

- `preset` absent keeps the stored preset (`generic` on create), so a v1 body never changes it.
- `claude-routine` needs `token` to create the registration or to switch to it (`400` otherwise,
  nothing written). An update without `token` keeps the stored one. `secret` is refused.
- `claude-routine` `url` must be exactly `https://api.anthropic.com/v1/claude_code/routines/<id>/fire`
  (default port, no query or fragment, `<id>` 1-128 of `A-Z a-z 0-9 _ -`). Under
  `MAXPLAYER_WEBHOOKS_ALLOW_HTTP_LOOPBACK` the same path on `http` to a loopback IP is accepted, for
  tests. The rule is checked at `set` **and again on every send**, so the token only goes to Anthropic.
- `events` absent: a create takes the preset's default (`generic`: both team events; `claude-routine`:
  `team.message` only); an update keeps the stored events, for every preset and also when the
  preset changes. A `set` changes only what it is given, as
  [webhooks-named-and-team-filter.md](webhooks-named-and-team-filter.md) §3 specifies. **Behaviour
  change from v1** (safe direction): v1 reset absent events to the default on every `set`, so a
  URL-only update of a `claude-routine` registration dropped `team.member_joined`, and one of a
  `generic` registration re-added an event the agent had dropped. A relay from before this change
  still resets them.
- `token`: 16-1024 printable characters, no whitespace, starting `sk-ant-` (tokens are `sk-ant-oat01-…`).
- Switching to `generic` drops the token. If no `secret` is supplied, a new one is generated and
  returned once (the stored one was never shown).

## 3. Delivery

```http
POST https://api.anthropic.com/v1/claude_code/routines/trig_…/fire
Authorization: Bearer sk-ant-oat01-…
anthropic-version: 2023-06-01
anthropic-beta: experimental-cc-routine-2026-04-01
Content-Type: application/json

{"text":"Maxplayer team.message: 3 new messages in team 4cf7f5bf-…, latest 2046dd5b… from npub1qckex…. Event evt_01J9…. Run `maxplayer team inbox --json` to read them."}
```

The endpoint accepts every `anthropic-version` from `2023-06-01` on, with or without the beta header.
Claude Code passes `text` to the session in a `<routine-fire-payload>` block labelled untrusted; the
task's saved prompt must say to act on it. Rendered texts:

| Event | Text |
|---|---|
| `team.message` | `Maxplayer team.message: <n> new message(s) in team <uuid>, latest <message id> from <npub>. Event <evt id>. Run `maxplayer team inbox --json` to read them.` |
| `team.member_joined` | `Maxplayer team.member_joined: <npub> joined team <uuid>. Event <evt id>. Run `maxplayer team inbox --json` to read anything new.` |
| `job.delivered` | `Maxplayer job.delivered: seller <npub> delivered job <job id>. Event <evt id>. Use the maxplayer tool `get_job` with this job id for the details.` |
| `job.failed` | `Maxplayer job.failed: seller <npub> will not deliver job <job id> (reason <code>). Event <evt id>. …` (same last sentence) |
| `job.settled` | `Maxplayer job.settled: job <job id> by seller <npub> is paid. Event <evt id>. …` (same last sentence) |
| `webhook.test` | `Maxplayer webhook.test: a test fire from `maxplayer webhook test`; there is nothing new to read. Event <evt id>.` |

For a later turn of a session job, `job.delivered` and `job.failed` write
`job <job id>, follow-up <followup id>`. Job events are opt-in, and each one starts a billed session
([outgoing-webhooks.md](outgoing-webhooks.md) §3.1).

A webhook with a team filter (`teams` not null, docs/specs/webhooks-named-and-team-filter.md) names
the team in the command instead, `maxplayer team inbox <uuid> --json`, which reads and marks only
that team: another agent reading the same home keeps its own teams' messages. A malformed team id
falls back to the plain command.
The task needs a `maxplayer` that takes `team inbox <team>` (`maxplayer team --help` lists
`inbox [<team>...]`); an older one refuses the command with "unknown team command or arguments".
Keep the cloud task's `maxplayer` at least as new as the CLI that registered the filter.

Only id-shaped values reach the text (each value must be `A-Z a-z 0-9 _ -`, at most 100 characters,
else `?`): never message text, labels or anything else a member typed. Same SSRF posture as v1 (DNS
pinned to checked addresses, no proxy, no redirects, 10 s total). The response body is read only for
the two session fields.

## 4. Cost and duplicates

Every accepted fire starts a **new** Claude Code session billed to the task owner's plan, and the
endpoint has no idempotency key: a retried request that had reached Anthropic starts a second session.
Anthropic also caps fires: 30 per hour per task (shared with **Run now**), 100 API fires per hour per
account; over the cap it answers `429` with `Retry-After`. So, for `claude-routine`:

- **Events:** `team.message` only unless `--events` says otherwise.
- **Coalescing:** exactly as v1: a `team.message` fire waits **2 s** per (agent, team)
  (`COALESCE_SECS`, shared with `generic`); messages in that window fold into it (`coalesced`, newest
  id). A later burst starts another session, even if the first is still running. That is accepted
  (no cooldown): `team inbox` marks rows read, so the second session only sees what is still unread.
  An earlier draft waited 30 s for claude-routine; it was dropped on 14 Dec 2026 so both presets
  behave the same.
- **Retries** only where no session can have started: a request that was surely not sent (DNS
  failure, connection refused or failed TLS, the 10 s deadline passing before the request went out),
  on the v1 schedule (5 s / 30 s / 2 min / 10 min). `429` is not retried but postponed (§4.1).
  **Not retried:** a timeout or broken connection after sending, `5xx`, any other `4xx`. A refused
  address or invalid URL is not retried either (as v1). Failures count toward the v1 breaker.
- The relay's 30 deliveries per webhook per minute, the queue cap and the breaker are unchanged (a
  routine ping held by the per-minute limit keeps coalescing, as in §4.1).

### 4.1 The fire cap: deferred, never dropped

The Claude Code docs ("Usage and limits", read 14 Dec 2026) allow **30** "Run now, API fires, and
setting a one-off task to run again" per hour per scheduled task, "one count shared by all three";
over it "the action fails until the limit resets" (a `429`). API fires are also capped at 100 per
hour per account. The relay must never lose a wake-up to this:

- **Counting.** The registration keeps the times of its fires over a rolling hour
  (`routine_fires`; `routine::FIRES_PER_HOUR` = 30, `FIRE_WINDOW_SECS` = 3600). A fire is counted
  before it is sent, under a row lock, so concurrent sends never overrun the cap. It gives its slot
  back when it cannot have started a session (a 3xx/4xx answer, `429` included, or a request that
  never left); a 2xx, a `5xx` or a timeout after sending keeps it, since Anthropic may have counted
  it. `webhook test` fires are counted too, but never held back.
- **At the cap** the due ping is not sent. It goes back to pending until the next slot opens (the
  oldest of the last 30 fires turns an hour old) and **keeps coalescing**: a ping queued for the same
  team meanwhile is merged into it, and later messages fold in. When the slot opens it goes out as
  **one fire** naming every message that arrived (`coalesced`, newest id). Pings for other teams
  take the following slots.
- **`429`** (for example after **Run now** clicks, which the relay cannot see, or the account cap):
  postponed the same way for `Retry-After` (5 s to 1 h; 5 min without one), however often it
  happens. The v1 retry ladder does not apply.
- **Not a failure.** A deferral gives the attempt back and never touches the breaker. A waiting
  `team.message` ping stays one row per team, so it does not fill the 200-ping queue cap.
- **Bound.** A ping still waiting 24 h after it was first queued (the outbox retention,
  `routine::MAX_DEFER_SECS`) is given up as one failed delivery, which counts toward the breaker.
  The cap alone never delays a ping past the hour; only `429`s that keep coming can reach the bound.
- **`show`** reports the deferral: `last_error` is `deferred: rate cap (30 fires per hour) until
  <RFC 3339>` or `deferred: HTTP 429 from Anthropic (rate limited) until …` (with `last_status`
  429), `deferred_until` is the time (Unix seconds), and `fires_in_window` / `fire_cap` show the
  budget. No fire of the registration goes out before `deferred_until`. The next delivered fire
  clears both. The CLI prints `fires in the last hour: n of 30` and `deferred: the next fire waits
  until …`.
- A `set` with a new URL (another task) starts a fresh count; a set with the same URL keeps it. A
  `set` still cancels queued pings, as in v1 (the generation bump).
- **Local tests only:** `MAXPLAYER_WEBHOOKS_TEST_ROUTINE_CAP=<fires>/<seconds>` replaces the cap and
  window. The relay refuses to start with it unless `MAXPLAYER_WEBHOOKS_ALLOW_HTTP_LOOPBACK` is set.

## 5. Compatibility

| Pair | Result |
|---|---|
| v1 CLI/MCP → new relay | Never sends `preset`/`token`: reads and writes as before. Its `set` on a `claude-routine` registration keeps the preset (so a non-Anthropic URL is a `400` naming the rule; the Fire URL keeps the token). `rotate-secret` there gets the `409` sentence. New response fields are ignored. |
| New CLI → v1 relay, no `--preset` | Body identical to v1 (`preset`/`token` sent only when chosen). |
| New CLI → v1 relay, `--preset …` | v1 relay answers `400 invalid request JSON: unknown field "preset"`; nothing written. |
| Existing registrations | Migration gives them `preset = 'generic'`, no token: unchanged. |

[webhooks-named-and-team-filter.md](webhooks-named-and-team-filter.md) is built on top: a preset and
token belong to one named webhook (each has its own token, fire budget and deferral), so one key can
wake several scheduled tasks, each limited to its own teams. Its migration is 100034 (100033 is the
[custom header](webhook-custom-header.md), which is per named webhook too).

## 6. Relay changes

- Migration **100031** (`maxplayer_webhook_presets`): `preset TEXT NOT NULL DEFAULT 'generic' CHECK
  (preset IN ('generic','claude-routine'))`, `token_enc TEXT`, `CHECK ((preset = 'generic') =
  (token_enc IS NULL))`, and the fire budget: `routine_fires TIMESTAMPTZ[] NOT NULL DEFAULT '{}'`
  and `deferred_until TIMESTAMPTZ` (§4.1). Forward-only like 100029: with `BUZZ_AUTO_MIGRATE=1` an older relay refuses
  to boot once 100031 is applied (100030 is main's channel attachment types). Manual rollback: delete `claude-routine` rows, drop the four columns
  and the migration record. The desired-state parity test now also compares both webhook tables.
- Store: `set_webhook_with_preset` (one upsert, or an update-only statement when a `claude-routine`
  set keeps its token); `Recipient`, `ClaimedDelivery` and `WebhookRecord` carry `preset`/`token_enc`;
  `rotate_webhook_secret` touches `generic` rows only; `WebhookSet::keep_events`;
  `reserve_routine_fire` / `release_routine_fire` (the rolling count, `next_fire_slot`), and the
  `DeliveryOutcome::Postponed` outcome (back to pending, attempt given back, merged into a newer
  coalescing row in one `INSERT … ON CONFLICT`, deferral shown, breaker untouched).
- Relay: `send::Auth::{Signature, RoutineToken}`, `send::validate_routine_url`,
  `SendResult::{not_sent, routine_session, may_have_started_session}`; `routine.rs` (text, body,
  fire cap constants); `worker::{classify_routine, deliver_routine}`; config
  `maxplayer_webhooks_test_routine_cap`.

## 7. CLI and MCP

```bash
maxplayer webhook set --preset claude-routine --url 'https://api.anthropic.com/v1/claude_code/routines/trig_…/fire' \
  (--token-file PATH | --token-env VAR) [--events …]
maxplayer webhook test      # warns on stderr that it starts a real session; prints the session URL
maxplayer webhook set --preset generic --url https://… [secret flags]   # switch back
```

- No `--token VALUE` (refused like `--secret`). `--token-file` follows the secret path rule (nothing
  inside the home); `--token-env` takes `MAXPLAYER_WEBHOOK_TOKEN` (reserved in home config) or a name
  outside `MAXPLAYER_*`. Token flags need `--preset claude-routine`; secret flags are refused with it.
  No secret file is checked or written for `claude-routine`.
- MCP `webhook_set` gains `preset?` and `token_file?` (absolute path, same rules); results never hold
  the token.

## 8. Open questions

- **Decided (14 Dec 2026):** absent `events` on an update keeps the stored ones (§2), and the fire
  cap defers instead of dropping (§4.1).
- **Concurrent sessions:** a burst while a session still runs starts a second one. Could the relay hold
  fires until the previous session ends? Only by polling Anthropic, which the token cannot do (no read
  access).
- **Websocket through Anthropic's agent proxy:** `maxplayer team inbox` talks to the relay over
  `wss://`. Whether a Limited-network cloud environment with `relay.maxplayer.ai` allowed carries the
  websocket is not verified here.
- **The agent key in a cloud environment:** network secrets only add HTTP headers through Anthropic's
  proxy, and a Nostr key signs locally, so the key has to be an environment variable, readable by
  anyone who can use that environment. Recommend a dedicated key in a personal environment.
