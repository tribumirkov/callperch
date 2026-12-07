use std::{collections::BTreeMap, time::Duration};

use capture_core::{
    CaptureEnd, EmptyTranscript, Interruption, JoinFailure, Reason, RunEvent, RunId,
};
use rusqlite::{Connection, params};
use uuid::Uuid;

use crate::journal::{CaptureId, CoverageGapReason, JournalError};

#[derive(Clone, Copy)]
pub(crate) enum Counter {
    JoinFailure(JoinFailure),
    AdmissionWindowMissed,
    AudioReadinessTimeout,
    AudioDroppedRuns,
    CoverageGap(CoverageGapReason),
    AudioDroppedMs,
    TranscriptTurns,
    UnattributedTurns,
    BackendPreflightFailures,
    BackendInterruptedRuns,
    FinalizationPublished,
    FinalizationTimedOut,
    FinalizationLatencySamples,
    FinalizationLatencyMs,
    BrowserReaped,
    RecoveryReaped,
}

pub(crate) fn add(db: &Connection, counter: Counter, value: i64) -> rusqlite::Result<()> {
    let name = match counter {
        Counter::JoinFailure(reason) => {
            format!("join_failure.{}", reason_code(Reason::Join(reason)))
        }
        Counter::AdmissionWindowMissed => "admission_window_missed".into(),
        Counter::AudioReadinessTimeout => "audio_readiness_timeout".into(),
        Counter::AudioDroppedRuns => "audio_dropped_runs".into(),
        Counter::CoverageGap(reason) => format!("coverage_gap.{}", reason.as_str()),
        Counter::AudioDroppedMs => "audio_dropped_ms".into(),
        Counter::TranscriptTurns => "transcript_turns".into(),
        Counter::UnattributedTurns => "unattributed_turns".into(),
        Counter::BackendPreflightFailures => "backend_preflight_failures".into(),
        Counter::BackendInterruptedRuns => "backend_interrupted_runs".into(),
        Counter::FinalizationPublished => "finalization_published".into(),
        Counter::FinalizationTimedOut => "finalization_timed_out".into(),
        Counter::FinalizationLatencySamples => "finalization_latency_samples".into(),
        Counter::FinalizationLatencyMs => "finalization_latency_ms".into(),
        Counter::BrowserReaped => "browser_reaped".into(),
        Counter::RecoveryReaped => "recovery_reaped".into(),
    };
    db.execute(
        "INSERT INTO operational_counters (name, value) VALUES (?1, ?2)
         ON CONFLICT (name) DO UPDATE SET value =
             value + min(excluded.value, 9223372036854775807 - value)",
        params![name, value],
    )?;
    Ok(())
}

pub(crate) fn counters(db: &Connection) -> Result<BTreeMap<String, i64>, JournalError> {
    let mut statement = db.prepare("SELECT name, value FROM operational_counters")?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) struct Lifecycle {
    name: &'static str,
    reason: Option<Reason>,
}

impl Lifecycle {
    pub(crate) fn new(name: &'static str, reason: Option<Reason>) -> Self {
        Self { name, reason }
    }

    pub(crate) fn log(self, capture: CaptureId, run: RunId) {
        use std::io::Write;
        // A broken log sink must not turn a committed transition into a panic.
        let capture = Uuid::from_bytes(capture.0);
        let run = run.0;
        let name = self.name;
        let line = match self.reason {
            Some(reason) => format!(
                "event={name} capture_id={capture} run_id={run} reason={}\n",
                reason_code(reason),
            ),
            None => format!("event={name} capture_id={capture} run_id={run}\n"),
        };
        let _ = std::io::stderr().lock().write_all(line.as_bytes());
    }
}

pub(crate) fn run_event(
    db: &Connection,
    event: RunEvent,
    reason: Option<Reason>,
) -> rusqlite::Result<Lifecycle> {
    let (name, reason) = match event {
        RunEvent::BrowserStarted => ("browser_started", None),
        RunEvent::LobbyObserved => ("lobby_observed", None),
        RunEvent::Admitted => ("capture_admitted", None),
        RunEvent::AudioReady => ("capture_audio_ready", None),
        RunEvent::JoinFailed(failure) => {
            add(db, Counter::JoinFailure(failure), 1)?;
            if matches!(
                failure,
                JoinFailure::TranscriptionUnauthorized
                    | JoinFailure::TranscriptionQuota
                    | JoinFailure::TranscriptionPreflightTimeout
                    | JoinFailure::TranscriptionUnavailable
            ) {
                add(db, Counter::BackendPreflightFailures, 1)?;
            }
            ("join_failed", Some(Reason::Join(failure)))
        }
        RunEvent::AudioReadinessTimedOut => {
            add(db, Counter::AudioReadinessTimeout, 1)?;
            ("audio_readiness_timed_out", reason)
        }
        RunEvent::CaptureEnded(end) => {
            if let CaptureEnd::Interrupted(interruption) = end {
                match interruption {
                    Interruption::AudioDropped => add(db, Counter::AudioDroppedRuns, 1)?,
                    Interruption::TranscriptionFailed => {
                        add(db, Counter::BackendInterruptedRuns, 1)?
                    }
                    _ => {}
                }
                ("capture_ended", Some(Reason::Interrupted(interruption)))
            } else {
                ("capture_ended", reason)
            }
        }
        RunEvent::Publish(_) | RunEvent::FinalizationTimedOut(_) => {
            let counter = if matches!(event, RunEvent::Publish(_)) {
                Counter::FinalizationPublished
            } else {
                Counter::FinalizationTimedOut
            };
            add(db, counter, 1)?;
            ("capture_finalized", reason)
        }
        RunEvent::BrowserReaped => {
            add(db, Counter::BrowserReaped, 1)?;
            ("browser_reaped", reason)
        }
    };
    Ok(Lifecycle::new(name, reason))
}

pub(crate) fn finalization_latency(db: &Connection, elapsed: Duration) -> rusqlite::Result<()> {
    add(db, Counter::FinalizationLatencySamples, 1)?;
    add(
        db,
        Counter::FinalizationLatencyMs,
        i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
    )
}

pub(crate) fn reason_code(reason: Reason) -> &'static str {
    match reason {
        Reason::Join(JoinFailure::TranscriptionConfigurationUnavailable) => {
            "transcription_configuration_unavailable"
        }
        Reason::Join(JoinFailure::TranscriptionUnauthorized) => "transcription_unauthorized",
        Reason::Join(JoinFailure::TranscriptionQuota) => "transcription_quota",
        Reason::Join(JoinFailure::TranscriptionPreflightTimeout) => {
            "transcription_preflight_timeout"
        }
        Reason::Join(JoinFailure::TranscriptionUnavailable) => "transcription_unavailable",
        Reason::Join(JoinFailure::BrowserLaunchFailed) => "browser_launch_failed",
        Reason::Join(JoinFailure::BrowserLaunchTimeout) => "browser_launch_timeout",
        Reason::Join(JoinFailure::AdmissionDenied) => "admission_denied",
        Reason::Join(JoinFailure::PolicyBlocked) => "policy_blocked",
        Reason::Join(JoinFailure::IdentityChallenge) => "identity_challenge",
        Reason::Join(JoinFailure::AdmissionTimeout) => "admission_timeout",
        Reason::Join(JoinFailure::LobbyTimeout) => "lobby_timeout",
        Reason::AdmissionWindowMissed => "admission_window_missed",
        Reason::Interrupted(Interruption::HardStop) => "hard_stop",
        Reason::Interrupted(Interruption::AudioDropped) => "audio_dropped",
        Reason::Interrupted(Interruption::Removed) => "removed",
        Reason::Interrupted(Interruption::BrowserInterrupted) => "browser_interrupted",
        Reason::Interrupted(Interruption::TranscriptionFailed) => "transcription_failed",
        Reason::Empty(EmptyTranscript::NoIncomingAudio) => "no_incoming_audio",
        Reason::Empty(EmptyTranscript::SilentCall) => "silent_call",
        Reason::Empty(EmptyTranscript::NoUsableText) => "no_usable_text",
        Reason::AudioReadinessTimeout => "audio_readiness_timeout",
        Reason::CoverageGaps => "coverage_gaps",
        Reason::FinalizationTimeout => "finalization_timeout",
        Reason::RestartInterrupted => "restart_interrupted",
        Reason::Cancelled => "cancelled",
    }
}
