//! Final-only transcription results and the OpenAI Realtime wire adapter.
mod bridge;
mod realtime;

use capture_core::audio::SampleInterval;
use std::fmt;

pub use bridge::{BridgeError, CaptureTranscription};
pub use realtime::{Realtime, RealtimeSocket, WireError, WireMessage};

pub(crate) const MODEL: &str = "gpt-live-transcribe";
/// Change when the same model would be run with an incompatible adapter configuration.
pub(crate) const BACKEND_REVISION: &str = "openai-realtime-v1";
/// The backend allows 60 minutes. Reserve a minute for connection and final drain.
pub(crate) const MAX_SCHEDULE_MS: i64 = 59 * 60 * 1_000;

/// Session-local identity assigned in client commit order, starting at zero.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TurnId(u64);

impl TurnId {
    pub fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TurnFailure {
    Backend,
}

#[derive(Eq, PartialEq)]
pub struct TurnResult {
    pub id: TurnId,
    pub interval: SampleInterval,
    pub outcome: Result<String, TurnFailure>,
}

impl fmt::Debug for TurnResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TurnResult")
            .field("id", &self.id)
            .field("interval", &self.interval)
            .field("failure", &self.outcome.as_ref().err())
            .finish_non_exhaustive()
    }
}
