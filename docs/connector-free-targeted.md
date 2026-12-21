# Free targeted connector jobs — isolated beta contract

A connector supplies evidence, not authority. First source: a Buzz kind 9 top-level explicit mention of one seller; keep the signed event, never synthesize a buyer signature. Only that author's next signed mention in the same thread referencing the last acknowledged response advances the job. First event ID = local job ID. One event ID may execute once across communities.

## Admission

Before screening or compute, require explicit buyer permission for free sandbox work, seller opt-in to that buyer and seat, current stream approval and membership, authenticated relay context, a distinct seller key and a fresh, unique event. A prior hook approval is insufficient. One handler per request. Do not loosen marketplace offer, claim, award, paid or acceptance logic. No claims of public volume, reputation, acceptance, payment, or independent proof of delivery. Test authority is a local allowlist and synthetic relay, NOT evidence for production. No live credentials or hosted communities.

## Execution

Use the seller's actual capacity gate and drain signal. Never displace an awarded execution. Reserve atomically by source ID and conversation, screen the signed input, recheck access immediately before executing, and run only an operator-approved Docker/runsc ACP seat. No host hook fallback, wallet, personal instructions, seller memory or private tools. Disposable offline trial: local image, isolated network, no ambient credentials, fixed time and turn budgets. Bind workspace to job, buyer, seller, community, stream and thread. No user-specified paths. Existing native jobs must still work with the connector disabled or disconnected.

## Delivery

Sign the exact inline thread reply as seller; require a passing output verdict, recheck permissions and record send-uncertain before posting. Advance only after an exact positive relay acknowledgment, not buyer acceptance. Retain private source, IDs, seller, buyer, turn and delivery state. On refusal, crash, missing workspace, expiry, ambiguity or revocation, hold the session rather than rerunning. Restrict logging and clean up isolated resources.

## Proof before rollout

Start with disposable signed events and test-only access, not real users. Prove three turns (create, modify, run a file), second-user separation, shared slot contention, drain, interrupted ACK, duplicate, revocation and blocked content. Use the existing private review transport with a controlled classifier. Require separate evidence for a live hosted relay, consent/terms, seller scheduling, model provider and sandbox isolation before rollout. No registration bypass on existing jobs. Defer paid connectors, installer signup and public accounting.

## Fixed limits and recovery for this test (not live policy)

- Independent lab clock. Admit at age 0–120 seconds inclusive; reject future timestamps. Repeat freshness and access checks after input review. Recheck access and time budget before release. Store the source event ID globally across streams and communities in seller-local SQLite before execution. Retain IDs across process restart for the entire trial; no pruning or automatic resets. One test seller, one connector authority. A forwarded event alone never proves origin.
- The first event must be top-level. Follow-ups require one original root and one direct reply to the last acknowledged seller event with no alternative routing. One executing seat, at most three turns per job, 300 seconds per sandbox invocation, 900 seconds idle since the last ACK. At most two workspaces per trial. Require a disposable VM with a separate quota-limited temporary filesystem (256 MiB combined workspace limit), no credentials, preloaded image, and an external 30-minute trial watchdog. Purge on completion, failed execution, or test teardown; idle expiry checked on next use. Destroy VM on timeout/crash. Never recreate a missing workspace for a continuation.
- Reserved or sent-unknown on restart means HELD: no retry, republish or continuation. Only the original in-flight operation can accept the exact positive ACK once. A lost, refused, late or ambiguous ACK requires operator inspection, teardown and a fresh thread, never replay. Fail closed after any post-reservation failure. Record delivery as seller-reported only.
- The Docker workload uses only an image-local offline model and OpenCode via ACP stdio. No network/provider credentials. The encrypted reviewer test runs separately on host loopback with disposable keys and a scripted classifier. No live inference, release path or untrusted prompts; neither test alone proves a live end-to-end job. Synthetic signed fixtures and per-principal local grants only. A seller's statement of community origin is not independent proof. No permission to run for real users.
