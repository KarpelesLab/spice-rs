# spice-rs — repository guidelines

A port of the Go SPICE client `../spice-go` (github.com/Shells-com/spice). It is
a GUI-less library. The architecture, API decisions, Go → Rust map and
testing strategy are in `docs/ARCHITECTURE.md`; keep it current as the code
changes.

## Hard rules

- **One crate, pure Rust.** No `-sys` crates, no C, `#![forbid(unsafe_code)]`.
- **Dependencies — this list only, all pure Rust (KarpelesLab ecosystem):**
  - `purecrypto` — RSA-OAEP ticket auth (and TLS if ever needed)
  - `oxideav-*` — media decoding: `oxideav-mjpeg` (JPEG, JPEG_ALPHA, MJPEG
    streams), `oxideav-opus` (Opus decode/encode, `opus` feature) — always
    `default-features = false` to skip oxideav-core — and later other oxideav codec crates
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
- Behaviour/API shape: `../spice-go`. Known Go bugs are listed in `README.md`
  ("Differences from the Go library"). Do not port them.

## Known limitations / follow-ups

- **Upstream asks:**
  - `compcol`: make the LZ4 `decode_block_append` (decode with a prefix
    dictionary) public, so `codec/lz4.rs` can drop its literal-splice
    workaround in `decode_linked_block`.
  - `oxideav-mjpeg`: fall back to the Annex K default Huffman tables for
    DHT-less MJPEG frames; `codec/jpeg.rs` injects them today.
- VP9 / H.265: `oxideav-vp9` 0.0.15 and `oxideav-h265` 0.0.19 decode
  bit-exact against ffmpeg but hard-depend on oxideav-core; wire them (as
  `vp9` / `h265` features, like `vp8`) once they gain a `registry` feature.
  They also lack a frame-size cap; h265 needs a flush per access unit.
- H.264: `oxideav-h264` 0.1.13 drifts with multi-slice + deblocking streams,
  buffers output to the level DPB size, prints to stderr, and needs
  oxideav-core. Passed through until fixed.
- The GLZ dictionary (and pixmap cache) is per display channel: each display
  channel announces its own ids in `DISPLAY_INIT` instead of sharing one
  dictionary across channels.
- Sub-channels are not reconnected after they are lost (only reported as
  `Event::ChannelClosed`); losing the main channel closes the session.
- Vector glyphs in `DRAW_TEXT` are unsupported (reported as
  `Event::MessageError`); raster glyphs work.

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
