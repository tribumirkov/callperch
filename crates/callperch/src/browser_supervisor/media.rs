use std::time::Duration;

use capture_core::{CaptureEnd, Interruption, JoinFailure};
use tokio::time::{Instant, sleep_until, timeout_at};

use super::{Capture, CaptureTranscription, ControlSocket, Observation, Response, WireError};
use crate::{
    browser_control::{ProtocolError, SpeakerCoverage, SpeakerLabel},
    journal::Speaker,
    transcription::BridgeError,
};

const FINAL_DRAIN: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Guest {
    Starting,
    Joining,
    Lobby,
    Admitted,
    Ready,
}

impl Guest {
    fn transition(&mut self, frame: &Response) -> Option<Observation> {
        let (next, observation) = match (*self, frame) {
            (Self::Starting, Response::BrowserStarted) => {
                (Self::Joining, Observation::BrowserStarted)
            }
            (Self::Joining, Response::Lobby) => (Self::Lobby, Observation::Lobby),
            (Self::Joining | Self::Lobby, Response::Admitted) => {
                (Self::Admitted, Observation::Admitted)
            }
            (Self::Admitted, Response::AudioReady) => (Self::Ready, Observation::AudioReady),
            _ => return None,
        };
        *self = next;
        Some(observation)
    }

    fn accepts_failure(self, failure: JoinFailure) -> bool {
        match failure {
            JoinFailure::BrowserLaunchFailed | JoinFailure::BrowserLaunchTimeout => {
                self == Self::Starting
            }
            JoinFailure::AdmissionDenied
            | JoinFailure::PolicyBlocked
            | JoinFailure::IdentityChallenge => matches!(self, Self::Joining | Self::Lobby),
            JoinFailure::AdmissionTimeout => self == Self::Joining,
            JoinFailure::LobbyTimeout => self == Self::Lobby,
            _ => false,
        }
    }
}

/// At most one proof is accepted before its exact PCM frame. Additional
/// observations make that frame ambiguous, and loss drops any staged proof.
#[derive(Default)]
enum FrameEvidence {
    #[default]
    Empty,
    Ambiguous,
    Covered(SpeakerCoverage, SpeakerLabel),
}

impl FrameEvidence {
    fn observe(&mut self, coverage: Option<SpeakerCoverage>, label: Option<SpeakerLabel>) {
        *self = match (&*self, coverage, label) {
            (Self::Empty, Some(coverage), Some(label)) => Self::Covered(coverage, label),
            _ => Self::Ambiguous,
        };
    }

    fn take(&mut self, start: u64, end: u64) -> Option<Speaker> {
        match std::mem::take(self) {
            Self::Covered(coverage, label)
                if coverage.start_sample == start && coverage.end_sample == end =>
            {
                Some(Speaker {
                    id: label.participant_id,
                    display_name: Some(label.display_name?),
                })
            }
            _ => None,
        }
    }
}

impl Capture {
    pub(super) async fn observe(
        &self,
        mut socket: ControlSocket,
        mut bridge: CaptureTranscription,
    ) {
        let stop = self.observations.instant(self.stop_at);
        let mut guest = Guest::Starting;
        let mut cursor = 0;
        let mut initial_loss_end = 0;
        let mut evidence = FrameEvidence::default();
        let end = loop {
            let by = match guest {
                Guest::Starting => self.observations.instant(self.launch_by),
                Guest::Joining | Guest::Lobby => self.observations.instant(self.admit_by),
                Guest::Admitted | Guest::Ready => stop,
            };
            let mut events = Vec::new();
            let frame = {
                let read = socket.read_response(by);
                tokio::pin!(read);
                loop {
                    tokio::select! {
                        reply = &mut read => break Some(reply),
                        result = bridge.receive(|event| events.push(event)) => {
                            if !self.emit_all(&mut events).await {
                                return;
                            }
                            if result.is_err() {
                                break None;
                            }
                        }
                    }
                }
            };
            let mut frame = match frame {
                None => break CaptureEnd::Interrupted(Interruption::TranscriptionFailed),
                Some(Ok(frame)) if Instant::now() < by => frame.body,
                Some(Ok(_) | Err(ProtocolError::TimedOut)) => match guest {
                    Guest::Starting | Guest::Joining | Guest::Lobby => return, // Runner owns these timers.
                    _ => break CaptureEnd::Interrupted(Interruption::HardStop),
                },
                Some(Err(_)) => break CaptureEnd::Interrupted(Interruption::BrowserInterrupted),
            };
            if let Some(event) = guest.transition(&frame) {
                if !self.emit(event).await {
                    return;
                }
                if guest != Guest::Ready || initial_loss_end == 0 {
                    continue;
                }
                // The journal can accept coverage gaps once AudioReady has
                // been emitted. Replay the bounded initial sample prefix now.
                frame = Response::AudioLoss {
                    start_sample: 0,
                    end_sample: initial_loss_end,
                };
            }

            let result = match frame {
                Response::JoinFailed { reason } if guest.accepts_failure(reason) => {
                    self.emit(Observation::JoinFailed(reason)).await;
                    return;
                }
                Response::Ended { reason } => break reason.into(),
                Response::Speaker {
                    coverage,
                    participant,
                    ..
                } if matches!(guest, Guest::Admitted | Guest::Ready) => {
                    if guest == Guest::Ready {
                        evidence.observe(coverage, participant);
                    }
                    continue;
                }
                Response::AudioLoss {
                    start_sample,
                    end_sample,
                } if guest == Guest::Admitted && start_sample == initial_loss_end => {
                    initial_loss_end = end_sample;
                    continue;
                }
                Response::Audio {
                    start_sample,
                    sample_count,
                    pcm16le,
                } if guest == Guest::Ready => {
                    let pcm: Vec<_> = pcm16le
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(i16::from_le_bytes)
                        .collect();
                    let end_sample = start_sample + u64::from(sample_count);
                    let speaker = evidence.take(start_sample, end_sample);
                    cursor = end_sample;
                    tokio::select! {
                        biased;
                        () = sleep_until(stop) => None,
                        result = bridge.push_labeled(start_sample, &pcm, speaker, |event| events.push(event)) => Some(result),
                    }
                }
                Response::AudioLoss {
                    start_sample,
                    end_sample,
                } if guest == Guest::Ready && start_sample >= cursor => {
                    cursor = end_sample;
                    evidence = FrameEvidence::Empty;
                    tokio::select! {
                        biased;
                        () = sleep_until(stop) => None,
                        result = bridge.audio_lost(end_sample, |event| events.push(event)) => Some(result),
                    }
                }
                _ => break CaptureEnd::Interrupted(Interruption::BrowserInterrupted),
            };
            if result.is_none() {
                bridge.interrupted_input(cursor, |event| events.push(event));
            }
            if !self.emit_all(&mut events).await {
                return;
            }
            match result {
                Some(Ok(())) => {}
                Some(Err(BridgeError::Audio(_) | BridgeError::ChunkLimit)) => {
                    break CaptureEnd::Interrupted(Interruption::BrowserInterrupted);
                }
                Some(Err(_)) => break CaptureEnd::Interrupted(Interruption::TranscriptionFailed),
                None => break CaptureEnd::Interrupted(Interruption::HardStop),
            }
        };
        drop(socket);
        if self.emit(Observation::End(end)).await && guest == Guest::Ready {
            self.finish(bridge).await;
        }
    }

    async fn emit_all(&self, events: &mut Vec<Observation>) -> bool {
        for event in events.drain(..) {
            if !self.emit(event).await {
                return false;
            }
        }
        true
    }

    async fn finish(&self, mut bridge: CaptureTranscription) {
        let by = Instant::now() + FINAL_DRAIN;
        let mut events = Vec::new();
        let seal = timeout_at(by, bridge.seal(|event| events.push(event))).await;
        if seal.is_err() {
            bridge.fail(WireError::Timeout.into(), &mut |event| events.push(event));
        }
        if !self.emit_all(&mut events).await {
            return;
        }
        if matches!(seal, Ok(Ok(()))) {
            while bridge.has_pending() {
                let result = timeout_at(by, bridge.receive(|event| events.push(event))).await;
                if result.is_err() {
                    bridge.fail(WireError::Timeout.into(), &mut |event| events.push(event));
                }
                if !self.emit_all(&mut events).await {
                    return;
                }
                if !matches!(result, Ok(Ok(()))) {
                    break;
                }
            }
        }
        self.emit(bridge.finish_observation()).await;
    }
}
