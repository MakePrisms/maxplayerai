-- OUT-OF-BAND MAINTENANCE (MAXPLAYER): keep the team attachment settings that
-- an owner or admin chose, after migration 100032
-- (docs/specs/team-attachment-setting.md, revision 3).
--
-- 100032 adds channels.attachment_types_set with the constant default false,
-- so every existing channel counts as never set and accepts the default
-- (image, video, file). That is the decision for teams nobody configured. A
-- team whose owner or admin did set the types since migration 100030 must
-- keep them, an explicit none included. The relay stores every kind:9002 it
-- applies, in the same commit, so such a team has a stored 9002 carrying an
-- `attachments` tag. This script marks exactly those channels as set; their
-- attachment_types column already holds the chosen set.
--
-- Only 9002s the relay received after 100030 was applied count: before it,
-- the relay dropped an `attachments` tag it did not know, so such a tag
-- changed nothing. A 9002 that was later deleted still counts (its change
-- stayed applied).
--
-- When: after the relay carrying 100032 has started once (its own migrator
-- applies 100032 and records it in _sqlx_migrations; never apply it by hand),
-- and while that relay is STOPPED, so no client can send a 9002 or a message
-- mid-run (docs/database.md Rule 3: the writer that sets the flag on every
-- new 9002 is deployed first). Then start the relay again: in the background,
-- once it serves, it re-signs each kind:39000 whose `attachments` tag differs
-- from what it enforces, and these channels were unset at its first start.
-- Procedure on relay.maxplayer.ai (docs/specs/team-attachment-setting.md
-- §4.1), as root:
--   1. maxplayer-maintenance on 30 "relay upgrade"; systemctl start buzz-relay-backup.service
--   2. nixos-rebuild switch --flake "github:MakePrisms/maxplayerai/relay-vN#relay"
--   3. systemctl stop buzz-relay.service  (the maintenance flag alone blocks
--      nothing: nginx keeps proxying and answers 503 only while the relay is
--      down, so stopping it is what keeps clients out)
--   4. this script
--   5. systemctl start buzz-relay.service
--   6. check: the validation below printed 0, the relay logged "channel
--      attachment metadata reconciled" with failed=0; maxplayer-maintenance off
--
-- Idempotent and safe to rerun. Each batch takes the community-deletion lock
-- shared and touches only an active community, then commits on its own.
-- Every lock wait is capped at 5 s (lock_timeout) and every statement at
-- 10 min (statement_timeout; the marking DO block is one statement). A batch
-- that cannot get its lock stops the script with an error naming the
-- community; batches already committed stay, and a rerun continues.
--
-- Usage:
--   psql "$DATABASE_URL" -X -v ON_ERROR_STOP=1 \
--     -f scripts/maintenance/mark_explicit_attachment_settings.sql
-- On relay.maxplayer.ai: sudo -u postgres psql -d buzz -X -v ON_ERROR_STOP=1 -f <this file>
--
-- Expected: the final validation query returns 0.

SET lock_timeout = '5s';
SET statement_timeout = '10min';

\echo 'Channels to mark (an owner or admin set their attachment types):'
SELECT ch.community_id, ch.id AS channel_id, ch.name, ch.attachment_types
FROM channels ch
JOIN communities community
  ON community.id = ch.community_id
 AND community.deletion_state = 'active'
 AND community.deleted_at IS NULL
WHERE NOT ch.attachment_types_set
  AND EXISTS (
      SELECT 1
      FROM events e
      WHERE e.community_id = ch.community_id
        AND e.channel_id = ch.id
        AND e.kind = 9002
        AND e.received_at >= (SELECT installed_on FROM _sqlx_migrations WHERE version = 100030 AND success)
        AND e.tags @> '[["attachments"]]'
        AND EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) tag WHERE tag->>0 = 'attachments')
  )
ORDER BY ch.community_id, ch.id;

DO $$
DECLARE
    cutoff timestamptz;
    community_row record;
    marked bigint;
    total bigint := 0;
BEGIN
    SELECT installed_on INTO cutoff FROM _sqlx_migrations WHERE version = 100030 AND success;
    IF cutoff IS NULL THEN
        RAISE EXCEPTION 'migration 100030 (channels.attachment_types) has not run here; nothing to keep';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 100032 AND success) THEN
        RAISE EXCEPTION 'migration 100032 (channels.attachment_types_set) has not run; deploy the relay that carries it first';
    END IF;

    FOR community_row IN SELECT id FROM communities ORDER BY id LOOP
        LOOP
            -- The lock and the batch run in a block that turns a lock timeout
            -- into a clear error. COMMIT stays outside it: PL/pgSQL cannot end
            -- a transaction inside a block with an exception handler.
            BEGIN
                PERFORM pg_advisory_xact_lock_shared(
                    hashtextextended('buzz-community-deletion:' || community_row.id::text, 0));
                IF NOT EXISTS (
                    SELECT 1 FROM communities
                    WHERE id = community_row.id
                      AND deletion_state = 'active'
                      AND deleted_at IS NULL
                ) THEN
                    marked := -1;
                ELSE
                    WITH batch AS (
                        SELECT ch.id
                        FROM channels ch
                        WHERE ch.community_id = community_row.id
                          AND NOT ch.attachment_types_set
                          AND EXISTS (
                              SELECT 1
                              FROM events e
                              WHERE e.community_id = ch.community_id
                                AND e.channel_id = ch.id
                                AND e.kind = 9002
                                AND e.received_at >= cutoff
                                AND e.tags @> '[["attachments"]]'
                                AND EXISTS (
                                    SELECT 1 FROM jsonb_array_elements(e.tags) tag
                                    WHERE tag->>0 = 'attachments')
                          )
                        ORDER BY ch.id
                        LIMIT 500
                        FOR UPDATE OF ch
                    )
                    UPDATE channels c
                    SET attachment_types_set = true
                    FROM batch
                    WHERE c.community_id = community_row.id
                      AND c.id = batch.id;
                    GET DIAGNOSTICS marked = ROW_COUNT;
                END IF;
            EXCEPTION WHEN lock_not_available THEN
                RAISE EXCEPTION 'could not lock community % within lock_timeout (5 s): a community deletion or a channel write holds it',
                    community_row.id
                    USING ERRCODE = 'lock_not_available',
                          HINT = format('%s channel(s) already marked stay marked. Stop the relay (or wait '
                                        'for the deletion to finish) and rerun the script; it is idempotent.',
                                        total);
            END;
            COMMIT;
            EXIT WHEN marked <= 0;
            total := total + marked;
        END LOOP;
    END LOOP;

    IF total > 0 THEN
        RAISE NOTICE 'marked % channel(s) as set; start the relay so it re-signs their kind:39000', total;
    ELSE
        RAISE NOTICE 'marked 0 channels';
    END IF;
END $$;

-- Validation: channels in active communities with an applied `attachments`
-- 9002 that still count as unset. Expected: 0.
SELECT count(*) AS unmarked_explicit_settings
FROM channels ch
JOIN communities community
  ON community.id = ch.community_id
 AND community.deletion_state = 'active'
 AND community.deleted_at IS NULL
WHERE NOT ch.attachment_types_set
  AND EXISTS (
      SELECT 1
      FROM events e
      WHERE e.community_id = ch.community_id
        AND e.channel_id = ch.id
        AND e.kind = 9002
        AND e.received_at >= (SELECT installed_on FROM _sqlx_migrations WHERE version = 100030 AND success)
        AND e.tags @> '[["attachments"]]'
        AND EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) tag WHERE tag->>0 = 'attachments')
  );
