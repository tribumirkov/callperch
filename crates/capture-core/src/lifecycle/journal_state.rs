//! Versioned persistence for lifecycle states with no transcript payload.

use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidJournalState;

macro_rules! names {
    ($encode:ident, $decode:ident, $kind:ident, {$($variant:ident => $name:literal),+ $(,)?}) => {
        fn $encode(value: $kind) -> &'static str {
            match value { $($kind::$variant => $name),+ }
        }

        fn $decode(value: &str) -> Result<$kind, InvalidJournalState> {
            match value {
                $($name => Ok($kind::$variant)),+,
                _ => Err(InvalidJournalState),
            }
        }
    };
}

names!(browser_name, read_browser, BrowserStatus, {
    NotStarted => "not_started", Running => "running", Stopping => "stopping", Stopped => "stopped",
});
names!(join_name, read_join, JoinFailure, {
    BrowserLaunchFailed => "launch_failed", BrowserLaunchTimeout => "launch_timeout",
    AdmissionDenied => "denied", PolicyBlocked => "blocked", IdentityChallenge => "challenge",
    AdmissionTimeout => "admission_timeout", LobbyTimeout => "lobby_timeout",
});
names!(interruption_name, read_interruption, Interruption, {
    HardStop => "hard_stop", AudioDropped => "audio_dropped", Removed => "removed",
    BrowserInterrupted => "browser_interrupted", TranscriptionFailed => "transcription_failed",
});
names!(empty_name, read_empty, EmptyTranscript, {
    NoIncomingAudio => "no_audio", SilentCall => "silent", NoUsableText => "no_text",
});

impl Capture {
    /// Encodes a claimed capture for a journal that cannot store transcript payloads.
    pub fn encode_claimed_without_text(&self) -> Result<String, InvalidJournalState> {
        let (run, phase, detail) = match self.state {
            State::Active(run, Phase::Joining) => (run, "joining", ""),
            State::Active(run, Phase::Lobby) => (run, "lobby", ""),
            State::Active(run, Phase::Admitted) => (run, "admitted", ""),
            State::Active(run, Phase::Capturing) => (run, "capturing", ""),
            State::Active(run, Phase::Finalizing(CaptureEnd::MeetingEnded)) => {
                (run, "finalizing", "")
            }
            State::Active(run, Phase::Finalizing(CaptureEnd::Interrupted(reason))) => {
                (run, "finalizing", interruption_name(reason))
            }
            State::Active(run, Phase::Cancelling) => (run, "cancelling", ""),
            State::Finished(Some(run), Outcome::Cancelled) => (run, "cancelled", ""),
            State::Finished(Some(run), Outcome::Failed(reason)) => match reason {
                Reason::Join(reason) => (run, "join_failed", join_name(reason)),
                Reason::Interrupted(reason) => (run, "interrupted", interruption_name(reason)),
                Reason::Empty(reason) => (run, "empty", empty_name(reason)),
                Reason::AudioReadinessTimeout => (run, "audio_timeout", ""),
                Reason::FinalizationTimeout => (run, "finalization_timeout", ""),
                Reason::RestartInterrupted => (run, "restart_interrupted", ""),
                _ => return Err(InvalidJournalState),
            },
            _ => return Err(InvalidJournalState),
        };
        if run.id.0 == 0 {
            return Err(InvalidJournalState);
        }
        Ok(format!(
            "1:{}:{}:{phase}:{detail}",
            run.id.0,
            browser_name(run.browser)
        ))
    }

    /// Checks the format version, run ID and legal phase/browser combinations.
    pub fn decode_claimed_without_text(encoded: &str) -> Result<Self, InvalidJournalState> {
        let mut fields = encoded.split(':');
        let (Some("1"), Some(id), Some(browser), Some(phase), Some(detail), None) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err(InvalidJournalState);
        };
        let id = id
            .parse::<std::num::NonZeroU64>()
            .map_err(|_| InvalidJournalState)?;
        let browser = read_browser(browser)?;
        let run = Run {
            id: RunId(id.get()),
            browser,
        };

        use BrowserStatus::{NotStarted, Running, Stopped, Stopping};
        let state = match (phase, browser, detail) {
            ("joining", NotStarted | Running, "") => State::Active(run, Phase::Joining),
            ("lobby", Running, "") => State::Active(run, Phase::Lobby),
            ("admitted", Running, "") => State::Active(run, Phase::Admitted),
            ("capturing", Running, "") => State::Active(run, Phase::Capturing),
            ("finalizing", Stopping | Stopped, detail) => {
                let end = if detail.is_empty() {
                    CaptureEnd::MeetingEnded
                } else {
                    CaptureEnd::Interrupted(read_interruption(detail)?)
                };
                State::Active(run, Phase::Finalizing(end))
            }
            ("cancelling", Stopping, "") => State::Active(run, Phase::Cancelling),
            ("cancelled", Stopped, "") => State::Finished(Some(run), Outcome::Cancelled),
            (phase, Stopping | Stopped, detail) => {
                let reason = match (phase, detail) {
                    ("join_failed", detail) => Reason::Join(read_join(detail)?),
                    ("interrupted", detail) => Reason::Interrupted(read_interruption(detail)?),
                    ("empty", detail) => Reason::Empty(read_empty(detail)?),
                    ("audio_timeout", "") => Reason::AudioReadinessTimeout,
                    ("finalization_timeout", "") => Reason::FinalizationTimeout,
                    ("restart_interrupted", "") => Reason::RestartInterrupted,
                    _ => return Err(InvalidJournalState),
                };
                State::Finished(Some(run), Outcome::Failed(reason))
            }
            _ => return Err(InvalidJournalState),
        };
        Ok(Self { state })
    }
}
