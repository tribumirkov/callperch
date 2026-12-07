//! Decisions for visible, English-language guest surfaces. See `guest/cues.rs`
//! for the fixture profiles and the assumptions that need browser verification.

pub mod chromium;
mod cues;

use http::Uri;

use crate::meeting_link::MeetingLink;

const MAX_URL_BYTES: usize = 4096;
const MAX_NODES: usize = 64;
const MAX_LABEL_BYTES: usize = 256;
const MAX_NAME_BYTES: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Button,
    Textbox,
    Switch,
    Status,
    Alert,
}

/// One visible, top-level, provider-owned UI candidate. Collect control
/// candidates only from the active guest surface, and messages only from
/// provider status/alert surfaces. Exclude chat, roster, and meeting content.
#[derive(Clone, Copy)]
pub struct Node<'a> {
    pub role: Role,
    pub label: &'a str,
    pub enabled: bool,
    /// Current textbox value, if read successfully.
    pub value: Option<&'a str>,
    /// Explicit switch state, if read successfully.
    pub checked: Option<bool>,
}

/// One coherent observation. Keep raw inputs transient and out of logs.
/// The adapter must reject overflow and incomplete observations, with no
/// truncation or filtering that could conceal duplicates or blocking cues.
pub struct Snapshot<'a> {
    top_level_url: &'a str,
    nodes: &'a [Node<'a>],
}

impl<'a> Snapshot<'a> {
    pub fn new(top_level_url: &'a str, nodes: &'a [Node<'a>]) -> Result<Self, Failure> {
        if top_level_url.len() > MAX_URL_BYTES {
            return Err(Failure::UnsupportedNavigation);
        }
        if nodes.len() > MAX_NODES
            || nodes.iter().any(|node| {
                node.label.len() > MAX_LABEL_BYTES
                    || node.value.is_some_and(|value| value.len() > MAX_NAME_BYTES)
            })
        {
            return Err(Failure::InvalidEvidence);
        }
        Ok(Self {
            top_level_url,
            nodes,
        })
    }
}

/// Caller progress for this browser session. Advance to EntrySubmitted when
/// submission is dispatched, and to InCall only after an Admitted decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Progress {
    Preparing,
    EntrySubmitted,
    InCall,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    UnsupportedNavigation,
    IdentityRequired,
    AdmissionDenied,
    ConflictingEvidence,
    InvalidEvidence,
    InvalidName,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    ContinueInBrowser,
    ContinueWithoutDevices,
    SetName,
    TurnCameraOff,
    TurnMicrophoneOff,
    SubmitEntry,
}

/// Index into the exact snapshot candidate list used to make this decision.
/// The adapter retains the corresponding browser node handles transiently.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TargetedAction {
    pub action: Action,
    pub node_index: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    Wait,
    Prejoin(Option<TargetedAction>),
    Lobby,
    Admitted,
    Ended,
    Removed,
    /// An explicit connection-loss observation. The caller owns any grace period.
    Disconnected,
    Fail(Failure),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Surface {
    BrowserChoice,
    Prejoin,
    Lobby,
    Room,
    Ended,
    Removed,
    Disconnected,
}

/// Evaluate a fresh snapshot and emit at most one action. Actions target a
/// unique matching control in this observation. Before dispatch the adapter
/// must revalidate navigation, evidence and target against the current
/// document. Serialize actions and wait for the requested state to be
/// observed after a device toggle. SetName uses the configured value.
pub fn decide(
    meeting: &MeetingLink,
    name: &str,
    progress: Progress,
    snapshot: &Snapshot<'_>,
) -> Decision {
    use Decision::*;
    if let Err(failure) = validate_navigation(meeting, snapshot.top_level_url) {
        return Fail(failure);
    }
    decide_surface(meeting, name, progress, snapshot, false)
}

fn decide_surface(
    meeting: &MeetingLink,
    name: &str,
    progress: Progress,
    snapshot: &Snapshot<'_>,
    allow_locked_devices: bool,
) -> Decision {
    use Decision::*;

    let cues = cues::profile(meeting.provider());
    let mut surface = None;
    let mut conflict = false;
    let mut denied = false;
    for node in snapshot.nodes {
        if matches!(node.role, Role::Alert | Role::Status) {
            if cues.identity.contains(&node.label) {
                return Fail(Failure::IdentityRequired);
            }
            denied |= cues.denied.contains(&node.label);
        }
        if let Some(observed) = cues.surface(node) {
            conflict |= surface.is_some_and(|previous| previous != observed);
            surface = Some(observed);
        }
    }
    if denied {
        return Fail(Failure::AdmissionDenied);
    }
    if conflict {
        return Fail(Failure::ConflictingEvidence);
    }
    match (surface, progress) {
        (Some(Surface::BrowserChoice), Progress::Preparing) => Prejoin(
            unique(snapshot.nodes, |node| cues.entry_action(node).is_some())
                .and_then(|control| control.target(cues.entry_action(control.node)?)),
        ),
        (Some(Surface::Prejoin), Progress::Preparing) => {
            if name.trim().is_empty()
                || name.len() > MAX_NAME_BYTES
                || name.chars().any(char::is_control)
            {
                return Fail(Failure::InvalidName);
            }
            Prejoin(prejoin(cues, snapshot.nodes, name, allow_locked_devices))
        }
        (Some(Surface::Lobby), Progress::EntrySubmitted) => Lobby,
        (Some(Surface::Room), Progress::EntrySubmitted | Progress::InCall) => Admitted,
        (Some(Surface::Ended), Progress::InCall) => Ended,
        (Some(Surface::Removed), Progress::EntrySubmitted | Progress::InCall) => Removed,
        (Some(Surface::Disconnected), Progress::EntrySubmitted | Progress::InCall) => Disconnected,
        (None, _) | (Some(Surface::Prejoin), Progress::EntrySubmitted) => Wait,
        _ => Fail(Failure::ConflictingEvidence),
    }
}

fn validate_navigation(meeting: &MeetingLink, url: &str) -> Result<(), Failure> {
    if let Ok(uri) = url.parse::<Uri>()
        && uri.scheme_str() == Some("https")
        && let Some(authority) = uri.authority()
    {
        let host = authority.as_str();
        let host = host.strip_suffix(":443").unwrap_or(host);
        if [
            "accounts.google.com",
            "login.microsoftonline.com",
            "login.live.com",
        ]
        .iter()
        .any(|expected| host.eq_ignore_ascii_case(expected))
        {
            return Err(Failure::IdentityRequired);
        }
    }
    let current: MeetingLink = url.parse().map_err(|_| Failure::UnsupportedNavigation)?;
    // Keep the accepted meeting path and provider. Provider query updates
    // must still satisfy the existing meeting-link parser.
    if current.as_str().split('?').next() != meeting.as_str().split('?').next() {
        return Err(Failure::UnsupportedNavigation);
    }
    Ok(())
}

struct Control<'a> {
    index: usize,
    node: &'a Node<'a>,
}

impl Control<'_> {
    fn target(&self, action: Action) -> Option<TargetedAction> {
        self.node.enabled.then_some(TargetedAction {
            action,
            node_index: self.index,
        })
    }
}

fn unique<'a>(nodes: &'a [Node<'a>], matches: impl Fn(&Node<'_>) -> bool) -> Option<Control<'a>> {
    let mut candidates = nodes.iter().enumerate().filter(|(_, node)| matches(node));
    let (index, node) = candidates.next()?;
    candidates
        .next()
        .is_none()
        .then_some(Control { index, node })
}

fn prejoin(
    cues: &cues::Profile,
    nodes: &[Node<'_>],
    name: &str,
    allow_locked_devices: bool,
) -> Option<TargetedAction> {
    let field = unique(nodes, |node| cues.name_field(node))?;
    let camera = unique(nodes, |node| cues.camera.matches(node))?;
    let microphone = unique(nodes, |node| cues.microphone.matches(node))?;
    let submit = unique(nodes, |node| cues.submit(node))?;
    // Confirm explicit state on both controls before taking any action.
    let camera_on = cues.camera.is_on(camera.node)?;
    let microphone_on = cues.microphone.is_on(microphone.node)?;
    if !field.node.enabled
        || (!camera.node.enabled && (camera_on || !allow_locked_devices))
        || (!microphone.node.enabled && (microphone_on || !allow_locked_devices))
    {
        return None;
    }
    if camera_on {
        return camera.target(Action::TurnCameraOff);
    }
    if microphone_on {
        return microphone.target(Action::TurnMicrophoneOff);
    }
    if field.node.value? != name {
        return field.target(Action::SetName);
    }
    submit.target(Action::SubmitEntry)
}

#[cfg(test)]
mod tests;
