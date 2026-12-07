//! A pure-Rust, GUI-less client library for the SPICE remote display protocol.
//!
//! This crate is a port of the Go library
//! [`github.com/Shells-com/spice`](https://github.com/Shells-com/spice). It
//! speaks the protocol and decodes what the server sends — surfaces, cursors,
//! audio frames, clipboard and agent traffic — and hands the results to
//! caller-supplied handlers. It never opens a window, a sound device or an
//! input device: rendering and I/O belong to the embedding application.
//! Typical uses are headless automation, screenshotting, recording, proxies
//! and custom front-ends.
//!
//! # Getting started
//!
//! Implement the [`handler`] traits you need (every method has a
//! no-op default), bundle them in [`Handlers`](handler::Handlers) and call
//! [`Client::connect`](client::Client::connect) with a
//! [`Connector`](client::Connector):
//!
//! ```no_run
//! use std::sync::{Arc, Mutex};
//! use std::time::Duration;
//!
//! use spice::Pixmap;
//! use spice::client::{Client, TcpConnector};
//! use spice::handler::{DisplayHandler, Handlers};
//! use spice::wire::types::Rect;
//!
//! /// Keeps a copy of the primary surface of display channel 0.
//! #[derive(Default)]
//! struct Screen(Mutex<Option<Pixmap>>);
//!
//! impl DisplayHandler for Screen {
//!     fn invalidate(&self, display: u8, surface_id: u32, pixels: &Pixmap, _area: Rect) {
//!         if display == 0 && surface_id == 0 {
//!             *self.0.lock().unwrap() = Some(pixels.clone());
//!         }
//!     }
//! }
//!
//! let screen = Arc::new(Screen::default());
//! let handlers = Handlers::new().with_display(screen.clone());
//! let client = Client::connect(TcpConnector::new("127.0.0.1:5900"), "password", handlers)?;
//!
//! client.wait_closed(Some(Duration::from_secs(2))); // let frames arrive
//! if let Some(p) = screen.0.lock().unwrap().as_ref() {
//!     let rgba = p.to_rgba(); // tightly packed RGBA
//!     println!("{}x{}, {} bytes", p.width, p.height, rgba.len());
//! }
//! if let Some(inputs) = client.inputs() {
//!     inputs.key_press(spice::wire::msg::inputs::scancode::ENTER)?;
//! }
//! client.close();
//! # Ok::<(), spice::Error>(())
//! ```
//!
//! # Modules
//!
//! | module | contents |
//! |--------|----------|
//! | [`client`] | Blocking runtime: [`Client`](client::Client), [`Connector`](client::Connector) / [`TcpConnector`](client::TcpConnector), [`Inputs`](client::Inputs), ports, media clock, jitter buffer |
//! | [`handler`] | Callback traits the embedder implements, [`Handlers`](handler::Handlers), diagnostic [`Event`](handler::Event)s |
//! | [`wire`] | Sans-I/O protocol core: bounds-checked reader/writer, constants and capabilities, link handshake, framing, typed messages per channel |
//! | [`codec`] | Pure image decoders: QUIC, LZ, GLZ, LZ4, JPEG, zlib, raw bitmaps |
//! | [`image`] | Image descriptor dispatch, pixmap / palette caches, GLZ dictionary |
//! | [`canvas`] | Software rasteriser: surfaces, clipping, raster ops and every SPICE draw command |
//! | [`agent`] | vdagent protocol: chunking and reassembly, tokens, capabilities, clipboard, monitors, file transfer |
//! | [`cursor`] | Cursor shape decoding (all types) and the cursor cache |
//! | [`pixmap`] | [`Pixmap`], the owned BGRA pixel buffer shared by all of the above |
//! | [`error`] | [`Error`], [`LinkError`] and [`Result`] |
//!
//! The lower layers ([`wire`], [`codec`], [`image`], [`canvas`], [`agent`],
//! [`cursor`]) do no I/O and start no threads, so they can be used on their
//! own, for example in a proxy or a protocol analyser.
//!
//! # Threading model
//!
//! I/O is blocking and uses std threads; there is no async runtime. Each
//! channel connection gets one reader thread, which parses messages, updates
//! the channel state and calls the handlers, so calls for one channel are
//! sequential while different channels may call concurrently (handlers are
//! `Send + Sync`). Writes go through a per-channel mutex and may come from
//! any thread. A display channel also runs a timer thread that draws queued
//! MJPEG frames at their presentation time, and an active recording pulls
//! from the embedder's [`AudioSource`](handler::AudioSource) on its own
//! thread.
//!
//! [`Client`](client::Client) is cheap to clone (an `Arc` inside) and may be
//! used from any thread, including from inside handlers, except that a
//! handler must not call [`Client::close`](client::Client::close) and then
//! wait for its own thread to exit. Handlers should return quickly: a slow
//! handler stalls its channel.
//!
//! # Safety and untrusted input
//!
//! The crate is `#![forbid(unsafe_code)]` and has no C or `-sys`
//! dependencies. Everything the server sends is treated as hostile: every
//! length, offset and pointer field is bounds-checked, allocations are capped
//! (message size, image and surface dimensions, caches, queues), and
//! malformed input yields an [`Error`] or an
//! [`Event::MessageError`](handler::Event::MessageError) instead of a panic.
//! The parsers and decoders are fuzzed. SPICE ticket authentication
//! (RSA-1024 OAEP-SHA1) protects only the password: wrap the transport in
//! TLS (in your [`Connector`](client::Connector)) for anything beyond a
//! trusted network.
//!
//! # Capabilities
//!
//! There are no cargo features: everything below is always built.
//!
//! - **Link:** ticket authentication, mini header, full capability
//!   negotiation; channels of every id are connected.
//! - **Display:** all surfaces and formats, every draw command (including
//!   `STROKE`, raster `TEXT` and all `COMPOSITE` operators), image caches,
//!   all image encodings (QUIC, LZ, GLZ, ZLIB_GLZ, LZ4, JPEG, JPEG_ALPHA,
//!   bitmaps), monitor layout, preferred compression.
//! - **Video streams:** MJPEG decoded and drawn on schedule, with stream
//!   reports. VP8, VP9, H.264 and H.265 are passed through to
//!   [`DisplayHandler::stream_frame`](handler::DisplayHandler::stream_frame)
//!   if the embedder declares it can decode them.
//! - **Inputs:** keyboard (scancodes, modifiers / LEDs), client and server
//!   mouse modes, all buttons and the wheel.
//! - **Cursor:** every cursor type, the cursor cache, position updates.
//! - **Audio:** playback and record with Opus decoded / encoded in-crate
//!   (`opus` feature, on by default, via `oxideav-opus`) so handlers always
//!   see PCM, or raw Opus passed through when the embedder opts in; volume,
//!   mute, latency; an optional
//!   [`JitterBuffer`](client::JitterBuffer).
//! - **Agent:** clipboard (with selections), monitor configuration, file
//!   transfer from any [`Read`](std::io::Read) source.
//! - **Port channels:** named byte pipes to guest chardevs, and the client
//!   side of WebDAV folder sharing (connection demultiplexing; the WebDAV
//!   server is the embedder's).
//!
//! Not supported: USB redirection, smartcard, SASL, seamless migration, GL
//! scanout, and decoding of VP9 / H.264 / H.265 in-crate (frames are passed
//! through to the embedder). MJPEG and VP8 (`vp8` feature) are decoded.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod agent;
pub mod canvas;
pub mod client;
pub mod codec;
pub mod cursor;
pub mod error;
pub mod handler;
pub mod image;
pub mod pixmap;
pub mod wire;

pub use error::{Error, LinkError, Result};
pub use pixmap::Pixmap;
