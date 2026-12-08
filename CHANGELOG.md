# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.1](https://github.com/KarpelesLab/spice-rs/compare/v0.0.0...v0.0.1) - 2026-12-08

### Added

- *(display)* decode VP8 streams in-crate
- *(codec)* VP8 video decoder (oxideav-vp8) behind a default-on vp8 feature
- *(audio)* decode Opus playback and encode Opus record in-crate
- *(codec)* Opus decoder and encoder over oxideav-opus
- *(display)* render DRAW_STROKE and DRAW_TEXT
- *(canvas)* DRAW_STROKE and DRAW_TEXT rendering
- *(display)* schedule MJPEG frames by mm_time, configurable codecs
- *(playback)* session-wide client-side mute
- *(client)* link timeout, per-frame acks and WAIT_FOR_CHANNELS
- *(canvas)* all pixman composite operators
- *(examples)* screenshot, info and clipboard examples
- *(display)* display channel runtime (surfaces, draw ops, image caches, MJPEG streams, reports)
- *(port)* generic port channel and WebDAV mux runtime
- *(cursor)* cursor channel runtime
- *(inputs)* inputs channel runtime with motion flow control
- *(audio)* playback and record channel runtimes
- *(audio)* JitterBuffer helper ordering fragments by mm_time
- *(client)* blocking runtime, main channel, agent glue and handler traits
- *(wire)* main channel message parsing and builders
- *(port)* decompress SpiceVMC COMPRESSED_DATA
- *(canvas)* conversions from wire draw types
- *(image)* image descriptor dispatch with pixmap and palette caches
- *(wire)* spicevmc/port channel messages and mutation test for channel parsers
- *(wire)* playback and record channel messages
- *(cursor)* decode all cursor types and add a bounded cursor cache
- *(wire)* cursor channel messages
- *(wire)* inputs channel messages and XT set-1 scancode helpers
- *(wire)* display channel message parsing and client builders
- *(canvas)* software canvas with surfaces, clipping, rops and draw ops
- *(lz)* LZ decoder for all image types plus XXXA alpha overlay
- *(bitmap)* uncompressed bitmap decoder and Palette type
- *(quic)* QUIC decoder for RGB32/RGB24/RGB16/RGBA/GRAY
- *(glz)* GLZ and ZLIB_GLZ decoder with shared image window
- *(lz4)* SPICE LZ4 image decoder with linked-block history
- *(inflate)* capped zlib decompression via compcol
- *(wire)* link handshake with RSA-OAEP ticket auth and caps negotiation
- *(wire)* data framing, sub-message lists, shared types and common messages
- *(wire)* checked LE reader/writer, protocol constants and Caps bitset
- *(agent)* file transfer over FILE_XFER_START/STATUS/DATA
- *(agent)* clipboard state with grab serials and request matching
- *(agent)* vdagent message types, codec, chunking and reassembly
- *(jpeg)* decode JPEG/MJPEG via oxideav-mjpeg

### Fixed

- *(audio)* clean lint and docs without the opus feature
- *(client)* make TCP reader threads exit on close on Windows
- *(canvas)* report the alpha-cleared text box as damage on xRGB
- *(wire)* count the ack window per frame, not per sub-message
- *(image)* check JPEG frame size against the descriptor before decoding
- *(lz,glz)* don't walk the rows of zero-width images
- *(pixmap)* cap width and height at MAX_PIXELS too
- *(client)* close channel on reader panic, emit skip events outside the session lock
- *(quic)* tighter minimum-input bound before allocating

### Other

- *(deps)* Bump actions/upload-artifact ([#2](https://github.com/KarpelesLab/spice-rs/pull/2))
- *(changelog)* restore preferred compression/codec note
- VP8 decoded in-crate; VP9/H.265/H.264 status
- *(display)* VP8 streams end to end against ffmpeg references
- Opus is decoded/encoded in-crate via oxideav-opus
- *(opus)* oxideav-opus 0.0.17 without default features (no oxideav-core)
- lint and test without default features
- *(fuzz)* codec_opus robustness driver and fuzz target
- remove PLAN.md
- *(changelog)* summarize features under Unreleased
- *(claude)* point to ARCHITECTURE.md, list known limitations
- add docs/ARCHITECTURE.md
- *(readme)* features table, unsupported list, differences from Go
- *(lib)* crate-level documentation
- *(plan)* tick draw ops (stroke, text, composite)
- *(plan)* tick fuzz harness
- *(fuzz)* msg_main target; follow BitmapFmt / lz::ImageType rename
- *(fuzz)* skip >1 Mpx JPEG frames in the jpeg and image drivers
- *(fuzz)* cargo-fuzz harness, robustness sweep and weekly fuzz workflow
- *(plan)* tick phases 5-8 and examples
- README usage section and examples
- QEMU SPICE interop job running the examples
- *(port)* port and WebDAV mux integration tests
- *(audio)* playback/record integration tests against the mock server
- *(plan)* tick phase 3/4 (client runtime, main channel, agent wiring)
- *(client)* mock SPICE server harness and main/agent integration tests
- *(lz4)* use BitmapFmt and bitmap::rgb555_bgra instead of local copies
- *(glz)* reuse lz::ImageType instead of a private constant copy
- *(bitmap)* use wire::consts::{BitmapFmt, BitmapFlags} as the single definition
- *(plan)* tick image dispatch, note round-2 progress
- *(bitmap)* single Palette type, re-exported from wire::types
- *(wire)* fix scancode intra-doc links
- *(wire)* golden, bad-pointer, truncation and mutation tests for display messages
- *(canvas)* per-op pixel tests, clip/overlap/hostile and randomized coverage
- *(plan)* tick round-1 items (wire, codecs, agent)
- module stubs for round 2 (client, handler, image, cursor, per-channel msgs)
- *(quic)* fix intra-doc link, add C reference harness for fixtures
- *(jpeg)* djpeg reference fixtures
- *(claude)* judge dependency status from crates.io releases
- dependency policy — oxideav for media, compcol for LZ4/zlib
- module skeleton, Error and Pixmap shared types

### Added

- Blocking SPICE client: `Client::connect` over any `Connector` (plain TCP
  included; bring your own TLS), ticket authentication, mini header, full
  capability negotiation, every channel of every id.
- Handler traits for display, cursor, audio, clipboard, file transfer,
  agent, port, WebDAV and diagnostic events, each with no-op defaults.
- Display channel: all surfaces and formats, every draw command (including
  `STROKE`, raster `TEXT` and all `COMPOSITE` operators), pixmap / palette
  caches and the GLZ dictionary; surfaces are delivered as BGRA `Pixmap`s
  with dirty rectangles.
- Image decoders: QUIC, LZ, GLZ, ZLIB_GLZ, LZ4, JPEG, JPEG_ALPHA and all
  bitmap formats.
- Video streams: MJPEG and VP8 (`vp8` feature, default on, via `oxideav-vp8`)
  decoded and drawn at their presentation time with stream reports; VP9 /
  H.264 / H.265 frames passed through to the embedder; preferred
  compression and codec settings.
- Inputs: keyboard scancodes and modifiers / LEDs, client and server mouse
  modes, all buttons and the wheel.
- Cursor channel: every cursor type, cursor cache, position updates.
- Audio: playback and record with in-crate Opus decode/encode (`opus` feature, default on, via `oxideav-opus`), raw PCM, or opt-in Opus pass-through; volume, mute
  and latency, plus a `JitterBuffer` helper.
- vdagent: clipboard with selections, multi-monitor configuration, and file
  transfer from any `Read` source with progress and cancellation.
- Port channels as byte pipes, and the client side of WebDAV folder sharing.
- Examples (`info`, `screenshot`, `clipboard`), a fuzzing harness, a
  randomized robustness test and a QEMU interop workflow.
