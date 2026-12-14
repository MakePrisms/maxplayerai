-- MAXPLAYER: webhook presets (maxplayerai docs/specs/webhook-presets.md).
-- 'generic' is the v1 signed ping. 'claude-routine' fires a Claude Code cloud scheduled
-- task's API trigger with a per-task bearer token, NIP-44 sealed to the relay's own key
-- like secret_enc. Every existing row keeps 'generic' and no token. The table is one row
-- per agent, so the new check validates inline under the lock budget.
-- routine_fires and deferred_until hold a claude-routine registration's fire budget: the
-- fires of the last hour that may have started a session (Anthropic allows 30 per hour per
-- task), and when a fire waiting on that cap or on Anthropic's 429 is due.
SET LOCAL lock_timeout = '5s';

ALTER TABLE maxplayer_agent_webhooks
    ADD COLUMN preset TEXT NOT NULL DEFAULT 'generic'
        CHECK (preset IN ('generic', 'claude-routine')),
    ADD COLUMN token_enc TEXT,
    ADD COLUMN routine_fires TIMESTAMPTZ[] NOT NULL DEFAULT '{}',
    ADD COLUMN deferred_until TIMESTAMPTZ,
    ADD CONSTRAINT maxplayer_agent_webhooks_preset_token_check
        CHECK ((preset = 'generic') = (token_enc IS NULL));
