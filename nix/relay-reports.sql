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
--
-- `members` counts people and agents only. The service-wide team invite key
-- (maxplayer_team::INVITE_PUBKEY, docs/specs/maxplayer-team.md §12) is a normal channel member while
-- the team has a join link and leaves once every link is revoked or has expired (the sweep lags expiry
-- by up to the reconcile interval), so it is left out of `members` and shown as `invite_link_live`.
-- The literal below must equal INVITE_PUBKEY (a maxplayer-team test checks it). A test deployment
-- with its own invite key reports that key as a member.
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
          AND m.pubkey <> decode('632471e931d6d82aa4c0db89f7d97817ff020fe46d48cd30c93495b5d67b870c', 'hex')
    ) AS members,
    EXISTS (
        SELECT 1
        FROM public.channel_members m
        WHERE m.community_id = c.community_id
          AND m.channel_id = c.id
          AND m.removed_at IS NULL
          AND m.pubkey = decode('632471e931d6d82aa4c0db89f7d97817ff020fe46d48cd30c93495b5d67b870c', 'hex')
    ) AS invite_link_live,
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
-- One row per UTC day, from the day the first team was created through today, with zero rows filled
-- in. `teams_created` counts every team created that day, including ones deleted since;
-- `teams_deleted` counts teams deleted that day. `messages`, `senders` and `active_teams` count
-- kind-9 team messages sent that day (by events.created_at), in live and deleted teams alike, and leave
-- out deleted messages as team_messages does.
CREATE VIEW reports.daily_activity AS
WITH teams AS (
    SELECT community_id, id, created_at, deleted_at
    FROM public.channels
    WHERE description LIKE 'maxplayer-team/1 %'
),
created AS (
    SELECT (created_at AT TIME ZONE 'UTC')::date AS day, count(*) AS n
    FROM teams
    GROUP BY 1
),
deleted AS (
    SELECT (deleted_at AT TIME ZONE 'UTC')::date AS day, count(*) AS n
    FROM teams
    WHERE deleted_at IS NOT NULL
    GROUP BY 1
),
sent AS (
    SELECT
        (e.created_at AT TIME ZONE 'UTC')::date AS day,
        count(*) AS messages,
        count(DISTINCT e.pubkey) AS senders,
        count(DISTINCT (e.community_id, e.channel_id)) AS active_teams
    FROM public.events e
    JOIN teams t ON t.community_id = e.community_id AND t.id = e.channel_id
    WHERE e.kind = 9
      AND e.deleted_at IS NULL
    GROUP BY 1
),
days AS (
    SELECT generate_series(
        (SELECT min(day) FROM created),
        (now() AT TIME ZONE 'UTC')::date,
        interval '1 day'
    )::date AS day
)
SELECT
    d.day,
    coalesce(c.n, 0) AS teams_created,
    coalesce(x.n, 0) AS teams_deleted,
    coalesce(s.messages, 0) AS messages,
    coalesce(s.senders, 0) AS senders,
    coalesce(s.active_teams, 0) AS active_teams
FROM days d
LEFT JOIN created c ON c.day = d.day
LEFT JOIN deleted x ON x.day = d.day
LEFT JOIN sent s ON s.day = d.day
ORDER BY d.day;
-- Team cohorts: one row per creation day (UTC) and team age in days, for building a "messages by day
-- since the team was created" chart. A team is in its cohort's rows from day 0 (its creation day)
-- through today, or through the day it was deleted. `teams` is how many of the cohort's teams were
-- live for that age (so averages can divide by it), `active_teams` how many sent at least one message
-- that day, and `messages` the kind-9 team messages sent that day, without deleted messages. The
-- newest age of every cohort is today, which is still in progress.
CREATE VIEW reports.team_cohorts AS
WITH teams AS (
    SELECT
        community_id,
        id,
        (created_at AT TIME ZONE 'UTC')::date AS cohort_day,
        coalesce((deleted_at AT TIME ZONE 'UTC')::date, (now() AT TIME ZONE 'UTC')::date) AS last_day
    FROM public.channels
    WHERE description LIKE 'maxplayer-team/1 %'
),
team_days AS (
    SELECT t.community_id, t.id, t.cohort_day, a.day_n
    FROM teams t
    CROSS JOIN LATERAL generate_series(0, t.last_day - t.cohort_day) AS a(day_n)
),
sent AS (
    SELECT
        t.community_id,
        t.id,
        (e.created_at AT TIME ZONE 'UTC')::date - t.cohort_day AS day_n,
        count(*) AS messages
    FROM public.events e
    JOIN teams t ON t.community_id = e.community_id AND t.id = e.channel_id
    WHERE e.kind = 9
      AND e.deleted_at IS NULL
    GROUP BY 1, 2, 3
)
SELECT
    d.cohort_day,
    d.day_n,
    count(*) AS teams,
    count(s.messages) AS active_teams,
    coalesce(sum(s.messages), 0) AS messages
FROM team_days d
LEFT JOIN sent s ON s.community_id = d.community_id AND s.id = d.id AND s.day_n = d.day_n
GROUP BY d.cohort_day, d.day_n
ORDER BY d.cohort_day, d.day_n;
-- One row per team and UTC day on which the team sent at least one message (days without messages are
-- left out). Covers live and deleted teams (`live` tells them apart), so per-team daily charts and
-- "top teams" rankings can be built from it. `messages` counts kind-9 team messages without deleted
-- messages, as team_messages does; `senders` is the distinct senders in that team that day.
CREATE VIEW reports.team_daily_messages AS
SELECT
    c.id AS team_id,
    c.name,
    c.deleted_at IS NULL AS live,
    (e.created_at AT TIME ZONE 'UTC')::date AS day,
    count(*) AS messages,
    count(DISTINCT e.pubkey) AS senders
FROM public.channels c
JOIN public.events e
    ON e.community_id = c.community_id
   AND e.channel_id = c.id
   AND e.kind = 9
   AND e.deleted_at IS NULL
WHERE c.description LIKE 'maxplayer-team/1 %'
GROUP BY c.community_id, c.id, c.name, c.deleted_at, (e.created_at AT TIME ZONE 'UTC')::date
ORDER BY day, messages DESC, c.name;
