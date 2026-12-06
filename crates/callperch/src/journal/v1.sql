CREATE TABLE captures (
    id BLOB PRIMARY KEY NOT NULL CHECK (length(id) = 16),
    state TEXT NOT NULL CHECK (state IN ('queued', 'missed', 'cancelled', 'revoked')),
    join_at INTEGER,
    join_by INTEGER,
    stop_at INTEGER,
    reserved_until INTEGER,
    default_admission INTEGER,
    max_admission INTEGER,
    future_horizon INTEGER,
    max_meeting INTEGER,
    finalization INTEGER,
    teardown INTEGER,
    meeting_digest BLOB,
    sealed_link BLOB,
    CHECK (
        (state = 'revoked' AND meeting_digest IS NULL AND join_at IS NULL
            AND join_by IS NULL AND stop_at IS NULL AND reserved_until IS NULL
            AND default_admission IS NULL AND max_admission IS NULL
            AND future_horizon IS NULL AND max_meeting IS NULL
            AND finalization IS NULL AND teardown IS NULL)
        OR
        (state != 'revoked' AND meeting_digest IS NOT NULL AND length(meeting_digest) = 32
            AND join_at IS NOT NULL AND join_by IS NOT NULL AND stop_at IS NOT NULL
            AND reserved_until IS NOT NULL AND default_admission IS NOT NULL
            AND max_admission IS NOT NULL AND future_horizon IS NOT NULL
            AND max_meeting IS NOT NULL AND finalization IS NOT NULL AND teardown IS NOT NULL
            AND join_at < join_by AND join_by < stop_at AND stop_at < reserved_until)
    ),
    CHECK ((state = 'queued') = (sealed_link IS NOT NULL))
) STRICT;

CREATE INDEX captures_due ON captures (join_at, id) WHERE state = 'queued';
CREATE INDEX captures_deadline ON captures (join_by) WHERE state = 'queued';

CREATE TABLE active_claim (
    run_id INTEGER PRIMARY KEY AUTOINCREMENT CHECK (run_id > 0),
    slot INTEGER NOT NULL UNIQUE DEFAULT 1 CHECK (slot = 1),
    capture_id BLOB NOT NULL REFERENCES captures (id)
) STRICT;

PRAGMA user_version = 1;
