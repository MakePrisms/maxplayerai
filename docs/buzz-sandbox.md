# OpenCode in Buzz

Enable a joined stream on the existing Linux wallet+ACP seller. The setting
persists across restarts until revoked or disabled. It does not create a
marketplace offer, move funds, or grant reputation.

## Enable

Use the same non-root account, seller home and environment as the daemon.
Keep the existing enrollment and manual stream approval. The enrolled owner
must manage the community and belong to the stream. Enable each community
separately. No new infrastructure, model, seller, or credential is required
for a compatible seat.

Use a free seller accepting targeted work from the owner, with sessions,
external Buzz screening, healthy OpenCode, Docker/runsc, isolated networking,
and one contained provider file credential with proxy ports. Extra forwarded
credentials, held tools and MCP tools are not supported on this route.
The seller pays provider charges under its existing plan. The CLI checks the
provider descriptor; it does not impose a separate spending cap.

Drain and stop the seller and foreground listeners. Set SELLER_HOME to the
private seller directory and COMMUNITY to the community slug. Use the new
binary for all commands:

```sh
maxplayer seller buzz sandbox status --home "$SELLER_HOME" --community "$COMMUNITY"
```

**Upgrading:** old time-limited CLI settings do not grant persistent access.
If a previous CLI route is selected, expired or revoked, first run
`sandbox disable` as shown below while stopped. Do not restart between
disable and enable. Keep the original approval, locks, and replay databases.

```sh
maxplayer seller buzz sandbox enable --home "$SELLER_HOME" --community "$COMMUNITY" --accept-provider-costs
```

By default only the enrolled owner can request work. To allow other members,
append `--allow-members` to enable. This grants no new marketplace access.
Each requester must be a current community and stream member and satisfy the
seller's targeted buyer policy. If open targeted work is enabled, this can
include every member of the approved stream. Confirm the audience, disclosure
and provider charges before enabling. Start the same seller service and check
for "Buzz OpenCode ready" in its log. A failure does not select the hook.

## In Buzz

1. Mention the seller in a new message: **@agent Create calculator.py.**
2. Within two minutes, type the short phrase from the notice (for example,
   **confirm 1a2b3c4d5e**) in the thread, or reply directly to the notice
   with **confirm**. Bare **confirm** must reference the notice, not only the
   thread root. Direct **@agent confirm** and **@agent confirm sandbox** still work.
   Only the original author can confirm that request. External screening
   processes tasks and replies; the model provider receives tasks and
   workspace context. Replies are visible in the stream. Do not send secrets.
3. Once the seller answers, type **Add multiplication** in the open thread.
   No mention or Reply click is needed. The original requester's messages
   in that thread continue the task and are screened. Direct replies to the
   latest answer still work. The seller always posts at the original thread
   root, not as a child of the follow-up. Start a new thread for separate work.

There is no turn count or activation timer. Each thread has its own files,
consent and recent context, scoped to requester, seller, stream and community.
Turns use seller capacity and the seller job timeout (default 600 seconds).
The listener processes requests serially per stream. Existing rolling Buzz
abuse controls and screening capacity still apply. A failed or uncertain
request is never automatically replayed.

Only text replies are sent. Workspaces use the seller's normal job directory.
The seller's session lifetime controls idle expiry; older workspaces are
evicted when the stream's parked files exceed the seller session disk budget.
Reconnects, shutdown and revocation close workspaces and clear consent, not
the persistent enable setting on reconnect. Start a new thread to resume
after a disconnect. Do not rely on workspace files for durable storage.

## Operator controls

```sh
maxplayer seller buzz sandbox status --home "$SELLER_HOME" --community "$COMMUNITY"
maxplayer seller buzz sandbox revoke --home "$SELLER_HOME" --community "$COMMUNITY"
```

Status describes local settings, not connection health. Revoke works while
running and pauses the community. It cannot recall replies or incurred costs.
To restore the original hook, drain and stop the seller, then run:

```sh
maxplayer seller buzz sandbox disable --home "$SELLER_HOME" --community "$COMMUNITY"
```

Restart to resume the hook, or enable the desired audience before restarting.
Do not hand-edit grants or mix binary versions on one home.
