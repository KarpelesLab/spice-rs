//! SPICE LZ image decoder (`SPICE_IMAGE_TYPE_LZ_RGB` / `LZ_PLT`, and the
//! alpha plane of `JPEG_ALPHA`).
//!
//! Port of spice-common's `lz.c` / `lz_decompress_tmpl.c`. A stream starts
//! with a 28-byte big-endian header — magic `"  ZL"` (`0x20205a4c`), version
//! `0x00010001`, [`ImageType`], width, height, stride and a `top_down` flag —
//! followed by LZ77 data (a FastLZ level-2 derivative).
//!
//! Every image type is supported. Output is a top-down BGRA [`Pixmap`]:
//!
//! * `PLT1_LE/BE`, `PLT4_LE/BE`, `PLT8`: palette indices (caller supplies the
//!   resolved palette) expanded to opaque colours;
//! * `RGB16` (`x1r5g5b5`, 5-bit channels expanded), `RGB24`, `RGB32`: opaque;
//! * `RGBA`: an `RGB32` pass followed by an alpha pass;
//! * `XXXA` / `A8`: alpha only, colour left black (`0, 0, 0, A`).
//!
//! [`apply_alpha`] decodes an `XXXA` stream into the alpha channel of an
//! existing pixmap (used by `JPEG_ALPHA`).
//!
//! # The decompression loop
//!
//! `decompress` (crate-private) is the format-independent core, written so the GLZ decoder
//! can mirror it. The output is a sequence of *units* (`[u8; N]`: a 3-byte BGR
//! pixel for RGB24/RGB32, a 2-byte big-endian `x555` pixel for RGB16, a byte
//! for palette data and alpha). Each step reads a control byte `ctrl`:
//!
//! * `ctrl < 32`: a literal run of `ctrl + 1` units follows;
//! * otherwise a back-reference: `len = (ctrl >> 5) - 1` (if that is 6, add
//!   following bytes while they are 255, plus the first one that is not),
//!   `ofs = (ctrl & 31) << 8 | next byte`; if that byte was 255 and the high
//!   bits were all ones, a 16-bit big-endian far offset plus 8191 follows.
//!   Then `len += bias` (1 for 3-byte pixels, 2 for RGB16, 3 for bytes),
//!   `ofs += 1` and `len` units are copied from `ofs` units back (copies may
//!   overlap, giving runs).
//!
//! The loop stops as soon as the output is full.

use super::bitmap::{palette_bgra, palette_lookup, rgb555_bgra};
use crate::{Error, Pixmap, Result};

/// `"  ZL"` read big-endian.
const MAGIC: u32 = 0x2020_5a4c;
/// Version 1.1.
const VERSION: u32 = 0x0001_0001;
/// Size of the stream header in bytes.
pub const HEADER_LEN: usize = 28;
/// Largest near offset; far offsets are encoded relative to it.
const MAX_DISTANCE: usize = 8191;
/// C's `SPICE_MAX_IMAGE_SIZE` bound on `stride * height`.
const MAX_IMAGE_SIZE: u64 = 512 * 1024 * 1024 - 1;

/// LZ image type (`LzImageType`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageType(pub u32);

impl ImageType {
    /// Invalid.
    pub const INVALID: ImageType = ImageType(0);
    /// 1 bpp palette, least significant bit first.
    pub const PLT1_LE: ImageType = ImageType(1);
    /// 1 bpp palette, most significant bit first.
    pub const PLT1_BE: ImageType = ImageType(2);
    /// 4 bpp palette, low nibble first.
    pub const PLT4_LE: ImageType = ImageType(3);
    /// 4 bpp palette, high nibble first.
    pub const PLT4_BE: ImageType = ImageType(4);
    /// 8 bpp palette.
    pub const PLT8: ImageType = ImageType(5);
    /// 16 bpp `x1r5g5b5`.
    pub const RGB16: ImageType = ImageType(6);
    /// 24 bpp.
    pub const RGB24: ImageType = ImageType(7);
    /// 32 bpp, alpha ignored.
    pub const RGB32: ImageType = ImageType(8);
    /// 32 bpp with alpha.
    pub const RGBA: ImageType = ImageType(9);
    /// Alpha plane only (of a 32 bpp image).
    pub const XXXA: ImageType = ImageType(10);
    /// 8-bit alpha mask.
    pub const A8: ImageType = ImageType(11);

    /// Whether this type holds palette indices.
    pub fn is_palette(self) -> bool {
        matches!(self.0, 1..=5)
    }

    /// Pixels per byte of palette data (8, 2 or 1), or `None` for non-palette
    /// types.
    fn pixels_per_byte(self) -> Option<u32> {
        match self.0 {
            1 | 2 => Some(8),
            3 | 4 => Some(2),
            5 => Some(1),
            _ => None,
        }
    }

    /// Bytes per pixel of the encoder's source image (`RGB_BYTES_PER_PIXEL`).
    fn bytes_per_pixel(self) -> u32 {
        match self.0 {
            6 => 2,
            7 => 3,
            8..=10 => 4,
            _ => 1,
        }
    }
}

/// Parsed LZ stream header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// Image type.
    pub image_type: ImageType,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Source stride in bytes (for palette types: bytes of packed indices
    /// per row).
    pub stride: u32,
    /// Rows are stored top-down; when false the first decoded row is the
    /// bottom one.
    pub top_down: bool,
}

impl Header {
    /// Number of units the decompressor produces: packed bytes for palette
    /// types, pixels otherwise.
    fn units(&self) -> usize {
        if self.image_type.is_palette() {
            self.stride as usize * self.height as usize
        } else {
            self.width as usize * self.height as usize
        }
    }
}

fn err(msg: &str) -> Error {
    Error::codec(format!("lz: {msg}"))
}

/// Byte cursor over the compressed stream.
#[derive(Debug)]
pub(crate) struct Input<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Input<'a> {
    /// Wraps `data`.
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Input { data, pos: 0 }
    }

    /// Reads one byte.
    #[inline]
    pub(crate) fn byte(&mut self) -> Result<u8> {
        let b = *self
            .data
            .get(self.pos)
            .ok_or_else(|| err("truncated stream"))?;
        self.pos += 1;
        Ok(b)
    }

    /// Reads a big-endian `u32`.
    pub(crate) fn be32(&mut self) -> Result<u32> {
        let mut v = 0u32;
        for _ in 0..4 {
            v = (v << 8) | u32::from(self.byte()?);
        }
        Ok(v)
    }

    /// Bytes not yet consumed.
    pub(crate) fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }
}

/// Parses and validates the 28-byte header (as `lz_decode_begin` /
/// `lz_set_sizes` do).
pub fn header(data: &[u8]) -> Result<Header> {
    read_header(&mut Input::new(data))
}

fn read_header(inp: &mut Input<'_>) -> Result<Header> {
    if inp.be32()? != MAGIC {
        return Err(err("bad magic"));
    }
    if inp.be32()? != VERSION {
        return Err(err("unsupported version"));
    }
    let image_type = ImageType(inp.be32()?);
    if image_type.0 == 0 || image_type.0 > ImageType::A8.0 {
        return Err(Error::unsupported(format!(
            "lz: image type {}",
            image_type.0
        )));
    }
    let width = inp.be32()?;
    let height = inp.be32()?;
    let stride = inp.be32()?;
    let top_down = inp.be32()? != 0;
    if width > i32::MAX as u32 || height > i32::MAX as u32 || stride > i32::MAX as u32 {
        return Err(err("invalid size"));
    }
    if let Some(ppb) = image_type.pixels_per_byte() {
        // The packed row must cover the width (C accepts shorter strides but
        // then renders garbage) and may have at most one byte of padding.
        if u64::from(stride) * u64::from(ppb) < u64::from(width) {
            return Err(err("stride too small for width"));
        }
        if stride > width / ppb && (width % ppb == 0 || stride - width / ppb > 1) {
            return Err(err("stride overflows (plt)"));
        }
    } else if u64::from(stride) != u64::from(width) * u64::from(image_type.bytes_per_pixel()) {
        return Err(err("stride != width * bytes per pixel"));
    }
    if u64::from(stride) * u64::from(height) > MAX_IMAGE_SIZE {
        return Err(err("image too large"));
    }
    Ok(Header {
        image_type,
        width,
        height,
        stride,
        top_down,
    })
}

/// The LZ decompression loop shared by all image types (see the module
/// documentation for the format).
///
/// Fills `out` completely with `N`-byte units read from `inp`; `len_bias` is
/// added to every match length (1 for 3-byte pixels, 2 for 2-byte pixels, 3
/// for single bytes). Back-references must stay inside the already decoded
/// part of `out` and matches/literals must not overflow it, otherwise an
/// error is returned.
pub(crate) fn decompress<const N: usize>(
    inp: &mut Input<'_>,
    out: &mut [[u8; N]],
    len_bias: usize,
) -> Result<()> {
    let limit = out.len();
    let mut op = 0usize;
    while op < limit {
        let ctrl = usize::from(inp.byte()?);
        if ctrl >= 32 {
            let mut len = (ctrl >> 5) - 1;
            let mut ofs = (ctrl & 31) << 8;
            if len == 6 {
                loop {
                    let code = usize::from(inp.byte()?);
                    len += code;
                    if code != 255 {
                        break;
                    }
                    if len > limit {
                        return Err(err("match too long"));
                    }
                }
            }
            let code = usize::from(inp.byte()?);
            ofs += code;
            if code == 255 && ofs - code == 31 << 8 {
                ofs = usize::from(inp.byte()?) << 8;
                ofs += usize::from(inp.byte()?);
                ofs += MAX_DISTANCE;
            }
            len += len_bias;
            ofs += 1;
            if ofs > op {
                return Err(err("reference before start of image"));
            }
            if len > limit - op {
                return Err(err("match past end of image"));
            }
            let from = op - ofs;
            if ofs >= len {
                out.copy_within(from..from + len, op);
            } else {
                // Overlapping copy: replicate forward unit by unit.
                for k in 0..len {
                    out[op + k] = out[from + k];
                }
            }
            op += len;
        } else {
            let count = ctrl + 1;
            if count > limit - op {
                return Err(err("literal past end of image"));
            }
            for unit in &mut out[op..op + count] {
                for b in unit.iter_mut() {
                    *b = inp.byte()?;
                }
            }
            op += count;
        }
    }
    Ok(())
}

/// Rejects headers whose decoded size cannot possibly be produced by the
/// remaining input (each input byte yields at most ~255 units), so a tiny
/// stream cannot force a huge allocation.
fn check_plausible(units: usize, inp: &Input<'_>) -> Result<()> {
    if units as u64 > (inp.remaining() as u64).saturating_mul(256) + 16 {
        return Err(err("truncated stream"));
    }
    Ok(())
}

/// Output row index for decoded row `y`.
#[inline]
fn out_row(hdr: &Header, y: u32) -> u32 {
    if hdr.top_down { y } else { hdr.height - 1 - y }
}

/// Decodes an LZ stream into a top-down BGRA [`Pixmap`].
///
/// `palette` (resolved `SpicePalette` entries, `0xXXRRGGBB`) is required for
/// the palette types and ignored otherwise. Out-of-range indices decode as
/// opaque black, except for `PLT4_*` which wraps them modulo the palette size
/// like the C decoder. Trailing bytes after the image data are ignored.
pub fn decode(data: &[u8], palette: Option<&[u32]>) -> Result<Pixmap> {
    let mut inp = Input::new(data);
    let hdr = read_header(&mut inp)?;
    let units = hdr.units();
    check_plausible(units, &inp)?;
    let mut out = Pixmap::new(hdr.width, hdr.height).ok_or_else(|| err("image too large"))?;
    let w = hdr.width as usize;
    let t = hdr.image_type;

    if t.is_palette() {
        let pal = palette.ok_or_else(|| err("palette missing"))?;
        if pal.is_empty() {
            return Err(err("empty palette"));
        }
        if hdr.width == 0 {
            // Zero-area image: don't walk (up to 2^28) empty rows.
            return Ok(out);
        }
        let mut idx = vec![[0u8; 1]; units];
        decompress(&mut inp, &mut idx, 3)?;
        let stride = hdr.stride as usize;
        for y in 0..hdr.height {
            let src = &idx[y as usize * stride..(y as usize + 1) * stride];
            let dst = out.row_mut(out_row(&hdr, y)).as_chunks_mut::<4>().0;
            for (x, px) in dst.iter_mut().enumerate() {
                *px = match t {
                    ImageType::PLT1_LE => {
                        palette_lookup(pal, usize::from((src[x / 8][0] >> (x % 8)) & 1))
                    }
                    ImageType::PLT1_BE => {
                        palette_lookup(pal, usize::from((src[x / 8][0] >> (7 - x % 8)) & 1))
                    }
                    ImageType::PLT4_LE | ImageType::PLT4_BE => {
                        let b = src[x / 2][0];
                        let hi_first = t == ImageType::PLT4_BE;
                        let n = if (x % 2 == 0) == hi_first {
                            b >> 4
                        } else {
                            b & 0x0f
                        };
                        palette_bgra(pal[usize::from(n) % pal.len()])
                    }
                    _ => palette_lookup(pal, usize::from(src[x][0])),
                };
            }
        }
        return Ok(out);
    }

    match t {
        ImageType::RGB16 => {
            let mut px = vec![[0u8; 2]; units];
            decompress(&mut inp, &mut px, 2)?;
            for (y, row) in px
                .chunks_exact(w.max(1))
                .enumerate()
                .take(hdr.height as usize)
            {
                let dst = out.row_mut(out_row(&hdr, y as u32)).as_chunks_mut::<4>().0;
                for (d, s) in dst.iter_mut().zip(row) {
                    *d = rgb555_bgra(u16::from_be_bytes(*s));
                }
            }
        }
        ImageType::RGB24 | ImageType::RGB32 | ImageType::RGBA => {
            let mut px = vec![[0u8; 3]; units];
            decompress(&mut inp, &mut px, 1)?;
            for (y, row) in px
                .chunks_exact(w.max(1))
                .enumerate()
                .take(hdr.height as usize)
            {
                let dst = out.row_mut(out_row(&hdr, y as u32)).as_chunks_mut::<4>().0;
                for (d, s) in dst.iter_mut().zip(row) {
                    *d = [s[0], s[1], s[2], 0xff];
                }
            }
            if t == ImageType::RGBA {
                decode_alpha_plane(&mut inp, &hdr, &mut out)?;
            }
        }
        _ => {
            // XXXA and A8: alpha only, black colour.
            for px in out.data.as_chunks_mut::<4>().0 {
                *px = [0; 4];
            }
            decode_alpha_plane(&mut inp, &hdr, &mut out)?;
        }
    }
    Ok(out)
}

/// Decodes `width * height` alpha bytes into the A channel of `out`.
fn decode_alpha_plane(inp: &mut Input<'_>, hdr: &Header, out: &mut Pixmap) -> Result<()> {
    let w = hdr.width as usize;
    let mut alpha = vec![[0u8; 1]; w * hdr.height as usize];
    decompress(inp, &mut alpha, 3)?;
    for (y, row) in alpha
        .chunks_exact(w.max(1))
        .enumerate()
        .take(hdr.height as usize)
    {
        let dst = out.row_mut(out_row(hdr, y as u32)).as_chunks_mut::<4>().0;
        for (d, a) in dst.iter_mut().zip(row) {
            d[3] = a[0];
        }
    }
    Ok(())
}

/// Decodes an `XXXA` stream (the alpha plane of `JPEG_ALPHA`) into the alpha
/// channel of `dst`, leaving colour untouched.
///
/// The stream's dimensions must match `dst`. Its `top_down` flag (see
/// [`header`]) is honoured; the caller should check it against the
/// `JPEG_ALPHA` `TOP_DOWN` flag, as spice-gtk does.
pub fn apply_alpha(data: &[u8], dst: &mut Pixmap) -> Result<()> {
    let mut inp = Input::new(data);
    let hdr = read_header(&mut inp)?;
    if hdr.image_type != ImageType::XXXA {
        return Err(err("alpha plane is not XXXA"));
    }
    if hdr.width != dst.width || hdr.height != dst.height {
        return Err(err("alpha plane size mismatch"));
    }
    check_plausible(hdr.units(), &inp)?;
    decode_alpha_plane(&mut inp, &hdr, dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/testdata/lz/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    /// The palette used by the fixture generator (spice-common's `lz_encode`
    /// and `lz_decode` driven by a small C harness).
    fn fixture_palette() -> Vec<u32> {
        let mut p: Vec<u32> = (0..256u32)
            .map(|i| (i.wrapping_mul(0x0010_2030).wrapping_add(0x0005_0709)) & 0x00ff_ffff)
            .collect();
        p[0] = 0;
        p[1] = 0x00ff_ffff;
        p
    }

    const FIXTURES: [(&str, ImageType, bool); 14] = [
        ("plt1_le", ImageType::PLT1_LE, true),
        ("plt1_be", ImageType::PLT1_BE, true),
        ("plt4_le", ImageType::PLT4_LE, true),
        ("plt4_be", ImageType::PLT4_BE, true),
        ("plt8", ImageType::PLT8, true),
        ("plt8_bottom_up", ImageType::PLT8, false),
        ("rgb16", ImageType::RGB16, true),
        ("rgb24", ImageType::RGB24, true),
        ("rgb32", ImageType::RGB32, true),
        ("rgb32_bottom_up", ImageType::RGB32, false),
        ("rgba", ImageType::RGBA, true),
        ("xxxa", ImageType::XXXA, false),
        ("a8", ImageType::A8, true),
        ("rgb32_large", ImageType::RGB32, true),
    ];

    #[test]
    fn fixtures_match_c_reference() {
        let pal = fixture_palette();
        for (name, ty, top_down) in FIXTURES {
            let data = load(&format!("{name}.lz"));
            let h = header(&data).unwrap();
            assert_eq!(h.image_type, ty, "{name}");
            assert_eq!(h.top_down, top_down, "{name}");
            let img = decode(&data, Some(&pal)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((img.width, img.height), (h.width, h.height), "{name}");
            assert!(
                img.data == load(&format!("{name}.bgra")),
                "{name}: pixels differ"
            );
        }
    }

    #[test]
    fn large_fixture_uses_far_references() {
        // Rows repeat every 60 rows of noise, i.e. 9000 pixels back, beyond
        // the 13-bit near distance.
        let data = load("rgb32_large.lz");
        assert!(data.len() < 150 * 70 * 3);
        let img = decode(&data, None).unwrap();
        assert_eq!(img.row(5), img.row(65));
    }

    #[test]
    fn apply_alpha_onto_pixmap() {
        let data = load("xxxa.lz");
        let h = header(&data).unwrap();
        let mut p = Pixmap::new(h.width, h.height).unwrap();
        for px in p.data.as_chunks_mut::<4>().0 {
            *px = [1, 2, 3, 0];
        }
        apply_alpha(&data, &mut p).unwrap();
        let want = load("xxxa.bgra");
        for (got, w) in p
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .zip(want.as_chunks::<4>().0)
        {
            assert_eq!(got[..3], [1, 2, 3]);
            assert_eq!(got[3], w[3]);
        }
        // Wrong size or type is rejected.
        let mut small = Pixmap::new(1, 1).unwrap();
        assert!(apply_alpha(&data, &mut small).is_err());
        assert!(apply_alpha(&load("a8.lz"), &mut p).is_err());
    }

    #[test]
    fn palette_required() {
        assert!(decode(&load("plt8.lz"), None).is_err());
        assert!(decode(&load("plt8.lz"), Some(&[])).is_err());
        // A short palette decodes (out-of-range indices are black).
        assert!(decode(&load("plt8.lz"), Some(&[0x00ff_0000])).is_ok());
        assert!(decode(&load("plt4_be.lz"), Some(&[0x00ff_0000])).is_ok());
    }

    fn hdr(ty: u32, w: u32, h: u32, stride: u32) -> Vec<u8> {
        let mut d = Vec::new();
        for v in [MAGIC, VERSION, ty, w, h, stride, 1] {
            d.extend_from_slice(&v.to_be_bytes());
        }
        d
    }

    /// Fuzz regression: a 39-byte PLT8 stream declaring 0 x 0x27000000 made
    /// the palette path walk every (empty) row.
    #[test]
    fn zero_width_tall_palette_image_is_cheap() {
        let start = std::time::Instant::now();
        let p = decode(&hdr(5, 0, 1 << 27, 0), Some(&[0])).unwrap();
        assert_eq!((p.width, p.height, p.data.len()), (0, 1 << 27, 0));
        assert!(start.elapsed() < std::time::Duration::from_millis(200));
    }

    #[test]
    fn header_validation() {
        assert!(header(&hdr(8, 2, 2, 8)).is_ok());
        assert!(header(&hdr(8, 2, 2, 7)).is_err());
        assert!(header(&hdr(0, 2, 2, 8)).is_err());
        assert!(header(&hdr(12, 2, 2, 8)).is_err());
        assert!(header(&hdr(1, 9, 1, 2)).is_ok());
        assert!(header(&hdr(1, 9, 1, 1)).is_err());
        assert!(header(&hdr(1, 9, 1, 3)).is_err());
        assert!(header(&hdr(1, 8, 1, 2)).is_err());
        assert!(header(&hdr(8, 1 << 30, 1, 1 << 31)).is_err());
        assert!(header(&hdr(8, 1 << 20, 1 << 20, 1 << 22)).is_err());
        let mut d = hdr(8, 2, 2, 8);
        d[0] = 0;
        assert!(header(&d).is_err());
        for len in 0..HEADER_LEN {
            assert!(header(&hdr(8, 2, 2, 8)[..len]).is_err());
        }
    }

    #[test]
    fn hand_built_streams() {
        // 4x1 RGB32: literal of 1 pixel, then a run of 3 (ref ofs 1, len 3).
        let mut d = hdr(8, 4, 1, 16);
        d.extend_from_slice(&[0, 10, 20, 30]);
        // len field = 3 - bias(1) + 1 = 3 -> ctrl = 3 << 5 | ofs_hi(0); ofs byte 0.
        d.extend_from_slice(&[3 << 5, 0]);
        let p = decode(&d, None).unwrap();
        assert_eq!(p.data, [10, 20, 30, 0xff].repeat(4));

        // Reference before the start of the image.
        let mut d = hdr(8, 4, 1, 16);
        d.extend_from_slice(&[3 << 5, 0]);
        assert!(decode(&d, None).is_err());

        // Literal overflowing the image.
        let mut d = hdr(8, 1, 1, 4);
        d.push(1);
        d.extend_from_slice(&[0; 6]);
        assert!(decode(&d, None).is_err());

        // Match overflowing the image.
        let mut d = hdr(8, 2, 1, 8);
        d.extend_from_slice(&[0, 1, 2, 3, 5 << 5, 0]);
        assert!(decode(&d, None).is_err());

        // RGB16 big-endian pixel 0x7c00 is pure red.
        let mut d = hdr(6, 1, 1, 2);
        d.extend_from_slice(&[0, 0x7c, 0x00]);
        assert_eq!(decode(&d, None).unwrap().data, [0, 0, 0xff, 0xff]);

        // Zero-sized image.
        assert_eq!(decode(&hdr(8, 0, 0, 0), None).unwrap().data.len(), 0);
    }

    #[test]
    fn allocation_bomb_rejected() {
        let d = hdr(8, 16384, 16384, 65536);
        assert!(decode(&d, None).is_err());
    }

    #[test]
    fn truncated_fixtures_error() {
        let pal = fixture_palette();
        for (name, _, _) in FIXTURES {
            let data = load(&format!("{name}.lz"));
            for len in (0..data.len()).step_by(1.max(data.len() / 200)) {
                assert!(
                    decode(&data[..len], Some(&pal)).is_err(),
                    "{name} len {len}"
                );
            }
        }
    }

    #[test]
    fn fuzz_mutations_never_panic() {
        let mut seed = 0x0123_4567_89ab_cdefu64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let pal = fixture_palette();
        let files: Vec<Vec<u8>> = FIXTURES
            .iter()
            .filter(|f| f.0 != "rgb32_large")
            .map(|f| load(&format!("{}.lz", f.0)))
            .collect();
        for iter in 0..5000 {
            let mut d = files[iter % files.len()].clone();
            for _ in 0..1 + rnd() % 6 {
                let pos = rnd() as usize % d.len();
                d[pos] ^= 1 << (rnd() % 8);
            }
            if rnd() % 4 == 0 {
                let cut = rnd() as usize % d.len();
                d.truncate(cut);
            }
            let p = if rnd() % 8 == 0 {
                None
            } else {
                Some(&pal[..1 + rnd() as usize % 256])
            };
            let _ = decode(&d, p);
            if let Ok(h) = header(&d)
                && let Some(mut px) = Pixmap::new(h.width.min(64), h.height.min(64))
            {
                let _ = apply_alpha(&d, &mut px);
            }
        }
    }
}
