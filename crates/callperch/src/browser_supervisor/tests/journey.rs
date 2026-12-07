use std::net::SocketAddr;

use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_tungstenite::tungstenite::{Error, error::ProtocolError};
use uuid::Uuid;

use super::*;
use crate::{
    config::Config,
    journal::Journal,
    runner::RunnerError,
    runtime::{RuntimeError, Service},
};

#[path = "../../../tests/support/socket_request.rs"]
mod http;

const TOKEN: &str = "synthetic-journey-token-for-fixtures-only";
const MEET: &str = "https://meet.google.com/abc-defg-hij";
const TEAMS: &str = "https://teams.microsoft.com/meet/123456789?pwd=synthetic";

struct Server {
    addr: SocketAddr,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<Result<(), RuntimeError>>,
}

impl Server {
    async fn start(db: &Path, sidecar: &Sidecar, backend: &TcpListener) -> Self {
        let config = Config::from_getter(|name| match name {
            "CALLPERCH_API_TOKEN" => Some(TOKEN.into()),
            "CALLPERCH_JOURNAL_KEY" => Some("2a".repeat(32).into()),
            "CALLPERCH_DB_PATH" => Some(db.as_os_str().to_owned()),
            "CALLPERCH_BIND" => Some("127.0.0.1:0".into()),
            "CALLPERCH_SHUTDOWN_MS" => Some("500".into()),
            _ => None,
        })
        .unwrap();
        let handle = Handle::current();
        let path = sidecar.path.clone();
        let endpoint = format!("ws://{}", backend.local_addr().unwrap());
        let service = Service::bind(config, move |observations| {
            BrowserSupervisor::new(handle, path, observations, move || {
                let endpoint = endpoint.clone();
                async move { RealtimeSocket::connect_fixture(&endpoint).await }
            })
        })
        .await
        .unwrap();
        let addr = service.local_addr().unwrap();
        let (shutdown, signal) = oneshot::channel();
        let task = tokio::spawn(service.run(async {
            let _ = signal.await;
        }));
        Self {
            addr,
            shutdown,
            task,
        }
    }

    async fn request(&self, method: &str, path: &str, body: &str) -> (u16, Value) {
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        timeout(WAIT, http::socket_request(self.addr, &request))
            .await
            .unwrap_or_else(|_| panic!("HTTP request timed out: {method} {path}"))
    }

    async fn wait_status(&self, path: &str, expected: &str) -> Value {
        self.wait_field(path, "status", expected).await
    }

    async fn wait_field(&self, path: &str, field: &str, expected: &str) -> Value {
        timeout(WAIT, async {
            loop {
                let (code, response) = self.request("GET", path, "").await;
                assert!(matches!(code, 200 | 503), "{path}: {response}");
                if code == 200 && response[field] == expected {
                    return response;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{path} did not reach {field}={expected}"))
    }

    async fn stop(self) -> Result<(), RuntimeError> {
        self.shutdown.send(()).unwrap();
        let result = timeout(WAIT, self.task).await.unwrap().unwrap();
        assert!(TcpStream::connect(self.addr).await.is_err());
        result
    }
}

struct Job {
    id: Uuid,
    path: String,
    body: String,
}

impl Job {
    fn new(index: u32, link: &str) -> Self {
        let id = Uuid::from_u128(0xa6c0_0000_0000_4000_8000_0000_0000_0000 + u128::from(index));
        let now = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
        let body = json!({
            "meeting_url": link,
            "join_at": now.format(&Rfc3339).unwrap(),
            "stop_at": (now + time::Duration::minutes(10)).format(&Rfc3339).unwrap(),
        })
        .to_string();
        Self {
            id,
            path: format!("/v1/captures/{id}"),
            body,
        }
    }

    async fn put(&self, server: &Server, expected: u16) {
        let (code, reply) = server.request("PUT", &self.path, &self.body).await;
        assert_eq!(code, expected, "{reply}");
        assert_eq!(reply["capture_id"], self.id.to_string());
    }

    async fn download(&self, server: &Server) -> (u16, Value) {
        server
            .request("GET", &format!("{}/transcript", self.path), "")
            .await
    }
}

struct Run {
    key: RunKey,
    control: ControlSocket,
    wire: Backend,
}

impl Run {
    async fn launch(
        job: &Job,
        server: &Server,
        sidecar: &Sidecar,
        backend: &TcpListener,
        link: &str,
        previous: &mut u64,
    ) -> Self {
        job.put(server, 202).await;
        job.put(server, 200).await;
        let wire = negotiate(backend).await;
        let (mut control, launch) = sidecar.next_request().await;
        let Request::Launch { link: actual, .. } = launch.body else {
            panic!("expected launch: {:?}", launch.body);
        };
        assert_eq!(actual.as_str(), link);
        let key = launch.key;
        assert_eq!(key.capture.0, *job.id.as_bytes());
        assert_eq!(key.run.0, *previous + 1);
        *previous = key.run.0;
        admit(&mut control, key).await;
        send_for(&mut control, key, Response::AudioReady).await;
        server.wait_status(&job.path, "capturing").await;
        assert_eq!(job.download(server).await.0, 409);
        Self { key, control, wire }
    }

    async fn send(&mut self, body: Response) {
        send_for(&mut self.control, self.key, body).await;
    }

    async fn audio(&mut self) {
        self.send(activity(0, 48, "p1", Some("Alex"))).await;
        self.send(Response::Audio {
            start_sample: 0,
            sample_count: 48,
            pcm16le: vec![1; 96],
        })
        .await;
        let append = command(&mut self.wire).await;
        assert_eq!(append["type"], "input_audio_buffer.append");
        use base64::{Engine, engine::general_purpose::STANDARD};
        assert_eq!(
            STANDARD.decode(append["audio"].as_str().unwrap()).unwrap(),
            [1; 96]
        );
    }

    async fn finish_turn(&mut self, job: &Job) {
        assert_eq!(
            command(&mut self.wire).await["type"],
            "input_audio_buffer.commit"
        );
        text(
            &mut self.wire,
            json!({
                "type": "input_audio_buffer.committed", "item_id": "turn", "previous_item_id": null
            }),
        )
        .await;
        text(&mut self.wire, json!({
            "type": "conversation.item.input_audio_transcription.completed",
            "item_id": "turn", "content_index": 0, "transcript": format!("Synthetic speech {}", job.id)
        })).await;
    }

    async fn closed(mut self) {
        timeout(WAIT, self.control.peer_activity())
            .await
            .expect("launch IPC did not close");
        assert!(matches!(
            timeout(WAIT, self.wire.next())
                .await
                .expect("Realtime socket did not close"),
            None | Some(Ok(Message::Close(_)))
                | Some(Err(Error::Protocol(
                    ProtocolError::ResetWithoutClosingHandshake
                )))
        ));
    }
}

async fn reap(sidecar: &Sidecar, key: RunKey, status: ReapStatus) {
    let (mut control, request) = sidecar.next_request().await;
    assert_eq!(request.key, key);
    assert!(matches!(request.body, Request::CancelOrReap { .. }));
    send_for(&mut control, key, Response::ReapAck { status }).await;
}

async fn published(job: &Job, server: &Server, status: &str) -> Value {
    let metadata = server.wait_status(&job.path, status).await;
    assert_eq!(metadata["result_status"], "available");
    server
        .wait_field(&job.path, "browser_state", "stopped")
        .await;
    let (code, transcript) = job.download(server).await;
    assert_eq!(code, 200, "{transcript}");
    assert_eq!(transcript["capture_id"], job.id.to_string());
    assert_eq!(transcript["status"], status);
    assert_eq!(transcript["source"], "meeting_audio");
    assert_eq!(transcript["timestamp_basis"], "captured_audio");
    assert!(transcript["capture_started_at"].is_string());
    assert!(transcript["finalized_at"].is_string());
    assert!(transcript["expires_at"].is_string());
    let speaker = if status == "completed" {
        json!({ "id": "p1", "display_name": "Alex" })
    } else {
        // The loss boundary makes attribution uncertain.
        Value::Null
    };
    assert_eq!(
        transcript["segments"],
        json!([{
            "sequence": 1, "start_ms": 0, "end_ms": 2,
            "speaker": speaker,
            "text": format!("Synthetic speech {}", job.id),
        }])
    );
    job.put(server, 200).await;
    assert_eq!(job.download(server).await, (200, transcript.clone()));
    transcript
}

async fn complete(job: &Job, mut run: Run, server: &Server, sidecar: &Sidecar) -> Value {
    run.audio().await;
    run.send(Response::Ended {
        reason: GuestEnd::MeetingEnded,
    })
    .await;
    run.finish_turn(job).await;
    reap(sidecar, run.key, ReapStatus::Reaped).await;
    run.closed().await;
    let transcript = published(job, server, "completed").await;
    assert_eq!(transcript["coverage_gaps"], json!([]));
    assert!(transcript["capture_ended_at"].is_string());
    transcript
}

async fn recover(
    job: &Job,
    mut run: Run,
    server: Server,
    sidecar: &Sidecar,
    backend: &TcpListener,
    db: &Path,
) -> Server {
    run.audio().await;
    // Seal a turn and leave the meeting active. Wait for the durable write
    // before stopping the runtime, so restart must recover committed speech.
    run.send(Response::AudioLoss {
        start_sample: 48,
        end_sample: 96,
    })
    .await;
    run.finish_turn(job).await;
    let journal = rusqlite::Connection::open(db).unwrap();
    timeout(WAIT, async {
        while !journal
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM transcript_turns WHERE capture_id = ?1)",
                [run.key.capture.0],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("turn was not persisted");
    drop(journal);

    let key = run.key;
    // Withhold confirmation on the first service until its shutdown deadline.
    // Answer subsequent retries too, so no old request is queued at restart.
    let stop = server.stop();
    tokio::pin!(stop);
    let mut attempted = false;
    loop {
        tokio::select! {
            biased;
            result = &mut stop => {
                assert!(matches!(result, Err(RuntimeError::Runner(RunnerError::CleanupTimeout(run))) if run == key));
                break;
            }
            () = reap(sidecar, key, ReapStatus::Pending) => attempted = true,
        }
    }
    assert!(attempted);
    run.closed().await;
    assert_eq!(
        Journal::open(db)
            .unwrap()
            .active_capture()
            .unwrap()
            .unwrap()
            .capture
            .slot_owner(),
        Some(key.run)
    );

    let server = Server::start(db, sidecar, backend).await;
    let (mut control, request) = sidecar.next_request().await;
    assert_eq!(request.key, key);
    assert!(matches!(request.body, Request::CancelOrReap { .. }));
    assert_eq!(server.request("GET", "/readyz", "").await.0, 503);
    send_for(
        &mut control,
        key,
        Response::ReapAck {
            status: ReapStatus::Reaped,
        },
    )
    .await;
    server.wait_status("/readyz", "ready").await;
    let transcript = published(job, &server, "partial").await;
    assert_eq!(transcript["reason"], "restart_interrupted");
    assert_eq!(
        transcript["coverage_gaps"],
        json!([{
            "start_ms": 2, "end_ms": 4, "reason": "audio_dropped"
        }])
    );
    server
}

#[tokio::test]
async fn authenticated_schedule_to_transcript_and_repeat_capture() {
    // Opt in to back-to-back rounds on the same journal and listeners.
    let rounds = match std::env::var("CALLPERCH_SYNTHETIC_ROUNDS") {
        Ok(value) => value.parse::<u32>().expect("integer synthetic round count"),
        Err(std::env::VarError::NotPresent) => 1,
        Err(error) => panic!("invalid synthetic round count: {error}"),
    };
    assert!((1..=100).contains(&rounds));

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("journal.sqlite");
    let sidecar = Sidecar::bind();
    let path = sidecar.path.clone();
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut server = Server::start(&db, &sidecar, &backend).await;
    server.wait_status("/readyz", "ready").await;
    let mut last_run = 0;
    for round in 0..rounds {
        let offset = round * 3;
        let job = Job::new(offset, MEET);
        let run = Run::launch(&job, &server, &sidecar, &backend, MEET, &mut last_run).await;
        let transcript = complete(&job, run, &server, &sidecar).await;

        let cancelled = Job::new(offset + 1, TEAMS);
        let run = Run::launch(
            &cancelled,
            &server,
            &sidecar,
            &backend,
            TEAMS,
            &mut last_run,
        )
        .await;
        assert_eq!(server.request("DELETE", &cancelled.path, "").await.0, 202);
        server.wait_status(&cancelled.path, "cancelling").await;
        reap(&sidecar, run.key, ReapStatus::Reaped).await;
        run.closed().await;
        server.wait_status(&cancelled.path, "cancelled").await;
        assert_eq!(
            cancelled.download(&server).await,
            (409, json!({"reason": "transcript_unavailable"}))
        );

        let interrupted = Job::new(offset + 2, MEET);
        let run = Run::launch(
            &interrupted,
            &server,
            &sidecar,
            &backend,
            MEET,
            &mut last_run,
        )
        .await;
        server = recover(&interrupted, run, server, &sidecar, &backend, &db).await;
        job.put(&server, 200).await;
        assert_eq!(job.download(&server).await, (200, transcript));
        assert!(
            Journal::open(&db)
                .unwrap()
                .active_capture()
                .unwrap()
                .is_none()
        );
    }
    // A successful post-recovery capture demonstrates that the slot can be reused.
    let job = Job::new(rounds * 3, TEAMS);
    let run = Run::launch(&job, &server, &sidecar, &backend, TEAMS, &mut last_run).await;
    complete(&job, run, &server, &sidecar).await;
    server.stop().await.unwrap();
    assert!(
        Journal::open(&db)
            .unwrap()
            .active_capture()
            .unwrap()
            .is_none()
    );
    assert!(timeout(QUIET, sidecar.listener.accept()).await.is_err());
    assert!(timeout(QUIET, backend.accept()).await.is_err());
    drop(sidecar);
    assert!(!path.exists());
    dir.close().unwrap();
}
