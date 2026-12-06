ALTER TABLE active_claim RENAME TO active_claim_v1;
ALTER TABLE captures RENAME TO captures_v1;

CREATE TABLE captures (
    id BLOB PRIMARY KEY NOT NULL CHECK (length(id) = 16),
    state TEXT NOT NULL CHECK (state IN ('queued', 'missed', 'cancelled', 'revoked', 'claimed')),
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
    lifecycle TEXT,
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
    CHECK ((state = 'queued') = (sealed_link IS NOT NULL)),
    CHECK ((state = 'claimed') = (lifecycle IS NOT NULL))
) STRICT;

CREATE INDEX captures_due_v2 ON captures (join_at, id) WHERE state = 'queued';
CREATE INDEX captures_deadline_v2 ON captures (join_by) WHERE state = 'queued';

CREATE TABLE active_claim (
    run_id INTEGER PRIMARY KEY AUTOINCREMENT CHECK (run_id > 0),
    slot INTEGER NOT NULL UNIQUE DEFAULT 1 CHECK (slot = 1),
    capture_id BLOB NOT NULL REFERENCES captures (id)
) STRICT;

INSERT INTO captures
SELECT c.id, CASE WHEN a.run_id IS NULL THEN c.state ELSE 'claimed' END,
    c.join_at, c.join_by, c.stop_at, c.reserved_until, c.default_admission,
    c.max_admission, c.future_horizon, c.max_meeting, c.finalization, c.teardown,
    c.meeting_digest, CASE WHEN a.run_id IS NULL THEN c.sealed_link END,
    CASE WHEN a.run_id IS NOT NULL THEN '1:' || a.run_id || ':not_started:joining:' END
FROM captures_v1 c LEFT JOIN active_claim_v1 a ON a.capture_id = c.id;

INSERT INTO active_claim (run_id, slot, capture_id)
SELECT run_id, slot, capture_id FROM active_claim_v1;

-- Preserve the high-water mark even if the old claim table is empty.
DELETE FROM sqlite_sequence WHERE name = 'active_claim';
INSERT INTO sqlite_sequence (name, seq)
SELECT 'active_claim', seq FROM sqlite_sequence WHERE name = 'active_claim_v1';

DROP TABLE active_claim_v1;
DROP TABLE captures_v1;

PRAGMA user_version = 2;
