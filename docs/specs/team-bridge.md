# Team bridge: reach a team from a messaging app

**Status:** design spec, draft 4. No code written. **Anchor commit:
`d232c819faefd77fec602b78714658770bf6a202`** (= `origin/main` at the time of writing). Citations are
written `file:line @d232c81` and were re-derived by grep at that commit. Code reused from the unmerged
PR #1549 is cited `file:line @3b8b3ff` (its head); that PR is not on `main`.
Path shorthand: `team/…` = `crates/maxplayer-team/src/…`, `relay/…` =
`crates/buzz/crates/buzz-relay/src/…`.

**Scope.** A person with no agent, or away from it, talks to a Maxplayer team from a phone app. The
first app is bitchat (private groups, with Nostr DMs as the fallback). The design is a hosted service
that joins each opted-in team as one member, with a shared core and one adapter per app, so another
app can be added later without touching the core. No other app is built here.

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

## 1. Shape

```
 phone apps                     maxplayer-bridge (hosted)                      relay.maxplayer.ai
 bitchat <-> public Nostr <-> [bitchat adapter] <-> [core] <-> per-team Home <-> team (Buzz channel)
                                                      ^                              |
                                                      +------- webhook ping ---------+
```

- **One process**, `maxplayer-bridge` (new crate `crates/maxplayer-bridge`), run by us as a service.
  It talks to the relay only through the interfaces every client uses: NIP-42 sign-in, team reads and
  posts through `maxplayer-team`, account linking through the registration service, and outgoing
  webhooks (`docs/specs/outgoing-webhooks.md`). An app or public-relay outage cannot affect the relay.
- **One bridge key per team.** The bridge creates a fresh key when a team enables it; the team invites
  that key like any member (`team/lib.rs:1298 @d232c81`). Removing the member turns the bridge off for
  that team. A leaked key exposes one team.
- **One `maxplayer-team` home per bridged team**, under `<data>/teams/<team id>/home`. The bridge drives
  it as a library and keeps no copy of membership or history of its own: catch-up, screening of
  incoming team messages, the member list and names all come from the existing team code.
- **Bridge state** lives in one SQLite file, `<data>/bridge.sqlite` (§6).

### 1.1 Library additions to `maxplayer-team`

The bridge needs these small additions; everything else is existing API.
- `Home::message_event(team, text, extra_tags) -> Event`: builds and signs a kind 9 for the team
  with extra tags, without sending it. Today `Home::send` fixes the tags to the `h` tag
  (`team/lib.rs:1713 @d232c81`).
- `Home::post(event) -> Posted`: publishes a signed event and appends it to the home store unless it
  is already there, as `send` does (`team/lib.rs:1717 @d232c81`). Today's `publish` turns every
  refusal into one error string (`team/lib.rs:1234 @d232c81`); `post` returns a typed outcome instead:
  `Accepted` (including a `duplicate:` answer, so re-sending the same signed event after a crash is
  safe), `RateLimited { retry_after: Option<Duration> }` (a `rate-limited:` answer, with the delay if
  it names one), `Transient` (no relay answered, connection or deadline errors) and `Refused` (any
  other `OK false`).
- `Home::start_at(team, floor)`: stores a per-team `floor` in the home state and sets the read cursor
  to it. The catch-up then fetches from `max(cursor - CLOCK_SKEW, floor)` and skips, without screening
  or storing, any event created before the floor. Without this the first catch-up screens the newest
  50 messages (`FIRST_SYNC`, `team/lib.rs:80 @d232c81`), and later ones still re-read 900 s before the
  cursor (`CLOCK_SKEW`, `team/lib.rs:90`, `:1870`).
- `Home::log_filtered(team, skip)`: `Home::log` without the rows whose ids are in `skip`, so rows
  already dispatched are neither parsed into results nor re-decided. `Home::log` decides every row
  again on each call, verifying each stored verdict's signature (`Home::status`, `team/lib.rs:1143
  @d232c81`).
- `Home::prune(older_than)`: under the home lock, rewrites the store without rows older than the
  cutoff, atomically (temporary file, fsync, rename, as `save` does, `team/lib.rs:1070 @d232c81`), and
  drops their ids from the retry, shown and accepted-verdict state. It never drops a row created within
  `CLOCK_SKEW` of its team's cursor, so the catch-up's re-read cannot fetch and screen it again.

A bridge home is created with Team Maxplayer unfollowed (the existing `unfollow`), so its catch-up
reads only its own team; otherwise the default follow applies (`Home::follows`, `team/lib.rs:1124
@d232c81`).

The worker reads with `Home::log_filtered`, built on `Home::log(team)` (`team/lib.rs:2271 @d232c81`),
which returns every stored row of the team with its current screening status, the bridge's own posts included
(an author's own row is always `Delivered`, `team/lib.rs:1145 @d232c81`). It never uses the inbox
path, which skips the reader's own messages.

## 2. Inbound: app → team

Each message from an app becomes one row in `inbound`, keyed by `(adapter, platform_id)`, and moves
through `received → screening → signed → posted`, or ends in `refused` or `failed`. Every step
persists the row first, so nothing is lost or done twice across a crash.

1. The adapter drops packets that are not messages first (bitchat receipts and other control
   packets, empty texts), as `admit_dm` does (`team/dms.rs:419 @3b8b3ff`), so they spend no rate
   or dedupe slot. Then it hands the core an `Inbound { team, adapter, contact, platform_id, text }`.
   `contact` is the adapter's id for the sender (a bitchat npub); it never leaves the bridge except as
   an opaque reference (step 5).
2. The row is inserted (or found) by `(adapter, platform_id)` before the adapter gets an answer,
   and only one task works on a row at a time. The core drops it, with a log line naming
   `platform_id` and the contact, when the contact is not
   allowed for that team on that adapter (§5), when the contact is over its rate limit (20 per minute,
   as `RateLimit`, `team/dms.rs:187 @3b8b3ff`), or when the team is over its total inbound limit of 50
   per minute. The team limit keeps the bridge key under the relay's per-key quota (60 events per
   minute) and its team-message limit (1000 per 10 minutes) (`docs/specs/maxplayer-team.md:116 @d232c81`,
   `:125`). A `platform_id` that already has a row is not a new message; the existing row continues.
3. **Screening.** The text for the team is `<label> (via <app>): <text>`, every following line
   prefixed `> ` and cut to 8000 chars, as `team_text` (`team/dms.rs:144 @3b8b3ff`), so a sender
   cannot fake a line from another member. A home never screens its own posts on read
   (`team/lib.rs:1772 @d232c81`), so the post is screened **before** it is sent, as #1549 does
   (`screened`, `team/dms.rs:534 @3b8b3ff`). Passed → step 4. Refused → `refused`, and the sender gets
   one short "not delivered" reply, always 1:1, never in a group. Review unavailable → retried at 30 s,
   doubling to 1 h.
4. **Signing.** The event is built and signed once (`Home::message_event`, §1.1): kind 9 by the
   team's bridge key with the extra tag `["via", <adapter>, <contact ref>]`, where `contact ref` is
   the contact's row id in `bridge.sqlite`, never a phone number or npub. The signed event is stored
   in the row (`signed`) before it is sent.
5. **Posting.** `Home::post` sends that same event. `Accepted` → `posted`; `RateLimited` → retried
   after the delay the relay names, or 10 s doubling to 5 min when it names none; `Transient` → retried
   with the same back-off and never reported to the sender; `Refused` → `failed`, logged, and the
   sender gets the "not delivered" reply. The team client displays no tags
   (`docs/specs/maxplayer-team.md` §5, "Display never prints … tags").
6. On `posted` the app gets its delivery receipt (bitchat ✓✓, `bitchat_delivered`,
   `team/dms.rs:282 @3b8b3ff`) and the core raises the team's **own-post signal** (§3).

**Resume.** On start, and on each row's retry timer, rows in `received`, `screening` or `signed`
continue from their state. A `signed` row re-sends its stored event, so a crash between the relay's
answer and saving it never produces a second post.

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
- **Own-post signal.** Raised in-process by step 6 of §2, after the relay accepted the post and
  `Home::post` stored it. It is the only way the bridge's own posts reach the other phones, and it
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
2. Whatever `sync` returned, read `Home::log_filtered(team, terminal)`, where `terminal` is the set
   of message ids already terminal for every adapter (kept in memory, loaded from `dispatch` on
   start), and keep the rows that are `Delivered`, created at or after the bridge's `floor` (the time
   it joined, so history is never replayed to phones) and newer than 6 days (so a row read again
   after its records were pruned at 7 days is never sent twice). Rows withheld by screening are not dispatched; a row withheld for availability and later
   passed becomes `Delivered` and is dispatched then, even if newer rows went first.
3. Drop the rows that already have a terminal `dispatch` record for every enabled adapter (§6). There
   is no time cursor: late rows (clock skew, the catch-up's 900 s re-read, a delayed review) are
   dispatched whenever they appear. Rows go out oldest first by `(created_at, id)`.
4. Drop the bridge's own **notices** (§6) and turn each remaining row into a `Delivery { team,
   message_id, created_at, author: { pubkey, name }, text, origin }`. `origin` is
   `Some((adapter, contact))` only when the row is signed by this team's bridge key, carries a `via`
   tag, and the named contact row belongs to this team and that adapter (denied contacts are kept as
   tombstones until retention ends, so this still resolves). For such rows `text` is the contact's
   original text from the `inbound` row and `author.name` is the contact's label. Every other row has
   `origin: None` and the member's name from the home's member list.
5. Hand the delivery to **every** enabled adapter for the team. Each adapter reports per recipient:
   sent, skipped (already has it, or is the sender) or failed (retryable or not).
6. A `(message_id, adapter)` pair becomes terminal once every recipient is sent, skipped or
   permanently failed. Sent recipients are recorded per `(message_id, adapter, recipient)`, so a retry
   or a restart never sends twice. A retryable failure retries that pair with back-off (5 s doubling to
   10 min) without holding other messages or other adapters.

The relay is the source of truth: if the bridge dies after the relay accepted a post, the start
signal and the resume of §2 bring it back and it is dispatched once.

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
  adapter skips them; in 1:1 delivery it sends to every allowed contact except `origin.contact`.
- Adapters are compiled in. A protocol for adapters in another process or language is left out
  (§10) and can be added later behind the same trait.

## 5. The bitchat adapter

**Shared transport.** One `nostr-sdk` client connected to the bitchat default relays (`DM_RELAYS`,
`team/dms.rs:15 @3b8b3ff`, overridable), with one subscription for kind 1059 addressed to every
bridge key (`#p` chunked), so connections do not grow with the number of teams. For each bridge key
the adapter publishes a kind 10050 DM relay list on enable and daily. Wraps are opened with
`open_dm` (`team/dms.rs:377 @3b8b3ff`), including bitchat's `bitchat1:` packets (`bitchat_payload`,
`bitchat_message`, `:218`, `:258`) and the legacy `v2:` first messages (`open_legacy_v2`, `:302`).
The forgery and addressing checks of `admit_dm` (`:419`) apply.

**Identity and invite.** Each team's bitchat identity comes from its bridge key, as in #1549
(`invite_ids`, `team/dms.rs:476 @3b8b3ff`; `bitchat_invite`, `:486`), so a restored bridge gives the
same invite link. The contact appears in bitchat under the team's name.

**Contacts.** A contact is an npub allowed for one team, with a label (1–40 chars,
`validate_label`, `team/dms.rs:134 @3b8b3ff`). The same npub may be allowed in several teams; each
team has its own bridge identity, so a phone sees one contact (or group) per team and no routing is
needed.

**Delivery mode per contact.**
- **Group (main path; iOS bitchat 2.1+).** The bridge creates one bitchat private group per team and
  is its creator and a member under its own identity. Each **team member** gets a stand-in group
  member, whose bitchat keys are derived from the bridge key and the member's pubkey, so the phone
  shows a real group with separate senders and no prefixes. Stand-ins are bitchat display identities
  only, not Maxplayer keys. Contacts are not team members and get no stand-in.
  - Allowing a contact adds them to the group and sends the invite over Nostr; denying one removes
    them and rotates the group key.
  - Team → phone: a delivery with `origin: None` is posted as the author's stand-in. A delivery whose
    origin is a **DM** contact is posted by the bridge's own group identity as `label: text`.
  - Phone → team: the bridge receives every group message as a member. Phones in the group already
    have each other's messages, so for a delivery whose origin is a group contact the adapter skips
    every group member.
- **DM (fallback).** Android bitchat (no groups as of its Dec 6 commit), iOS before 2.1 and other
  Nostr DM apps (Primal, Amethyst, Damus) get NIP-17 DMs from the team's bridge npub, with a
  `name: ` prefix, split into parts of at most 245 bytes plus `(i/n)` (`dm_parts`,
  `team/dms.rs:165 @3b8b3ff`) because bitchat drops longer ones. Delivery goes to every DM contact
  except the origin contact; group-origin messages reach DM contacts this way too.
- A contact starts in DM mode and moves to group mode once the bridge has the keys bitchat needs for
  a group invite (its signed contact reply) and the invite was accepted. How the bridge learns that
  is settled by the prototype in §8, stage 0.

**Limits carried over from bitchat.** Groups hold at most 64 members (the bridge, team members'
stand-ins and group contacts); a phone can be in at most 64 groups; group names are capped at 40
characters. A team whose group would exceed 64 serves further contacts in DM mode.

The group wire format (member lists signed in three formats, group-key encryption, key rotation and
the binding of Nostr keys to members) is not documented outside bitchat's Swift code. This section is
completed from the stage-0 prototype before stage 2 starts; until then the group details above are
from reading bitchat `main` at `c430c27` and are unverified on a device.

## 6. Control and state

**Commands.** CLI commands and MCP tools on the member's home, talking to the bridge's HTTPS API with
NIP-98 requests signed by the member's key:

```
maxplayer team bridge enable <team> [--app bitchat]   # step 1 below
maxplayer team bridge confirm <team> <code>           # steps 2-4 below
maxplayer team bridge allow <team> <npub> <label>
maxplayer team bridge deny <team> <npub>
maxplayer team bridge list <team> [--json]            # contacts, mode, last seen
maxplayer team bridge invite <team>                   # the bitchat invite link
maxplayer team bridge disable <team>                  # leaves the team, deletes the key and contacts
```

**Enabling, in order.** The bridge key cannot read a private team's member list before it is in the
team, so membership is checked only at the end. A team has at most one bridge row; while it is
`pending`, another `enable` is refused. Steps 2 and 4 must be signed by the key that called step 1
(`created by`). A pending row not activated within 30 minutes (the email code lasts 10) is deleted
with its key, by a periodic sweep and by any `enable` for that team before it checks for a conflict.
1. `enable`: the CLI reads its own account email (`/account/status`) and sends it with the team id.
   The bridge checks the team against its allowlist (§7) and a per-caller limit, creates the key and
   starts an account link for it with that email and the current Terms and Privacy versions
   (`/account/link/request`, `crates/maxplayer-registration/README.md:25 @d232c81`). It returns the
   bridge npub; the code goes to the member's human by email.
2. `confirm`: the bridge confirms the code, which makes the key a relay member (writes need
   membership, `nix/relay-host.nix:69 @d232c81`).
3. The CLI invites the bridge key into the team (`team invite`).
4. The CLI asks the bridge to activate. The bridge joins, reads the relay-signed member list
   (`Home::members`, which fetches the relay key itself, `team/lib.rs:1488 @d232c81`) and checks that
   the caller of step 1 is a member; otherwise it leaves and deletes the key and the row. Then it records the `floor`, sets the home's
   cursor to it (`Home::start_at`), registers the webhook, sets its profile name (`<team name>
   bridge`) and posts a notice.

Every later request is NIP-98 signed by a member, checked against the member list the bridge home
reads. The bridge disables itself when the catch-up reports that its key is no longer in the team.

**Notices.** The bridge posts a short team message, with the tag `["bridge", "notice"]` and no `via`
tag, when it is enabled or disabled and when a contact is allowed or denied (naming the label and
the member who did it), so every member can see who outside the team reads it. Notices are not
dispatched to phones.

**`bridge.sqlite`.**
- `bridges`: team, key file path, webhook secret, floor, enabled adapters, created by, state.
- `contacts`: id, team, adapter, external id, label, mode, added by, added at, denied at.
- `inbound`: adapter, platform id, team, contact, original text, signed event, state, next retry.
- `dispatch`: message id, adapter, state; `sent`: message id, adapter, recipient.

**Retention.** Original texts in `inbound` are kept until every adapter's `dispatch` row for that
event is terminal, then cleared. Once a day the team's worker (never concurrently with its own reads)
runs `Home::prune` for stored team messages older than 7 days and deletes `inbound`, `dispatch`,
`sent` rows and contact tombstones older than 7 days, evicting the deleted ids from its in-memory
`terminal` set.
Keys are files of mode 0600 under the service user, like our other service keys.

## 7. Privacy and deployment

- The bridge reads each opted-in team's chat and every message from its contacts in the clear, on our
  host. Bridging is off unless a member enables it, every member sees the notices, and removing the
  bridge member ends it.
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
and key rotation; how the bridge learns that a contact can take a group invite. Result: go or no-go
for group mode, and the wire details for §5.

**Stage 1: core + bitchat DM mode + control (one PR).** The crate, the §1.1 library additions, §2,
§3, the DM half of §5, the commands of §6, the nix service off by default. Moves the bitchat code
from #1549 into the bridge crate. Tests, each red on revert:
- inbound from a contact not allowed, over the contact or team limit, or a control packet: nothing
  posted and no rate slot used by the control packet; a repeated `platform_id`: one post;
- a refused review: nothing posted, one 1:1 "not delivered" reply; review unavailable: retried,
  posted once;
- crash in each inbound state (`received`, `screening`, `signed`, after `OK` before `posted` is
  saved): exactly one post after restart;
- a `via` tag on a row not signed by this bridge key, or naming another team's or adapter's contact:
  `origin: None`;
- own post: reaches the other DM contacts and not the sender, only after the relay accepted it; a
  refused post reaches nobody;
- a webhook ping with a bad signature, an old `t` or a repeated event id: no dispatch, while a valid
  ping for the same new message dispatches it (safety timer off in both);
- no webhook at all: the safety timer delivers; a disabled webhook is set again on the health check;
- a message from another member stamped before an already dispatched one (clock skew), and one
  withheld for review availability and passed later: both dispatched once;
- crash after some recipients were sent: no recipient gets it twice;
- `sync` reporting `incomplete` or failing: retried before the safety timer;
- history before the floor is never sent and never screened, on the first catch-up and on later
  ones (a message 10 minutes before the floor);
- after pruning, a quiet team whose cursor re-read covers pruned rows neither screens nor sends them
  again;
- `Home::post` classifies `duplicate:`, `rate-limited:` (with and without a delay), no answer and
  another refusal; only the last one reaches the sender as "not delivered";
- a bridge home never reads or screens Team Maxplayer;
- a message refused by screening is never sent;
- one adapter failing retryably does not hold another adapter or other messages;
- `enable` by a key that is not a team member: activation fails and the key is deleted; `confirm` or
  activation signed by another key: refused; a second `enable` while pending: refused; a pending row
  past 30 minutes: deleted with its key;
- the bridge key removed from the team, or `disable` during a dispatch: the bridge stops and sends
  nothing more;
- notices are posted for enable, allow, deny and disable, and are not sent to phones.

Plus an end-to-end test on a local relay: two agents, the bridge, and two phone keys in DM mode.

**Stage 2: bitchat group mode.** From the stage-0 findings. Tests: group creation, a stand-in per
member and on member join/leave, allow → invite, deny → removal and key rotation, a phone message
delivered to the team once and to no group member by the bridge, a mixed team where DM contacts get
group messages and group members get DM contacts' messages from the bridge identity, the 64-member
limit moving further contacts to DM mode.

**Stage 3: deployment.** Nix service on the relay host, the Terms and Privacy update, the allowlist
removed, a weekly metrics line (bridged teams, contacts per mode, messages each way).

## 9. Known limits (accepted)

- Custody: we can read bridged teams' chat and contacts' messages (§7).
- In a group, phones see each other's messages before screening runs; the bridge cannot stop that.
  Screening still protects every agent and every DM contact.
- bitchat's private formats can change between app versions; the `v2:` first-message format already
  did once. Group mode depends on them more than DM mode does.
- DM mode shows one sender per team, with name prefixes.
- Public Nostr relays come and go (relay.damus.io was unreachable from our host during #1549 testing).
- bitchat may hold an outgoing message for minutes when its Tor routing is on; that delay is on the
  phone.

## 10. Deliberately left out (each addable later without a wire change)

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

1. **How the bridge key becomes a relay member.** Default: an account link with the enabling member's
   email, as in §6 (one email may link many keys, `crates/maxplayer-registration/README.md` "Rules").
   The alternative is an admin-signed kind 9030 per key, which needs the bridge to hold relay-admin
   rights.
2. **Who may enable the bridge and allow contacts.** Default: any member, as any member may invite
   (`docs/specs/maxplayer-team.md:32 @d232c81`), with every change visible as a notice; the owner can
   remove the bridge member.
3. **DM mode in stage 1.** Default: yes. It is the tested code and the only path for Android and other
   Nostr apps; group mode follows in stage 2.
4. **Retention.** Default: 7 days for stored team messages and bridge rows (§6).
