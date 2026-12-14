-- A browser may lose the answer to either confirmation or relay creation.
-- Reserve one random channel per verified email; only its signing key can resume it.
ALTER TABLE registrations ADD COLUMN invite_signup BOOLEAN NOT NULL DEFAULT false;
CREATE TABLE starter_teams (
    email TEXT PRIMARY KEY,
    pubkey TEXT NOT NULL UNIQUE REFERENCES registrations(pubkey) ON DELETE CASCADE,
    channel UUID NOT NULL UNIQUE DEFAULT gen_random_uuid(),
    created BOOLEAN NOT NULL DEFAULT false
);
