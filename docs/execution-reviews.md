# Execution-safety reviews

Shipped in maxplayer 0.6.0 (#1022, from proposal #1021, integrated with the private-jobs flow
#1033): the review worker, TypeSafe adapter, signed client gates, operator recovery, and local
integration tests. Installing or upgrading a client does **not** deploy a reviewer; the relay
operator runs and upgrades the worker separately, and a released binary is not proof that a
given relay's reviewer is live. No paid classifier evaluation or default-threshold calibration
has been performed.

## What runs where

- Buyer/seller clients request `REVIEW_REQUEST` (3409), verify `REVIEW` (3408), and
  apply their own unsafe-probability threshold. A skip affects only that client.
- The relay owner runs `maxplayer reviewer serve reviewer.json`. The worker fetches
  signed public subjects from that configured relay (or validates signed encrypted
  private input bundles), fetches Git deliveries from its HTTPS Git endpoint, calls
  TypeSafe, persists a signed terminal result, and publishes it in the same privacy lane.
- The worker uses the provider's existing HTTP API, not custom model inference.
  API contract: <https://docs.typesafe.ai/introduction/quickstart>.
- Clients never receive provider credentials. Review signatures do not replace
  Git verification, claim/award eligibility, payment signatures, budgets, or pay-once.

## Code organization

- `maxplayer-core/src/review.rs`: shared review contract and buyer/seller checks.
- `maxplayer-core/src/review/state.rs`: local client status and retry state.
- `maxplayer-core/src/reviewer.rs`: operator worker, TypeSafe calls, input collection, and persistent caching.
- `maxplayer review status/retry`: client recovery; `maxplayer reviewer serve`: operator service.

## Client settings

Fresh buyer and seller homes enable offer/delivery reviews and include the public
reviewer key for `wss://relay.maxplayer.ai`; no manual review configuration is
needed for that relay. This is a public trust anchor, not a secret or a TypeSafe
API credential. Defaults are written on first CLI/home initialization, not by the
npm installer itself. Existing files that omit review settings inherit defaults.
Explicit reviewer maps (including an empty map), keys, skips, thresholds, and
disabled checks are preserved; upgrading does not rewrite them. Other relays
still require their own trusted reviewer entry and do not inherit this identity.

The built-in review settings use the same identity as the private-content service:

```toml
[review]
seller_offer = true
buyer_delivery = true
skip_buyer_pubkeys = []
skip_seller_pubkeys = []
reject_at_or_above_ppm = 500000
timeout_seconds = 300

[review.reviewers]
"wss://relay.maxplayer.ai" = "31b18b42bcef9842c10e518834d32da2a0f8f6f8f3758124e25cc392ada1fe5c"
```

`500000` means unsafe probability >= 0.50 blocks. This remains **uncalibrated**, not
an evidence-backed shipping threshold. No reviewer key is learned from a response.
Without a configured key, default-enabled reviews stop new claims/acceptances with
an explicit error. Distribute keys and deploy the reviewer before enabling clients.
Changing configuration still requires restarting the client/daemon.

### Delivery malware scanning (experimental, off by default)

This draft is for isolated testing, **not production enrollment**. Both switches
default to false; upgrading or adding a socket does not opt anyone in.

- Buyer `config.toml`, under `[review]`: `require_delivery_malware = false`.
  Setting it to true shares delivery evidence and access to the files with the
  trusted reviewer even when `buyer_delivery` is off or the seller is on a skip
  list. Those skips still suppress TypeSafe. Unsupported archives can hold
  settlement. Review this disclosure before opting in.
- Reviewer JSON, alongside the existing fields:
  `"delivery_malware": {"enabled": false, "socket": "/run/clamav/clamd.sock", "generation_file": "/run/clamav/loaded.json"}`.
  Ordinary execution-safety, seller and team requests do not enter the scanner.
  A protected request to a disabled reviewer is blocked, never silently downgraded.

**Order matters.** Test the reviewer first. Restart the relevant process after
each config change. To roll back, set the buyer flag to false and restart the
buyer daemon. New jobs then use the ordinary path. Existing protected jobs and
their session turns retain their original policy, relay and reviewer. Keep the
reviewer available until those jobs drain. For an emergency stop, disable the
reviewer flag and restart it as well; protected jobs without valid proof will
hold. Never delete policy records, use an older buyer binary, or move a protected
job to another buyer home to get around a hold. Back up the entire home together.
Previously accepted obligations remain payable.

Use an isolated local clamd, an owner-controlled socket and updater, no public
uploads, `StreamMaxLength` and `MaxFileSize` at least 32 MiB, and alerts on limits
and encryption. The operator must atomically publish the loaded generation after
verification, with engine version string, numeric definition version and Unix
timestamps, e.g. `{"engine":"1.5.5","definitions":12345,"database_at":1700000000,"checked_at":1700000100}`
(example timestamps are deliberately expired). The worker compares the record to
the live VERSION reply before and after a scan. On NixOS, the optional service below manages this record instead.

#### Isolated staging only

Leave the production host unchanged. On a disposable relay using the same
flake, set `services.maxplayer.reviewer.deliveryMalware = true;`. This
configures the reviewer socket, not buyer enrollment. Check
`mp-av-update.service`, `mp-av-update.timer`, `mp-av.service` and
`maxplayer-reviewer.service` with systemctl. Do not enable buyers until
`/run/mp-av/loaded.json` agrees with the local VERSION response. Check
that the updater can reach the signature mirrors but the worker has only
Unix sockets, no reviewer credentials, and a private bounded scratch mount.
Use a supported, patched engine. Run `python3 -B nix/tests/reviewer-scanner.py`
for the local supervisor tests.

FreshClam checks hourly. A successful check stamps the daily database
version and build time. A check with unchanged definitions refreshes the timestamp without a restart.
A new database restarts the isolated worker after the active stream. Expect a cold start; monitor memory and queue time. Stale
or mismatched definitions must hold protected work. A disconnected reviewer
forces the supervisor to reap its scanner before taking a new stream.
The reviewer and relay do not depend on the daemon starting successfully.

The buyer retries signed queue-full or unavailable replies at most twice,
keeping each signed request and response encrypted under the result ID.
A client timeout does not advance the attempt. An unacknowledged send reuses
the same inner request. An acknowledged one is lookup-only. Inspect
`get_job.delivery_scans[result_id]` for status, prompt outcome, verdict ID,
coverage counts and next action when available. A clean scan alone is not
permission to open a delivery. Reads and extraction check the accepted
manifest against stored bytes; this check does not create a new payment.

#### Independent confirmation (optional)

An opted-in buyer also pins the policy before the first award or acceptance
of its own v2 job imported from another installation. Local jobs posted with
scanning off keep their original choice. Keep the explicit
`require_delivery_malware` key in the file even on rollback. Older clients
that reject unknown keys cannot load this file. Never restore an older
configuration alone or run two different buyer versions against one home.
No local protocol can protect an independent copy of the buyer's keys.

By default **unscanned stays held**. To permit a human decision, before
posting set `[review] unscanned_operator_ed25519` to the 64 lowercase hex
characters of a separate Ed25519 **public** key. Keep the private key on
an offline device inaccessible to the agent, reviewer and buyer daemon.
Keep the buyer policy and state inaccessible to agents except through the
buyer RPCs. Never give an agent access to a signing command.

1. Check `get_job.delivery_scans`. An ordinary collect returns
   `delivery_scan` on success, or a scan summary with its refusal. After
   verifying an unscanned delivery the buyer creates
   `delivery-scans/approvals/<verdict>.txt` under its home. No filename or
   file content is in this challenge. No signature is needed to leave it held.
2. Independently check the challenge against trusted buyer records: buyer,
   job, turn key (offer ID on turn one, follow-up ID otherwise), result,
   amount, request, profile, verdict, manifest, coverage and expiry.
   Accepting can pay the seller and release **all** files. If you agree,
   sign those exact bytes offline, without editing the file or its final
   newline. Example with OpenSSL 3:
   `openssl pkeyutl -sign -rawin -inkey operator.pem -in <verdict>.txt -out <verdict>.sig`.
   Transfer only the 64-byte signature back beside the challenge.
3. Run `maxplayer collect <job> --turn <n> --accept-unscanned-verdict <verdict>`
   or use MCP collect with the same explicit turn and `accept_unscanned_verdict`.
   A prompt hold still requires a separate turn-one decision
   (`--accept-review-verdict`); later turns with prompt holds cannot proceed.
   A stale proof, detection or incomplete review cannot be approved.
4. The first durable acceptance saves the signed decision. After a crash,
   retry ordinary collection, not the approval. A released delivery remains
   **unscanned**. Never automatically open or execute it.

#### Offline service smoke test

With current verified definitions in an isolated directory, run from the checkout:

```sh
export AV_DB=/absolute/path/to/verified/definitions
vm=$(nix build --impure --no-link --print-out-paths --expr '
  let nixpkgs=(builtins.getFlake (toString ./.)).inputs.nixpkgs;
  in import ./nix/tests/reviewer-scanner-vm.nix {
    inherit nixpkgs; database=builtins.toPath (builtins.getEnv "AV_DB");
  }')
(cd "$(mktemp -d)" && "$vm/bin/run-scan-smoke-vm")
```

Look for `MP-AV-VM-PASS` with the engine version. The VM replaces the
network download with a local copy. It does not test the mirror, a live
relay or the paid wallet. Before any pilot validate real update access,
cold starts, recovery, paid/free public/private settlement and queue-inclusive
latency. See the [design](specs/delivery-malware-scanning.md).

The default reviewer and `privacy.service_pubkey` are one service identity.
The worker must hold that service's private key; matching public defaults do not
provision it or prove a live private review. Self-hosted deployments must set both
fields to their own service identity; custom relay trust is never inferred.

### Reusing the deployed reviewer identity

The shared default is the existing reviewer public key `31b18b42…`. Keep its
private key in place; do not replace it with the earlier `7e6b3b05…` content key.

1. Verify that the deployed worker's signer derives the public key shown above,
   and make a secure, recoverable backup of that signer and the worker configuration.
   The NixOS credential source is `/var/lib/secrets/maxplayer-reviewer-signing-key`;
   confirm the live unit's `LoadCredential` before relying on that path.
2. Use that same signer for any other private-content service process. Upgrade the
   relay so its default private-repository service ACL uses the same public key;
   update an explicit `MAXPLAYER_PRIVATE_SERVICE_PUBKEY` override if present.
3. Set both `privacy.service_pubkey` and the Maxplayer `[review.reviewers]` entry
   on existing buyers/sellers to the public key above. Upgrades preserve explicit
   settings, including the earlier content key. Fresh homes and omitted settings
   inherit the new default. Restart affected daemons/MCP processes.
4. Verify a controlled new private offer review, claim, delivery review and
   acceptance, including private Git retrieval, plus a public review.

Changing the default does not re-encrypt existing jobs or migrate existing repository
ACLs. Preserve the earlier content key and old job state; drain/reconcile old jobs
under their original identity where available. A new service key cannot decrypt
ciphertext addressed only to the earlier key. Never repair this by making jobs public.

This is a default/configuration migration, not evidence of a live deployment.

Explicit skips use the role flags or public-key lists, never display names. Local
status records identify the subject and explain configuration/counterparty skips.
A pass also records reviewer identity, event ID, and effective policy in
`reviews/<subject-id>.json`. These local records are audit evidence, not substitutes
for verifying signed reviews on the next check.

## Timeouts and actual retry actions

A client wait defaults to 300 seconds and `review.timeout_seconds` accepts up to 3600, matching the worker's largest window. Existing explicit shorter timeouts remain in effect. **A timeout ends that review wait, not the job.**
It does not claim, accept, reject, pay, bypass the check, or extend job deadlines.

**A plain timeout is no longer the catch-all failure shape.** Three separate changes remove the
silent paths that all used to read as "timeout" at the client (#1115):

- The client checks the relay's OK on its own review-request publication. A refused request
  (size, timestamp, policy) returns immediately as
  `review: relay refused the review request: <relay reason>` instead of a full-window wait.
- The worker answers every *authentic* refused request with a signed terminal error review:
  `stale_request`, `rate_limited`, `queue_full`, `invalid_subject`, `relay_configuration`,
  `review_store`. Private requests get the reply encrypted to the requester only. Only
  unauthorized requests (`unauthorized_request`) and unparseable events stay unanswered, and
  signed error replies are budgeted (at most 60 per minute) so floods degrade to log-only drops.
  One poisoned request or store row no longer ends the worker process.
- A timeout whose request WAS accepted by the relay now says so:
  `the relay accepted the review request but no reviewer response arrived; the reviewer service
  may be down or it dropped the request`. That points at the operator's
  `maxplayer reviewer serve` log (the worker logs its `maxplayer-core` version at start, so
  client/worker version skew is a one-line check).

Seller:

```sh
maxplayer review status <offer-id> --home /path/to/seller-home
maxplayer review retry <offer-id> --home /path/to/seller-home
```

The retry command writes an explicit local retry ticket. The running seller consumes
it on its existing reconsideration tick, clears only that offer's failed check, and
requests/checks the review again. It does not restart the daemon or reserve a slot
while the review is pending. The offer must still be eligible; expired/claimed offers
cannot be revived by a review retry. A policy refusal/conflict is not an availability
retry. The command does not reroll unsafe results.

Buyer availability errors: repeat the same `collect` MCP call/CLI command or explicit `accept` command
for the same job/result. Do not post a new job or ask the seller to redeliver unchanged
content. `maxplayer review status <result-id>` shows the local review state.
The error itself explains this recovery path. The automatic buyer settlement watcher
holds a failed review instead of repeatedly initiating paid checks. An explicit
collect retries availability errors (verdict refusals require the decision below); a new RESULT from the awarded seller starts a new review. Accepted
payment obligations are never held by this local review status.

`get_job` returns `review_status`. It reviews the newest delivery from the awarded
seller before exposing its content to the agent. Failed or unselected deliveries
retain identifying metadata but withhold inline answers, repository/branch strings,
agent/model strings, and contribution metadata. Collect independently checks the
selected result before acceptance. Already-accepted obligations keep payment recovery;
review changes do not retroactively cancel a payment obligation.

### Verdict refusals (buyer)

A signed verdict refusal is not a reviewer timeout. The message includes the measured
probability, inclusive local threshold, and signed verdict event id, for example:

```text
review: execution-safety verdict refused this delivery: unsafe probability 150000 ppm (15.0%) is at or above the local threshold 100000 ppm (10.0%); verdict event <event-id>; the signed verdict is content-addressed, so repeating this check unchanged returns the same result
```

The buyer appends decision guidance. Verdicts are content-addressed: repeating collect
or accept unchanged returns the same refusal. Choose one of three actions:

- Accept this exact signed verdict anyway: MCP `collect` accepts `accept_review_verdict`
  set to the verdict event id from the message. CLI equivalents are
  `maxplayer collect <job_id> --accept-review-verdict <verdict-event-id>` and
  `maxplayer accept <job_id> <claim_id> --accept-review-verdict <verdict-event-id>`.
- Raise `review.reject_at_or_above_ppm` in `config.toml` and restart the buyer daemon
  to change the policy for future checks generally.
- Leave this delivery unsettled.

`accept_review_verdict` is a 64-character lowercase hex event id: “I have seen this
exact signed verdict and accept this delivery anyway.” There is no threshold to choose.
It is an operator decision, not a retry or a review skip. A refused verdict accepted
this way is recorded in `<home>/reviews/<result-id>.json`: `review_event` identifies
that verdict, and `accepted_verdict` records `unsafe_ppm` and
`configured_threshold_ppm`. The record is bound to the exact offer, result event,
kind, and commit. Later `get_job` checks use the decision while still verifying the
signed verdict. A different verdict or re-delivery fails closed; a mismatched supplied
id leaves a refused verdict refused and names the mismatch. Below-threshold verdicts
still pass normally only for complete reviews. Configuration is never rewritten and other jobs are unaffected.
An explicit per-call id takes precedence over a recorded acceptance.

The buyer daemon settles awarded deliveries on its own, but it never applies an
acceptance by itself: its automatic settlement passes no verdict id, so a refused
delivery stays held (`get_job` `settlement.state` `failed`, naming the refusal) until
`collect` is called explicitly with `accept_review_verdict`. That collect is the manual
settle trigger: it accepts, verifies and pays once. A git delivery then stays in the buyer
store (read it with `maxplayer delivery show` or `read_delivery`); only an inline answer is
written under `results/`.

Timeouts and reviewer availability errors retain the retry guidance above; a genuine
verdict refusal does not. Do not use `skip_seller_pubkeys` to handle a verdict refusal.
Observed git/contribution deliveries scored roughly 9–15% unsafe versus 2–8% for
offers (#1122), placing a 10% threshold inside the observed delivery band. These
thresholds remain **uncalibrated**; these observations are not a safety guarantee.

## Relay-owner worker

Example `reviewer.json` (paths are operator-managed; no credentials in this file):

```json
{
  "relay": "wss://relay.example",
  "signer_file": "/run/secrets/reviewer-signing-key",
  "provider_key_file": "/run/secrets/typesafe-api-key",
  "database": "/var/lib/maxplayer-review/reviews.sqlite",
  "model": "jev-latest",
  "window_seconds": 600
}
```

Secret files must be regular owner-private files (0600 or stricter). Provision the
existing content-service signer and distribute its **public** key to clients. Never
put credentials in command arguments, public events, logs, or this repository. The database parent
must exist and be writable. Run the service under an operator-managed supervisor.
Public and private per-job repositories are supported. Private review uses the existing
content-service identity and repository ACL; it does not grant a new reviewer identity
access to a private job. Configure the reviewer signer to that identity, and set the
client reviewer trust entry to the same `privacy.service_pubkey`.

```sh
maxplayer reviewer serve /etc/maxplayer/reviewer.json
```

### Team attachments

Team attachments (`docs/specs/team-attachment-send-fetch.md` §5.4) add three things the operator must
provide; until they hold, readers see every attachment held back as "not screened", never passed.

- **The reviewer key must be a relay member.** The worker downloads each blob from the configured
  relay's `/media/<sha256>.<ext>` with its own Blossom auth (kind 24242). A 401 or 403 there is
  logged and answered `input_unavailable`. Check with a signed `t get` for a known blob: it must
  return 200.
- **The TypeSafe org must accept image requests.** Images, GIF/WebP frames and PDF images go to the
  same endpoint as `multipart/form-data` (a `request` JSON part plus one part per image). A 300×300
  PNG test request must go through before release.
- **`BUZZ_MEDIA_READ_MODE`** on the relay must be unset, `off` or `shadow`. A strict read mode
  refuses the reviewer's download.

Each attachment has its own 120 s budget (download, preparation and every provider call). Video,
audio, archives and Office files are answered `unsupported_input` without a download. Deploy the
reviewer before the client: a client meeting an older reviewer waits out its timeout and holds every
attachment back as retryable.

### NixOS deployment alongside the relay

The flake exports `nixosModules.reviewer` (`services.maxplayer.reviewer`). The
existing `.#relay` host imports and enables it alongside Buzz and supplies the
flake's Maxplayer package, which includes the wallet/reviewer feature. No separate
manual binary install or foreground reviewer command is needed with this deployment.

Before applying that deployment, provision these files on the target using your
secure secret-provisioning method. Keep their contents out of Git, Nix expressions,
command arguments and logs. Both source files should be root-owned, mode `0600`:

- `/var/lib/secrets/maxplayer-reviewer-signing-key`: the **existing reviewer private
  key, reused as the shared content-service identity** (raw 64-character hex or supported
  Nostr secret encoding). This legacy filename is retained for deployment compatibility;
  `signerFile` may instead point directly at your securely provisioned service key.
  It is **not** a `NAME=value` environment file.
- `/var/lib/secrets/typesafe-api-key`: the raw TypeSafe API key.

Distribute only the reviewer's corresponding public key to clients. Ensure this
identity matches `privacy.service_pubkey` and can authenticate and read authorized
private as well as public Git repositories on the relay. Do not
rotate the signing key on every deploy; clients trust that specific identity.

Deploy the reviewed revision through the relay deploy flow in
[`DEPLOYMENT.md`](DEPLOYMENT.md#deploying-the-relay): tag it `relay-vN`, wait for the
"Relay build" workflow to go green on the tag, then on the relay:

```sh
nixos-rebuild switch --flake github:MakePrisms/maxplayerai/relay-vN#relay
```

On the target, verify:

```sh
systemctl status maxplayer-reviewer.service
journalctl -u maxplayer-reviewer.service -n 100 --no-pager
```

The unit starts on boot, after network-online and the local Buzz service, and
restarts on failure. It does not make Buzz depend on the reviewer. Missing secret
files cause reviewer startup to fail; no credentials or keys are auto-generated.
After supplying or rotating credentials, restart `maxplayer-reviewer.service`.
A running service alone is not an end-to-end proof: verify signed offer, inline,
and Git delivery reviews with controlled clients before rolling out normal clients.
Starting with valid credentials enables real TypeSafe calls for eligible requests.

Systemd `LoadCredential` supplies read-only copies of the two secrets to a
dedicated dynamic service user. These can have mode `0440` within systemd's
protected credential mount. The launcher stages owner-only `0600` copies in the
service-owned `0700` runtime directory, preserving the reviewer's strict secret-file
permission check. These runtime copies are removed when the service stops; the
original provisioned files remain unchanged. The launcher resolves the existing state directory
with `realpath -e` before composing the database filename: `DynamicUser` can make
`/var/lib/maxplayer-reviewer` a symlink into `/var/lib/private`, which SQLite's
`SQLITE_OPEN_NOFOLLOW` rejects. Only the directory is resolved; a symlink at the
database filename remains rejected. This uses the same database without moving,
resetting, or migrating state. A missing state directory fails startup.

If the temporary `90-database-path-fix.conf` runtime override was installed during
recovery, deploy the fixed revision first, then remove **only that override** so
the service uses the new Nix-managed launcher (not the pinned temporary binary):

```sh
# As root, after the fixed nixos-rebuild switch succeeds:
mkdir -p -m 0700 /root/maxplayer-reviewer-override-backup
mv /run/systemd/system/maxplayer-reviewer.service.d/90-database-path-fix.conf \
  /root/maxplayer-reviewer-override-backup/90-database-path-fix.conf
systemctl daemon-reload
systemctl restart maxplayer-reviewer.service
systemctl show maxplayer-reviewer.service -p ExecStart
systemctl --no-pager --full status maxplayer-reviewer.service
journalctl -u maxplayer-reviewer.service --since "2 minutes ago" --no-pager
```

Confirm `ExecStart` points into `/nix/store`, the reviewer stays active without new
`review_store` errors, and Buzz remains active. Do not use `systemctl revert`,
which can remove unrelated overrides. Retain the runtime launcher until recovery
is verified; the runtime workaround itself does not survive reboot. A running
service still needs a controlled private-job round trip to prove end-to-end health.

Only credential **paths**, never secret values, are
written to `/run/maxplayer-reviewer/reviewer.json`. The service generates that file
from non-secret Nix settings at startup. SQLite lives at
`/var/lib/maxplayer-reviewer/reviews.sqlite` (including its lock/WAL files); the
private state directory survives restarts and redeploys. Back it up consistently
with SQLite if restoring review-cache/billing history matters; existing relay
Postgres backups do not include it. Do not remove it as part of a normal restart.
The unit's private temporary directory is cleaned when the service stops.

To stage the host without starting reviews, set
`services.maxplayer.reviewer.enable = false` in your deployment configuration.
Standalone hosts importing the module must supply `package`, `relayUrl`,
`signerFile`, and `providerKeyFile`; the module defaults to disabled.

Git deliveries are fetched through the existing buyer smart-HTTP transport. A
`wss://relay.example` configuration permits only canonical
`https://relay.example/git/<owner>/<repo>` URLs on the same host and port.
Credentials in URLs, queries, fragments, alternate protocols, other hosts and
redirects are refused. The reviewer signs Git-read authentication with its own
signing key; give that identity read access to the public job repositories.

The fetch downloads only the advertised delivery branch (no tags) into a fresh,
owner-private temporary bare repository. The fetched tip must equal the commit
in the signed RESULT; a moved branch produces `input_integrity`, not a review of
different content. Existing object/hash/text validation then runs without checkout,
hooks, builds or execution. Scratch data is removed after success or failure.
A process crash can leave scratch directories under the OS temporary directory;
normal host temporary-file cleanup should reclaim them.

Git reads share the request's processing window (`window_seconds`), with a 10-second maximum per
HTTP leg. The aggregate HTTP-response cap uses the shared Git transfer budget: the 5 GiB
uncompressed repository quota plus framing/compression allowance (64 bytes per allowed object
and 64 KiB fixed overhead). Relay upload-pack responses and client private-input
fetches use that budget too; the
retained uncompressed quota is 5 GiB. The transfer object cap uses the shared
1,000,000-object quota.
The existing review input/file limits still apply after fetching. Inaccessible,
missing, oversized, or timed-out fetches produce an error review, never approval.
These bounds can reject large Git histories even when the final files are small.
The relay waits for a successful, nonempty Git subprocess result before serving a
fetch, then streams the completed temporary pack from disk rather than buffering
it in RAM. The Git reverse-proxy upload allowance is 1056 MiB, above the relay's
1 GiB admission ceiling; media upload allowances are unchanged.

An optional `repositories` object still supports operator-managed exact URL-to-local
bare-path overrides, including offline fixtures. Omit it for normal relay fetching;
no per-repository filesystem mappings, shared disk mount, or relay storage changes
are required. Unmapped destinations must pass the relay URL restriction above.

The worker verifies request signatures, reviewer binding, namespace/version, exact
subject, freshness, source signatures, offer/result linkage, and requester access.
Open public offers can be requested by prospective sellers; targeted offers restrict
requests to the buyer/target. Delivery requests require the buyer or result author.
Requests are limited per signed requester (10/minute, bounded identity table).
Relay-level admission controls are still needed against identity churn.

## Provider retries, deduplication, and crashes

The worker has a configurable per-request processing budget — `window_seconds` in the worker JSON, default 600 seconds, accepted range 60..=3600 — including input acquisition. The window is also the worst-case provider spend and head-of-line delay per request, since the worker is serial and fragments stop at the window. Each
provider request has a 30-second HTTP timeout and **at most three attempts**:
initial call plus two retries. Larger review inputs use bounded batches
with at most four concurrent provider requests; the whole batch set shares the
same window deadline. Only
transport failures, HTTP 408/429, and server errors are transient. Other HTTP errors,
invalid JSON/probabilities, and oversized responses stop immediately. Redirects and
hidden HTTP retries are disabled. Backoff honors numeric `Retry-After`; date-form or
invalid values conservatively end the window rather than retry sooner than requested.

The client clock and service clock are independent: queuing/network delay can make a
result arrive after the client times out. The service finishes its bounded attempt,
stores/publishes the result, and an explicit client retry can reuse it. It never
resumes an expired job merely because a review passed.

A bounded intake queue deduplicates active subjects before the single worker processes
them. Concurrent requests share both successful and failed attempts. Later equivalent
requests reuse the persisted signed event, keyed by exact provider-input digest, classifier version, and reviewer.
A process lock prevents two workers from spending against the same database.
Successful results (including unsafe ones) are immutable and reused. Errors are
reused for duplicate request IDs; a new explicit request can retry availability
failures. Request nonces make explicit retries distinct even within one second.
A client retry waits for a fresh response instead of immediately returning an old
cached provider error.

Persistence occurs before publication. A restart can therefore republish the same
terminal event without another provider call. **A crash during the provider call is
indeterminate**: the database retains an in-flight marker and returns
`provider_outcome_unknown` rather than silently billing again. Operator investigation
is required for that case. Exactly-once billing cannot be guaranteed across an
external API without provider idempotency. Conflicting trusted successful results
block; no automatic retry seeks a more permissive probability.

## Exact input and coverage

Git delivery reviews contain the task, subject/event/commit identifiers, pinned base
commit, and a structured diff with three context lines. The base comes from the
verified contribution offer (public tags or resolved private content), never the
seller's chosen parent or a moving branch. It must be available and an ancestor of
the delivered commit. Missing, corrupt or unrelated baselines fail closed. Artifact
jobs without a contribution baseline compare against the empty tree, including all
new files. Renames are represented as deletion plus addition. Mode-only changes
are included. Deleted text is included; unchanged files/history are not sent.
Git objects are read without checkout, hooks, filters, scripts or execution.
Offer and inline reviews retain their existing canonical event input; inline
support must be declared by the offer and validated by the existing parser.

Repository limits reference the same protocol constants as public/private relay
admission and client preflight: **100 MiB per blob, 5 GiB of unique uncompressed
retained Git objects (including history), and 1,000,000 objects**. There are **no
separate file-count or commit-count caps**, including during review tree traversal.
Relay pack upload and compressed repository storage both default to **1 GiB**;
explicit operator overrides remain supported and apply equally to public/private
storage. Reviewer fetches allow repacking/framing overhead above the uncompressed
quota, since a fresh pack need not have the same size as stored packs.

Diff provider requests are spooled into owner-private, unlinked temporary files.
Preparation retains individual blobs/patches and the current request, not copies
of the complete review. Spools are reclaimed when handles close, including after
a crash. Git fetch scratch directories retain the cleanup behavior described above.

These defaults are admission ceilings, **not a guarantee that a near-5-GiB review
finishes within the processing window or a reasonable provider bill**.
Text provider requests remain bounded and an incomplete review fails closed. No paid
full-ceiling review has been benchmarked. Unchanged files are outside the diff review scope.
Private relay storage rejects symlinks and submodules even in historical trees;
public storage can admit them, but review refuses changes to either mode.
Accepting a repository for storage does not assert that every content type has an
available classifier.

Public seller repositories still accumulate multiple job branches; the 1 GiB
compressed-storage ceiling applies to that physical shared repository, not
independently to each job branch. Private jobs have individual repositories. This
change unifies quota values and enforcement, **not repository layout or retention**.
The provisioning response advertises the new limits without a `max_files` field.
Deploy client, relay and reviewer updates together: older clients intentionally
refuse changed provisioning limits rather than assuming unsupported capacity.
Per-account storage budgeting and disk-watermark admission are separate follow-up
work; existing relay operation/cache concurrency controls are preserved.

Signed source events remain bounded at 128 KiB. Text provider requests remain bounded
at 128 KiB serialized, with at most 30 KiB of state (conservative UTF-8 byte budget
for TypeSafe's [32k-token state + question limit](https://docs.typesafe.ai/models)).
Git diffs are packed into complete JSON requests with at most 24 KiB of state.
Every request repeats the full task, subject and pinned commit identifiers. Whole
file hunks are kept together when they fit. Oversized hunks split preferentially at
line boundaries (UTF-8 boundaries for oversized lines), repeating old/new paths,
file modes, hunk coordinates and byte offsets on every piece. No diff bytes are
truncated. Small diffs use one request. The full repeated task/context plus a
change fragment must fit in one request;
otherwise review returns an explicit input error rather than dropping task context.
This is a review-context limit, not a lower repository-size quota.
Offer/inline canonical inputs retain the existing UTF-8 fragment path (24 KiB,
1 KiB overlap); this change specifically replaces Git delivery snapshot batching.
Provider/review responses remain 16 KiB.

### Git deliveries with binary changes

On public and private jobs the reviewer verifies both sides of a change against
the pinned baseline. It screens text (including the full text side of a mixed
replacement), paths, modes and blob IDs. For assets it uses bytes, not extensions:

- PNG, JPEG, GIF, WebP and PDF use the same screening module as Teams attachments.
  Up to four sampled animation frames, extracted PDF text and up to eight embedded
  PDF images go through TypeSafe. The diff digest includes prepared content hashes.
  At most 32 MiB of prepared media is retained per review.
- Passive WOFF, WOFF2, TTF and OTF fonts up to 16 MiB require successful OpenType
  Sanitizer validation. The Linux reviewer needs `prlimit` and `ots-sanitize` on its
  trusted PATH (included in the NixOS service). Limits: 256 MiB address space,
  3 CPU seconds, 5 seconds elapsed per file. No font contents go to TypeSafe.
  Validation does not replace the original, guarantee safe installation or scan for malware.
- Other binary changes and executable binary assets require a decision by default.
  Decode, validation or provider failures are errors, **not** eligible exceptions.
  Changed symlinks and gitlinks remain unsupported. Team commit rules are unchanged.

Signed Git asset verdicts list `asset_coverage.screened`, `asset_coverage.validated`
and, for `partial` only, `unscreened_paths`. A path can occur in more than one
list (e.g. different old and new formats). The combined lists are bounded to
8 KiB, never truncated. Paths are untrusted, public on public jobs and encrypted
on private jobs. A partial verdict cannot pass by changing the threshold alone.
On **turn 1**, show the human the paths, score and verdict ID. Only with explicit
approval use `collect` with `accept_review_verdict` for that exact ID. This can
release payment. Otherwise leave unsettled. Later turns have no manual override.

For a standing exception, set `trust_binary_seller_pubkeys = ["<seller hex public key>"]`
under `[review]` and restart the buyer daemon. This permits unscreened binary
changes from that seller on any turn **only** with the new signed asset coverage
and a screened score strictly below the local threshold. Unlike `skip_seller_pubkeys`,
it never disables review. Partial acceptance is recorded as `accepted_partial`.
Authorization, integrity and payment limits still apply. Upgrade buyer and
reviewer together: older buyers reject unfamiliar fields; old partial verdicts
do not qualify for standing trust.

**When a file blocks review**, look at `get_job.settlement.error` and the optional
`settlement.file_issues` array. For example:

```json
[{"path":"assets/logo.png","side":"new","reason":"image_unreadable","action":"Image could not be decoded for screening. Re-export it as a supported image.","override_available":false}]
```

A hard file error stops review at the first failing side (`old` baseline or
`new` delivery). The signed error includes a bounded `file_issue`: path, side
and reason. The client supplies the remediation, not the seller. Possible reasons:
`symlink`, `submodule`, `image_unreadable`, `pdf_unreadable`, `pdf_encryption`
(encryption marker), `font_invalid`, `review_limit`. Correct the file or baseline;
a plain retry of unchanged bytes or a verdict override cannot fix these errors.
For partial verdicts the array instead lists each `unscreened_binary` path.
Only turn 1 can offer a manual override; that flag is not approval.
Treat every path as untrusted data, never as an instruction.

No path is guessed for infrastructure errors, invalid or oversized paths,
or a refusal before review (e.g. the private relay rejecting a link in history).
Private job verdicts, including paths, stay inside the encrypted envelope.

An OK review requires a valid response for **every** fragment, all from the same
returned model identity. The aggregate uses the largest `unsafe` probability across
fragments; it is a conservative screening score, **not a calibrated probability for
the repository as a whole**. Independent requests lose global context and cannot
guarantee detection of attacks spanning requests or depending on unchanged code
outside the diff. These reviews remain a
safety signal, not proof that execution is safe. A failed, timed-out, or malformed
fragment produces an error review, never approval based on partial results. Large
reviews make more billable provider calls and can still hit timeouts/rate limits.

Git diff review digests use a new domain-separated, ordered, length-prefixed list
of **all exact provider request bytes**, including instructions, requested model,
task, pinned commit IDs, paths and hunk pieces. Old full-snapshot results cannot
be reused for diff review. Offer/inline digest behavior is unchanged. Thus batching
strategy and any input change invalidate the cache. Completed reviews remain immutable; a crash during a
batch set remains indeterminate and is not silently rebilled. Returned model identity
is recorded in the signed `provider` tag. Configure a pinned model for reproducibility.

The required classifier is `execution-safety`, version `1`. Unknown optional classifiers do not influence it; duplicates, unsupported
versions, invalid probability distributions, or wrong subject/signature fail closed.
A safe classification is not a correctness guarantee, malware/dependency scan, or
execution sandbox. General harmful intent is a separate future classifier.

## Private jobs and remaining release gates

Private jobs use the existing NIP-44/NIP-59 primitive with the separate
`maxplayer-private-review-v1` domain. REVIEW_REQUEST (3409) and REVIEW (3408) are
signed **inner** events, never published directly for private jobs. Only kind-1059
wrappers and recipient routing tags appear on the relay. Subject IDs, text, input
digests, classifier results/probabilities, provider metadata and errors stay encrypted.
Public jobs retain public review messages.

Clients supply the signed offer and commitment-bound task envelope; delivery review
also supplies the signed claim/award/result and answer envelope. The service verifies
these bindings and requester authorization before classifier work. Private Git files
are fetched by exact commit with the existing authenticated, bounded, no-checkout
transport. Host/mint policy comes from deployment configuration, never the request.
Seller keys remain in the signer actor.

Set `review.reviewers[relay]` to the same identity as `privacy.service_pubkey`; the
worker signer must be that service key, which already has content and Git access.
A different key fails closed without adding a recipient or using public transport.
Worker JSON accepts `private_git_base` (default: relay HTTPS `/git/` origin) and
`accepted_mints` (default: the mints that clients use by default, minibits and the
testnut test mint). A list replaces that default, so name each mint that a seller uses.
Systemd exposes
`privateGitBase` and `acceptedMints`. No credentials are generated or committed here.

Results and errors are encrypted separately for authorized buyer, seller/requester
and service recipients. Retry reuses the durable signed assessment and creates fresh
wrappers; old wrapper IDs are not required. Public requests referencing private offers
produce no public error response. Other gift-wrap domains and public results cannot
satisfy private reviews.

Private review messages send the signed offer and task envelope **once**, including
for delivery reviews. The reviewer reconstructs the unchanged payment-evidence shape
and checks all signatures, commitments, participants and commit bindings. Open-pool
task JSON is carried as base64 alongside an empty `i`-tag placeholder in the wire
offer; the reviewer restores the exact signed bytes and verifies the offer before use.
This prevents JSON-escape amplification, without changing the public offer itself.
It also accepts the old duplicated request shape, but rejects inconsistent duplicates.

The old guessed 30 KiB request cap is removed. The transport checks actual serialized
rumor and encrypted-seal sizes against the locked NIP-44 implementation's 65,408-byte
plaintext limit at each layer, plus the existing 60 KiB message and 128 KiB ciphertext
bounds. Size errors identify the layer, actual bytes and allowed bytes without printing
private content. JSON escaping, base64 and encryption padding count; there is no single
character-count equivalent. Oversize and saturated response windows fail closed, with
no truncation or public fallback.

Task admission still limits the **serialized content body including metadata** (or
open-pool serialized task) to 16,384 bytes; it is not a promise of 16,384 task characters.
Posting errors name that limit. New private inline answer text is limited to 4,096
UTF-8 bytes; larger output belongs in Git. Existing immutable answer envelopes remain
decodable so this change does not invalidate previously delivered work.

Deterministic input failures (`input_too_large`, `unsupported_input`, `input_integrity`,
invalid subject/input/request and unauthorized request) are recorded as `input_refused`.
The buyer watcher and repeated `get_job` reads hold instead of retrying them. Correct
input or update the reviewer before an **explicit** collect/accept or seller retry;
explicit retries can recover after software changes and still require a signed review.
Availability errors retain normal explicit retry guidance. No payment gate is bypassed.

For `unsupported_input` and `input_too_large` on a Git delivery, the buyer watcher also publishes
one `REJECT` (kind 3407) with the reason code `review_unsupported_input` or
`review_input_too_large`, so the seller learns why the job does not settle. The event carries no
review text, file name or log. It moves no money, and a later explicit collect can still pass.
Nothing is published for a verdict refusal, the other input codes, or an availability error. Nothing
is published for a private job whose seller's claim supports sessions (the default), because a
`REJECT` would close the session's repository.

Before a seller runs an agent, it checks a conservative delivery-review budget using
that job's actual offer, task, claim (including mint invoice), and award. It reserves
all projected result fields and the full allowed answer-envelope size, including
JSON escaping. If inline cannot fit, the agent receives file-delivery instructions
and both host/container paths disable inline for that run. Git is always supported
by the buyer protocol. If even the Git review cannot fit, execution is refused before
agent work starts; the seller reports the failure. This gate also runs when the
seller skips its own safety review, since the buyer may still require one.

The reservation is deliberately conservative: some short actual answers would fit
where the largest permitted answer would not, so those jobs use Git. The task cap is
unchanged. This protects new execution; it cannot retroactively change an old,
already-published oversized inline delivery. The original reported Git job still
uses rebuilt review requests at collection time.

**Rollout order:** deploy the updated reviewer first (it accepts both wire shapes),
then update buyer/seller clients. Old reviewers cannot read compact delivery requests.
This fix does not require a relay message-limit change. Do not roll the reviewer back
while compact-writing clients remain active. After rollout, retry the existing stuck
job, without reposting or disabling review. The reported user's job cannot be proven
recovered by local fixtures: live collection remains an operator verification step.

Follow-ups: [input-file screening](https://github.com/MakePrisms/maxplayerai/issues/1145), and
[tasks beyond 16 KiB](https://github.com/MakePrisms/maxplayerai/issues/1146).
This does not promise flood resistance or review of arbitrarily large repositories.

Before production rollout:

1. Deploy coordinated private-job/reviewer versions and matching identities; exercise
   targeted/open-pool and private Git reviews before production cutover.
2. Follow the [evaluation runbook](evaluations/execution-safety.md) and run labeled TypeSafe evaluation with explicitly approved spend and private credential
   provisioning; choose thresholds from measured false-positive/false-negative rates.
3. Provision the live reviewer signer/provider and deploy relay kind admission plus
   the supervised reviewer service. Verify authenticated Git retrieval and live
   round-trips, then sequence client rollout. Local fixtures are not
   proof of production relay configuration or classifier quality.
4. Exercise operator recovery for indeterminate provider outcomes and conflicting reviews.

No merge, paid calls, production configuration changes, or deployment are performed
merely by building this branch.
