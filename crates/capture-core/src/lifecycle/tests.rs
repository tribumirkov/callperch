use super::*;

const RUN: RunId = RunId(7);
const STALE: RunId = RunId(6);
const TEXT: FinalTranscript = FinalTranscript::Usable {
    coverage_gaps: false,
};

fn claimed() -> Capture {
    let mut capture = Capture::scheduled();
    capture.claim(RUN).unwrap();
    capture
}

fn apply(capture: &mut Capture, events: &[RunEvent]) {
    for &event in events {
        capture.observe(RUN, event).unwrap();
    }
}

fn capturing() -> Capture {
    let mut capture = claimed();
    apply(
        &mut capture,
        &[
            RunEvent::BrowserStarted,
            RunEvent::Admitted,
            RunEvent::AudioReady,
        ],
    );
    capture
}

fn finalizing() -> Capture {
    let mut capture = capturing();
    apply(
        &mut capture,
        &[RunEvent::CaptureEnded(CaptureEnd::MeetingEnded)],
    );
    capture
}

fn assert_outcome(capture: &Capture, status: Status, result: ResultStatus, reason: Option<Reason>) {
    assert_eq!(capture.status(), status);
    assert_eq!(capture.result_status(), result);
    assert_eq!(capture.reason(), reason);
    assert!(!capture.accepts_transcript_write(RUN));
}

#[test]
fn ordinary_capture_projects_each_phase_and_publishes_during_teardown() {
    let mut capture = Capture::scheduled();
    assert_outcome(&capture, Status::Scheduled, ResultStatus::Pending, None);
    assert_eq!(capture.slot_owner(), None);
    capture.claim(RUN).unwrap();
    assert_outcome(&capture, Status::Joining, ResultStatus::Pending, None);
    assert_eq!(capture.browser_status(), BrowserStatus::NotStarted);
    assert_eq!(capture.slot_owner(), Some(RUN));
    assert_eq!(capture.cleanup_required(), None);

    apply(
        &mut capture,
        &[RunEvent::BrowserStarted, RunEvent::LobbyObserved],
    );
    assert_outcome(
        &capture,
        Status::WaitingForAdmission,
        ResultStatus::Pending,
        None,
    );
    assert_eq!(capture.browser_status(), BrowserStatus::Running);

    apply(&mut capture, &[RunEvent::Admitted]);
    assert_outcome(&capture, Status::Joining, ResultStatus::Pending, None);
    apply(&mut capture, &[RunEvent::AudioReady]);
    assert_eq!(capture.status(), Status::Capturing);
    assert!(capture.accepts_transcript_write(RUN));

    apply(
        &mut capture,
        &[RunEvent::CaptureEnded(CaptureEnd::MeetingEnded)],
    );
    assert_eq!(capture.status(), Status::Finalizing);
    assert_eq!(capture.result_status(), ResultStatus::Pending);
    assert_eq!(capture.browser_status(), BrowserStatus::Stopping);
    assert!(capture.accepts_transcript_write(RUN));
    assert_eq!(capture.cleanup_required(), Some(RUN));

    apply(&mut capture, &[RunEvent::Publish(TEXT)]);
    assert_outcome(&capture, Status::Completed, ResultStatus::Available, None);
    assert_eq!(capture.slot_owner(), Some(RUN));
    assert_eq!(capture.cleanup_required(), Some(RUN));

    apply(&mut capture, &[RunEvent::BrowserReaped]);
    assert_outcome(&capture, Status::Completed, ResultStatus::Available, None);
    assert_eq!(capture.slot_owner(), None);
    assert_eq!(capture.cleanup_required(), None);
    assert_eq!(capture.browser_status(), BrowserStatus::Stopped);
}

#[test]
fn join_failures_have_distinct_reasons_and_require_reaping_even_before_launch() {
    for (failure, events) in [
        (JoinFailure::TranscriptionUnauthorized, &[][..]),
        (JoinFailure::TranscriptionQuota, &[][..]),
        (JoinFailure::TranscriptionConfigurationUnavailable, &[][..]),
        (JoinFailure::TranscriptionPreflightTimeout, &[][..]),
        (JoinFailure::TranscriptionUnavailable, &[][..]),
        (JoinFailure::BrowserLaunchFailed, &[][..]),
        (JoinFailure::BrowserLaunchTimeout, &[][..]),
        (
            JoinFailure::AdmissionDenied,
            &[RunEvent::BrowserStarted, RunEvent::LobbyObserved][..],
        ),
        (JoinFailure::PolicyBlocked, &[RunEvent::BrowserStarted][..]),
        (
            JoinFailure::IdentityChallenge,
            &[RunEvent::BrowserStarted][..],
        ),
        (
            JoinFailure::AdmissionTimeout,
            &[RunEvent::BrowserStarted][..],
        ),
        (
            JoinFailure::LobbyTimeout,
            &[RunEvent::BrowserStarted, RunEvent::LobbyObserved][..],
        ),
    ] {
        let mut capture = claimed();
        apply(&mut capture, events);
        apply(&mut capture, &[RunEvent::JoinFailed(failure)]);
        assert_outcome(
            &capture,
            Status::Failed,
            ResultStatus::None,
            Some(Reason::Join(failure)),
        );
        assert_eq!(capture.slot_owner(), Some(RUN));
        assert_eq!(capture.cleanup_required(), Some(RUN));
        apply(&mut capture, &[RunEvent::BrowserReaped]);
        assert_eq!(capture.slot_owner(), None);
    }
}

#[test]
fn interruptions_are_partial_with_text_and_failed_without_text() {
    for interruption in [
        Interruption::HardStop,
        Interruption::AudioDropped,
        Interruption::Removed,
        Interruption::BrowserInterrupted,
        Interruption::TranscriptionFailed,
    ] {
        for (transcript, status, result) in [
            (TEXT, Status::Partial, ResultStatus::Available),
            (
                FinalTranscript::Empty(EmptyTranscript::NoUsableText),
                Status::Failed,
                ResultStatus::None,
            ),
        ] {
            let mut capture = capturing();
            apply(
                &mut capture,
                &[
                    RunEvent::CaptureEnded(CaptureEnd::Interrupted(interruption)),
                    RunEvent::Publish(transcript),
                ],
            );
            assert_outcome(
                &capture,
                status,
                result,
                Some(Reason::Interrupted(interruption)),
            );
        }
    }
}

#[test]
fn clean_end_with_gaps_is_partial() {
    let mut capture = finalizing();
    apply(
        &mut capture,
        &[RunEvent::Publish(FinalTranscript::Usable {
            coverage_gaps: true,
        })],
    );
    assert_outcome(
        &capture,
        Status::Partial,
        ResultStatus::Available,
        Some(Reason::CoverageGaps),
    );
}

#[test]
fn empty_transcript_reasons_are_distinct() {
    for reason in [
        EmptyTranscript::NoIncomingAudio,
        EmptyTranscript::SilentCall,
        EmptyTranscript::NoUsableText,
    ] {
        let mut capture = finalizing();
        apply(
            &mut capture,
            &[RunEvent::Publish(FinalTranscript::Empty(reason))],
        );
        assert_outcome(
            &capture,
            Status::Failed,
            ResultStatus::None,
            Some(Reason::Empty(reason)),
        );
    }

    let mut admitted = claimed();
    apply(
        &mut admitted,
        &[RunEvent::BrowserStarted, RunEvent::Admitted],
    );
    let mut timed_out = admitted.clone();
    apply(&mut timed_out, &[RunEvent::AudioReadinessTimedOut]);
    assert_outcome(
        &timed_out,
        Status::Failed,
        ResultStatus::None,
        Some(Reason::AudioReadinessTimeout),
    );
    apply(
        &mut admitted,
        &[RunEvent::CaptureEnded(CaptureEnd::MeetingEnded)],
    );
    assert_outcome(
        &admitted,
        Status::Failed,
        ResultStatus::None,
        Some(Reason::Empty(EmptyTranscript::NoIncomingAudio)),
    );
}

#[test]
fn finalization_timeout_fences_late_publication_and_writes() {
    for (text, status, result) in [
        (
            CommittedText::Usable,
            Status::Partial,
            ResultStatus::Available,
        ),
        (CommittedText::Absent, Status::Failed, ResultStatus::None),
    ] {
        let mut capture = finalizing();
        apply(&mut capture, &[RunEvent::FinalizationTimedOut(text)]);
        assert_outcome(&capture, status, result, Some(Reason::FinalizationTimeout));
        assert_eq!(
            capture.observe(RUN, RunEvent::Publish(TEXT)),
            Err(TransitionError::InvalidPhase)
        );
    }
}

#[test]
fn queued_delete_finishes_without_a_run() {
    let mut capture = Capture::scheduled();
    capture.delete();
    capture.delete();
    assert_outcome(
        &capture,
        Status::Cancelled,
        ResultStatus::None,
        Some(Reason::Cancelled),
    );
    assert_eq!(capture.browser_status(), BrowserStatus::NotStarted);
    assert_eq!(capture.slot_owner(), None);
    assert_eq!(capture.cleanup_required(), None);
    assert_eq!(
        capture.claim(RUN),
        Err(TransitionError::AlreadyClaimedOrFinished)
    );
}

#[test]
fn delete_during_launch_keeps_slot_until_confirmed_reaping() {
    let mut capture = claimed();
    capture.delete();
    assert_outcome(
        &capture,
        Status::Cancelling,
        ResultStatus::None,
        Some(Reason::Cancelled),
    );
    assert_eq!(capture.browser_status(), BrowserStatus::Stopping);
    assert_eq!(capture.cleanup_required(), Some(RUN));
    assert_eq!(capture.slot_owner(), Some(RUN));
    assert_eq!(
        capture.observe(RUN, RunEvent::BrowserStarted),
        Err(TransitionError::InvalidPhase)
    );
    assert_eq!(
        capture.claim(STALE),
        Err(TransitionError::AlreadyClaimedOrFinished)
    );
    assert_eq!(
        capture.observe(STALE, RunEvent::BrowserReaped),
        Err(TransitionError::StaleRun)
    );
    apply(&mut capture, &[RunEvent::BrowserReaped]);
    assert_outcome(
        &capture,
        Status::Cancelled,
        ResultStatus::None,
        Some(Reason::Cancelled),
    );
    assert_eq!(capture.slot_owner(), None);
}

#[test]
fn delete_and_publication_follow_commit_order() {
    let mut deleted_first = finalizing();
    let mut published_first = deleted_first.clone();
    deleted_first.delete();
    assert_outcome(
        &deleted_first,
        Status::Cancelling,
        ResultStatus::None,
        Some(Reason::Cancelled),
    );
    assert_eq!(
        deleted_first.observe(RUN, RunEvent::Publish(TEXT)),
        Err(TransitionError::InvalidPhase)
    );
    apply(&mut deleted_first, &[RunEvent::BrowserReaped]);
    assert_outcome(
        &deleted_first,
        Status::Cancelled,
        ResultStatus::None,
        Some(Reason::Cancelled),
    );

    apply(&mut published_first, &[RunEvent::Publish(TEXT)]);
    published_first.delete();
    published_first.delete();
    assert_outcome(
        &published_first,
        Status::Completed,
        ResultStatus::Erased,
        None,
    );
    assert_eq!(published_first.cleanup_required(), Some(RUN));
    assert_eq!(published_first.slot_owner(), Some(RUN));
    apply(&mut published_first, &[RunEvent::BrowserReaped]);
    assert_outcome(
        &published_first,
        Status::Completed,
        ResultStatus::Erased,
        None,
    );
}

#[test]
fn reaping_before_finalization_keeps_slot_and_allows_flush() {
    let mut capture = finalizing();
    apply(
        &mut capture,
        &[RunEvent::BrowserReaped, RunEvent::BrowserReaped],
    );
    assert_eq!(capture.status(), Status::Finalizing);
    assert_eq!(capture.browser_status(), BrowserStatus::Stopped);
    assert_eq!(capture.cleanup_required(), None);
    assert_eq!(capture.slot_owner(), Some(RUN));
    assert!(capture.accepts_transcript_write(RUN));
    let mut deleted = capture.clone();
    deleted.delete();
    assert_outcome(
        &deleted,
        Status::Cancelled,
        ResultStatus::None,
        Some(Reason::Cancelled),
    );
    assert_eq!(deleted.slot_owner(), None);
    apply(&mut capture, &[RunEvent::Publish(TEXT)]);
    assert_eq!(capture.slot_owner(), None);
}

#[test]
fn unexpected_reaping_ends_capture_as_an_interruption() {
    let mut capture = capturing();
    apply(&mut capture, &[RunEvent::BrowserReaped]);
    assert_eq!(capture.status(), Status::Finalizing);
    assert_eq!(capture.slot_owner(), Some(RUN));
    apply(&mut capture, &[RunEvent::Publish(TEXT)]);
    assert_outcome(
        &capture,
        Status::Partial,
        ResultStatus::Available,
        Some(Reason::Interrupted(Interruption::BrowserInterrupted)),
    );
    assert_eq!(capture.slot_owner(), None);
}

#[test]
fn stale_and_out_of_phase_events_leave_state_intact() {
    let mut capture = claimed();
    let before = capture.clone();
    assert_eq!(
        capture.claim(RUN),
        Err(TransitionError::AlreadyClaimedOrFinished)
    );
    assert_eq!(
        capture.claim(STALE),
        Err(TransitionError::AlreadyClaimedOrFinished)
    );
    for event in [
        RunEvent::BrowserStarted,
        RunEvent::LobbyObserved,
        RunEvent::Admitted,
        RunEvent::AudioReady,
        RunEvent::JoinFailed(JoinFailure::LobbyTimeout),
        RunEvent::AudioReadinessTimedOut,
        RunEvent::CaptureEnded(CaptureEnd::MeetingEnded),
        RunEvent::Publish(TEXT),
        RunEvent::FinalizationTimedOut(CommittedText::Usable),
        RunEvent::BrowserReaped,
    ] {
        assert_eq!(
            capture.observe(STALE, event),
            Err(TransitionError::StaleRun)
        );
    }
    for event in [
        RunEvent::Admitted,
        RunEvent::AudioReady,
        RunEvent::Publish(TEXT),
        RunEvent::JoinFailed(JoinFailure::LobbyTimeout),
    ] {
        assert_eq!(
            capture.observe(RUN, event),
            Err(TransitionError::InvalidPhase)
        );
    }
    assert_eq!(capture, before);

    let mut capture = finalizing();
    let before = capture.clone();
    assert!(!capture.accepts_transcript_write(STALE));
    assert_eq!(
        capture.observe(STALE, RunEvent::Publish(TEXT)),
        Err(TransitionError::StaleRun)
    );
    assert_eq!(
        capture.observe(STALE, RunEvent::BrowserReaped),
        Err(TransitionError::StaleRun)
    );
    assert_eq!(capture, before);
}

#[test]
fn recovery_preserves_usable_committed_text_and_waits_for_cleanup() {
    for (mut capture, text, status, result) in [
        (
            claimed(),
            CommittedText::Absent,
            Status::Failed,
            ResultStatus::None,
        ),
        (
            capturing(),
            CommittedText::Usable,
            Status::Partial,
            ResultStatus::Available,
        ),
        (
            finalizing(),
            CommittedText::Absent,
            Status::Failed,
            ResultStatus::None,
        ),
    ] {
        capture.recover(text);
        assert_outcome(&capture, status, result, Some(Reason::RestartInterrupted));
        assert_eq!(capture.cleanup_required(), Some(RUN));
        assert_eq!(capture.slot_owner(), Some(RUN));
        assert_eq!(
            capture.observe(RUN, RunEvent::Publish(TEXT)),
            Err(TransitionError::InvalidPhase)
        );
        apply(&mut capture, &[RunEvent::BrowserReaped]);
        assert_eq!(capture.slot_owner(), None);
        capture.recover(CommittedText::Absent);
        assert_outcome(&capture, status, result, Some(Reason::RestartInterrupted));
    }
    let mut reaped = finalizing();
    apply(&mut reaped, &[RunEvent::BrowserReaped]);
    reaped.recover(CommittedText::Usable);
    assert_outcome(
        &reaped,
        Status::Partial,
        ResultStatus::Available,
        Some(Reason::RestartInterrupted),
    );
    assert_eq!(reaped.slot_owner(), None);
}

#[test]
fn recovery_before_audio_readiness_cannot_publish_text() {
    let mut capture = claimed();
    apply(
        &mut capture,
        &[RunEvent::BrowserStarted, RunEvent::Admitted],
    );
    capture.recover(CommittedText::Usable);
    assert_outcome(
        &capture,
        Status::Failed,
        ResultStatus::None,
        Some(Reason::RestartInterrupted),
    );
    assert_eq!(capture.slot_owner(), Some(RUN));
    apply(&mut capture, &[RunEvent::BrowserReaped]);
    assert_eq!(capture.slot_owner(), None);
}

#[test]
fn unclaimed_schedule_can_miss_admission_without_owning_a_slot() {
    let mut capture = Capture::scheduled();
    assert_eq!(capture.miss_admission_window(), Ok(()));
    assert_outcome(
        &capture,
        Status::Failed,
        ResultStatus::None,
        Some(Reason::AdmissionWindowMissed),
    );
    assert_eq!(capture.slot_owner(), None);
    assert_eq!(capture.browser_status(), BrowserStatus::NotStarted);
    assert_eq!(
        capture.claim(RUN),
        Err(TransitionError::AlreadyClaimedOrFinished)
    );

    let mut active = claimed();
    let before = active.clone();
    assert_eq!(
        active.miss_admission_window(),
        Err(TransitionError::InvalidPhase)
    );
    assert_eq!(active, before);
}

#[test]
fn recovery_preserves_outcomes_and_finishes_cancellation_only_after_reaping() {
    let mut scheduled = Capture::scheduled();
    scheduled.recover(CommittedText::Absent);
    assert_eq!(scheduled, Capture::scheduled());

    let mut capture = finalizing();
    apply(&mut capture, &[RunEvent::Publish(TEXT)]);
    let published = capture.clone();
    capture.recover(CommittedText::Absent);
    assert_eq!(capture, published);

    let mut cancelling = finalizing();
    cancelling.delete();
    cancelling.recover(CommittedText::Usable);
    assert_outcome(
        &cancelling,
        Status::Cancelling,
        ResultStatus::None,
        Some(Reason::Cancelled),
    );
    assert_eq!(cancelling.cleanup_required(), Some(RUN));
    apply(&mut cancelling, &[RunEvent::BrowserReaped]);
    cancelling.recover(CommittedText::Usable);
    assert_outcome(
        &cancelling,
        Status::Cancelled,
        ResultStatus::None,
        Some(Reason::Cancelled),
    );
}

#[test]
fn expiry_only_changes_an_available_snapshot() {
    let mut pending = finalizing();
    let before = pending.clone();
    pending.expire();
    assert_eq!(pending, before);
    apply(
        &mut pending,
        &[RunEvent::FinalizationTimedOut(CommittedText::Usable)],
    );
    let mut erased = pending.clone();
    let mut expired = pending;
    erased.delete();
    erased.expire();
    erased.recover(CommittedText::Usable);
    assert_outcome(
        &erased,
        Status::Partial,
        ResultStatus::Erased,
        Some(Reason::FinalizationTimeout),
    );

    expired.expire();
    expired.expire();
    expired.delete();
    expired.recover(CommittedText::Usable);
    assert_outcome(
        &expired,
        Status::Partial,
        ResultStatus::Expired,
        Some(Reason::FinalizationTimeout),
    );
    assert_eq!(expired.cleanup_required(), Some(RUN));

    let mut failed = finalizing();
    apply(
        &mut failed,
        &[RunEvent::Publish(FinalTranscript::Empty(
            EmptyTranscript::SilentCall,
        ))],
    );
    let before = failed.clone();
    failed.expire();
    failed.delete();
    assert_eq!(failed, before);
}

#[test]
fn active_delete_revokes_writes_before_browser_cleanup() {
    let mut capture = capturing();
    assert!(capture.accepts_transcript_write(RUN));
    capture.delete();
    let cancelling = capture.clone();
    capture.delete();
    for event in [
        RunEvent::CaptureEnded(CaptureEnd::MeetingEnded),
        RunEvent::Publish(TEXT),
        RunEvent::FinalizationTimedOut(CommittedText::Usable),
    ] {
        assert_eq!(
            capture.observe(RUN, event),
            Err(TransitionError::InvalidPhase)
        );
    }
    assert_eq!(capture, cancelling);
    assert_outcome(
        &capture,
        Status::Cancelling,
        ResultStatus::None,
        Some(Reason::Cancelled),
    );
    assert_eq!(capture.slot_owner(), Some(RUN));
    apply(&mut capture, &[RunEvent::BrowserReaped]);
    assert_eq!(capture.status(), Status::Cancelled);
    assert_eq!(capture.slot_owner(), None);
}
