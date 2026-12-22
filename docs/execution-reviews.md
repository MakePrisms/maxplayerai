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
