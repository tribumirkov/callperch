use std::fmt;

use capture_core::{EmptyTranscript, FinalTranscript, Reason, ResultStatus};

use super::*;

const LEASE_MS: i64 = 24 * 60 * 60 * 1_000;
const MAX_TURNS: i64 = 4_096;
const MAX_TEXT_BYTES: usize = 8_192;
const MAX_SPEAKER_BYTES: usize = 256;
const SWEEP_BATCH: i64 = 64;

#[derive(Clone, Eq, PartialEq)]
pub struct Speaker {
    pub id: String,
    pub display_name: Option<String>,
}

#[derive(Clone, Eq, PartialEq)]
pub struct TranscriptTurn {
    pub turn_id: i64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    pub speaker: Option<Speaker>,
}

impl fmt::Debug for TranscriptTurn {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("TranscriptTurn")
            .field("turn_id", &self.turn_id)
            .field("start_ms", &self.start_ms)
            .field("end_ms", &self.end_ms)
            .finish_non_exhaustive()
    }
}

impl TranscriptTurn {
    fn valid(&self, duration_ms: i64) -> bool {
        self.turn_id >= 0
            && self.start_ms >= 0
            && self.start_ms < self.end_ms
            && self.end_ms <= duration_ms
            && clean(&self.text, MAX_TEXT_BYTES, |c| c == '\0')
            && self.speaker.as_ref().is_none_or(|speaker| {
                clean(&speaker.id, MAX_SPEAKER_BYTES, char::is_control)
                    && speaker
                        .display_name
                        .as_deref()
                        .is_none_or(|name| clean(name, MAX_SPEAKER_BYTES, char::is_control))
            })
    }
}

fn clean(value: &str, max_bytes: usize, invalid: impl FnMut(char) -> bool) -> bool {
    value.len() <= max_bytes && !value.trim().is_empty() && !value.chars().any(invalid)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TurnWrite {
    Inserted,
    Existing,
    Conflict,
}

/// The runner supplies coverage and failure facts. The journal decides whether
/// committed text exists inside the publication transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Finalize {
    Publish {
        coverage_gaps: bool,
        empty_reason: EmptyTranscript,
    },
    TimedOut,
}

#[derive(Debug, Eq, PartialEq)]
pub enum TranscriptRead {
    Unknown,
    Revoked,
    Pending,
    Unavailable,
    Erased,
    Expired,
    Available(TranscriptSnapshot),
}

#[derive(Debug, Eq, PartialEq)]
pub struct TranscriptSnapshot {
    expires_at: UtcMillis,
    reason: Option<Reason>,
    turns: Vec<TranscriptTurn>,
}

impl TranscriptSnapshot {
    pub fn expires_at(&self) -> UtcMillis {
        self.expires_at
    }

    /// A partial result carries its reason. A completed result has no reason.
    pub fn reason(&self) -> Option<Reason> {
        self.reason
    }

    pub fn turns(&self) -> &[TranscriptTurn] {
        &self.turns
    }
}

impl Journal {
    pub fn write_turn(
        &mut self,
        id: CaptureId,
        run: RunId,
        turn: &TranscriptTurn,
    ) -> Result<TurnWrite, JournalError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let metadata = load_run(&tx, id, run)?;
        if !metadata.capture.accepts_transcript_write(run) {
            return Err(JournalError::Transition(TransitionError::InvalidPhase));
        }
        let duration = duration_ms(&metadata)?;
        if !turn.valid(duration) {
            return Err(JournalError::InvalidTranscriptTurn);
        }
        let existing = tx
            .query_row(
                "SELECT turn_id, start_ms, end_ms, text, speaker_id, display_name
             FROM transcript_turns WHERE capture_id = ?1 AND turn_id = ?2",
                params![id.0, turn.turn_id],
                read_turn,
            )
            .optional()?;
        if let Some(existing) = existing {
            return Ok(if *turn == existing {
                TurnWrite::Existing
            } else {
                TurnWrite::Conflict
            });
        }
        let count: i64 = tx.query_row(
            "SELECT count(*) FROM transcript_turns WHERE capture_id = ?1",
            [id.0],
            |row| row.get(0),
        )?;
        if count >= MAX_TURNS {
            return Err(JournalError::TranscriptLimit);
        }
        let speaker = turn.speaker.as_ref();
        tx.execute(
            "INSERT INTO transcript_turns
               (capture_id, turn_id, start_ms, end_ms, text, speaker_id, display_name)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id.0,
                turn.turn_id,
                turn.start_ms,
                turn.end_ms,
                turn.text,
                speaker.map(|s| &s.id),
                speaker.and_then(|s| s.display_name.as_deref()),
            ],
        )?;
        tx.commit()?;
        Ok(TurnWrite::Inserted)
    }

    pub fn finalize(
        &mut self,
        id: CaptureId,
        run: RunId,
        finalization: Finalize,
        clock: impl FnOnce() -> UtcMillis,
    ) -> Result<Metadata, JournalError> {
        self.update_run(id, run, |db, capture| {
            let text = committed_text(db, id)?;
            let event = match finalization {
                Finalize::Publish {
                    coverage_gaps,
                    empty_reason,
                } => RunEvent::Publish(match text {
                    CommittedText::Absent => FinalTranscript::Empty(empty_reason),
                    CommittedText::Usable => FinalTranscript::Usable { coverage_gaps },
                }),
                Finalize::TimedOut => RunEvent::FinalizationTimedOut(text),
            };
            capture
                .observe(run, event)
                .map_err(JournalError::Transition)?;
            if capture.result_status() == ResultStatus::Available {
                start_lease(db, id, clock())?;
            }
            Ok(())
        })
    }

    pub fn status_at(
        &mut self,
        id: CaptureId,
        clock: impl FnOnce() -> UtcMillis,
    ) -> Result<Option<Entry>, JournalError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        expire_if_due(&tx, id, clock())?;
        let entry = super::status(&tx, id)?;
        tx.commit()?;
        Ok(entry)
    }

    /// The transaction orders retrieval against erasure and samples the clock
    /// after taking the write lock. Returned snapshots own their data.
    pub fn read_transcript(
        &mut self,
        id: CaptureId,
        clock: impl FnOnce() -> UtcMillis,
    ) -> Result<TranscriptRead, JournalError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        expire_if_due(&tx, id, clock())?;
        let result = match load_entry(&tx, id)? {
            None => TranscriptRead::Unknown,
            Some(None) => TranscriptRead::Revoked,
            Some(Some(stored)) => match stored.metadata.capture.result_status() {
                ResultStatus::Pending => TranscriptRead::Pending,
                ResultStatus::None => TranscriptRead::Unavailable,
                ResultStatus::Erased => TranscriptRead::Erased,
                ResultStatus::Expired => TranscriptRead::Expired,
                ResultStatus::Available => {
                    TranscriptRead::Available(snapshot(&tx, &stored.metadata)?)
                }
            },
        };
        tx.commit()?;
        Ok(result)
    }

    /// Retires up to 64 due leases. A full batch can be followed by another sweep.
    pub fn sweep_expired(
        &mut self,
        clock: impl FnOnce() -> UtcMillis,
    ) -> Result<usize, JournalError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = clock();
        let due = {
            let mut query = tx.prepare(
                "SELECT id FROM captures WHERE transcript_expires_at <= ?1
                 ORDER BY transcript_expires_at, id LIMIT ?2",
            )?;
            query
                .query_map(params![now.0, SWEEP_BATCH], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for &id in &due {
            expire_if_due(&tx, CaptureId(id), now)?;
        }
        tx.commit()?;
        Ok(due.len())
    }
}

fn duration_ms(metadata: &Metadata) -> Result<i64, JournalError> {
    metadata
        .schedule
        .stop_at()
        .0
        .checked_sub(metadata.schedule.join_at().0)
        .ok_or(JournalError::TimestampOverflow)
}

fn read_turn(row: &Row<'_>) -> rusqlite::Result<TranscriptTurn> {
    let speaker = match (row.get(4)?, row.get(5)?) {
        (Some(id), display_name) => Some(Speaker { id, display_name }),
        (None, None) => None,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(TranscriptTurn {
        turn_id: row.get(0)?,
        start_ms: row.get(1)?,
        end_ms: row.get(2)?,
        text: row.get(3)?,
        speaker,
    })
}

fn snapshot(db: &Connection, metadata: &Metadata) -> Result<TranscriptSnapshot, JournalError> {
    let expires_at = deadline(db, metadata.id)?.ok_or(rusqlite::Error::InvalidQuery)?;
    let duration = duration_ms(metadata)?;
    let mut query = db.prepare(
        "SELECT turn_id, start_ms, end_ms, text, speaker_id, display_name
         FROM transcript_turns WHERE capture_id = ?1
         ORDER BY start_ms, end_ms, turn_id LIMIT ?2",
    )?;
    let turns = query
        .query_map(params![metadata.id.0, MAX_TURNS + 1], read_turn)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if turns.is_empty()
        || turns.len() > MAX_TURNS as usize
        || turns.iter().any(|turn| !turn.valid(duration))
    {
        return Err(rusqlite::Error::InvalidQuery.into());
    }
    Ok(TranscriptSnapshot {
        expires_at,
        reason: metadata.capture.reason(),
        turns,
    })
}

pub(super) fn committed_text(db: &Connection, id: CaptureId) -> rusqlite::Result<CommittedText> {
    let exists: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM transcript_turns WHERE capture_id = ?1)",
        [id.0],
        |row| row.get(0),
    )?;
    Ok(if exists {
        CommittedText::Usable
    } else {
        CommittedText::Absent
    })
}

pub(super) fn start_lease(
    db: &Connection,
    id: CaptureId,
    now: UtcMillis,
) -> Result<(), JournalError> {
    let expires = now
        .0
        .checked_add(LEASE_MS)
        .ok_or(JournalError::TimestampOverflow)?;
    db.execute(
        "UPDATE captures SET transcript_expires_at = ?2 WHERE id = ?1",
        params![id.0, expires],
    )?;
    Ok(())
}

pub(super) fn remove_payload(db: &Connection, id: CaptureId) -> rusqlite::Result<()> {
    db.execute("DELETE FROM transcript_turns WHERE capture_id = ?1", [id.0])?;
    db.execute(
        "UPDATE captures SET transcript_expires_at = NULL WHERE id = ?1",
        [id.0],
    )?;
    Ok(())
}

fn deadline(db: &Connection, id: CaptureId) -> rusqlite::Result<Option<UtcMillis>> {
    Ok(db
        .query_row(
            "SELECT transcript_expires_at FROM captures WHERE id = ?1",
            [id.0],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten()
        .map(UtcMillis))
}

pub(super) fn expire_if_due(
    db: &Connection,
    id: CaptureId,
    now: UtcMillis,
) -> rusqlite::Result<()> {
    if deadline(db, id)?.is_some_and(|expires_at| now >= expires_at) {
        let mut metadata = load_entry(db, id)?
            .flatten()
            .ok_or(rusqlite::Error::InvalidQuery)?
            .metadata;
        metadata.capture.expire();
        remove_payload(db, id)?;
        persist_checkpoint(db, &metadata)?;
    }
    Ok(())
}
