use super::*;
use serde_json::{Value, json};
use std::future::{Future, pending};
use tokio::{io::AsyncWriteExt, net::TcpListener};
use tokio_tungstenite::{accept_async, accept_hdr_async, tungstenite::handshake::server::Request};

const CREDENTIAL: &str = "synthetic-credential";
const UPDATE: &str = r#"{"type":"session.updated","session":{"type":"transcription","audio":{"input":{"format":{"type":"audio/pcm","rate":24000},"transcription":{"model":"gpt-live-transcribe"},"turn_detection":null}}}}"#;
const SHORT: Duration = Duration::from_millis(100);
type Peer = WebSocketStream<TcpStream>;

fn run(test: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async { timeout(Duration::from_secs(5), test).await.unwrap() });
}

async fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "ws://{}/v1/realtime?intent=transcription",
        listener.local_addr().unwrap()
    );
    (listener, endpoint)
}

async fn accept(listener: TcpListener) -> Peer {
    accept_async(listener.accept().await.unwrap().0)
        .await
        .unwrap()
}

async fn text(peer: &mut Peer, message: impl Into<String>) {
    peer.send(Message::Text(message.into().into()))
        .await
        .unwrap();
}

async fn receive(peer: &mut Peer) -> Value {
    let message = peer.next().await.unwrap().unwrap();
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

async fn negotiate(peer: &mut Peer) {
    text(peer, r#"{"type":"session.created"}"#).await;
    let update: Value = serde_json::from_str(UPDATE).unwrap();
    assert_eq!(
        receive(peer).await,
        json!({"type":"session.update","session":update["session"]})
    );
    text(peer, UPDATE).await;
}

async fn turn(client: &mut RealtimeSocket, start: u64) -> (TurnId, SampleInterval) {
    client.append(&[0x1234, -2]).await.unwrap();
    let interval = SampleInterval::new(start, start + 2).unwrap();
    (client.commit(interval).await.unwrap(), interval)
}

async fn read_turn(peer: &mut Peer) {
    assert_eq!(
        receive(peer).await,
        json!({"type":"input_audio_buffer.append","audio":"NBL+/w=="})
    );
    assert_padding(peer, 2398).await;
    assert_eq!(
        receive(peer).await,
        json!({"type":"input_audio_buffer.commit"})
    );
}

async fn assert_padding(peer: &mut Peer, samples: usize) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    assert_eq!(
        receive(peer).await,
        json!({"type":"input_audio_buffer.append","audio":STANDARD.encode(vec![0; samples * 2])})
    );
}

async fn complete(peer: &mut Peer) {
    let final_event = json!({
        "type":"conversation.item.input_audio_transcription.completed",
        "item_id":"a","content_index":0,"transcript":"Zürich"
    })
    .to_string();
    text(peer, &final_event).await;
    text(peer, &final_event).await;
    text(
        peer,
        r#"{"type":"input_audio_buffer.committed","item_id":"a","previous_item_id":null}"#,
    )
    .await;
    text(peer, final_event).await;
}

#[test]
fn negotiates_sends_pcm_correlates_early_duplicate_finals_and_closes() {
    run(async {
        let (listener, endpoint) = listener().await;
        let server = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap().0;
            let mut peer = accept_hdr_async(stream, |request: &Request, response| {
                assert_eq!(request.uri(), "/v1/realtime?intent=transcription");
                assert_eq!(
                    request.headers()[AUTHORIZATION],
                    "Bearer synthetic-credential"
                );
                Ok(response)
            })
            .await
            .unwrap();
            negotiate(&mut peer).await;
            read_turn(&mut peer).await;
            peer.send(Message::Ping(vec![1].into())).await.unwrap();
            assert!(matches!(
                peer.next().await.unwrap().unwrap(),
                Message::Pong(_)
            ));
            complete(&mut peer).await;
            read_turn(&mut peer).await;
            text(
                &mut peer,
                r#"{"type":"input_audio_buffer.committed","item_id":"b","previous_item_id":"a"}"#,
            )
            .await;
            text(&mut peer, r#"{"type":"conversation.item.input_audio_transcription.failed","item_id":"b","content_index":0}"#).await;
            assert_eq!(peer.next().await.unwrap().unwrap(), Message::Close(None));
            // Flushing the auto-reply closes the server side.
            assert!(matches!(
                peer.flush().await,
                Ok(()) | Err(Error::ConnectionClosed)
            ));
        });
        let mut client = RealtimeSocket::connect_to(&endpoint, CREDENTIAL, DEADLINES)
            .await
            .unwrap();
        let (id, interval) = turn(&mut client, 8).await;
        assert_eq!(
            client.next_result().await,
            Ok(Some(TurnResult {
                id,
                interval,
                outcome: Ok("Zürich".into())
            }))
        );
        let (id, interval) = turn(&mut client, 12).await;
        let mut results = Vec::new();
        client.flush(|result| results.push(result)).await.unwrap();
        assert_eq!(
            results,
            [TurnResult {
                id,
                interval,
                outcome: Err(crate::transcription::TurnFailure::Backend)
            }]
        );
        assert_eq!(client.next_result().await, Ok(None));
        client.close().await.unwrap();
        server.await.unwrap();
    });
}

#[test]
fn categorizes_upgrade_rejections_and_rejects_malformed_credentials() {
    run(async {
        assert_eq!(
            RealtimeSocket::connect("invalid\r\ncredential").await.err(),
            Some(WireError::Unauthorized)
        );
        for (status, expected) in [
            (401, WireError::Unauthorized),
            (403, WireError::Unauthorized),
            (429, WireError::Quota),
            (503, WireError::Backend),
        ] {
            let (listener, endpoint) = listener().await;
            let server = tokio::spawn(async move {
                let stream = listener.accept().await.unwrap().0;
                let result = accept_hdr_async(stream, |_: &Request, _| {
                    Err(http::Response::builder()
                        .status(status)
                        .body(Some("synthetic private response".into()))
                        .unwrap())
                })
                .await;
                assert!(result.is_err());
            });
            assert_eq!(
                RealtimeSocket::connect_to(&endpoint, CREDENTIAL, DEADLINES)
                    .await
                    .err(),
                Some(expected)
            );
            server.await.unwrap();
        }
    });
}

#[test]
fn rejects_bad_events_and_oversized_frames_before_reading_the_payload() {
    run(async {
        for expected in [WireError::Protocol, WireError::Backend, WireError::Limit] {
            let (listener, endpoint) = listener().await;
            let server =
                tokio::spawn(async move {
                    let mut peer = accept(listener).await;
                    negotiate(&mut peer).await;
                    read_turn(&mut peer).await;
                    match expected {
                        WireError::Protocol => text(&mut peer, "{").await,
                        WireError::Backend => text(
                            &mut peer,
                            r#"{"type":"error","error":{"message":"synthetic private failure"}}"#,
                        )
                        .await,
                        WireError::Limit => {
                            let mut header = vec![0x81, 127];
                            header.extend_from_slice(&((MAX_EVENT_BYTES as u64) + 1).to_be_bytes());
                            peer.get_mut().write_all(&header).await.unwrap();
                        }
                        _ => unreachable!(),
                    }
                    // Withhold the oversized payload and leave the socket open.
                    assert!(peer.next().await.unwrap().is_err());
                });
            let mut client = RealtimeSocket::connect_to(&endpoint, CREDENTIAL, DEADLINES)
                .await
                .unwrap();
            turn(&mut client, 0).await;
            assert_eq!(client.next_result().await, Err(expected));
            assert_eq!(client.append(&[1]).await, Err(WireError::Closed));
            server.await.unwrap();
        }
    });
}

#[test]
fn rejects_an_oversized_fragmented_message() {
    use tokio_tungstenite::tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    };

    run(async {
        let (listener, endpoint) = listener().await;
        let server = tokio::spawn(async move {
            let mut peer = accept(listener).await;
            negotiate(&mut peer).await;
            read_turn(&mut peer).await;
            for (opcode, final_frame) in [(Data::Text, false), (Data::Continue, true)] {
                let frame = Frame::message(
                    vec![b' '; MAX_EVENT_BYTES / 2 + 1],
                    OpCode::Data(opcode),
                    final_frame,
                );
                peer.send(Message::Frame(frame)).await.unwrap();
            }
            assert!(peer.next().await.unwrap().is_err());
        });
        let mut client = RealtimeSocket::connect_to(&endpoint, CREDENTIAL, DEADLINES)
            .await
            .unwrap();
        turn(&mut client, 0).await;
        assert_eq!(client.next_result().await, Err(WireError::Limit));
        assert_eq!(client.next_result().await, Err(WireError::Closed));
        server.await.unwrap();
    });
}

#[test]
fn bounds_setup_flush_and_close_and_preserves_partial_flush_results() {
    run(async {
        let deadlines = Deadlines {
            setup: SHORT,
            read: SHORT,
            close: SHORT,
            ..DEADLINES
        };
        let (setup_listener, endpoint) = listener().await;
        let server = tokio::spawn(async move {
            let mut peer = accept(setup_listener).await;
            receive(&mut peer).await;
            assert!(peer.next().await.unwrap().is_err());
        });
        assert_eq!(
            RealtimeSocket::connect_to(&endpoint, CREDENTIAL, deadlines)
                .await
                .err(),
            Some(WireError::Timeout)
        );
        server.await.unwrap();

        let (flush_listener, endpoint) = listener().await;
        let server = tokio::spawn(async move {
            let mut peer = accept(flush_listener).await;
            negotiate(&mut peer).await;
            read_turn(&mut peer).await;
            read_turn(&mut peer).await;
            complete(&mut peer).await;
            assert!(peer.next().await.unwrap().is_err());
        });
        let mut client = RealtimeSocket::connect_to(&endpoint, CREDENTIAL, deadlines)
            .await
            .unwrap();
        let (id, _) = turn(&mut client, 0).await;
        turn(&mut client, 2).await;
        let mut ids = Vec::new();
        assert_eq!(
            client.flush(|result| ids.push(result.id)).await,
            Err(WireError::Timeout)
        );
        assert_eq!(ids, [id]);
        assert_eq!(client.next_result().await, Err(WireError::Closed));
        server.await.unwrap();

        let (close_listener, endpoint) = listener().await;
        let server = tokio::spawn(async move {
            let mut peer = accept(close_listener).await;
            negotiate(&mut peer).await;
            assert_eq!(peer.next().await.unwrap().unwrap(), Message::Close(None));
            pending::<()>().await;
        });
        let client = RealtimeSocket::connect_to(&endpoint, CREDENTIAL, deadlines)
            .await
            .unwrap();
        assert_eq!(client.close().await, Err(WireError::Timeout));
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    });
}

#[test]
fn cancelling_a_pending_read_drops_the_connection() {
    run(async {
        let (listener, endpoint) = listener().await;
        let server = tokio::spawn(async move {
            let mut peer = accept(listener).await;
            negotiate(&mut peer).await;
            read_turn(&mut peer).await;
            assert!(peer.next().await.unwrap().is_err());
        });
        let mut client = RealtimeSocket::connect_to(&endpoint, CREDENTIAL, DEADLINES)
            .await
            .unwrap();
        turn(&mut client, 0).await;
        assert!(timeout(SHORT, client.next_result()).await.is_err());
        assert_eq!(client.next_result().await, Err(WireError::Closed));
        server.await.unwrap();
    });
}

mod bridge;
