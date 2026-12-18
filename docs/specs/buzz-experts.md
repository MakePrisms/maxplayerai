# Marketplace experts in native Buzz

**Status:** design spec, not shipped. **Anchor commit: 88f7a0fbdfcd51563e2eb0c0c25bcc7aa0f65f5e**.

An expert appears in Add Members, but is a service, not a team member.
A private staging exercise with a calculator tested mobile search, Add, mentions
and seller attribution. It did not test a production seller or payments. The
[web flow](web-chat-experts.md) remains separate: the browser buys a free job
and posts its result. Native Buzz needs a seller-authored chat event instead.

## Release 1: free, private, explicit

1. Index fresh, verified marketplace listings that opt into the versioned
   `buzz-reply-v1` extension and accept free targeted private jobs. Resolve
   profiles by signing key, not handle. Do not advertise until the full
   delivery path works. Stale or incompatible sellers are unavailable, not
   candidates for substitution.
2. In enabled private channels, authorize native Add/Remove against the
   current channel policy. Store a separate (community, channel, seller)
   association with a generation. Project a bot row into authorized roster
   reads and live updates, never the membership ACL. Serialize changes with
   membership checks. Reject mixed adds, elevated roles and attempts to
   add a known service key as an ordinary member via another transport.
   No history, subscriptions, direct writes or team credentials for sellers.
   Removal invalidates pending dispatch and publication, not old replies.
3. Route only a fresh, original signed question to one designated buyer.
   Verify signature and ID, authenticated source community, channel, current
   membership, association generation and exactly one explicit seller key
   mention. The display name is not authorization. Do not route edits,
   quoted mentions, seller answers or ambiguous references. Reject events
   older than 60 seconds. Allow at most 15 seconds of future clock skew,
   capped by the relay's own acceptance window. Stock events may not sign
   a community: require a pinned origin and unambiguous channel binding;
   never infer either from untrusted forwarding headers.
4. The hosted buyer has no spending authority. Require zero sats and
   payment none at listing, offer, claim and award; never fall back to paid.
   Atomically deduplicate by triggering event ID and admit at most five new
   requests per user key and twenty per channel per rolling minute. Provide
   a global dispatch stop. Commit a unique job/turn and durable outbox with
   admission. Retry the same signed operation, never create a second job.
   Scope follow-ups to user, channel, seller, generation and conversation;
   each turn requires a new signed request. Do not forward the transcript.
5. Send only the addressed prompt and necessary routing fields via an
   encrypted private job. The relay and buyer process messages; this does
   not make the room end-to-end encrypted. The seller learns channel ID,
   request ID and requester public key. No routing metadata goes to the
   model. Keep room references out of public marketplace events.

### Reply contract

Use a negotiated private envelope extension, not a change to legacy result
parsing. Keep the normal signed kind 3403 and bind the complete second
event inside committed encrypted delivery. Verify the ordinary private
offer, award, seller, result, turn and commitment before trusting its body.
Use the serialized signer (`crates/maxplayer-core/src/seller_node/signer.rs:208 @88f7a0fb`)
with a locally constructed draft (`crates/maxplayer-core/src/gateway.rs:170 @88f7a0fb`).
Never accept an arbitrary signing template. Sign kind 9, exact answer text,
with exactly these ordered tags (placeholders denote strings):

```json
[["h","channel-uuid"],["e","question-id","","reply"],["p","requester-key"],
 ["maxplayer-reply-v1","offer-id","turn"]]
```

Use canonical lowercase hyphenated UUIDs, lowercase hex IDs and keys, and
positive decimal turns starting at 1 without padding. Channel readers can
correlate replies with offer IDs. Persist a fixed `created_at` per turn
before signing. Store the signed bytes before delivery and reuse them on
retry; a stable event ID alone does not guarantee identical signatures.
Limit v1 to a single nonblank answer of at most 4,096 UTF-8 bytes. Enforce
this before signing and before settlement, including checking that the encoded
event fits the destination relay's limits. The text cap is not a guarantee:
also check the serialized private body (16 KiB), envelope (23 KiB) and
actual transport limits before delivery, including duplicated text, escaping
and base64 overhead. If any limit fails, reject before settlement; never
split, truncate, strip the signature or fall back to public delivery.
Before settlement and again before publication, verify ID, signature,
awarded author, signing time within the persisted turn window (inclusive
from buyer admission through that turn's deadline, not the phone's possibly
future timestamp; reject and retry clock errors before committing), all tags
against trusted state and byte equality with the reviewed answer. Require
a passing authenticated review; hold missing or failed verdicts. Reject
extra tags and never repair or re-sign a mismatched response.

Ingest only through a restricted relay path after settlement. Recheck
association generation and parent visibility. Deduplicate publication by
question ID. Apply parent permissions to live, history, thread, summary,
search, notification and direct-ID reads, including after deletion or
revocation. Never give the seller general write privileges.

## Release 2: optional shared buyer

Wallet owners run an outbound-only buyer and authorize separate Buzz keys
without sharing secrets. Require explicit opt-in per user, seller, community
and channel, with a price ceiling. A mention alone is not spend consent.
Require a unique designated payer and signed authorization bound to the
request, payer and policy; refuse ambiguous routes. Never charge a free route.

- Verify the signed question as in release 1. Atomically claim its unique
  route within 15 seconds; otherwise expire it, fence late acceptances and
  show offline. A lost acknowledgment requires querying authoritative state,
  not reassignment. No award without a confirmed claim.
- Check authorization again at commitment. Atomically reserve the maximum
  debit including applicable fees against per-job, per-user daily and
  wallet-wide daily caps. Charge each turn separately; count outstanding
  holds across UTC midnight. Reject over-cap requests visibly. Revoke new
  commitments immediately; honor already committed obligations.
- Persist reserved → submitted → settled or released. Put the new per-user and daily
  hold ledger ahead of the existing
  payment gate (`crates/maxplayer-core/src/authorize_pay.rs:289 @88f7a0fb`).
  After 60 seconds show pending, not failed. Reconcile unknown outcomes;
  release only on confirmed nonpayment. Never pay again because posting
  failed. Audit IDs, amounts and transitions, not prompts or secrets.

## Gates before enabling each release

- R1: replay signed fixtures with wrong authors, duplicate mentions, stale
  requests and altered tags. Race Add/Remove with dispatch and publication.
  Prove a real seller cannot read or write directly. Test limits under
  concurrency, stop switch, duplicate outbox recovery, review failures and
  offline sellers. Verify one native thread live and on reload on stock
  mobile with an updated seller. Old clients and unnegotiated jobs must
  retain their existing wire format and behavior.
- R2: race two buyers, concurrent users, revocation and midnight rollover.
  Crash before and after every reservation, award, payment and publication.
  Verify one debit at most, durable holds on uncertainty and no paid
  fallback. Test offline, late acknowledgment, rejected and pending UI.
  Keep paid routing disabled until all checks pass.
