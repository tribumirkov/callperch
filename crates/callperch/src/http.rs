//! Private capture API. The service owner supplies a recovered journal and
//! controls readiness independently of slot occupancy.

use std::{
    io,
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Request, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use capture_core::schedule::{ScheduleError, SchedulePolicy, ScheduleRequest, UtcMillis};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use tokio::{sync::Mutex, task::spawn_blocking};
use uuid::Uuid;

use crate::{
    journal::{BookOutcome, Booking, CaptureId, DeleteOutcome, Entry, Journal, JournalError},
    meeting_link::{MeetingLink, MeetingLinkCodec},
};

mod metadata;
mod transcript;

const MAX_BODY_BYTES: usize = 32 * 1024;
const MIN_BEARER_BYTES: usize = 32;
const MAX_BEARER_BYTES: usize = 512;

const NOT_READY: u8 = 0;
const READY: u8 = 1;
const STOPPED: u8 = 2;

#[derive(Clone, Default)]
pub struct Readiness(Arc<AtomicU8>);

impl Readiness {
    /// Set after successful recovery and validation, and clear before shutdown
    /// or when the runner can no longer accept work.
    pub fn set_ready(&self, ready: bool) {
        let _ = self
            .0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state != STOPPED).then_some(if ready { READY } else { NOT_READY })
            });
    }

    pub(crate) fn stop(&self) {
        self.0.store(STOPPED, Ordering::Release);
    }

    fn is_ready(&self) -> bool {
        self.0.load(Ordering::Acquire) == READY
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SchedulingPolicy {
    pub schedule: SchedulePolicy,
    pub pending_capacity: NonZeroU32,
    /// Queue-full retry guidance in seconds.
    pub capacity_retry_after: NonZeroU32,
}

#[derive(Debug, Eq, PartialEq)]
pub enum RouterError {
    InvalidCredential,
    InvalidSchedulePolicy,
    CredentialSetupFailed,
}

#[derive(Clone)]
struct Api(Arc<ApiState>);

struct ApiState {
    journal: Arc<Mutex<Journal>>,
    codec: Arc<MeetingLinkCodec>,
    auth: Bearer,
    policy: SchedulingPolicy,
    clock: fn() -> UtcMillis,
    readiness: Readiness,
}

pub fn router(
    journal: Journal,
    codec: MeetingLinkCodec,
    bearer_credential: &str,
    policy: SchedulingPolicy,
    clock: fn() -> UtcMillis,
    readiness: Readiness,
) -> Result<Router, RouterError> {
    policy
        .schedule
        .validate()
        .map_err(|_| RouterError::InvalidSchedulePolicy)?;
    Ok(router_with_bearer(
        journal,
        Arc::new(codec),
        Bearer::new(bearer_credential)?,
        policy,
        clock,
        readiness,
    ))
}

pub(crate) fn router_with_bearer(
    journal: Journal,
    codec: Arc<MeetingLinkCodec>,
    auth: Bearer,
    policy: SchedulingPolicy,
    clock: fn() -> UtcMillis,
    readiness: Readiness,
) -> Router {
    let api = Api(Arc::new(ApiState {
        journal: Arc::new(Mutex::new(journal)),
        codec,
        auth,
        policy,
        clock,
        readiness,
    }));

    let captures = Router::new()
        .route(
            "/v1/captures/{capture_id}",
            put(schedule).get(status).delete(cancel),
        )
        .route_layer(middleware::from_fn_with_state(api.clone(), authorize))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES));
    let private_reads = Router::new()
        .route("/v1/metrics", get(metrics))
        .route(
            "/v1/captures/{capture_id}/transcript",
            get(transcript::download),
        )
        .route_layer(middleware::from_fn_with_state(api.clone(), authorize))
        .route_layer(middleware::from_fn(no_store));
    captures
        .merge(private_reads)
        .route("/healthz", get(|| async { probe(StatusCode::OK, "ok") }))
        .route("/readyz", get(ready))
        .with_state(api)
}

/// Serve the private API on a caller-owned listener until shutdown is signalled.
pub async fn serve<L: axum::serve::Listener>(
    listener: L,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()>
where
    L::Addr: std::fmt::Debug,
{
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
}

pub(crate) struct Bearer {
    key: hmac::Key,
    tag: hmac::Tag,
}

impl Bearer {
    pub(crate) fn new(credential: &str) -> Result<Self, RouterError> {
        let value = credential.trim_end_matches('=');
        if value.len() < MIN_BEARER_BYTES
            || credential.len() > MAX_BEARER_BYTES
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/".contains(&byte))
        {
            return Err(RouterError::InvalidCredential);
        }
        let mut secret = [0; 32];
        SystemRandom::new()
            .fill(&mut secret)
            .map_err(|_| RouterError::CredentialSetupFailed)?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, &secret);
        let tag = hmac::sign(&key, credential.as_bytes());
        Ok(Self { key, tag })
    }

    fn permits(&self, headers: &HeaderMap) -> bool {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let Some((scheme, token)) = values
            .next()
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
        else {
            return false;
        };
        let token = token.trim_start_matches(' ');
        values.next().is_none()
            && scheme.eq_ignore_ascii_case("bearer")
            && (MIN_BEARER_BYTES..=MAX_BEARER_BYTES).contains(&token.len())
            && hmac::verify(&self.key, token.as_bytes(), self.tag.as_ref()).is_ok()
    }
}

async fn authorize(State(api): State<Api>, request: Request, next: Next) -> Response {
    if !api.0.auth.permits(request.headers()) {
        return (
            [(header::WWW_AUTHENTICATE, "Bearer")],
            ApiError(StatusCode::UNAUTHORIZED, "unauthorized"),
        )
            .into_response();
    }
    next.run(request).await
}

impl Api {
    async fn journal<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Journal, fn() -> UtcMillis) -> Result<T, JournalError>
        + Send
        + 'static,
    ) -> Result<T, ApiError> {
        let mut journal = self.0.journal.clone().lock_owned().await;
        let clock = self.0.clock;
        spawn_blocking(move || operation(&mut journal, clock))
            .await
            .map_err(|_| UNAVAILABLE)?
            .map_err(|_| UNAVAILABLE)
    }
}

async fn no_store(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn metrics(State(api): State<Api>) -> Result<impl IntoResponse, ApiError> {
    let counters = api
        .journal(|journal, _| journal.operational_counters())
        .await?;
    Ok(Json(OperationalMetrics { counters }))
}

#[derive(Serialize)]
struct OperationalMetrics {
    counters: std::collections::BTreeMap<String, i64>,
}

async fn ready(State(api): State<Api>) -> Response {
    if api.0.readiness.is_ready()
        && api
            .journal(|journal, _| journal.check_writable())
            .await
            .is_ok()
        && api.0.readiness.is_ready()
    {
        probe(StatusCode::OK, "ready")
    } else {
        probe(StatusCode::SERVICE_UNAVAILABLE, "not_ready")
    }
}

#[derive(Serialize)]
struct Probe {
    status: &'static str,
}

fn probe(code: StatusCode, status: &'static str) -> Response {
    (code, Json(Probe { status })).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleInput {
    meeting_url: String,
    join_at: String,
    join_by: Option<String>,
    stop_at: String,
}

type CapturePath = Result<Path<String>, PathRejection>;

fn capture_id(path: CapturePath) -> Result<CaptureId, ApiError> {
    path.ok()
        .and_then(|Path(id)| Uuid::try_parse(&id).ok())
        .filter(|id| {
            id.get_version() == Some(uuid::Version::Random)
                && id.get_variant() == uuid::Variant::RFC4122
        })
        .map(|id| CaptureId(*id.as_bytes()))
        .ok_or(ApiError(StatusCode::BAD_REQUEST, "invalid_capture_id"))
}

fn utc(value: &str) -> Result<UtcMillis, ApiError> {
    let invalid = ApiError(StatusCode::BAD_REQUEST, "invalid_timestamp");
    let parsed = OffsetDateTime::parse(value, &Rfc3339).map_err(|_| invalid)?;
    // The parser supports nanoseconds and can discard subsequent digits.
    if value.as_bytes().get(19) == Some(&b'.')
        && value.as_bytes()[20..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .skip(3)
            .any(|&byte| byte != b'0')
    {
        return Err(invalid);
    }
    let normalized = parsed.checked_to_offset(UtcOffset::UTC).ok_or(invalid)?;
    if normalized.nanosecond() % 1_000_000 != 0 || !(0..=9999).contains(&normalized.year()) {
        return Err(invalid);
    }
    let millis =
        i64::try_from(normalized.unix_timestamp_nanos() / 1_000_000).map_err(|_| invalid)?;
    Ok(UtcMillis(millis))
}

async fn schedule(
    State(api): State<Api>,
    path: CapturePath,
    input: Result<Json<ScheduleInput>, JsonRejection>,
) -> Result<Response, ApiError> {
    let id = capture_id(path)?;
    let Json(input) = input.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large")
        } else {
            ApiError(StatusCode::BAD_REQUEST, "invalid_request")
        }
    })?;
    let schedule = ScheduleRequest {
        join_at: utc(&input.join_at)?,
        join_by: input.join_by.as_deref().map(utc).transpose()?,
        stop_at: utc(&input.stop_at)?,
    };
    let link: MeetingLink = input
        .meeting_url
        .parse()
        .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "unsupported_meeting_url"))?;

    let sealed = api.0.codec.seal(id, &link).map_err(|_| UNAVAILABLE)?;
    let meeting_digest = api.0.codec.digest(id, &link);
    let provider = link.provider();
    let policy = api.0.policy.schedule;
    let capacity = api.0.policy.pending_capacity.get();
    let outcome = api
        .journal(move |journal, clock| {
            journal.book(
                Booking {
                    id,
                    provider,
                    schedule,
                    meeting_digest,
                    sealed_link: sealed.as_bytes(),
                },
                clock,
                policy,
                capacity,
            )
        })
        .await?;

    match outcome {
        BookOutcome::Accepted(value) => metadata::response(StatusCode::ACCEPTED, value),
        BookOutcome::Existing(value) => metadata::response(StatusCode::OK, value),
        BookOutcome::InvalidSchedule(error) => Err(schedule_error(error)),
        BookOutcome::CaptureConflict => Err(ApiError(StatusCode::CONFLICT, "capture_conflict")),
        BookOutcome::CaptureRevoked => Err(ApiError(StatusCode::CONFLICT, "capture_revoked")),
        BookOutcome::ScheduleConflict => Err(ApiError(StatusCode::CONFLICT, "schedule_conflict")),
        BookOutcome::CapacityExhausted => Ok(capacity_exhausted(&api)),
    }
}

fn capacity_exhausted(api: &Api) -> Response {
    (
        [(
            header::RETRY_AFTER,
            api.0.policy.capacity_retry_after.to_string(),
        )],
        ApiError(StatusCode::TOO_MANY_REQUESTS, "capacity_exhausted"),
    )
        .into_response()
}

async fn status(State(api): State<Api>, path: CapturePath) -> Result<Response, ApiError> {
    let id = capture_id(path)?;
    match api
        .journal(move |journal, clock| journal.status_at(id, clock))
        .await?
    {
        Some(Entry::Accepted(value)) => metadata::response(StatusCode::OK, value),
        Some(Entry::Revoked) => Ok(metadata::revoked(id)),
        None => Err(ApiError(StatusCode::NOT_FOUND, "capture_not_found")),
    }
}

async fn cancel(State(api): State<Api>, path: CapturePath) -> Result<Response, ApiError> {
    let id = capture_id(path)?;
    let policy = api.0.policy.schedule;
    let outcome = api
        .journal(move |journal, clock| journal.delete(id, clock, policy))
        .await?;
    Ok(match outcome {
        DeleteOutcome::Active(_) => StatusCode::ACCEPTED.into_response(),
        DeleteOutcome::CapacityExhausted => capacity_exhausted(&api),
        DeleteOutcome::Cancelled | DeleteOutcome::Revoked | DeleteOutcome::AlreadyTerminal => {
            StatusCode::NO_CONTENT.into_response()
        }
    })
}

#[derive(Clone, Copy)]
struct ApiError(StatusCode, &'static str);

const UNAVAILABLE: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable");

#[derive(Serialize)]
struct ErrorBody {
    reason: &'static str,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(ErrorBody { reason: self.1 })).into_response()
    }
}

fn schedule_error(error: ScheduleError) -> ApiError {
    let reason = match error {
        ScheduleError::InvalidPolicy => return UNAVAILABLE,
        ScheduleError::InvalidOrder => "invalid_schedule_order",
        ScheduleError::TimestampOverflow => "invalid_timestamp",
        ScheduleError::AdmissionWindowTooLong => "admission_window_too_long",
        ScheduleError::MeetingTooLong => "meeting_too_long",
        ScheduleError::BeyondHorizon => "beyond_scheduling_horizon",
        ScheduleError::AdmissionExpired => "admission_window_missed",
    };
    ApiError(StatusCode::BAD_REQUEST, reason)
}
