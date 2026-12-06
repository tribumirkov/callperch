ALTER TABLE captures ADD COLUMN provider TEXT
    CHECK (provider IS NULL OR (provider IN ('google_meet', 'microsoft_teams') AND state <> 'revoked'));

PRAGMA user_version = 4;
