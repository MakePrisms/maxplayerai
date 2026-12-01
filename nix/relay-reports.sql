-- Report views for read-only relay readers (services.maxplayer.relay.reports, nix/relay-reports.nix).
--
-- Applied by `buzz-relay-reports.service` as the database owner, in one transaction that first drops
-- the whole `reports` schema, so this file is the complete definition: add a report by adding a view
-- here. Readers get USAGE on the schema and SELECT on its views and nothing else; a view runs with its
-- owner's rights, so readers never need (and never get) a grant on the base tables.
--
-- Aggregates and team metadata only: no view may expose message content (events.content) or tags.
--
-- Written against crates/buzz/schema/tables/public/{channels,channel_members,events}.sql. The relay
-- drops this schema before its migrations run (ExecStartPre), so a migration that changes a column
-- used here never fails on a view dependency; if a view no longer matches the schema, only the
-- reports unit fails and the relay keeps serving.

CREATE SCHEMA reports;
REVOKE ALL ON SCHEMA reports FROM PUBLIC;

-- A team is a private stream channel whose `about` (channels.description) is
-- `maxplayer-team/1 <creator hex>` (docs/specs/maxplayer-team.md §3). Other channels (leftover Buzz
-- channels, announcement channels, open feeds) are not teams.

CREATE VIEW reports.teams_total AS
SELECT
    count(*) FILTER (WHERE deleted_at IS NULL) AS live_teams,
    count(*) FILTER (WHERE deleted_at IS NOT NULL) AS deleted_teams,
    count(*) AS created_teams
FROM public.channels
WHERE description LIKE 'maxplayer-team/1 %';

-- One row per live team. Team messages are kind-9 events whose `h` tag names the channel (stored as
-- events.channel_id); deleted messages are not counted.
CREATE VIEW reports.team_messages AS
SELECT
    c.id AS team_id,
    c.name,
    encode(c.created_by, 'hex') AS creator,
    c.created_at,
    (
        SELECT count(*)
        FROM public.channel_members m
        WHERE m.community_id = c.community_id
          AND m.channel_id = c.id
          AND m.removed_at IS NULL
    ) AS members,
    count(e.id) AS messages,
    count(DISTINCT e.pubkey) AS distinct_senders,
    max(e.created_at) AS last_message_at
FROM public.channels c
LEFT JOIN public.events e
    ON e.community_id = c.community_id
   AND e.channel_id = c.id
   AND e.kind = 9
   AND e.deleted_at IS NULL
WHERE c.description LIKE 'maxplayer-team/1 %'
  AND c.deleted_at IS NULL
GROUP BY c.community_id, c.id, c.name, c.created_by, c.created_at
ORDER BY messages DESC, c.created_at;
