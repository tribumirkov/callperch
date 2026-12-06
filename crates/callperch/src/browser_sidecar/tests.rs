use std::{
    future::pending,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
};

use capture_core::{JoinFailure, RunId, audio::SampleInterval};
use tokio::sync::oneshot;

use crate::{
    browser_control::GuestEnd,
    guest::{
        Decision,
        chromium::{AudioBatch, AudioFrame},
    },
    journal::CaptureId,
    runner::Launch,
};

use super::*;

struct Fake {
    starts: AtomicUsize,
    reaps: AtomicUsize,
    can_reap: AtomicBool,
    admit: bool,
}

impl Fake {
    fn new(admit: bool) -> Arc<Self> {
        Arc::new(Self {
            starts: 0.into(),
            reaps: 0.into(),
            can_reap: false.into(),
            admit,
        })
    }
}

impl Driver for Arc<Fake> {
    type Guest = FixtureGuest;

    fn start(&mut self) -> Result<(), capture::Terminal> {
        self.starts.fetch_add(1, SeqCst);
        Ok(())
    }

    async fn connect(&mut self, _: MeetingLink) -> Result<Self::Guest, capture::Terminal> {
        Ok(FixtureGuest {
            admit: self.admit,
            first_audio: true,
        })
    }

    fn reap(&mut self) -> bool {
        self.reaps.fetch_add(1, SeqCst);
        self.can_reap.load(SeqCst)
    }
}

pub(super) struct FixtureGuest {
    pub admit: bool,
    pub first_audio: bool,
}

impl capture::Guest for FixtureGuest {
    async fn step(&mut self) -> Result<Decision, ()> {
        Ok(if self.admit {
            Decision::Admitted
        } else {
            Decision::Lobby
        })
    }

    async fn start_audio(&mut self, _: u64) -> Result<(), ()> {
        Ok(())
    }

    async fn read_audio(&mut self) -> Result<AudioBatch, ()> {
        if std::mem::take(&mut self.first_audio) {
            return Ok(AudioBatch {
                frames: vec![AudioFrame {
                    interval: SampleInterval::new(1, 2).unwrap(),
                    pcm16_le: vec![0, 0],
                    speaker: Some(crate::guest::chromium::FrameSpeaker {
                        observed_at_sample: 20,
                        participant: crate::browser_control::SpeakerLabel {
                            participant_id: "p1".into(),
                            display_name: Some("Alex".into()),
                        },
                    }),
                }],
                missing: vec![SampleInterval::new(0, 1).unwrap()],
            });
        }
        pending().await
    }
}

pub(super) fn key(run: u64) -> RunKey {
    RunKey {
        run: RunId(run),
        capture: CaptureId([7; 16]),
    }
}

pub(super) fn limits() -> SidecarLimits {
    SidecarLimits {
        handshake: Duration::from_secs(1),
        response: Duration::from_secs(1),
        cleanup: Duration::from_millis(500),
        audio_readiness: Duration::from_millis(300),
    }
}

pub(super) fn launch(key: RunKey, admit_ms: u64, stop_ms: u64) -> RunMessage<Request> {
    Request::launch(
        Launch {
            key,
            link: &"https://meet.google.com/abc-defg-hij".parse().unwrap(),
            launch_by: Duration::from_millis(admit_ms),
            admit_by: Duration::from_millis(admit_ms),
            stop_at: Duration::from_millis(stop_ms),
        },
        Duration::ZERO,
    )
    .unwrap()
}

fn cancel(key: RunKey) -> RunMessage<Request> {
    Request::cancel_or_reap(key, Duration::ZERO, Duration::from_secs(1)).unwrap()
}

pub(super) async fn send(path: &Path, request: RunMessage<Request>) -> ControlSocket {
    let mut socket = ControlSocket::new(UnixStream::connect(path).await.unwrap());
    socket
        .send_request(&request, Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    socket
}

pub(super) async fn read(socket: &mut ControlSocket) -> Response {
    socket
        .read_response(Instant::now() + Duration::from_secs(2))
        .await
        .unwrap()
        .body
}

pub(super) async fn reap(path: &Path, key: RunKey) -> ReapStatus {
    let Response::ReapAck { status } = read(&mut send(path, cancel(key)).await).await else {
        panic!("expected reap ack")
    };
    status
}

pub(super) async fn verify_reap(path: &Path, key: RunKey) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while reap(path, key).await != ReapStatus::Reaped {
            sleep(POLL).await;
        }
    })
    .await
    .unwrap();
}

struct Fixture {
    path: std::path::PathBuf,
    dir: std::path::PathBuf,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<io::Result<()>>,
}

impl Fixture {
    fn start(fake: Arc<Fake>) -> Self {
        use std::os::unix::fs::DirBuilderExt;

        static SERIAL: AtomicUsize = AtomicUsize::new(0);
        let dir = Path::new("/tmp").join(format!(
            "cp-sidecar-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, SeqCst)
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path = dir.join("s");
        let listener = UnixListener::bind(&path).unwrap();
        let (stop, closed) = oneshot::channel();
        let task = tokio::spawn(serve(
            listener,
            limits(),
            async {
                let _ = closed.await;
            },
            move |_| fake.clone(),
        ));
        Self {
            path,
            dir,
            stop,
            task,
        }
    }

    async fn shutdown(self) -> io::Result<()> {
        self.stop.send(()).unwrap();
        let result = self.task.await.unwrap();
        std::fs::remove_file(self.path).unwrap();
        std::fs::remove_dir(self.dir).unwrap();
        result
    }
}

#[tokio::test]
async fn duplicate_wrong_key_and_lost_reap_reply_preserve_the_fence() {
    let fake = Fake::new(false);
    let server = Fixture::start(fake.clone());
    let run = key(1);
    let mut capture = send(&server.path, launch(run, 1000, 2000)).await;
    assert!(matches!(
        read(&mut capture).await,
        Response::LaunchAck {
            status: LaunchStatus::Requested
        }
    ));
    assert!(matches!(read(&mut capture).await, Response::BrowserStarted));
    assert!(matches!(read(&mut capture).await, Response::Lobby));

    let mut duplicate = send(&server.path, launch(run, 1000, 2000)).await;
    assert!(matches!(
        read(&mut duplicate).await,
        Response::LaunchAck {
            status: LaunchStatus::Rejected
        }
    ));
    let wrong = RunKey {
        capture: CaptureId([8; 16]),
        ..run
    };
    assert_eq!(reap(&server.path, wrong).await, ReapStatus::Pending);
    assert_eq!(fake.reaps.load(SeqCst), 0);
    assert_eq!(fake.starts.load(SeqCst), 1);

    assert_eq!(reap(&server.path, run).await, ReapStatus::Pending);
    fake.can_reap.store(true, SeqCst);
    drop(send(&server.path, cancel(run)).await);
    verify_reap(&server.path, run).await;
    assert_eq!(reap(&server.path, wrong).await, ReapStatus::Pending);
    let mut duplicate = send(&server.path, launch(run, 1000, 2000)).await;
    assert!(matches!(
        read(&mut duplicate).await,
        Response::LaunchAck {
            status: LaunchStatus::Rejected
        }
    ));
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn disconnect_stops_an_inflight_driver_and_unverified_cleanup_keeps_slot_fenced() {
    let fake = Fake::new(true);
    let server = Fixture::start(fake.clone());
    let mut capture = send(&server.path, launch(key(1), 1000, 3000)).await;
    for _ in 0..6 {
        read(&mut capture).await;
    }
    drop(capture);
    tokio::time::timeout(Duration::from_millis(400), async {
        while fake.reaps.load(SeqCst) == 0 {
            sleep(POLL).await;
        }
    })
    .await
    .unwrap();
    let mut next = send(&server.path, launch(key(2), 1000, 3000)).await;
    assert!(matches!(
        read(&mut next).await,
        Response::LaunchAck {
            status: LaunchStatus::Rejected
        }
    ));
    assert_eq!(reap(&server.path, key(1)).await, ReapStatus::Pending);
    assert!(server.shutdown().await.is_err());
}

#[tokio::test]
async fn lobby_and_hard_stop_deadlines_trigger_cleanup_and_order_audio() {
    let fake = Fake::new(false);
    fake.can_reap.store(true, SeqCst);
    let server = Fixture::start(fake);
    let mut capture = send(&server.path, launch(key(1), 200, 2000)).await;
    for _ in 0..3 {
        read(&mut capture).await;
    }
    assert!(matches!(
        read(&mut capture).await,
        Response::JoinFailed {
            reason: JoinFailure::LobbyTimeout
        }
    ));
    verify_reap(&server.path, key(1)).await;
    server.shutdown().await.unwrap();

    let fake = Fake::new(true);
    fake.can_reap.store(true, SeqCst);
    let server = Fixture::start(fake);
    let mut capture = send(&server.path, launch(key(1), 400, 500)).await;
    for _ in 0..3 {
        read(&mut capture).await;
    }
    assert!(matches!(read(&mut capture).await, Response::AudioReady));
    assert!(matches!(
        read(&mut capture).await,
        Response::AudioLoss {
            start_sample: 0,
            end_sample: 1
        }
    ));
    assert!(matches!(
        read(&mut capture).await,
        Response::Speaker {
            observed_at_sample: 20,
            coverage: Some(crate::browser_control::SpeakerCoverage {
                start_sample: 1,
                end_sample: 2,
            }),
            participant: Some(label),
        } if label.participant_id == "p1"
    ));
    assert!(matches!(
        read(&mut capture).await,
        Response::Audio {
            start_sample: 1,
            sample_count: 1,
            ..
        }
    ));
    assert!(matches!(
        read(&mut capture).await,
        Response::Ended {
            reason: GuestEnd::HardStop
        }
    ));
    verify_reap(&server.path, key(1)).await;
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn unseen_cancel_fences_delayed_launch_even_if_reply_is_dropped() {
    let fake = Fake::new(false);
    let server = Fixture::start(fake.clone());
    drop(send(&server.path, cancel(key(2))).await);
    assert_eq!(reap(&server.path, key(2)).await, ReapStatus::Reaped);
    for run in [1, 2] {
        let mut delayed = send(&server.path, launch(key(run), 1000, 2000)).await;
        assert!(matches!(
            read(&mut delayed).await,
            Response::LaunchAck {
                status: LaunchStatus::Rejected
            }
        ));
    }
    assert_eq!(fake.starts.load(SeqCst), 0);
    server.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
mod physical;

#[tokio::test]
async fn shutdown_cancels_the_active_capture_and_waits_for_cleanup() {
    let fake = Fake::new(false);
    let server = Fixture::start(fake.clone());
    let mut client = send(&server.path, launch(key(1), 1000, 2000)).await;
    for _ in 0..3 {
        read(&mut client).await;
    }
    let shutdown = tokio::spawn(server.shutdown());
    tokio::time::timeout(Duration::from_millis(300), async {
        while fake.reaps.load(SeqCst) == 0 {
            sleep(POLL).await;
        }
    })
    .await
    .unwrap();
    assert!(!shutdown.is_finished());
    fake.can_reap.store(true, SeqCst);
    shutdown.await.unwrap().unwrap();
}

#[tokio::test]
async fn an_expired_phase_does_not_poll_driver_work() {
    assert_eq!(
        before::<()>(Instant::now(), async { panic!("expired work was polled") }).await,
        None
    );
}

#[tokio::test]
async fn handshake_time_consumes_the_launch_budget() {
    let fake = Fake::new(false);
    let server = Fixture::start(fake.clone());
    let mut delayed = ControlSocket::new(UnixStream::connect(&server.path).await.unwrap());
    // An exchange on the same accept queue establishes that the earlier
    // connection has already been accepted.
    assert_eq!(reap(&server.path, key(1)).await, ReapStatus::Reaped);
    sleep(Duration::from_millis(60)).await;
    delayed
        .send_request(
            &launch(key(2), 30, 2000),
            Instant::now() + Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert!(matches!(
        read(&mut delayed).await,
        Response::LaunchAck {
            status: LaunchStatus::Rejected
        }
    ));
    assert_eq!(fake.starts.load(SeqCst), 0);
    assert_eq!(reap(&server.path, key(2)).await, ReapStatus::Reaped);
    server.shutdown().await.unwrap();
}
