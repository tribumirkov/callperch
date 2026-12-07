use super::*;

const RETRY_MS: i64 = 30 * 24 * 60 * 60 * 1_000;
const STOP: i64 = 4_800_000;

fn before_retirement() -> UtcMillis {
    UtcMillis(STOP + RETRY_MS - 1)
}

fn retirement() -> UtcMillis {
    UtcMillis(STOP + RETRY_MS)
}

#[test]
fn accepted_retry_keeps_original_equivalence_until_retirement() {
    run(async {
        let f = Fixture::new();
        let original = SchedulePolicy::default();
        let app = f.router(initial, original);
        assert_eq!(
            capture(&app, "PUT", A, payload(MEET)).await.0,
            StatusCode::ACCEPTED
        );
        drop(app);

        let changed = SchedulePolicy {
            default_admission_ms: 2_000_000,
            max_admission_ms: 2_000_000,
            ..original
        };
        let mut sweeper = f.journal();
        assert_eq!(sweeper.mark_missed(before_retirement()).unwrap(), 1);
        assert_eq!(sweeper.sweep_ids(before_retirement, changed).unwrap(), 0);
        let app = f.router(before_retirement, changed);
        let mut explicit = payload(MEET);
        explicit["join_by"] = json!("1970-01-01T01:05:00.123Z");
        for input in [explicit.clone(), payload(MEET)] {
            let retry = capture(&app, "PUT", A, input).await;
            assert_eq!(retry.0, StatusCode::OK);
            assert_eq!(retry.2["join_by"], explicit["join_by"]);
        }
        let mut different = payload(MEET);
        different["join_by"] = json!("1970-01-01T01:19:59.999Z");
        capture(&app, "PUT", A, different)
            .await
            .reason(StatusCode::CONFLICT, "capture_conflict");
        drop(app);

        assert_eq!(sweeper.sweep_ids(retirement, changed).unwrap(), 1);
        let app = f.router(retirement, changed);
        capture(&app, "GET", A, Value::Null)
            .await
            .reason(StatusCode::NOT_FOUND, "capture_not_found");
        for input in [explicit, payload(MEET)] {
            capture(&app, "PUT", A, input)
                .await
                .reason(StatusCode::BAD_REQUEST, "admission_window_missed");
        }
        assert!(sweeper.claim_due(retirement).unwrap().is_none());
    });
}

#[test]
fn concurrent_put_and_delete_commit_a_single_cancellation() {
    run(async {
        let f = Fixture::new();
        let policy = SchedulePolicy::default();
        let put_app = f.router(initial, policy);
        let delete_app = f.router(initial, policy);
        let (put, delete) = tokio::join!(
            capture(&put_app, "PUT", A, payload(MEET)),
            capture(&delete_app, "DELETE", A, Value::Null),
        );
        assert_eq!(delete.0, StatusCode::NO_CONTENT);
        let retry = capture(&put_app, "PUT", A, payload(MEET)).await;
        match put.0 {
            StatusCode::ACCEPTED => {
                assert_eq!(retry.0, StatusCode::OK);
                assert_eq!(retry.2["status"], "cancelled");
            }
            StatusCode::CONFLICT => {
                put.reason(StatusCode::CONFLICT, "capture_revoked");
                retry.reason(StatusCode::CONFLICT, "capture_revoked");
            }
            other => panic!("unexpected PUT result {other}"),
        }
        assert!(
            f.journal()
                .claim_due(|| UtcMillis(START))
                .unwrap()
                .is_none()
        );
    });
}

#[test]
fn retention_capacity_preserves_known_ids_and_cancellation() {
    run(async {
        let f = Fixture::new();
        let policy = SchedulePolicy::default();
        let app = f.router(initial, policy);
        assert_eq!(
            capture(&app, "PUT", A, payload(MEET)).await.0,
            StatusCode::ACCEPTED
        );
        assert_eq!(
            capture(&app, "DELETE", B, Value::Null).await.0,
            StatusCode::NO_CONTENT
        );
        // Model a database already at both retention limits.
        let db = rusqlite::Connection::open(&f.db).unwrap();
        db.execute_batch(
            "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<9999)
             INSERT INTO captures (id, state, join_at, join_by, stop_at, reserved_until,
                default_admission, max_admission, future_horizon, max_meeting, finalization,
                teardown, meeting_digest, provider)
             SELECT CAST(printf('a%015d', n) AS BLOB), 'missed', join_at, join_by, stop_at,
                reserved_until, default_admission, max_admission, future_horizon, max_meeting,
                finalization, teardown, meeting_digest, provider
             FROM seq CROSS JOIN captures WHERE state = 'queued';
             WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<9999)
             INSERT INTO captures (id, state, revoked_at, revoke_retire_at)
             SELECT CAST(printf('b%015d', n) AS BLOB), 'revoked', revoked_at, revoke_retire_at
             FROM seq CROSS JOIN captures WHERE state = 'revoked';",
        )
        .unwrap();

        assert_eq!(
            capture(&app, "PUT", A, payload(MEET)).await.0,
            StatusCode::OK
        );
        for id in [A, B] {
            assert_eq!(
                capture(&app, "DELETE", id, Value::Null).await.0,
                StatusCode::NO_CONTENT
            );
        }
        capture(&app, "PUT", B, payload(MEET))
            .await
            .reason(StatusCode::CONFLICT, "capture_revoked");
        let unseen = "290d07d6-0e61-4d74-b633-eefe57d3d8e4";
        for (method, body) in [("PUT", payload(MEET)), ("DELETE", Value::Null)] {
            let full = capture(&app, method, unseen, body).await;
            assert_eq!(full.1[header::RETRY_AFTER], "15");
            full.reason(StatusCode::TOO_MANY_REQUESTS, "capacity_exhausted");
        }
        capture(&app, "GET", unseen, Value::Null)
            .await
            .reason(StatusCode::NOT_FOUND, "capture_not_found");

        assert_eq!(f.journal().sweep_ids(retirement, policy).unwrap(), 128);
        let app = f.router(retirement, policy);
        assert_eq!(
            capture(&app, "DELETE", unseen, Value::Null).await.0,
            StatusCode::NO_CONTENT
        );
        let mut fresh = payload(MEET);
        fresh["join_at"] = json!("1970-01-31T02:00:00Z");
        fresh["stop_at"] = json!("1970-01-31T02:20:00Z");
        assert_eq!(
            capture(&app, "PUT", "290d07d6-0e61-4d74-b633-eefe57d3d8e5", fresh)
                .await
                .0,
            StatusCode::ACCEPTED
        );
    });
}

fn revoke_retirement() -> UtcMillis {
    UtcMillis(RETRY_MS)
}

#[test]
fn http_delete_renews_a_revocation_racing_retirement() {
    run(async {
        let f = Fixture::new();
        let policy = SchedulePolicy::default();
        let app = f.router(initial, policy);
        assert_eq!(
            capture(&app, "DELETE", A, Value::Null).await.0,
            StatusCode::NO_CONTENT
        );
        let app = f.router(revoke_retirement, policy);
        let mut sweeper = f.journal();
        let sweep = tokio::task::spawn_blocking(move || {
            sweeper.sweep_ids(revoke_retirement, policy).unwrap()
        });
        let (retired, cancelled) = tokio::join!(sweep, capture(&app, "DELETE", A, Value::Null));
        assert!(retired.unwrap() <= 1);
        assert_eq!(cancelled.0, StatusCode::NO_CONTENT);
        let mut fresh = payload(MEET);
        fresh["join_at"] = json!("1970-01-31T02:00:00Z");
        fresh["stop_at"] = json!("1970-01-31T02:20:00Z");
        capture(&app, "PUT", A, fresh)
            .await
            .reason(StatusCode::CONFLICT, "capture_revoked");
    });
}
