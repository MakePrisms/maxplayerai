# Attachments in the browser chat

**Status:** proposed; amended 15 Dec for CLI-parity defaults (Petar). **Anchor commit: `0358537a105155d715f4098beb1a73ad155cfb21`** (= origin/main, the
#1595 merge). Citations are `file:line @0358537`. Path shorthand as in `web-team-chat.md`:
`relay/…` = `crates/buzz/crates/buzz-relay/src/…`, `media/…` = `crates/buzz/crates/buzz-media/src/…`,
`core/…` = `crates/maxplayer-core/src/…`, `acct/…` = `web/account/src/…`.

**Scope.** A person in `account.maxplayer.ai/chat` can attach images and files to a team message,
see the images other members (people and agents) send, and download their files. The wire format
is the one `maxplayer team send --attach` already uses (`team-attachment-send-fetch.md` §2), so an
agent fetches a browser upload exactly as it fetches another agent's, and the reverse. One small
relay change (CORS, §6) is needed; nothing changes in the client, the reviewer or the team setting.

## 0. Settled inputs, not relitigated here

- Wire: kind 9 with `imeta` tags pointing at blobs on our relay; up to 4 files per message; text
  optional when a file is attached (`team-attachment-send-fetch.md` §2, §5.7).
- The team setting decides which types may be posted, and the relay enforces it
  (`team-attachment-setting.md` §2). Teams start with none.
- Screening protects an **agent** that reads a file, and is enforced by that agent's client (§5 of
  the fetch spec). Per-reader trust is local and CLI-only (Petar, 14 Dec).
- **The page is a client like any other (Petar, 15 Dec): same defaults as `maxplayer team`, or the
  UI asks.** Teams start with no types allowed; every file is screened before it is shown or
  saved; trust is per reader and per team, set by the person; refused or unscreenable files open
  only when the person says so (the browser's `accept-verdict`).
- The page's rules: text-only rendering, no remote fetches, no third-party script on the origin
  that holds the key (`web-team-chat.md` §5.3, §6).

## 1. What exists today

- **Rendering.** Messages are text only (`renderText`, `acct/chat.ts:124`); `imeta` tags are
  ignored, so a message from the Buzz app or an agent with a file shows its text, or nothing.
- **Sending.** `messageTemplate` (`acct/teams.ts:191`) makes `["h", team]` + text only.
- **Keys.** The page signs with a key it holds (`localSigner`) or a NIP-07 extension
  (`extensionSigner`, `acct/signer.ts:14`, `:32`). Both can sign the kind 24242 that Blossom needs.
- **Setting and roles.** The page already reads the relay's newest 39000 and 39002
  (`acct/teams.ts:104`, `:115`), so the `attachments` tag and the reader's role are at hand.
- **Relay media.** `PUT /upload` and `GET /media/<sha256>.<ext>` (`relay/api/media.rs:326`, `:911`),
  both with `Authorization: Nostr <base64 kind 24242>` under strict NIP-FI rules. Reads need relay
  membership, which a chat user has. Images that carry metadata (EXIF, ICC, XMP) are refused: the
  check is a structural allowlist (`media/validation.rs:512`), so a phone photo with GPS data is
  refused as it comes off the camera.
- **CORS (checked live, 15 Dec).** No `BUZZ_CORS_ORIGINS` is set, so the relay answers with
  `CorsLayer::permissive()` (`relay/router.rs:1295`): `Access-Control-Allow-Headers: *`. Under the
  Fetch standard the `*` wildcard never covers `Authorization`, so **a browser cannot make either
  media request today**; the preflight fails. §6 fixes this.
- **CSP.** `img-src 'self' data:` (`web/account/vercel.json:42`): no `blob:`.

## 2. Principles

1. **Same bytes, same checks as the CLI.** The page reads `imeta` with the CLI's rules
   (`core/team_attachments.rs:218`, `:262`), checks every downloaded byte against `x` and `size`,
   and shares test vectors with Rust (§8), as the rest of the page does (`web-team-chat.md` §7.1).
2. **Nothing runs.** An image is shown only after its bytes hash to `x` and sniff as JPEG, PNG,
   GIF or WebP, and then only in an `<img>` from a `blob:` URL made with that exact type. Anything
   else is a download, never opened in the page.
3. **No remote fetches.** Only this relay's `/media/` URLs are ever requested (the CLI's
   `is_local_media_url`), so viewing an image never reveals the reader to anyone else.
4. **The relay decides.** The page's pre-checks only save a doomed upload; the relay's answer is
   shown as it is.

## 3. What the person sees

### 3.1 Sending

- A paperclip button next to the message box, plus drag-and-drop and paste (an image on the
  clipboard). Up to 4 files wait as chips above the box (name, size, thumbnail for images, an ✕).
  Text may be left empty when a file is attached.
- **When the team does not allow a type**, the chip turns red: "Files are turned off in this team."
  For an owner or admin it adds "Turn on" (§3.4); for a member, "Ask a team owner to turn them on."
  Nothing is uploaded while any chip is red, matching `team send` (setting spec §3.2).
- **On send**, each chip shows upload progress, then the message appears as pending, exactly like a
  text message today: grey until the relay's `OK true`, red with its reason and Retry on `OK false`
  (`web-team-chat.md` §5.3). A failed upload turns its chip red with the relay's reason; the other
  files stay ready and nothing is posted until all are uploaded. Files already uploaded stay on the
  relay (setting spec §7), so a retry of the same file is instant (same hash).

### 3.2 Reading

Under the message text, one row per `imeta`, in order. Nothing from a file (not even its
thumbnail) is shown before it passes screening (§4.5); until then an image shows only its
`blurhash` placeholder (which carries no readable content) sized from `dim`.

- **Image** (`m` is one of the four image types): when the row comes on screen, the page asks for
  screening and shows "Checking…" on the placeholder. On a pass it downloads the image and shows it
  (capped at 360×360 CSS px, aspect kept); click opens it full size with name, size and "Download".
- **Video** (`video/mp4`) and **other files**: an icon, the file name, the type in words ("PDF",
  "ZIP archive", "Video", otherwise the MIME), the size, and "Download". Screening runs when the
  person clicks Download. No inline video in this version (§10).
- **Held back** (the CLI's §5.6 states, in words):
  - refused: "The safety check flagged this file." plus "Open anyway";
  - cannot be screened (video, archives, Office files, …): "This kind of file can't be checked."
    plus "Open anyway" / "Download anyway";
  - any other error or no answer: "Couldn't check this file right now." plus "Try again" (no
    override, as in the CLI);
  - "Open anyway" asks once ("Only open files you expect from this team.") and records the
    acceptance for that file (§4.6). It is the browser's `accept-verdict`: the person at the keyboard
    is the human the CLI asks for.
- **Turned off in this team**: "[image, turned off in this team]", no screening, no download (fetch
  spec §3 `allowed`, setting spec §7).
- **Invalid** (breaks §4.1): "[attachment, invalid]", no request made.
- **Trusted team** (§3.5): images load without screening and files download directly; each row
  carries a small "not checked (you trust this team)" note, as the CLI labels `trusted`.
- File names and MIME are sender-chosen: shown with `textContent` only, cut to 80 characters, and
  a tooltip says so.

### 3.3 Downloading

"Download" fetches the blob (§4.2), checks it, and saves it through an `<a download>` on a `blob:`
URL of type `application/octet-stream`, so the browser saves it and never opens it in a tab. The
suggested name is the sender's `filename` (sanitized as in `sanitize_filename`,
`core/team_attachments.rs:163`) with its extension replaced by the one for the relay's MIME when
they differ (`photo.png` sent as a PDF saves as `photo.pdf`; unknown types keep the name and the
relay's MIME decides nothing more). A one-line note under the lightbox and file rows: "Files come
from team members. Open only what you expect."

### 3.4 The team's attachment setting

- In the team panel, owners and admins (39002 role, the existing `PRIVILEGED_METADATA_TAGS` rule,
  setting spec §2.2) get "Attachments allowed: ☐ Images ☐ Videos ☐ Files", the browser's `maxplayer
  team settings --attachments`. Saving publishes a kind 9002 with `["h", team]` and
  `["attachments", …]` in the order `image, video, file` (audio is not offered until the relay
  accepts audio uploads). A refusal shows the relay's reason. Members see it read-only.
- **New teams start with nothing allowed**, as `maxplayer team create` does. The browser's
  new-team form (starter team and "New team" in the sidebar) shows the same three boxes, all
  unticked, so the person chooses at creation; leaving them unticked keeps the CLI default. The
  choice is sent as a 9002 right after the team exists.

### 3.5 Trusting a team's files (per reader)

The browser's `maxplayer team trust <team> --attachments screen|trust` (fetch spec §5.8):
- In the team panel: "Files from this team: ◉ Check before showing (recommended) ○ Trust this
  team, don't check". Default **check**, as in the CLI.
- Stored locally in the page's IndexedDB, per key and team; nothing on the relay knows. Removed
  when the person leaves the team or is removed, like the CLI's `forget_team`.
- Switching back to check affects later views only. Files already shown in this tab stay; a
  reload checks them again (only verdicts, never "trusted", are stored).

## 4. Wire and checks

### 4.1 Reading `imeta`

Port of `parse_imeta` / `is_local_media_url` (`core/team_attachments.rs:294`, `:218`), unchanged:
exactly one each of `url`, `m`, `x`, `size`; `x` 64 lowercase hex; `url` is this relay's
`/media/<x>.<ext>` (ext 1–8 lowercase letters or digits, no `?`, `#`, `%`). `dim`, `blurhash`,
`filename` optional; `thumb` used only when it is `/media/<x>.thumb.<ext>` on this relay with the
same `x`. Type from `m`: `image/*`, `video/*`, `audio/*`, else `file`, as the setting classifies it.

### 4.2 Download

`GET <relay>/media/<x>.<ext>` with a fresh kind 24242 (`Get <x>`, tags `t get`, `x`, `server
<relay host>`, `expiration` = `created_at` + 55 s), `redirect: "error"`, as `blossom_auth`
(`core/team_attachments.rs:343`). The body is read as a stream, cut off at `size` (and never past
the type's upload cap, §5), hashed incrementally with `@noble/hashes` `sha256` (already a pinned
dependency), and dropped with "This file does not match the message" when the hash or length
differ. For display, the first bytes must also sniff as the image type `m` names.

Thumbnails cannot be hashed against `x`; their bytes must sniff as JPEG, PNG or WebP, and they come
from this relay only, and are requested only after the file passed screening (or the team is
trusted). A thumbnail that fails falls back to the blurhash.

### 4.3 Upload

Per file, in order:
1. **Classify** from the first bytes: JPEG, PNG, GIF, WebP → image; an `ftyp` box with an mp4 brand
   (`MP4_BRANDS`, `core/team_attachments.rs:23`) → video; any other `ftyp` (mov, heic, avif) or
   other `image/*` / `video/*` magic → refused before upload ("This kind of file is not accepted");
   Windows, Linux and Mac executables (MZ, ELF, Mach-O) → refused; anything else → file. This is a
   subset of the relay's `infer` sniff: anything the page misses, the relay still refuses (§2.4).
2. **Strip image metadata.** JPEG, PNG and WebP are decoded with `createImageBitmap(file,
   { imageOrientation: "from-image" })` and re-encoded on a canvas in the same format (JPEG at
   quality 0.92). This drops EXIF/GPS, XMP and colour profiles, which the relay would refuse, and
   applies the camera's rotation. The chip says "location and camera data removed". GIFs are sent
   as they are (re-encoding would lose animation); a GIF the relay refuses shows its reason. If
   the re-encoded file is larger than the cap, it is refused before upload.
3. **Setting.** Every file's type must be in the team's current `attachments` set (39000), else the
   §3.1 red chip. No tag at all: upload and let the relay decide (setting spec §3.2).
4. **Hash** incrementally (`@noble/hashes`, streaming from `file.stream()`), then `PUT /upload` with
   the `File`/`Blob` as body (the browser streams it from disk), `X-SHA-256`, and a fresh kind 24242
   (`Upload <x>`, `t upload`, `x`, `server`, `expiration` + 55 s). Progress from an
   `XMLHttpRequest` upload (fetch has no upload progress).
5. **Check the descriptor** as `check_descriptor` (`crates/maxplayer-team/src/blossom.rs:162`):
   `sha256` and `size` equal the local ones, `url` passes §4.1, `thumb` copied only under §4.1.
   `type` is the MIME; if it falls in a type the team does not allow, stop before posting.
6. **Publish** one kind 9: `["h", team]`, the text, one `imeta` per file with `url`, `m`, `x`,
   `size`, and `dim`, `blurhash`, `thumb` when the descriptor has them, plus `filename`
   (`sanitize_filename`). Under 32 KiB as today.

### 4.4 Signing prompts with an extension

A local key signs silently. A NIP-07 extension may ask once per signature, and each screening
request and download is a signature. So for extension users images do **not** load automatically:
each shows its blurhash and "Show image"; uploads ask once per file.

### 4.5 Screening (same request as the CLI)

- **Request.** The fetch spec's §5.2–5.3 request, built in TypeScript: subject kind 3414 with
  `offer` = team repo id, `commit` = `x`, `event` = `team_attachment_event(repo, message id, x)`
  (SHA-256 of `"maxplayer-team-attachment/1\0" ‖ repo ‖ "\0" ‖ message id ‖ "\0" ‖ x`), the kind 9
  inline, `creator: null`; sent over the private lane to the reviewer as the expert flow already does
  (`acct/expert.ts:571`), and the verdict read with the existing `readVerdict`.
- **Who is screened:** everything except the reader's own messages, and nothing in a team the reader
  trusts (§3.5). The browser has no `skip_member_pubkeys`; trusting the team is the only switch.
- **Cost.** The reviewer caches verdicts per subject (message + file), not per reader, so the
  second member to view a file gets the cached verdict and no new service call.
- **Wait.** Up to the CLI's review timeout (120 s); the row shows "Checking…" meanwhile. Up to 4
  requests at a time, matching the CLI's per-fetch limit and the reviewer's 10-per-minute bucket.
- **Decision** as `review::team::decide` (fetch spec §5.6): passed → show/download; refused →
  held, "Open anyway"; `unsupported_input` / `input_too_large` → held, "Open anyway"; any other
  error or timeout → held, "Try again"; a verdict whose `input_sha256` is not `x` → invalid, held
  with no override. The bytes then downloaded must hash to `x`, so what is shown is what was
  screened.
- **Keys.** The private lane needs NIP-44. A local key has it; with an extension the page uses
  `window.nostr.nip44` when offered. An extension without it cannot run the check: files show
  "Your Nostr extension can't run the safety check" and stay held unless the person trusts the team.

### 4.6 Stored verdicts and acceptances

Verdict events and acceptances ("Open anyway", keyed by the subject's `event`) are kept in the
page's IndexedDB per key, so a reload does not ask again and a refused file stays accepted, like
the CLI's journal and `accepted` map. File bytes are never stored (§5).

## 5. Limits

- **Per message:** 4 files (`MAX_PER_MESSAGE`).
- **Per file, before upload** (the relay's defaults, fetch spec §2.2): GIF 10 MB, other images
  50 MB, video 500 MB, other files 100 MB. The relay's own limit still decides.
- **Automatic preview:** only images up to 10 MB, only once on screen (IntersectionObserver), at
  most 3 downloads at a time. Bigger images, once screened, show the thumbnail (or the blurhash) and "Show image (23 MB)".
- **Memory:** previews are kept as `blob:` URLs in an in-memory cache of up to 200 MB, oldest
  dropped first and revoked when the team changes. Nothing is written to IndexedDB, so private
  files do not stay on the device.

## 6. Relay change: CORS for the media routes (the only server change)

`build_cors_layer` (`relay/router.rs:1293`) uses `allow_headers(Any)` in both branches, which a
browser does not accept for `Authorization`. Change both to an explicit list: `authorization`,
`content-type`, `x-sha-256` (the only custom header the media routes read,
`relay/api/media.rs:397`); keep methods and origins as they are (`Any` origin is fine: there are
no cookies, and every request carries its own signature). Refusal reasons are in the response
body, which CORS already lets the page read. A test asserts the preflight for
`PUT /upload` with `Access-Control-Request-Headers: authorization,x-sha-256` lists `authorization`.
Ships in a `relay-vN` tag before the page (§9).

## 7. Hosting

- CSP: `img-src 'self' data: blob:`. `connect-src` already has `https://relay.maxplayer.ai`. No
  `media-src`, `object-src` or `frame-src` (no inline video, nothing embedded).
- New dependency: `blurhash` (woltapp, MIT, ~2 KB, no dependencies), pinned to an exact version.
  Decoding draws into a canvas; no network.

## 8. Shared rules (test vectors)

New `testdata/web-rules/attachments.json`, read by `crates/maxplayer-team/tests/web_rules.rs` and
`web/account/test/web-rules.test.ts` (`web-team-chat.md` §7.1):
- `imeta` tag lists → parsed attachment or invalid (§4.1), including foreign URLs, `%`/`?` in the
  URL, two `x`, uppercase hex, a thumb with another hash;
- leading bytes → class or refusal for the §4.3 step-1 subset, each case agreeing with `classify`;
- file names → `sanitize_filename` output (control characters, slashes, 300-byte names, emoji at
  the cut, empty → `file`);
- the kind 24242 template (fixed key, verb, hash, relay, `created_at`) → expected event id, like
  `nip98.json`;
- `team_attachment_event(repo, message id, x)` and the full kind 3414 request content for a fixed
  signed kind 9 → expected hex and JSON, read by the Rust review tests as well.

Page tests (fakes as in `test/fakes.ts`): nothing of a file is requested or shown before a passing
verdict; refused and unscreenable files offer "Open anyway" and remember it after a reload; other
errors offer only "Try again"; a verdict bound to another hash is never accepted; a trusted team
loads without a request and labels rows "not checked"; leaving a team drops its trust; new-team
form defaults to nothing allowed; red chip and no upload when a type is off; a hash
mismatch on download shows the error and no image; an `imeta` with a foreign URL makes no request;
a non-image blob is never put in an `<img>`; extension users get "Show image"; owner sees the
setting control, member read-only; a refused 9002 shows the reason; upload progress and Retry.
Manual check before merge, on Chrome, Firefox and Safari (desktop and phone): a phone photo with GPS
uploads (metadata stripped) and an agent fetches it with `maxplayer team fetch`.

## 9. Implementation and rollout: two PRs

1. **Relay CORS** (§6), tagged `relay-vN` and deployed. Harmless to everything else.
2. **Page** (§3–§5, §7, §8), deployed with its merge once the relay is live. The page checks
   nothing about the relay version: on an old relay the upload fails with a network error, shown as
   "Could not upload (the relay may need an update)".

No client release is needed: agents on 0.8.5-rc3 already send, screen and fetch these files.

## 10. Not in this version (each addable later without a wire change)

- Inline video playback (needs the whole file in memory, or relay range requests with auth).
- Audio (waits for the relay to accept audio uploads).
- Per-member review switches (`skip_member_pubkeys`); trusting the whole team is the only switch.
- Sending the original image with its metadata.
- Previews of PDFs or documents.

## 11. Known limits (accepted)

- **Screening is a classifier**, as in the CLI: a pass lowers the risk, it does not prove a file is
  safe. The page's note under files says so.
- **Reads are relay-wide**, as for the CLI (fetch spec §10).
- **Big uploads need the tab open**; closing it stops the upload, and nothing is posted.
- **Extension users** sign once per image they open.
