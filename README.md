# Callperch

Callperch is a self-hosted tool in development for scheduling visible guest
captures of supported Google Meet and Microsoft Teams calls and retrieving timed
transcripts through a private API.

## Build and run

From a fresh clone, install Rust through rustup and build the executable with
`cargo build --workspace --locked --release`. Run
`target/release/callperch --help` for the available roles.

### Build and verify the Linux service image

On a native Docker host, use Docker Buildx, Bash, Python 3 and curl.
The build fetches the locked Rust dependencies, compiles offline, and copies
the release binary into a digest-pinned Debian 13 Distroless runtime. The
image starts `callperch serve` as UID/GID `10001:10001` and expects a writable
journal mount at `/var/lib/callperch`. Supply operational configuration and
credentials at runtime.

```sh
docker buildx build --load --file deploy/images/Dockerfile --tag callperch-service:local .
service_image=$(docker image inspect --format '{{.Id}}' callperch-service:local)
evidence=$(mktemp -d)
./scripts/scan-image "$service_image" "$evidence/service"
./scripts/smoke-service-image "$service_image"
```

The required Workspace checks run this build, scan and smoke sequence.
The scan binds the saved image configuration and layers to the inspected
artifact and the Trivy report. It requires fresh advisories and supported
Debian package coverage, and blocks high and critical findings including
unfixed ones. It also checks NVD for the exact bundled SQLite amalgamation
because it is compiled into the binary. The evidence directory holds the
identity, binary hash, scanner report, advisory inputs and gate log.
RustSec audits the locked Rust dependencies separately.

The synthetic smoke uses isolated loopback and an empty disposable journal
volume. It verifies HTTP readiness and clean SIGTERM shutdown without any
external service access. Use the same verified local image ID as
`service_image` in the launcher configuration for a local build.

For a published release, load its exact platform manifest and pass the local
`repository@sha256:…` reference to `scripts/scan-image` with a fresh evidence
directory. Recheck each released platform digest with fresh advisories,
including before deployment or rollback. Scheduled rescans require a
published digest source.

Browser image release and consented live Google Meet, Microsoft Teams and
OpenAI checks remain pending. A full capture installation requires a
separately qualified browser image.

### Use a dedicated signed-in account

On AMD64 Linux, [set up the account browser](deploy/account/README.md) to use
a persistent Chrome profile for Meet and Teams. An operator signs in once
through a temporary SSH-forwarded viewer and can reopen it if a provider
requires verification. Schedule and retrieve captures through the same
private API.

### Start on a native Linux Docker host

Use rootful Docker Engine 28 or newer with its local Unix socket, Python 3,
iproute2, nftables, and sysctl. Use a host that supports Chromium's unprivileged
user namespace sandbox, with Docker's default private PID namespaces and
numeric UID mapping. Keep Docker's bridge firewall enabled, with direct routing
and trusted host interfaces disabled for the service bridge. Run from a
trusted checkout. The launcher is the foreground supervisor for both roles.
[Docker port publishing and direct routing](https://docs.docker.com/engine/network/port-publishing/).

1. Provision a **dedicated, named Linux router namespace** with an active
   Internet uplink, an IPv4 default route, and IPv4 forwarding already enabled.
   Give it one name and reserve it exclusively for this launcher. Use the
   routing namespace that sees browser packets before destination NAT. Reserve
   `10.77.0.0/30` for the launcher's point-to-point link. Keep this link out
   of bridges, forwarding offload, and proxies. The launcher installs scoped
   source NAT and the [pinned egress policy](deploy/egress/install.py) inside
   the dedicated namespaces. The router namespace and its uplink remain
   available for the next run.
2. Copy [launcher.example.json](deploy/launcher.example.json) to
   `/etc/callperch/launcher.json` and replace the example values. Set
   `local_prefixes` to every additional local IPv4 prefix reachable over the
   uplink, including public LAN ranges and upstream VIP or NAT aliases that
   return to the installation. Use an empty array only when there are none.
   Set `dns` to direct public IPv4 resolvers outside the denied prefixes.
3. Put the **two separately approved platform image digests** in the config
   and load the referenced images into the local daemon before launch. The
   launcher uses `--pull=never` and verifies the configured repository
   references. For a build from a fresh clone, use the full local
   `sha256:<64 hex digits>` image IDs returned by `docker image inspect` after
   those exact images pass the same checks. Each image supplies
   `/usr/local/bin/callperch` and declares zero image volumes. The browser
   image also supplies `/bin/sh`, `sleep`, a sandbox-capable
   `/usr/bin/chromium`, and the local browser runtime dependencies. Supply its
   reviewed, default-deny OCI seccomp JSON at `browser_seccomp`.
   `./scripts/fetch-browser-seccomp NEW_SECCOMP_PROFILE_PATH` downloads and
   verifies the pinned Chromium profile. Verify namespace and Seccomp-BPF
   sandboxing with the exact image, profile, and host.
4. Mount an encrypted filesystem at `journal_directory` and make its root
   `10001:10001`, mode `0700`. Keep its ancestors under root ownership.
   Filesystem encryption protects the database and SQLite side files. Callperch
   separately encrypts persisted join links with `CALLPERCH_JOURNAL_KEY`.
   Keep that key stable across restarts. Store `CALLPERCH_API_TOKEN`,
   `CALLPERCH_JOURNAL_KEY`, and `OPENAI_API_KEY` as three `NAME=value` entries
   in `service_env_file`, owned by root with mode `0600`. Keep the config,
   seccomp profile, and credential file under root-owned directories outside
   the checkout. For a new installation, generate the API token and journal
   key as separate values with `openssl rand -hex 32`. The journal and
   credentials are passed exclusively to the service.

```sh
python3 deploy/launch.py --validate deploy/launcher.example.json
sudo python3 deploy/launch.py /etc/callperch/launcher.json
# Run in another terminal once the launcher reports readiness.
curl --fail-with-body --silent --show-error http://127.0.0.1:8080/readyz
```

The example syntax check needs neither root nor Docker. The launcher's startup
budget is 90 seconds after configuration and mount validation. It starts an
offline keeper with Docker networking disabled, attaches its network namespace
by verified local PID, and creates a downed, dedicated veth pair. Only the
egress installer brings the pair up, after both nftables transactions and its
IPv6 checks succeed. The launcher then adds the browser's default route.
The sidecar starts directly as non-root PID 1 in an exclusive PID namespace.
It shares only the keeper's network namespace. The keeper supplies the public
DNS resolver configuration. The browser has no published ports. The service
uses a dedicated Docker bridge and publishes HTTP on IPv4 host loopback only.

Both roles use UID and GID `10001`, read-only root filesystems, and zero
container capabilities. The browser uses bounded tmpfs mounts for profiles and
temporary files, 128 MiB of shared memory, and CPU, memory, and PID limits.
The launcher makes a fresh, owner-only control directory under the root-owned
`/run/callperch/<router_namespace>` lease. It mounts the directory writable in
the sidecar and read-only in the service. The sidecar creates the mode `0600`
socket. The launcher waits for the socket before starting the service, then
waits for the service's HTTP readiness after journal recovery. The service
opens browser control connections during captures. Use the
[capture API example](#schedule-and-retrieve-a-capture) for the schedule-to-transcript flow.

### Shutdown and recovery

Send SIGTERM to the foreground launcher or press Ctrl-C. It stops the service
first so it can drain and request browser cleanup. It then stops the sidecar,
removes the dedicated veth before removing its policy tables, and retires the
keeper and namespace handle. Docker stop has a finite grace period for each
role. Any workload exit also triggers teardown. The SQLite volume is preserved.

If startup fails, the same teardown runs. An egress setup failure prevents the
sidecar from starting. A Docker or namespace command timeout can leave an
ambiguous resource, so the launcher retains the lease and reports that
recovery is required. It also retains unexpected control entries, including a
stale socket after an unclean exit. An existing lease blocks a new launch.
Keep a supervisor configured to signal the launcher and let it finish cleanup
before any restart.

For manual recovery after a launcher crash or a retained lease, first confirm
the old launcher is gone. Read the root-owned `run` file in the lease. It
records the run name, Docker ownership label, and router veth name. Use
`docker ps -a --filter label=<ownership-label>` and
`docker network ls --filter label=<ownership-label>` on the local daemon.
Verify ownership, stop and remove the recorded service and browser containers,
and disconnect and remove the recorded router veth. Remove only
`inet callperch_egress` and `ip callperch_snat` inside the dedicated router
namespace after confirming the old veth is gone. Retire the keeper, the
recorded browser namespace handle, and the run's service bridge. After
confirming both roles and their network resources are gone, remove the stale
socket or move the retired lease aside for inspection. Use a fresh control
directory on the next launch. Never restart an individual container or reuse
a previous keeper. Use the same encrypted journal mount and key for
same-volume recovery.

Every accepted schedule records the model and transcription configuration
revision. Drain or cancel queued captures before replacing an incompatible
revision. A due capture whose revision is unavailable fails with
`transcription_configuration_unavailable` before Chromium launches. Retrying
the same accepted request returns that capture's status.

### Same-volume upgrade and rollback

Pause new submissions and retries at the caller. Let an active capture finish
and release its browser slot, or cancel it and confirm cleanup. Schedule the
stop/start window around queued admission deadlines. Stop the foreground
launcher and confirm that both roles are gone before starting the approved
replacement digests with the same encrypted journal mount, files, and journal
key. Keep the database and any SQLite sidecars together. Wait for readiness
before resuming submissions. Same-volume recovery preserves queued jobs that
still have time to join and results with unexpired leases. Admission and
transcript deadlines continue to elapse during downtime. If a crash left a
claimed run, startup verifies browser cleanup before recovering the claim as
interrupted, preserving committed text as a partial result where possible.

The current journal schema is v8. Synthetic same-volume fixtures exercise
forward migration of historical queued, claimed, and published state,
including preservation of the original transcript expiry. A rollback can
reuse the volume when the approved older build supports the on-disk schema
and queued transcription revisions. A build supporting only v7 or earlier
rejects v8. For an incompatible rollback, use compatible forward recovery or
the replacement-volume procedure below. Revalidate the exact image digests
and exercise deployment rollback before using them.

### Replacement volume after loss or incompatible rollback

1. Pause scheduling and disable automatic retries and replay at the caller.
   If the current volume is usable, keep the current service available for
   a controlled drain. Let approved active work finish or cancel it and
   confirm cleanup, reconcile or cancel queued captures, and retrieve any
   needed unexpired results into caller-owned storage under its retention
   policy. If the volume was lost, treat outstanding outcomes as unknown
   until reconciled and expect unavailable results.
2. Stop and fence the old installation. Confirm the old launcher, service,
   and browser are gone and that no other installation can still launch
   the old jobs. Follow launcher recovery above if the lease is retained.
   Keep the old volume isolated if it still exists. Start the approved
   compatible digests on a fresh encrypted journal volume, with submissions
   still paused.
3. Use the caller's records to reconcile accepted and cancelled work,
   including requests whose acceptance reply might have been lost. The
   replacement has no schedules, results, active claims, or ID and
   revocation markers. Do not replay old requests, even if they still have
   a valid admission window. Obtain explicit operator approval for each
   capture that should run on the replacement. Submit it with a fresh ID,
   valid future window, and current participant notice. Keep unresolved or
   cancelled jobs suppressed. Resume normal acceptance only after the
   operator approves the reconciliation and the replacement is ready.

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
| `CALLPERCH_MAX_MEETING_MS` | 2700000 (45 minutes), capped at 3540000 (59 minutes) to reserve time for Realtime finalization. |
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

The [OpenAPI contract](openapi.yaml) describes request and response schemas,
status codes, and authentication. The [versioned transcript fixtures](crates/callperch/tests/fixtures/v1)
show completed, partial, and legacy transcript fields exercised by HTTP tests.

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

## Operational metrics and lifecycle logs

`GET /v1/metrics` returns JSON with a `counters` object. Use the same bearer
credential as the capture API and scrape only on the private service interface.
Responses carry `Cache-Control: no-store`. The read can succeed during recovery
or shutdown while HTTP and SQLite are still available. See [OpenAPI](openapi.yaml)
for the response contract.

Counters are aggregate across the journal. Missing keys mean zero. Values
saturate at the signed 64-bit maximum. Each update commits with its corresponding
journal mutation, survives restarts on the same volume, and remains after capture
or transcript deletion. Schema migration starts counters at zero without
backfilling historical events. Scraping does not reset them. Journal schema 8
requires a binary that supports schema 8, including when rolling back.

| Counter | Recorded event |
| --- | --- |
| `join_failure.<reason>` | One accepted join failure, using the capture status reason code. Admission denial, policy block, identity challenge, admission timeout and lobby timeout remain distinct from launch and transcription preflight failures. |
| `admission_window_missed` | One accepted schedule expired while still queued. A rejected scheduling request or retry adds nothing. |
| `audio_readiness_timeout` | Admission succeeded and the run reached its audio-readiness deadline. |
| `audio_dropped_runs` | An accepted capture end explicitly reported audio loss. |
| `coverage_gap.audio_dropped`, `audio_dropped_ms` | One inserted audio-loss interval and its length on the audio timeline. Exact duplicate intervals add nothing. Overlapping intervals can contribute overlapping milliseconds. |
| `transcript_turns`, `unattributed_turns` | One inserted transcript turn, with the second counter incremented if it has no attributed display name. Use the two counters to compute the fraction of turns without a name. |
| `backend_preflight_failures` | Accepted join failure for transcription authorization, quota, preflight timeout, or backend unavailability. Local transcription configuration errors have their own join-failure reason. |
| `backend_interrupted_runs` | An accepted capture end explicitly reported transcription failure. |
| `coverage_gap.transcription_failed` | One inserted coverage interval for unavailable transcription. This measures missing coverage, including coverage lost to unusable turns. |
| `finalization_published`, `finalization_timed_out` | One accepted publication decision (including partial or empty results) or one accepted finalization timeout. |
| `finalization_latency_samples`, `finalization_latency_ms` | Number and sum of measured finalization durations. Each duration is whole milliseconds between the runner's monotonic observations of capture end and accepted publication or timeout. Hard-stop runs start the sample when the runner observes the stop. The sample excludes subsequent browser cleanup and journal commit time. Cancellation and restart recovery produce no sample. Divide the sum delta by the sample-count delta for mean latency. |
| `browser_reaped` | One durable confirmation that the run's browser slot was fenced and stopped, including on recovery if cleanup was still required. |
| `recovery_reaped` | One durable recovery or shutdown completion after fenced cleanup, including runs whose browser was already marked stopped. |

Metrics describe separate stages and units. For example, one backend interruption
can also leave a coverage gap, and one preflight failure appears in both its
join-reason counter and the preflight subtotal. Stale or invalid observations,
turn conflicts, and repeated pending cleanup polls do not increment counters.

Lifecycle records go to stderr as one line with `event`, `capture_id`, `run_id`,
and, where available, a categorical `reason`. They cover claim, browser start,
lobby, admission, audio readiness, join or readiness failure, capture end,
finalization, active cancellation, reaping, and recovery. Runtime failures
use a fixed categorical reason. Keep access to service logs private.

## Transcript deletion and storage

Reads enforce the 24-hour lease at the exact expiry timestamp using service
UTC. At or after that timestamp, the API withholds the transcript even if a
background sweep has yet to reach it. Successful finalized erasure removes
the payload in the journal transaction before acknowledging the request.
The runner sweeps at startup and nominally every 60 seconds, up to 64
expired results per pass. It leaves running captures alone. Backlog, slow
or failed writes, and downtime can delay on-disk cleanup. There is no sweep
while stopped, and a later start resumes sweeps against the original
deadlines. Text-free capture metadata has its own retention rules below.

Each journal connection enables SQLite `secure_delete=ON`. When journal writes
delete or replace ordinary table cells, SQLite scrubs their freed content
in the resulting database pages. This applies to subsequent writes,
including expiry and erasure. Previously freed space can retain old bytes
until overwritten. In WAL mode the changed pages reach the main
database through a checkpoint. Earlier page images can remain in the main
file until checkpointed, and in the WAL after checkpointing until overwritten
or the file is truncated or removed. Callperch uses SQLite's automatic
checkpoints and ordinary connection close. WAL space can grow while readers
delay checkpoint progress after the automatic threshold is reached. On ordinary last-connection
close, SQLite normally checkpoints and removes the WAL and shared-memory
sidecars. An unclean shutdown can leave them for recovery. Never manually
unlink either sidecar to force cleanup.
[SQLite secure deletion](https://www.sqlite.org/pragma.html#pragma_secure_delete) · [SQLite WAL](https://www.sqlite.org/wal.html)

Use an encrypted volume for the journal directory, including its sidecars.
Volume encryption protects data at rest while locked, while the journal key
separately protects stored meeting links. Exclude the whole journal volume
and browser profiles from routine backups, snapshots, replication, and
diagnostic bundles. The retention guarantees apply to API reads and SQLite
payloads. Filesystem copies, snapshots, SSD remapping, and underlying storage
may retain old blocks. The caller manages copies already downloaded.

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

The script checks launcher configuration, the locked dependency graph for
`capture-core`, formatting, Clippy, tests, and the locked release build.
On Linux with Docker, nftables, iproute2 and sudo, run
`CALLPERCH_TEST_LINUX_NAMESPACE=1 ./scripts/check` to also exercise process
cleanup, network sharing, and launcher routing in disposable offline
namespaces. GitHub Actions runs these checks and audits `Cargo.lock` with
fresh RustSec advisory data.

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
