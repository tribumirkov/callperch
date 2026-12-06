//! Pure transitions for one durable capture record.
//!
//! The service must apply transitions atomically with the associated journal
//! changes. It owns run ID allocation, global slot arbitration, and deadlines.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunId(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Scheduled,
    Joining,
    WaitingForAdmission,
    Capturing,
    Finalizing,
    Cancelling,
    Completed,
    Partial,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResultStatus {
    Pending,
    Available,
    None,
    Erased,
    Expired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BrowserStatus {
    NotStarted,
    Running,
    Stopping,
    Stopped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JoinFailure {
    TranscriptionConfigurationUnavailable,
    TranscriptionUnauthorized,
    TranscriptionQuota,
    TranscriptionPreflightTimeout,
    TranscriptionUnavailable,
    BrowserLaunchFailed,
    BrowserLaunchTimeout,
    AdmissionDenied,
    PolicyBlocked,
    IdentityChallenge,
    AdmissionTimeout,
    LobbyTimeout,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Interruption {
    HardStop,
    AudioDropped,
    Removed,
    BrowserInterrupted,
    TranscriptionFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EmptyTranscript {
    NoIncomingAudio,
    SilentCall,
    NoUsableText,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reason {
    Join(JoinFailure),
    AdmissionWindowMissed,
    Interrupted(Interruption),
    Empty(EmptyTranscript),
    AudioReadinessTimeout,
    CoverageGaps,
    FinalizationTimeout,
    RestartInterrupted,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureEnd {
    MeetingEnded,
    Interrupted(Interruption),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommittedText {
    Absent,
    Usable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FinalTranscript {
    Usable { coverage_gaps: bool },
    Empty(EmptyTranscript),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunEvent {
    BrowserStarted,
    LobbyObserved,
    Admitted,
    AudioReady,
    JoinFailed(JoinFailure),
    AudioReadinessTimedOut,
    CaptureEnded(CaptureEnd),
    Publish(FinalTranscript),
    FinalizationTimedOut(CommittedText),
    BrowserReaped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransitionError {
    AlreadyClaimedOrFinished,
    StaleRun,
    InvalidPhase,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Joining,
    Lobby,
    Admitted,
    Capturing,
    Finalizing(CaptureEnd),
    Cancelling,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Run {
    id: RunId,
    browser: BrowserStatus,
}

impl Run {
    fn request_stop(&mut self) {
        if self.browser != BrowserStatus::Stopped {
            self.browser = BrowserStatus::Stopping;
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Snapshot {
    Available,
    Erased,
    Expired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Outcome {
    Completed(Snapshot),
    Partial(Reason, Snapshot),
    Failed(Reason),
    Cancelled,
}

impl Outcome {
    fn interrupted(reason: Reason, text: CommittedText) -> Self {
        match text {
            CommittedText::Absent => Self::Failed(reason),
            CommittedText::Usable => Self::Partial(reason, Snapshot::Available),
        }
    }

    fn from_transcript(end: CaptureEnd, transcript: FinalTranscript) -> Self {
        match (end, transcript) {
            (CaptureEnd::Interrupted(reason), transcript) => {
                let text = match transcript {
                    FinalTranscript::Usable { .. } => CommittedText::Usable,
                    FinalTranscript::Empty(_) => CommittedText::Absent,
                };
                Self::interrupted(Reason::Interrupted(reason), text)
            }
            (CaptureEnd::MeetingEnded, FinalTranscript::Empty(reason)) => {
                Self::Failed(Reason::Empty(reason))
            }
            (
                CaptureEnd::MeetingEnded,
                FinalTranscript::Usable {
                    coverage_gaps: true,
                },
            ) => Self::Partial(Reason::CoverageGaps, Snapshot::Available),
            (
                CaptureEnd::MeetingEnded,
                FinalTranscript::Usable {
                    coverage_gaps: false,
                },
            ) => Self::Completed(Snapshot::Available),
        }
    }

    fn update_available(&mut self, replacement: Snapshot) {
        if let Self::Completed(snapshot) | Self::Partial(_, snapshot) = self
            && *snapshot == Snapshot::Available
        {
            *snapshot = replacement;
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Scheduled,
    Active(Run, Phase),
    Finished(Option<Run>, Outcome),
}

/// A capture record. Build it from a schedule and apply facts in commit order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Capture {
    state: State,
}

impl Capture {
    pub fn scheduled() -> Self {
        Self {
            state: State::Scheduled,
        }
    }

    /// The caller checks global slot availability and commits this claim
    /// before requesting launch. Run IDs must be unique across claims.
    pub fn claim(&mut self, id: RunId) -> Result<(), TransitionError> {
        if self.state != State::Scheduled {
            return Err(TransitionError::AlreadyClaimedOrFinished);
        }
        self.state = State::Active(
            Run {
                id,
                browser: BrowserStatus::NotStarted,
            },
            Phase::Joining,
        );
        Ok(())
    }

    /// Retire an unclaimed schedule whose admission window has elapsed.
    /// The caller checks the deadline in the same transaction.
    pub fn miss_admission_window(&mut self) -> Result<(), TransitionError> {
        if self.state != State::Scheduled {
            return Err(TransitionError::InvalidPhase);
        }
        self.state = State::Finished(None, Outcome::Failed(Reason::AdmissionWindowMissed));
        Ok(())
    }

    pub fn status(&self) -> Status {
        match self.state {
            State::Scheduled => Status::Scheduled,
            State::Active(_, Phase::Joining | Phase::Admitted) => Status::Joining,
            State::Active(_, Phase::Lobby) => Status::WaitingForAdmission,
            State::Active(_, Phase::Capturing) => Status::Capturing,
            State::Active(_, Phase::Finalizing(_)) => Status::Finalizing,
            State::Active(_, Phase::Cancelling) => Status::Cancelling,
            State::Finished(_, Outcome::Completed(_)) => Status::Completed,
            State::Finished(_, Outcome::Partial(..)) => Status::Partial,
            State::Finished(_, Outcome::Failed(_)) => Status::Failed,
            State::Finished(_, Outcome::Cancelled) => Status::Cancelled,
        }
    }

    pub fn reason(&self) -> Option<Reason> {
        match self.state {
            State::Finished(_, Outcome::Partial(reason, _) | Outcome::Failed(reason)) => {
                Some(reason)
            }
            State::Active(_, Phase::Cancelling) | State::Finished(_, Outcome::Cancelled) => {
                Some(Reason::Cancelled)
            }
            _ => None,
        }
    }

    pub fn result_status(&self) -> ResultStatus {
        match self.state {
            State::Active(_, Phase::Cancelling)
            | State::Finished(_, Outcome::Cancelled | Outcome::Failed(_)) => ResultStatus::None,
            State::Finished(_, Outcome::Completed(snapshot) | Outcome::Partial(_, snapshot)) => {
                match snapshot {
                    Snapshot::Available => ResultStatus::Available,
                    Snapshot::Erased => ResultStatus::Erased,
                    Snapshot::Expired => ResultStatus::Expired,
                }
            }
            State::Scheduled | State::Active(..) => ResultStatus::Pending,
        }
    }

    pub fn browser_status(&self) -> BrowserStatus {
        match self.state {
            State::Active(run, _) | State::Finished(Some(run), _) => run.browser,
            State::Scheduled | State::Finished(None, _) => BrowserStatus::NotStarted,
        }
    }

    /// A claim owns the slot until it has both an outcome and confirmed reaping.
    pub fn slot_owner(&self) -> Option<RunId> {
        match self.state {
            State::Active(run, _) => Some(run.id),
            State::Finished(Some(run), _) if run.browser != BrowserStatus::Stopped => Some(run.id),
            _ => None,
        }
    }

    /// The supervisor must confirm that this run can no longer launch and
    /// that its process tree is gone before reporting reaping.
    pub fn cleanup_required(&self) -> Option<RunId> {
        match self.state {
            State::Active(run, _) | State::Finished(Some(run), _)
                if run.browser == BrowserStatus::Stopping =>
            {
                Some(run.id)
            }
            _ => None,
        }
    }

    /// Checked in the same transaction that commits transcript segments.
    pub fn accepts_transcript_write(&self, id: RunId) -> bool {
        matches!(
            self.state,
            State::Active(run, Phase::Capturing | Phase::Finalizing(_)) if run.id == id
        )
    }

    pub fn awaiting_audio(&self) -> bool {
        matches!(self.state, State::Active(_, Phase::Admitted))
    }

    /// Apply a run-scoped observation. Rejected observations leave the state intact.
    pub fn observe(&mut self, id: RunId, event: RunEvent) -> Result<(), TransitionError> {
        use RunEvent::{Admitted, AudioReady, BrowserStarted, LobbyObserved};

        let mut run = match self.state {
            State::Active(run, _) | State::Finished(Some(run), _) if run.id == id => run,
            _ => return Err(TransitionError::StaleRun),
        };
        if event == RunEvent::BrowserReaped {
            self.confirm_reaped(run);
            return Ok(());
        }
        let State::Active(_, phase) = self.state else {
            return Err(TransitionError::InvalidPhase);
        };
        let next = match (phase, event) {
            (Phase::Joining, BrowserStarted) if run.browser == BrowserStatus::NotStarted => {
                run.browser = BrowserStatus::Running;
                Phase::Joining
            }
            (Phase::Joining, LobbyObserved) if run.browser == BrowserStatus::Running => {
                Phase::Lobby
            }
            (Phase::Joining | Phase::Lobby, Admitted) if run.browser == BrowserStatus::Running => {
                Phase::Admitted
            }
            (Phase::Admitted, AudioReady) => Phase::Capturing,
            (Phase::Joining | Phase::Lobby, RunEvent::JoinFailed(failure))
                if Self::valid_join_failure(phase, run.browser, failure) =>
            {
                self.finish(run, Outcome::Failed(Reason::Join(failure)));
                return Ok(());
            }
            (Phase::Admitted, RunEvent::AudioReadinessTimedOut) => {
                self.finish(run, Outcome::Failed(Reason::AudioReadinessTimeout));
                return Ok(());
            }
            (Phase::Joining | Phase::Lobby | Phase::Admitted, RunEvent::CaptureEnded(end)) => {
                let reason = match end {
                    CaptureEnd::MeetingEnded => Reason::Empty(EmptyTranscript::NoIncomingAudio),
                    CaptureEnd::Interrupted(reason) => Reason::Interrupted(reason),
                };
                self.finish(run, Outcome::Failed(reason));
                return Ok(());
            }
            (Phase::Capturing, RunEvent::CaptureEnded(end)) => {
                run.request_stop();
                Phase::Finalizing(end)
            }
            (Phase::Finalizing(end), RunEvent::Publish(transcript)) => {
                self.finish(run, Outcome::from_transcript(end, transcript));
                return Ok(());
            }
            (Phase::Finalizing(_), RunEvent::FinalizationTimedOut(text)) => {
                self.finish(run, Outcome::interrupted(Reason::FinalizationTimeout, text));
                return Ok(());
            }
            _ => return Err(TransitionError::InvalidPhase),
        };
        self.state = State::Active(run, next);
        Ok(())
    }

    fn valid_join_failure(phase: Phase, browser: BrowserStatus, failure: JoinFailure) -> bool {
        match failure {
            JoinFailure::BrowserLaunchFailed
            | JoinFailure::BrowserLaunchTimeout
            | JoinFailure::TranscriptionConfigurationUnavailable
            | JoinFailure::TranscriptionUnauthorized
            | JoinFailure::TranscriptionQuota
            | JoinFailure::TranscriptionPreflightTimeout
            | JoinFailure::TranscriptionUnavailable => browser == BrowserStatus::NotStarted,
            JoinFailure::LobbyTimeout => phase == Phase::Lobby,
            JoinFailure::AdmissionTimeout => {
                phase == Phase::Joining && browser == BrowserStatus::Running
            }
            JoinFailure::AdmissionDenied
            | JoinFailure::PolicyBlocked
            | JoinFailure::IdentityChallenge => browser == BrowserStatus::Running,
        }
    }

    fn confirm_reaped(&mut self, mut run: Run) {
        run.browser = BrowserStatus::Stopped;
        self.state = match self.state {
            State::Active(_, Phase::Cancelling) => State::Finished(Some(run), Outcome::Cancelled),
            State::Active(_, Phase::Joining | Phase::Lobby | Phase::Admitted) => State::Finished(
                Some(run),
                Outcome::Failed(Reason::Interrupted(Interruption::BrowserInterrupted)),
            ),
            State::Active(_, Phase::Capturing) => State::Active(
                run,
                Phase::Finalizing(CaptureEnd::Interrupted(Interruption::BrowserInterrupted)),
            ),
            State::Active(_, phase @ Phase::Finalizing(_)) => State::Active(run, phase),
            State::Finished(_, outcome) => State::Finished(Some(run), outcome),
            State::Scheduled => unreachable!("reaping requires a matching run"),
        };
    }

    fn finish(&mut self, mut run: Run, outcome: Outcome) {
        run.request_stop();
        self.state = State::Finished(Some(run), outcome);
    }

    /// Revoke access and erase committed text in the same transaction.
    pub fn delete(&mut self) {
        match self.state {
            State::Scheduled => self.state = State::Finished(None, Outcome::Cancelled),
            State::Active(run, _) if run.browser == BrowserStatus::Stopped => {
                self.finish(run, Outcome::Cancelled);
            }
            State::Active(mut run, _) => {
                run.request_stop();
                self.state = State::Active(run, Phase::Cancelling);
            }
            State::Finished(_, ref mut outcome) => outcome.update_available(Snapshot::Erased),
        }
    }

    /// Apply an expiry decision to the published snapshot.
    pub fn expire(&mut self) {
        if let State::Finished(_, outcome) = &mut self.state {
            outcome.update_available(Snapshot::Expired);
        }
    }

    /// Recover a durable record using the journal's surviving committed text.
    /// Any unconfirmed process tree remains fenced until its supervisor reaps it.
    pub fn recover(&mut self, text: CommittedText) {
        if let State::Active(run, phase) = self.state {
            match phase {
                Phase::Cancelling => self.delete(),
                Phase::Capturing | Phase::Finalizing(_) => {
                    self.finish(run, Outcome::interrupted(Reason::RestartInterrupted, text));
                }
                Phase::Joining | Phase::Lobby | Phase::Admitted => {
                    self.finish(run, Outcome::Failed(Reason::RestartInterrupted));
                }
            }
        }
    }
}

mod journal_state;
pub use journal_state::InvalidJournalState;

#[cfg(test)]
mod tests;
