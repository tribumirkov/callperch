use std::{future::pending, sync::atomic::AtomicUsize};

use capture_core::RunId;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UnixListener},
    sync::{mpsc, oneshot},
    time::{sleep, timeout},
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

use super::*;
use crate::{browser_control::RunMessage, journal::CaptureId, runtime::SupervisorEvent};

const WAIT: Duration = Duration::from_secs(3);
const QUIET: Duration = Duration::from_millis(100);
const KEY: RunKey = RunKey {
    capture: CaptureId([7; 16]),
    run: RunId(9),
};

struct Sidecar {
    path: PathBuf,
    listener: UnixListener,
}

impl Sidecar {
    fn bind() -> Self {
        // Keep the address well below the sockaddr_un path limit on macOS.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = PathBuf::from(format!(
            "/tmp/cp-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        Self {
            listener: UnixListener::bind(&path).unwrap(),
            path,
        }
    }

    async fn accept(&self) -> UnixStream {
        timeout(WAIT, self.listener.accept())
            .await
            .unwrap()
            .unwrap()
            .0
    }

    async fn request(&self) -> (ControlSocket, RunMessage<Request>) {
        let mut socket = ControlSocket::new(self.accept().await);
        let request = socket.read_request(by()).await.unwrap();
        assert_eq!(request.key, KEY);
        (socket, request)
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn by() -> Instant {
    Instant::now() + WAIT
}

fn submit(supervisor: &mut BrowserSupervisor) -> Result<LaunchStatus, SupervisorError> {
    submit_until(supervisor, Duration::from_secs(10))
}

fn submit_until(
    supervisor: &mut BrowserSupervisor,
    stop_at: Duration,
) -> Result<LaunchStatus, SupervisorError> {
    let link = "https://meet.google.com/abc-defg-hij".parse().unwrap();
    supervisor.launch(Launch {
        key: KEY,
        link: &link,
        launch_by: Duration::from_millis(700),
        admit_by: Duration::from_millis(800),
        stop_at,
    })
}

async fn send(sidecar: &mut ControlSocket, body: Response) {
    sidecar
        .send_response(&RunMessage { key: KEY, body }, by())
        .await
        .unwrap();
}

async fn event(events: &mut mpsc::Receiver<SupervisorEvent>) -> Observation {
    let (key, observation) = timeout(WAIT, events.recv()).await.unwrap().unwrap();
    assert_eq!(key, KEY);
    observation
}

async fn reaped(supervisor: &mut BrowserSupervisor, deadline: Duration) {
    timeout(WAIT, async {
        while supervisor.reap(KEY, deadline).unwrap() == ReapStatus::Pending {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

type Backend = WebSocketStream<TcpStream>;

async fn text(backend: &mut Backend, value: Value) {
    timeout(WAIT, backend.send(Message::Text(value.to_string().into())))
        .await
        .unwrap()
        .unwrap();
}

async fn command(backend: &mut Backend) -> Value {
    let frame = timeout(WAIT, backend.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(frame.to_text().unwrap()).unwrap()
}

async fn backend() -> (String, JoinHandle<Backend>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let worker = tokio::spawn(async move {
        let mut socket = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        text(&mut socket, json!({"type": "session.created"})).await;
        let update = command(&mut socket).await;
        assert_eq!(update["type"], "session.update");
        text(
            &mut socket,
            json!({"type": "session.updated", "session": update["session"]}),
        )
        .await;
        socket
    });
    (endpoint, worker)
}

fn client(sidecar: &Sidecar, observations: Observations, endpoint: String) -> BrowserSupervisor {
    BrowserSupervisor::new(
        Handle::current(),
        sidecar.path.clone(),
        observations,
        move || {
            let endpoint = endpoint.clone();
            async move { RealtimeSocket::connect_fixture(&endpoint).await }
        },
    )
}

async fn admitted(
    sidecar: &Sidecar,
    events: &mut mpsc::Receiver<SupervisorEvent>,
) -> ControlSocket {
    let (mut socket, request) = sidecar.request().await;
    assert!(matches!(request.body, Request::Launch { .. }));
    for body in [
        Response::LaunchAck {
            status: LaunchStatus::Requested,
        },
        Response::BrowserStarted,
        Response::Lobby,
        Response::Admitted,
    ] {
        send(&mut socket, body).await;
    }
    assert!(matches!(event(events).await, Observation::BrowserStarted));
    assert!(matches!(event(events).await, Observation::Lobby));
    assert!(matches!(event(events).await, Observation::Admitted));
    socket
}

async fn ready(sidecar: &Sidecar, events: &mut mpsc::Receiver<SupervisorEvent>) -> ControlSocket {
    let mut socket = admitted(sidecar, events).await;
    send(&mut socket, Response::AudioReady).await;
    assert!(matches!(event(events).await, Observation::AudioReady));
    socket
}

#[tokio::test]
async fn negotiated_capture_reports_loss_and_drains_committed_turns_after_end() {
    let sidecar = Sidecar::bind();
    let (observations, mut events) = Observations::fixture();
    let (endpoint, backend) = backend().await;
    let mut supervisor = client(&sidecar, observations, endpoint);
    assert_eq!(submit(&mut supervisor).unwrap(), LaunchStatus::Requested);
    let mut backend = timeout(WAIT, backend).await.unwrap().unwrap();
    let mut socket = admitted(&sidecar, &mut events).await;
    for (start_sample, end_sample) in [(0, 24), (24, 48)] {
        send(
            &mut socket,
            Response::AudioLoss {
                start_sample,
                end_sample,
            },
        )
        .await;
    }
    send(&mut socket, Response::AudioReady).await;
    assert!(matches!(event(&mut events).await, Observation::AudioReady));
    assert!(matches!(event(&mut events).await, Observation::Gap(gap)
        if gap.start_ms == 0 && gap.end_ms == 2));

    send(
        &mut socket,
        Response::Audio {
            start_sample: 48,
            sample_count: 48,
            pcm16le: vec![1; 96],
        },
    )
    .await;
    assert_eq!(
        command(&mut backend).await["type"],
        "input_audio_buffer.append"
    );
    send(
        &mut socket,
        Response::AudioLoss {
            start_sample: 96,
            end_sample: 144,
        },
    )
    .await;
    assert_eq!(
        command(&mut backend).await["type"],
        "input_audio_buffer.commit"
    );
    assert!(matches!(event(&mut events).await, Observation::Gap(gap)
        if gap.start_ms == 4 && gap.end_ms == 6));
    send(
        &mut socket,
        Response::Ended {
            reason: GuestEnd::MeetingEnded,
        },
    )
    .await;
    assert!(matches!(
        event(&mut events).await,
        Observation::End(CaptureEnd::MeetingEnded)
    ));

    let deadline = Duration::from_secs(2);
    assert_eq!(supervisor.reap(KEY, deadline).unwrap(), ReapStatus::Pending);
    let (mut reap, request) = sidecar.request().await;
    assert!(matches!(request.body, Request::CancelOrReap { .. }));
    send(
        &mut reap,
        Response::ReapAck {
            status: ReapStatus::Reaped,
        },
    )
    .await;
    reaped(&mut supervisor, deadline).await;

    text(
        &mut backend,
        json!({"type":"input_audio_buffer.committed","item_id":"a","previous_item_id":null}),
    )
    .await;
    text(&mut backend, json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"a","content_index":0,"transcript":"synthetic final"})).await;
    assert!(matches!(event(&mut events).await, Observation::Turn(turn)
        if turn.start_ms == 2 && turn.end_ms == 4 && turn.text == "synthetic final" && turn.speaker.is_none()));
    assert!(matches!(
        event(&mut events).await,
        Observation::TranscriptFinished {
            coverage_gaps: true,
            ..
        }
    ));
}

#[tokio::test]
async fn preflight_failure_is_typed_and_does_not_open_browser_socket() {
    let sidecar = Sidecar::bind();
    for (error, expected) in [
        (
            WireError::Unauthorized,
            JoinFailure::TranscriptionUnauthorized,
        ),
        (WireError::Quota, JoinFailure::TranscriptionQuota),
        (
            WireError::Timeout,
            JoinFailure::TranscriptionPreflightTimeout,
        ),
        (WireError::Protocol, JoinFailure::TranscriptionUnavailable),
    ] {
        let (observations, mut events) = Observations::fixture();
        let mut supervisor = BrowserSupervisor::new(
            Handle::current(),
            sidecar.path.clone(),
            observations,
            move || async move { Err(error) },
        );
        submit(&mut supervisor).unwrap();
        assert!(
            matches!(event(&mut events).await, Observation::JoinFailed(reason) if reason == expected)
        );
        assert!(timeout(QUIET, sidecar.listener.accept()).await.is_err());
    }
}

#[tokio::test]
async fn cancellation_during_preflight_drops_negotiation_and_only_connects_to_reap() {
    let sidecar = Sidecar::bind();
    let (observations, mut events) = Observations::fixture();
    let (started, wait_started) = oneshot::channel();
    let (held, dropped) = oneshot::channel::<()>();
    let controls = std::sync::Mutex::new(Some((started, held)));
    let mut supervisor = BrowserSupervisor::new(
        Handle::current(),
        sidecar.path.clone(),
        observations,
        move || {
            let (started, held) = controls.lock().unwrap().take().unwrap();
            async move {
                started.send(()).unwrap();
                let _held = held;
                pending().await
            }
        },
    );
    submit(&mut supervisor).unwrap();
    timeout(WAIT, wait_started).await.unwrap().unwrap();
    supervisor.cancel(KEY);
    assert!(timeout(WAIT, dropped).await.unwrap().is_err());
    let deadline = Duration::from_secs(2);
    supervisor.reap(KEY, deadline).unwrap();
    let (mut socket, request) = sidecar.request().await;
    assert!(matches!(request.body, Request::CancelOrReap { .. }));
    send(
        &mut socket,
        Response::ReapAck {
            status: ReapStatus::Reaped,
        },
    )
    .await;
    reaped(&mut supervisor, deadline).await;
    assert!(events.try_recv().is_err());
    assert!(timeout(QUIET, sidecar.listener.accept()).await.is_err());
}

#[tokio::test]
async fn delayed_launch_is_cancelled_and_uncertain_cleanup_stays_pending() {
    let sidecar = Sidecar::bind();
    let (observations, mut events) = Observations::fixture();
    let (endpoint, backend) = backend().await;
    let mut supervisor = client(&sidecar, observations, endpoint);
    submit(&mut supervisor).unwrap();
    let _backend = timeout(WAIT, backend).await.unwrap().unwrap();
    // Read launch bytes but withhold acknowledgement while cleanup arrives on
    // another socket. A sidecar must fence this deferred launch before reaping.
    let mut delayed = sidecar.accept().await;
    let mut header = [0; 5];
    timeout(WAIT, delayed.read_exact(&mut header))
        .await
        .unwrap()
        .unwrap();
    let size = u32::from_be_bytes(header[1..].try_into().unwrap());
    let mut body = vec![0; usize::try_from(size).unwrap()];
    timeout(WAIT, delayed.read_exact(&mut body))
        .await
        .unwrap()
        .unwrap();
    let launch: RunMessage<Request> = serde_json::from_slice(&body).unwrap();
    assert_eq!(launch.key, KEY);
    assert!(matches!(launch.body, Request::Launch { .. }));

    supervisor.cancel(KEY);
    let deadline = Duration::from_secs(2);
    assert_eq!(supervisor.reap(KEY, deadline).unwrap(), ReapStatus::Pending);
    let mut wrong = sidecar.accept().await;
    let mut request = [0; 5];
    timeout(WAIT, wrong.read_exact(&mut request))
        .await
        .unwrap()
        .unwrap();
    let size = u32::from_be_bytes(request[1..].try_into().unwrap());
    let mut body = vec![0; size as usize];
    timeout(WAIT, wrong.read_exact(&mut body))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        serde_json::from_slice::<RunMessage<Request>>(&body)
            .unwrap()
            .body,
        Request::CancelOrReap { .. }
    ));
    let reply = serde_json::to_vec(&RunMessage {
        key: RunKey {
            run: RunId(8),
            ..KEY
        },
        body: Response::ReapAck {
            status: ReapStatus::Reaped,
        },
    })
    .unwrap();
    let mut frame = vec![request[0]];
    frame.extend((reply.len() as u32).to_be_bytes());
    frame.extend(reply);
    wrong.write_all(&frame).await.unwrap();
    let (mut socket, _) = sidecar.request().await;
    send(
        &mut socket,
        Response::ReapAck {
            status: ReapStatus::Pending,
        },
    )
    .await;
    let (lost, _) = sidecar.request().await;
    drop(lost);
    assert_eq!(supervisor.reap(KEY, deadline).unwrap(), ReapStatus::Pending);
    assert!(submit(&mut supervisor).is_err());
    let mut byte = [0];
    assert_eq!(
        timeout(WAIT, delayed.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(events.try_recv().is_err());
    let (mut socket, _) = sidecar.request().await;
    send(
        &mut socket,
        Response::ReapAck {
            status: ReapStatus::Reaped,
        },
    )
    .await;
    reaped(&mut supervisor, deadline).await;
}

#[tokio::test]
async fn early_audio_is_a_protocol_failure_and_never_reaches_backend() {
    let sidecar = Sidecar::bind();
    let (observations, mut events) = Observations::fixture();
    let (endpoint, backend) = backend().await;
    let mut supervisor = client(&sidecar, observations, endpoint);
    submit(&mut supervisor).unwrap();
    let mut backend = timeout(WAIT, backend).await.unwrap().unwrap();
    let (mut socket, _) = sidecar.request().await;
    send(
        &mut socket,
        Response::LaunchAck {
            status: LaunchStatus::Requested,
        },
    )
    .await;
    send(
        &mut socket,
        Response::Audio {
            start_sample: 0,
            sample_count: 1,
            pcm16le: vec![0; 2],
        },
    )
    .await;
    assert!(matches!(
        event(&mut events).await,
        Observation::End(CaptureEnd::Interrupted(Interruption::BrowserInterrupted))
    ));
    assert!(!matches!(
        timeout(WAIT, backend.next()).await,
        Ok(Some(Ok(Message::Text(_))))
    ));
}

#[tokio::test]
async fn idle_backend_disconnect_ends_capture() {
    let sidecar = Sidecar::bind();
    let (observations, mut events) = Observations::fixture();
    let (endpoint, backend) = backend().await;
    let mut supervisor = client(&sidecar, observations, endpoint);
    submit(&mut supervisor).unwrap();
    let backend = timeout(WAIT, backend).await.unwrap().unwrap();
    let _socket = ready(&sidecar, &mut events).await;
    drop(backend);
    assert!(matches!(
        event(&mut events).await,
        Observation::End(CaptureEnd::Interrupted(Interruption::TranscriptionFailed))
    ));
    assert!(matches!(
        event(&mut events).await,
        Observation::TranscriptFinished { .. }
    ));
}

#[tokio::test]
async fn hard_stop_seals_tail_without_forwarding_additional_audio() {
    let sidecar = Sidecar::bind();
    let (observations, mut events) = Observations::fixture();
    let (endpoint, backend) = backend().await;
    let mut supervisor = client(&sidecar, observations, endpoint);
    submit_until(&mut supervisor, Duration::from_secs(1)).unwrap();
    let mut backend = timeout(WAIT, backend).await.unwrap().unwrap();
    let mut socket = ready(&sidecar, &mut events).await;
    send(
        &mut socket,
        Response::Audio {
            start_sample: 0,
            sample_count: 48,
            pcm16le: vec![1; 96],
        },
    )
    .await;
    assert_eq!(
        command(&mut backend).await["type"],
        "input_audio_buffer.append"
    );
    assert!(matches!(
        event(&mut events).await,
        Observation::End(CaptureEnd::Interrupted(Interruption::HardStop))
    ));
    assert!(
        socket
            .send_response(
                &RunMessage {
                    key: KEY,
                    body: Response::Audio {
                        start_sample: 48,
                        sample_count: 48,
                        pcm16le: vec![2; 96]
                    },
                },
                by()
            )
            .await
            .is_err()
    );
    assert_eq!(
        command(&mut backend).await["type"],
        "input_audio_buffer.commit"
    );
    text(
        &mut backend,
        json!({"type":"input_audio_buffer.committed","item_id":"a","previous_item_id":null}),
    )
    .await;
    text(&mut backend, json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"a","content_index":0,"transcript":"synthetic final"})).await;
    assert!(matches!(event(&mut events).await, Observation::Turn(turn) if turn.end_ms == 2));
    assert!(matches!(
        event(&mut events).await,
        Observation::TranscriptFinished { .. }
    ));
    assert!(!matches!(
        timeout(WAIT, backend.next()).await,
        Ok(Some(Ok(Message::Text(_))))
    ));
}

#[tokio::test]
async fn stalled_negotiation_uses_remaining_launch_budget() {
    let sidecar = Sidecar::bind();
    let (observations, mut events) = Observations::fixture();
    let mut supervisor = BrowserSupervisor::new(
        Handle::current(),
        sidecar.path.clone(),
        observations,
        pending,
    );
    submit(&mut supervisor).unwrap();
    assert!(matches!(
        event(&mut events).await,
        Observation::JoinFailed(JoinFailure::TranscriptionPreflightTimeout)
    ));
    assert_eq!(
        supervisor.launch_timeout(KEY),
        JoinFailure::TranscriptionPreflightTimeout
    );
    assert!(timeout(QUIET, sidecar.listener.accept()).await.is_err());
}
