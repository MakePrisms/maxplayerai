# OpenCode in Buzz: existing seller, one owner

The Linux wallet+ACP seller daemon can route a joined Buzz stream directly
to its OpenCode sandbox. This is opt-in for the enrolled owner only, not
open community access. It uses seller capacity and the existing provider
proxy. It does not post an offer, move funds, or issue reputation credit.

## Seller setup

Use the same non-root service account, environment and private seller home
as the daemon. Keep the existing manual approval and enrollment. The account
must manage the community and belong to the stream. Only one manual approval
for that community is supported. No new seller or bot is needed.

Use a healthy free seller accepting targeted work from the owner, with
sessions, external Buzz screening, Docker/runsc, dedicated isolated networking
and one contained OpenCode file credential with proxy ports. No extra
forwarded credentials or tools. **The seller pays provider charges.**
Use a restricted, rate-limited provider with an operator-approved spend cap.
Three turns is not a dollar cap. The CLI verifies the local descriptor, not
the provider account limit. Confirm permission for the content service to
read signed messages and for the model provider to process workspace context.
Do not put secrets in the stream.

## Existing seller only

Use the installed seller, existing Docker/runsc network, provider proxy and
Buzz enrollment. Do not provision a VM, install a local model, change host
networking or start another seller. The manual lab in buzz-connector.md and
the hand-written grants in buzz-runtime-beta.md are not steps in this flow.

Before switching, verify owner eligibility, membership, disclosures, operator
consent, provider restrictions and spend cap, and a working rollback. Verify
the configured endpoint, credential containment and network isolation on
this seller. Confirm the existing runner can cancel work and release its
container, workspace, proxy access and capacity. Reuse applicable evidence;
a successful ordinary job alone does not demonstrate cancellation. If a
control is missing, leave the route off and report that control.

For supervised owner validation only, use non-sensitive tasks. Check the
hosted mention, consent reply and thread targeting below. Verify in-flight
revocation separately during an authorized window: revoke during a harmless
task, check that no answer is published after cancellation, and verify
cleanup and normal seller availability. Do not open access to other users.
Stop and restore the original route if any check fails. CI alone does not
establish live containment.

## Enable

Drain and stop this seller and its foreground listeners before switching.
Set SELLER_HOME to its existing private directory and COMMUNITY to the slug.

```sh
maxplayer seller buzz sandbox enable --home "$SELLER_HOME" --community "$COMMUNITY" --accept-provider-costs
```

Start that same seller service. The 30-minute window starts at enablement.
The command derives the owner, stream, relay, policy and provider pin locally.
It never copies a provider secret or alters the approval. The daemon independently
checks the current seller, roster and provider before execution. Look for
"Buzz OpenCode ready" in the seller log. No log token needs to go into Buzz.

## In Buzz

1. Start a new plain-text message, for example: **@agent Create calculator.py with addition and subtraction.**
2. Choose **Reply** on the seller's consent notice and send **@agent confirm sandbox**.
   Use the actual handle, once. Confirm within two minutes of the original message.
   This authorizes that task and follow-ups in that thread only. The client signs
   the reply with the notice ID. The seller holds the original request in memory
   and does not submit it to screening or OpenCode until confirmation.
3. Reply to the latest answer with **@agent Add multiplication.** Then reply to
   the next answer with **@agent Run it and show the results.**

One workspace, 15 minutes idle, at most three task reservations per enablement
across all threads and reconnects. The confirmation is not a task. Failed or
uncertain attempts count and never replay automatically. Each turn starts
OpenCode with the same files and prior acknowledged exchanges. Only the text
response is delivered; files are temporary. Reconnects lose the workspace
and consent. Begin again in a new thread if there are turns left.
Screening failures withhold content; no host hook takes over.

## Operator controls

```sh
maxplayer seller buzz sandbox status --home "$SELLER_HOME" --community "$COMMUNITY"
maxplayer seller buzz sandbox revoke --home "$SELLER_HOME" --community "$COMMUNITY"
```

Status is local, not a health check. Revoke works while running. It withdraws
the grant, not a message already sent or charges already incurred. Expiry
and revocation leave the route paused. To restore the original hook, drain
and stop the seller, then run:

```sh
maxplayer seller buzz sandbox disable --home "$SELLER_HOME" --community "$COMMUNITY"
```

Restart the seller. To open a new window instead, enable again before
restarting. Keep the claim and connector databases. Do not delete locks or
mix binaries on one home.
