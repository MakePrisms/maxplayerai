# Webhook custom header

**Status:** built, not deployed. Design acked by Josip on 16 Dec 2026, with the header allowed on
both presets. Extends [outgoing-webhooks.md](outgoing-webhooks.md) (v1) and sits
beside [webhook-presets.md](webhook-presets.md).

**Why:** a `generic` webhook authenticates only with `X-Maxplayer-Signature` (HMAC). Many wake
endpoints instead want a credential in a header of their own, most often `Authorization: Bearer
<key>`, and refuse anything without it. Until now such a user had to keep a box running `maxplayer
team watch --notify <script>` just to add that header. With this change the relay adds it itself.

## 1. Model

A registration of either preset may hold **one** extra request header, `name: value`:

- The **name** is stored in plain text and shown by `show` (`header_name`).
- The **value** is a credential: NIP-44 sealed to the relay key (`header_value_enc`, like
  `secret_enc`), never returned, shown or logged, and marked sensitive on the outgoing request.
- It is sent on every delivery and on `webhook test`, **in addition to** what the preset sends
  (`generic`: `X-Maxplayer-Signature`, which a receiver can check too or ignore; `claude-routine`:
  the task token and the Anthropic headers). The body is unchanged.

## 2. Wire (relay API)

All additive; every request body stays `deny_unknown_fields`.

| Route | Change |
|---|---|
| `set` | new optional `header_name` + `header_value` (both or neither) and `clear_header: true`; response adds `header_name` (string or null) and `header_changed` |
| `show` | adds `header_name` (string or null). Never the value |
| `test`, `rotate-secret`, `delete` | unchanged (`test` sends the header; `delete` removes it with the row) |

`set` rules:

- Header fields absent: the stored header is kept.
- `header_name` + `header_value`: replace the stored header. Only one of them: `400`.
- `clear_header: true`: drop the stored header. With `header_name`/`header_value` too: `400`.
- **URL or preset change:** a `set` whose `url` or preset differs from the stored one, on a
  registration that holds a header, must give the header again or `clear_header: true`. Otherwise `400` ("this webhook sends a
  header to its URL; give it again for the new URL or clear it"), nothing written. The value is a
  credential for the old endpoint and must not follow a typo or a different receiver silently, and a
  stored name may be reserved under the new preset. The check runs under the row lock of the write,
  so it holds under concurrent sets.
- `header_name`: 1-64 characters of the HTTP token set (`A-Z a-z 0-9 ! # $ % & ' * + - . ^ _ `` ` `` | ~`).
  Refused (case-insensitive), since the relay sets them or they change how the request is framed:
  `Host`, `Content-Type`, `Content-Length`, `Content-Encoding`, `Transfer-Encoding`, `Connection`,
  `Keep-Alive`, `Upgrade`, `TE`, `Trailer`, `Expect`, `User-Agent`, any `Proxy-*` and any
  `X-Maxplayer-*` (so a receiver can trust `X-Maxplayer-Signature`). `claude-routine` also refuses
  `Authorization` and any `anthropic-*`: those carry the task token and the API version it sends.
- `header_value`: 1-4096 bytes of printable ASCII (space and tab allowed inside, not at either
  end). The error never contains the value.

The relay checks the stored name again (against the registration's preset) on every send. A header that fails that check, or a value
that no longer opens, makes the delivery fail as unreadable ("set the webhook again"); the request is
never sent without it.

## 3. CLI and MCP

```bash
maxplayer webhook set --url https://… --header-file <path>     # file holds one line: "Name: value"
maxplayer webhook set --url https://… --header-env <VAR>       # the variable holds "Name: value"
maxplayer webhook set --url https://… --no-header              # drop the stored header
maxplayer webhook show                                         # header: Authorization (value stored sealed; never shown)
```

- The line is split at the first `:`; the name is what is before it, the value is the rest with
  leading and trailing spaces trimmed (`Authorization: Bearer abc` → `Authorization`, `Bearer abc`).
  One trailing newline in a file is ignored, as for secrets.
- No `--header VALUE` (refused like `--secret`: it would stay in shell history and process lists).
  `--header-file` follows the secret path rule (nothing inside the home except
  `<home>/webhook.secret`, so in practice outside the home); `--header-env` takes
  `MAXPLAYER_WEBHOOK_HEADER` (reserved in the home config layer like `MAXPLAYER_WEBHOOK_SECRET`) or a
  name outside `MAXPLAYER_*`.
- `--no-header` is refused with `--header-file` or `--header-env`. All three work with either preset.
- MCP `webhook_set` gains `header_file?` (absolute path, same rules) and `clear_header?`; results
  never hold the value.

## 4. Compatibility

| Pair | Result |
|---|---|
| v1 / presets CLI → new relay | Never sends header fields: reads and writes as before, except a URL change on a registration that a newer client gave a header, which is the `400` above (upgrade, or delete and set again). |
| New CLI → older relay, no header flags | Body identical to before. |
| New CLI → older relay, header flags | `400 invalid request JSON: unknown field "header_name"`; nothing written. |
| Existing registrations | Migration adds the columns as NULL: no header, unchanged. |

## 5. Relay changes

- Migration **100033** (`maxplayer_webhook_header`; 100032 is the channel attachment-types-set flag): `header_name TEXT`, `header_value_enc TEXT`,
  and `CHECK ((header_name IS NULL) = (header_value_enc IS NULL))`. Forward-only like 100031; manual rollback: drop the two columns, the check
  and the migration record. [webhooks-named-and-team-filter.md](webhooks-named-and-team-filter.md)
  (not built) moves to 100034.
- Store: `HeaderSet::{Keep, Replace, Clear}`, `set_webhook_with_header` (locks the row, applies the
  URL/preset guard, then writes; the upsert repeats the guard in its `ON CONFLICT … WHERE` for a row
  created meanwhile), returning `SetOutcome::{Written, TokenRequired, HeaderRequired}`;
  `WebhookRecord` and `ClaimedDelivery` carry `header_name` / `header_value_enc`.
- Relay: `custom_header.rs` (name and value rules per preset), `send::Auth::{Signature, RoutineToken}`
  each with an optional header, `set` / `show` / `test` and both `worker` delivery paths as above.
