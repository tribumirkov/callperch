# Callperch for Mac

18 December 2026 · Desktop implementation proposal · No runtime change

## A working day

Connect the Microsoft work account that supplies your Teams calendar. Enable
**Join my meetings** once. At 09:00 a visible Callperch participant joins
your stand-up from your Mac, waits for admission and transcribes incoming
meeting audio on the device. You attend normally. If the 10:00 meeting moves
to 11:00 the bot follows the change. If the host cancels it, the bot stays out.
No links to paste, separate server to operate or meeting-by-meeting approval
in the app.

The first release serves one signed-in person on one Apple silicon Mac.
Keep the Mac awake, online and running the app. Calendar and meeting traffic
use the network. Speech recognition and transcript storage stay local.
Exclude system audio recording, the user's microphone, a hosted bot fleet,
cloud transcription and automatic uploads. Keep the self-hosted service
available independently.

## What to prove first

Run two independent experiments before building the calendar UI. Both
must pass together before a pilot. Use synthetic meetings and audio during
development.
Obtain permission for any live trials and record only redacted results.

### 1. Can this Mac join a work meeting?

[The executable](../crates/callperch/src/main.rs) can serve on Unix, but
both browser roles require Linux. The [guest sidecar](../crates/callperch/src/browser_sidecar/linux.rs)
expects a non-root process running as PID 1 in an isolated namespace.
The [signed-in Chrome setup](../deploy/account/README.md) targets AMD64 Linux.
Packaging the existing binary alone would leave the Mac unable to join.

- [ ] Prototype an app-managed, disposable ARM64 Linux guest using
  [Apple Virtualization](https://developer.apple.com/documentation/virtualization/running-linux-in-a-virtual-machine).
  Run only Chromium, its supervisor and a minimal relay there. Keep the
  namespace, browser sandbox and restricted egress. Deny access to host
  files, local services, calendar tokens, transcript data and debugging ports.
  Start with one verified, pinned guest image and no user Docker installation.
- [ ] Bridge the existing [browser protocol](../README.md#private-browser-control-protocol)
  over a per-boot authenticated [VM socket](https://developer.apple.com/documentation/virtualization/vzvirtiosocketdevice).
  Keep the relay outside the browser namespace. Keep cancellation usable
  during audio delivery. Drop a connection during launch, capture and cleanup.
  Block another launch until the matching run is confirmed gone or the entire
  guest is confirmed destroyed and the old channel invalidated.
- [ ] Prove a visible, muted, camera-off guest clearly named Callperch on the
  target work tenant.
  Test a standard Teams invite and a numeric link with a valid passcode.
  Verify the host sees one bot, audio starts only after admission, participant
  speech reaches the Mac, and leaving removes the bot. Record the actual
  link types that pass. Test denial, missing passcode and removal separately.

Calendar authorization grants no browser identity. If policy blocks guests,
stop the pilot for that tenant. The next experiment would require a separate,
approved signed-in bot profile with its own isolation and sign-in renewal.
Never borrow the user's browser session or bypass admission. If the VM cannot
meet the resource or isolation checks, evaluate a dedicated native browser
helper against the same checks before committing to a different runtime.

### 2. Can Qwen transcribe offline?

- [ ] Try **Qwen4** first. Pin the exact checkpoint, license, runtime,
  quantization and digest. Verify direct speech input on a short known clip
  with networking blocked. The [Qwen4 model card](https://huggingface.co/Qwen/Qwen4-35B-A3B)
  documents text, images and video. Do not assume that text generation
  establishes speech recognition. If the checkpoint lacks speech input or
  does not fit, record that result and benchmark
  [Qwen3-ASR-0.6B](https://huggingface.co/Qwen/Qwen3-ASR-0.6B) as a local
  speech baseline. Report which model actually transcribed each sample.
- [ ] Replay fixed English and Mexican Spanish conversations with reference
  text, silence, crosstalk, numbers and dropped frames. Compare word error
  rate per language, false words in silence, delay, memory and CPU with
  the guest and a normal meeting client running on a 16 GB Mac.
  Proposed pilot gates are at most 20% word error per language, no invented
  words on silent fixtures, p95 final segment delay under 10 seconds,
  and no growing queue, sustained swap growth or lost audio over an hour.
  Record cold start and peak footprint. Reject any build that drops samples
  in a timed two-hour soak with clean input. Bind the selected model to
  the tested runtime and memory budget. A change requires a new benchmark.
- [ ] Stage a checksum-verified model before first use. The inference worker
  must run without network access, API credentials or raw audio files.
  Test missing weights, bad checksums, slow decoding and a killed worker.
  If no candidate passes, report the blocker and keep auto-join disabled.
  There is no cloud fallback.

## Which meetings the bot joins

**Every eligible occurrence by default.** Include meetings you organize and
invitations on your primary Microsoft calendar, including recurring, private,
tentative and unanswered invitations. Explain this breadth before enabling it,
including that the bot may attend without you. The user is responsible for
authorizing capture and arranging participant notice. Offer **Skip this meeting**
and **Pause auto-join**. Respect provider policy and host controls.

1. Use a desktop public client, system browser and
   [authorization code with PKCE](https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-auth-code-flow).
   Request delegated `Calendars.ReadBasic` and offline access. Verify
   `onlineMeeting.joinUrl` on the target account. If a required field is
   unavailable, explain why and seek explicit consent for `Calendars.Read`
   only if it solves the gap. No write permissions or embedded client secret.
   Keep tokens in Keychain, isolated by account.
2. Read the next seven days and the past five minutes from
   [calendarView](https://learn.microsoft.com/en-us/graph/api/calendar-list-calendarview?view=graph-rest-1.0)
   at launch, on wake and every minute. Follow all pages. Request minimal
   [event fields](https://learn.microsoft.com/en-us/graph/api/resources/event?view=graph-rest-1.0)
   for identity, time, response, cancellation and the structured join URL.
   Normalize to UTC. Keep a short-lived local index. Reconcile only complete
   snapshots, respect retry delays and refresh the occurrence immediately
   before launching. Keep monitoring active events until departure, even
   after their scheduled start leaves the lookup window. Never infer
   cancellation from a failed page. Validate pagination targets against
   the Graph origin before sending tokens.
3. Use the existing [meeting link validator](../crates/callperch/src/meeting_link.rs).
   Include supported Teams and Meet URLs from that calendar. Exclude cancelled,
   declined, expired and explicitly skipped events. Show unsupported or missing
   links, including body-only invitations. Reject a numeric Teams handoff
   without a unique passcode and report it before launch. Never crawl event
   HTML or open arbitrary invite URLs. Redact private event details in notifications.
4. Key the record by account and occurrence, using the event's `iCalUId`.
   Keep skips through edits to that occurrence. Deduplicate simultaneous copies
   of the same meeting. Track a separate revision for timing or link changes.
   Save a random capture ID and exact request before submission. Retry uncertain
   results with that same ID and payload. Cancel a superseded pending capture
   before assigning a new ID. If a time change arrives after entry, retain
   the original hard stop or leave sooner if the meeting was shortened.
   Never auto-extend an active capture. Recheck cancellation and opt-out
   after model warmup. A refresh must never bring back a skipped or removed bot.
5. Submit just in time using the existing [capture contract](../openapi.yaml).
   The [scheduler](../crates/capture-core/src/schedule.rs) reserves cleanup time
   beyond the meeting. Keep one active bot. Prefer the earliest start, then
   stable occurrence ID. For conflicts including adjacent calls, wait only
   until the **original** admission deadline, the earlier of five minutes
   after start and one second before end. Show a missed reason on expiry.
   Never preempt the active call or extend its successor on retry.
   Skip occurrences with no remaining admission window. An event longer
   than the verified limit gets an explicit duration warning and no automatic
   partial capture.

| Situation | What the user sees and what survives |
| --- | --- |
| Signed out, revoked access or stale calendar | Pause new joins and offer reconnect. Recheck upcoming events before resuming. |
| Mac asleep or offline | Show missed calls. On wake, join only freshly verified, still eligible occurrences inside the original window. |
| Meeting cancelled, declined or link replaced during capture | Leave the old room promptly. Preserve any authorized partial result. Mark the old occurrence stopped. Do not auto-rejoin that occurrence. |
| Lobby denied, host removes bot or no audio arrives | Show the specific failure, release resources and suppress automatic re-entry for that occurrence. |
| User pauses, skips or disconnects | Pause blocks future launches. Skip cancels one pending occurrence. Disconnect clears tokens and pending joins and stops active capture. |
| User stops or discards | **Leave and keep** finishes the received prefix locally. **Discard** explicitly revokes delivery and erases the result. Confirm destructive actions. |

## Implementation and acceptance

Each step depends on the preceding checks. Use synthetic fixtures in CI.
Keep real sign-ins and calls separate from unattended tests.

- [ ] **Mac app and calendar.** After the feasibility checks, build a signed
  menu bar app with a single per-user coordinator. Use a native SwiftUI shell
  for sign-in, Keychain access, VM management and lifecycle notifications.
  Show the account, next join, exclusions and current state from waiting
  through capture, cleanup and transcript availability. Make auto-start at login
  optional. Closing the window keeps the menu bar indicator visible. Quit must
  end capture and wait for cleanup. Test keyboard and VoiceOver use, long labels,
  revoked permission, pagination, repeated sync, daylight saving changes, moved
  recurring instances, host removal, wake and a crash after submission.
- [ ] **Local runtime.** Keep the Rust runner, journal and browser protocol.
  Authenticate the app to a loopback-only service with a per-install secret.
  Bind the calendar policy to that same installation. Reject stale pending work
  on restart until calendar revalidation. Keep the desktop journal separate
  from the server journal. Serialize sync, skip and submit for each occurrence.
  A crash must preserve the skip decision and retry identity. Keep one
  active app instance per user.
  Implement a desktop-only finish command for leaving early. The existing
  DELETE revokes delivery even on an active call. Preserve that contract and
  test finish vs discard, lost replies, stale results and cleanup races.
  In a fake-clock test, move the second of two adjacent calls twice, lose
  the schedule response and restart. Expect one launch at the final time,
  or one explicit missed result if cleanup exceeds the admission window.
- [ ] **Speech and duration.** Replace the hardwired connection at
  [startup](../crates/callperch/src/executable.rs) and in the
  [supervisor](../crates/callperch/src/browser_supervisor.rs) with explicit backend
  selection. Share the [bridge](../crates/callperch/src/transcription/bridge.rs)
  timeline and final-turn semantics between the two adapters. Desktop uses
  only the local worker. Prewarm before the scheduled start and fail
  preflight if the worker misses the admission window.
  Keep [audio timing](../crates/capture-core/src/audio.rs) on the original
  24 kHz sample clock across resampling. Bound buffering, mark gaps, reject stale
  turns and distinguish partial from empty results. Use verified speaker evidence
  or unknown. Never let model output trigger a join or invent an identity.
- [ ] The current [Realtime budget](../crates/callperch/src/transcription.rs)
  caps requests at 59 minutes. Scope the desktop limit to the verified local
  backend. Target 120 minutes and flag longer meetings before joining.
  Carry backend identity, revision and duration through [configuration](../crates/callperch/src/config.rs),
  [persistence](../crates/callperch/src/journal.rs) and [claim checks](../crates/callperch/src/runner.rs).
  Keep the existing [service rejection tests](../crates/callperch/tests/http/runner.rs).
  Exercise 60 and 120 minutes, one millisecond over limit, restart, downgrade,
  and [turn, gap and text limits](../crates/callperch/src/journal/transcript.rs).
  Verify one participant throughout and no lost tail at the scheduled stop.
- [ ] **Results and privacy.** Display a timed transcript, gaps and expiry.
  Offer explicit text or JSON export to a user-selected location. Retain the
  [24-hour handoff](../README.md#transcript-deletion-and-storage) for unexported
  results. Protect the user-only journal and side files on encrypted storage.
  Separate keys in Keychain. Exclude secrets, event content, audio and transcripts
  from logs, telemetry, crash attachments and routine backups. Verify expiry
  after downtime, deletion, locked Keychain and disk-full recovery.
- [ ] **Distribution.** Add repeatable macOS packaging and offline tests to CI
  alongside [the existing suite](../scripts/check). Sign nested helpers, verify
  the [VM entitlement](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.security.virtualization)
  and pinned images, then
  [notarize the app](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution/).
  Test install, update and removal on a clean Mac without developer tools.
  With explicit consent, verify the full journey on a real Teams calendar,
  including a reschedule and a cancellation. Report tested combinations and
  network destinations. Keep unverified providers out of the support list.

Start with one opt-in installation. Stop rollout on duplicate joins, unexpected
egress, inaccurate transcripts or orphaned browsers. Pause scheduling, leave
the meeting, verify cleanup and preserve export access until expiry. Revert
only to a signed build compatible with the journal and model, otherwise keep
capture disabled and recover forward. Do not change existing server deployments.
