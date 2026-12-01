# 2026-12-01: relay-v15 upgrade outage (~17 min)

Deploy of `relay-v15` (PR #1428, vendored Buzz synced to block/buzz `298543f55`, migrations
0061–0106 + 100026–100028) on the production relay. Petar ran the commands; maxie guided from the
channel. The relay was down from about **18:26 to 18:43 UTC** while its startup migrations failed
twice on schema objects that production has and a migration-built database does not (and the
reverse). No data was lost. The nightly backup was also found to have been failing since 2026-11-30.

## Impact

- `wss://relay.maxplayer.ai` refused connections for ~17 min (`buzz-relay.service` restart loop).
  Reviewer, registration and nginx stayed up.
- No events lost: all events are in the attached partitions `events_p2026_08` onwards (~480k rows).
  The detached tables involved hold no data (≤ 96 kB each, i.e. empty table + indexes).
- Two nightly backups (2026-11-30, 2026-12-01) failed; see "Backup" below.

## Timeline (UTC)

- 18:20 Prechecks pass: 0 duplicate listed channels; `events` 1264 MB, `audit_log` 198 MB. The
  0092 `audit_log` indexes and the 0086 `idx_events_media_edit_target` are prebuilt
  `CONCURRENTLY` and valid.
- ~18:22 `systemctl start buzz-relay-backup.service` fails: gzip writes the dump into
  `/run/buzz-relay-backup` (tmpfs, 484M) and the dump is ~537 MB. Manual dump to
  `/var/tmp/buzz-20261201T182342Z.sql.gz` (537566563 bytes), integrity-checked and copied to
  `s3://maxplayer-relay-backup/launch/pg/`.
- ~18:26 `nixos-rebuild switch --flake github:MakePrisms/maxplayerai/relay-v15#relay`. The relay
  restart-loops on **migration 0063**: `cannot drop function enqueue_push_match_job() because other
  objects depend on it`. **Outage starts.**
- First repair (drop retired-function triggers on *attached* partitions that hold their own,
  non-inherited copy) drops nothing.
- Diagnostic (0063's `DROP` run by hand in a rolled-back transaction, listing dependants) shows the
  dependants are 8 tables `events_p_past`, `events_p2026_01`…`_06`, `events_p_future` with
  `relispartition = false`: standalone tables, not partitions of `events`. Same for
  `delivery_log_p_past`, `_p2026_03`…`_06`, `_p_future`.
- Second repair (`scripts/maintenance/relay-v15-drop-detached-partition-triggers.sql`) drops the
  copies of every trigger that 0063/0065/0090/0091/0095 retire on those detached tables. The relay
  gets through 0063–0090.
- 18:38 Relay restart-loops on **migration 0091**: `trigger "trg_events_nip_rs_watermark" for table
  "events" does not exist`.
- 18:41 Read-only precheck (`relay-v15-precheck-drops.sql`) lists every object 0091–0104/100028 drop
  without `IF EXISTS` that is missing. Real blockers: the 5 triggers and 5 functions 0091 drops
  (`trg_events_nip_rs_watermark`, `trg_events_guard_nip_rs_hard_delete`,
  `trg_events_purge_soft_deleted_nip_rs`, `trg_events_purge_soft_deleted_buzz_mesh_status`,
  `trg_event_mentions_require_live_event` and their functions). The 4 rows for 0100 were false
  positives: 0097/0098 create those objects first.
- 18:43 `relay-v15-repair-0091.sql` creates no-op stand-ins (statement-level `AFTER INSERT`
  triggers whose functions `RETURN NULL`) under those names; 0091 drops them. Relay starts, reaches
  `_sqlx_migrations` `100028|110`. **Outage ends** (`buzz-relay-reports` active since 18:43:23).
- 18:45–18:47 Post-checks: NIP-11 `0.3.0`; NIP-42 auth + REQ from outside OK (`maxplayer doctor`);
  reviewer/registration/nginx/reports active; NRestarts 0 and no `ERROR` lines since the
  successful start.

## Root cause

The production database's schema does not match what replaying the migrations produces, and the
upgrade was rehearsed only on databases built by replaying them:

1. **Partition children that are standalone tables.** `events_p_past`, `events_p2026_01`…`_06`,
   `events_p_future` (and 6 `delivery_log_p*`) exist but are not attached to their parent, and
   carry their own copies of the `events` triggers. Migrations retire a trigger with
   `DROP TRIGGER … ON events`, which removes the parent's trigger and the clones on attached
   partitions only; the standalone copies kept the function alive, so `DROP FUNCTION` failed.
2. **Objects that were never created.** Migration 0009 creates the NIP-RS guard triggers and
   functions that 0091 drops; production never had them.

Both match a database bootstrapped by **pgschema** from `crates/buzz/schema/schema.sql` rather than
by the migrator. `scripts/reconcile-schema-after-pgschema.sql` documents that pgschema "emits
partition children as standalone CREATE TABLE statements" and re-attaches exactly
`events_p_past`, `events_p2026_01`…, `events_p_future`. `schema.sql` (since the 2026-10-12 sync)
also has none of the 0009 NIP-RS triggers. The relay itself only uses the migrator
(`BUZZ_AUTO_MIGRATE=1`, `nix/relay.nix`). **Not confirmed**: we have not established when or how
production was bootstrapped that way. Check with:

```sh
sudo -u postgres psql -d buzz -c "SELECT version, installed_on, execution_time FROM _sqlx_migrations WHERE version <= 12 ORDER BY 1"
```

Rows with one shared `installed_on` and near-zero `execution_time` would mean the migration
history was stamped onto an existing schema rather than executed.

### Why the rehearsal missed it

The VM rehearsal (rounds 1–4, all passing on `0be38971`) started from `relay-v13` on an empty
database, let the migrator build the schema, and then loaded synthetic data. That database had
attached partitions and the 0009 objects, so 0063 and 0091 ran cleanly. The rehearsal tested data
volume and lock behaviour (it caught the 0086 timeout and led to the prebuild step), but never
production's actual schema.

## Backup

`buzz-relay-backup` (and each `buzz-relay-backup-<db>`) wrote the dump into `$RUNTIME_DIRECTORY`,
which is under `/run`, a tmpfs sized at ~10% of RAM (484M on the t3.small). The gzipped dump outgrew
it on 2026-11-30, so the scheduled runs on 11-30 and 12-01 failed with ENOSPC. The last good scheduled
backup was `buzz-20261129T000011Z.sql.gz`. The `OnFailure` alert unit exists, but nobody noticed
the failures for two nights. Fix: PR #1503 writes the dump to `CacheDirectory`
(`/var/cache/buzz-relay-backup*`, on disk) and deletes it after upload.

## What went well

- The pre-upgrade manual backup was taken and verified before the switch, so restore stayed available
  as a rollback.
- The prebuilds for 0086/0092 worked: no migration hit a statement or lock timeout.
- Each repair was diagnosed read-only first (rolled-back transaction, precheck query) before anything
  was changed.

## Action items

- [ ] Merge and deploy PR #1503 (backup to disk); then `systemctl start buzz-relay-backup.service`
      and confirm `pg dump ok` + empty `/var/cache/buzz-relay-backup`.
- [ ] Find out why the failed-backup alert went unseen (is `backup.alertCommand` wired to anything
      a human reads?).
- [x] Rehearsal against production's schema before relay upgrades that add migrations
      (`docs/DEPLOYMENT.md`, "Before an upgrade that adds migrations").
- [ ] Confirm the bootstrap history with the `_sqlx_migrations` query above.
- [ ] Compare production's schema with a migrator-built database at `100028`
      (`pg_dump --schema-only` of both, diff) and list any remaining drift before the next upgrade.
- [ ] Drop the 14 empty detached `events_p*` / `delivery_log_p*` tables, after re-checking they
      are empty (`SELECT count(*)` on each).

## Scripts used

All in `crates/buzz/scripts/maintenance/`, specific to this upgrade:

- `relay-v15-drop-detached-partition-triggers.sql`: drops retired-function triggers on detached
  `events_p*`/`delivery_log_p*` tables (no rows touched).
- `relay-v15-precheck-drops.sql`: read-only; lists objects 0091–0104/100028 drop that are missing,
  and triggers that would block a function drop.
- `relay-v15-repair-0091.sql`: no-op stand-ins for the 10 objects 0091 drops; idempotent.
