//! Durable scheduling and initial claim. An active claim has no release operation yet.

use std::{path::Path, time::Duration};

use capture_core::{
    Capture, RunId,
    schedule::{Schedule, ScheduleError, SchedulePolicy, ScheduleRequest, UtcMillis},
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

const SCHEMA_VERSION: i64 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureId(pub [u8; 16]);

pub struct Booking<'a> {
    pub id: CaptureId,
    pub schedule: ScheduleRequest,
    /// Keyed digest of the normalized meeting identity, supplied by the caller.
    pub meeting_digest: [u8; 32],
    /// Opaque encrypted link supplied by the caller.
    pub sealed_link: &'a [u8],
}

#[derive(Debug, Eq, PartialEq)]
pub struct Metadata {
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
    Active(RunId),
}

pub struct Claim {
    pub metadata: Metadata,
    pub run_id: RunId,
    pub sealed_link: Vec<u8>,
}

#[derive(Debug)]
pub enum JournalError {
    Sqlite(rusqlite::Error),
    UnsupportedSchema(i64),
    WalUnavailable,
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

        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match tx.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? {
            0 => tx.execute_batch(include_str!("journal/v1.sql"))?,
            SCHEMA_VERSION => {}
            version => return Err(JournalError::UnsupportedSchema(version)),
        }
        tx.commit()?;
        let mode: String = db.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if mode != "wal" {
            return Err(JournalError::WalUnavailable);
        }
        Ok(Self { db })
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
        let outcome = book(&tx, booking, now, policy, pending_capacity)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Returns committed state. Use `mark_missed` to advance overdue queued state explicitly.
    pub fn status(&self, id: CaptureId) -> Result<Option<Entry>, JournalError> {
        Ok(load_entry(&self.db, id)?.map(|entry| match entry {
            Some(stored) => Entry::Accepted(stored.metadata),
            None => Entry::Revoked,
        }))
    }

    pub fn delete(&mut self, id: CaptureId) -> Result<DeleteOutcome, JournalError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = match load_entry(&tx, id)? {
            None => {
                tx.execute(
                    "INSERT INTO captures (id, state) VALUES (?1, 'revoked')",
                    [id.0],
                )?;
                DeleteOutcome::Revoked
            }
            Some(None) => DeleteOutcome::Revoked,
            Some(Some(stored)) => match stored.metadata.capture.slot_owner() {
                Some(run) => DeleteOutcome::Active(run),
                None if stored.metadata.capture.status() == capture_core::Status::Scheduled => {
                    tx.execute(
                        "UPDATE captures SET state = 'cancelled', sealed_link = NULL WHERE id = ?1",
                        [id.0],
                    )?;
                    DeleteOutcome::Cancelled
                }
                None => DeleteOutcome::AlreadyTerminal,
            },
        };
        tx.commit()?;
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
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = clock();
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
            tx.execute("INSERT INTO active_claim (capture_id) VALUES (?1)", [id])?;
            let metadata = load_entry(&tx, CaptureId(id))?
                .flatten()
                .ok_or(rusqlite::Error::InvalidQuery)?
                .metadata;
            let run_id = metadata
                .capture
                .slot_owner()
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let sealed_link = tx.query_row(
                "SELECT sealed_link FROM captures WHERE id = ?1",
                [id],
                |row| row.get(0),
            )?;
            Some(Claim {
                metadata,
                run_id,
                sealed_link,
            })
        } else {
            None
        };
        tx.commit()?;
        Ok(claim)
    }
}

struct Stored {
    metadata: Metadata,
    policy: SchedulePolicy,
    digest: [u8; 32],
}

// The outer option distinguishes an unknown ID from a retained revocation.
fn load_entry(db: &Connection, id: CaptureId) -> rusqlite::Result<Option<Option<Stored>>> {
    db.query_row(
        "SELECT c.id, c.state, c.join_at, c.join_by, c.stop_at, a.run_id,
                c.default_admission, c.max_admission, c.future_horizon, c.max_meeting,
                c.finalization, c.teardown, c.meeting_digest
         FROM captures c LEFT JOIN active_claim a ON a.capture_id = c.id
         WHERE c.id = ?1",
        [id.0],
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
        ("queued", Some(run)) if run > 0 => capture
            .claim(RunId(run as u64))
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        ("queued", None) => {}
        ("missed", None) => capture
            .miss_admission_window()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        ("cancelled", None) => capture.delete(),
        _ => return Err(rusqlite::Error::InvalidQuery),
    }
    Ok(Metadata {
        id: CaptureId(row.get(0)?),
        schedule,
        capture,
    })
}

fn expire_queued(db: &Connection, now: UtcMillis) -> rusqlite::Result<usize> {
    db.execute(
        "UPDATE captures SET state = 'missed', sealed_link = NULL
         WHERE state = 'queued' AND join_by <= ?1
             AND id NOT IN (SELECT capture_id FROM active_claim)",
        [now.0],
    )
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
        "SELECT EXISTS (SELECT 1 FROM captures WHERE state = 'queued'
             AND join_at < ?1 AND ?2 < reserved_until)",
        params![reservation.end().0, reservation.start().0],
        |row| row.get::<_, bool>(0),
    )?;
    if overlap {
        return Ok(BookOutcome::ScheduleConflict);
    }
    let queued: i64 = db.query_row(
        "SELECT count(*) FROM captures WHERE state = 'queued'
             AND id NOT IN (SELECT capture_id FROM active_claim)",
        [],
        |row| row.get(0),
    )?;
    if queued >= i64::from(pending_capacity) {
        return Ok(BookOutcome::CapacityExhausted);
    }
    db.execute(
        "INSERT INTO captures (
            id, state, join_at, join_by, stop_at, reserved_until, default_admission,
            max_admission, future_horizon, max_meeting, finalization, teardown,
            meeting_digest, sealed_link
         ) VALUES (?1, 'queued', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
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
        ],
    )?;
    Ok(BookOutcome::Accepted(Metadata {
        id: booking.id,
        schedule,
        capture: Capture::scheduled(),
    }))
}
