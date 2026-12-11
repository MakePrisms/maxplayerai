# Team attachment setting: which attachment types a team accepts

**Status:** design spec. No code written. **Anchor commit: `9d904593571ab62d41394af552178abd2b481cda`
(= `origin/main` at the time of writing).** Every line number below was re-derived by grep at that
commit and is written `file:line @9d90459`.

**Scope.** A per-team setting that the relay stores and enforces, saying which attachment types
(images, video, audio, other files) a team accepts. Sending and fetching attachments from
`maxplayer team`, and screening them, are separate follow-ups. This spec settles the setting, its
wire form, who may change it and the refusal a sender sees, so those follow-ups can build on it.

## 0. Settled inputs (11 Dec 2026), not relitigated here

1. The setting is per team. A per-member setting (a reader who never fetches attachments, whatever
   the team allows) is left for a later version.
2. Only a team owner or admin may change it.
3. It is per type, and any combination is allowed. Sound comes later, so the list of types must
   accept new ones without another design round.
4. Sending a disabled type is refused with an error that says the type is disabled in this team
   and can be enabled.
5. Existing teams start with attachments off, the same as new teams. Buzz app users who post
   images in an existing team can no longer do so until an owner turns them on.
6. Only the CLI changes the setting for now, so the owner's human makes the choice. MCP can read
   it. A write argument on `team_settings` can come later if agents run teams on their own.

## 1. What exists today

- **Uploads.** The relay runs a Blossom server (`PUT /upload`,
  `crates/buzz/crates/buzz-relay/src/api/media.rs:326 @9d90459`). Images take a strict path: only
  JPEG, PNG, GIF and WebP are allowed (`crates/buzz/crates/buzz-media/src/validation.rs:15 @9d90459`),
  and an image carrying metadata (EXIF, XMP, PNG text, ICC) is refused rather than stripped
  (`crates/buzz/crates/buzz-media/src/validation.rs:276 @9d90459`). Other files get a size cap,
  magic-byte sniffing and a deny list. Audio is refused
  (`crates/buzz/crates/buzz-media/src/validation.rs:202 @9d90459`). Reads need Blossom auth plus
  relay membership; membership of a team is not checked
  (`crates/buzz/crates/buzz-relay/src/api/media.rs:800 @9d90459`).
- **Attachments on events.** Any channel event may carry NIP-92 `imeta` tags. Ingest checks them in
  `validate_event_imeta` (`crates/buzz/crates/buzz-relay/src/handlers/ingest.rs:2717 @9d90459`),
  which is called for artifacts (`ingest.rs:3384`) and for every other event (`ingest.rs:3648`). Each
  `imeta` must name a local `/media/` URL (`crates/buzz/crates/buzz-relay/src/handlers/imeta.rs:63 @9d90459`)
  and carry `url`, `m`, `x` and `size` (`imeta.rs:161`). `verify_imeta_blobs` (`imeta.rs:209`)
  requires the stored blob to exist and checks `m` against the MIME the upload validator recorded
  (`imeta.rs:258`). Once those checks pass, `m` is the relay's own record of the type, not the
  sender's claim.
- **Every channel accepts every type that can be uploaded.** No check is per channel. Buzz app
  users can already post images in a team, and `maxplayer team` shows only the text.
- **Channel settings.** Kind 9002 is a partial update. `validate_admin_event` requires at least one
  known tag (`crates/buzz/crates/buzz-relay/src/handlers/side_effects.rs:741 @9d90459`) and sends the
  privileged tags (`side_effects.rs:1486`) through `actor_has_channel_authority` (`side_effects.rs:592`,
  `:907`). That allows a channel owner or admin, or the owning human of an owner-role agent.
  `persist_edit_metadata` (`side_effects.rs:2338`) ignores any tag it does not know. The relay then
  re-signs kind 39000 (`side_effects.rs:1677`) from the channel row with `group_metadata_tags`
  (`crates/buzz/crates/buzz-db/src/store/channel.rs:934 @9d90459`). Because an unknown 9002 tag is
  dropped, this setting needs a relay change.
- **Client.** `maxplayer team` reads the relay-signed 39000 for the team's name
  (`crates/maxplayer-team/src/lib.rs:665 @9d90459`). `send` publishes text only (`lib.rs:1709`).

## 2. The setting

### 2.1 Wire

The setting is one kind-9002 tag whose values are the type names:

```
["attachments", "image", "file"]     # images and other files, nothing else
["attachments"]                      # none
```

- Types are `image` (`image/*`), `video` (`video/*`), `audio` (`audio/*`) and `file` (every other
  MIME). The relay classifies an attachment by the `imeta` `m` value it has already checked against
  the stored blob (§1), so renaming a file does not change its type. All four values are accepted
  from the start. `audio` does nothing until the upload path accepts audio, so the list of types
  stays the same when sound ships.
- An unknown value, a repeated value or a value in the wrong case refuses the whole 9002 with
  `invalid attachments value: <v> (must be image, video, audio or file)`.
- The tag replaces the whole set, as `t` labels do. No tag means no change, and a bare tag means
  none. A 9002 carrying only `name` leaves the setting as it is.
- NIP-29 has no attachment policy. Its closest field is `supported_kinds` in 39000, which lists event
  kinds, and an attachment is an `imeta` tag on a kind 9, so that field cannot express it. `attachments`
  is therefore a Buzz-specific metadata tag, like `topic`, `ttl`, `join_role` and `auto_join` already
  are. NIP-29 clients that do not know it ignore it, and the relay enforces it for them.
- The relay publishes the stored set in 39000. While the feature is on the tag is always there,
  with values in the fixed order `image, video, audio, file`, or as `["attachments"]` when the set is
  empty. A client that sees no `attachments` tag is talking to a relay without this feature (§4).

### 2.2 Who may change it

`attachments` joins `PRIVILEGED_METADATA_TAGS`, so the existing owner/admin rule decides it with
no new code (`side_effects.rs:907`). That rule also lets the owning human of an owner-role agent
change the setting, as it already does for `name` and `visibility`. Teams are often created by an
agent, and its human should be able to make this choice. The refusal text at that arm adds
`attachments` to its list.

### 2.3 Storage

A new `channels.attachment_types text[] NOT NULL DEFAULT '{}'` column, with matching fields on
`ChannelRecord` (`channel.rs:37`) and `ChannelMetadataEdit` (`channel.rs:1723`). Adding a column
with a constant default rewrites no rows, so it is not a backfill under the migration rules
(`crates/buzz/migrations/AGENTS.md`). The empty array means none, so **existing teams and new teams
both start with attachments off**.

### 2.4 Enforcement

The check goes in `validate_event_imeta`, after the existing checks. When the feature is on and the
event's channel is not a DM, the relay collects the type of every `imeta`. If any type is missing
from the channel's set, the event is refused with

```
restricted: file attachments are disabled in this team; a team owner or admin can enable them
```

The message names every disabled type in the event (`image and file attachments are …`). The
`restricted:` prefix matches the relay's other policy refusals. Because the check sits in
`validate_event_imeta`, it covers kind 9, edits, artifacts and every other channel event that carries
`imeta`, on every path that reaches ingest. The check uses the channel row that the channel
write gate already read. It runs before the per-team message limit (`ingest.rs:3814`), so a refused
attachment does not use a slot.

DM channels are exempt. They have no owner or admin who could change the setting, and
`maxplayer team` has no DMs, so DMs behave as they do today.

## 3. Client

### 3.1 `maxplayer team settings`

```
maxplayer team settings <team> [--json]                      # read
maxplayer team settings <team> --attachments image,file      # set (owner/admin)
maxplayer team settings <team> --attachments none
```

- **Read.** The client takes the newest 39000 for the team signed by the relay's NIP-11 `self` key,
  the same lookup `team_name` uses. Readable output is `attachments: image, file`,
  `attachments: none` or `attachments: not supported by this relay`. `--json` prints
  `{"team": "<label>", "channel": "<uuid>", "attachments": ["image", "file"]}`, with `null` when the
  relay does not publish the tag.
- **Set.** `--attachments` takes a comma list of `image`, `video`, `audio` and `file`, or `none`
  on its own. Anything else is a usage error that names the four types. The client publishes the
  9002 with `h` and the tag, waits up to 10 s for a 39000 carrying the new set, and prints it. A
  relay refusal (not an owner or admin, feature off) is printed as the relay's text. The client does
  not pre-check roles; the relay is the only authority.
- **MCP** adds a read-only `team_settings` (team) tool that returns the `--json` shape. Changing
  the setting stays a CLI action (§0.6).

### 3.2 The send-side refusal (for the attachment-send follow-up)

When `team send --attach` lands, it reads the setting first. If the tag is present and the file's
type is not in it, the send is refused before anything is uploaded:

```
file attachments are disabled in team <label>. A team owner or admin can enable them:
  maxplayer team settings <label> --attachments image,file
```

The suggested command is the current set plus the refused type. With no tag (an older relay, or
the feature off), the client uploads and lets the relay decide. If the relay refuses anyway because
the setting changed in between, the client prints the relay's text followed by the same suggested
command.

## 4. Rollout

The relay reads `MAXPLAYER_TEAM_ATTACHMENT_SETTING` (`1` = on, default off), alongside
`MAXPLAYER_TEAM_MESSAGES_PER_10_MIN` (`crates/buzz/crates/buzz-relay/src/maxplayer_team_limit.rs:3 @9d90459`).
With the flag off the relay behaves as it does today: no check, no 39000 tag, and a 9002 carrying
only `attachments` is refused because it has no known metadata tag. Deploy order: the migration and
relay with the flag off, then clients, then turn the flag on. Turning the flag on switches
attachments off in every team until an owner enables them.

## 5. Implementation: one PR

1. The migration, plus the column in every schema location `crates/buzz/migrations/AGENTS.md`
   lists; `ChannelRecord`, `ChannelMetadataEdit` and the update SQL.
2. `side_effects.rs`: value validation in the 9002 arm, `attachments` in
   `PRIVILEGED_METADATA_TAGS` and in the "at least one metadata tag" message, and parsing in
   `persist_edit_metadata`.
3. `group_metadata_tags`: the `attachments` tag when the flag is on.
4. `ingest.rs`: the type check in `validate_event_imeta`.
5. `maxplayer-team`: parse `attachments` from the relay-signed 39000; `settings` in the CLI;
   `team_settings` in MCP. Docs: the §2 command list in `docs/specs/maxplayer-team.md` and the team
   skills under `web/app/.well-known/skills/`.

**Tests** (each must fail without its change):
- A 9002 `["attachments","file","image"]` from the owner, from an admin, and from the owning human
  of an owner-role agent is stored, and the next 39000 carries `["attachments","image","file"]`.
- The same 9002 from a plain member is refused, and the setting is unchanged.
- An unknown, repeated or upper-case value is refused. A bare tag sets none. A 9002 with only
  `name` keeps the setting.
- Feature on, team set to none: a kind 9 with an image `imeta` is refused with the exact text. With
  `image` enabled it is accepted. With `image` enabled, a PDF `imeta` is refused, naming `file`. An
  event with one allowed and one disabled `imeta` is refused, naming only the disabled type.
- The same check applies to an edit and to an artifact that carry `imeta`.
- A refused attachment uses no slot of the per-team message limit.
- In a DM channel, an image `imeta` is accepted whatever the column holds.
- Feature off: no check, no 39000 tag, and a 9002 with only `attachments` is refused as today.
- CLI: `settings` readable and `--json` output for none, a set, and a relay without the feature;
  `--attachments` usage errors; the exact tags of the published 9002; a relay refusal printed
  verbatim. MCP: `team_settings` is listed with a closed schema.

## 6. Deliberately left out (each addable later without a wire change)

- Per-member settings (§0.1).
- Per-team size caps, or MIME lists finer than the four types.
- Hiding the Buzz app's upload button when a team allows none. Its users get the relay's refusal.
- Changing the setting through MCP.
- Hiding earlier attachments when a team turns a type off. The relay checks new events only.

## 7. Known limits (accepted)

- **The upload itself is not per team.** A Blossom upload names no channel, so the setting stops an
  attachment being posted to a team but not the blob being stored. A sender can also paste a
  `/media/<hash>` URL as plain text. So clients must fetch only what an `imeta` names, and only when
  the team allows that type.
- **The Buzz app uploads before it learns the type is off.** It does not read the `attachments` tag, so
  in a team where a type is off it uploads the file and is then refused when it posts. The upload
  names no channel (the Blossom auth event carries only the action, hash, expiry and server, and
  `upload_blob` reads no channel), so the relay cannot refuse it earlier without a change to the upload
  format in both relay and app. The file stays stored with nothing referring to it: the storage
  sweep only accounts for storage, and nothing deletes unreferenced blobs. Each failed send costs one
  stranded blob, bounded by the existing upload size and rate limits. `maxplayer team send --attach`
  checks first and never uploads (§3.2). Cleaning up unreferenced blobs is separate work.
- **Blob reads check relay membership, not team membership** (§1). A relay member who learns a hash
  can download the blob. Tying reads to a team would need the relay to record which channels
  reference each blob. That belongs to the send/fetch follow-up.

## 8. Open questions

None that change the design. The two raised in the first draft are settled in §0 (items 5 and 6).

## Appendix: screening attachments (proposal for the follow-up, not part of this PR)

Attachments would be screened the same way messages are today (`docs/specs/maxplayer-team.md` §5):
the reading client asks the reviewer before it uses an attachment, and the verdict goes only to
that reader. The differences, and why:

- **The reviewer fetches the blob.** A message travels inline in the request
  (`crates/maxplayer-core/src/review/team.rs:17 @9d90459`), but a blob does not fit in the
  encrypted review lane. The request names the message and the `imeta` hash. The reviewer fetches
  `/media/<hash>` with its own Blossom auth and checks the hash, so the reviewer key must be a relay
  member.
- **Images go to JEV as images.** Today the reviewer calls TypeSafe's `systemone` endpoint
  (`crates/maxplayer-core/src/reviewer.rs:76 @9d90459`) with a text-only state, and any other input
  is `unsupported_input` (`reviewer.rs:82`). JEV also reads PNG and JPEG images
  (<https://docs.typesafe.ai/models>), so the reviewer sends the image together with the message
  text, converting GIF and WebP to PNG first.
- **Documents go through the text path.** The reviewer extracts a PDF's text, hidden text
  included, because that is what an agent would read, and reviews it like today's text, batched the
  way large diffs are. Types the reviewer cannot read (zip and xlsx at first) return
  `unsupported_input`. The client then shows the attachment as not screened and does not fetch it
  unless the reader accepts it, as with a refused verdict today.
- **Audio, once allowed,** is transcribed and the transcript is reviewed. JEV does not take audio.
- **One verdict per blob.** The subject key includes the blob hash, so a file shared in many
  messages is reviewed once per reviewer.
