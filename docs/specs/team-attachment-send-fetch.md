# Team attachments: sending and fetching from `maxplayer team`

**Status:** design spec, revision 2 (14 Dec 2026). No code written. Revision 2 fixes the advisor's
round-1 findings:
- strict Blossom auth;
- a classifier that follows the relay's own rules;
- safe file placement;
- per-fetch limits;
- re-sniffing downloaded bytes;
- MCP trust labels.

**Anchor commit: `1cdecc26901e4ccda7dc0b8fab78f90968d4ef54`** (= `origin/main` after #1577). Every line
number below is written `file:line @1cdecc2`.

**Scope.** The follow-up named in `docs/specs/team-attachment-setting.md` (the *setting spec*):
- `maxplayer team send --attach`;
- showing attachments in `inbox` and `log`;
- `maxplayer team fetch`;
- the matching MCP tools.

Screening attachments is the next step after this one, and its design stays in the setting spec's
appendix. This spec states what fetch does before screening exists (§5).

No relay change is needed. The relay must run #1577 before `send --attach` posts anything; until then,
every attachment in a non-DM channel would go out without the team setting being checked.

## 1. What exists today

- **Upload.** `PUT /upload` (`crates/buzz/crates/buzz-relay/src/router.rs:428 @1cdecc2`,
  `api/media.rs:326`) takes the raw bytes, `X-SHA-256` and `Authorization: Nostr <base64 kind 24242>`.
  - **Auth.** Under NIP-FI strict mode the kind 24242 must have non-empty `content`, `t`, `x`, an
    `expiration` at most 60 s after `created_at`, and exactly one `server` tag naming the relay host
    (`crates/buzz/crates/buzz-media/src/auth.rs:10`, `:106`, `:242`, `:264`).
  - **Type.** `Content-Type` is advisory only: the relay sniffs the type from the leading bytes
    (`api/media.rs:502`).
  - **Response.** A Blossom descriptor (`buzz-media/src/types.rs:7`) with `url`, `sha256`, `size`,
    `type` (the MIME the relay sniffed, not the sender's claim), and `dim`, `blurhash`, `thumb` and
    `duration` when known.
  - **What is accepted:**
    - images: JPEG, PNG and WebP up to 50 MB, and GIF up to 10 MB (`buzz-relay/src/config.rs:1241-1256`);
    - `video/mp4` with a known mp4 major or compatible brand (`buzz-media/src/validation.rs:17`), up to 500 MB,
      through the video pipeline;
    - other files up to 100 MB (`validation.rs:184-212`). A file is refused if the relay's sniffer
      (`infer` 0.19) recognises it as another image, video or audio type, if it is any other ISO-BMFF
      container (mov, heic, avif), or if its type is on the active-content deny list.
  - An upload names no channel (setting spec §7).
- **Download.** `GET /media/<sha256>.<ext>` (`api/media.rs:911`) takes a kind 24242 with `t get` from a
  relay member, under the same strict rules, and checks nothing else. Both requests were tested on the
  live relay on 11 Dec:
  - uploading a 96×96 PNG got 200;
  - a `t get` download got 200, and the hash matched;
  - an unauthenticated GET got 401.
- **Posting.** A kind 9 with `imeta` tags (`url`, `m`, `x`, `size`, optional `dim`, `filename`, `thumb`,
  `blurhash`, `duration`) is checked by `validate_event_imeta`, and since #1577 also against the team
  setting.
  - `url` and `thumb` must be local media URLs (`handlers/imeta.rs:427`).
  - `filename` is 1–255 bytes, with no path separators and no control characters (`handlers/imeta.rs:140`).
- **Client.**
  - `Home::send` publishes text only (`crates/maxplayer-team/src/lib.rs:1825`).
  - Received messages keep their whole event, tags included, in the team journal.
  - `inbox`/`log` show only `content` (`lib.rs:1030`), and review asks only about the text.
  - `message_repo` refuses a kind 9 whose text is empty (`crates/maxplayer-core/src/review/team.rs:32`).
    So an attachment-only message, which the Buzz app can send, is withheld as `invalid`.
  - `Home::settings` reads the relay-signed setting (`lib.rs:1637`).
  - `reqwest` is already a dependency through `maxplayer-core` (`relay_info.rs:328`). The only new
    dependency is `infer` 0.19 (§2.2).

## 2. Sending: `maxplayer team send <team> [--attach <path>]... <text>`

1. **Arguments.**
   - `--attach` comes before the text and can be repeated, up to 4 files per message.
   - The text is still required. Allowing attachment-only messages means relaxing `message_repo` in
     both the client and the reviewer. That is left to the screening PR, because an older reviewer
     would withhold such a message as `invalid`.
2. **Local checks.** For each path, the client:
   - refuses anything that is not a regular file, and follows no symlinks;
   - classifies the file from its first bytes using the relay's own rules, so a file the relay would
     refuse is refused before it is uploaded. It uses the same sniffer (`infer` 0.19) and the same
     mp4 brand list as the relay:
     - JPEG, PNG, GIF or WebP is `image`;
     - an ISO-BMFF `ftyp` whose major or a compatible brand is in the mp4 list is `video`;
     - any other ISO-BMFF, any other `image/*` or `video/*`, and any type on the relay's deny list is
       refused with `<filename>: this kind of file is not accepted by the relay (<mime>)`;
     - any `audio/*` is `audio`;
     - anything else is `file`.
   - refuses a file over the relay's default cap for its kind: 10 MB for GIF, 50 MB for other
     images, 500 MB for video, 100 MB for other files. The relay's own limit still decides; this check
     only avoids an upload that is bound to fail. The relay re-sniffs the bytes anyway (step 5).
3. **Setting first, and nothing uploaded on refusal (setting spec §3.2).**
   - The client reads the setting. If a file's type is missing from it, the client exits 2 without
     uploading anything and prints:
     ```
     file attachments are disabled in team <label>. A team owner or admin can enable them:
       maxplayer team settings <label> --attachments image,file
     ```
     The suggested list is the current set plus every refused type, in the canonical order.
   - `audio` is refused with `audio attachments are not supported yet`, even when the team allows it,
     because the relay rejects audio uploads.
   - When the relay has no setting (no tag), the client uploads and lets the relay decide.
4. **Upload.** One `PUT /upload` per file, in argument order, each with:
   - a fresh kind 24242, signed just before the request, with content `Upload <sha256>`, tags
     `t upload`, `x <sha256>`, `server <relay host>`, and `expiration` = `created_at` + 55 s;
   - `X-SHA-256`;
   - `Content-Type` from step 2 (advisory only).

   The bytes are streamed, not read into memory. A non-2xx answer stops the send and prints the
   relay's message through `display_text`. Files already uploaded stay stored (setting spec §7).
5. **Check the descriptor.**
   - `sha256` must equal the local hash and `size` the local size.
   - `url` must pass the same rule as `is_local_media_url`: `/media/` or the relay's own media base,
     then `<sha256>.<ext>` with `ext` 1–8 lowercase letters or digits, and no `?`, `#` or `%`.
   - `thumb` is copied only when it is a local `/media/<sha256>.thumb.<ext>` URL on the same relay with
     the same hash. Otherwise it is left out.
   - `type` is taken as the MIME. If it classifies differently from step 2 and the new type is not
     allowed, the send stops with the step 3 refusal before anything is posted. The blob stays stored.
6. **Publish.** One kind 9 with the `h` tag, the text, and one `imeta` per file in argument order:
   - `url`, `m` (the descriptor's `type`), `x`, `size`;
   - `dim`, `blurhash`, `thumb` (step 5) and, for video, `duration` when the descriptor has them;
   - `filename`: the file's base name with path separators and control characters replaced by `_`,
     cut at a UTF-8 character boundary to at most 255 bytes, and `file` if nothing is left.

   The event stays under `MAX_MESSAGE_EVENT_BYTES` (32 KiB), as today. If the relay refuses the post
   with a `restricted:` message naming attachments, the client prints it followed by the setting
   spec's suggested command.
7. **Output.**
   - Unchanged (`sent <event id>`), then one line per file:
     `attached <type> <filename> <size> sha256:<first 12 hex>`.
   - With `--json`: `{"id", "attachments": [{"type", "mime", "size", "sha256", "filename"}]}`.

## 3. Showing attachments: `inbox`, `log`, `watch`

- **Readable output.** Each attachment of a delivered message gets one line under its text:
  `  [image] photo.png 96×96 12 KB  sha256:3700349e…  not screened`.
- **JSON.** The message gets an `attachments` array of
  `{"index", "type", "mime", "size", "sha256", "filename", "dim", "allowed", "screened": false}`.
- **`allowed`** says whether the team's current setting includes the type. A type the team has since
  turned off is shown as `[image, disabled in this team]` and cannot be fetched (§4).
- **Sender-chosen text.** `filename` and `mime` come from the sender. Both pass through `display_text`
  and are cut to 80 characters.
- **Invalid entries.** An `imeta` that breaks any of these rules is shown as `[attachment, invalid]`
  and cannot be fetched:
  - exactly one each of `url`, `m`, `x` and `size`;
  - `x` is 64 lowercase hex digits;
  - `url` is this relay's `/media/<x>.<ext>`, under the §2.5 URL rule.
- **Warning text.** The `untrusted` field of `team_inbox` gains: "attachment file names and types are
  chosen by the sender, and attachments are not screened".
- **Withheld messages** show no attachments, the same as they show no text.
- **`watch` and the webhook payload** are unchanged in this step. They carry the event id, and a reader
  fetches by id.

## 4. Fetching: `maxplayer team fetch <team> <message id> [<index>] [--out <dir>] [--json]`

1. **Limits per call.** One fetch takes at most 4 attachments, deduplicated by `sha256`, and at most
   500 MB in total. When a message has more than 4 attachments, the reader names one with `<index>`.
2. **What may be fetched.** The message must be in the team's local journal and must be `Delivered`
   under today's rules:
   - it is the reader's own message;
   - review is off for its author;
   - its text passed review, or the reader accepted a refused verdict with `accept-verdict`.

   A withheld message is refused with `message is withheld (<state>)`.
3. **Each attachment** (all of them, or the one at `index`):
   - the `imeta` must pass the §3 rules;
   - its type, taken from `m`, must be in the team's current setting, read from the relay at fetch
     time and not cached.

   An attachment that fails either check is refused with `<type> attachments are disabled in team
   <label>`, and no request is made. This is the setting spec's §7 rule: fetch only what an `imeta`
   names, and only when the team allows that type.
4. **Download.**
   - The request is `GET <relay>/media/<x>.<ext>` with a fresh kind 24242: content `Get <sha256>`,
     tags `t get`, `x <sha256>` and `server <relay host>`, and `expiration` = `created_at` + 55 s.
     Redirects are not followed.
   - The body is streamed into a temporary file in the destination directory. The stream is cut off
     at the `imeta` `size`, and never runs past 500 MB, the largest default upload cap.
   - The SHA-256 of the bytes must equal `x`, and their length must equal `size`. Otherwise the
     temporary file is deleted and the fetch fails with `hash mismatch`.
   - The bytes are re-sniffed with the §2.2 classifier and must classify to the same type as `m`.
     Otherwise the temporary file is deleted and the fetch fails with `type mismatch`. This also holds
     against a relay that does not tie `m` to the stored blob.
5. **Where it lands.**
   - The default path is `<home>/team/files/<channel>/<sha256>.<ext>`. Missing directories are created
     with mode 0700.
   - `<ext>` comes from the sniffed MIME (`png`, `jpg`, `gif`, `webp`, `mp4`, otherwise `bin`), never
     from the sender's `filename`.
   - `--out <dir>` writes `<dir>/<sha256>.<ext>` instead. `<dir>` must already exist and be a
     directory. It is checked with `lstat`, so a symlinked `<dir>` is refused.
   - An existing destination is opened with `O_NOFOLLOW` and must be a regular file. If its hash
     matches, it is reused without a download. If it is a symlink, a directory or a file with another
     hash, the fetch refuses with `<path> exists and is not this attachment`. Nothing is overwritten.
   - A new file is first written to a temporary file in the same directory
     (`O_CREAT|O_EXCL|O_NOFOLLOW`, mode 0600). It is then placed with `link`, and the temporary file is
     unlinked. If something appeared at the destination in the meantime, the placement fails instead
     of replacing it.
6. **Output.**
   - Readable: one line per file, `<path>  <type> <filename> <size>  not screened`.
   - JSON: `{"files": [{"index", "path", "type", "mime", "size", "sha256", "filename", "screened":
     false}], "untrusted": "…"}`.
   - `filename` and `mime` pass through `display_text` and are cut to 80 characters, as in §3.
   - `screened` is false until screening lands (§5).

## 5. Fetch before screening exists

Message text is screened before a reader sees it. Attachment bytes are not yet; that is what the
screening step adds. Until then:
- Fetch works only for types the team's owner or admin turned on. Every team starts with none (#1577),
  so a team receives files only after a deliberate choice.
- Every fetch result and every `inbox` attachment line says `not screened`.
- The MCP description of `team_fetch`, and its `untrusted` field, say that attachments are not
  screened and may contain instructions aimed at the agent. For example, an image can carry
  prompt-injection text. An agent should fetch only when its user asked to see the attachment or
  trusts the team.
- When screening lands, `fetch` refuses an attachment unless it has a passing verdict or the reader
  overrides it with `accept-verdict`. `screened` becomes true for those that pass.

**Open question for Petar (the one decision in this spec):** ship fetch now with these labels, before
screening exists, or hold `fetch` back until screening and ship only `send --attach` and the inbox
lines now. Shipping now is recommended: it lets agents use images today, and an owner still has to
turn on the type for the team first.

## 6. MCP

- `team_send` gains an optional `attach` argument: an array of up to 4 absolute paths on the machine
  running `maxplayer mcp`. A relative path or a fifth path is refused before any request. Otherwise
  §2's rules and refusal texts apply.
- A new tool, `team_fetch`, takes `{team, message, index?}` and returns the §4 JSON. For each `image`
  of at most 5 MB whose re-sniffed MIME is PNG, JPEG, GIF or WebP, it also returns an MCP `image`
  content block (base64, with that MIME). A multimodal agent can then see the picture without reading
  the file. Video and other files are returned as paths only. The description ends with the untrusted
  warning and says the content is not screened.
- `team_fetch` is the one exception to the text-only rule in `crates/maxplayer/src/mcp/team.rs:7`. Its
  result is one text block, rendered by `display_json` as today, followed by the image blocks. The MCP
  response builder gains that case, and the module comment says so.
- That makes twelve team tools. The docs that list them change with it: `AGENTS.md`,
  `BUYER-QUICKSTART`, `docs/specs/maxplayer-team.md`, the `team-operate` skill, and the list test in
  `mcp.rs`.

## 7. Implementation: one PR

1. `maxplayer-team`:
   - `blossom.rs`: the strict kind 24242 auth, the classifier, streaming upload, the descriptor check,
     and streaming verified download with safe placement;
   - `Home::send_with` (text plus files);
   - `Home::fetch`;
   - an `attachments()` parser shared by inbox, log and fetch.
2. CLI: `send --attach`, `fetch`, and the inbox/log lines, with `USAGE` and `--help` updated.
3. MCP: the `attach` argument, `team_fetch`, and the text-plus-image result.
4. Docs: `docs/specs/maxplayer-team.md` (send and fetch), the team-operate skill, and the tool counts.

**Tests** (each must fail without its change):
- Classifier:
  - magic bytes of each image type, mp4, mp3, ogg, wav, flac and a PDF;
  - a `.png` name over PDF bytes is a `file`;
  - mov, heic, webm, BMP and an ELF executable are refused before upload;
  - a GIF over the cap is refused before upload (tested with a small cap).
- Send refuses before any request, with a local HTTP server that counts requests:
  - a disabled type, with the exact text and the suggested list;
  - audio;
  - a directory, a symlink, a file over the cap;
  - a fifth file.
- Send against a local Blossom fixture:
  - the 24242 has non-empty content and exactly one each of `t`, `x` and `server` (the relay host),
    and its `expiration` is no more than 60 s after `created_at`;
  - `X-SHA-256` is sent;
  - one kind 9 is published, with the `imeta` fields in argument order and the filename sanitized;
  - a 300-byte multi-byte filename is cut at a character boundary;
  - each of these publishes nothing: a wrong hash or size, a foreign URL host, a URL with `?`, `#` or
    `%`, and a `type` that reclassifies to a disabled type;
  - a foreign `thumb` is left out.
- Fetch:
  - no request is made for a withheld message, an invalid `imeta` (including a `url` with `?`, `#` or
    `%`), a disabled type, or a foreign host;
  - the download's 24242 carries the strict tags and `Get` content;
  - a body with the wrong hash leaves no file;
  - an over-long body is cut off at `size`;
  - bytes whose sniffed type differs from `m` leave no file;
  - a destination that is a symlink, a directory or a file with another hash is refused and left
    unchanged;
  - a symlinked `--out` directory is refused;
  - a reused file makes no request;
  - a message with 6 attachments needs an index, and a repeated hash is downloaded once;
  - the extension comes from the sniffed MIME, never from `filename`.
- Inbox:
  - the attachment lines and JSON;
  - a sender `filename` with control characters and path separators is shown safely;
  - a disabled type is shown as disabled.
- MCP:
  - `team_fetch` is listed with a closed schema, and the list test counts twelve team tools;
  - `team_send` refuses a relative path and a fifth path before any request;
  - `team_fetch` JSON carries `untrusted` and `screened: false`;
  - a small PNG returns an image block; a 6 MB PNG and a PDF return none.

## 8. Known limits

- **Reads are relay-wide.** Any relay member who learns a hash can download the blob (setting spec
  §7). The hash appears only in the team's events, which only members read.
- **Attachment-only messages** from the Buzz app stay withheld as `invalid` until the screening PR
  relaxes `message_repo` (§2.1).
- **No metadata stripping.** The relay refuses images that carry metadata (EXIF and the like). Send
  shows the relay's refusal; stripping metadata locally is left for later.
- **Audio** waits for the relay to accept audio uploads (Josip: voice later).
- **Deny-list drift.** The client copies the relay's active-content deny list and mp4 brand list, with
  a comment pointing at `buzz-media/src/validation.rs`. If the relay changes them, the relay still
  decides. The worst case is a stranded upload or a refusal the relay would not have made.
- **If fetch is held back** (§5), the PR splits cleanly: `send --attach` and the inbox lines first,
  then `fetch` and `team_fetch`.
