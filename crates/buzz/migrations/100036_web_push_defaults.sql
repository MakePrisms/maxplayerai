SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '20s';
ALTER TABLE web_push_devices ADD COLUMN default_mode TEXT NOT NULL DEFAULT 'all' CHECK (default_mode IN ('mentions','all','muted'));
