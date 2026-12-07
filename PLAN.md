# spice-rs roadmap

This is a port of [Shells-com/spice](https://github.com/Shells-com/spice) (local
checkout: `../spice-go`) to a GUI-less Rust library. The Go code shows the
intended behaviour and API shape. The wire format comes from the protocol
definitions, **not** from Go:

- `../spice-research/spice-common/spice.proto` — every message layout
- `../spice-research/spice-protocol/spice/{protocol.h,enums.h,vd_agent.h}`
- `../spice-research/spice-common/common/{quic.c,lz_decompress_tmpl.c,...}` — codecs
- `../spice-research/spice-html5`, `../shells-spice` — other client implementations
- `../spice` — the server, for behaviour questions

Status key: `[ ]` todo · `[~]` in progress · `[x]` done. Each phase should land
as one or more self-contained PRs with tests. Phases 2 and 3 can run in
parallel with phase 1. Phases 4 to 8 depend on phase 3.

---

## Architecture

```
src/
  lib.rs            re-exports, crate docs
  error.rs          Error enum (Io, Link(LinkError), Protocol(&'static str), Auth, Codec)
  wire/             sans-I/O protocol core, no threads, no sockets
    reader.rs       bounds-checked LE cursor (u8/u16/u32/u64, slices, ptr-at-offset)
    writer.rs       LE message builder
    consts.rs       channel types, message ids, caps (newtypes: `struct MsgType(pub u16)`)
    link.rs         SpiceLinkMess / SpiceLinkReply / auth, caps negotiation
    header.rs       full header vs mini header, sub-list handling
    types.rs        Rect, Point, Point16, Clip, Brush, QMask, Ropd, DisplayBase, ...
    msg/            typed parse/serialize per channel (main, display, inputs, cursor,
                    playback, record, port) — one enum per direction
  codec/            pure functions: &[u8] -> pixels, fuzzable, no protocol state
    quic.rs  lz.rs  glz.rs  lz4.rs (compcol)  jpeg.rs (oxideav-mjpeg)  inflate.rs (compcol)  bitmap.rs
  image.rs          SpiceImage descriptor dispatch + ImageCache / PaletteCache / GlzDictionary
  canvas/           software rasteriser: Surface (BGRA), clip, rop, draw ops, copy_bits
  agent/            vdagent: message framing/chunking, tokens, caps, clipboard, monitors, file xfer
  client/           blocking runtime
    connector.rs    trait Connector
    conn.rs         per-channel connection: handshake, reader thread, writer mutex, ack window, ping
    main.rs display.rs inputs.rs cursor.rs playback.rs record.rs port.rs
    clock.rs        media-time clock (mm_time + local Instant)
  handler.rs        callback traits the embedder implements
```

### Key API decisions

- **Transport.** The trait is
  `trait Connector: Send + Sync { fn connect(&self, ch: ChannelType, id: u8) -> io::Result<(Box<dyn Read + Send>, Box<dyn Write + Send>)>; }`.
  It replaces the Go `SpiceConnect(compress bool)`, and the channel type lets
  Shells' transport choose compression per channel. A ready-made `TcpConnector`
  is included (using `try_clone` for the split). TLS is the embedder's job.
  They can wrap their stream with purecrypto TLS. We do not add a dependency
  for it.
- **Callbacks, not a driver god-object.** The Go `Driver` mixes display, input
  wiring, cursor and clipboard. We split it into `DisplayHandler`,
  `CursorHandler`, `ClipboardHandler`, `AudioHandler`, `AgentHandler` and
  `FileTransferHandler`. Every method has a no-op default, so an embedder
  implements only what it needs. Handlers are `Send + Sync` and receive
  borrowed data.
- **Pixel format.** Surfaces are `Vec<u8>` BGRA (the native SPICE 32-bit
  layout, `B,G,R,X/A`) with a stride. We do not convert per pixel on the hot
  path, and we provide a helper to produce RGBA. The display callback gets
  `(surface_id, &Surface, dirty: Rect)` after each draw op, and also on
  `MARK` / `invalidate`.
- **Client handle.** `Client::connect(connector, password, handlers) -> Result<Client>`
  blocks until main is up and the channel list has arrived, then connects the
  sub-channels, like Go `New`. `Client` is cheap to clone (`Arc` inside).
  `client.inputs()`, `client.set_monitors(..)`, `client.clipboard_*()`,
  `client.send_file(..)` and `client.close()` are the control surface.
- **Errors.** Use a crate `Error` enum, not `io::Error` everywhere, because
  link errors and codec errors need to be matched on. Never panic on server
  input.
- **Logging.** No `log` dependency. Diagnostics go through an optional
  `fn on_event(&self, Event)` on the handler (notify messages, unknown message
  types, decode failures), which replaces Go's `log.Printf` calls.
- **Wire enums.** Use `#[repr(transparent)] pub struct X(pub u16)` with
  associated consts, not Rust `enum`s. Unknown values from newer servers must
  not be parse errors.

---

## Phase 0 — scaffold `[x]`

- [x] Cargo manifest (edition 2024, MSRV 1.95, version 0.0.0)
- Dependency policy: `purecrypto` (auth), `oxideav-*` (JPEG/MJPEG and other media), `compcol` (LZ4, zlib). SPICE-specific codecs (QUIC, LZ, GLZ, bitmap) are in-crate.
- [x] CI (fmt, clippy `-D warnings`, test on linux/mac/windows, MSRV, docs), release-plz, dependabot
- [x] README, CHANGELOG, LICENSE (E Shells 2021 + Karpelès Lab 2026), SECURITY.md
- [x] QUIC test corpus copied from Go (`testdata/quic/`)

## Phase 1 — wire core & link (Go: `conn.go`, `const.go`, `types.go`, `error.go`, `caps.go`, `primitives.go`)

- [x] `wire::reader`/`writer`: checked cursor; `ptr`-style fields (offset from message start) resolved with bounds checks
- [x] Constants: channel types, common msgs, per-channel msg ids, all caps from `enums.h`/`spice.proto`
- [x] Link: build `SpiceLinkMess` (magic `REDQ`, 2.2, conn id, caps); parse `SpiceLinkReply` (error, 162-byte SPKI, caps). Read caps **at `caps_offset`**; Go ignores the offset.
- [x] Add the `purecrypto` dependency (spec in the `Cargo.toml` comment)
- [x] Auth: `RsaPublicKey::from_spki_der` + `encrypt_oaep::<Sha1>` with an OS RNG. Truncate or reject a password longer than the OAEP limit (86 bytes). Read the 4-byte link result.
- [x] Caps negotiation: common caps (MINI_HEADER, AUTH_SPICE, PROTOCOL_AUTH_SELECTION) and the per-channel intersection. Fix Go: it only ANDs channel caps and checks only word 0.
- [x] Framing: full header (serial u64, type u16, size u32, sub_list u32) and mini header (type u16, size u32). Bounds-checked sub-message lists. Max message size limit (configurable, default 10 MiB as in Go). Outgoing serial counter.
- [x] Common message handling in `conn` (sans-I/O `wire::msg::common::CommonState` done; wiring is phase 3): SET_ACK → ACK_SYNC + ack window; PING → PONG (echo id + timestamp, not the payload); NOTIFY → event; DISCONNECTING; WAIT_FOR_CHANNELS (honour or ignore with an event); MIGRATE* → event/unsupported
- [x] Tests: golden byte vectors for link mess/reply; a mock server over `TcpListener` on 127.0.0.1:0 with a real RSA-1024 key (purecrypto keygen in the test) doing the full handshake

## Phase 2 — image codecs (Go: `lz.go`, `quic/`, `bitmap.go`, `image.go`)

Pure functions. Each gets unit tests and later a fuzz target. Output is BGRA.

- [x] QUIC (port Go `quic/`, check against `quic.c`): RGB32, RGBA, RGB24, RGB16, GRAY. All 4 testdata files must pass. Go only enabled test1, so find out why 2–4 fail.
- [x] LZ: RGB32/RGBA/XXXA (ported), plus RGB24, RGB16, PLT1_LE/BE, PLT4_LE/BE, PLT8 (all TODO in Go). Header is big-endian.
- [x] GLZ: LZ variant whose back-references reach into earlier images through a shared window (`GlzDictionary`, keyed by image id, window sized from `DISPLAY_INIT` glz_dictionary_window_size). Advertise in DISPLAY_INIT only once this works.
- [x] ZLIB_GLZ: zlib inflate via `compcol` feeding GLZ
- [x] LZ4 (`SPICE_IMAGE_TYPE_LZ4`): `compcol` LZ4 with SPICE's framing
- [x] JPEG: `oxideav-mjpeg` (no default features) → BGRA. Also used for MJPEG streams.
- [x] JPEG_ALPHA: JPEG + LZ XXXA alpha plane, plus top-down flag
- [x] Bitmap: 1BIT_LE/BE, 4BIT_LE/BE, 8BIT (palette, inline or from cache), 16BIT (555), 24BIT, 32BIT (BGRX — Go wrongly treats it as RGBA), RGBA, 8BIT_A; bottom-up vs TOP_DOWN
- [x] Palette: inline palettes, `PAL_CACHE_ME` / `PAL_FROM_CACHE`, `INVAL_PALETTE` / `INVAL_ALL_PALETTES`
- [x] Image descriptor dispatch, plus `ImageCache` honouring `CACHE_ME`, `FROM_CACHE`, `FROM_CACHE_LOSSLESS`, `CACHE_REPLACE_ME`, `INVAL_LIST`, `INVAL_ALL_PIXMAPS`, and `SURFACE` images (draw from another surface)

## Phase 3 — client runtime & main channel (Go: `client.go`, `ch-main.go`)

- [x] `Connector` trait + `TcpConnector`
- [x] `conn`: reader thread per channel, writer behind a `Mutex`, graceful close (shut down all channels when main drops)
- [x] Main: `MAIN_INIT` (session id, mouse modes, agent, tokens, mm_time), `ATTACH_CHANNELS`, `CHANNELS_LIST`, `MOUSE_MODE` (request client mode when available), `MULTI_MEDIA_TIME`, `NAME`, `UUID`, `AGENT_CONNECTED[_TOKENS]`, `AGENT_DISCONNECTED`, `AGENT_TOKEN`
- [x] Connect sub-channels **for every id** (Go skips display/cursor id > 0). Use the session id from MAIN_INIT in each link.
- [x] Media clock (`clock.rs`): `mm_time()` and `until(mm)` as in Go `MediaTime`/`MediaTill`
- [x] Integration test: mock server serving main + channel list

## Phase 4 — vdagent (Go: `ch-main.go` agent half)

Done: the sans-I/O state machines in `src/agent/`, wired to the main channel (`client::main`) with the handler API.

- [x] Agent message framing: `VDAgentMessage` header (protocol, type, opaque, size). Split outgoing messages into `VD_AGENT_MAX_DATA_SIZE` (2048) chunks. **Reassemble** incoming messages correctly (Go's reassembly is broken: it checks length before appending, and compares size against a length that includes the header).
- [x] Tokens: client→agent tokens gate sending; return server tokens per *SPICE message* received, not per agent message
- [x] `ANNOUNCE_CAPABILITIES` (send and parse, multi-word caps), `REPLY`
- [x] Clipboard: GRAB / REQUEST / CLIPBOARD / RELEASE, with and without the `CLIPBOARD_SELECTION` cap, `CLIPBOARD_GRAB_SERIAL`, `MAX_CLIPBOARD`. Fix Go: `sendClipboard` writes the format where the selection byte belongs. API: a blocking `request_clipboard(sel, fmt, timeout)` plus handler callbacks.
- [x] `MONITORS_CONFIG` (multi-monitor, with position cap), `DISPLAY_CONFIG`
- [x] **File transfer** via `VD_AGENT_FILE_XFER_START` (keyfile `[vdagent-file-xfer]` name/size) → `STATUS` (CAN_SEND_DATA / … / detailed errors) → `DATA` (id u32, **size u64**, data). It is cancellable and reports progress through `FileTransferHandler`. It takes a `Read` source, not just a path. This replaces Go's `ch-webdav.go`, which sent these messages on the wrong channel with a u32 size.
- [x] `GRAPHICS_DEVICE_INFO`, `AUDIO_VOLUME_SYNC`, `CLIENT_DISCONNECTED` — parse and send to `on_event`

## Phase 5 — display channel & canvas (Go: `ch-display.go`)

Done: `canvas/` (surfaces, clip, every draw op except STROKE/TEXT; COMPOSITE without SATURATE, disjoint/conjoint ops or blend modes), `wire::msg::display` (all messages), and `image/`. Remaining: the channel itself wiring these together.

- [x] `DISPLAY_INIT` (cache size, glz window), `PREFERRED_COMPRESSION`, `PREFERRED_VIDEO_CODEC_TYPE`; advertise only caps we implement
- [x] Surfaces: `SURFACE_CREATE` / `SURFACE_DESTROY` for all ids and formats (32_xRGB, 32_ARGB, 16_555, 16_565, 8_A, 1_A). `MODE`, `RESET`, `MARK`.
- [x] Clip (none/rects), applied to every op
- [~] Draw ops (all except STROKE/TEXT): FILL (solid and pattern brush, ropd, mask), COPY (src_area and scaling: nearest/interpolate), OPAQUE, BLEND, BLACKNESS, WHITENESS, INVERS, TRANSPARENT, ALPHA_BLEND, COMPOSITE, ROP3, COPY_BITS. Later: STROKE and TEXT (rare with QXL/virtio; send an event if unsupported).
- [x] `MONITORS_CONFIG` → handler
- [x] Streams: CREATE / DATA / DATA_SIZED / CLIP / DESTROY / DESTROY_ALL / ACTIVATE_REPORT + `STREAM_REPORT`. MJPEG is decoded and blitted via `oxideav-mjpeg`. VP8/VP9/H264/H265 are decoded with the matching oxideav crates once they decode for real (they are scaffolds today), behind cargo features. Until then a codec is only advertised if the embedder registers a `VideoDecoder`.
- [x] `QUALITY_INDICATOR`, GL_SCANOUT/GL_DRAW: ignore (never advertise GL_SCANOUT)
- [x] Tests: synthetic draw sequences against expected framebuffers

## Phase 6 — inputs & cursor (Go: `ch-inputs.go`, `ch-cursor.go`)

Done: `wire::msg::{inputs,cursor}`, scancode helpers, and `cursor.rs` (all shape types plus the cache). Remaining: the channel runtime.

- [x] Inputs: KEY_DOWN/UP (PC XT scancodes, with helpers for extended `E0` keys), KEY_SCANCODE cap, KEY_MODIFIERS both ways (LED state to handler), MOUSE_POSITION (client mode), MOUSE_MOTION (server mode, relative), PRESS/RELEASE with the full button mask (left/middle/right/up/down/side/extra), MOTION_ACK flow control (`SPICE_INPUT_MOTION_ACK_BUNCH`)
- [x] Cursor: INIT / SET / MOVE / HIDE / RESET / TRAIL / INVAL_ONE / INVAL_ALL; cursor cache; types ALPHA, MONO (AND/XOR masks), COLOR4/8/16/24/32; hotspot. Handler gets `CursorImage { w, h, hot_x, hot_y, bgra }` or hidden/position updates.

## Phase 7 — audio (Go: `ch-playback.go`, `ch-record.go`, `timebuffer.go`)

No audio device. Opus is passed through because `oxideav-opus` is still a scaffold on crates.io. Done: `wire::msg::{playback,record,port}`. Remaining: the channel runtime.

- [x] Playback: MODE, START (channels, S16, freq, time), DATA, STOP, VOLUME, MUTE, LATENCY → `AudioHandler`. Raw mode gives `&[i16]` interleaved. Opus mode gives the Opus packet plus the stream params. Advertise the OPUS cap only if the embedder says it can decode, so the default handler always gets PCM.
- [x] Record: START → embedder-provided `AudioSource` (pull model). Send MODE, START_MARK, DATA with mm_time. Raw PCM by default, Opus if the source supplies encoded packets.
- [x] Optional helper: a `JitterBuffer` that schedules fragments by mm_time (port of `timeBuffer`, without PortAudio)
- [x] Client-side mute (Go `SetMute`) becomes "drop DATA before the handler"

## Phase 8 — port / WebDAV channel (later)

- [x] Generic SpiceVMC/port channel: `PORT_INIT` (name, opened), `PORT_EVENT`, DATA both ways, exposed as a byte pipe per port
- [x] WebDAV folder sharing on top of it: the client-side mux of the webdav channel. Serving WebDAV is out of scope; we expose the multiplexed streams and let the embedder bring a server.

## Phase 9 — hardening & release

- [x] Fuzz harness (`fuzz/`, cargo-fuzz, excluded from the package) for framing, link reply, each codec, agent reassembly, display message parsing. Also add a randomized-input robustness test that runs under `cargo test`.
- [~] Interop CI job (`.github/workflows/interop.yml`, awaiting first green run): start QEMU (`-vga qxl -spice port=…,disable-ticketing=on` and a ticketed variant) on ubuntu runners, connect, wait for a non-black frame, and exercise inputs
- [x] Example: `examples/screenshot.rs` (connect, wait for first MARK, write PPM; no image deps)
- [ ] Docs pass (`#![warn(missing_docs)]` already on), CHANGELOG, then let release-plz cut `0.1.0`

## Out of scope (for now)

USB redirection, smartcard, SASL auth, seamless migration, GL scanout,
playback/record device I/O, any GUI.

## Go → Rust map

| Go | Rust |
|---|---|
| `client.go` `Client`, `New`, `Connector` | `client/mod.rs` `Client::connect`, `client/connector.rs` |
| `Driver` interface | `handler.rs` (split traits) |
| `conn.go` `SpiceConn` | `wire/{link,header}.rs` + `client/conn.rs` |
| `ch-main.go` | `client/main.rs` + `agent/` |
| `ch-display.go`, `primitives.go` | `client/display.rs`, `canvas/`, `wire/types.rs` |
| `image.go`, `bitmap.go`, `lz.go`, `quic/` | `image.rs`, `codec/*` |
| `ch-inputs.go` / `ch-cursor.go` | `client/inputs.rs` / `client/cursor.rs` |
| `ch-playback.go`, `ch-record.go`, `timebuffer.go` | `client/{playback,record}.rs`, optional jitter buffer |
| `ch-webdav.go` | `agent/file_xfer.rs` (correct protocol) + phase 8 |
| `error.go`, `const.go`, `types.go`, `caps.go` | `error.rs`, `wire/consts.rs` |
