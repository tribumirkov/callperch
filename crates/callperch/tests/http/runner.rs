use std::{cell::RefCell, num::NonZeroU64, rc::Rc, time::Duration};

use callperch::{
    journal::{Entry, TranscriptRead, TurnWrite},
    runner::{
        EventStatus, Launch, LaunchStatus, Limits, Now, Observation, Poll, ReapStatus, RunKey,
        Runner, RunnerError, Supervisor, SupervisorError,
    },
};
use capture_core::{JoinFailure, Reason, RunId, Status};

use super::*;

struct Driver {
    db: PathBuf,
    physical: Option<RunKey>,
    launches: Vec<RunKey>,
    reaps: Vec<RunKey>,
    reap: Result<ReapStatus, SupervisorError>,
    cancel_on_launch: bool,
}

#[derive(Clone)]
struct Synthetic(Rc<RefCell<Driver>>);

impl Synthetic {
    fn new(fixture: &Fixture) -> Self {
        Self(Rc::new(RefCell::new(Driver {
            db: fixture.db.clone(),
            physical: None,
            launches: Vec::new(),
            reaps: Vec::new(),
            reap: Ok(ReapStatus::Pending),
            cancel_on_launch: false,
        })))
    }

    fn runner(&self, fixture: &Fixture) -> Runner<Self> {
        self.runner_with_codec(fixture, codec())
    }

    fn runner_with_codec(&self, fixture: &Fixture, codec: MeetingLinkCodec) -> Runner<Self> {
        Runner::new(
            fixture.journal(),
            codec,
            self.clone(),
            fixture.readiness.clone(),
            Limits {
                startup_cleanup_ms: NonZeroU64::new(50).unwrap(),
                launch_ms: NonZeroU64::new(100).unwrap(),
                audio_readiness_ms: NonZeroU64::new(100).unwrap(),
            },
        )
    }

    fn confirm_reaping(&self) {
        self.0.borrow_mut().reap = Ok(ReapStatus::Reaped);
    }
}

impl Supervisor for Synthetic {
    fn launch(&mut self, launch: Launch<'_>) -> Result<LaunchStatus, SupervisorError> {
        let mut driver = self.0.borrow_mut();
        assert!(driver.physical.is_none(), "second physical launch");
        assert!(launch.launch_by <= launch.admit_by);
        assert!(launch.admit_by < launch.stop_at);
        let mut journal = Journal::open(&driver.db).unwrap();
        let claimed = journal.active_capture().unwrap().unwrap();
        assert_eq!(claimed.id, launch.key.capture);
        assert_eq!(claimed.capture.slot_owner(), Some(launch.key.run));
        assert_eq!(
            launch.link.as_str(),
            if claimed.id == id(A) { MEET } else { TEAMS }
        );
        driver.physical = Some(launch.key);
        driver.launches.push(launch.key);
        if driver.cancel_on_launch {
            journal
                .delete(claimed.id, || UtcMillis(START), SchedulePolicy::default())
                .unwrap();
        }
        Ok(LaunchStatus::Requested)
    }

    fn reap(&mut self, key: RunKey, _: Duration) -> Result<ReapStatus, SupervisorError> {
        let mut driver = self.0.borrow_mut();
        if let Some(physical) = driver.physical {
            assert_eq!(physical, key);
        }
        driver.reaps.push(key);
        if matches!(driver.reap, Ok(ReapStatus::Reaped)) {
            driver.physical = None;
        }
        driver.reap
    }
}

fn id(value: &str) -> CaptureId {
    CaptureId(*Uuid::parse_str(value).unwrap().as_bytes())
}

fn at(elapsed: u64, utc: i64) -> Now {
    Now {
        utc: UtcMillis(utc),
        elapsed: Duration::from_millis(elapsed),
    }
}

async fn scheduled_app(fixture: &Fixture, second: bool) -> Router {
    let app = router(
        fixture.journal(),
        codec(),
        AUTH.strip_prefix("Bearer ").unwrap(),
        SchedulingPolicy {
            schedule: SchedulePolicy::default(),
            pending_capacity: NonZeroU32::new(1 + u32::from(second)).unwrap(),
            capacity_retry_after: NonZeroU32::new(15).unwrap(),
        },
        initial,
        fixture.readiness.clone(),
    )
    .unwrap();
    assert_eq!(
        capture(&app, "PUT", A, payload(MEET)).await.0,
        StatusCode::ACCEPTED
    );
    if second {
        assert_eq!(
            capture(
                &app,
                "PUT",
                B,
                json!({
                    "meeting_url": TEAMS,
                    "join_at": "1970-01-01T01:22:00Z",
                    "stop_at": "1970-01-01T01:32:00Z",
                })
            )
            .await
            .0,
            StatusCode::ACCEPTED
        );
    }
    app
}

fn start(runner: &mut Runner<Synthetic>) -> RunKey {
    assert_eq!(runner.poll(|| at(0, START - 1)).unwrap(), Poll::Idle);
    assert_eq!(runner.poll(|| at(0, START - 1)).unwrap(), Poll::Idle);
    let Poll::Active(key) = runner.poll(|| at(1, START)).unwrap() else {
        panic!("due run did not launch");
    };
    key
}

fn apply(runner: &mut Runner<Synthetic>, key: RunKey, elapsed: u64, event: Observation) {
    assert_eq!(
        runner
            .observe(key, at(elapsed, START + elapsed as i64), event)
            .unwrap(),
        EventStatus::Applied
    );
}

fn capture_audio(runner: &mut Runner<Synthetic>, key: RunKey) {
    apply(runner, key, 2, Observation::BrowserStarted);
    apply(runner, key, 3, Observation::Lobby);
    apply(runner, key, 4, Observation::Admitted);
    apply(runner, key, 5, Observation::AudioReady);
}

fn turn(turn_id: i64, start_ms: i64) -> Observation {
    Observation::Turn(TranscriptTurn {
        turn_id,
        start_ms,
        end_ms: start_ms + 15,
        text: "Repeated.".into(),
        speaker: None,
    })
}

fn finish() -> Observation {
    Observation::TranscriptFinished {
        coverage_gaps: false,
        empty_reason: EmptyTranscript::SilentCall,
    }
}

fn state(fixture: &Fixture, capture_id: &str) -> (Status, Option<Reason>) {
    let Some(Entry::Accepted(metadata)) = fixture.journal().status(id(capture_id)).unwrap() else {
        panic!("missing capture");
    };
    (metadata.capture.status(), metadata.capture.reason())
}

#[test]
fn synthetic_runner_publishes_immutable_http_result_before_reaping() {
    run(async {
        let fixture = Fixture::new();
        let app = scheduled_app(&fixture, false).await;
        let driver = Synthetic::new(&fixture);
        let mut runner = driver.runner(&fixture);
        let key = start(&mut runner);
        send(&app, "GET", "/readyz", &[], String::new())
            .await
            .json(StatusCode::OK, json!({"status": "ready"}));
        assert_eq!(
            runner
                .observe(
                    RunKey {
                        run: RunId(key.run.0 + 1),
                        ..key
                    },
                    at(999, START),
                    Observation::BrowserStarted
                )
                .unwrap(),
            EventStatus::Rejected
        );
        assert_eq!(
            runner
                .observe(key, at(1, START), Observation::AudioReady)
                .unwrap(),
            EventStatus::Rejected
        );
        capture_audio(&mut runner, key);
        for (elapsed, turn_id, start_ms, expected) in [
            (6, 1, 200, TurnWrite::Inserted),
            (7, 2, 100, TurnWrite::Inserted),
            (8, 2, 100, TurnWrite::Existing),
            (9, 2, 101, TurnWrite::Conflict),
        ] {
            assert_eq!(
                runner
                    .observe(key, at(elapsed, START + 10), turn(turn_id, start_ms))
                    .unwrap(),
                EventStatus::Turn(expected)
            );
        }
        assert_eq!(
            runner
                .observe(
                    key,
                    at(10, START),
                    Observation::End(CaptureEnd::MeetingEnded)
                )
                .unwrap(),
            EventStatus::Applied
        );
        apply(&mut runner, key, 11, finish());
        let mut journal = fixture.journal();
        let TranscriptRead::Available(snapshot) =
            journal.read_transcript(key.capture, initial).unwrap()
        else {
            panic!("missing published result");
        };
        assert_eq!(
            snapshot.times().capture_started_at,
            Some(UtcMillis(START + 5))
        );
        assert_eq!(
            snapshot.times().capture_ended_at,
            Some(UtcMillis(START + 5))
        );
        assert_eq!(
            snapshot
                .turns()
                .iter()
                .map(|turn| turn.turn_id)
                .collect::<Vec<_>>(),
            [2, 1]
        );
        assert_eq!(
            journal
                .active_capture()
                .unwrap()
                .unwrap()
                .capture
                .slot_owner(),
            Some(key.run)
        );
        let Reply(code, headers, body) = download(&app, TRANSCRIPT, &[AUTH]).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(body["status"], "completed");
        assert_eq!(
            runner.observe(key, at(12, START), turn(3, 300)).unwrap(),
            EventStatus::Rejected
        );
        driver.confirm_reaping();
        assert_eq!(runner.poll(|| at(13, START)).unwrap(), Poll::Idle);
        assert!(journal.active_capture().unwrap().is_none());
        download(&app, TRANSCRIPT, &[AUTH])
            .await
            .json(StatusCode::OK, body);
    });
}

#[test]
fn synthetic_runner_enforces_monotonic_admission_hard_stop_and_finalization() {
    run(async {
        for admitted in [false, true] {
            let fixture = Fixture::new();
            let app = scheduled_app(&fixture, false).await;
            let driver = Synthetic::new(&fixture);
            let mut runner = driver.runner(&fixture);
            let key = start(&mut runner);
            if admitted {
                capture_audio(&mut runner, key);
                assert_eq!(
                    runner.observe(key, at(6, START), turn(1, 100)).unwrap(),
                    EventStatus::Turn(TurnWrite::Inserted)
                );
                apply(
                    &mut runner,
                    key,
                    7,
                    Observation::Gap(CoverageGap {
                        start_ms: 115,
                        end_ms: 130,
                        reason: CoverageGapReason::AudioDropped,
                    }),
                );
                let stop = 1 + (4_800_000 - START) as u64;
                assert_eq!(
                    runner
                        .observe(
                            key,
                            at(stop + 10, START),
                            Observation::End(CaptureEnd::MeetingEnded)
                        )
                        .unwrap(),
                    EventStatus::Rejected
                );
                driver.confirm_reaping();
                assert_eq!(
                    runner.poll(|| at(stop + 11, START)).unwrap(),
                    Poll::Active(key)
                );
                assert_eq!(
                    runner
                        .observe(key, at(stop + 120_000, START), finish())
                        .unwrap(),
                    EventStatus::Rejected
                );
                assert_eq!(
                    state(&fixture, A),
                    (Status::Partial, Some(Reason::FinalizationTimeout))
                );
                let Reply(code, _, body) = download(&app, TRANSCRIPT, &[AUTH]).await;
                assert_eq!(code, StatusCode::OK);
                assert_eq!(body["coverage_gaps"][0]["start_ms"], 115);
                metrics(&app).await.json(
                    StatusCode::OK,
                    json!({"counters": {
                        "audio_dropped_ms": 15,
                        "browser_reaped": 1,
                        "coverage_gap.audio_dropped": 1,
                        "finalization_latency_ms": 119_990,
                        "finalization_latency_samples": 1,
                        "finalization_timed_out": 1,
                        "transcript_turns": 1,
                        "unattributed_turns": 1
                    }}),
                );
            } else {
                apply(&mut runner, key, 2, Observation::BrowserStarted);
                apply(&mut runner, key, 3, Observation::Lobby);
                assert_eq!(
                    runner
                        .observe(key, at(300_001, START), Observation::Admitted)
                        .unwrap(),
                    EventStatus::Rejected
                );
                assert_eq!(
                    state(&fixture, A),
                    (
                        Status::Failed,
                        Some(Reason::Join(JoinFailure::LobbyTimeout))
                    )
                );
                assert_eq!(
                    runner.poll(|| at(300_002, START)).unwrap(),
                    Poll::Reaping(key)
                );
                metrics(&app).await.json(
                    StatusCode::OK,
                    json!({"counters": {
                        "join_failure.lobby_timeout": 1
                    }}),
                );
            }
        }
    });
}

#[test]
fn synthetic_runner_fences_cancellation_during_launch() {
    run(async {
        let fixture = Fixture::new();
        let _app = scheduled_app(&fixture, true).await;
        let driver = Synthetic::new(&fixture);
        driver.0.borrow_mut().cancel_on_launch = true;
        let mut runner = driver.runner(&fixture);
        assert_eq!(runner.poll(|| at(0, START)).unwrap(), Poll::Idle);
        let Poll::Reaping(key) = runner.poll(|| at(1, START)).unwrap() else {
            panic!("launch did not see committed cancellation");
        };
        assert_eq!(
            runner
                .observe(key, at(2, 4_920_000), Observation::BrowserStarted)
                .unwrap(),
            EventStatus::Rejected
        );
        assert_eq!(
            runner.observe(key, at(3, 4_920_000), turn(1, 1)).unwrap(),
            EventStatus::Rejected
        );
        assert_eq!(
            runner.poll(|| at(4, 4_920_000)).unwrap(),
            Poll::Reaping(key)
        );
        assert_eq!(driver.0.borrow().launches, [key]);
        driver.confirm_reaping();
        assert_eq!(runner.poll(|| at(5, 4_920_000)).unwrap(), Poll::Idle);
        assert_eq!(
            state(&fixture, A),
            (Status::Cancelled, Some(Reason::Cancelled))
        );
        driver.0.borrow_mut().cancel_on_launch = false;
        let Poll::Active(second) = runner.poll(|| at(6, 4_920_000)).unwrap() else {
            panic!("slot did not reopen");
        };
        assert_eq!(second.capture, id(B));
        assert_ne!(second.run, key.run);
    });
}

#[test]
fn synthetic_startup_requires_exact_reaping_and_fences_cleanup_failures() {
    run(async {
        for failure in ["none", "supervisor", "timeout", "storage"] {
            let fixture = Fixture::new();
            let app = scheduled_app(&fixture, true).await;
            let driver = Synthetic::new(&fixture);
            let mut runner = driver.runner(&fixture);
            let key = start(&mut runner);
            capture_audio(&mut runner, key);
            assert_eq!(
                runner.observe(key, at(6, START), turn(1, 100)).unwrap(),
                EventStatus::Turn(TurnWrite::Inserted)
            );
            drop(runner);
            let mut restarted = driver.runner(&fixture);
            assert_eq!(
                restarted.poll(|| at(0, 4_920_000)).unwrap(),
                Poll::Recovering(key)
            );
            assert_eq!(
                restarted.observe(key, at(1, 4_920_000), finish()).unwrap(),
                EventStatus::Rejected
            );
            assert_eq!(
                send(&app, "GET", "/readyz", &[], String::new()).await.0,
                StatusCode::SERVICE_UNAVAILABLE
            );
            match failure {
                "none" => {
                    driver.confirm_reaping();
                    assert_eq!(restarted.poll(|| at(49, 4_920_000)).unwrap(), Poll::Idle);
                    assert_eq!(
                        state(&fixture, A),
                        (Status::Partial, Some(Reason::RestartInterrupted))
                    );
                    assert_eq!(download(&app, TRANSCRIPT, &[AUTH]).await.0, StatusCode::OK);
                    assert_eq!(driver.0.borrow().launches, [key]);
                    assert!(
                        matches!(restarted.poll(|| at(50, 4_920_000)).unwrap(), Poll::Active(second) if second.capture == id(B))
                    );
                    continue;
                }
                "supervisor" => {
                    driver.0.borrow_mut().reap = Err(SupervisorError);
                    assert!(matches!(
                        restarted.poll(|| at(49, 4_920_000)),
                        Err(RunnerError::Supervisor(_))
                    ));
                }
                "timeout" => {
                    assert!(
                        matches!(restarted.poll(|| at(50, 4_920_000)), Err(RunnerError::CleanupTimeout(run)) if run == key)
                    );
                }
                "storage" => {
                    let db = rusqlite::Connection::open(&fixture.db).unwrap();
                    db.execute_batch(
                        "CREATE TRIGGER fail_recovery BEFORE DELETE ON active_claim
                        BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END;",
                    )
                    .unwrap();
                    driver.confirm_reaping();
                    assert!(matches!(
                        restarted.poll(|| at(49, 4_920_000)),
                        Err(RunnerError::Journal(JournalError::Sqlite(_)))
                    ));
                }
                _ => unreachable!(),
            }
            assert!(matches!(
                restarted.poll(|| at(51, 4_920_000)),
                Err(RunnerError::Faulted)
            ));
            assert_eq!(
                fixture
                    .journal()
                    .active_capture()
                    .unwrap()
                    .unwrap()
                    .capture
                    .slot_owner(),
                Some(key.run)
            );
            assert_eq!(state(&fixture, B).0, Status::Scheduled);
            assert_eq!(driver.0.borrow().launches, [key]);
            assert!(driver.0.borrow().reaps.iter().all(|reaped| *reaped == key));
        }
    });
}

#[test]
fn synthetic_runner_rejects_an_unopenable_link_without_launching() {
    run(async {
        let fixture = Fixture::new();
        let _app = scheduled_app(&fixture, true).await;
        let driver = Synthetic::new(&fixture);
        let mut runner =
            driver.runner_with_codec(&fixture, MeetingLinkCodec::new(&[43; 32]).unwrap());
        assert_eq!(runner.poll(|| at(0, START)).unwrap(), Poll::Idle);
        let Poll::Reaping(key) = runner.poll(|| at(1, START)).unwrap() else {
            panic!("failed link did not enter teardown");
        };
        assert_eq!(
            state(&fixture, A),
            (
                Status::Failed,
                Some(Reason::Join(JoinFailure::BrowserLaunchFailed))
            )
        );
        assert!(
            fixture
                .journal()
                .claim_due(|| UtcMillis(4_920_000))
                .unwrap()
                .is_none()
        );
        assert!(driver.0.borrow().launches.is_empty());
        driver.confirm_reaping();
        assert_eq!(runner.poll(|| at(2, START)).unwrap(), Poll::Idle);
        assert_eq!(driver.0.borrow().reaps, [key, key]);
    });
}

#[test]
fn unsupported_backend_settings_fail_durable_jobs_before_launch() {
    run(async {
        for update in [
            "UPDATE captures SET stt_revision = 'retired-fixture'",
            "UPDATE captures SET stop_at = join_at + 3540001, max_meeting = 3540001,
                 reserved_until = join_at + 3540001 + finalization + teardown",
        ] {
            let fixture = Fixture::new();
            let _app = scheduled_app(&fixture, false).await;
            let db = rusqlite::Connection::open(&fixture.db).unwrap();
            let recorded: (String, String) = db
                .query_row("SELECT stt_model, stt_revision FROM captures", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .unwrap();
            assert_eq!(
                recorded,
                ("gpt-live-transcribe".into(), "openai-realtime-v1".into())
            );
            db.execute(update, []).unwrap();
            drop(db);

            let driver = Synthetic::new(&fixture);
            let mut runner = driver.runner(&fixture);
            assert_eq!(runner.poll(|| at(0, START)).unwrap(), Poll::Idle);
            assert!(matches!(
                runner.poll(|| at(1, START)).unwrap(),
                Poll::Reaping(_)
            ));
            assert!(driver.0.borrow().launches.is_empty());
            assert_eq!(
                state(&fixture, A),
                (
                    Status::Failed,
                    Some(Reason::Join(
                        JoinFailure::TranscriptionConfigurationUnavailable
                    ))
                )
            );
            driver.confirm_reaping();
            assert_eq!(runner.poll(|| at(2, START)).unwrap(), Poll::Idle);
        }
    });
}

#[test]
fn synthetic_runner_releases_reaped_finalization_on_publish_or_cancel() {
    run(async {
        for cancel in [false, true] {
            let fixture = Fixture::new();
            let app = scheduled_app(&fixture, true).await;
            let driver = Synthetic::new(&fixture);
            let mut runner = driver.runner(&fixture);
            let key = start(&mut runner);
            capture_audio(&mut runner, key);
            apply(
                &mut runner,
                key,
                6,
                Observation::End(CaptureEnd::MeetingEnded),
            );
            driver.confirm_reaping();
            assert_eq!(runner.poll(|| at(7, START)).unwrap(), Poll::Active(key));
            assert_eq!(
                runner.observe(key, at(8, START), turn(1, 100)).unwrap(),
                EventStatus::Turn(TurnWrite::Inserted)
            );
            if cancel {
                assert_eq!(
                    capture(&app, "DELETE", A, Value::Null).await.0,
                    StatusCode::NO_CONTENT
                );
                assert_eq!(
                    runner.observe(key, at(9, START), finish()).unwrap(),
                    EventStatus::Rejected
                );
                download(&app, TRANSCRIPT, &[AUTH])
                    .await
                    .reason(StatusCode::CONFLICT, "transcript_unavailable");
            } else {
                apply(&mut runner, key, 9, finish());
                assert_eq!(runner.poll(|| at(10, START)).unwrap(), Poll::Idle);
                assert_eq!(download(&app, TRANSCRIPT, &[AUTH]).await.0, StatusCode::OK);
            }
            assert!(matches!(
                runner.poll(|| at(11, 4_920_000)).unwrap(),
                Poll::Active(second) if second.capture == id(B)
            ));
        }
    });
}

#[test]
fn shutdown_preserves_committed_text_after_browser_was_already_reaped() {
    run(async {
        let fixture = Fixture::new();
        let app = scheduled_app(&fixture, true).await;
        let driver = Synthetic::new(&fixture);
        let mut runner = driver.runner(&fixture);
        let key = start(&mut runner);
        capture_audio(&mut runner, key);
        assert_eq!(
            runner.observe(key, at(6, START), turn(1, 100)).unwrap(),
            EventStatus::Turn(TurnWrite::Inserted)
        );
        apply(
            &mut runner,
            key,
            7,
            Observation::End(CaptureEnd::MeetingEnded),
        );
        driver.confirm_reaping();
        assert_eq!(runner.poll(|| at(8, START)).unwrap(), Poll::Active(key));

        // The original teardown deadline has passed while finalization is open.
        assert_eq!(
            runner
                .shutdown(at(40_000, START), Duration::from_secs(41))
                .unwrap(),
            Poll::Idle
        );
        assert_eq!(runner.poll(|| at(40_001, 4_920_000)).unwrap(), Poll::Idle);
        assert_eq!(
            state(&fixture, A),
            (Status::Partial, Some(Reason::RestartInterrupted))
        );
        assert_eq!(state(&fixture, B).0, Status::Scheduled);
        assert_eq!(driver.0.borrow().launches, [key]);
        assert_eq!(download(&app, TRANSCRIPT, &[AUTH]).await.0, StatusCode::OK);
        metrics(&app).await.json(
            StatusCode::OK,
            json!({"counters": {
                "browser_reaped": 1,
                "recovery_reaped": 1,
                "transcript_turns": 1,
                "unattributed_turns": 1
            }}),
        );
    });
}

async fn metrics(app: &Router) -> Reply {
    send(app, "GET", "/v1/metrics", &[AUTH], String::new()).await
}

#[test]
fn operational_metrics_and_lifecycle_records_are_private_and_replay_safe() {
    // Capture stderr from the normal entry points without modifying the service's log sink.
    const CHILD: &str = "CALLPERCH_OBSERVABILITY_FIXTURE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runner::operational_metrics_and_lifecycle_records_are_private_and_replay_safe",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let log = String::from_utf8(output.stderr).unwrap();
        let expected = [
            ("capture_claimed", ""),
            ("browser_started", ""),
            ("lobby_observed", ""),
            ("capture_admitted", ""),
            ("capture_audio_ready", ""),
            ("capture_ended", " reason=transcription_failed"),
            ("capture_finalized", " reason=transcription_failed"),
            ("browser_reaped", " reason=transcription_failed"),
        ]
        .map(|(event, reason)| format!("event={event} capture_id={A} run_id=1{reason}"));
        assert_eq!(log.lines().collect::<Vec<_>>(), expected);
        return;
    }

    run(async {
        let fixture = Fixture::new();
        let app = scheduled_app(&fixture, true).await;
        for auth in [&[][..], &["Bearer invalid"][..], &[AUTH, AUTH][..]] {
            let reply = send(&app, "GET", "/v1/metrics", auth, String::new()).await;
            assert_eq!(reply.1[header::CACHE_CONTROL], "no-store");
            reply.reason(StatusCode::UNAUTHORIZED, "unauthorized");
        }
        metrics(&app)
            .await
            .json(StatusCode::OK, json!({"counters": {}}));

        let driver = Synthetic::new(&fixture);
        let mut runner = driver.runner(&fixture);
        let key = start(&mut runner);
        capture_audio(&mut runner, key);
        let attributed = Observation::Turn(TranscriptTurn {
            turn_id: 2,
            start_ms: 20,
            end_ms: 30,
            text: "private transcript marker".into(),
            speaker: Some(Speaker {
                id: "private speaker identifier".into(),
                display_name: Some("private participant name".into()),
            }),
        });
        let stale = RunKey {
            run: RunId(key.run.0 + 1),
            ..key
        };
        for (elapsed, event, expected) in [
            (6, turn(1, 0), EventStatus::Turn(TurnWrite::Inserted)),
            (7, turn(1, 0), EventStatus::Turn(TurnWrite::Existing)),
            (8, turn(1, 1), EventStatus::Turn(TurnWrite::Conflict)),
            (9, attributed, EventStatus::Turn(TurnWrite::Inserted)),
        ] {
            assert_eq!(
                runner.observe(key, at(elapsed, START), event).unwrap(),
                expected
            );
        }
        let audio_gap = CoverageGap {
            start_ms: 30,
            end_ms: 60,
            reason: CoverageGapReason::AudioDropped,
        };
        apply(&mut runner, key, 10, Observation::Gap(audio_gap));
        apply(&mut runner, key, 11, Observation::Gap(audio_gap));
        let backend_gap = CoverageGap {
            start_ms: 60,
            end_ms: 80,
            reason: CoverageGapReason::TranscriptionFailed,
        };
        assert_eq!(
            runner
                .observe(stale, at(12, START), Observation::Gap(backend_gap))
                .unwrap(),
            EventStatus::Rejected
        );
        apply(&mut runner, key, 12, Observation::Gap(backend_gap));
        apply(
            &mut runner,
            key,
            13,
            Observation::End(CaptureEnd::Interrupted(
                capture_core::Interruption::TranscriptionFailed,
            )),
        );
        apply(&mut runner, key, 30, finish());
        assert_eq!(
            runner.observe(key, at(31, START), finish()).unwrap(),
            EventStatus::Rejected
        );
        assert_eq!(runner.poll(|| at(32, START)).unwrap(), Poll::Reaping(key));
        let mut expected = json!({"counters": {
            "audio_dropped_ms": 30,
            "backend_interrupted_runs": 1,
            "coverage_gap.audio_dropped": 1,
            "coverage_gap.transcription_failed": 1,
            "finalization_published": 1,
            "finalization_latency_ms": 17,
            "finalization_latency_samples": 1,
            "transcript_turns": 2,
            "unattributed_turns": 1
        }});
        let reply = metrics(&app).await;
        assert_eq!(reply.1[header::CACHE_CONTROL], "no-store");
        reply.json(StatusCode::OK, expected.clone());
        driver.confirm_reaping();
        assert_eq!(runner.poll(|| at(33, START)).unwrap(), Poll::Idle);
        assert_eq!(runner.poll(|| at(34, 5_220_000)).unwrap(), Poll::Idle);
        assert_eq!(runner.poll(|| at(35, 5_220_001)).unwrap(), Poll::Idle);
        assert_eq!(
            runner
                .observe(key, at(36, 5_220_001), Observation::Gap(audio_gap))
                .unwrap(),
            EventStatus::Rejected
        );
        expected["counters"]["browser_reaped"] = json!(1);
        expected["counters"]["admission_window_missed"] = json!(1);
        drop(runner);
        drop(app);
        let reopened = fixture.router(initial, SchedulePolicy::default());
        metrics(&reopened).await.json(StatusCode::OK, expected);
    });
}

#[test]
fn sqlite_contention_rejects_api_write_and_runner_claim_before_retry() {
    run(async {
        use rusqlite::{Connection, Error, ErrorCode, TransactionBehavior};

        let fixture = Fixture::new();
        let app = scheduled_app(&fixture, false).await;
        let driver = Synthetic::new(&fixture);
        let mut runner = driver.runner(&fixture);
        assert_eq!(runner.poll(|| at(0, START - 1)).unwrap(), Poll::Idle);
        let mut contender = Connection::open(&fixture.db).unwrap();
        let lock = contender
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();

        // Keep the competing writer alive through both finite busy timeouts.
        capture(&app, "DELETE", B, Value::Null)
            .await
            .reason(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable");
        assert!(matches!(
            runner.poll(|| at(1, START)),
            Err(RunnerError::Journal(JournalError::Sqlite(Error::SqliteFailure(error, _))))
                if error.code == ErrorCode::DatabaseBusy
        ));
        assert!(driver.0.borrow().launches.is_empty());
        lock.rollback().unwrap();
        drop(contender);
        send(&app, "GET", "/readyz", &[], String::new()).await.json(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "not_ready"}),
        );

        let journal = fixture.journal();
        assert_eq!(journal.status(id(B)).unwrap(), None);
        assert!(journal.active_capture().unwrap().is_none());
        assert_eq!(state(&fixture, A), (Status::Scheduled, None));
        drop(journal);

        assert_eq!(
            capture(&app, "DELETE", B, Value::Null).await.0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            fixture.journal().status(id(B)).unwrap(),
            Some(Entry::Revoked)
        );
        drop(runner);
        let mut restarted = driver.runner(&fixture);
        let key = start(&mut restarted);
        assert_eq!(key.capture, id(A));
        assert_eq!(restarted.poll(|| at(2, START)).unwrap(), Poll::Active(key));
        assert_eq!(driver.0.borrow().launches, [key]);
        driver.confirm_reaping();
        restarted
            .shutdown(at(3, START), Duration::from_millis(50))
            .unwrap();
        assert!(fixture.journal().active_capture().unwrap().is_none());
    });
}
