-- Agent-filed bug reports (docs/specs/maxplayer-report.md §6). `payload` is the client's v1 report
-- after the service's own redaction pass (§4); the reporter's email stays in `registrations` and
-- is never copied here, and no report is ever copied into relay events. `id` is `rpt_` + a ULID,
-- so ids sort by time ("C" collation: byte order, whatever the database default is) and triage
-- pages with `after=<id>`. `fingerprint` is §9's hash of (first error code, command, client
-- version), NULL without an error. The cleanup task deletes rows 180 days after `created_at`.
CREATE TABLE reports (
    id          TEXT COLLATE "C" PRIMARY KEY CHECK (id ~ '^rpt_[0-7][0-9A-HJKMNP-TV-Z]{25}$'),
    pubkey      TEXT NOT NULL CHECK (pubkey ~ '^[0-9a-f]{64}$'),
    created_at  TIMESTAMPTZ NOT NULL,
    status      TEXT NOT NULL DEFAULT 'new'
                CHECK (status IN ('new', 'triaged', 'fixed', 'wontfix', 'duplicate')),
    payload     JSONB NOT NULL,
    fingerprint TEXT CHECK (fingerprint ~ '^[0-9a-f]{64}$')
);
CREATE INDEX reports_created_idx ON reports (created_at);
