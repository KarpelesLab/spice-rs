# spice-rs

[![CI](https://github.com/KarpelesLab/spice-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/KarpelesLab/spice-rs/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/spice-rs.svg)](https://crates.io/crates/spice-rs)
[![docs.rs](https://img.shields.io/docsrs/spice-rs)](https://docs.rs/spice-rs)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A **pure-Rust**, **GUI-less** client library for the
[SPICE](https://www.spice-space.org/) remote display protocol used by QEMU and
libvirt. It is a port of the Go library
[Shells-com/spice](https://github.com/Shells-com/spice).

The library connects, authenticates, speaks every channel it supports and
decodes what the server sends (surfaces, cursors, audio frames, clipboard,
agent messages). It hands the results to callbacks you provide. It never opens a
window, an audio device or an input device, so you can use it for headless
automation, screenshotting, recording, proxies or a GUI that you write
yourself.

> **Status:** `0.0.0` — scaffold only. See [PLAN.md](PLAN.md) for the roadmap.

## Design principles

- **One crate, pure Rust, `#![forbid(unsafe_code)]`.** No C libraries and no
  `-sys` crates.
- **Few, pure-Rust dependencies.** [`purecrypto`](https://crates.io/crates/purecrypto)
  provides RSA-OAEP ticket auth. [`oxideav`](https://github.com/KarpelesLab/oxideav)
  crates handle media decoding (JPEG / MJPEG, and later video codecs).
  [`compcol`](https://crates.io/crates/compcol) provides LZ4 and zlib.
  SPICE-specific codecs (QUIC, LZ, GLZ, bitmap) are implemented in-crate.
- **No GUI, no audio device.** Display updates arrive as BGRA surfaces with
  dirty rectangles. Audio arrives as PCM or Opus packets stamped with media
  time. Input is sent through method calls.
- **Blocking I/O on std threads.** There is one reader thread per channel and
  no async runtime. Your code supplies the transport through a `Connector`, so
  TCP, TLS, Unix sockets and custom tunnels all work.
- **Untrusted input is untrusted.** Every server-supplied length and offset is
  bounds-checked. Codecs are fuzzed.

## Planned feature set

| Area | Go upstream | spice-rs target |
|---|---|---|
| Link / ticket auth / mini-header | ✔ | ✔ |
| Display (primary surface, LZ/QUIC/JPEG) | partial | all surfaces, all image codecs, caches |
| Video streams | ✘ | MJPEG decoded; other codecs passed through |
| Inputs (client mouse mode, keyboard) | ✔ | + server mouse mode, wheel, LEDs |
| Cursor | alpha only | all cursor types + cache |
| Clipboard (vdagent) | ✔ | ✔ |
| Monitor config / resize | ✔ | ✔ multi-monitor |
| Audio playback / record | PortAudio + Opus | PCM / Opus frames to the caller (no device) |
| File transfer | ✘ (broken) | vdagent `FILE_XFER` on the main channel |
| WebDAV folder sharing, USB, smartcard | ✘ | later / out of scope |

## License

Licensed under the [MIT License](LICENSE).
