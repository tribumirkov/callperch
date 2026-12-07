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

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:46bae1955087b0be4992274c775bbc94896c664fad4a45c0ab0cbbb6d4cf47ea AS service
COPY --from=build /out/callperch /usr/local/bin/callperch
COPY --from=build /out/usr/share/callperch /usr/share/callperch
COPY --from=build --chown=10001:10001 /out/var/lib/ /var/lib/
ENV CALLPERCH_BROWSER_SOCKET=/run/callperch-control/control.sock \
    CALLPERCH_DB_PATH=/var/lib/callperch/journal.sqlite
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/callperch", "serve"]
