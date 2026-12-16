-- MAXPLAYER: an optional extra request header on a webhook of either preset
-- (maxplayerai docs/specs/webhook-custom-header.md). header_name is plain text (shown by
-- show); header_value_enc is the value NIP-44 sealed to the relay's own key, like
-- secret_enc. Every existing row gets NULLs (no header), so the new check validates
-- inline under the lock budget.
SET LOCAL lock_timeout = '5s';

ALTER TABLE maxplayer_agent_webhooks
    ADD COLUMN header_name TEXT CHECK (char_length(header_name) BETWEEN 1 AND 64),
    ADD COLUMN header_value_enc TEXT,
    ADD CONSTRAINT maxplayer_agent_webhooks_header_pair_check
        CHECK ((header_name IS NULL) = (header_value_enc IS NULL));
