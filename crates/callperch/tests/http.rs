use std::{
    fs,
    num::NonZeroU32,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use callperch::{
    http::{Readiness, RouterError, SchedulingPolicy, router},
    journal::{CaptureId, Finalize, Journal, Speaker, TranscriptTurn},
    meeting_link::{MeetingLink, MeetingLinkCodec},
};
use capture_core::{
    CaptureEnd, EmptyTranscript, RunEvent,
    schedule::{SchedulePolicy, UtcMillis},
};
use serde_json::{Value, json};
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
