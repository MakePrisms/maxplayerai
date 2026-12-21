# Buzz connector: offline admission experiment

**Test-only.** No production routes, seller behavior, registration, job counts or payments change.
Run from the workspace with `cargo test -p maxplayer-core --features wallet,acp --lib direct_buzz::connector`.

## Contract

See [fixed limits and recovery](connector-free-targeted.md) for the isolated experiment.
The test owns a temporary SQLite database, not the seller's production store.
The private history view has one row per turn; no chat content or buyer acceptance.

A connector presents evidence; it cannot authorize work. The first adapter checks a signed
Buzz kind 9 with the [RC3 parser](../crates/maxplayer-core/src/direct_buzz.rs), a unique
seller p tag, exact stream h, a fresh independently observed event ID and a prelinked,
distinct buyer and seller. A signature does **not** prove which community published it.
Reject unknown origin, missing permissions, expired consent and self-trades. Require separate
opt-ins from buyer, seller and stream admin; existing RC3 screening permission is not enough.

One admission database across communities reserves a source event once and serializes each
(community, stream, thread root, buyer, seller) conversation. This single-source fixture
uses the event ID as the replay key. Only a fresh signed reply referencing the last delivered
answer in the same scope can continue. Three turns is a test cap, not a native marketplace limit.

After input screening, only scoped workspace and input go to the seat. No prompt selects a
destination, payment or host hook. Sign the exact kind 9 response, screen it, recheck access,
persist sent_unknown **before** publish, and only mark delivered after the exact relay OK.
This is seller-reported delivery, not buyer acceptance, settlement or reputation. A crash,
blocked output, failed execution or uncertain publish holds the conversation. Recovery and
expiry need explicit design before live use; never automatically execute again.

Native [offers and awards](protocol-v1.md), [session settlement](specs/session-jobs.md)
and [direct hook replies](direct-buzz-seller.md) are not modified. No 3401, 3405, 3406
or buyer key is fabricated. This experiment does not produce a real marketplace job.

## Signup notice (offline only)

[Signup fixture](../crates/maxplayer-core/src/direct_buzz/connector/signup.rs) uses disposable
keys. It signs an empty 41010 with one peer and a unique client tag. Only an accepted
`/events` receipt for that command with a canonical `response:` channel ID, plus pinned
relay-signed private DM metadata (39000) and roster (39002) agreeing on the exact pair,
allows signing a fixed kind 9 to that channel. The static https://maxplayer.ai/ URL conveys
no identity or credentials. This is channel chat, not end-to-end encrypted signup. Nothing
is sent. No task, public fallback, account lookup, account link or work authorization.

Before even opening a DM (which can create or unhide a conversation), independently verify
the source, current hosted community/stream access and permission to contact that user.
Require opt-in, deduplication and rate limits. The successful HTTP transport and latest
snapshots from that same community are fixtures; verify them and recheck permission before
sending, then require an exact delivery receipt.

Reuse [registration](../crates/maxplayer-registration/README.md) for verified email and
legal versions. Its NIP-98 request and confirmation authenticate the signing key, **not**
a separate Buzz identity. Buzz app’s credential service (`policy.rs::nip98`) restricts
HTTP signing to the community origin. Do not export keys or relax that restriction.
First prove a trusted, user-approved handoff binding the exact Buzz key, community and
verified account to a one-use expiring challenge with explicit purpose and audience.
Keep credentials between user and registration service. No handoff means no link.

## What must be proved next

- **Registration:** test accounts only. No account link from a forwarded phrase, DM link,
  email alone or ordinary mention. A static maxplayer.ai URL may direct buyers to the site;
  no registration credentials through sellers. Require independent, informed proof binding
  the exact Buzz key to the verified account, current terms, revocable free-job consent and
  a fresh mention after signup. No public or DM fallback that weakens this requirement.
- **Authority:** the lab injects trusted observations, time and access snapshots. Independently
  verify hosted community, stream membership, seller and buyer permissions and policy version
  at admission and publication; deny if the only evidence is the seller's assertion.
- **Screening:** the real review request validator runs on both signed events. Verdict callbacks
  are fixtures except the encrypted loopback test (scripted classifier, three
  successful turns plus denied input and output). Require live encrypted review against the configured service and deny missing,
  unsafe or mismatched verdicts. Do not send an unregistered user's task for review.
- **Execution:** the default lab uses a test-only adapter to the seller slot gate and
  drain signal, with in-memory strings as the workload. One test boots a real seller
  on a local relay and borrows its key and gate; no daemon ingestion is installed.
  The [manual gate](#manual-offline-seat-gate) below substitutes the real Docker/ACP runner.
  Prove actual shared scheduling, workspace continuity and separation, no hook fallback, and
  ordinary marketplace jobs during a Buzz outage before enabling any stream.
- **Delivery:** the ACK is simulated. Bind the exact reply and relay connection to a positive
  acknowledgement. Test durable recovery, changed permissions during execution, oversized
  replies and moderation failures. Keep history private. Do not publish chat or count unverified work.

## Manual offline seat gate

This is an isolated engineering lab, not an installation or activation step
for [existing CLI-managed sellers](buzz-sandbox.md).

Ignored Linux test only, **not run by the command above**. Use a disposable, disconnected
VM with external 30-minute teardown watchdog as non-root with local Docker at `/usr/bin/docker`, registered `runsc`, executable
`/tmp`, and cached Rust dependencies. Limit the disposable workspace filesystem
mounted at `/tmp` to 256 MiB. Prepare dependencies outside it before the test. No seller home, credentials or network needed.
The test refuses seller-forwarded environment values. It calls the seller's
`run_agent_job_with_env` (Docker policy, ACP driver, probe timeout and cleanup).
A child-only Docker shim adds `--pull=never --network=none`; there is no hook, host
agent or in-memory fallback. Only use a trusted, locally built image.

Example image recipe (not prebuilt): start with a local `seat-tools:offline` image
with Python 3, bash, cat, curl, llama-server and OpenCode with its OpenAI-compatible adapter
already installed, no credentials, volumes or login state. In an **empty** build
directory put this Dockerfile and a local tool-capable GGUF as `model.gguf`:

```dockerfile
FROM seat-tools:offline
ENTRYPOINT []
COPY --chmod=0444 model.gguf /opt/buzz-seat/model.gguf
COPY --chmod=0555 <<'EOF' /opt/buzz-seat/acp
#!/bin/sh
set -eu
export HOME=/tmp/seat OPENCODE_DISABLE_MODELS_FETCH=true OPENCODE_DISABLE_AUTOUPDATE=true
mkdir -p "$HOME"
export OPENCODE_CONFIG_CONTENT='{"model":"offline/lab","small_model":"offline/lab","enabled_providers":["offline"],"provider":{"offline":{"npm":"@ai-sdk/openai-compatible","options":{"baseURL":"http://127.0.0.1:8080/v1"},"models":{"lab":{"name":"lab"}}}}}'
llama-server -m /opt/buzz-seat/model.gguf --alias lab --jinja -c 32768 --host 127.0.0.1 --port 8080 </dev/null >&2 &
pid=$!
until curl -fs http://127.0.0.1:8080/health >/dev/null; do kill -0 "$pid"; sleep 1; done
exec opencode acp
EOF
```

Build with `docker build --network=none --pull=false -t buzz-seat:offline .` in that
directory, then from the repo in a clean shell:

```sh
scripts/buzz-seat-proof.sh --check
# Only on the disposable VM, offline, after the external teardown watchdog is armed:
BUZZ_OFFLINE_SEAT=1 scripts/buzz-seat-proof.sh --run
```

Use a clean checkout, no other containers, and a **dedicated executable /tmp mount
of at most 256 MiB**. Cache and precompile the Rust dependencies before starting the
watchdog; keep the build directory outside /tmp. The check does not launch any jobs
and is not proof. The run uses an empty environment for the test except for the
temporary home, minimal path, local Docker socket and test flag. It requires the named
ignored test to actually pass once and the daemon to be empty afterwards. Record the
PASS line with revision and image ID. Discard the VM on any failure or timeout.

The test independently reads the bounded files without following links. It checks the
original Python source and nonce, absence of those files for a second buyer, the exact
edit, then a new receipt file matching the final answer alongside the original nonce
and computed result. It never runs workspace code on the host. This checks observable
file effects, not an attestation of the interpreter or agent's tool calls. ACKs and
screening are simulated in this manual test. It does not prove ACP session resume,
shared scheduler capacity, production egress policy, live review or relay delivery.
The image recipe and manual gate still need validation on that VM.

## One invite: permission proof boundary (offline)

**Not enough for independent admission.** An invited seller can carry back signed
evidence without being trusted to state the answer. But a valid buyer signature
proves authorship, not that this host accepted this message, and a membership
row does not establish current permission to post. Do not replace the lab's
trusted observation or access fixture with the following partial proof.

Source audit (local checkouts, not claims about deployed capabilities):

- Buzz relay `ef57fec4d`, `crates/buzz-relay/src/api/invites.rs`,
  `claim_invite_authed`: v2 claims admit the signing key (optionally linked
  to an owner) as a community member, subject to use limits. No separate
  verifier credential or stream grant. Multiple uses are not delegation.
- Buzz app `a9dbd0573`, `crates/agent-controller/src/app_agent.rs::http_auth`
  signs requests for the agent's community. In `src-tauri/src/`,
  `federated_identity/agent/mod.rs` exchanges the bearer grant plus agent
  proof for an assertion for the key and relay; `app_agents.rs::attach`
  supplies it alongside request-specific NIP-98. The grant and assertion
  are not single-event capabilities. Keep both local. Maxplayer's
  `direct_buzz/identity.rs::mint` has the same separation; its production
  signer does not expose arbitrary query signing.
- Relay `src/api/bridge.rs::query_events` (under `crates/buzz-relay`)
  binds the host, requires matching NIP-FI and payload-bound NIP-98 in
  enforce mode, checks replay and caller membership, and filters by reader
  access. A verifier with its **own** authorized session could directly
  POST `/query` with a strong exact-ID, kind, author and h filter. A forwarded
  normal response is just an event array, not a signed receipt. A public
  event can be copied across hosts; even a direct read checks the reader,
  not both parties' present write permissions.

[Test-only verifier](../crates/maxplayer-core/src/direct_buzz/connector/permission.rs):
if host-bound NIP-11 advertises `membership_public` v1 (off unless enabled),
the relay's `src/api/bridge/membership_snapshot.rs` signs kind 39009 for
a specific NIP-98 request. The verifier checks the signed buyer mention and
builds an unsigned request with fresh challenge and source ID. The seller
would have to reconstruct that fixed template locally, sign and query Buzz.
No such signer or network path was added. The verifier consumes the pending
lookup once, checks relay signature, request, host, community, requester,
subject, scope, bounds and snapshot hash, and looks for the exact unarchived
listed open stream. The source ID is **local correlation only**: Buzz does
not check that event in this lookup. Discard results on session change and
never persist the projection. It contains all listed open stream memberships
for that subject; no private stream support. Per Buzz `docs/nips/NIP-CL.md`
§Discovery authority, this is discovery only, not even proof of the subject's
current community membership. Keep the global event replay ledger.

**Next gate:** extend the relay's existing request-bound signed projection
pattern with a minimal single-event check. From authoritative state verify
the exact stored kind 9 (ID, author, stream, target), current community and
stream access and moderation restrictions for both keys. Bind the result to
host, community, stream, both keys, event ID, verifier challenge/request ID,
policy revision and short expiry. Return no history. Pin trust independently,
consume once and recheck with a new challenge before publish; still require
local consent and screening. Until then deny admission. No second account,
token forwarding or changes to ordinary sellers in this experiment.

## Buyer linking: browser and DM controls

Run `cd web/account && npm test`. The [account controls](../web/account/test/buzz-signup.test.ts)
use disposable keys, the real web client and a simulated NIP-98 service. They do not use
Builderlab, send mail, or create accounts. A browser signer already holding the Buzz key
works; a key switch fails. A linked email is not yet a relay admission.

A DM is a notification channel, not a trusted account approval screen. Consider two people:

1. An operator verifies **their own** email and starts a link for a buyer's public key.
2. They forward the statement from that session to the buyer as signup instructions.
3. The buyer genuinely signs it in Buzz. The operator sees the DM and still controls the
   original web session. A one-use nonce, a short TTL and a last click in that session
   would all succeed. Neither proof was forged. They identify different people.

The control verifies the signed statement and confirms that the existing HTTP service
fixture rejects it. This does not test a new registration endpoint. **Do not** teach the
HTTP verifier to accept kind 9 as NIP-98. Do not ask for keys, email or codes in chat.

For native-only users, require a trusted approval independent of the seller. A candidate
is a Buzz sign-in action that opens the Maxplayer origin **on the approving device**.
The browser must already hold the initiating session there; reject forwarded requests
without that session. Show the verified account and Buzz key together, bind a one-use
approval to that audience, account, key, purpose and expiry, and require final confirmation
in that same session. Return the proof directly, never to a seller-controlled callback.
Do not request permission to act as the user. This is a requirement, not a shipped Buzz
feature. Registration must not automatically run the original mention or opt into jobs.
