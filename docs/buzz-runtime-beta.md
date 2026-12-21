# Opt-in sandbox connector: branch-only engineering trial

Design for a regular Linux wallet+ACP daemon binary. Not a release or permission for live users. Local fixture tests and supervised disposable lab only. Require the offline VM proof before hosted testing. No new bot, no self-hiring, no fabricated offers/awards/accepts or payment. Avoid modifying the conventional seller flow.

- Explicit manual daemon approval selector sandbox:opencode only, never automatic onboarding or foreground hooks. One private operator grant file pins seller, relay key, slug, policy, stream, one admin, one disposable allowlisted buyer, random one-time trial identifier and <=1h validity. No fallback on missing or invalid grant. Never upgrade existing hooks. Do not turn a chat message into registration: both participants pre-vetted and opted in out of band; only test accounts. File deletion or change revokes.
- After connect, require explicit fresh signed stream commands from pinned current admin and buyer authorizing free sandbox execution and external screening for this exact trial; reset on reconnect. Re-query pinned community and stream rosters before admission and release. Trust local authenticated relay for origin in this trial only, not independent proof. Require signed single-target mention with trial ID prefix on each request for replay/domain separation. No bare requests in this trial.
- Use existing seller free-job and targeted buyer policy, healthy configured opencode ACP seat and real shared slot/drain gate. Only Docker runsc with configured isolated seller network and existing credential containment. Reject host execution, extra tools, unapproved credentials or private memory; no wallet or home in workspace. No new provider setup. One workspace cap, tempdir scoped to buyer, seller, thread, community and stream. No workspace recovery on reconnect. 300s max compute, three turns, 900s idle. Prevent work displacing a held slot.
- Keep RC3 hourly budget/replay and mandatory encrypted input and exact signed output screening. One durable SQLite connector ledger across communities, strict parent and root, no retry if uncertain. Stage before publish, mark seller-reported only on exact positive ACK; no reputation/statistics. Only this route can execute a connector mention. Test with synthetic events, local relay and injected runner; actual sandbox proof remains a separate prerequisite. No production rollout.

## Narrowed safety contract (takes precedence)

One active workspace per connection. Recheck original private grant bytes/expiry on connect, every admission, during work (at most one second between polls), and before publishing. Disconnect, expiry or removal drops the active future and workspace and withholds output; use the existing runner's cancellation cleanup. Grant changes require fresh activation. Neither a signed discovery projection nor a transport ACK independently proves authorization.

Every connection generates a fresh random nonce; both pinned principals must sign explicit approval messages bound to this nonce, trial ID, stream, community and seller, and every request must carry both trial ID and nonce. Never carry activation across reconnect. A failed membership check denies execution or publication and terminates the connection. Record pending/withheld attempts before querying for execution; no retries. Use a separate connector database retaining admitted source IDs across restarts.

## Implementation and read-only readiness

This branch compiles the opt-in route into the regular Linux wallet+ACP binary.
A stock RC3 binary or #1705 alone cannot run it. Building the binary alone changes
no approval or seller behavior. This route uses real seller execution capacity,
not an ordinary offer or the buyer daemon. History is local, **not** a public
marketplace listing. Workspaces persist across turns, not ACP process state.

Check these conditions locally. Report only yes/no, never configuration contents,
keys, grants, logs containing chat, or secrets. Do not change native selling terms
to make a host pass.

- Seller runs non-root; `[seller]` already offers `opencode` as a healthy ACP
  preset, has `takes_no_payment = true`, `rate_sats = 0`, and accepts this test buyer
  by exact public hex key or by its existing open targeted policy.
- Sessions enabled with positive lifetime; external Buzz message screening
  explicitly enabled and pinned. The disposable trial has its own three-turn and
  900-second idle ceilings. The configured shorter job deadline still applies.
- Docker mode, explicit runtime `runsc`, dedicated configured seller network
  (not host/bridge/default/none). No extra environment forwarding,
  held tools, MCP tools or host account login. Without file credentials, existing
  built-in provider credentials use the standard seller containment path. No seller
  memory injection. The workload is **not** the disconnected #1705 proof image.
- A separate disposable home and seller enrollment for any hosted trial. Bind only
  test accounts already verified and consented outside this flow. Check applicable
  community terms, buyer eligibility, provider/data disclosure and resources first.
  Do not use production keys or run a second seller using an existing home.

## Supervised trial procedure (after prerequisites; not rollout instructions)

On the disposable Linux seat, supply a private, owner-only regular file named
`buzz-runtime.json` under its seller home. No comments or additional fields.
Replace the placeholders below; timestamps are Unix seconds. Use fresh random
16-byte hex for each trial. Set the expiry to at most one hour after issue.
The admin may be the buyer, but neither may be the seller. The file is the
operator's test-only allowlist, not evidence of marketplace account registration.

```json
{
  "seller": "<seller public hex>",
  "community": "<slug>",
  "relay_key": "<pinned relay public hex>",
  "policy_version": "<accepted policy digest>",
  "channel": "<stream UUID>",
  "buyer": "<disposable buyer public hex>",
  "admin": "<disposable admin public hex>",
  "trial": "<32 hex characters>",
  "issued": 0,
  "expires": 0,
  "allow_free_sandbox_and_screening": true
}
```

### Optional: one contained OpenCode provider

Omitting `opencode_file_credential` still rejects **all** file entries. For a
dedicated test seat with exactly one model-provider file entry, the operator
may add this member to the private grant (illustrative metadata only):

```json
"opencode_file_credential": {
  "path": "/lab/provider.json",
  "field": "api_key",
  "env": "LAB_KEY",
  "upstream": "https://provider.example",
  "endpoint_args": ["--endpoint"]
}
```

Review the trusted OpenCode launch command and provider locally first. Never
copy a key, token, file contents or login into the grant. Never post the grant
or local file paths to chat. The descriptor must match the sole configured
`[sandbox]` file credential exactly. Use a canonical HTTPS origin (no path,
userinfo, query or fragment), one long endpoint flag, an uppercase environment
name and no secondary legs. A valid existing `[sandbox] proxy_port_range` is
required for this mode. Verify the isolated network permits the proxy on that
range and that enough ports are available for concurrent jobs. A missing or
invalid range denies the request before screening or reserving a seller slot.
The daemon must have none of the built-in forwarded
provider keys **or base URLs** set in this mode. Do not strip settings from
a working seller to make it eligible. A grant cannot add a provider to a seat.

The pin identifies a configuration, not the file contents: normal key rotation
at that path still works. The existing seller runner reads the host file and
starts a per-job proxy; only its placeholder and endpoint go to the container.
This authorizes provider usage, potentially billable even for a free job.
Use a disposable, restricted test credential and verify provider limits, network
isolation, endpoint handling, cancellation and revocation before hosted use.
Revoke by removing the private grant; changing it also requires fresh activation.

### Activate the trial

Use the [manual approval flow](direct-buzz-seller.md) for this fresh home and
scope only, with `--agent sandbox:opencode` instead of a hook, no
`--thread-memory`. The selector is daemon-only. Foreground serving and automatic
invitations cannot select it. Existing approvals are never overwritten. Restart
the test daemon. The operator passes the entire locally printed challenge
(`slug trial nonce`) to the two testers. It is not a credential; only the
pinned principals can activate it.

1. Admin in the approved stream: `@handle enable free sandbox screening <challenge>`.
2. Buyer there: `@handle consent free sandbox screening <challenge>`.
3. After the operator sees authorization: `@handle job <challenge> <task>`.
4. Reply directly to the last acknowledged seller answer with the same prefix.
   The client's signed kind 9 must carry a single correct target and stream,
   and both the original root and latest reply on follow-ups. A different
   thread cannot open until completion, expiry or teardown. Bare mentions do
   nothing; ordinary text hooks never act as a fallback. These are deliberately
   explicit lab controls, not the intended public UX.

If the connection resets, both approvals must be repeated with the new nonce
and work must start in a new thread. The operator can revoke by removing the
trial file. Stop/drain the disposable seller before cleanup; inspect containers
and dispose of the VM and scratch data. Never clear the turn ledger to retry an
uncertain send. Live cancellation cleanup, real ACP runs, and the message shapes
used by a hosted Buzz client still require independent validation.
