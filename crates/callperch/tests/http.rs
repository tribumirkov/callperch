use std::{
    fs,
    net::SocketAddr,
    num::NonZeroU32,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use callperch::{
    config::Config,
    http::{Readiness, RouterError, SchedulingPolicy, router, serve},
    journal::{
        CaptureId, CaptureObservation, CoverageGap, CoverageGapReason, Finalize, Journal,
        JournalError, Speaker, TranscriptTurn,
    },
    meeting_link::{MeetingLink, MeetingLinkCodec},
};
use capture_core::{
    CaptureEnd, EmptyTranscript, RunEvent,
    schedule::{SchedulePolicy, UtcMillis},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};
use tower::ServiceExt;
use uuid::Uuid;

const A: &str = "290d07d6-0e61-4d74-b633-eefe57d3d8e2";
const B: &str = "290d07d6-0e61-4d74-b633-eefe57d3d8e3";
const AUTH: &str = "Bearer synthetic-caller-token-for-fixtures-only";
const MEET: &str = "https://meet.google.com/abc-defg-hij";
const TEAMS: &str = "https://teams.microsoft.com/meet/123456789?pwd=synthetic";
const START: i64 = 3_600_123;

struct Fixture {
    db: PathBuf,
    readiness: Readiness,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "callperch-http-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self {
            db: dir.join("journal.sqlite"),
            readiness: Readiness::default(),
        }
    }

    fn router(&self, clock: fn() -> UtcMillis, schedule: SchedulePolicy) -> Router {
        self.router_with_credential(AUTH.strip_prefix("Bearer ").unwrap(), clock, schedule)
            .unwrap()
    }

    fn router_with_credential(
        &self,
        credential: &str,
        clock: fn() -> UtcMillis,
        schedule: SchedulePolicy,
    ) -> Result<Router, RouterError> {
        router(
            self.journal(),
            codec(),
            credential,
            SchedulingPolicy {
                schedule,
                pending_capacity: NonZeroU32::new(1).unwrap(),
                capacity_retry_after: NonZeroU32::new(15).unwrap(),
            },
            clock,
            self.readiness.clone(),
        )
    }

    fn journal(&self) -> Journal {
        Journal::open(&self.db).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(self.db.parent().unwrap()).unwrap();
    }
}

fn codec() -> MeetingLinkCodec {
    MeetingLinkCodec::new(&[42; 32]).unwrap()
}

fn run(test: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(test);
}

fn initial() -> UtcMillis {
    UtcMillis(0)
}

fn later() -> UtcMillis {
    UtcMillis(4_000_000)
}

fn payload(url: &str) -> Value {
    json!({
        "meeting_url": url,
        "join_at": "1970-01-01T02:00:00.123000000000+01:00",
        "stop_at": "1970-01-01T01:20:00Z",
    })
}

struct Reply(StatusCode, axum::http::HeaderMap, Value);

impl Reply {
    fn reason(self, code: StatusCode, reason: &str) {
        assert_eq!(self.0, code);
        assert_eq!(self.2, json!({"reason": reason}));
    }

    fn json(self, code: StatusCode, body: Value) {
        assert_eq!(self.0, code);
        assert_eq!(self.2, body);
    }
}

async fn send(app: &Router, method: &str, path: &str, auth: &[&str], body: String) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    for token in auth {
        request = request.header(header::AUTHORIZATION, *token);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 4096).await.unwrap();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        assert_eq!(parts.headers[header::CONTENT_TYPE], "application/json");
        serde_json::from_slice(&bytes).unwrap()
    };
    Reply(parts.status, parts.headers, json)
}

async fn capture(app: &Router, method: &str, id: &str, body: Value) -> Reply {
    send(
        app,
        method,
        &format!("/v1/captures/{id}"),
        &[AUTH],
        body.to_string(),
    )
    .await
}

fn scheduled(id: &str, provider: Value) -> Value {
    json!({
        "capture_id": id,
        "provider": provider,
        "status": "scheduled",
        "result_status": "pending",
        "browser_state": "not_started",
        "join_at": "1970-01-01T01:00:00.123Z",
        "join_by": "1970-01-01T01:05:00.123Z",
        "stop_at": "1970-01-01T01:20:00Z",
    })
}

#[test]
fn authentication_precedes_validation_and_metadata_reads() {
    run(async {
        let fixture = Fixture::new();
        assert!(matches!(
            fixture.router_with_credential("short", initial, SchedulePolicy::default()),
            Err(RouterError::InvalidCredential)
        ));
        let app = fixture.router(initial, SchedulePolicy::default());
        let reply = send(&app, "PUT", "/v1/captures/%FF", &[], "x".repeat(33_000)).await;
        assert_eq!(reply.1[header::WWW_AUTHENTICATE], "Bearer");
        reply.reason(StatusCode::UNAUTHORIZED, "unauthorized");
        for (method, authorization) in [
            ("GET", vec!["Bearer wrong"]),
            ("DELETE", vec![AUTH, AUTH]),
            ("PUT", vec!["Basic synthetic-caller"]),
        ] {
            let path = format!("/v1/captures/{A}");
            send(&app, method, &path, &authorization, "{".into())
                .await
                .reason(StatusCode::UNAUTHORIZED, "unauthorized");
        }
        capture(&app, "GET", "%FF", Value::Null)
            .await
            .reason(StatusCode::BAD_REQUEST, "invalid_capture_id");
        capture(&app, "GET", A, Value::Null)
            .await
            .reason(StatusCode::NOT_FOUND, "capture_not_found");
    });
}

#[test]
fn invalid_requests_are_bounded_and_return_safe_reasons() {
    run(async {
        let fixture = Fixture::new();
        let app = fixture.router(initial, SchedulePolicy::default());
        let path = format!("/v1/captures/{A}");
        for body in ["{".into(), json!({"meeting_url": 1}).to_string()] {
            send(&app, "PUT", &path, &[AUTH], body)
                .await
                .reason(StatusCode::BAD_REQUEST, "invalid_request");
        }
        send(&app, "PUT", &path, &[AUTH], " ".repeat(33_000))
            .await
            .reason(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large");
        capture(&app, "PUT", A, payload("https://example.invalid/synthetic"))
            .await
            .reason(StatusCode::BAD_REQUEST, "unsupported_meeting_url");
        for invalid in [
            "1970-01-01T01:00:00",
            "1970-01-01T01:00:00.1234Z",
            "1970-01-01T01:00:00.1230000000001Z",
            "1968-12-31T23:59:60Z",
            "9999-12-31T23:59:59-01:00",
        ] {
            let mut input = payload(MEET);
            input["join_at"] = json!(invalid);
            capture(&app, "PUT", A, input)
                .await
                .reason(StatusCode::BAD_REQUEST, "invalid_timestamp");
        }
        let mut input = payload(MEET);
        input["join_by"] = input["join_at"].clone();
        capture(&app, "PUT", A, input)
            .await
            .reason(StatusCode::BAD_REQUEST, "invalid_schedule_order");
        let late = fixture.router(later, SchedulePolicy::default());
        capture(&late, "PUT", A, payload(MEET))
            .await
            .reason(StatusCode::BAD_REQUEST, "admission_window_missed");
    });
}

#[test]
fn booking_retry_conflicts_capacity_and_queued_cancellation() {
    run(async {
        let fixture = Fixture::new();
        let app = fixture.router(initial, SchedulePolicy::default());
        let expected = scheduled(A, json!("google_meet"));
        capture(&app, "PUT", A, payload(MEET))
            .await
            .json(StatusCode::ACCEPTED, expected.clone());
        capture(&app, "GET", A, Value::Null)
            .await
            .json(StatusCode::OK, expected.clone());
        capture(&app, "PUT", A, payload(TEAMS))
            .await
            .reason(StatusCode::CONFLICT, "capture_conflict");
        capture(&app, "PUT", B, payload(MEET))
            .await
            .reason(StatusCode::CONFLICT, "schedule_conflict");
        let mut second = payload(TEAMS);
        second["join_at"] = json!("1970-01-01T02:00:00Z");
        second["stop_at"] = json!("1970-01-01T02:20:00Z");
        let full = capture(&app, "PUT", B, second.clone()).await;
        assert_eq!(full.1[header::RETRY_AFTER], "15");
        full.reason(StatusCode::TOO_MANY_REQUESTS, "capacity_exhausted");

        let mut retry = payload("HTTPS://MEET.GOOGLE.COM:443/abc-defg-hij");
        retry["join_at"] = json!("1970-01-01T01:00:00.123Z");
        retry["join_by"] = json!("1970-01-01T01:05:00.123Z");
        capture(&app, "PUT", A, retry.clone())
            .await
            .json(StatusCode::OK, expected.clone());
        for _ in 0..2 {
            capture(&app, "DELETE", A, Value::Null)
                .await
                .json(StatusCode::NO_CONTENT, Value::Null);
        }
        assert_eq!(
            capture(&app, "PUT", B, second).await.0,
            StatusCode::ACCEPTED
        );
        drop(app);
        let late = fixture.router(
            later,
            SchedulePolicy {
                default_admission_ms: 60_000,
                ..SchedulePolicy::default()
            },
        );
        let mut cancelled = expected;
        cancelled["status"] = json!("cancelled");
        cancelled["result_status"] = json!("none");
        cancelled["reason"] = json!("cancelled");
        for input in [retry, payload(MEET)] {
            capture(&late, "PUT", A, input)
                .await
                .json(StatusCode::OK, cancelled.clone());
        }
        capture(&late, "GET", A, Value::Null)
            .await
            .json(StatusCode::OK, cancelled);
    });
}

#[test]
fn probes_revocation_and_active_cancellation() {
    run(async {
        let fixture = Fixture::new();
        let app = fixture.router(initial, SchedulePolicy::default());
        send(&app, "GET", "/healthz", &[], String::new())
            .await
            .json(StatusCode::OK, json!({"status":"ok"}));
        send(&app, "GET", "/readyz", &[], String::new()).await.json(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status":"not_ready"}),
        );

        capture(&app, "DELETE", B, Value::Null)
            .await
            .json(StatusCode::NO_CONTENT, Value::Null);
        capture(&app, "PUT", B, payload(TEAMS))
            .await
            .reason(StatusCode::CONFLICT, "capture_revoked");
        capture(&app, "GET", B, Value::Null).await.json(
            StatusCode::OK,
            json!({
                "capture_id": B,
                "provider": null,
                "status": "revoked",
                "result_status": "none",
                "browser_state": "not_started",
                "reason": "capture_revoked",
            }),
        );

        let mut expected = scheduled(A, json!("microsoft_teams"));
        capture(&app, "PUT", A, payload(TEAMS))
            .await
            .json(StatusCode::ACCEPTED, expected.clone());
        let mut journal = fixture.journal();
        let claim = journal.claim_due(|| UtcMillis(START)).unwrap().unwrap();
        journal
            .observe(claim.metadata.id, claim.run_id, RunEvent::BrowserStarted)
            .unwrap();
        fixture.readiness.set_ready(true);
        send(&app, "GET", "/readyz", &[], String::new())
            .await
            .json(StatusCode::OK, json!({"status":"ready"}));
        capture(&app, "DELETE", A, Value::Null)
            .await
            .json(StatusCode::ACCEPTED, Value::Null);
        expected["status"] = json!("cancelling");
        expected["result_status"] = json!("none");
        expected["browser_state"] = json!("stopping");
        expected["reason"] = json!("cancelled");
        capture(&app, "GET", A, Value::Null)
            .await
            .json(StatusCode::OK, expected);
        fixture.readiness.set_ready(false);
        send(&app, "GET", "/readyz", &[], String::new()).await.json(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status":"not_ready"}),
        );
    });
}

#[test]
fn historical_schedules_keep_unknown_provider_and_retry_identity() {
    run(async {
        for version in 1..=3 {
            let fixture = Fixture::new();
            let id = CaptureId(*Uuid::try_parse(A).unwrap().as_bytes());
            let link: MeetingLink = TEAMS.parse().unwrap();
            let legacy = rusqlite::Connection::open(&fixture.db).unwrap();
            legacy
                .execute_batch(include_str!("../src/journal/v1.sql"))
                .unwrap();
            legacy
                .execute(
                    "INSERT INTO captures VALUES (?1, 'queued', ?2, ?2+300000, 4800000, 4920000,
                 300000, 600000, 604800000, 2700000, 120000, 30000, ?3, ?4)",
                    rusqlite::params![
                        id.0,
                        START,
                        codec().digest(id, &link),
                        codec().seal(id, &link).unwrap().as_bytes()
                    ],
                )
                .unwrap();
            if version >= 2 {
                legacy
                    .execute_batch(include_str!("../src/journal/v2.sql"))
                    .unwrap();
            }
            if version >= 3 {
                legacy
                    .execute_batch(include_str!("../src/journal/v3.sql"))
                    .unwrap();
            }
            drop(legacy);

            let app = fixture.router(initial, SchedulePolicy::default());
            let mut expected = scheduled(A, Value::Null);
            capture(&app, "GET", A, Value::Null)
                .await
                .json(StatusCode::OK, expected.clone());
            capture(&app, "PUT", A, payload(TEAMS))
                .await
                .json(StatusCode::OK, expected.clone());
            capture(&app, "PUT", A, payload(MEET))
                .await
                .reason(StatusCode::CONFLICT, "capture_conflict");
            capture(&app, "DELETE", A, Value::Null)
                .await
                .json(StatusCode::NO_CONTENT, Value::Null);
            drop(app);

            let app = fixture.router(later, SchedulePolicy::default());
            expected["status"] = json!("cancelled");
            expected["result_status"] = json!("none");
            expected["reason"] = json!("cancelled");
            capture(&app, "PUT", A, payload(TEAMS))
                .await
                .json(StatusCode::OK, expected);
        }
    });
}

#[test]
fn status_samples_transcript_expiry_without_exposing_payload() {
    run(async {
        let fixture = Fixture::new();
        let app = fixture.router(initial, SchedulePolicy::default());
        let mut expected = scheduled(A, json!("microsoft_teams"));
        capture(&app, "PUT", A, payload(TEAMS))
            .await
            .json(StatusCode::ACCEPTED, expected.clone());
        let mut journal = fixture.journal();
        let claim = journal.claim_due(|| UtcMillis(START)).unwrap().unwrap();
        let (id, run) = (claim.metadata.id, claim.run_id);
        for event in [
            RunEvent::BrowserStarted,
            RunEvent::Admitted,
            RunEvent::AudioReady,
        ] {
            journal.observe(id, run, event).unwrap();
        }
        journal
            .write_turn(
                id,
                run,
                &TranscriptTurn {
                    turn_id: 1,
                    start_ms: 0,
                    end_ms: 100,
                    text: "Synthetic transcript".into(),
                    speaker: Some(Speaker {
                        id: "synthetic-participant".into(),
                        display_name: Some("Synthetic Name".into()),
                    }),
                },
            )
            .unwrap();
        journal
            .observe(id, run, RunEvent::CaptureEnded(CaptureEnd::MeetingEnded))
            .unwrap();
        journal
            .finalize(
                id,
                run,
                Finalize::Publish {
                    coverage_gaps: false,
                    empty_reason: EmptyTranscript::SilentCall,
                },
                || UtcMillis(START + 100),
            )
            .unwrap();
        journal.observe(id, run, RunEvent::BrowserReaped).unwrap();
        expected["status"] = json!("completed");
        expected["browser_state"] = json!("stopped");
        expected["result_status"] = json!("available");
        capture(&app, "GET", A, Value::Null)
            .await
            .json(StatusCode::OK, expected.clone());
        let expired = fixture.router(
            || UtcMillis(START + 100 + 86_400_000),
            SchedulePolicy::default(),
        );
        expected["result_status"] = json!("expired");
        capture(&expired, "GET", A, Value::Null)
            .await
            .json(StatusCode::OK, expected);
    });
}

#[test]
fn journal_failure_is_safe_and_readiness_fails_closed() {
    run(async {
        let fixture = Fixture::new();
        let app = fixture.router(initial, SchedulePolicy::default());
        fixture.readiness.set_ready(true);
        // Simulate an unusable journal behind the existing router.
        rusqlite::Connection::open(&fixture.db)
            .unwrap()
            .execute_batch("ALTER TABLE captures RENAME TO synthetic_internal_table")
            .unwrap();
        let path = format!("/v1/captures/{A}");
        send(&app, "GET", &path, &[], String::new())
            .await
            .reason(StatusCode::UNAUTHORIZED, "unauthorized");
        capture(&app, "GET", A, Value::Null)
            .await
            .reason(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable");
        send(&app, "GET", "/readyz", &[], String::new()).await.json(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status":"not_ready"}),
        );
        send(&app, "GET", "/healthz", &[], String::new())
            .await
            .json(StatusCode::OK, json!({"status":"ok"}));
    });
}

const TRANSCRIPT: &str = "/v1/captures/290d07d6-0e61-4d74-b633-eefe57d3d8e2/transcript";
const PUBLISHED: i64 = 3_601_300;

async fn download(app: &Router, path: &str, auth: &[&str]) -> Reply {
    let reply = send(app, "GET", path, auth, String::new()).await;
    assert_eq!(reply.1[header::CACHE_CONTROL], "no-store");
    reply
}

async fn begin_capture(app: &Router, journal: &mut Journal) -> (CaptureId, capture_core::RunId) {
    assert_eq!(
        capture(app, "PUT", A, payload(MEET)).await.0,
        StatusCode::ACCEPTED
    );
    let claim = journal.claim_due(|| UtcMillis(START)).unwrap().unwrap();
    let (id, run) = (claim.metadata.id, claim.run_id);
    for event in [RunEvent::BrowserStarted, RunEvent::Admitted] {
        journal.observe(id, run, event).unwrap();
    }
    (id, run)
}

const PUBLICATION: Finalize = Finalize::Publish {
    coverage_gaps: false,
    empty_reason: EmptyTranscript::SilentCall,
};

#[test]
fn transcript_download_matches_v1_fixture_and_enforces_exact_expiry() {
    run(async {
        let f = Fixture::new();
        let app = f.router(initial, SchedulePolicy::default());
        let mut journal = f.journal();

        download(&app, TRANSCRIPT, &[])
            .await
            .reason(StatusCode::UNAUTHORIZED, "unauthorized");
        download(&app, TRANSCRIPT, &[AUTH, AUTH])
            .await
            .reason(StatusCode::UNAUTHORIZED, "unauthorized");
        download(&app, TRANSCRIPT, &[AUTH])
            .await
            .reason(StatusCode::NOT_FOUND, "capture_not_found");
        let (id, run) = begin_capture(&app, &mut journal).await;
        journal
            .observe_capture(
                id,
                run,
                CaptureObservation::AudioReady(UtcMillis(3_600_200)),
            )
            .unwrap();
        for (turn_id, start_ms, end_ms, speaker, text) in [
            (
                0,
                500,
                900,
                Some(Speaker {
                    id: "p2".into(),
                    display_name: Some("Synthetic Name".into()),
                }),
                "Next.",
            ),
            (
                2,
                50,
                150,
                Some(Speaker {
                    id: "p1".into(),
                    display_name: None,
                }),
                "  Repeated.\n",
            ),
            (3, 10, 100, None, "  Repeated.\n"),
        ] {
            journal
                .write_turn(
                    id,
                    run,
                    &TranscriptTurn {
                        turn_id,
                        start_ms,
                        end_ms,
                        speaker,
                        text: text.into(),
                    },
                )
                .unwrap();
        }
        let gap = CoverageGap {
            start_ms: 400,
            end_ms: 450,
            reason: CoverageGapReason::AudioDropped,
        };
        assert!(matches!(
            journal.write_coverage_gap(id, run, CoverageGap { end_ms: 400, ..gap }),
            Err(JournalError::InvalidCoverageGap)
        ));
        journal.write_coverage_gap(id, run, gap).unwrap();
        journal.write_coverage_gap(id, run, gap).unwrap();
        download(&app, TRANSCRIPT, &[AUTH])
            .await
            .reason(StatusCode::CONFLICT, "transcript_pending");

        let end = CaptureEnd::MeetingEnded;
        assert!(matches!(
            journal.observe_capture(
                id,
                run,
                CaptureObservation::CaptureEnded {
                    end,
                    at: UtcMillis(3_600_199)
                }
            ),
            Err(JournalError::InvalidCaptureTime)
        ));
        journal
            .observe_capture(
                id,
                run,
                CaptureObservation::CaptureEnded {
                    end,
                    at: UtcMillis(3_601_200),
                },
            )
            .unwrap();
        assert!(matches!(
            journal.finalize(id, run, PUBLICATION, || UtcMillis(3_601_199)),
            Err(JournalError::InvalidCaptureTime)
        ));
        journal
            .finalize(id, run, PUBLICATION, || UtcMillis(PUBLISHED))
            .unwrap();
        assert!(journal.write_coverage_gap(id, run, gap).is_err());
        let expected =
            serde_json::from_str::<Value>(include_str!("fixtures/v1/transcript-partial.json"))
                .unwrap();
        download(&app, TRANSCRIPT, &[AUTH])
            .await
            .json(StatusCode::OK, expected.clone());
        journal
            .recover_reaped(id, run, || UtcMillis(PUBLISHED + 1_000))
            .unwrap();
        drop(journal);
        let before_expiry = f.router(
            || UtcMillis(PUBLISHED + 86_400_000 - 1),
            SchedulePolicy::default(),
        );
        download(&before_expiry, TRANSCRIPT, &[AUTH])
            .await
            .json(StatusCode::OK, expected);
        let expired = f.router(
            || UtcMillis(PUBLISHED + 86_400_000),
            SchedulePolicy::default(),
        );
        download(&expired, TRANSCRIPT, &[AUTH])
            .await
            .reason(StatusCode::GONE, "transcript_expired");
        assert_payload_removed(&f);
    });
}

fn assert_payload_removed(f: &Fixture) {
    let db = rusqlite::Connection::open(&f.db).unwrap();
    for sql in [
        "SELECT count(*) FROM transcript_turns",
        "SELECT count(*) FROM transcript_gaps",
    ] {
        assert_eq!(
            db.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap(),
            0
        );
    }
}

#[test]
fn transcript_recovery_and_delete_fence_the_payload() {
    run(async {
        for cancel_before_publication in [false, true] {
            let f = Fixture::new();
            let app = f.router(initial, SchedulePolicy::default());
            let mut journal = f.journal();
            let (id, run) = begin_capture(&app, &mut journal).await;
            journal
                .observe_capture(
                    id,
                    run,
                    CaptureObservation::AudioReady(UtcMillis(3_600_200)),
                )
                .unwrap();
            journal
                .write_turn(
                    id,
                    run,
                    &TranscriptTurn {
                        turn_id: 0,
                        start_ms: 10,
                        end_ms: 20,
                        text: "Recovered.".into(),
                        speaker: None,
                    },
                )
                .unwrap();
            let gap = CoverageGap {
                start_ms: 20,
                end_ms: 30,
                reason: CoverageGapReason::TranscriptionFailed,
            };
            journal.write_coverage_gap(id, run, gap).unwrap();
            drop(journal);
            if cancel_before_publication {
                assert_eq!(
                    capture(&app, "DELETE", A, Value::Null).await.0,
                    StatusCode::ACCEPTED
                );
            }
            let mut journal = f.journal();
            journal
                .recover_reaped(id, run, || UtcMillis(PUBLISHED))
                .unwrap();
            assert!(journal.write_coverage_gap(id, run, gap).is_err());
            if cancel_before_publication {
                download(&app, TRANSCRIPT, &[AUTH])
                    .await
                    .reason(StatusCode::CONFLICT, "transcript_unavailable");
            } else {
                let expected =
                    serde_json::from_str(include_str!("fixtures/v1/transcript-recovered.json"))
                        .unwrap();
                download(&app, TRANSCRIPT, &[AUTH])
                    .await
                    .json(StatusCode::OK, expected);
                assert_eq!(
                    capture(&app, "DELETE", A, Value::Null).await.0,
                    StatusCode::NO_CONTENT
                );
                download(&app, TRANSCRIPT, &[AUTH])
                    .await
                    .reason(StatusCode::GONE, "transcript_erased");
            }
            assert_payload_removed(&f);
            assert_eq!(
                capture(&app, "DELETE", B, Value::Null).await.0,
                StatusCode::NO_CONTENT
            );
            download(&app, &format!("/v1/captures/{B}/transcript"), &[AUTH])
                .await
                .reason(StatusCode::GONE, "capture_revoked");
        }
    });
}

#[test]
fn v4_transcript_migrates_with_original_expiry_and_missing_observations() {
    run(async {
        let f = Fixture::new();
        let app = f.router(initial, SchedulePolicy::default());
        let mut journal = f.journal();
        let (id, run) = begin_capture(&app, &mut journal).await;
        journal.observe(id, run, RunEvent::AudioReady).unwrap();
        journal
            .write_turn(
                id,
                run,
                &TranscriptTurn {
                    turn_id: 0,
                    start_ms: 10,
                    end_ms: 20,
                    text: "Legacy.".into(),
                    speaker: None,
                },
            )
            .unwrap();
        journal
            .observe(id, run, RunEvent::CaptureEnded(CaptureEnd::MeetingEnded))
            .unwrap();
        journal
            .finalize(id, run, PUBLICATION, || UtcMillis(PUBLISHED))
            .unwrap();
        drop(journal);
        drop(app);
        // Keep the checkpoint, payload and lease in their v4 layout.
        let db = rusqlite::Connection::open(&f.db).unwrap();
        db.execute_batch(
            "DROP INDEX captures_retire_accepted;
             DROP INDEX captures_retire_revoked;
             DROP INDEX captures_unknown_revoke;
             DROP INDEX captures_accepted_ids;
             ALTER TABLE captures DROP COLUMN accepted_retire_at;
             ALTER TABLE captures DROP COLUMN revoke_retire_at;
             ALTER TABLE captures DROP COLUMN revoked_at;
             ALTER TABLE captures DROP COLUMN stt_revision;
             ALTER TABLE captures DROP COLUMN stt_model;
             DROP TABLE operational_counters;
             DROP TABLE transcript_gaps;
             ALTER TABLE captures DROP COLUMN transcript_finalized_at;
             ALTER TABLE captures DROP COLUMN capture_ended_at;
             ALTER TABLE captures DROP COLUMN capture_started_at;
             PRAGMA user_version = 4;",
        )
        .unwrap();
        drop(db);
        let app = f.router(initial, SchedulePolicy::default());
        let expected =
            serde_json::from_str(include_str!("fixtures/v1/transcript-v4.json")).unwrap();
        download(&app, TRANSCRIPT, &[AUTH])
            .await
            .json(StatusCode::OK, expected);
    });
}

#[path = "http/retention.rs"]
mod retention;

#[path = "http/runner.rs"]
mod runner;

#[path = "http/runtime.rs"]
mod runtime;

async fn socket_request(addr: SocketAddr, request: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let response = String::from_utf8(response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
    (
        status,
        if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(body).unwrap()
        },
    )
}

#[test]
fn configured_listener_serves_readiness_and_authenticated_scheduling() {
    let fixture = Fixture::new();
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            timeout(Duration::from_secs(10), async {
                let config = Config::from_getter(|name| match name {
                    "CALLPERCH_API_TOKEN" => Some(AUTH.strip_prefix("Bearer ").unwrap().into()),
                    "CALLPERCH_JOURNAL_KEY" => Some("2a".repeat(32).into()),
                    "CALLPERCH_DB_PATH" => Some(fixture.db.as_os_str().to_owned()),
                    "CALLPERCH_BIND" => Some("127.0.0.1:0".into()),
                    _ => None,
                })
                .unwrap();
                let listener = TcpListener::bind(config.bind_addr()).await.unwrap();
                let addr = listener.local_addr().unwrap();
                let journal = config.open_journal().unwrap();
                let app = config.into_router(journal, initial, fixture.readiness.clone());
                let (shutdown, signal) = oneshot::channel();
                let server = tokio::spawn(serve(listener, app, async {
                    let _ = signal.await;
                }));

                let ready = "GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
                assert_eq!(
                    socket_request(addr, ready).await,
                    (503, json!({"status": "not_ready"}))
                );
                fixture.readiness.set_ready(true);
                assert_eq!(socket_request(addr, ready).await, (200, json!({"status": "ready"})));

                let body = payload(MEET).to_string();
                let request = |auth: &str| format!(
                    "PUT /v1/captures/{A} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                assert_eq!(socket_request(addr, &request("")).await, (401, json!({"reason": "unauthorized"})));
                assert_eq!(
                    socket_request(addr, &request(&format!("Authorization: {AUTH}\r\n"))).await,
                    (202, scheduled(A, json!("google_meet")))
                );

                shutdown.send(()).unwrap();
                server.await.unwrap().unwrap();
                assert!(TcpStream::connect(addr).await.is_err());
                assert!(fixture.journal().status(CaptureId(*Uuid::parse_str(A).unwrap().as_bytes())).unwrap().is_some());
            })
            .await
            .expect("loopback server and graceful shutdown timed out");
        });
}
