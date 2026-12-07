//! Exact, role-scoped cues for the guest policy.
//!
//! Documented guest entry:
//! - Meet: enter a name, then "Ask to join".
//!   https://support.google.com/meet/answer/9303069
//! - Teams: "Continue on this browser" if offered, then enter a name and
//!   select "Join now". Organizer policy can require sign-in or a passcode.
//!   https://support.microsoft.com/en-gb/teams/meetings/join-a-meeting-without-an-account-in-microsoft-teams
//!
//! The Chromium collector projects provider DOM observations into these cues.
//! Verify the supported layouts, device semantics, lifecycle evidence, and
//! Teams' browser handoff URL in consented calls before release.
//! An optional sign-in link on a guest form is distinct from an identity prompt.

use super::{Action, Node, Role, Surface};
use crate::meeting_link::MeetingProvider;

pub(super) struct Profile {
    browser: Option<&'static str>,
    without_devices: Option<&'static str>,
    name: &'static str,
    join: &'static str,
    pub camera: Device,
    pub microphone: Device,
    pub identity: &'static [&'static str],
    pub denied: &'static [&'static str],
    messages: &'static [(&'static str, Surface)],
}

pub(super) enum Device {
    ActionLabels {
        turn_on: &'static str,
        turn_off: &'static str,
    },
    Switch(&'static str),
}

impl Device {
    pub fn matches(&self, node: &Node<'_>) -> bool {
        match self {
            Self::ActionLabels { turn_on, turn_off } => {
                node.role == Role::Button && [*turn_on, *turn_off].contains(&node.label)
            }
            Self::Switch(label) => node.role == Role::Switch && node.label == *label,
        }
    }

    pub fn is_on(&self, node: &Node<'_>) -> Option<bool> {
        match self {
            Self::ActionLabels { turn_off, .. } if node.checked.is_none() => {
                Some(node.label == *turn_off)
            }
            Self::ActionLabels { .. } => None,
            Self::Switch(_) => node.checked,
        }
    }
}

impl Profile {
    pub fn entry_action(&self, node: &Node<'_>) -> Option<Action> {
        if node.role != Role::Button {
            return None;
        }
        if self.browser == Some(node.label) {
            return Some(Action::ContinueInBrowser);
        }
        (self.without_devices == Some(node.label)).then_some(Action::ContinueWithoutDevices)
    }

    pub fn name_field(&self, node: &Node<'_>) -> bool {
        node.role == Role::Textbox && node.label == self.name
    }

    pub fn submit(&self, node: &Node<'_>) -> bool {
        node.role == Role::Button && node.label == self.join
    }

    pub fn surface(&self, node: &Node<'_>) -> Option<Surface> {
        if self.entry_action(node).is_some() {
            Some(Surface::BrowserChoice)
        } else if self.name_field(node) || self.submit(node) {
            Some(Surface::Prejoin)
        } else if matches!(node.role, Role::Alert | Role::Status) {
            self.messages
                .iter()
                .find_map(|(label, surface)| (*label == node.label).then_some(*surface))
        } else {
            None
        }
    }
}

pub(super) fn profile(provider: MeetingProvider) -> &'static Profile {
    match provider {
        MeetingProvider::GoogleMeet => &MEET,
        MeetingProvider::MicrosoftTeams => &TEAMS,
    }
}

static MEET: Profile = Profile {
    browser: None,
    without_devices: None,
    name: "Your name",
    join: "Ask to join",
    camera: Device::ActionLabels {
        turn_on: "Turn on camera",
        turn_off: "Turn off camera",
    },
    microphone: Device::ActionLabels {
        turn_on: "Turn on microphone",
        turn_off: "Turn off microphone",
    },
    identity: &["Sign in to join this meeting", "Verify your identity"],
    denied: &["Your request to join was denied"],
    messages: &[
        ("Asking to join…", Surface::Lobby),
        ("You're in the meeting", Surface::Room),
        ("The meeting has ended", Surface::Ended),
        ("You were removed from the meeting", Surface::Removed),
        (
            "You lost your connection to the meeting",
            Surface::Disconnected,
        ),
    ],
};

static TEAMS: Profile = Profile {
    browser: Some("Continue on this browser"),
    without_devices: Some("Continue without audio or video"),
    name: "Enter name",
    join: "Join now",
    camera: Device::Switch("Camera"),
    microphone: Device::Switch("Microphone"),
    identity: &[
        "Sign in to join this meeting",
        "Enter the one-time passcode",
        "Verify your email address",
    ],
    denied: &["You weren't admitted to the meeting"],
    messages: &[
        (
            "Someone in the meeting should let you in soon",
            Surface::Lobby,
        ),
        ("You've joined the meeting", Surface::Room),
        ("This meeting has ended", Surface::Ended),
        ("You were removed from this meeting", Surface::Removed),
        (
            "You were disconnected from the meeting",
            Surface::Disconnected,
        ),
    ],
};
