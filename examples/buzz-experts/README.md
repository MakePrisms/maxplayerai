# Maxplayer Experts • Buzz Desktop pilot

This example configures **selected public or private channels in the active Buzz community** and multiple pinned free sellers. It is not an online directory or a deployed buyer/seller service. The default catalog is empty. It does not sign in a seller, accept terms, run a model, or turn a channel member into a buyer. No changes to Buzz required. Targets block/buzz-app 2535573b9.

## Preview

Outside the checkout create a private JSON array with one entry per enrolled seller:

```json
[{"origin":"https://example.org","viewer":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","channel":"00000000-0000-4000-8000-000000000001","handle":"example-expert","key":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","sats":0,"enabled":false,"until":1900000000}]
```

Verify identities out of band. Use only public hex keys. Run `node package.mjs /private/catalog.json /new/private/Experts`. Never commit the catalog or build. The scoped example above contains operator-specific identifiers. Inspect the three files before loading the folder in Buzz Desktop Settings → Plugins. Disabled listings are browse-only: Add lists the active account’s eligible channels locally. Check one or more channels and choose Review; Enable for me stays disabled. Enabled fixed-scope listings only offer the pinned channel plus optional `additionalChannels` (up to 49 other distinct approved channel UUIDs per seller). No channels are preselected. Each selection gets a separate personal rule and result; partial success is possible. Separately enroll and isolate seller sessions for every approved channel before enabling a listing. A listing is not a team membership. No automatic grants across channels. Delete any previously installed rules in Buzz Workflows. The build embeds the Maxplayer favicon as the primary page icon and ships the same image as icon.png. An enabled listing requires a future Unix-seconds deadline within one hour at build time. This is a trigger filter, not hard revocation: the operator must also expire the seller-side route against its own clock.

## Portable package

To reuse one package across communities, use the following catalog shape instead. Do not mix modes or include an origin, viewer, channel or channel list in portable rows.

```json
[{"scope":"active","handle":"example-expert","key":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","sats":0,"enabled":false,"until":1900000000}]
```

The plugin discovers the connected HTTPS origin, signed-in account and fresh public and private channels managed by that user from Buzz. The picker starts unchecked. Review and confirm separately per community. A portable listing does not mean a seller has joined or accepts requests on a particular relay. Confirm enrollment before enabling: an enabled portable build can install a rule even if the seller is offline. The seller must independently verify its enrolled origin, relay signer, workflow owner and selected channel. Switching communities needs no new package; pilot expiration and seller catalog changes still require a build.

## Before any live test

- Use only a consenting owner/admin and dedicated, non-sensitive test channel. Enroll each seller separately. Ensure Post only is supported. Check existing workflows, including legacy or edited rules. The duplicate check is a precaution, not a concurrency guarantee.
- The Desktop plugin verifies fresh channel access, requests Post only (writer) for private streams or Participate (member) with separate consent for public streams, only for absent sellers, waits for role confirmation, then saves a personal relay-side rule. Rule confirmation does not prove execution or seller availability. A failed save may leave a membership. Public participation allows reading untagged messages and history. Remove the expert before changing a public channel to private; existing members can retain access. Never treat personal routing as a public-channel read restriction. No automatic rollback or member deletion.
- The literal prefix `@handle ` at the start of your top-level message (or a reply in the paired pilot) (up to 400 bytes) counts even without an actual mention. The signed workflow DM includes text, channel ID and message ID. This creates a separately retained copy visible to the workflow owner and seller. The relay sees plaintext. Do not send sensitive data. Writer can post unsolicited messages.
- A separately operated listener must verify the relay signature, DM participants, owner, workflow provenance, message kind, exact channel, destination, prefix and freshness. A workflow DM is not the poster's signature. Use only operator-approved private targeted zero-sat inline jobs. Scope conversation state by relay, channel, user, seller and explicitly selected session. Never infer payment authority. No mobile support claim.
- `delivery.mjs` is a standalone Node helper, not bundled in Desktop. Supply a private durable directory per seller, verified source IDs, a bounded execute callback returning signed JSON, a verifier that throws unless the signature, signer and thread match, a bounded publisher and a metadata-only diagnostic sink. Recheck route authority before publish, including retries. Run exactly one listener process per journal on a durable local filesystem; in-flight retries coalesce within that process only. Incomplete claims need manual reconciliation, never a new offer. Encrypt stored replies at rest, control retention and remove expired pilot data. No automatic distributed deduplication.
- **Stop:** use Stop forwarding, then verify deletion in Workflows. If the rule changed or the plugin was removed, delete it there directly. Remove the membership in Manage members unless independently needed; revoke the listener route and session separately. Uninstalling the plugin or reaching the expiry does not revoke a role or erase DMs.

## Verification

Run `npm ci --ignore-scripts` and `node --test *.test.mjs` with Node 22.12+. Tests use a simulated host and injected delivery functions, not a live Desktop. Before rollout: instrument the original first-post failure, exercise reconnects and mobile with Desktop closed, and verify multi-seller isolation. Production requires an alternative to visible DM transport, signed mention targeting, managed enrollment and revocation, access audits and rate limits.

## Optional code-free staging pilot (private streams by default)

Use a dedicated test account and seller, never production keys. This mode targets
hosted `*.communities.buzz.xyz` communities with a signed membership roster and
no federated identity requirement. The plugin checks the roster first. If missing,
a community admin must add the expert (Membership → Add directly → Member, not Admin). Check automatic/default
channels and policy first. This plugin cannot admit someone to the community
or accept terms. Do **not** add the seller to the private stream by hand.

1. On the staging machine run `npm ci --ignore-scripts` here (Node 22.12+).
   Create a 0700 journal directory outside the repo. Use a private isolated
   Maxplayer buyer with review required on both ends, inline private sessions,
   one pinned free test seller accepting only that buyer, and no wallet funds.
   Supply a bounded MCP call adapter and a fail-closed async content screen.
   A service wrapper can compose these modules (not part of the ZIP):

   ```js
   import { buyer } from "./buyer.mjs";
   import { serve } from "./enrollment.mjs";
   const execute = buyer({ call, buyerKey, sellerKey, results, screen, until });
   await serve({ secret, handle, until, root, execute, report, allowedViewer }, port);
   ```

   Here secret is the seller's 32-byte signing key loaded privately, sellerKey
   its hex public key, results the absolute buyer results directory, root the
   journal, report a metadata-only logger, until the listing's Unix deadline
   (within one hour), and allowedViewer the trusted tester’s Buzz hex public key
   configured on the server only. Expose only POST /pair behind trusted HTTPS,
   rate and size limits, without request logs. This endpoint accepts untrusted
   hints, not authenticated requests. Anyone knowing the public parameters can
   probe membership or exhaust the rate limit. Use only with disposable staging
   identities. A check stores no route; a fresh relay-signed add by the pinned
   viewer is required to listen. Only verified workflow DMs can trigger jobs.
   Stop to revoke. Do not restart during a run: the four-route cap, two attempts
   and session tracking are in memory.
2. Pass the endpoint HTTPS origin as the third argument to package.mjs after
   the catalog and output directory, with a single enabled portable listing.
   Only this variant injects host and declares that network origin. Choose a fresh
   private channel, Review and Enable. If prompted, copy the public key, open
   Membership, add as Member and retry setup. No pairing code is needed. The plugin sends origin, viewer, channel, seller, handle,
   deadline and phase to the seller before grant and again before saving.
   A check is not a job. A fresh relay-signed stream addition by this viewer
   and a matching DM roster and signed workflow message are required. The
   relay is trusted for these assertions, not for payment authority.
3. The seller verifies membership notices before executing and publishing.
   A notice does not prove current visibility or role; the plugin verifies
   those at setup. Do not change roles or visibility during the test.
   Stop and remove access as described above. Only two turns total are
   supported; no more than one listener per journal. The service does not
   inspect channel history. A fresh NIP-98 authorization is used per request,
   including same-second retries of an identical signed reply. Pending buyer
   reads retry without resubmitting a job. No guarantee of delivery across
   crashes, missing notices, explicit relay refusals or ambiguous job state.


### Tagged replies in public test streams

For a fresh, non-sensitive public stream only, opt in on the server with
`publicThreads: true`. Use the portable HTTPS build and explicitly confirm
Participate. This grants read access, including untagged messages and history.
The personal workflow forwards **every** message starting with the literal
`@handle ` prefix from this viewer, including replies in unrelated threads.
Only use that prefix to address the expert. The visible DM persists even
if the listener declines the request.

The listener checks signed public metadata and fetches the exact tagged
event by ID, author and channel, verifying its signature and text. New roots
start separate jobs. One tagged follow-up is supported per confirmed root:
reply to the root or directly to the expert answer. Unknown threads,
unsupported marker layouts and missing events do not start jobs. No fallback
to the most recent conversation. Private Post only cannot fetch the original event. The paired private
workflow uses Buzz's reply flag to select one of two DM templates. Tagged
top-level questions receive threaded answers. All replies target the original
question directly, never a child message. In private channels the v2 workflow
uses the sole confirmed question in the shared session as the destination,
even for tags from another thread. This is not proof of incoming ancestry.
With zero or multiple confirmed questions, or a legacy v1 follow-up, the
answer goes to the channel top level. Never redirect on rejection, timeout
or replay. Private turns share the same two-turn session per relay, channel,
viewer and expert, even across different threads. No untagged conversation
is included. Replace old workflows to enable this behavior.

To test isolation set `attempts: 3` alongside `publicThreads: true` (three
attempts shared across the entire listener, default two). Ask two separate
top-level questions, wait for each answer, then tag the expert in the first
thread. Verify the first job advances and the signed reply has the first
root as its only reply marker. Remove the rule and membership afterward.

### DM-free buyer connector (operator-only, not the Desktop build)

Use a **new buyer-controlled Buzz identity** per expert. The seller must
never hold its key, access its filesystem, or run code inside the connector.
The operator pins the mapping to a different marketplace seller public key
(`market.sellerKey`). Do not admit that seller to Buzz. Reject a channel
roster containing the seller, but also check community membership separately:
a public channel may be readable without appearing on its roster. This
isolation limits what this integration shares, not independent public access.
Never reuse a shared-key pilot account. Stop old workers, remove old grants
and forwarding workflows, and provision a new journal before switching.

Both modes send only the signed, explicitly addressed question text after
the handle to a private targeted job, not the raw event or surrounding
history. The buyer posts the answer as the connector, directly under the
original tagged question. Untagged replies never advance the session.
No fallback to DMs. A connector with public Participate permission can
itself read public history; the remote marketplace seller gets no such key.

For one dedicated **public** test stream, with explicit admin consent, use
Node 24 and a single supervised process calling
`serveStanding({origin, authority, channel, viewer, secret, handle, grant,
start, root, market, report}, abortSignal)`. No setup server, channel
workflow, DM, desktop process or anonymous admission endpoint. This does
not alter the packaged plugin or make a Post only private stream readable.
Never run both listeners or leave a forwarding workflow on this channel.

Pin the hosted HTTPS origin and relay signing key, channel UUID, admin
viewer key and exact signed kind 44100 event ID for the admin adding this
connector as a member (including a bot). Set start to the Unix second of opt-in after the grant;
keep it unchanged on restart. Use connector key bytes from private storage.
Use a dedicated empty 0700 directory on encrypted local storage, umask 077,
one process per grant, and an operator retention policy for the signed
answers and SQLite index. Stop the service and remove membership to revoke.
Do not wipe or repurpose the index to clear failures or quotas.

Supply market = { buyerKey, sellerKey, call, screen, results } using the isolated
reviewed free buyer described above. The caller must supervise its MCP,
storage, inference, relay and reviewer dependencies independently and
enforce timeouts. Supply a metadata-only report callback. Start without
a shutdown timer only after provisioning stable dependencies. No production
deployment or live public delivery is implied.

Use the mention picker and start with `@handle ` as the sole mention.
Only signed posts by the pinned viewer after activation and within five
minutes are eligible. Direct replies to a confirmed question continue that
session (up to 32 turns, subject to seller expiry). New questions start
fresh sessions. Ambiguous jobs require manual reconciliation, never a
replacement job. Limit: four requests/minute, 40 per rolling day, including
failed attempts. Full pages of notices or mentions fail closed. Local
state prevents duplicate jobs across restarts; this is not an offline
queue, a service availability guarantee, or automatic crash recovery of
in-flight work. Monitor paused and rate-limited reports.

### Optional private reader (not part of the ZIP)

Post only does **not** deliver mentions. For DM-free private operation an
already authorized, always-on reader must run inside the community's own
trust boundary. Without one, do not enable this mode. Never give the seller
a reader key, a generic query API, or a copy of the roster. Do not add a
new reader or change a writer to Participate as a workaround.

Inside that trusted reader, use `privateMentions({origin, authority, channel,
viewer, seller, sellerKey, handle, start, query})` from standing.mjs. The reader owner
pins the scope, not the caller. Bind query to an authenticated client for
that exact origin and authority with no redirects. It must enforce strong
reads and fresh authorization. The adapter checks the relay-signed private
marker, owner/admin and writer role, and returns only verified, recent,
prefix-addressed, singly p-tagged posts by the selected user. The reader
still has its underlying permissions; a query filter is not an ACL.

Here `seller` is the Buzz connector address; `sellerKey` is the different
Maxplayer destination. Only the connector receives Post only. For a Desktop
reader, bundle `desktopMentions(relay, route)` from mention-feed.mjs with
the same fixed fields except query. It uses the existing admin session,
not an exported credential. It requires Desktop to stay connected, fresh
signed events and an unchanged account. It is not wired to the pilot ZIP.

The standalone worker accepts an optional `privateFeed` exposing only the
fixed scope, zero-argument check() and mentions() methods. Use an authenticated
private transport controlled by the reader operator; no network endpoint is
provided or enabled here. A JS object alone is not process isolation. The
connector separately verifies its own signed grant. The journal pins the mode.
A private reader requires explicit opt-in; disable the old forwarding workflow
before switching. This path has simulated tests, not a hosted deployment.

### More than one expert

For one public channel use `serveMulti({origin, authority, channel, viewer,
experts, report}, signal)` from multi.mjs instead of standalone listeners.
Each entry supplies the Buzz connector public key as seller, connector secret bytes,
handle, grant, start, root and market. Use separate 0700 journals, separate
existing absolute buyer results directories, distinct buyer identities and
dedicated bounded MCP adapters. No overlapping paths. One supervisor owns
all grants. Each worker checks mentions and keeps its own rate limits and
sessions. One process is not a sandbox: run unrelated operators separately.

### Live directory

Build a standalone browse-only ZIP for Buzz Desktop using Node 24 after
`npm ci` (include dev dependencies for esbuild). Save `[]` to empty.json
outside the source tree and run
`node package.mjs /path/to/empty.json /new/MaxplayerDirectory --direct-directory`.
Zip that folder. Click Refresh to query public signed seller profiles and
heartbeats directly over HTTPS at relay.maxplayer.ai. No background reads,
Buzz session, pairing service, persistent key, jobs or payment capability.
The request signs the body using a new disposable key. Refresh is throttled
to once per 30 seconds. Advertisements are self-reported, not guarantees.

Alternatively mount `serveDirectory(req,res)` from directory.mjs at the
operator's HTTPS origin (GET /directory, Node 24). Package the picker with
`node package.mjs catalog.json /new/folder https://pair.example --directory`
to share that host, or append a separate directory origin. Only enabled
pinned experts with a matching fresh, available, free listing can be
activated. Listings cannot set channel permissions or authorize spend.
This picker still creates pilot workflows; it is not a standing worker.
