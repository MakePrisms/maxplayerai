-- MAXPLAYER: outgoing agent webhooks (maxplayerai docs/specs/outgoing-webhooks.md).
-- Two new tenant-owned tables; no triggers, functions or foreign keys.
SET LOCAL lock_timeout = '5s';

CREATE TABLE maxplayer_agent_webhooks (
    community_id UUID NOT NULL,
    pubkey BYTEA NOT NULL CHECK (octet_length(pubkey) = 32),
    url TEXT NOT NULL CHECK (char_length(url) BETWEEN 1 AND 2048),
    events TEXT[] NOT NULL,
    -- NIP-44 ciphertext of the signing secret, sealed to the relay's own key.
    secret_enc TEXT NOT NULL,
    prev_secret_enc TEXT,
    prev_secret_until TIMESTAMPTZ,
    enabled BOOLEAN NOT NULL DEFAULT TRUE,
    disabled_at TIMESTAMPTZ,
    last_delivery_at TIMESTAMPTZ,
    last_status INTEGER,
    last_error TEXT,
    consecutive_failures INTEGER NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    first_failure_at TIMESTAMPTZ,
    generation BIGINT NOT NULL DEFAULT 1,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (community_id, pubkey)
);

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
    PRIMARY KEY (community_id, id)
);

CREATE INDEX maxplayer_webhook_outbox_due_idx
    ON maxplayer_webhook_outbox (community_id, next_attempt_at)
    WHERE state IN ('pending', 'sending');

-- One never-claimed team.message ping per (agent, team): later messages fold into it.
CREATE UNIQUE INDEX maxplayer_webhook_outbox_coalesce_idx
    ON maxplayer_webhook_outbox (community_id, pubkey, team)
    WHERE state = 'pending' AND event = 'team.message' AND coalescing;

-- Per-agent queue depth, for the enqueue cap.
CREATE INDEX maxplayer_webhook_outbox_agent_idx
    ON maxplayer_webhook_outbox (community_id, pubkey)
    WHERE state IN ('pending', 'sending');

-- Retention pruning of finished rows.
CREATE INDEX maxplayer_webhook_outbox_finished_idx
    ON maxplayer_webhook_outbox (community_id, created_at)
    WHERE state IN ('done', 'failed');
