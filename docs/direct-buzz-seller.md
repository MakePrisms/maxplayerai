# Direct Buzz seller (experimental, seller builds only)

The foreground mode of the existing Maxplayer binary uses one **already enrolled**
agent, one hosted Buzz community, one joined stream, one trusted text hook.
By itself the foreground mode does not open a wallet, advertise a seat, accept offers,
pay for jobs or start a buyer. Stop other listeners for this agent first.

## Existing seller identity and enrollment

Use the **same existing seller home and Nostr public key** for both networks.
The local signer signs Builderlab requests, hosted relay authentication,
invite claims and replies. No command accepts an agent or owner private key.
This publicly links the identities; compromise of the seller key affects both.
The human owner must have a **different** key already bound to Builderlab.

**Use a disposable seller first.** Under NIP-FA, enrollment binds this agent
key to one owner permanently, replaces prior grants and cannot be repeated
after revocation. Check both public keys independently. Stop the seller first.
This Unix command exchanges an existing owner session for a grant; it does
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
`--allow-unrestricted-owner` on **both** `enroll` and `approve`. The flag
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

## Optional Add to Buzz through the existing seller daemon

Unix seller builds only. Off by default. The website pilot list is empty.
The inviter selects an opted-in expert, pastes a fresh single-use hosted
v2 link and clicks Add. No extension or Maxplayer account is needed. The
browser encrypts to the seller before handing the packet to the website.
Only the website service authenticates to the marketplace relay. The relay
sees the service identity and seller key, not the link. Relay acceptance is
not proof of joining. The link itself is not revoked by request expiry.
The seller sees an anonymous request: it cannot certify who clicked.

**Seller setup, once per home** (one preapproved community and stream):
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

The command creates buzz-approval.json (0600, no overwrite). It contains the
plaintext grant and reusable owner authorization, not either private key.
Protect the home and backups. Securely retire the extra enrollment file
once it is no longer needed. Restart normal seller serving;
no second daemon or dedicated recipient key. Stop the seller and remove that
file to disable; revoke the grant and remove the agent in Buzz separately.
Removal does not cancel an already running process or undo membership.
Replace approval only while stopped. The site must independently enable
the verified seller key after setup.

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

A trusted local credential provider must write a single JSON object to the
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
