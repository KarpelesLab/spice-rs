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

## Design principles

- **One crate, pure Rust, `#![forbid(unsafe_code)]`.** No C libraries and no
  `-sys` crates.
- **Few, pure-Rust dependencies.** [`purecrypto`](https://crates.io/crates/purecrypto)
  provides RSA-OAEP ticket auth. [`oxideav`](https://github.com/KarpelesLab/oxideav)
  crates handle media decoding (JPEG / MJPEG, Opus, VP8).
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

## Features

| Area | spice-rs | Go upstream |
|---|---|---|
| Link | Ticket auth (RSA-OAEP), mini header, full multi-word capability negotiation | Ticket auth, mini header |
| Channels | Every listed channel of every id (multi-head) | Display / cursor id 0 only |
| Display surfaces | All surfaces and formats (`32_xRGB`, `32_ARGB`, `16_555`, `16_565`, `8_A`, `1_A`), clipping, `MARK` / `RESET` / `MODE` | Partial |
| Draw commands | All of them: `FILL`, `COPY` (with scaling), `OPAQUE`, `BLEND`, `BLACKNESS` / `WHITENESS` / `INVERS`, `TRANSPARENT`, `ALPHA_BLEND`, `ROP3`, `STROKE`, `TEXT` (raster glyphs), every `COMPOSITE` operator, `COPY_BITS` | `FILL`, `COPY` |
| Image encodings | QUIC (all types), LZ (all formats), GLZ, ZLIB_GLZ, LZ4, JPEG, JPEG_ALPHA, all bitmap formats, `SURFACE` | LZ RGB32 / RGBA, QUIC RGB32, JPEG, JPEG_ALPHA, 32-bit bitmaps |
| Caches | Pixmap cache (lossy / lossless), palette cache, GLZ dictionary | Partial |
| Video streams | MJPEG and VP8 (`vp8` feature, default on) decoded and drawn at their presentation time, with stream reports; VP9 / H.264 / H.265 frames passed to the embedder; preferred codec / compression | ✘ |
| Inputs | Scancodes (incl. `E0` keys, Pause), modifiers and LED state, client and server mouse modes, all 7 buttons, wheel, motion flow control | Client mouse mode, keyboard |
| Cursor | Every type (`ALPHA`, `MONO`, `COLOR4`…`COLOR32`), cache, position, hide | Alpha only |
| Clipboard (vdagent) | Grab / request / release, selections, grab serial, blocking `request_clipboard` | Basic, broken selection byte |
| Monitors | Multi-monitor `MONITORS_CONFIG` with positions, server monitor layout reported | ✔ |
| Audio playback / record | Opus decoded and encoded in-crate (`opus` feature, default on, `oxideav-opus`), or raw PCM; Opus pass-through opt-in; volume, mute, latency, record pull source, jitter buffer helper; no device | PortAudio + libopus |
| File transfer | vdagent `FILE_XFER` on the main channel, any `Read` source, progress, cancel, detailed errors | Broken |
| Port channels | Named byte pipes (`spiceport`), LZ4 `COMPRESSED_DATA` | ✘ |
| WebDAV folder sharing | Client-side connection mux; you bring the WebDAV server | ✘ |
| Diagnostics | Typed `Event`s through `EventHandler`, no logging dependency | `log.Printf` |

## Not supported

- USB redirection
- Smartcard
- SASL authentication
- Seamless migration (migration messages are reported as events)
- GL scanout (`GL_SCANOUT` is never advertised)
- Audio / video device I/O and any GUI, by design
- Decoding of VP9, H.264 and H.265 video streams. Frames are passed through
  to your handlers (and only advertised to the server if you say you decode
  them). MJPEG and VP8 are decoded in-crate. VP9 and H.265 decode bit-exact
  with `oxideav-vp9` / `oxideav-h265` but are not wired yet because those
  crates cannot drop `oxideav-core`; H.264 waits on a multi-slice deblocking
  fix in `oxideav-h264`.

## Differences from the Go library

The Go code defines the intended behaviour and API shape, but the wire format
was taken from the SPICE protocol definitions. These Go bugs and gaps are fixed here:

- **File transfer** used the WebDAV channel and a `u32` size. spice-rs speaks
  vdagent `FILE_XFER_START` / `STATUS` / `DATA` on the main channel with a
  `u64` size.
- **Agent message reassembly** was broken: it checked the length before
  appending a chunk and compared the size against a length that included the
  header. spice-rs reassembles messages split over any number of `AGENT_DATA`
  messages, and several messages in one `AGENT_DATA`.
- **Clipboard with the selection capability:** Go wrote the format where the
  selection byte belongs.
- **`32BIT` bitmaps** went through the `RGBA` path (and `RGBA` lost its
  alpha). spice-rs decodes `32BIT` as BGRX and `RGBA` with its alpha.
- **`caps_offset`** in the link reply was ignored; Go assumed the
  capabilities follow the fixed part.
- **Capabilities** were only checked in word 0, and only the channel caps
  were intersected. spice-rs negotiates common and channel caps over all
  words.
- **Mouse button mask** was off by one (`1 << button` instead of
  `1 << (button - 1)`).
- **Display and cursor channels with id > 0** were skipped, so multi-head
  guests only showed the first head.
- **`PONG`** echoed the whole `PING` payload, padding included; spice-rs
  echoes only the id and timestamp.
- **Codec coverage:** QUIC RGB16 / RGBA / GRAY (Go only ever passed the
  first of its four test vectors) and the LZ RGB24, RGB16 and palette
  formats were missing.

## License

Licensed under the [MIT License](LICENSE).
