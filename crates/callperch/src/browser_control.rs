//! Private service-to-sidecar protocol. Socket creation and process ownership
//! belong to deployment and the supervisor, respectively.

use std::{io, time::Duration};

use capture_core::{JoinFailure, RunId, audio::SampleInterval};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::{Instant, sleep_until},
};

use crate::{
    journal::CaptureId,
    meeting_link::MeetingLink,
    runner::{Launch, LaunchStatus, ReapStatus, RunKey},
};

mod wire;

const VERSION: u8 = 1;
const MAX_BODY_BYTES: usize = 8 * 1024;
const MAX_BUDGET_MS: u32 = 24 * 60 * 60 * 1_000;
const MAX_LABEL_BYTES: usize = 256;
pub const PCM_SAMPLE_RATE: u32 = 24_000;
pub const MAX_PCM_SAMPLES: usize = 2_400;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct Budget(u32);

impl Budget {
    /// Round down to whole milliseconds so conversion cannot extend a deadline.
    pub fn remaining(now: Duration, deadline: Duration) -> Result<Self, ProtocolError> {
        let millis = deadline
            .checked_sub(now)
            .ok_or(ProtocolError::InvalidBudget)?
            .as_millis();
        u32::try_from(millis)
            .map_err(|_| ProtocolError::InvalidBudget)?
            .try_into()
    }

    pub fn duration(self) -> Duration {
        Duration::from_millis(self.0.into())
    }
}

impl TryFrom<u32> for Budget {
    type Error = ProtocolError;

    fn try_from(millis: u32) -> Result<Self, Self::Error> {
        if !(1..=MAX_BUDGET_MS).contains(&millis) {
            return Err(ProtocolError::InvalidBudget);
        }
        Ok(Self(millis))
    }
}

impl From<Budget> for u32 {
    fn from(budget: Budget) -> Self {
        budget.0
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Launch {
        #[serde(with = "wire::link")]
        link: MeetingLink,
        launch_ms: Budget,
        admit_ms: Budget,
        stop_ms: Budget,
    },
    CancelOrReap {
        cleanup_ms: Budget,
    },
}

impl Request {
    pub fn launch(launch: Launch<'_>, now: Duration) -> Result<RunMessage<Self>, ProtocolError> {
        let message = RunMessage {
            key: launch.key,
            body: Self::Launch {
                link: launch.link.clone(),
                launch_ms: Budget::remaining(now, launch.launch_by)?,
                admit_ms: Budget::remaining(now, launch.admit_by)?,
                stop_ms: Budget::remaining(now, launch.stop_at)?,
            },
        };
        message.validate()?;
        Ok(message)
    }

    pub fn cancel_or_reap(
        key: RunKey,
        now: Duration,
        deadline: Duration,
    ) -> Result<RunMessage<Self>, ProtocolError> {
        let message = RunMessage {
            key,
            body: Self::CancelOrReap {
                cleanup_ms: Budget::remaining(now, deadline)?,
            },
        };
        message.validate()?;
        Ok(message)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    LaunchAck {
        #[serde(with = "wire::LaunchAck")]
        status: LaunchStatus,
    },
    ReapAck {
        #[serde(with = "wire::ReapAck")]
        status: ReapStatus,
    },
    BrowserStarted,
    Lobby,
    Admitted,
    AudioReady,
    JoinFailed {
        #[serde(with = "wire::GuestJoinFailure")]
        reason: JoinFailure,
    },
    Ended {
        reason: GuestEnd,
    },
    Speaker {
        /// Position at observation time on the input sample clock.
        observed_at_sample: u64,
        participant: Option<SpeakerLabel>,
        /// Independently aligned proof for the next exact PCM frame.
        /// Observation time alone never conveys coverage.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        coverage: Option<SpeakerCoverage>,
    },
    Audio {
        start_sample: u64,
        sample_count: u16,
        #[serde(with = "wire::pcm")]
        pcm16le: Vec<u8>,
    },
    AudioLoss {
        start_sample: u64,
        end_sample: u64,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestEnd {
    MeetingEnded,
    HardStop,
    Removed,
    BrowserInterrupted,
    AudioDropped,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SpeakerCoverage {
    pub start_sample: u64,
    pub end_sample: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SpeakerLabel {
    pub participant_id: String,
    pub display_name: Option<String>,
}

impl std::fmt::Debug for SpeakerLabel {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("SpeakerLabel").finish_non_exhaustive()
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunMessage<T> {
    #[serde(with = "wire::RunKeyFields")]
    pub key: RunKey,
    pub body: T,
}

impl<T> RunMessage<T> {
    fn validate(&self) -> Result<(), ProtocolError>
    where
        T: Validate,
    {
        if self.key.run == RunId(0) || self.key.run.0 > i64::MAX as u64 {
            return Err(ProtocolError::InvalidRunId);
        }
        self.body.validate()
    }
}

trait Validate {
    fn validate(&self) -> Result<(), ProtocolError>;
}

impl Validate for Request {
    fn validate(&self) -> Result<(), ProtocolError> {
        if let Self::Launch {
            launch_ms,
            admit_ms,
            stop_ms,
            ..
        } = self
            && !(launch_ms.0 <= admit_ms.0 && admit_ms.0 < stop_ms.0)
        {
            return Err(ProtocolError::InvalidBudget);
        }
        Ok(())
    }
}

impl Validate for Response {
    fn validate(&self) -> Result<(), ProtocolError> {
        match self {
            Self::Speaker {
                participant: Some(label),
                ..
            } => {
                if !valid_label(&label.participant_id)
                    || label
                        .display_name
                        .as_deref()
                        .is_some_and(|name| !valid_label(name))
                {
                    return Err(ProtocolError::InvalidMessage);
                }
            }
            Self::Audio {
                start_sample,
                sample_count,
                pcm16le,
            } => {
                let samples = usize::from(*sample_count);
                if !(1..=MAX_PCM_SAMPLES).contains(&samples) || pcm16le.len() != samples * 2 {
                    return Err(ProtocolError::InvalidAudio);
                }
                start_sample
                    .checked_add(u64::from(*sample_count))
                    .ok_or(ProtocolError::InvalidAudio)?;
            }
            Self::AudioLoss {
                start_sample,
                end_sample,
            } => {
                SampleInterval::new(*start_sample, *end_sample)
                    .map_err(|_| ProtocolError::InvalidAudio)?;
            }
            _ => {}
        }
        Ok(())
    }
}

fn valid_label(label: &str) -> bool {
    label.len() <= MAX_LABEL_BYTES
        && !label.trim().is_empty()
        && !label.chars().any(char::is_control)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolError {
    Closed,
    Truncated,
    Io(io::ErrorKind),
    TimedOut,
    WrongVersion,
    FrameSize,
    InvalidMessage,
    InvalidBudget,
    InvalidRunId,
    InvalidAudio,
    WrongRun,
    UnexpectedMessage,
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "browser control protocol: {self:?}")
    }
}

impl std::error::Error for ProtocolError {}

/// One request per connection. Launch streams an acknowledgement followed by
/// observations. Cancel or reap uses a separate connection for its acknowledgement.
pub struct ControlSocket {
    stream: Option<UnixStream>,
    exchange: Exchange,
}

#[derive(Clone, Copy)]
enum Exchange {
    New,
    AwaitingAck {
        key: RunKey,
        launch: bool,
        service: bool,
    },
    Observing {
        key: RunKey,
        service: bool,
    },
    Done,
}

impl ControlSocket {
    pub fn new(stream: UnixStream) -> Self {
        Self {
            stream: Some(stream),
            exchange: Exchange::New,
        }
    }

    pub async fn send_request(
        &mut self,
        request: &RunMessage<Request>,
        by: Instant,
    ) -> Result<(), ProtocolError> {
        self.require_new()?;
        self.write(request, by).await?;
        self.begin(request, true);
        Ok(())
    }

    pub async fn read_request(
        &mut self,
        by: Instant,
    ) -> Result<RunMessage<Request>, ProtocolError> {
        self.require_new()?;
        let request = self.read(by).await?;
        self.begin(&request, false);
        Ok(request)
    }

    pub async fn send_response(
        &mut self,
        response: &RunMessage<Response>,
        by: Instant,
    ) -> Result<(), ProtocolError> {
        let next = self.after_response(response, false)?;
        self.write(response, by).await?;
        self.finish_response(next);
        Ok(())
    }

    pub async fn read_response(
        &mut self,
        by: Instant,
    ) -> Result<RunMessage<Response>, ProtocolError> {
        let response = self.read(by).await?;
        let next = self.after_response(&response, true)?;
        self.finish_response(next);
        Ok(response)
    }

    #[cfg(any(target_os = "linux", test))]
    /// On a launch exchange the peer must stay connected and send no more bytes.
    pub(crate) async fn peer_activity(&self) {
        if let Some(stream) = &self.stream {
            peer_activity(stream).await;
        }
    }

    fn require_new(&mut self) -> Result<(), ProtocolError> {
        if !matches!(self.exchange, Exchange::New) {
            self.stream = None;
            return Err(ProtocolError::UnexpectedMessage);
        }
        Ok(())
    }

    fn begin(&mut self, request: &RunMessage<Request>, service: bool) {
        self.exchange = Exchange::AwaitingAck {
            key: request.key,
            launch: matches!(request.body, Request::Launch { .. }),
            service,
        };
    }

    fn after_response(
        &mut self,
        response: &RunMessage<Response>,
        service: bool,
    ) -> Result<Exchange, ProtocolError> {
        let result = match self.exchange {
            Exchange::AwaitingAck { key, .. } | Exchange::Observing { key, .. }
                if key != response.key =>
            {
                Err(ProtocolError::WrongRun)
            }
            Exchange::AwaitingAck {
                key,
                launch: true,
                service: owner,
            } if owner == service => match response.body {
                Response::LaunchAck {
                    status: LaunchStatus::Requested,
                } => Ok(Exchange::Observing { key, service }),
                Response::LaunchAck {
                    status: LaunchStatus::Rejected,
                } => Ok(Exchange::Done),
                _ => Err(ProtocolError::UnexpectedMessage),
            },
            Exchange::AwaitingAck {
                launch: false,
                service: owner,
                ..
            } if owner == service && matches!(response.body, Response::ReapAck { .. }) => {
                Ok(Exchange::Done)
            }
            Exchange::Observing { service: owner, .. }
                if owner == service
                    && !matches!(
                        response.body,
                        Response::LaunchAck { .. } | Response::ReapAck { .. }
                    ) =>
            {
                Ok(Exchange::Observing {
                    key: response.key,
                    service,
                })
            }
            _ => Err(ProtocolError::UnexpectedMessage),
        };
        if result.is_err() {
            self.stream = None;
        }
        result
    }

    fn finish_response(&mut self, next: Exchange) {
        self.exchange = next;
        if matches!(next, Exchange::Done) {
            self.stream = None;
        }
    }

    // Own the stream for the whole operation. Any I/O error, timeout or future
    // cancellation drops it, including after a partial header or body transfer.
    async fn read<T: Validate + serde::de::DeserializeOwned>(
        &mut self,
        by: Instant,
    ) -> Result<RunMessage<T>, ProtocolError> {
        let mut stream = self.stream.take().ok_or(ProtocolError::Closed)?;
        if Instant::now() >= by {
            return Err(ProtocolError::TimedOut);
        }
        let message = tokio::select! {
            biased;
            () = sleep_until(by) => return Err(ProtocolError::TimedOut),
            result = wire::read(&mut stream) => result?,
        };
        if Instant::now() >= by {
            return Err(ProtocolError::TimedOut);
        }
        self.stream = Some(stream);
        Ok(message)
    }

    async fn write<T: Validate + Serialize>(
        &mut self,
        message: &RunMessage<T>,
        by: Instant,
    ) -> Result<(), ProtocolError> {
        let mut stream = self.stream.take().ok_or(ProtocolError::Closed)?;
        if Instant::now() >= by {
            return Err(ProtocolError::TimedOut);
        }
        let monitor_peer = matches!(
            self.exchange,
            Exchange::AwaitingAck {
                launch: true,
                service: false,
                ..
            } | Exchange::Observing { service: false, .. }
        );
        let write = async {
            if monitor_peer {
                let (mut reader, mut writer) = stream.split();
                let mut unexpected = [0];
                tokio::select! {
                    biased;
                    _ = reader.read(&mut unexpected) => Err(ProtocolError::Closed),
                    result = wire::write(&mut writer, message) => result,
                }
            } else {
                wire::write(&mut stream, message).await
            }
        };
        tokio::select! {
            biased;
            () = sleep_until(by) => return Err(ProtocolError::TimedOut),
            result = write => result?,
        }
        if Instant::now() >= by {
            return Err(ProtocolError::TimedOut);
        }
        self.stream = Some(stream);
        Ok(())
    }
}

#[cfg(any(target_os = "linux", test))]
async fn peer_activity(stream: &UnixStream) {
    // Readiness can be spurious. EOF, extra input, and I/O errors all end
    // the launch exchange. This operation is cancellation safe.
    while stream.readable().await.is_ok() {
        match stream.try_read(&mut [0]) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            _ => break,
        }
    }
}

#[cfg(test)]
mod tests;
