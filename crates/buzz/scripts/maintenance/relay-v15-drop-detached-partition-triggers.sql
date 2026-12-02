-- relay-v15 upgrade repair (docs/incidents/2026-12-01-relay-v15-upgrade.md).
-- Drops the copies of triggers that migrations 0063/0065/0090/0091/0095 retire from
-- events_p*/delivery_log_p* tables that are NOT attached partitions (relispartition = false).
-- DROP TRIGGER ... ON events only reaches attached partitions, so these copies kept the retired
-- functions alive and DROP FUNCTION failed. Touches no rows. Run with the relay stopped.
BEGIN;
SET LOCAL lock_timeout = '5s';
DO $$
DECLARE r record;
BEGIN
  FOR r IN
    SELECT t.tgname, t.tgrelid::regclass AS tbl, p.proname
    FROM pg_trigger t
    JOIN pg_class c ON c.oid = t.tgrelid
    JOIN pg_proc p ON p.oid = t.tgfoid
    WHERE NOT c.relispartition AND t.tgparentid = 0 AND NOT t.tgisinternal
      AND c.relname ~ '^(events|delivery_log)_p'
      AND p.proname IN ('enqueue_push_match_job','refresh_channel_ttl_after_event_insert',
        'events_created_at_floor_guard','enforce_community_write_fence','guard_nip_rs_watermark',
        'guard_nip_rs_hard_delete','purge_soft_deleted_nip_rs','purge_soft_deleted_buzz_mesh_status',
        'guard_channel_roster_snapshot','guard_event_mention_live')
    ORDER BY 2, 1
  LOOP
    EXECUTE format('DROP TRIGGER %I ON %s', r.tgname, r.tbl);
    RAISE NOTICE 'dropped % on % (%)', r.tgname, r.tbl, r.proname;
  END LOOP;
END $$;
COMMIT;
