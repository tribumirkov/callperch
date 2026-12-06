use std::process::Command;

use super::*;

#[test]
fn only_the_admitted_start_command_requests_user_activation() {
    let audio = Audio::admitted(RemoteObjectId::new("fixture"), String::new());
    assert_eq!(audio.command("start").user_gesture, Some(true));
    assert_eq!(audio.command("read").user_gesture, None);
}

#[test]
fn synthetic_graph_delivers_pcm_and_reports_buffer_and_track_loss() {
    let output = Command::new("node")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/guest/chromium/audio-fixture.cjs"
        ))
        .output()
        .expect("Node.js is required for the offline audio fixture");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let fixture: Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut timeline = AudioTimeline::new(PCM_SAMPLE_RATE, 1_000).unwrap();
    let empty = decode(&fixture["micOnly"], &mut timeline).unwrap();
    assert!(empty.frames.is_empty() && empty.missing.is_empty());

    let batch = decode(&fixture["overflow"], &mut timeline).unwrap();
    assert_eq!(batch.frames.len(), 64);
    assert_eq!(batch.frames[0].interval.samples(), 0..4);
    assert_eq!(batch.frames[0].pcm16_le, [0, 128, 0, 0, 0, 64, 255, 127]);
    assert_eq!(batch.frames[63].interval.samples(), 252..256);
    assert_eq!(batch.missing, [SampleInterval::new(256, 280).unwrap()]);

    let lost = decode(&fixture["muted"], &mut timeline).unwrap();
    assert!(lost.frames.is_empty());
    assert_eq!(lost.missing, [SampleInterval::new(280, 284).unwrap()]);
    let resumed = decode(&fixture["resumed"], &mut timeline).unwrap();
    assert_eq!(resumed.frames[0].interval.samples(), 284..288);
    assert_eq!(
        resumed.frames[0]
            .interval
            .milliseconds(PCM_SAMPLE_RATE)
            .unwrap(),
        11..12
    );
    assert!(resumed.missing.is_empty());
}

#[test]
fn malformed_repeated_and_out_of_order_frames_are_rejected() {
    for value in [
        json!({"cursor": 2, "frames": [[0, "abcd"], [0, "abcd"]]}),
        json!({"cursor": 2, "frames": [[1, "abcd"], [0, "abcd"]]}),
        json!({"cursor": 2, "frames": [[0, "0xyz"]]}),
        json!({"cursor": 2, "frames": [[0, "123"]]}),
        json!({"cursor": 2, "frames": [[0, ""]]}),
        json!({"cursor": 2, "frames": [[-1, "abcd"]]}),
        json!({"cursor": 2, "frames": [[0.5, "abcd"]]}),
        json!({"cursor": 2, "frames": [[2, "abcd"]]}),
        json!({"cursor": 2, "frames": [[0, [0, 0]]]}),
        json!({"cursor": 2, "frames": [], "extra": true}),
        json!({"cursor": 2, "frames": vec![json!([0, "abcd"]); 65]}),
        json!({"cursor": 257, "frames": [[0, "abcd".repeat(257)]]}),
        json!({"cursor": 1001, "frames": []}),
        json!({"cursor": MAX_SAFE_OFFSET + 1, "frames": []}),
    ] {
        let mut timeline = AudioTimeline::new(PCM_SAMPLE_RATE, 1_000).unwrap();
        assert_eq!(
            decode(&value, &mut timeline).err(),
            Some(PageError::InvalidAudio)
        );
    }

    let mut timeline = AudioTimeline::new(PCM_SAMPLE_RATE, 1_000).unwrap();
    let frame = json!({"cursor": 4, "frames": [[2, "abcd1234"]]});
    let batch = decode(&frame, &mut timeline).unwrap();
    assert_eq!(batch.missing, [SampleInterval::new(0, 2).unwrap()]);
    assert_eq!(
        decode(&frame, &mut timeline).err(),
        Some(PageError::InvalidAudio)
    );
    let stale = json!({"cursor": 3, "frames": []});
    assert_eq!(
        decode(&stale, &mut timeline).err(),
        Some(PageError::InvalidAudio)
    );
}
