-- MAXPLAYER: the attachment types a channel accepts
-- (docs/specs/team-attachment-setting.md). A channel owner or admin sets the
-- whole set with kind:9002 ["attachments", <type>...]; the relay publishes it
-- in kind:39000 and refuses an event whose imeta names a type outside it. The
-- types are image, video, audio and file; the relay validates them, so there
-- is no CHECK constraint here. The constant default (none) fills existing rows
-- without a table rewrite: every existing channel starts with attachments off.
-- DM channels ignore the column.
SET LOCAL lock_timeout = '5s';

ALTER TABLE channels
    ADD COLUMN attachment_types TEXT[] NOT NULL DEFAULT '{}';
