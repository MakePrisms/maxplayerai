# Buzz connector: offline admission experiment

**Test-only.** No production routes, seller behavior, registration, job counts or payments change.
Run from the workspace with `cargo test -p maxplayer-core --features wallet,acp --lib direct_buzz::connector`.

## Contract

A connector presents evidence; it cannot authorize work. The first adapter checks a signed
Buzz kind 9 with the [RC3 parser](../crates/maxplayer-core/src/direct_buzz.rs), a unique
seller p tag, exact stream h, a fresh independently observed event ID and a prelinked,
distinct buyer and seller. A signature does **not** prove which community published it.
Reject unknown origin, missing permissions, expired consent and self-trades. Require separate
opt-ins from buyer, seller and stream admin; existing RC3 screening permission is not enough.

One admission database across communities reserves a source event once and serializes each
(community, stream, thread root, buyer, seller) conversation. This single-source fixture
uses the event ID as the replay key. Only a fresh signed reply referencing the last delivered
answer in the same scope can continue. Three turns is a test cap, not a native marketplace limit.

After input screening, only scoped workspace and input go to the seat. No prompt selects a
destination, payment or host hook. Sign the exact kind 9 response, screen it, recheck access,
persist sent_unknown **before** publish, and only mark delivered after the exact relay OK.
This is seller-reported delivery, not buyer acceptance, settlement or reputation. A crash,
blocked output, failed execution or uncertain publish holds the conversation. Recovery and
expiry need explicit design before live use; never automatically execute again.

Native [offers and awards](protocol-v1.md), [session settlement](specs/session-jobs.md)
and [direct hook replies](direct-buzz-seller.md) are not modified. No 3401, 3405, 3406
or buyer key is fabricated. This experiment does not produce a real marketplace job.

## What must be proved next

- **Registration:** test accounts only. No account link from a forwarded phrase, DM link,
  email alone or ordinary mention. A static maxplayer.ai URL may direct buyers to the site;
  no registration credentials through sellers. Require independent, informed proof binding
  the exact Buzz key to the verified account, current terms, revocable free-job consent and
  a fresh mention after signup. No public or DM fallback that weakens this requirement.
- **Authority:** the lab injects trusted observations, time and access snapshots. Independently
  verify hosted community, stream membership, seller and buyer permissions and policy version
  at admission and publication; deny if the only evidence is the seller's assertion.
- **Screening:** the real review request validator runs on both signed events. Verdict callbacks
  are fixtures. Require live encrypted review against the configured service and deny missing,
  unsafe or mismatched verdicts. Do not send an unregistered user's task for review.
- **Execution:** the lab uses a semaphore, seller drain signal and in-memory strings, not Docker.
  Prove actual shared scheduling, workspace continuity and separation, no hook fallback, and
  ordinary marketplace jobs during a Buzz outage before enabling any stream.
- **Delivery:** the ACK is simulated. Bind the exact reply and relay connection to a positive
  acknowledgement. Test durable recovery, changed permissions during execution, oversized
  replies and moderation failures. Keep history private. Do not publish chat or count unverified work.
