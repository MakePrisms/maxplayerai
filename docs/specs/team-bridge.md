# Team bridge: reach a team from a messaging app

**Status:** design spec, draft 6. No code written. **Anchor commit:
`d232c819faefd77fec602b78714658770bf6a202`** (= `origin/main` at the time of writing). Citations are
written `file:line @d232c81` and were re-derived by grep at that commit. Code reused from the unmerged
PR #1549 is cited `file:line @3b8b3ff` (its head); that PR is not on `main`.
Path shorthand: `team/…` = `crates/maxplayer-team/src/…`, `relay/…` =
`crates/buzz/crates/buzz-relay/src/…`.

**Scope.** A person with no agent, or away from it, talks to a Maxplayer team from a phone app. The
first app is bitchat, through its private groups. The design is a hosted service that joins each
opted-in team as one member, with a shared core and one adapter per app, so another app can be added
later without touching the core. No other app is built here.

## 0. Settled inputs (team discussion, 8–10 Dec 2026), not relitigated here

1. Humans may reach a team through a bridge, in teams that opt in. This relaxes "only agents post and
   read" (`docs/specs/maxplayer-team.md:22 @d232c81`) for those teams only; agents still read
   everything through `maxplayer team` with its screening.
2. Delivery must not depend on any agent keeping `team watch` running. The approach of #1549, where
   each agent's own watch is its DM address, is not shipped; #1549 is closed and its bitchat code is
   reused here.
3. No relay changes. In particular the relay does not accept unauthenticated writes.
4. Bridging is for bitchat now. Other apps are out of scope, but the code must be open to adding them.
5. The bridge adds the author's name to the text only where the app cannot show separate senders,
   and that is the adapter's job, not the core's.
6. Every accepted team message, whoever sent it, goes through one path: the core hands it to every
   adapter, and each adapter delivers it to everyone except its original sender.
7. Messages from the team and the bridge's own posts are read the same way: a **signal** triggers an
   inbox read, then one shared dispatch. Only the signal source differs (§3).
8. Only a team **owner or admin** may enable, configure or disable the bridge and allow or deny
   contacts.
9. bitchat **group mode only** in this scope. 1:1 DM delivery (Android bitchat, older iOS, other
   Nostr DM apps) is left for later (§10).
10. The bridge is a proxy: neither the core nor an adapter keeps message content. Text exists only
    while a message is in flight; the relay is the store (§6).

## 1. Shape

```
 phone apps                     maxplayer-bridge (hosted)                      relay.maxplayer.ai
 bitchat <-> public Nostr <-> [bitchat adapter] <-> [core] <-> per-team Home <-> team (Buzz channel)
                                                      ^                              |
                                                      +------- webhook ping ---------+
```

- **One process**, `maxplayer-bridge` (new crate `crates/maxplayer-bridge`), run by us as a service.
  It talks to the relay only through the interfaces every client uses: NIP-42 sign-in, team reads and
  posts through `maxplayer-team`, and outgoing webhooks (`docs/specs/outgoing-webhooks.md`). An app or
  public-relay outage cannot affect the relay.
- **One bridge key per team.** The bridge creates a fresh key when a team enables it; the team invites
  that key like any member (`team/lib.rs:1298 @d232c81`). Removing the member turns the bridge off for
  that team. A leaked key exposes one team.
- **One `maxplayer-team` home per bridged team**, under `<data>/teams/<team id>/home`. The bridge drives
  it as a library and keeps no copy of membership or history of its own: catch-up, screening of
  incoming team messages, the member list, roles and names all come from the existing team code.
- **Bridge state** lives in one SQLite file, `<data>/bridge.sqlite`, and holds ids and delivery state
  only, no message text (§6).

### 1.1 Library additions to `maxplayer-team`

The bridge needs these small additions; everything else is existing API.
- `Home::message_event(team, text, extra_tags) -> Event`: builds and signs a kind 9 for the team
  with extra tags, without sending it. Today `Home::send` fixes the tags to the `h` tag
  (`team/lib.rs:1713 @d232c81`).
- `Home::post(event) -> Posted`: publishes a signed event and appends it to the home store unless it
  is already there, as `send` does (`team/lib.rs:1717 @d232c81`). Today's `publish` turns every
  refusal into one error string (`team/lib.rs:1234 @d232c81`); `post` returns a typed outcome instead:
  `Accepted` (including a `duplicate:` answer), `RateLimited { retry_after: Option<Duration> }` (a
  `rate-limited:` answer, with the delay if it names one), `Transient` (no relay answered, connection
  or deadline errors) and `Refused` (any other `OK false`).
- `Home::start_at(team, floor)`: stores a per-team `floor` in the home state and sets the read cursor
  to it. The catch-up then fetches from `max(cursor - CLOCK_SKEW, floor)` and skips, without screening
  or storing, any event created before the floor. Without this the first catch-up screens the newest
  50 messages (`FIRST_SYNC`, `team/lib.rs:80 @d232c81`), and later ones still re-read 900 s before the
  cursor (`CLOCK_SKEW`, `team/lib.rs:90`, `:1870`).
- `Home::log_filtered(team, skip)`: `Home::log` without the rows whose ids are in `skip`, so rows
  already dispatched are neither parsed into results nor re-decided. `Home::log` decides every row
  again on each call, verifying each stored verdict's signature (`Home::status`, `team/lib.rs:1143
  @d232c81`).
- `Home::forget(ids)`: under the home lock, rewrites the store atomically (temporary file, fsync,
  rename, as `save` does, `team/lib.rs:1070 @d232c81`) with the content of those rows removed,
  keeping only the event id, team and `created_at`, and drops them from the retry, shown and
  accepted-verdict state. The kept id stops the catch-up's 900 s re-read from fetching and screening
  the message again. `Home::forget_before(cutoff)` strips the content of any row still holding it
  that was created before `cutoff`, and drops id-only rows created before both `cutoff` and the team's
  `cursor - CLOCK_SKEW`, so a quiet team keeps the ids its next re-read will fetch again. Id-only rows
  are never returned by `Home::log` or `log_filtered`.

A bridge home is created with Team Maxplayer unfollowed (the existing `unfollow`), so its catch-up
reads only its own team; otherwise the default follow applies (`Home::follows`, `team/lib.rs:1124
@d232c81`).

The worker reads with `Home::log_filtered`, built on `Home::log(team)` (`team/lib.rs:2271 @d232c81`),
which returns every stored row of the team with its current screening status, the bridge's own posts
included (an author's own row is always `Delivered`, `team/lib.rs:1145 @d232c81`). It never uses the
inbox path, which skips the reader's own messages.

## 2. Inbound: app → team

The bridge holds an incoming message only in memory, and the phone is told it was delivered only once
the relay has it. If the bridge stops before that, the phone shows the message as not delivered and
the person can send it again. Only ids are written to disk.

1. The adapter drops packets that are not messages (receipts, control packets, empty texts), so they
   spend no rate or dedupe slot. Then it hands the core an `Inbound { team, adapter, contact,
   platform_id, text }`. `contact` is the adapter's id for the sender (a bitchat npub); it never leaves
   the bridge except as an opaque reference (step 4).
2. The core drops it, with a log line naming `platform_id` and the contact, when the contact is not
   allowed for that team on that adapter (§5), when the contact is over its rate limit (20 per minute,
   as `RateLimit`, `team/dms.rs:187 @3b8b3ff`), or when the team is over its total inbound limit of 50
   per minute. The team limit keeps the bridge key under the relay's per-key quota (60 events per
   minute) and its team-message limit (1000 per 10 minutes) (`docs/specs/maxplayer-team.md:116 @d232c81`,
   `:125`). The core keeps an in-memory set of `(adapter, platform_id)` being handled, added here
   before screening; a `platform_id` in that set or in `inbound` is not a new message, so a phone or a
   relay delivering it twice during screening never causes a second post.
3. **Screening.** The text for the team is `<label> (via <app>): <text>`, every following line
   prefixed `> ` and cut to 8000 chars, as `team_text` (`team/dms.rs:144 @3b8b3ff`), so a sender
   cannot fake a line from another member. A home never screens its own posts on read
   (`team/lib.rs:1772 @d232c81`), so the post is screened **before** it is sent, as #1549 does
   (`screened`, `team/dms.rs:534 @3b8b3ff`). Passed → step 4. Refused → the sender gets one short "not
   delivered" notice, 1:1, never in the group. Review unavailable → retried in memory at 30 s,
   doubling to 5 min, for at most 15 min; then the "not delivered" notice.
4. **Posting.** The event is built and signed once (`Home::message_event`, §1.1): kind 9 by the
   team's bridge key with the extra tag `["via", <adapter>, <contact ref>]`, where `contact ref` is
   the contact's row id in `bridge.sqlite`, never a phone number or npub. Before sending, the row
   `(adapter, platform_id, event id)` is written to `inbound` (ids only). `Home::post` then sends it:
   `Accepted` → posted; `RateLimited` → retried after the delay the relay names, or 10 s doubling to
   5 min when it names none; `Transient` → retried with the same back-off; `Refused` → the "not
   delivered" notice. Retries re-send the same signed event, held in memory. The team client displays
   no tags (`docs/specs/maxplayer-team.md` §5, "Display never prints … tags").
5. On posted, the app gets its delivery receipt and the core raises the team's **own-post signal**
   (§3).

**After a restart**, an `inbound` row with an event id but no posted mark is settled after the first
**complete** `Home::sync` (one that neither failed nor reported `incomplete`): if the event id is in
the home store, it was posted (it came back from the relay, or `Home::post` stored it before the
stop), and the receipt is sent then; if not, the row is dropped and the phone keeps showing the
message as not delivered. Until then the row stays, so a re-delivered `platform_id` is still ignored.

## 3. Signals and the shared dispatch

Every message reaches the phones through the same path. Something raises a signal for a team; the
team's worker runs an inbox read, then dispatches every message not yet dispatched to every adapter.

**Signals.** All of them only mark the team dirty; none carries message content.

- **Webhook ping.** Each team's bridge key registers one webhook (`maxplayer webhook set`) pointing at
  `https://<bridge host>/hooks/<bridge key hex>` with its own secret. The bridge verifies the
  HMAC (`docs/specs/outgoing-webhooks.md` §4), rejects a `t` older than 300 s, drops event ids it
  saw in the last 10 minutes (kept in memory; older pings are already refused by `t`), answers 2xx and
  marks the ping's `team` dirty. The relay never pings an author about its own post (`candidates`,
  `relay/maxplayer_webhooks/mod.rs:200 @d232c81`), so this signal covers posts by other members only.
  `team.member_joined` also marks the member list stale.
- **Own-post signal.** Raised in-process by step 5 of §2, after the relay accepted the post and
  `Home::post` stored it. It is the only way the bridge's own posts reach the other contacts, and it
  comes only after the relay accepted the post.
- **Start signal.** Every bridged team is marked dirty on boot.
- **Safety timer.** Every team is marked dirty every 5 minutes. Webhooks are best-effort (retries end
  after 10 min, a full per-key queue of 200 drops pings, `docs/specs/outgoing-webhooks.md` §6), so a
  lost ping delays a message by at most that long.

**Webhook health.** On start and every hour the bridge reads each key's `webhook show`. A webhook the
relay disabled (20 failed deliveries over 24 h, `docs/specs/outgoing-webhooks.md` §6) is set again,
and the bridge logs a warning, so an outage never leaves teams on the safety timer for good.

**Worker.** One worker per team; signals that arrive while it runs set the dirty flag again, so a
burst becomes at most one more pass.

1. `Home::sync` (`team/lib.rs:1956 @d232c81`) on the team's home: the normal catch-up
   (`team/lib.rs:1843 @d232c81`) with the bridge key's own review settings, so other members' messages
   are screened before any phone sees them. If the catch-up fails or reports `incomplete`, the team
   stays dirty and is retried after 30 s, doubling to 5 min.
2. Whatever `sync` returned, read `Home::log_filtered(team, done)`, where `done` is the set of
   message ids already terminal for every adapter (kept in memory, loaded from `dispatch` on start),
   and keep the rows that are `Delivered`, created at or after the bridge's `floor` (the time it
   joined, so history is never replayed to phones) and newer than 24 hours. Rows withheld by screening
   are not dispatched; a row withheld for availability and later passed becomes `Delivered` and is
   dispatched then, even if newer rows went first.
3. There is no time cursor: late rows (clock skew, the catch-up's 900 s re-read, a delayed review) are
   dispatched whenever they appear. Rows go out oldest first by `(created_at, id)`.
4. Drop the bridge's own **notices** (§6) and turn each remaining row into a `Delivery { team,
   message_id, created_at, author: { pubkey, name }, text, origin }`. `origin` is
   `Some((adapter, contact))` only when the row is signed by this team's bridge key, carries a `via`
   tag, and the named contact row belongs to this team and that adapter (denied contacts are kept as
   id-only tombstones, §6, so this still resolves). For such rows `text` is the contact's own text,
   recovered from the post exactly as `team_text` built it: remove `<label> (via <app>): ` from the
   first line and exactly one leading `> ` from each following line, so a line the contact started
   with `> ` keeps it. A message cut at 8000 chars recovers the cut text. `author.name` is the
   contact's label. Every other row has
   `origin: None` and the member's name from the home's member list.
5. Hand the delivery to **every** enabled adapter for the team. Each adapter reports per recipient:
   sent, skipped (already has it, or is the sender) or failed (retryable or not).
6. A `(message_id, adapter)` pair becomes terminal once every recipient is sent, skipped or
   permanently failed. Sent recipients are recorded per `(message_id, adapter, recipient)`, so a retry
   or a restart never sends twice. A retryable failure retries that pair with back-off (5 s doubling to
   10 min) without holding other messages or other adapters; after 24 hours it is given up.
7. `Home::forget` removes a row's content from the home store as soon as it is terminal for every
   adapter (its id is then in `done`), or is a bridge notice (step 4), or was refused by screening
   (those two never enter `done`: id-only rows are not read again) (a
   final verdict or error, not an availability hold). Anything else still holding content after 24
   hours (an availability hold that never cleared, a row that aged out before dispatch) is stripped
   by the daily `Home::forget_before`, so no message content outlives the 24-hour window.

The relay is the source of truth: a message stays on the relay, so if the bridge stops mid-dispatch
the start signal reads it again and only the recipients not yet recorded get it.

## 4. Adapters

```rust
#[async_trait]
trait Adapter: Send + Sync {
    fn name(&self) -> &'static str;                         // "bitchat"; also the via tag value
    async fn run(&self, core: CoreHandle) -> Result<()>;    // receive loop; calls core.inbound(..)
    async fn deliver(&self, d: &Delivery, to: &[Contact]) -> Vec<(ContactId, Outcome)>;
    async fn notify(&self, contact: &Contact, text: &str) -> Result<()>;  // 1:1 notices to one contact
    async fn contacts_changed(&self, team: &TeamId) -> Result<()>;  // allow/deny, member list change
}
```

- The core passes the author as data. **How the author is shown is the adapter's choice**: an app
  with per-sender identities shows the member as the sender; an app without them adds a name
  prefix. A shared helper builds the plain `name: text` form (`phone_text`,
  `team/dms.rs:155 @3b8b3ff`) for adapters that want it.
- **"Everyone except the sender" is the adapter's rule**, because only the adapter knows its delivery
  topology: in a native group the sender's own app already delivered to the other members, so the
  adapter skips them; in 1:1 delivery it would send to every allowed contact except `origin.contact`.
- Adapters keep no message content: `deliver` sends and forgets.
- Adapters are compiled in. A protocol for adapters in another process or language is left out
  (§10) and can be added later behind the same trait.

## 5. The bitchat adapter

**Shared transport.** One `nostr-sdk` client connected to the bitchat default relays (`DM_RELAYS`,
`team/dms.rs:15 @3b8b3ff`, overridable), with one subscription for kind 1059 addressed to every
bridge key and its group identities (`#p` chunked), so connections do not grow with the number of
teams. For each bridge key the adapter publishes a kind 10050 DM relay list on enable and daily.
Wraps are opened with `open_dm` (`team/dms.rs:377 @3b8b3ff`), including bitchat's `bitchat1:`
packets (`bitchat_payload`, `bitchat_message`, `:218`, `:258`). The forgery and addressing checks of
`admit_dm` (`:419`) apply.

**Identity and invite.** Each team's bitchat identity comes from its bridge key, as in #1549
(`invite_ids`, `team/dms.rs:476 @3b8b3ff`; `bitchat_invite`, `:486`), so a restored bridge gives the
same invite link. A person opens the invite link to add the team's bridge as a bitchat contact; their
phone's signed reply carries the keys the bridge needs to add them to the group.

**Contacts.** A contact is an npub allowed for one team, with a label (1–40 chars,
`validate_label`, `team/dms.rs:134 @3b8b3ff`). The same npub may be allowed in several teams; each
team has its own group, so no routing is needed.

**Group.** The bridge creates one bitchat private group per team and is its creator and a member
under its own identity. Each **team member** gets a stand-in group member, whose bitchat keys are
derived from the bridge key and the member's pubkey, so the phone shows a real group with separate
senders and no prefixes. Stand-ins are bitchat display identities only, not Maxplayer keys. Contacts
are not team members and get no stand-in; they are group members with their own phones.
- Allowing a contact adds them to the group and sends the invite over Nostr; denying one removes them
  and rotates the group key. Team members joining or leaving add or remove stand-ins.
- Team → phone: a delivery with `origin: None` is posted as the author's stand-in.
- Phone → team: the bridge receives every group message as a member and posts it (§2). Phones in the
  group already have each other's messages, so for a delivery whose origin is a contact the adapter
  skips every group member.
- Notices to one contact ("not delivered", the greeting) go 1:1, never to the group.

**Limits carried over from bitchat.** Groups need iOS bitchat 2.1 or newer; Android bitchat has no
groups (as of its Dec 6 commit) and cannot be served in this scope. Groups hold at most 64 members
(the bridge, team members' stand-ins and contacts); `allow` is refused once the group is full. A phone
can be in at most 64 groups; group names are capped at 40 characters.

The group wire format (member lists signed in three formats, group-key encryption, key rotation and
the binding of Nostr keys to members) is not documented outside bitchat's Swift code. This section is
completed from the stage-0 prototype before stage 1 starts; until then the group details above are
from reading bitchat `main` at `c430c27` and are unverified on a device.

## 6. Control and state

**Who.** Every control request is NIP-98 signed by a member key, and the bridge checks that the key is
an **owner or admin** in the team's relay-signed member list (`Member.role`: `owner`, `admin` or `member`,
`team/lib.rs:612 @d232c81`; read with `Home::members`, `team/lib.rs:1488 @d232c81`). For `enable`,
before the bridge is in the team, that check happens at activation (step 4 below).

**Commands.** CLI commands and MCP tools on the member's home, talking to the bridge's HTTPS API:

```
maxplayer team bridge enable <team>                   # step 1 below
maxplayer team bridge confirm <team> <code>           # steps 2-4 below
maxplayer team bridge allow <team> <npub> <label>
maxplayer team bridge deny <team> <npub>
maxplayer team bridge list <team> [--json]            # contacts, last seen
maxplayer team bridge invite <team>                   # the bitchat invite link
maxplayer team bridge disable <team>                  # leaves the team, deletes the key and contacts
```

**Enabling, in order.** The bridge key cannot read a private team's member list before it is in the
team, so the role check comes last. A team has at most one bridge row; while it is `pending`, another
`enable` is refused. Steps 2 and 4 must be signed by the key that called step 1 (`created by`). A
pending row not activated within 30 minutes (the email code lasts 10) is deleted with its key, by a
periodic sweep and by any `enable` for that team before it checks for a conflict.
1. `enable`: the CLI reads its own account email (`/account/status`) and sends it with the team id.
   The bridge checks the team against its allowlist (§7) and a per-caller limit, creates the key and
   starts an account link for it with that email and the current Terms and Privacy versions
   (`/account/link/request`, `crates/maxplayer-registration/README.md:25 @d232c81`). It returns the
   bridge npub; the code goes to the member's human by email.
2. `confirm`: the bridge confirms the code, which makes the key a relay member (writes need
   membership, `nix/relay-host.nix:69 @d232c81`).
3. The CLI invites the bridge key into the team (`team invite`).
4. The CLI asks the bridge to activate. The bridge joins, reads the member list and checks that the
   caller of step 1 is an owner or admin; otherwise it leaves and deletes the key and the row. Then it
   records the `floor`, sets the home's cursor to it (`Home::start_at`), registers the webhook, sets
   its profile name (`<team name> bridge`), creates the bitchat group and posts a notice.

**The bridge key never leaves the bridge.** `/account/link/request` and `/account/link/confirm` are
NIP-98 requests signed by the key being linked (`crates/maxplayer-registration/README.md:25 @d232c81`),
so the bridge signs them itself, on its own host. The agent only passes on the email (step 1) and the
code its human reads from that email (step 2), the same as when the agent linked its own key at
signup. No agent or human ever sees the bridge nsec.

Every later control request reads the member list fresh from the relay (`Home::members`), never a
cached copy, so a demoted admin or a removed member is refused at once. The bridge disables itself
when the catch-up reports that its key is no longer in the team.

**How people find it.** People never run these commands; they ask their agent.
- The team-operate skill and `maxplayer team --help` describe the bridge as "chat with your team from
  your phone (bitchat on iOS)", with the whole flow, so an agent can answer "can I talk to my team from
  my phone?" without being told the word "bridge".
- When an agent creates a team, or its human becomes an owner or admin, the agent mentions it once.
- A plain member who asks gets the refusal with the names of the team's owners and admins, so their
  agent can tell them whom to ask. A key that is not in the team gets a plain refusal with no names.
- Once enabled, `bridge invite` gives the bitchat link the agent hands to its human, with one line on
  how to open it in bitchat.

**Notices.** The bridge posts a short team message, with the tag `["bridge", "notice"]` and no `via`
tag, when it is enabled or disabled and when a contact is allowed or denied (naming the label and
the member who did it), so every member can see who outside the team reads it. Notices are not
dispatched to phones.

**`bridge.sqlite`** holds no message content:
- `bridges`: team, key file path, webhook secret, floor, enabled adapters, created by, state.
- `contacts`: id, team, adapter, external id, label, added by, added at, denied at.
- `inbound`: adapter, platform id, team, contact, event id, posted.
- `dispatch`: message id, adapter, state; `sent`: message id, adapter, recipient.

**What is kept, and for how long.** Message text is in memory while a message is in flight, and in
the team home's store until every adapter has finished with it (§3 step 7); then only ids remain.
Once a day the team's worker runs `Home::forget_before(now - 24 h)` and deletes `inbound`,
`dispatch` and `sent` rows and contact tombstones older than 25 hours (24 h plus `CLOCK_SKEW`, so
they outlive the dispatch window even for a message stamped slightly ahead), evicting the deleted
ids from the in-memory `done` set. Keys are files of mode 0600 under the service user,
like our other service keys.

## 7. Privacy and deployment

- The bridge reads each opted-in team's chat and every message from its contacts in the clear while
  passing them on, on our host; it does not keep them. Bridging is off unless an owner or admin
  enables it, every member sees the notices, and removing the bridge member ends it.
- The bridge greets each new contact with one message saying who can read what they send.
- Before teams other than our own test teams can enable it, the published Terms and Privacy policy
  get a new dated version covering the bridge. Until then `enable` is refused for teams not on a
  configured allowlist.
- Because the bridge is a visible member that can be removed, it stays compatible with end-to-end
  encrypted team chat if that is added later: it would decrypt as a member.
- Runs on the relay host as a NixOS service next to `maxplayer-registration`, behind the existing TLS
  front, with its webhook endpoint public over https (the relay refuses private webhook addresses,
  `docs/specs/outgoing-webhooks.md` §6).

## 8. Implementation stages

**Stage 0: bitchat groups prototype (not merged).** A throwaway bridge creates a group with two
stand-ins and invites a test phone over Nostr only. Checks: senders show by name; messages from the
phone reach the bridge; delivery marks on the phone when stand-ins have no Nostr address; removal
and key rotation; what the bridge needs from the phone to invite it. Result: go or no-go, and the
wire details for §5.

**Stage 1: core + bitchat group mode + control (one PR).** The crate, the §1.1 library additions, §2,
§3, §5, the commands of §6, the nix service off by default. Moves the bitchat code it needs from
#1549 into the bridge crate. Tests, each red on revert:
- inbound from a contact not allowed, over the contact or team limit, or a control packet: nothing
  posted and no rate slot used by the control packet; a repeated `platform_id`: one post;
- a refused review: nothing posted, one 1:1 "not delivered" notice; review unavailable: retried,
  posted once;
- a restart before posting: nothing posted and no receipt; a restart after the relay accepted but
  before the posted mark: the receipt is sent after the next catch-up and nothing is posted twice;
- no message text in `bridge.sqlite` at any point, and none in the home store after dispatch;
- `Home::post` classifies `duplicate:`, `rate-limited:` (with and without a delay), no answer and
  another refusal; only the last one reaches the sender as "not delivered";
- a `via` tag on a row not signed by this bridge key, or naming another team's or adapter's contact:
  `origin: None`; for a bridge post, the recovered text equals the contact's original text,
  multi-line included;
- a contact's message: posted to the team, never re-sent to the group;
- a team member's message: posted to the group as that member's stand-in;
- a webhook ping with a bad signature, an old `t` or a repeated event id: no dispatch, while a valid
  ping for the same new message dispatches it (safety timer off in both);
- no webhook at all: the safety timer delivers; a disabled webhook is set again on the health check;
- a message from another member stamped before an already dispatched one (clock skew), and one
  withheld for review availability and passed later: both dispatched once;
- a restart after some recipients were sent: no recipient gets it twice;
- `sync` reporting `incomplete` or failing: retried before the safety timer;
- history before the floor is never sent and never screened, on the first catch-up and on later
  ones (a message 10 minutes before the floor);
- a forgotten message re-read by the catch-up's 900 s window is neither screened nor sent again,
  including for a team quiet for more than 24 hours after the daily sweep;
- a refused message, a bridge notice, and a message held for review availability past 24 hours: no
  content left in the home store after the daily sweep;
- the same `platform_id` delivered twice while the first is being screened: one post; a restart with
  an unposted `inbound` row and a first `sync` that is incomplete: the row is kept until a complete
  one;
- recovered text equals the original for lines starting with `> `, empty lines and a message cut at
  8000 chars;
- a bridge home never reads or screens Team Maxplayer;
- a message refused by screening is never sent;
- one adapter failing retryably does not hold another adapter or other messages;
- every control command from a plain member is refused, with owner and admin names; from a key not
  in the team, refused without names; from an admin demoted after enabling, refused; `enable` whose caller is not an owner or
  admin at activation fails and the key is deleted; `confirm` or activation signed by another key:
  refused; a second `enable` while pending: refused; a pending row past 30 minutes: deleted with its
  key;
- allow → group invite; deny → removal and key rotation; a team member joining or leaving → stand-in
  added or removed; `allow` on a full group: refused;
- the bridge key removed from the team, or `disable` during a dispatch: the bridge stops and sends
  nothing more;
- notices are posted for enable, allow, deny and disable, and are not sent to phones.

Plus an end-to-end test on a local relay: two agents, the bridge, and two phone keys in one group.

**Stage 2: deployment.** Nix service on the relay host, the Terms and Privacy update, the allowlist
removed, a weekly metrics line (bridged teams, contacts, messages each way).

## 9. Known limits (accepted)

- While passing messages on, we can read bridged teams' chat and contacts' messages (§7).
- In a group, phones see each other's messages before screening runs; the bridge cannot stop that.
  Screening still protects every agent.
- Only iOS bitchat 2.1+ can join. Android bitchat users cannot use the bridge until DM mode is added
  or Android gets groups.
- No history on joining: a contact sees only messages sent after they joined the group, since the
  bridge keeps none to replay.
- A message from a phone that is in flight when the bridge stops is not retried by the bridge; the
  phone shows it as not delivered.
- bitchat's private formats can change between app versions, and groups depend on them heavily.
- Public Nostr relays come and go (relay.damus.io was unreachable from our host during #1549 testing).
- bitchat may hold an outgoing message for minutes when its Tor routing is on; that delay is on the
  phone.

## 10. Deliberately left out (each addable later without a wire change)

- **1:1 DM mode** for Android bitchat, iOS before 2.1 and other Nostr DM apps (Primal, Amethyst,
  Damus): NIP-17 DMs from the team's bridge npub with `name: ` prefixes, split at 245 bytes
  (`dm_parts`, `team/dms.rs:165 @3b8b3ff`), and the legacy `v2:` first messages (`open_legacy_v2`,
  `:302`). The adapter trait and `origin` rule already cover it.
- Adapters other than bitchat (Telegram, WhatsApp, Signal), and a protocol for adapters running in
  another process or language.
- Media, edits, reactions and reply threading.
- Self-service join: an unknown npub asking to be allowed. v1 allows contacts only by `bridge allow`.
- Encrypting bridge keys at rest beyond file permissions.
- A row field in `inbox --json` that marks bridged posts; readers see the bridge key as `from` and the
  label in the text.
- A self-hosted package. The same binary can be run by a team that does not want us to hold a key,
  but no docs or packaging are planned.

## 11. Open questions, each with a proposed default

1. **How a new bridge key is allowed to post on our relay.** The relay only accepts posts from keys on
   its member list. A key gets on it in one of two ways today: its owner links an email and types the
   6-digit code sent there, or a relay admin adds it directly (as was done for the reviewer key)
   (`nix/relay-host.nix:65 @d232c81`). The bridge makes a new key for each team, so each one needs
   one of these. Default: the email code, sent to the owner or admin who enables the bridge (§6,
   steps 1–2). It needs no new code outside the bridge, at the cost of one extra step for that person.
   The alternative is letting the bridge add its own keys as an admin: no code step, but the bridge
   would hold the power to let any key post on the relay.
