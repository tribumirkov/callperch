use super::*;
use serde_json::Value;

const UPDATED: &str = r#"{
    "type": "session.updated",
    "session": {
        "type": "transcription",
        "audio": {"input": {
            "format": {"type": "audio/pcm", "rate": 24000},
            "transcription": {"model": "gpt-live-transcribe"},
            "turn_detection": null
        }}
    }
}"#;

const FINAL: &str = "conversation.item.input_audio_transcription.completed";
const FAILED: &str = "conversation.item.input_audio_transcription.failed";
const ACK: &str = "input_audio_buffer.committed";

fn ready() -> Realtime {
    let mut adapter = Realtime::default();
    adapter.receive(br#"{"type":"session.created"}"#).unwrap();
    adapter.session_update().unwrap();
    assert_eq!(adapter.receive(UPDATED.as_bytes()), Ok(None));
    adapter
}

fn receive(adapter: &mut Realtime, event: Value) -> Result<Option<TurnResult>, WireError> {
    adapter.receive(event.to_string().as_bytes())
}

fn commit(adapter: &mut Realtime, start: u64) -> (TurnId, SampleInterval) {
    adapter.append(&[0; 2_400]).unwrap();
    let interval = SampleInterval::new(start, start + 2_400).unwrap();
    (adapter.commit(interval).unwrap().0, interval)
}

fn final_event(item: &str, text: &str) -> Value {
    json!({"type": FINAL, "item_id": item, "content_index": 0, "transcript": text})
}

#[test]
fn emits_the_documented_session_audio_and_commit_messages() {
    let mut adapter = Realtime::default();
    assert_eq!(adapter.append(&[1]).unwrap_err(), WireError::NotReady);
    let update = adapter.session_update().unwrap();
    let fixture: Value = serde_json::from_str(UPDATED).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(update.as_str()).unwrap(),
        json!({"type": "session.update", "session": fixture["session"]})
    );
    assert_eq!(
        Realtime::ENDPOINT,
        "wss://api.openai.com/v1/realtime?intent=transcription"
    );
    assert_eq!(adapter.append(&[1]).unwrap_err(), WireError::NotReady);
    adapter.receive(br#"{"type":"session.created"}"#).unwrap();
    adapter.receive(UPDATED.as_bytes()).unwrap();
    let audio = adapter.append(&[0x1234, -2]).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(audio.as_str()).unwrap(),
        json!({"type": "input_audio_buffer.append", "audio": "NBL+/w=="})
    );
    assert_eq!(format!("{audio:?}"), "WireMessage(..)");
    let wrong = SampleInterval::new(0, 3).unwrap();
    assert_eq!(adapter.commit(wrong).unwrap_err(), WireError::InvalidAudio);
    let interval = SampleInterval::new(8, 10).unwrap();
    let (_, message) = adapter.commit(interval).unwrap();
    assert_eq!(message.as_str(), r#"{"type":"input_audio_buffer.commit"}"#);
}

#[test]
fn correlates_overlapping_turns_and_preserves_repeated_utf8_speech() {
    let mut adapter = ready();
    let (a, first) = commit(&mut adapter, 1_000);
    let (b, second) = commit(&mut adapter, 4_000);
    let ack_a = json!({"type": ACK, "item_id": "a", "previous_item_id": null});
    let ack_b = json!({"type": ACK, "item_id": "b", "previous_item_id": "a"});
    let delta = json!({"type": "conversation.item.input_audio_transcription.delta",
        "item_id": "b", "content_index": 0, "event_id": "delta-1", "delta": "Zürich"});
    let phrase = "Zürich. Zürich.";
    let b_final = final_event("b", phrase);
    for event in [
        delta.clone(),
        delta,
        b_final.clone(),
        b_final.clone(),
        ack_a.clone(),
        ack_a.clone(),
    ] {
        assert_eq!(receive(&mut adapter, event), Ok(None));
    }
    let result_b = receive(&mut adapter, ack_b.clone()).unwrap().unwrap();
    assert_eq!(
        result_b,
        TurnResult {
            id: b,
            interval: second,
            outcome: Ok(phrase.into())
        }
    );
    assert!(!format!("{result_b:?}").contains(phrase));
    let a_final = final_event("a", phrase);
    assert_eq!(
        receive(&mut adapter, a_final.clone()),
        Ok(Some(TurnResult {
            id: a,
            interval: first,
            outcome: Ok(phrase.into())
        }))
    );
    for event in [ack_a, ack_b, a_final, b_final] {
        assert_eq!(receive(&mut adapter, event), Ok(None));
    }
}

#[test]
fn correlates_early_failure_and_scrubs_remote_errors() {
    let mut adapter = ready();
    let (id, interval) = commit(&mut adapter, 0);
    let failure = json!({"type": FAILED, "item_id": "failed", "content_index": 0,
        "error": {"message": "synthetic sensitive text"}});
    assert_eq!(receive(&mut adapter, failure.clone()), Ok(None));
    assert_eq!(
        receive(&mut adapter, json!({"type": ACK, "item_id": "failed"})),
        Ok(Some(TurnResult {
            id,
            interval,
            outcome: Err(TurnFailure::Backend)
        }))
    );
    assert_eq!(receive(&mut adapter, failure), Ok(None));
    let error = receive(
        &mut adapter,
        json!({"type": "error",
        "error": {"message": "synthetic sensitive text"}}),
    )
    .unwrap_err();
    assert_eq!(error, WireError::Backend);
    assert_eq!(
        error.to_string(),
        "transcription backend reported a session error"
    );
    assert_eq!(adapter.append(&[1]).unwrap_err(), error);
}

#[test]
fn rejects_predecessor_mismatch_and_unmatched_early_finals() {
    let mut adapter = ready();
    commit(&mut adapter, 0);
    commit(&mut adapter, 2_400);
    assert_eq!(
        receive(
            &mut adapter,
            json!({"type": ACK, "item_id": "b", "previous_item_id": "a"})
        ),
        Err(WireError::Protocol)
    );

    let mut adapter = ready();
    commit(&mut adapter, 0);
    assert_eq!(receive(&mut adapter, final_event("a", "hello")), Ok(None));
    assert_eq!(
        receive(&mut adapter, json!({"type": ACK, "item_id": "b"})),
        Err(WireError::Protocol)
    );
    assert_eq!(
        receive(&mut adapter, final_event("b", "hello")),
        Err(WireError::Protocol)
    );

    let mut adapter = ready();
    commit(&mut adapter, 0);
    assert_eq!(receive(&mut adapter, final_event("a", "hello")), Ok(None));
    assert_eq!(
        receive(&mut adapter, final_event("b", "hello")),
        Err(WireError::Protocol)
    );
}

#[test]
fn conflicting_finals_fail_closed_before_or_after_ack() {
    for ack_first in [false, true] {
        let mut adapter = ready();
        commit(&mut adapter, 0);
        if ack_first {
            assert_eq!(
                receive(&mut adapter, json!({"type": ACK, "item_id": "a"})),
                Ok(None)
            );
        }
        let result = receive(&mut adapter, final_event("a", "first")).unwrap();
        assert_eq!(result.is_some(), ack_first);
        assert_eq!(
            receive(&mut adapter, final_event("a", "different")),
            Err(WireError::Protocol)
        );
    }
}

#[test]
fn rejects_malformed_events_and_caps_input_before_retaining_it() {
    for input in [
        &b"{"[..],
        &b"{\"type\":\"\xff\"}"[..],
        br#"{"type":"input_audio_buffer.committed","item_id":17}"#,
        br#"{"type":"input_audio_buffer.committed","item_id":"a","item_id":"b"}"#,
        br#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"x","content_index":1,"transcript":"text"}"#,
        br#"{"type":"input_audio_buffer.speech_started"}"#,
    ] {
        let mut adapter = ready();
        assert_eq!(adapter.receive(input), Err(WireError::Protocol));
    }

    let mut adapter = Realtime::default();
    adapter.session_update().unwrap();
    assert_eq!(
        adapter.receive(UPDATED.replace("24000", "16000").as_bytes()),
        Err(WireError::Protocol)
    );

    let mut adapter = ready();
    assert_eq!(
        adapter.receive(&vec![b' '; MAX_EVENT_BYTES + 1]),
        Err(WireError::Limit)
    );
    let mut adapter = ready();
    commit(&mut adapter, 0);
    assert_eq!(
        receive(
            &mut adapter,
            final_event("x", &"é".repeat(MAX_TEXT_BYTES / 2 + 1))
        ),
        Err(WireError::Limit)
    );
    let mut adapter = ready();
    commit(&mut adapter, 0);
    assert_eq!(
        receive(&mut adapter, final_event(&"x".repeat(MAX_ID_BYTES + 1), "")),
        Err(WireError::Protocol)
    );
}

#[test]
fn bounds_audio_and_pending_turns_without_consuming_rejected_input() {
    let mut adapter = ready();
    assert_eq!(
        adapter
            .append(&vec![0; MAX_APPEND_SAMPLES + 1])
            .unwrap_err(),
        WireError::Limit
    );
    let chunk = vec![0; MAX_APPEND_SAMPLES];
    for _ in 0..MAX_TURN_SAMPLES / MAX_APPEND_SAMPLES {
        adapter.append(&chunk).unwrap();
    }
    assert_eq!(adapter.append(&[0]).unwrap_err(), WireError::Limit);

    let mut adapter = ready();
    for index in 0..MAX_PENDING {
        commit(&mut adapter, index as u64 * 2_400);
    }
    let next = MAX_PENDING as u64 * 2_400;
    let interval = SampleInterval::new(next, next + 1).unwrap();
    adapter.append(&[0]).unwrap();
    assert_eq!(adapter.commit(interval).unwrap_err(), WireError::Limit);
    receive(&mut adapter, json!({"type": ACK, "item_id": "a"})).unwrap();
    receive(&mut adapter, final_event("a", ""))
        .unwrap()
        .unwrap();
    assert_eq!(
        adapter.commit(interval).unwrap().0,
        TurnId(MAX_PENDING as u64)
    );
}

#[test]
fn session_budget_preserves_tombstones_instead_of_rebinding_stale_acks() {
    let mut adapter = ready();
    for index in 0..MAX_TURNS {
        adapter.append(&[0]).unwrap();
        let interval = SampleInterval::new(index, index + 1).unwrap();
        assert_eq!(adapter.commit(interval).unwrap().0, TurnId(index));
        let item = index.to_string();
        receive(&mut adapter, json!({"type": ACK, "item_id": item})).unwrap();
        receive(&mut adapter, final_event(&item, ""))
            .unwrap()
            .unwrap();
    }
    assert_eq!(adapter.append(&[0]).unwrap_err(), WireError::Limit);
    assert_eq!(
        receive(&mut adapter, json!({"type": ACK, "item_id": "0"})),
        Ok(None)
    );
    assert_eq!(receive(&mut adapter, final_event("0", "")), Ok(None));
}

#[test]
fn session_errors_preserve_only_actionable_categories() {
    for (code, expected) in [
        ("invalid_api_key", WireError::Unauthorized),
        ("insufficient_quota", WireError::Quota),
        ("rate_limit_exceeded", WireError::Quota),
        ("unknown", WireError::Backend),
    ] {
        let mut adapter = Realtime::default();
        adapter.session_update().unwrap();
        let event = json!({"type": "error", "error": {"code": code, "message": "synthetic sensitive text"}});
        assert_eq!(adapter.receive(event.to_string().as_bytes()), Err(expected));
        assert_eq!(adapter.session_update().unwrap_err(), expected);
    }
}
