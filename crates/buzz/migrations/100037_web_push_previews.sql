SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '20s';
ALTER TABLE web_push_devices ADD COLUMN previews BOOLEAN NOT NULL DEFAULT false;
