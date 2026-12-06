use std::{
    fs,
    path::PathBuf,
    sync::{
        Barrier,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use callperch::journal::{
    BookOutcome, Booking, CaptureId, DeleteOutcome, Entry, Journal, JournalError,
};
use capture_core::{
    BrowserStatus, Reason, RunId, Status,
    schedule::{ScheduleError, SchedulePolicy, ScheduleRequest, UtcMillis},
};

struct FileDb(PathBuf);

impl FileDb {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "callperch-journal-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> PathBuf {
        self.0.join("journal.sqlite")
    }

    fn open(&self) -> Journal {
        Journal::open(self.path()).unwrap()
    }
}

impl Drop for FileDb {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

const POLICY: SchedulePolicy = SchedulePolicy {
    default_admission_ms: 5,
    max_admission_ms: 10,
    future_horizon_ms: 1_000,
    max_meeting_ms: 100,
    finalization_ms: 10,
    teardown_ms: 3,
};
const SEALED: &[u8] = &[0, 0xff, 0x80, 7];

fn id(n: u8) -> CaptureId {
    CaptureId([n; 16])
}

fn booking(n: u8, join_at: i64) -> Booking<'static> {
    Booking {
        id: id(n),
        schedule: ScheduleRequest {
            join_at: UtcMillis(join_at),
            join_by: None,
            stop_at: UtcMillis(join_at + 20),
        },
        meeting_digest: [n; 32],
        sealed_link: SEALED,
    }
}

fn accept(journal: &mut Journal, n: u8, join_at: i64, capacity: u32) {
    assert!(matches!(
        journal
            .book(booking(n, join_at), || UtcMillis(0), POLICY, capacity)
            .unwrap(),
        BookOutcome::Accepted(_)
    ));
}

#[test]
fn schema_reopens_and_future_version_is_rejected() {
    let db = FileDb::new();
    let mut journal = db.open();
    accept(&mut journal, 1, 10, 1);
    let status = journal.status(id(1)).unwrap();
    drop(journal);
    assert_eq!(db.open().status(id(1)).unwrap(), status);

    let inspect = rusqlite::Connection::open(db.path()).unwrap();
    let version: String = inspect
        .query_row("SELECT sqlite_version()", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, "3.54.1");
    let mode: String = inspect
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    let schema: i64 = inspect
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(schema, 1);
    inspect.pragma_update(None, "user_version", 2).unwrap();
    assert!(matches!(
        Journal::open(db.path()),
        Err(JournalError::UnsupportedSchema(2))
    ));
    inspect.pragma_update(None, "user_version", 1).unwrap();
    assert_eq!(db.open().status(id(1)).unwrap(), status);
}

#[test]
fn booking_and_claim_sample_time_after_acquiring_the_write_lock() {
    let db = FileDb::new();
    let mut journal = db.open();
    let inspect = rusqlite::Connection::open(db.path()).unwrap();
    inspect.busy_timeout(std::time::Duration::ZERO).unwrap();
    let clock = || {
        let error = inspect.execute_batch("BEGIN IMMEDIATE").unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        UtcMillis(15)
    };
    assert_eq!(
        journal.book(booking(1, 10), clock, POLICY, 1).unwrap(),
        BookOutcome::InvalidSchedule(capture_core::schedule::ScheduleError::AdmissionExpired),
    );
    accept(&mut journal, 1, 10, 1);
    assert!(journal.claim_due(clock).unwrap().is_none());
}

#[test]
fn retries_use_original_policy_and_identity_after_the_window() {
    let db = FileDb::new();
    accept(&mut db.open(), 1, 10, 1);
    let mut journal = db.open();
    let changed = SchedulePolicy {
        default_admission_ms: 9,
        ..POLICY
    };
    let mut retry = booking(1, 10);
    retry.sealed_link = &[42];
    let outcome = journal.book(retry, || UtcMillis(15), changed, 0).unwrap();
    let BookOutcome::Existing(metadata) = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(metadata.schedule.join_by(), UtcMillis(15));
    assert_eq!(
        metadata.capture.reason(),
        Some(Reason::AdmissionWindowMissed)
    );

    let mut explicit = booking(1, 10);
    explicit.schedule.join_by = Some(UtcMillis(15));
    assert_eq!(
        journal
            .book(explicit, || UtcMillis(100), changed, 0)
            .unwrap(),
        BookOutcome::Existing(metadata)
    );
    let mut different_deadline = booking(1, 10);
    different_deadline.schedule.join_by = Some(UtcMillis(19));
    let mut different_meeting = booking(1, 10);
    different_meeting.meeting_digest[0] ^= 1;
    for conflict in [different_deadline, different_meeting, booking(1, 11)] {
        assert_eq!(
            journal
                .book(conflict, || UtcMillis(100), changed, 0)
                .unwrap(),
            BookOutcome::CaptureConflict
        );
    }
}

#[test]
fn adjacent_reservations_fit_and_active_claim_still_blocks_overlap() {
    let db = FileDb::new();
    let mut journal = db.open();
    accept(&mut journal, 1, 10, 1);
    assert_eq!(
        journal
            .book(booking(2, 39), || UtcMillis(0), POLICY, 2)
            .unwrap(),
        BookOutcome::ScheduleConflict
    );
    assert_eq!(
        journal
            .book(booking(2, 40), || UtcMillis(0), POLICY, 1)
            .unwrap(),
        BookOutcome::CapacityExhausted
    );
    journal.claim_due(|| UtcMillis(10)).unwrap().unwrap();
    assert_eq!(
        journal
            .book(booking(2, 39), || UtcMillis(20), POLICY, 1)
            .unwrap(),
        BookOutcome::ScheduleConflict
    );
    accept(&mut journal, 2, 40, 1);
}

#[test]
fn delete_before_acceptance_and_after_acceptance_fences_retries() {
    let db = FileDb::new();
    let mut journal = db.open();
    assert_eq!(journal.status(id(1)).unwrap(), None);
    assert_eq!(journal.delete(id(1)).unwrap(), DeleteOutcome::Revoked);
    drop(journal);
    let mut journal = db.open();
    assert_eq!(journal.status(id(1)).unwrap(), Some(Entry::Revoked));
    assert_eq!(journal.delete(id(1)).unwrap(), DeleteOutcome::Revoked);
    assert_eq!(
        journal
            .book(booking(1, 10), || UtcMillis(500), POLICY, 0)
            .unwrap(),
        BookOutcome::CaptureRevoked
    );
    accept(&mut journal, 2, 10, 1);
    assert_eq!(journal.delete(id(2)).unwrap(), DeleteOutcome::Cancelled);
    assert_eq!(
        journal.delete(id(2)).unwrap(),
        DeleteOutcome::AlreadyTerminal
    );
    let outcome = journal
        .book(booking(2, 10), || UtcMillis(11), POLICY, 0)
        .unwrap();
    let BookOutcome::Existing(metadata) = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(metadata.capture.status(), Status::Cancelled);
    assert!(journal.claim_due(|| UtcMillis(11)).unwrap().is_none());
    accept(&mut journal, 3, 10, 1);
    let inspect = rusqlite::Connection::open(db.path()).unwrap();
    let sealed: Option<Vec<u8>> = inspect
        .query_row(
            "SELECT sealed_link FROM captures WHERE id = ?1",
            [id(2).0],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sealed, None);
}

#[test]
fn exact_deadlines_retire_queued_work_and_free_capacity() {
    let db = FileDb::new();
    let mut journal = db.open();
    accept(&mut journal, 1, 10, 1);
    assert!(journal.claim_due(|| UtcMillis(9)).unwrap().is_none());
    assert_eq!(journal.mark_missed(UtcMillis(14)).unwrap(), 0);
    assert!(journal.claim_due(|| UtcMillis(15)).unwrap().is_none());
    assert_eq!(journal.mark_missed(UtcMillis(15)).unwrap(), 0);
    let Some(Entry::Accepted(missed)) = journal.status(id(1)).unwrap() else {
        panic!("missing booking")
    };
    assert_eq!(missed.capture.reason(), Some(Reason::AdmissionWindowMissed));
    assert_eq!(
        journal
            .book(booking(2, 10), || UtcMillis(15), POLICY, 1)
            .unwrap(),
        BookOutcome::InvalidSchedule(ScheduleError::AdmissionExpired)
    );
    assert!(matches!(
        journal
            .book(booking(2, 16), || UtcMillis(15), POLICY, 1)
            .unwrap(),
        BookOutcome::Accepted(_)
    ));
    assert!(matches!(
        journal
            .book(booking(3, 22), || UtcMillis(21), POLICY, 1)
            .unwrap(),
        BookOutcome::Accepted(_)
    ));
    assert!(journal.claim_due(|| UtcMillis(21)).unwrap().is_none());
    accept(&mut journal, 4, 52, 2);
    assert_eq!(journal.mark_missed(UtcMillis(57)).unwrap(), 2);
    assert!(journal.claim_due(|| UtcMillis(57)).unwrap().is_none());
    let inspect = rusqlite::Connection::open(db.path()).unwrap();
    let retained: i64 = inspect
        .query_row(
            "SELECT count(*) FROM captures WHERE state = 'missed' AND sealed_link IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retained, 0);
}

#[test]
fn claim_can_start_at_join_at() {
    let db = FileDb::new();
    let mut journal = db.open();
    accept(&mut journal, 3, 22, 1);
    let claim = journal.claim_due(|| UtcMillis(22)).unwrap().unwrap();
    assert_eq!(claim.metadata.id, id(3));
}

#[test]
fn concurrent_claims_have_one_winner_and_reopen_keeps_the_slot_fenced() {
    let db = FileDb::new();
    let mut journal = db.open();
    accept(&mut journal, 1, 10, 2);
    accept(&mut journal, 2, 40, 2);
    let mut retry = booking(1, 10);
    retry.sealed_link = &[42];
    assert!(matches!(
        journal.book(retry, || UtcMillis(1), POLICY, 0).unwrap(),
        BookOutcome::Existing(_)
    ));
    let barrier = Barrier::new(2);
    let claims = thread::scope(|scope| {
        let contenders = [journal, db.open()].map(|mut journal| {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                journal.claim_due(|| UtcMillis(14)).unwrap()
            })
        });
        contenders.map(|contender| contender.join().unwrap())
    });
    let [claim] = claims
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .try_into()
        .ok()
        .unwrap();
    assert_eq!(claim.metadata.id, id(1));
    assert_eq!(claim.run_id, RunId(1));
    assert_eq!(claim.sealed_link, SEALED);
    assert_eq!(claim.metadata.capture.status(), Status::Joining);
    assert_eq!(
        claim.metadata.capture.browser_status(),
        BrowserStatus::NotStarted
    );

    let mut reopened = db.open();
    assert_eq!(
        reopened.status(id(1)).unwrap(),
        Some(Entry::Accepted(claim.metadata))
    );
    assert_eq!(
        reopened.delete(id(1)).unwrap(),
        DeleteOutcome::Active(RunId(1))
    );
    assert!(reopened.claim_due(|| UtcMillis(40)).unwrap().is_none());
    assert!(reopened.claim_due(|| UtcMillis(45)).unwrap().is_none());
    let Some(Entry::Accepted(waiting)) = reopened.status(id(2)).unwrap() else {
        panic!("missing booking")
    };
    assert_eq!(
        waiting.capture.reason(),
        Some(Reason::AdmissionWindowMissed)
    );
    assert_eq!(
        reopened.delete(id(1)).unwrap(),
        DeleteOutcome::Active(RunId(1))
    );
}

#[test]
fn claim_skips_expired_earlier_booking_at_exact_deadline() {
    let db = FileDb::new();
    let mut journal = db.open();
    accept(&mut journal, 1, 10, 2);
    accept(&mut journal, 2, 40, 2);
    let claim = journal.claim_due(|| UtcMillis(44)).unwrap().unwrap();
    assert_eq!(claim.metadata.id, id(2));
    let Some(Entry::Accepted(missed)) = journal.status(id(1)).unwrap() else {
        panic!("missing booking")
    };
    assert_eq!(missed.capture.reason(), Some(Reason::AdmissionWindowMissed));
}
