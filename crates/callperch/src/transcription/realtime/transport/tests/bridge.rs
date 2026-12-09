use super::*;
use crate::{
    journal::{CoverageGap, CoverageGapReason},
    runner::Observation,
    transcription::{BridgeError, CaptureTranscription},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use capture_core::{EmptyTranscript, audio::TimelineError};

async fn read_audio(peer: &mut Peer, lengths: &[usize]) {
    for &length in lengths {
        let event = receive(peer).await;
        assert_eq!(event["type"], "input_audio_buffer.append");
        let bytes = STANDARD.decode(event["audio"].as_str().unwrap()).unwrap();
        assert_eq!(bytes.len(), length * 2);
        assert!(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .all(|&pair| pair == [0x34, 0x12])
        );
    }
    let padding = 2400_usize.saturating_sub(lengths.iter().sum());
    if padding != 0 {
        assert_padding(peer, padding).await;
    }
    assert_eq!(
        receive(peer).await,
        json!({"type":"input_audio_buffer.commit"})
    );
}

async fn ack(peer: &mut Peer, item: &str, previous: Option<&str>) {
    text(
        peer,
        json!({
            "type":"input_audio_buffer.committed",
            "item_id":item,"previous_item_id":previous
        })
        .to_string(),
    )
    .await;
}

async fn final_text(peer: &mut Peer, item: &str, transcript: &str) {
    text(
        peer,
        json!({
            "type":"conversation.item.input_audio_transcription.completed",
            "item_id":item,"content_index":0,"transcript":transcript
        })
        .to_string(),
    )
    .await;
}

#[test]
fn segments_samples_flushes_exact_tail_and_orders_distinct_repeated_finals() {
    run(async {
        let (listener, endpoint) = listener().await;
        let server = tokio::spawn(async move {
            let mut peer = accept(listener).await;
            negotiate(&mut peer).await;
            read_audio(&mut peer, &[24_000, 24_000, 24_000, 24_000, 23_988, 12]).await;
            read_audio(&mut peer, &[24]).await;
            read_audio(&mut peer, &[49]).await;
            ack(&mut peer, "a", None).await;
            ack(&mut peer, "b", Some("a")).await;
            final_text(&mut peer, "b", "Zürich 東京").await;
            final_text(&mut peer, "b", "Zürich 東京").await;
            final_text(&mut peer, "a", "Zürich 東京").await;
            ack(&mut peer, "a", None).await;
            final_text(&mut peer, "a", "Zürich 東京").await;
            ack(&mut peer, "c", Some("b")).await;
            final_text(&mut peer, "c", " tail ").await;
        });
        let socket = RealtimeSocket::connect_to(&endpoint, CREDENTIAL, DEADLINES)
            .await
            .unwrap();
        let mut bridge = CaptureTranscription::new(socket, 144_000).unwrap();
        let mut events = Vec::new();
        let pcm = vec![0x1234; 24_000];
        for index in 0..4 {
            bridge
                .push(index * 24_000, &pcm, |event| events.push(event))
                .await
                .unwrap();
        }
        bridge
            .push(96_000, &pcm[..23_988], |event| events.push(event))
            .await
            .unwrap();
        bridge
            .push(119_988, &pcm[..36], |event| events.push(event))
            .await
            .unwrap();
        bridge
            .push(120_048, &pcm[..49], |event| events.push(event))
            .await
            .unwrap();
        bridge.finish(|event| events.push(event)).await.unwrap();
        assert_gap(&events[0], 5001, 5002, CoverageGapReason::AudioDropped);
        for (index, (start, end, expected)) in [
            (0, 5000, "Zürich 東京"),
            (5000, 5001, "Zürich 東京"),
            (5002, 5004, " tail "),
        ]
        .into_iter()
        .enumerate()
        {
            let Observation::Turn(turn) = &events[index + 1] else {
                panic!("expected turn")
            };
            assert_eq!(turn.turn_id, index as i64);
            assert_eq!((turn.start_ms, turn.end_ms), (start, end));
            assert_eq!(turn.text, expected);
            assert!(turn.speaker.is_none());
        }
        assert_finished(&events[4], true, EmptyTranscript::NoUsableText);
        assert_eq!(events.len(), 5);
        server.await.unwrap();
    });
}

#[test]
fn rejects_invalid_chunks_and_maps_text_and_backend_failures_without_losing_valid_finals() {
    run(async {
        let (listener, endpoint) = listener().await;
        let server = tokio::spawn(async move {
            let mut peer = accept(listener).await;
            negotiate(&mut peer).await;
            for _ in 0..4 {
                read_audio(&mut peer, &[24]).await;
            }
            ack(&mut peer, "a", None).await;
            ack(&mut peer, "b", Some("a")).await;
            ack(&mut peer, "c", Some("b")).await;
            ack(&mut peer, "d", Some("c")).await;
            final_text(&mut peer, "d", "kept").await;
            final_text(&mut peer, "a", &"é".repeat(4097)).await;
            text(&mut peer, r#"{"type":"conversation.item.input_audio_transcription.failed","item_id":"b","content_index":0}"#).await;
            text(&mut peer, r#"{"type":"error"}"#).await;
        });
        let socket = RealtimeSocket::connect_to(&endpoint, CREDENTIAL, DEADLINES)
            .await
            .unwrap();
        let mut bridge = CaptureTranscription::new(socket, 240).unwrap();
        let mut events = Vec::new();
        let pcm = [0x1234; 24];
        bridge
            .push(0, &pcm, |event| events.push(event))
            .await
            .unwrap();
        for (start, audio, expected) in [
            (24, &pcm[..0], TimelineError::InvalidInterval),
            (23, &pcm[..], TimelineError::OutOfOrder),
            (u64::MAX, &pcm[..], TimelineError::OffsetOverflow),
            (240, &pcm[..], TimelineError::BeyondLimit),
        ] {
            assert_eq!(
                bridge
                    .push(start, audio, |_| panic!("invalid input emitted an event"))
                    .await,
                Err(BridgeError::Audio(expected)),
            );
        }
        assert_eq!(
            bridge.push(24, &vec![0; 24_001], |_| unreachable!()).await,
            Err(BridgeError::ChunkLimit),
        );
        for start in [48, 96, 144] {
            bridge
                .push(start, &pcm, |event| events.push(event))
                .await
                .unwrap();
        }
        bridge
            .audio_lost(192, |event| events.push(event))
            .await
            .unwrap();
        assert_eq!(
            bridge.finish(|event| events.push(event)).await,
            Err(BridgeError::Backend(WireError::Backend))
        );
        for (event, start) in events[..4].iter().zip([1, 3, 5, 7]) {
            assert_gap(event, start, start + 1, CoverageGapReason::AudioDropped);
        }
        for (event, start) in events[4..7].iter().zip([0, 2, 4]) {
            assert_gap(
                event,
                start,
                start + 1,
                CoverageGapReason::TranscriptionFailed,
            );
        }
        let Observation::Turn(turn) = &events[7] else {
            panic!("expected turn")
        };
        assert_eq!((turn.turn_id, turn.start_ms, turn.end_ms), (3, 6, 7));
        assert_eq!(turn.text, "kept");
        assert_finished(&events[8], true, EmptyTranscript::NoUsableText);
        assert_eq!(events.len(), 9);
        server.await.unwrap();
    });
}

#[test]
fn backend_failure_while_waiting_for_commit_capacity_accounts_for_the_accepted_chunk() {
    run(async {
        let (listener, endpoint) = listener().await;
        let server = tokio::spawn(async move {
            let mut peer = accept(listener).await;
            negotiate(&mut peer).await;
            for _ in 0..4 {
                read_audio(&mut peer, &[24]).await;
            }
            // The fifth turn has audio on the socket but must wait to commit.
            assert_eq!(
                receive(&mut peer).await["type"],
                "input_audio_buffer.append"
            );
            text(&mut peer, r#"{"type":"error"}"#).await;
            assert!(peer.next().await.unwrap().is_err());
        });
        let socket = RealtimeSocket::connect_to(&endpoint, CREDENTIAL, DEADLINES)
            .await
            .unwrap();
        let mut bridge = CaptureTranscription::new(socket, 300).unwrap();
        let mut events = Vec::new();
        let pcm = [0x1234; 24];
        for start in [0, 48, 96, 144, 192] {
            bridge
                .push(start, &pcm, |event| events.push(event))
                .await
                .unwrap();
        }
        let failure = Err(BridgeError::Backend(WireError::Backend));
        assert_eq!(
            bridge.push(240, &pcm, |event| events.push(event)).await,
            failure
        );
        assert_eq!(bridge.push(264, &pcm, |_| unreachable!()).await, failure);
        assert_eq!(bridge.finish(|event| events.push(event)).await, failure);
        for (event, start) in events[..5].iter().zip([1, 3, 5, 7, 9]) {
            assert_gap(event, start, start + 1, CoverageGapReason::AudioDropped);
        }
        for (event, start) in events[5..11].iter().zip([0, 2, 4, 6, 8, 10]) {
            assert_gap(
                event,
                start,
                start + 1,
                CoverageGapReason::TranscriptionFailed,
            );
        }
        assert_finished(&events[11], true, EmptyTranscript::NoUsableText);
        assert_eq!(events.len(), 12);
        server.await.unwrap();
    });
}

fn assert_gap(event: &Observation, start_ms: i64, end_ms: i64, reason: CoverageGapReason) {
    let Observation::Gap(gap) = event else {
        panic!("expected gap")
    };
    assert_eq!(
        *gap,
        CoverageGap {
            start_ms,
            end_ms,
            reason
        }
    );
}

fn assert_finished(event: &Observation, gaps: bool, reason: EmptyTranscript) {
    let Observation::TranscriptFinished {
        coverage_gaps,
        empty_reason,
    } = event
    else {
        panic!("expected finish")
    };
    assert_eq!((*coverage_gaps, *empty_reason), (gaps, reason));
}
