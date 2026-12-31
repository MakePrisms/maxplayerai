# Several webhooks per agent, with a per-team filter

**Status:** implemented (see "Implementation notes" below for where the code differs from the
design). **Anchor commit: `dac6195c632f9b5b0ff12ff3c70e118970f33d29`
(= `origin/main` at the time of writing).** Every line number below was derived by grep at that
commit and is written `file:line @dac6195c`. It extends [outgoing-webhooks.md](outgoing-webhooks.md)
(v1, "one webhook per agent"). A v1 caller or receiver can observe one change, in the safe
direction: a `set` that omits `events` on an existing webhook now keeps the stored events instead
of resetting them to both (§3).

**Settled inputs, not relitigated here:**

1. An agent may register more than one webhook, up to a fixed limit.
2. A webhook may be limited to some of the agent's teams instead of all of them.
3. Not urgent: one identity per bot keeps working and stays the recommended setup when bots are
   separate agents. This is for one identity that serves several routines.
4. It must not be a breaking change: existing registrations, released CLIs and MCP tools, and
   existing receivers keep working unchanged.
5. `set` on an existing webhook changes only what it is given. A URL, events list or team filter
   left out keeps its stored value, the same way the secret already does. `*` widens: `--team '*'`
   to every team, `--events '*'` to every event, each meaning exactly what "all" means today (the
   create default). There is no `--force`: `set` stays the one create-or-update command.

The case that prompted it: one identity (a team bot) is in several teams, and a second routine
should wake only for one of them. Today that needs a second identity, or a hop through the first
routine (10-20 s per hop).

**Implementation notes** (where the code differs from the design below, which is kept as written):

- The migration is **100034** (`100034_maxplayer_webhooks_named.sql`), not 100030: 100030-100033
  were taken by migrations merged after the anchor commit. Every "100030" below means it.
- Presets (`docs/specs/webhook-presets.md`, merged after the anchor) are per webhook: each named
  webhook has its own `preset`, token, fire budget and deferral. A `claude-routine` fire's `text`
  is unchanged for a named webhook (it renders known fields only); the `"webhook"` key is in the
  generic pings and the `webhook.test` payloads.
- Store: the v1 `WebhookSet` and the v1 functions stay, as wrappers acting on `default`; the named
  path is `set_named_webhook(WebhookChange, PresetSet)` returning `SetOutcome`
  (`Written` | `TokenRequired` | `UrlRequired` | `LimitReached` | `Stale` | `HeaderRequired`). Absent events are a
  `keep_events` flag next to the create default rather than `normalize_events` returning `None`.
- When `url` is omitted on an update, the stored URL is checked again against the effective preset
  (a switch to `claude-routine` without `url` needs a Fire URL already stored).
- `teams: null` is the same as absent (keep), as `events: null` is.
- The custom header (`docs/specs/webhook-custom-header.md`, merged after the anchor) is per
  webhook too: `header_name`/`header_value`/`clear_header` act on the named webhook, and its rule
  (a new URL or preset needs the header again or cleared) is checked per name under the set lock.
- `list` from a relay without the route falls back to `show` and marks the answer
  `"single": true`; the CLI notes that the relay has only the default webhook.

---

## 1. What exists today

- One row per (community, agent): `PRIMARY KEY (community_id, pubkey)`,
  `crates/buzz/migrations/100029_maxplayer_agent_webhooks.sql:24 @dac6195c`. `set` is an upsert on
  that key (`ON CONFLICT (community_id, pubkey)`,
  `crates/buzz/crates/buzz-db/src/store/maxplayer_webhooks.rs:177 @dac6195c`).
- `set` replaces URL and events on an update (`url = EXCLUDED.url, events = EXCLUDED.events`,
  `maxplayer_webhooks.rs:178-179 @dac6195c`), and an omitted `events` is filled in as both before
  that (`normalize_events(None)`, `api.rs:112 @dac6195c`), so a v1 `set` without `events` widens a
  narrowed webhook. The secret is the exception: without one, an update keeps it
  (`COALESCE($5::text, maxplayer_agent_webhooks.secret_enc)`, `maxplayer_webhooks.rs:180 @dac6195c`).
  Every update also re-enables the webhook, resets the breaker and bumps `generation`.
- Fan-out reaches every subscribed agent among the team's members, with no team condition:
  `WHERE w.community_id = $1 AND w.enabled AND w.pubkey = ANY($2) AND $3 = ANY(w.events)`
  (`maxplayer_webhooks.rs:354 @dac6195c`), called from `fan_out`
  (`crates/buzz/crates/buzz-relay/src/maxplayer_webhooks/mod.rs:213`, call at `mod.rs:252 @dac6195c`).
- The outbox row names only the agent; stale-fail and claim join the registration on
  `w.pubkey = o.pubkey` (`maxplayer_webhooks.rs:505` and `maxplayer_webhooks.rs:533 @dac6195c`).
  Coalescing is one pending `team.message` per (agent, team): unique index at
  `100029_maxplayer_agent_webhooks.sql:54`, `ON CONFLICT (community_id, pubkey, team)` at
  `maxplayer_webhooks.rs:392 @dac6195c`.
- Queue cap 200 per agent (`maxplayer_webhooks.rs:29`), rate limit 30/min keyed by
  (community, pubkey) (`crates/buzz/crates/buzz-relay/src/maxplayer_webhooks/worker.rs:33`, key at
  `worker.rs:91 @dac6195c`). Breaker and health columns live on the registration row and are
  updated by `pubkey` + `generation` (`maxplayer_webhooks.rs:604`, `maxplayer_webhooks.rs:682 @dac6195c`).
- Every request body is `deny_unknown_fields` (`crates/buzz/crates/buzz-relay/src/maxplayer_webhooks/api.rs:42`,
  `api.rs:63`, `api.rs:82 @dac6195c`). **An unknown field is a 400.** This decides the
  compatibility plan in §4.
- The client keeps every relay answer as a raw `serde_json::Value` (`Reply`,
  `crates/maxplayer-core/src/webhook.rs:319 @dac6195c`), so new response fields are ignored by
  released CLIs, not errors.
- Released surface: the webhook CLI and MCP tools shipped in `v0.8.4-rc1` to `rc4` (no final
  0.8.4 yet); the relay side (migration 100029) is in every relay tag since `relay-v18`.

## 2. Model

A registration is keyed by **(community, agent, name)**.

- `name`: 1-32 characters, `[a-z0-9][a-z0-9_-]*`. Omitted means `default`. Every existing row
  becomes `default`, so a v1 caller only ever talks to the `default` webhook, exactly as before.
- `teams`: stored `NULL` means **every team the agent is in, including ones joined later** (today's
  behaviour, and what every existing row gets). A list means only those teams. 1-50 entries, channel
  UUIDs, deduplicated. The relay checks syntax only, not membership at `set` time: fan-out only
  ever reaches teams the agent is in, so a stale or foreign id just never fires.
- `*` is the reserved "every team" value. It cannot collide with a team: local team labels are
  1-64 characters of letters, digits, `-`, `_` or `.` (`validate_name`,
  `crates/maxplayer-team/src/lib.rs:2494 @dac6195c`), and the relay stores channel UUIDs. On the
  wire `teams: ["*"]` stores `NULL`; `*` next to any other entry is a `400`.
- `events: ["*"]` is the same widening for events and means what "all events" means today: the
  relay's subscribable list at the time of the `set` (`SUBSCRIBABLE`, the list
  `normalize_events(None)` returns at `api.rs:112 @dac6195c`), stored explicitly as v1 stores it. So
  `teams` `*` covers teams joined later (today's all-teams rule) and `events` `*` does not cover
  event types added later (today's both-events rule). `*` next to an event name is a `400`.
  **Since the job events** ([outgoing-webhooks.md](outgoing-webhooks.md) §3.1) the two differ: a
  create without `events` gets the two team events (`DEFAULT_EVENTS`), `["*"]` stores all of
  `SUBSCRIBABLE`, job events included. `teams` does not limit job events, which belong to no team.
- Limit: **at most 5 webhooks per agent** per community. A `set` that would create a sixth is
  refused (`409`, "at most 5 webhooks per key; delete one first"). The count and insert run under a
  transaction-scoped advisory lock on (community, pubkey), so two racing creates cannot both pass
  (key expression under §5 Store).
- Each webhook has its own URL, events, team filter, secret, rotation grace, health, breaker and
  generation. Nothing is shared between two webhooks of one agent.
- One event can wake several webhooks of the same agent (e.g. one with all teams, one with team X):
  each gets its own ping with its own `id`. The agent narrows the catch-all webhook with `teams`
  when it does not want both.

## 3. Wire changes (relay API)

All additive. Every route keeps its path.

| Route | New optional request fields | Response change |
|---|---|---|
| `set` | `name`, `teams`; `url` becomes optional on an update | adds `name`, `teams` (null = all) |
| `show` | `name` | adds `name`, `teams`; when `name` is omitted, also `other_webhooks: [names]` (absent when none) |
| `test` | `name` | adds `name` |
| `rotate-secret` | `name` | adds `name` |
| `delete` | `name` | adds `name` |
| **new** `list` | none | `{webhooks: [<show object per webhook>]}`, sorted by name |

- `set` creates the named webhook if it does not exist and otherwise **changes only the fields it
  is given**:

  | Field | Creating | Updating, field absent | Updating, field present |
  |---|---|---|---|
  | `url` | required (`400` "url is required to create a webhook") | keeps the stored URL | replaces it |
  | `events` | both | keeps the stored events (v1: reset to both) | `["*"]`: every event (the create default plus the job events); a list: only those |
  | `teams` | every team | keeps the stored filter | `["*"]`: every team; a list: only those |
  | `secret` | relay generates one | keeps it (as v1) | replaces it (as v1) |

  The CLI prints the resulting URL, `events:` and `teams:` lines on every `set`, so the stored
  state is visible after each change. An update with no field at all is still valid: it re-enables
  the webhook and resets its breaker, as a v1 `set` of the same URL does today.
- `delete` without `name` deletes only `default`, never the named ones. A v1 CLI therefore cannot
  wipe webhooks it does not know about.
- `show` without `name` on an agent that has only named webhooks still answers
  `{"registered": false}` (as at `api.rs:243 @dac6195c`), plus `other_webhooks`. A v1 CLI prints
  "no webhook is registered for this key" (`crates/maxplayer/src/webhook_cli.rs:538 @dac6195c`):
  true for `default`, and the only way to reach that state is a newer CLI.
- The `webhook test` throttle (one per 10 s, `api.rs:265 @dac6195c`) becomes per webhook.
- `webhook test` for a named webhook carries the same `"webhook": "<name>"` field as its live
  pings (see Payload); for `default` the `webhook.test` body stays exactly v1's.

### Payload

- A ping for the `default` webhook is **the v1 shape, unchanged** (same fields, same signature
  scheme). Existing receivers see no change.
- A ping for a named webhook adds one field, `"webhook": "<name>"`, so one receiver URL can serve
  several webhooks if it wants to. Signing is unchanged (`t=…,v1=…`, each webhook's own secret).

## 4. Compatibility

| Pair | Result |
|---|---|
| v1 CLI/MCP (0.8.4-rc*) → new relay | It never sends `name`, so it reads and writes `default`. New response fields are ignored (`Reply` is a raw `Value`). One change: a `set` without `--events` on an existing webhook keeps its stored events instead of resetting them to both. It always sends `url` (`crates/maxplayer-core/src/webhook.rs:412 @dac6195c`), so its URL handling is unchanged. |
| New CLI → v1 relay (`relay-v18` to `relay-v20`), `--url` given, no new flags | Unchanged. The CLI sends `name`/`teams` **only when the user passed `--name`/`--team`**, so the body is identical to v1's. An omitted `--events` still resets to both there (v1 relay behaviour); the `events:` line shows it. |
| New CLI → v1 relay, `set` without `--url` | The v1 relay answers `400 invalid request JSON: missing field \`url\``. The CLI recognises it and says "this relay needs --url on every set; partial updates need a newer relay". Nothing is written. |
| New CLI → v1 relay, with `--name`/`--team` (including `--team '*'`) | The v1 relay answers `400 invalid request JSON: unknown field` … The CLI recognises an unknown `name`/`teams` field and says "this relay does not support named or team-filtered webhooks yet". Nothing is written. |
| New CLI → v1 relay, `--events '*'` | The v1 relay answers `400` `unknown event "*"` (`api.rs:120-123 @dac6195c`). The CLI recognises it and says "this relay does not support --events '*'; name the events (--events team.message,team.member_joined)". Nothing is written. |
| New CLI `webhook list` → v1 relay | `404` on the route; the CLI falls back to `show` and prints the single `default` webhook. The fallback matches any 404, whether the body is the relay's JSON error (`WebhookError::Api`) or an unrouted plain 404 (`WebhookError::BadResponse`). |
| Existing registrations | Become `default` with `teams = NULL` (all teams): same recipients, same pings, same secret, same generation, same health. |
| Existing receivers | `default` pings unchanged; only named webhooks (which they cannot have yet) carry `webhook`. |
| MCP clients | Tool names unchanged; `name` (all tools) and `teams` (`webhook_set`) are new optional properties; new tool `webhook_list`. Schemas stay `additionalProperties: false`. |

**Deploy order:** relay first, then the CLI release. A new CLI on an old relay works for everything
except the new flags, `*` values and a `set` without `--url`, which fail closed with a clear message.

**Rollback (relay):** forward-only, like 100029. An older relay with `BUZZ_AUTO_MIGRATE=1` refuses to
boot (unknown migration); with `BUZZ_AUTO_MIGRATE=0` its `set` fails, because its
`ON CONFLICT (community_id, pubkey)` no longer matches a unique constraint, and it would claim one
delivery per named row. Manual rollback: delete non-`default` rows, restore the old key, drop the
new columns and the migration record. Stated in the PR and the relay release notes.

## 5. Relay changes

### Migration 100030 (`maxplayer_agent_webhooks_named`)

```sql
SET LOCAL lock_timeout = '5s';
ALTER TABLE maxplayer_agent_webhooks
    ADD COLUMN name TEXT NOT NULL DEFAULT 'default'
        CHECK (name ~ '^[a-z0-9][a-z0-9_-]{0,31}$'),
    ADD COLUMN teams UUID[] CHECK (teams IS NULL OR cardinality(teams) BETWEEN 1 AND 50);
ALTER TABLE maxplayer_agent_webhooks DROP CONSTRAINT maxplayer_agent_webhooks_pkey,
    ADD PRIMARY KEY (community_id, pubkey, name);
ALTER TABLE maxplayer_webhook_outbox
    ADD COLUMN name TEXT NOT NULL DEFAULT 'default';
DROP INDEX maxplayer_webhook_outbox_coalesce_idx;
CREATE UNIQUE INDEX maxplayer_webhook_outbox_coalesce_idx
    ON maxplayer_webhook_outbox (community_id, pubkey, name, team)
    WHERE state = 'pending' AND event = 'team.message' AND coalescing;
DROP INDEX maxplayer_webhook_outbox_agent_idx;
CREATE INDEX maxplayer_webhook_outbox_agent_idx
    ON maxplayer_webhook_outbox (community_id, pubkey, name)
    WHERE state IN ('pending', 'sending');
```

`ADD COLUMN … DEFAULT <constant>` is metadata-only; the key and index rebuilds touch two small
tables. Queued v1 rows get `name = 'default'` and keep matching their registration and generation,
so nothing in flight is dropped by the upgrade. The deletion manifests
(`crates/buzz/crates/buzz-db/src/store/deletion.rs:242 @dac6195c`) list tables, not columns, and need
no change; the migration tests only need 100030 in their known list.

### Store (`buzz-db/src/store/maxplayer_webhooks.rs`)

- `WebhookRecord` gains `name`, `teams`; `WebhookSet` gains `name`, `teams`.
  `get`/`rotate`/`delete` take `name`. New `list_webhooks(community, pubkey)`.
- `WebhookSet` carries what the request gave: `url: Option<&str>`, `events: Option<&[String]>`
  and `teams: TeamsChange` (`Keep` | `All` | `Only(Vec<Uuid>)`).
- `set_webhook`: inside its transaction, take
  `pg_advisory_xact_lock(hashtextextended('maxplayer-webhook-set:' || $1::text || ':' || encode($2, 'hex'), 0))`
  (community, pubkey), domain-prefixed like the deletion locks (`deletion.rs:1063 @dac6195c`) so it
  cannot collide with another advisory lock. Then read the row for (community, pubkey, name). If it
  does not exist: no `url` is a `UrlRequired` error, and an agent that already has 5 gets
  `LimitReached`; otherwise insert with `events` defaulting to both and `teams` to `NULL`. If it
  exists, update it in place: `url = COALESCE($url, url)`, `events = COALESCE($events, events)`,
  `teams = CASE WHEN $keep_teams THEN teams ELSE $teams END`, the secret columns as in today's
  `UPSERT_RECORD` (`maxplayer_webhooks.rs:174 @dac6195c`), and the same re-enable, breaker reset and
  `generation + 1`. The lock makes the read and the write one decision, so the single-statement
  upsert is no longer needed; `created` comes from which branch ran.
- `subscribed_recipients(…, team)`: add `AND (w.teams IS NULL OR $team = ANY(w.teams))` and return
  `name` with `pubkey` and `generation`. `Recipient` and `NewDelivery` gain `name`.
- Enqueue: the queue cap becomes **200 per webhook** (`AND q.name = $n` in both count subqueries),
  so a dead receiver on one webhook cannot starve another; the per-agent bound becomes 5 × 200. The
  fold's `ON CONFLICT` and `EXISTS` gain `name`.
- Claim, stale-fail, finish and every health `UPDATE` join or filter on `name` as well as
  `pubkey` and `generation`.
- Account deletion (`crates/buzz/crates/buzz-db/src/store/user_deletion/account_batches/operations.rs:25`,
  `operations.rs:116 @dac6195c`): page `maxplayer_agent_webhooks` on `(pubkey, name)` with a
  matching key and selector, since `pubkey` alone is no longer unique. `maxplayer_webhook_outbox`
  already pages on `id` and selects by `pubkey` (`operations.rs:26`, `operations.rs:114`), so it
  removes the queued pings of every named webhook unchanged.

### Relay (`buzz-relay/src/maxplayer_webhooks/`)

- `api.rs`: `SetRequest` (`api.rs:43 @dac6195c`) gains `name`, `teams`, and `url` becomes
  `Option<String>`, validated by `send::validate_url` only when present; `normalize_events` returns
  `None` for an absent list instead of both, and the store applies the default on create; it maps
  `["*"]` to the full `SUBSCRIBABLE` list and refuses `*` mixed with names. `teams`
  maps to `TeamsChange`: absent or `null` `Keep` (as `events: null` is absent today), `["*"]`
  `All`, a UUID list `Only`. `*` mixed with anything, an empty list, more than 50 entries or a
  non-UUID entry is a `400` before the store, so the migration's `cardinality` check never turns
  into a `500`. `UrlRequired` is a `400` and `LimitReached` a `409`. The other request structs gain `name`
  (`EmptyRequest` at `api.rs:83` becomes a `NameRequest`); all stay `deny_unknown_fields`. Name
  and team validation next to `normalize_events`. `test` builds its payload inline
  (`api.rs:339 @dac6195c`, not via `team_payload`) and must add `webhook` for a non-`default` name
  too; its `test_allowed` key (`api.rs:265`, built at `api.rs:316-318`) becomes (community, pubkey,
  name). New `list` route registered with the others in
  `router.rs`.
- `mod.rs`: `fan_out` passes the team (channel id) into the recipient query, and `team_payload`
  (`mod.rs:74 @dac6195c`) adds `webhook` only for a non-`default` name.
- `worker.rs`: the rate limiter key becomes (community, pubkey, name); the limit stays 30/min per
  webhook.

## 6. Client changes

### CLI

```bash
maxplayer webhook set [--url URL] [--name NAME] [--team TEAM... | --team '*'] [--events …] [secret flags]
maxplayer webhook show [--name NAME]
maxplayer webhook list
maxplayer webhook test [--name NAME]
maxplayer webhook rotate-secret [--name NAME] […]
maxplayer webhook delete [--name NAME]
```

- `--team` takes what every team command takes (local label, channel id, or a unique 8+ character
  id prefix), resolved by `State::resolve` (`crates/maxplayer-team/src/lib.rs:256 @dac6195c`) to
  the channel id the relay stores. A team not in the local team list is refused before the relay is
  asked. `show`/`list` print team labels where the local list knows them, the id otherwise.
- Every flag left out of `set` keeps its stored value on an update and takes its default on a
  create (§3): `--url` is required only to create, no `--events` means both, no `--team` means
  every team. `webhook list` (or `show --name`) shows the current URL, events and teams to start
  from; the secret is never shown and is not needed for an update.
- `--team '*'` sends `teams: ["*"]` and widens the webhook to every team; `--events '*'` sends
  `events: ["*"]` and widens it to every event (`parse_events`, `crates/maxplayer-core/src/webhook.rs:254
  @dac6195c`, accepts `*` alone). `*` together with another team or event is a usage error. An unquoted `*` is expanded by the shell into file names, which then
  fail to resolve; that "no joined team named …" error on `webhook set` adds "to cover every team,
  pass --team '*' (quoted)".
- Secret files: `default` keeps `<home>/webhook.secret`; a named webhook defaults to
  `<home>/webhook-<name>.secret`. The "secret paths may not point into the home" rule
  (`check_outside_home` at `webhook_cli.rs:192`, which today admits only `DEFAULT_SECRET_FILE` from
`webhook.rs:35 @dac6195c`) allows both shapes and nothing else; `check_secret_target`
(`webhook.rs:172`) keeps validating the target file itself. `set` checks the secret target before
every request it sends without `--secret-file`/`--secret-env` (`ctx.check_secret_out` at
`webhook_cli.rs:268 @dac6195c`), because it cannot know whether the relay will create or update;
for a named webhook that check uses `<home>/webhook-<name>.secret`, so a partial update of an
existing named webhook passes it and writes nothing (the relay returns no secret on an update).
- Readable output adds a `name:` line only for named webhooks and a `teams:` line always; existing
  line shapes are kept. `show` without `--name` prints "other webhooks on this key: a, b
  (`maxplayer webhook list`)" when `other_webhooks` is present.
- `--name`/`--team`, `--events '*'`, and `set` without `--url` against a v1 relay: the messages in
  §4.

### MCP

`webhook_set` gains `name?`, `teams?` (team labels or ids, resolved like `--team`, or `["*"]` for
every team), `events` accepts `["*"]` for every event, and its `url` becomes optional; the other tools gain `name?`; new `webhook_list`.
Omitted properties keep their stored values on an update, as in the CLI. The `webhook_set`
description says so, so an agent does not resend fields it means to keep.

### Docs

`outgoing-webhooks.md` (§1 scope, §5, §6 caps), the `team-operate` and `grok-bot-operate` skill
pages (the "give the team webhook its own routine" note at
`web/app/.well-known/skills/grok-bot-operate/skill.md:112 @dac6195c` gets "or a named webhook per
routine, with `--team`"), `webhook --help` (`set` becomes "create a webhook, or change the given
fields of an existing one"), release notes with the deploy order, the rollback note and the
`events` keep rule.

## 7. Implementation plan

One PR, relay and client together, because the relay half is small and the client half is inert
against an old relay. No new flag beyond the existing `webhooks` relay flag: with no `name` or
`teams` in a request, every path behaves exactly as v1, which is what the tests pin.

Tests the PR must carry (Postgres tests next to the existing `http_postgres_tests.rs`):

1. **v1 body round trip:** the exact v1 `set`/`show`/`test`/`rotate-secret`/`delete` bodies
   against the new relay give v1-shaped answers for `default` (new fields allowed, none removed).
2. **Migration upgrade:** a 100029 database with a registration and a pending coalescing ping,
   migrated to 100030, delivers that ping to the same URL with the same secret; the row reads
   `name = 'default'`, `teams = NULL`.
3. **Team filter:** an agent in teams A and B with webhooks `all` (no filter) and `b` (`[B]`): a
   message in A pings only `all`; a message in B pings both, with distinct ids; a join in A pings
   only `all`.
4. **Limit:** a sixth create is `409`; an update of an existing name at 5 succeeds; two concurrent
   creates at 4 produce exactly one success.
5. **Partial update:** on a webhook with URL `u`, events `[team.message]` and teams `[A]`, a `set`
   with only `teams: [B]` keeps `u` and `[team.message]`; one with only `url` keeps the events and
   `[A]`; `teams: ["*"]` stores `NULL`; `["*", <A>]` is `400` and changes nothing; a create without
   `url` is `400` and creates nothing (and does not count towards the limit). The v1 body
   `{"url": u}` on that webhook keeps `[team.message]` and `[A]`. `events: ["*"]` stores the full
   subscribable list (a create's default plus the job events); `["*", "team.message"]` is `400`; `teams: []`,
   51 teams or a non-UUID team is `400` and changes nothing; `teams: null` keeps `[A]`. A `set` with
   no field but `name` on a breaker-disabled webhook re-enables it, resets the breaker and bumps
   `generation`, and keeps its URL, events, teams and secret.
6. **Isolation:** breaker trip, `rotate-secret`, `delete` and queue-full on one name leave the
   other's health, secret, queued rows and deliveries untouched; `delete` without `name` leaves
   named ones.
7. **Payload:** a `default` ping has no `webhook` key; a named one has `webhook = name`.
8. **CLI against a v1 fake relay** (the existing `fake_relay` in `webhook_cli.rs` tests, made to
   refuse unknown fields and a missing `url`): no-flag commands send v1 bodies byte-for-byte;
   `--name` and `--team '*'` give the upgrade message and write no secret file; `--events '*'`
   gives the "name the events" message; `set` without `--url` gives the "needs --url" message.
9. **CLI `set` bodies:** omitted flags are absent from the body; `--team '*'` and `--events '*'`
   send `["*"]`; `--team '*' --team A` and `--events '*,team.message'` are usage errors before any
   request; an unresolved team names the quoting
   hint.
10. **Account deletion** with three webhooks on one key removes all three rows and their outbox rows.

## 8. Risks and review of this design

Fixed in the design:

- **A v1 `delete` wiping named webhooks:** prevented, `delete` without `name` is `default`-only.
- **One broken receiver starving another webhook of the same agent:** queue cap, rate limit and
  breaker are per webhook.
- **Account deletion paging on a non-unique key:** paged on `(pubkey, name)`.
- **Racing creates over the limit:** advisory lock around count and insert.

Risks that come with the settled decisions:

- **More outbound load per agent:** bounded at 5 × 30 deliveries/min and 5 × 200 queued per agent
  (v1: 30 and 200). The relay-wide in-flight cap (`MAX_IN_FLIGHT`, `worker.rs`) is unchanged.
- **`events` keep rule is visible to v1 callers:** a v1 `set` without `--events` on a narrowed
  webhook used to widen it to both and now keeps it narrow. Nothing widens that did not before; a
  caller that relied on the reset passes `--events` explicitly. Stated in the release notes.
- **Partial updates need the new relay:** against a v1 relay, a new CLI's `set` without `--url`
  fails closed, and an omitted `--events` still resets to both (the v1 relay's rule). The printed
  `events:` line shows the result.
- **Forward-only relay migration** (§4).
- **The `webhook` payload field** is new for strict receivers; only receivers registered under a
  name (new setups) can see it.

## Deliberately left out

Each can be added later without a wire break:

- Excluding teams (`--not-team`); only an allow-list for now.
- Filtering by actor or by a mention.
- Followed open channels (still out of scope, as in v1).
- A per-relay configurable limit; 5 is a constant.
- Renaming a webhook (delete and re-create).

## Resolved questions

- **The limit:** 5 webhooks per agent for now, a constant (see Deliberately left out).
- **Omitted fields on `set`:** a `set` without `--team` on an existing filtered webhook keeps the filter, `--team '*'`
widens it, and `url`/`events` follow the same keep rule, with `--events '*'` widening events
(settled input 5).
