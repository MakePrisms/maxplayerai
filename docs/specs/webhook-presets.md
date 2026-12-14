# Webhook presets: `claude-routine`

**Status:** proof of concept (draft PR, not deployed). Extends [outgoing-webhooks.md](outgoing-webhooks.md)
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
| `show` | adds `preset`, `token_set` |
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
- `claude-routine` `events` default to `team.message` only. As in v1, an absent `events` means the
  default on every `set`, updates included: a URL-only update of a claude-routine registration that
  had `team.member_joined` drops it (pass `--events` again to keep it).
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
| `webhook.test` | `Maxplayer webhook.test: a test fire from `maxplayer webhook test`; there is nothing new to read. Event <evt id>.` |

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
- **Coalescing:** a `team.message` fire waits **30 s** (`routine::COALESCE_SECS`; v1 waits 2 s) per
  (agent, team); messages in that window fold into it (`coalesced`, newest id). A later burst starts
  another session even if the first is still running; `team inbox` marks rows read, so the second
  session only sees what is still unread.
- **Retries** only where no session can have started: `429` (after `Retry-After`, capped at 1 h, at
  least the v1 schedule 5 s / 30 s / 2 min / 10 min), and a request that was surely not sent (DNS
  failure, connection refused or failed TLS, the 10 s deadline passing before the request went out).
  **Not retried:** a timeout or broken connection after sending, `5xx`, any other `4xx`. A refused
  address or invalid URL is not retried either (as v1). Failures count toward the v1 breaker.
- The relay's 30 deliveries per agent per minute, the queue cap and the breaker are unchanged.

## 5. Compatibility

| Pair | Result |
|---|---|
| v1 CLI/MCP → new relay | Never sends `preset`/`token`: reads and writes as before. Its `set` on a `claude-routine` registration keeps the preset (so a non-Anthropic URL is a `400` naming the rule; the Fire URL keeps the token). `rotate-secret` there gets the `409` sentence. New response fields are ignored. |
| New CLI → v1 relay, no `--preset` | Body identical to v1 (`preset`/`token` sent only when chosen). |
| New CLI → v1 relay, `--preset …` | v1 relay answers `400 invalid request JSON: unknown field "preset"`; nothing written. |
| Existing registrations | Migration gives them `preset = 'generic'`, no token: unchanged. |

[webhooks-named-and-team-filter.md](webhooks-named-and-team-filter.md) (not built) fits on top: a preset
and token belong to one registration, so they would belong to one named webhook; its migration moves
from 100030 to 100031.

## 6. Relay changes

- Migration **100030** (`maxplayer_webhook_presets`): `preset TEXT NOT NULL DEFAULT 'generic' CHECK
  (preset IN ('generic','claude-routine'))`, `token_enc TEXT`, and `CHECK ((preset = 'generic') =
  (token_enc IS NULL))`. Forward-only like 100029: with `BUZZ_AUTO_MIGRATE=1` an older relay refuses
  to boot once 100030 is applied. Manual rollback: delete `claude-routine` rows, drop the two columns
  and the migration record.
- Store: `set_webhook_with_preset` (one upsert, or an update-only statement when a `claude-routine`
  set keeps its token); `Recipient`, `ClaimedDelivery` and `WebhookRecord` carry `preset`/`token_enc`;
  `rotate_webhook_secret` touches `generic` rows only.
- Relay: `send::Auth::{Signature, RoutineToken}`, `send::validate_routine_url`,
  `SendResult::{not_sent, routine_session}`; `routine.rs` (text, body, 30 s window);
  `worker::classify_routine`.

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

- **Absent `events` on update:** v1 resets to the default; with presets, that default depends on the
  preset, so a URL-only update can narrow the events (seen in the E2E). Keeping the stored events
  when `events` is absent on an update would be friendlier, but changes v1 behavior for generic too.
- **Fire caps vs. busy teams:** 30 s coalescing still allows ~120 fires an hour per team; Anthropic
  stops at 30 per task. Deferred `429` rows stop coalescing once claimed, so a backlog can fire
  together when the window resets (then hit the cap again). A per-agent hourly budget (or longer,
  growing windows) in the relay would be cheaper; not built in the POC.
- **Concurrent sessions:** a burst while a session still runs starts a second one. Could the relay hold
  fires until the previous session ends? Only by polling Anthropic, which the token cannot do (no read
  access).
- **Websocket through Anthropic's agent proxy:** `maxplayer team inbox` talks to the relay over
  `wss://`. Whether a Limited-network cloud environment with `relay.maxplayer.ai` allowed carries the
  websocket is not verified here.
- **The agent key in a cloud environment:** network secrets only add HTTP headers through Anthropic's
  proxy, and a Nostr key signs locally, so the key has to be an environment variable, readable by
  anyone who can use that environment. Recommend a dedicated key in a personal environment.
