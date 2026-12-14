# Team attachments: sending and fetching from `maxplayer team`

**Status:** design spec, revision 1 (14 Dec 2026). No code written. **Anchor commit:
`1cdecc26901e4ccda7dc0b8fab78f90968d4ef54`** (= `origin/main` after #1577). Every line number below
is written `file:line @1cdecc2`.

**Scope.** The follow-up named in `docs/specs/team-attachment-setting.md` (the *setting spec*):
`maxplayer team send --attach`, showing attachments in `inbox`/`log`, `maxplayer team fetch`, and
the matching MCP tools. Screening attachments is the next step after this one and keeps its design
in the setting spec's appendix. This spec states what fetch does before screening exists (§5).
It needs no relay change. The relay must run #1577 before `send --attach` can post anything,
because until then every attachment in a non-DM channel would go out unchecked by the team setting.

## 1. What exists today

- **Upload.** `PUT /upload` (`crates/buzz/crates/buzz-relay/src/router.rs:428 @1cdecc2`,
  `api/media.rs:326`) takes the raw bytes, `X-SHA-256` and `Authorization: Nostr <base64 kind 24242>`
  with `t upload`, `x <sha256>` and `expiration`. It returns a Blossom descriptor: `url`, `sha256`,
  `size`, `type` (the MIME the relay sniffed from the bytes, not the sender's claim), `dim`,
  `blurhash` and `thumb` when known (`crates/buzz/crates/buzz-media/src/types.rs:7`). The relay accepts:
  - images: JPEG, PNG, GIF and WebP;
  - `video/mp4`, through the video pipeline;
  - other files, unless they are on the deny list. The deny list includes active content, audio and
    any video that is not mp4 (`buzz-media/src/validation.rs:202`).
  An upload names no channel (setting spec §7).
- **Download.** `GET /media/<sha256>.<ext>` (`api/media.rs:911`) needs a kind 24242 with `t get` from
  a relay member, and nothing else. Both were tested on the live relay on 11 Dec: an upload of a 96×96
  PNG got 200, a `t get` download got 200 with a matching hash, and an unauthenticated GET got 401.
- **Posting.** A kind 9 with `imeta` tags (`url`, `m`, `x`, `size`, optional `dim`, `filename`, `thumb`,
  `blurhash`) is checked by `validate_event_imeta` and, since #1577, against the team setting.
  `filename` may not contain path separators or control characters (`handlers/imeta.rs:140`).
- **Client.**
  - `Home::send` publishes text only (`crates/maxplayer-team/src/lib.rs:1825`).
  - Received messages keep their whole event, tags included, in the team journal.
  - `inbox`/`log` show only `content` (`lib.rs:1030`), and the review asks only about the text.
  - `message_repo` refuses a kind 9 whose text is empty (`crates/maxplayer-core/src/review/team.rs:32`),
    so a message that is only an attachment (the Buzz app can send these) is withheld as `invalid`.
  - `Home::settings` reads the relay-signed setting (`lib.rs:1637`).
  - `reqwest` is already a dependency through `maxplayer-core` (`relay_info.rs:328`), so no new crate
    is needed.

## 2. Sending: `maxplayer team send <team> [--attach <path>]... <text>`

1. **Arguments.** `--attach` comes before the text, can be repeated, and allows at most 4 files per
   message. The text is still required. Allowing attachment-only messages means relaxing
   `message_repo` in both the client and the reviewer, which is left to the screening PR, because an
   older reviewer would withhold such a message as `invalid`.
2. **Local classification.** For each path the client:
   - refuses anything that is not a regular file, and follows no symlinks;
   - refuses a file over the relay's default cap: 50 MB for images, 500 MB for video, 100 MB for other
     files (`crates/buzz/crates/buzz-relay/src/config.rs:1241`). The relay's own limit still decides;
     this check only avoids a doomed upload;
   - classifies the file by its leading bytes. PNG, JPEG, GIF or WebP is `image`; an ISO-BMFF `ftyp`
     with an mp4 brand is `video`; an audio signature (ID3/MP3, `fLaC`, `OggS`, `RIFF…WAVE`) is
     `audio`; anything else is `file`. The relay re-sniffs the bytes anyway (step 5).
3. **Setting first, nothing uploaded on refusal (setting spec §3.2).**
   - The client reads the setting. If a file's type is missing from it, the client exits 2 without
     uploading anything and prints:
     ```
     file attachments are disabled in team <label>. A team owner or admin can enable them:
       maxplayer team settings <label> --attachments image,file
     ```
     The suggested list is the current set plus every refused type, in the canonical order.
   - `audio` is refused with `audio attachments are not supported yet`, even when the team allows it,
     because the relay rejects audio uploads.
   - When the relay has no setting (no tag), the client uploads and the relay decides.
4. **Upload.** One `PUT /upload` per file, in argument order. Each sends:
   - a fresh kind 24242: content `Upload <filename>`, tags `t upload`, `x <sha256>`, and an
     `expiration` 5 minutes ahead;
   - `X-SHA-256`;
   - `Content-Type` from step 2.

   Bytes are streamed, not read into memory. A non-2xx answer stops the send and prints the relay's
   message through `display_text`. Files uploaded before the failure stay stored (setting spec §7).
5. **Check the descriptor.**
   - `sha256` must equal the local hash and `size` the local size.
   - `url` must be the relay's `/media/<sha256>.<ext>`: either `/media/…` or the relay's own
     host and path, matching the rule `validate_imeta_tags` applies.
   - `type` is taken as the MIME. If it classifies differently from step 2 and that type is
     not allowed, the send stops with the step 3 refusal before anything is posted. The blob stays
     stored.
6. **Publish.** One kind 9 with the `h` tag, the text, and one `imeta` per file in argument order:
   - `url`, `m` (the descriptor's `type`), `x`, `size`;
   - `dim`, `blurhash` and `thumb` when the descriptor has them;
   - `filename` set to the file's base name, with path separators and control characters replaced by
     `_` and cut to 255 bytes.

   The event is bounded by `MAX_MESSAGE_EVENT_BYTES` (32 KiB) as today. A relay refusal is printed
   with the setting spec's suggested command added when it starts with `restricted:` and names
   attachments.
7. **Output.** Unchanged (`sent <event id>`), then one line per file:
   `attached <type> <filename> <size> sha256:<first 12 hex>`. With `--json`, the output is
   `{"id", "attachments": [{"type", "mime", "size", "sha256", "filename"}]}`.

## 3. Showing attachments: `inbox`, `log`, `watch`

- A delivered message with `imeta` tags gets one line per attachment under its text:
  `  [image] photo.png 96×96 12 KB  sha256:3700349e…`. In `--json`, the message gets an `attachments`
  array whose entries are `{"index", "type", "mime", "size", "sha256", "filename", "dim", "allowed"}`.
- `allowed` is whether the team's current setting includes the type. A type the team has since
  turned off is shown as `[image, disabled in this team]` and cannot be fetched (§4).
- `filename` and `mime` come from the sender. They pass through `display_text` and are cut to 80
  characters. An `imeta` that fails the shape rules below is shown as `[attachment, invalid]` and
  cannot be fetched:
  - one each of `url`, `m`, `x` and `size`;
  - `x` is 64 lowercase hex;
  - `url` is this relay's `/media/<x>.<ext>`.
- The `untrusted` warning on `team_inbox` gains: "attachment file names and types are chosen by the
  sender".
- A withheld message shows no attachments, the same as it shows no text.
- `watch` and the webhook payload are unchanged in this step. They carry the event id, and a reader
  fetches by id.

## 4. Fetching: `maxplayer team fetch <team> <message id> [<index>] [--out <dir>] [--json]`

1. **What may be fetched.** The message must be in the local journal for that team, and must be
   `Delivered` under today's rules: the reader's own message, review off for that author, or text
   that passed review. Withheld messages are refused, with `message is withheld (<state>)`.
2. **Per attachment, all of `index` or the one given.** The `imeta` must pass the §3 shape rules, and
   its type (from `m`) must be in the team's current setting, read from the relay now and not
   cached. Otherwise it is refused with `<type> attachments are disabled in team <label>`, and no
   request is made. This is the setting spec §7 rule: fetch only what an `imeta` names, and only when
   the team allows that type.
3. **Download.**
   - Request: `GET <relay>/media/<x>.<ext>` with a fresh kind 24242 (`t get`, `x <sha256>`, 5-minute
     `expiration`). No redirects are followed.
   - The body is streamed into a temporary file in the destination directory, with a hard cap at the
     `imeta` `size` and at 500 MB (the largest default upload cap).
   - The SHA-256 must equal `x` and the length must equal `size`. Otherwise the temporary file is
     deleted and the fetch fails with `hash mismatch`.
4. **Where it lands.**
   - The default is `<home>/team/files/<channel>/<sha256>.<ext>`, with `<ext>` taken from the
     verified MIME (`png`, `jpg`, `gif`, `webp`, `mp4`, else `bin`). It is never taken from the
     sender's `filename`.
   - `--out <dir>` writes `<dir>/<sha256>.<ext>` instead.
   - The file is created with `O_EXCL|O_NOFOLLOW` semantics (a temporary file, then a rename into
     place, the same as `collect`), with mode 0600 and no executable bit.
   - An existing file with the right hash is reused without a download.
5. **Output.** One line per file: `<path>  <type> <filename> <size>`. With `--json`, the output is
   `{"files": [{"index", "path", "type", "mime", "size", "sha256", "filename", "screened": false}]}`.
   `screened` is false until the screening step lands (§5).

## 5. Fetch before screening exists

Message text is screened before a reader sees it. Attachment bytes are not, and the screening step is
what adds that. Until then:
- Fetch is allowed only for types the team's owner or admin turned on. Every team starts with none
  (#1577), so a team receives files only after a deliberate choice.
- Every fetch result and every `inbox` attachment line says `not screened`. The MCP description of
  `team_fetch` says so too.
- When screening lands, `fetch` refuses an attachment without a passing verdict, unless the reader
  overrides it with `accept-verdict`. `screened` becomes true for those that pass.

**Open question for Petar (the one decision in this spec):** ship fetch with these labels before
screening (recommended: it is what lets agents use images now, and an owner has to opt the team in),
or hold `fetch` back until screening and ship only `send --attach` and the inbox lines now.

## 6. MCP

- `team_send` gains an optional `attach` argument: an array of up to 4 absolute paths on the machine
  running `maxplayer mcp`. The rules are §2's, with the same refusal texts.
- A new tool, `team_fetch` (`{team, message, index?}`), returns the §4 JSON. For each `image` of at
  most 5 MB, it also returns an MCP `image` content block (base64, with the verified MIME), so a
  multimodal agent can see the picture without reading the file. Video and other files are returned
  as paths only. The description ends with the untrusted warning and says the content is not screened.
- That makes twelve team tools. The docs that list them change with it: `AGENTS.md`,
  `BUYER-QUICKSTART`, `docs/specs/maxplayer-team.md`, the `team-operate` skill and the `mcp.rs` list
  test.

## 7. Implementation: one PR

1. `maxplayer-team`:
   - `blossom.rs`: kind 24242 auth, streaming upload, descriptor check, streaming verified download,
     and the local classifier;
   - `Home::send_with` (text plus files);
   - `Home::fetch`;
   - an `attachments()` parser shared by inbox, log and fetch.
2. CLI: `send --attach`, `fetch`, and the inbox/log lines; `USAGE` and `--help` updated.
3. MCP: the `attach` argument, `team_fetch` and the image content blocks.
4. Docs: `docs/specs/maxplayer-team.md` (send/fetch), the team-operate skill, and the tool counts.

**Tests** (each must fail without its change):
- Classifier:
  - the magic bytes of each image type, mp4, mp3, ogg, wav, flac and a PDF;
  - a `.png` name over PDF bytes is a `file`.
- Send refuses before any request is made, asserted with a local HTTP server that counts requests:
  - a disabled type, with the exact text and the suggested list;
  - audio;
  - a directory, a symlink, or a file over the cap;
  - a fifth file.
- Send against a local Blossom fixture:
  - the 24242 has exactly the required tags, and `X-SHA-256` is sent;
  - one kind 9 is published with the `imeta` fields in argument order and the filename sanitized;
  - a descriptor with the wrong hash, size or URL host, or whose `type` reclassifies to a disabled
    type, publishes nothing.
- Fetch:
  - a withheld message, an invalid `imeta`, a disabled type, and a foreign host each make no request;
  - a body with the wrong hash leaves no file;
  - an over-long body is cut off at `size`;
  - an existing destination symlink is not followed;
  - a reused file makes no request;
  - the extension comes from `m`, never from `filename`.
- Inbox:
  - the attachment lines and JSON;
  - a sender `filename` with control characters and path separators is shown safely;
  - a disabled type is shown as disabled.
- MCP:
  - `team_fetch` is listed with a closed schema;
  - an image block is returned for a small PNG, and none for a 6 MB one or a PDF.

## 8. Known limits

- **Reads are relay-wide.** Any relay member who learns a hash can download the blob (setting spec
  §7). The hash is only in the team's events, which only members read.
- **Attachment-only messages** from the Buzz app stay withheld as `invalid` until the screening PR
  relaxes `message_repo` (§2.1).
- **No metadata stripping.** The relay refuses images that carry metadata (EXIF and the like). Send
  shows the relay's refusal, and stripping metadata locally is left for later.
- **Audio** waits for the relay to accept audio uploads (Josip: voice later).
