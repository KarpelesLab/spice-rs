# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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
