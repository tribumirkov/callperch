# Callperch

Callperch is a self-hosted tool in development for scheduling visible guest
captures of supported Google Meet and Microsoft Teams calls and retrieving timed
transcripts through a private API.

## Build and run

From a fresh clone, install Rust through rustup and build the executable with
`cargo build --workspace --locked --release`. Run
`target/release/callperch --help` for the available roles.

Run the service and browser sidecar as separate processes. The service runs on
Unix. The sidecar must run as non-root PID 1 inside its own Linux PID and network
namespaces, with a sandbox-capable Chromium installation and a writable,
disposable profile root. Provision a deployment-owned control directory with
mode `0700` and mount it into both roles. Use the same non-root numeric UID in
both roles so the service can connect to the mode `0600` socket. Keep the
directory and its ancestors under trusted deployment control, with the
sidecar as the sole writer of the socket entry. Keep the service environment
and SQLite volume out of the sidecar namespace.

Inside the prepared browser namespace, start the sidecar as PID 1. Adapt the
executable and directory paths to the files mounted there.

```sh
exec env -i \
  CALLPERCH_BROWSER_SOCKET=/run/callperch-browser/control.sock \
  CALLPERCH_CHROMIUM_EXECUTABLE=/usr/bin/chromium \
  CALLPERCH_BROWSER_PROFILE_ROOT=/run/callperch-profiles \
  /usr/local/bin/callperch browser-sidecar
```

The sidecar refuses any pre-existing entry at the socket path. After an
unclean exit, retire the old browser namespace and provision a fresh control
directory for both roles. Start the sidecar before the service.

In the service environment, provision the three credentials from your secret
store. For a fresh journal, generate separate values for the API token and
journal key with `openssl rand -hex 32`. Keep the journal key stable across
restarts. Use a writable durable directory for the journal.

```sh
export CALLPERCH_BROWSER_SOCKET=/run/callperch-browser/control.sock
export CALLPERCH_DB_PATH=/var/lib/callperch/journal.sqlite
# Supply CALLPERCH_API_TOKEN, CALLPERCH_JOURNAL_KEY, and OPENAI_API_KEY here.
target/release/callperch serve &
service_pid=$!
curl --fail-with-body --silent --show-error http://127.0.0.1:8080/readyz
```

Omitting `serve` starts the same service. Wait for HTTP 200 readiness after
journal recovery before scheduling work. The service uses the OpenAI Realtime
`gpt-live-transcribe` adapter and sends incoming meeting audio to OpenAI
during a capture.

Every accepted schedule records the model and transcription configuration
revision. Drain or cancel queued captures before replacing an incompatible
revision. A due capture whose revision is unavailable fails with
`transcription_configuration_unavailable` before Chromium launches. Retrying
the same accepted request returns that capture's status.

## Private API configuration

| Setting | Default or requirement |
| --- | --- |
| `CALLPERCH_API_TOKEN` | Required. Bearer token with at least 32 non-padding characters and at most 512 bytes. |
| `CALLPERCH_JOURNAL_KEY` | Required. Stable, randomly generated 32-byte key encoded as 64 hex digits. |
| `CALLPERCH_BROWSER_SOCKET` | Required. Absolute pathname of the private Unix socket, within the OS pathname limit. |
| `OPENAI_API_KEY` | Required. OpenAI API credential for Realtime transcription, up to 4096 printable non-space ASCII bytes. |
| `CALLPERCH_STT_MODEL` | `gpt-live-transcribe`. This is the supported V1 value. |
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

## Browser sidecar configuration

Supply only the following Callperch settings to the separate browser process.
All optional limits are whole milliseconds in the range 1 to 60000. The
cleanup budget must cover TERM grace, KILL verification, and 50 ms for polling.

| Setting | Default or requirement |
| --- | --- |
| `CALLPERCH_BROWSER_SOCKET` | Required. Absolute path in the private control directory. |
| `CALLPERCH_CHROMIUM_EXECUTABLE` | Required. Absolute path to the Chromium executable. |
| `CALLPERCH_BROWSER_PROFILE_ROOT` | Required. Absolute path to the existing disposable profile directory. |
| `CALLPERCH_BROWSER_STARTUP_MS` | 30000 for Chromium startup. |
| `CALLPERCH_BROWSER_TERM_GRACE_MS` | 2000 before escalating from TERM to KILL. |
| `CALLPERCH_BROWSER_KILL_MS` | 3000 to verify cleanup after KILL. |
| `CALLPERCH_BROWSER_HANDSHAKE_MS` | 2000 to read a control request. |
| `CALLPERCH_BROWSER_RESPONSE_MS` | 2000 to write a control response. |
| `CALLPERCH_BROWSER_CLEANUP_MS` | 8000 for browser teardown. |
| `CALLPERCH_BROWSER_AUDIO_READINESS_MS` | 15000 to observe incoming audio readiness after admission. |

## Schedule and retrieve a capture

Arrange participant notice and use a supported meeting you are authorized to
capture. Save a request in `capture.json` with a `meeting_url` and future UTC
timestamps `join_at` and `stop_at`. An optional `join_by` sets the admission
deadline between those timestamps. Keep the body and capture ID for retries.

For example, replace the meeting code and timestamps before submitting:

```json
{
  "meeting_url": "https://meet.google.com/abc-defg-hij",
  "join_at": "2030-01-01T10:00:00Z",
  "stop_at": "2030-01-01T10:30:00Z"
}
```

```sh
base_url=http://127.0.0.1:8080
capture_id="$(uuidgen | tr '[:upper:]' '[:lower:]')"
capture_url="$base_url/v1/captures/$capture_id"

curl --fail-with-body --silent --show-error --request PUT \
  --header "Authorization: Bearer $CALLPERCH_API_TOKEN" \
  --header 'Content-Type: application/json' --data-binary @capture.json "$capture_url"

curl --fail-with-body --silent --show-error \
  --header "Authorization: Bearer $CALLPERCH_API_TOKEN" "$capture_url"

curl --fail-with-body --silent --show-error \
  --header "Authorization: Bearer $CALLPERCH_API_TOKEN" \
  --output transcript.json "$capture_url/transcript"
```

A new schedule returns HTTP 202. An equivalent retry returns HTTP 200. Poll
the status request until `result_status` is `available` or the capture ends
without a result. A `partial` capture can have usable text with coverage gaps.
A `failed` capture reports a reason. Download an available transcript within
24 hours of finalization, or before erasing it. Send an authenticated
`DELETE` to the capture URL to cancel a capture or erase its transcript.

```sh
curl --fail-with-body --silent --show-error --request DELETE \
  --header "Authorization: Bearer $CALLPERCH_API_TOKEN" "$capture_url"
```

An active cancellation returns HTTP 202 and can be polled until cleanup
finishes. A queued cancellation or finalized erasure returns HTTP 204.

## Stop the processes

To stop, send SIGTERM to the service (`kill -TERM "$service_pid"` and
`wait "$service_pid"` in the shell above). Then send SIGTERM to the browser
sidecar through the namespace supervisor and wait for it to exit. Both roles
also accept SIGINT. The service fences active work and drains HTTP within the
configured shutdown budget and I/O allowance. The sidecar waits for browser
cleanup within its local limits.

## Capture ID retention

Use a fresh random capture ID for each new request. An accepted ID keeps its
original schedule and keyed meeting fingerprint for matching retries, including
after cancellation or transcript expiry. An omitted `join_by` on a retry
uses the policy saved at acceptance. The ID becomes eligible for retirement at
`stop_at` plus the greater of 30 days and the original future scheduling horizon.
Scheduled captures, captures with an active slot, and captures with a live
transcript lease keep their IDs. After retirement, reads return
`404 capture_not_found`. The original PUT returns `400 admission_window_missed`,
even if the current default admission allowance has increased, because any
resolved deadline is strictly before the original stop time.

A successful DELETE of an unseen ID records a text-free revocation. A PUT for
that ID returns `409 capture_revoked` while the marker remains. The revocation
window starts at DELETE and lasts for the greater of 30 days and the configured
future scheduling horizon plus the maximum admission window. A duplicate
DELETE renews that protection. A larger current policy also protects revocations
still present when it takes effect. An already retired ID cannot regain its
previous protection through a configuration change. Historical revocations
with unknown creation times start a full window when a sweep first dates them.
An unrepresentable retirement deadline keeps the marker.

The runtime sweeps at startup and every 60 seconds. Each sweep can retire up
to 64 accepted IDs and 64 revocations and date up to 64 historical revocations.
Eligible markers may persist longer while a backlog drains. The journal
reserves separate capacity for 10,000 accepted IDs and 10,000 unseen-ID
revocations. At capacity, a new PUT or an unseen-ID DELETE receives
`429 capacity_exhausted` with `Retry-After` and makes no reservation or
revocation. Matching retries and DELETEs of known IDs still work. Historical
rows above a limit are kept until eligible for retirement.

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
its disposable storage and private control mount. Supply the database, journal
key, OpenAI key, and service bearer token only to the service.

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

Synthetic tests cover transport, correlation, supervisor behavior, and runtime
wiring. Verify socket mounting, sandboxing, network isolation, and consented
provider calls in the intended Linux deployment before relying on live capture.
