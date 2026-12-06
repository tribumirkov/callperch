use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use capture_core::{
    BrowserStatus, EmptyTranscript, Interruption, JoinFailure, Reason, ResultStatus, Status,
    schedule::UtcMillis,
};
use serde::Serialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use crate::journal::{CaptureId, Metadata};

use super::{ApiError, UNAVAILABLE};

#[derive(Serialize)]
struct CaptureStatus {
    capture_id: String,
    provider: Option<&'static str>,
    status: &'static str,
    result_status: &'static str,
    browser_state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    schedule: Option<ScheduleTimes>,
}

#[derive(Serialize)]
struct ScheduleTimes {
    join_at: String,
    join_by: String,
    stop_at: String,
}

pub(super) fn response(code: StatusCode, value: Metadata) -> Result<Response, ApiError> {
    Ok((
        code,
        Json(CaptureStatus {
            capture_id: Uuid::from_bytes(value.id.0).to_string(),
            provider: value.provider.map(|provider| provider.as_str()),
            status: match value.capture.status() {
                Status::Scheduled => "scheduled",
                Status::Joining => "joining",
                Status::WaitingForAdmission => "waiting_for_admission",
                Status::Capturing => "capturing",
                Status::Finalizing => "finalizing",
                Status::Cancelling => "cancelling",
                Status::Completed => "completed",
                Status::Partial => "partial",
                Status::Failed => "failed",
                Status::Cancelled => "cancelled",
            },
            result_status: match value.capture.result_status() {
                ResultStatus::Pending => "pending",
                ResultStatus::Available => "available",
                ResultStatus::None => "none",
                ResultStatus::Erased => "erased",
                ResultStatus::Expired => "expired",
            },
            browser_state: match value.capture.browser_status() {
                BrowserStatus::NotStarted => "not_started",
                BrowserStatus::Running => "running",
                BrowserStatus::Stopping => "stopping",
                BrowserStatus::Stopped => "stopped",
            },
            reason: value.capture.reason().map(reason_code),
            schedule: Some(ScheduleTimes {
                join_at: timestamp(value.schedule.join_at())?,
                join_by: timestamp(value.schedule.join_by())?,
                stop_at: timestamp(value.schedule.stop_at())?,
            }),
        }),
    )
        .into_response())
}

pub(super) fn revoked(id: CaptureId) -> Response {
    Json(CaptureStatus {
        capture_id: Uuid::from_bytes(id.0).to_string(),
        provider: None,
        status: "revoked",
        result_status: "none",
        browser_state: "not_started",
        reason: Some("capture_revoked"),
        schedule: None,
    })
    .into_response()
}

pub(super) fn timestamp(value: UtcMillis) -> Result<String, ApiError> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(value.0) * 1_000_000)
        .ok()
        .and_then(|time| time.format(&Rfc3339).ok())
        .ok_or(UNAVAILABLE)
}

pub(super) fn reason_code(reason: Reason) -> &'static str {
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
