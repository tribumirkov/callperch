mod transport;

pub use transport::RealtimeSocket;

use super::{TurnFailure, TurnId, TurnResult};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use capture_core::audio::SampleInterval;
use ring::digest::{SHA256, digest};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    fmt,
};

const RATE: usize = 24_000;
use super::MODEL;
const MAX_APPEND_SAMPLES: usize = RATE;
const MAX_TURN_SAMPLES: usize = 60 * RATE;
const MAX_EVENT_BYTES: usize = 256 * 1024;
const MAX_TEXT_BYTES: usize = 32 * 1024;
const MAX_ID_BYTES: usize = 128;
const MAX_PENDING: usize = 32;
// Keep item IDs for the whole session so stale ACKs can never bind a new turn.
const MAX_TURNS: u64 = 16_384;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireError {
    Unauthorized,
    Quota,
    Timeout,
    Closed,
    Transport,
    NotReady,
    InvalidAudio,
    Limit,
    Protocol,
    Backend,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unauthorized => "transcription backend rejected credentials or access",
            Self::Quota => "transcription backend quota or rate limit reached",
            Self::Timeout => "transcription operation timed out",
            Self::Closed => "transcription connection closed",
            Self::Transport => "transcription connection failed",
            Self::NotReady => "transcription session is not ready",
            Self::InvalidAudio => "invalid transcription audio range or sample count",
            Self::Limit => "transcription resource limit reached",
            Self::Protocol => "invalid transcription protocol event",
            Self::Backend => "transcription backend reported a session error",
        })
    }
}

impl std::error::Error for WireError {}

pub struct WireMessage(String);

impl WireMessage {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for WireMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WireMessage(..)")
    }
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Event {
    #[serde(rename = "session.created")]
    Created,
    #[serde(rename = "session.updated")]
    Updated { session: Session },
    #[serde(rename = "input_audio_buffer.committed")]
    Committed {
        item_id: String,
        #[serde(default, deserialize_with = "present_predecessor")]
        previous_item_id: Option<Option<String>>,
    },
    #[serde(rename = "conversation.item.input_audio_transcription.delta")]
    Delta {
        item_id: String,
        content_index: u32,
        delta: String,
    },
    #[serde(rename = "conversation.item.input_audio_transcription.completed")]
    Completed {
        item_id: String,
        content_index: u32,
        transcript: String,
    },
    #[serde(rename = "conversation.item.input_audio_transcription.failed")]
    Failed { item_id: String, content_index: u32 },
    #[serde(rename = "error")]
    Error { error: Option<SessionError> },
    #[serde(
        rename = "conversation.item.added",
        alias = "conversation.item.done",
        alias = "conversation.item.created",
        alias = "rate_limits.updated"
    )]
    Metadata,
}

#[derive(Deserialize)]
struct SessionError {
    code: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

impl SessionError {
    fn category(&self) -> WireError {
        match (self.code.as_deref(), self.kind.as_deref()) {
            (Some("invalid_api_key"), _) => WireError::Unauthorized,
            (Some("insufficient_quota" | "rate_limit_exceeded"), _)
            | (_, Some("insufficient_quota" | "rate_limit_exceeded")) => WireError::Quota,
            _ => WireError::Backend,
        }
    }
}

fn present_predecessor<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct Session {
    #[serde(rename = "type")]
    kind: String,
    audio: SessionAudio,
}

#[derive(Deserialize)]
struct SessionAudio {
    input: SessionInput,
}

#[derive(Deserialize)]
struct SessionInput {
    format: AudioFormat,
    transcription: Model,
    turn_detection: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct AudioFormat {
    #[serde(rename = "type")]
    kind: String,
    rate: usize,
}

#[derive(Deserialize)]
struct Model {
    model: String,
}

impl Session {
    fn matches_request(&self) -> bool {
        let input = &self.audio.input;
        self.kind == "transcription"
            && input.format.kind == "audio/pcm"
            && input.format.rate == RATE
            && input.transcription.model == MODEL
            && input.turn_detection.is_none()
    }
}

#[derive(Clone, Copy, Default)]
enum Phase {
    #[default]
    Initial,
    Updating,
    Ready,
    Failed(WireError),
}

struct Turn {
    id: TurnId,
    interval: SampleInterval,
}

type Outcome = Result<String, TurnFailure>;
type Fingerprint = Result<[u8; 32], TurnFailure>;

fn fingerprint(outcome: &Outcome) -> Fingerprint {
    outcome
        .as_ref()
        .map(|text| {
            let mut bytes = [0; 32];
            bytes.copy_from_slice(digest(&SHA256, text.as_bytes()).as_ref());
            bytes
        })
        .map_err(|failure| *failure)
}

struct Item {
    id: TurnId,
    state: ItemState,
}

enum ItemState {
    Pending(Turn),
    Finished(Fingerprint),
}

/// One fresh transcription session. Send returned messages once and in method
/// call order. Discard the adapter on transport failure. The transport owns
/// deadlines and delivery, including limiting frames before buffering them.
/// New commit acknowledgements must arrive in send order. Completions can
/// arrive in any order, including before their acknowledgement.
#[derive(Default)]
pub struct Realtime {
    phase: Phase,
    next_id: u64,
    last_end: u64,
    buffered_samples: usize,
    pending: usize,
    unacknowledged: VecDeque<Turn>,
    items: HashMap<String, Item>,
    early: HashMap<String, Outcome>,
}

impl Realtime {
    pub const ENDPOINT: &str = "wss://api.openai.com/v1/realtime?intent=transcription";

    /// Serialize the sole configuration update for this session.
    pub fn session_update(&mut self) -> Result<WireMessage, WireError> {
        match self.phase {
            Phase::Initial => self.phase = Phase::Updating,
            Phase::Failed(error) => return Err(error),
            _ => return Err(WireError::NotReady),
        }
        Ok(WireMessage(
            json!({
                "type": "session.update",
                "session": {
                    "type": "transcription",
                    "audio": {"input": {
                        "format": {"type": "audio/pcm", "rate": RATE},
                        "transcription": {"model": MODEL},
                        "turn_detection": null
                    }}
                }
            })
            .to_string(),
        ))
    }

    /// Append contiguous 24 kHz mono samples for the next client commit.
    pub fn append(&mut self, pcm: &[i16]) -> Result<WireMessage, WireError> {
        self.ready()?;
        if pcm.is_empty() {
            return Err(WireError::InvalidAudio);
        }
        if pcm.len() > MAX_APPEND_SAMPLES
            || self.buffered_samples + pcm.len() > MAX_TURN_SAMPLES
            || self.next_id == MAX_TURNS
        {
            return Err(WireError::Limit);
        }
        self.buffered_samples += pcm.len();
        Ok(Self::append_message(pcm))
    }

    fn append_message(pcm: &[i16]) -> WireMessage {
        let bytes: Vec<_> = pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        WireMessage(
            json!({
                "type": "input_audio_buffer.append",
                "audio": STANDARD.encode(bytes)
            })
            .to_string(),
        )
    }

    /// Commit the appended samples with their original capture range.
    /// Gaps between turns are allowed. A rejected commit leaves audio intact.
    pub fn commit(&mut self, interval: SampleInterval) -> Result<(TurnId, WireMessage), WireError> {
        self.ready()?;
        let samples = interval.samples();
        if samples.start < self.last_end
            || samples.end - samples.start != self.buffered_samples as u64
        {
            return Err(WireError::InvalidAudio);
        }
        if self.pending == MAX_PENDING || self.next_id == MAX_TURNS {
            return Err(WireError::Limit);
        }
        let id = TurnId(self.next_id);
        self.next_id += 1;
        self.pending += 1;
        self.last_end = samples.end;
        self.buffered_samples = 0;
        self.unacknowledged.push_back(Turn { id, interval });
        Ok((
            id,
            WireMessage(r#"{"type":"input_audio_buffer.commit"}"#.into()),
        ))
    }

    /// Consume one server message. Server errors permanently close the adapter.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<Option<TurnResult>, WireError> {
        if let Phase::Failed(error) = self.phase {
            return Err(error);
        }
        let result = self.receive_event(bytes);
        if let Err(error) = result {
            self.phase = Phase::Failed(error);
            self.early.clear();
            self.items.clear();
            self.unacknowledged.clear();
        }
        result
    }

    fn ready(&self) -> Result<(), WireError> {
        match self.phase {
            Phase::Ready => Ok(()),
            Phase::Failed(error) => Err(error),
            _ => Err(WireError::NotReady),
        }
    }

    fn receive_event(&mut self, bytes: &[u8]) -> Result<Option<TurnResult>, WireError> {
        if bytes.len() > MAX_EVENT_BYTES {
            return Err(WireError::Limit);
        }
        let event = serde_json::from_slice(bytes).map_err(|_| WireError::Protocol)?;
        match event {
            Event::Error { error } => {
                return Err(error
                    .as_ref()
                    .map_or(WireError::Backend, SessionError::category));
            }
            Event::Created if matches!(self.phase, Phase::Initial | Phase::Updating) => {
                return Ok(None);
            }
            Event::Updated { session }
                if matches!(self.phase, Phase::Updating) && session.matches_request() =>
            {
                self.phase = Phase::Ready;
                return Ok(None);
            }
            _ => {}
        }
        self.ready().map_err(|_| WireError::Protocol)?;
        match event {
            Event::Committed {
                item_id,
                previous_item_id,
            } => self.ack(item_id, previous_item_id),
            Event::Delta {
                item_id,
                content_index,
                delta,
            } => {
                check_content(&item_id, content_index, &delta)?;
                // There is no incremental output or delta history in the final-only contract.
                Ok(None)
            }
            Event::Completed {
                item_id,
                content_index,
                transcript,
            } => {
                check_content(&item_id, content_index, &transcript)?;
                self.finalize(item_id, Ok(transcript))
            }
            Event::Failed {
                item_id,
                content_index,
            } => {
                check_content(&item_id, content_index, "")?;
                self.finalize(item_id, Err(TurnFailure::Backend))
            }
            Event::Metadata => Ok(None),
            _ => Err(WireError::Protocol),
        }
    }

    fn ack(
        &mut self,
        item_id: String,
        predecessor: Option<Option<String>>,
    ) -> Result<Option<TurnResult>, WireError> {
        check_id(&item_id)?;
        let existing = self.items.get(&item_id);
        let id = existing
            .map(|item| item.id)
            .or_else(|| self.unacknowledged.front().map(|turn| turn.id))
            .ok_or(WireError::Protocol)?;
        match predecessor {
            Some(Some(previous)) => {
                check_id(&previous)?;
                let expected = id.0.checked_sub(1).map(TurnId).ok_or(WireError::Protocol)?;
                if self.items.get(&previous).map(|item| item.id) != Some(expected) {
                    return Err(WireError::Protocol);
                }
            }
            Some(None) if id.0 != 0 => return Err(WireError::Protocol),
            _ => {}
        }
        if existing.is_some() {
            return Ok(None);
        }
        let turn = self.unacknowledged.pop_front().ok_or(WireError::Protocol)?;
        let early = self.early.remove(&item_id);
        if self.early.len() > self.unacknowledged.len() {
            return Err(WireError::Protocol);
        }
        let state = ItemState::Pending(turn);
        self.items.insert(item_id.clone(), Item { id, state });
        match early {
            Some(outcome) => self.finalize(item_id, outcome),
            None => Ok(None),
        }
    }

    fn finalize(
        &mut self,
        item_id: String,
        outcome: Outcome,
    ) -> Result<Option<TurnResult>, WireError> {
        let Some(item) = self.items.get_mut(&item_id) else {
            if let Some(previous) = self.early.get(&item_id) {
                return if *previous == outcome {
                    Ok(None)
                } else {
                    Err(WireError::Protocol)
                };
            }
            if self.early.len() >= self.unacknowledged.len() {
                return Err(WireError::Protocol);
            }
            self.early.insert(item_id, outcome);
            return Ok(None);
        };
        let final_state = fingerprint(&outcome);
        match &item.state {
            ItemState::Finished(previous) if *previous == final_state => Ok(None),
            ItemState::Finished(_) => Err(WireError::Protocol),
            ItemState::Pending(turn) => {
                let result = TurnResult {
                    id: turn.id,
                    interval: turn.interval,
                    outcome,
                };
                item.state = ItemState::Finished(final_state);
                self.pending -= 1;
                Ok(Some(result))
            }
        }
    }
}

fn check_id(id: &str) -> Result<(), WireError> {
    if id.is_empty() || id.len() > MAX_ID_BYTES {
        return Err(WireError::Protocol);
    }
    Ok(())
}

fn check_content(id: &str, index: u32, text: &str) -> Result<(), WireError> {
    check_id(id)?;
    if index != 0 {
        return Err(WireError::Protocol);
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(WireError::Limit);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
