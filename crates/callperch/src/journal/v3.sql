ALTER TABLE captures ADD COLUMN transcript_expires_at INTEGER
    CHECK (transcript_expires_at IS NULL OR state = 'claimed');

CREATE INDEX captures_transcript_expiry ON captures (transcript_expires_at)
    WHERE transcript_expires_at IS NOT NULL;

CREATE TABLE transcript_turns (
    capture_id BLOB NOT NULL REFERENCES captures (id),
    turn_id INTEGER NOT NULL CHECK (turn_id >= 0),
    start_ms INTEGER NOT NULL CHECK (start_ms >= 0),
    end_ms INTEGER NOT NULL CHECK (end_ms > start_ms),
    text TEXT NOT NULL CHECK (length(CAST(text AS BLOB)) BETWEEN 1 AND 8192),
    speaker_id TEXT CHECK (length(CAST(speaker_id AS BLOB)) BETWEEN 1 AND 256),
    display_name TEXT CHECK (length(CAST(display_name AS BLOB)) BETWEEN 1 AND 256),
    CHECK (display_name IS NULL OR speaker_id IS NOT NULL),
    PRIMARY KEY (capture_id, turn_id)
) STRICT, WITHOUT ROWID;

PRAGMA user_version = 3;
