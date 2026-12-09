# Bootstrap HTTPS with the CA bundle from the pinned service runtime base.
# APT still verifies the snapshot metadata with Ubuntu's archive keyring.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:46bae1955087b0be4992274c775bbc94896c664fad4a45c0ab0cbbb6d4cf47ea AS bootstrap-ca

FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd AS ubuntu-snapshot
RUN test "$(dpkg --print-architecture)" = amd64 \
    && rm -f /etc/apt/sources.list /etc/apt/sources.list.d/*.list /etc/apt/sources.list.d/*.sources \
    && printf '%s\n' \
       'Types: deb' \
       'URIs: https://snapshot.ubuntu.com/ubuntu/20261209T120000Z/' \
       'Suites: resolute resolute-updates resolute-security' \
       'Components: main universe' \
       'Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg' \
       'Check-Valid-Until: no' > /etc/apt/sources.list.d/ubuntu.sources

FROM ubuntu-snapshot AS chrome-package
RUN --mount=type=bind,from=bootstrap-ca,source=/etc/ssl/certs/ca-certificates.crt,target=/tmp/bootstrap-ca.crt \
    apt-get update -o Acquire::https::CAInfo=/tmp/bootstrap-ca.crt \
       -o Acquire::Retries=3 -o APT::Update::Error-Mode=any \
    && apt-get install -y --no-install-recommends -o Acquire::https::CAInfo=/tmp/bootstrap-ca.crt \
       ca-certificates curl gpg gpg-agent

# Only Google's signed index can select the deb, and its bytes must match the pin.
RUN set -eu; \
    chrome_version=159.0.8154.58-1; \
    chrome_sha256=5ab9d93f3a84a2b1d9b5f40ef0561a5f67a242c073988054654f97ba2fa98e9a; \
    google_fingerprint=EB4C1BFD4F042F6DDDCCEC917721F63BD38B4796; \
    google_repo=https://dl.google.com/linux/chrome/deb; \
    chrome_deb="google-chrome-stable_${chrome_version}_amd64.deb"; \
    mkdir -m 0700 /tmp/callperch-gnupg; \
    mkdir -m 0755 /out; \
    curl --fail --silent --show-error --location \
       https://dl.google.com/linux/linux_signing_key.pub -o /tmp/google.asc; \
    gpg --homedir /tmp/callperch-gnupg --batch --import /tmp/google.asc; \
    gpg --homedir /tmp/callperch-gnupg --batch \
       --export "$google_fingerprint" > /usr/share/keyrings/callperch-google-chrome.gpg; \
    test -s /usr/share/keyrings/callperch-google-chrome.gpg; \
    rm -f /etc/apt/sources.list.d/ubuntu.sources; \
    rm -rf /var/lib/apt/lists/*; \
    printf '%s\n' "deb [arch=amd64 signed-by=/usr/share/keyrings/callperch-google-chrome.gpg,$google_fingerprint] $google_repo/ stable main" \
       > /etc/apt/sources.list.d/callperch-google-chrome.list; \
    apt-get update -o Acquire::Retries=3 -o APT::Update::Error-Mode=any; \
    cd /tmp; \
    apt-get download "google-chrome-stable=$chrome_version"; \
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
RUN --mount=type=bind,from=bootstrap-ca,source=/etc/ssl/certs/ca-certificates.crt,target=/tmp/bootstrap-ca.crt \
    --mount=type=bind,from=chrome-package,source=/out,target=/mnt/chrome \
    apt-get update -o Acquire::https::CAInfo=/tmp/bootstrap-ca.crt \
       -o Acquire::Retries=3 -o APT::Update::Error-Mode=any \
    && DEBIAN_FRONTEND=noninteractive apt-get upgrade -y \
       -o Acquire::https::CAInfo=/tmp/bootstrap-ca.crt -o APT::Get::Always-Include-Phased-Updates=true \
    && printf '%s\n' 'repo_add_once="false"' 'repo_reenable_on_distupgrade="false"' > /etc/default/google-chrome \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
       -o Acquire::https::CAInfo=/tmp/bootstrap-ca.crt -o APT::Get::Always-Include-Phased-Updates=true \
       /mnt/chrome/google-chrome-stable.deb ca-certificates dbus-x11 gnome-keyring novnc \
       pulseaudio pulseaudio-utils websockify x11-utils x11vnc xauth xvfb \
    && test "$(dpkg-query -W -f='${Version}' google-chrome-stable)" = "$(dpkg-deb -f /mnt/chrome/google-chrome-stable.deb Version)" \
    && rm -f /etc/apt/sources.list.d/google-chrome.list /etc/apt/sources.list.d/google-chrome.sources \
       /usr/share/keyrings/google-chrome.gpg \
    && install -D -m 0444 /mnt/chrome/chrome-package.txt /usr/local/share/callperch/chrome-package.txt \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 callperch \
    && useradd --uid 10001 --gid 10001 --no-create-home --home-dir /run/callperch-profile/desktop callperch
COPY --from=account-files --chmod=0555 session /usr/local/libexec/callperch-account-session
COPY --from=account-files --chmod=0444 pulse.conf /usr/local/share/callperch/account-pulse.conf
COPY --from=account-files --chmod=0555 viewer /usr/local/bin/callperch-account-viewer
USER 10001:10001
ENTRYPOINT ["/usr/local/libexec/callperch-account-session"]
