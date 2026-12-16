-- MAXPLAYER: several named webhooks per agent, each optionally limited to some teams
-- (maxplayerai docs/specs/webhooks-named-and-team-filter.md). Every existing registration
-- becomes 'default' with teams NULL (every team), and every queued delivery belongs to
-- 'default', so nothing in flight changes. Metadata-only column adds; the key and the two
-- outbox indexes are rebuilt inline on small tables under the lock budget. Forward-only:
-- an older relay's ON CONFLICT (community_id, pubkey) no longer matches a unique key.
SET LOCAL lock_timeout = '5s';

ALTER TABLE maxplayer_agent_webhooks
    ADD COLUMN name TEXT NOT NULL DEFAULT 'default'
        CHECK (name ~ '^[a-z0-9][a-z0-9_-]{0,31}$'),
    ADD COLUMN teams UUID[] CHECK (teams IS NULL OR cardinality(teams) BETWEEN 1 AND 50);

ALTER TABLE maxplayer_agent_webhooks
    DROP CONSTRAINT maxplayer_agent_webhooks_pkey,
    ADD PRIMARY KEY (community_id, pubkey, name);

ALTER TABLE maxplayer_webhook_outbox
    ADD COLUMN name TEXT NOT NULL DEFAULT 'default';

DROP INDEX maxplayer_webhook_outbox_coalesce_idx;
CREATE UNIQUE INDEX maxplayer_webhook_outbox_coalesce_idx
    ON maxplayer_webhook_outbox (community_id, pubkey, name, team)
    WHERE state = 'pending' AND event = 'team.message' AND coalescing;

DROP INDEX maxplayer_webhook_outbox_agent_idx;
CREATE INDEX maxplayer_webhook_outbox_agent_idx
    ON maxplayer_webhook_outbox (community_id, pubkey, name)
    WHERE state IN ('pending', 'sending');
