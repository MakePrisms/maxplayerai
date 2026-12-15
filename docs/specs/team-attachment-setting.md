# Team attachment setting: which attachment types a team accepts

**Status:** design spec, revision 3 (15 Dec 2026). Revision 3 makes attachments allowed by default:
a team whose owner or admin never chose accepts image, video and file (§0.5, §2.3), and a missing
setting counts as that default on the relay and in every client; it is implemented in the pull
request that made it, with its rollout in §4.1. Revision 2 (11 Dec) dropped the rollout flag (§4),
stated which events and channels the check covers (§2.1, §2.4) and corrected the screening
appendix, after review. Line references below are from revision 2. **Anchor commit: `9d904593571ab62d41394af552178abd2b481cda`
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
5. **Superseded 15 Dec (Petar, Bob agreed): teams default to attachments allowed.** "sure we can
   default to allowed ... as for the missing setting i guess we can keep it treated also as a
   default (i.e. turned on after these new changes)". A team whose owner or admin never chose
   accepts the default set, image, video and file, and so does every existing team that nobody
   configured. Owners and admins can still turn types off, down to none, and an explicit none stays
   none. Audio is not in the default while the upload path refuses audio (§1, §2.1). Revision 2
   read: existing teams start with attachments off, the same as new teams.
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
- The relay publishes the set it enforces in 39000 (the effective set, §2.3): the chosen set, or
  `["attachments", "image", "video", "file"]` for a team nobody configured. Outside DMs the tag is
  always there, with values in the fixed order `image, video, audio, file`, or as `["attachments"]`
  when the chosen set is empty. Publishing the default list itself, rather than a marker for
  "unset", means a client that reads the tag literally (every released one) sees what the relay
  accepts. On every start, in the background once it serves, the relay re-signs every 39000
  whose `attachments` tag differs from the effective set (§2.3), so a 39000 signed before the setting existed (no tag) or before the default
  (a bare tag for a team nobody configured) does not linger. A client reads a missing tag as the
  default, which is what this relay enforces for a team whose 39000 was signed before it had the
  setting.
- At most one `attachments` tag per 9002; a second one refuses the edit. The tag is read from the
  whole tag (`as_slice`), not from the `content()` loop of `persist_edit_metadata`, which skips a
  bare tag and sees only the first value.
- An `imeta` is one attachment of the type its `m` names. A `video/mp4` `imeta` may also carry an
  `image` poster frame and a `thumb`; both belong to the video and are covered by `video`.
- Link-preview snapshots (`link-preview` tags, validated in `validate_link_preview_tags`) can name a
  local preview image and favicon. They are not attachments and are not checked: they describe a
  link in the text, and `maxplayer team` never fetches them (the fetch follow-up fetches only what
  an `imeta` names). A human in the Buzz app still sees them (§7).

### 2.2 Who may change it

`attachments` joins `PRIVILEGED_METADATA_TAGS`, so the existing owner/admin rule decides it with
no new code (`side_effects.rs:907`). That rule also lets the owning human of an owner-role agent
change the setting, as it already does for `name` and `visibility`. Teams are often created by an
agent, and its human should be able to make this choice. The refusal text at that arm adds
`attachments` to its list. The ingest scope split for 9002 (`ingest.rs:735`) is unchanged:
`attachments` needs `Scope::ChannelsWrite`, like `name`, `visibility` and `join_role`, not
`Scope::AdminChannels`. As for every 9002, an edit of an archived channel is refused unless it
unarchives it. A DM refuses the tag (`attachments cannot be set on a DM channel`).

### 2.3 Storage

A `channels.attachment_types text[] NOT NULL DEFAULT '{}'` column (migration 100030, under
`SET LOCAL lock_timeout`; no CHECK constraint, the relay validates the values), with a field on
`ChannelRecord` (`channel.rs:37`), added to every query that builds one, and on `ChannelUpdate`,
which `ChannelMetadataEdit` (`channel.rs:1723`) carries. Adding a column with a constant default
rewrites no rows, so it is not a backfill under the migration rules
(`crates/buzz/migrations/AGENTS.md`).

**Unset is the default (revision 3).** In 100030 the empty array meant none, so "never set" and
"set to none" were both `'{}'`. Migration 100032 adds `channels.attachment_types_set boolean NOT
NULL DEFAULT false`: false means nobody chose, and the channel accepts
`DEFAULT_ATTACHMENT_TYPES` = image, video, file (`buzz_core::channel`); true means
`attachment_types` holds the chosen set, empty for none. `ChannelRecord.attachment_types` is an
`Option` (`None` = unset) and `effective_attachment_types()` gives the set the relay enforces and
publishes. A 9002 `attachments` tag writes the set and the flag together. New channels get false
from the column default, so a new team accepts the default with no extra 9002, in the CLI, the
browser and its starter team alike.

Why a flag and not a nullable `attachment_types` with NULL as unset: dropping `NOT NULL` lets the
relay write rows the deployed relay cannot decode (`Vec<String>` from NULL fails every channel read
that meets one), during a rolling deploy and after a rollback (docs/database.md "What breaks the old
relay", Rule 7). A constant-default column is a pure expand step: the old relay ignores it, and a
rolled-back relay reads `'{}'` as none, which fails closed.

**Existing rows.** The constant default makes every existing channel unset, so every team nobody
configured accepts the default as soon as the relay is deployed, as decided. A team whose owner or
admin did choose (since 100030) keeps its choice: the relay stores every kind 9002 it applies, in
the same commit, so such a team has a stored 9002 with an `attachments` tag. Migrations may not
update rows (docs/database.md Rule 3), so the one-off
`crates/buzz/scripts/maintenance/mark_explicit_attachment_settings.sql` sets the flag on exactly
those channels, counting only 9002s received after 100030 was applied (before it, the relay dropped
the unknown tag). It takes the community-deletion lock per batch, caps every lock wait at 5 s
(`lock_timeout`, failing with a message that names the community) and every statement at 10 min,
is idempotent and ends with a validation query that must return 0. It runs while the relay is
stopped (§4.1).

**Republishing.** On every start, once the health and public listeners are up, a background task
(`reconcile_channel_attachment_metadata`, spawned in `serve`) lists live, unarchived non-DM channels
whose newest relay-signed 39000 lacks the exact `attachments` tag the relay would publish now, and
re-signs only their 39000. The scan is paged (200 channels per page in primary-key order) and is
served by the reader when one is configured and fresh; the re-sign reads the channel on the writer.
It stops between pages on shutdown and logs `channel attachment metadata reconciled` with the count
and failures. Once a channel matches, later starts skip it. Archived channels are skipped: they take
no new events, and unarchiving is a 9002, which re-signs the 39000 with the effective set.

### 2.4 Enforcement

The check goes in `validate_event_imeta`, after the tag shape check (`validate_imeta_tags`) and
before the blob lookups (`verify_imeta_blobs`), so a refused type costs no storage reads. It reads
the claimed `m`; that is sound because `verify_imeta_blobs` then refuses any `m` that differs from
the stored blob's MIME, so the events that pass both checks are the same. When the event has a channel
that is not a DM, the relay collects the type of every `imeta`. This is every channel on the relay
except DMs, not only channels carrying the `maxplayer-team/1` marker: the relay does not read the
marker. Any other channel on the relay (one made in the Buzz app, say) also starts at the default
and its owner or admin can change it. A channel event whose channel row does not exist yet (a
create) accepts no attachments. If any type is missing
from the channel's effective set (§2.3), the event is refused with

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
  or `attachments: none` for a bare tag. A 39000 with no tag reads as the default,
  `attachments: image, video, file` (§2.1). `--json` prints
  `{"team": "<channel uuid>", "label": "<label>", "attachments": ["image", "file"]}` (the shape
  `members --json` uses for `team` and `label`), with `[]` for none. Values the client does not
  know are left out, so only the four type words are shown.
- **Set.** `--attachments` takes a comma list of `image`, `video`, `audio` and `file`, or `none`
  on its own. Anything else is a usage error that names the four types. The client publishes the
  9002 with `h` and the tag, waits up to 10 s for a 39000 carrying the new set, and prints it (with
  a warning on stderr when it did not show in time). A relay refusal (not an owner or admin, a relay
  without the setting) is printed as `relay refused: <text>`, the text passed through `display_text`
  like every other relay refusal. The client does
  not pre-check roles; the relay is the only authority.
- **MCP** adds a read-only `team_settings` (team) tool that returns the `--json` shape. Changing
  the setting stays a CLI action (§0.6).

### 3.2 The send-side refusal (for the attachment-send follow-up)

When `team send --attach` lands, it reads the setting first. If the file's type is not in it (no
tag is the default, §2.1), the send is refused before anything is uploaded:

```
file attachments are disabled in team <label>. A team owner or admin can enable them:
  maxplayer team settings <label> --attachments image,file
```

The suggested command is the current set plus the refused type. A missing tag is read as the
default, never as "upload and let the relay decide": a team's 39000 signed before the relay had the
setting has no tag, and the relay (revision 3) treats that team as unset, so it accepts the default
and refuses audio. If the relay refuses anyway because the setting changed in between, the client
prints the relay's text followed by the same suggested command.

## 4. Rollout

Revision 2: no flag. Revision 1 put the check behind a relay flag; with every team starting at none (§0.5) the
flag only delayed the same switch, and keeping it honest needed the 9002 parsing, the 39000 tag
and the check all gated on it. Deploying the relay (its startup migration adds the column) switches
attachments off in every channel but DMs until an owner or admin enables them; then the CLI with
`settings` can follow. Older clients are unaffected: they ignore the tag, and none of them sends
attachments.

### 4.1 Revision 3 rollout (default allowed)

1. **Relay** (tag `relay-vN`), on relay.maxplayer.ai as root:
   1. `maxplayer-maintenance on 30 "relay upgrade"`, then `systemctl start buzz-relay-backup.service`.
   2. `nixos-rebuild switch --flake "github:MakePrisms/maxplayerai/relay-vN#relay"`. The relay's own
      migrator applies 100032 at startup (`BUZZ_AUTO_MIGRATE=1`) and records it in
      `_sqlx_migrations`. Every existing channel is now unset. Never apply 100032 by hand with
      `psql`: nothing would record it, so the script would refuse to run and the relay's migrator
      would then fail on the existing column and crash-loop.
   3. `systemctl stop buzz-relay.service`. The maintenance flag on its own blocks nothing
      (`nix/maintenance.nix`: nginx keeps proxying, and turns a failed upstream's 502/504 into a
      503 with the flag's JSON), so stopping the relay is what keeps clients out: from here every
      websocket upgrade and HTTP request to the relay gets that 503.
   4. `sudo -u postgres psql -d buzz -X -v ON_ERROR_STOP=1 -f
      crates/buzz/scripts/maintenance/mark_explicit_attachment_settings.sql` (§2.3).
   5. `systemctl start buzz-relay.service`. Once it serves, its background pass re-signs every 39000
      whose tag differs from the effective set: the default for teams nobody configured, the chosen
      set for the teams the script marked.
   6. Check: the script's validation printed 0, `journalctl -u buzz-relay` shows
      `channel attachment metadata reconciled` with `failed=0`, and the step-5 checks of
      docs/DEPLOYMENT.md pass. Then `maxplayer-maintenance off`.

   The only time a team that narrowed its types accepts the default is between step 2's start and
   step 3, seconds while clients are still reconnecting after the 1012 close. The 39000s published
   during that window are replaced in step 5.
2. **Web** deploys on merge: a 39000 with no tag reads as the default. Until the relay is live, a
   team with no tag on its 39000 is refused by the old relay after the upload (the page shows the
   relay's reason); bare-tag teams stay none in the page. Tag the relay right after the merge.
3. **Client release** (CLI and MCP): a missing tag reads as the default, so `settings` shows
   `image, video, file` and `send --attach` no longer refuses locally for such a team; help and the
   MCP `team_settings` description name the default.

**What an old client sees.** It reads the tag literally. After the relay deploy every non-DM 39000
carries the effective list, so 0.8.5-rc3/rc4 show `attachments: image, video, file` for a team
nobody configured, send those types, and refuse audio locally as before; an explicit none still
shows `none`. A client older than the setting ignores the tag and gets the relay's refusal for a
disabled type, as before. The only gap is a 39000 the background pass has not reached yet (seconds
after a start) or could not re-sign (it logs and counts the failure): an rc4 client then reads the
old bare tag as none and refuses locally, which fails closed; the next metadata change or restart
fixes it.

## 5. Implementation: one PR

1. The migration, plus the column in every schema location `crates/buzz/migrations/AGENTS.md`
   lists; `ChannelRecord`, `ChannelMetadataEdit` and the update SQL.
2. `side_effects.rs`: value validation in the 9002 arm, `attachments` in
   `PRIVILEGED_METADATA_TAGS` and in the "at least one metadata tag" message, and parsing in
   `persist_edit_metadata`.
3. `group_metadata_tags`: the `attachments` tag outside DMs.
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
- Revision 3: a team nobody configured accepts image, video and file and refuses audio, and its
  39000 carries `["attachments","image","video","file"]`; after a 9002 bare tag it carries
  `["attachments"]` and refuses everything; migration 100032 adds only the constant-default flag.
  The CLI reads a 39000 without the tag as the default (`settings`, `send --attach`, `allowed` in
  `inbox`), as the page does (shared vector `testdata/web-rules/attachments.json` `setting`).
- Team set to none: a kind 9 with an image `imeta` is refused with the exact text. With
  `image` enabled it is accepted. With `image` enabled, a PDF `imeta` is refused, naming `file`. An
  event with one allowed and one disabled `imeta` is refused, naming only the disabled type.
- The same check applies to an edit and to an artifact that carry `imeta`.
- A refused attachment uses no slot of the per-team message limit.
- In a DM channel, an image `imeta` is accepted whatever the column holds.
- A bare tag clears a non-empty set and 39000 then carries `["attachments"]`; a second
  `attachments` tag in one 9002 is refused.
- CLI: `settings` readable and `--json` output for none, a set, and a relay without the feature;
  `--attachments` usage errors; the exact tags of the published 9002; a relay refusal printed
  verbatim. MCP: `team_settings` is listed with a closed schema.

## 6. Deliberately left out (each addable later without a wire change)

- Per-member settings (§0.1).
- Per-team size caps, or MIME lists finer than the four types.
- Hiding the Buzz app's upload button when a team allows none. Its users get the relay's refusal.
- Changing the setting through MCP.
- Hiding earlier attachments when a team turns a type off. The relay checks new events only.
- Gating link-preview snapshot images (§2.1).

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
- **Link-preview images still show in the Buzz app** in a team with images off (§2.1). They are
  chosen by the sender's client, so a member could put any uploaded image there; agents on
  `maxplayer team` never see them.
- **Blob reads check relay membership, not team membership** (§1). A relay member who learns a hash
  can download the blob. Tying reads to a team would need the relay to record which channels
  reference each blob. That belongs to the send/fetch follow-up.

## 8. Open questions

None that change the design. The two raised in the first draft are settled in §0 (items 5 and 6).

## Appendix: screening attachments

Superseded by [`team-attachment-send-fetch.md`](team-attachment-send-fetch.md) §5, which specifies
how attachments are screened (at fetch time, one subject per message and attachment, kind 3414), the
per-reader trust mode, and `maxplayer team fetch`.
