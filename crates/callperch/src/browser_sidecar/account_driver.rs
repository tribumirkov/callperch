use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use capture_core::JoinFailure;
use chromiumoxide::Page;
use rustix::fs::{Mode, OFlags, open};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle, time::Instant};

use crate::{
    guest::{Decision, chromium::AudioBatch},
    meeting_link::{MeetingLink, MeetingProvider},
};

use super::{
    Driver, RunKey, SidecarLimits, UnixListener,
    account_page::{AccountPage, AccountRoute},
    account_runtime::{AccountRuntime, CaptureTarget, NamespaceRetirement, startup_diagnostic},
    capture::{Guest, Terminal},
    serve, sleep,
};

#[path = "account_preparation.rs"]
pub(super) mod account_preparation;
use account_preparation::TeamsPreparation;

#[derive(Clone)]
struct Browser {
    runtime: Arc<AsyncMutex<AccountRuntime>>,
    retirement: Arc<NamespaceRetirement>,
    profile: PathBuf,
    setup: PathBuf,
}

struct Active {
    page: Page,
    target: CaptureTarget,
}

enum Phase {
    Idle,
    Connecting(JoinHandle<Result<Active, ()>>),
    Active(CaptureTarget),
    Reaping(JoinHandle<bool>),
    Reaped,
    Unverified,
}

impl Phase {
    async fn cleanup_target(self) -> Result<CaptureTarget, ()> {
        match self {
            Self::Connecting(connector) => {
                let active = connector.await.map_err(|_| ())??;
                Ok(active.target)
            }
            Self::Active(target) => Ok(target),
            _ => unreachable!("expected an outstanding account target"),
        }
    }
}

struct AccountDriver {
    browser: Browser,
    key: RunKey,
    cleanup: Duration,
    phase: Phase,
}

pub async fn serve_account_chromium(
    listener: UnixListener,
    limits: SidecarLimits,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    if rustix::process::getuid().is_root()
        || rustix::process::geteuid().is_root()
        || rustix::process::getpid() != rustix::process::Pid::INIT
    {
        return Err(io::Error::other(
            "account browser requires a non-root namespace PID 1",
        ));
    }
    let profile = PathBuf::from("/run/callperch-profile");
    let runtime = AccountRuntime::start(&profile.join("chromium"))
        .await
        .inspect_err(|error| {
            eprintln!(
                "callperch: account browser startup: {}",
                startup_diagnostic(error)
            );
        })?;
    let browser = Browser {
        runtime: Arc::new(AsyncMutex::new(runtime)),
        retirement: Arc::default(),
        profile,
        setup: PathBuf::from("/run/callperch-setup"),
    };
    let factory = browser.clone();
    let health_probe = browser.clone();
    let cleanup = limits.cleanup;
    let control = serve(
        listener,
        limits,
        async move {
            tokio::pin!(shutdown);
            loop {
                tokio::select! {
                    () = &mut shutdown => break,
                    () = sleep(Duration::from_secs(1)) => {
                        if !health_probe.runtime.lock().await.healthy() {
                            break;
                        }
                    }
                }
            }
        },
        move |key| AccountDriver {
            browser: factory.clone(),
            key,
            cleanup,
            phase: Phase::Idle,
        },
    );
    browser.retirement.supervise(control).await?;
    let runtime = Arc::try_unwrap(browser.runtime)
        .map_err(|_| io::Error::other("account browser cleanup unverified"))?
        .into_inner();
    runtime.close().await
}

impl Driver for AccountDriver {
    type Guest = AccountGuest;

    fn start(&mut self) -> Result<(), Terminal> {
        if !matches!(self.phase, Phase::Idle) {
            return Err(JoinFailure::BrowserLaunchFailed.into());
        }
        Ok(())
    }

    async fn connect(&mut self, meeting: MeetingLink) -> Result<AccountGuest, Terminal> {
        let teams = meeting.provider() == MeetingProvider::MicrosoftTeams;
        let provider = if teams { "teams" } else { "meet" };
        let route = if teams {
            match TeamsPreparation::consume(&self.browser.setup, self.key.capture, &meeting) {
                Ok(prepared) => AccountRoute::Teams(prepared),
                Err(JoinFailure::IdentityChallenge) => return Ok(AccountGuest::identity_required()),
                Err(reason) => return Err(reason.into()),
            }
        } else {
            AccountRoute::Meet(meeting)
        };
        let Ok(identity) = self.browser.identity(provider) else {
            return Ok(AccountGuest::identity_required());
        };
        let browser = self.browser.clone();
        self.phase = Phase::Connecting(tokio::spawn(async move { browser.acquire().await }));
        let Phase::Connecting(task) = &mut self.phase else {
            unreachable!("account connection task was just assigned");
        };
        let Active { page, target } = match task.await {
            Ok(Ok(active)) => active,
            Ok(Err(())) | Err(_) => {
                // Creation may have reached Chrome without a usable target ID.
                self.phase = Phase::Unverified;
                return Err(JoinFailure::BrowserLaunchFailed.into());
            }
        };
        self.phase = Phase::Active(target);
        let Phase::Active(target) = &self.phase else {
            unreachable!("account target was just assigned");
        };
        // Keep the target in the driver if activation fails or is cancelled.
        self.browser
            .runtime
            .lock()
            .await
            .activate(target)
            .await
            .map_err(|_| JoinFailure::BrowserLaunchFailed)?;
        Ok(AccountGuest {
            page: Some(AccountPage::new(page, route, identity)),
        })
    }

    fn reap(&mut self) -> bool {
        match std::mem::replace(&mut self.phase, Phase::Unverified) {
            Phase::Idle | Phase::Reaped => {
                self.phase = Phase::Reaped;
                true
            }
            phase @ (Phase::Connecting(_) | Phase::Active(_)) => {
                let browser = self.browser.clone();
                let by = Instant::now() + self.cleanup;
                self.phase = Phase::Reaping(tokio::spawn(async move {
                    // The connection and target proof share the cleanup budget.
                    // This task can request retirement after the control loop
                    // has stopped polling this run's cleanup.
                    browser
                        .retirement
                        .verify_cleanup(by, async {
                            let target = phase.cleanup_target().await?;
                            browser.runtime.lock().await.retire_capture(target).await
                        })
                        .await
                }));
                false
            }
            Phase::Reaping(mut task) => {
                use futures_util::FutureExt;
                match (&mut task).now_or_never() {
                    Some(Ok(true)) => {
                        self.phase = Phase::Reaped;
                        true
                    }
                    Some(Ok(false)) => false,
                    Some(Err(_)) => {
                        self.browser.retirement.request();
                        false
                    }
                    None => {
                        self.phase = Phase::Reaping(task);
                        false
                    }
                }
            }
            Phase::Unverified => {
                self.browser.retirement.request();
                false
            }
        }
    }
}

impl Drop for AccountDriver {
    fn drop(&mut self) {
        // The control loop can exhaust its budget before observing the task's
        // result. An outstanding phase still owns the slot at that point.
        if !matches!(self.phase, Phase::Idle | Phase::Reaped) {
            self.browser.retirement.request();
        }
    }
}

struct AccountGuest {
    page: Option<AccountPage>,
}

impl AccountGuest {
    fn identity_required() -> Self {
        Self { page: None }
    }
}

impl Guest for AccountGuest {
    async fn step(&mut self) -> Result<Decision, ()> {
        match self.page.as_mut() {
            Some(page) => page.observe().await,
            None => Ok(Decision::Fail(crate::guest::Failure::IdentityRequired)),
        }
    }

    async fn start_audio(&mut self, samples: u64) -> Result<(), ()> {
        self.page.as_mut().ok_or(())?.start_audio(samples).await
    }

    async fn read_audio(&mut self) -> Result<AudioBatch, ()> {
        self.page.as_mut().ok_or(())?.read_audio().await
    }
}

impl Browser {
    fn identity(&self, provider: &str) -> Result<String, JoinFailure> {
        let value = read_small(&self.profile.join(format!("{provider}-account")), 321)
            .map_err(|_| JoinFailure::IdentityChallenge)?;
        let value = value.trim();
        let valid = value.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty() && !domain.is_empty() && !domain.contains('@')
        });
        if !valid || value.len() > 320 || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(JoinFailure::IdentityChallenge);
        }
        Ok(value.to_owned())
    }

    async fn acquire(&self) -> Result<Active, ()> {
        let runtime = self.runtime.lock().await;
        if !runtime.healthy() {
            return Err(());
        }
        let (page, target) = runtime.open_capture().await?;
        Ok(Active { page, target })
    }
}

fn read_small(path: &Path, max: u64) -> io::Result<String> {
    let file = File::from(open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > max {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut contents = String::new();
    file.take(max + 1).read_to_string(&mut contents)?;
    if contents.len() as u64 > max {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(contents)
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn a_cancelled_connector_or_missing_target_retires_the_namespace() {
        let cancelled = tokio::spawn(pending());
        cancelled.abort();
        for connector in [cancelled, tokio::spawn(async { Err(()) })] {
            let phase = Phase::Connecting(connector);
            let namespace = NamespaceRetirement::default();
            assert!(
                !namespace
                    .verify_cleanup(Instant::now() + Duration::from_secs(2), async {
                        phase.cleanup_target().await?;
                        panic!("failed connection cannot yield a verified target");
                    })
                    .await
            );
            assert!(namespace.supervise(async { Ok(()) }).await.is_err());
        }
    }

    #[tokio::test]
    async fn waiting_for_a_connector_consumes_the_cleanup_budget() {
        let connector = tokio::spawn(pending());
        let abort = connector.abort_handle();
        let phase = Phase::Connecting(connector);
        let namespace = NamespaceRetirement::default();
        let by = Instant::now() + Duration::from_millis(50);

        let verified = timeout(
            Duration::from_secs(2),
            namespace.verify_cleanup(by, async {
                phase.cleanup_target().await?;
                panic!("a pending connector cannot yield a verified target");
            }),
        )
        .await;
        abort.abort();
        assert!(!verified.unwrap());
        assert!(Instant::now() >= by);
        assert!(namespace.supervise(async { Ok(()) }).await.is_err());
    }
}
