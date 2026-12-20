# Bootstrap HTTPS with the CA bundle from the pinned service runtime base.
# APT still verifies the snapshot metadata with Ubuntu's archive keyring.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:46bae1955087b0be4992274c775bbc94896c664fad4a45c0ab0cbbb6d4cf47ea AS bootstrap-ca

FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd AS ubuntu-snapshot
RUN test "$(dpkg --print-architecture)" = amd64 \
    && rm -f /etc/apt/sources.list /etc/apt/sources.list.d/*.list /etc/apt/sources.list.d/*.sources \
    && printf '%s\n' \
       'Types: deb' \
       'URIs: https://snapshot.ubuntu.com/ubuntu/20261218T000000Z/' \
       'Suites: resolute resolute-updates resolute-security' \
       'Components: main universe' \
       'Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg' \
       'Check-Valid-Until: no' > /etc/apt/sources.list.d/ubuntu.sources

FROM ubuntu-snapshot AS chrome-package
COPY --from=account-files --chmod=0444 google-linux-signing-key.asc /usr/share/keyrings/callperch-google-chrome.asc

# The package must match the pin whether fetched via Google's signed APT index
# or loaded from a retained copy of the original verified package.
RUN --mount=type=bind,from=bootstrap-ca,source=/etc/ssl/certs/ca-certificates.crt,target=/tmp/bootstrap-ca.crt \
    --mount=type=bind,from=chrome-archive,source=.,target=/mnt/chrome-archive \
    set -eu; \
    chrome_version=159.0.8154.112-1; \
    chrome_sha256=41145cd1d7b45a1e6138cb5dd57af3ceadd500693c011638c9befc8be8cede84; \
    google_fingerprint=EB4C1BFD4F042F6DDDCCEC917721F63BD38B4796; \
    google_repo=https://dl.google.com/linux/chrome/deb; \
    chrome_deb="google-chrome-stable_${chrome_version}_amd64.deb"; \
    mkdir -m 0755 /out; \
    cd /tmp; \
    if test -f /mnt/chrome-archive/google-chrome-stable.deb; then \
       cp /mnt/chrome-archive/google-chrome-stable.deb "$chrome_deb"; \
    else \
       rm -f /etc/apt/sources.list.d/ubuntu.sources; \
       printf '%s\n' "deb [arch=amd64 signed-by=/usr/share/keyrings/callperch-google-chrome.asc,$google_fingerprint] $google_repo/ stable main" \
          > /etc/apt/sources.list.d/callperch-google-chrome.list; \
       apt-get update -o Acquire::https::CAInfo=/tmp/bootstrap-ca.crt \
          -o Acquire::Retries=3 -o APT::Update::Error-Mode=any; \
       apt-get -o Acquire::https::CAInfo=/tmp/bootstrap-ca.crt \
          download "google-chrome-stable=$chrome_version"; \
    fi; \
    printf '%s  %s\n' "$chrome_sha256" "$chrome_deb" | sha256sum --check --strict; \
    test "$(dpkg-deb -f "$chrome_deb" Package)" = google-chrome-stable; \
    test "$(dpkg-deb -f "$chrome_deb" Version)" = "$chrome_version"; \
    test "$(dpkg-deb -f "$chrome_deb" Architecture)" = amd64; \
    mv "$chrome_deb" /out/google-chrome-stable.deb; \
    printf '%s\n' \
       'Package: google-chrome-stable' "Version: $chrome_version" 'Architecture: amd64' \
       "Source: $google_repo/pool/main/g/google-chrome-stable/$chrome_deb" \
       "Repository-Signing-Key: $google_fingerprint" "SHA256: $chrome_sha256" \
       > /out/chrome-package.txt

FROM ubuntu-snapshot
# Some snapshot errors exhaust APT's per-file retries. Retry the full refresh
# and require every index to pass APT's verification before using it.
RUN --mount=type=bind,from=bootstrap-ca,source=/etc/ssl/certs/ca-certificates.crt,target=/tmp/bootstrap-ca.crt \
    --mount=type=bind,from=chrome-package,source=/out,target=/mnt/chrome \
    --mount=type=bind,from=account-files,source=cache-ubuntu-packages.sh,target=/tmp/cache-ubuntu-packages.sh \
    set -e; \
    for attempt in 1 2 3; do \
       if apt-get update -o Acquire::https::CAInfo=/tmp/bootstrap-ca.crt \
          -o Acquire::Retries=3 -o APT::Update::Error-Mode=any; then break; fi; \
       if [ "$attempt" -eq 3 ]; then exit 1; fi; \
       sleep "$((attempt * 5))"; \
    done; \
    sh /tmp/cache-ubuntu-packages.sh -o APT::Get::Always-Include-Phased-Updates=true upgrade \
    && DEBIAN_FRONTEND=noninteractive apt-get upgrade -y \
       -o Acquire::https::CAInfo=/tmp/bootstrap-ca.crt -o APT::Get::Always-Include-Phased-Updates=true \
    && printf '%s\n' 'repo_add_once="false"' 'repo_reenable_on_distupgrade="false"' > /etc/default/google-chrome \
    && set -- /mnt/chrome/google-chrome-stable.deb ca-certificates dbus-x11 gnome-keyring novnc \
       pulseaudio pulseaudio-utils websockify x11-utils x11vnc xauth xvfb \
    && sh /tmp/cache-ubuntu-packages.sh -o APT::Get::Always-Include-Phased-Updates=true \
       --no-install-recommends install "$@" \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
       -o Acquire::https::CAInfo=/tmp/bootstrap-ca.crt -o APT::Get::Always-Include-Phased-Updates=true "$@" \
    && test "$(dpkg-query -W -f='${Version}' google-chrome-stable)" = "$(dpkg-deb -f /mnt/chrome/google-chrome-stable.deb Version)" \
    && rm -f /etc/apt/sources.list.d/google-chrome.list /etc/apt/sources.list.d/google-chrome.sources \
       /usr/share/keyrings/google-chrome.gpg \
    && install -D -m 0444 /mnt/chrome/chrome-package.txt /usr/local/share/callperch/chrome-package.txt \
    && rm -rf /var/lib/apt/lists/* \
    && if test -e /usr/bin/pebble; then unlink /usr/bin/pebble; fi \
    && groupadd --gid 10001 callperch \
    && useradd --uid 10001 --gid 10001 --no-create-home --home-dir /run/callperch-profile/desktop callperch
COPY --from=account-files --chmod=0555 session /usr/local/libexec/callperch-account-session
COPY --from=account-files --chmod=0444 pulse.conf /usr/local/share/callperch/account-pulse.conf
COPY --from=account-files --chmod=0555 viewer /usr/local/bin/callperch-account-viewer
USER 10001:10001
ENTRYPOINT ["/usr/local/libexec/callperch-account-session"]
