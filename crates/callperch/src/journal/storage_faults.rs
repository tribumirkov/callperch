use std::num::NonZeroU32;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use capture_core::Reason;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

use crate::{
    http::{Readiness, SchedulingPolicy, router},
    meeting_link::{MeetingLink, MeetingLinkCodec},
};

use super::*;

const B: &str = "290d07d6-0e61-4d74-b633-eefe57d3d8e3";
const TOKEN: &str = "synthetic-caller-token-for-fixtures-only";

async fn put(app: &Router, url: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::put(format!("/v1/captures/{B}"))
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "meeting_url": url,
                        "join_at": "1970-01-01T01:00:00Z",
                        "stop_at": "1970-01-01T01:20:00Z",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let body = to_bytes(body, 4096).await.unwrap();
    (parts.status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn sqlite_full_rolls_back_expiry_and_api_booking_before_retry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.sqlite");
    let setup = Connection::open(&path).unwrap();
    // A valid long link will need overflow pages even in an empty table leaf.
    setup
        .execute_batch("PRAGMA page_size = 512; VACUUM")
        .unwrap();
    drop(setup);

    let mut journal = Journal::open(&path).unwrap();
    let codec = MeetingLinkCodec::new(&[42; 32]).unwrap();
    let policy = SchedulePolicy::default();
    let a = CaptureId([1; 16]);
    let b = CaptureId(*Uuid::parse_str(B).unwrap().as_bytes());
    let first: MeetingLink = "https://meet.google.com/abc-defg-hij".parse().unwrap();
    let sealed = codec.seal(a, &first).unwrap();
    assert!(matches!(
        journal.book(
            Booking {
                id: a,
                provider: first.provider(),
                schedule: ScheduleRequest {
                    join_at: UtcMillis(60_000),
                    join_by: None,
                    stop_at: UtcMillis(1_200_000),
                },
                meeting_digest: codec.digest(a, &first),
                sealed_link: sealed.as_bytes(),
            },
            || UtcMillis(0),
            policy,
            1,
        ),
        Ok(BookOutcome::Accepted(_))
    ));
    let before = journal.status(a).unwrap();
    let counters = journal.operational_counters().unwrap();
    let pages: i64 = journal
        .db
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap();
    let freelist: i64 = journal
        .db
        .query_row("PRAGMA freelist_count", [], |row| row.get(0))
        .unwrap();
    assert_eq!(freelist, 0);
    let cap: i64 = journal
        .db
        .query_row(&format!("PRAGMA max_page_count = {pages}"), [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(cap, pages);

    let now = || UtcMillis(1_800_000);
    let url = format!(
        "https://teams.microsoft.com/meet/123456789?pwd={}",
        "x".repeat(3000)
    );
    let link: MeetingLink = url.parse().unwrap();
    let sealed = codec.seal(b, &link).unwrap();
    // Verify the exact SQLite result on the connection the router will use.
    assert!(matches!(
        journal.book(
            Booking {
                id: b,
                provider: link.provider(),
                schedule: ScheduleRequest {
                    join_at: UtcMillis(3_600_000),
                    join_by: None,
                    stop_at: UtcMillis(4_800_000),
                },
                meeting_digest: codec.digest(b, &link),
                sealed_link: sealed.as_bytes(),
            },
            now,
            policy,
            1,
        ),
        Err(JournalError::Sqlite(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == rusqlite::ErrorCode::DiskFull
    ));

    let app = |journal| {
        router(
            journal,
            MeetingLinkCodec::new(&[42; 32]).unwrap(),
            TOKEN,
            SchedulingPolicy {
                schedule: policy,
                pending_capacity: NonZeroU32::MIN,
                capacity_retry_after: NonZeroU32::MIN,
            },
            now,
            Readiness::default(),
        )
        .unwrap()
    };
    let capped = app(journal);
    assert_eq!(
        put(&capped, &url).await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"reason": "service_unavailable"})
        )
    );
    // Reopen the journal after dropping the capped connection, which clears
    // this connection-local limit. The earlier expiry and its counter must
    // have rolled back along with the failed booking.
    drop(capped);
    let recovered = Journal::open(&path).unwrap();
    assert_eq!(recovered.status(a).unwrap(), before);
    assert_eq!(recovered.status(b).unwrap(), None);
    assert_eq!(recovered.operational_counters().unwrap(), counters);
    assert!(recovered.active_capture().unwrap().is_none());

    let recovered = app(recovered);
    let (status, accepted) = put(&recovered, &url).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(put(&recovered, &url).await, (StatusCode::OK, accepted));
    drop(recovered);
    let journal = Journal::open(&path).unwrap();
    for (id, status, reason) in [
        (a, Status::Failed, Some(Reason::AdmissionWindowMissed)),
        (b, Status::Scheduled, None),
    ] {
        let Some(Entry::Accepted(metadata)) = journal.status(id).unwrap() else {
            panic!("missing capture");
        };
        assert_eq!(metadata.capture.status(), status);
        assert_eq!(metadata.capture.reason(), reason);
    }
}
