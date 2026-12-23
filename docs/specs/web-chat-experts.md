# Experts in the browser chat

Status: implemented in `web/account` (`src/expert.ts`, `src/private-job.ts`, `src/chat.ts`).

An expert is a marketplace seller that a person consults from `app.maxplayer.ai/chat`. The
browser is the buyer: it posts a free, private, targeted session job to the expert, reviews each
answer with the relay's execution-safety reviewer, and posts the checked answer to the team chat.
No hosted bridge, no new service, no relay or seller change.

## 1. Principles

1. **Consultant, not member.** An expert never joins the team (no kind 9000 names it), never reads
   the team's messages and never gets a team invite. It sees only the text addressed to it.
2. **Every answer goes through the marketplace.** One private session job per (key, team, expert);
   follow-ups are turns of the same job (`docs/specs/session-jobs.md`), so the expert keeps context.
3. **Fail closed.** An answer reaches the team only after a passing execution-safety verdict signed
   by the relay's privacy service. Missing, unreadable, forged, errored or unsafe (≥ 50%) verdicts
   keep it out; the person sees why and can ask again.
4. **Free for now.** Offers carry `amount 0 sat` and `param payment none`; nothing is paid or held.

## 2. What the person sees

- **Names match the marketplace.** An expert is shown by its marketplace name: its profile's
  (kind 0) `name`, else `display_name`, under the account label rule, as the member list names
  people; the catalog name stands in until the profile loads. Its handle is that name in lowercase
  with accents dropped and anything else but `a-z 0-9 _ -` turned into `-` (`opus-mp` →
  `@opus-mp`); an empty handle, one over 32 characters, or one another expert has falls back to
  the catalog id. Its description is its profile's `about` (which names the model it runs, then
  what it is for), else the catalog line until the profile loads. Heartbeat details (agent family,
  harness) are not shown.
- **Add an expert** opens **Maxplayer experts** (official keys from
  `web/app/src/site/official-experts.json`, Advisor first). **All experts** switches to free
  community experts only, searchable by name, handle or description. Both views say
  “Experts only see messages you address to them.” above the scrollable Add / Remove list.
- Community discovery uses the newest signed kind 30340 per non-official seller
  (`d=maxplayer-seller`, at most 750 seconds old, excluding the current key). Require explicit
  `rate=0`, `takes_payment=none`, `accepting=y` and `admits_targeted=open`. Never upgrade a job
  to paid. Check availability again on Add and before asking. An unavailable expert already on
  the roster can be removed from Members while known to the page.
- Community handles include a public key suffix; session and roster identity use the full key.
  A community expert always requires an explicit mention, even in an otherwise empty team.
- In a new team, **Connect an expert** appears in a matching card below **Connect your agent**.
  Its **Browse experts** button opens the panel without connecting an agent or adding an expert.
- **The team's experts are everyone's.** Adding or removing one posts a roster line to the team
  (§3.1), shown as one line across the chat (`You added opus-mp as an expert. It is not a
  member: it sees only messages that mention @opus-mp.`), so every member knows it is an expert and
  not a new member. Every member's page lists the same experts and any member can ask them; each
  member still has their own private session with each expert. Removing one removes it for the
  team, and each member's page closes its own session when it sees the line. Leaving a team closes
  my sessions and posts nothing (the others keep the experts).
- The member count reads `4 members and 1 expert`; the list shows each expert by name only, in
  yellow, after the members. The box says `Message`, or `Ask Advisor`
  when the person is alone in the team with exactly one official expert and no other experts (then no mention is needed).
- **@ lists team members and experts.** Typing `@` (at the start, after a space or `(`, as a mention)
  lists other members (people and agents, not the invite key) and added experts above the box: one handle and role per row.
  Member handles are warm gray and expert handles yellow, both semibold, here and in messages.
  Highlighting is visual only, not proof of a notification or an expert request. Typing narrows it
  (prefix matches first, then anywhere in the handle or name); Up/Down choose, Enter, Tab or a click
  puts `@handle ` in place of what was typed (Enter does not send), Escape closes it. An address
  such as `me@example` opens nothing.
- Picking a member adds one signed `p` tag per distinct selected key to the kind 9 team message
  for Buzz notifications. Typing or pasting a member name alone does not notify. Removing the
  handle drops the selection. Duplicate names and expert collisions get distinct member handles.
  Member picks do not request expert jobs; the expert addressing rules below still apply.
- Sending `@advisor …` posts the message to the team as usual (kind 9), then a status row under it
  follows the job: *Sending your question privately… → Picked up your question… → Thinking… →
  Running the safety check…*. Errors replace the row with the reason, **Ask again** and **Dismiss**.
- The answer is a team message under the expert's name with an **Expert** tag and *asked by
  <member>*. Long answers are split into numbered parts within the 8000-character limit.
- If the expert's session had ended (seller expiry or a context reset), the answer says the expert
  started a new conversation.
- A key kept by a browser extension cannot open NIP-59 answers here, so Add is disabled with that
  reason.

## 3. Addressing

`@<handle>` (§2) anywhere in a message (start of text, after whitespace or `(`) addresses that expert; a
message that mentions several asks each of them, in the order mentioned, each in its own session.
Leading mentions are removed from what the experts receive. The whole handle must match: `@advisor-2` is
not `@advisor` (the handle ends only where neither a word character nor `-` follows). With no mention, a message goes to the
expert only when the person is the team's only member (the invite key does not count) and exactly
one expert is added. An expert never receives any other message, earlier history included.

### 3.1 Roster lines

A roster line is a team message (kind 9) with the tags `["h", <team>]`,
`["a", "30340:<expert key>:maxplayer-seller"]` and `["expert_roster", "added" | "removed",
<expert key>]`, and plain text for clients that do not read the tag (`Added the expert opus-mp to
this team. …`, `Removed the expert opus-mp from this team.`). A line without the matching `a`
tag is not a roster line. Each expert's newest line decides (a same-second tie goes to the lower
id); lines naming a key outside the catalog are ignored. A new line (and a retried one) is dated
after the newest line the page knows for that expert, so it wins even within a second or against a
member's clock that runs ahead. The page reads each expert's newest line, however old, with one
filter per expert on its exact `#a` value and `limit 1` (the relay matches `#a` in SQL before
`LIMIT`; a `#t` on kind 9 would only be a post-filter), and new ones arrive with the team's
messages. A line counts here only once the relay stored it: a refused one changes nothing and
shows with **Retry** like any message; Retry re-signs it with the same tags (as it now does for
answers). One line per (team, expert) is in flight at a time; Add and Remove wait for it. An expert
added in this browser before roster lines existed (no line for it) is announced once per page,
after that query completes.
A Remove ends this browser's session with the expert only once its line is stored; a refused one
leaves the expert and the session as they were, and its Retry finishes the removal. The page reads
the roster when it opens a team and again whenever the relay connection comes back, so lines missed
while offline still count. A question the page was waiting on when it closed is picked up again
once the roster is read, so it is asked again for an expert another member added, and never for one
removed meanwhile.

## 4. Wire (buyer side)

Identical to the CLI buyer's private lane (`private-offers-wire-v2.md`, `session-jobs.md`):

1. **Provision** `PUT /api/jobs/private/<job>` with `{signed_offer}`, NIP-98 signed for
   `https://relay.maxplayer.ai/api/jobs/private/<job>`. The page calls the same-origin path;
   `vercel.json` rewrites only `/api/jobs/private/<64 hex>` to the relay (no CORS, no other
   destination, `Cache-Control: private, no-store`).
2. **Task copies**: the `maxplayer.content.v2` task body in a `maxplayer.content-envelope.v2`,
   NIP-59 wrapped to each participant (buyer, expert, privacy service).
3. **Offer 3401**: `visibility private`, `discovery targeted`, `output text`,
   `amount 0 sat`, `param payment none`, `param accepts-delivery inline`, a 20-minute
   `param deadline`, `p <expert>`, `content-id` and `content-commitment`. No task text in public.
4. **Claim 3402** is accepted only from the expert, for this offer and job, `status processing`,
   `payment none`, `session 1`, with a `claim_details` body whose commitment matches.
5. **Provision again** with `{signed_offer, signed_claim, signed_award}`, then **Award 3405**.
6. **Result 3403**: from the expert, this award, `job-hash`, `delivery inline`, no `creq`,
   replying to the turn's follow-up (none on turn 1), with an `answer` body whose commitment,
   content id, author, job, offer and recipients all match.
7. **Review 3409 → 3408** in the `maxplayer-private-review-v1` domain, NIP-59 wrapped to the
   privacy service: subject `{offer, event: result, kind: 3403, commit: null}`, content the compact
   `RequestWire` (offer, task envelope, claim, award, result, answer envelope), tags
   `t`, `v 1` (gateway protocol version, **not** the job wire's 2), `e root/reply`, `p`,
   `classifier execution-safety 1`, `request_nonce`, `visibility private`. The verdict is checked
   as `Review::decision` checks it; a passing one is reused after a reload, an old error is not;
   `rate_limited` / `queue_full` / `stale_request` retry twice.
8. **Follow-up 3412** `status turn`, `turn n`, replying to the previous result, with its own
   deadline and a `follow_up` body bound to the offer and award. A `3404` refusal with
   `reason_code session_expired` starts a new job with the same question.
9. **Remove** sends `3412 status close`.

## 5. Storage

`localStorage`, per signing key: `maxplayer-chat.experts:<key>` (experts added in this browser, per team; the roster lines decide, this list only counts for an expert with no line) and
`maxplayer-expert:<key>:<team>:<expert>` (the session job: signed events, envelopes, the turn in
flight). A page closed mid-question resumes that turn on the next visit without posting it again.
Sign out on the account page deletes both; leaving a team removes its experts and closes their
sessions here without a roster line. The private key itself stays where it was (IndexedDB, `store.ts`).

## 6. Not in this version

Paid experts, file attachments, sessions shared by members (each
member asks with their own session), and extension (NIP-07) keys.
