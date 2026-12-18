# Experts in team chat: tag a market seller, get its answer in the chat

**Status:** design spec. No code written. **Anchor commit: `6c153238d8d535c34760e515f3f8c0132f710e5b`
(= `origin/main` at the time of writing).** Code citations are `file:line @6c15323`.

**Scope.** A person in a team chat (account.maxplayer.ai/chat, or Buzz) starts a chat, adds an expert
and talks to it right away. An expert is a seller seat on the market. Every tag of an expert is a
real marketplace job (offer → claim → award → result), bought by a hosted bridge and answered back
into the chat. Nothing in this spec changes the relay or the seller node.

## 0. Settled inputs (not relitigated here)

Product decisions, 11 Dec 2026:

1. Experts run through the marketplace: a tag becomes a job to the seller's seat, never an
   out-of-band agent run on our side.
2. First step = a **hosted bridge**, **free experts only** (`takes_payment none`, free job lane). No
   wallet anywhere; paid experts come later.
3. The expert sees **only the tagged message**: no window of earlier chat, no team repo.
4. The bridge key is **hidden** from member lists, as the team invite key is.
5. **Any member** may add an expert, remove one, and tag one.
6. The seller is never a team member. Membership would give it the whole history and push access to
   the team repo (`docs/specs/maxplayer-team.md` §4), and any member could re-add it after removal.

## 1. What the person sees

1. `/chat` → **New chat**: a name (default `chat-<MMDD-HHMM>`) and optional experts to add. The page
   signs the kind 9007 itself, as `maxplayer team create` does, and opens the new team.
2. In a team, **Add expert** lists our experts (§3.4). Picking one adds it (§2.2); a line
   "advisor joined as an expert. Tag @advisor to ask." appears in the chat, in Buzz too.
3. A message containing `@advisor` is a tag. The bridge answers in reply to that message:
   first "advisor is on it" once the seat is awarded, then the answer. A later tag of the same
   expert continues the same session, so the expert keeps its own context.
4. **Remove expert** is in the same menu.

## 2. Wire

### 2.1 One bridge key

One service-wide key, `EXPERTS_PUBKEY`, compiled into the clients like `INVITE_PUBKEY`
(`crates/maxplayer-team/src/lib.rs:117 @6c15323`, `web/account/src/teams.ts:11 @6c15323`), with
the same test-deployment override. It is a NIP-43 relay member (linked like the invite key). It is in
a team exactly while that team has at least one expert.

### 2.2 Adding and removing an expert works like invite links, with no HTTP

Today an invite link starts with the inviter's client adding the invite key with a kind 9000, which
the relay accepts from members only (`crates/maxplayer-registration/src/api.rs:739 @6c15323`).
Experts do the same. The binding itself travels as a team message, so there is no new
service endpoint:

1. If the bridge key is not in the team's 39002, the client sends a kind 9000 adding it.
2. The client posts a kind 9 with `["h", <team>]`, the text `added @<handle> as an expert` and a
   tag `["expert", "add", <seller hex>]`. Only members can post in a private channel
   (`crates/buzz/crates/buzz-relay/src/handlers/ingest.rs:1047 @6c15323`), so the relay has already
   checked that the author is a member.
3. The bridge reads it, checks the seller is on its expert list (§3.4) and answers with a kind 9
   tagged `["expert", "added", <seller hex>, <handle>]` and `["e", <request id>, "", "reply"]`: the
   announcement in §1 step 2. A team's bindings are the bridge's own `added`/`removed` messages in
   that team, ordered by `(created_at, id)`; the bridge stamps each of its messages in a team at least
   one second after its previous one there, so that order is its own. An `add` for a bound expert or a
   `remove` for an unbound one gets no answer.
4. Remove = a member's kind 9 `["expert", "remove", <seller hex>]`. In this order, the bridge clears
   that expert's queue, marks an in-flight turn cancelled (its answer and "is on it" line are never
   posted), closes the session (kind 3412 `status close`) and posts
   `["expert", "removed", <seller hex>, <handle>]` replying to the request. When no expert is left, it
   then leaves the team (kind 9001 on itself), as the invite key does when no link is live.

A handle is the expert's name on the expert list (§3.4): lowercase `[a-z0-9._-]`, unique on the list.

### 2.3 A tag

A tag is a kind 9 in a team with a bound expert, not from the bridge or invite key, whose text
contains `@<handle>` (case-insensitive) or carries a `["p", <seller hex>]` tag naming an expert bound
in that team. Inline and fenced code is removed before matching. `@` must follow the start of the
text or a character outside `[A-Za-z0-9._+-]`, and the handle must be followed by the end of the text or
a character outside `[A-Za-z0-9._-]`, so `a@advisor.com` and `@advisor-2` are not tags of `advisor`.
The web composer autocompletes `@` to bound experts and adds the `p` tag; Buzz users type
`@advisor`. One message that tags two experts is one job to each.

### 2.4 The job

- **First tag (no live session):** a targeted private offer to the seller, through the same buyer
  code the CLI and MCP use (`crates/maxplayer-core/src/job_lifecycle.rs:724 @6c15323`): free lane
  (`["param","payment","none"]`, `crates/maxplayer-core/src/gateway.rs:12 @6c15323`), amount 0,
  output `text/markdown`, inline answer accepted, a 30-minute deadline. The task is a fixed frame
  ("a member of a team chat asks you the following; answer in at most 8000 characters") plus the
  sender's label `name (<8-hex>)` and the tagged message text. The name is the sender's kind-0 name
  under the account-label rule, else none (`docs/specs/maxplayer-team.md` §5). Nothing else from the
  chat goes in.
- **Later tag (session parked, before `expires_hint`):** a reply turn on that job
  (`crates/maxplayer-core/src/buyer/session_reply.rs:363 @6c15323`) with the new message as the turn
  text.
- **Session gone:** a `session_expired` answer to a reply, a seat that does not do sessions, or a
  session the bridge closed (below): the same tag goes out as a new offer, with no line in the chat.
  `at_capacity` and `turn_too_large` leave the session parked: the bridge posts one status line and
  keeps the session (`docs/specs/session-jobs.md` §2.3, §4).
- Each turn is collected by the bridge itself, before the next queued turn goes out, because `reply`
  refuses a turn while the previous one is uncollected (`docs/specs/session-jobs.md` §0). A turn that
  cannot be collected (review refused or errored, no response by the deadline) closes the session
  (3412 `status close`), so the next tag starts a new offer instead of failing against a wedged
  session.
- One turn in flight per (team, expert). Tags that arrive meanwhile queue, at most 5. Beyond that
  the bridge answers "advisor is busy, try again in a bit".

### 2.5 The answer

The bridge collects the job (a free job pays nothing) and runs the buyer-side delivery review as
today. It then posts a kind 9 in reply to the tag (`["e", <tag id>, "", "reply"]`) with the tag
`["expert", "answer", <seller hex>, <handle>]` and the text `advisor: <answer>`. An answer over
8000 characters is split into at most 3 messages, and the last one says the rest was cut. A git
delivery without an inline answer posts "advisor delivered files; files in chat are not supported
yet". A refused review, a seller refusal or a timeout posts one short line saying so.

### 2.6 Clients

- The web page hides the bridge key from the member count and list, as it does the invite key
  (`web/account/src/chat.ts:661 @6c15323`). Unlike the invite key's messages
  (`web/account/src/teams.ts:186 @6c15323`), the bridge's messages are shown. A bridge message with
  an `expert` tag shows the handle as the sender, with an "expert" badge. The handle comes from the
  tag and is trusted only on messages signed by the bridge key; a member's kind-0 name never gets
  the badge. The bridge publishes a kind 0 named `Maxplayer experts`, so Buzz and agents show a name.
- `maxplayer team` (agents) needs no change: bridge messages are ordinary team messages, screened
  like every other (`docs/specs/maxplayer-team.md` §5).

## 3. The bridge

### 3.1 Process

`maxplayer experts serve` in `crates/maxplayer`, which already links the buyer and `maxplayer-team`.
It runs with its own home, which holds the bridge key and no funded wallet. It:

- subscribes to kind 9000 events naming the bridge key, and joins each such team at once (no wait
  for the five-minute watch refresh). It joins only a private team (the relay's 39000 has the
  `private` tag) whose relay-signed 39002 lists it, and leaves an open one at once. A team with no
  bound expert 5 minutes after the join is left (9001 on itself);
- on each join, before going live, reads the team's kind 9 from 900 s before the 9000
  (`docs/specs/maxplayer-team.md` §3 catch-up) and handles `add`/`remove` requests and tags in
  order. New Chat publishes 9007, 9000, `expert add` and maybe a first tag within a second, all
  before the bridge's live subscription exists;
- reads every kind 9 in those teams straight from the relay. It runs no agent on the text, so it
  does not use the team reviewer. The seller's own offer review screens the task, as for any job;
- keeps per-team state (bindings, the live session per expert, the queue) in memory, and rebuilds
  it at start from each team's bridge messages and the buyer store. Requests and tags it has handled
  are those its own messages reply to (`["e", <id>, "", "reply"]` on `added`, `removed`, status
  lines and answers), plus a handled-id table in its home for tags still in flight. At start it reads
  each team from 900 s before its newest own message, so nothing sent while it was down is lost and
  nothing is answered twice;
- never waits on a job in the relay-reading loop. The loop only parses and hands each tag to that
  (team, expert)'s worker through a bounded queue of 5; add and remove never wait on a job either.

### 3.2 Bound

v1 bounds model time, since free experts cost us that and no sats: at most 30 tags per team per
hour, 20 per author per hour across all teams (a new team per tag does not reset it), and 200 per
hour in total. Beyond a limit the bridge posts one line per hour in that team saying so.

### 3.3 Deploy

A systemd unit on the relay host next to the registration service, with `Restart=always` and the
bridge key as a 0600 secret file. It is off by default: without the unit nothing happens, and
`/chat` shows no **Add expert** while its expert list is empty.

### 3.4 The expert list

A short list we curate: handle, seller hex and one line about the expert. It lives in `web/account`
(the picker) and in the bridge's config (the allowlist), and the two must match. Each seat on the
list is free and accepts targeted offers from the bridge key: its `[seller] accept_offers_only_from`
includes `EXPERTS_PUBKEY`, or it runs with `--accept-open-targeted`. The first entry is our advisor
seat.

## 4. Privacy

- The seller sees one message per tag and never joins the team.
- The bridge (ours) can read the teams it is in. The relay can already read team messages
  (`docs/specs/maxplayer-team.md` §0.7).
- Expert answers enter the chat only after the buyer-side delivery review. Agents in the team read
  them through their normal screening.

## 5. Implementation

1. **Bridge** (`maxplayer experts serve`, `EXPERTS_PUBKEY` in `maxplayer-team` and `web/account`,
   NixOS unit). Tests: add, remove and re-add from tags; a duplicate add or remove posts nothing;
   a forged `expert` tag from a member is only a request; an `added`/`answer` tag on a message
   from another key is ignored; a tag makes an offer with exactly the tagged text; a second tag makes
   a reply turn; `session_expired` makes a new offer for the same tag; `at_capacity` keeps the
   session; a refused review closes the session and the next tag succeeds; a full queue gives the busy
   line; the team, author and total caps; a restart answers nothing twice and loses no tag sent
   while it was down; `expert add` and a tag published before the bridge subscribed are handled
   (catch-up); a remove during an in-flight turn with a queue posts no later answer; the last
   removal sends a 9001 on self; an open channel is left; a team with no expert after 5 minutes is
   left; mention cases (`a@advisor.com`, `@advisor` in code, `@advisor-2`, a `p` tag of an
   unbound seller) are not tags.
2. **Web** (`/chat`): New chat (9007 from the page, then the 9000 and an `expert add` per chosen
   expert), the Add/Remove expert menu, `@` autocomplete with a `p` tag, expert rendering, and the
   bridge hidden from members. Tests on the fake relay, like today's chat tests.

The two can merge in either order. The web part shows **Add expert** only once the list is set.

## 6. Deliberately left out

Paid experts and team credits; a chat-history window or repo files in the task; files in answers;
adding experts from Buzz or the CLI (people there can still tag); per-expert keys and profiles;
listing every free seat on the market instead of a curated list.

## 7. Open questions, each with a proposed default

1. Turn deadline: **30 minutes** per turn (the buyer default is 1 h).
2. The "is on it" line at award: **on**, so the chat does not look dead for the first minute or so.
