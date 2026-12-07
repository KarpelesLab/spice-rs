//! Uncompressed SPICE bitmaps (`SPICE_IMAGE_TYPE_BITMAP`) and palettes.
//!
//! A `SpiceBitmap` carries a [`BitmapFormat`], [`BitmapFlags`], width (`x`),
//! height (`y`), a row `stride` in bytes, an optional palette (inline or by
//! cache id) and the raw pixel rows. Rows are stored bottom-up unless
//! [`BitmapFlags::TOP_DOWN`] is set.
//!
//! Resolving the palette (inline pointer, `PAL_CACHE_ME`, `PAL_FROM_CACHE`) is
//! the image dispatch layer's job; [`decode`] just takes the resolved palette
//! entries. Conversion follows spice-common's `pixman_utils.c`:
//!
//! | format | source pixel | output (B, G, R, A) |
//! |---|---|---|
//! | `1BIT_BE` / `1BIT_LE` | palette index bit, MSB / LSB first | palette colour, `A = 0xff` |
//! | `4BIT_BE` / `4BIT_LE` | palette index nibble, high / low first | palette colour, `A = 0xff` |
//! | `8BIT` | palette index byte | palette colour, `A = 0xff` |
//! | `16BIT` | little-endian `x1r5g5b5` | each 5-bit channel expanded to 8 |
//! | `24BIT` | `B, G, R` | `A = 0xff` |
//! | `32BIT` | `B, G, R, X` | `A = 0xff` (the X byte is padding) |
//! | `RGBA` | `B, G, R, A` (premultiplied) | copied as is |
//! | `8BIT_A` | alpha byte (an `a8` mask) | `0, 0, 0, A` |
//!
//! spice-common only implements the big-endian sub-byte formats; the
//! little-endian variants use the same bit order as LZ's `PLT1_LE` / `PLT4_LE`.

use crate::wire::Reader;
use crate::{Error, Pixmap, Result};

/// `SpiceBitmapFmt`.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BitmapFormat(pub u8);

impl BitmapFormat {
    /// Invalid.
    pub const INVALID: BitmapFormat = BitmapFormat(0);
    /// 1 bpp palette indices, least significant bit first.
    pub const BIT1_LE: BitmapFormat = BitmapFormat(1);
    /// 1 bpp palette indices, most significant bit first.
    pub const BIT1_BE: BitmapFormat = BitmapFormat(2);
    /// 4 bpp palette indices, low nibble first.
    pub const BIT4_LE: BitmapFormat = BitmapFormat(3);
    /// 4 bpp palette indices, high nibble first.
    pub const BIT4_BE: BitmapFormat = BitmapFormat(4);
    /// 8 bpp palette indices.
    pub const BIT8: BitmapFormat = BitmapFormat(5);
    /// 16 bpp `x1r5g5b5`, little-endian.
    pub const BIT16: BitmapFormat = BitmapFormat(6);
    /// 24 bpp `B, G, R`.
    pub const BIT24: BitmapFormat = BitmapFormat(7);
    /// 32 bpp `B, G, R, X`.
    pub const BIT32: BitmapFormat = BitmapFormat(8);
    /// 32 bpp `B, G, R, A` (premultiplied alpha).
    pub const RGBA: BitmapFormat = BitmapFormat(9);
    /// 8 bpp alpha-only mask.
    pub const BIT8_A: BitmapFormat = BitmapFormat(10);

    /// Whether this format indexes a palette.
    pub fn uses_palette(self) -> bool {
        matches!(self.0, 1..=5)
    }

    /// Minimum bytes needed for one row of `width` pixels, or `None` for an
    /// unknown format or on overflow.
    pub fn row_bytes(self, width: u32) -> Option<usize> {
        let w = width as usize;
        Some(match self.0 {
            1 | 2 => w.div_ceil(8),
            3 | 4 => w.div_ceil(2),
            5 | 10 => w,
            6 => w.checked_mul(2)?,
            7 => w.checked_mul(3)?,
            8 | 9 => w.checked_mul(4)?,
            _ => return None,
        })
    }
}

/// `SpiceBitmapFlags`.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct BitmapFlags(pub u8);

impl BitmapFlags {
    /// Store the inline palette in the palette cache.
    pub const PAL_CACHE_ME: BitmapFlags = BitmapFlags(1 << 0);
    /// The palette is a cache id instead of an inline palette.
    pub const PAL_FROM_CACHE: BitmapFlags = BitmapFlags(1 << 1);
    /// Rows are stored top-down (otherwise bottom-up).
    pub const TOP_DOWN: BitmapFlags = BitmapFlags(1 << 2);

    /// Whether all bits of `other` are set.
    pub fn contains(self, other: BitmapFlags) -> bool {
        self.0 & other.0 == other.0
    }
}

/// A SPICE palette (`SpicePalette`).
///
/// This is the crate's single palette type; it is also re-exported as
/// [`wire::types::Palette`](crate::wire::types::Palette).
///
/// On the wire: `unique: u64`, `num_ents: u16`, then `num_ents` little-endian
/// `u32` entries. Each entry is an `x8r8g8b8` colour (`0xXXRRGGBB`); the top
/// byte is ignored and palette colours are always opaque. Use
/// [`palette_bgra`] to convert an entry to a pixel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Palette {
    /// Cache id of this palette.
    pub unique: u64,
    /// Entries as on the wire (`0xXXRRGGBB`).
    pub entries: Vec<u32>,
}

impl Palette {
    /// Parses a wire palette, returning it and the number of bytes consumed.
    pub fn parse(data: &[u8]) -> Result<(Palette, usize)> {
        let short = || Error::protocol("palette: truncated");
        let head = data.get(..10).ok_or_else(short)?;
        let unique = u64::from_le_bytes(head[..8].try_into().map_err(|_| short())?);
        let n = u16::from_le_bytes([head[8], head[9]]) as usize;
        let end = 10 + n * 4;
        let body = data.get(10..end).ok_or_else(short)?;
        let entries = body
            .as_chunks::<4>()
            .0
            .iter()
            .map(|e| u32::from_le_bytes(*e))
            .collect();
        Ok((Palette { unique, entries }, end))
    }

    /// Parses a wire palette from a message [`Reader`], advancing it past the
    /// palette. The entry count is checked against the remaining input before
    /// anything is allocated.
    pub fn read(r: &mut Reader<'_>) -> Result<Palette> {
        let unique = r.u64()?;
        let n = r.u16()?;
        let n = r.check_count(u64::from(n), 4)?;
        let mut entries = Vec::with_capacity(n);
        for _ in 0..n {
            entries.push(r.u32()?);
        }
        Ok(Palette { unique, entries })
    }
}

/// Converts a palette entry (`0xXXRRGGBB`) to an opaque BGRA pixel.
#[inline]
pub fn palette_bgra(entry: u32) -> [u8; 4] {
    let [b, g, r, _] = entry.to_le_bytes();
    [b, g, r, 0xff]
}

/// Looks up `idx`; indices past the end of the palette yield opaque black.
#[inline]
pub(crate) fn palette_lookup(palette: &[u32], idx: usize) -> [u8; 4] {
    palette_bgra(palette.get(idx).copied().unwrap_or(0))
}

/// Expands a 5-bit channel to 8 bits (`v << 3 | v >> 2`).
#[inline]
pub(crate) fn expand5(v: u16) -> u8 {
    let v = (v & 0x1f) as u8;
    (v << 3) | (v >> 2)
}

/// Converts an `x1r5g5b5` value to an opaque BGRA pixel.
#[inline]
pub(crate) fn rgb555_bgra(v: u16) -> [u8; 4] {
    [expand5(v), expand5(v >> 5), expand5(v >> 10), 0xff]
}

/// Decodes an uncompressed bitmap into a top-down BGRA [`Pixmap`].
///
/// `stride` is the source row pitch in bytes; `top_down` reflects
/// [`BitmapFlags::TOP_DOWN`]. `palette` must be supplied for the palettized
/// formats (see [`BitmapFormat::uses_palette`]); indices past its end decode
/// as opaque black. `data` must hold at least `stride * (height - 1)` bytes
/// plus one full row; extra bytes are ignored.
pub fn decode(
    format: BitmapFormat,
    width: u32,
    height: u32,
    stride: u32,
    top_down: bool,
    data: &[u8],
    palette: Option<&[u32]>,
) -> Result<Pixmap> {
    let row_bytes = format
        .row_bytes(width)
        .ok_or_else(|| Error::unsupported(format!("bitmap: format {}", format.0)))?;
    let pal = if format.uses_palette() {
        palette.ok_or_else(|| Error::codec("bitmap: palette missing"))?
    } else {
        &[]
    };
    let stride = stride as usize;
    if stride < row_bytes {
        return Err(Error::codec("bitmap: stride smaller than a row"));
    }
    let mut out = Pixmap::new(width, height).ok_or_else(|| Error::codec("bitmap: too large"))?;
    if width == 0 || height == 0 {
        return Ok(out);
    }
    let needed = (height as usize - 1)
        .checked_mul(stride)
        .and_then(|n| n.checked_add(row_bytes))
        .ok_or_else(|| Error::codec("bitmap: too large"))?;
    if data.len() < needed {
        return Err(Error::codec("bitmap: data truncated"));
    }

    for y in 0..height {
        let sy = if top_down { y } else { height - 1 - y } as usize;
        let src = &data[sy * stride..sy * stride + row_bytes];
        let dst = out.row_mut(y).as_chunks_mut::<4>().0;
        match format {
            BitmapFormat::BIT1_LE | BitmapFormat::BIT1_BE => {
                let be = format == BitmapFormat::BIT1_BE;
                let colors = [palette_lookup(pal, 0), palette_lookup(pal, 1)];
                for (x, px) in dst.iter_mut().enumerate() {
                    let byte = src[x / 8];
                    let bit = if be { 7 - (x % 8) } else { x % 8 };
                    *px = colors[usize::from((byte >> bit) & 1)];
                }
            }
            BitmapFormat::BIT4_LE | BitmapFormat::BIT4_BE => {
                let be = format == BitmapFormat::BIT4_BE;
                for (x, px) in dst.iter_mut().enumerate() {
                    let byte = src[x / 2];
                    let hi_first = (x % 2 == 0) == be;
                    let idx = if hi_first { byte >> 4 } else { byte & 0x0f };
                    *px = palette_lookup(pal, idx.into());
                }
            }
            BitmapFormat::BIT8 => {
                for (px, &i) in dst.iter_mut().zip(src) {
                    *px = palette_lookup(pal, i.into());
                }
            }
            BitmapFormat::BIT16 => {
                for (px, s) in dst.iter_mut().zip(src.as_chunks::<2>().0) {
                    *px = rgb555_bgra(u16::from_le_bytes(*s));
                }
            }
            BitmapFormat::BIT24 => {
                for (px, s) in dst.iter_mut().zip(src.as_chunks::<3>().0) {
                    *px = [s[0], s[1], s[2], 0xff];
                }
            }
            BitmapFormat::BIT32 => {
                for (px, s) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                    *px = [s[0], s[1], s[2], 0xff];
                }
            }
            BitmapFormat::RGBA => {
                for (px, s) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                    *px = *s;
                }
            }
            _ => {
                // BIT8_A (row_bytes() rejected every other format).
                for (px, &a) in dst.iter_mut().zip(src) {
                    *px = [0, 0, 0, a];
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAL: [u32; 4] = [0x0000_0000, 0x00ff_0000, 0x0000_ff00, 0xff00_00ff];
    const BLACK: [u8; 4] = [0, 0, 0, 0xff];
    const RED: [u8; 4] = [0, 0, 0xff, 0xff];
    const GREEN: [u8; 4] = [0, 0xff, 0, 0xff];
    const BLUE: [u8; 4] = [0xff, 0, 0, 0xff];

    fn px(p: &Pixmap) -> Vec<[u8; 4]> {
        p.data.as_chunks::<4>().0.to_vec()
    }

    #[test]
    fn palette_parse() {
        let mut d = 7u64.to_le_bytes().to_vec();
        d.extend_from_slice(&2u16.to_le_bytes());
        d.extend_from_slice(&0x00112233u32.to_le_bytes());
        d.extend_from_slice(&0xff445566u32.to_le_bytes());
        d.push(0xaa);
        let (p, n) = Palette::parse(&d).unwrap();
        assert_eq!(n, 18);
        assert_eq!(p.unique, 7);
        assert_eq!(p.entries, [0x00112233, 0xff445566]);
        assert_eq!(palette_bgra(p.entries[1]), [0x66, 0x55, 0x44, 0xff]);
        let mut r = Reader::new(&d);
        assert_eq!(Palette::read(&mut r).unwrap(), p);
        assert_eq!(r.position(), 18);
        for len in 0..18 {
            assert!(Palette::read(&mut Reader::new(&d[..len])).is_err());
            assert!(Palette::parse(&d[..len]).is_err());
        }
    }

    #[test]
    fn one_bit() {
        // 10 pixels wide, stride 2, top-down, one row.
        let d = [0b1010_0000, 0b0100_0000];
        let be = decode(BitmapFormat::BIT1_BE, 10, 1, 2, true, &d, Some(&PAL)).unwrap();
        let mut want = vec![BLACK; 10];
        want[0] = RED;
        want[2] = RED;
        want[9] = RED;
        assert_eq!(px(&be), want);
        let le = decode(BitmapFormat::BIT1_LE, 10, 1, 2, true, &d, Some(&PAL)).unwrap();
        let mut want = vec![BLACK; 10];
        want[5] = RED;
        want[7] = RED;
        assert_eq!(px(&le), want);
    }

    #[test]
    fn four_bit_and_eight_bit() {
        let d = [0x12, 0x30];
        let be = decode(BitmapFormat::BIT4_BE, 3, 1, 2, true, &d, Some(&PAL)).unwrap();
        assert_eq!(px(&be), [RED, GREEN, BLUE]);
        let le = decode(BitmapFormat::BIT4_LE, 3, 1, 2, true, &d, Some(&PAL)).unwrap();
        assert_eq!(px(&le), [GREEN, RED, BLACK]);
        // Index 200 is past the palette: opaque black.
        let p8 = decode(BitmapFormat::BIT8, 3, 1, 3, true, &[3, 200, 1], Some(&PAL)).unwrap();
        assert_eq!(px(&p8), [BLUE, BLACK, RED]);
        assert!(decode(BitmapFormat::BIT8, 1, 1, 1, true, &[0], None).is_err());
    }

    #[test]
    fn direct_formats() {
        let p = decode(
            BitmapFormat::BIT16,
            2,
            1,
            4,
            true,
            &[0x00, 0x7c, 0x1f, 0x00],
            None,
        )
        .unwrap();
        assert_eq!(px(&p), [RED, BLUE]);
        let p = decode(BitmapFormat::BIT24, 1, 1, 3, true, &[1, 2, 3], None).unwrap();
        assert_eq!(px(&p), [[1, 2, 3, 0xff]]);
        let p = decode(BitmapFormat::BIT32, 1, 1, 4, true, &[1, 2, 3, 0], None).unwrap();
        assert_eq!(px(&p), [[1, 2, 3, 0xff]]);
        let p = decode(BitmapFormat::RGBA, 1, 1, 4, true, &[1, 2, 3, 4], None).unwrap();
        assert_eq!(px(&p), [[1, 2, 3, 4]]);
        let p = decode(BitmapFormat::BIT8_A, 2, 1, 2, true, &[9, 0x80], None).unwrap();
        assert_eq!(px(&p), [[0, 0, 0, 9], [0, 0, 0, 0x80]]);
    }

    #[test]
    fn bottom_up_and_stride() {
        // Two rows of one 24-bit pixel, stride 4 (one padding byte), last row
        // without padding.
        let d = [1, 1, 1, 0, 2, 2, 2];
        let p = decode(BitmapFormat::BIT24, 1, 2, 4, false, &d, None).unwrap();
        assert_eq!(px(&p), [[2, 2, 2, 0xff], [1, 1, 1, 0xff]]);
        let p = decode(BitmapFormat::BIT24, 1, 2, 4, true, &d, None).unwrap();
        assert_eq!(px(&p), [[1, 1, 1, 0xff], [2, 2, 2, 0xff]]);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(decode(BitmapFormat::INVALID, 1, 1, 4, true, &[0; 4], None).is_err());
        assert!(decode(BitmapFormat(11), 1, 1, 4, true, &[0; 4], None).is_err());
        assert!(decode(BitmapFormat::BIT32, 2, 1, 4, true, &[0; 8], None).is_err());
        assert!(decode(BitmapFormat::BIT32, 1, 2, 4, true, &[0; 7], None).is_err());
        assert!(
            decode(
                BitmapFormat::BIT32,
                u32::MAX,
                u32::MAX,
                u32::MAX,
                true,
                &[],
                None
            )
            .is_err()
        );
        assert!(
            decode(
                BitmapFormat::BIT8,
                1 << 20,
                1 << 20,
                1 << 20,
                true,
                &[0; 8],
                Some(&PAL)
            )
            .is_err()
        );
        let empty = decode(BitmapFormat::BIT32, 0, 5, 0, true, &[], None).unwrap();
        assert_eq!(empty.data.len(), 0);
    }

    #[test]
    fn fuzz_never_panics() {
        let mut seed = 0xdead_beef_cafe_f00du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let buf: Vec<u8> = (0..4096).map(|_| rnd() as u8).collect();
        for _ in 0..5000 {
            let fmt = BitmapFormat((rnd() % 12) as u8);
            let w = (rnd() % 70) as u32;
            let h = (rnd() % 70) as u32;
            let stride = (rnd() % 300) as u32;
            let len = rnd() as usize % buf.len();
            let pal_len = rnd() as usize % 5;
            let pal = if rnd() % 4 == 0 {
                None
            } else {
                Some(&PAL[..pal_len])
            };
            let _ = decode(fmt, w, h, stride, rnd() % 2 == 0, &buf[..len], pal);
        }
    }
}
