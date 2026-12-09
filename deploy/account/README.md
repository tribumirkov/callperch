# Signed-in account setup

Use this mode on an amd64 Linux Docker host. It runs one visible Chrome
profile with a private setup window. The existing [service launcher](../../README.md#start-on-a-native-linux-docker-host)
provides the browser egress policy, the loopback API and the journal.

1. Run `./scripts/build-account-images` from the repository root. Use the
   printed immutable image IDs in the launcher configuration. Verify both
   images before adding meeting accounts with
   `./scripts/scan-image SERVICE_IMAGE_ID NEW_SERVICE_EVIDENCE_DIR` and
   `./scripts/scan-image --account-browser BROWSER_IMAGE_ID NEW_BROWSER_EVIDENCE_DIR`.
   Fetch the default-deny profile with
   `./scripts/fetch-browser-seccomp NEW_SECCOMP_PROFILE_PATH` and point
   `browser_seccomp` to that file under a root-owned directory. Verify the
   browser on the same host with
   `./scripts/smoke-account-browser BROWSER_IMAGE_ID SECCOMP_PROFILE_PATH`.
2. In addition to the journal mount, provision a separate encrypted mount
   owned by UID/GID 10001 with mode `0700`. Create a separate root-owned
   keyring unlock file with mode `0600` and a random nonempty value. Keep
   that file when replacing the container. The launcher reads it at startup
   and gives it to the keyring bootstrap through a single-use pipe.
3. Add `account_browser` to your launcher configuration. Set its
   `profile_directory` to the profile mount and its `keyring_unlock_file`
   to the unlock file. Use the account browser image ID as `browser_image`.
   Keep the encrypted SQLite journal and its key in their existing locations.
4. Start the launcher. On the host, run
   `sudo python3 deploy/account/setup.py CONFIG viewer`. It prints a
   temporary VNC password and serves the viewer on an owner-only Unix socket.
   Get the socket path with the `viewer-path` command and forward it through
   an administrative SSH session to your local loopback. Open
   `http://127.0.0.1:LOCAL_PORT/vnc.html?autoconnect=1&resize=scale` and enter
   the temporary password. Sign in on the appropriate provider tabs. The
   viewer closes after 15 minutes and Chrome remains available to the service.
5. Record the intended provider identities with
   `sudo python3 deploy/account/setup.py CONFIG identity meet` and
   `sudo python3 deploy/account/setup.py CONFIG identity teams`. Each reads
   one email address from standard input.

Submit a [capture](../../README.md#schedule-and-retrieve-a-capture) through the
normal API. For a Teams invitation containing a numeric `/meet/MEETING_ID`
link, run `sudo python3 deploy/account/setup.py CONFIG prepare-teams CAPTURE_ID`.
Enter the exact invitation link on standard input, followed by the separate
invitation passcode at the hidden prompt. For redirected input, put the
passcode on the second line. Schedule with the same capture ID and link.
The preparation expires after five minutes and can be read once. Callperch
opens a fresh tab in the signed-in profile and submits the meeting ID and
passcode. Teams Personal prejoin identification is pending. The current build
stops with `policy_blocked` when Teams presents its generic prejoin.

Close the capture and retrieve its transcript through the API. To stop the
installation, signal the foreground launcher as usual. Reusing the same mount
and unlock file lets Chrome reopen its keyring and browser profile. A provider
can still require a fresh sign-in.

## Image inputs and rollback

The account browser uses the pinned Ubuntu 26.04 image in
[`account-base.Dockerfile`](../images/account-base.Dockerfile). APT verifies
Canonical's signed `resolute`, `resolute-updates`, and `resolute-security`
indexes at `https://snapshot.ubuntu.com/ubuntu/20261209T000000Z/`. The native
builder needs HTTPS access to `snapshot.ubuntu.com` and `dl.google.com` for
the account packages and to `archive.ubuntu.com` for packages available there
with the same checksum. The signed snapshot index selects each package and
provides its checksum. Canonical aims to retain snapshots for at least two
years. [Canonical's snapshot service](https://snapshot.ubuntu.com/)

The build fetches `google-chrome-stable=159.0.8154.58-1` for amd64 through
Google's APT index using the checked-in public repository key and pinned
fingerprint. It checks the downloaded package against a pinned
SHA-256. The image records the exact package URL, version, architecture, hash,
and signing-key fingerprint in `/usr/local/share/callperch/chrome-package.txt`.
[Google's signing-key documentation](https://www.google.com/linuxrepositories/)
· [Published amd64 package hash](https://github.com/NixOS/nixpkgs/commit/5a86767a4f644b41c95a121b852c03b05f595319)

The script builds the service and browser from the same checkout and prints
their local Docker image IDs. Inspect `org.opencontainers.image.revision`
for the Git revision. Buildx appends `-dirty` when the checkout has local
changes. Keep the exact source used for a dirty build with its evidence.
Use the printed image IDs to identify the artifacts for scans and deployment.
[Docker Buildx Git labels](https://docs.docker.com/build/building/variables/#buildx_git_labels)

Run `./scripts/build-account-images --no-cache` on a native amd64 builder
to check source reachability. The build fails if a signed index or the exact
Chrome package is unavailable. Google can remove older versions from its
stable index or package pool. For rollback, retain a `docker image save`
archive of the previously verified service and browser images and record both
IDs. Load the archive, verify both IDs, and rerun the image checks before
selecting them for deployment.


To reproduce a build after Google removes the pinned Chrome package, retain
the original verified `.deb` in your build artifact archive. Set
`CALLPERCH_CHROME_DEB` to the absolute path of that file when running
`./scripts/build-account-images`. The build verifies the package checksum
and metadata against the same pins before installation.
