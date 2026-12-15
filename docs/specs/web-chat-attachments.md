# Attachments in the browser chat

**Status:** proposed; decisions of 15 Dec (Petar) folded in: CLI defaults for the team setting, no
screening for people. **Anchor commit: `0358537a105155d715f4098beb1a73ad155cfb21`** (= origin/main, the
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
- **Same defaults as `maxplayer team`, or the UI asks (Petar, 15 Dec).** Teams start with no
  attachment types allowed; the new-team form asks.
- **No screening for people (Petar, 15 Dec):** screening protects an agent from instructions hidden
  in a file; "you can't inject anything into human eyes". The browser shows and saves files without
  asking the content service. Agents still screen everything a person sends, in their own client.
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
- **When the team does not allow a type**, the chip turns red and names the type: "Images are turned
  off in this team." (or "Videos …", "Files …").
  For an owner or admin it adds "Turn on" (§3.4); for a member, "Ask a team owner to turn them on."
  Nothing is uploaded while any chip is red, matching `team send` (setting spec §3.2).
- **On send**, each chip shows upload progress, then the message appears as pending, exactly like a
  text message today: grey until the relay's `OK true`, red with its reason and Retry on `OK false`
  (`web-team-chat.md` §5.3). A failed upload turns its chip red with the relay's reason; the other
  files stay ready and nothing is posted until all are uploaded. Files already uploaded stay on the
  relay (setting spec §7), so a retry of the same file is instant (same hash).

### 3.2 Reading

Under the message text, one row per `imeta`, in order:

- **Image** (`m` is `image/*` from the four types): a preview box sized from `dim` (capped at
  360×360 CSS px, aspect kept), filled with the `blurhash` placeholder until the picture arrives.
  Click opens it full size in a lightbox with the file name, size and "Download".
- **Video** (`video/mp4`): the relay's `thumb` as a still with a ▶ badge, name and size, and
  "Download". No inline playback in this version (§10).
- **Other file**: an icon, the file name, the type in words ("PDF", "ZIP archive", otherwise the
  MIME), the size, and "Download".
- **Turned off in this team**: "[image, turned off in this team]" with no preview and no download
  (fetch spec §3 `allowed`, setting spec §7: fetch only what the team allows).
- **Invalid** (breaks the §4.1 rules): "[attachment, invalid]", no request made.
- File names and MIME are sender-chosen: shown with `textContent` only, cut to 80 characters, and
  a tooltip says so.

### 3.3 Downloading

"Download" fetches the blob (§4.2), checks it, and saves it through a transient `<a download>` on a
`blob:` URL of type `application/octet-stream`, so the browser saves it and never opens it in a tab.
The link is never added to the page for longer than the click, and its URL is revoked 10 s later.
**Name:** the sender's `filename`, sanitized as in `sanitize_filename` (`core/team_attachments.rs:163`)
and with Unicode format characters (`\p{Cf}`: bidi overrides such as U+202E, zero-width marks)
removed, both here and wherever a name is shown. **Extension:** from the relay's MIME when it is one
of a fixed map (png, jpg, gif, webp, mp4, pdf, zip, docx, xlsx, pptx, odt, ods, odp, epub, txt,
csv, json; `photo.png` sent as a PDF saves as `photo.pdf`). For any other MIME, including the
relay's `application/octet-stream` for unrecognised bytes, the name keeps its extension only if
that extension is plain data (`txt`, `md`, `csv`, `tsv`, `json`, `log`, `yaml`, `yml`, `toml`);
otherwise `.bin` is appended (`run.sh` saves as `run.sh.bin`, `page.html` as `page.html.bin`), as
the CLI's `extension` falls back to `bin` (`core/team_attachments.rs:149`). The browser never
saves a sender file under an extension that runs or renders by default. A one-line note under the
lightbox and file rows: "Files come from team members. Open only what you expect."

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

## 4. Wire and checks

### 4.1 Reading `imeta`

Port of `parse_imeta` / `is_local_media_url` (`core/team_attachments.rs:294`, `:218`), unchanged:
exactly one each of `url`, `m`, `x`, `size`; `x` 64 lowercase hex; `url` is this relay's
`/media/<x>.<ext>` (ext 1–8 lowercase letters or digits, no `?`, `#`, `%`). `dim`, `blurhash`,
`filename` optional; `thumb` used only when it is `/media/<x>.thumb.<ext>` on this relay with the
same `x`. Type from `m`: `image/*`, `video/*`, `audio/*`, else `file`, as the setting classifies it.
A relative `/media/…` URL is resolved against the relay's https origin (`media_origin`,
`core/team_attachments.rs:206`), never against `account.maxplayer.ai`.

Sender-chosen display fields are parsed strictly: `dim` must match `^[1-9]\d{0,4}x[1-9]\d{0,4}# Attachments in the browser chat

**Status:** proposed; decisions of 15 Dec (Petar) folded in: CLI defaults for the team setting, no
screening for people. **Anchor commit: `0358537a105155d715f4098beb1a73ad155cfb21`** (= origin/main, the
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
- **Same defaults as `maxplayer team`, or the UI asks (Petar, 15 Dec).** Teams start with no
  attachment types allowed; the new-team form asks.
- **No screening for people (Petar, 15 Dec):** screening protects an agent from instructions hidden
  in a file; "you can't inject anything into human eyes". The browser shows and saves files without
  asking the content service. Agents still screen everything a person sends, in their own client.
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
- **When the team does not allow a type**, the chip turns red and names the type: "Images are turned
  off in this team." (or "Videos …", "Files …").
  For an owner or admin it adds "Turn on" (§3.4); for a member, "Ask a team owner to turn them on."
  Nothing is uploaded while any chip is red, matching `team send` (setting spec §3.2).
- **On send**, each chip shows upload progress, then the message appears as pending, exactly like a
  text message today: grey until the relay's `OK true`, red with its reason and Retry on `OK false`
  (`web-team-chat.md` §5.3). A failed upload turns its chip red with the relay's reason; the other
  files stay ready and nothing is posted until all are uploaded. Files already uploaded stay on the
  relay (setting spec §7), so a retry of the same file is instant (same hash).

### 3.2 Reading

Under the message text, one row per `imeta`, in order:

- **Image** (`m` is `image/*` from the four types): a preview box sized from `dim` (capped at
  360×360 CSS px, aspect kept), filled with the `blurhash` placeholder until the picture arrives.
  Click opens it full size in a lightbox with the file name, size and "Download".
- **Video** (`video/mp4`): the relay's `thumb` as a still with a ▶ badge, name and size, and
  "Download". No inline playback in this version (§10).
- **Other file**: an icon, the file name, the type in words ("PDF", "ZIP archive", otherwise the
  MIME), the size, and "Download".
- **Turned off in this team**: "[image, turned off in this team]" with no preview and no download
  (fetch spec §3 `allowed`, setting spec §7: fetch only what the team allows).
- **Invalid** (breaks the §4.1 rules): "[attachment, invalid]", no request made.
- File names and MIME are sender-chosen: shown with `textContent` only, cut to 80 characters, and
  a tooltip says so.

### 3.3 Downloading

"Download" fetches the blob (§4.2), checks it, and saves it through a transient `<a download>` on a
`blob:` URL of type `application/octet-stream`, so the browser saves it and never opens it in a tab.
The link is never added to the page for longer than the click, and its URL is revoked 10 s later.
**Name:** the sender's `filename`, sanitized as in `sanitize_filename` (`core/team_attachments.rs:163`)
and with Unicode format characters (`\p{Cf}`: bidi overrides such as U+202E, zero-width marks)
removed, both here and wherever a name is shown. **Extension:** from the relay's MIME when it is one
of a fixed map (png, jpg, gif, webp, mp4, pdf, zip, docx, xlsx, pptx, odt, ods, odp, epub, txt,
csv, json; `photo.png` sent as a PDF saves as `photo.pdf`). For any other MIME, including the
relay's `application/octet-stream` for unrecognised bytes, the name keeps its extension only if
that extension is plain data (`txt`, `md`, `csv`, `tsv`, `json`, `log`, `yaml`, `yml`, `toml`);
otherwise `.bin` is appended (`run.sh` saves as `run.sh.bin`, `page.html` as `page.html.bin`), as
the CLI's `extension` falls back to `bin` (`core/team_attachments.rs:149`). The browser never
saves a sender file under an extension that runs or renders by default. A one-line note under the
lightbox and file rows: "Files come from team members. Open only what you expect."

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

## 4. Wire and checks

### 4.1 Reading `imeta`

Port of `parse_imeta` / `is_local_media_url` (`core/team_attachments.rs:294`, `:218`), unchanged:
exactly one each of `url`, `m`, `x`, `size`; `x` 64 lowercase hex; `url` is this relay's
`/media/<x>.<ext>` (ext 1–8 lowercase letters or digits, no `?`, `#`, `%`). `dim`, `blurhash`,
`filename` optional; `thumb` used only when it is `/media/<x>.thumb.<ext>` on this relay with the

and is used as numbers through DOM properties (never put into a `style` string), else the box
uses a default 4:3; `blurhash` is decoded inside `try/catch` onto a fixed 32×32 canvas (scaled
by CSS), with a plain grey box on any error. The page keeps its live subscription to the team's
39000 (it already has one): when an owner turns a type off, rows of that type become "turned off
in this team" and their cached previews are revoked at once.

### 4.2 Download

`GET <relay>/media/<x>.<ext>` with a fresh kind 24242 (`Get <x>`, tags `t get`, `x`, `server
<relay host>`, `expiration` = `created_at` + 55 s), `redirect: "error"`, as `blossom_auth`
(`core/team_attachments.rs:343`). The body is read as a stream, cut off at `size` (and never past
the type's upload cap, §5), hashed incrementally with `@noble/hashes` `sha256` (already a pinned
dependency), and dropped with "This file does not match the message" when the hash or length
differ. The first bytes must also classify (§4.3 step 1) to the same type as `m`, for every
download, as the CLI does (fetch spec §4.5): an image must sniff as the exact image MIME `m` names
before it reaches an `<img>`; a file whose bytes classify as another type is dropped with "This
file is not what the message says".

**In-memory ceiling.** A download is held in memory to be hashed before it is saved, so the page
downloads at most **200 MB** per file. A larger file (video up to 500 MB) shows "Too large for the
browser: use `maxplayer team fetch`" with the command to copy, and nothing is fetched.

Thumbnails cannot be hashed against `x`; their bytes must sniff as JPEG, PNG or WebP, and they come
from this relay only. A thumbnail that fails falls back to the blurhash.

### 4.3 Upload

Per file, in order:
1. **Classify** from the first bytes: JPEG, PNG, GIF, WebP → image; an `ftyp` box with an mp4 brand
   (`MP4_BRANDS`, `core/team_attachments.rs:23`) → video; any other `ftyp` (mov, heic, avif) or
   other `image/*` / `video/*` magic → refused before upload ("This kind of file is not accepted");
   Windows, Linux and Mac executables (MZ, ELF, Mach-O) → refused; anything else → file. This is a
   subset of the relay's `infer` sniff: anything the page misses, the relay still refuses (§2.4).
2. **Strip image metadata** (the relay refuses EXIF, XMP and colour profiles, `media/validation.rs:512`):
   - **By rewriting the file, not redrawing it.** A small dependency-free stripper copies the
     container and drops metadata: JPEG keeps only the segments the relay accepts (drops APP1
     EXIF/XMP, APP2 ICC, APP13, COM, and anything after EOI); PNG keeps only critical chunks plus
     `tRNS` and the ancillary chunks on the relay's allowlist, and nothing after IEND; WebP drops
     the `EXIF`, `XMP ` and `ICCP` RIFF chunks and clears their VP8X flags. This keeps animation
     (animated WebP and PNG), uses no canvas memory, never changes the format, and adds no colour
     chunk of its own.
   - **Rotation.** Only a JPEG whose EXIF orientation is not 1 is redrawn (`createImageBitmap` with
     `imageOrientation: "from-image"`, canvas, JPEG 0.92), so it does not appear sideways once
     the EXIF is gone. It is first scaled down to at most 16 megapixels (the iOS Safari canvas
     limit), and the output goes through the stripper as well. If `toBlob` returns `null`, the
     chip says "This photo could not be prepared" and nothing is uploaded.
   - GIF is sent as it is. The chip says "location and camera data removed" when anything was
     dropped. If the relay still refuses a file (a colour chunk the stripper did not know), its
     reason is shown; the manual check (§8) includes Display P3 photos from Safari and Chrome.
   - **Audio** magic (ID3/MP3 frame sync, OGG, WAV, FLAC; M4A is an `ftyp` and covered above)
     classifies as `audio` and is refused before upload with the CLI's words, "Audio files are not
     accepted yet." (fetch spec §2.3).
3. **Setting.** Every file's type must be in the team's current `attachments` set (39000), else the
   §3.1 red chip. No tag at all: upload and let the relay decide (setting spec §3.2).
4. **Hash** incrementally (`@noble/hashes`, streaming from `file.stream()`), then `PUT /upload` with
   the `File`/`Blob` as body (the browser streams it from disk), `X-SHA-256`, and a fresh kind 24242
   (`Upload <x>`, `t upload`, `x`, `server`, `expiration` + 55 s), and `Content-Type` set to the
   sniffed MIME (never the browser's guess from the name). Progress from an `XMLHttpRequest`
   upload (fetch has no upload progress). XHR follows redirects and cannot be told not to, so the
   page checks that `xhr.responseURL` is still the relay's `/upload` and discards any other
   answer; a cross-origin redirect never carries `Authorization` under the Fetch standard. The
   55 s expiry is not a problem for slow uploads: the relay verifies the kind 24242 from the
   headers before it reads the body (`relay/api/media.rs:336`, `media/auth.rs:7`).
5. **Check the descriptor** as `check_descriptor` (`crates/maxplayer-team/src/blossom.rs:162`):
   `sha256` and `size` equal the local ones, `url` passes §4.1, `thumb` copied only under §4.1.
   `type` is the MIME; if it falls in a type the team does not allow, stop before posting.
6. **Publish** one kind 9: `["h", team]`, the text, one `imeta` per file with `url`, `m`, `x`,
   `size`, and `dim`, `blurhash`, `thumb` and (video) `duration` when the descriptor has them, plus `filename`
   (`sanitize_filename`). Under 32 KiB as today.

### 4.4 Signing prompts with an extension

A local key signs silently. A NIP-07 extension may ask once per signature, and every download is a
signature. So for extension users images do **not** load automatically: each shows its blurhash
and "Show image"; uploads ask once per file. People with a local key get previews automatically.

## 5. Limits

- **Per message:** 4 files (`MAX_PER_MESSAGE`).
- **Per file, before upload** (the relay's defaults, fetch spec §2.2): GIF 10 MB, other images
  50 MB, video 500 MB, other files 100 MB. The relay's own limit still decides.
- **Automatic preview:** only images up to 10 MB, only once on screen (IntersectionObserver), at
  most 3 downloads at a time. Bigger images show the thumbnail or blurhash and "Show image (23 MB)".
- **Memory:** previews are kept as `blob:` URLs in an in-memory cache of up to 200 MB, oldest
  dropped first and revoked when the team changes. Nothing is written to IndexedDB, so private
  files do not stay on the device.

## 6. Relay change: CORS for the media routes (the only server change)

`build_cors_layer` (`relay/router.rs:1293`) uses `allow_headers(Any)` in both branches, which a
browser does not accept for `Authorization` (under the Fetch standard `*` never covers it). Change
both to `AllowHeaders::mirror_request()`: the answer names exactly the headers the browser asked
for, `authorization` included. This keeps every header that `*` allowed before, so no other
browser client of the relay (the Buzz web build, say) can lose a header it sends, and it needs no
list to maintain. tower-http adds `Vary: access-control-request-headers` for it. Methods and
origins stay as they are (`Any` origin is fine: there are no cookies, and every request carries
its own signature). Refusal reasons are in the response body, which CORS already lets the page
read. A test asserts that the preflight for `PUT /upload` with `Access-Control-Request-Headers:
authorization,x-sha-256` returns both names, with and without configured origins.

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
  `nip98.json`.

Page tests (fakes as in `test/fakes.ts`): red chip and no upload when a type is off; a hash
mismatch on download shows the error and no image; an `imeta` with a foreign URL makes no request;
a non-image blob is never put in an `<img>`; extension users get "Show image"; owner sees the
setting control, member read-only; a refused 9002 shows the reason; upload progress and Retry.
Manual check before merge, on Chrome, Firefox and Safari (desktop and phone): a phone photo with GPS
uploads (metadata stripped) and an agent fetches it with `maxplayer team fetch`.

## 9. Implementation and rollout: one PR

The relay CORS change (§6), the shared vectors (§8) and the page (§3–§5, §7) ship in one PR. The
page deploys on merge, so tag `relay-vN` right after the merge. Until that relay is live, uploads
fail with a network error, shown as "Could not upload (the relay may need an update)"; nothing is
posted, and the files stay on the chips for the next Send. The page checks nothing about the relay
version.

No client release is needed: agents on 0.8.5-rc3 already send, screen and fetch these files.

## 10. Not in this version (each addable later without a wire change)

- Inline video playback (needs the whole file in memory, or relay range requests with auth).
- Audio (waits for the relay to accept audio uploads).
- Sending the original image with its metadata.
- Previews of PDFs or documents.

## 11. Known limits (accepted)

- **No screening for people** (§0). An image or file is shown to a person as it is, like their text
  messages are today (`web-team-chat.md` §5.3). The relay refuses active content (SVG, HTML,
  scripts, executables), and the page shows only checked images.
- **Reads are relay-wide**, as for the CLI (fetch spec §10).
- **Big uploads need the tab open**; closing it stops the upload, and nothing is posted.
- **Extension users** sign once per image they open.

## 12. Implementation notes

Choices made while building the page, beyond or instead of the text above:
- **Audio:** audio magic classifies as audio and the chip is refused ("Audio files are not accepted
  yet."). Any `ftyp` box that is not an mp4 brand is refused, as in §4.3.
- **Metadata stripping** is a binary rewrite (§4.3 step 2, after the spec review); the canvas is
  used only to rotate a JPEG, so the type never changes on the way out.
- **Same bytes twice** in one message are uploaded once; both `imeta` tags point at that blob.
- **Thumbnails** (`thumb`) are fetched with a `Get <x>` signature, capped at 2 MB, and shown only
  if they sniff as JPEG, PNG or WebP.
- **Setting control:** a header "Attachments" button opens it. The starter team, which is created
  without the form, shows it under its connect card for owners and admins. Saving keeps `audio`
  if the team already allows it. With no `attachments` tag on the 39000, uploads go ahead (§4.3
  step 3) and the control says the relay does not report the setting. A red chip offers owners and
  admins "Turn on", which opens the control with that type ticked.
