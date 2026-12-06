use super::*;

const DIRECT: &str = "https://teams.microsoft.com/meet/123456789?pwd=synthetic-passcode";
const ID: CaptureId = CaptureId([7; 16]);

#[test]
fn accepts_documented_shapes_and_preserves_wire_components() {
    for (input, normalized, provider) in [
        (
            "HTTPS://Meet.Google.Com:443/abc-defg-hij?authuser=0",
            "https://meet.google.com/abc-defg-hij?authuser=0",
            MeetingProvider::GoogleMeet,
        ),
        (DIRECT, DIRECT, MeetingProvider::MicrosoftTeams),
        (
            "https://teams.microsoft.com/l/meetup-join/19%3Ameeting_ZmFrZQ%40thread.v2/0?context=%7b%22Tid%22%3a%22synthetic%22%7d",
            "https://teams.microsoft.com/l/meetup-join/19%3Ameeting_ZmFrZQ%40thread.v2/0?context=%7b%22Tid%22%3a%22synthetic%22%7d",
            MeetingProvider::MicrosoftTeams,
        ),
        (
            "https://teams.microsoft.com/l/meetup-join/19:meeting_ZmFrZQ@thread.skype/0?",
            "https://teams.microsoft.com/l/meetup-join/19:meeting_ZmFrZQ@thread.skype/0?",
            MeetingProvider::MicrosoftTeams,
        ),
    ] {
        let link: MeetingLink = input.parse().unwrap();
        assert_eq!(link.provider(), provider);
        assert!(link.as_str() == normalized);
    }
}

#[test]
fn rejects_ambiguous_and_unsupported_links() {
    for input in [
        "/abc-defg-hij",
        "//meet.google.com/abc-defg-hij",
        "https:/meet.google.com/abc-defg-hij",
        "https:///meet.google.com/abc-defg-hij",
        "http://meet.google.com/abc-defg-hij",
        "https://meet.google.com.evil.example/abc-defg-hij",
        "https://meet.google.com./abc-defg-hij",
        "https://%6deet.google.com/abc-defg-hij",
        "https://other.example@meet.google.com/abc-defg-hij",
        "https://@meet.google.com/abc-defg-hij",
        "https://meet.google.com:444/abc-defg-hij",
        "https://meet.google.com:0443/abc-defg-hij",
        "https://meet.google.com:/abc-defg-hij",
        "https://meet.google.com/abc-defg-hij#",
        "https://meet.google.com/ABC-defg-hij",
        "https://meet.google.com/abc-defg-hij/",
        "https://meet.google.com/./abc-defg-hij",
        "https://meet.google.com/%2e%2e/abc-defg-hij",
        "https://meet.google.com/abc%2ddefg-hij",
        "https://meet.google.com/abc-defg-hij?x=%",
        "https://meet.google.com/abc-defg-hij?x=%GG",
        "https://meet.google.com/abc-defg-hij?x=%252f",
        "https://meet.google.com/abc-defg-hij?x=%00",
        "https://meet.google.com/abc-defg-hij?x=%20",
        "https://meet.google.com/abc-defg-hij?x=%5c",
        "https://meet.google.com/abc-defg-hij?x=raw space",
        "https://meet.google.com/abc-defg-hij\t",
        "https://meet.google.com/abc-defg-hij\u{00a0}",
        "https://meet.google.com\\abc-defg-hij",
        "https://teams.live.com/meet/123",
        "https://teams.microsoft.com/l/chat/123",
        "https://teams.microsoft.com/meet/",
        "https://teams.microsoft.com/meet/abc",
        "https://teams.microsoft.com/meet/123/456",
        "https://teams.microsoft.com/l/meetup-join/arbitrary/0",
        "https://teams.microsoft.com/l/meetup-join/19%253ameeting_ZmFrZQ%40thread.v2/0",
        "https://teams.microsoft.com/l/meetup-join/19%3ameeting_Zm%2fFrZQ%40thread.v2/0",
        "https://teams.microsoft.com/l/meetup-join/19%3ameeting_ZmFrZQ%40thread.v2/1",
    ] {
        assert_eq!(
            input.parse::<MeetingLink>(),
            Err(MeetingLinkError::InvalidLink)
        );
    }
}

#[test]
fn digests_scope_exact_normalized_identity_to_capture_and_key() {
    let codec = MeetingLinkCodec::new(&[1; 32]).unwrap();
    let another_codec = MeetingLinkCodec::new(&[2; 32]).unwrap();
    let link = DIRECT.parse().unwrap();
    let digest = codec.digest(ID, &link);
    let equivalent = "HTTPS://TEAMS.MICROSOFT.COM:443/meet/123456789?pwd=synthetic-passcode"
        .parse()
        .unwrap();
    assert_eq!(codec.digest(ID, &equivalent), digest);
    assert_ne!(codec.digest(CaptureId([8; 16]), &link), digest);
    assert_ne!(another_codec.digest(ID, &link), digest);
    for changed in [
        "https://teams.microsoft.com/meet/123456789?pwd=changed",
        "https://teams.microsoft.com/meet/123456780?pwd=synthetic-passcode",
        "https://teams.microsoft.com/meet/123456789?pwd=%73ynthetic-passcode",
    ] {
        assert_ne!(codec.digest(ID, &changed.parse().unwrap()), digest);
    }
}

#[test]
fn round_trips_randomized_envelopes_and_rejects_tampering() {
    let codec = MeetingLinkCodec::new(&[1; 32]).unwrap();
    let link = DIRECT.parse().unwrap();
    let sealed = codec.seal(ID, &link).unwrap();
    let bytes = sealed.as_bytes();
    let another = codec.seal(ID, &link).unwrap();
    assert_ne!(bytes[1..HEADER_BYTES], another.as_bytes()[1..HEADER_BYTES]);
    assert!(bytes[HEADER_BYTES..] != another.as_bytes()[HEADER_BYTES..]);
    assert!(codec.open(ID, bytes).unwrap() == link);

    let invalid = Err(MeetingLinkError::InvalidEnvelope);
    assert_eq!(codec.open(CaptureId([8; 16]), bytes), invalid);
    assert_eq!(
        MeetingLinkCodec::new(&[2; 32]).unwrap().open(ID, bytes),
        invalid
    );
    for index in [0, 1, HEADER_BYTES, bytes.len() - 1] {
        let mut modified = bytes.to_vec();
        modified[index] ^= 1;
        assert_eq!(codec.open(ID, &modified), invalid);
    }
    for end in 0..bytes.len() {
        assert_eq!(codec.open(ID, &bytes[..end]), invalid);
    }
    let mut extended = bytes.to_vec();
    extended.push(0);
    assert_eq!(codec.open(ID, &extended), invalid);

    assert_eq!(format!("{sealed:?}"), "SealedMeetingLink([redacted])");
    assert_eq!(format!("{codec:?}"), "MeetingLinkCodec([redacted])");
    assert_eq!(
        format!("{link:?}"),
        "MeetingLink { provider: MicrosoftTeams, .. }"
    );
}

#[test]
fn enforces_link_and_envelope_size_limits() {
    let prefix = "https://meet.google.com/abc-defg-hij?x=";
    let input = format!("{prefix}{}", "a".repeat(MAX_LINK_BYTES - prefix.len()));
    let codec = MeetingLinkCodec::new(&[1; 32]).unwrap();
    let link = input.parse().unwrap();
    let sealed = codec.seal(ID, &link).unwrap();
    assert_eq!(sealed.as_bytes().len(), MAX_LINK_BYTES + ENVELOPE_OVERHEAD);
    assert!(codec.open(ID, sealed.as_bytes()).unwrap() == link);
    assert_eq!(
        (input + "a").parse::<MeetingLink>(),
        Err(MeetingLinkError::InvalidLink)
    );

    let mut oversized = sealed.as_bytes().to_vec();
    oversized.push(0);
    assert_eq!(
        codec.open(ID, &oversized),
        Err(MeetingLinkError::InvalidEnvelope)
    );
}

#[test]
fn authenticated_invalid_plaintext_is_rejected_by_the_parser() {
    let codec = MeetingLinkCodec::new(&[1; 32]).unwrap();
    // Bypass the type invariant only inside this test to simulate an older writer.
    let invalid = MeetingLink {
        provider: MeetingProvider::GoogleMeet,
        url: "https://example.invalid/abc-defg-hij".to_owned(),
    };
    let sealed = codec.seal(ID, &invalid).unwrap();
    assert_eq!(
        codec.open(ID, sealed.as_bytes()),
        Err(MeetingLinkError::InvalidEnvelope)
    );
}
