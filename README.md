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

## Private browser control protocol

The service and Chromium sidecar share a version 1 codec for a Unix-domain
stream. In production, expose it only through a deployment-mounted socket in
a directory accessible to the service and sidecar identities. Filesystem
permissions define the trust boundary. The protocol carries the validated join
URL, run controls, guest observations, and incoming audio. The sidecar needs
no database mount, OpenAI key, or service bearer token.

Each frame is a version byte, a four-byte unsigned big-endian JSON length, and
a UTF-8 JSON body capped at 8 KiB. Every message carries the exact capture ID
(16 bytes encoded as a JSON array) and positive, journal-range run ID. Launch
budgets are remaining milliseconds for browser startup, admission, and hard
stop, in that order. Cancel or reap carries a cleanup budget. Budgets are
1 ms through 24 hours, with local elapsed deadlines rounded down to whole
milliseconds when converted. The receiver anchors them to its local monotonic
clock on receipt. The service retains its own deadlines and bounds the
request and reply I/O separately.

Each connection carries one request. A launch acknowledgement is
`requested` or `rejected`. A requested launch can stream guest observations,
speaker observations, and mono 24 kHz PCM16LE. Audio frames carry a start
sample, sample count, and base64 PCM bytes for up to 2,400 samples (100 ms).
Explicit audio loss uses a nonempty half-open range on the same sample clock.
Speaker observations mark when the adapter saw a signal and carry an optional
participant identity with a possibly hidden name. They do not establish
speech boundaries. Participant IDs and visible names each have a 256-byte cap.
The receiving runner and audio pipeline own lifecycle order, timeline
continuity, and attribution.

Cancel or reap uses a separate connection so cleanup can proceed while a
launch stream is open or after it disconnects. The sidecar supervisor must
deduplicate launch by the exact key across connections, preserve the original
deadlines on replay, and fence the exact key against future launch when
handling cancel or reap. A retry can report `pending` until cleanup finishes.
Only an exact-key `reaped` reply confirms both the fence and process-tree
cleanup. A lost, malformed, mismatched, or otherwise uncertain reply leaves
cleanup unconfirmed and the service slot held.

The codec and socket-pair tests cover transport and correlation. Socket
mounting, supervisor state and process control, provider adapters, and runtime
wiring belong to the integration that uses this protocol.
