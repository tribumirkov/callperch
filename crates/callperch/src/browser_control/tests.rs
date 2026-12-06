use super::*;

fn key() -> RunKey {
    RunKey {
        capture: CaptureId([7; 16]),
        run: RunId(9),
    }
}

fn by() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

fn launch() -> RunMessage<Request> {
    let link = "https://meet.google.com/abc-defg-hij".parse().unwrap();
    Request::launch(
        Launch {
            key: key(),
            link: &link,
            launch_by: Duration::from_secs(2),
            admit_by: Duration::from_secs(3),
            stop_at: Duration::from_secs(60),
        },
        Duration::from_secs(1),
    )
    .unwrap()
}

fn reap() -> RunMessage<Request> {
    Request::cancel_or_reap(key(), Duration::ZERO, Duration::from_millis(500)).unwrap()
}

fn response(body: Response) -> RunMessage<Response> {
    RunMessage { key: key(), body }
}

fn pair() -> (ControlSocket, ControlSocket) {
    let (a, b) = UnixStream::pair().unwrap();
    (ControlSocket::new(a), ControlSocket::new(b))
}

#[tokio::test]
async fn launch_observations_and_audio_roundtrip() {
    let (mut service, mut sidecar) = pair();
    let request = launch();
    service.send_request(&request, by()).await.unwrap();
    let decoded = sidecar.read_request(by()).await.unwrap();
    assert_eq!(decoded.key, key());
    let Request::Launch {
        link,
        launch_ms,
        admit_ms,
        stop_ms,
    } = decoded.body
    else {
        panic!("expected launch");
    };
    assert_eq!(link.as_str(), "https://meet.google.com/abc-defg-hij");
    assert_eq!(launch_ms.duration(), Duration::from_secs(1));
    assert_eq!(admit_ms.duration(), Duration::from_secs(2));
    assert_eq!(stop_ms.duration(), Duration::from_secs(59));

    for body in [
        Response::LaunchAck {
            status: LaunchStatus::Requested,
        },
        Response::Admitted,
        Response::Speaker {
            observed_at_sample: 2,
            coverage: None,
            participant: Some(SpeakerLabel {
                participant_id: "p1".into(),
                display_name: Some("Maya Chen".into()),
            }),
        },
        Response::Audio {
            start_sample: 0,
            sample_count: 2,
            pcm16le: vec![0x34, 0x12, 0xff, 0xff],
        },
        Response::AudioLoss {
            start_sample: 2,
            end_sample: 5,
        },
        Response::Ended {
            reason: GuestEnd::MeetingEnded,
        },
    ] {
        let message = response(body);
        let expected = serde_json::to_value(&message).unwrap();
        sidecar.send_response(&message, by()).await.unwrap();
        let actual = service.read_response(by()).await.unwrap();
        assert_eq!(serde_json::to_value(actual).unwrap(), expected);
    }
    drop(sidecar);
    assert!(matches!(
        service.read_response(by()).await,
        Err(ProtocolError::Closed)
    ));
}

#[tokio::test]
async fn reap_retries_preserve_identity_across_connections() {
    for status in [ReapStatus::Pending, ReapStatus::Reaped, ReapStatus::Reaped] {
        let (mut service, mut sidecar) = pair();
        service.send_request(&reap(), by()).await.unwrap();
        let request = sidecar.read_request(by()).await.unwrap();
        assert_eq!(request.key, key());
        assert!(matches!(request.body, Request::CancelOrReap { .. }));
        sidecar
            .send_response(&response(Response::ReapAck { status }), by())
            .await
            .unwrap();
        let reply = service.read_response(by()).await.unwrap();
        assert_eq!(reply.key, key());
        assert!(matches!(reply.body, Response::ReapAck { status: actual } if actual == status));
        assert!(matches!(
            service.read_response(by()).await,
            Err(ProtocolError::Closed)
        ));
    }

    let (mut service, mut sidecar) = pair();
    service.send_request(&launch(), by()).await.unwrap();
    sidecar.read_request(by()).await.unwrap();
    assert_eq!(
        service.send_request(&launch(), by()).await,
        Err(ProtocolError::UnexpectedMessage),
    );
}

async fn raw_request(bytes: &[u8]) -> ProtocolError {
    let (mut writer, reader) = UnixStream::pair().unwrap();
    writer.write_all(bytes).await.unwrap();
    drop(writer);
    ControlSocket::new(reader)
        .read_request(by())
        .await
        .unwrap_err()
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![VERSION];
    bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
    bytes.extend_from_slice(body);
    bytes
}

#[tokio::test]
async fn rejects_invalid_version_size_and_truncation() {
    assert_eq!(
        raw_request(&[VERSION + 1]).await,
        ProtocolError::WrongVersion
    );
    let mut oversized = vec![VERSION];
    oversized.extend_from_slice(&((MAX_BODY_BYTES + 1) as u32).to_be_bytes());
    assert_eq!(raw_request(&oversized).await, ProtocolError::FrameSize);
    assert_eq!(raw_request(&frame(b"")).await, ProtocolError::FrameSize);
    assert_eq!(raw_request(&[VERSION, 0]).await, ProtocolError::Truncated);
    let mut body = frame(b"{}");
    body.pop();
    assert_eq!(raw_request(&body).await, ProtocolError::Truncated);
    assert_eq!(raw_request(&[]).await, ProtocolError::Closed);
}

#[tokio::test]
async fn rejects_invalid_request_fields_at_ingress() {
    let launch = serde_json::to_value(launch()).unwrap();
    for (path, value, error) in [
        ("/key/run", 0.into(), ProtocolError::InvalidRunId),
        ("/body/launch_ms", 0.into(), ProtocolError::InvalidMessage),
        (
            "/body/stop_ms",
            (MAX_BUDGET_MS + 1).into(),
            ProtocolError::InvalidMessage,
        ),
        ("/body/admit_ms", 5.into(), ProtocolError::InvalidBudget),
        (
            "/body/link",
            "https://example.test/abc-defg-hij".into(),
            ProtocolError::InvalidMessage,
        ),
    ] {
        let mut malformed = launch.clone();
        *malformed.pointer_mut(path).unwrap() = value;
        assert_eq!(
            raw_request(&frame(&serde_json::to_vec(&malformed).unwrap())).await,
            error
        );
    }
    let mut unexpected = launch;
    unexpected["body"]["unknown_field"] = true.into();
    assert_eq!(
        raw_request(&frame(&serde_json::to_vec(&unexpected).unwrap())).await,
        ProtocolError::InvalidMessage
    );
}

#[tokio::test]
async fn rejects_stale_and_wrong_capture_acks_and_wrong_ack_kind() {
    for (key, body, expected) in [
        (
            RunKey {
                run: RunId(8),
                ..key()
            },
            Response::ReapAck {
                status: ReapStatus::Reaped,
            },
            ProtocolError::WrongRun,
        ),
        (
            RunKey {
                capture: CaptureId([8; 16]),
                ..key()
            },
            Response::ReapAck {
                status: ReapStatus::Reaped,
            },
            ProtocolError::WrongRun,
        ),
        (
            key(),
            Response::LaunchAck {
                status: LaunchStatus::Requested,
            },
            ProtocolError::UnexpectedMessage,
        ),
    ] {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut service = ControlSocket::new(stream);
        service.send_request(&reap(), by()).await.unwrap();
        wire::read::<Request>(&mut peer).await.unwrap();
        let bytes = serde_json::to_vec(&RunMessage { key, body }).unwrap();
        peer.write_all(&frame(&bytes)).await.unwrap();
        assert!(matches!(service.read_response(by()).await, Err(error) if error == expected));
        assert!(matches!(
            service.read_response(by()).await,
            Err(ProtocolError::Closed)
        ));
    }
}

#[tokio::test]
async fn rejects_malformed_audio_and_labels_after_launch() {
    for (body, expected) in [
        (
            Response::Audio {
                start_sample: 0,
                sample_count: 0,
                pcm16le: vec![],
            },
            ProtocolError::InvalidAudio,
        ),
        (
            Response::Audio {
                start_sample: 0,
                sample_count: 1,
                pcm16le: vec![0],
            },
            ProtocolError::InvalidAudio,
        ),
        (
            Response::Audio {
                start_sample: u64::MAX,
                sample_count: 1,
                pcm16le: vec![0; 2],
            },
            ProtocolError::InvalidAudio,
        ),
        (
            Response::Audio {
                start_sample: 0,
                sample_count: MAX_PCM_SAMPLES as u16 + 1,
                pcm16le: vec![0; (MAX_PCM_SAMPLES + 1) * 2],
            },
            ProtocolError::InvalidMessage,
        ),
        (
            Response::AudioLoss {
                start_sample: 3,
                end_sample: 3,
            },
            ProtocolError::InvalidAudio,
        ),
        (
            Response::Speaker {
                observed_at_sample: 0,
                coverage: None,
                participant: Some(SpeakerLabel {
                    participant_id: "p1".into(),
                    display_name: Some("x".repeat(MAX_LABEL_BYTES + 1)),
                }),
            },
            ProtocolError::InvalidMessage,
        ),
    ] {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut service = ControlSocket::new(stream);
        service.send_request(&launch(), by()).await.unwrap();
        wire::read::<Request>(&mut peer).await.unwrap();
        wire::write(
            &mut peer,
            &response(Response::LaunchAck {
                status: LaunchStatus::Requested,
            }),
        )
        .await
        .unwrap();
        service.read_response(by()).await.unwrap();

        let bytes = serde_json::to_vec(&response(body)).unwrap();
        peer.write_all(&frame(&bytes)).await.unwrap();
        assert!(matches!(service.read_response(by()).await, Err(error) if error == expected));
    }
}

#[tokio::test]
async fn missing_or_stalled_reap_reply_drops_connection() {
    let (mut service, mut sidecar) = pair();
    service.send_request(&reap(), by()).await.unwrap();
    sidecar.read_request(by()).await.unwrap();
    drop(sidecar);
    assert!(matches!(
        service.read_response(by()).await,
        Err(ProtocolError::Closed)
    ));

    let (mut writer, reader) = UnixStream::pair().unwrap();
    writer.write_all(&[VERSION]).await.unwrap();
    let mut sidecar = ControlSocket::new(reader);
    let deadline = Instant::now() + Duration::from_millis(10);
    assert_eq!(
        sidecar.read_request(deadline).await.unwrap_err(),
        ProtocolError::TimedOut
    );
    assert_eq!(
        sidecar.read_request(by()).await.unwrap_err(),
        ProtocolError::Closed
    );
    assert_eq!(
        writer.read_u8().await.unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
}

#[test]
fn remaining_budgets_are_positive_bounded_and_rounded_down() {
    let now = Duration::from_secs(1);
    let remaining = |micros| Budget::remaining(now, Duration::from_micros(micros));
    assert_eq!(remaining(999_999), Err(ProtocolError::InvalidBudget));
    assert_eq!(remaining(1_000_000), Err(ProtocolError::InvalidBudget));
    assert_eq!(remaining(1_000_999), Err(ProtocolError::InvalidBudget));
    assert_eq!(
        remaining(1_001_999).unwrap().duration(),
        Duration::from_millis(1)
    );
    assert_eq!(
        Budget::try_from(MAX_BUDGET_MS + 1),
        Err(ProtocolError::InvalidBudget)
    );
}
