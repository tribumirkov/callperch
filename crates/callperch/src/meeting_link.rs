//! Validated provider URLs and their capture-scoped journal representation.

use std::{fmt, str::FromStr};

use http::Uri;
use ring::{
    aead, hkdf, hmac,
    rand::{SecureRandom, SystemRandom},
};

use crate::journal::CaptureId;

const MAX_LINK_BYTES: usize = 4096;
const VERSION: u8 = 1;
const HEADER_BYTES: usize = 1 + aead::NONCE_LEN;
const ENVELOPE_OVERHEAD: usize = HEADER_BYTES + aead::MAX_TAG_LEN;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MeetingProvider {
    GoogleMeet,
    MicrosoftTeams,
}

impl MeetingProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GoogleMeet => "google_meet",
            Self::MicrosoftTeams => "microsoft_teams",
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
/// A provider join URL bounded to 4096 input bytes. Parsing canonicalizes the
/// scheme, host, and default port while preserving the original path and query.
pub struct MeetingLink {
    provider: MeetingProvider,
    url: String,
}

impl MeetingLink {
    pub fn provider(&self) -> MeetingProvider {
        self.provider
    }

    /// Exposes the sensitive URL for navigation.
    pub fn as_str(&self) -> &str {
        &self.url
    }
}

impl fmt::Debug for MeetingLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeetingLink")
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

impl FromStr for MeetingLink {
    type Err = MeetingLinkError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        use MeetingLinkError::InvalidLink;

        // The raw check also prevents the URI parser from discarding a fragment.
        if input.len() > MAX_LINK_BYTES
            || !input
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'#' | b'\\'))
        {
            return Err(InvalidLink);
        }
        let uri: Uri = input.parse().map_err(|_| InvalidLink)?;
        if uri.scheme_str() != Some("https") {
            return Err(InvalidLink);
        }
        let authority = uri.authority().ok_or(InvalidLink)?.as_str();
        let host = authority.strip_suffix(":443").unwrap_or(authority);
        let (provider, host) = if host.eq_ignore_ascii_case("meet.google.com") {
            (MeetingProvider::GoogleMeet, "meet.google.com")
        } else if host.eq_ignore_ascii_case("teams.microsoft.com") {
            (MeetingProvider::MicrosoftTeams, "teams.microsoft.com")
        } else {
            return Err(InvalidLink);
        };
        let valid_path = match provider {
            MeetingProvider::GoogleMeet => google_meet_path(uri.path()),
            MeetingProvider::MicrosoftTeams => teams_path(uri.path()),
        };
        if !valid_path || uri.query().is_some_and(|query| !valid_query(query)) {
            return Err(InvalidLink);
        }
        let path_and_query = uri.path_and_query().ok_or(InvalidLink)?;
        Ok(Self {
            provider,
            url: format!("https://{host}{path_and_query}"),
        })
    }
}

fn google_meet_path(path: &str) -> bool {
    let code = path.strip_prefix('/').unwrap_or_default();
    matches!(
        code.as_bytes(),
        [
            b'a'..=b'z',
            b'a'..=b'z',
            b'a'..=b'z',
            b'-',
            b'a'..=b'z',
            b'a'..=b'z',
            b'a'..=b'z',
            b'a'..=b'z',
            b'-',
            b'a'..=b'z',
            b'a'..=b'z',
            b'a'..=b'z'
        ]
    )
}

fn teams_path(path: &str) -> bool {
    if let Some(id) = path.strip_prefix("/meet/") {
        return !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit());
    }
    // The documented meeting thread permits literal or escaped ':' and '@'.
    let Some(thread) = path
        .strip_prefix("/l/meetup-join/")
        .and_then(|path| path.strip_suffix("/0"))
    else {
        return false;
    };
    let Some(thread) = thread
        .strip_prefix("19:meeting_")
        .or_else(|| thread.strip_prefix("19%3ameeting_"))
        .or_else(|| thread.strip_prefix("19%3Ameeting_"))
    else {
        return false;
    };
    let Some(id) = thread
        .strip_suffix("thread.v2")
        .or_else(|| thread.strip_suffix("thread.skype"))
        .and_then(|thread| {
            thread
                .strip_suffix('@')
                .or_else(|| thread.strip_suffix("%40"))
        })
    else {
        return false;
    };
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_query(query: &str) -> bool {
    // Preserve the wire spelling, including Teams' percent-encoded context JSON.
    // Block nested escapes, escaped whitespace/control bytes and backslashes.
    let mut bytes = query.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let Some(high) = bytes.next().and_then(hex_digit) else {
                return false;
            };
            let Some(low) = bytes.next().and_then(hex_digit) else {
                return false;
            };
            let decoded = high * 16 + low;
            if !decoded.is_ascii_graphic() || matches!(decoded, b'%' | b'\\') {
                return false;
            }
        } else if !byte.is_ascii_alphanumeric() && !b"-._~!$&()*+,;=:@/?".contains(&byte) {
            return false;
        }
    }
    true
}

pub(crate) fn hex_digit(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MeetingLinkError {
    InvalidLink,
    SealFailed,
    InvalidEnvelope,
}

impl fmt::Display for MeetingLinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidLink => "invalid or unsupported meeting link",
            Self::SealFailed => "could not seal meeting link",
            Self::InvalidEnvelope => "invalid sealed meeting link",
        })
    }
}

impl std::error::Error for MeetingLinkError {}

/// Opaque journal bytes in version, nonce, ciphertext, tag order.
pub struct SealedMeetingLink(Vec<u8>);

impl SealedMeetingLink {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for SealedMeetingLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SealedMeetingLink([redacted])")
    }
}

/// Derives independent sealing and fingerprint keys from a deployment-owned key.
pub struct MeetingLinkCodec {
    aead: aead::LessSafeKey,
    fingerprint: hmac::Key,
}

impl fmt::Debug for MeetingLinkCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MeetingLinkCodec([redacted])")
    }
}

impl MeetingLinkCodec {
    /// Use a uniformly random deployment key and keep it stable across journal reopens.
    pub fn new(deployment_key: &[u8; 32]) -> Result<Self, MeetingLinkError> {
        let algorithm = &aead::CHACHA20_POLY1305;
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, b"callperch meeting links v1")
            .extract(deployment_key);
        let aead_key = prk
            .expand(&[b"seal"], algorithm)
            .map_err(|_| MeetingLinkError::SealFailed)?;
        let fingerprint_key = prk
            .expand(&[b"fingerprint"], hmac::HMAC_SHA256)
            .map_err(|_| MeetingLinkError::SealFailed)?;

        Ok(Self {
            aead: aead::LessSafeKey::new(aead_key.into()),
            fingerprint: fingerprint_key.into(),
        })
    }

    pub fn digest(&self, id: CaptureId, link: &MeetingLink) -> [u8; 32] {
        let mut mac = hmac::Context::with_key(&self.fingerprint);
        mac.update(&id.0);
        mac.update(link.as_str().as_bytes());
        let mut digest = [0; 32];
        digest.copy_from_slice(mac.sign().as_ref());
        digest
    }

    pub fn seal(
        &self,
        id: CaptureId,
        link: &MeetingLink,
    ) -> Result<SealedMeetingLink, MeetingLinkError> {
        let mut nonce = [0; aead::NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| MeetingLinkError::SealFailed)?;
        let mut bytes = Vec::with_capacity(ENVELOPE_OVERHEAD + link.as_str().len());
        bytes.push(VERSION);
        bytes.extend_from_slice(&nonce);
        bytes.extend_from_slice(link.as_str().as_bytes());
        let tag = self
            .aead
            .seal_in_place_separate_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                associated_data(id),
                &mut bytes[HEADER_BYTES..],
            )
            .map_err(|_| MeetingLinkError::SealFailed)?;
        bytes.extend_from_slice(tag.as_ref());
        Ok(SealedMeetingLink(bytes))
    }

    pub fn open(&self, id: CaptureId, sealed: &[u8]) -> Result<MeetingLink, MeetingLinkError> {
        use MeetingLinkError::InvalidEnvelope;

        if sealed.len() <= ENVELOPE_OVERHEAD
            || sealed.len() > MAX_LINK_BYTES + ENVELOPE_OVERHEAD
            || sealed[0] != VERSION
        {
            return Err(InvalidEnvelope);
        }
        let nonce = aead::Nonce::try_assume_unique_for_key(&sealed[1..HEADER_BYTES])
            .map_err(|_| InvalidEnvelope)?;
        let mut buffer = sealed[HEADER_BYTES..].to_vec();
        let plaintext = self
            .aead
            .open_in_place(nonce, associated_data(id), &mut buffer)
            .map_err(|_| InvalidEnvelope)?;
        let url = std::str::from_utf8(plaintext).map_err(|_| InvalidEnvelope)?;
        url.parse().map_err(|_| InvalidEnvelope)
    }
}

fn associated_data(id: CaptureId) -> aead::Aad<[u8; 17]> {
    let mut bytes = [VERSION; 17];
    bytes[1..].copy_from_slice(&id.0);
    aead::Aad::from(bytes)
}

#[cfg(test)]
mod tests;
