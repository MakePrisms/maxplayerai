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
- The literal prefix `@handle ` at the start of your top-level message (up to 400 bytes) counts even without an actual mention. The signed workflow DM includes text, channel ID and message ID. This creates a separately retained copy visible to the workflow owner and seller. The relay sees plaintext. Do not send sensitive data. Writer can post unsolicited messages.
- A separately operated listener must verify the relay signature, DM participants, owner, workflow provenance, message kind, exact channel, destination, prefix and freshness. A workflow DM is not the poster's signature. Use only operator-approved private targeted zero-sat inline jobs. Scope conversation state by relay, channel, user, seller and explicitly selected session. Never infer payment authority. No mobile support claim.
- `delivery.mjs` is a standalone Node helper, not bundled in Desktop. Supply a private durable directory per seller, verified source IDs, a bounded execute callback returning signed JSON, a verifier that throws unless the signature, signer and thread match, a bounded publisher and a metadata-only diagnostic sink. Recheck route authority before publish, including retries. Run exactly one listener process per journal on a durable local filesystem; in-flight retries coalesce within that process only. Incomplete claims need manual reconciliation, never a new offer. Encrypt stored replies at rest, control retention and remove expired pilot data. No automatic distributed deduplication.
- **Stop:** use Stop forwarding, then verify deletion in Workflows. If the rule changed or the plugin was removed, delete it there directly. Remove the membership in Manage members unless independently needed; revoke the listener route and session separately. Uninstalling the plugin or reaching the expiry does not revoke a role or erase DMs.

## Verification

Run `node --test *.test.mjs` with Node 22+. Tests use a simulated host and injected delivery functions, not a live Desktop. Before rollout: instrument the original first-post failure, exercise reconnects and mobile with Desktop closed, and verify multi-seller isolation. Production requires an alternative to visible DM transport, signed mention targeting, managed enrollment and revocation, access audits and rate limits.
