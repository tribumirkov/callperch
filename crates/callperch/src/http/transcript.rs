use axum::{
    Json,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use uuid::Uuid;

use crate::journal::{CaptureId, TranscriptRead, TranscriptSnapshot};

use super::{
    Api, ApiError, CapturePath, capture_id,
    metadata::{reason_code, timestamp},
};

pub(super) async fn no_store(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(super) async fn download(
    State(api): State<Api>,
    path: CapturePath,
) -> Result<Response, ApiError> {
    let id = capture_id(path)?;
    let result = api
        .journal(move |journal, clock| journal.read_transcript(id, clock))
        .await?;
    match result {
        TranscriptRead::Available(snapshot) => response(id, &snapshot),
        TranscriptRead::Unknown => Err(ApiError(StatusCode::NOT_FOUND, "capture_not_found")),
        TranscriptRead::Revoked => Err(ApiError(StatusCode::GONE, "capture_revoked")),
        TranscriptRead::Pending => Err(ApiError(StatusCode::CONFLICT, "transcript_pending")),
        TranscriptRead::Unavailable => {
            Err(ApiError(StatusCode::CONFLICT, "transcript_unavailable"))
        }
        TranscriptRead::Erased => Err(ApiError(StatusCode::GONE, "transcript_erased")),
        TranscriptRead::Expired => Err(ApiError(StatusCode::GONE, "transcript_expired")),
    }
}

#[derive(Serialize)]
struct Transcript<'a> {
    capture_id: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    source: &'static str,
    timestamp_basis: &'static str,
    capture_started_at: Option<String>,
    capture_ended_at: Option<String>,
    finalized_at: Option<String>,
    expires_at: String,
    coverage_gaps: Vec<Gap>,
    segments: Vec<Segment<'a>>,
}

#[derive(Serialize)]
struct Gap {
    start_ms: i64,
    end_ms: i64,
    reason: &'static str,
}

#[derive(Serialize)]
struct Segment<'a> {
    sequence: usize,
    start_ms: i64,
    end_ms: i64,
    speaker: Option<Speaker<'a>>,
    text: &'a str,
}

#[derive(Serialize)]
struct Speaker<'a> {
    id: &'a str,
    display_name: Option<&'a str>,
}

fn response(id: CaptureId, snapshot: &TranscriptSnapshot) -> Result<Response, ApiError> {
    let times = snapshot.times();
    let reason = snapshot.reason().map(reason_code);
    Ok(Json(Transcript {
        capture_id: Uuid::from_bytes(id.0).to_string(),
        status: if reason.is_some() {
            "partial"
        } else {
            "completed"
        },
        reason,
        source: "meeting_audio",
        timestamp_basis: "captured_audio",
        capture_started_at: times.capture_started_at.map(timestamp).transpose()?,
        capture_ended_at: times.capture_ended_at.map(timestamp).transpose()?,
        finalized_at: times.finalized_at.map(timestamp).transpose()?,
        expires_at: timestamp(times.expires_at)?,
        coverage_gaps: snapshot
            .coverage_gaps()
            .iter()
            .map(|gap| Gap {
                start_ms: gap.start_ms,
                end_ms: gap.end_ms,
                reason: gap.reason.as_str(),
            })
            .collect(),
        segments: snapshot
            .turns()
            .iter()
            .enumerate()
            .map(|(index, turn)| Segment {
                sequence: index + 1,
                start_ms: turn.start_ms,
                end_ms: turn.end_ms,
                speaker: turn.speaker.as_ref().map(|speaker| Speaker {
                    id: &speaker.id,
                    display_name: speaker.display_name.as_deref(),
                }),
                text: &turn.text,
            })
            .collect(),
    })
    .into_response())
}
