//! Validated settings for the private API and its durable journal.

use std::{
    env,
    ffi::{OsStr, OsString},
    fmt,
    net::{Ipv4Addr, SocketAddr},
    num::{NonZeroU32, NonZeroU64},
    path::PathBuf,
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use axum::Router;
use capture_core::schedule::{SchedulePolicy, UtcMillis};

use crate::{
    http::{Bearer, Readiness, RouterError, SchedulingPolicy, router_with_bearer},
    journal::{Journal, JournalError},
    meeting_link::{MeetingLinkCodec, hex_digit},
    runner::Limits,
    transcription::{MAX_SCHEDULE_MS, MODEL},
};

const API_TOKEN: &str = "CALLPERCH_API_TOKEN";
const JOURNAL_KEY: &str = "CALLPERCH_JOURNAL_KEY";
const DB_PATH: &str = "CALLPERCH_DB_PATH";
const BIND: &str = "CALLPERCH_BIND";
const STT_MODEL: &str = "CALLPERCH_STT_MODEL";
const PENDING_CAPACITY: &str = "CALLPERCH_PENDING_CAPACITY";
const CAPACITY_RETRY_AFTER_SECONDS: &str = "CALLPERCH_CAPACITY_RETRY_AFTER_SECONDS";
const DEFAULT_ADMISSION_MS: &str = "CALLPERCH_DEFAULT_ADMISSION_MS";
const MAX_ADMISSION_MS: &str = "CALLPERCH_MAX_ADMISSION_MS";
const FUTURE_HORIZON_MS: &str = "CALLPERCH_FUTURE_HORIZON_MS";
const MAX_MEETING_MS: &str = "CALLPERCH_MAX_MEETING_MS";
const FINALIZATION_MS: &str = "CALLPERCH_FINALIZATION_MS";
const TEARDOWN_MS: &str = "CALLPERCH_TEARDOWN_MS";

const STARTUP_CLEANUP_MS: &str = "CALLPERCH_STARTUP_CLEANUP_MS";
const LAUNCH_MS: &str = "CALLPERCH_LAUNCH_MS";
const AUDIO_READINESS_MS: &str = "CALLPERCH_AUDIO_READINESS_MS";
const SHUTDOWN_MS: &str = "CALLPERCH_SHUTDOWN_MS";

const DEFAULT_PENDING_CAPACITY: NonZeroU32 = NonZeroU32::new(32).unwrap();
const DEFAULT_CAPACITY_RETRY_AFTER: NonZeroU32 = NonZeroU32::new(15).unwrap();

pub struct Config {
    bind: SocketAddr,
    db_path: PathBuf,
    scheduling: SchedulingPolicy,
    bearer: Bearer,
    codec: Arc<MeetingLinkCodec>,
    limits: Limits,
    shutdown: Duration,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("bind", &self.bind)
            .field("scheduling", &self.scheduling)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigError {
    Missing(&'static str),
    Invalid(&'static str),
    InvalidSchedulePolicy,
    SecretSetupFailed(&'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(name) => write!(f, "missing required setting {name}"),
            Self::Invalid(name) => write!(f, "invalid setting {name}"),
            Self::InvalidSchedulePolicy => f.write_str("invalid Callperch schedule policy"),
            Self::SecretSetupFailed(name) => write!(f, "could not initialize {name}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Read only the service's named settings from the process environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_getter(|name| env::var_os(name))
    }

    /// Read settings through an injected getter. A missing optional value uses its default.
    pub fn from_getter(get: impl Fn(&str) -> Option<OsString>) -> Result<Self, ConfigError> {
        let required = |name| get(name).ok_or(ConfigError::Missing(name));

        if get(STT_MODEL).is_some_and(|model| model != MODEL) {
            return Err(ConfigError::Invalid(STT_MODEL));
        }

        let token = required(API_TOKEN)?;
        let bearer = Bearer::new(token.to_str().ok_or(ConfigError::Invalid(API_TOKEN))?).map_err(
            |error| match error {
                RouterError::InvalidCredential => ConfigError::Invalid(API_TOKEN),
                _ => ConfigError::SecretSetupFailed(API_TOKEN),
            },
        )?;
        let key =
            decode_journal_key(&required(JOURNAL_KEY)?).ok_or(ConfigError::Invalid(JOURNAL_KEY))?;
        let codec =
            MeetingLinkCodec::new(&key).map_err(|_| ConfigError::SecretSetupFailed(JOURNAL_KEY))?;

        let db_path = required(DB_PATH)?;
        // Keep both service connections on the same durable file. SQLite URIs
        // can opt into a private in-memory database for each connection.
        if db_path.is_empty()
            || db_path == ":memory:"
            || db_path.as_encoded_bytes().starts_with(b"file:")
            || db_path.as_encoded_bytes().contains(&0)
        {
            return Err(ConfigError::Invalid(DB_PATH));
        }

        let bind = setting(&get, BIND, SocketAddr::from((Ipv4Addr::LOCALHOST, 8080)))?;
        let defaults = SchedulePolicy::default();
        let max_meeting_ms = setting(&get, MAX_MEETING_MS, defaults.max_meeting_ms)?;
        if max_meeting_ms > MAX_SCHEDULE_MS {
            return Err(ConfigError::Invalid(MAX_MEETING_MS));
        }
        let schedule = SchedulePolicy {
            default_admission_ms: setting(
                &get,
                DEFAULT_ADMISSION_MS,
                defaults.default_admission_ms,
            )?,
            max_admission_ms: setting(&get, MAX_ADMISSION_MS, defaults.max_admission_ms)?,
            future_horizon_ms: setting(&get, FUTURE_HORIZON_MS, defaults.future_horizon_ms)?,
            max_meeting_ms,
            finalization_ms: setting(&get, FINALIZATION_MS, defaults.finalization_ms)?,
            teardown_ms: setting(&get, TEARDOWN_MS, defaults.teardown_ms)?,
        };
        schedule
            .validate()
            .map_err(|_| ConfigError::InvalidSchedulePolicy)?;
        let scheduling = SchedulingPolicy {
            schedule,
            pending_capacity: setting(&get, PENDING_CAPACITY, DEFAULT_PENDING_CAPACITY)?,
            capacity_retry_after: setting(
                &get,
                CAPACITY_RETRY_AFTER_SECONDS,
                DEFAULT_CAPACITY_RETRY_AFTER,
            )?,
        };
        Ok(Self {
            bind,
            db_path: db_path.into(),
            scheduling,
            bearer,
            codec: Arc::new(codec),
            limits: Limits {
                startup_cleanup_ms: runtime_limit(&get, STARTUP_CLEANUP_MS, 30_000)?,
                launch_ms: runtime_limit(&get, LAUNCH_MS, 30_000)?,
                audio_readiness_ms: runtime_limit(&get, AUDIO_READINESS_MS, 15_000)?,
            },
            shutdown: Duration::from_millis(runtime_limit(&get, SHUTDOWN_MS, 10_000)?.get()),
        })
    }

    pub fn bind_addr(&self) -> SocketAddr {
        self.bind
    }

    pub fn scheduling_policy(&self) -> SchedulingPolicy {
        self.scheduling
    }

    /// Open and migrate the journal before the runtime performs recovery.
    pub fn open_journal(&self) -> Result<Journal, JournalError> {
        Journal::open(&self.db_path)
    }

    pub(crate) fn runtime_settings(&self) -> (Arc<MeetingLinkCodec>, Limits, Duration) {
        (self.codec.clone(), self.limits, self.shutdown)
    }

    /// Build the private API using the journal and caller-controlled readiness.
    pub fn into_router(
        self,
        journal: Journal,
        clock: fn() -> UtcMillis,
        readiness: Readiness,
    ) -> Router {
        router_with_bearer(
            journal,
            self.codec,
            self.bearer,
            self.scheduling,
            clock,
            readiness,
        )
    }
}

fn runtime_limit(
    get: &impl Fn(&str) -> Option<OsString>,
    name: &'static str,
    default: u64,
) -> Result<NonZeroU64, ConfigError> {
    let value = setting(get, name, NonZeroU64::new(default).unwrap())?;
    if value.get() > 120_000 {
        return Err(ConfigError::Invalid(name));
    }
    Ok(value)
}

fn setting<T: FromStr>(
    get: &impl Fn(&str) -> Option<OsString>,
    name: &'static str,
    default: T,
) -> Result<T, ConfigError> {
    match get(name) {
        None => Ok(default),
        Some(value) => value
            .to_str()
            .and_then(|value| value.parse().ok())
            .ok_or(ConfigError::Invalid(name)),
    }
}

fn decode_journal_key(value: &OsStr) -> Option<[u8; 32]> {
    let mut key = [0; 32];
    let bytes = value.as_encoded_bytes();
    if bytes.len() != 2 * key.len() {
        return None;
    }
    let (pairs, _) = bytes.as_chunks::<2>();
    for (byte, &[high, low]) in key.iter_mut().zip(pairs) {
        *byte = hex_digit(high)? * 16 + hex_digit(low)?;
    }
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "synthetic-caller-token-for-fixtures-only==";
    const KEY: &str = "0102030405060708090a0B0c0D0e0F101112131415161718191a1B1c1D1e1F20";

    fn fixture(overrides: &[(&str, Option<&str>)]) -> Result<Config, ConfigError> {
        Config::from_getter(|name| {
            if let Some((_, value)) = overrides.iter().find(|(key, _)| *key == name) {
                return value.map(OsString::from);
            }
            match name {
                API_TOKEN => Some(TOKEN.into()),
                JOURNAL_KEY => Some(KEY.into()),
                DB_PATH => Some("data/journal.sqlite".into()),
                BIND
                | STT_MODEL
                | PENDING_CAPACITY
                | CAPACITY_RETRY_AFTER_SECONDS
                | DEFAULT_ADMISSION_MS
                | MAX_ADMISSION_MS
                | FUTURE_HORIZON_MS
                | MAX_MEETING_MS
                | FINALIZATION_MS
                | TEARDOWN_MS
                | STARTUP_CLEANUP_MS
                | LAUNCH_MS
                | AUDIO_READINESS_MS
                | SHUTDOWN_MS => None,
                _ => panic!("unexpected setting lookup: {name}"),
            }
        })
    }

    #[test]
    fn defaults_use_core_schedule_policy_and_decode_binary_key() {
        let config = fixture(&[]).unwrap();
        assert_eq!(config.bind_addr(), "127.0.0.1:8080".parse().unwrap());
        assert_eq!(
            config.scheduling_policy().schedule,
            SchedulePolicy::default()
        );
        assert_eq!(config.scheduling_policy().pending_capacity.get(), 32);
        assert_eq!(config.scheduling_policy().capacity_retry_after.get(), 15);
        assert_eq!(
            decode_journal_key(OsStr::new(KEY)),
            Some(std::array::from_fn(|i| i as u8 + 1))
        );
        for secret in [TOKEN, KEY] {
            assert!(!format!("{config:?}").contains(secret));
        }
    }

    #[test]
    fn configured_transcription_model_must_match_the_supported_adapter() {
        assert!(fixture(&[(STT_MODEL, Some(MODEL))]).is_ok());
        for model in ["", "other-model", "gpt-live-transcribe "] {
            assert_eq!(
                fixture(&[(STT_MODEL, Some(model))]).unwrap_err(),
                ConfigError::Invalid(STT_MODEL)
            );
        }
    }

    #[test]
    fn maximum_meeting_fits_within_the_realtime_session() {
        let allowed = MAX_SCHEDULE_MS.to_string();
        let too_long = (MAX_SCHEDULE_MS + 1).to_string();
        assert!(fixture(&[(MAX_MEETING_MS, Some(&allowed))]).is_ok());
        assert_eq!(
            fixture(&[(MAX_MEETING_MS, Some(&too_long))]).unwrap_err(),
            ConfigError::Invalid(MAX_MEETING_MS)
        );
    }

    #[test]
    fn explicit_settings_override_defaults() {
        let config = fixture(&[
            (BIND, Some("[::1]:9090")),
            (PENDING_CAPACITY, Some("8")),
            (CAPACITY_RETRY_AFTER_SECONDS, Some("9")),
            (DEFAULT_ADMISSION_MS, Some("10")),
            (MAX_ADMISSION_MS, Some("20")),
            (FUTURE_HORIZON_MS, Some("30")),
            (MAX_MEETING_MS, Some("40")),
            (FINALIZATION_MS, Some("50")),
            (TEARDOWN_MS, Some("60")),
        ])
        .unwrap();
        assert_eq!(config.bind_addr(), "[::1]:9090".parse().unwrap());
        assert_eq!(
            config.scheduling_policy(),
            SchedulingPolicy {
                schedule: SchedulePolicy {
                    default_admission_ms: 10,
                    max_admission_ms: 20,
                    future_horizon_ms: 30,
                    max_meeting_ms: 40,
                    finalization_ms: 50,
                    teardown_ms: 60,
                },
                pending_capacity: NonZeroU32::new(8).unwrap(),
                capacity_retry_after: NonZeroU32::new(9).unwrap(),
            }
        );
    }

    #[test]
    fn missing_and_invalid_settings_report_only_setting_names() {
        for name in [API_TOKEN, JOURNAL_KEY, DB_PATH] {
            assert_eq!(
                fixture(&[(name, None)]).unwrap_err(),
                ConfigError::Missing(name)
            );
        }
        let invalid_key = "x".repeat(64);
        let long_key = format!("{KEY}00");
        let long_token = "A".repeat(513);
        for (name, value) in [
            (API_TOKEN, "synthetic-invalid-token"),
            (API_TOKEN, "synthetic caller-token-for-fixtures-only"),
            (API_TOKEN, &long_token),
            (JOURNAL_KEY, &KEY[..62]),
            (JOURNAL_KEY, &long_key),
            (JOURNAL_KEY, &invalid_key),
            (DB_PATH, ""),
            (DB_PATH, ":memory:"),
            (DB_PATH, "file:journal?mode=memory"),
            (DB_PATH, "journal\0.sqlite"),
            (BIND, "localhost:8080"),
            (PENDING_CAPACITY, "0"),
            (LAUNCH_MS, "0"),
            (SHUTDOWN_MS, "120001"),
            (PENDING_CAPACITY, "4294967296"),
            (CAPACITY_RETRY_AFTER_SECONDS, "0"),
            (FINALIZATION_MS, "9223372036854775808"),
        ] {
            let error = fixture(&[(name, Some(value))]).unwrap_err();
            assert_eq!(error, ConfigError::Invalid(name));
            assert_eq!(error.to_string(), format!("invalid setting {name}"));
        }
        for (name, value) in [
            (MAX_ADMISSION_MS, "299999"),
            (FUTURE_HORIZON_MS, "-1"),
            (MAX_MEETING_MS, "1"),
            (TEARDOWN_MS, "0"),
        ] {
            assert_eq!(
                fixture(&[(name, Some(value))]).unwrap_err(),
                ConfigError::InvalidSchedulePolicy
            );
        }
    }
}
