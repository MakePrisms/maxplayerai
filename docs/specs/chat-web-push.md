# Maxplayer Chat: Web Push

**Status:** design spec. No code written. **Anchor commit: 9ae0d38277e43bd61177585a1569cdc25201b4e7** (= origin/main at the time of writing).

## 0. Settled input — not relitigated here

The chat PWA should notify someone even with no chat window open. Tapping should
get them back into the conversation. This is a web feature, not a requirement
to install Buzz or keep a socket alive. The choices below are proposed defaults.

## 1. What someone sees

In Chat settings, **Notifications on this device** starts off. Explain before
asking: “Get notified when someone mentions you or replies to your messages.
Message text stays off the lock screen.” Never prompt on load or when joining.

- **Enable notifications** requests permission directly from the click. Prepare
  the worker and public application key before enabling that button. Subscribe
  with PushManager, userVisibleOnly true. Show **On** only after server confirmation.
  Offer **Send test notification**; provider acceptance means “Sent”, not “Delivered”.
- On iOS/iPadOS 16.4+ outside the installed app, show **Share → Add to Home
  Screen → open Maxplayer from the Home Screen** instead. Feature-detect the APIs
  in the installed app and elsewhere. Unsupported: explain and keep chat usable.
  Dismissed: remain off. Denied: show how to change site/OS settings, never nag.
  A failed registration offers Retry without another browser prompt.
- In each opened team's menu: **Mentions & replies** (default), **All messages**,
  **Muted**. Settings are local to this installation, clearly labeled. No alerts
  for an unopened invite. Enabling seeds only previously opened, still joined
  teams; opening another team while enabled registers its default once. Show
  unsaved changes and allow retry; never silently reset a mute on revisit.
- Example lock screen: **Maxplayer Chat** / “You were mentioned”, “Someone
  replied to you” or “New message”. No names, team titles, snippets, avatars,
  filenames or action buttons. Group by installation and team; replace rather
  than stack. No extra in-page sound. The existing unread indicators remain
  authoritative; neither sending nor tapping a push marks anything read.

## 2. Which events qualify

The web room reads kind 9 by h tag (web/account/src/chat.ts:1042 @9ae0d382).
The sender emits selected member p tags (web/account/src/chat.ts:1625 @9ae0d382).
Direct replies and thread roots differ (docs/specs/maxplayer-team.md:100 @9ae0d382).

Start with newly committed, non-deleted kind 9 messages in private teams. Require
one unambiguous team, active device and matching team preference at receipt.
Use server receipt time, not author time. No history on enable, reconnect,
unmute or rejoin. Require continuous membership since receipt and current relay
read access to this event, including any visibility restrictions. Invalidate
the team binding on removal, leave or team deletion. Exclude the signing author,
muted teams, public feeds, system events, reactions and invites. Recheck on send
and retry; unavailable authorization never means allow.

Apply the first matching rule, once per event per installation:

1. **Mention:** a signed p tag names the recipient. Never parse @text.
2. **Reply:** exactly one e tag marked reply resolves to a readable, non-deleted
   kind 9 parent in this team signed by the recipient. A root tag alone, an
   unrelated ancestor or a forged cross-team reference does not qualify.
3. **All messages:** any remaining eligible message, including attachment-only
   posts. Otherwise no alert.

This includes ordinary agent posts. Web expert answers are signed by the asking
client (web/account/src/chat.ts:2222 @9ae0d382); do not bypass self-exclusion
based on an expert tag. A closed client cannot be relied on to publish an answer.
Expert completion needs a separate trusted completion signal.

## 3. Relay and storage

Use the existing Rust relay and Postgres. Reuse the post-commit event boundary
and read checks, **not** the native gateway credentials or a user webhook.
The existing queue requires a live push lease
(crates/buzz/crates/buzz-db/src/runtime/push_enqueue.rs:21 @9ae0d382);
its consumer is a NIP-PL worker
(crates/buzz/crates/buzz-relay/src/push_runtime.rs:1 @9ae0d382) with event
authorization (crates/buzz/crates/buzz-relay/src/push_runtime.rs:314 @9ae0d382).
A browser-only team must work with zero native leases and native push disabled.

Add a separate bounded, nonblocking post-commit feed for web matching. Resolve
the stored event by community, id and partition timestamp. Index active
preferences by community/team, page candidates and insert ID-only outbox rows
unique on installation generation and event id. Keep dedup records through
expiry. No network calls on publish. A crash before enqueue or a full buffer
can lose an alert; count drops. Push is best effort, not message transport.

Proposed HTTPS relay routes under /v1/chat/push, same-origin proxy on the app
with fixed upstream. GET /key returns enabled, public VAPID key and key ID.
POSTs use the existing NIP-98 convention (web/account/src/nip98.ts:27 @9ae0d382):
verify canonical relay URL, method, exact body digest, freshness and single-use
nonce. Derive owner from signer; scope every lookup to community and owner.
No private signing key leaves the browser. Support extension signers; do not sign
background heartbeats with an extension.

- **/register**: random installation ID, endpoint, p256dh, auth, key ID and
  initial team IDs. Verify membership and endpoint possession before activation:
  send a single visible encrypted “Confirm Maxplayer notifications” test with
  a short-lived random challenge. Worker passes it to the enabling page only
  for its pending installation. **/confirm** binds the signer and challenge;
  expire pending rows after five minutes. Rate-limit by signer, IP and endpoint.
  Idempotent retries preserve preferences. Never transfer an active endpoint
  between accounts. Return generation and a random revocation-only capability.
- **/settings**: read current modes or upsert one joined team's mode with
  generation and expected revision. Reject stale writes; refresh on conflict.
  **/test** sends fixed copy only to the caller's active device, rate limited.
- **/revoke**: idempotent owner-signed removal or revoke-only token scoped to
  one generation, even when rollout is off. Cancel queued work, erase endpoint
  material and preferences. On disable, logout or account switch, invalidate the
  local binding first, close notifications, unsubscribe and revoke. Never block
  logout on network; queue only the revocation token for retry. Require a fresh
  subscription before another account enables. Reconcile permission, subscription
  and server state on next launch; changed keys require re-registration.

Store endpoint and subscription secrets encrypted at rest, unique by keyed
endpoint digest, revocation token hashed. Bound body size, device count and team
batch size. Accept only valid Web Push key lengths/points and HTTPS endpoints
on a reviewed browser-provider host allowlist, standard port, no credentials,
fragments or redirects. Enforce public destinations at connection time including
IPv6 and DNS changes; restrict egress. Never log URLs, keys, tokens, payloads
or account/team identifiers. Keep the VAPID private key in deployment secrets,
stable across deploys; retain old keys by ID while migrating subscriptions.

## 4. Delivery, foreground behavior and navigation

Use standards-based encrypted Web Push (RFC 8291, VAPID RFC 8292). Lease jobs
with bounded concurrency; coalesce a five-second burst per device/team, keeping
the highest-priority reason and newest matching target. Expire after ten minutes
from receipt; pass remaining TTL to provider. Success stops retries; 404/410
retire only that generation; retry network failures, 429 and 5xx with jitter
and Retry-After within TTL. Stop on other 4xx and alert on auth failures.
A provider can delay, duplicate or drop a push. Already accepted pushes cannot
be recalled. Chat history remains the recovery path.

Suppress **before dispatch** when this installation has the same team visible,
focused and at the latest message. Use an ephemeral, installation-scoped
suppression-only capability from confirmation, with a 30-second server lease
renewed every 15 seconds while eligible; clear on blur, scroll away, team
change or hide. No cross-device suppression. A stale lease can miss an alert
for at most its remaining life; a missing lease can cause an extra alert.
Do not depend on silent push or suppressing display in the worker.

Extend the existing worker (web/account/scripts/chat-worker.js:1 @9ae0d382)
without changing static caching. Use waitUntil and showNotification. Encrypted
payload: version, opaque installation generation, team ID, event ID and reason
enum only; no arbitrary URLs or copy. Validate against local binding in IndexedDB.
For an obsolete binding or unknown version, use a neutral “Open Maxplayer”
fallback with no target or account information if display is required.
Use a stable opaque notification tag per team and renotify false.

On notificationclick close it, focus a matching chat client and post a typed
navigation request, or open /chat#<team> on our own origin. The current fragment
is team-only (web/account/src/chat.ts:1017 @9ae0d382); keep it compatible.
Pass the optional event target via short-lived local state keyed by generation
and team. After checking the current account and membership, scroll to and
highlight the message if loaded; otherwise open the latest messages. Preserve
drafts. Offline, signed out, wrong account or lost access: show only the
appropriate reconnect, sign-in or team list view; never auto-join or expose
cached content. No message bodies in worker storage.

## 5. Rollout and acceptance gates

1. **Relay PR**, WEB_CHAT_PUSH default off. Test with Postgres and a fake
   provider: no native lease, native-only regression, duplicate commit, tagged
   vs typed mention, parent vs root, both reasons, self, mute, membership loss
   and rejoin, deleted message, replayed auth, endpoint takeover, unsafe egress,
   stale generation, provider errors, worker crash and queue saturation.
   Verify no effect on message publish when push fails.
2. **PWA PR**, UI default off and requires enabled relay. Test permission
   states, failed confirmation, extension refusal, multi-tab focus, two devices,
   worker upgrade, cold/warm click, draft preservation, offline logout and
   account switch with a late push. Verify no change to static cache contents.
3. **Opt-in pilot** with real locked devices and closed windows: iPhone Home
   Screen, Android Chrome, desktop Chromium, Firefox and Safari. Send mention,
   reply and muted control from another account. Verify copy, tap destination,
   foreground behavior and revocation. Record actual receipt separately from
   provider acceptance. Track aggregate enqueue drops, queue age, suppression,
   provider status and expiry. Roll back by disabling enqueue, sends and new
   registrations, discarding pending jobs and keeping revocation available.

## Deliberately left out

DM alerts until the PWA can open an authorized DM conversation (then add a
separate recipient rule and target, never repurpose team tags); expert job
completion; previews; cross-device read sync; badges; quiet hours; inline replies.
None should require replacing browser subscriptions.

## Open question

Should a team default to all messages for small groups? **Proposed: no.**
Agent bursts can be noisy even in a two-member team. Keep mentions and direct
replies as the default, with all messages one menu selection away.
