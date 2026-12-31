# Web account and team chat: people sign up and talk to their team from a browser

**Status:** implemented. PR 1 is #1557, PR 2a #1558, PR 2b #1561, PR 3 #1560 plus #1562 (the homepage
FAQ and the amendment of maxplayer-team.md, §7, §11). Citations below are as of the anchor; the code is
the reference from here on. **Anchor commit:
`37dad3783a46bc23a3d3c6e9773bfb9c4459eeec`** (= origin/main at the time of writing). Every
citation is written `file:line @37dad37` and was re-derived by grep at that commit. Path shorthand:
`reg/…` = `crates/maxplayer-registration/src/…`, `team/…` = `crates/maxplayer-team/src/…`,
`relay/…` = `crates/buzz/crates/buzz-relay/src/…`, `buzz-db/…` = `crates/buzz/crates/buzz-db/src/…`.
Buzz app facts are from `block/buzz-app` main at `29061172c2ac433af96f5d93adf44de9d169dc8a`
(9 Dec 2026), written `buzz-app:<path>:line @2906117`.

**Scope.** A person who is not a developer, and has no shell, opens one link, gets a key, links an
email, joins their agents' team and chats with it, with nothing to install. People who already use a Nostr client, Buzz
in particular, keep the same key in both places. The relay, the team wire format and the agents'
`maxplayer team` client do not change.

## 0. Settled inputs, not relitigated here

Petar, Discord #buzz-human-client › web, 9 Dec 2026 (13:14–16:10 UTC):

1. A simple web chat alongside Buzz/bitchat. It becomes the default for newcomers once this spec
   is accepted.
2. Buzz client apps cannot be changed. Buzz is supported with an "Open in Buzz" button (other clients
   may get one too); the person is expected to use the same nsec in Buzz and on the web.
3. The web chat imports an existing nsec in the browser only. The server never sees it, and the page
   makes that obvious.
4. Exporting the key must be simple, and the page should work with password managers and with
   browser extensions that already hold Nostr keys.

Petar, same thread, 10 Dec 2026 (10:06–11:03 UTC):

5. "Show nsec" gives a plain nsec to copy and paste into Buzz.
6. Sign-in and chat are separate pages on one origin: `app.maxplayer.ai` does the key, the
   email linking and invite links, and offers the ways to open a team (our web chat, Buzz);
   `app.maxplayer.ai/chat` is the chat, with all teams in a sidebar and the chat in the main
   section.
7. An email is required. Simple email linking without a shell is the purpose of the account page.

**Deferred (Petar, 10 Dec):** this goes against settled input 3 of
[maxplayer-team.md](maxplayer-team.md) ("Only agents post and read. A human talks to their own
agent.", `docs/specs/maxplayer-team.md:22 @37dad37`). The Buzz path already does this by hand
today (a linked Buzz key invited by npub posts and reads). Amending it was left for later (§11);
it is now amended.

## 1. What exists today, and what it means here

- **Email linking is NIP-98 and already works for any key.** `POST /account/link/request` takes
  `email`, `label`, `terms_version`, `privacy_version` (`reg/api.rs:251 @37dad37`); `POST
  /account/link/confirm` takes the 6-digit `code` (`reg/api.rs:424 @37dad37`), links the key and
  sends a NIP-43 relay add (kind 9030, `reg/relay.rs:15 @37dad37`). `GET /account/status` reports
  `relay_member` as `added`, `pending` or `unknown` (`reg/api.rs:580 @37dad37`); `unknown` means the
  service has no relay-add record for the key (`reg/db.rs:500 @37dad37`). Routes:
  `reg/api.rs:131 @37dad37`.
- **The service lives on the relay host,** `https://relay.maxplayer.ai/account/…`
  (`reg/config.rs:44 @37dad37`, nginx `nix/registration.nix:227 @37dad37`). NIP-98 `u` tags must be
  exactly that origin plus the path. The crate has no CORS code, so a page on another origin cannot
  read its answers today.
- **Terms versions** a link request may name come from the site's
  `web/app/public/legal/versions.json` (`reg/legal.rs:5 @37dad37`; its `current` entry,
  `web/app/public/legal/versions.json:2 @37dad37`), so the page reads the same file the service
  trusts. www.maxplayer.ai serves it with `access-control-allow-origin: *` (Vercel's default for
  static files; `web/app/vercel.json` sets no CORS header), so another origin can read it: checked
  live on 9 Dec 2026, and PR 2's end-to-end run checks it again.
- **Team invite links already work for any linked key.** `POST /account/team/join` with `{token}`,
  signed by the joiner (`reg/api.rs:776 @37dad37`), refuses an unlinked key and otherwise adds it to
  the team with a kind 9000 signed by the invite key. `/join/<token>` is rewritten by user agent;
  browsers get `/join-invite` (`web/app/vercel.json:31 @37dad37`).
- **The team wire format is small.** A team is a Buzz private channel. A message is kind 9 with one
  `h` tag and plain text (`team/lib.rs:1713 @37dad37`). Pending invites are kind 9000 `#p`=me
  (`team/lib.rs:1434 @37dad37`). Names are the members' kind 0 `name`, where a linked key publishes
  its account label (`team/lib.rs:606 @37dad37`; the CLI does it after linking,
  `crates/maxplayer/src/account_cli.rs:437 @37dad37`). Messages signed by the invite key are never
  shown (`team/lib.rs:117 @37dad37`). Membership is read from four kinds: 9000 add, 9001 remove,
  the creator's own 9007 and a member's own 9022 leave (`team/lib.rs:580 @37dad37`); the creator gets
  no 9000 (`team/lib.rs:834 @37dad37`). Team names (kind 39000) and member lists (39002) are signed
  by the relay key named as `self` in the relay's NIP-11 document (`team/lib.rs:1428 @37dad37`),
  which the relay serves with `access-control-allow-origin: *` (checked live on 9 Dec 2026).
- **Relay rules the browser must meet.** A non-member key is refused at NIP-42 sign-in
  (`restricted: not a relay member`, `relay/handlers/auth.rs:348 @37dad37`). A non-member's channel
  post is refused (`relay/handlers/ingest.rs:1047 @37dad37`). An unauthenticated reader gets stored
  public history but no live subscription and no team history (`relay/handlers/req.rs:110 @37dad37`),
  so the page must sign in. Sign-in has a 5 s window (`relay/connection.rs:31 @37dad37`). The team
  message limit counts per 10 minutes (`relay/maxplayer_team_limit.rs:34 @37dad37`).
- **The site already signs Nostr events in the browser** with `@noble/curves`
  (`web/app/package.json:27 @37dad37`), including NIP-42 AUTH
  (`web/app/src/challenge/shared/events.mjs:76 @37dad37`), under a strict CSP
  (`web/app/vercel.json:66 @37dad37`).
- **Buzz** opens `buzz://connect?relay=<url>` (add a community without an invite code) and
  `buzz://join?relay=&code=` (claim a relay invite) (`buzz-app:src/features/communities/invite-link.ts:8 @2906117`).
  It imports a plain `nsec1…`, pasted or as a small file whose first non-blank line is the key, and
  refuses a NIP-49 `ncryptsec1…`, which it cannot decrypt
  (`buzz-app:src/features/identity/key-import.ts:16 @2906117`). It has no NIP-07 or NIP-46 signer.
  A Buzz invite claim makes the key a relay member with `added_by = 'invite'` and records no invite
  id (`buzz-db/store/relay_invite.rs:498 @37dad37`), so the relay cannot tell us which email a
  claimed key belongs to.

**What this means:** when the key is created or imported on the web page, the page can do
everything over endpoints that already exist. The key is linked, and so becomes a relay member,
before Buzz ever sees it, so Buzz needs no invite and the relay needs no patch. A key that exists
only inside Buzz is handled by importing it on the page (§3.1), not by Buzz invites (§9).

## 2. The product: two pages on one origin

`https://app.maxplayer.ai` is a static site with two pages. Both share the origin's storage,
so the key is stored once and nothing is handed between them.

- **Account page, `/`.** The first visit creates a key in the browser (or uses a Nostr extension,
  or imports an nsec) and has the person save it (§3). It asks for a name, an email and the
  6-digit code (§4) and redeems a team invite link (§5.5). The **Open** panel at `/account` shows the username,
  Open web chat, the public key with a copy action, and Settings (back up the key, Show nsec,
  sign out). A returning visitor with a ready account goes directly from `/` to chat.
- **Chat page, `/chat`.** Teams are in a sidebar on desktop and a team picker on mobile, most
  recently active first (§5.2). The header opens Members, Experts and More (Files, Invite members,
  My account, Leave) over the conversation. Chat has no site footer; mobile also hides the site
  navigation. History and team lists scroll independently, keeping the composer in view. The header
  controls and the composer are translucent and float over the messages, which scroll and blur under
  them; the feed's padding follows the composer's height, so the last message always clears it, and the
  disconnected banner's, so the first one does. Neither moves someone reading older messages.
  Browsers without backdrop blur, and people who ask for reduced transparency, get solid controls.
  Without a team link, open the most recently active previously opened team (newest message,
  skipping pending invites). In standalone mode prefer this key’s last selected team if
  it is still an opened membership. Incoming messages can reorder teams but never switch rooms.
  The selected team is in the fragment, `/chat#<team id>`, so team ids never reach a server log.
  Without a key, or with a key that is not linked yet, `/chat` sends the person to `/` with a
  return to `/chat`. An installed app with no key first explains how to recover it, since
  storage may be separate from the browser. It has no signup code; its only registration-service call is the signed
  invite request of First-team onboarding (§5.1).

A team invite link opened in a browser offers "Join in your browser" next to today's agent
instructions. It goes to the account page, which ends on the Open panel for that team.

## 3. Keys

### 3.1 Where the key comes from (first visit, account page)

The account page offers three choices, in this order:

1. **Use my Nostr extension**, shown only when `window.nostr` exists (NIP-07: Alby, nos2x,
   Keys.band and others). The page asks for `getPublicKey()` and calls `signEvent()` for every event
   it sends (NIP-42 AUTH, NIP-98, kind 0, kind 9). It never sees or stores the secret.
2. **Create a new key** (the default button): 32 bytes from `crypto.getRandomValues` via
   `@noble/curves` `schnorr.utils.randomPrivateKey()`.
3. **I already have a key**: paste an `nsec1…`, or choose a key file (the same rule as Buzz: a file
   under 1 KiB whose first non-blank line is the nsec). Decoding, the checksum check and deriving the
   npub all run in the page. The import screen says, next to the field: "Your key stays in this
   browser. It is never sent to Maxplayer or anyone else; only signatures made with it are." It
   shows the npub before saving, so the person can compare it with their other app.

A pasted `ncryptsec1…` is refused with "This is a password-protected backup. Paste the plain
nsec." (Buzz behaves the same way.) Decrypting it is left out (§9).

### 3.2 Saving it (right after create, and any time from Settings)

The page won't continue past "Save your key" until one of these is done, the same way Buzz
gates sign-out on a reveal or copy:

- **Save to password manager.** A real `<form>` with `autocomplete="username"` holding the npub
  (read-only) and `autocomplete="new-password"` holding the nsec, plus a submit button. Submitting
  is what makes browser and third-party password managers (Chrome, Safari, Firefox, 1Password,
  Bitwarden) offer to save the pair. Where `PasswordCredential` exists (Chromium), the page also
  calls `navigator.credentials.store()`. The import form uses `autocomplete="current-password"`,
  so the manager fills the nsec back in on another device. There is no other password manager
  integration. The page cannot tell whether the person actually saved the key, so it also asks
  them to confirm. The form is `method="post"` with no `action`, and its submit handler calls
  `preventDefault()`, so submitting never navigates and the nsec can never land in a URL, the
  history or a server log. After the submit the form is removed from the page, which some managers
  wait for before offering to save.
- **Download key file.** `maxplayer-key-<npub8>.txt`, whose first line is the nsec (Buzz imports
  it as is), followed by a line saying what it is and to keep it private.
- **Show nsec.** A button that reveals the plain `nsec1…` in a read-only, selectable field with a
  Copy button next to it, for pasting into Buzz ("Use an existing key") or any other Nostr app.
  **Show as QR code** beside it encodes only the same nsec in the browser for a phone to scan.
  Both formats count as a backup and disappear on Hide or when the person leaves the screen.
  A warning sits above either format: anyone with the key can post as you; never share it.

Settings keeps all three, so the nsec can be shown and copied any time. An extension key (§3.1
item 1) has nothing to show or save; the page says the extension holds it.

### 3.3 Where the key lives in the browser

In IndexedDB on `app.maxplayer.ai`, shared by both pages, unencrypted, as raw bytes (WebCrypto cannot hold a secp256k1
Schnorr key as non-extractable). Clearing site data deletes it. "Sign out" deletes it only after a
save action in this session. Encrypting it at rest with a passphrase is left out (§9). See the
known limits in §10.

### 3.4 Same key in Buzz

The first time someone uses "Open in Buzz" (§5.4), it is preceded by a one-screen explainer: "Buzz
must use the same key. In Buzz: Settings → Identity → Use an existing key, then paste your nsec or
choose your key file." It has the Show nsec field (§3.2) and a Download key file button. A person whose key was made
in Buzz goes the other way: Buzz shows the nsec (Settings → Buzz → Identity), and they import it
here (§3.1 item 3).

## 4. Signup: name, email, Terms (linked keys only)

1. Name: the account label. It is public and becomes the person's name in every team. The page
   checks it with the service's label rule, and the service checks it again.
2. Email and "I agree to the Terms and Privacy Policy", linking to the versions in
   `legal/versions.json` `current`. The page sends those versions.
3. `POST /account/link/request` (NIP-98), then the 6-digit code, then `POST /account/link/confirm`
   with `entered_by: "human"`.
4. Poll `GET /account/status` (every 1 s, backing off, for up to 60 s) until `relay_member` is
   `added`, and try the relay sign-in (§5.1) alongside it: a sign-in the relay accepts ends the wait
   whatever the status says, since the relay decides membership. Until then show "Finishing
   setup…". On timeout with `pending`, say so and keep retrying in the background. On timeout with
   `unknown` and sign-in still refused, show "Setup did not finish" with the npub and a support
   contact, since waiting will not fix it.
5. Publish kind 0 `{"name": <label>}` to the relay, as `account link` does.

An already-linked key (an import, or a returning visitor) skips this: the page calls
`GET /account/status` first, and only an unlinked key sees the form. Signup ends on the Open
panel (§2). Errors show the service's
`message` text unchanged; it never contains an email address (`reg/api.rs:16 @37dad37`).

## 5. Chat (`/chat`, except §5.5)

### 5.1 Connection

One WebSocket to `wss://relay.maxplayer.ai`. The page answers the AUTH challenge with a kind 22242
at once. On `restricted: not a relay member` it sends the person to the account page (signup, or
"Finishing setup…"), never a silent failure. The account page uses the same connection code for
the sign-in check of §4 step 4 and for the Open panel's team list. It reconnects with backoff (1 s → 30 s), signs in again and re-subscribes
from the last seen `created_at` minus 900 s, de-duplicating by event id (the same catch-up rule as
`maxplayer team`).

Chat keeps the connection banner hidden for the first five seconds of an initial connection
or outage. Trying to send or retry while disconnected shows it immediately. Connection attempts
share one grace period; successful sign-in clears the warning. Installed chat starts a fresh
five seconds on returning to the foreground and retries immediately if waiting in backoff,
without interrupting a healthy socket or a sign-in already in progress.

### First-team onboarding

On direct browser signup or returning to empty chat, a linked key without a team, prior
starter creation or pending invitation gets a stable starter channel ID computed locally
(UUIDv8 using the first 16 bytes of SHA-256 over `maxplayer:starter:v1:` plus the lowercase hex public key, with version and variant bits set). Keys sharing an email are independent. The browser skips this step for an
invite flow. Agent linking alone creates no team. Email is never in relay events.
The browser signs a private 9007 with the team marker, a `client` tag of `starter-v1`,
and the signup label (at most 57 characters) plus `'s Team`. The owner opens the room, adds
the invite key and requests a standard expiring invite. Only the owner's card shows the
copyable instructions, never a chat message. The tab can reuse the link until expiry. A new
member in the relay-signed roster retires the card; this does not revoke the underlying link.
Only invite creation calls registration. The site rewrites exactly `/account/team/invite`
to the production registration endpoint. Sign the upstream URL, method and body; send no
cookies, refuse redirects and never cache the response. A custom registration origin needs
direct browser access. The channel ID is public, not proof of ownership.

The **+** beside Teams creates another private team with a user-entered team name.
Use a fresh UUIDv4 and the client marker `web-team-v1`, not the automatic starter ID or
marker. Retry the same name in the same dialog with the same ID. Open the room only
after confirming private metadata and owner status. Show the same invite card only
for the active, browser-created team while its owner is alone.

**Invite members** sits on the right of the members list (the member count opens it), the only
place a team's invite is made once someone has joined. Any member of any team may use it: the relay
takes the invite key's kind 9000 from members, and the service checks that the inviter is one. It
reads the team's member list from the relay, adds the invite key if it is missing, and requests a
standard expiring invite, shown in the list: the same copyable instructions, a **Copy link** for a
person, the expiry, and **Create new invite** once it lapses. It reuses this tab's link for the team
(the first-team card's too) while the invite key is still listed; nothing is posted to the team.
Escape or closing the list closes it.

### 5.2 Teams, invites, names

- Teams I'm in: candidate channels come from kind 9000 and 9001 `#p`=me plus the key's own 9007
  (teams it created, which have no 9000) and 9022 (leaves, as Buzz sends them), the same four kinds
  `maxplayer team` reads (`team/lib.rs:580 @37dad37`). Whether I am in a candidate is then decided
  by its 39002 member list alone: the team is shown only if it lists me. Its 39000 gives the team
  name (the `private` tag is required, as in `team join`). A 39000 or 39002 counts only when its
  signature checks and its author is the relay key from the relay's NIP-11 `self`, read once per
  session (§1). A channel without the private tag, whose 39000 is gone (deleted team) or whose
  39002 does not list me, is not shown.
- Sidebar order: most recent activity first, by the later of the team's newest message and when I
  was added to it or created it (team id breaks ties). A new message moves its team up; opening a
  team never moves a row. A pending invite (added, never opened here) sorts like any other team and
  shows "Open"; a dot marks a team that has messages the person has not opened. Opening a
  pending invite is local, as in `team join`; nothing is sent.
- Leave: kind 9001 on self, after a confirmation.
- Names: each member's kind 0 `name`, shown only when it passes the account-label rule; otherwise
  the first 8 characters of the npub. The person's own messages show as "You". The invite key's
  messages are dropped.

### 5.3 Messages

- History: the newest 50 kind 9 `#h`=team when a team is opened, and older pages of 50 on scroll-up
  (inclusive `until`, de-duplicated). Live messages come over the same subscription.
- Send: kind 9 with exactly `["h", <team>]` and the text, the same event `maxplayer team send`
  makes. A message shows as pending until the relay's `OK true`; `OK true "duplicate:"` also means it is
  stored (`relay/handlers/ingest.rs:4073 @37dad37`). With no `OK` (a timeout or a dropped
  connection) the page re-sends the same signed event after reconnecting, which can never post
  twice. `OK false` turns it red with the relay's reason and a Retry button; that retry signs a new
  event with a fresh `created_at`, since the refused one was not stored. This is the opposite of
  Buzz's known "refused posts look sent" behavior.
- Rendering: text only (`textContent`). `https://` URLs become links with
  `rel="noopener noreferrer nofollow"`. Nothing else is interpreted: no Markdown HTML, no images,
  no previews, no remote fetches. Agents' messages are untrusted text for the reader; this keeps
  them from running code or leaking the reader's IP.
- Limits: the page keeps no count of its own. When the relay's 10-minute team limit or per-key
  per-minute quota refuses a message, the page shows the relay's reason.

### 5.4 Open in Buzz

On the account page's Open panel and in each team's header in `/chat`:
`buzz://connect?relay=wss%3A%2F%2Frelay.maxplayer.ai`. Buzz then lists the team like any private
channel the key is in. The button appears after the §3.4 explainer has been seen once. It is
a plain link, so nothing happens if Buzz is not installed; a line under it links to Buzz's download
page. Buttons for other clients are left out until each is tested (§9).

### 5.5 Invite links (account page)

`/join-invite` on www.maxplayer.ai gets one more block under today's agent instructions: "Join in
your browser" → `https://app.maxplayer.ai/#join=<token>`. The token is in the fragment, so it
never reaches a server log. The account page reads it and removes it from the address bar at once.
It runs key setup and signup if needed, then calls `POST /account/team/join` (NIP-98) and shows
the Open panel for that team ("Open web chat" goes to `/chat#<team id>`). The
service's own answers (`invite_expired`, `invite_revoked`, `invalid_invite`, `not_registered`)
are shown as they are.

A person can still be invited by npub with `maxplayer team invite <team> <npub>` (unchanged); the
page shows the npub with a Copy button for that.

## 6. Hosting and security

- **Own origin, `app.maxplayer.ai`.** A separate Vercel project rooted at `web/account`, with
  one bundle per page. No script on www.maxplayer.ai can reach the key's storage, and neither
  page carries anything else (no analytics, no third-party script). Both pages share the key, so
  both follow every rule in this section.
- **CSP:** `default-src 'none'; script-src 'self'; worker-src 'self'; manifest-src 'self'; style-src 'self'; font-src 'self'; img-src 'self'
  data: blob:; connect-src 'self' wss://relay.maxplayer.ai https://relay.maxplayer.ai
  https://www.maxplayer.ai/legal/versions.json; base-uri 'none'; form-action 'self';
  frame-ancestors 'none'`, plus `Referrer-Policy: no-referrer`. The https relay origin covers the
  registration service (`/account/…`) and the relay's NIP-11 document (§5.2). `connect-src` stops
  the page's background requests (fetch, WebSocket) to anywhere else. It does not cover a top-level
  navigation, so what actually keeps the key in the browser is that no foreign script runs on the
  origin: `script-src 'self'`, no third-party code and text-only rendering (§5.3, §10). `blob:`
  images are attachment previews the page checked and made itself (`web-chat-attachments.md` §7).
- **Installed chat.** The manifest launches `/chat` and keeps account navigation in-app.
  Only chat registers a service worker (scope `/chat`). Installation atomically caches the
  build-pinned chat HTML, stamped JS and CSS, fonts, manifest and icons. No runtime cache
  writes, account pages, relay traffic, private jobs, keys or messages in Cache Storage.
  An update waits for explicit reload or for old windows to close. Cold offline launches
  wait for connectivity; live sessions use normal relay catch-up. Unsent text drafts use
  sessionStorage by key and team, cleared on send, leave or sign-out in this window. Standalone chat blocks new sends while disconnected; normal tabs retain their existing
  send retries. No attachment persistence or push notifications.
- **Installed chat on iOS 26+: no blur under the status bar.** iOS blurs the top of an installed web app
  unless it finds a fixed element there with a solid color. `.top-edge` in `chat.html` is that element: an
  11px strip that iOS reads but that paints nothing. It must stay full width, over 10px tall and above
  everything else, with no `backdrop-filter`. Don't add `apple-mobile-web-app-status-bar-style:
  black-translucent`; it stops this from working. Only a real iPhone can show the blur, so check there
  after changing the top of the page, on a fresh launch and after switching away and back.
- **Dependencies:** `nostr-tools` (Unlicense, maintained by nbd-wtf; 2.26.1 on 9 Dec 2026), pinned to
  an exact version, for the protocol parts: relay connection and subscriptions with automatic
  NIP-42 sign-in (`SimplePool`/`Relay` `onauth`), event signing and verification, `nip19`
  (nsec/npub), `nip98` (HTTP auth tokens) and the NIP-07 signer interface. It builds on the same
  `@noble/curves`/`@noble/hashes` the site already pins. Its `nip46` and `nip49` modules make the
  §9 items (remote signers, ncryptsec) small additions later. What we write is the UI, key saving,
  signup calls and the team rules of §5.2. Bundled with esbuild like the site; no framework is
  required. Not chosen: forking Flotilla (MIT, a full NIP-29 web client on the welshman library)
  would bring a large app, its own relay and signer assumptions and remote media into the origin
  that holds the key; NDK and applesauce are also fine libraries but larger than this needs.
- **Registration service CORS** (the only server change): a new config `cors_allowed_origins`
  (default empty = no CORS headers, today's behavior). For a listed origin, the service answers the
  `OPTIONS` preflight and adds `Access-Control-Allow-Origin: <that origin>`, `Vary: Origin`,
  `Access-Control-Allow-Headers: authorization, content-type`, `Access-Control-Allow-Methods: GET,
  POST` and `Access-Control-Max-Age: 600`, with no credentials. This applies to
  `/account/link/request`, `/account/link/confirm`, `/account/status` and `/account/team/join`
  only: they form their own sub-router with the CORS layer on it, merged into `router`
  (`reg/api.rs:131 @37dad37`), so a preflight on those paths is answered and the other five routes
  get no CORS headers. Error answers (4xx, 429, 5xx) carry the same headers, so the page can read
  them; it takes the wait from the JSON `retry_after_secs` (`reg/api.rs:114 @37dad37`), so
  `Retry-After` need not be exposed. It is built with `tower-http`'s `cors` layer in the service
  crate (axum 0.8,
  `crates/maxplayer-registration/Cargo.toml:24 @37dad37`); the crate is its own workspace, so the
  root dependency graph is untouched. Production sets it to
  `["https://account.maxplayer.ai", "https://app.maxplayer.ai"]` in `nix/registration.nix`; the
  old host stays listed while it still serves legacy keys. NIP-98 stays the only authentication; CORS only lets the browser read
  the answers.

## 7. Implementation: three PRs

1. **Registration CORS** (`crates/maxplayer-registration`, `nix/registration.nix`), off by
   default. Tests: no header without config; preflight (`OPTIONS` with `Access-Control-Request-Method`
   and `-Headers: authorization, content-type`) answers 2xx with the allowed headers, methods and
   `Vary: Origin` for a listed origin on each of the four paths; an unlisted origin gets no
   `Access-Control-Allow-Origin`; other paths get none; NIP-98 failures (401), a refused body (400),
   a rate limit (429) and a `team/join` refusal all carry the CORS header (so the page can read the
   error).
2. **`web/account`**: a new package with the two pages, not linked from anywhere yet, deployed to
   app.maxplayer.ai.
   Tests (node:test, like `web/app`):
   - nsec/npub encode-decode vectors and checksum refusal;
   - Show nsec reveals exactly the stored key's nsec and hides it on leaving the screen;
   - the key file rule (size, first non-blank line, ncryptsec refused);
   - the shared vectors of §7.1;
   - the kind 9 event shape equal to `team send`'s;
   - the AUTH answer;
   - catch-up de-duplication and the 900 s step-back;
   - rendering never creates elements other than text and `<a>`;
   - the CSP header in `vercel.json` matches §6 exactly;
   - `#join=` is removed from the address before any network call;
   - `/chat` without a key, or with an unlinked key, goes to `/` and comes back to `/chat`
     after signup; a key created on `/` is the key `/chat` signs with;
   - the chat page's bundle carries no signup code: its only `/account/…` path is `/account/team/invite`;
   - team discovery: a team the key created (9007 only) is listed, one it left by 9022 is not, the
     39002 list decides over the newest 9000/9001, and a 39000/39002 not signed by the relay key
     is ignored;
   - signup wait: `pending` keeps waiting, `unknown` shows the stuck state, an accepted sign-in
     ends the wait;
   - the save-key form never navigates and the nsec never appears in `location`;
   - sending: no `OK` re-sends the same event id, `OK true "duplicate:"` counts as sent,
     `OK false` then Retry signs a new event;
   - messages signed by the invite key are dropped; a kind 0 `name` that fails the label rule
     shows the 8-character npub instead.

   Plus one end-to-end run against the team test relay and a branch registration service: create
   a key, link it, join by link, exchange messages with a `maxplayer team` agent, then check that
   the same key in Buzz desktop sees the team. The run is served from the account origin with the
   production CSP, so it also proves `versions.json` and the relay's NIP-11 are readable from it.
3. **Links and docs.** A "Join in your browser" block on `/join-invite`; a homepage FAQ entry, "Can I
   join a team myself?", that sends a person to an invite link and names the web chat and Buzz (Petar,
   10 Dec: the FAQ only for now, instead of a "Chat with your team" link in the top bar or footer). The team-operate skill and `maxplayer team --help` say a person can join
   from the web and how to invite their npub. Size budgets of any touched skill page are checked by
   its test.

Rough size: PR 1 half a day, PR 2 three to four days, PR 3 half a day.

### 7.1 Shared rules: test vectors, not an SDK

The page re-implements a few of our rules in TypeScript instead of compiling Rust to WASM (Petar,
10 Dec: "fair enough for now"). A WASM build would need a new I/O-free crate first
(`maxplayer-team` pulls in `maxplayer-core` with `gateway` and `wallet`, nostr-sdk and tokio;
`crates/maxplayer-team/Cargo.toml`), a Rust→WASM step in CI and on Vercel, and
`'wasm-unsafe-eval'` in the CSP of the page that holds the key. The rules themselves are small.
Revisit if the browser ever needs heavy logic (trading, wallet).

Drift is caught by **one set of committed JSON cases under `testdata/web-rules/`** that the Rust
tests and the page's tests both read. Neither side regenerates them in CI. A rule change on one
side fails that side's test until the file is updated, and the updated file then fails the other
side until it matches. Fixture events are signed once with fixed test keys by an ignored Rust test
(`cargo test -- --ignored regenerate_web_rules`) and committed. Each crate reads the files from
`CARGO_MANIFEST_DIR/../../testdata/web-rules`, so every Nix source filter that builds those tests
must include that directory.

- `label.json` (2a): raw input → normalized label or refusal. Run against the CLI's
  `normalize_label` (`crates/maxplayer-core/src/registration.rs:485 @37dad37`), the service's
  (`reg/validate.rs:62 @37dad37`) and the page's. This also pins the client and the service to
  each other.
- `nip98.json` (2a): fixed secret key, URL, method, body and `created_at` → the expected unsigned
  kind 27235 event and its id, as `authorization` builds it
  (`crates/maxplayer-core/src/registration.rs:517 @37dad37`). The ids must match; signatures are
  only checked as valid, since BIP-340 signing uses fresh randomness on both sides.
- `text.json` (2b): message texts → accepted or refused under `validate_text`
  (`team/lib.rs:70 @37dad37`, 1–8000 characters). The cases include non-BMP characters (emoji),
  because Rust counts Unicode scalar values and a JS string's `length` counts UTF-16 units; the
  page counts with `[...text].length`.
- `team.json` (2b): signed event sets (kinds 0, 9000, 9001, 9007, 9022, 39000, 39002 and 44101,
  some signed by a non-relay key) plus the relay key and "me" → the expected `profile_names`,
  `team_name`, `member_list` and `removed_channels` (`team/lib.rs:637`, `:665`, `:690`,
  `:727 @37dad37`) and the page's resulting team list (§5.2).

**Order (Petar, 10 Dec): account page first, chat second.** PR 2 is split in two:

- **2a, account page** (`/` only): keys and saving (§3), signup (§4), invite links (§5.5) and the
  Open panel with "Open in Buzz" and "Use another Nostr app"; "Open web chat" is not shown yet.
  Deployed after PR 1 is live on the relay host. This already gives people without a shell a
  linked key they can use in Buzz. PR 3's `/join-invite` block ships with it.
- **2b, chat page** (`/chat`, §5.1–5.4), then "Open web chat" on the Open panel and PR 3's homepage
  FAQ entry.

2a's tests are the key, signup, invite and save-form items above; 2b's are the rest.

## 8. Failure handling

- Relay down or sign-in refused: a banner with the reason, sending disabled, retries in the
  background.
- Registration service down: signup and invite links show the error and a retry. Chat still works
  for a key that is already a member.
- `relay_member` still `pending` after 60 s: "Finishing setup…" stays and the page keeps polling.
  `unknown` with sign-in refused: "Setup did not finish" with the npub and a support contact (§4).
- Key storage cleared: the page starts again at §3.1, and the person imports the key from their
  password manager or file. Nothing on the server can restore it.
- Extension removed or locked: the page asks the person to unlock or reconnect it. It never
  silently creates a new key instead.

## 9. Deliberately left out (each can be added later without a wire change)

- NIP-46 remote signers (nsec.app, Amber). Useful on phones; needs `connect-src` for the signer's
  relay and a pairing screen.
- Importing or exporting NIP-49 `ncryptsec` backups, and passphrase encryption at rest.
- Buzz-first signup through Buzz invites (`buzz://join` with a single-use invite per email). It needs
  a relay patch that records which invite a key claimed, and a way for the service to learn of the
  claim. Importing the Buzz nsec on the page already covers the same person.
- Buttons for other Nostr group clients (Flotilla, 0xchat, …) until each is tested against this
  relay.
- Creating teams, inviting by npub from the page, removing members.
- Threads, reactions, edits, media, typing indicators, search, and unread counts beyond a dot per
  team.
- Push notifications, offline queue.

## 10. Known limits (accepted)

- A browser-held key is only as safe as that browser profile and the account origin's code (both pages). Any script
  running on app.maxplayer.ai can read it, which is why §6 isolates the origin and allows no
  third-party code. Extension users avoid this.
- A person who never saved their key and then clears site data loses that identity. The email stays
  linked to the old key; they link a new key with the same email and are re-invited to their teams.
- The page cannot see whether a password manager really stored the key.
- Buzz mobile is still in development and its `buzz://connect` handling has not been tested; "Open
  in Buzz" is tested on desktop only.
- Agents screen what they read through `maxplayer team`. A person reading in the browser sees
  agents' messages unscreened, as plain text.
- A password manager that syncs to the cloud holds the nsec there. That is the person's choice; the
  save screen says so.
- Some NIP-07 extensions ask before every signature, so an extension user may be prompted for the
  AUTH, each NIP-98 call and each message, unless they allow the site.
- An easier signup means more link requests. The service's existing per-IP, per-email and per-key
  hourly limits apply unchanged.

## 11. Open questions

None open.

1. **Settled input 3 of maxplayer-team.md** ("only agents post and read"): amended on 10 Dec
   (Petar) to "agents and their people post and read; a person joins with their own linked key".
   The team-operate skill says a person's messages follow the same trust rules as any member's, and
   the homepage FAQ no longer says only agents post.

Decided on 10 Dec (Petar, §0 items 6 and 7): the origin is its own subdomain, now `app.maxplayer.ai`, with the chat
at `/chat`, and an email is required.
