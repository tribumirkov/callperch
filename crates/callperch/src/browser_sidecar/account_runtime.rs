use std::{
    collections::{HashMap, HashSet},
    io,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use chromiumoxide::{
    Browser, BrowserConfig, Page,
    cdp::browser_protocol::{
        browser::{PermissionDescriptor, PermissionSetting, SetPermissionParams},
        page::{EnableParams as EnablePage, NavigateParams},
        target::{
            ActivateTargetParams, CloseTargetParams, EventTargetCreated, EventTargetDestroyed,
            EventTargetInfoChanged, GetTargetsParams, TargetId, TargetInfo,
        },
    },
    listeners::EventStream,
};
use futures_util::{Stream, stream::poll_fn};
use tokio::{
    sync::Notify,
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use tracing::{instrument::WithSubscriber, subscriber::NoSubscriber};

use crate::guest::chromium::drive_browser;

const MEET_HOME: &str = "https://meet.google.com/";
const TEAMS_HOME: &str = "https://teams.live.com/v2/";
const CHROME: &str = "/usr/bin/google-chrome-stable";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const RETIRE_POLL: Duration = Duration::from_millis(25);
const MAX_TARGET_EVIDENCE: usize = 4096;

pub(super) struct CaptureTarget(TargetId);

#[derive(Default)]
pub(super) struct NamespaceRetirement(Notify);

impl NamespaceRetirement {
    pub(super) async fn supervise(
        &self,
        control: impl Future<Output = io::Result<()>>,
    ) -> io::Result<()> {
        tokio::select! {
            biased;
            // Returning from the non-root PID 1 tears down Chrome and its
            // descendants, even when CDP still responds. Skip graceful CDP
            // shutdown on this path so another command cannot delay exit.
            () = self.0.notified() => Err(io::Error::other("account browser cleanup unverified; retire namespace")),
            result = control => result,
        }
    }

    pub(super) async fn verify_cleanup(
        &self,
        by: Instant,
        proof: impl Future<Output = Result<(), ()>>,
    ) -> bool {
        if super::before(by, proof).await == Some(Ok(())) {
            return true;
        }
        self.request();
        false
    }

    pub(super) fn request(&self) {
        self.0.notify_one();
    }
}

pub(super) struct AccountRuntime {
    browser: Browser,
    events: JoinHandle<()>,
    discovery: Arc<Mutex<Discovery>>,
}

impl AccountRuntime {
    pub(super) async fn start(profile: &Path) -> io::Result<Self> {
        // Chromiumoxide's generic automation defaults include a basic key
        // store and weakened browser protections. Set only what is needed here.
        let config = BrowserConfig::builder()
            .chrome_executable(CHROME)
            .user_data_dir(profile)
            .with_head()
            .disable_default_args()
            .respect_https_errors()
            .surface_invalid_messages()
            .launch_timeout(Duration::from_secs(25))
            .request_timeout(REQUEST_TIMEOUT)
            .window_size(1400, 860)
            .viewport(None)
            .arg(("remote-debugging-address", "127.0.0.1"))
            .arg(("password-store", "gnome-libsecret"))
            .arg(("lang", "en-US"))
            .args(["no-first-run", "no-default-browser-check"])
            .build()
            .map_err(|_| io::Error::other("invalid account browser configuration"))?;
        let (browser, mut handler) = Browser::launch(config)
            .await
            .map_err(|_| io::Error::other("account browser failed to start"))?;
        let discovery = Arc::new(Mutex::new(Discovery::default()));
        let observed = Arc::clone(&discovery);
        let handler = poll_fn(move |cx| {
            let mut observed = observed.lock().unwrap();
            let result = Pin::new(&mut handler).poll_next(cx);
            // Fold events through the response into the history before the
            // command caller can inspect it. Flush even when no tabs remain.
            handler.event_listeners_mut().poll(cx);
            observed.poll(cx);
            result
        });
        let events = tokio::spawn(drive_browser(handler).with_subscriber(NoSubscriber::default()));
        let runtime = Self {
            browser,
            events,
            discovery,
        };
        if let Err(error) = runtime.sandbox_ready().await {
            runtime.close().await?;
            return Err(error);
        }
        if let Err(error) = runtime.open_setup_tabs().await {
            runtime.close().await?;
            return Err(error);
        }
        if runtime.discover_capture_targets().await.is_err() {
            runtime.close().await?;
            return Err(io::Error::other("account browser target discovery failed"));
        }
        Ok(runtime)
    }

    async fn discover_capture_targets(&self) -> Result<(), ()> {
        let streams = TargetEvents {
            created: self.browser.event_listener().await.map_err(|_| ())?,
            changed: self.browser.event_listener().await.map_err(|_| ())?,
            destroyed: self.browser.event_listener().await.map_err(|_| ())?,
        };
        self.discovery.lock().unwrap().streams = Some(streams);
        Ok(())
    }

    async fn sandbox_ready(&self) -> io::Result<()> {
        let page = timeout(REQUEST_TIMEOUT, self.browser.new_page("about:blank"))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| io::Error::other("account browser sandbox target unavailable"))?;
        let target = page.target_id().clone();
        timeout(REQUEST_TIMEOUT, async {
            page.execute(EnablePage::default()).await.map_err(|_| ())?;
            let navigation = page
                .execute(NavigateParams::new("chrome://sandbox/"))
                .await
                .map_err(|_| ())?;
            if navigation.result.error_text.is_some() {
                return Err(());
            }
            loop {
                let mut request = chromiumoxide::cdp::js_protocol::runtime::EvaluateParams::new(
                    "document.body?.innerText || ''",
                );
                request.return_by_value = Some(true);
                if let Ok(response) = page.execute(request).await
                    && let Some(status) = response
                        .result
                        .result
                        .value
                        .as_ref()
                        .and_then(|value| value.as_str())
                {
                    let facts = status.split_whitespace().collect::<Vec<_>>().join(" ");
                    if facts.contains("PID namespaces Yes")
                        && facts.contains("Seccomp-BPF sandbox Yes")
                    {
                        return Ok(());
                    }
                }
                sleep(RETIRE_POLL).await;
            }
        })
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| io::Error::other("account browser sandbox check failed"))?;
        timeout(REQUEST_TIMEOUT, async {
            self.browser.request_close(&target).await;
            loop {
                if !self
                    .browser
                    .targets()
                    .await?
                    .iter()
                    .any(|info| info.target_id == target)
                {
                    return Ok::<(), ()>(());
                }
                sleep(RETIRE_POLL).await;
            }
        })
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| io::Error::other("account browser sandbox target did not close"))
    }

    async fn open_setup_tabs(&self) -> io::Result<()> {
        for origin in ["https://meet.google.com", "https://teams.live.com"] {
            for device in ["camera", "microphone", "window-management"] {
                let mut command = SetPermissionParams::new(
                    PermissionDescriptor::new(device),
                    PermissionSetting::Denied,
                );
                command.origin = Some(origin.into());
                self.browser
                    .execute(command)
                    .await
                    .map_err(|_| io::Error::other("account browser permission setup failed"))?;
            }
        }
        self.open_setup_page(TEAMS_HOME)
            .await
            .map_err(|_| io::Error::other("account browser could not open Teams setup"))?;
        self.open_setup_page(MEET_HOME)
            .await
            .map_err(|_| io::Error::other("account browser could not open Meet setup"))?;
        Ok(())
    }

    async fn open_setup_page(&self, url: &str) -> Result<Page, ()> {
        let page = self.browser.new_page("about:blank").await.map_err(|_| ())?;
        // Startup opens the sign-in targets even if a provider is temporarily
        // unreachable. API readiness does not require valid account sessions.
        let _ = page
            .execute(NavigateParams::new(url))
            .await
            .map_err(|_| ())?;
        Ok(page)
    }

    pub(super) async fn open_capture(&self) -> Result<(Page, CaptureTarget), ()> {
        self.discovery.lock().unwrap().begin()?;
        // If the create or its acknowledgement fails, keep the capture
        // outstanding. CDP may already have created a tab with an unknown ID.
        let page = timeout(REQUEST_TIMEOUT, self.browser.new_page("about:blank"))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        let target = self.discovery.lock().unwrap().bind(page.target_id())?;
        Ok((page, target))
    }

    pub(super) async fn activate(&self, target: &CaptureTarget) -> Result<(), ()> {
        self.browser
            .execute(ActivateTargetParams::new(target.0.clone()))
            .await
            .map_err(|_| ())?;
        Ok(())
    }

    pub(super) async fn retire_capture(&self, target: CaptureTarget) -> Result<(), ()> {
        retire_targets(&self.browser, &self.discovery, target).await
    }

    pub(super) fn healthy(&self) -> bool {
        !self.events.is_finished()
    }

    pub(super) async fn close(mut self) -> io::Result<()> {
        let _ = self.browser.close().await;
        let result = tokio::time::timeout(Duration::from_secs(5), self.browser.wait()).await;
        if !matches!(result, Ok(Ok(Some(_)))) {
            self.browser
                .kill()
                .await
                .ok_or_else(|| io::Error::other("account browser process unavailable"))??;
        }
        self.events.abort();
        Ok(())
    }
}

struct TargetEvents {
    created: EventStream<EventTargetCreated>,
    changed: EventStream<EventTargetInfoChanged>,
    destroyed: EventStream<EventTargetDestroyed>,
}

#[derive(Default)]
struct Discovery {
    streams: Option<TargetEvents>,
    capture: Option<CaptureHistory>,
}

impl Discovery {
    fn begin(&mut self) -> Result<(), ()> {
        if self.streams.is_none() || self.capture.is_some() {
            return Err(());
        }
        self.capture = Some(CaptureHistory::default());
        Ok(())
    }

    fn bind(&mut self, target: &TargetId) -> Result<CaptureTarget, ()> {
        let capture = self.capture.as_mut().ok_or(())?;
        if capture.incomplete || capture.root.is_some() || !capture.created.contains(target) {
            return Err(());
        }
        capture.root = Some(target.clone());
        Ok(CaptureTarget(target.clone()))
    }

    fn poll(&mut self, cx: &mut Context<'_>) {
        let Some(streams) = &mut self.streams else {
            return;
        };
        let mut capture = self.capture.as_mut();
        let created = drain(&mut streams.created, cx, |event| {
            if let Some(capture) = capture.as_deref_mut() {
                capture.created(&event.target_info);
            }
        });
        let changed = drain(&mut streams.changed, cx, |event| {
            if let Some(capture) = capture.as_deref_mut() {
                capture.observe(&event.target_info);
            }
        });
        let destroyed = drain(&mut streams.destroyed, cx, |event| {
            if let Some(capture) = capture.as_deref_mut() {
                capture.destroyed(&event.target_id);
            }
        });
        if !(created && changed && destroyed) {
            self.streams = None;
            if let Some(capture) = capture {
                capture.incomplete = true;
            }
        }
    }

    fn retirement(&mut self, root: &CaptureTarget, live: &[TargetInfo]) -> Result<Retirement, ()> {
        let capture = self.capture.as_mut().ok_or(())?;
        if capture.root.as_ref() != Some(&root.0) {
            return Err(());
        }
        let remaining = capture.remaining(&root.0, live)?;
        if matches!(remaining, Retirement::Verified) {
            self.capture = None;
        }
        Ok(remaining)
    }
}

fn drain<T>(
    stream: &mut (impl Stream<Item = Arc<T>> + Unpin),
    cx: &mut Context<'_>,
    mut observe: impl FnMut(Arc<T>),
) -> bool {
    loop {
        match Pin::new(&mut *stream).poll_next(cx) {
            Poll::Ready(Some(event)) => observe(event),
            Poll::Ready(None) => return false,
            Poll::Pending => return true,
        }
    }
}

#[derive(Default)]
struct CaptureHistory {
    root: Option<TargetId>,
    created: HashSet<TargetId>,
    destroyed: HashSet<TargetId>,
    openers: HashMap<TargetId, HashSet<TargetId>>,
    opener_evidence: HashSet<TargetId>,
    unresolved: HashSet<TargetId>,
    evidence_count: usize,
    incomplete: bool,
}

impl CaptureHistory {
    fn created(&mut self, info: &TargetInfo) {
        if self.incomplete {
            return;
        }
        self.evidence_count += usize::from(self.created.insert(info.target_id.clone()));
        self.observe(info);
    }

    fn destroyed(&mut self, target: &TargetId) {
        if !self.incomplete {
            self.evidence_count += usize::from(self.destroyed.insert(target.clone()));
            self.check_limit();
        }
    }

    fn observe(&mut self, info: &TargetInfo) {
        if self.incomplete {
            return;
        }
        if let Some(opener) = &info.opener_id {
            let children = self.openers.entry(opener.clone()).or_default();
            self.evidence_count += usize::from(children.insert(info.target_id.clone()));
            self.opener_evidence.insert(info.target_id.clone());
            self.unresolved.remove(&info.target_id);
        } else if info.opener_frame_id.is_some()
            && self.created.contains(&info.target_id)
            && !self.opener_evidence.contains(&info.target_id)
        {
            self.unresolved.insert(info.target_id.clone());
        }
        self.check_limit();
    }

    fn check_limit(&mut self) {
        self.incomplete |= self.evidence_count > MAX_TARGET_EVIDENCE;
    }

    fn remaining(&mut self, root: &TargetId, live: &[TargetInfo]) -> Result<Retirement, ()> {
        for info in live {
            self.observe(info);
        }
        if self.incomplete {
            return Err(());
        }
        // An opener can close before cleanup, causing Chrome to omit it or
        // report a different live ancestor. Keep all observed opener links.
        let mut owned = HashSet::from([root.clone()]);
        let mut parents = vec![root];
        while let Some(parent) = parents.pop() {
            if let Some(children) = self.openers.get(parent) {
                parents.extend(
                    children
                        .iter()
                        .filter(|child| owned.insert((*child).clone())),
                );
            }
        }
        let mut live_owned = Vec::new();
        let mut has_idle_tab = false;
        for info in live {
            if owned.contains(&info.target_id) {
                live_owned.push(info.target_id.clone());
            } else if info.r#type == "page"
                && info.subtype.is_none()
                && !self.destroyed.contains(&info.target_id)
                && !self.unresolved.contains(&info.target_id)
            {
                has_idle_tab = true;
            }
        }
        // A new target with only an opener frame ID may have lost its opener
        // before discovery. Keep the slot fenced until destruction or
        // namespace retirement.
        if live_owned.is_empty()
            && owned.is_subset(&self.destroyed)
            && self.unresolved.is_subset(&self.destroyed)
        {
            Ok(Retirement::Verified)
        } else if !has_idle_tab && !live_owned.is_empty() {
            // Closing Chrome's last tab can exit the signed-in browser.
            Ok(Retirement::NeedsIdleTab)
        } else {
            Ok(Retirement::Pending(live_owned))
        }
    }
}

enum Retirement {
    Verified,
    NeedsIdleTab,
    Pending(Vec<TargetId>),
}

trait TargetCommands {
    fn targets(&self) -> impl Future<Output = Result<Vec<TargetInfo>, ()>> + Send;
    fn open_idle_tab(&self) -> impl Future<Output = Result<(), ()>> + Send;
    fn request_close(&self, target: &TargetId) -> impl Future<Output = ()> + Send;
}

impl TargetCommands for Browser {
    async fn targets(&self) -> Result<Vec<TargetInfo>, ()> {
        Ok(self
            .execute(GetTargetsParams::default())
            .await
            .map_err(|_| ())?
            .result
            .target_infos)
    }

    async fn open_idle_tab(&self) -> Result<(), ()> {
        self.new_page("about:blank")
            .await
            .map(|_| ())
            .map_err(|_| ())
    }

    async fn request_close(&self, target: &TargetId) {
        // Only destruction plus a fresh inventory proves closure, including
        // when Chrome rejects closing a target that already disappeared.
        let _ = self.execute(CloseTargetParams::new(target.clone())).await;
    }
}

async fn retire_targets(
    browser: &impl TargetCommands,
    discovery: &Mutex<Discovery>,
    root: CaptureTarget,
) -> Result<(), ()> {
    let mut opened_idle_tab = false;
    loop {
        let live = browser.targets().await?;
        let retirement = discovery.lock().unwrap().retirement(&root, &live)?;
        match retirement {
            Retirement::Verified => return Ok(()),
            Retirement::NeedsIdleTab => {
                if opened_idle_tab {
                    return Err(());
                }
                browser.open_idle_tab().await?;
                opened_idle_tab = true;
            }
            Retirement::Pending(targets) => {
                for target in targets {
                    browser.request_close(&target).await;
                }
            }
        }
        sleep(RETIRE_POLL).await;
    }
}

pub(super) fn startup_diagnostic(error: &io::Error) -> &'static str {
    match error.to_string().as_str() {
        "invalid account browser configuration" => "invalid configuration",
        "account browser failed to start" => "Chrome failed to start",
        "account browser sandbox check failed" => "sandbox verification failed",
        "account browser sandbox target unavailable" => "sandbox target unavailable",
        "account browser sandbox target did not close" => "sandbox target did not close",
        "account browser target discovery failed" => "capture target discovery failed",
        "account browser permission setup failed" => "permission setup failed",
        "account browser could not open Teams setup" => "Teams setup failed",
        "account browser could not open Meet setup" => "Meet setup failed",
        _ => "startup cleanup failed",
    }
}

#[cfg(test)]
mod tests;
