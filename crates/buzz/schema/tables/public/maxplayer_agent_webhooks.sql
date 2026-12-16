-- MAXPLAYER: outgoing agent webhooks, created by migration 100029; presets added by 100031,
-- the custom header by 100033, names and team filters by 100034
-- (maxplayerai docs/specs/outgoing-webhooks.md). Keep desired-state parity with the
-- embedded SQLx migration path. No foreign keys (docs/database.md Rule 2).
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
    -- 'generic' (signed v1 ping) or 'claude-routine' (Claude Code API trigger, bearer token).
    preset TEXT NOT NULL DEFAULT 'generic' CHECK (preset IN ('generic', 'claude-routine')),
    -- NIP-44 ciphertext of the claude-routine bearer token, sealed to the relay's own key.
    token_enc TEXT,
    -- claude-routine: fires of the last hour that may have started a session (rolling cap).
    routine_fires TIMESTAMPTZ[] NOT NULL DEFAULT '{}',
    -- claude-routine: a fire waiting on the hourly cap or on Anthropic's 429 is due then.
    deferred_until TIMESTAMPTZ,
    -- Either preset: one extra request header. The name in plain text, the value NIP-44
    -- sealed to the relay's own key.
    header_name TEXT CHECK (char_length(header_name) BETWEEN 1 AND 64),
    header_value_enc TEXT,
    -- 1-32 of [a-z0-9_-]; 'default' is the v1 registration.
    name TEXT NOT NULL DEFAULT 'default' CHECK (name ~ '^[a-z0-9][a-z0-9_-]{0,31}$'),
    -- NULL: every team the agent is in; otherwise only these team (channel) ids.
    teams UUID[] CHECK (teams IS NULL OR cardinality(teams) BETWEEN 1 AND 50),
    PRIMARY KEY (community_id, pubkey, name),
    CONSTRAINT maxplayer_agent_webhooks_preset_token_check
        CHECK ((preset = 'generic') = (token_enc IS NULL)),
    CONSTRAINT maxplayer_agent_webhooks_header_pair_check
        CHECK ((header_name IS NULL) = (header_value_enc IS NULL))
);
