# spice-rs — repository guidelines

A port of the Go SPICE client `../spice-go` (github.com/Shells-com/spice). It is
a GUI-less library. The roadmap and architecture are in `PLAN.md`; keep its
checkboxes current as work lands.

## Hard rules

- **One crate, pure Rust.** No `-sys` crates, no C, `#![forbid(unsafe_code)]`.
- **Dependencies — this list only, all pure Rust (KarpelesLab ecosystem):**
  - `purecrypto` — RSA-OAEP ticket auth (and TLS if ever needed)
  - `oxideav-*` — media decoding: `oxideav-mjpeg` (JPEG, JPEG_ALPHA, MJPEG
    streams; `default-features = false`), and later other oxideav codec crates
    for video streams (VP8/VP9/H.264/H.265) or PNG/BMP clipboard images
  - `compcol` — LZ4 and zlib/deflate (`default-features = false`, only the
    algorithms needed)
  SPICE-specific codecs that no crate provides (QUIC, LZ, GLZ, bitmap) are
  written in-crate. Don't add anything else; if you think you need to, stop and ask.
- Judge a dependency's capabilities and API from its **crates.io release**
  (`cargo info`, `~/.cargo/registry/src/*/<crate>-<ver>/`, docs.rs), never
  from a local checkout under `~/projects`.
- **Edition 2024, MSRV 1.95.** Do not use std APIs newer than 1.95.
- **Never panic on server input.** Bounds-check every length and offset. Cap
  allocations. No `unwrap`/indexing on wire data without a prior check.
- **No GUI, no audio device, no async runtime.** Blocking std I/O and std
  threads. Output goes to handler traits.
- Wire enums are `#[repr(transparent)] pub struct X(pub uN)` with associated
  consts, so unknown values are not errors.

## Sources of truth

- Message layouts: `../spice-research/spice-common/spice.proto`, `../spice-research/spice-protocol/spice/*.h`
- Codecs: `../spice-research/spice-common/common/` (quic.c, lz_*.c, …)
- Behaviour/API shape: `../spice-go`. Known Go bugs are listed in `PLAN.md`. Do not port them.

## Commands

- Build: `cargo build`
- Test: `cargo test --all-features`
- Lint: `cargo clippy --all-targets --all-features -- -D warnings`
- Format: `cargo fmt --all`
- Docs: `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features`

## Style

- Unit tests in `#[cfg(test)] mod tests` at the bottom of each file. Test
  vectors go in `testdata/` (checked out with `-text`).
- Commits follow conventional style (`feat(display): …`, `fix(lz): …`) so
  release-plz produces a clean CHANGELOG.
