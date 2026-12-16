-- MAXPLAYER: outgoing agent webhook deliveries, created by migration 100029; the webhook
-- name added by 100034.
-- Keep desired-state parity with the embedded SQLx migration path.
CREATE TABLE maxplayer_webhook_outbox (
    community_id UUID NOT NULL,
    -- evt_<ULID>; a retry keeps it so receivers can drop repeats.
    id TEXT NOT NULL CHECK (id ~ '^evt_[0-9A-HJKMNP-TV-Z]{26}$'),
    pubkey BYTEA NOT NULL CHECK (octet_length(pubkey) = 32),
    generation BIGINT NOT NULL,
    event TEXT NOT NULL,
    team UUID,
    payload JSONB NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending'
        CHECK (state IN ('pending', 'sending', 'done', 'failed')),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    -- TRUE until the worker first claims the row: only then can later messages fold into it.
    -- Kept apart from attempts, which a rate-limit deferral gives back.
    coalescing BOOLEAN NOT NULL DEFAULT TRUE,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    claim_id UUID,
    lease_until TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- The agent's webhook this delivery is for.
    name TEXT NOT NULL DEFAULT 'default',
    PRIMARY KEY (community_id, id)
);

CREATE INDEX maxplayer_webhook_outbox_due_idx
    ON maxplayer_webhook_outbox (community_id, next_attempt_at)
    WHERE state IN ('pending', 'sending');

-- One never-claimed team.message ping per (agent, webhook, team): later messages fold into it.
CREATE UNIQUE INDEX maxplayer_webhook_outbox_coalesce_idx
    ON maxplayer_webhook_outbox (community_id, pubkey, name, team)
    WHERE state = 'pending' AND event = 'team.message' AND coalescing;

-- Per-webhook queue depth, for the enqueue cap.
CREATE INDEX maxplayer_webhook_outbox_agent_idx
    ON maxplayer_webhook_outbox (community_id, pubkey, name)
    WHERE state IN ('pending', 'sending');

-- Retention pruning of finished rows.
CREATE INDEX maxplayer_webhook_outbox_finished_idx
    ON maxplayer_webhook_outbox (community_id, created_at)
    WHERE state IN ('done', 'failed');
