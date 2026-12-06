use super::*;

use serde::{Deserializer, Serializer, de::DeserializeOwned};

#[derive(Deserialize, Serialize)]
#[serde(remote = "RunKey", deny_unknown_fields)]
pub(super) struct RunKeyFields {
    #[serde(with = "CaptureIdBytes")]
    capture: CaptureId,
    #[serde(with = "RunIdNumber")]
    run: RunId,
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "CaptureId")]
struct CaptureIdBytes([u8; 16]);

#[derive(Deserialize, Serialize)]
#[serde(remote = "RunId")]
struct RunIdNumber(u64);

#[derive(Deserialize, Serialize)]
#[serde(remote = "LaunchStatus", rename_all = "snake_case")]
pub(super) enum LaunchAck {
    Requested,
    Rejected,
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "ReapStatus", rename_all = "snake_case")]
pub(super) enum ReapAck {
    Pending,
    Reaped,
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "JoinFailure", rename_all = "snake_case")]
pub(super) enum GuestJoinFailure {
    #[serde(skip)]
    TranscriptionConfigurationUnavailable,
    #[serde(skip)]
    TranscriptionUnauthorized,
    #[serde(skip)]
    TranscriptionQuota,
    #[serde(skip)]
    TranscriptionPreflightTimeout,
    #[serde(skip)]
    TranscriptionUnavailable,
    BrowserLaunchFailed,
    BrowserLaunchTimeout,
    AdmissionDenied,
    PolicyBlocked,
    IdentityChallenge,
    AdmissionTimeout,
    LobbyTimeout,
}

pub(super) mod link {
    use super::*;

    pub fn serialize<S: Serializer>(link: &MeetingLink, out: S) -> Result<S::Ok, S::Error> {
        out.serialize_str(link.as_str())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<MeetingLink, D::Error> {
        String::deserialize(input)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

pub(super) mod pcm {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};

    pub fn serialize<S: Serializer>(pcm: &[u8], out: S) -> Result<S::Ok, S::Error> {
        out.serialize_str(&STANDARD.encode(pcm))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(input)?;
        const MAX_ENCODED: usize = (MAX_PCM_SAMPLES * 2).div_ceil(3) * 4;
        if encoded.len() > MAX_ENCODED {
            return Err(serde::de::Error::custom("PCM exceeds frame sample limit"));
        }
        STANDARD.decode(encoded).map_err(serde::de::Error::custom)
    }
}

pub(super) async fn read<T: Validate + DeserializeOwned>(
    stream: &mut UnixStream,
) -> Result<RunMessage<T>, ProtocolError> {
    let mut version = [0];
    if stream.read(&mut version).await.map_err(io_error)? == 0 {
        return Err(ProtocolError::Closed);
    }
    if version[0] != VERSION {
        return Err(ProtocolError::WrongVersion);
    }
    let mut length = [0; 4];
    stream.read_exact(&mut length).await.map_err(io_error)?;
    let size = u32::from_be_bytes(length) as usize;
    if !(1..=MAX_BODY_BYTES).contains(&size) {
        return Err(ProtocolError::FrameSize);
    }
    let mut body = vec![0; size];
    stream.read_exact(&mut body).await.map_err(io_error)?;
    let message: RunMessage<T> =
        serde_json::from_slice(&body).map_err(|_| ProtocolError::InvalidMessage)?;
    message.validate()?;
    Ok(message)
}

pub(super) async fn write<T: Validate + Serialize>(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    message: &RunMessage<T>,
) -> Result<(), ProtocolError> {
    message.validate()?;
    let body = serde_json::to_vec(message).map_err(|_| ProtocolError::InvalidMessage)?;
    if body.len() > MAX_BODY_BYTES {
        return Err(ProtocolError::FrameSize);
    }
    let mut header = [VERSION; 5];
    header[1..].copy_from_slice(&(body.len() as u32).to_be_bytes());
    stream.write_all(&header).await.map_err(io_error)?;
    stream.write_all(&body).await.map_err(io_error)
}

fn io_error(error: io::Error) -> ProtocolError {
    match error.kind() {
        io::ErrorKind::UnexpectedEof => ProtocolError::Truncated,
        kind => ProtocolError::Io(kind),
    }
}
