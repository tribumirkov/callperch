//! Page control for one disposable guest tab on a dedicated, deployment-owned
//! Chromium. Isolate the browser and its private, unauthenticated CDP network.
//! Use a full endpoint from deployment. The adapter grants no permissions.
//! Callers own phase deadlines and should drop the session on cancellation.
//! The provider DOM profiles require consented live verification.

use std::{future::Future, net::IpAddr, time::Duration};

use chromiumoxide::{
    Browser, Page,
    cdp::browser_protocol::{
        page::{
            AddScriptToEvaluateOnNewDocumentParams, CreateIsolatedWorldParams, FrameId,
            NavigateParams,
        },
        target::{CreateBrowserContextParams, CreateTargetParams},
    },
    cdp::js_protocol::runtime::{
        CallArgument, CallFunctionOnParams, EvaluateParams, ExecutionContextId, ReleaseObjectParams,
    },
    error::CdpError,
    handler::HandlerConfig,
};
use futures_util::{Stream, StreamExt};
use http::Uri;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    task::JoinHandle,
    time::{sleep, timeout},
};
use tracing::{instrument::WithSubscriber, subscriber::NoSubscriber};

pub(crate) mod audio;
mod teams;

#[cfg(all(test, unix))]
pub(crate) use audio::FrameSpeaker;
pub use audio::{AudioBatch, AudioFrame, PCM_SAMPLE_RATE};

use super::{
    Action, Decision, Failure, Node, Progress, Role, Snapshot, decide_surface, validate_navigation,
};
use crate::meeting_link::MeetingLink;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const INITIAL_NAVIGATION_TIMEOUT: Duration = Duration::from_secs(18);
const DOCUMENT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const SCRIPT: &str = include_str!("chromium/guest.js");
const DOCUMENT_READY: &str = "function () { return location.href !== 'about:blank' && document.body !== null && document.readyState !== 'loading'; }";
const WAITING: Step = Step {
    decision: Decision::Wait,
    dispatched: None,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PageError {
    InvalidEndpoint,
    Timeout,
    SessionLost,
    DocumentReplaced,
    NavigationFailed,
    InvalidEvidence,
    AudioUnavailable,
    InvalidAudio,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Step {
    pub decision: Decision,
    /// Set only after the matching visible action was dispatched.
    pub dispatched: Option<Action>,
}

pub struct ChromiumGuest {
    session: Option<Session>,
    meeting: MeetingLink,
    name: String,
    progress: Progress,
    pending: Option<Action>,
    audio: Option<audio::Audio>,
    teams_handoff: Option<teams::Handoff>,
}

struct Session {
    _connection: Connection,
    page: Page,
    frame: FrameId,
    audio_key: String,
}

struct Connection(JoinHandle<()>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl ChromiumGuest {
    /// Connect to a full browser WebSocket URL supplied by deployment. Use a
    /// loopback, RFC 1918 or IPv6 ULA address and an explicit port.
    pub async fn connect(
        endpoint: &str,
        meeting: MeetingLink,
        name: String,
    ) -> Result<Self, PageError> {
        validate_endpoint(endpoint)?;
        let config = HandlerConfig {
            ignore_https_errors: false,
            ignore_invalid_messages: false,
            viewport: None,
            // The controller bounds each command separately. The driver must
            // allow the initial provider request to use its navigation budget.
            request_timeout: INITIAL_NAVIGATION_TIMEOUT,
            ..HandlerConfig::default()
        };
        let (browser, handler) = command(Browser::connect_with_config(endpoint, config)).await?;
        let connection = Connection(tokio::spawn(
            drive_browser(handler).with_subscriber(NoSubscriber::default()),
        ));
        let context = command(browser.execute(CreateBrowserContextParams {
            dispose_on_detach: Some(true),
            ..Default::default()
        }))
        .await?
        .result
        .browser_context_id;
        let mut target = CreateTargetParams::new("about:blank");
        target.browser_context_id = Some(context);
        let page = command(browser.new_page(target)).await?;
        let teams_handoff = teams::Handoff::new(&meeting);
        let mut key = [0; 32];
        SystemRandom::new()
            .fill(&mut key)
            .map_err(|_| PageError::AudioUnavailable)?;
        let audio_key = key
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let path = meeting.as_str().split('?').next().expect("validated URL");
        let source = format!(
            "{}({}, {}, {}, {});",
            include_str!("chromium/audio.js").trim_end(),
            json!(path),
            json!(audio_key),
            json!(include_str!("chromium/audio-worklet.js")),
            json!(teams_handoff.as_ref().map(teams::Handoff::passcode)),
        );
        command(page.execute(AddScriptToEvaluateOnNewDocumentParams::new(source))).await?;
        let navigation = command_with_timeout(
            INITIAL_NAVIGATION_TIMEOUT,
            page.execute(NavigateParams::new(meeting.as_str())),
        )
        .await?
        .result;
        if navigation.error_text.is_some() || navigation.is_download == Some(true) {
            return Err(PageError::NavigationFailed);
        }
        let session = Session {
            _connection: connection,
            page,
            frame: navigation.frame_id,
            audio_key,
        };
        wait_for_document(|| document_ready(&session)).await?;
        Ok(Self {
            session: Some(session),
            meeting,
            name,
            progress: Progress::Preparing,
            pending: None,
            audio: None,
            teams_handoff,
        })
    }

    /// Observe once and dispatch at most one policy action. A lost session,
    /// timeout or cancelled step closes the connection and is never retried.
    pub async fn step(&mut self) -> Result<Step, PageError> {
        let session = self.session.take().ok_or(PageError::SessionLost)?;
        let step = self.step_inner(&session).await?;
        if !matches!(
            step.decision,
            Decision::Fail(_) | Decision::Ended | Decision::Removed
        ) {
            self.session = Some(session);
        }
        Ok(step)
    }

    /// Start collection after a successful admission step. The caller derives
    /// the sample limit from its capture budget and owns the hard stop timer.
    /// Dropping the guest or cancelling an in-flight CDP call ends the session.
    pub async fn start_audio(&mut self, sample_limit: u64) -> Result<(), PageError> {
        let audio = self.audio.as_mut().ok_or(PageError::AudioUnavailable)?;
        let session = self.session.take().ok_or(PageError::SessionLost)?;
        audio
            .start(&session.page, &session.audio_key, sample_limit)
            .await?;
        self.session = Some(session);
        Ok(())
    }

    /// Take one bounded batch from the admitted document. A malformed batch
    /// or interrupted collection drops the session without returning any PCM.
    pub async fn read_audio(&mut self) -> Result<AudioBatch, PageError> {
        let audio = self.audio.as_mut().ok_or(PageError::AudioUnavailable)?;
        let session = self.session.take().ok_or(PageError::SessionLost)?;
        let batch = audio.read(&session.page, &session.audio_key).await?;
        self.session = Some(session);
        Ok(batch)
    }

    async fn step_inner(&mut self, session: &Session) -> Result<Step, PageError> {
        let teams_preparing = self.teams_handoff.is_some() && self.progress == Progress::Preparing;
        // A provider redirect may replace a document between read-only CDP
        // commands. The next step can obtain a fresh observation. An error
        // during a mutation still ends the session.
        let context = match isolated_world(session).await {
            Err(PageError::DocumentReplaced) if teams_preparing => return Ok(WAITING),
            result => result?,
        };
        let original = self
            .meeting
            .as_str()
            .split('?')
            .next()
            .expect("validated URL");
        let mut path = original;
        let mut teams_url = None;
        if let Some(handoff) = &mut self.teams_handoff {
            let location = match call_function(
                session,
                context,
                "function () { return location.href; }",
                [],
            )
            .await
            {
                Err(PageError::DocumentReplaced) if teams_preparing => return Ok(WAITING),
                result => result?,
            };
            let url = location.as_str().ok_or(PageError::InvalidEvidence)?;
            match handoff.route(&self.meeting, url) {
                Ok(teams::Route::Handoff) if teams_preparing => return Ok(WAITING),
                Ok(teams::Route::Light) => path = teams::LIGHT_URL,
                Ok(teams::Route::Original) => {}
                Ok(teams::Route::Handoff) => {
                    return Ok(Step {
                        decision: Decision::Fail(Failure::UnsupportedNavigation),
                        dispatched: None,
                    });
                }
                Err(failure) => {
                    return Ok(Step {
                        decision: Decision::Fail(failure),
                        dispatched: None,
                    });
                }
            }
            teams_url = Some(location);
        }

        // Bind the controller to the document before collecting admission
        // evidence. A cross-document navigation invalidates the CDP object.
        let control = if self.progress == Progress::EntrySubmitted {
            let mut probe = EvaluateParams::new("this.__callperchAudio");
            probe.silent = Some(true);
            command(session.page.execute(probe))
                .await?
                .result
                .result
                .object_id
        } else {
            None
        };
        let observation = match evaluate(session, context, [json!(path)]).await {
            Err(PageError::DocumentReplaced) if teams_preparing => return Ok(WAITING),
            result => result?,
        };
        let evidence: Evidence =
            Evidence::deserialize(&observation).map_err(|_| PageError::InvalidEvidence)?;
        let decision = if let Some(url) = teams_url {
            if url.as_str() != Some(&evidence.url) {
                return Ok(Step {
                    decision: Decision::Fail(Failure::UnsupportedNavigation),
                    dispatched: None,
                });
            }
            evidence.decide_on_surface(
                &self.meeting,
                &self.name,
                self.progress,
                path == teams::LIGHT_URL,
            )?
        } else {
            evidence.decide(&self.meeting, &self.name, self.progress)?
        };
        let mut step = Step {
            decision,
            dispatched: None,
        };

        if let Decision::Prejoin(Some(target)) = decision
            && self.pending != Some(target.action)
        {
            let action = match target.action {
                Action::ContinueInBrowser => "continue",
                Action::ContinueWithoutDevices => "decline_devices",
                Action::SetName => "name",
                Action::TurnCameraOff | Action::TurnMicrophoneOff => "device",
                Action::SubmitEntry => "submit",
            };
            let name = (target.action == Action::SetName).then_some(self.name.as_str());
            let result = evaluate(
                session,
                context,
                [
                    json!(path),
                    json!(target.node_index),
                    json!(action),
                    json!(name),
                    observation,
                ],
            )
            .await?;
            match result {
                Value::Bool(true) => {
                    self.pending = Some(target.action);
                    step.dispatched = self.pending;
                    if target.action == Action::SubmitEntry {
                        self.progress = Progress::EntrySubmitted;
                    }
                }
                Value::Bool(false) => step.decision = Decision::Wait,
                Value::String(url) => {
                    let failure = validate_navigation(&self.meeting, &url)
                        .err()
                        .unwrap_or(Failure::InvalidEvidence);
                    step.decision = Decision::Fail(failure);
                }
                _ => return Err(PageError::InvalidEvidence),
            }
        } else if !matches!(
            decision,
            Decision::Fail(_) | Decision::Ended | Decision::Removed
        ) {
            evaluate(session, context, [json!(path), Value::Null]).await?;
        }
        if decision == Decision::Admitted && self.progress == Progress::EntrySubmitted {
            self.audio = control.map(|object| audio::Audio::admitted(object, evidence.url));
            self.progress = Progress::InCall;
        } else if let Some(object) = control {
            command(session.page.execute(ReleaseObjectParams::new(object))).await?;
        }
        Ok(step)
    }
}

async fn isolated_world(session: &Session) -> Result<ExecutionContextId, PageError> {
    let mut world = CreateIsolatedWorldParams::new(session.frame.clone());
    world.world_name = Some("callperch-guest".into());
    Ok(command(session.page.execute(world))
        .await?
        .result
        .execution_context_id)
}

async fn document_ready(session: &Session) -> Result<bool, PageError> {
    let context = isolated_world(session).await?;
    call_function(session, context, DOCUMENT_READY, [])
        .await?
        .as_bool()
        .ok_or(PageError::InvalidEvidence)
}

async fn wait_for_document<F: Future<Output = Result<bool, PageError>>>(
    mut probe: impl FnMut() -> F,
) -> Result<(), PageError> {
    timeout(INITIAL_NAVIGATION_TIMEOUT, async {
        loop {
            match probe().await {
                Ok(true) => return Ok(()),
                // Navigation can replace the execution context while it loads.
                Ok(false) | Err(PageError::DocumentReplaced) => sleep(DOCUMENT_POLL_INTERVAL).await,
                Err(error) => return Err(error),
            }
        }
    })
    .await
    .map_err(|_| PageError::Timeout)?
}

pub(crate) async fn drive_browser(mut events: impl Stream<Item = Result<(), CdpError>> + Unpin) {
    while let Some(event) = events.next().await {
        match event {
            Ok(()) => {}
            // Chromium can add request metadata that the driver's CDP schema
            // cannot decode. The guest adapter does not use this notification.
            Err(CdpError::InvalidMessage(raw, _)) if is_request_metadata(&raw) => {}
            Err(_) => break,
        }
    }
}

fn is_request_metadata(raw: &str) -> bool {
    let Ok(Value::Object(message)) = serde_json::from_str(raw) else {
        return false;
    };
    message.get("method").and_then(Value::as_str) == Some("Network.requestWillBeSentExtraInfo")
        && !message.contains_key("id")
        && message.get("params").is_some_and(Value::is_object)
        && message
            .get("sessionId")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
}

pub(crate) async fn command<T>(
    future: impl Future<Output = Result<T, CdpError>>,
) -> Result<T, PageError> {
    command_with_timeout(COMMAND_TIMEOUT, future).await
}

async fn command_with_timeout<T>(
    limit: Duration,
    future: impl Future<Output = Result<T, CdpError>>,
) -> Result<T, PageError> {
    // The driver traces raw CDP traffic, including malformed messages.
    timeout(limit, future.with_subscriber(NoSubscriber::default()))
        .await
        .map_err(|_| PageError::Timeout)?
        .map_err(|error| match error {
            CdpError::Timeout => PageError::Timeout,
            CdpError::Chrome(error)
                if error.code == -32000
                    && error.message == "Cannot find context with specified id" =>
            {
                PageError::DocumentReplaced
            }
            _ => PageError::SessionLost,
        })
}

async fn evaluate(
    session: &Session,
    context: ExecutionContextId,
    arguments: impl IntoIterator<Item = Value>,
) -> Result<Value, PageError> {
    call_function(session, context, SCRIPT, arguments).await
}

async fn call_function(
    session: &Session,
    context: ExecutionContextId,
    function: &str,
    arguments: impl IntoIterator<Item = Value>,
) -> Result<Value, PageError> {
    let mut call = CallFunctionOnParams::new(function);
    call.execution_context_id = Some(context);
    self::call(&session.page, call, arguments).await
}

async fn call(
    page: &Page,
    mut call: CallFunctionOnParams,
    arguments: impl IntoIterator<Item = Value>,
) -> Result<Value, PageError> {
    call.arguments = Some(
        arguments
            .into_iter()
            .map(|value| CallArgument {
                value: Some(value),
                unserializable_value: None,
                object_id: None,
            })
            .collect(),
    );
    call.silent = Some(true);
    call.return_by_value = Some(true);
    let response = command(page.execute(call)).await?.result;
    if response.exception_details.is_some() {
        return Err(PageError::InvalidEvidence);
    }
    response.result.value.ok_or(PageError::InvalidEvidence)
}

fn validate_endpoint(endpoint: &str) -> Result<(), PageError> {
    let invalid = PageError::InvalidEndpoint;
    if endpoint.len() > 512 || endpoint.contains('#') {
        return Err(invalid);
    }
    let uri: Uri = endpoint.parse().map_err(|_| invalid)?;
    let host = uri.host().ok_or(invalid)?;
    let ip: IpAddr = host.trim_matches(['[', ']']).parse().map_err(|_| invalid)?;
    let private = match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
    };
    let id = uri
        .path()
        .strip_prefix("/devtools/browser/")
        .ok_or(invalid)?;
    if uri.scheme_str() != Some("ws")
        || uri
            .authority()
            .is_none_or(|authority| authority.as_str().contains('@'))
        || uri.port_u16().is_none_or(|port| port == 0)
        || uri.query().is_some()
        || !private
        || id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(invalid);
    }
    Ok(())
}

#[derive(Deserialize)]
struct Evidence {
    url: String,
    nodes: Option<Vec<ObservedNode>>,
}

#[derive(Deserialize)]
struct ObservedNode {
    role: ObservedRole,
    label: String,
    enabled: bool,
    value: Option<String>,
    checked: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ObservedRole {
    Button,
    Textbox,
    Switch,
    Status,
    Alert,
}

impl Evidence {
    fn decide(
        &self,
        meeting: &MeetingLink,
        name: &str,
        progress: Progress,
    ) -> Result<Decision, PageError> {
        if let Err(failure) = validate_navigation(meeting, &self.url) {
            return Ok(Decision::Fail(failure));
        }
        self.decide_on_surface(meeting, name, progress, false)
    }

    fn decide_on_surface(
        &self,
        meeting: &MeetingLink,
        name: &str,
        progress: Progress,
        allow_locked_devices: bool,
    ) -> Result<Decision, PageError> {
        let nodes: Vec<_> = self
            .nodes
            .as_ref()
            .ok_or(PageError::InvalidEvidence)?
            .iter()
            .map(|node| Node {
                role: match node.role {
                    ObservedRole::Button => Role::Button,
                    ObservedRole::Textbox => Role::Textbox,
                    ObservedRole::Switch => Role::Switch,
                    ObservedRole::Status => Role::Status,
                    ObservedRole::Alert => Role::Alert,
                },
                label: &node.label,
                enabled: node.enabled,
                value: node.value.as_deref(),
                checked: node.checked,
            })
            .collect();
        let snapshot = Snapshot::new(&self.url, &nodes).map_err(|_| PageError::InvalidEvidence)?;
        let decision = decide_surface(meeting, name, progress, &snapshot, allow_locked_devices);
        // Unrecognized projected controls/messages are incomplete evidence. Preserve
        // typed policy failures such as identity required and admission denied.
        if !matches!(decision, Decision::Fail(_)) {
            let cues = super::cues::profile(meeting.provider());
            if nodes.iter().any(|node| {
                cues.surface(node).is_none()
                    && !cues.camera.matches(node)
                    && !cues.microphone.matches(node)
            }) {
                return Ok(Decision::Fail(Failure::InvalidEvidence));
            }
        }
        Ok(decision)
    }
}

#[cfg(test)]
mod tests;
