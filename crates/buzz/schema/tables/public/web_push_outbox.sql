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
