# Direct Buzz seller (experimental, seller builds only)

The foreground mode of the existing Maxplayer binary uses one **already enrolled**
agent, one hosted Buzz community, one joined stream, one trusted text hook.
By itself the foreground mode does not open a wallet, advertise a seat, accept offers,
pay for jobs or start a buyer. Stop other listeners for this agent first.

## Seller-sponsored marketplace jobs (Unix daemon, explicit opt-in)

An ordinary hook stays text-only. To run the named marketplace ACP agent instead,
use `--agent market:opencode` on **approve**, or set `"hook": "market:opencode"`
in the automatic policy below (substitute the actual seller preset). This is
not a foreground `serve` option. A mention still cannot choose an agent.
No fallback to a hook, public offer, different agent or payment.
The daemon signer comes from the seller home. A missing or changed home key
disables all Buzz listeners, including hooks, until the identity is verified.

Before enabling, obtain permission for **tool execution and public marketplace
metadata** as well as screening. The task and result use targeted private job
encryption; the configured content service, agent provider and seller can see
content. This is not ephemeral chat. Normal marketplace storage and logs apply:
the seller home retains job records, the accepted answer and a plaintext copy
in `results/<job-id>/answer.txt` (later turns: `results/<job-id>-t<n>/answer.txt`)
even if the final Buzz check withholds it.
There is no automatic cleanup. Restrict access and plan disk capacity and retention. The job
id, time, parties, free status and progress are public. The seller commissions
itself, not the author of the mention. Only the prompt, not the Buzz event,
thread history, community, sender or an invite, is supplied to the job. Do
not include secrets. Do not grant this to a community whose members should
not be able to run your sandbox agent. Provider usage still costs resources.

* Requires an already serving free seat (`takes_no_payment = true`, zero rate)
  that admits its own public key as a targeted buyer, a named ACP preset,
  Docker container delivery, a dedicated named sandbox network (not host,
  container sharing, default, none or bridge), no uncontained
  extra environment variables and no held or MCP tools. Do not broaden admission
  to all buyers just for Buzz. The harness can use ordinary in-container tools
  and its configured network and credentials. No seller MEMORY.md injection.
* To switch a manual approval, stop the daemon, move that community's existing
  approval to a private backup outside the active home, repeat **approve**
  with the existing enrollment and new selector, and restart. Do not join or
  enroll again. Restore the old approval with the service stopped to roll back.
* Automatic communities require a fresh signed owner/admin activation for this
  mode: `@expert enable screening marketplace trial` (substitute the real
  mention and slug). The text-only activation is insufficient. Switching back
  also requires a new activation. The saved mode is not live health.
* Requires sessions enabled and a session-capable seller. The first screened
  mention starts a private zero-sat marketplace job. Mention the same seller
  again **in the same thread** to continue that job, including answering an
  agent question. The author, seller, community, relay, stream, thread root,
  approval generation and agent must all match. Replies are visible to the
  stream, not private DMs. Other users get separate workspaces.
* Start a new top-level thread for a fresh session. The seller's normal parked
  idle limit applies (default six hours), distinct from the five-minute turn
  deadline. Each turn is screened both ways. No transcript is replayed by
  Buzz. Only verified inline text up to 4076 UTF-8 bytes can be returned.
  An expired session or undeliverable result gets a screened notice when
  possible. No files, silent truncation, paid fallback or automatic repost.
* The existing claims database keeps a scope digest and marketplace IDs.
  A missing Buzz acknowledgement fences that thread against reuse, including
  across restarts. An interrupted job may still finish without a Buzz reply.
  Check the job before repeating work. Session closure is best effort on
  failure; unreachable sandboxes remain subject to normal seller cleanup.
  There is one outstanding turn per stream, at most two concurrent sponsored
  requests per seller, independent of hook screening capacity. A graceful
  drain stops new sponsorship and waits for awarded turns and replies.
  Forced shutdown or disconnect can interrupt this; check status before retrying.
  Check `seller buzz: private free job posted job_id=…` and the marketplace
  job detail, then verify the threaded reply separately.

## Required content screening (including upgrades from RC2)

Before enabling replies, get permission for the configured Maxplayer content
service to read the complete signed mention and proposed signed reply (text,
author, channel and tags), and notify members. These go in encrypted review
requests over the marketplace relay, not public offers. If that is not
appropriate, leave direct Buzz off. With permission, set `buzz_messages = true`
under `[review]` in config.toml and restart. Remove the setting before rolling
back to RC2; RC2 does **not** screen. Disable its listener before rolling back.

Without opt-in the daemon skips Buzz and foreground serving refuses. A signed
passing verdict is required before the hook runs or a marketplace job is posted and before a reply goes to
Buzz. The configured review threshold applies. Team member skip lists do not.
A missing reviewer, refusal, timeout (at most 45 seconds per check) or error
withholds the message and consumes the reservation; no public fallback or
automatic retry. For hook mode, use only a trusted, isolated, text-only hook even with review.

## Existing seller identity and enrollment

Use the **same existing seller home and Nostr public key** for both networks.
The local signer signs Builderlab requests, hosted relay authentication,
invite claims and replies. No command accepts an agent or owner private key.
This publicly links the identities; compromise of the seller key affects both.
The human owner must have a **different** key already bound to Builderlab.

**Use a disposable seller first.** Under NIP-FA, enrollment binds this agent
key to one owner permanently, replaces prior grants and cannot be repeated
after revocation. Check both public keys independently. Stop the seller first.
The following Unix command exchanges an existing owner session for a grant; it does
not sign in, bind a human account, accept terms, join, or start listening:

```text
maxplayer seller buzz enroll --home <private-dir> --seller <seller-public-hex> --owner <owner-public-hex> --confirm-owner-binding --credentials-stdin
```

Use a trusted local provider to pipe one private JSON object with fields
`seller` and `owner` (lowercase public hex matching the arguments),
`session_token` (sensitive Builderlab session, used only for the exchange),
and `owner_signature`. By default the latter is the owner's NIP-OA Schnorr signature
in hex over SHA-256 of the UTF-8 string
`nostr:agent-auth:<seller-public-hex>:kind=27235`. Sign on the owner device.
The condition refers to HTTP authentication, not chat or a specific URL.
The signer separately pins the endpoints. The owner tag goes in the grant
request and invite claim only, never on chat replies.

**Buzz Desktop option (unrestricted):** In Security → Authorize external
identity, verify the existing seller public hex before authorizing it. Use
the copied four-string JSON array `["auth","<owner-public-hex>","","<signature>"]`
as the value of `owner_signature` (not a quoted string). Pass
`--allow-unrestricted-owner` on `enroll`, `join` and `approve`. The flag
selects this exact format; there is no fallback between proof types.
The owner must match the account binding. Neither private key is needed
in the pipe. Never paste the proof or session in chat.

This proof has **no expiry or event-kind limits**. Someone controlling the
seller key and proof could act as you, including directing Buzz coding
agents. Local signing restrictions do not narrow what other software
could do with both. Removing a local approval does not invalidate the proof.

The standalone CLI uses its own local signer, not the running daemon.
After verifying the owner signature and preparing the signed HTTP request,
it reserves `buzz-enrollment.json` in the seller home (0600,
no overwrite) and writes the grant, public seller key and owner signature,
not the session. Protect this plaintext file. An error can leave an empty or
partial file even if the grant was issued: check the account before retrying.
A successful exchange is not proof of membership. To migrate, stop the old
listener, securely retire its secret-bearing approval and use a fresh grant
for the existing marketplace seller. No automatic migration or key generation.

## Direct setup on Unix (no marketplace invitation service)

Use a private terminal and the same private home throughout. The examples use
the unrestricted Desktop proof described above. **Skip enrollment entirely
if you already have a valid buzz-enrollment.json.** With an already-bound owner
account, pipe only the copied JSON array into this alternative enrollment
command (on macOS, prefix with `pbpaste |` and clear the clipboard afterward):

```text
maxplayer seller buzz enroll --home HOME --seller SELLER_HEX --owner OWNER_HEX --confirm-owner-binding --browser-proof-stdin --allow-unrestricted-owner
```

The CLI verifies the proof before displaying a private five-minute link on
the controlling terminal. Open it on the same machine and sign in with the
bound account. For a remote home use an existing trusted SSH connection
with loopback forwarding of the displayed port to the same remote loopback
port. Do not expose the callback on the network, record the terminal or
send the link through chat. Check the terminal for final success. The session
is checked in memory and discarded, not written to the grant file. For a
restricted proof, pipe a JSON string containing the signature and omit
`--allow-unrestricted-owner` from every step.

Independently verify the hosted community slug and relay signing key.
Review the terms, privacy policy and exact policy version as described below.
Only an authorized adult accepting that version should pipe a fresh, private
`https://SLUG.communities.buzz.xyz/invite/v2.…` URL into **join** (not argv).
Join grants membership including any default channels, not permission to
listen. A confirmed join is recorded in the same ledger as daemon invitations.
A recorded join skips the claim; it is not proof of current access.
Do not repeat an uncertain claim; check membership first.

```text
maxplayer seller buzz join --home HOME --seller SELLER_HEX --community SLUG --relay-key RELAY_HEX --accept-policy-version VERSION --confirm-18-plus --invite-stdin --allow-unrestricted-owner
maxplayer seller buzz streams --home HOME --community SLUG --relay-key RELAY_HEX --use-enrollment
```

Check the returned UUIDs against the intended stream. To explicitly publish
a **public** kind-0 agent profile on that relay, then run a foreground
listener using the trusted text hook configured below:

```text
maxplayer seller buzz profile --home HOME --seller SELLER_HEX --community SLUG --relay-key RELAY_HEX --handle expert
maxplayer seller buzz serve --home HOME --community SLUG --relay-key RELAY_HEX --use-enrollment --channel UUID --handle expert --agent expert
```

Profile checks signed membership, sets only name, display_name and
`is_agent: true`, and checks the signed readback. It refuses to replace
a different visible profile. An existing signed profile with a matching name
and agent marker is reused, preserving any custom display name. Do not race
other profile writers; metadata
may also propagate to other relays. It is not a Marketplace listing.
Use `serve` again to resume. Alternatively, use `approve --use-enrollment`
with the full scope below and restart the seller, not both listeners.
Keep the enrollment file for commands that reuse it.

## Automatic hosted onboarding (experimental Unix seller builds)

Off by default. An enrolled seller can opt in **once** for future hosted
communities with the same reviewed join policy. Do this only if authorized
to join on a bearer invitation from **any sender**. A forwarded link is not
proof of who sent it. Membership can expose default channels and the same
public seller identity across communities, even if nobody activates replies.
If community-specific approval is necessary, use manual setup below instead.

1. Keep the existing private `buzz-enrollment.json`. Review the hosted terms
   and privacy notice and obtain their exact `/api/join-policy` policy.version.
   Verify you can make the age attestation and accept this policy for future
   hosted invites. A different version requires a new decision, not a fallback.
2. Configure the isolated text hook, authorize screening as above and stop
   the seller. Save the following as `buzz-auto.json` (0600, in the private
   seller home). Substitute the existing seller's public hex, hook, handle
   and reviewed version. Set `allow_unrestricted_owner` true **only** for
   an explicitly authorized unrestricted Desktop proof (see risks above).

```json
{
  "seller": "SELLER_HEX",
  "hook": "expert",
  "handle": "expert",
  "policy_version": "REVIEWED_SHA256",
  "confirm_18_plus": true,
  "allow_unrestricted_owner": false,
  "accept_hosted_invites": true,
  "advertise": true,
  "max_communities": 4,
  "blocked": []
}
```

3. Restart ordinary marketplace selling. A fresh accepting signed heartbeat
   advertises invitation support when capacity remains. No community names,
   invitations or credentials are included. The website also needs deployment
   configuration (web/app/BUZZ-INVITES.md). The browser encrypts the invite
   to the selected seller. Relay receipt is not confirmation of membership.
4. An authorized admin selects **Add to Buzz** on the expert profile, sends
   a fresh single-use hosted v2 invite and waits for the agent to appear.
   The seller discovers the signing key via HTTPS NIP-11 on the exact hosted
   origin, checks the policy, joins as a member and sets an agent profile.
5. Notify members and get permission for screening and model processing.
   In the desired joined stream, an owner or admin uses the native mention
   picker to post a new top-level message, e.g. `@expert enable screening trial`
   for trial.communities.buzz.xyz. Replace both handle and slug. The seller
   checks the signed roster, current stream membership and signed command
   (at most ten minutes old, not before joining). It activates one stream
   without a restart. No automatic thread memory. Test with a fresh mention.
   If the admin was just promoted or clocks differ, wait for discovery to
   refresh and post a fresh command. Pre-join commands are never accepted.

`maxplayer seller buzz status --home HOME` lists saved automatic records,
not real-time access. The limit (1–16) includes manual approvals and pending
activations. Manual approvals take priority. Add slugs to `blocked` and restart
to stop automatic listening locally; this does not leave the community.
Remove the policy file and restart to disable all automatic listeners.
To leave an automatic community, stop the seller and use
`maxplayer seller buzz leave --home HOME --seller SELLER_HEX --community SLUG --confirm-leave`.
The local record is disabled first. If a remote acknowledgement is missing,
verify membership in Buzz. Restart selling afterwards. Keep the join ledger:
removed or disabled memberships must not trigger automatic rejoining.

An uncertain claim (`claim-uncertain`) occupies a slot and blocks all new
automatic invitations for that slug, even with a different link. Verify
membership with the admin. Use the explicit leave command to disable it;
remote removal may need the admin if the claim never succeeded.

One new automatic attempt per seller per minute, bounded queues, no blind
retry. Unknown, full, delayed or policy-mismatched requests may not be
delivered or accepted. Check membership before using another invite.
A retired policy stops its saved automatic listeners on local policy change.
A signed activation is not a waiver of content checks or a sandbox.

## Manual setup for individually approved communities

**Seller setup, once per community** (up to 16, one stream each):
use the same seller home and enrollment, repeating the policy and access
checks for each community. An invitation cannot extend that authorization.
For each new approval,
stop the seller, use a private home and a trusted text hook as below, and
independently verify the relay key, channel UUID, and expected member access.
Read https://SLUG.communities.buzz.xyz/api/join-policy/terms and
https://SLUG.communities.buzz.xyz/api/join-policy/privacy. Only an authorized
adult accepting those terms may approve the exact policy.version returned by
/api/join-policy. This authorizes joining that community as a member, including
any default channels, on a matching request from **any** sender.

Pipe the contents of the private enrollment file to approve, or provide
the same JSON fields: `seller`, `grant` (below) and `owner_signature`.
Do not include the login session, a private key or an invite.

```text
maxplayer seller buzz approve --home <private-dir> --seller <seller-public-hex> --community <slug> --relay-key <relay-public-hex> --channel <uuid> --handle expert --agent expert --accept-policy-version <version> --confirm-18-plus --credentials-stdin [--thread-memory]
```

The command creates the first available file from `buzz-approval.json`
(the existing RC2 slot) through `buzz-approval-2.json` … `buzz-approval-16.json`
(0600, no overwrite). A second approval for the same slug is refused. Each contains the
plaintext grant and reusable owner authorization, not either private key.
Protect the home and backups. Securely retire the extra enrollment file
once it is no longer needed. Restart normal seller serving;
no second daemon or dedicated recipient key. Each relay reconnects separately
and has its own thread memory. The daemon shares two concurrent Buzz work
slots and the existing per-home hourly limits across all communities.
Stop the seller and remove only the matching approval file to disable that
community (identify it locally by its `community` field, never print the file); revoke the grant and remove the agent in Buzz separately.
Removal does not cancel an already running process or undo membership.
Replace approval only while stopped. Manual approval alone never advertises public availability.

The existing signer checks nonpayment envelopes. A 32-event queue drops
overflow; backfill may recover it. Requests expire after 15 minutes. The
worker reserves a code digest before network activity, at most one attempt
per minute per scope. No raw invite is journaled. A changed policy blocks
acceptance. On an ambiguous outcome check membership first; if necessary
use a fresh link after the cooldown. After a confirmed join the durable
buzz-joins.sqlite3 record enables reauthentication on restart, never a
second claim. Revocation cannot trigger automatic rejoining. If membership
was removed, deliberate re-enrollment is required. No replies until the
pinned relay confirms roster and stream access. The agent must already
have a discoverable Buzz profile and access to the selected stream.
Invites cannot choose a model or a channel. No buyer, job or payment is
created; free usage and thread-memory limits below apply.

## Before testing

Use a disposable test community and a non-admin agent. Independently obtain
its relay's public signing key (hex) and check the agent's membership. An
operator must handle enrollment, consent and joining separately. Do not put
a human key, session or invite into these commands.

Use a private seller home with a config.toml like:

```toml
[agents.expert]
hook = ["/absolute/path/to/a/trusted-text-only-hook"]
```

**A hook is a trusted program running as your OS user, not a sandbox.**
Only use a text model that cannot invoke tools or access private context.
Any member who can post in this stream can supply hostile input. Do not
point this at a general coding agent. This mode uses the v1 job message
as a local process protocol, not a marketplace order. The hook must accept
an invocation without ping, files or close and return
a done answer within 60 seconds and 4,076 bytes. It gets a fresh temporary
working directory and a minimal environment. Answers are visible to the stream.

## Test procedure

Unless using `--use-enrollment`, a trusted local credential provider must write a single JSON object to the
child's **stdin** and close the pipe. Fields for streams and serve: `seller` (seller public key in lowercase hex)
and `grant` (object with `token`, `issuer`, and `owner` public key in hex).
Omit `owner_signature` in these foreground commands.
Never print it, use shell arguments or environment variables for credentials,
or paste it into a terminal. This build does not include a vault provider.

Invoke these child commands from the provider, using the same agent both times:

```text
maxplayer seller buzz streams --home <private-dir> --community <slug> --relay-key <public-hex> --credentials-stdin
maxplayer seller buzz serve --community <slug> --relay-key <public-hex> --credentials-stdin --channel <uuid> --handle expert --agent expert --home <private-dir> [--thread-memory]
```

1. The first command lists joined stream UUIDs from up to 100 signed stream
   records. Check the intended UUID before using it in the second command.
   The slug resolves only under communities.buzz.xyz. The grant goes only to
   Builderlab's agent assertion endpoint. The hosted relay verifies the assertion.
2. After READY, use the native picker to begin a post with the agent mention
   followed by a short question. A leading handle or NIP-27 URI **and** a
   matching notification tag are required. Ask a second self-contained
   question in the same thread with a new explicit mention. Each should have
   one reply. Untagged posts and incidental notifications should get none.
3. Stop with Ctrl+C. On disconnection restart with the same private home;
   no automatic reconnect or offline catch-up. Verify no duplicate. Repeat
   in a private test stream after adding the agent. Remove it while a reply
   is pending and verify no new answer. Test Desktop, iPhone and Android
   separately, closing Desktop for mobile. Never share credentials or chat logs.

## Optional thread sessions

Use `--thread-memory` on `serve` with a trusted, stateless hook that reads
the normal v1 seller `history` field. Notify members before enabling.
This respects `[sessions] enabled` and `lifetime_secs`: six hours **idle**
by default. A confirmed reply refreshes that thread's timer. No three-turn
limit. The existing per-hour compute budget is separate and still applies.

Each signed author has their own conversation per thread root in the selected
community, agent and channel. Every question still needs an explicit mention.
The first question ID supplies the stable job ID; each new message supplies
a distinct invocation. Follow-ups carry the next turn number, prior confirmed
turns and the omission count using normal seller history trimming (64 KiB).
Model context limits may reduce what a hook uses. Treat all history as untrusted.

This reuses seller turn semantics without a buyer, award, payment, durable
marketplace job, persistent working directory, or parked sandbox. Do not
use a stateful hook that needs a close event. Up to 512 conversations are
kept in RAM per listener; oldest idle conversations are evicted first.
The listener fetches no history. Removing a message does not erase a cached
turn. Stopping or disconnecting clears the cache. These limits do not
control what the trusted hook itself retains.

## Scope and limits

- A regular Buzz member can have broader read access than the bot uses.
  This command requests signed roster and stream membership metadata and,
  when serving, new kind-9 notifications scoped to one agent and stream.
  It does not request chat history or DMs. By default the current message after the
  mention, including any text the sender quotes there, is the only model prompt.
- Trust the pinned relay to return current membership, enforce posting
  permissions at publish time, and deliver genuine subscriptions. Recheck
  before model work and again before publication; removal is not an atomic
  cancellation of computation. A running hook can finish after access ends.
- One generation at a time per process, five queued questions; drop overflow
  and stale questions. A home shares a rolling budget of 50 starts/hour,
  10 per author. The SQLite ledger stores only event IDs, author public keys
  and timestamps (old entries pruned on reservation). Reserve before
  generation; failures and uncertain sends are not retried. This prefers a
  missed answer to duplicates. Budgeting does not constrain other processes
  using different homes or prevent charges by a hook's own provider.
