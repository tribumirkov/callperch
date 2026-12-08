use std::process::Command;

use super::*;
use crate::guest::TargetedAction;

#[tokio::test]
async fn initial_document_waits_through_loading_and_context_replacement() {
    let mut replies = [Err(PageError::DocumentReplaced), Ok(false), Ok(true)].into_iter();
    wait_for_document(|| std::future::ready(replies.next().unwrap()))
        .await
        .unwrap();
    assert!(replies.next().is_none());
}

#[tokio::test]
async fn browser_handler_skips_unsupported_request_metadata_before_a_reply() {
    let invalid = |raw: &str| {
        CdpError::InvalidMessage(
            raw.into(),
            serde_json::from_str::<String>("{}").unwrap_err(),
        )
    };
    let mut handler = futures_util::stream::iter([
        Err(invalid(
            r#"{"method":"Network.requestWillBeSentExtraInfo","sessionId":"tab","params":{"newField":"synthetic"}}"#,
        )),
        Ok(()),
        Err(invalid(
            r#"{"method":"Page.frameNavigated","sessionId":"tab","params":{}}"#,
        )),
        Err(CdpError::Timeout),
    ]);
    drive_browser(&mut handler).await;
    assert!(matches!(handler.next().await, Some(Err(CdpError::Timeout))));
}

#[test]
fn request_metadata_must_be_an_attached_notification() {
    for raw in [
        r#"{"id":1,"method":"Network.requestWillBeSentExtraInfo","sessionId":"tab","params":{}}"#,
        r#"{"method":"Network.requestWillBeSentExtraInfo","params":{}}"#,
        r#"{"method":"Network.requestWillBeSentExtraInfo","sessionId":"tab","params":null}"#,
        r#"{"method":"Network.requestWillBeSentExtraInfo"#,
    ] {
        assert!(!is_request_metadata(raw), "{raw}");
    }
}

#[test]
fn private_browser_endpoint_only() {
    for endpoint in [
        "ws://127.0.0.1:9222/devtools/browser/mock-id",
        "ws://10.1.2.3:9222/devtools/browser/mock-id",
        "ws://[fd00::1]:9222/devtools/browser/mock-id",
    ] {
        assert_eq!(validate_endpoint(endpoint), Ok(()));
    }
    for endpoint in [
        "http://127.0.0.1:9222/json/version",
        "ws://localhost:9222/devtools/browser/mock-id",
        "ws://8.8.8.8:9222/devtools/browser/mock-id",
        "ws://127.0.0.1/devtools/browser/mock-id",
        "ws://127.0.0.1:9222/devtools/page/mock-id",
        "ws://user@127.0.0.1:9222/devtools/browser/mock-id",
        "ws://127.0.0.1:9222/devtools/browser/mock-id?other=1",
        "ws://127.0.0.1:9222/devtools/browser/mock-id#fragment",
    ] {
        assert_eq!(validate_endpoint(endpoint), Err(PageError::InvalidEndpoint));
    }
}

#[test]
fn synthetic_dom_preserves_the_guest_policy_contract() {
    let output = Command::new("node")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/guest/chromium/fixture.cjs"
        ))
        .output()
        .expect("Node.js is required for the offline guest DOM fixture");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let fixture: Value = serde_json::from_slice(&output.stdout).unwrap();
    let name = fixture["configuredName"].as_str().unwrap();
    let mut meeting = "https://meet.google.com/abc-defg-hij".parse().unwrap();
    for row in fixture["trace"].as_array().unwrap() {
        let evidence = Evidence::deserialize(&row["snapshot"]).unwrap();
        let stage = row["stage"].as_str().unwrap();
        if stage == "browser" {
            meeting = "https://teams.microsoft.com/meet/123".parse().unwrap();
        }
        let (progress, expected) = match stage {
            "browser" => (Progress::Preparing, action(Action::ContinueInBrowser, 0)),
            "camera" => (Progress::Preparing, action(Action::TurnCameraOff, 1)),
            "mic" => (Progress::Preparing, action(Action::TurnMicrophoneOff, 2)),
            "name" => (Progress::Preparing, action(Action::SetName, 0)),
            "ready" => (Progress::Preparing, action(Action::SubmitEntry, 3)),
            "duplicate" | "hidden device" => (Progress::Preparing, Ok(Decision::Prejoin(None))),
            "conflicting roots"
            | "overflow"
            | "unexpected button type"
            | "conflicting device state" => (Progress::Preparing, Err(PageError::InvalidEvidence)),
            "sign-in origin" => (
                Progress::Preparing,
                Ok(Decision::Fail(Failure::IdentityRequired)),
            ),
            "missing root" => (Progress::Preparing, Ok(Decision::Wait)),
            "untrusted room cues" | "hidden toolbar control" | "toolbar disappeared" => {
                (Progress::EntrySubmitted, Ok(Decision::Wait))
            }
            "conflicting states" => (
                Progress::EntrySubmitted,
                Ok(Decision::Fail(Failure::ConflictingEvidence)),
            ),
            "admitted" => (Progress::EntrySubmitted, Ok(Decision::Admitted)),
            _ => panic!("unknown fixture stage"),
        };
        assert_eq!(
            evidence.decide(&meeting, name, progress),
            expected,
            "{stage}"
        );
    }
    for row in fixture["lightTrace"].as_array().unwrap() {
        let evidence = Evidence::deserialize(&row["snapshot"]).unwrap();
        let stage = row["stage"].as_str().unwrap();
        let (progress, expected) = match stage {
            "permission" => (
                Progress::Preparing,
                action(Action::ContinueWithoutDevices, 0),
            ),
            "locked off" => (Progress::Preparing, action(Action::SubmitEntry, 3)),
            "locked on" => (Progress::Preparing, Ok(Decision::Prejoin(None))),
            "lobby" => (Progress::EntrySubmitted, Ok(Decision::Lobby)),
            "room" => (Progress::EntrySubmitted, Ok(Decision::Admitted)),
            _ => panic!("unknown light Teams fixture stage"),
        };
        assert_eq!(
            evidence.decide_on_surface(&meeting, name, progress, true),
            expected,
            "{stage}"
        );
    }
}

fn action(action: Action, node_index: usize) -> Result<Decision, PageError> {
    Ok(Decision::Prejoin(Some(TargetedAction {
        action,
        node_index,
    })))
}
