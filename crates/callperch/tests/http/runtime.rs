use std::sync::{Arc, Mutex};

use callperch::{
    runner::{Launch, LaunchStatus, Observation, ReapStatus, RunKey, Supervisor, SupervisorError},
    runtime::{Observations, RuntimeError, Service},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::sleep;

use super::*;

#[derive(Default)]
struct DriverState {
    physical: Option<RunKey>,
    reap_allowed: bool,
    reap_attempt: Option<RunKey>,
}

struct Synthetic {
    state: Arc<Mutex<DriverState>>,
    events: Observations,
    publish: bool,
}

impl Supervisor for Synthetic {
    fn launch(&mut self, launch: Launch<'_>) -> Result<LaunchStatus, SupervisorError> {
        assert_eq!(launch.link.as_str(), MEET);
        assert!(self.events.elapsed() < launch.launch_by);
        assert!(
            self.state
                .lock()
                .unwrap()
                .physical
                .replace(launch.key)
                .is_none()
        );
        for event in [
            Observation::BrowserStarted,
            Observation::Admitted,
            Observation::AudioReady,
        ] {
            self.events.try_send((launch.key, event)).unwrap();
        }
        if self.publish {
            for event in [
                Observation::Turn(TranscriptTurn {
                    turn_id: 1,
                    start_ms: 10,
                    end_ms: 20,
                    text: "Synthetic speech.".into(),
                    speaker: None,
                }),
                Observation::End(CaptureEnd::MeetingEnded),
                Observation::TranscriptFinished {
                    coverage_gaps: false,
                    empty_reason: EmptyTranscript::SilentCall,
                },
            ] {
                self.events.try_send((launch.key, event)).unwrap();
            }
        }
        Ok(LaunchStatus::Requested)
    }

    fn reap(&mut self, key: RunKey, _: Duration) -> Result<ReapStatus, SupervisorError> {
        let mut state = self.state.lock().unwrap();
        assert_eq!(state.physical, Some(key));
        state.reap_attempt = Some(key);
        if state.reap_allowed {
            state.physical = None;
            Ok(ReapStatus::Reaped)
        } else {
            Ok(ReapStatus::Pending)
        }
    }
}

async fn start(
    fixture: &Fixture,
    state: Arc<Mutex<DriverState>>,
    publish: bool,
    shutdown_ms: &'static str,
) -> (
    SocketAddr,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), RuntimeError>>,
    Observations,
) {
    let config = Config::from_getter(|name| match name {
        "CALLPERCH_API_TOKEN" => Some(AUTH.strip_prefix("Bearer ").unwrap().into()),
        "CALLPERCH_JOURNAL_KEY" => Some("2a".repeat(32).into()),
        "CALLPERCH_DB_PATH" => Some(fixture.db.as_os_str().to_owned()),
        "CALLPERCH_BIND" => Some("127.0.0.1:0".into()),
        "CALLPERCH_SHUTDOWN_MS" => Some(shutdown_ms.into()),
        _ => None,
    })
    .unwrap();
    let (sender, events) = oneshot::channel();
    let service = Service::bind(config, move |events| {
        sender.send(events.clone()).ok().unwrap();
        Synthetic {
            state,
            events,
            publish,
        }
    })
    .await
    .unwrap();
    let addr = service.local_addr().unwrap();
    let (shutdown, signal) = oneshot::channel();
    let task = tokio::spawn(service.run(async {
        let _ = signal.await;
    }));
    (addr, shutdown, task, events.await.unwrap())
}

async fn request(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, Value) {
    socket_request(addr, &format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nAuthorization: {AUTH}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )).await
}

async fn schedule(addr: SocketAddr) {
    let now = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
    let body = json!({
        "meeting_url": MEET,
        "join_at": now.format(&Rfc3339).unwrap(),
        "stop_at": (now + time::Duration::minutes(10)).format(&Rfc3339).unwrap(),
    });
    assert_eq!(
        request(addr, "PUT", &format!("/v1/captures/{A}"), &body.to_string())
            .await
            .0,
        202
    );
}

async fn wait_for(addr: SocketAddr, path: &str, field: &str, value: &str) {
    loop {
        if request(addr, "GET", path, "").await.1[field] == value {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
}

fn loopback(test: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            timeout(Duration::from_secs(10), test)
                .await
                .expect("runtime test timed out");
        });
}

#[test]
fn runtime_publishes_over_http_and_drains() {
    loopback(async {
        let fixture = Fixture::new();
        let state = Arc::new(Mutex::new(DriverState {
            reap_allowed: true,
            ..Default::default()
        }));
        let (addr, shutdown, service, _) = start(&fixture, state.clone(), true, "1000").await;
        wait_for(addr, "/readyz", "status", "ready").await;
        schedule(addr).await;
        wait_for(addr, &format!("/v1/captures/{A}"), "status", "completed").await;
        let (code, transcript) = request(addr, "GET", TRANSCRIPT, "").await;
        assert_eq!(code, 200);
        assert_eq!(transcript["segments"][0]["text"], "Synthetic speech.");

        let mut stalled = TcpStream::connect(addr).await.unwrap();
        stalled.write_all(format!(
            "PUT /v1/captures/{B} HTTP/1.1\r\nHost: localhost\r\nAuthorization: {AUTH}\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{{"
        ).as_bytes()).await.unwrap();
        assert_eq!(request(addr, "GET", "/healthz", "").await.0, 200);
        shutdown.send(()).unwrap();
        service.await.unwrap().unwrap();
        assert_eq!(stalled.read(&mut [0]).await.unwrap(), 0);
        assert!(state.lock().unwrap().physical.is_none());
        assert!(fixture.journal().active_capture().unwrap().is_none());
        assert!(TcpStream::connect(addr).await.is_err());

        // Fast-forward the stored lease without triggering expiry through a read.
        let db = rusqlite::Connection::open(&fixture.db).unwrap();
        db.execute("UPDATE captures SET transcript_expires_at = 0", [])
            .unwrap();
        drop(db);
        let (addr, shutdown, service, _) = start(&fixture, state, false, "1000").await;
        wait_for(addr, "/readyz", "status", "ready").await;
        let db = rusqlite::Connection::open(&fixture.db).unwrap();
        let lease: Option<i64> = db
            .query_row("SELECT transcript_expires_at FROM captures", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(lease, None);
        shutdown.send(()).unwrap();
        service.await.unwrap().unwrap();
    });
}

#[test]
fn runtime_cancels_with_saturated_observations_and_reaps_on_shutdown() {
    loopback(async {
        let fixture = Fixture::new();
        let state = Arc::new(Mutex::new(DriverState::default()));
        let (addr, shutdown, service, events) = start(&fixture, state.clone(), false, "1000").await;
        let path = format!("/v1/captures/{A}");
        schedule(addr).await;
        wait_for(addr, &path, "status", "capturing").await;
        let key = state.lock().unwrap().physical.unwrap();

        let fill = || {
            // Stale observations consume queue space without changing the active run.
            let stale = RunKey {
                capture: CaptureId([0; 16]),
                ..key
            };
            for _ in 0..256 {
                if events.try_send((stale, Observation::AudioReady)).is_err() {
                    return;
                }
            }
            panic!("observation queue did not saturate");
        };
        fill();
        let delete = request(addr, "DELETE", &path, "");
        tokio::pin!(delete);
        loop {
            tokio::select! {
                reply = &mut delete => {
                    assert_eq!(reply.0, 202);
                    break;
                }
                () = sleep(Duration::from_millis(1)) => fill(),
            }
        }
        wait_for(addr, &path, "status", "cancelling").await;

        // Keep cleanup pending until the actor has processed the durable DELETE.
        while state.lock().unwrap().reap_attempt != Some(key) {
            sleep(Duration::from_millis(10)).await;
        }
        shutdown.send(()).unwrap();
        state.lock().unwrap().reap_allowed = true;
        service.await.unwrap().unwrap();
        assert!(state.lock().unwrap().physical.is_none());
        assert!(fixture.journal().active_capture().unwrap().is_none());
        let Some(callperch::journal::Entry::Accepted(metadata)) =
            fixture.journal().status(key.capture).unwrap()
        else {
            panic!("missing cancelled capture");
        };
        assert_eq!(metadata.capture.status(), capture_core::Status::Cancelled);
    });
}

#[test]
fn runtime_retains_timed_out_claim_and_fences_restart() {
    loopback(async {
        let fixture = Fixture::new();
        let state = Arc::new(Mutex::new(DriverState::default()));
        let (addr, shutdown, service, _) = start(&fixture, state.clone(), false, "100").await;
        schedule(addr).await;
        let path = format!("/v1/captures/{A}");
        wait_for(addr, &path, "status", "capturing").await;
        let key = state.lock().unwrap().physical.unwrap();

        shutdown.send(()).unwrap();
        assert!(matches!(
            service.await.unwrap(),
            Err(RuntimeError::Runner(callperch::runner::RunnerError::CleanupTimeout(run))) if run == key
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

        state.lock().unwrap().reap_attempt = None;
        let (addr, shutdown, service, events) = start(&fixture, state.clone(), false, "1000").await;
        assert_eq!(request(addr, "GET", "/readyz", "").await.0, 503);
        while state.lock().unwrap().reap_attempt != Some(key) {
            sleep(Duration::from_millis(10)).await;
        }
        events
            .try_send((key, Observation::End(CaptureEnd::MeetingEnded)))
            .unwrap();
        state.lock().unwrap().reap_allowed = true;
        wait_for(addr, "/readyz", "status", "ready").await;
        assert_eq!(
            request(addr, "GET", &path, "").await.1["reason"],
            "restart_interrupted"
        );
        shutdown.send(()).unwrap();
        service.await.unwrap().unwrap();
        assert!(fixture.journal().active_capture().unwrap().is_none());
        assert!(state.lock().unwrap().physical.is_none());
    });
}
