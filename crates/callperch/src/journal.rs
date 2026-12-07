//! Durable scheduling, lifecycle transitions, and browser slot fencing.

use std::{path::Path, time::Duration};

use capture_core::{
    BrowserStatus, Capture, CommittedText, ResultStatus, RunEvent, RunId, Status, TransitionError,
    schedule::{Schedule, ScheduleError, SchedulePolicy, ScheduleRequest, UtcMillis},
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use crate::{
    meeting_link::MeetingProvider,
    observability::{self, Counter, Lifecycle},
    transcription::{BACKEND_REVISION, MODEL},
};

mod retention;
#[cfg(test)]
mod storage_faults;
mod transcript;
pub use transcript::{
    CaptureObservation, CoverageGap, CoverageGapReason, Finalize, Speaker, TranscriptRead,
    TranscriptSnapshot, TranscriptTimes, TranscriptTurn, TurnWrite,
};
pub(crate) use transcript::{MAX_GAPS, MAX_TEXT_BYTES, MAX_TURNS, valid_turn_text};

const SCHEMA_VERSION: i64 = 8;
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureId(pub [u8; 16]);

pub struct Booking<'a> {
    pub provider: MeetingProvider,
    pub id: CaptureId,
    pub schedule: ScheduleRequest,
    /// Keyed digest of the normalized meeting identity, supplied by the caller.
    pub meeting_digest: [u8; 32],
    /// Opaque encrypted link supplied by the caller.
    pub sealed_link: &'a [u8],
}

#[derive(Debug, Eq, PartialEq)]
pub struct Metadata {
    /// Historical v1–v3 schedules may have no recorded provider.
    pub provider: Option<MeetingProvider>,
    pub id: CaptureId,
    pub schedule: Schedule,
    pub capture: Capture,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Entry {
    Accepted(Metadata),
    Revoked,
}

#[derive(Debug, Eq, PartialEq)]
pub enum BookOutcome {
    Accepted(Metadata),
    Existing(Metadata),
    InvalidSchedule(ScheduleError),
    CaptureConflict,
    CaptureRevoked,
    ScheduleConflict,
    CapacityExhausted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeleteOutcome {
    Cancelled,
    Revoked,
    AlreadyTerminal,
    CapacityExhausted,
    Active(RunId),
}

pub struct Claim {
    pub metadata: Metadata,
    pub run_id: RunId,
    pub sealed_link: Vec<u8>,
    pub policy: SchedulePolicy,
    pub(crate) has_supported_backend: bool,
}

#[derive(Debug)]
pub enum JournalError {
    Sqlite(rusqlite::Error),
    UnsupportedSchema(i64),
    WalUnavailable,
    Transition(TransitionError),
    TranscriptPayloadRequired,
    InvalidTranscriptTurn,
    InvalidCoverageGap,
    InvalidCaptureTime,
    TranscriptLimit,
    TimestampOverflow,
}

impl From<rusqlite::Error> for JournalError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

pub struct Journal {
    db: Connection,
}

impl Journal {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, JournalError> {
        let mut db = Connection::open(path)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        db.pragma_update(None, "foreign_keys", true)?;
        db.pragma_update(None, "synchronous", "FULL")?;
        // Apply to every writer, including migration writes. WAL frames have
        // their own lifecycle and can retain earlier versions of these pages.
        db.pragma_update(None, "secure_delete", "ON")?;

        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = tx.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?;
        if !(0..=SCHEMA_VERSION).contains(&version) {
            return Err(JournalError::UnsupportedSchema(version));
        }
        if version < 1 {
            tx.execute_batch(include_str!("journal/v1.sql"))?;
        }
        if version < 2 {
            tx.execute_batch(include_str!("journal/v2.sql"))?;
        }
        if version < 3 {
            tx.execute_batch(include_str!("journal/v3.sql"))?;
        }
        if version < 4 {
            tx.execute_batch(include_str!("journal/v4.sql"))?;
        }
        if version < 5 {
            tx.execute_batch(include_str!("journal/v5.sql"))?;
        }
        if version < 6 {
            tx.execute_batch(include_str!("journal/v6.sql"))?;
        }
        if version < 7 {
            tx.execute_batch(include_str!("journal/v7.sql"))?;
        }
        if version < 8 {
            tx.execute_batch(include_str!("journal/v8.sql"))?;
        }
        tx.commit()?;
        let mode: String = db.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if mode != "wal" {
            return Err(JournalError::WalUnavailable);
        }
        Ok(Self { db })
    }

    pub(crate) fn operational_counters(
        &self,
    ) -> Result<std::collections::BTreeMap<String, i64>, JournalError> {
        observability::counters(&self.db)
    }

    pub(crate) fn check_writable(&mut self) -> Result<(), JournalError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Force SQLite to check write access without changing capture state.
        tx.execute("UPDATE captures SET state = state WHERE 0", [])?;
        tx.rollback()?;
        Ok(())
    }

    /// Samples the clock after claiming the write lock and retires expired
    /// queued rows before checking pending capacity.
    pub fn book(
        &mut self,
        booking: Booking<'_>,
        clock: impl FnOnce() -> UtcMillis,
        policy: SchedulePolicy,
        pending_capacity: u32,
    ) -> Result<BookOutcome, JournalError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = clock();
        expire_queued(&tx, now)?;
        transcript::expire_if_due(&tx, booking.id, now)?;
        let outcome = book(&tx, booking, now, policy, pending_capacity)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Returns committed metadata. Use `status_at` for a lease-aware caller read.
    /// Use `mark_missed` to advance overdue queued state explicitly.
    pub fn status(&self, id: CaptureId) -> Result<Option<Entry>, JournalError> {
        status(&self.db, id)
    }

    pub fn delete(
        &mut self,
        id: CaptureId,
        clock: impl FnOnce() -> UtcMillis,
        policy: SchedulePolicy,
    ) -> Result<DeleteOutcome, JournalError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = clock();
        transcript::expire_if_due(&tx, id, now)?;
        let mut cancelled_run = None;
        let outcome = match load_entry(&tx, id)? {
            None => {
                if retention::insert_revoke(&tx, id, now, policy)? {
                    DeleteOutcome::Revoked
                } else {
                    DeleteOutcome::CapacityExhausted
                }
            }
            Some(None) => {
                retention::renew_revoke(&tx, id, now, policy)?;
                DeleteOutcome::Revoked
            }
            Some(Some(stored)) => {
                let mut metadata = stored.metadata;
                let owner = metadata.capture.slot_owner();
                let previous = metadata.capture.status();
                let was_available = metadata.capture.result_status() == ResultStatus::Available;
                metadata.capture.delete();
                if previous != metadata.capture.status()
                    && matches!(
                        metadata.capture.status(),
                        Status::Cancelling | Status::Cancelled
                    )
                {
                    cancelled_run = owner;
                }
                transcript::remove_payload(&tx, id)?;
                if was_available {
                    persist_checkpoint(&tx, &metadata)?;
                }
                match (previous, metadata.capture.status(), owner) {
                    (_, Status::Cancelling, Some(run)) => {
                        persist_claimed(&tx, &metadata, run)?;
                        DeleteOutcome::Active(run)
                    }
                    (_, Status::Cancelled, Some(run)) => {
                        persist_claimed(&tx, &metadata, run)?;
                        DeleteOutcome::Cancelled
                    }
                    (Status::Scheduled, Status::Cancelled, None) => {
                        tx.execute(
                            "UPDATE captures SET state = 'cancelled', sealed_link = NULL WHERE id = ?1",
                            [id.0],
                        )?;
                        DeleteOutcome::Cancelled
                    }
                    _ => DeleteOutcome::AlreadyTerminal,
                }
            }
        };
        tx.commit()?;
        if let Some(run) = cancelled_run {
            Lifecycle::new(
                "capture_cancel_requested",
                Some(capture_core::Reason::Cancelled),
            )
            .log(id, run);
        }
        Ok(outcome)
    }

    pub fn mark_missed(&mut self, now: UtcMillis) -> Result<usize, JournalError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count = expire_queued(&tx, now)?;
        tx.commit()?;
        Ok(count)
    }

    /// Claims the earliest due job, sampling the clock after taking the write lock.
    pub fn claim_due(
        &mut self,
        clock: impl FnOnce() -> UtcMillis,
    ) -> Result<Option<Claim>, JournalError> {
        self.claim_due_while(|| Some(clock()))
    }

    /// Returning no time under the write lock leaves the queue untouched.
    pub(crate) fn claim_due_while(
        &mut self,
        clock: impl FnOnce() -> Option<UtcMillis>,
    ) -> Result<Option<Claim>, JournalError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(now) = clock() else {
            return Ok(None);
        };
        expire_queued(&tx, now)?;
        let id = tx
            .query_row(
                "SELECT id FROM captures
             WHERE state = 'queued' AND join_at <= ?1 AND join_by > ?1
                 AND NOT EXISTS (SELECT 1 FROM active_claim)
             ORDER BY join_at, id LIMIT 1",
                [now.0],
                |row| row.get::<_, [u8; 16]>(0),
            )
            .optional()?;
        let claim = if let Some(id) = id {
            let Stored {
                mut metadata,
                policy,
                ..
            } = load_entry(&tx, CaptureId(id))?
                .flatten()
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let (sealed_link, has_supported_backend) = tx.query_row(
                "SELECT sealed_link, COALESCE(stt_model = ?2 AND stt_revision = ?3, 0)
                 FROM captures WHERE id = ?1",
                params![id, MODEL, BACKEND_REVISION],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            tx.execute("INSERT INTO active_claim (capture_id) VALUES (?1)", [id])?;
            let run_id = RunId(tx.last_insert_rowid() as u64);
            metadata
                .capture
                .claim(run_id)
                .map_err(JournalError::Transition)?;
            persist_claimed(&tx, &metadata, run_id)?;
            Some(Claim {
                metadata,
                run_id,
                sealed_link,
                policy,
                has_supported_backend,
            })
        } else {
            None
        };
        tx.commit()?;
        if let Some(claim) = &claim {
            Lifecycle::new("capture_claimed", None).log(claim.metadata.id, claim.run_id);
        }
        Ok(claim)
    }

    /// Finds the current durable slot owner, including a terminal run awaiting cleanup.
    pub fn active_capture(&self) -> Result<Option<Metadata>, JournalError> {
        Ok(load_entry_where(&self.db, "a.slot = 1", [])?
            .flatten()
            .map(|stored| stored.metadata))
    }

    /// Commits a run-scoped observation. BrowserReaped requires supervisor confirmation
    /// that this run can no longer launch and its entire process tree is gone.
    pub fn observe(
        &mut self,
        id: CaptureId,
        run: RunId,
        event: RunEvent,
    ) -> Result<Metadata, JournalError> {
        self.update_run(id, run, |db, capture| {
            let was_stopped = capture.browser_status() == BrowserStatus::Stopped;
            capture
                .observe(run, event)
                .map_err(JournalError::Transition)?;
            if matches!(
                event,
                RunEvent::Publish(_) | RunEvent::FinalizationTimedOut(_)
            ) && (capture.result_status() == ResultStatus::Available
                || transcript::committed_text(db, id)? == CommittedText::Usable)
            {
                return Err(JournalError::TranscriptPayloadRequired);
            }
            if was_stopped && event == RunEvent::BrowserReaped {
                return Ok(None);
            }
            Ok(Some(observability::run_event(db, event, capture.reason())?))
        })
    }

    /// Recovers exactly the interrupted run confirmed gone by the supervisor.
    /// The caller must fence further launches for that run before calling this.
    /// Reopening alone keeps any existing claim fenced and leaves queued jobs intact.
    pub fn recover_reaped(
        &mut self,
        id: CaptureId,
        run: RunId,
        clock: impl FnOnce() -> UtcMillis,
    ) -> Result<Metadata, JournalError> {
        self.update_run(id, run, |db, capture| {
            let previous = capture.result_status();
            let was_stopped = capture.browser_status() == BrowserStatus::Stopped;
            capture.recover(transcript::committed_text(db, id)?);
            capture
                .observe(run, RunEvent::BrowserReaped)
                .map_err(JournalError::Transition)?;
            if previous != ResultStatus::Available
                && capture.result_status() == ResultStatus::Available
            {
                transcript::start_lease(db, id, clock())?;
            }
            if !was_stopped {
                observability::add(db, Counter::BrowserReaped, 1)?;
            }
            observability::add(db, Counter::RecoveryReaped, 1)?;
            Ok(Some(Lifecycle::new("capture_recovered", capture.reason())))
        })
    }

    fn update_run(
        &mut self,
        id: CaptureId,
        run: RunId,
        apply: impl FnOnce(&Connection, &mut Capture) -> Result<Option<Lifecycle>, JournalError>,
    ) -> Result<Metadata, JournalError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut metadata = load_run(&tx, id, run)?;
        let lifecycle = apply(&tx, &mut metadata.capture)?;
        if metadata.capture.result_status() == ResultStatus::None {
            transcript::remove_payload(&tx, id)?;
        }
        persist_claimed(&tx, &metadata, run)?;
        tx.commit()?;
        if let Some(lifecycle) = lifecycle {
            lifecycle.log(id, run);
        }
        Ok(metadata)
    }
}

fn status(db: &Connection, id: CaptureId) -> Result<Option<Entry>, JournalError> {
    Ok(load_entry(db, id)?.map(|entry| match entry {
        Some(stored) => Entry::Accepted(stored.metadata),
        None => Entry::Revoked,
    }))
}

fn load_run(db: &Connection, id: CaptureId, run: RunId) -> Result<Metadata, JournalError> {
    load_entry(db, id)?
        .flatten()
        .map(|stored| stored.metadata)
        .filter(|metadata| metadata.capture.slot_owner() == Some(run))
        .ok_or(JournalError::Transition(TransitionError::StaleRun))
}

struct Stored {
    metadata: Metadata,
    policy: SchedulePolicy,
    digest: [u8; 32],
}

// The outer option distinguishes an unknown ID from a retained revocation.
fn load_entry(db: &Connection, id: CaptureId) -> rusqlite::Result<Option<Option<Stored>>> {
    load_entry_where(db, "c.id = ?1", [id.0])
}

fn load_entry_where(
    db: &Connection,
    predicate: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Option<Option<Stored>>> {
    db.query_row(
        &format!(
            "SELECT c.id, c.state, c.join_at, c.join_by, c.stop_at, a.run_id,
                c.default_admission, c.max_admission, c.future_horizon, c.max_meeting,
                c.finalization, c.teardown, c.meeting_digest, c.lifecycle, c.transcript_expires_at,
                c.provider
         FROM captures c LEFT JOIN active_claim a ON a.capture_id = c.id
         WHERE {predicate}"
        ),
        params,
        |row| {
            if row.get_ref(1)?.as_str()? == "revoked" {
                return Ok(None);
            }
            let policy = SchedulePolicy {
                default_admission_ms: row.get(6)?,
                max_admission_ms: row.get(7)?,
                future_horizon_ms: row.get(8)?,
                max_meeting_ms: row.get(9)?,
                finalization_ms: row.get(10)?,
                teardown_ms: row.get(11)?,
            };
            Ok(Some(Stored {
                metadata: read_metadata(row, policy)?,
                policy,
                digest: row.get(12)?,
            }))
        },
    )
    .optional()
}

fn read_metadata(row: &Row<'_>, policy: SchedulePolicy) -> rusqlite::Result<Metadata> {
    let schedule = policy
        .resolve(ScheduleRequest {
            join_at: UtcMillis(row.get(2)?),
            join_by: Some(UtcMillis(row.get(3)?)),
            stop_at: UtcMillis(row.get(4)?),
        })
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let mut capture = Capture::scheduled();
    match (row.get_ref(1)?.as_str()?, row.get::<_, Option<i64>>(5)?) {
        ("claimed", claim) => {
            capture = Capture::decode_checkpoint(row.get_ref(13)?.as_str()?)
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let owner = capture
                .slot_owner()
                .map(|run| i64::try_from(run.0))
                .transpose()
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            if owner != claim {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        ("queued", None) => {}
        ("missed", None) => capture
            .miss_admission_window()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        ("cancelled", None) => capture.delete(),
        _ => return Err(rusqlite::Error::InvalidQuery),
    }
    let expiry: Option<i64> = row.get(14)?;
    if expiry.is_some() != (capture.result_status() == ResultStatus::Available) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let provider = match row.get::<_, Option<String>>(15)?.as_deref() {
        Some("google_meet") => Some(MeetingProvider::GoogleMeet),
        Some("microsoft_teams") => Some(MeetingProvider::MicrosoftTeams),
        None => None,
        Some(_) => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(Metadata {
        provider,
        id: CaptureId(row.get(0)?),
        schedule,
        capture,
    })
}

fn persist_checkpoint(db: &Connection, metadata: &Metadata) -> rusqlite::Result<()> {
    let lifecycle = metadata
        .capture
        .encode_checkpoint()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    db.execute(
        "UPDATE captures SET state = 'claimed', sealed_link = NULL, lifecycle = ?2 WHERE id = ?1",
        params![metadata.id.0, lifecycle],
    )?;
    Ok(())
}

fn persist_claimed(db: &Connection, metadata: &Metadata, run: RunId) -> rusqlite::Result<()> {
    persist_checkpoint(db, metadata)?;
    if metadata.capture.slot_owner().is_none() {
        let run = i64::try_from(run.0).map_err(|_| rusqlite::Error::InvalidQuery)?;
        db.execute(
            "DELETE FROM active_claim WHERE run_id = ?1 AND capture_id = ?2",
            params![run, metadata.id.0],
        )?;
    }
    Ok(())
}

fn expire_queued(db: &Connection, now: UtcMillis) -> rusqlite::Result<usize> {
    let missed = db.execute(
        "UPDATE captures SET state = 'missed', sealed_link = NULL
         WHERE state = 'queued' AND join_by <= ?1",
        [now.0],
    )?;
    if missed != 0 {
        observability::add(
            db,
            Counter::AdmissionWindowMissed,
            i64::try_from(missed).unwrap_or(i64::MAX),
        )?;
    }
    Ok(missed)
}

fn book(
    db: &Connection,
    booking: Booking<'_>,
    now: UtcMillis,
    policy: SchedulePolicy,
    pending_capacity: u32,
) -> rusqlite::Result<BookOutcome> {
    if let Some(entry) = load_entry(db, booking.id)? {
        return Ok(match entry {
            Some(stored)
                if stored.digest == booking.meeting_digest
                    && stored.policy.resolve(booking.schedule) == Ok(stored.metadata.schedule) =>
            {
                BookOutcome::Existing(stored.metadata)
            }
            Some(_) => BookOutcome::CaptureConflict,
            None => BookOutcome::CaptureRevoked,
        });
    }
    let (schedule, reservation) = match policy.validate_fresh(booking.schedule, now) {
        Ok(valid) => valid,
        Err(error) => return Ok(BookOutcome::InvalidSchedule(error)),
    };
    let overlap = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM captures
             WHERE (state = 'queued' OR id IN (SELECT capture_id FROM active_claim))
             AND join_at < ?1 AND ?2 < reserved_until)",
        params![reservation.end().0, reservation.start().0],
        |row| row.get::<_, bool>(0),
    )?;
    if overlap {
        return Ok(BookOutcome::ScheduleConflict);
    }
    let queued: i64 = db.query_row(
        "SELECT count(*) FROM captures WHERE state = 'queued'",
        [],
        |row| row.get(0),
    )?;
    if queued >= i64::from(pending_capacity) || retention::accepted_full(db)? {
        return Ok(BookOutcome::CapacityExhausted);
    }
    db.execute(
        "INSERT INTO captures (
            id, state, join_at, join_by, stop_at, reserved_until, default_admission,
            max_admission, future_horizon, max_meeting, finalization, teardown,
            meeting_digest, sealed_link, provider, stt_model, stt_revision
         ) VALUES (?1, 'queued', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            booking.id.0,
            schedule.join_at().0,
            schedule.join_by().0,
            schedule.stop_at().0,
            reservation.end().0,
            policy.default_admission_ms,
            policy.max_admission_ms,
            policy.future_horizon_ms,
            policy.max_meeting_ms,
            policy.finalization_ms,
            policy.teardown_ms,
            booking.meeting_digest,
            booking.sealed_link,
            booking.provider.as_str(),
            MODEL,
            BACKEND_REVISION,
        ],
    )?;
    Ok(BookOutcome::Accepted(Metadata {
        provider: Some(booking.provider),
        id: booking.id,
        schedule,
        capture: Capture::scheduled(),
    }))
}
