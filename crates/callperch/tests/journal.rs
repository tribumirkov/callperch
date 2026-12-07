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
    BookOutcome, Booking, CaptureId, DeleteOutcome, Entry, Finalize, Journal, JournalError,
    Speaker, TranscriptRead, TranscriptTurn, TurnWrite,
};
use capture_core::{
    BrowserStatus, CaptureEnd, CommittedText, EmptyTranscript, FinalTranscript, JoinFailure,
    Reason, ResultStatus, RunEvent, RunId, Status, TransitionError,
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
        provider: callperch::meeting_link::MeetingProvider::GoogleMeet,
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
    assert_eq!(schema, 8);
    inspect.pragma_update(None, "user_version", 9).unwrap();
    assert!(matches!(
        Journal::open(db.path()),
        Err(JournalError::UnsupportedSchema(9))
    ));
    inspect
        .execute_batch("DROP TABLE operational_counters; PRAGMA user_version = 7;")
        .unwrap();
    assert_eq!(db.open().status(id(1)).unwrap(), status);
    let counters: i64 = inspect
        .query_row("SELECT count(*) FROM operational_counters", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(counters, 0);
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
    assert_eq!(
        journal.delete(id(1), || UtcMillis(0), POLICY).unwrap(),
        DeleteOutcome::Revoked
    );
    drop(journal);
    let mut journal = db.open();
    assert_eq!(journal.status(id(1)).unwrap(), Some(Entry::Revoked));
    assert_eq!(
        journal.delete(id(1), || UtcMillis(0), POLICY).unwrap(),
        DeleteOutcome::Revoked
    );
    assert_eq!(
        journal
            .book(booking(1, 10), || UtcMillis(500), POLICY, 0)
            .unwrap(),
        BookOutcome::CaptureRevoked
    );
    accept(&mut journal, 2, 10, 1);
    assert_eq!(
        journal.delete(id(2), || UtcMillis(0), POLICY).unwrap(),
        DeleteOutcome::Cancelled
    );
    assert_eq!(
        journal.delete(id(2), || UtcMillis(0), POLICY).unwrap(),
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
        reopened.delete(id(1), || UtcMillis(0), POLICY).unwrap(),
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
        reopened.delete(id(1), || UtcMillis(0), POLICY).unwrap(),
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

fn capture(journal: &Journal, n: u8) -> capture_core::Capture {
    let Some(Entry::Accepted(metadata)) = journal.status(id(n)).unwrap() else {
        panic!("missing accepted capture");
    };
    metadata.capture
}

#[test]
fn migrates_v1_claim_and_queue_without_reusing_run_ids() {
    let db = FileDb::new();
    let old = rusqlite::Connection::open(db.path()).unwrap();
    old.execute_batch(include_str!("../src/journal/v1.sql"))
        .unwrap();
    for (n, join) in [(1, 10), (2, 40)] {
        old.execute(
            "INSERT INTO captures VALUES (?1, 'queued', ?2, ?2+5, ?2+20, ?2+30,
                5, 10, 1000, 100, 10, 3, ?3, ?4)",
            rusqlite::params![id(n).0, join, [n; 32], SEALED],
        )
        .unwrap();
    }
    old.execute(
        "INSERT INTO active_claim (run_id, capture_id) VALUES (17, ?1)",
        [id(1).0],
    )
    .unwrap();
    drop(old);

    let mut journal = db.open();
    assert_eq!(capture(&journal, 1).slot_owner(), Some(RunId(17)));
    assert_eq!(capture(&journal, 2).status(), Status::Scheduled);
    let inspect = rusqlite::Connection::open(db.path()).unwrap();
    let sealed: Option<Vec<u8>> = inspect
        .query_row(
            "SELECT sealed_link FROM captures WHERE id = ?1",
            [id(1).0],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sealed, None);
    assert!(journal.claim_due(|| UtcMillis(40)).unwrap().is_none());
    drop(journal);

    let mut journal = db.open();
    let recovered = journal
        .recover_reaped(id(1), RunId(17), || UtcMillis(40))
        .unwrap();
    assert_eq!(recovered.capture.reason(), Some(Reason::RestartInterrupted));
    let next = journal.claim_due(|| UtcMillis(40)).unwrap().unwrap();
    assert_eq!(next.run_id, RunId(18));
    assert_eq!(next.sealed_link, SEALED);
    assert_eq!(capture(&journal, 1), recovered.capture);
}

#[test]
fn cancellation_commits_before_cleanup_and_fences_old_events_and_recovery() {
    let db = FileDb::new();
    let mut journal = db.open();
    accept(&mut journal, 1, 10, 2);
    accept(&mut journal, 2, 40, 2);
    let run = journal.claim_due(|| UtcMillis(10)).unwrap().unwrap().run_id;
    assert_eq!(
        journal.delete(id(1), || UtcMillis(0), POLICY).unwrap(),
        DeleteOutcome::Active(run)
    );
    let mut journal = db.open();
    assert_eq!(capture(&journal, 1).status(), Status::Cancelling);
    assert_eq!(capture(&journal, 1).cleanup_required(), Some(run));
    assert!(matches!(
        journal.observe(id(1), run, RunEvent::BrowserStarted),
        Err(JournalError::Transition(TransitionError::InvalidPhase))
    ));
    assert!(matches!(
        journal.observe(id(1), RunId(run.0 + 1), RunEvent::BrowserReaped),
        Err(JournalError::Transition(TransitionError::StaleRun))
    ));
    assert!(journal.claim_due(|| UtcMillis(40)).unwrap().is_none());
    journal
        .recover_reaped(id(1), run, || UtcMillis(40))
        .unwrap();
    assert_eq!(capture(&journal, 1).status(), Status::Cancelled);
    assert_eq!(
        capture(&journal, 1).browser_status(),
        BrowserStatus::Stopped
    );
    let next = journal.claim_due(|| UtcMillis(40)).unwrap().unwrap();
    for target in [id(1), next.metadata.id] {
        assert!(matches!(
            journal.recover_reaped(target, run, || UtcMillis(40)),
            Err(JournalError::Transition(TransitionError::StaleRun))
        ));
    }
    assert_eq!(journal.active_capture().unwrap(), Some(next.metadata));
    assert!(matches!(
        journal.book(booking(1, 10), || UtcMillis(50), POLICY, 0).unwrap(),
        BookOutcome::Existing(metadata) if metadata.capture.status() == Status::Cancelled
    ));
}

#[test]
fn terminal_outcome_holds_reservation_until_confirmed_cleanup_and_survives_recovery() {
    let db = FileDb::new();
    let mut journal = db.open();
    accept(&mut journal, 1, 10, 1);
    let run = journal.claim_due(|| UtcMillis(10)).unwrap().unwrap().run_id;
    journal
        .observe(id(1), run, RunEvent::BrowserStarted)
        .unwrap();
    journal
        .observe(id(1), run, RunEvent::LobbyObserved)
        .unwrap();
    journal
        .observe(id(1), run, RunEvent::JoinFailed(JoinFailure::LobbyTimeout))
        .unwrap();
    let failure = Some(Reason::Join(JoinFailure::LobbyTimeout));
    assert_eq!(
        journal.delete(id(1), || UtcMillis(0), POLICY).unwrap(),
        DeleteOutcome::AlreadyTerminal
    );
    let mut journal = db.open();
    assert_eq!(capture(&journal, 1).reason(), failure);
    assert_eq!(capture(&journal, 1).cleanup_required(), Some(run));
    assert_eq!(
        journal
            .book(booking(2, 39), || UtcMillis(20), POLICY, 1)
            .unwrap(),
        BookOutcome::ScheduleConflict,
    );
    journal
        .recover_reaped(id(1), run, || UtcMillis(40))
        .unwrap();
    assert_eq!(capture(&journal, 1).reason(), failure);
    assert_eq!(
        capture(&journal, 1).browser_status(),
        BrowserStatus::Stopped
    );
    accept(&mut journal, 2, 39, 1);
    assert!(journal.claim_due(|| UtcMillis(39)).unwrap().is_some());
}

#[test]
fn reaping_before_finalization_holds_slot_and_payloadless_availability_is_rejected() {
    let db = FileDb::new();
    let mut journal = db.open();
    accept(&mut journal, 1, 10, 2);
    accept(&mut journal, 2, 40, 2);
    let run = journal.claim_due(|| UtcMillis(10)).unwrap().unwrap().run_id;
    for event in [RunEvent::BrowserStarted, RunEvent::Admitted] {
        journal.observe(id(1), run, event).unwrap();
        journal = db.open();
    }
    journal.observe(id(1), run, RunEvent::AudioReady).unwrap();
    journal
        .observe(id(1), run, RunEvent::CaptureEnded(CaptureEnd::MeetingEnded))
        .unwrap();
    journal
        .observe(id(1), run, RunEvent::BrowserReaped)
        .unwrap();
    let mut journal = db.open();
    let finalizing = capture(&journal, 1);
    assert_eq!(finalizing.status(), Status::Finalizing);
    assert_eq!(finalizing.browser_status(), BrowserStatus::Stopped);
    assert!(journal.claim_due(|| UtcMillis(40)).unwrap().is_none());
    for event in [
        RunEvent::Publish(FinalTranscript::Usable {
            coverage_gaps: false,
        }),
        RunEvent::FinalizationTimedOut(CommittedText::Usable),
    ] {
        assert!(matches!(
            journal.observe(id(1), run, event),
            Err(JournalError::TranscriptPayloadRequired)
        ));
        assert_eq!(capture(&journal, 1), finalizing);
    }
    journal
        .observe(
            id(1),
            run,
            RunEvent::Publish(FinalTranscript::Empty(EmptyTranscript::SilentCall)),
        )
        .unwrap();
    assert_eq!(
        capture(&journal, 1).reason(),
        Some(Reason::Empty(EmptyTranscript::SilentCall))
    );
    assert!(journal.active_capture().unwrap().is_none());
    assert!(journal.claim_due(|| UtcMillis(40)).unwrap().is_some());
}

#[test]
fn recovery_with_only_queued_jobs_leaves_them_untouched() {
    let db = FileDb::new();
    accept(&mut db.open(), 1, 10, 1);
    let mut journal = db.open();
    assert!(journal.active_capture().unwrap().is_none());
    assert_eq!(capture(&journal, 1).status(), Status::Scheduled);
    assert!(matches!(
        journal.recover_reaped(id(1), RunId(1), || UtcMillis(40)),
        Err(JournalError::Transition(TransitionError::StaleRun))
    ));
    assert!(journal.claim_due(|| UtcMillis(10)).unwrap().is_some());
}

#[test]
fn restart_interrupts_capture_only_after_run_specific_confirmation() {
    let db = FileDb::new();
    let mut journal = db.open();
    accept(&mut journal, 1, 10, 2);
    accept(&mut journal, 2, 40, 2);
    let run = journal.claim_due(|| UtcMillis(10)).unwrap().unwrap().run_id;
    for event in [
        RunEvent::BrowserStarted,
        RunEvent::Admitted,
        RunEvent::AudioReady,
    ] {
        journal.observe(id(1), run, event).unwrap();
    }
    drop(journal);

    let mut journal = db.open();
    assert_eq!(capture(&journal, 1).status(), Status::Capturing);
    assert!(matches!(
        journal.recover_reaped(id(1), RunId(run.0 + 1), || UtcMillis(40)),
        Err(JournalError::Transition(TransitionError::StaleRun))
    ));
    assert!(journal.claim_due(|| UtcMillis(40)).unwrap().is_none());
    let recovered = journal
        .recover_reaped(id(1), run, || UtcMillis(40))
        .unwrap()
        .capture;
    assert_eq!(recovered.reason(), Some(Reason::RestartInterrupted));
    assert_eq!(recovered.browser_status(), BrowserStatus::Stopped);
    assert_eq!(capture(&db.open(), 1), recovered);
    assert_eq!(capture(&journal, 2).status(), Status::Scheduled);
    assert!(journal.claim_due(|| UtcMillis(40)).unwrap().is_some());
}

#[test]
fn malformed_lifecycle_and_mismatched_slot_owner_fail_closed() {
    let db = FileDb::new();
    let mut journal = db.open();
    accept(&mut journal, 1, 10, 1);
    journal.claim_due(|| UtcMillis(10)).unwrap().unwrap();
    let inspect = rusqlite::Connection::open(db.path()).unwrap();
    for invalid in [
        "2:1:not_started:joining:",
        "1:1:stopped:joining:",
        "1:1:stopping:join_failed:unknown",
        "1:2:not_started:joining:",
    ] {
        inspect
            .execute("UPDATE captures SET lifecycle = ?1", [invalid])
            .unwrap();
        assert!(journal.active_capture().is_err());
        assert!(journal.status(id(1)).is_err());
        assert!(journal.claim_due(|| UtcMillis(11)).unwrap().is_none());
    }
}

const PUBLISH: Finalize = Finalize::Publish {
    coverage_gaps: false,
    empty_reason: EmptyTranscript::SilentCall,
};

fn start_capture(journal: &mut Journal) -> RunId {
    accept(journal, 1, 10, 2);
    let run = journal.claim_due(|| UtcMillis(10)).unwrap().unwrap().run_id;
    for event in [
        RunEvent::BrowserStarted,
        RunEvent::Admitted,
        RunEvent::AudioReady,
    ] {
        journal.observe(id(1), run, event).unwrap();
    }
    run
}

fn end_capture(journal: &mut Journal, run: RunId) {
    journal
        .observe(id(1), run, RunEvent::CaptureEnded(CaptureEnd::MeetingEnded))
        .unwrap();
}

fn turn(turn_id: i64, start_ms: i64, end_ms: i64) -> TranscriptTurn {
    TranscriptTurn {
        turn_id,
        start_ms,
        end_ms,
        text: "Repeat this".into(),
        speaker: None,
    }
}

fn stored_turns(db: &FileDb) -> i64 {
    rusqlite::Connection::open(db.path())
        .unwrap()
        .query_row("SELECT count(*) FROM transcript_turns", [], |row| {
            row.get(0)
        })
        .unwrap()
}

#[test]
fn turns_are_immutable_run_scoped_and_sorted_without_deduping_text() {
    let db = FileDb::new();
    let mut journal = db.open();
    let run = start_capture(&mut journal);
    let mut first = turn(7, 0, 4);
    let mut second = turn(8, 0, 4);
    for (row, speaker_id) in [
        (&mut first, "participant-1"),
        (&mut second, "participant-2"),
    ] {
        row.speaker = Some(Speaker {
            id: speaker_id.into(),
            display_name: Some("Same Name".into()),
        });
    }
    let nameless = TranscriptTurn {
        speaker: Some(Speaker {
            id: "participant-3".into(),
            display_name: None,
        }),
        ..turn(9, 0, 3)
    };

    assert!(matches!(
        journal.write_turn(id(1), RunId(run.0 + 1), &first),
        Err(JournalError::Transition(TransitionError::StaleRun))
    ));
    for row in [&turn(1, 4, 6), &second, &nameless, &first] {
        assert_eq!(
            journal.write_turn(id(1), run, row).unwrap(),
            TurnWrite::Inserted
        );
    }
    journal = db.open();
    assert_eq!(
        journal.write_turn(id(1), run, &first).unwrap(),
        TurnWrite::Existing
    );
    assert_eq!(
        journal.write_turn(id(1), run, &turn(7, 0, 4)).unwrap(),
        TurnWrite::Conflict
    );
    assert_eq!(
        journal.read_transcript(id(1), || UtcMillis(14)).unwrap(),
        TranscriptRead::Pending
    );

    end_capture(&mut journal, run);
    let tail = turn(10, 6, 12);
    assert_eq!(
        journal.write_turn(id(1), run, &tail).unwrap(),
        TurnWrite::Inserted
    );
    let published = journal
        .finalize(id(1), run, PUBLISH, || UtcMillis(25))
        .unwrap();
    assert_eq!(published.capture.status(), Status::Completed);
    assert_eq!(published.capture.slot_owner(), Some(run));
    assert!(matches!(
        journal.write_turn(id(1), run, &turn(11, 12, 14)),
        Err(JournalError::Transition(TransitionError::InvalidPhase))
    ));
    let TranscriptRead::Available(snapshot) =
        journal.read_transcript(id(1), || UtcMillis(25)).unwrap()
    else {
        panic!("missing snapshot");
    };
    assert_eq!(
        snapshot.turns(),
        &[nameless, first, second, turn(1, 4, 6), tail]
    );
    journal
        .observe(id(1), run, RunEvent::BrowserReaped)
        .unwrap();
    assert!(journal.active_capture().unwrap().is_none());
    assert_eq!(
        db.open().read_transcript(id(1), || UtcMillis(26)).unwrap(),
        TranscriptRead::Available(snapshot)
    );
}

#[test]
fn delete_and_publication_follow_commit_order() {
    for delete_first in [true, false] {
        let db = FileDb::new();
        let mut writer = db.open();
        let run = start_capture(&mut writer);
        writer.write_turn(id(1), run, &turn(7, 0, 4)).unwrap();
        end_capture(&mut writer, run);
        let mut deleter = db.open();

        if delete_first {
            assert_eq!(
                deleter.delete(id(1), || UtcMillis(25), POLICY).unwrap(),
                DeleteOutcome::Active(run)
            );
            assert!(matches!(
                writer.finalize(id(1), run, PUBLISH, || UtcMillis(25)),
                Err(JournalError::Transition(TransitionError::InvalidPhase))
            ));
            assert!(matches!(
                writer.write_turn(id(1), run, &turn(7, 0, 4)),
                Err(JournalError::Transition(TransitionError::InvalidPhase))
            ));
        } else {
            writer
                .finalize(id(1), run, PUBLISH, || UtcMillis(25))
                .unwrap();
            assert_eq!(
                deleter.delete(id(1), || UtcMillis(25), POLICY).unwrap(),
                DeleteOutcome::AlreadyTerminal
            );
        }
        assert_eq!(stored_turns(&db), 0);
        let recovered = writer.recover_reaped(id(1), run, || UtcMillis(26)).unwrap();
        let result = db.open().read_transcript(id(1), || UtcMillis(27)).unwrap();
        if delete_first {
            assert_eq!(recovered.capture.status(), Status::Cancelled);
            assert_eq!(result, TranscriptRead::Unavailable);
        } else {
            assert_eq!(recovered.capture.status(), Status::Completed);
            assert_eq!(result, TranscriptRead::Erased);
        }
    }
}

#[test]
fn restart_publishes_committed_text_only_after_matching_reap_and_keeps_published_lease() {
    for already_published in [true, false] {
        let db = FileDb::new();
        let mut journal = db.open();
        let run = start_capture(&mut journal);
        let row = turn(1, 0, 3);
        journal.write_turn(id(1), run, &row).unwrap();
        if already_published {
            end_capture(&mut journal, run);
            journal
                .finalize(id(1), run, Finalize::TimedOut, || UtcMillis(25))
                .unwrap();
        }
        drop(journal);

        let mut journal = db.open();
        assert_eq!(
            journal
                .active_capture()
                .unwrap()
                .unwrap()
                .capture
                .slot_owner(),
            Some(run)
        );
        assert!(matches!(
            journal.recover_reaped(id(1), RunId(run.0 + 1), || UtcMillis(29)),
            Err(JournalError::Transition(TransitionError::StaleRun))
        ));
        if !already_published {
            assert_eq!(
                journal.read_transcript(id(1), || UtcMillis(29)).unwrap(),
                TranscriptRead::Pending
            );
        }
        let recovered = journal
            .recover_reaped(id(1), run, || UtcMillis(30))
            .unwrap();
        assert_eq!(recovered.capture.status(), Status::Partial);
        assert!(journal.active_capture().unwrap().is_none());
        let TranscriptRead::Available(snapshot) =
            db.open().read_transcript(id(1), || UtcMillis(31)).unwrap()
        else {
            panic!("missing recovered snapshot");
        };
        assert_eq!(snapshot.turns(), &[row]);
        let (reason, published_at) = if already_published {
            (Reason::FinalizationTimeout, 25)
        } else {
            (Reason::RestartInterrupted, 30)
        };
        assert_eq!(snapshot.reason(), Some(reason));
        assert_eq!(snapshot.expires_at(), UtcMillis(published_at + 86_400_000));
    }
}

#[test]
fn expiry_is_exact_and_persists_across_reopen_even_if_clock_moves_back() {
    for expiry_path in ["read", "status", "sweep"] {
        let db = FileDb::new();
        let mut journal = db.open();
        let run = start_capture(&mut journal);
        journal.write_turn(id(1), run, &turn(1, 0, 2)).unwrap();
        end_capture(&mut journal, run);
        journal
            .finalize(id(1), run, PUBLISH, || UtcMillis(30))
            .unwrap();
        drop(journal);
        let mut journal = db.open();
        let before = UtcMillis(86_400_029);
        let deadline = UtcMillis(86_400_030);
        assert_eq!(journal.sweep_expired(|| before).unwrap(), 0);
        assert!(matches!(
            journal.read_transcript(id(1), || before).unwrap(),
            TranscriptRead::Available(_)
        ));
        match expiry_path {
            "sweep" => assert_eq!(journal.sweep_expired(|| deadline).unwrap(), 1),
            "status" => {
                let Some(Entry::Accepted(metadata)) =
                    journal.status_at(id(1), || deadline).unwrap()
                else {
                    panic!("missing accepted capture");
                };
                assert_eq!(metadata.capture.result_status(), ResultStatus::Expired);
            }
            _ => {}
        }
        assert_eq!(
            journal.read_transcript(id(1), || deadline).unwrap(),
            TranscriptRead::Expired
        );
        assert_eq!(stored_turns(&db), 0);
        assert_eq!(journal.sweep_expired(|| deadline).unwrap(), 0);
        let mut journal = db.open();
        assert_eq!(
            journal.read_transcript(id(1), || before).unwrap(),
            TranscriptRead::Expired
        );
        let expired = journal
            .recover_reaped(id(1), run, || deadline)
            .unwrap()
            .capture;
        assert_eq!(expired.result_status(), ResultStatus::Expired);
        assert_eq!(expired.status(), Status::Completed);
    }
}

#[test]
fn expiry_and_erase_scrub_checkpointed_transcript_cells() {
    const TEXT: &str = "Synthetic transcript cell sentinel ab13c8f2";
    const NAME: &str = "Synthetic display name sentinel 9d482e7b";

    for erase in [false, true] {
        let db = FileDb::new();
        let mut writer = db.open();
        let run = start_capture(&mut writer);
        writer
            .write_turn(
                id(1),
                run,
                &TranscriptTurn {
                    text: TEXT.into(),
                    speaker: Some(Speaker {
                        id: "synthetic-speaker".into(),
                        display_name: Some(NAME.into()),
                    }),
                    ..turn(1, 0, 2)
                },
            )
            .unwrap();
        end_capture(&mut writer, run);
        writer
            .finalize(id(1), run, PUBLISH, || UtcMillis(30))
            .unwrap();
        writer.recover_reaped(id(1), run, || UtcMillis(31)).unwrap();
        accept(&mut writer, 2, 40, 2);
        let queued = writer.status(id(2)).unwrap();

        let inspector = rusqlite::Connection::open(db.path()).unwrap();
        let checkpointed_bytes = || {
            // Fixture only. Inspect the main database after all frames have
            // been applied, without relying on what last-close cleanup does.
            let result: (i64, i64, i64) = inspector
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .unwrap();
            assert_eq!(result, (0, 0, 0));
            fs::read(db.path()).unwrap()
        };
        let contains = |bytes: &[u8], marker: &str| {
            bytes
                .windows(marker.len())
                .any(|cell| cell == marker.as_bytes())
        };
        let before = checkpointed_bytes();
        assert!(contains(&before, TEXT));
        assert!(contains(&before, NAME));

        // Reopening covers the connection-local setting on an existing v7
        // journal. Use the same entry points as the runner and HTTP DELETE.
        drop(writer);
        let mut writer = db.open();
        assert_eq!(writer.status(id(2)).unwrap(), queued);
        let now = if erase { 32 } else { 86_400_030 };
        assert!(matches!(
            writer
                .read_transcript(id(1), || UtcMillis(now - 1))
                .unwrap(),
            TranscriptRead::Available(_)
        ));
        let expected = if erase {
            assert_eq!(
                writer.delete(id(1), || UtcMillis(now), POLICY).unwrap(),
                DeleteOutcome::AlreadyTerminal
            );
            TranscriptRead::Erased
        } else {
            assert_eq!(writer.sweep_expired(|| UtcMillis(now)).unwrap(), 1);
            TranscriptRead::Expired
        };
        assert_eq!(
            writer.read_transcript(id(1), || UtcMillis(now)).unwrap(),
            expected
        );
        assert_eq!(stored_turns(&db), 0);
        let after = checkpointed_bytes();
        assert!(!contains(&after, TEXT));
        assert!(!contains(&after, NAME));
    }
}

#[test]
fn retries_and_deletes_at_the_deadline_keep_an_expired_result() {
    for retry_first in [true, false] {
        let db = FileDb::new();
        let mut journal = db.open();
        let run = start_capture(&mut journal);
        journal.write_turn(id(1), run, &turn(1, 0, 2)).unwrap();
        end_capture(&mut journal, run);
        journal
            .finalize(id(1), run, PUBLISH, || UtcMillis(25))
            .unwrap();
        let deadline = || UtcMillis(86_400_025);
        if retry_first {
            let BookOutcome::Existing(retry) =
                journal.book(booking(1, 10), deadline, POLICY, 0).unwrap()
            else {
                panic!("a matching retry must return current status");
            };
            assert_eq!(retry.capture.result_status(), ResultStatus::Expired);
        }
        assert_eq!(
            journal.delete(id(1), deadline, POLICY).unwrap(),
            DeleteOutcome::AlreadyTerminal
        );
        assert_eq!(capture(&journal, 1).result_status(), ResultStatus::Expired);
        assert_eq!(stored_turns(&db), 0);
    }
}

#[test]
fn invalid_turns_and_deadline_overflow_leave_committed_state_intact() {
    let db = FileDb::new();
    let mut journal = db.open();
    let run = start_capture(&mut journal);
    let row = turn(1, 0, 2);
    for invalid in [
        turn(-1, 0, 1),
        turn(1, -1, 1),
        turn(1, 1, 1),
        turn(1, 2, 21),
        TranscriptTurn {
            text: " \u{2003}".into(),
            ..row.clone()
        },
        TranscriptTurn {
            text: "é".repeat(4_097),
            ..row.clone()
        },
        TranscriptTurn {
            speaker: Some(Speaker {
                id: "valid".into(),
                display_name: Some("invalid\nname".into()),
            }),
            ..row.clone()
        },
    ] {
        assert!(matches!(
            journal.write_turn(id(1), run, &invalid),
            Err(JournalError::InvalidTranscriptTurn)
        ));
    }
    assert_eq!(stored_turns(&db), 0);
    journal.write_turn(id(1), run, &row).unwrap();
    end_capture(&mut journal, run);
    assert!(matches!(
        journal.finalize(id(1), run, PUBLISH, || UtcMillis(i64::MAX)),
        Err(JournalError::TimestampOverflow)
    ));
    assert_eq!(stored_turns(&db), 1);
    assert_eq!(capture(&journal, 1).status(), Status::Finalizing);
    journal
        .finalize(id(1), run, PUBLISH, || UtcMillis(30))
        .unwrap();
}

#[test]
fn v2_checkpoint_migrates_without_fabricating_a_snapshot() {
    let db = FileDb::new();
    let old = rusqlite::Connection::open(db.path()).unwrap();
    old.execute_batch(include_str!("../src/journal/v1.sql"))
        .unwrap();
    old.execute_batch(include_str!("../src/journal/v2.sql"))
        .unwrap();
    old.execute(
        "INSERT INTO captures (id, state, join_at, join_by, stop_at, reserved_until,
            default_admission, max_admission, future_horizon, max_meeting, finalization,
            teardown, meeting_digest, lifecycle)
         VALUES (?1, 'claimed', 10, 15, 30, 40, 5, 10, 1000, 100, 10, 3, ?2,
                 '1:11:running:capturing:')",
        rusqlite::params![id(1).0, [1_u8; 32]],
    )
    .unwrap();
    old.execute(
        "INSERT INTO active_claim (run_id, capture_id) VALUES (11, ?1)",
        [id(1).0],
    )
    .unwrap();
    drop(old);

    let mut journal = db.open();
    assert_eq!(capture(&journal, 1).status(), Status::Capturing);
    assert_eq!(
        journal.read_transcript(id(1), || UtcMillis(20)).unwrap(),
        TranscriptRead::Pending
    );
    let recovered = journal
        .recover_reaped(id(1), RunId(11), || UtcMillis(21))
        .unwrap();
    assert_eq!(recovered.capture.status(), Status::Failed);
    assert_eq!(recovered.capture.reason(), Some(Reason::RestartInterrupted));
    assert_eq!(
        journal.read_transcript(id(1), || UtcMillis(21)).unwrap(),
        TranscriptRead::Unavailable
    );
}

#[test]
fn protected_link_survives_reopen_and_fences_changed_retries() {
    use callperch::meeting_link::{MeetingLink, MeetingLinkCodec};

    let db = FileDb::new();
    let capture = id(1);
    let deployment_key = [42; 32];
    let codec = MeetingLinkCodec::new(&deployment_key).unwrap();
    let link: MeetingLink = "https://teams.microsoft.com/meet/123456789?pwd=synthetic"
        .parse()
        .unwrap();
    let sealed = codec.seal(capture, &link).unwrap();
    let mut journal = db.open();
    assert!(matches!(
        journal
            .book(
                Booking {
                    provider: link.provider(),
                    meeting_digest: codec.digest(capture, &link),
                    sealed_link: sealed.as_bytes(),
                    ..booking(1, 10)
                },
                || UtcMillis(0),
                POLICY,
                1,
            )
            .unwrap(),
        BookOutcome::Accepted(_)
    ));
    drop(journal);

    let codec = MeetingLinkCodec::new(&deployment_key).unwrap();
    let mut journal = db.open();
    for (input, same_identity) in [
        (
            "HTTPS://TEAMS.MICROSOFT.COM:443/meet/123456789?pwd=synthetic",
            true,
        ),
        (
            "https://teams.microsoft.com/meet/123456789?pwd=changed",
            false,
        ),
    ] {
        let retry = input.parse().unwrap();
        let resealed = codec.seal(capture, &retry).unwrap();
        let outcome = journal
            .book(
                Booking {
                    provider: retry.provider(),
                    meeting_digest: codec.digest(capture, &retry),
                    sealed_link: resealed.as_bytes(),
                    ..booking(1, 10)
                },
                || UtcMillis(0),
                POLICY,
                1,
            )
            .unwrap();
        if same_identity {
            assert!(matches!(outcome, BookOutcome::Existing(_)));
        } else {
            assert_eq!(outcome, BookOutcome::CaptureConflict);
        }
    }

    let claim = journal.claim_due(|| UtcMillis(10)).unwrap().unwrap();
    assert_eq!(claim.metadata.id, capture);
    assert!(claim.sealed_link == sealed.as_bytes());
    assert_eq!(
        codec.open(claim.metadata.id, &claim.sealed_link).unwrap(),
        link
    );
}

const RETRY_WINDOW: i64 = 30 * 24 * 60 * 60 * 1_000;

#[test]
fn retirement_waits_for_queue_slot_and_result_lease() {
    let db = FileDb::new();
    let mut journal = db.open();
    let run = start_capture(&mut journal);
    accept(&mut journal, 2, 100, 2);
    journal.write_turn(id(1), run, &turn(1, 0, 2)).unwrap();

    let late = || UtcMillis(RETRY_WINDOW + 120);
    assert_eq!(journal.sweep_expired(late).unwrap(), 0);
    assert_eq!(journal.sweep_ids(late, POLICY).unwrap(), 0);
    assert_eq!(stored_turns(&db), 1);
    assert_eq!(journal.active_capture().unwrap().unwrap().id, id(1));
    assert!(matches!(
        journal.status(id(2)).unwrap(),
        Some(Entry::Accepted(_))
    ));
    assert_eq!(journal.mark_missed(late()).unwrap(), 1);
    assert_eq!(journal.sweep_ids(late, POLICY).unwrap(), 1);
    assert!(journal.status(id(2)).unwrap().is_none());

    journal.recover_reaped(id(1), run, late).unwrap();
    let expires = RETRY_WINDOW + 120 + 86_400_000;
    assert_eq!(
        journal
            .sweep_ids(|| UtcMillis(expires - 1), POLICY)
            .unwrap(),
        0
    );
    assert!(matches!(
        journal
            .read_transcript(id(1), || UtcMillis(expires - 1))
            .unwrap(),
        TranscriptRead::Available(_)
    ));
    assert_eq!(journal.sweep_expired(|| UtcMillis(expires)).unwrap(), 1);
    assert_eq!(journal.sweep_ids(|| UtcMillis(expires), POLICY).unwrap(), 1);
    assert_eq!(
        journal
            .read_transcript(id(1), || UtcMillis(expires))
            .unwrap(),
        TranscriptRead::Unknown
    );
}

#[test]
fn revoke_covers_latest_admission_and_respects_policy_changes() {
    let db = FileDb::new();
    let mut journal = db.open();
    let wide = SchedulePolicy {
        future_horizon_ms: RETRY_WINDOW + 1_000,
        ..POLICY
    };
    for n in [1, 2] {
        let policy = if n == 1 { wide } else { POLICY };
        assert_eq!(
            journal.delete(id(n), || UtcMillis(0), policy).unwrap(),
            DeleteOutcome::Revoked
        );
    }
    drop(journal);
    let mut journal = db.open();
    let mut latest = booking(1, wide.future_horizon_ms);
    latest.schedule.join_by = Some(UtcMillis(wide.future_horizon_ms + wide.max_admission_ms));
    let before = || UtcMillis(wide.future_horizon_ms + wide.max_admission_ms - 1);
    let deadline = || UtcMillis(before().0 + 1);

    // A reduced configuration cannot shorten the original wide promise.
    assert_eq!(
        journal
            .sweep_ids(|| UtcMillis(RETRY_WINDOW), POLICY)
            .unwrap(),
        1
    );
    assert_eq!(journal.status(id(1)).unwrap(), Some(Entry::Revoked));
    // A wider configuration protects revokes still present at the switch.
    journal.delete(id(2), || UtcMillis(0), POLICY).unwrap();
    assert_eq!(journal.sweep_ids(before, wide).unwrap(), 0);
    assert_eq!(
        journal.book(latest, before, wide, 1).unwrap(),
        BookOutcome::CaptureRevoked
    );

    // Duplicate DELETE renews the guarantee and survives a concurrent sweep order.
    journal.delete(id(2), before, wide).unwrap();
    assert_eq!(journal.sweep_ids(deadline, wide).unwrap(), 1);
    assert_eq!(journal.status(id(2)).unwrap(), Some(Entry::Revoked));
    let mut latest = booking(1, wide.future_horizon_ms);
    latest.schedule.join_by = Some(deadline());
    assert_eq!(
        journal.book(latest, deadline, wide, 1).unwrap(),
        BookOutcome::InvalidSchedule(ScheduleError::AdmissionExpired)
    );
}

#[test]
fn historical_revocations_get_a_full_window_in_bounded_batches() {
    let db = FileDb::new();
    let legacy = rusqlite::Connection::open(db.path()).unwrap();
    legacy
        .execute_batch(include_str!("../src/journal/v1.sql"))
        .unwrap();
    for n in 1..=65 {
        legacy
            .execute(
                "INSERT INTO captures (id, state) VALUES (?1, 'revoked')",
                [id(n).0],
            )
            .unwrap();
    }
    drop(legacy);

    let mut journal = db.open();
    let startup = 10 * RETRY_WINDOW;
    assert_eq!(journal.sweep_ids(|| UtcMillis(startup), POLICY).unwrap(), 0);
    assert_eq!(
        journal
            .sweep_ids(|| UtcMillis(startup + RETRY_WINDOW - 1), POLICY)
            .unwrap(),
        0
    );
    assert_eq!(journal.status(id(65)).unwrap(), Some(Entry::Revoked));
    assert_eq!(
        journal
            .sweep_ids(|| UtcMillis(startup + RETRY_WINDOW), POLICY)
            .unwrap(),
        64
    );
    assert_eq!(journal.status(id(65)).unwrap(), Some(Entry::Revoked));
    assert_eq!(
        journal
            .sweep_ids(|| UtcMillis(startup + 2 * RETRY_WINDOW), POLICY)
            .unwrap(),
        1
    );
}

#[test]
fn retirement_overflow_keeps_the_marker() {
    let db = FileDb::new();
    let mut journal = db.open();
    let near_max = || UtcMillis(i64::MAX - 100);
    let max = || UtcMillis(i64::MAX);
    let policy = SchedulePolicy {
        future_horizon_ms: i64::MAX,
        max_admission_ms: i64::MAX,
        ..POLICY
    };
    assert!(matches!(
        journal
            .book(booking(1, near_max().0), near_max, policy, 1)
            .unwrap(),
        BookOutcome::Accepted(_)
    ));
    journal.delete(id(1), near_max, policy).unwrap();
    journal.delete(id(2), near_max, policy).unwrap();
    journal.delete(id(2), max, POLICY).unwrap();
    journal
        .delete(id(3), || UtcMillis(i64::MIN), policy)
        .unwrap();
    assert_eq!(journal.sweep_ids(|| UtcMillis(-1), policy).unwrap(), 0);
    assert_eq!(journal.sweep_ids(max, policy).unwrap(), 1);
    assert!(matches!(
        journal.status(id(1)).unwrap(),
        Some(Entry::Accepted(_))
    ));
    assert_eq!(journal.status(id(2)).unwrap(), Some(Entry::Revoked));
}

#[test]
fn accepted_retention_uses_the_original_larger_horizon_after_a_policy_reduction() {
    let db = FileDb::new();
    let mut journal = db.open();
    let wide = SchedulePolicy {
        future_horizon_ms: RETRY_WINDOW + 1_000,
        ..POLICY
    };
    assert!(matches!(
        journal
            .book(booking(1, 10), || UtcMillis(0), wide, 1)
            .unwrap(),
        BookOutcome::Accepted(_)
    ));
    journal.delete(id(1), || UtcMillis(0), wide).unwrap();
    drop(journal);

    let mut journal = db.open();
    let before = || UtcMillis(30 + wide.future_horizon_ms - 1);
    assert_eq!(journal.sweep_ids(before, POLICY).unwrap(), 0);
    assert!(matches!(
        journal.book(booking(1, 10), before, POLICY, 1).unwrap(),
        BookOutcome::Existing(_)
    ));
    let due = || UtcMillis(before().0 + 1);
    assert_eq!(journal.sweep_ids(due, POLICY).unwrap(), 1);
    assert_eq!(
        journal.book(booking(1, 10), due, POLICY, 1).unwrap(),
        BookOutcome::InvalidSchedule(ScheduleError::AdmissionExpired)
    );
}
