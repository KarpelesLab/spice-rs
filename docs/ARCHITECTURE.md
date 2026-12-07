# spice-rs architecture

spice-rs is a port of [Shells-com/spice](https://github.com/Shells-com/spice)
(local checkout: `../spice-go`) to a GUI-less Rust library. The Go code shows
the intended behaviour and API shape. The wire format comes from the protocol
definitions, **not** from Go (see [Sources of truth](#sources-of-truth)).

## Layout

The crate is layered. Everything below `client/` is sans-I/O: no sockets, no
threads, pure functions or explicit state machines that can be unit-tested
and fuzzed in isolation.

```
src/
  lib.rs          crate docs, re-exports (Error, LinkError, Result, Pixmap)
  error.rs        Error enum, LinkError newtype, Result alias
  pixmap.rs       Pixmap: owned top-down BGRA buffer with stride
  wire/           sans-I/O protocol core
    reader.rs     bounds-checked little-endian cursor; pointer fields resolved
                  against the message start with bounds checks
    writer.rs     little-endian message builder
    consts.rs     channel types, message ids, caps and other wire enums
                  (wire_enum! / wire_flags! newtypes), the Caps bitset
    link.rs       SpiceLinkMess / SpiceLinkReply, RSA-OAEP ticket, caps negotiation
    header.rs     full and mini data headers, sub-message lists, size limit
    types.rs      Rect, Point, Clip, Brush, QMask, Head, ChannelWait, ...
    msg/          typed parse/serialize per channel: common, main, display,
                  inputs, cursor, playback, record, port
  codec/          pure decoders, &[u8] -> Pixmap or bytes
    quic.rs lz.rs glz.rs lz4.rs (compcol) jpeg.rs (oxideav-mjpeg)
    inflate.rs (compcol zlib) bitmap.rs
  image/          image descriptor dispatch, ImageCache, PaletteCache,
                  GlzDictionary, ImageDecoder (per display channel)
  canvas/         software rasteriser (port of canvas_base.c / sw_canvas.c):
                  Surface, Canvas, clip/region, rop3, every draw command,
                  stroke, text, pixman composite operators, scaling
  cursor.rs       CursorShape decoding (all types) and CursorCache
  agent/          vdagent: framing, chunking/reassembly, tokens, caps,
                  clipboard state, monitors, file transfer manager
  handler.rs      callback traits the embedder implements, Handlers, Event
  client/         blocking runtime
    connector.rs  Connector trait, ChannelStream, TcpConnector
    conn.rs       per-channel connection: link, reader thread, writer mutex,
                  ack window, ping, common messages, ChannelHandler trait
    session.rs    shared session state, channel registry, thread bookkeeping
    mod.rs        Client, ClientConfig, the ChannelSpec registry
    main.rs display.rs inputs.rs cursor.rs playback.rs record.rs port.rs
    clock.rs      MediaClock (server mm_time + local Instant)
    jitter.rs     JitterBuffer, optional mm_time scheduler for audio
```

## Key API decisions

- **Transport.** The embedder supplies a
  `trait Connector: Send + Sync { fn connect(&self, channel: ChannelType, id: u8) -> io::Result<ChannelStream>; }`
  (any matching closure also implements it). It replaces the Go
  `SpiceConnect(compress bool)`; the channel type lets a transport choose
  options per channel (Shells' transport compresses the display channel).
  A `ChannelStream` is a boxed `Read` half, a boxed `Write` half and an
  optional *closer* that unblocks a reader stuck in `read` on shutdown.
  `TcpConnector` and `ChannelStream::from_tcp` cover plain TCP (`try_clone`
  for the split, `shutdown(Both)` as closer, `TCP_NODELAY`). TLS is the
  embedder's job: wrap the stream in the connector. No TLS dependency.
- **Channel plug-ins.** Each sub-channel module exports a `ChannelSpec`
  (`channel_type`, a `caps` function computing the caps to offer from the
  session/handlers, and a `create` function building the channel's
  `ChannelHandler` once linked). `client::CHANNELS` is the registry: a
  channel listed by the server is connected only if it has a spec there,
  otherwise it is reported as `Event::ChannelSkipped`.
  `client::CHANNEL_FILTERS` lists opt-in channel types with a predicate
  (port and WebDAV channels connect only if the matching handler is
  registered). Channels of **every** id are connected (Go skipped
  display/cursor ids > 0).
- **Callbacks, not a driver god-object.** The Go `Driver` mixed display,
  input wiring, cursor and clipboard. Here it is split into
  `DisplayHandler`, `CursorHandler`, `AudioHandler` (+ `AudioSource` for
  record), `ClipboardHandler`, `FileTransferHandler`, `AgentHandler`,
  `PortHandler`, `WebdavHandler` (+ `WebdavConnection`) and `EventHandler`,
  bundled in `Handlers`. Every method has a no-op default. Handlers are
  `Send + Sync`, receive borrowed data and are called from the channel
  reader threads.
- **Capabilities follow the handlers.** Codecs the client cannot decode
  itself (VP9/H.264/H.265; MJPEG and VP8 are built in) are advertised only if the embedder's
  handler says it decodes them, so the default handler always receives
  something usable (MJPEG). Opus is decoded/encoded in-crate with the
  `opus` feature (default on), so audio handlers get PCM unless they opt in
  to raw Opus pass-through; without the feature Opus is only offered on
  opt-in.
- **Pixel format.** Surfaces and decoded images are `Pixmap`s: top-down
  `Vec<u8>` in SPICE's native `B, G, R, A/X` order with a stride, no
  per-pixel conversion on the hot path. `Pixmap::to_rgba` converts for
  embedders that need RGBA. `DisplayHandler::invalidate` gets
  `(display, surface_id, &Pixmap, dirty Rect)` after each draw op.
- **Client handle.** `Client::connect(connector, password, handlers)`
  (or `connect_with_config` with a `ClientConfig`) blocks until the main
  channel is linked and the channel list has arrived, then connects the
  sub-channels, like Go `New`. `Client` is cheap to clone (`Arc` inside).
  The control surface is `client.inputs()`, `set_monitors`, `update_view`,
  `clipboard_grab` / `clipboard_release` / `request_clipboard`, `send_file`
  / `cancel_file`, `port` / `ports`, `set_playback_mute`, `close` and
  `wait_closed`.
- **Errors.** One crate `Error` enum (`Io`, `Link(LinkError)`, `Auth`,
  `Protocol`, `Codec`, `Unsupported`, `Closed`, `Timeout`;
  `#[non_exhaustive]`) because link and codec errors need to be matched on.
  Never panic on server input. A failing draw command or message is
  reported as `Event::MessageError` and the channel keeps going.
- **Logging.** No `log` dependency. Diagnostics (notify messages, unknown
  messages, decode failures, channel lifecycle) are typed `Event`s sent to
  `EventHandler::on_event`, replacing Go's `log.Printf`.
- **Wire enums.** `#[repr(transparent)] pub struct X(pub uN)` with
  associated consts, generated by the `wire_enum!` / `wire_flags!` macros in
  `wire/consts.rs`, not Rust `enum`s: unknown values from newer servers
  round-trip instead of being parse errors. Message ids are per channel and
  direction (`DisplayMsg`, `InputsMsgc`, ...).
- **Dependencies.** `purecrypto` (RSA-OAEP ticket auth), `oxideav-mjpeg`
  (JPEG, JPEG_ALPHA, MJPEG streams), `oxideav-opus` (Opus, optional `opus`
  feature), `oxideav-vp8` (VP8 streams, optional `vp8` feature), `compcol` (LZ4, zlib); oxideav crates with
  `default-features = false` so `oxideav-core` is never pulled in.
  SPICE-specific codecs (QUIC, LZ, GLZ, bitmap) are in-crate. Nothing else.

## Sources of truth

- Message layouts: `../spice-research/spice-common/spice.proto` and
  `../spice-research/spice-protocol/spice/{protocol.h,enums.h,vd_agent.h}`
- Codecs: `../spice-research/spice-common/common/` (`quic.c`,
  `lz_decompress_tmpl.c`, `canvas_base.c`, ...) and the server encoders in
  `../spice/server/` (GLZ, LZ4)
- Other clients: `../spice-research/spice-html5`, `../shells-spice`,
  spice-gtk (stream reports, MJPEG scheduling)
- Server behaviour: `../spice`
- Behaviour / API shape: `../spice-go`. Its known bugs are listed in the
  README ("Differences from the Go library"); do not port them.

## Go → Rust map

| Go | Rust |
|---|---|
| `client.go` `Client`, `New`, `Connector` | `client/mod.rs` `Client::connect`, `client/connector.rs` |
| `Driver` interface | `handler.rs` (split traits) |
| `conn.go` `SpiceConn` | `wire/{link,header}.rs` + `client/conn.rs` |
| `ch-main.go` | `client/main.rs` + `agent/` |
| `ch-display.go`, `primitives.go` | `client/display.rs`, `canvas/`, `wire/types.rs`, `wire/msg/display.rs` |
| `image.go`, `bitmap.go`, `lz.go`, `quic/` | `image/`, `codec/*` |
| `ch-inputs.go` / `ch-cursor.go` | `client/inputs.rs` / `client/cursor.rs`, `cursor.rs` |
| `ch-playback.go`, `ch-record.go`, `timebuffer.go` | `client/{playback,record}.rs`, `client/jitter.rs` |
| `MediaTime` / `MediaTill` | `client/clock.rs` `MediaClock` |
| `ch-webdav.go` | `agent/file_xfer.rs` (file transfer, correct protocol) and `client/port.rs` (WebDAV channel) |
| `error.go`, `const.go`, `types.go`, `caps.go` | `error.rs`, `wire/consts.rs`, `wire/types.rs` |

## Testing

- **Unit tests** live in `#[cfg(test)] mod tests` at the bottom of each file
  (or a sibling `tests.rs` for the canvas and image modules): golden byte
  vectors for messages and the link, synthetic draw sequences against
  expected framebuffers, codec round-trips and edge cases.
- **Codec fixtures** are in `testdata/` (checked out with `-text`), each
  produced by the reference implementation:
  - `testdata/quic/`: the Go repository's QUIC corpus; the expected `.bgra`
    outputs come from spice-common's `quic_decode` via the harness
    `testdata/quic/quicdec.c`.
  - `testdata/lz/`: inputs encoded with spice-common's `lz_encode` and
    decoded with its `lz_decode` by `testdata/lz/lzgen.c` (build
    instructions in the file header).
  - `testdata/jpeg/`: JPEG files with their `djpeg -dct int` decodes,
    including a DHT-less MJPEG-style frame.
- **Integration tests** (`tests/client_*.rs`, `tests/link.rs`) drive the
  real client against the mock server in `tests/common/mod.rs`: a
  `TcpListener` on `127.0.0.1:0` doing the real link handshake with an
  RSA-1024 key, scripted per channel, plus a fake vdagent and a recording
  handler.
- **Robustness:** `tests/robustness.rs` feeds mutated seeds and random bytes
  through byte-driven drivers (`tests/robustness/drivers.rs`) covering every
  untrusted-input surface, under plain `cargo test`. The cargo-fuzz targets
  in `fuzz/` (a separate workspace, not published) reuse the same drivers,
  so a fuzz crash reproduces under `cargo test` and vice versa. The `Fuzz`
  workflow runs them weekly, seeded with
  `SPICE_FUZZ_WRITE_SEEDS=fuzz/corpus cargo test --test robustness write_seed_corpus`.
- **Interop:** the `Interop` workflow starts QEMU (`-vga qxl`, a diskless VM
  whose SeaBIOS screen gives a non-black frame) with and without a ticket,
  runs the `info` and `screenshot` examples against it (waiting for a
  non-black frame), and checks that a wrong password fails the link with
  `PERMISSION_DENIED`.
