//! GLZ ("global LZ") decoder: `SPICE_IMAGE_TYPE_GLZ_RGB` and
//! `SPICE_IMAGE_TYPE_ZLIB_GLZ_RGB`.
//!
//! GLZ is the LZ image codec with one addition: a back-reference may point
//! into an *earlier image* of a window shared by every GLZ image the server
//! sends on a session, so repeated content (icons, text, window chrome) costs
//! a few bytes. The client therefore keeps the decoded images in a
//! [`GlzDictionary`].
//!
//! The format is reconstructed from the server encoder (spice
//! `server/glz-encoder.c`, `glz-encode.tmpl.c`, `glz-encode-match.tmpl.c`,
//! `glz-encoder-dict.c`) and `spice-common/common/lz_common.h`.
//!
//! # Stream layout
//!
//! All header fields are big-endian:
//!
//! ```text
//! u32 magic           "LZ  " (0x20205a4c)
//! u32 version         0x00010001
//! u8  type            LzImageType in bits 0-3, top_down in bit 4
//! u32 width, height, stride
//! u64 id              image id in the shared window (increments per image)
//! u32 win_head_dist   id - (oldest image the encoder may still reference)
//! ...                 compressed pixels; for RGBA a second, alpha-only pass
//! ```
//!
//! The body is a sequence of control bytes. `ctrl < 32` is a literal run of
//! `ctrl + 1` pixels (3 bytes `b,g,r` for RGB24/RGB32, 2 bytes big-endian
//! x1r5g5b5 for RGB16, 1 byte for the alpha pass and palette images). Larger
//! values are a match:
//!
//! ```text
//! ctrl  = len:3 | far:1 | ofs[0..4]
//! [len extension bytes while len == 7: add, continue while 255]
//! u8    ofs[4..12]
//! far == 0: u8 = n:2 | image_dist[0..6], then n bytes image_dist[6..]
//! far == 1: u8 = n:2 | long:1 | ofs[12..17], then n bytes image_dist[0..],
//!           then if long: u8 ofs[17..25]
//! ```
//!
//! `len` is biased by 0 (RGB24/32), 1 (RGB16) or 2 (alpha, palette). With
//! `image_dist == 0` the reference is in the current image and `ofs + 1` is
//! the distance back from the current pixel; otherwise it is an absolute
//! pixel offset into image `id - image_dist`.
//!
//! Units are pixels for RGB images and bytes of packed indices for palette
//! images, in stream order (bottom row first unless `top_down`).

use std::collections::BTreeMap;
use std::ops::Range;

use crate::codec::inflate::zlib_decompress;
use crate::codec::lz::ImageType;
use crate::{Error, Pixmap, Result};

/// ASCII `"LZ  "` read big-endian.
const LZ_MAGIC: u32 = 0x2020_5a4c;
/// Major version the decoder understands.
const LZ_VERSION_MAJOR: u32 = 1;
/// Literal-run / match control boundary.
const MAX_COPY: usize = 32;

/// How an image is kept in the window, which fixes the unit of offsets.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Storage {
    /// 4 bytes per pixel, `B, G, R, A`.
    Rgb,
    /// Raw packed palette indices, 1 byte per unit.
    Plt,
}

/// A decoded image retained for later back-references.
struct WindowImage {
    storage: Storage,
    /// Size in the encoder's window accounting (pixels).
    pixels: u64,
    /// Stream-order data, see [`Storage`].
    data: Vec<u8>,
}

/// The client half of the GLZ shared window: decoded images keyed by their
/// GLZ image id, so later images can copy pixels out of them.
///
/// Create one per GLZ dictionary (the `glz_dictionary_id` sent in
/// `SPICE_MSGC_DISPLAY_INIT`) with the same `glz_dictionary_window_size`
/// that was sent to the server, and feed it every `GLZ_RGB` /
/// `ZLIB_GLZ_RGB` image of the display channel in arrival order.
///
/// Eviction mirrors the encoder: each image header carries the distance to
/// the oldest image the encoder may still reference, and everything older is
/// dropped before decoding. Independently, the total retained size never
/// exceeds the window size (the encoder's window holds at most that many
/// pixels, current image included), which bounds memory to
/// `4 * window_size` bytes.
pub struct GlzDictionary {
    window_size: u32,
    images: BTreeMap<u64, WindowImage>,
    /// Sum of `pixels` over `images`.
    stored: u64,
}

impl core::fmt::Debug for GlzDictionary {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GlzDictionary")
            .field("window_size", &self.window_size)
            .field("images", &self.images.len())
            .field("stored_pixels", &self.stored)
            .finish()
    }
}

impl GlzDictionary {
    /// Largest window the format can address (`LZ_MAX_WINDOW_SIZE`, 2^25
    /// pixels); larger requested sizes are clamped to it.
    pub const MAX_WINDOW_SIZE: u32 = 1 << 25;

    /// Creates an empty dictionary for a window of `window_size` pixels
    /// (`glz_dictionary_window_size` from `DISPLAY_INIT`).
    pub fn new(window_size: u32) -> Self {
        GlzDictionary {
            window_size: window_size.min(Self::MAX_WINDOW_SIZE),
            images: BTreeMap::new(),
            stored: 0,
        }
    }

    /// The (clamped) window size in pixels.
    pub fn window_size(&self) -> u32 {
        self.window_size
    }

    /// Number of images currently retained.
    pub fn len(&self) -> usize {
        self.images.len()
    }

    /// Whether no image is retained.
    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    /// Whether the image with GLZ id `id` is retained.
    pub fn contains(&self, id: u64) -> bool {
        self.images.contains_key(&id)
    }

    /// Drops every retained image (e.g. when the server resets the
    /// dictionary or the channel reconnects).
    pub fn clear(&mut self) {
        self.images.clear();
        self.stored = 0;
    }

    /// Decodes a `GLZ_RGB` payload (the `data` of `SpiceLZRGBData`) into a
    /// top-down BGRA [`Pixmap`] and retains it in the window.
    ///
    /// Palette GLZ types are rejected here; use
    /// [`decode_with_palette`](Self::decode_with_palette).
    pub fn decode(&mut self, data: &[u8]) -> Result<Pixmap> {
        self.decode_with_palette(data, None)
    }

    /// Like [`decode`](Self::decode), also accepting palette image types
    /// (`PLT1_LE/BE`, `PLT4_LE/BE`, `PLT8`). Palette entries are SPICE
    /// `0xXXRRGGBB` words; out-of-range indices wrap modulo the palette size.
    ///
    /// The SPICE server only uses GLZ for RGB bitmaps, so this is for
    /// completeness.
    pub fn decode_with_palette(&mut self, data: &[u8], palette: Option<&[u32]>) -> Result<Pixmap> {
        let mut rd = Reader { data, pos: 0 };
        let hdr = Header::parse(&mut rd)?;

        let (storage, units, server_pixels) = hdr.geometry()?;
        if server_pixels > u64::from(self.window_size) {
            return Err(Error::codec(format!(
                "glz: image of {server_pixels} pixels exceeds window of {}",
                self.window_size
            )));
        }
        let mut out = Pixmap::new(hdr.width, hdr.height)
            .ok_or_else(|| Error::codec("glz: image too large"))?;
        if storage == Storage::Plt && palette.is_none_or(|p| p.is_empty()) {
            return Err(Error::codec("glz: palette image without a palette"));
        }

        // Ids at or past this one belong to an earlier incarnation of the
        // dictionary (server reset); they can never be referenced again.
        self.retire(|k| k >= hdr.id);
        // Encoder semantics: nothing older than the window head is ever
        // referenced again.
        let head = hdr.id.saturating_sub(u64::from(hdr.win_head_dist));
        self.retire(|k| k < head);

        let unit = if storage == Storage::Rgb { 4 } else { 1 };
        let mut cur = vec![0u8; units * unit];
        let images = &self.images;
        match hdr.image_type {
            ImageType::RGB16 => decode_pass(&mut rd, Pass::Rgb16, &mut cur, hdr.id, images)?,
            ImageType::RGB24 | ImageType::RGB32 => {
                decode_pass(&mut rd, Pass::Rgb24, &mut cur, hdr.id, images)?
            }
            ImageType::RGBA => {
                decode_pass(&mut rd, Pass::Rgb24, &mut cur, hdr.id, images)?;
                decode_pass(&mut rd, Pass::Alpha, &mut cur, hdr.id, images)?;
            }
            _ => decode_pass(&mut rd, Pass::Plt, &mut cur, hdr.id, images)?,
        }

        hdr.render(&cur, palette.unwrap_or(&[]), &mut out);

        // Retain, keeping the window within its size.
        while self.stored + server_pixels > u64::from(self.window_size) {
            let Some((_, old)) = self.images.pop_first() else {
                break;
            };
            self.stored -= old.pixels;
        }
        self.stored += server_pixels;
        self.images.insert(
            hdr.id,
            WindowImage {
                storage,
                pixels: server_pixels,
                data: cur,
            },
        );
        Ok(out)
    }

    /// Decodes a `ZLIB_GLZ_RGB` payload: the `SpiceZlibGlzRGBData` fields
    /// `glz_data_size: u32_le, data_size: u32_le` followed by `data_size`
    /// bytes of zlib stream that inflate to exactly `glz_data_size` bytes of
    /// GLZ data.
    pub fn decode_zlib_glz(&mut self, payload: &[u8]) -> Result<Pixmap> {
        let mut rd = Reader {
            data: payload,
            pos: 0,
        };
        let glz_size = u32::from_le_bytes(rd.array()?) as usize;
        let data_size = u32::from_le_bytes(rd.array()?) as usize;
        let zdata = rd.take(data_size)?;
        // A GLZ stream never needs more than ~5 bytes per window pixel
        // (worst case RGBA: 3 + 1 literal bytes plus 1/32 control bytes).
        let max = (self.window_size as usize)
            .saturating_mul(5)
            .saturating_add(1024);
        if glz_size > max {
            return Err(Error::codec(format!(
                "zlib_glz: glz size {glz_size} too large"
            )));
        }
        let glz = zlib_decompress(zdata, glz_size)?;
        self.decode(&glz)
    }

    /// Removes every retained image whose id matches `pred`.
    fn retire(&mut self, pred: impl Fn(u64) -> bool) {
        let stored = &mut self.stored;
        self.images.retain(|&k, img| {
            if pred(k) {
                *stored -= img.pixels;
                false
            } else {
                true
            }
        });
    }
}

/// Bounds-checked big-endian cursor.
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let s = self
            .data
            .get(self.pos..)
            .and_then(|r| r.get(..n))
            .ok_or_else(|| Error::codec("glz: truncated stream"))?;
        self.pos += n;
        Ok(s)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let s = self.take(N)?;
        let mut a = [0u8; N];
        a.copy_from_slice(s);
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.array()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.array()?))
    }
}

/// The fixed GLZ image header.
struct Header {
    image_type: ImageType,
    top_down: bool,
    width: u32,
    height: u32,
    stride: u32,
    id: u64,
    win_head_dist: u32,
}

impl Header {
    fn parse(rd: &mut Reader<'_>) -> Result<Header> {
        if rd.u32()? != LZ_MAGIC {
            return Err(Error::codec("glz: bad magic"));
        }
        let version = rd.u32()?;
        if version >> 16 != LZ_VERSION_MAJOR {
            return Err(Error::unsupported(format!("glz: version {version:#x}")));
        }
        let t = rd.u8()?;
        Ok(Header {
            image_type: ImageType(u32::from(t & 0x0f)),
            top_down: t & 0x10 != 0,
            width: rd.u32()?,
            height: rd.u32()?,
            stride: rd.u32()?,
            id: rd.u64()?,
            win_head_dist: rd.u32()?,
        })
    }

    /// Bits per pixel of a palette type, `None` for RGB types.
    fn plt_bits(&self) -> Option<u32> {
        match self.image_type {
            ImageType::PLT1_LE | ImageType::PLT1_BE => Some(1),
            ImageType::PLT4_LE | ImageType::PLT4_BE => Some(4),
            ImageType::PLT8 => Some(8),
            _ => None,
        }
    }

    /// Returns `(storage, units to decode, size in window pixels)`.
    fn geometry(&self) -> Result<(Storage, usize, u64)> {
        let px = u64::from(self.width) * u64::from(self.height);
        match self.image_type {
            ImageType::RGB16 | ImageType::RGB24 | ImageType::RGB32 | ImageType::RGBA => {
                if px > Pixmap::MAX_PIXELS {
                    return Err(Error::codec("glz: image too large"));
                }
                Ok((Storage::Rgb, px as usize, px))
            }
            _ => {
                let Some(bits) = self.plt_bits() else {
                    return Err(Error::unsupported(format!(
                        "glz: image type {}",
                        self.image_type.0
                    )));
                };
                let min_stride = (u64::from(self.width) * u64::from(bits)).div_ceil(8);
                let stride = u64::from(self.stride);
                if stride < min_stride || stride > min_stride + 1 {
                    return Err(Error::codec("glz: bad palette stride"));
                }
                let bytes = stride * u64::from(self.height);
                if bytes > Pixmap::MAX_PIXELS || px > Pixmap::MAX_PIXELS {
                    return Err(Error::codec("glz: image too large"));
                }
                Ok((Storage::Plt, bytes as usize, bytes * u64::from(8 / bits)))
            }
        }
    }

    /// Writes the stream-order decoded units into the top-down `out`.
    fn render(&self, cur: &[u8], palette: &[u32], out: &mut Pixmap) {
        let h = self.height;
        if self.width == 0 {
            // Nothing to draw; don't walk (up to 2^28) empty rows.
            return;
        }
        let w = self.width as usize;
        for y in 0..h {
            let dst_y = if self.top_down { y } else { h - 1 - y };
            let dst = out.row_mut(dst_y);
            match self.plt_bits() {
                None => {
                    let src = &cur[y as usize * w * 4..][..w * 4];
                    dst.copy_from_slice(src);
                    if self.image_type != ImageType::RGBA {
                        for px in dst.as_chunks_mut::<4>().0 {
                            px[3] = 0xff;
                        }
                    }
                }
                Some(_) => {
                    let stride = self.stride as usize;
                    let src = &cur[y as usize * stride..][..stride];
                    for (x, px) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let idx = match self.image_type {
                            ImageType::PLT8 => src[x],
                            ImageType::PLT4_LE => (src[x / 2] >> (4 * (x % 2))) & 0x0f,
                            ImageType::PLT4_BE => (src[x / 2] >> (4 * (1 - x % 2))) & 0x0f,
                            ImageType::PLT1_LE => (src[x / 8] >> (x % 8)) & 1,
                            _ => (src[x / 8] >> (7 - x % 8)) & 1,
                        };
                        let v = palette[usize::from(idx) % palette.len()];
                        *px = [v as u8, (v >> 8) as u8, (v >> 16) as u8, 0xff];
                    }
                }
            }
        }
    }
}

/// One decoding pass over the body; the unit, literal encoding and length
/// bias depend on it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// RGB16 literals (2 bytes, x1r5g5b5 big-endian), length bias 1.
    Rgb16,
    /// RGB24/RGB32 literals (3 bytes `b, g, r`), no length bias.
    Rgb24,
    /// RGBA second pass: alpha byte only, length bias 2.
    Alpha,
    /// Palette images: raw index bytes, length bias 2.
    Plt,
}

impl Pass {
    fn unit(self) -> usize {
        if self == Pass::Plt { 1 } else { 4 }
    }
    fn len_bias(self) -> usize {
        match self {
            Pass::Rgb24 => 0,
            Pass::Rgb16 => 1,
            Pass::Alpha | Pass::Plt => 2,
        }
    }
    fn literal_bytes(self) -> usize {
        match self {
            Pass::Rgb16 => 2,
            Pass::Rgb24 => 3,
            Pass::Alpha | Pass::Plt => 1,
        }
    }
    /// Bytes of each unit a match copies.
    fn copy_range(self) -> Range<usize> {
        match self {
            Pass::Rgb16 | Pass::Rgb24 => 0..4,
            Pass::Alpha => 3..4,
            Pass::Plt => 0..1,
        }
    }
    fn storage(self) -> Storage {
        if self == Pass::Plt {
            Storage::Plt
        } else {
            Storage::Rgb
        }
    }
}

/// Expands a 5-bit channel to 8 bits.
fn ex5(c: u16) -> u8 {
    let c = (c & 0x1f) as u8;
    (c << 3) | (c >> 2)
}

/// Decodes one pass filling all of `cur` (`cur.len() / pass.unit()` units).
fn decode_pass(
    rd: &mut Reader<'_>,
    pass: Pass,
    cur: &mut [u8],
    id: u64,
    images: &BTreeMap<u64, WindowImage>,
) -> Result<()> {
    let unit = pass.unit();
    let n = cur.len() / unit;
    let r = pass.copy_range();
    let mut op = 0usize;
    while op < n {
        let ctrl = usize::from(rd.u8()?);
        if ctrl < MAX_COPY {
            let cnt = ctrl + 1;
            if cnt > n - op {
                return Err(Error::codec("glz: literal run overflows image"));
            }
            let lit = rd.take(cnt * pass.literal_bytes())?;
            let dst = &mut cur[op * unit..(op + cnt) * unit];
            match pass {
                Pass::Rgb24 => {
                    for (d, s) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(lit.as_chunks::<3>().0)
                    {
                        *d = [s[0], s[1], s[2], 0xff];
                    }
                }
                Pass::Rgb16 => {
                    for (d, s) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(lit.as_chunks::<2>().0)
                    {
                        let v = u16::from_be_bytes(*s);
                        *d = [ex5(v), ex5(v >> 5), ex5(v >> 10), 0xff];
                    }
                }
                Pass::Alpha => {
                    for (d, &a) in dst.as_chunks_mut::<4>().0.iter_mut().zip(lit) {
                        d[3] = a;
                    }
                }
                Pass::Plt => dst.copy_from_slice(lit),
            }
            op += cnt;
            continue;
        }

        let mut len = ctrl >> 5;
        let far = (ctrl >> 4) & 1 != 0;
        let mut ofs = ctrl & 0x0f;
        if len == 7 {
            loop {
                let c = rd.u8()?;
                len += usize::from(c);
                if c != 255 {
                    break;
                }
                if len > n {
                    return Err(Error::codec("glz: match overflows image"));
                }
            }
        }
        ofs += usize::from(rd.u8()?) << 4;
        let code = rd.u8()?;
        let extra = usize::from(code >> 6);
        let mut image_dist = 0u64;
        if !far {
            image_dist = u64::from(code & 0x3f);
            for i in 0..extra {
                image_dist += u64::from(rd.u8()?) << (6 + 8 * i);
            }
        } else {
            let long = code & 0x20 != 0;
            ofs += usize::from(code & 0x1f) << 12;
            for i in 0..extra {
                image_dist += u64::from(rd.u8()?) << (8 * i);
            }
            if long {
                ofs += usize::from(rd.u8()?) << 17;
            }
        }
        len += pass.len_bias();
        if len > n - op {
            return Err(Error::codec("glz: match overflows image"));
        }

        if image_dist == 0 {
            let dist = ofs + 1;
            if dist > op {
                return Err(Error::codec("glz: reference before image start"));
            }
            let src = op - dist;
            if r.len() == unit && dist >= len {
                cur.copy_within(src * unit..(src + len) * unit, op * unit);
            } else {
                for k in 0..len {
                    let s = (src + k) * unit;
                    let d = (op + k) * unit;
                    cur.copy_within(s + r.start..s + r.end, d + r.start);
                }
            }
        } else {
            let img = id
                .checked_sub(image_dist)
                .and_then(|ref_id| images.get(&ref_id))
                .ok_or_else(|| {
                    Error::codec(format!(
                        "glz: reference to image {image_dist} back from {id} not in window"
                    ))
                })?;
            if img.storage != pass.storage() {
                return Err(Error::codec("glz: reference to image of another kind"));
            }
            let avail = img.data.len() / unit;
            if ofs > avail || len > avail - ofs {
                return Err(Error::codec("glz: reference past end of image"));
            }
            let src = &img.data[ofs * unit..(ofs + len) * unit];
            let dst = &mut cur[op * unit..(op + len) * unit];
            if r.len() == unit {
                dst.copy_from_slice(src);
            } else {
                for (d, s) in dst.chunks_exact_mut(unit).zip(src.chunks_exact(unit)) {
                    d[r.clone()].copy_from_slice(&s[r.clone()]);
                }
            }
        }
        op += len;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! The server's GLZ output isn't captured anywhere, so these tests carry
    //! a small encoder that writes the exact bit format of the server's
    //! `glz-encode.tmpl.c` / `glz-encode-match.tmpl.c` (literal runs and
    //! matches, with the same biases and distance encodings) from an explicit
    //! token list, plus a brute-force matcher to produce token lists.

    use super::*;

    /// Window references a test encoder may use: `(image_dist, units)`.
    type Prev<'a> = &'a [(u64, &'a [u32])];

    #[derive(Debug, Clone, PartialEq)]
    enum Tok {
        /// One literal unit.
        Lit(u32),
        /// `image_dist == 0`: `ofs` is the distance back (>= 1); otherwise
        /// the absolute unit offset in the referenced image.
        Ref {
            image_dist: u64,
            ofs: usize,
            len: usize,
        },
    }

    fn literal_bytes(pass: Pass, v: u32, out: &mut Vec<u8>) {
        match pass {
            Pass::Rgb24 => out.extend_from_slice(&[v as u8, (v >> 8) as u8, (v >> 16) as u8]),
            Pass::Rgb16 => out.extend_from_slice(&(v as u16).to_be_bytes()),
            Pass::Alpha | Pass::Plt => out.push(v as u8),
        }
    }

    /// Port of the server's `encode_match` (GLZ_ENCODE_MATCH).
    fn encode_match(out: &mut Vec<u8>, image_distance: u64, pixel_distance: usize, mut len: usize) {
        let pd = pixel_distance;
        let short = pd < 4096;
        let flag = if short { 0 } else { 16 };
        if len < 7 {
            out.push(((len << 5) + flag + (pd & 0x0f)) as u8);
        } else {
            out.push(((7 << 5) + flag + (pd & 0x0f)) as u8);
            len -= 7;
            while len >= 255 {
                out.push(255);
                len -= 255;
            }
            out.push(len as u8);
        }
        out.push((pd >> 4) as u8);
        let id = image_distance;
        if short {
            if id < 64 {
                out.push((id & 0x3f) as u8);
            } else if id < 16384 {
                out.extend_from_slice(&[(0x40 + (id & 0x3f)) as u8, (id >> 6) as u8]);
            } else if id < 4_194_304 {
                out.extend_from_slice(&[
                    (0x80 + (id & 0x3f)) as u8,
                    (id >> 6) as u8,
                    (id >> 14) as u8,
                ]);
            } else {
                out.extend_from_slice(&[
                    (0xc0 + (id & 0x3f)) as u8,
                    (id >> 6) as u8,
                    (id >> 14) as u8,
                    (id >> 22) as u8,
                ]);
            }
        } else {
            let long = if pd < 131_072 { 0 } else { 32 };
            let p = (pd >> 12) & 31;
            if id == 0 {
                out.push((long + p) as u8);
            } else if id < 256 {
                out.extend_from_slice(&[(long + 0x40 + p) as u8, id as u8]);
            } else if id < 65536 {
                out.extend_from_slice(&[(long + 0x80 + p) as u8, id as u8, (id >> 8) as u8]);
            } else {
                out.extend_from_slice(&[
                    (long + 0xc0 + p) as u8,
                    id as u8,
                    (id >> 8) as u8,
                    (id >> 16) as u8,
                ]);
            }
            if long != 0 {
                out.push((pd >> 17) as u8);
            }
        }
    }

    /// Serialises a token list for one pass.
    fn emit(pass: Pass, toks: &[Tok], out: &mut Vec<u8>) {
        let mut lits: Vec<u32> = Vec::new();
        let flush = |lits: &mut Vec<u32>, out: &mut Vec<u8>| {
            for chunk in lits.chunks(MAX_COPY) {
                out.push((chunk.len() - 1) as u8);
                for &v in chunk {
                    literal_bytes(pass, v, out);
                }
            }
            lits.clear();
        };
        for t in toks {
            match *t {
                Tok::Lit(v) => lits.push(v),
                Tok::Ref {
                    image_dist,
                    ofs,
                    len,
                } => {
                    flush(&mut lits, out);
                    let pd = if image_dist == 0 { ofs - 1 } else { ofs };
                    let biased = len - pass.len_bias();
                    assert!(biased > 0);
                    encode_match(out, image_dist, pd, biased);
                }
            }
        }
        flush(&mut lits, out);
    }

    /// Brute-force greedy matcher over the current image and `prev`.
    fn tokenize(pass: Pass, cur: &[u32], prev: Prev<'_>) -> Vec<Tok> {
        let min = pass.len_bias().max(1) + 1;
        let n = cur.len();
        let mut toks = Vec::new();
        let mut i = 0;
        while i < n {
            let mut best: Option<Tok> = None;
            let mut best_len = min - 1;
            for j in 0..i {
                let l = (0..n - i).take_while(|&k| cur[j + k] == cur[i + k]).count();
                if l > best_len {
                    best_len = l;
                    best = Some(Tok::Ref {
                        image_dist: 0,
                        ofs: i - j,
                        len: l,
                    });
                }
            }
            for &(dist, img) in prev {
                for j in 0..img.len() {
                    let l = (0..(n - i).min(img.len() - j))
                        .take_while(|&k| img[j + k] == cur[i + k])
                        .count();
                    if l > best_len {
                        best_len = l;
                        best = Some(Tok::Ref {
                            image_dist: dist,
                            ofs: j,
                            len: l,
                        });
                    }
                }
            }
            match best {
                Some(t) => {
                    toks.push(t);
                    i += best_len;
                }
                None => {
                    toks.push(Tok::Lit(cur[i]));
                    i += 1;
                }
            }
        }
        toks
    }

    fn header(
        ty: ImageType,
        top_down: bool,
        w: u32,
        h: u32,
        stride: u32,
        id: u64,
        whd: u32,
    ) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&LZ_MAGIC.to_be_bytes());
        v.extend_from_slice(&0x0001_0001u32.to_be_bytes());
        v.push(ty.0 as u8 | if top_down { 0x10 } else { 0 });
        for x in [w, h, stride] {
            v.extend_from_slice(&x.to_be_bytes());
        }
        v.extend_from_slice(&id.to_be_bytes());
        v.extend_from_slice(&whd.to_be_bytes());
        v
    }

    /// Deterministic xorshift.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// An image built from a small alphabet, with copied spans from `prev`
    /// and from itself, so the matcher finds both kinds of reference.
    fn synth(rng: &mut Rng, n: usize, alphabet: &[u32], prev: &[u32]) -> Vec<u32> {
        let mut v: Vec<u32> = Vec::with_capacity(n);
        while v.len() < n {
            match rng.below(4) {
                0 if !prev.is_empty() => {
                    let s = rng.below(prev.len() as u64) as usize;
                    let l = (rng.below(12) as usize + 3).min(prev.len() - s);
                    v.extend_from_slice(&prev[s..s + l]);
                }
                1 if !v.is_empty() => {
                    let s = rng.below(v.len() as u64) as usize;
                    let l = rng.below(10) as usize + 3;
                    for k in 0..l {
                        v.push(v[s + k]);
                    }
                }
                _ => v.push(alphabet[rng.below(alphabet.len() as u64) as usize]),
            }
        }
        v.truncate(n);
        v
    }

    fn has_refs(toks: &[Tok]) -> (bool, bool) {
        let inner = toks
            .iter()
            .any(|t| matches!(t, Tok::Ref { image_dist: 0, .. }));
        let cross = toks.iter().any(|t| {
            matches!(
                t,
                Tok::Ref {
                    image_dist: 1..,
                    ..
                }
            )
        });
        (inner, cross)
    }

    fn rgb_bgra(v: u32) -> [u8; 4] {
        [v as u8, (v >> 8) as u8, (v >> 16) as u8, 0xff]
    }

    fn expect_rows(pix: &Pixmap, w: u32, h: u32, top_down: bool, px: &[[u8; 4]]) {
        assert_eq!((pix.width, pix.height), (w, h));
        for y in 0..h {
            let sy = if top_down { y } else { h - 1 - y };
            let want: Vec<u8> = px[(sy * w) as usize..((sy + 1) * w) as usize].concat();
            assert_eq!(pix.row(y), &want[..], "row {y}");
        }
    }

    #[test]
    fn hand_built_run() {
        // 4x1 RGB32: one literal pixel, then a run (distance 1, length 3).
        let mut d = header(ImageType::RGB32, true, 4, 1, 16, 0, 0);
        d.extend_from_slice(&[0x00, 1, 2, 3, 0x60, 0x00, 0x00]);
        let mut dict = GlzDictionary::new(1 << 20);
        let pix = dict.decode(&d).unwrap();
        assert_eq!(pix.data, [1, 2, 3, 255].repeat(4));
        assert!(dict.contains(0));
    }

    #[test]
    fn hand_built_cross_image() {
        let mut dict = GlzDictionary::new(1 << 20);
        // Image 0: 4 distinct literal pixels.
        let mut d0 = header(ImageType::RGB24, true, 4, 1, 12, 0, 0);
        d0.extend_from_slice(&[0x03, 1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4, 4]);
        dict.decode(&d0).unwrap();
        // Image 1 (head = image 0): copy 2 pixels from image 0 at offset 2
        // (ctrl 0x42 = len 2 | ofs 2, ofs high 0, image_dist 1), then a
        // literal.
        let mut d1 = header(ImageType::RGB24, true, 3, 1, 9, 1, 1);
        d1.extend_from_slice(&[0x42, 0x00, 0x01, 0x00, 9, 9, 9]);
        let pix = dict.decode(&d1).unwrap();
        assert_eq!(pix.data, [3, 3, 3, 255, 4, 4, 4, 255, 9, 9, 9, 255]);
    }

    /// Geometry of one test image: `(stride, pass, units, alphabet)`.
    fn test_geometry(ty: ImageType, w: u32, h: u32) -> (u32, Pass, usize, Vec<u32>) {
        match ty {
            ImageType::RGB16 => (
                w * 2,
                Pass::Rgb16,
                (w * h) as usize,
                (0..6).map(|i| i * 0x0c63).collect(),
            ),
            ImageType::RGB24 | ImageType::RGB32 | ImageType::RGBA => (
                w * if ty == ImageType::RGB24 { 3 } else { 4 },
                Pass::Rgb24,
                (w * h) as usize,
                (0..6).map(|i| i * 0x0020_3040 + 7).collect(),
            ),
            _ => {
                let bits = match ty {
                    ImageType::PLT8 => 8,
                    ImageType::PLT4_LE | ImageType::PLT4_BE => 4,
                    _ => 1,
                };
                let stride = (w * bits).div_ceil(8);
                (
                    stride,
                    Pass::Plt,
                    (stride * h) as usize,
                    (0..5).map(|i| i * 37 + 1).collect(),
                )
            }
        }
    }

    /// Independent expectation of the decoded pixels in stream order.
    fn expected(
        ty: ImageType,
        w: u32,
        stride: u32,
        main: &[u32],
        alpha: &[u32],
        pal: &[u32],
    ) -> Vec<[u8; 4]> {
        match ty {
            ImageType::RGB16 => main
                .iter()
                .map(|&v| {
                    let e = |c: u32| (((c & 31) << 3) | ((c & 31) >> 2)) as u8;
                    [e(v), e(v >> 5), e(v >> 10), 0xff]
                })
                .collect(),
            ImageType::RGB24 | ImageType::RGB32 => main.iter().map(|&v| rgb_bgra(v)).collect(),
            ImageType::RGBA => main
                .iter()
                .zip(alpha)
                .map(|(&v, &a)| {
                    let mut p = rgb_bgra(v);
                    p[3] = a as u8;
                    p
                })
                .collect(),
            _ => {
                let mut px = Vec::new();
                for row in main.chunks(stride as usize) {
                    for x in 0..w as usize {
                        let idx = match ty {
                            ImageType::PLT8 => row[x],
                            ImageType::PLT4_LE => (row[x / 2] >> (4 * (x % 2))) & 15,
                            ImageType::PLT4_BE => (row[x / 2] >> (4 - 4 * (x % 2))) & 15,
                            ImageType::PLT1_LE => (row[x / 8] >> (x % 8)) & 1,
                            _ => (row[x / 8] >> (7 - x % 8)) & 1,
                        };
                        px.push(rgb_bgra(pal[idx as usize]));
                    }
                }
                px
            }
        }
    }

    /// Encodes and decodes a sequence of images of one type, each allowed to
    /// reference the previous two.
    fn round_trip_sequence(ty: ImageType, seed: u64) {
        let mut rng = Rng(seed);
        let mut dict = GlzDictionary::new(1 << 20);
        // (id, main units, alpha units)
        let mut history: Vec<(u64, Vec<u32>, Vec<u32>)> = Vec::new();
        let palette: Vec<u32> = (0..256u32)
            .map(|i| i.wrapping_mul(0x0101_0f07) & 0xff_ffff)
            .collect();
        let (mut saw_inner, mut saw_cross) = (false, false);
        for (k, id) in [3u64, 4, 5, 7].into_iter().enumerate() {
            let (w, h) = (11 + k as u32 * 3, 7u32);
            let top_down = k % 2 == 0;
            let whd = match history.len() {
                0 => 0,
                l => (id - history[l.saturating_sub(2)].0) as u32,
            };
            let prev: Vec<(u64, &[u32])> = history
                .iter()
                .rev()
                .take(2)
                .map(|(i, m, _)| (id - i, &m[..]))
                .collect();
            let prev_a: Vec<(u64, &[u32])> = history
                .iter()
                .rev()
                .take(2)
                .map(|(i, _, a)| (id - i, &a[..]))
                .collect();
            let flat_prev: Vec<u32> = prev.iter().flat_map(|(_, p)| p.iter().copied()).collect();

            let (stride, pass, units, alphabet) = test_geometry(ty, w, h);
            let main = synth(&mut rng, units, &alphabet, &flat_prev);
            let toks = tokenize(pass, &main, &prev);
            let (i, c) = has_refs(&toks);
            saw_inner |= i;
            saw_cross |= c;
            let mut d = header(ty, top_down, w, h, stride, id, whd);
            emit(pass, &toks, &mut d);

            let mut alpha = Vec::new();
            if ty == ImageType::RGBA {
                let flat: Vec<u32> = prev_a.iter().flat_map(|(_, p)| p.iter().copied()).collect();
                alpha = synth(&mut rng, units, &[0, 0x80, 0xff], &flat);
                let atoks = tokenize(Pass::Alpha, &alpha, &prev_a);
                let (i, c) = has_refs(&atoks);
                saw_inner |= i;
                saw_cross |= c;
                emit(Pass::Alpha, &atoks, &mut d);
            }

            let pix = dict.decode_with_palette(&d, Some(&palette)).unwrap();
            let want = expected(ty, w, stride, &main, &alpha, &palette);
            expect_rows(&pix, w, h, top_down, &want);
            history.push((id, main, alpha));
        }
        assert!(
            saw_inner && saw_cross,
            "type {ty:?}: matcher produced no references"
        );
    }

    #[test]
    fn round_trip_all_types() {
        for (n, ty) in [
            ImageType::RGB32,
            ImageType::RGB24,
            ImageType::RGB16,
            ImageType::RGBA,
            ImageType::PLT8,
            ImageType::PLT4_LE,
            ImageType::PLT4_BE,
            ImageType::PLT1_LE,
            ImageType::PLT1_BE,
        ]
        .into_iter()
        .enumerate()
        {
            round_trip_sequence(ty, 0x1234_5678 + n as u64);
        }
    }

    #[test]
    fn long_distances_and_image_dist_widths() {
        // A large base image (id 0) and a large current image, exercising
        // every pixel-offset width (short / medium / long) and every
        // image-distance width for both offset kinds.
        let mut dict = GlzDictionary::new(GlzDictionary::MAX_WINDOW_SIZE);
        let mut rng = Rng(99);
        let base: Vec<u32> = (0..200_000)
            .map(|_| rng.next() as u32 & 0xff_ffff)
            .collect();
        let mut d = header(ImageType::RGB32, true, 1000, 200, 4000, 0, 0);
        let lits: Vec<Tok> = base.iter().map(|&v| Tok::Lit(v)).collect();
        emit(Pass::Rgb24, &lits, &mut d);
        dict.decode(&d).unwrap();

        for &(id, short_ofs) in &[(1u64, 3usize), (100, 4000), (20_000, 77), (5_000_000, 1)] {
            for &far_ofs in &[5000usize, 140_000, 199_000] {
                let mut toks = Vec::new();
                let mut want = Vec::new();
                for (ofs, len) in [(short_ofs, 9), (far_ofs, 300)] {
                    toks.push(Tok::Ref {
                        image_dist: id,
                        ofs,
                        len,
                    });
                    want.extend_from_slice(&base[ofs..ofs + len]);
                }
                // Fill so an in-image long-distance reference is possible.
                for _ in 0..140_000 {
                    let v = rng.next() as u32 & 0xff_ffff;
                    toks.push(Tok::Lit(v));
                    want.push(v);
                }
                for dist in [5000usize, 135_000] {
                    let s = want.len() - dist;
                    let seg: Vec<u32> = want[s..s + 20].to_vec();
                    toks.push(Tok::Ref {
                        image_dist: 0,
                        ofs: dist,
                        len: 20,
                    });
                    want.extend_from_slice(&seg);
                }
                let w = want.len() as u32;
                let mut d = header(ImageType::RGB32, true, w, 1, w * 4, id, id as u32);
                emit(Pass::Rgb24, &toks, &mut d);
                let pix = dict.decode(&d).unwrap();
                let exp: Vec<u8> = want.iter().flat_map(|&v| rgb_bgra(v)).collect();
                assert_eq!(pix.data, exp, "id {id} far {far_ofs}");
                // Keep the base as the only other image for the next round.
                dict.retire(|k| k != 0);
            }
        }
    }

    fn literal_image(id: u64, whd: u32, n: u32, v: u32) -> Vec<u8> {
        let mut d = header(ImageType::RGB32, true, n, 1, n * 4, id, whd);
        emit(Pass::Rgb24, &vec![Tok::Lit(v); n as usize], &mut d);
        d
    }

    fn cross_ref(id: u64, whd: u32, image_dist: u64) -> Vec<u8> {
        let mut d = header(ImageType::RGB32, true, 2, 1, 8, id, whd);
        let t = Tok::Ref {
            image_dist,
            ofs: 0,
            len: 2,
        };
        emit(Pass::Rgb24, &[t], &mut d);
        d
    }

    #[test]
    fn eviction_follows_window_head() {
        let mut dict = GlzDictionary::new(1000);
        for id in 0..4 {
            let d = literal_image(id, id as u32, 10, 0x10 * id as u32);
            dict.decode(&d).unwrap();
        }
        assert_eq!(dict.len(), 4);
        // Head = image 2: 0 and 1 are dropped; 2 is still referenceable.
        let pix = dict.decode(&cross_ref(4, 2, 2)).unwrap();
        assert_eq!(pix.data, [0x20, 0, 0, 255].repeat(2));
        assert!(!dict.contains(0) && !dict.contains(1) && dict.contains(2));
        assert!(dict.decode(&cross_ref(5, 4, 4)).is_err(), "image 1 evicted");
        // win_head_dist 0: the window restarts with this image.
        dict.decode(&literal_image(6, 0, 3, 1)).unwrap();
        assert_eq!(dict.len(), 1);
        // Server-side reset: ids restart from 0, stale ids are dropped.
        dict.decode(&literal_image(0, 0, 3, 1)).unwrap();
        assert!(dict.contains(0) && !dict.contains(6));
    }

    #[test]
    fn eviction_by_capacity() {
        let mut dict = GlzDictionary::new(25);
        for id in 0..5 {
            dict.decode(&literal_image(id, id as u32, 10, 1)).unwrap();
        }
        // 3 x 10 pixels > 25: only the two newest survive.
        assert_eq!(dict.len(), 2);
        assert!(dict.contains(3) && dict.contains(4));
        // Image larger than the window.
        assert!(dict.decode(&literal_image(5, 5, 26, 1)).is_err());
        dict.clear();
        assert!(dict.is_empty());
    }

    #[test]
    fn zlib_glz_wrapper() {
        let mut glz = header(ImageType::RGB32, true, 4, 1, 16, 0, 0);
        glz.extend_from_slice(&[0x00, 1, 2, 3, 0x60, 0x00, 0x00]);
        let z = compcol::vec::compress_to_vec::<compcol::zlib::Zlib>(&glz).unwrap();
        let mut payload = Vec::new();
        payload.extend_from_slice(&(glz.len() as u32).to_le_bytes());
        payload.extend_from_slice(&(z.len() as u32).to_le_bytes());
        payload.extend_from_slice(&z);
        let mut dict = GlzDictionary::new(1 << 20);
        let pix = dict.decode_zlib_glz(&payload).unwrap();
        assert_eq!(pix.data, [1, 2, 3, 255].repeat(4));
        // Wrong declared sizes.
        let mut bad = payload.clone();
        bad[0] ^= 1;
        assert!(dict.decode_zlib_glz(&bad).is_err());
        bad = payload.clone();
        bad[4] = bad[4].wrapping_add(1);
        assert!(dict.decode_zlib_glz(&bad).is_err());
        bad = payload.clone();
        bad[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(dict.decode_zlib_glz(&bad).is_err());
        for cut in 0..payload.len() {
            assert!(dict.decode_zlib_glz(&payload[..cut]).is_err());
        }
    }

    #[test]
    fn rejects_bad_input() {
        let mut dict = GlzDictionary::new(1 << 20);
        let mut good = header(ImageType::RGB32, true, 4, 1, 16, 0, 0);
        good.extend_from_slice(&[0x00, 1, 2, 3, 0x60, 0x00, 0x00]);
        for cut in 0..good.len() {
            assert!(dict.decode(&good[..cut]).is_err(), "cut {cut}");
        }
        let mut bad = good.clone();
        bad[0] = 0;
        assert!(dict.decode(&bad).is_err());
        // Unsupported types.
        for ty in [0u8, 10, 11, 15] {
            let mut bad = good.clone();
            bad[8] = ty;
            assert!(
                matches!(dict.decode(&bad), Err(Error::Unsupported(_))),
                "type {ty}"
            );
        }
        // Palette type without a palette.
        let mut d = header(ImageType::PLT8, true, 2, 1, 2, 0, 0);
        d.extend_from_slice(&[0x01, 0, 1]);
        assert!(dict.decode(&d).is_err());
        assert!(dict.decode_with_palette(&d, Some(&[])).is_err());
        assert!(dict.decode_with_palette(&d, Some(&[1, 2])).is_ok());
        // Bad palette stride.
        let mut d = header(ImageType::PLT8, true, 2, 1, 9, 0, 0);
        d.extend_from_slice(&[0x01, 0, 1]);
        assert!(dict.decode_with_palette(&d, Some(&[1, 2])).is_err());
        // Huge dimensions.
        let d = header(ImageType::RGB32, true, u32::MAX, u32::MAX, 0, 0, 0);
        assert!(dict.decode(&d).is_err());
        // In-image reference before the start.
        let mut d = header(ImageType::RGB32, true, 4, 1, 16, 0, 0);
        d.extend_from_slice(&[0x00, 1, 2, 3, 0x61, 0x00, 0x00]);
        assert!(dict.decode(&d).is_err());
        // Literal run past the end.
        let mut d = header(ImageType::RGB32, true, 1, 1, 4, 0, 0);
        d.extend_from_slice(&[0x01, 1, 2, 3, 4, 5, 6]);
        assert!(dict.decode(&d).is_err());
        // Cross reference past the end of the referenced image.
        dict.clear();
        dict.decode(&literal_image(0, 0, 3, 1)).unwrap();
        let mut d = header(ImageType::RGB32, true, 2, 1, 8, 1, 1);
        let t = Tok::Ref {
            image_dist: 1,
            ofs: 2,
            len: 2,
        };
        emit(Pass::Rgb24, &[t], &mut d);
        assert!(dict.decode(&d).is_err());
        // Cross reference between storage kinds (RGB -> palette).
        dict.decode(&literal_image(1, 0, 3, 1)).unwrap();
        let mut d = header(ImageType::PLT8, true, 3, 1, 3, 2, 1);
        let t = Tok::Ref {
            image_dist: 1,
            ofs: 0,
            len: 3,
        };
        emit(Pass::Plt, &[t], &mut d);
        assert!(dict.decode_with_palette(&d, Some(&[1])).is_err());
        // Empty image decodes to an empty pixmap.
        let d = header(ImageType::RGB32, true, 0, 5, 0, 3, 0);
        assert_eq!(dict.decode(&d).unwrap().data.len(), 0);
    }

    /// Fuzz regression: a 0 x 2^27 image passes the window check (0 pixels)
    /// and must not walk 2^27 empty rows.
    #[test]
    fn zero_width_tall_image_is_cheap() {
        let mut dict = GlzDictionary::new(16);
        let d = header(ImageType::RGB16, true, 0, 1 << 27, 0, 0, 0);
        let start = std::time::Instant::now();
        let p = dict.decode(&d).unwrap();
        assert_eq!((p.width, p.height, p.data.len()), (0, 1 << 27, 0));
        assert!(start.elapsed() < std::time::Duration::from_millis(200));
    }

    #[test]
    fn mutation_fuzz_never_panics() {
        // Build a valid 3-image RGBA sequence, then decode mutated copies.
        let mut rng = Rng(0xdead_beef);
        let mut streams = Vec::new();
        let mut hist: Vec<(u64, Vec<u32>, Vec<u32>)> = Vec::new();
        for id in 0..3u64 {
            let prev: Vec<(u64, &[u32])> = hist.iter().map(|(i, m, _)| (id - i, &m[..])).collect();
            let prev_a: Vec<(u64, &[u32])> =
                hist.iter().map(|(i, _, a)| (id - i, &a[..])).collect();
            let flat: Vec<u32> = hist
                .iter()
                .flat_map(|(_, m, _)| m.iter().copied())
                .collect();
            let main = synth(&mut rng, 60, &[1, 2, 3, 0x40_0000], &flat);
            let alpha = synth(&mut rng, 60, &[0, 255], &[]);
            let mut d = header(ImageType::RGBA, id % 2 == 0, 10, 6, 40, id, id as u32);
            emit(Pass::Rgb24, &tokenize(Pass::Rgb24, &main, &prev), &mut d);
            emit(Pass::Alpha, &tokenize(Pass::Alpha, &alpha, &prev_a), &mut d);
            streams.push(d);
            hist.push((id, main, alpha));
        }
        for _ in 0..4000 {
            let mut dict = GlzDictionary::new(1 << 16);
            for s in &streams {
                let mut m = s.clone();
                if rng.below(3) != 0 {
                    for _ in 0..1 + rng.below(4) {
                        let i = rng.below(m.len() as u64) as usize;
                        m[i] = rng.next() as u8;
                    }
                }
                if rng.below(8) == 0 {
                    m.truncate(rng.below(m.len() as u64) as usize);
                }
                let _ = dict.decode(&m);
            }
        }
        // The unmutated sequence decodes.
        let mut dict = GlzDictionary::new(1 << 16);
        for s in &streams {
            dict.decode(s).unwrap();
        }
    }

    #[test]
    fn dictionary_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<GlzDictionary>();
    }
}
