# Callperch

Callperch is a self-hosted tool in development for scheduling visible guest
captures of supported Google Meet and Microsoft Teams calls and retrieving timed
transcripts through a private API.

The workspace contains the `capture-core` domain library and the Callperch
service runtime. The runtime binds the private API and coordinates captures
through an injected supervisor. The executable scaffold awaits the browser
and transcription supervisor.

## Private API configuration

| Setting | Default or requirement |
| --- | --- |
| `CALLPERCH_API_TOKEN` | Required. Bearer token with at least 32 non-padding characters and at most 512 bytes. |
| `CALLPERCH_JOURNAL_KEY` | Required. Stable, randomly generated 32-byte key encoded as 64 hex digits. |
| `CALLPERCH_DB_PATH` | Required. Filesystem path to the durable SQLite journal file. |
| `CALLPERCH_BIND` | `127.0.0.1:8080`. Use a numeric IP address and port. |
| `CALLPERCH_PENDING_CAPACITY` | 32 pending jobs. |
| `CALLPERCH_CAPACITY_RETRY_AFTER_SECONDS` | 15 seconds. |
| `CALLPERCH_DEFAULT_ADMISSION_MS` | 300000 (5 minutes). |
| `CALLPERCH_MAX_ADMISSION_MS` | 600000 (10 minutes). |
| `CALLPERCH_FUTURE_HORIZON_MS` | 604800000 (7 days). |
| `CALLPERCH_MAX_MEETING_MS` | 2700000 (45 minutes). |
| `CALLPERCH_FINALIZATION_MS` | 120000 (2 minutes). |
| `CALLPERCH_TEARDOWN_MS` | 30000 (30 seconds). |
| `CALLPERCH_STARTUP_CLEANUP_MS` | 30000 (30 seconds) to confirm cleanup of a previous run. |
| `CALLPERCH_LAUNCH_MS` | 30000 (30 seconds) for browser startup, within the admission window. |
| `CALLPERCH_AUDIO_READINESS_MS` | 15000 (15 seconds) to observe audio readiness after admission. |
| `CALLPERCH_SHUTDOWN_MS` | 10000 (10 seconds) for fenced cleanup and HTTP drain. The runtime allows up to three additional seconds for in-flight I/O. |

## Developer checks

Install rustup, Bash, Python 3, and Node.js 26.10.0. The guest DOM fixture
runs offline using Node.js. Rustup selects Rust 1.100.1 with rustfmt and Clippy
from `rust-toolchain.toml`. From the repository root, run:

```sh
./scripts/check
```

The script checks the locked dependency graph for `capture-core`, formatting,
Clippy across workspace targets with warnings treated as errors, tests, and a
locked release build. GitHub Actions runs the same script and checks
`Cargo.lock` separately with cargo-audit 0.23.0 and fresh RustSec advisory data.
