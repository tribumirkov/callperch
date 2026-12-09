//! Private browser supervisor. Deploy in a dedicated Linux PID and network
//! namespace with a fresh disposable profile root. The listener must be
//! reachable only by the service through deployment-owned filesystem permissions.
//! Run IDs increase within one journal. Replace the namespace before switching
//! journals. Call shutdown and await the server before retiring the namespace.
//! Keep listener permissions and peer identity under deployment control. Each
//! launch connection stays open in both directions until capture ends.

use std::{future::Future, io, sync::Mutex, time::Duration};

use tokio::{
    net::{UnixListener, UnixStream},
    sync::watch,
    task::JoinSet,
    time::{Instant, sleep, sleep_until},
};

use crate::{
    browser_control::{ControlSocket, Request, Response, RunMessage},
    meeting_link::MeetingLink,
    runner::{LaunchStatus, ReapStatus, RunKey},
};

#[cfg(target_os = "linux")]
mod account_audio;
#[cfg(target_os = "linux")]
mod account_driver;
#[cfg(target_os = "linux")]
mod account_page;
#[cfg(target_os = "linux")]
mod account_runtime;
mod capture;
#[cfg(target_os = "linux")]
pub use account_driver::serve_account_chromium;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::serve_chromium;

const MAX_CONNECTIONS: usize = 16;
const POLL: Duration = Duration::from_millis(25);

/// Local limits. Peer budgets can shorten, but cannot extend, I/O deadlines.
pub struct SidecarLimits {
    pub handshake: Duration,
    pub response: Duration,
    pub cleanup: Duration,
    pub audio_readiness: Duration,
}

impl SidecarLimits {
    fn validate(&self) -> io::Result<()> {
        if [
            self.handshake,
            self.response,
            self.cleanup,
            self.audio_readiness,
        ]
        .into_iter()
        .any(|value| value.is_zero() || value > Duration::from_secs(60))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid sidecar limits",
            ));
        }
        Ok(())
    }
}

#[derive(Default)]
struct Slot {
    // The watermark fences all earlier IDs. Keep exact proof for the latest
    // physical reap, including retries while a subsequent run is active.
    newest: Option<RunKey>,
    active: Option<(RunKey, watch::Sender<bool>)>,
    reaped: Option<RunKey>,
}

impl Slot {
    fn fence(&mut self, key: RunKey) -> bool {
        if self.newest.is_some_and(|newest| newest.run.0 >= key.run.0) {
            return false;
        }
        self.newest = Some(key);
        true
    }

    fn launch(&mut self, key: RunKey) -> Option<watch::Receiver<bool>> {
        if !self.fence(key) || self.active.is_some() {
            return None;
        }
        let (stop, signal) = watch::channel(false);
        self.active = Some((key, stop));
        Some(signal)
    }

    fn cancel(&mut self, key: RunKey) -> ReapStatus {
        self.fence(key);
        if let Some((active, stop)) = &self.active {
            if *active == key {
                stop.send_replace(true);
            }
        } else if self.newest == Some(key) {
            // The latest key is fenced and there is no unverified process.
            return ReapStatus::Reaped;
        }
        if self.reaped == Some(key) {
            ReapStatus::Reaped
        } else {
            ReapStatus::Pending
        }
    }

    fn verified(&mut self, key: RunKey) {
        assert!(
            self.active
                .as_ref()
                .is_some_and(|(active, _)| *active == key)
        );
        self.reaped = Some(key);
        self.active = None;
    }
}

trait Driver: Send + 'static {
    type Guest: capture::Guest;

    fn start(&mut self) -> Result<(), capture::Terminal>;
    fn connect(
        &mut self,
        link: MeetingLink,
    ) -> impl Future<Output = Result<Self::Guest, capture::Terminal>> + Send;
    fn reap(&mut self) -> bool;
}

async fn serve<D: Driver>(
    listener: UnixListener,
    limits: SidecarLimits,
    shutdown: impl Future<Output = ()>,
    driver: impl Fn(RunKey) -> D + Send + Sync + 'static,
) -> io::Result<()> {
    limits.validate()?;
    let server = std::sync::Arc::new(Server {
        limits,
        slot: Mutex::default(),
        driver,
    });
    let (closing, _) = watch::channel(false);
    let mut tasks = JoinSet::new();
    tokio::pin!(shutdown);
    let result = loop {
        tokio::select! {
            biased;
            () = &mut shutdown => break Ok(()),
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if result.is_err() {
                    break Err(io::Error::other("sidecar connection task failed"));
                }
            }
            accepted = listener.accept(), if tasks.len() < MAX_CONNECTIONS => {
                match accepted {
                    Ok((socket, _)) => {
                        let server = server.clone();
                        let stop = closing.subscribe();
                        let accepted_at = Instant::now();
                        tasks.spawn(server.connection(socket, stop, accepted_at));
                    }
                    Err(error) => break Err(error),
                }
            }
        }
    };
    drop(listener);
    closing.send_replace(true);
    while tasks.join_next().await.is_some() {}
    if server.slot.lock().unwrap().active.is_some() {
        return Err(io::Error::other(
            "browser cleanup unverified; retire namespace",
        ));
    }
    result
}

struct Server<F> {
    limits: SidecarLimits,
    slot: Mutex<Slot>,
    driver: F,
}

impl<D: Driver, F: Fn(RunKey) -> D + Send + Sync + 'static> Server<F> {
    async fn connection(
        self: std::sync::Arc<Self>,
        stream: UnixStream,
        mut closing: watch::Receiver<bool>,
        accepted: Instant,
    ) {
        let mut socket = ControlSocket::new(stream);
        let request = tokio::select! {
            biased;
            () = stopped(&mut closing) => return,
            request = socket.read_request(accepted + self.limits.handshake) => request,
        };
        let Ok(RunMessage { key, body }) = request else {
            return;
        };
        let Request::Launch {
            link,
            launch_ms,
            admit_ms,
            stop_ms,
        } = body
        else {
            let Request::CancelOrReap { cleanup_ms } = body else {
                unreachable!()
            };
            let status = self.slot.lock().unwrap().cancel(key);
            let by = (accepted + cleanup_ms.duration()).min(Instant::now() + self.limits.response);
            let _ = socket
                .send_response(
                    &RunMessage {
                        key,
                        body: Response::ReapAck { status },
                    },
                    by,
                )
                .await;
            return;
        };

        // Anchor before frame I/O so a slow handshake consumes the peer budget.
        let deadlines = capture::Deadlines {
            launch: accepted + launch_ms.duration(),
            admit: accepted + admit_ms.duration(),
            stop: accepted + stop_ms.duration(),
        };
        let cancel = {
            let mut slot = self.slot.lock().unwrap();
            if Instant::now() >= deadlines.launch {
                slot.fence(key);
                None
            } else {
                slot.launch(key)
            }
        };
        let Some(mut cancel) = cancel else {
            let _ = socket
                .send_response(
                    &RunMessage {
                        key,
                        body: Response::LaunchAck {
                            status: LaunchStatus::Rejected,
                        },
                    },
                    Instant::now() + self.limits.response,
                )
                .await;
            return;
        };
        let mut driver = (self.driver)(key);
        let outcome = tokio::select! {
            biased;
            () = stopped(&mut closing) => None,
            () = stopped(&mut cancel) => None,
            outcome = capture::run(&mut driver, &mut socket, key, link, deadlines, self.limits.response, self.limits.audio_readiness) => outcome,
        };

        // Capture and CDP have been dropped. Never delay cleanup on a slow client.
        let cleanup = async {
            let by = Instant::now() + self.limits.cleanup;
            loop {
                if driver.reap() {
                    self.slot.lock().unwrap().verified(key);
                    break;
                }
                if Instant::now() >= by {
                    // Preserve the physical slot fence until the namespace is retired.
                    break;
                }
                tokio::time::sleep_until(by.min(Instant::now() + POLL)).await;
            }
        };
        let terminal = async {
            if let Some(body) = outcome {
                let _ = socket
                    .send_response(
                        &RunMessage { key, body },
                        Instant::now() + self.limits.response,
                    )
                    .await;
            }
        };
        tokio::join!(cleanup, terminal);
    }
}

async fn stopped(signal: &mut watch::Receiver<bool>) {
    let _ = signal.wait_for(|stop| *stop).await;
}

async fn before<T>(by: Instant, work: impl Future<Output = T>) -> Option<T> {
    if Instant::now() >= by {
        return None;
    }
    let result = tokio::select! {
        biased;
        () = sleep_until(by) => return None,
        result = work => result,
    };
    (Instant::now() < by).then_some(result)
}

#[cfg(test)]
mod tests;
