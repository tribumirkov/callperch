ALTER TABLE captures ADD COLUMN revoked_at INTEGER
    CHECK (revoked_at IS NULL OR state = 'revoked');
ALTER TABLE captures ADD COLUMN revoke_retire_at INTEGER
    CHECK (revoke_retire_at IS NULL OR (revoked_at IS NOT NULL AND revoke_retire_at > revoked_at));

-- stop_at bounds even an omitted join_by resolved under a later policy.
-- An out-of-range retirement deadline is represented by NULL, never by a REAL.
ALTER TABLE captures ADD COLUMN accepted_retire_at INTEGER GENERATED ALWAYS AS (
    CASE WHEN stop_at <= 9223372036854775807 - max(2592000000, future_horizon)
         THEN stop_at + max(2592000000, future_horizon) END
) VIRTUAL;

CREATE INDEX captures_retire_accepted ON captures (accepted_retire_at, id)
    WHERE state NOT IN ('queued', 'revoked') AND transcript_expires_at IS NULL;
CREATE INDEX captures_retire_revoked ON captures (revoke_retire_at, id)
    WHERE state = 'revoked';
CREATE INDEX captures_unknown_revoke ON captures (id)
    WHERE state = 'revoked' AND revoked_at IS NULL;
CREATE INDEX captures_accepted_ids ON captures (id) WHERE state <> 'revoked';

PRAGMA user_version = 7;
