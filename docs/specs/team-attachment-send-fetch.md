# Team attachments: sending, screening and fetching from `maxplayer team`

**Status:** design spec, revision 3 (14 Dec 2026). No code written.
- Revision 2 fixed the advisor's round-1 findings: strict Blossom auth, a classifier that follows the
  relay's own rules, safe file placement, per-fetch limits, re-sniffing downloaded bytes, and MCP trust
  labels.
- Revision 3 folds in screening (Petar, 14 Dec: no interim states, the whole feature ships at once).
  Fetch needs a passing screening verdict from the first release. The "not screened" state and the
  open question are gone, and attachment-only messages are allowed.

**Anchor commit: `1cdecc26901e4ccda7dc0b8fab78f90968d4ef54`** (= `origin/main` after #1577). Every line
number below is written `file:line @1cdecc2`.

**Scope.** The follow-up named in `docs/specs/team-attachment-setting.md` (the *setting spec*), as one
feature:
- `maxplayer team send --attach`;
- showing attachments in `inbox` and `log`;
- screening each attachment through the content service before it can be fetched (§5), which
  replaces the setting spec's appendix;
- `maxplayer team fetch`;
- the matching MCP tools.

No relay change is needed. The relay must run #1577 before `send --attach` posts anything; until then,
every attachment in a non-DM channel would go out without the team setting being checked. The reviewer
release goes out before the client release (§8).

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
  - `accept-verdict` (`lib.rs:2439`) overrides a `Refused` verdict for one message or commit; error
    verdicts are final. There is no MCP override tool: overriding is a human decision.
  - `message_repo` refuses a kind 9 whose text is empty (`crates/maxplayer-core/src/review/team.rs:32`).
    So an attachment-only message, which the Buzz app can send, is withheld as `invalid`.
  - `Home::settings` reads the relay-signed setting (`lib.rs:1637`).
  - `reqwest` is already a dependency through `maxplayer-core` (`relay_info.rs:328`).
- **Reviewer.** `team_review` (`crates/maxplayer-core/src/reviewer.rs:1534`) answers a team request
  from a cached verdict or builds a `Plan` (`reviewer/batches.rs:38`) and sends text-only batches to
  TypeSafe's `systemone` endpoint (`reviewer.rs:76`). The client finds a verdict by its subject's `e`
  tag (`review/private.rs:708`), and two different verdicts for one subject are refused as
  `conflicting results` (`review.rs:599`). So anything reviewed separately needs its own subject, as
  team commits already have (`TEAM_COMMIT_SUBJECT_KIND`, `kinds.rs:71`, with `team_commit_event` at
  `review.rs:114`).
- **The reviewer drops what it cannot parse.** Intake (`reviewer.rs:1328`) drops a request that fails
  `validate_request_content` without replying, and `is_team` (`reviewer.rs:309`) knows only kinds 9 and
  3413. The worker is serial (`reviewer.rs:41`), so one long review delays every other one.
- **Media reads need membership.** `get_blob` (`api/media.rs:911`) checks relay membership after the
  auth (`:970`), so the reviewer key must be a relay member to download a blob. It then calls
  `media_access::enforce_read` (`:980`). That check is off by default (`BUZZ_MEDIA_READ_MODE`, `config.rs:1220`;
  nothing in the repo sets it). Under `enforce`, it requires channel authorization, which the reviewer
  does not have (§8).

## 2. Sending: `maxplayer team send <team> [--attach <path>]... [<text>]`

1. **Arguments.**
   - `--attach` comes before the text and can be repeated, up to 4 files per message.
   - The text may be left out when at least one file is attached; `message_repo` allows that from
     this release (§5.7). Without files, text is required as today.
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
   - A 39000 without the `attachments` tag (signed before the relay had the setting) is read as
     the default, image, video and file, as the relay enforces a team whose setting was never
     chosen (setting spec §2.3, revision 3). A bare tag is none.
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
   spec's suggested command. An attachment-only message has empty `content`.
7. **Output.**
   - Unchanged (`sent <event id>`), then one line per file:
     `attached <type> <filename> <size> sha256:<first 12 hex>`.
   - With `--json`: `{"id", "attachments": [{"type", "mime", "size", "sha256", "filename"}]}`.

## 3. Showing attachments: `inbox`, `log`, `watch`

- **Readable output.** Each attachment of a delivered message gets one line under its text:
  `  [image] photo.png 96×96 12 KB  sha256:3700349e…  <screening>`, where `<screening>` is the
  stored state from §5.6: `screened when fetched`, `passed`, `refused`, `cannot be screened`,
  `accepted`, `review off`, or `not screened (team trusted)` (§5.8).
- **JSON.** The message gets an `attachments` array of
  `{"index", "type", "mime", "size", "sha256", "filename", "dim", "allowed", "screening"}`, with
  `screening` one of `unchecked`, `passed`, `refused`, `unscreenable`, `accepted`, `review_off`,
  `trusted`,
  and, when a verdict exists, `verdict` (its event id) and `unsafe_ppm` or `error_code`.
- **`inbox` does not ask for screening.** Screening an attachment makes the reviewer download it (up
  to 100 MB), so it happens when a reader fetches (§4), not for every message listed. The state shown
  comes from the local journal.
- **`allowed`** says whether the team's current setting includes the type. A type the team has since
  turned off is shown as `[image, disabled in this team]` and cannot be fetched (§4).
- **Sender-chosen text.** `filename` and `mime` come from the sender. Both pass through `display_text`
  and are cut to 80 characters. They are also part of the message's own review input (§5.7), so a
  file name is screened with the text before it is shown.
- **Invalid entries.** An `imeta` that breaks any of these rules is shown as `[attachment, invalid]`
  and cannot be fetched:
  - exactly one each of `url`, `m`, `x` and `size`;
  - `x` is 64 lowercase hex digits;
  - `url` is this relay's `/media/<x>.<ext>`, under the §2.5 URL rule.
- **Warning text.** The `untrusted` field of `team_inbox` gains: "attachment file names and types are
  chosen by the sender; an attachment is screened when it is fetched, and screening lowers the risk
  but does not remove it".
- **Withheld messages** show no attachments, the same as they show no text.
- **`watch` and the webhook payload** are unchanged. They carry the event id, and a reader fetches by
  id.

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
4. **Screening.** Each remaining attachment needs a passing screening verdict before its bytes are
   downloaded (§5.6). The requests for up to 4 attachments are sent together, and the fetch waits for
   all of them, up to `review.timeout_seconds`. An attachment that does not pass is not downloaded,
   and the fetch reports why, with the `accept-verdict` command where an override exists (§5.6). The
   other attachments are still fetched, and the exit code is 3 when any attachment was held back.
5. **Download.**
   - The request is `GET <relay>/media/<x>.<ext>` with a fresh kind 24242: content `Get <sha256>`,
     tags `t get`, `x <sha256>` and `server <relay host>`, and `expiration` = `created_at` + 55 s.
     Redirects are not followed.
   - The body is streamed into a temporary file in the destination directory. The stream is cut off
     at the `imeta` `size`, and never runs past 500 MB, the largest default upload cap.
   - The SHA-256 of the bytes must equal `x`, and their length must equal `size`. Otherwise the
     temporary file is deleted and the fetch fails with `hash mismatch`. Because the verdict is bound
     to `x` (§5.2), the bytes written are the bytes the reviewer screened.
   - The bytes are re-sniffed with the §2.2 classifier and must classify to the same type as `m`.
     Otherwise the temporary file is deleted and the fetch fails with `type mismatch`. This also holds
     against a relay that does not tie `m` to the stored blob.
6. **Where it lands.**
   - The default path is `<home>/team/files/<channel>/<sha256>.<ext>`. Missing directories are created
     with mode 0700.
   - `<ext>` comes from the sniffed MIME (`png`, `jpg`, `gif`, `webp`, `mp4`, `pdf`, otherwise `bin`),
     never from the sender's `filename`.
   - `--out <dir>` writes `<dir>/<sha256>.<ext>` instead. `<dir>` must already exist and be a
     directory. It is checked with `lstat`, so a symlinked `<dir>` is refused.
   - An existing destination is opened with `O_NOFOLLOW` and must be a regular file. If its hash
     matches, it is reused without a download (screening still has to pass first). If it is a symlink,
     a directory or a file with another hash, the fetch refuses with `<path> exists and is not this
     attachment`. Nothing is overwritten.
   - A new file is first written to a temporary file in the same directory
     (`O_CREAT|O_EXCL|O_NOFOLLOW`, mode 0600). It is then placed with `link`, and the temporary file is
     unlinked. If something appeared at the destination in the meantime, the placement fails instead
     of replacing it.
7. **Output.**
   - Readable: one line per file, `<path>  <type> <filename> <size>  <screening>`, and one line per
     held-back attachment with the reason.
   - JSON: `{"files": [{"index", "path", "type", "mime", "size", "sha256", "filename", "screening",
     "verdict"}], "held": [{"index", "sha256", "screening", "verdict", "reason"}], "untrusted": "…"}`.
   - `filename` and `mime` pass through `display_text` and are cut to 80 characters, as in §3.

## 5. Screening attachments

Attachments are screened the same way messages are today (`docs/specs/maxplayer-team.md` §5): the
reading client asks the content service's reviewer before it uses an attachment, and the signed
verdict goes only to that reader. The same classifier, threshold (`review.reject_at_or_above_ppm`)
and `accept-verdict` override apply. This section replaces the setting spec's appendix.

### 5.1 When

- Screening runs at fetch time, once per attachment (§4.4). The verdict is stored in the team journal
  and re-decided offline against the current config on every later fetch, as message verdicts are
  (`lib.rs:1185`). A new request is sent only when there is no stored verdict, or the stored one is a
  retryable error.
- No screening is asked for:
  - the reader's own messages;
  - an author for whom the reader turned review off: `review.skip_member_pubkeys`, or
    `review.team_message = false`, the existing switch, which now covers a message's attachments
    too. These are fetched with `screening: review_off`.
  - any message in a team the reader marked `trust` (§5.8). These are fetched with
    `screening: trusted`.

### 5.2 Subject: one per message and attachment

A new subject kind, `TEAM_ATTACHMENT_SUBJECT_KIND = 3414`, never published as an event of its own:
- `offer`: the team repo id, as for messages;
- `commit`: the attachment's `x` (64 hex). The existing field is reused so `Subject` keeps its wire
  shape (`deny_unknown_fields` on both sides);
- `event`: `team_attachment_event(repo, message id, x)` = SHA-256 of
  `"maxplayer-team-attachment/1\0" ‖ repo ‖ "\0" ‖ message id ‖ "\0" ‖ x`, hex.

`Subject::validate` accepts kind 3414 with a team repo id and a 64-hex `commit`. The `event` binding
is checked where the message is known: in `Request::check` on both sides, and on the client by
comparing the verdict's subject with the one it built from its own journal (`wire::verify` already
requires equality).

Why message and blob together, not the blob alone: the verdict also covers the message text, file
name and type sent alongside the image (§5.4), so one blob in two messages is screened twice. Keying
it this way also keeps every verdict's `e` tag distinct, so a message verdict and its attachment
verdicts never meet the `conflicting results` rule.

### 5.3 Request

`team::Request` keeps its shape: `{subject, message, creator: null}` with the kind 9 inline, as for
a message. `Request::check` for kind 3414 requires:
- `message_repo(message)` equals `offer` (§5.7);
- `event` equals `team_attachment_event(offer, message.id, commit)`;
- the message has at least one `imeta` whose `x` equals `commit`. Every such `imeta` passes the §3
  rules against the reviewer's configured relay, and all of them agree on `m` and `size`. Repeats of
  one blob are allowed, as §4.1 deduplicates them, and the screening input lists every `filename`
  given for it.

The client sends it through `review::team::check` as for a message. `ReviewConfig::enabled` handles
kind 3414 with the same rule as kind 9 (`team_message` and `skip_member_pubkeys`).

Today `check` returns the signed event only for `Passed` and `Refused`: for an error verdict,
`wire::check_detailed` returns only the code (`review.rs:631`). For kind 3414, `check` also returns the
signed error verdict, looked up through `transport.fetch` the same way a refused one is
(`review/team.rs:165`). The journal can then store it, and `accept-verdict` can name its id (§5.6).

**An older reviewer** does not recognise kind 3414 (`is_team`, `reviewer.rs:309`). Its intake drops the
request without a reply (`reviewer.rs:1328`), so the client waits `review.timeout_seconds` and gets no
verdict.
- For an attachment subject, a timeout is shown as `no screening verdict yet (the content service
  may not screen attachments yet); try again later`. It is retryable, and no override is offered.
- That only happens if the client is released before the reviewer. §8 orders the release to avoid
  it, so no capability check is added.

### 5.4 Reviewer

`team_review` gains a kind 3414 branch. Cache lookup (`team_cache_key` of the subject) and admission
(the same per-requester bucket) come first, as today. Then:

1. **Decide before downloading.** From the `imeta` `m` and `size`:
   - a type with no screening path (below) is answered `unsupported_input`;
   - a size over that path's cap is answered `input_too_large`.

   In both cases nothing is downloaded.

   An attachment review has its own budget of 120 s for download, preparation and every provider
   call, inside `window_seconds`. Running out is `input_unavailable` (retryable). The worker is
   serial, so this bounds how long one attachment can delay other reviews.
2. **Download** from the configured relay only: `GET https://<relay host>/media/<x>.<ext>`, refusing
   any other host as `validate_git_destination` does for git. Its own kind 24242 is built as in §4.5
   (content `Get <x>`, `t get`, `x`, `server`, 55 s expiry). There are no redirects, and the body is
   streamed into the private spool (`private_spool`, `reviewer.rs:542`), cut off at `size` and at the
   path's cap.
   - A 401 or 403 is `input_unavailable`: the reviewer key is not a relay member, an operator
     problem (§8).
   - A wrong hash or length is `input_integrity`.
   - Re-sniffing must match `m` under the §2.2 classifier, or the answer is `input_integrity`.
3. **Screen by type.** Each path yields one or more provider requests. They are aggregated by the
   highest `unsafe` probability, as `Plan::classify` does for batches (`batches.rs:243`).
   - **Images** (PNG, JPEG, GIF, WebP; cap 50 MB, the relay's image cap):
     - Decode with the `image` crate (0.25, already in the lockfile), with decoder limits of
       40 megapixels and 512 MiB of allocation. Larger is `input_too_large`, and a decode failure
       is `unsupported_input`.
     - An EXIF orientation, if any, is applied before anything else. The relay refuses images with
       metadata today, so this is only a safeguard.
     - An animation is sampled at up to 4 frames, evenly spaced and including the first and the
       last.
     - Each frame is scaled with Lanczos3 so its longer side is at most 1568 px. If a side is still
       under 280 px, it is padded (not scaled up) with mid-grey to 280.
     - A frame with any transparent pixel is sent twice, flattened once on white and once on black,
       so text hidden in the alpha channel is visible in one of them.
     - Each prepared frame is encoded as PNG. A frame whose PNG is over 4 MiB is encoded instead as
       baseline JPEG at quality 90, which is well under TypeSafe's 16 MiB per image. Encoding drops
       all metadata.
     - **Provider request:** the same `safety` question and `INSTRUCTIONS` as today. The `state`
       is `{"team_attachment": {"message": <text>, "author", "filename", "mime", "size", "frames":
       [<ref>, …]}}`. The `assets` map holds one fresh UUID reference per frame, each used exactly
       once (<https://docs.typesafe.ai/images.md>).
     - The request is `multipart/form-data`: the JSON with each asset's `part`, then one file part
       per image. Multipart avoids base64's third more bytes.
     - The header `TypeSafe-Danger-Zone-Images: true` is sent.
     - Frames are packed in order into requests of at most 4 images and at most 12 MiB of image
       bytes. That leaves room under TypeSafe's 32 MiB limits for the body and for re-encoded
       images, which TypeSafe says can grow. Each request carries the same text.
     - A frame never fails for size: at 4 MiB at most, it always fits a request on its own.
     - `MAX_INPUT_BYTES` (128 KiB) stays the cap for text requests only.
     - A provider refusal of an image request is `provider_rejected`, as today. It is held back with
       no override (§5.6), because it points at a reviewer bug, not at the file.
   - **PDF** (`application/pdf`; cap 50 MB):
     - **Text.** Extract the text of every page, with the text an agent's PDF reader could see but a
       person may not:
       - invisible render mode 3;
       - any colour;
       - text outside the crop box;
       - annotations and form-field values;
       - the document info fields (title, subject, keywords, author).

       Extracted text over 2 MB is `input_too_large`. Otherwise it is reviewed through the existing
       text path:
       `Plan::from_parts` with a one-file manifest `attachment.txt` and metadata
       `{"schema": 2, "subject", "team_attachment": {message, author, filename, mime, size}}`,
       batched like a large diff.
     - **Embedded images.** Raster images (DCT, and Flate in RGB or grey) are decoded and screened
       through the image path, up to 8 per PDF.
     - **What cannot be screened.** A PDF with more than 8 images, an image filter the reviewer
       cannot decode (JBIG2, JPX), encryption, or a parse failure is `unsupported_input`. Fail
       closed: a part that cannot be read is never treated as empty.
     - **Isolation.** Parsing runs in `spawn_blocking` with the review deadline and the spool as its
       only input. The library is picked in the implementation PR; the hidden-text tests in §9 decide.
   - **Text files** (class `file`, valid UTF-8, no NUL bytes; cap 2 MB): the same text path as a
     PDF, with the file itself as `attachment.txt`. This covers Markdown, JSON, CSV, source code and
     logs.
     - 2 MB is about 90 batches of 24 KiB, which is roughly 0.5 M tokens or $0.02 at today's price,
       and well inside the 120 s budget.
     - A larger file is `input_too_large`, which a person can accept (§5.6).
   - **Everything else** is `unsupported_input` with no download:
     - video (`video/mp4`): frame sampling would need ffmpeg on the reviewer host, and the sound
       would still go unscreened;
     - archives;
     - office files;
     - other binaries.
4. **Sign.** Every verdict the kind 3414 branch signs has `x`, the blob's own hash, as
   `input_sha256`: `ok`, and the errors from steps 1–3 (`unsupported_input`, `input_too_large`,
   `input_integrity`, `input_unavailable`, `provider_*`). It does not reuse the error path's
   `input_digest(request.content)` (`reviewer.rs:1594`).
   - Refusals sent before that branch runs (`invalid_subject`, `rate_limited`, `queue_full`,
     `stale_request`, from `reply_refusal`) keep today's digest. All of them are retryable or
     invalid.
   - The client stores a verdict, or accepts one, only when its `input_sha256` is `x` (§5.6).
   - The verdict is stored and published to the requester only, as today.

### 5.5 Provider client

`TypeSafe::classify_until` gains a variant that adds the images header. `provider_body` gets a sibling
`image_body(state, frames)`, which builds the multipart request. The provider call window stays 30 s per request, and a whole attachment
review stays inside its 120 s budget (§5.4). Admission is unchanged. One attachment costs one
request slot, like a message, and the 4-attachment fetch limit keeps a reader's burst inside the bucket's 10 per minute.

### 5.6 Client decision

For each attachment, the stored or new verdict is decided with `review::team::decide`:
- **`Passed`**: fetched, `screening: passed`.
- **`Refused`**: held back with `attachment <i> refused: unsafe <ppm> ppm >= threshold <t> ppm;
  verdict <id>; `maxplayer team accept-verdict <team> <message id> <id>` overrides`.
  - `accept-verdict` looks the verdict id up among the message's own verdict and its attachment
    verdicts, and records it under that subject's `event` in `accepted`.
  - A later fetch shows `screening: accepted`.
- **Error `unsupported_input` or `input_too_large`** (`unscreenable`): held back with `attachment <i>
  cannot be screened (<code>); verdict <id>`, plus the same command.
  - This is the one new override class. These two errors are final for that blob, since a retry
    gets the same answer. Holding the file back for good would make video and archives useless, so
    a person may take the risk for one attachment.
  - `accept-verdict` accepts an error verdict only with one of these two codes.
- **Any other error** (`input_unavailable`, `provider_unavailable`, `provider_rejected`,
  `rate_limited`, `queue_full`, …), or a timeout with no verdict: held back with the code. It cannot be
  overridden, and the next fetch asks again.
- **Binding.** A verdict whose `input_sha256` is not `x` is never stored and never accepted. For
  `ok`, `Refused`, `unsupported_input`, `input_too_large` and `input_integrity`, it is treated as an
  invalid verdict, and the attachment is held back.
- **`input_integrity`**: held back, with no override. The blob does not match its `imeta`.

There is no MCP override tool, as today. `team_fetch` returns the held-back reasons with the command
for the human.

### 5.7 Attachment-only messages and file names in the message review

- `message_repo` (`review/team.rs:32`), shared by the client and the reviewer, accepts empty text
  when the event has at least one `imeta` tag. Without one, empty text is still `invalid_subject`.
- The reviewer's message input (`team_snapshot`, `reviewer.rs:1619`) gains
  `"attachments": [{"filename", "mime", "size"}]` from the message's `imeta` tags. These are the
  sender-chosen strings `inbox` shows. `team_cache_key` for kind 9 gains a `team-v2` domain, so a
  verdict cached before this change is not reused for a message with attachments.

### 5.8 Per-reader trust: `maxplayer team trust <team> --attachments screen|trust`

In a team where every member is trusted, screening only adds waiting and cost. Each reader can
switch it off for a team on their own machine:
- **Name.** `trust` is the reader's own trust in a team, and `--attachments` names what it covers.
  Later flags such as `--messages` can join it without a new command. It is distinct from `team
  settings`, which is team-wide, set by an owner or admin, and enforced by the relay.
- **Scope.** The setting is local: it is stored in the reader's team state next to `accepted`. It is
  not a team setting, and nothing on the relay or the reviewer knows about it. Screening protects
  the reader, and only the reader's own client can enforce it; any relay member can download a raw
  blob with their own key anyway.
- **`screen` (default).**
  - Every attachment needs a passing verdict (§5.6).
  - Files that cannot be screened (video, archives, office files) are held back until a person
    runs `accept-verdict`.
- **`trust`.**
  - `fetch` asks for no verdict in that team and downloads every allowed attachment, video and
    archives included.
  - Each result is labelled `screening: trusted`.
  - The team's file-type setting, the hash and type checks and safe placement (§4) still apply.
  - Message text review is unchanged. To stop screening one member's text, use
    `skip_member_pubkeys` as today.
- **Who sets it.**
  - The setting is set from the command line only; there is no MCP tool for it.
  - `maxplayer team trust <team>` with no flag prints the reader's current trust for that team.
  - `team_list` and `team_inbox` show each team's mode.
  - `team_fetch` describes the mode in its result, so the agent knows what to expect and what to
    ask its human:
    - in `screen`, a held-back attachment means "ask your human; only they decide whether to accept
      it";
    - in `trust`, "your human trusts this team; attachments are not screened".
- **Trust model.** The command line enforces the setting, not the agent. An agent with a shell
  could change it, or run `accept-verdict` itself. That is an accepted risk (Petar, 14 Dec): a
  person whose own agent works against them has bigger problems. The setting exists to stop an
  agent being talked into fetching something by a message in the chat, and to tell a
  well-behaved agent what to ask.
- **Switching back.** Going from `trust` to `screen` affects later fetches only. Files already on
  disk stay there, and their journal entry keeps `trusted` as history. `trusted` is never a
  verdict: a later fetch in `screen` mode, even one that reuses the file on disk (§4.6), needs a
  passing or accepted verdict first.
- **Leaving a team.** When a team leaves the local state (`leave`, or removal), its trust entry is
  removed with it.

## 6. MCP

- `team_send` gains an optional `attach` argument: an array of up to 4 absolute paths on the machine
  running `maxplayer mcp`. A relative path or a fifth path is refused before any request. Otherwise
  §2's rules and refusal texts apply, and `text` becomes optional when `attach` is given.
- A new tool, `team_fetch`, takes `{team, message, index?}` and returns the §4 JSON, `held` included.
  - For each fetched `image` of at most 5 MB whose re-sniffed MIME is PNG, JPEG, GIF or WebP, it
    also returns an MCP `image` content block (base64, with that MIME). A multimodal agent can then
    see the picture without reading the file.
  - Video and other files are returned as paths only.
  - The description says that attachments pass screening before they are returned, that screening
    lowers the risk of instructions aimed at the agent but does not remove it, and that a
    held-back attachment needs a human `accept-verdict`. It ends with the untrusted warning.
- `team_fetch` is the one exception to the text-only rule in `crates/maxplayer/src/mcp/team.rs:7`. Its
  result is one text block, rendered by `display_json` as today, followed by the image blocks. The MCP
  response builder gains that case, and the module comment says so.
- That makes twelve team tools. The docs that list them change with it: `AGENTS.md`,
  `BUYER-QUICKSTART`, `docs/specs/maxplayer-team.md`, the `team-operate` skill, and the list test in
  `mcp.rs`.

## 7. Implementation: one PR

1. `maxplayer-core`, review side:
   - `TEAM_ATTACHMENT_SUBJECT_KIND`, `team_attachment_event`, `Subject::validate` and
     `ReviewConfig::enabled` (kind 3414 follows `team_message`);
   - `team::Request` for kind 3414, and `message_repo` relaxed (§5.7);
   - a shared `attachments` module: the §3 `imeta` rules, the §2.2 classifier (`infer` 0.19 and the
     mp4 brand list) and the strict kind 24242 builder. It is used by the reviewer and by
     `maxplayer-team`.
2. Reviewer: the kind 3414 branch of `team_review`, the blob download, image preparation, PDF and
   text extraction, `image_body` with the images header, attachment metadata in the message input,
   and the `team-v2` cache domain.
3. `maxplayer-team`:
   - `blossom.rs`: streaming upload, the descriptor check, and streaming verified download with safe
     placement;
   - `Home::send_with` (text plus files);
   - `Home::fetch` with screening;
   - `attachment_verdicts` in the journal, and `accept_verdict` for attachment verdicts and the two
     error codes;
   - the `attachments()` parser shared by inbox, log and fetch;
   - the per-team attachment trust in `State` (`#[serde(default)]`), removed with the team, and
     `Home::set_trust`.
4. CLI: `send --attach`, `fetch`, `trust <team> [--attachments screen|trust]`, and the inbox/log
   lines, with `USAGE` and `--help` updated.
5. MCP: the `attach` argument, `team_fetch`, the text-plus-image result, and the trust mode in
   `team_list` and `team_inbox` (no tool to change it).
6. Docs: `docs/specs/maxplayer-team.md` (send, screening and fetch), the setting spec's appendix
   replaced by a pointer here, the team-operate skill, the tool counts, and the reviewer's operator
   notes (membership, images header).

New dependencies: `infer` 0.19, the PDF library (§5.4), and the `image` crate's `gif` and `webp`
features if the workspace build lacks them.

## 8. Rollout

1. **Check, before merging, with the production reviewer key:**
   - a signed `t get` from the reviewer host for a known blob returns 200, so the key is a relay
     member;
   - one TypeSafe request with the images header and a 300×300 PNG is accepted, so the organisation
     may send images ("dreamer-ready" in TypeSafe's docs);
   - the production relay's `BUZZ_MEDIA_READ_MODE` is unset or `off`/`shadow`. Under `enforce`,
     `media_access::enforce_read` refuses the reviewer, which is in no channel. That would need a relay
     change (a read grant for the configured content-service key), which this spec does not include.

   If any check fails, it is fixed before release; the feature does not ship without it.
2. Deploy the reviewer, then release the client. A client that meets an older reviewer waits out
   the timeout and holds every attachment back as retryable (§5.3). It fails no other way.
3. Live test on the attach-test team: send an image, a PDF with hidden text, a text file and an mp4.
   - Expected: the image and the text file pass and are fetched.
   - Expected: the PDF is refused.
   - Expected: the mp4 shows as `cannot be screened` and is fetched after `accept-verdict`.
   - Also send an attachment-only message from the Buzz app and see it delivered.

### Existing teams and older files

- **Team file-type setting.** Since setting spec revision 3, a team whose owner or admin never
  chose accepts image, video and file, existing teams included; one that chose keeps its choice,
  none included, and `send --attach` refuses a type outside it locally with the enable command
  (§2.3). A 39000 with no setting tag at all (signed before #1577 was deployed, and not re-signed
  since) is read as that default, the same as the relay.
- **Per-reader trust.** No entry means `screen`.
- **Local state.** Every field of the team `State` is `#[serde(default)]`, and it has no
  `deny_unknown_fields` (`crates/maxplayer-team/src/lib.rs:240`). The new fields (`attachment_verdicts`
  and the per-team trust) follow the same rule, so:
  - a state file from before this release loads with them empty;
  - an older client reading a newer file ignores them.
- **Old messages** keep their stored verdicts. Their attachments are screened when fetched (§10).

## 9. Tests

Each must fail without its change.
- Classifier:
  - magic bytes of each image type, mp4, mp3, ogg, wav, flac and a PDF;
  - a `.png` name over PDF bytes is a `file`;
  - mov, heic, webm, BMP and an ELF executable are refused before upload;
  - a GIF over the cap is refused before upload (tested with a small cap).
- Send refuses before any request, with a local HTTP server that counts requests:
  - a disabled type, with the exact text and the suggested list;
  - audio;
  - a directory, a symlink, a file over the cap;
  - a fifth file;
  - an empty text with no file.
- An attachment-only send publishes a kind 9 with empty `content`, and `message_repo` accepts it; empty
  text without `imeta` is still refused.
- Send against a local Blossom fixture:
  - the 24242 has non-empty content and exactly one each of `t`, `x` and `server` (the relay host),
    and its `expiration` is no more than 60 s after `created_at`;
  - `X-SHA-256` is sent;
  - one kind 9 is published, with the `imeta` fields in argument order and the filename sanitized;
  - a 300-byte multi-byte filename is cut at a character boundary;
  - each of these publishes nothing: a wrong hash or size, a foreign URL host, a URL with `?`, `#` or
    `%`, and a `type` that reclassifies to a disabled type;
  - a foreign `thumb` is left out.
- Fetch, against a fake reviewer and a local Blossom fixture:
  - a refused verdict, an unscreenable error, a retryable error and a timeout with no verdict (older
    reviewer) each hold the attachment back with no download, and the others in the message are
    still fetched;
  - `check` returns the signed `unsupported_input` verdict, which is stored in the journal;
  - after `accept-verdict` on the refused verdict, and on the `unsupported_input` verdict, the file is
    fetched and shows `accepted`; `accept-verdict` on a `provider_unavailable` or `input_integrity`
    verdict is refused;
  - a verdict with another subject `event` (other message, other blob) is not used, and neither is an
    `ok` or `unsupported_input` verdict whose `input_sha256` is not `x`;
  - a stored passing verdict is re-decided offline and sends no request; raising the threshold
    changes the decision;
  - review off for the author fetches with `review_off` and sends no review request;
  - in a `trust` team, fetch sends no review request, downloads an mp4 and a zip, labels them
    `trusted`, and still refuses a disabled type and a hash mismatch; after `trust <team> --attachments
    screen`, the next fetch of a new attachment asks for a verdict again;
  - `team trust` is not an MCP tool, and `team_list`/`team_inbox` show the mode;
  - a state file written by the previous release loads, its teams are in `screen`, and inbox and
    fetch work on it; a newer state file still parses in the previous release's `State` type;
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
  - the attachment lines and JSON, each `screening` state, and no review request sent by `inbox`;
  - a sender `filename` with control characters and path separators is shown safely;
  - a disabled type is shown as disabled.
- MCP:
  - `team_fetch` is listed with a closed schema, and the list test counts twelve team tools;
  - `team_send` refuses a relative path and a fifth path before any request;
  - `team_fetch` JSON carries `untrusted`, `screening` and `held`;
  - a small PNG returns an image block; a 6 MB PNG and a PDF return none.
- Reviewer, with a fake provider and a local Blossom fixture:
  - kind 3414 binding: a wrong `event`, an `x` not in the message, two `imeta` with that `x` that
    disagree on `m` or `size`, a foreign `url` host, and a non-team `offer` are each `invalid_subject`,
    with no download. Two agreeing `imeta` with one `x` are screened once, with both file names;
  - every kind 3414 verdict from the branch, `ok` and each error, has `input_sha256` = `x`;
  - a provider that never answers ends the attachment review at the 120 s budget with
    `input_unavailable`;
  - video, zip and an oversized file are answered with no download;
  - the 24242 carries the strict tags and `Get` content; a 401 is `input_unavailable`; a wrong hash and
    a re-sniff mismatch are `input_integrity`;
  - image preparation: a 4000×3000 JPEG becomes 1568×1176; a 96×96 PNG is padded to 280×280 and not
    scaled; a 10-frame GIF gives 4 frames including the first and last; a PNG with alpha is sent twice;
    a 50-megapixel image is `input_too_large`; a noisy 1568×1568 frame whose PNG is over 4 MiB is
    sent as JPEG;
  - the image request is multipart and carries the header, one asset part per reference, each
    reference used exactly once, at most 4 images and 12 MiB of image bytes, and the message text;
    6 frames make two requests, and the verdict takes the higher `unsafe`;
  - PDF: text in render mode 3, white-on-white text, an annotation and a title field each reach the
    provider input; an embedded JPEG reaches the image path; a JBIG2 image or an encrypted PDF is
    `unsupported_input`;
  - a UTF-8 file over one batch is split as a diff is; a file with a NUL byte is `unsupported_input`;
    a 3 MB text file and a PDF with 3 MB of text are `input_too_large`, and the text file is not
    downloaded;
  - the verdict's `input_sha256` is `x`; a second request for the same subject is answered from the
    cache with no download;
  - the message input lists the `imeta` file names; a message verdict cached under the old key is not
    reused for a message with `imeta`.

## 10. Known limits

- **Reads are relay-wide.** Any relay member who learns a hash can download the blob (setting spec
  §7). The hash appears only in the team's events, which only members read.
- **Screening is a classifier.** A passing verdict lowers the risk; it does not prove a file is safe.
  The `untrusted` texts say so.
- **Animations are sampled.** Up to 4 frames are screened; an instruction shown in other frames of a
  long GIF can be missed.
- **Video, audio, archives and office files** cannot be screened. A reader can fetch one only after
  a person accepts it with `accept-verdict`. Video frames (ffmpeg on the reviewer host) and office
  text are later additions with no wire change: the same subject simply starts getting `ok` verdicts.
- **Audio** also waits for the relay to accept audio uploads (Josip: voice later).
- **Messages screened before the upgrade** keep their stored text-only verdict, so the file names
  shown for them were not part of it. Each such attachment is still screened, file name included,
  when it is fetched.
- **No metadata stripping.** The relay refuses images that carry metadata (EXIF and the like). Send
  shows the relay's refusal; stripping metadata locally is left for later.
- **Deny-list drift.** The client copies the relay's active-content deny list and mp4 brand list, with
  a comment pointing at `buzz-media/src/validation.rs`. If the relay changes them, the relay still
  decides. The worst case is a stranded upload or a refusal the relay would not have made.
- **TypeSafe images are "dreamer-ready".** The request format and limits can change between releases.
  A provider change surfaces as `provider_unavailable` (retryable, never a pass) until the reviewer is
  updated.
