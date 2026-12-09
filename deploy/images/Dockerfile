FROM rust:1.100.1-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578 AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/ crates/
RUN cargo fetch --locked
RUN --network=none cargo build --frozen --release --bin callperch \
    && install -D -m 0555 target/release/callperch /out/callperch \
    && mkdir -p /out/usr/share/callperch \
    && awk '/^#define SQLITE_VERSION / {gsub(/"/, "", $3); print $3}' \
       /usr/local/cargo/registry/src/*/libsqlite3-sys-0.40.0/sqlite3/sqlite3.c \
       > /out/usr/share/callperch/sqlite-version \
    && test "$(cat /out/usr/share/callperch/sqlite-version)" = 3.54.1 \
    && install -d -m 0700 -o 10001 -g 10001 /out/var/lib/callperch

# Debian DSA-6693-1 is available while the distroless base still carries u5.
FROM debian:trixie-20261123-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS libc-update
WORKDIR /packages
RUN apt-get update -o APT::Update::Error-Mode=any \
    && apt-get download libc6=2.41-12+deb13u6 \
    && set -- libc6_*.deb \
    && test "$#" = 1 \
    && dpkg-deb --extract "$1" /patched \
    && dpkg-deb --control "$1" /package-control \
    && install -D -m 0644 /package-control/control /patched/var/lib/dpkg/status.d/libc6 \
    && install -D -m 0644 /package-control/md5sums /patched/var/lib/dpkg/status.d/libc6.md5sums

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:46bae1955087b0be4992274c775bbc94896c664fad4a45c0ab0cbbb6d4cf47ea AS service
COPY --from=libc-update /patched/ /
COPY --from=build /out/callperch /usr/local/bin/callperch
COPY --from=build /out/usr/share/callperch /usr/share/callperch
COPY --from=build --chown=10001:10001 /out/var/lib/ /var/lib/
ENV CALLPERCH_BROWSER_SOCKET=/run/callperch-control/control.sock \
    CALLPERCH_DB_PATH=/var/lib/callperch/journal.sqlite
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/callperch", "serve"]
