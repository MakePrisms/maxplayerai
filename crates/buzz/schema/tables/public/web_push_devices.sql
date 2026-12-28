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
    default_mode TEXT NOT NULL DEFAULT 'all' CHECK (default_mode IN ('mentions','all','muted')),
    previews BOOLEAN NOT NULL DEFAULT false,
    PRIMARY KEY (community_id,generation),
    UNIQUE (community_id,endpoint_digest),
    UNIQUE (community_id,owner,installation)
);
CREATE INDEX web_push_pending ON web_push_devices (community_id,created_at) WHERE NOT active;
