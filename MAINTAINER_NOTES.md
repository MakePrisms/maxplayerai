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
