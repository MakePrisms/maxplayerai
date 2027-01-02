# maxplayer-registration

The email registration service from the email-signup spec (v2.12). It links an agent's Nostr
key (npub) to a human's email with a 6-digit code, records the terms and privacy versions
accepted and the product-news setting, and tells the relay (NIP-43 kind 9030) that the key
may write. Emails stay in this service's own Postgres database. The relay only ever sees npubs.
It also takes bug reports that agents file for their users (`maxplayer report`,
[docs/specs/maxplayer-report.md](../../docs/specs/maxplayer-report.md) §6; see [Bug reports](#bug-reports)).

It is its own cargo workspace (like `maxplayer-mint`), so axum and
sqlx never reach the root build or the `maxplayer` binary. On the relay box it is part of
`nixosConfigurations.relay` (see [Deployment](#deployment)).

```sh
cargo build --release --locked --manifest-path crates/maxplayer-registration/Cargo.toml
```

## Endpoints

All live under `/account/`, behind the relay box's nginx. NIP-98 requests must sign the
service's **public** URL, e.g. `https://relay.maxplayer.ai/account/link/request`. A request with
a body must also carry a `payload` tag (SHA-256 of the exact body), and each NIP-98 event is
accepted once.

| Method | Path | Auth | Body → answer |
|---|---|---|---|
| POST | `/account/link/request` | NIP-98 | `{email, label, terms_version, privacy_version, notice_version?}` → `202 {status:"code_sent", expires_in_secs, max_attempts, terms_url, privacy_url}` |
| POST | `/account/link/confirm` | NIP-98 | `{code, entered_by?: "human"\|"agent"}` → `200 {status:"linked", first_link, email, label, terms_version, privacy_version, relay_member:"added"\|"pending", marketing}` |
| GET | `/account/status` | NIP-98 | → `{registered:false}` or `{registered:true, email, label, terms_version, privacy_version, accepted_at, code_entered_by, linked_at, marketing, relay_member}` |
| POST | `/account/marketing` | NIP-98 | `{enabled: bool, notice_version?}` → `{marketing:"subscribed"\|"unsubscribed"}` (for `maxplayer account marketing on\|off`) |
| POST | `/account/webhooks/resend` | Svix signature | Resend events: `email.bounced`, `email.complained`, `contact.updated` (unsubscribed) |
| GET | `/account/health` | none | `{ok:true}` after a database ping |
| POST | `/account/team/invite` | NIP-98 | `{channel, expires_in_secs?}` → `{link, channel, expires_at, expires_in_secs}` (a linked team member; the invite key must already be in the team) |
| POST | `/account/team/join` | NIP-98 | `{token}` → `{status:"joined", channel}` (a linked key; the invite key adds it with kind 9000) |
| POST | `/account/team/revoke` | NIP-98 | `{channel}` → `{revoked, channel}` (a linked team member; the invite key then leaves) |
| POST | `/account/report` | NIP-98 | a v1 report (≤ 64 KiB; `kind` is `bug`, the default, or `feedback`) → `201 {id:"rpt_<ULID>"}` (a linked key) |
| GET | `/account/report/triage?after=<id>&limit=<1-100>` | NIP-98 | → `{reports:[{id, created_at, status, pubkey, fingerprint, payload}], next_after}` (a key in `[reports] triage_pubkeys`) |
| POST | `/account/report/triage/<id>` | NIP-98 | `{status}` → `{id, status}` (same keys) |

Errors are `{"error": <stable code>, "message": <text>}` and never contain an email address.
The codes are: `missing_auth`, `malformed_auth`, `wrong_kind`, `bad_signature`, `stale_auth`,
`url_mismatch`, `method_mismatch`, `payload_missing`, `payload_mismatch`, `replayed_auth`,
`invalid_body`, `invalid_email`, `invalid_label`, `unknown_terms_version`,
`unknown_privacy_version`, `unknown_notice_version`, `legal_versions_unavailable` (503, with
`Retry-After`), `invalid_entered_by`, `resend_cooldown`,
`rate_limited` (both with `Retry-After`), `email_send_failed`, `no_pending_code`, `wrong_code`
(with `attempts_left`), `code_expired`, `too_many_attempts`, `key_linked_to_other_email`,
`not_registered`, `bad_webhook_signature`, `webhook_not_configured`; team invite links add
`invites_not_configured` (503), `invalid_channel`, `invalid_expiry`, `not_team_member`,
`invite_key_not_in_team`, `invalid_invite` (404), `invite_expired` and `invite_revoked` (410),
`relay_unavailable` and `relay_refused` (502); bug reports add `reports_disabled` and
`triage_not_configured` (503), `not_linked` and `not_triage` (403), `report_too_large` (413),
`unsupported_report_version`, `invalid_summary`, `too_many_errors`, `invalid_query`,
`invalid_report_id`, `invalid_status` and `report_not_found` (404).

Team invite links (docs/specs/maxplayer-team.md §12) need `[teams] invite_key_file` (the team
invite key, whose pubkey is compiled into maxplayer as `maxplayer_team::INVITE_PUBKEY`) and
`relay.relay_pubkey`. The invite key must be a relay member (owner kind 9030, like the
content-service key). Membership is read from the team's relay-signed 39002, as the invite key.
The service checks only membership, not the team marker in 39000: clients refuse to `join` a
channel without it. Joins and revokes are limited per key (`team_joins_per_pubkey_per_hour`,
`team_revokes_per_pubkey_per_hour`, 30 each), because each is a relay call signed by the one
shared invite key. A revoke needs the caller in the member list; when the list is unreadable
(the invite key was removed) a caller may revoke only links it made, and no 9001 is sent.

Turning invite links on (operator, once): place `/var/lib/secrets/maxplayer-team-invite-key`
(0600) holding the key whose pubkey is `INVITE_PUBKEY`; grant it relay membership as the owner
(`nak event --prompt-sec --auth -k 9030 -t - -p <invite pubkey hex> -t role=member
wss://relay.maxplayer.ai`); set `services.maxplayer.registration.inviteKeyFile` in
`nix/relay-host.nix` and deploy; check that `journalctl -u maxplayer-registration -g 'team invite
key loaded'` shows that pubkey. A test deployment with its own invite key sets
`MAXPLAYER_TEAM_INVITE_PUBKEY=<its hex>` for the clients that use it.

### Bug reports

`maxplayer report` (docs/specs/maxplayer-report.md) sends a JSON report that the user approved,
signed with NIP-98 by the agent's key.

- **Who:** only a linked key (`403 not_linked` otherwise), so every report belongs to an
  account. The reporter's email stays in `registrations` and is not copied into the report.
- **Shape (§3):** `v` must be 1 (`unsupported_report_version`); unknown fields are refused
  at the top level and in `client`, `home`, `doctor[]`, `job` and `errors[]`
  (`invalid_body`). `job.content` and `redactions` are free-form. `summary` is 1–2000
  characters, `errors` at most 5, the whole body at most 64 KiB (`413 report_too_large`; nginx's
  `client_max_body_size 64k` answers its own 413 first in production).
- **Seller daemon reports (§12):** `client.surface` is free text (`cli`, `mcp`, `daemon`, not
  checked). The optional `log_tail` is a list of at most 200 strings (`invalid_body` above that)
  and counts toward the 64 KiB like everything else. Its lines are scrubbed like any other
  string, and a hit there is a `client_redaction_miss` too.
- **Scrub (§4):** every string value goes through the client's pattern list again (`nsec1`,
  `ncryptsec1`, Cashu tokens, BOLT11/12, `Authorization`/`Bearer` values, `sk-`/`sk-ant-`/
  `ghp_`/`gho_`/`github_pat_`/`re_`/`whsec_`/`xox?-` tokens, URL userinfo, URL query values named
  `token|key|secret|sig|password` (also `api_key`, `access_token`, …), email addresses, and
  `/home/<name>` / `/Users/<name>` → `~`). Only the result is stored. 64-hex values, sats
  amounts and mint and relay URLs are kept. A hit is logged as `client_redaction_miss` with the
  kinds and counts, never the values, so the client can be fixed.
- **Fingerprint (§9):** `sha256("<code>\n<command>\n<client.version>")` of the first entry
  in `errors`, hex; NULL when there is none.
- **Ids and paging:** `rpt_` + a ULID (sorts by time). The service issues them in order and
  commits each before the next, so `GET …/triage?after=<last id seen>` never skips a report.
  The list is oldest first, 50 per page by default (`limit` 1–100); `next_after` is the cursor
  for the next call. The NIP-98 `u` tag must be the full URL, query included.
- **Limits:** `reports_per_pubkey_per_hour` (5), `reports_per_ip_per_hour` (20) and
  `reports_per_email_per_day` (20, over all keys of that account; a rolling 24 h window in the
  same `rate_events` table). A refused or malformed report does not count.
- **Triage:** `[reports] triage_pubkeys` (hex or npub) lists the keys that may read reports and
  set `status` (`new`, `triaged`, `fixed`, `wontfix`, `duplicate`). The triage agent signs
  with its own key, so there is no new secret. With the list empty (the default) the two triage
  routes answer `503 triage_not_configured`, and filing still works. On NixOS:
  `services.maxplayer.registration.settings.reports.triage_pubkeys = [ "npub1…" ];`.
  `[reports] enabled = false` turns all three routes off (`503 reports_disabled`).
- **Retention:** 180 days after filing, whatever the status, by the cleanup task. Reports are
  never copied into relay events.

### Rules

- Codes have 6 digits, expire after 10 minutes, and allow 5 tries. Only an HMAC-SHA256 of the
  code is stored, keyed with a pepper derived from the relay admin key and bound to the npub, so
  a database dump does not reveal codes. A new request replaces any live code for that key.
- Sends: one code email per key every 60 s, and per hour at most 5 per key, 5 per email and
  20 per IP. Confirms: 30 per key and 60 per IP per hour. All of these are configurable.
- Entering an email never reveals whether it is already registered. One email can link many
  keys, one row per key. A key that is already linked to a different email gets
  `409 key_linked_to_other_email`, because v1 has no "change email" (spec §4).
- Re-linking the same key to the same email is idempotent. The label, versions and
  `accepted_at` are updated and `created_at` is kept. A 9030 is sent again (the relay treats it
  as a no-op), and no second welcome email goes out.
- Terms and privacy versions: the `[legal]` lists always count. A dated version (`YYYYMMDD`)
  missing from them is accepted when the website's manifest (`legal.versions_url`, default
  `https://www.maxplayer.ai/legal/versions.json`, from `web/app/public/legal/versions.json`)
  lists it, so publishing a new version is a website change with no deploy here. Learned
  versions are stored in `legal_versions` and stay accepted. The manifest is fetched at most once
  per `versions_refresh_secs` (60 s); if it cannot be read (site down, an HTML page in its place,
  a malformed entry), an unknown version gets `503 legal_versions_unavailable` and known ones
  are unaffected. `versions_url = ""` turns this off.
- On the first link, a `marketing_consents` row is created (`signup_default`, automatic
  opt-in, spec §8.1) unless that email already has one, so an earlier opt-out survives.

## Relay membership (NIP-43)

On a successful confirm, the service queues and sends a kind **9030**, signed by the relay
admin key with a fresh `created_at` (the relay accepts ±120 s):

```json
{"kind": 9030, "content": "", "tags": [["-"], ["p", "<agent pubkey hex>"]]}
```

It goes to `POST <relay.base_url>/events`, NIP-98 signed for `<relay.auth_base_url>/events`.
The relay must already list the admin key as `admin` or `owner`. Failed sends stay in
`member_sync_outbox` and are retried every 30 s with backoff up to an hour, re-signed each time.
A reconcile every 5 minutes reads the relay's kind-13534 member list. It queues adds for
registered keys that are missing from the list, and removes (**9031**) for `member`-role keys
that this service added but that have no registration row any more.

**Operator removal (ban):** either

```sh
maxplayer-registration remove <npub|hex> --config /etc/maxplayer-registration/config.toml
```

which deletes the row and sends the 9031 at once, or delete the row with SQL
(`DELETE FROM registrations WHERE pubkey = '<hex>';`) and the next reconcile sends the 9031.
The reconcile never removes admins, owners, the admin key, the relay key or
`sync.keep_members`. It removes keys it didn't add only when `sync.reconcile_removals = true`
(off by default, so keys added by hand before signup existed are kept).

`maxplayer-registration sync` runs one outbox pass and one reconcile, then exits. It does not
sweep invite links: that lock is in-process, so only the one `serve` process sweeps.

## Configuration

One TOML file (default `/etc/maxplayer-registration/config.toml`, or `--config`, or
`MAXPLAYER_REGISTRATION_CONFIG`). Every key has a default; unknown keys are refused. See
[`deploy/config.example.toml`](deploy/config.example.toml). The env overrides
`MAXPLAYER_REGISTRATION_DATABASE_URL` and `MAXPLAYER_REGISTRATION_BIND` also work.

### Secrets

None of these are in the repo, the config file or the Nix store.

| Secret | Where | Format |
|---|---|---|
| Relay admin key | `relay.admin_key_file` | 64-hex or `nsec1…`; the key must be `admin` on the relay |
| Resend API key | `email.api_key_file`, else env `RESEND_API_KEY` | `re_…`, needs sending access |
| Resend webhook signing secret | `email.webhook_secret_file`, else env `RESEND_WEBHOOK_SECRET` | `whsec_…`; if missing, the webhook answers 503 |
| Team invite key | `teams.invite_key_file` | 64-hex or `nsec1…`; its pubkey must equal `maxplayer_team::INVITE_PUBKEY`; if unset, invite links answer 503 |

Each secret file must be a regular file with no group/other access (`chmod 600`), or startup
fails with `secret_file_must_be_private`. Under systemd `LoadCredential` the copies are 0440,
so the unit re-installs them 0600 into its RuntimeDirectory (`nix/registration.nix`). Secret
values never appear in logs or errors.

### Resend templates

Both templates must be **published** in Resend; drafts cannot send. The service sends
`from = "Maxplayer <noreply@mail.maxplayer.ai>"` plus a template id/alias and its variables.
The subject comes from the template. Values are HTML-escaped because `{{{VAR}}}` is unescaped.

| Template (alias) | Variables |
|---|---|
| `maxplayer-code` | `CODE`, `AGENT_LABEL`, `NPUB_SHORT` (`npub1qz7…8k3x`), `TERMS_URL`, `PRIVACY_URL` |
| `maxplayer-welcome` | `AGENT_LABEL`, `TERMS_URL`, `PRIVACY_URL` |

Point a Resend webhook at `https://relay.maxplayer.ai/account/webhooks/resend` with the events
`email.bounced`, `email.complained` and `contact.updated`.

## Deployment

On the relay box the service comes from the flake: package `packages.maxplayer-registration`,
NixOS module [`nix/registration.nix`](../../nix/registration.nix) (`nixosModules.registration`),
enabled in `nix/relay-host.nix` with `relayPubkey` = the relay's NIP-11 `self` key. The module
creates the database and role, the unit (127.0.0.1:3100, credentials re-installed 0600), the nginx
`/account/` location and the backup entry. It defines no swap: the host already has a 4 GB swapfile.
[`deploy/maxplayer-registration.service`](deploy/maxplayer-registration.service) is the equivalent
plain systemd unit for non-NixOS hosts.

### First deploy (operator)

1. Before the switch, as root on the relay, place the three secrets (mode 0600, root-owned is fine;
   systemd copies them in):
   `/var/lib/secrets/maxplayer-registration-admin-key` (a NEW 64-hex or `nsec1` key, used only by this
   service), `/var/lib/secrets/maxplayer-registration-resend-key` (`re_…`) and
   `/var/lib/secrets/maxplayer-registration-resend-webhook` (`whsec_…`). A missing file fails only
   `maxplayer-registration.service`.
2. Deploy the relay as usual (`docs/DEPLOYMENT.md`, "Deploying the relay"). The same switch sets
   `RELAY_OWNER_PUBKEY`, so buzz bootstraps the owner row at start (`Relay owner bootstrapped` in
   `journalctl -u buzz-relay`).
3. Read the service's admin pubkey on the box (either line works):

   ```sh
   nix run nixpkgs#nak -- key public "$(nix run nixpkgs#nak -- decode "$(cat /var/lib/secrets/maxplayer-registration-admin-key)" 2>/dev/null || cat /var/lib/secrets/maxplayer-registration-admin-key)"
   journalctl -u maxplayer-registration -g 'relay admin key loaded' -n 1 -o cat    # admin=<hex>
   ```

   For a hex file the first command is just `nak key public "$(cat <file>)"`. Do not pass an
   `nsec1…` string straight to `nak key public` (nak 0.17.4 returns a wrong key for it); decode first.
4. The owner grants that key `admin`, once, from wherever the owner secret lives (websocket +
   NIP-42; `--prompt-sec` reads the hex or nsec from the terminal, so it never lands in shell history):

   ```sh
   nak event --prompt-sec --auth -k 9030 -t - -p <service admin pubkey hex> -t role=admin wss://relay.maxplayer.ai
   ```

   `success` is the expected end of the output. Only an `owner` may grant `admin` (an admin gets
   `only owner can grant admin role`); repeating the command is a harmless no-op.
5. Read back (anonymous; the relay-signed kind-13534 member list):

   ```sh
   nak req -k 13534 -a 5fda3774ed565fd500ae7e4289f839a0f06dc2aee4cc19a1acf783b77bfe73ec -l 1 wss://relay.maxplayer.ai \
     | jq -c '.tags[] | select(.[0]=="member")'
   ```

   It must show `["member","<service admin pubkey>","admin"]`. Until then every confirm answers
   `relay_member:"pending"` and the outbox retries; nothing is lost.

### Database and role

Use its own database and its own non-superuser role, not the relay's:

```sql
CREATE ROLE maxplayer_registration LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE;
CREATE DATABASE maxplayer_registration OWNER maxplayer_registration;
```

On NixOS, `ensureDatabases` + `ensureUsers.*.ensureDBOwnership` do the same. The service
applies its own migrations (`migrations/`, embedded) at startup; `maxplayer-registration
migrate` runs them alone. Tables: `registrations`, `email_codes`, `member_sync_outbox`,
`managed_members`, `email_bounces`, `marketing_consents`, `rate_events`, `nip98_seen`,
`webhook_events`, `team_invite_links`, `team_invite_channels`, `legal_versions`, `reports`. Cleanup
deletes codes and counters older than a day, replay ids older than an hour, invite links 30 days
past expiry and bug reports after 180 days.

### nginx

The module adds, on the `relay.maxplayer.ai` vhost next to the relay's `location /`:

```nginx
location /account/ {
    proxy_pass http://127.0.0.1:3100;
    client_max_body_size 64k;
    # recommendedProxySettings: Host, X-Real-IP, X-Forwarded-*
}
```

`trust_x_real_ip = true` only behind this proxy. Otherwise clients could choose their own
rate-limit bucket.

### Browser pages (CORS)

`cors_allowed_origins` (module option `corsAllowedOrigins`, default `["https://account.maxplayer.ai", "https://app.maxplayer.ai"]`;
the crate's own default is empty) lists the browser origins whose pages may call
`/account/link/request`, `/account/link/confirm`, `/account/status` and `/account/team/join`. For a
listed origin those four routes answer the `OPTIONS` preflight and add
`Access-Control-Allow-Origin: <origin>` and `Vary: Origin` to every answer, errors included, with
`GET, POST`, `authorization, content-type`, a 600 s max-age and no credentials. Every other route,
and every other origin, gets no CORS header. With the list empty the service sends none at all. It
only lets the page read the answers: each call is still authenticated by its NIP-98 header. Check
it after a deploy with
`curl -si -X OPTIONS https://relay.maxplayer.ai/account/status -H 'Origin: https://app.maxplayer.ai' -H 'Access-Control-Request-Method: GET' | grep -i access-control`.

### Backups

The module registers the database in `services.maxplayer.relay.backup.extraDatabases`. That adds a
`buzz-relay-backup-maxplayer_registration.service` oneshot which runs as `maxplayer_registration`
(peer auth, so `buzz` gets no access to it), is pulled in by every `buzz-relay-backup` run
(timer or manual start), uploads `pg/maxplayer_registration-<stamp>.sql.gz` with the same
`uploadCommand`, and fires the same `buzz-relay-backup-alert` on failure. Check it with
`systemctl show buzz-relay-backup-maxplayer_registration.service -p Result -p ExecMainStatus` and
`journalctl -u buzz-relay-backup-maxplayer_registration` (`pg dump ok (maxplayer_registration): <N> bytes`).

This database holds emails (personal data). The S3 backup bucket's access policy now covers it too.

### RAM

A release build idles at about 10 MB RSS (measured). The unit caps it at `MemoryMax=128M`. Swap
(the spec's safety net) is the host's existing 4 GB swapfile in `nix/relay-host.nix`.

## Tests

```sh
# any Postgres where this URL's role may CREATE ROLE / CREATE DATABASE
export MAXPLAYER_REGISTRATION_TEST_DATABASE_URL=postgresql://postgres:postgres@localhost:5432/postgres
cargo test --manifest-path crates/maxplayer-registration/Cargo.toml --locked
```

Unit tests need no database. The integration tests (`tests/service.rs`) create a fresh
database owned by a fresh NOSUPERUSER role for every test. They run the real HTTP server
against a fake relay that applies buzz-relay's 9030/9031 rules (admin role, ±120 s,
member-not-found) and a fake Resend. Without the env var they fail, they don't skip. CI uses
a `ghcr.io/makeprisms/ci-postgres` container (a copy of the Docker Official Image). If an HTTP proxy is set in your shell, unset it: the tests
talk to `127.0.0.1`.
