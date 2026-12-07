//! Byte-driven harnesses over the public parsing / decoding APIs.
//!
//! Each `pub fn` takes an arbitrary byte string, carves it into control
//! values and payloads, and pushes it through one untrusted-input surface.
//! None of them may panic, hang or allocate without bound, whatever the
//! input. They are shared by `tests/robustness.rs` (randomized sweep under
//! `cargo test`) and the cargo-fuzz targets in `fuzz/` (which include this
//! file with `#[path]`), so a fuzz crash reproduces under `cargo test` and
//! vice versa.
//!
//! Besides "no panic", the drivers check a few cheap invariants (decoded
//! pixmaps are well-formed, caches stay within their limits).

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{Cursor as IoCursor, Read, Write};

use spice::Pixmap;
use spice::agent::{
    AgentReceiver, Caps as AgentCaps, ClipboardState, FileXferManager, parse_file_xfer_keyfile,
};
use spice::canvas::{
    self, AlphaFlags, Bitmask, Brush, Canvas, Clip, Composite, CompositeFlags, Mask, Point, Rect,
    Ropd, ScaleMode, SurfaceFormat, Transform,
};
use spice::codec::bitmap::{self, BitmapFmt, Palette};
use spice::codec::glz::GlzDictionary;
use spice::codec::{inflate, jpeg, lz, lz4, quic};
use spice::cursor::{CursorCache, CursorShape};
use spice::image::{Image, ImageDecoder, ImagePayload};
use spice::wire::consts::{ChannelType, CursorType};
use spice::wire::header::{Framing, split_messages};
use spice::wire::link::{self, LinkHeader, LinkParams, LinkReply};
use spice::wire::msg::common::{BaseServerMsg, CommonState};
use spice::wire::msg::cursor::{CursorHeader, CursorServerMsg};
use spice::wire::msg::display::DisplayMessage;
use spice::wire::msg::inputs::InputsServerMsg;
use spice::wire::msg::main::{Init as MainInit, MainClientMsg, MainServerMsg};
use spice::wire::msg::playback::{self, PlaybackServerMsg};
use spice::wire::msg::port::PortServerMsg;
use spice::wire::msg::record::RecordServerMsg;

/// Little-endian byte cursor that never fails: reads past the end yield
/// zeros, so every input maps to some sequence of operations.
pub struct Bytes<'a> {
    data: &'a [u8],
}

impl<'a> Bytes<'a> {
    /// Wraps `data`.
    pub fn new(data: &'a [u8]) -> Self {
        Bytes { data }
    }

    /// `true` once all bytes are consumed.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Takes up to `n` bytes.
    pub fn take(&mut self, n: usize) -> &'a [u8] {
        let (a, b) = self.data.split_at(n.min(self.data.len()));
        self.data = b;
        a
    }

    /// Takes everything left.
    pub fn rest(&mut self) -> &'a [u8] {
        self.take(usize::MAX)
    }

    fn arr<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0u8; N];
        let src = self.take(N);
        out[..src.len()].copy_from_slice(src);
        out
    }

    /// One byte.
    pub fn u8(&mut self) -> u8 {
        self.arr::<1>()[0]
    }

    /// Two bytes, little-endian.
    pub fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.arr())
    }

    /// Four bytes, little-endian.
    pub fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.arr())
    }

    /// Four bytes as `i32`.
    pub fn i32(&mut self) -> i32 {
        i32::from_le_bytes(self.arr())
    }

    /// A length-prefixed chunk (`u16` length, clamped to what is left).
    pub fn chunk(&mut self) -> &'a [u8] {
        let n = self.u16() as usize;
        self.take(n)
    }
}

/// Checks that a decoded pixmap's buffer matches its geometry.
pub fn check_pixmap(p: &Pixmap) {
    let line = p.width as usize * 4;
    assert!(p.stride >= line, "stride {} < {}", p.stride, line);
    assert!(
        p.data.len() >= p.stride * p.height as usize,
        "pixmap {}x{} stride {} has only {} bytes",
        p.width,
        p.height,
        p.stride,
        p.data.len()
    );
}

// ---------------------------------------------------------------------------
// Wire framing / link
// ---------------------------------------------------------------------------

/// Data headers (full and mini), frame reading and sub-message lists.
///
/// Layout: `flags: u8` (bit 0 mini header, bit 1 small size limit), then a
/// raw byte stream of frames.
pub fn frame_header(data: &[u8]) {
    let mut b = Bytes::new(data);
    let flags = b.u8();
    let mut framing = Framing::new(flags & 1 != 0);
    if flags & 2 != 0 {
        framing = framing.with_max_message_size(4096);
    }
    let stream = b.rest();
    let _ = framing.parse_header(stream);

    let mut rd = IoCursor::new(stream);
    let mut common = CommonState::new();
    let mut out = Vec::new();
    for _ in 0..64 {
        let Ok(frame) = framing.read_frame(&mut rd) else {
            break;
        };
        assert_eq!(frame.data.len(), frame.header.size as usize);
        if let Ok(msgs) = frame.messages() {
            for m in msgs {
                assert!(m.data.len() <= frame.data.len());
                let _ = common.handle(m.msg_type, m.data, &mut out);
            }
        }
    }

    // split_messages directly on the stream, with header-ish values from
    // its first bytes.
    let mut h = Bytes::new(stream);
    let msg_type = h.u16();
    let sub_list = h.u32();
    let _ = split_messages(msg_type, sub_list, stream);
    let _ = split_messages(msg_type, sub_list % (stream.len() as u32 + 1), stream);
}

/// A fake server socket: reads come from `input`, writes are discarded.
struct MockStream<'a> {
    input: IoCursor<&'a [u8]>,
}

impl Read for MockStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.input.read(buf)
    }
}

impl Write for MockStream<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Link header, link reply (incl. the server's SPKI key going through ticket
/// encryption) and the full client handshake against scripted server bytes.
///
/// Layout: `flags: u8`, then what the server sends: `SpiceLinkHeader`,
/// `SpiceLinkReply`, 4-byte link result.
pub fn link_reply(data: &[u8]) {
    let mut b = Bytes::new(data);
    let flags = b.u8();
    let server = b.rest();
    let _ = LinkHeader::parse(server);
    let _ = link::parse_link_result(Bytes::new(server).arr());
    let body = server.get(link::LINK_HEADER_LEN..).unwrap_or(&[]);
    for body in [server, body] {
        if let Ok(reply) = LinkReply::parse(body) {
            let _ = link::encrypt_ticket(reply.spki_der(), b"secret");
        }
    }
    let password = if flags & 1 != 0 { "" } else { "secret" };
    let params = LinkParams::new(0, ChannelType(flags >> 1), 0, password);
    let mut s = MockStream {
        input: IoCursor::new(server),
    };
    if let Ok(info) = link::handshake(&mut s, &params) {
        let _ = info.framing();
    }
}

// ---------------------------------------------------------------------------
// Channel messages
// ---------------------------------------------------------------------------

/// Display channel messages: `msg_type: u16`, then the body.
pub fn msg_display(data: &[u8]) {
    let mut b = Bytes::new(data);
    let msg_type = b.u16();
    let body = b.rest();
    if let Ok(Some(m)) = DisplayMessage::parse(msg_type, body) {
        let _ = m.msg_type();
        let _ = m.base();
        let _ = format!("{m:?}");
    }
}

/// Main channel messages (both directions): `msg_type: u16`, then the body.
/// `MAIN_INIT` must also survive an encode/parse round trip.
pub fn msg_main(data: &[u8]) {
    let mut b = Bytes::new(data);
    let msg_type = b.u16();
    let body = b.rest();
    if let Ok(Some(m)) = MainServerMsg::parse(msg_type, body) {
        let _ = format!("{m:?}");
    }
    if let Ok(Some(m)) = MainClientMsg::parse(msg_type, body) {
        let _ = format!("{m:?}");
    }
    if let Ok(init) = MainInit::parse(body) {
        let enc = init.encode();
        assert_eq!(MainInit::parse(&enc.data).ok(), Some(init));
    }
}

/// Common, inputs, cursor, playback, record and port/spicevmc messages.
///
/// Layout: `channel: u8`, `msg_type: u16`, body.
pub fn msg_channels(data: &[u8]) {
    let mut b = Bytes::new(data);
    let channel = b.u8();
    let msg_type = b.u16();
    let body = b.rest();
    match channel % 6 {
        0 => {
            if let Ok(Some(m)) = BaseServerMsg::parse(msg_type, body) {
                let _ = format!("{m:?}");
                if let BaseServerMsg::Notify(n) = m {
                    let _ = n.message_lossy();
                }
            }
            let mut st = CommonState::new();
            let mut out = Vec::new();
            for _ in 0..3 {
                let _ = st.handle(msg_type, body, &mut out);
            }
        }
        1 => {
            let _ = InputsServerMsg::parse(msg_type, body);
        }
        2 => {
            let _ = CursorServerMsg::parse(msg_type, body);
        }
        3 => {
            if let Ok(Some(m)) = PlaybackServerMsg::parse(msg_type, body) {
                let _ = format!("{m:?}");
            }
            assert_eq!(playback::pcm_to_i16(body).len(), body.len() / 2);
        }
        4 => {
            let _ = RecordServerMsg::parse(msg_type, body);
        }
        _ => {
            if let Ok(Some(m)) = PortServerMsg::parse(msg_type, body) {
                if let PortServerMsg::Init(i) = &m {
                    let _ = i.name_lossy();
                }
                let _ = format!("{m:?}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Images and codecs
// ---------------------------------------------------------------------------

/// Image descriptors through [`ImageDecoder`], with one decoder (and its
/// pixmap / palette / GLZ caches) shared by all images of the input.
///
/// Layout: `cache_px: u16`, `glz_window: u16`, then records of
/// `op: u8, offset: u8, len: u16, body[len]`.
pub fn image_decode(data: &[u8]) {
    let mut b = Bytes::new(data);
    let cache_px = u64::from(b.u16()) * 16;
    let glz_window = u32::from(b.u16()) * 16;
    let mut dec = ImageDecoder::new(cache_px, glz_window);
    let mut surfaces = HashMap::new();
    surfaces.insert(0u32, Pixmap::new(4, 4).unwrap());
    surfaces.insert(1u32, Pixmap::new(0, 0).unwrap());
    while !b.is_empty() {
        let op = b.u8();
        let offset = b.u8();
        let body = b.chunk();
        match op {
            0xf0 => dec.reset(),
            0xf1 => dec.invalidate_all_pixmaps(),
            0xf2 => dec.invalidate_all_palettes(),
            0xf3 => dec.invalidate_palette(u64::from(offset)),
            _ => {
                if let Ok(image) = Image::parse(body, u32::from(offset)) {
                    let jpeg = match &image.payload {
                        ImagePayload::Jpeg(j) => Some(*j),
                        ImagePayload::JpegAlpha(j) => Some(j.jpeg),
                        _ => None,
                    };
                    if jpeg.is_some_and(jpeg_too_big) {
                        continue;
                    }
                }
                if let Ok(img) = dec.decode(body, u32::from(offset), &surfaces) {
                    check_pixmap(&img.pixels);
                }
            }
        }
        assert!(dec.image_cache().used() <= dec.image_cache().capacity());
    }
}

/// QUIC: the whole input is the stream.
pub fn codec_quic(data: &[u8]) {
    let hdr = quic::header(data);
    if let Ok(p) = quic::decode(data) {
        check_pixmap(&p);
        let h = hdr.expect("decode ok but header failed");
        assert_eq!((p.width, p.height), (h.width, h.height));
    }
}

/// A fixed 256-entry palette for the palettized codecs.
fn palette(n: usize) -> Vec<u32> {
    (0..n as u32)
        .map(|i| i.wrapping_mul(0x0101_0101) ^ 0x00a5_5a00)
        .collect()
}

/// LZ: `flags: u8` (bits 0-1: no / short / full palette), then the stream.
/// Also feeds the stream to [`lz::apply_alpha`] over a matching pixmap.
pub fn codec_lz(data: &[u8]) {
    let mut b = Bytes::new(data);
    let flags = b.u8();
    let stream = b.rest();
    let pal = match flags & 3 {
        0 => None,
        1 => Some(palette(3)),
        _ => Some(palette(256)),
    };
    let _ = lz::header(stream);
    if let Ok(p) = lz::decode(stream, pal.as_deref()) {
        check_pixmap(&p);
    }
    if let Ok(h) = lz::header(stream)
        && u64::from(h.width) * u64::from(h.height) <= 1 << 16
        && let Some(mut p) = Pixmap::new(h.width, h.height)
    {
        let _ = lz::apply_alpha(stream, &mut p);
        check_pixmap(&p);
    }
    // apply_alpha over a mismatching destination.
    let mut p = Pixmap::new(u32::from(flags >> 4), 3).unwrap();
    let _ = lz::apply_alpha(stream, &mut p);
}

/// GLZ: a stateful dictionary across a sequence of images.
///
/// Layout: `window: u16` (x16 pixels), then records of
/// `op: u8, len: u16, bytes[len]`; op % 4: 0 decode, 1 decode with palette,
/// 2 `ZLIB_GLZ_RGB` payload, 3 clear.
pub fn codec_glz(data: &[u8]) {
    let mut b = Bytes::new(data);
    let window = u32::from(b.u16()) * 16;
    let mut dict = GlzDictionary::new(window);
    let pal = palette(256);
    while !b.is_empty() {
        let op = b.u8();
        let chunk = b.chunk();
        let r = match op % 4 {
            0 => dict.decode(chunk),
            1 => dict.decode_with_palette(chunk, Some(&pal[..usize::from(op >> 2)])),
            2 => dict.decode_zlib_glz(chunk),
            _ => {
                dict.clear();
                assert!(dict.is_empty());
                continue;
            }
        };
        if let Ok(p) = r {
            check_pixmap(&p);
        }
    }
}

/// LZ4: `width: u16`, `height: u16` (both mod 1024), then the payload
/// (`top_down: u8, format: u8`, big-endian-sized blocks).
pub fn codec_lz4(data: &[u8]) {
    let mut b = Bytes::new(data);
    let w = u32::from(b.u16() % 1024);
    let h = u32::from(b.u16() % 1024);
    if let Ok(p) = lz4::decode(b.rest(), w, h) {
        check_pixmap(&p);
        assert_eq!((p.width, p.height), (w, h));
    }
}

/// JPEG frames above 1 Mpx are skipped: JPEG legitimately expands a few
/// bytes of all-zero blocks into a full frame (up to `Pixmap::MAX_PIXELS`),
/// so decode time is linear in the declared size, not the input. That is
/// expected behaviour, but under coverage instrumentation it turns into
/// fuzzer timeouts that hide real findings.
fn jpeg_too_big(data: &[u8]) -> bool {
    jpeg::decode_header(data).is_ok_and(|(w, h)| u64::from(w) * u64::from(h) > 1 << 20)
}

/// JPEG: the whole input is the file.
pub fn codec_jpeg(data: &[u8]) {
    if jpeg_too_big(data) {
        return;
    }
    let hdr = jpeg::decode_header(data);
    if let Ok(p) = jpeg::decode(data) {
        check_pixmap(&p);
        // oxideav's header scan is stricter than its decoder (it insists on
        // an SOS), so only compare when both succeed.
        if let Ok((w, h)) = hdr {
            assert_eq!((p.width, p.height), (w, h));
        }
    }
}

/// Raw bitmaps, palettes and zlib inflate.
///
/// Layout: `format: u8, flags: u8, width: u16, height: u16, stride: u16,
/// palette_len: u8`, then pixel data. The whole input also goes through
/// [`Palette::parse`] and [`inflate::zlib_decompress`].
pub fn codec_bitmap(data: &[u8]) {
    let _ = Palette::parse(data);
    let mut b = Bytes::new(data);
    let format = BitmapFmt(b.u8() % 12);
    let flags = b.u8();
    let w = u32::from(b.u16());
    let h = u32::from(b.u16());
    let stride = u32::from(b.u16());
    let pal_len = usize::from(b.u8());
    let pixels = b.rest();
    let pal = palette(pal_len);
    let pal = (flags & 2 == 0).then_some(&pal[..]);
    if let Ok(p) = bitmap::decode(format, w, h, stride, flags & 1 != 0, pixels, pal) {
        check_pixmap(&p);
        assert_eq!((p.width, p.height), (w, h));
    }
    let _ = format.row_bytes(w);
    let _ = format.row_bytes(u32::MAX);
    let _ = inflate::zlib_decompress(pixels, usize::from(flags) * 64);
}

// ---------------------------------------------------------------------------
// Agent
// ---------------------------------------------------------------------------

/// The agent byte stream, split into `AGENT_DATA` payloads at
/// input-controlled points, reassembled, decoded and dispatched.
///
/// Layout: `caps: u32`, `max_size: u16` (0 = default), then records of
/// `len: u8, bytes[len]`.
pub fn agent_stream(data: &[u8]) {
    let mut b = Bytes::new(data);
    let caps = AgentCaps::from_words(&[b.u32()]);
    let max = b.u16();
    let mut rx = if max == 0 {
        AgentReceiver::new()
    } else {
        AgentReceiver::with_max_message_size(u32::from(max))
    };
    let mut clip = ClipboardState::new();
    let mut xfer = FileXferManager::new();
    while !b.is_empty() {
        let n = usize::from(b.u8());
        let _ = rx.feed(b.take(n));
        while let Some(raw) = rx.pop() {
            assert!(raw.data.len() <= rx.max_message_size() as usize);
            let _ = parse_file_xfer_keyfile(&raw.data);
            let Ok(msg) = raw.decode(&caps) else {
                continue;
            };
            let _ = msg.encode(&caps);
            if let Err(msg) = xfer.on_message(msg) {
                let _ = clip.on_message(msg);
            }
        }
    }
    let _ = rx.is_mid_message();
    while xfer.poll_event().is_some() {}
}

// ---------------------------------------------------------------------------
// Cursor
// ---------------------------------------------------------------------------

/// Cursor channel messages through a small [`CursorCache`], plus direct
/// [`CursorShape::decode`] calls.
///
/// Layout: `max_entries: u8`, `max_kib: u8`, then records of
/// `msg_type: u8, len: u16, body[len]`; `msg_type == 0` instead decodes a
/// shape from a raw 17-byte `CursorHeader` + data in the body.
pub fn cursor(data: &[u8]) {
    let mut b = Bytes::new(data);
    let entries = usize::from(b.u8());
    let bytes = usize::from(b.u8()) * 1024;
    let mut cache = CursorCache::with_limits(entries, bytes);
    while !b.is_empty() {
        let ty = b.u8();
        let body = b.chunk();
        if ty == 0 {
            let mut r = spice::wire::Reader::new(body);
            if let Ok(hdr) = CursorHeader::parse(&mut r)
                && let Ok(shape) = CursorShape::decode(&hdr, r.rest())
            {
                check_pixmap(&shape.pixmap);
                assert_eq!(
                    (shape.pixmap.width, shape.pixmap.height),
                    (u32::from(hdr.width), u32::from(hdr.height))
                );
                let _ = shape.size_bytes();
            }
            continue;
        }
        // Map onto the cursor message range (101..=108).
        let msg_type = 100 + u16::from(ty % 10);
        let cursor = match CursorServerMsg::parse(msg_type, body) {
            Ok(Some(CursorServerMsg::Init(i))) => Some(i.cursor),
            Ok(Some(CursorServerMsg::Set(s))) => Some(s.cursor),
            Ok(Some(CursorServerMsg::InvalOne(id))) => {
                cache.remove(id);
                None
            }
            Ok(Some(CursorServerMsg::InvalAll | CursorServerMsg::Reset)) => {
                cache.clear();
                None
            }
            _ => None,
        };
        if let Some(c) = cursor
            && let Ok(Some(shape)) = cache.resolve(&c)
        {
            check_pixmap(&shape.pixmap);
        }
        assert!(cache.len() <= entries.max(1));
    }
    let _ = CursorType::ALPHA;
}

// ---------------------------------------------------------------------------
// Canvas
// ---------------------------------------------------------------------------

const SURFACE_FORMATS: [SurfaceFormat; 7] = [
    SurfaceFormat::FMT_32_XRGB,
    SurfaceFormat::FMT_32_ARGB,
    SurfaceFormat::FMT_16_555,
    SurfaceFormat::FMT_16_565,
    SurfaceFormat::FMT_8_A,
    SurfaceFormat::FMT_1_A,
    SurfaceFormat::INVALID,
];

/// A coordinate: mostly small, sometimes extreme.
fn coord(b: &mut Bytes<'_>) -> i32 {
    let v = b.u8();
    match v {
        0xff => b.i32(),
        0xfe => i32::MAX,
        0xfd => i32::MIN,
        _ => i32::from(v as i8),
    }
}

/// A 28.4 fixed-point stroke point: mostly on a small surface, sometimes
/// extreme.
fn fix_point(b: &mut Bytes<'_>) -> Point {
    let mut c = || match b.u8() {
        0xff => b.i32(),
        0xfe => i32::MAX,
        0xfd => i32::MIN,
        v => (i32::from(v) - 32) * 4,
    };
    Point::new(c(), c())
}

fn rect(b: &mut Bytes<'_>) -> Rect {
    Rect::new(coord(b), coord(b), coord(b), coord(b))
}

fn point(b: &mut Bytes<'_>) -> Point {
    Point::new(coord(b), coord(b))
}

/// A small pixmap filled from the input; sometimes malformed (stride or
/// buffer too small) to exercise the canvas' own geometry checks.
fn pixmap(b: &mut Bytes<'_>) -> Pixmap {
    let w = u32::from(b.u8() % 24);
    let h = u32::from(b.u8() % 24);
    let kind = b.u8();
    let mut p = Pixmap::new(w, h).unwrap();
    let fill = b.take(16);
    for (i, px) in p.data.iter_mut().enumerate() {
        *px = fill.get(i % 16).copied().unwrap_or(i as u8);
    }
    match kind {
        0xff => p.stride = p.stride.saturating_sub(1),
        0xfe => {
            p.data.pop();
        }
        0xfd => p.width = p.width.saturating_add(1),
        _ => {}
    }
    p
}

fn bitmask(b: &mut Bytes<'_>) -> Option<Bitmask> {
    let w = u32::from(b.u8() % 40);
    let h = u32::from(b.u8() % 40);
    let stride = usize::from(b.u8() % 8);
    let flags = b.u8();
    let n = usize::from(b.u8());
    let bits = b.take(n);
    Bitmask::from_packed(w, h, stride, bits, flags & 1 != 0, flags & 2 != 0).ok()
}

fn transform(b: &mut Bytes<'_>) -> Transform {
    let mut t = Transform::IDENTITY;
    match b.u8() % 4 {
        0 => {}
        1 => {
            t.t02 = b.i32();
            t.t12 = b.i32();
        }
        _ => {
            t = Transform {
                t00: b.i32(),
                t01: b.i32(),
                t02: b.i32(),
                t10: b.i32(),
                t11: b.i32(),
                t12: b.i32(),
            }
        }
    }
    t
}

/// An arbitrary sequence of draw ops on a few small surfaces.
///
/// Each op starts with `op: u8, surface: u8`; the rest of its parameters
/// (rectangles, clip lists, brushes, masks, source pixmaps) are read from
/// the following bytes.
pub fn canvas_ops(data: &[u8]) {
    let mut b = Bytes::new(data);
    let mut c = Canvas::new();
    let _ = c.create_surface(0, 16, 12, SurfaceFormat::FMT_32_XRGB);
    let mut steps = 0;
    while !b.is_empty() && steps < 256 {
        steps += 1;
        let op = b.u8();
        let id = u32::from(b.u8() % 4);
        let kind = op % 20;
        if kind == 0 {
            let w = u32::from(b.u8() % 48);
            let h = u32::from(b.u8() % 48);
            let fmt = SURFACE_FORMATS[usize::from(b.u8()) % SURFACE_FORMATS.len()];
            let _ = c.create_surface(id, w, h, fmt);
            continue;
        }
        if kind == 1 {
            c.destroy_surface(id);
            continue;
        }

        // Shared parameters.
        let bbox = rect(&mut b);
        let clip_n = b.u8();
        let clip_rects: Vec<Rect> = (0..clip_n % 6).map(|_| rect(&mut b)).collect();
        let clip = if clip_n & 0x80 != 0 {
            Clip::None
        } else {
            Clip::Rects(&clip_rects)
        };
        let src = pixmap(&mut b);
        let src_area = rect(&mut b);
        let pat = pixmap(&mut b);
        let brush = match b.u8() % 3 {
            0 => Brush::None,
            1 => Brush::Solid(b.u32()),
            _ => Brush::Pattern {
                pixmap: &pat,
                pos: point(&mut b),
            },
        };
        let bm = bitmask(&mut b);
        let mask_pos = point(&mut b);
        let mask_flags = b.u8();
        let mask = bm.as_ref().map(|bitmap| Mask {
            bitmap,
            pos: mask_pos,
            invert: mask_flags & 1 != 0,
        });
        let rop = Ropd(b.u16());
        let scale = ScaleMode(b.u8() % 3);

        // Source surfaces (extracted before borrowing the target mutably).
        let src_id = u32::from(b.u8() % 4);
        let snap = c.source(src_id, src_area);
        let asnap = c.alpha_source(src_id, src_area, AlphaFlags(b.u8() & 3));
        let _ = c.snapshot(src_id);
        let (from_surf, from_area) = match (op & 0x80 != 0, &snap) {
            (true, Some((p, r))) => (p, *r),
            _ => (&src, src_area),
        };

        let Some(s) = c.get_mut(id) else {
            continue;
        };
        let bounds = s.bounds();
        let r = match kind {
            2 => s.fill(&bbox, &clip, &canvas::Fill { brush, rop, mask }),
            3 => s.copy(
                &bbox,
                &clip,
                &canvas::Copy {
                    src: from_surf,
                    src_area: from_area,
                    rop,
                    scale_mode: scale,
                    mask,
                },
            ),
            4 => s.blend(
                &bbox,
                &clip,
                &canvas::Copy {
                    src: from_surf,
                    src_area: from_area,
                    rop,
                    scale_mode: scale,
                    mask,
                },
            ),
            5 => s.opaque(
                &bbox,
                &clip,
                &canvas::Opaque {
                    src: from_surf,
                    src_area: from_area,
                    brush,
                    rop,
                    scale_mode: scale,
                    mask,
                },
            ),
            6 => s.blackness(&bbox, &clip, mask.as_ref()),
            7 => s.whiteness(&bbox, &clip, mask.as_ref()),
            8 => s.invers(&bbox, &clip, mask.as_ref()),
            9 => s.transparent(
                &bbox,
                &clip,
                &canvas::Transparent {
                    src: from_surf,
                    src_area: from_area,
                    src_color: b.u32(),
                    true_color: b.u32(),
                },
            ),
            10 => {
                let (asrc, aarea) = match &asnap {
                    Some((p, r)) if op & 0x40 != 0 => (p, *r),
                    _ => (from_surf, from_area),
                };
                s.alpha_blend(
                    &bbox,
                    &clip,
                    &canvas::AlphaBlend {
                        flags: AlphaFlags(b.u8()),
                        alpha: b.u8(),
                        src: asrc,
                        src_area: aarea,
                    },
                )
            }
            11 => s.rop3(
                &bbox,
                &clip,
                &canvas::Rop3 {
                    src: from_surf,
                    src_area: from_area,
                    brush,
                    rop3: b.u8(),
                    scale_mode: scale,
                    mask,
                },
            ),
            12 => s.copy_bits(&bbox, &clip, point(&mut b)),
            13 | 14 => {
                let flags = CompositeFlags(b.u32());
                let src_t = (b.u8() & 1 != 0).then(|| transform(&mut b));
                let mask_t = (b.u8() & 1 != 0).then(|| transform(&mut b));
                let has_mask = b.u8() & 1 != 0;
                s.composite(
                    &bbox,
                    &clip,
                    &Composite {
                        flags,
                        src: from_surf,
                        mask: has_mask.then_some(&pat),
                        src_transform: src_t,
                        mask_transform: mask_t,
                        src_origin: point(&mut b),
                        mask_origin: point(&mut b),
                    },
                )
            }
            15 => {
                let mut path = Vec::new();
                for _ in 0..b.u8() % 6 {
                    let flags = canvas::PathFlags(b.u8());
                    let mut points = Vec::new();
                    for _ in 0..b.u8() % 10 {
                        points.push(fix_point(&mut b));
                    }
                    path.push(canvas::PathSegment { flags, points });
                }
                let mut style = Vec::new();
                for _ in 0..b.u8() % 5 {
                    style.push(i32::from(b.u8()) * 4);
                }
                s.stroke(
                    &bbox,
                    &clip,
                    &canvas::Stroke {
                        path: &path,
                        line_flags: canvas::LineFlags(b.u8()),
                        style: &style,
                        brush,
                        fore_mode: rop,
                        back_mode: Ropd(b.u16()),
                    },
                )
            }
            16 => {
                let bpp = [1, 4, 8, 0][usize::from(b.u8() % 4)];
                let mut glyphs = Vec::new();
                for _ in 0..b.u8() % 4 {
                    let render_pos = point(&mut b);
                    let glyph_origin = Point::new(i32::from(b.u8() as i8), i32::from(b.u8() as i8));
                    let width = u16::from(b.u8() % 20);
                    let height = u16::from(b.u8() % 20);
                    let row = (usize::from(width) * bpp).div_ceil(8);
                    let data = b.take(row * usize::from(height));
                    glyphs.push(canvas::Glyph {
                        render_pos,
                        glyph_origin,
                        width,
                        height,
                        data,
                    });
                }
                let back_brush = match b.u8() % 3 {
                    0 => Brush::None,
                    _ => Brush::Solid(b.u32()),
                };
                s.text(
                    &bbox,
                    &clip,
                    &canvas::Text {
                        glyphs: &glyphs,
                        bpp: bpp as u8,
                        top_down: b.u8() & 1 != 0,
                        back_area: rect(&mut b),
                        fore_brush: brush,
                        back_brush,
                        fore_mode: if b.u8() & 1 != 0 { Ropd::OP_PUT } else { rop },
                        back_mode: Ropd(b.u16()),
                    },
                )
            }
            _ => {
                let _ = s.pixel(b.u8().into(), b.u8().into());
                Ok(None)
            }
        };
        // A reported damage rectangle must lie within the surface.
        if let Ok(Some(d)) = r {
            assert!(
                d.left >= bounds.left
                    && d.top >= bounds.top
                    && d.right <= bounds.right
                    && d.bottom <= bounds.bottom,
                "damage {d:?} outside {bounds:?}"
            );
        }
        check_pixmap(s.pixmap());
    }
    if let Some(s) = c.get(0) {
        let _ = Bitmask::from_pixmap_alpha(s.pixmap());
    }
}

/// Opus playback: `config: u8` (output rate index mod 5 in the low bits,
/// mono if bit 3 is set), then up to 64 `u16` length-prefixed packets. A
/// packet that fails to decode is concealed, as the playback channel does.
#[cfg(feature = "opus")]
pub fn codec_opus(data: &[u8]) {
    use spice::codec::opus::OpusDecoder;

    let mut b = Bytes::new(data);
    let config = b.u8();
    let rate = [8_000, 12_000, 16_000, 24_000, 48_000][usize::from(config & 7) % 5];
    let channels = if config & 8 != 0 { 1 } else { 2 };
    let mut d = OpusDecoder::new(rate, channels).unwrap();
    // 120 ms, the longest packet (or concealment).
    let max = rate as usize / 1000 * 120 * channels as usize;
    for _ in 0..64 {
        if b.is_empty() {
            break;
        }
        let pcm = d.decode(b.chunk()).unwrap_or_else(|_| d.conceal());
        assert!(pcm.len() <= max, "{} samples", pcm.len());
        assert_eq!(pcm.len() % channels as usize, 0);
    }
}

/// A harness entry point.
pub type Driver = fn(&[u8]);

/// Every driver, by name (target names in `fuzz/`).
pub const DRIVERS: &[(&str, Driver)] = &[
    ("frame_header", frame_header),
    ("link_reply", link_reply),
    ("msg_display", msg_display),
    ("msg_main", msg_main),
    ("msg_channels", msg_channels),
    ("image_decode", image_decode),
    ("codec_quic", codec_quic),
    ("codec_lz", codec_lz),
    ("codec_glz", codec_glz),
    ("codec_lz4", codec_lz4),
    ("codec_jpeg", codec_jpeg),
    ("codec_bitmap", codec_bitmap),
    ("agent_stream", agent_stream),
    ("cursor", cursor),
    ("canvas_ops", canvas_ops),
    #[cfg(feature = "opus")]
    ("codec_opus", codec_opus),
];
