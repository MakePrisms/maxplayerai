-- MAXPLAYER: whether an owner or admin ever set a channel's attachment types
-- (docs/specs/team-attachment-setting.md, revision 3). While false, the
-- channel accepts the default set (image, video and file), the relay
-- publishes that set in kind:39000, and attachment_types is ignored. A
-- kind:9002 `attachments` tag sets attachment_types and this flag together,
-- so an explicit none (a bare tag) stays none.
--
-- Expand only. The constant default rewrites no rows and fills every existing
-- channel with false: existing channels count as never set, so they accept the
-- default. The few that an owner or admin set since 100030 are marked by the
-- one-off repair scripts/maintenance/mark_explicit_attachment_settings.sql,
-- run after this relay is deployed (docs/database.md Rule 3: no row updates
-- in a migration). The relay that is deployed before this one ignores the
-- column.
SET LOCAL lock_timeout = '5s';

ALTER TABLE channels
    ADD COLUMN attachment_types_set BOOLEAN NOT NULL DEFAULT false;
