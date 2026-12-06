ALTER TABLE captures ADD COLUMN capture_started_at INTEGER;
ALTER TABLE captures ADD COLUMN capture_ended_at INTEGER
    CHECK (capture_ended_at >= capture_started_at);
ALTER TABLE captures ADD COLUMN transcript_finalized_at INTEGER
    CHECK (transcript_finalized_at >= capture_started_at
       AND transcript_finalized_at >= capture_ended_at);

CREATE TABLE transcript_gaps (
    capture_id BLOB NOT NULL REFERENCES captures (id),
    start_ms INTEGER NOT NULL CHECK (start_ms >= 0),
    end_ms INTEGER NOT NULL CHECK (end_ms > start_ms),
    reason TEXT NOT NULL CHECK (reason IN ('audio_dropped', 'transcription_failed')),
    PRIMARY KEY (capture_id, start_ms, end_ms, reason)
) STRICT, WITHOUT ROWID;

PRAGMA user_version = 5;
