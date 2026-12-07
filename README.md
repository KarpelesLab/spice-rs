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

## Usage

Implement the handler traits you care about (every method has a no-op
default), bundle them in `Handlers` and connect. Callbacks run on the
per-channel reader threads.

```rust,no_run
use std::sync::{Arc, Mutex};
use std::time::Duration;

use spice::Pixmap;
use spice::client::{Client, TcpConnector};
use spice::handler::{DisplayHandler, Handlers};
use spice::wire::types::Rect;

/// Keeps a copy of the latest primary-surface frame.
#[derive(Default)]
struct Frame(Mutex<Option<Pixmap>>);

impl DisplayHandler for Frame {
    fn invalidate(&self, _display: u8, surface_id: u32, pixels: &Pixmap, _area: Rect) {
        if surface_id == 0 {
            // `pixels` is the whole surface (BGRA); `_area` is what changed.
            *self.0.lock().unwrap() = Some(pixels.clone());
        }
    }
}

fn main() -> spice::Result<()> {
    let frame = Arc::new(Frame::default());
    let handlers = Handlers::new().with_display(frame.clone());
    let client = Client::connect(TcpConnector::new("127.0.0.1:5900"), "password", handlers)?;

    client.wait_closed(Some(Duration::from_secs(5))); // let some frames arrive
    if let Some(p) = frame.0.lock().unwrap().as_ref() {
        let rgba = p.to_rgba(); // tightly packed RGBA, ready for an image encoder
        println!("{}x{} frame, {} bytes", p.width, p.height, rgba.len());
    }
    client.close();
    Ok(())
}
```

### Examples

The [`examples/`](examples) directory has small command-line tools that use
only `std` and this crate:

```sh
# Session id, channels, mouse modes, VM name/UUID, agent presence.
cargo run --example info -- 127.0.0.1:5900 --password secret

# Wait for the first full frame and save it as a binary PPM.
# --wait-nonblack waits until a non-black pixel appears instead.
cargo run --example screenshot -- 127.0.0.1:5900 --out shot.ppm --timeout 30

# Print the guest clipboard text whenever the guest copies (needs spice-vdagent).
cargo run --example clipboard -- 127.0.0.1:5900
```

To try them against a local QEMU without a guest image (SeaBIOS draws its
text screen on the QXL display):

```sh
qemu-system-x86_64 -nodefaults -vga qxl -display none -m 256 \
    -spice port=5900,addr=127.0.0.1,disable-ticketing=on
```

The `Interop` CI workflow runs these examples against QEMU on every push,
with and without a password.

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
