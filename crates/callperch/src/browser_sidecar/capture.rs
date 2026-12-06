use capture_core::JoinFailure;

use crate::{
    browser_control::{GuestEnd, SpeakerCoverage},
    guest::{Decision, Failure, chromium::AudioBatch},
};

use super::*;

pub(super) struct Deadlines {
    pub launch: Instant,
    pub admit: Instant,
    pub stop: Instant,
}

pub(super) trait Guest: Send {
    fn step(&mut self) -> impl Future<Output = Result<Decision, ()>> + Send;
    fn start_audio(&mut self, samples: u64) -> impl Future<Output = Result<(), ()>> + Send;
    fn read_audio(&mut self) -> impl Future<Output = Result<AudioBatch, ()>> + Send;
}

pub(super) enum Terminal {
    Join(JoinFailure),
    End(GuestEnd),
    Closed,
}

impl From<JoinFailure> for Terminal {
    fn from(reason: JoinFailure) -> Self {
        Self::Join(reason)
    }
}

impl From<GuestEnd> for Terminal {
    fn from(reason: GuestEnd) -> Self {
        Self::End(reason)
    }
}

pub(super) async fn run<D: Driver>(
    driver: &mut D,
    socket: &mut ControlSocket,
    key: RunKey,
    link: MeetingLink,
    deadlines: Deadlines,
    response: Duration,
    audio_readiness: Duration,
) -> Option<Response> {
    let mut capture = Capture {
        socket,
        key,
        response,
    };
    match capture
        .capture(driver, link, deadlines, audio_readiness)
        .await
    {
        Err(Terminal::Join(reason)) => Some(Response::JoinFailed { reason }),
        Err(Terminal::End(reason)) => Some(Response::Ended { reason }),
        Err(Terminal::Closed) => None,
        Ok(never) => match never {},
    }
}

struct Capture<'a> {
    socket: &'a mut ControlSocket,
    key: RunKey,
    response: Duration,
}

impl Capture<'_> {
    async fn emit(&mut self, body: Response, by: Instant) -> Result<(), Terminal> {
        self.socket
            .send_response(
                &RunMessage {
                    key: self.key,
                    body,
                },
                by.min(Instant::now() + self.response),
            )
            .await
            .map_err(|_| Terminal::Closed)
    }

    async fn work<T>(
        &self,
        by: Instant,
        expired: impl Into<Terminal>,
        work: impl Future<Output = T>,
    ) -> Result<T, Terminal> {
        tokio::select! {
            biased;
            () = self.socket.peer_activity() => Err(Terminal::Closed),
            result = before(by, work) => result.ok_or_else(|| expired.into()),
        }
    }

    async fn capture<D: Driver>(
        &mut self,
        driver: &mut D,
        link: MeetingLink,
        by: Deadlines,
        audio_readiness: Duration,
    ) -> Result<std::convert::Infallible, Terminal> {
        self.emit(
            Response::LaunchAck {
                status: LaunchStatus::Requested,
            },
            by.launch,
        )
        .await?;
        if Instant::now() >= by.launch {
            return Err(JoinFailure::BrowserLaunchTimeout.into());
        }
        let started = driver.start();
        if Instant::now() >= by.launch {
            return Err(JoinFailure::BrowserLaunchTimeout.into());
        }
        started?;
        let mut guest = self
            .work(
                by.launch,
                JoinFailure::BrowserLaunchTimeout,
                driver.connect(link),
            )
            .await??;
        self.emit(Response::BrowserStarted, by.launch).await?;

        let mut lobby = false;
        loop {
            let expired = if lobby {
                JoinFailure::LobbyTimeout
            } else {
                JoinFailure::AdmissionTimeout
            };
            let decision = self
                .work(by.admit, expired, guest.step())
                .await?
                .map_err(|_| JoinFailure::PolicyBlocked)?;
            match decision {
                Decision::Admitted => break,
                Decision::Lobby if !lobby => {
                    lobby = true;
                    self.emit(Response::Lobby, by.admit).await?;
                }
                Decision::Fail(failure) => return Err(join_failure(failure).into()),
                Decision::Removed | Decision::Ended => {
                    return Err(JoinFailure::AdmissionDenied.into());
                }
                Decision::Disconnected => return Err(JoinFailure::PolicyBlocked.into()),
                _ => {}
            }
            self.work(
                by.admit,
                if lobby {
                    JoinFailure::LobbyTimeout
                } else {
                    expired
                },
                sleep(POLL),
            )
            .await?;
        }
        let admitted = Instant::now();
        if admitted >= by.admit {
            return Err(if lobby {
                JoinFailure::LobbyTimeout
            } else {
                JoinFailure::AdmissionTimeout
            }
            .into());
        }
        let ready_by = (admitted + audio_readiness).min(by.stop);
        self.emit(Response::Admitted, by.admit).await?;
        let samples = (by.stop.saturating_duration_since(Instant::now()).as_nanos()
            * u128::from(crate::browser_control::PCM_SAMPLE_RATE)
            / 1_000_000_000) as u64;
        let readiness_failure = if ready_by == by.stop {
            GuestEnd::HardStop
        } else {
            GuestEnd::AudioDropped
        };
        self.work(ready_by, readiness_failure, guest.start_audio(samples))
            .await?
            .map_err(|_| GuestEnd::AudioDropped)?;

        let mut ready = false;
        loop {
            let (deadline, expired) = if ready {
                (by.stop, GuestEnd::HardStop)
            } else {
                (ready_by, readiness_failure)
            };
            match self
                .work(deadline, expired, guest.step())
                .await?
                .map_err(|_| GuestEnd::BrowserInterrupted)?
            {
                Decision::Ended => return Err(GuestEnd::MeetingEnded.into()),
                Decision::Removed => return Err(GuestEnd::Removed.into()),
                Decision::Admitted => {}
                _ => return Err(GuestEnd::BrowserInterrupted.into()),
            }
            let batch = self
                .work(deadline, expired, guest.read_audio())
                .await?
                .map_err(|_| GuestEnd::AudioDropped)?;
            if !ready && !batch.frames.is_empty() {
                self.emit(Response::AudioReady, deadline).await?;
                ready = true;
            }
            // The decoder validates both streams on the same timeline. Send
            // gaps and PCM in sample order, including loss before first audio.
            let (deadline, expired) = if ready {
                (by.stop, GuestEnd::HardStop)
            } else {
                (deadline, expired)
            };
            self.audio(batch, deadline, expired).await?;
            self.work(deadline, expired, sleep(POLL)).await?;
        }
    }

    async fn audio(
        &mut self,
        batch: AudioBatch,
        by: Instant,
        expired: GuestEnd,
    ) -> Result<(), Terminal> {
        let mut events = Vec::with_capacity(batch.frames.len() + batch.missing.len());
        for frame in batch.frames {
            let interval = frame.interval.samples();
            events.push((
                interval.start,
                frame.speaker.map(|speaker| Response::Speaker {
                    observed_at_sample: speaker.observed_at_sample,
                    participant: Some(speaker.participant),
                    coverage: Some(SpeakerCoverage {
                        start_sample: interval.start,
                        end_sample: interval.end,
                    }),
                }),
                Response::Audio {
                    start_sample: interval.start,
                    sample_count: u16::try_from(interval.end - interval.start)
                        .map_err(|_| GuestEnd::AudioDropped)?,
                    pcm16le: frame.pcm16_le,
                },
            ));
        }
        for interval in batch.missing {
            let interval = interval.samples();
            events.push((
                interval.start,
                None,
                Response::AudioLoss {
                    start_sample: interval.start,
                    end_sample: interval.end,
                },
            ));
        }
        events.sort_unstable_by_key(|event| event.0);
        for (_, speaker, event) in events {
            if Instant::now() >= by {
                return Err(expired.into());
            }
            if let Some(speaker) = speaker {
                self.emit(speaker, by).await?;
            }
            self.emit(event, by).await?;
        }
        Ok(())
    }
}

fn join_failure(failure: Failure) -> JoinFailure {
    match failure {
        Failure::IdentityRequired => JoinFailure::IdentityChallenge,
        Failure::AdmissionDenied => JoinFailure::AdmissionDenied,
        _ => JoinFailure::PolicyBlocked,
    }
}
