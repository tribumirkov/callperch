use std::sync::atomic::{AtomicBool, Ordering};

use capture_core::JoinFailure;

use crate::{
    browser_process::{ChromiumProcess, Cleanup, ProcessConfig, ProcessError, Startup},
    guest::{
        Decision,
        chromium::{AudioBatch, ChromiumGuest},
    },
};

use super::{
    capture::{Guest, Terminal},
    *,
};

/// Serve a pre-bound private Unix socket as non-root Linux namespace PID 1.
/// Supply a shutdown signal and await this future before exiting PID 1. An
/// unverified cleanup error requires retiring the entire namespace.
pub async fn serve_chromium(
    listener: UnixListener,
    limits: SidecarLimits,
    process: ProcessConfig,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    // Constructor validation is side-effect free. Fail before serving if the
    // namespace or deployment configuration cannot own Chromium.
    ChromiumProcess::validate_config(&process)
        .map_err(|_| io::Error::other("invalid Chromium sidecar deployment"))?;
    let cleanup_budget = process
        .term_grace
        .checked_add(process.kill_timeout)
        .and_then(|budget| budget.checked_add(2 * POLL));
    if cleanup_budget.is_none_or(|budget| budget > limits.cleanup) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sidecar cleanup limit must cover Chromium escalation and verification",
        ));
    }
    limits.validate()?;
    // A restart in this PID namespace would discard the run fences and could
    // adopt an occupied slot after uncertain cleanup.
    static SERVED: AtomicBool = AtomicBool::new(false);
    if SERVED.swap(true, Ordering::Relaxed) {
        return Err(io::Error::other(
            "browser sidecar already served in this namespace",
        ));
    }
    serve(listener, limits, shutdown, move |key| LinuxDriver {
        key,
        process: ChromiumProcess::new(key, process.clone()).ok(),
    })
    .await
}

struct LinuxDriver {
    key: RunKey,
    process: Option<ChromiumProcess>,
}

impl Driver for LinuxDriver {
    type Guest = ChromiumGuest;

    fn start(&mut self) -> Result<(), Terminal> {
        let failure = JoinFailure::BrowserLaunchFailed;
        self.process
            .as_mut()
            .ok_or(failure)?
            .start(self.key)
            .map_err(|_| failure.into())
    }

    async fn connect(&mut self, link: MeetingLink) -> Result<Self::Guest, Terminal> {
        let process = self
            .process
            .as_mut()
            .ok_or(JoinFailure::BrowserLaunchFailed)?;
        let endpoint = loop {
            match process.poll_startup(self.key) {
                Ok(Startup::Ready(endpoint)) => break endpoint,
                Ok(Startup::Starting) => sleep(POLL).await,
                Err(ProcessError::StartupTimeout) => {
                    return Err(JoinFailure::BrowserLaunchTimeout.into());
                }
                Err(_) => return Err(JoinFailure::BrowserLaunchFailed.into()),
            }
        };
        let url = format!(
            "ws://{}/devtools/browser/{}",
            endpoint.address, endpoint.browser_id
        );
        ChromiumGuest::connect(&url, link, "Callperch Notetaker".into())
            .await
            .map_err(|_| JoinFailure::BrowserLaunchFailed.into())
    }

    fn reap(&mut self) -> bool {
        self.process
            .as_mut()
            .is_none_or(|process| process.reap(self.key) == Ok(Cleanup::Reaped))
    }
}

impl Guest for ChromiumGuest {
    async fn step(&mut self) -> Result<Decision, ()> {
        ChromiumGuest::step(self)
            .await
            .map(|step| step.decision)
            .map_err(|_| ())
    }

    async fn start_audio(&mut self, samples: u64) -> Result<(), ()> {
        ChromiumGuest::start_audio(self, samples)
            .await
            .map_err(|_| ())
    }

    async fn read_audio(&mut self) -> Result<AudioBatch, ()> {
        ChromiumGuest::read_audio(self).await.map_err(|_| ())
    }
}
