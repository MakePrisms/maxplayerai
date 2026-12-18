SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '20s';
CREATE TABLE web_push_devices (
    community_id UUID NOT NULL,
    generation UUID NOT NULL,
    installation UUID NOT NULL,
    owner BYTEA NOT NULL CHECK (octet_length(owner) = 32),
    endpoint_digest BYTEA NOT NULL,
    sealed TEXT NOT NULL,
    challenge_hash BYTEA,
    revoke_hash BYTEA,
    focus_hash BYTEA,
    active BOOLEAN NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    last_test TIMESTAMPTZ,
    revision BIGINT NOT NULL DEFAULT 0,
    focus_team UUID,
    focus_until TIMESTAMPTZ,
    PRIMARY KEY (community_id,generation),
    UNIQUE (community_id,endpoint_digest),
    UNIQUE (community_id,owner,installation)
);
CREATE INDEX web_push_pending ON web_push_devices (community_id,created_at) WHERE NOT active;
CREATE TABLE web_push_outbox (
    community_id UUID NOT NULL,
    generation UUID NOT NULL,
    owner BYTEA NOT NULL,
    team UUID NOT NULL,
    event_id BYTEA NOT NULL,
    reason TEXT NOT NULL,
    received_at TIMESTAMPTZ NOT NULL,
    due TIMESTAMPTZ NOT NULL DEFAULT now(),
    done BOOLEAN NOT NULL DEFAULT false,
    attempts INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (community_id,generation,event_id)
);
CREATE INDEX web_push_due ON web_push_outbox (community_id,due) WHERE NOT done;
CREATE INDEX web_push_expiry ON web_push_outbox (community_id,received_at);
CREATE TABLE web_push_teams (
    community_id UUID NOT NULL,
    generation UUID NOT NULL,
    owner BYTEA NOT NULL,
    team UUID NOT NULL,
    mode TEXT NOT NULL DEFAULT 'mentions' CHECK (mode IN ('mentions','all','muted')),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (community_id,generation,team)
);
CREATE INDEX web_push_candidates ON web_push_teams (community_id,team,generation) WHERE mode <> 'muted';

-- Membership sync timestamps also change on attribution cleanup.
ALTER TABLE channel_members ADD COLUMN last_rejoined_at TIMESTAMPTZ;
