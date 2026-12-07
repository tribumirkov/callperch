use std::{num::NonZeroU64, sync::Arc, time::Duration};

use capture_core::{
    BrowserStatus, CaptureEnd, EmptyTranscript, Interruption, JoinFailure, RunEvent, RunId, Status,
    TransitionError, schedule::UtcMillis,
};

use crate::{
    http::Readiness,
    journal::{
        CaptureId, CaptureObservation, Claim, CoverageGap, Entry, Finalize, Journal, JournalError,
        Metadata, TranscriptTurn, TurnWrite,
    },
    meeting_link::{MeetingLink, MeetingLinkCodec},
    transcription::MAX_SCHEDULE_MS,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunKey {
    pub capture: CaptureId,
    pub run: RunId,
}

#[derive(Clone, Copy)]
pub struct Now {
    pub utc: UtcMillis,
    /// Elapsed time in one monotonic clock domain for this runner and its supervisor.
    pub elapsed: Duration,
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub startup_cleanup_ms: NonZeroU64,
    pub launch_ms: NonZeroU64,
    pub audio_readiness_ms: NonZeroU64,
}

pub struct Launch<'a> {
    pub key: RunKey,
    pub link: &'a MeetingLink,
    pub launch_by: Duration,
    pub admit_by: Duration,
    pub stop_at: Duration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LaunchStatus {
    Requested,
    Rejected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReapStatus {
    Pending,
    /// The exact run is fenced against future launch and its process tree is gone.
    Reaped,
}

#[derive(Clone, Copy, Debug)]
pub struct SupervisorError;

/// Calls submit or poll effects promptly. The supervisor owns deadline enforcement
/// and physical cleanup even if the runner stops polling. Reaping is idempotent
/// and also fences a launch request that is delayed or has an uncertain outcome.
pub trait Supervisor {
    fn launch(&mut self, launch: Launch<'_>) -> Result<LaunchStatus, SupervisorError>;
    /// Stop service-side work promptly, independently of physical cleanup.
    fn cancel(&mut self, _key: RunKey) {}

    fn launch_timeout(&self, _key: RunKey) -> JoinFailure {
        JoinFailure::BrowserLaunchTimeout
    }

    fn reap(&mut self, key: RunKey, deadline: Duration) -> Result<ReapStatus, SupervisorError>;
}

pub enum Observation {
    BrowserStarted,
    Lobby,
    Admitted,
    AudioReady,
    JoinFailed(JoinFailure),
    End(CaptureEnd),
    Turn(TranscriptTurn),
    Gap(CoverageGap),
    TranscriptFinished {
        coverage_gaps: bool,
        empty_reason: EmptyTranscript,
    },
}

#[derive(Debug, Eq, PartialEq)]
pub enum EventStatus {
    Applied,
    Turn(TurnWrite),
    Rejected,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Poll {
    Recovering(RunKey),
    Idle,
    Active(RunKey),
    Reaping(RunKey),
}

#[derive(Debug)]
pub enum RunnerError {
    Journal(JournalError),
    Supervisor(SupervisorError),
    CleanupTimeout(RunKey),
    ClockRegression,
    UnexpectedClaim,
    Faulted,
}

impl From<JournalError> for RunnerError {
    fn from(error: JournalError) -> Self {
        Self::Journal(error)
    }
}

impl From<SupervisorError> for RunnerError {
    fn from(error: SupervisorError) -> Self {
        Self::Supervisor(error)
    }
}

struct Active {
    key: RunKey,
    utc: UtcMillis,
    launch_by: Duration,
    admit_by: Duration,
    stop_at: Duration,
    audio_by: Option<Duration>,
    finalize_by: Option<Duration>,
    finalizing_since: Option<Duration>,
    reap_by: Option<Duration>,
    finalization: Duration,
    teardown: Duration,
}

impl Active {
    fn new(claim: &Claim, now: Now, limits: &Limits) -> Self {
        let until = |utc: UtcMillis| {
            now.elapsed.saturating_add(Duration::from_millis(
                utc.0.saturating_sub(now.utc.0).max(0) as u64,
            ))
        };
        let admit_by = until(claim.metadata.schedule.join_by());
        Self {
            key: RunKey {
                capture: claim.metadata.id,
                run: claim.run_id,
            },
            utc: now.utc,
            launch_by: admit_by.min(
                now.elapsed
                    .saturating_add(Duration::from_millis(limits.launch_ms.get())),
            ),
            admit_by,
            stop_at: until(claim.metadata.schedule.stop_at()),
            audio_by: None,
            finalize_by: None,
            finalizing_since: None,
            reap_by: None,
            finalization: Duration::from_millis(claim.policy.finalization_ms as u64),
            teardown: Duration::from_millis(claim.policy.teardown_ms as u64),
        }
    }

    fn utc_at(&self, now: Now) -> UtcMillis {
        self.utc.max(now.utc)
    }

    fn end(
        &mut self,
        journal: &mut Journal,
        now: Now,
        end: CaptureEnd,
        ended_elapsed: Duration,
    ) -> Result<Metadata, JournalError> {
        let at = self.utc_at(now);
        let metadata = journal.observe_capture(
            self.key.capture,
            self.key.run,
            CaptureObservation::CaptureEnded { end, at },
        )?;
        self.utc = at;
        if metadata.capture.status() == Status::Finalizing {
            self.finalize_by = Some(ended_elapsed.saturating_add(self.finalization));
            self.finalizing_since = Some(now.elapsed);
        }
        self.record_cleanup(&metadata, ended_elapsed);
        Ok(metadata)
    }

    fn finalization_latency(&self, now: Now) -> Option<Duration> {
        self.finalizing_since
            .and_then(|start| now.elapsed.checked_sub(start))
    }

    fn record_cleanup(&mut self, metadata: &Metadata, elapsed: Duration) {
        if metadata.capture.cleanup_required().is_some() {
            self.reap_by
                .get_or_insert(elapsed.saturating_add(self.teardown));
        }
    }

    fn advance(
        &mut self,
        journal: &mut Journal,
        supervisor: &mut impl Supervisor,
        mut metadata: Metadata,
        now: Now,
    ) -> Result<Poll, RunnerError> {
        let RunKey { capture, run } = self.key;
        let elapsed = now.elapsed;
        let state = &metadata.capture;
        let join_failure = match state.status() {
            Status::Joining if state.awaiting_audio() => None,
            Status::Joining if state.browser_status() == BrowserStatus::NotStarted => {
                (elapsed >= self.launch_by).then(|| supervisor.launch_timeout(self.key))
            }
            Status::Joining if elapsed >= self.admit_by => Some(JoinFailure::AdmissionTimeout),
            Status::WaitingForAdmission if elapsed >= self.admit_by => {
                Some(JoinFailure::LobbyTimeout)
            }
            _ => None,
        };
        if let Some(reason) = join_failure {
            metadata = journal.observe(capture, run, RunEvent::JoinFailed(reason))?;
        } else if (state.awaiting_audio() || state.status() == Status::Capturing)
            && elapsed >= self.stop_at
        {
            metadata = self.end(
                journal,
                now,
                CaptureEnd::Interrupted(Interruption::HardStop),
                self.stop_at,
            )?;
        } else if state.awaiting_audio() && self.audio_by.is_some_and(|by| elapsed >= by) {
            metadata = journal.observe(capture, run, RunEvent::AudioReadinessTimedOut)?;
        }
        if metadata.capture.status() == Status::Finalizing
            && self.finalize_by.is_some_and(|by| elapsed >= by)
        {
            metadata = journal.finalize_observed(
                capture,
                run,
                Finalize::TimedOut,
                || self.utc_at(now),
                self.finalization_latency(now),
            )?;
        }

        if !matches!(
            metadata.capture.status(),
            Status::Joining | Status::WaitingForAdmission | Status::Capturing | Status::Finalizing
        ) {
            supervisor.cancel(self.key);
        }
        self.record_cleanup(&metadata, elapsed);
        if let Some(by) = self
            .reap_by
            .filter(|_| metadata.capture.cleanup_required().is_some())
        {
            if elapsed >= by {
                return Err(RunnerError::CleanupTimeout(self.key));
            }
            if supervisor.reap(self.key, by)? == ReapStatus::Pending {
                return Ok(Poll::Reaping(self.key));
            }
            metadata = journal.observe(capture, run, RunEvent::BrowserReaped)?;
            self.reap_by = None;
        }
        Ok(if metadata.capture.slot_owner().is_some() {
            Poll::Active(self.key)
        } else {
            Poll::Idle
        })
    }

    fn observe(
        &mut self,
        journal: &mut Journal,
        now: Now,
        observation: Observation,
        limits: &Limits,
    ) -> Result<EventStatus, JournalError> {
        let RunKey { capture, run } = self.key;
        let at = self.utc_at(now);
        let metadata = match observation {
            Observation::BrowserStarted => {
                journal.observe(capture, run, RunEvent::BrowserStarted)?
            }
            Observation::Lobby => journal.observe(capture, run, RunEvent::LobbyObserved)?,
            Observation::Admitted => {
                let metadata = journal.observe(capture, run, RunEvent::Admitted)?;
                self.audio_by = Some(
                    now.elapsed
                        .saturating_add(Duration::from_millis(limits.audio_readiness_ms.get())),
                );
                metadata
            }
            Observation::AudioReady => {
                journal.observe_capture(capture, run, CaptureObservation::AudioReady(at))?
            }
            Observation::JoinFailed(reason) => {
                journal.observe(capture, run, RunEvent::JoinFailed(reason))?
            }
            Observation::End(end) => self.end(journal, now, end, now.elapsed)?,
            Observation::Turn(turn) => {
                return journal
                    .write_turn(capture, run, &turn)
                    .map(EventStatus::Turn);
            }
            Observation::Gap(gap) => {
                journal.write_coverage_gap(capture, run, gap)?;
                return Ok(EventStatus::Applied);
            }
            Observation::TranscriptFinished {
                coverage_gaps,
                empty_reason,
            } => journal.finalize_observed(
                capture,
                run,
                Finalize::Publish {
                    coverage_gaps,
                    empty_reason,
                },
                || at,
                self.finalization_latency(now),
            )?,
        };
        self.utc = at;
        self.record_cleanup(&metadata, now.elapsed);
        Ok(EventStatus::Applied)
    }
}

/// One runner owns the journal connection and supervisor endpoint. A fault
/// clears readiness and requires a fresh runner to recover the durable claim.
pub struct Runner<S> {
    journal: Journal,
    codec: Arc<MeetingLinkCodec>,
    supervisor: S,
    readiness: Readiness,
    limits: Limits,
    startup_cleanup: Option<(RunKey, Duration)>,
    recovered: bool,
    faulted: bool,
    stopping: bool,
    last_elapsed: Duration,
    active: Option<Active>,
}

impl<S: Supervisor> Runner<S> {
    pub fn new(
        journal: Journal,
        codec: impl Into<Arc<MeetingLinkCodec>>,
        supervisor: S,
        readiness: Readiness,
        limits: Limits,
    ) -> Self {
        readiness.set_ready(false);
        Self {
            journal,
            codec: codec.into(),
            supervisor,
            readiness,
            limits,
            startup_cleanup: None,
            recovered: false,
            faulted: false,
            stopping: false,
            last_elapsed: Duration::ZERO,
            active: None,
        }
    }

    /// The clock is sampled again under the journal write lock for due claims.
    /// A startup or cleanup poll never claims a new run in the same step.
    pub fn poll(&mut self, clock: impl FnMut() -> Now) -> Result<Poll, RunnerError> {
        self.poll_while(clock, || true)
    }

    pub(crate) fn poll_while(
        &mut self,
        mut clock: impl FnMut() -> Now,
        running: impl Fn() -> bool,
    ) -> Result<Poll, RunnerError> {
        let result = self.poll_inner(&mut clock, running);
        self.finish_step(result)
    }

    /// Stop claiming work and poll fenced cleanup of any interrupted run.
    /// A timeout leaves the claim durable for recovery on the next startup.
    pub fn shutdown(&mut self, now: Now, deadline: Duration) -> Result<Poll, RunnerError> {
        self.stopping = true;
        self.readiness.set_ready(false);
        let result = self.shutdown_inner(now, deadline);
        self.finish_step(result)
    }

    fn shutdown_inner(&mut self, now: Now, deadline: Duration) -> Result<Poll, RunnerError> {
        self.check_clock(now)?;
        let Some(key) = self.durable_run()? else {
            if let Some(active) = self.active.take() {
                self.supervisor.cancel(active.key);
            }
            return Ok(Poll::Idle);
        };
        self.supervisor.cancel(key);
        let by = self
            .startup_cleanup
            .map_or(deadline, |(_, by)| deadline.min(by));
        let by = self
            .active
            .as_ref()
            .and_then(|active| active.reap_by)
            .map_or(by, |reap_by| by.min(reap_by));
        let utc = self
            .active
            .as_ref()
            .map_or(now.utc, |active| active.utc_at(now));
        if self.reap_interrupted(key, Now { utc, ..now }, by)? {
            self.active = None;
            Ok(Poll::Idle)
        } else {
            Ok(Poll::Reaping(key))
        }
    }

    pub(crate) fn sweep_expired(
        &mut self,
        clock: impl Fn() -> UtcMillis,
        policy: capture_core::schedule::SchedulePolicy,
    ) -> Result<(), RunnerError> {
        let result = self
            .journal
            .sweep_expired(&clock)
            .and_then(|_| self.journal.sweep_ids(clock, policy))
            .map(|_| ())
            .map_err(Into::into);
        self.finish_step(result)
    }

    /// `now` is sampled by the caller when it handles the event. Adapter
    /// payloads never supply the clock used to enforce deadlines.
    pub fn observe(
        &mut self,
        key: RunKey,
        now: Now,
        event: Observation,
    ) -> Result<EventStatus, RunnerError> {
        let result = self.observe_inner(key, now, event);
        self.finish_step(result)
    }

    fn observe_inner(
        &mut self,
        key: RunKey,
        now: Now,
        event: Observation,
    ) -> Result<EventStatus, RunnerError> {
        if self.faulted {
            return Err(RunnerError::Faulted);
        }
        if self.stopping
            || self.active.as_ref().is_none_or(|active| active.key != key)
            || now.elapsed < self.last_elapsed
        {
            return Ok(EventStatus::Rejected);
        }
        self.check_clock(now)?;
        if self.advance(now)? == Poll::Idle {
            return Ok(EventStatus::Rejected);
        }
        let Some(active) = &mut self.active else {
            return Ok(EventStatus::Rejected);
        };
        match active.observe(&mut self.journal, now, event, &self.limits) {
            Ok(status) => Ok(status),
            Err(error) if rejected(&error) => Ok(EventStatus::Rejected),
            Err(error) => Err(error.into()),
        }
    }

    fn poll_inner(
        &mut self,
        clock: &mut impl FnMut() -> Now,
        running: impl Fn() -> bool,
    ) -> Result<Poll, RunnerError> {
        let now = clock();
        self.check_clock(now)?;
        if self.stopping || !running() {
            return Ok(Poll::Idle);
        }
        if !self.recovered {
            return self.recover(now);
        }
        if self.active.is_some() {
            return self.advance(now);
        }
        let mut claimed_at = now;
        let claim = self.journal.claim_due_while(|| {
            claimed_at = clock();
            running().then_some(claimed_at.utc)
        })?;
        self.check_clock(claimed_at)?;
        let Some(claim) = claim else {
            if self.journal.active_capture()?.is_some() {
                return Err(RunnerError::UnexpectedClaim);
            }
            return Ok(Poll::Idle);
        };
        let active = Active::new(&claim, claimed_at, &self.limits);
        let key = active.key;
        let schedule = &claim.metadata.schedule;
        let within_backend_budget =
            schedule.stop_at().0 <= schedule.join_at().0.saturating_add(MAX_SCHEDULE_MS);
        let link = self
            .codec
            .open(key.capture, &claim.sealed_link)
            .ok()
            .filter(|link| Some(link.provider()) == claim.metadata.provider);
        let now = clock();
        self.check_clock(now)?;
        let metadata = self.load_capture(key)?;
        let launch_by = active.launch_by;
        let admit_by = active.admit_by;
        let stop_at = active.stop_at;
        self.active = Some(active);
        if !running() {
            return Ok(Poll::Active(key));
        }
        if metadata.capture.slot_owner() != Some(key.run)
            || metadata.capture.status() == Status::Cancelling
            || now.elapsed >= launch_by
        {
            return self.advance(now);
        }
        let failure = match (
            claim.has_supported_backend && within_backend_budget,
            link.as_ref(),
        ) {
            (false, _) => Some(JoinFailure::TranscriptionConfigurationUnavailable),
            (true, Some(link)) => match self.supervisor.launch(Launch {
                key,
                link,
                launch_by,
                admit_by,
                stop_at,
            })? {
                LaunchStatus::Requested => None,
                LaunchStatus::Rejected => Some(JoinFailure::BrowserLaunchFailed),
            },
            (true, None) => Some(JoinFailure::BrowserLaunchFailed),
        };
        let now = clock();
        self.check_clock(now)?;
        if let Some(reason) = failure.filter(|_| now.elapsed < launch_by) {
            match self
                .journal
                .observe(key.capture, key.run, RunEvent::JoinFailed(reason))
            {
                Ok(_) | Err(JournalError::Transition(TransitionError::InvalidPhase)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.advance(now)
    }

    fn recover(&mut self, now: Now) -> Result<Poll, RunnerError> {
        if let Some(key) = self.durable_run()? {
            let (expected, by) = *self.startup_cleanup.get_or_insert((
                key,
                now.elapsed
                    .saturating_add(Duration::from_millis(self.limits.startup_cleanup_ms.get())),
            ));
            if expected != key {
                return Err(RunnerError::UnexpectedClaim);
            }
            if !self.reap_interrupted(key, now, by)? {
                return Ok(Poll::Recovering(key));
            }
        } else {
            // DELETE can release a finalizing claim whose browser was already reaped.
            if let Some((key, _)) = self.startup_cleanup
                && !released(&self.load_capture(key)?)
            {
                return Err(RunnerError::UnexpectedClaim);
            }
            self.journal.check_writable()?;
        }
        self.startup_cleanup = None;
        self.recovered = true;
        self.readiness.set_ready(true);
        Ok(Poll::Idle)
    }

    fn durable_run(&self) -> Result<Option<RunKey>, RunnerError> {
        let Some(metadata) = self.journal.active_capture()? else {
            return Ok(None);
        };
        Ok(Some(RunKey {
            capture: metadata.id,
            run: metadata
                .capture
                .slot_owner()
                .ok_or(RunnerError::UnexpectedClaim)?,
        }))
    }

    fn reap_interrupted(
        &mut self,
        key: RunKey,
        now: Now,
        by: Duration,
    ) -> Result<bool, RunnerError> {
        if now.elapsed >= by {
            return Err(RunnerError::CleanupTimeout(key));
        }
        if self.supervisor.reap(key, by)? == ReapStatus::Pending {
            return Ok(false);
        }
        match self
            .journal
            .recover_reaped(key.capture, key.run, || now.utc)
        {
            Ok(_) => Ok(true),
            Err(JournalError::Transition(TransitionError::StaleRun))
                if released(&self.load_capture(key)?) =>
            {
                Ok(true)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn load_capture(&self, key: RunKey) -> Result<Metadata, RunnerError> {
        match self.journal.status(key.capture)? {
            Some(Entry::Accepted(metadata)) => Ok(metadata),
            _ => Err(RunnerError::UnexpectedClaim),
        }
    }

    fn advance(&mut self, now: Now) -> Result<Poll, RunnerError> {
        let key = self
            .active
            .as_ref()
            .expect("advance requires an active run")
            .key;
        let metadata = self.load_capture(key)?;
        if released(&metadata) {
            self.supervisor.cancel(key);
            self.active = None;
            return Ok(Poll::Idle);
        }
        if metadata.capture.slot_owner() != Some(key.run) {
            return Err(RunnerError::UnexpectedClaim);
        }
        let active = self
            .active
            .as_mut()
            .expect("advance requires an active run");
        let result = match active.advance(&mut self.journal, &mut self.supervisor, metadata, now) {
            // DELETE can win between the read and the deadline transaction.
            Err(
                error @ RunnerError::Journal(JournalError::Transition(
                    TransitionError::InvalidPhase | TransitionError::StaleRun,
                )),
            ) => {
                let current = self.load_capture(key)?;
                if current.capture.status() == Status::Cancelling {
                    return Ok(Poll::Active(key));
                }
                if !released(&current) {
                    return Err(error);
                }
                Poll::Idle
            }
            other => other?,
        };
        if result == Poll::Idle {
            self.supervisor.cancel(key);
            self.active = None;
        }
        Ok(result)
    }

    fn check_clock(&mut self, now: Now) -> Result<(), RunnerError> {
        if self.faulted {
            return Err(RunnerError::Faulted);
        }
        if now.elapsed < self.last_elapsed {
            return Err(RunnerError::ClockRegression);
        }
        self.last_elapsed = now.elapsed;
        Ok(())
    }

    fn finish_step<T>(&mut self, result: Result<T, RunnerError>) -> Result<T, RunnerError> {
        if result.is_err() {
            self.faulted = true;
            self.readiness.set_ready(false);
        }
        result
    }
}

impl<S> Drop for Runner<S> {
    fn drop(&mut self) {
        self.readiness.set_ready(false);
    }
}

fn released(metadata: &Metadata) -> bool {
    metadata.capture.browser_status() == BrowserStatus::Stopped
        && metadata.capture.slot_owner().is_none()
}

fn rejected(error: &JournalError) -> bool {
    matches!(
        error,
        JournalError::Transition(_)
            | JournalError::InvalidTranscriptTurn
            | JournalError::InvalidCoverageGap
            | JournalError::InvalidCaptureTime
            | JournalError::TranscriptLimit
    )
}
