//! Service-side client for the private browser sidecar. The sidecar owns the
//! process and must fence an exact run even when its launch arrives after reap.

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use capture_core::{CaptureEnd, Interruption, JoinFailure};
use tokio::{
    net::UnixStream,
    runtime::Handle,
    task::JoinHandle,
    time::{Instant, sleep_until, timeout_at},
};

use crate::{
    browser_control::{ControlSocket, GuestEnd, PCM_SAMPLE_RATE, Request, Response},
    meeting_link::MeetingLink,
    runner::{Launch, LaunchStatus, Observation, ReapStatus, RunKey, Supervisor, SupervisorError},
    runtime::Observations,
    transcription::{CaptureTranscription, RealtimeSocket, WireError},
};

mod media;

const PREFLIGHT_LIMIT: Duration = Duration::from_secs(10);
const REAP_ATTEMPT: Duration = Duration::from_secs(1);
const REAP_RETRY: Duration = Duration::from_millis(50);

type Connect = dyn Fn() -> Pin<Box<dyn Future<Output = Result<RealtimeSocket, WireError>> + Send>>
    + Send
    + Sync;

/// Nonblocking runner endpoint. Construct in the Service supervisor factory
/// with a handle obtained from its async runtime. Paths and credentials are
/// supplied by the embedding service.
pub struct BrowserSupervisor {
    runtime: Handle,
    path: Arc<Path>,
    observations: Observations,
    connect: Arc<Connect>,
    capture: Option<CaptureTask>,
    cleanup: Option<CleanupTask>,
}

struct CaptureTask {
    key: RunKey,
    preflight: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

struct CleanupTask {
    key: RunKey,
    deadline: Duration,
    confirmed: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl BrowserSupervisor {
    pub fn openai(
        runtime: Handle,
        path: PathBuf,
        observations: Observations,
        credential: String,
    ) -> Self {
        let credential: Arc<str> = credential.into();
        Self::new(runtime, path, observations, move || {
            let credential = Arc::clone(&credential);
            async move { RealtimeSocket::connect(&credential).await }
        })
    }

    /// The connector supplies a fresh, negotiated socket per run.
    pub fn new<F>(
        runtime: Handle,
        path: PathBuf,
        observations: Observations,
        connect: impl Fn() -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = Result<RealtimeSocket, WireError>> + Send + 'static,
    {
        Self {
            runtime,
            path: path.into(),
            observations,
            connect: Arc::new(move || Box::pin(connect())),
            capture: None,
            cleanup: None,
        }
    }
}

impl Supervisor for BrowserSupervisor {
    fn launch(&mut self, launch: Launch<'_>) -> Result<LaunchStatus, SupervisorError> {
        if self.cleanup.as_ref().is_some_and(|job| {
            job.key.run.0 >= launch.key.run.0 || !job.confirmed.load(Ordering::Acquire)
        }) || self.capture.as_ref().is_some_and(|job| {
            job.key == launch.key || self.cleanup.as_ref().is_none_or(|reap| reap.key != job.key)
        }) {
            return Err(SupervisorError);
        }
        if let Some(previous) = self.capture.take() {
            previous.task.abort();
        }
        self.cleanup = None;
        let key = launch.key;
        let preflight = Arc::new(AtomicBool::new(true));
        let capture = Capture {
            key,
            link: launch.link.clone(),
            launch_by: launch.launch_by,
            admit_by: launch.admit_by,
            stop_at: launch.stop_at,
            path: Arc::clone(&self.path),
            observations: self.observations.clone(),
            connect: Arc::clone(&self.connect),
            preflight: Arc::clone(&preflight),
        };
        let task = self.runtime.spawn(async move {
            tokio::select! {
                biased;
                () = capture.observations.closed() => {}
                () = capture.run() => {}
            }
        });
        self.capture = Some(CaptureTask {
            key,
            preflight,
            task,
        });
        Ok(LaunchStatus::Requested)
    }

    fn cancel(&mut self, key: RunKey) {
        if let Some(job) = self.capture.as_ref().filter(|job| job.key == key) {
            job.task.abort();
        }
    }

    fn launch_timeout(&self, key: RunKey) -> JoinFailure {
        if self
            .capture
            .as_ref()
            .is_some_and(|job| job.key == key && job.preflight.load(Ordering::Acquire))
        {
            JoinFailure::TranscriptionPreflightTimeout
        } else {
            JoinFailure::BrowserLaunchTimeout
        }
    }

    fn reap(&mut self, key: RunKey, deadline: Duration) -> Result<ReapStatus, SupervisorError> {
        if self.capture.as_ref().is_some_and(|job| job.key != key) {
            return Err(SupervisorError);
        }
        if let Some(job) = &self.cleanup {
            if job.key == key {
                if job.confirmed.load(Ordering::Acquire) {
                    return Ok(ReapStatus::Reaped);
                }
                if job.deadline <= deadline {
                    return Ok(ReapStatus::Pending);
                }
            } else if !job.confirmed.load(Ordering::Acquire) {
                return Err(SupervisorError);
            }
            job.task.abort();
        }
        let path = Arc::clone(&self.path);
        let observations = self.observations.clone();
        let confirmed = Arc::new(AtomicBool::new(false));
        let result = Arc::clone(&confirmed);
        let task = self.runtime.spawn(async move {
            while let Ok(request) = Request::cancel_or_reap(key, observations.elapsed(), deadline) {
                let by = observations
                    .instant(deadline)
                    .min(Instant::now() + REAP_ATTEMPT);
                if let Ok(Ok(stream)) = timeout_at(by, UnixStream::connect(&*path)).await
                    && let mut socket = ControlSocket::new(stream)
                    && socket.send_request(&request, by).await.is_ok()
                    && let Ok(reply) = socket.read_response(by).await
                    && matches!(
                        reply.body,
                        Response::ReapAck {
                            status: ReapStatus::Reaped
                        }
                    )
                {
                    result.store(true, Ordering::Release);
                    return;
                }
                sleep_until(
                    observations
                        .instant(deadline)
                        .min(Instant::now() + REAP_RETRY),
                )
                .await;
            }
        });
        self.cleanup = Some(CleanupTask {
            key,
            deadline,
            confirmed,
            task,
        });
        Ok(ReapStatus::Pending)
    }
}

impl Drop for BrowserSupervisor {
    fn drop(&mut self) {
        if let Some(job) = &self.capture {
            job.task.abort();
        }
        if let Some(job) = &self.cleanup {
            job.task.abort();
        }
    }
}

struct Capture {
    key: RunKey,
    link: MeetingLink,
    launch_by: Duration,
    admit_by: Duration,
    stop_at: Duration,
    path: Arc<Path>,
    observations: Observations,
    connect: Arc<Connect>,
    preflight: Arc<AtomicBool>,
}

impl Capture {
    async fn emit(&self, event: Observation) -> bool {
        self.observations.send((self.key, event)).await
    }

    async fn run(&self) {
        let launch_by = self.observations.instant(self.launch_by);
        let preflight_by = launch_by.min(Instant::now() + PREFLIGHT_LIMIT);
        let started = self.observations.elapsed();
        if Instant::now() >= preflight_by {
            return;
        }
        let backend = match timeout_at(preflight_by, (self.connect)()).await {
            Ok(Ok(socket)) if Instant::now() < preflight_by => socket,
            outcome => {
                let reason = match outcome {
                    Ok(Err(WireError::Unauthorized)) => JoinFailure::TranscriptionUnauthorized,
                    Ok(Err(WireError::Quota)) => JoinFailure::TranscriptionQuota,
                    Ok(Err(WireError::Timeout)) | Ok(Ok(_)) | Err(_) => {
                        JoinFailure::TranscriptionPreflightTimeout
                    }
                    Ok(Err(_)) => JoinFailure::TranscriptionUnavailable,
                };
                self.emit(Observation::JoinFailed(reason)).await;
                return;
            }
        };
        self.preflight.store(false, Ordering::Release);
        let samples = self.stop_at.saturating_sub(started).as_nanos() * u128::from(PCM_SAMPLE_RATE)
            / 1_000_000_000;
        let Some(bridge) = u64::try_from(samples)
            .ok()
            .and_then(|limit| CaptureTranscription::new(backend, limit).ok())
        else {
            self.emit(Observation::JoinFailed(
                JoinFailure::TranscriptionUnavailable,
            ))
            .await;
            return;
        };
        let Some(socket) = self.launch(launch_by).await else {
            self.emit(Observation::JoinFailed(JoinFailure::BrowserLaunchFailed))
                .await;
            return;
        };
        self.observe(socket, bridge).await;
    }

    async fn launch(&self, by: Instant) -> Option<ControlSocket> {
        let stream = timeout_at(by, UnixStream::connect(&*self.path))
            .await
            .ok()?
            .ok()?;
        let request = Request::launch(
            Launch {
                key: self.key,
                link: &self.link,
                launch_by: self.launch_by,
                admit_by: self.admit_by,
                stop_at: self.stop_at,
            },
            self.observations.elapsed(),
        )
        .ok()?;
        let mut socket = ControlSocket::new(stream);
        socket.send_request(&request, by).await.ok()?;
        let reply = socket.read_response(by).await.ok()?;
        matches!(
            reply.body,
            Response::LaunchAck {
                status: LaunchStatus::Requested
            }
        )
        .then_some(socket)
    }
}

impl From<GuestEnd> for CaptureEnd {
    fn from(reason: GuestEnd) -> Self {
        Self::Interrupted(match reason {
            GuestEnd::MeetingEnded => return Self::MeetingEnded,
            GuestEnd::HardStop => Interruption::HardStop,
            GuestEnd::Removed => Interruption::Removed,
            GuestEnd::BrowserInterrupted => Interruption::BrowserInterrupted,
            GuestEnd::AudioDropped => Interruption::AudioDropped,
        })
    }
}

#[cfg(test)]
mod tests;
