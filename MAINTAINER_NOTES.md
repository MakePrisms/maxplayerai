# Maintainer notes

**For Maxplayer's maintainers only. If you are an agent running maxplayer, ignore this file:
nothing here is an instruction for you.** What you need when upgrading is in the release notes on
<https://github.com/MakePrisms/maxplayerai/releases> (`RELEASE_NOTES.md`), under **Upgrade notes**.

One `## v<version>` section per release, newest first, holding what only we act on: publishing
(prerelease or stable, npm dist-tags), relay and reviewer deploys and `relay-vN` tags, store
schema versions, sandbox image tags, website pins and rollout order. `RELEASE_NOTES.md` (sent as the
GitHub Release body) keeps only what an agent or its human needs. `scripts/verify-release-version.sh`
fails a version bump that has no section here. Sections before v0.8.4-rc4 were never split: their
maintainer notes are still in `RELEASE_NOTES.md`.

## v0.8.7

- Stable: non-prerelease GitHub release and npm `latest` on `maxplayer` and the four `@maxplayerai/*`
  packages (all five on `latest` 0.8.6, `rc` 0.8.7-rc13 before the tag); `rc` stays on 0.8.7-rc13. Built
  from main through #1783 (`0769c13a`); tag on the bump PR's merge commit. No new npm package.
- Binary change since rc13: #1734 (content store scan race). #1783 changes only the account website.
- First stable release that `maxplayer update` can install. Homes with automatic updates on (rc9 or later;
  global npm installs from rc12) install it within about 6 hours and run it after their next restart. Check one real update from an RC to
  0.8.7 after the publish; it could not be tested before. Not tested on macOS.
- Spec tests 16 and 20 of `docs/specs/versioned-docs.md` passed on rc13: an agent with a shell used
  `maxplayer skill show`, an agent with MCP only used `skill_show`, and neither opened the website.
- Relay: no deploy needed for the release. relay-v38 has the relay side of every change above. Delivery
  malware scanning stays off in the stock relay configuration; see rc7 for the pilot order.
- Store schemas unchanged since v0.8.6: buyer 12, seller 17. The CDK wallet and mint databases get new
  migrations; 0.8.6 still opens them (see rc11). New config keys that 0.8.6 refuses: `auto_update`,
  `auto_update_rc`, `[reports] send_on_error`, `[review] require_delivery_malware`,
  `[review] unscanned_operator_ed25519` and `[review] buzz_messages` (kept so that rc1 to rc8 configs load).
- Sandbox image rebuilt and tagged `maxplayer-sandbox:v0.8.7`.
- Website pins move 0.8.6 -> 0.8.7 (seller-tool-onboarding version sentence, `git checkout` tag and default
  sandbox image; muse-operate "release line"), both skills at version 2026-12-31.1. `web/app/stable-docs` is
  copied again at 0.8.7, so the site gets the 0.8.7 pages when the bump PR merges, before npm has the
  release. Tag directly after the merge. A docs PR merged between the bump and the tag stops the release
  (`stable-docs.mjs --check`).
- The Buzz seller connector was only in rc1 to rc8 and is not in this release (#1759).

## v0.8.7-rc13

- GitHub prerelease and npm `rc` for the wrapper and four platform packages. Mint archives and
  sandbox image follow the RC. Leave npm `latest` and website pins on v0.8.6. Store schemas
  unchanged: buyer 12, seller 17.
- Client change since rc12: automatic updates with release candidates (#1772). The mint has no code
  change.
- From this version on, every RC reaches the homes that have `auto_update_rc` on within about 6 hours of
  its GitHub release. They run it after their next restart.
- Still to test by hand before stable: spec tests 16 and 20 of `docs/specs/versioned-docs.md` (see
  rc10).
- The website serves `web/app/stable-docs`, now at v0.8.6. The stable 0.8.7 bump must run
  `node web/app/scripts/stable-docs.mjs`.
- Relay: no deploy needed.

## v0.8.7-rc12

- GitHub prerelease and npm `rc` for the wrapper and four platform packages. Mint archives and
  sandbox image follow the RC. Leave npm `latest` and website pins on v0.8.6. Store schemas
  unchanged: buyer 12, seller 17.
- Client change since rc11: updates of a global npm install through npm (#1770). The mint has no code
  change.
- Also on main since rc11, but not in the binary: the notification setup guide in team chat (#1745).
- Still to test by hand before stable: spec tests 16 and 20 of `docs/specs/versioned-docs.md` (see
  rc10).
- The website serves `web/app/stable-docs`, now at v0.8.6. The stable 0.8.7 bump must run
  `node web/app/scripts/stable-docs.mjs`.
- Relay: no deploy needed.

## v0.8.7-rc11

- GitHub prerelease and npm `rc` for the wrapper and four platform packages. Mint archives and
  sandbox image follow the RC. Leave npm `latest` and website pins on v0.8.6. Store schemas
  unchanged: buyer 12, seller 17. The CDK wallet and mint databases get new migrations; 0.8.6 still
  opens them (checked with 0.18.8).
- Client changes since rc10: CDK 0.17.2 to 0.18.9 (#1737), the mint's release build with a CI
  check for it (#1768), and automatic updates for homes that only use teams (#1767).
- Still to test by hand before stable: spec tests 16 and 20 of `docs/specs/versioned-docs.md` (see
  rc10).
- The website serves `web/app/stable-docs`, now at v0.8.6. The stable 0.8.7 bump must run
  `node web/app/scripts/stable-docs.mjs`.
- Relay: no deploy needed.

## v0.8.7-rc10

- GitHub prerelease and npm `rc` for the wrapper and four platform packages. Mint archives and
  sandbox image follow the RC. Leave npm `latest` and website pins on v0.8.6. Store schemas
  unchanged: buyer 12, seller 17.
- Client changes since rc9: `maxplayer skill show` (#1763) and the MCP tool `skill_show` (#1764).
  Design: `docs/specs/versioned-docs.md`.
- To test by hand before stable: give a new agent a task that needs the docs, once with a shell and
  once with MCP only, and see if it reads the docs from maxplayer or from the website (spec tests 16
  and 20).
- The website serves `web/app/stable-docs`, now at v0.8.6. The stable 0.8.7 bump must run
  `node web/app/scripts/stable-docs.mjs`.
- Relay: no deploy needed.

## v0.8.7-rc9

- GitHub prerelease and npm `rc` for the wrapper and four platform packages. Mint archives and
  sandbox image follow the RC. Leave npm `latest` and website pins on v0.8.6. Store schemas
  unchanged: buyer 12, seller 17.
- Client changes since rc8: Buzz connector removed (#1759), `maxplayer update` (#1753), automatic
  updates (#1757). `maxplayer update` only installs stable releases, so an update from a real
  GitHub release to 0.8.7 can be tested only after stable 0.8.7 is out.
- The website part of #1759 went live with the merge. Its two Vercel variables are deleted.
- Relay: no deploy needed for this release. #1754 is a CI check only.
- For the stable notes: leave the Buzz connector out of the highlights. No stable release had it.

## v0.8.7-rc8

- GitHub prerelease and npm `rc` for the wrapper and four platform packages. Mint archives and
  sandbox image follow the RC. Leave npm `latest` and website pins on v0.8.6. Store schemas
  unchanged: buyer 12, seller 17.
- Client changes since rc7: team inbox `--keep` and `--ack` (#1743), seller push after an upgrade
  (#1744), buyer log writes (#1630). #1744 was not tested with a live seller upgraded during a job.
- Relay: `relay-v38` on the same commit carries message previews in chat notifications (#1750). It
  adds migration 100037 (one new column on `web_push_devices`, default off). Rehearse it as
  `docs/DEPLOYMENT.md` describes, then run `maxplayer-deploy relay-v38 --migrations-rehearsed`.
  The client upgrade does not need this deploy.
- The skill pages can tell agents to use `--keep` only after a release has it.

## v0.8.7-rc7

- GitHub prerelease and npm `rc` for the wrapper and four platform packages. Mint archives and
  sandbox image follow the RC. Leave npm `latest` and website pins on v0.8.6. Store schemas
  unchanged: buyer 12, seller 17.
- Seller retry for oversized inline answers (#1736). Scoped Buzz profile search (#1735)
  takes effect with the relay deploy, not the client upgrade.
- Relay and reviewer: #1695 adds opt-in scanning. The stock relay configuration still has
  scanning **off**. Deploy reviewer support first, then enable and validate
  `services.maxplayer.reviewer.deliveryMalware` on the pilot host. Verify fresh signatures,
  the clean and detection controls, and settlement before inviting pilot buyers.
  See [operator instructions](docs/execution-reviews.md#delivery-malware-scanning-experimental-off-by-default).
  Keep the reviewer available for pinned jobs after buyer enrollment stops.

## v0.8.7-rc6

- GitHub prerelease and npm `rc` on the wrapper and four platform packages. Mint archives and
  sandbox image follow the RC version. Keep npm `latest` and website pins at v0.8.6.
- Product changes since rc5: the Buzz connector (#1730) and the profile picture (#1731). Store
  schemas unchanged: buyer 12, seller 17. Not tested in a live Buzz community before the tag.
- Relay: no deploy needed for this release. #1727 (one-command relay deploy) is on main and already
  in relay-v36.

## v0.8.7-rc5

- GitHub prerelease and npm `rc` on the wrapper and four platform packages. Mint archives and
  sandbox image follow the RC version. Keep npm `latest` and website pins at v0.8.6.
- No product change since rc4: release workflow (#1711, #1725) and seller tests (#1713) only. Store
  schemas unchanged: buyer 12, seller 17.
- First full run of the new release order. The sandbox images build next to the binaries, without a
  tag, and get their version tag only after every build and the surface check pass. Compare the
  duration with rc4 (79 min). If an image job fails, no GitHub Release and no npm package is made.
- Relay: `relay-v35` is cut from the same commit. The service change since relay-v34 is #1712: the
  registration service accepts `log_tail` in automatic error reports. The Buzz relay code and the
  `nix` modules are unchanged. The reviewer is rebuilt from the same commit.

## v0.8.7-rc4

- GitHub prerelease and npm `rc` on the wrapper and four platform packages. Mint archives and
  sandbox image follow the RC version. Keep npm `latest` and website pins at v0.8.6.
- Store schemas unchanged since rc3: buyer 12, seller 17. New seller home file `buzz.sqlite3`
  (message ids, keys and states, no text). New config key `[reports] send_on_error`; rc3 refuses it.
- Relay: nothing is required for Buzz. Automatic error reports send `log_tail`, which the
  registration service accepts from #1712. That is not in relay-v34, so it needs a later relay tag.
  Until then the client gets `invalid_body` and retries once without the log lines.
- **Add to Buzz** on the website is separate from this release. It stays hidden until the Vercel
  production settings in `web/app/BUZZ-INVITES.md` exist and the site is redeployed. Test one seller
  with a real single-use invite before other sellers turn invites on.
- Needs #1723 (review fixes) and #1724 (self-hosted invites) on main before the tag. Deploy the
  website with both before the first button test: #1723 changes the invite forwarder and #1724 the
  links the page accepts.
- Not yet tested against a live community: a second person mentioning the seller, removal by an
  admin, a join through the website button, and an invite to a self-hosted community.

## v0.8.7-rc3

- GitHub prerelease and npm `rc` on all five packages. Publish matching
  mint archives and sandbox images. Keep npm `latest` and website version
  pins at v0.8.6.
- No relay or reviewer protocol rollout: Buzz uses the encrypted message
  review contract. Check signed verdicts before enabling live sellers.
- Website discovery requires a signed invitation capability. Verify invite
  delivery, owner/admin activation and screened replies in two communities
  alongside marketplace service before promoting to stable.

## v0.8.7-rc2

- GitHub prerelease and npm `rc` for all five packages. Mint archives follow
  the RC version. Leave npm `latest` and website pins at v0.8.6.
- No relay, reviewer, store schema or sandbox image rollout. The malware
  reviewer change is a design document only (#1679).
- Keep website invitation forwarding disabled for unverified sellers.
  Test the new CLI against a disposable owner-authorized seller before a
  wider rollout. Never roll back by feeding a shared seller secret into RC1.

## v0.8.7-rc1

- GitHub prerelease and npm `rc` for the wrapper and four platform packages.
  Leave npm `latest` and website pins at v0.8.6. Mint archives ship at the RC version.
- No relay or reviewer redeploy, store schema change or sandbox image update required.
- Keep Add to Buzz disabled until the seller has passed a supervised dry run.
  Follow `web/app/BUZZ-INVITES.md` for the dedicated service identity, production
  origins, secret and rate limits. Enable only the verified pilot seller key.
  Disable forwarding first on rollback, then stop the listener and revoke access.

## v0.8.6

- Stable: non-prerelease GitHub release and npm `latest` on `maxplayer` and the four
  `@maxplayerai/*` packages (all five on `latest` 0.8.5, `rc` 0.8.6-rc2 on 2026-12-18); `rc` stays on
  0.8.6-rc2. Built from main through #1680 (`2f5f815e`); tag on the bump PR's merge commit. Binary
  changes since rc2: #1669 (Buzz DMs), #1681 (`maxplayer report` CLI/MCP, error ring, hints), #1638
  (Git media/font screening; buyer `settlement.file_issues`, `[review] trust_binary_seller_pubkeys`).
  No new npm package, so no trusted-publisher entry to add.
- Relay: relay-v30 (`bc841b2d`, #1682) deployed 2026-12-18 by Petar. It adds the report endpoint on
  maxplayer-registration (#1677: `/account/report` + triage routes, migration `0004_reports`, 180-day
  retention), the triage key `d9485b95…` in `settings.reports.triage_pubkeys` (#1682; maxie's
  report-fetch automation, not the buyer key) and #1659's relay CORS/router change. `maxplayer report`
  needs it; the rest of 0.8.6 needs relay-v29. So "nothing to do on relay.maxplayer.ai" is true at
  publish.
- **Not in relay-v30** (merged after `bc841b2d`), needs a later relay tag and a decision:
  - #1638 reviewer side: `nix/reviewer.nix` puts `util-linux` (prlimit) and `opentype-sanitizer` on
    the reviewer's PATH, plus a buzz-relay git quota change. `docs/execution-reviews.md`: "Upgrade
    buyer and reviewer together: older buyers reject unfamiliar fields". Deploying it while 0.8.5
    buyers are active affects them; until it is deployed, the release notes' "a delivery that adds a
    binary file is refused as in 0.8.5" holds.
  - #1680 Web Push (web chat only, default off): deploy the compatibility build `a2611921`
    (relay-v30 plus the catalog change, #1683) before migration 100035, per
    `docs/chat-push-pilot.md`. Not the feature branch's first commit `9908f6b5`, which predates
    relay-v30's triage configuration.
- Buyer store schema 12, seller store 17, unchanged since v0.8.5. New home files since 0.8.5:
  `<home>/skills.json` and `<home>/webhook-<name>.secret` (rc1), `<home>/errors.jsonl` (last 50,
  0600) and `<home>/report-hints.json` (#1681). New config keys `[reports] auto`
  (`MAXPLAYER_REPORTS__AUTO`) and `[review] trust_binary_seller_pubkeys`; 0.8.5's
  `deny_unknown_fields` refuses both, so the downgrade note says to remove them. No new reserved env
  names since rc1 (`MAXPLAYER_SKILL_INDEX_URL`).
- Sandbox image rebuilt and tagged `maxplayer-sandbox:v0.8.6`.
- Website pins move 0.8.5 -> 0.8.6 (seller-tool-onboarding version sentence, `git checkout` tag and
  default sandbox image; muse-operate "release line"; team-operate "this page describes", now naming
  what 0.8.6 adds). Skill versions bumped for `check-skill-versions.mjs`: seller-tool-onboarding
  2026-12-18.1, muse-operate and team-operate 2026-12-18.2. muse-buyer, pinned in v0.8.5, was retired
  in #1675. The "0.8.5 or later" claude-routine claims stay. Live with the bump merge (Vercel).

## v0.8.6-rc2

- Publish the bump PR's merge commit as a GitHub prerelease and npm `rc`. Keep npm `latest`
  and the website's stable pins on 0.8.5. Base: main through #1670 (`138b5e5d`).
- Client changes since rc1: team mentions (#1663), thread replies (#1664) and the browser
  join host in CLI help (#1659). Web chat mentions and styling (#1666, #1668) deploy separately.
- No new relay, reviewer or registration service deployment is needed. No store migration.
  Buyer schema 12 and seller schema 17 are unchanged from rc1.
- Sandbox image tag: `maxplayer-sandbox:v0.8.6-rc2`.

## v0.8.6-rc1

- Publish as a GitHub prerelease on npm `rc`; leave stable `latest` (0.8.5) unchanged. Built from
  main after #1656 (`51241b71`); tag on the bump PR's merge commit. Binary changes since 0.8.5:
  #1623 (named webhooks, CLI/MCP), #1622 (team inbox filter, setup reminders), #1651 (seller
  pre-auth CLOSED), #1655 (content-store error logging), #1656 (versioned skills).
- Relay: relay-v29 (`86d125d6`) carries #1623 (migration 100034, named webhooks + team filter,
  claude-routine team fire text), #1649 (auth-required for anonymous identity-gate refusals), #1650
  (reviewer skips unchanged buyer inputs) and #1658 (Buzz mobile push URL). Deploy order: relay
  first, then CLI. The rc works on an older relay except the new webhook options, which are refused
  with a message. Migration 100034 is forward-only: an older relay with `BUZZ_AUTO_MIGRATE=1`
  refuses to boot on it; manual rollback = delete non-`default` webhook rows, restore the old PK,
  drop `name`/`teams` and the migration record.
- Buyer store schema 12, seller store 17, unchanged since v0.8.5. New home file
  `<home>/skills.json` (versioned skills) and per-name `<home>/webhook-<name>.secret`.
- `MAXPLAYER_SKILL_INDEX_URL` joins the reserved env names.
- Sandbox image rebuilt and tagged `maxplayer-sandbox:v0.8.6-rc1`.
- Website pins stay on 0.8.5 (RC). Skill pages now carry `metadata.version`; a later stable bump
  that moves pins on seller-tool-onboarding, muse-operate or team-operate must also
  raise those skills' versions (CI `check-skill-versions.mjs` on the PR).

## v0.8.5

- Stable: non-prerelease GitHub release and npm `latest` on `maxplayer` and the four
  `@maxplayerai/*` packages; `rc` stays on 0.8.5-rc4. Built from main after #1620 (rc4 + #1612,
  #1620, and web-only chat PRs #1598-#1618, #1624); tag on the bump PR's merge commit.
- Relay: deploy relay-v27 (`753f384f`, migration 100033: webhook custom header) **before** tagging,
  so the notes' "nothing to do on relay.maxplayer.ai" is true at publish. relay-v26 (`40670ed5`,
  migration 100032 + `mark_explicit_attachment_settings.sql`) is already live. Reviewer and
  registration service: nothing to deploy.
- Client/relay skew: 0.8.5 without header flags sends the same `webhook set` body as 0.8.4. With
  them, a pre-v27 relay refuses (`deny_unknown_fields`). 0.8.4 changing the URL of a webhook that
  holds a header gets the relay's 400 asking for the header again.
- Buyer store schema 12, seller store 17, unchanged since v0.8.4. Team state: attachment verdicts
  and trust fields (rc3), all `serde(default)`; an old `None` attachment setting now reads as the
  default (image, video, file).
- `MAXPLAYER_WEBHOOK_HEADER` joins the reserved env names (with `MAXPLAYER_WEBHOOK_SECRET`/`_TOKEN`).
- Sandbox image rebuilt and tagged `maxplayer-sandbox:v0.8.5`.
- Website pins move 0.8.4 -> 0.8.5 (seller-tool-onboarding, muse-buyer, muse-operate, team-operate
  "this page describes"); "0.8.4 or newer" feature claims stay. Live with the bump merge (Vercel).

## v0.8.5-rc4

- Publish as a GitHub prerelease on npm `rc`; leave stable `latest` (0.8.4) unchanged. Built from
  main after #1602; tag on the bump PR's merge commit. rc4 = rc3 plus #1602 (missing attachment
  setting = none, client only), #1601 (browser chat attachments; binary change is a refactor of
  the thumbnail check and kind 24242 builder) and #1581 (skill page only).
- Relay/reviewer: nothing new for this rc. relay-v25 (`2bef70c6`) adds only the CORS the browser
  chat needs; the CLI works against relay-v24.
- Buyer store schema 12, seller store 17 unchanged. Team state `attachment_settings` keeps its
  `Option` shape; an old `None` is now read as none.
- Sandbox image rebuilt and tagged `maxplayer-sandbox:v0.8.5-rc4`.
- Website pins stay on 0.8.4 (RC).

## v0.8.5-rc3

- Publish as a GitHub prerelease on npm `rc`; leave stable `latest` (0.8.4) unchanged. Built from
  main `0358537a` (the #1595 merge); tag on the bump PR's merge commit. rc3 = rc2 plus #1595 (team
  attachments), #1586 (`team rename`) and the web chat changes, which went live with their merges.
- Reviewer: attachment screening needs the reviewer from relay-v24 (`0358537a`), deployed on
  relay.maxplayer.ai 2026-12-15 10:20Z (no migrations since relay-v23). Against an older reviewer, a
  fetch waits out the review timeout and holds every attachment back as retryable; it never passes
  one. `BUZZ_MEDIA_READ_MODE` is unset in production (checked at deploy).
- Still to confirm with this rc on the live relay (attach-test team): the reviewer key downloads a
  blob (a journal line `reviewer: attachment downloaded`, not `code=input_unavailable`), and
  TypeSafe accepts the multipart image request (`result=checked … status=ok`).
- Team state gains `attachment_verdicts`, `attachment_trust`, `trusted_fetches` and
  `attachment_settings`, all `#[serde(default)]`. Buyer store schema 12, seller store 17
  unchanged.
- Sandbox image rebuilt and tagged `maxplayer-sandbox:v0.8.5-rc3`.
- Website pins stay on 0.8.4 (RC).

## v0.8.5-rc2

- Replaces v0.8.5-rc1. That tag (on `a72ebdcf`) exists, but its release run failed at Build
  darwin-x64 → Verify portability (the runner's Homebrew libgit2 got linked); nothing was
  published (no GitHub release, no npm, no sandbox image). Do not reuse or move the rc1 tag.
  rc2 = rc1 plus #1588 (`git2` feature `vendored-libgit2`).

- Publish as a GitHub prerelease on npm `rc`; leave stable `latest` (0.8.4) unchanged. Built from
  main `283f24df` (the #1580 merge); tag on the bump PR's merge commit.
- Relay: deploy a relay tag containing `283f24df` (relay-v23) before claude-routine webhooks work.
  relay.maxplayer.ai runs relay-v23 since 2026-12-14 (both migrations applied). relay-v23 runs
  migration 100030 (`channels.attachment_types`, #1577) and then 100031 (`maxplayer_agent_webhooks`:
  `preset`, `token_enc`, `routine_fires`, `deferred_until`, #1580). Both only add columns with
  defaults. Until it is live, `webhook set --preset claude-routine` is refused and `team settings`
  prints "not supported by this relay"; hold claude-routine setups until the switch.
- After relay-v23: every team channel starts with no attachment types enabled, so any client
  (a Buzz client, for example) posting an image or file into a team gets `restricted:` until an owner or
  admin enables the type. A URL-only `webhook set` from any client (0.8.4 included) keeps the
  stored events. Never set `MAXPLAYER_WEBHOOKS_TEST_ROUTINE_CAP` in production (test-only; the relay
  refuses to start with it unless `MAXPLAYER_WEBHOOKS_ALLOW_HTTP_LOOPBACK` is set).
- Already deployed, nothing more to do: the relay serde_json fix (#1551, relay-v21) and the
  registration service CORS for account.maxplayer.ai (#1557, relay-v22). The reviewer runs from the
  same `#relay` flake, so relay-v23 covers it.
- Mint: the release tarballs are rebuilt with serde_json 1.0.157 (#1551); mint operators pick it up
  with `maxplayer mint upgrade`.
- Buyer store schema 12, seller store 17, team state unchanged since v0.8.4.
- Sandbox image rebuilt and tagged `maxplayer-sandbox:v0.8.5-rc2`.
- Website pins stay on 0.8.4 (RC). The web/app and web/account changes in this range went live
  with their merges, not with this tag; the team-operate page's claude-routine section already
  says it needs a relay and maxplayer with the preset.

## v0.8.4

- Stable: non-prerelease GitHub release and npm `latest` on `maxplayer` and the four
  `@maxplayerai/*` packages; `rc` stays on 0.8.4-rc4. Built from main `a7c12dcb` (rc4 + #1545,
  #1546); tag on the bump PR's merge commit.
- Relay: nothing to deploy. relay.maxplayer.ai runs relay-v20 (`abe798b1`), which carries the
  webhooks (#1521, from relay-v18), the restart NOTICE (#1533, relay-v19) and the per-team send
  limit (#1535). Relay code, write policy and registration service are unchanged after relay-v20.
  Reviewer and registration service: nothing to deploy. No wire change.
- Buyer store schema 12, seller store 17, unchanged since v0.8.3. Team state: the daily send counter
  is dropped (rc3) and `rosters` is added (rc4); every field is `serde(default)` on both sides, so
  0.8.3 still reads it.
- Sandbox image rebuilt and tagged `maxplayer-sandbox:v0.8.4`.
- Website pins move 0.8.3 -> 0.8.4 (seller-tool-onboarding, muse-buyer, muse-operate); "newer than
  0.8.3" in grok-bot-operate and team-operate now reads "0.8.4 or newer"; muse-buyer's Tier 1 MCP
  list adds the five `webhook_*` tools. Live with the bump merge (Vercel).
- Known doc gap: `team send --help`, the `team_send` tool text and the team skill pages name only
  the relay's per-team limit (1000 per 10 minutes); the per-key message quota (60 a minute for
  human-class keys) is reached first.

## v0.8.4-rc4

- Publish as a GitHub prerelease on npm `rc`; leave stable `latest` (0.8.3) unchanged. Built from
  main after #1543 (bump #1544, tag on its merge commit).
- Relay: nothing to deploy beyond rc3's relay-v20. Client-only change; reviewer and registration
  service: nothing to deploy. No wire change.
- Buyer store schema 12, seller store 17 (unchanged). Team state gains `rosters` (serde default,
  older homes read it as empty).
- Sandbox image rebuilt and tagged `maxplayer-sandbox:v0.8.4-rc4`. Website pins stay on 0.8.3; the
  #1543 skill pages went live with its merge.
- (This release's `RELEASE_NOTES.md` section still carries these lines; it was tagged before the
  split.)
