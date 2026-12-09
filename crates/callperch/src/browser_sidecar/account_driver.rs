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
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};

use crate::{
    guest::{Decision, chromium::AudioBatch},
    meeting_link::{MeetingLink, MeetingProvider},
};

use super::{
    Driver, RunKey, SidecarLimits, UnixListener,
    account_page::{AccountPage, AccountRoute},
    account_runtime::{AccountRuntime, CaptureTarget, startup_diagnostic},
    capture::{Guest, Terminal},
    serve, sleep,
};

#[path = "account_preparation.rs"]
pub(super) mod account_preparation;
use account_preparation::TeamsPreparation;

#[derive(Clone)]
struct Browser {
    runtime: Arc<AsyncMutex<AccountRuntime>>,
    profile: PathBuf,
    setup: PathBuf,
}

struct Active {
    page: Page,
    target: CaptureTarget,
}

enum Phase {
    Idle,
    Connecting(JoinHandle<Result<Active, ConnectError>>),
    Active(Active),
    Reaping(JoinHandle<bool>),
    Reaped,
    Unverified,
}

struct ConnectError {
    reason: JoinFailure,
    // A failed request may have created an unobserved target.
    verified: bool,
}

struct AccountDriver {
    browser: Browser,
    key: RunKey,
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
        profile,
        setup: PathBuf::from("/run/callperch-setup"),
    };
    let factory = browser.clone();
    let health_probe = browser.clone();
    let result = serve(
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
            phase: Phase::Idle,
        },
    )
    .await;
    let runtime = Arc::try_unwrap(browser.runtime)
        .map_err(|_| io::Error::other("account browser cleanup unverified"))?
        .into_inner();
    let closed = runtime.close().await;
    result.and(closed)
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
        let active = match task.await {
            Ok(Ok(active)) => active,
            Ok(Err(error)) => {
                self.phase = if error.verified {
                    Phase::Reaped
                } else {
                    Phase::Unverified
                };
                return Err(error.reason.into());
            }
            Err(_) => {
                self.phase = Phase::Unverified;
                return Err(JoinFailure::BrowserLaunchFailed.into());
            }
        };
        let guest = AccountGuest {
            page: Some(AccountPage::new(active.page.clone(), route, identity)),
        };
        self.phase = Phase::Active(active);
        Ok(guest)
    }

    fn reap(&mut self) -> bool {
        match std::mem::replace(&mut self.phase, Phase::Unverified) {
            Phase::Idle | Phase::Reaped => {
                self.phase = Phase::Reaped;
                true
            }
            Phase::Connecting(connector) => {
                let browser = self.browser.clone();
                self.phase = Phase::Reaping(tokio::spawn(async move {
                    match connector.await {
                        Ok(Ok(active)) => browser.retire(active).await,
                        Ok(Err(error)) => error.verified,
                        Err(_) => false,
                    }
                }));
                false
            }
            Phase::Active(active) => {
                let browser = self.browser.clone();
                self.phase =
                    Phase::Reaping(tokio::spawn(async move { browser.retire(active).await }));
                false
            }
            Phase::Reaping(mut task) => {
                use futures_util::FutureExt;
                match (&mut task).now_or_never() {
                    Some(Ok(true)) => {
                        self.phase = Phase::Reaped;
                        true
                    }
                    Some(_) => false,
                    None => {
                        self.phase = Phase::Reaping(task);
                        false
                    }
                }
            }
            Phase::Unverified => false,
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

    async fn acquire(&self) -> Result<Active, ConnectError> {
        let runtime = self.runtime.lock().await;
        if !runtime.healthy() {
            return Err(ConnectError {
                reason: JoinFailure::BrowserLaunchFailed,
                verified: false,
            });
        }
        let (page, target) = runtime.open_capture().await.map_err(|_| ConnectError {
            reason: JoinFailure::BrowserLaunchFailed,
            verified: false,
        })?;
        let active = Active { page, target };
        if runtime.activate(&active.target).await.is_err() {
            drop(runtime);
            let verified = self.retire(active).await;
            return Err(ConnectError {
                reason: JoinFailure::BrowserLaunchFailed,
                verified,
            });
        }
        Ok(active)
    }

    async fn retire(&self, active: Active) -> bool {
        let runtime = self.runtime.lock().await;
        runtime.retire_capture(active.target).await.is_ok()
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
