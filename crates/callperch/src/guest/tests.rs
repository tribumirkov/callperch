use super::*;

const GUEST: &str = "Fixture Guest";

struct Fixture {
    url: &'static str,
    name: &'static str,
    join: &'static str,
    camera: &'static str,
    mic: &'static str,
    lobby: &'static str,
    room: &'static str,
    ended: &'static str,
    removed: &'static str,
    disconnected: &'static str,
    identity: &'static str,
    denied: &'static str,
}

const MEET: Fixture = Fixture {
    url: "https://meet.google.com/abc-defg-hij",
    name: "Your name",
    join: "Ask to join",
    camera: "camera",
    mic: "microphone",
    lobby: "Asking to join…",
    room: "You're in the meeting",
    ended: "The meeting has ended",
    removed: "You were removed from the meeting",
    disconnected: "You lost your connection to the meeting",
    identity: "Sign in to join this meeting",
    denied: "Your request to join was denied",
};

const TEAMS: Fixture = Fixture {
    url: "https://teams.microsoft.com/meet/123456",
    name: "Enter name",
    join: "Join now",
    camera: "Camera",
    mic: "Microphone",
    lobby: "Someone in the meeting should let you in soon",
    room: "You've joined the meeting",
    ended: "This meeting has ended",
    removed: "You were removed from this meeting",
    disconnected: "You were disconnected from the meeting",
    identity: "Enter the one-time passcode",
    denied: "You weren't admitted to the meeting",
};

fn node(role: Role, label: &str) -> Node<'_> {
    Node {
        role,
        label,
        enabled: true,
        value: None,
        checked: None,
    }
}

impl Fixture {
    fn prejoin<'a>(
        &'a self,
        value: Option<&'a str>,
        camera_on: bool,
        mic_on: bool,
    ) -> [Node<'a>; 4] {
        let device = |kind, off, on, active| {
            if self.url == MEET.url {
                node(Role::Button, if active { on } else { off })
            } else {
                Node {
                    checked: Some(active),
                    ..node(Role::Switch, kind)
                }
            }
        };
        [
            Node {
                value,
                ..node(Role::Textbox, self.name)
            },
            device(self.camera, "Turn on camera", "Turn off camera", camera_on),
            device(
                self.mic,
                "Turn on microphone",
                "Turn off microphone",
                mic_on,
            ),
            node(Role::Button, self.join),
        ]
    }

    fn decide(&self, progress: Progress, nodes: &[Node<'_>]) -> Decision {
        decide(
            &self.url.parse().unwrap(),
            GUEST,
            progress,
            &Snapshot::new(self.url, nodes).unwrap(),
        )
    }
}

#[test]
fn both_devices_must_be_explicitly_off_and_name_must_read_back_exactly() {
    for fixture in [MEET, TEAMS] {
        for (name, camera_on, mic_on, action, node_index) in [
            (Some(""), true, true, Action::TurnCameraOff, 1),
            (Some(""), false, true, Action::TurnMicrophoneOff, 2),
            (Some(""), false, false, Action::SetName, 0),
            (Some("Fixture Guest "), false, false, Action::SetName, 0),
            (Some(GUEST), false, false, Action::SubmitEntry, 3),
        ] {
            assert_eq!(
                fixture.decide(
                    Progress::Preparing,
                    &fixture.prejoin(name, camera_on, mic_on)
                ),
                Decision::Prejoin(Some(TargetedAction { action, node_index })),
            );
        }
        let page = fixture.prejoin(Some(GUEST), false, false);
        assert_eq!(
            fixture.decide(Progress::EntrySubmitted, &page),
            Decision::Wait
        );
    }
}

#[test]
fn missing_disabled_or_duplicate_controls_and_unknown_device_state_hold() {
    for fixture in [MEET, TEAMS] {
        let hold = |page: &[Node<'_>]| {
            assert_eq!(
                fixture.decide(Progress::Preparing, page),
                Decision::Prejoin(None)
            );
        };
        hold(&fixture.prejoin(None, false, false));
        for index in 0..4 {
            let mut page = fixture.prejoin(Some(GUEST), false, false).to_vec();
            page.remove(index);
            hold(&page);

            let mut page = fixture.prejoin(Some(GUEST), false, false).to_vec();
            page[index].enabled = false;
            hold(&page);
            let duplicate = Node {
                enabled: true,
                ..page[index]
            };
            page.push(duplicate);
            hold(&page);
        }
        let mut page = fixture.prejoin(Some(GUEST), false, false).to_vec();
        page[2].checked = (fixture.url == MEET.url).then_some(true);
        hold(&page);
    }
    let mut conflicting = MEET.prejoin(Some(GUEST), false, false).to_vec();
    conflicting.push(node(Role::Button, "Turn off camera"));
    assert_eq!(
        MEET.decide(Progress::Preparing, &conflicting),
        Decision::Prejoin(None)
    );
}

#[test]
fn teams_browser_choice_requires_a_unique_enabled_control() {
    let choice = || node(Role::Button, "Continue on this browser");
    assert_eq!(
        TEAMS.decide(
            Progress::Preparing,
            &[choice(), node(Role::Button, "Join on the Teams app")]
        ),
        Decision::Prejoin(Some(TargetedAction {
            action: Action::ContinueInBrowser,
            node_index: 0
        })),
    );
    assert_eq!(
        TEAMS.decide(Progress::Preparing, &[choice(), choice()]),
        Decision::Prejoin(None),
    );
    assert_eq!(
        MEET.decide(Progress::Preparing, &[choice()]),
        Decision::Wait
    );
}

#[test]
fn explicit_lifecycle_evidence_distinguishes_lobby_admission_and_exit() {
    for fixture in [MEET, TEAMS] {
        for (message, progress, expected) in [
            (fixture.lobby, Progress::EntrySubmitted, Decision::Lobby),
            (fixture.room, Progress::EntrySubmitted, Decision::Admitted),
            (fixture.room, Progress::InCall, Decision::Admitted),
            (fixture.ended, Progress::InCall, Decision::Ended),
            (fixture.removed, Progress::InCall, Decision::Removed),
            (fixture.removed, Progress::EntrySubmitted, Decision::Removed),
            (
                fixture.disconnected,
                Progress::InCall,
                Decision::Disconnected,
            ),
            (
                fixture.room,
                Progress::Preparing,
                Decision::Fail(Failure::ConflictingEvidence),
            ),
        ] {
            assert_eq!(
                fixture.decide(progress, &[node(Role::Status, message)]),
                expected
            );
        }
        assert_eq!(fixture.decide(Progress::InCall, &[]), Decision::Wait);
        assert_eq!(
            fixture.decide(
                Progress::EntrySubmitted,
                &[node(Role::Button, fixture.room)]
            ),
            Decision::Wait,
        );
    }
}

#[test]
fn conflicting_surfaces_and_policy_messages_never_trigger_actions() {
    for fixture in [MEET, TEAMS] {
        let mut page = fixture.prejoin(Some(GUEST), false, false).to_vec();
        page.push(node(Role::Status, fixture.lobby));
        assert_eq!(
            fixture.decide(Progress::Preparing, &page),
            Decision::Fail(Failure::ConflictingEvidence),
        );
        page.push(node(Role::Alert, fixture.identity));
        assert_eq!(
            fixture.decide(Progress::Preparing, &page),
            Decision::Fail(Failure::IdentityRequired)
        );
        assert_eq!(
            fixture.decide(
                Progress::EntrySubmitted,
                &[node(Role::Alert, fixture.denied)]
            ),
            Decision::Fail(Failure::AdmissionDenied),
        );
        assert_eq!(
            fixture.decide(
                Progress::EntrySubmitted,
                &[
                    node(Role::Status, fixture.room),
                    node(Role::Alert, fixture.removed)
                ],
            ),
            Decision::Fail(Failure::ConflictingEvidence),
        );
    }
}

#[test]
fn navigation_rejects_spoofed_origins_paths_protocols_and_sign_in() {
    for (fixture, rejected) in [
        (
            &MEET,
            [
                "https://meet.google.com.example/abc-defg-hij",
                "https://meet.google.com@else.example/abc-defg-hij",
                "https://meet.google.com:444/abc-defg-hij",
                "http://meet.google.com/abc-defg-hij",
                "https://meet.google.com/abc-defg-xyz",
                "https://meet.google.com/landing?next=/abc-defg-hij",
                TEAMS.url,
            ],
        ),
        (
            &TEAMS,
            [
                "https://teams.microsoft.com.example/meet/123456",
                "https://user@teams.microsoft.com/meet/123456",
                "https://teams.microsoft.com:444/meet/123456",
                "msteams://teams.microsoft.com/meet/123456",
                "https://teams.microsoft.com/meet/123457",
                "https://teams.microsoft.com/v2/?next=/meet/123456",
                MEET.url,
            ],
        ),
    ] {
        let meeting = fixture.url.parse().unwrap();
        let page = fixture.prejoin(Some(GUEST), false, false);
        for url in rejected {
            assert_eq!(
                decide(
                    &meeting,
                    GUEST,
                    Progress::Preparing,
                    &Snapshot::new(url, &page).unwrap()
                ),
                Decision::Fail(Failure::UnsupportedNavigation),
            );
        }
        for auth_url in [
            "https://accounts.google.com/signin",
            "https://login.microsoftonline.com/authorize",
        ] {
            assert_eq!(
                decide(
                    &meeting,
                    GUEST,
                    Progress::Preparing,
                    &Snapshot::new(auth_url, &page).unwrap()
                ),
                Decision::Fail(Failure::IdentityRequired),
            );
        }
    }
}

#[test]
fn bounded_evidence_rejects_overflow_and_invalid_names() {
    let nodes: Vec<_> = (0..=MAX_NODES)
        .map(|_| node(Role::Button, "fixture"))
        .collect();
    assert!(matches!(
        Snapshot::new(MEET.url, &nodes),
        Err(Failure::InvalidEvidence)
    ));
    let oversized = "x".repeat(MAX_LABEL_BYTES + 1);
    assert!(matches!(
        Snapshot::new(MEET.url, &[node(Role::Status, &oversized)]),
        Err(Failure::InvalidEvidence)
    ));

    let page = TEAMS.prejoin(Some(""), false, false);
    let meeting = TEAMS.url.parse().unwrap();
    let snapshot = Snapshot::new(TEAMS.url, &page).unwrap();
    for invalid in [" ", "Guest\nName"] {
        assert_eq!(
            decide(&meeting, invalid, Progress::Preparing, &snapshot),
            Decision::Fail(Failure::InvalidName),
        );
    }
}
