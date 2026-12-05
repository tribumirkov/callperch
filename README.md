# Callperch

Callperch is a self-hosted tool in development for scheduling visible guest
captures of supported Google Meet and Microsoft Teams calls and retrieving timed
transcripts through a private API.

The current workspace contains the `capture-core` domain library and the
`callperch` executable scaffold. Meeting capture and the API are planned.

## Developer checks

Install rustup, Bash, and Python 3. Rustup selects Rust 1.100.1 with rustfmt
and Clippy from `rust-toolchain.toml`. From the repository root, run:

```sh
./scripts/check
```

The script checks the locked dependency graph for `capture-core`, formatting,
Clippy across workspace targets with warnings treated as errors, tests, and a
locked release build. GitHub Actions runs the same script and checks
`Cargo.lock` separately with cargo-audit 0.23.0 and fresh RustSec advisory data.
