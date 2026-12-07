//! Cursor shape decoding and the client-side cursor cache.
//!
//! [`CursorShape::decode`] turns a [`Cursor`] from the cursor channel into a
//! BGRA [`Pixmap`]; [`CursorCache`] implements the `CACHE_ME` /
//! `FROM_CACHE` / `INVAL_ONE` / `INVAL_ALL` protocol on top of it.
//!
//! # Data layouts
//!
//! The shape data follows the Windows pointer conventions used by the QXL
//! drivers (rows top-down, each row padded to a whole byte):
//!
//! | type      | layout |
//! |-----------|--------|
//! | `ALPHA`   | `w*h` `u32` LE ARGB (bytes `B G R A`) |
//! | `MONO`    | AND mask, then XOR mask; 1 bpp MSB first, `ceil(w/8)` bytes per row |
//! | `COLOR4`  | 4 bpp indices (high nibble first, `ceil(w/2)` per row), 16-entry `u32` palette, AND mask |
//! | `COLOR8`  | 8 bpp indices, 256-entry `u32` palette, AND mask |
//! | `COLOR16` | `u16` LE x555 pixels, AND mask |
//! | `COLOR24` | `B G R` pixels, AND mask |
//! | `COLOR32` | `B G R x` pixels, AND mask |
//!
//! For widths that are a multiple of 8 (all cursors seen in practice) this
//! is byte-for-byte the layout spice-gtk assumes. For the colour types a
//! missing or truncated AND mask is tolerated: absent bits read as 0
//! (opaque). The colour plane and palette must be complete.
//!
//! # Pixel semantics
//!
//! Windows-style AND/XOR cursors combine with the screen:
//!
//! | AND | XOR / colour | result |
//! |-----|--------------|--------|
//! | 0   | colour       | opaque colour (mono: 0 = black, 1 = white) |
//! | 1   | 0 / black    | transparent |
//! | 1   | 1 / white    | **invert** the screen |
//! | 1   | other colour | XOR with the screen |
//!
//! An RGBA image cannot express "invert" or "XOR". This crate renders an
//! invert pixel as **opaque black** and turns every transparent pixel
//! 4-adjacent to one into **opaque white**, so the typical all-invert
//! I-beam text cursor stays visible on both light and dark backgrounds.
//! XOR pixels with other colours are rendered transparent (as spice-gtk
//! does).
//!
//! `ALPHA` data is passed through unchanged. Its colour channels are
//! whatever the guest supplied — premultiplied for X11 guests (the Render
//! cursor convention) and in practice premultiplied or fully opaque for
//! Windows ones; the other types only ever produce alpha 0 (with black
//! colour) or 255, for which both interpretations agree.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use crate::pixmap::Pixmap;
use crate::wire::consts::{CursorFlags, CursorType};
use crate::wire::msg::cursor::{Cursor, CursorHeader};
use crate::{Error, Result};

/// Largest accepted cursor width or height, matching spice-server's
/// `STREAM_MSG_CURSOR_SET_MAX_WIDTH/HEIGHT`. Bounds a decoded shape to
/// 4 MiB.
pub const MAX_CURSOR_DIM: u16 = 1024;

/// A decoded cursor image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorShape {
    /// Cache key from the header.
    pub unique: u64,
    /// The wire format it was decoded from.
    pub cursor_type: CursorType,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Hotspot X, as sent (not clamped to the width).
    pub hot_x: u32,
    /// Hotspot Y, as sent (not clamped to the height).
    pub hot_y: u32,
    /// The image, `B G R A` per pixel (see the [module docs](self) for how
    /// AND/XOR pixels are mapped).
    pub pixmap: Pixmap,
}

impl CursorShape {
    /// Decodes a cursor shape from its header and data.
    ///
    /// Errors on unknown types, sizes above [`MAX_CURSOR_DIM`], and data
    /// too short for the declared size. Trailing data is ignored.
    pub fn decode(header: &CursorHeader, data: &[u8]) -> Result<CursorShape> {
        let (w, h) = (header.width, header.height);
        if w > MAX_CURSOR_DIM || h > MAX_CURSOR_DIM {
            return Err(Error::unsupported(format!(
                "cursor size {w}x{h} exceeds {MAX_CURSOR_DIM}x{MAX_CURSOR_DIM}"
            )));
        }
        let (w, h) = (usize::from(w), usize::from(h));
        let mask_stride = w.div_ceil(8);
        let mask_len = mask_stride * h;

        let mut decoder = Decoder::new(w, h)?;
        match header.cursor_type {
            CursorType::ALPHA => {
                let plane = need(data, w * 4 * h, "ALPHA")?;
                decoder.pixmap.data.copy_from_slice(plane);
            }
            CursorType::MONO => {
                let planes = need(data, 2 * mask_len, "MONO")?;
                let (and, xor) = planes.split_at(mask_len);
                decoder.fill(|x, y| {
                    let a = bit(and, mask_stride, x, y);
                    let xo = bit(xor, mask_stride, x, y);
                    match (a, xo) {
                        (false, false) => Px::Opaque([0, 0, 0]),
                        (false, true) => Px::Opaque([0xff, 0xff, 0xff]),
                        (true, false) => Px::Transparent,
                        (true, true) => Px::Invert,
                    }
                });
            }
            CursorType::COLOR4 => {
                let stride = w.div_ceil(2);
                let (pixels, palette, mask) = palettized(data, stride * h, 16, "COLOR4")?;
                decoder.fill(|x, y| {
                    let b = pixels[y * stride + x / 2];
                    let idx = if x % 2 == 0 { b >> 4 } else { b & 0x0f };
                    let c = palette_entry(palette, idx);
                    color_px(c, bit(mask, mask_stride, x, y))
                });
            }
            CursorType::COLOR8 => {
                let (pixels, palette, mask) = palettized(data, w * h, 256, "COLOR8")?;
                decoder.fill(|x, y| {
                    let c = palette_entry(palette, pixels[y * w + x]);
                    color_px(c, bit(mask, mask_stride, x, y))
                });
            }
            CursorType::COLOR16 => {
                let (pixels, mask) = direct(data, 2 * w * h, "COLOR16")?;
                decoder.fill(|x, y| {
                    let o = 2 * (y * w + x);
                    let p = u16::from_le_bytes([pixels[o], pixels[o + 1]]);
                    let c5 = |v: u16| {
                        let v = (v & 0x1f) as u8;
                        (v << 3) | (v >> 2)
                    };
                    color_px(
                        [c5(p), c5(p >> 5), c5(p >> 10)],
                        bit(mask, mask_stride, x, y),
                    )
                });
            }
            CursorType::COLOR24 => {
                let (pixels, mask) = direct(data, 3 * w * h, "COLOR24")?;
                decoder.fill(|x, y| {
                    let o = 3 * (y * w + x);
                    let c = [pixels[o], pixels[o + 1], pixels[o + 2]];
                    color_px(c, bit(mask, mask_stride, x, y))
                });
            }
            CursorType::COLOR32 => {
                let (pixels, mask) = direct(data, 4 * w * h, "COLOR32")?;
                decoder.fill(|x, y| {
                    let o = 4 * (y * w + x);
                    let c = [pixels[o], pixels[o + 1], pixels[o + 2]];
                    color_px(c, bit(mask, mask_stride, x, y))
                });
            }
            other => {
                return Err(Error::unsupported(format!("cursor type {other:?}")));
            }
        }
        decoder.finish_invert();
        Ok(CursorShape {
            unique: header.unique,
            cursor_type: header.cursor_type,
            width: w as u32,
            height: h as u32,
            hot_x: u32::from(header.hot_spot_x),
            hot_y: u32::from(header.hot_spot_y),
            pixmap: decoder.pixmap,
        })
    }

    /// Approximate memory footprint, used for the cache byte budget.
    pub fn size_bytes(&self) -> usize {
        self.pixmap.data.len() + core::mem::size_of::<Self>()
    }
}

/// One classified source pixel.
enum Px {
    /// Opaque `B G R`.
    Opaque([u8; 3]),
    Transparent,
    Invert,
}

struct Decoder {
    w: usize,
    h: usize,
    pixmap: Pixmap,
    /// Per-pixel invert flags; empty until an invert pixel is seen.
    invert: Vec<bool>,
}

impl Decoder {
    fn new(w: usize, h: usize) -> Result<Self> {
        let pixmap = Pixmap::new(w as u32, h as u32)
            .ok_or_else(|| Error::codec("cursor too large to allocate"))?;
        Ok(Decoder {
            w,
            h,
            pixmap,
            invert: Vec::new(),
        })
    }

    fn fill(&mut self, mut f: impl FnMut(usize, usize) -> Px) {
        for y in 0..self.h {
            for x in 0..self.w {
                let o = (y * self.w + x) * 4;
                let px = &mut self.pixmap.data[o..o + 4];
                match f(x, y) {
                    Px::Opaque([b, g, r]) => px.copy_from_slice(&[b, g, r, 0xff]),
                    Px::Transparent => px.copy_from_slice(&[0, 0, 0, 0]),
                    Px::Invert => {
                        px.copy_from_slice(&[0, 0, 0, 0xff]);
                        if self.invert.is_empty() {
                            self.invert = vec![false; self.w * self.h];
                        }
                        self.invert[y * self.w + x] = true;
                    }
                }
            }
        }
    }

    /// Outlines invert pixels in white (see the module docs).
    fn finish_invert(&mut self) {
        if self.invert.is_empty() {
            return;
        }
        let (w, h) = (self.w, self.h);
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                if self.pixmap.data[o + 3] != 0 {
                    continue;
                }
                let near = (x > 0 && self.invert[y * w + x - 1])
                    || (x + 1 < w && self.invert[y * w + x + 1])
                    || (y > 0 && self.invert[(y - 1) * w + x])
                    || (y + 1 < h && self.invert[(y + 1) * w + x]);
                if near {
                    self.pixmap.data[o..o + 4].copy_from_slice(&[0xff; 4]);
                }
            }
        }
    }
}

fn short(what: &str, need: usize, have: usize) -> Error {
    Error::codec(format!(
        "{what} cursor data too short: need {need} bytes, have {have}"
    ))
}

fn need<'d>(data: &'d [u8], n: usize, what: &str) -> Result<&'d [u8]> {
    data.get(..n).ok_or_else(|| short(what, n, data.len()))
}

/// Splits a direct-colour cursor into (pixels, possibly short AND mask).
fn direct<'d>(data: &'d [u8], plane: usize, what: &str) -> Result<(&'d [u8], &'d [u8])> {
    need(data, plane, what)?;
    Ok(data.split_at(plane))
}

/// Splits a palettized cursor into (indices, palette, possibly short mask).
fn palettized<'d>(
    data: &'d [u8],
    plane: usize,
    colors: usize,
    what: &str,
) -> Result<(&'d [u8], &'d [u8], &'d [u8])> {
    let pal_end = plane + colors * 4;
    need(data, pal_end, what)?;
    Ok((&data[..plane], &data[plane..pal_end], &data[pal_end..]))
}

/// Palette entry `idx` as `B G R` (entries are `u32` LE `0x00RRGGBB`).
/// The caller guarantees the palette holds every possible index.
fn palette_entry(palette: &[u8], idx: u8) -> [u8; 3] {
    let o = usize::from(idx) * 4;
    match palette.get(o..o + 3) {
        Some(c) => [c[0], c[1], c[2]],
        None => [0, 0, 0],
    }
}

/// Mask bit at (x, y), MSB first; bits past the end of `mask` read as 0.
fn bit(mask: &[u8], stride: usize, x: usize, y: usize) -> bool {
    mask.get(y * stride + x / 8)
        .is_some_and(|b| b & (0x80 >> (x % 8)) != 0)
}

/// Classifies a colour-cursor pixel from its colour and AND bit.
fn color_px(bgr: [u8; 3], and: bool) -> Px {
    match (and, bgr) {
        (false, c) => Px::Opaque(c),
        (true, [0xff, 0xff, 0xff]) => Px::Invert,
        (true, _) => Px::Transparent,
    }
}

/// A bounded cache of decoded cursor shapes keyed by `CursorHeader::unique`.
///
/// spice-server assumes the client holds up to 256 cursors and sends
/// `INVAL_ONE` before reusing a slot. This cache defaults to
/// [`DEFAULT_MAX_ENTRIES`](Self::DEFAULT_MAX_ENTRIES) entries and
/// [`DEFAULT_MAX_BYTES`](Self::DEFAULT_MAX_BYTES) of pixels, evicting the
/// oldest insertions first if a hostile server exceeds either. An evicted
/// entry later referenced with `FROM_CACHE` makes
/// [`resolve`](Self::resolve) fail with [`Error::Protocol`]; a channel
/// should treat that as "keep the previous cursor", not as fatal.
///
/// Message mapping for the cursor channel:
///
/// - `INIT`, `SET`: [`resolve`](Self::resolve) the cursor (call
///   [`clear`](Self::clear) first on `INIT`, as spice-gtk does);
/// - `INVAL_ONE`: [`remove`](Self::remove);
/// - `INVAL_ALL`, `RESET`: [`clear`](Self::clear).
#[derive(Debug)]
pub struct CursorCache {
    entries: HashMap<u64, Arc<CursorShape>>,
    order: VecDeque<u64>,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for CursorCache {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorCache {
    /// Default entry limit (twice what spice-server uses).
    pub const DEFAULT_MAX_ENTRIES: usize = 512;
    /// Default byte budget for cached pixels (64 MiB).
    pub const DEFAULT_MAX_BYTES: usize = 64 << 20;

    /// An empty cache with the default limits.
    pub fn new() -> Self {
        Self::with_limits(Self::DEFAULT_MAX_ENTRIES, Self::DEFAULT_MAX_BYTES)
    }

    /// An empty cache holding at most `max_entries` shapes and
    /// `max_bytes` of [`CursorShape::size_bytes`].
    pub fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        CursorCache {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    /// Number of cached shapes.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `true` if nothing is cached.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Looks up a cached shape.
    pub fn get(&self, unique: u64) -> Option<Arc<CursorShape>> {
        self.entries.get(&unique).cloned()
    }

    /// Caches `shape` under `unique`, replacing any previous entry and
    /// evicting the oldest ones to stay within the limits. A shape larger
    /// than the whole byte budget is not cached.
    pub fn insert(&mut self, unique: u64, shape: Arc<CursorShape>) {
        self.remove(unique);
        let size = shape.size_bytes();
        if self.max_entries == 0 || size > self.max_bytes {
            return;
        }
        while self.entries.len() >= self.max_entries || self.bytes + size > self.max_bytes {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(s) = self.entries.remove(&old) {
                self.bytes -= s.size_bytes();
            }
        }
        self.bytes += size;
        self.entries.insert(unique, shape);
        self.order.push_back(unique);
    }

    /// Drops one entry (`INVAL_ONE`). Returns whether it was present.
    pub fn remove(&mut self, unique: u64) -> bool {
        match self.entries.remove(&unique) {
            Some(s) => {
                self.bytes -= s.size_bytes();
                self.order.retain(|&u| u != unique);
                true
            }
            None => false,
        }
    }

    /// Drops everything (`INVAL_ALL`, `RESET`, `INIT`).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }

    /// Resolves the shape of a `Cursor` from `INIT` or `SET`.
    ///
    /// - `NONE` flag: `Ok(None)` (no shape; hide the cursor).
    /// - `FROM_CACHE`: the cached shape for `header.unique`, or
    ///   [`Error::Protocol`] if it is not cached.
    /// - otherwise: decodes the data, caching it when `CACHE_ME` is set.
    pub fn resolve(&mut self, cursor: &Cursor<'_>) -> Result<Option<Arc<CursorShape>>> {
        let Some(header) = cursor.header.as_ref() else {
            return Ok(None);
        };
        if cursor.flags.contains(CursorFlags::NONE) {
            return Ok(None);
        }
        if cursor.flags.contains(CursorFlags::FROM_CACHE) {
            return self.get(header.unique).map(Some).ok_or_else(|| {
                Error::protocol(format!("cursor {:#x} not in cache", header.unique))
            });
        }
        let shape = Arc::new(CursorShape::decode(header, cursor.data)?);
        if cursor.flags.contains(CursorFlags::CACHE_ME) {
            self.insert(header.unique, shape.clone());
        }
        Ok(Some(shape))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: [u8; 4] = [0, 0, 0, 0];
    const K: [u8; 4] = [0, 0, 0, 0xff];
    const W: [u8; 4] = [0xff; 4];

    fn hdr(t: CursorType, w: u16, h: u16) -> CursorHeader {
        CursorHeader {
            unique: 42,
            cursor_type: t,
            width: w,
            height: h,
            hot_spot_x: 1,
            hot_spot_y: 2,
        }
    }

    fn pixels(s: &CursorShape) -> Vec<[u8; 4]> {
        s.pixmap.data.as_chunks::<4>().0.to_vec()
    }

    #[test]
    fn alpha_passthrough() {
        let data = [1, 2, 3, 4, 5, 6, 7, 8];
        let s = CursorShape::decode(&hdr(CursorType::ALPHA, 2, 1), &data).unwrap();
        assert_eq!(s.pixmap.data, data);
        assert_eq!((s.width, s.height, s.hot_x, s.hot_y), (2, 1, 1, 2));
        assert_eq!(s.unique, 42);
        assert!(CursorShape::decode(&hdr(CursorType::ALPHA, 2, 1), &data[..7]).is_err());
    }

    #[test]
    fn mono_all_four_cases() {
        // 4x1: AND = 0011...., XOR = 0101....
        // pixel 0: and0 xor0 black; 1: and0 xor1 white; 2: and1 xor0
        // transparent (but next to invert -> white); 3: invert -> black.
        let s = CursorShape::decode(&hdr(CursorType::MONO, 4, 1), &[0x30, 0x50]).unwrap();
        assert_eq!(pixels(&s), [K, W, W, K]);

        // 10x2 (2-byte rows): only checks row padding; all transparent
        // except (9, 1) black.
        let and = [0xff, 0xc0, 0xff, 0x80];
        let xor = [0, 0, 0, 0];
        let data = [and, xor].concat();
        let s = CursorShape::decode(&hdr(CursorType::MONO, 10, 2), &data).unwrap();
        let p = pixels(&s);
        assert_eq!(p[19], K);
        assert!(p[..19].iter().all(|&px| px == T));
        assert!(CursorShape::decode(&hdr(CursorType::MONO, 10, 2), &data[..7]).is_err());
    }

    #[test]
    fn invert_outline_3x3() {
        // Only the center pixel inverts; its 4 neighbours become white,
        // corners stay transparent.
        let and = [0xe0, 0xe0, 0xe0];
        let xor = [0x00, 0x40, 0x00];
        let s = CursorShape::decode(&hdr(CursorType::MONO, 3, 3), &[and, xor].concat()).unwrap();
        assert_eq!(pixels(&s), [T, W, T, W, K, W, T, W, T]);
    }

    fn palette(n: usize, entries: &[(usize, u32)]) -> Vec<u8> {
        let mut p = vec![0u8; n * 4];
        for &(i, c) in entries {
            p[i * 4..i * 4 + 4].copy_from_slice(&c.to_le_bytes());
        }
        p
    }

    #[test]
    fn color4() {
        // 3x1: indices 1, 2, 0 (high nibble first) -> row byte len 2.
        let mut data = vec![0x12, 0x00];
        data.extend(palette(16, &[(1, 0x00ff_0000), (2, 0x0000_ff00)]));
        data.push(0b0010_0000); // pixel 2 masked, colour 0 -> transparent
        let s = CursorShape::decode(&hdr(CursorType::COLOR4, 3, 1), &data).unwrap();
        assert_eq!(pixels(&s), [[0, 0, 0xff, 0xff], [0, 0xff, 0, 0xff], T]);
        // Palette truncated.
        assert!(CursorShape::decode(&hdr(CursorType::COLOR4, 3, 1), &data[..60]).is_err());
        // Mask missing entirely -> opaque.
        let s = CursorShape::decode(&hdr(CursorType::COLOR4, 3, 1), &data[..66]).unwrap();
        assert_eq!(pixels(&s)[2], K);
    }

    #[test]
    fn color8() {
        let mut data = vec![0, 5, 255];
        data.extend(palette(
            256,
            &[(0, 0x0012_3456), (5, 0x00ff_ffff), (255, 0x0000_0001)],
        ));
        // pixel 1 (white) masked -> invert; pixel 2 masked, other colour ->
        // transparent, but next to the invert pixel -> white outline.
        data.push(0b0110_0000);
        let s = CursorShape::decode(&hdr(CursorType::COLOR8, 3, 1), &data).unwrap();
        assert_eq!(pixels(&s), [[0x56, 0x34, 0x12, 0xff], K, W]);
        assert!(CursorShape::decode(&hdr(CursorType::COLOR8, 3, 1), &data[..1026]).is_err());
    }

    #[test]
    fn color16() {
        // red (0x7c00), green (0x03e0), blue (0x001f), mid (0x4210).
        let mut data = vec![];
        for p in [0x7c00u16, 0x03e0, 0x001f, 0x4210] {
            data.extend_from_slice(&p.to_le_bytes());
        }
        data.extend([0x00, 0x00]); // 2 rows of mask (2x2 cursor)
        let s = CursorShape::decode(&hdr(CursorType::COLOR16, 2, 2), &data).unwrap();
        assert_eq!(
            pixels(&s),
            [
                [0, 0, 0xff, 0xff],
                [0, 0xff, 0, 0xff],
                [0xff, 0, 0, 0xff],
                [0x84, 0x84, 0x84, 0xff]
            ]
        );
        assert!(CursorShape::decode(&hdr(CursorType::COLOR16, 2, 2), &data[..7]).is_err());
    }

    #[test]
    fn color24() {
        let data = [1, 2, 3, 0xff, 0xff, 0xff, 0b0100_0000];
        let s = CursorShape::decode(&hdr(CursorType::COLOR24, 2, 1), &data).unwrap();
        assert_eq!(pixels(&s), [[1, 2, 3, 0xff], K]);
        assert!(CursorShape::decode(&hdr(CursorType::COLOR24, 2, 1), &data[..5]).is_err());
    }

    #[test]
    fn color32() {
        // x channel ignored; masked black -> transparent.
        let data = [1, 2, 3, 0x77, 0, 0, 0, 0x55, 0b0100_0000];
        let s = CursorShape::decode(&hdr(CursorType::COLOR32, 2, 1), &data).unwrap();
        assert_eq!(pixels(&s), [[1, 2, 3, 0xff], T]);
        assert!(CursorShape::decode(&hdr(CursorType::COLOR32, 2, 1), &data[..7]).is_err());
    }

    #[test]
    fn rejects_bad_headers() {
        assert!(matches!(
            CursorShape::decode(&hdr(CursorType(7), 1, 1), &[0; 64]),
            Err(Error::Unsupported(_))
        ));
        assert!(CursorShape::decode(&hdr(CursorType::ALPHA, 1025, 1), &[0; 8192]).is_err());
        assert!(CursorShape::decode(&hdr(CursorType::MONO, u16::MAX, u16::MAX), &[]).is_err());
        // Zero-sized cursors decode to an empty pixmap.
        let s = CursorShape::decode(&hdr(CursorType::COLOR8, 0, 0), &[0; 1024]).unwrap();
        assert!(s.pixmap.data.is_empty());
    }

    fn cursor(flags: CursorFlags, unique: u64, data: &[u8]) -> Cursor<'_> {
        Cursor {
            flags,
            header: Some(CursorHeader {
                unique,
                ..hdr(CursorType::ALPHA, 1, 1)
            }),
            data,
        }
    }

    #[test]
    fn cache_protocol() {
        let mut c = CursorCache::new();
        let none = Cursor {
            flags: CursorFlags::NONE,
            header: None,
            data: &[],
        };
        assert_eq!(c.resolve(&none).unwrap(), None);

        // Not cached without CACHE_ME.
        let a = c
            .resolve(&cursor(CursorFlags::EMPTY, 1, &[1, 2, 3, 4]))
            .unwrap()
            .unwrap();
        assert_eq!(a.pixmap.data, [1, 2, 3, 4]);
        assert!(c.is_empty());
        assert!(c.resolve(&cursor(CursorFlags::FROM_CACHE, 1, &[])).is_err());

        let b = c
            .resolve(&cursor(CursorFlags::CACHE_ME, 2, &[5, 6, 7, 8]))
            .unwrap()
            .unwrap();
        let hit = c
            .resolve(&cursor(CursorFlags::FROM_CACHE, 2, &[]))
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&b, &hit));
        assert_eq!(c.len(), 1);

        assert!(c.remove(2));
        assert!(!c.remove(2));
        assert!(c.resolve(&cursor(CursorFlags::FROM_CACHE, 2, &[])).is_err());

        c.resolve(&cursor(CursorFlags::CACHE_ME, 3, &[0; 4]))
            .unwrap();
        c.resolve(&cursor(CursorFlags::CACHE_ME, 4, &[0; 4]))
            .unwrap();
        assert_eq!(c.len(), 2);
        c.clear();
        assert!(c.is_empty());

        // Bad data with CACHE_ME: error, nothing cached.
        assert!(
            c.resolve(&cursor(CursorFlags::CACHE_ME, 5, &[0; 3]))
                .is_err()
        );
        assert!(c.is_empty());
    }

    #[test]
    fn cache_bounds() {
        let mut c = CursorCache::with_limits(3, usize::MAX);
        for u in 0..5u64 {
            c.resolve(&cursor(CursorFlags::CACHE_ME, u, &[u as u8; 4]))
                .unwrap();
        }
        assert_eq!(c.len(), 3);
        assert!(c.get(0).is_none() && c.get(1).is_none());
        assert!(c.get(2).is_some() && c.get(4).is_some());
        // Re-inserting an existing key replaces, does not grow.
        c.resolve(&cursor(CursorFlags::CACHE_ME, 3, &[9; 4]))
            .unwrap();
        assert_eq!(c.len(), 3);
        assert_eq!(c.get(3).unwrap().pixmap.data, [9; 4]);
        // Oldest is now 2.
        c.resolve(&cursor(CursorFlags::CACHE_ME, 7, &[0; 4]))
            .unwrap();
        assert!(c.get(2).is_none());

        // Byte budget: room for exactly two 1x1 shapes.
        let one = CursorShape::decode(&hdr(CursorType::ALPHA, 1, 1), &[0; 4])
            .unwrap()
            .size_bytes();
        let mut c = CursorCache::with_limits(100, 2 * one);
        for u in 0..4u64 {
            c.resolve(&cursor(CursorFlags::CACHE_ME, u, &[0; 4]))
                .unwrap();
        }
        assert_eq!(c.len(), 2);
        assert!(c.get(3).is_some() && c.get(2).is_some());
        // Too big for the budget: returned but not cached.
        let mut c = CursorCache::with_limits(100, one - 1);
        assert!(
            c.resolve(&cursor(CursorFlags::CACHE_ME, 1, &[0; 4]))
                .unwrap()
                .is_some()
        );
        assert!(c.is_empty());
    }

    #[test]
    fn randomized_never_panics() {
        // Deterministic xorshift; random headers over random data, and
        // random bytes through the cursor message parser + cache.
        let mut s: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let mut cache = CursorCache::with_limits(8, 1 << 20);
        for _ in 0..3000 {
            let r = next();
            let header = CursorHeader {
                unique: r % 16,
                cursor_type: CursorType((r >> 8) as u8 % 9),
                width: (r >> 16) as u16 % 40,
                height: (r >> 32) as u16 % 40,
                hot_spot_x: (r >> 48) as u16,
                hot_spot_y: 0,
            };
            let len = (next() % 7000) as usize;
            let data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let _ = CursorShape::decode(&header, &data);
            let flags = CursorFlags((next() % 8) as u16);
            let cur = Cursor {
                flags,
                header: Some(header),
                data: &data,
            };
            if let Ok(Some(shape)) = cache.resolve(&cur) {
                assert_eq!(
                    shape.pixmap.data.len(),
                    shape.width as usize * shape.height as usize * 4
                );
            }
            let msg_len = (next() % 64) as usize;
            let msg: Vec<u8> = (0..msg_len).map(|_| next() as u8).collect();
            let ty = 101 + (next() % 9) as u16;
            if let Ok(Some(crate::wire::msg::cursor::CursorServerMsg::Set(
                crate::wire::msg::cursor::CursorSet { cursor, .. },
            ))) = crate::wire::msg::cursor::CursorServerMsg::parse(ty, &msg)
            {
                let _ = cache.resolve(&cursor);
            }
        }
    }
}
