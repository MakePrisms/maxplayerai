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
