-- MAXPLAYER: outgoing agent webhook deliveries, created by migration 100029.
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
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    claim_id UUID,
    lease_until TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (community_id, id)
);

CREATE INDEX maxplayer_webhook_outbox_due_idx
    ON maxplayer_webhook_outbox (community_id, next_attempt_at)
    WHERE state IN ('pending', 'sending');

-- One unattempted team.message ping per (agent, team): later messages fold into it.
CREATE UNIQUE INDEX maxplayer_webhook_outbox_coalesce_idx
    ON maxplayer_webhook_outbox (community_id, pubkey, team)
    WHERE state = 'pending' AND event = 'team.message' AND attempts = 0;
