//! Row-level pixel kernels: binary and ternary raster ops, pixman-exact 8-bit
//! arithmetic, format normalisation. Rows are BGRA byte slices; a pixel as
//! `u32` is little-endian, i.e. `0xAARRGGBB`.

use super::types::{Rop, SurfaceFormat};

/// Reads pixel `i` of a BGRA row.
#[inline(always)]
pub(crate) fn get(row: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([row[i * 4], row[i * 4 + 1], row[i * 4 + 2], row[i * 4 + 3]])
}

/// Applies `f(src, dst)` with a const-dispatched rop over `dst`, taking the
/// source from `src_at(i)`.
macro_rules! rop_dispatch {
    ($rop:expr, $kernel:ident ( $($arg:expr),* )) => {
        match $rop.0 & 0xf {
            0x0 => $kernel::<0x0>($($arg),*),
            0x1 => $kernel::<0x1>($($arg),*),
            0x2 => $kernel::<0x2>($($arg),*),
            0x3 => $kernel::<0x3>($($arg),*),
            0x4 => $kernel::<0x4>($($arg),*),
            0x5 => $kernel::<0x5>($($arg),*),
            0x6 => $kernel::<0x6>($($arg),*),
            0x7 => $kernel::<0x7>($($arg),*),
            0x8 => $kernel::<0x8>($($arg),*),
            0x9 => $kernel::<0x9>($($arg),*),
            0xa => $kernel::<0xa>($($arg),*),
            0xb => $kernel::<0xb>($($arg),*),
            0xc => $kernel::<0xc>($($arg),*),
            0xd => $kernel::<0xd>($($arg),*),
            0xe => $kernel::<0xe>($($arg),*),
            _ => $kernel::<0xf>($($arg),*),
        }
    };
}

#[inline(always)]
fn solid_kernel<const R: u8>(dst: &mut [u8], color: u32) {
    let op = Rop(R);
    for px in dst.as_chunks_mut::<4>().0 {
        *px = op.apply(color, u32::from_le_bytes(*px)).to_le_bytes();
    }
}

#[inline(always)]
fn copy_kernel<const R: u8>(dst: &mut [u8], src: &[u8]) {
    let op = Rop(R);
    for (d, s) in dst
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<4>().0)
    {
        *d = op
            .apply(u32::from_le_bytes(*s), u32::from_le_bytes(*d))
            .to_le_bytes();
    }
}

/// `dst = rop(color, dst)` for every pixel of the row.
pub(crate) fn rop_solid_row(rop: Rop, dst: &mut [u8], color: u32) {
    if rop == Rop::COPY {
        let c = color.to_le_bytes();
        for px in dst.as_chunks_mut::<4>().0 {
            *px = c;
        }
        return;
    }
    rop_dispatch!(rop, solid_kernel(dst, color));
}

/// `dst = rop(src, dst)` pixel-wise; `src` and `dst` have equal length.
pub(crate) fn rop_copy_row(rop: Rop, dst: &mut [u8], src: &[u8]) {
    if rop == Rop::COPY {
        dst.copy_from_slice(src);
        return;
    }
    rop_dispatch!(rop, copy_kernel(dst, src));
}

/// Fills `out` with `len` pixels of `tile` row `ty`, starting at tile column
/// `tx` and wrapping.
pub(crate) fn tile_row(tile: &[u8], tile_w: usize, tx: usize, len: usize, out: &mut Vec<u8>) {
    out.clear();
    let mut x = tx;
    let mut left = len;
    while left > 0 {
        let n = (tile_w - x).min(left);
        out.extend_from_slice(&tile[x * 4..(x + n) * 4]);
        left -= n;
        x = 0;
    }
}

/// Ternary raster op (Windows/GDI numbering: bit `(P<<2)|(S<<1)|D` of
/// `rop3` gives the result for those operand bits), evaluated bitwise.
#[inline]
pub(crate) fn rop3(code: u8, p: u32, s: u32, d: u32) -> u32 {
    let mut r = 0;
    for i in 0..8 {
        if code & (1 << i) != 0 {
            let pp = if i & 4 != 0 { p } else { !p };
            let ss = if i & 2 != 0 { s } else { !s };
            let dd = if i & 1 != 0 { d } else { !d };
            r |= pp & ss & dd;
        }
    }
    r
}

/// pixman `MUL_UN8`: `a * b / 255`, correctly rounded.
#[inline(always)]
pub(crate) fn mul_un8(a: u32, b: u32) -> u32 {
    let t = a * b + 0x80;
    ((t >> 8) + t) >> 8
}

/// Premultiplied `src OVER dst` (pixman `combine_over_u`, 8-bit exact).
#[inline(always)]
pub(crate) fn over(s: u32, d: u32) -> u32 {
    let ia = 255 - (s >> 24);
    let mut out = 0;
    for sh in [0, 8, 16, 24] {
        let v = ((s >> sh) & 0xff) + mul_un8((d >> sh) & 0xff, ia);
        out |= v.min(255) << sh;
    }
    out
}

/// Multiplies every channel of `s` by `m` (pixman `UN8x4_MUL_UN8`).
#[inline(always)]
pub(crate) fn scale_px(s: u32, m: u32) -> u32 {
    if m == 255 {
        return s;
    }
    let mut out = 0;
    for sh in [0, 8, 16, 24] {
        out |= mul_un8((s >> sh) & 0xff, m) << sh;
    }
    out
}

/// Value written for a solid colour/brush in the surface's storage format.
pub(crate) fn color_to_pixel(format: SurfaceFormat, color: u32) -> u32 {
    match format {
        SurfaceFormat::FMT_16_555 => {
            let c = color & 0xffff;
            0xff00_0000
                | (expand5((c >> 10) & 0x1f) << 16)
                | (expand5((c >> 5) & 0x1f) << 8)
                | expand5(c & 0x1f)
        }
        SurfaceFormat::FMT_16_565 => {
            let c = color & 0xffff;
            0xff00_0000
                | (expand5((c >> 11) & 0x1f) << 16)
                | (expand6((c >> 5) & 0x3f) << 8)
                | expand5(c & 0x1f)
        }
        SurfaceFormat::FMT_8_A => (color & 0xff) << 24,
        SurfaceFormat::FMT_1_A => {
            if color & 1 != 0 {
                0xff00_0000
            } else {
                0
            }
        }
        _ => color,
    }
}

#[inline(always)]
fn expand5(v: u32) -> u32 {
    (v << 3) | (v >> 2)
}

#[inline(always)]
fn expand6(v: u32) -> u32 {
    (v << 2) | (v >> 4)
}

/// Brings a row back to the surface's storage invariants after an operation
/// computed in 32-bit space: 16-bit formats are quantised (channels are
/// stored bit-replicated, alpha `0xff`), alpha formats keep only alpha.
/// Bitwise raster ops commute with this representation, so they stay exact.
pub(crate) fn normalize_row(format: SurfaceFormat, row: &mut [u8]) {
    match format {
        SurfaceFormat::FMT_16_555 => {
            for px in row.as_chunks_mut::<4>().0 {
                *px = [q5(px[0]) as u8, q5(px[1]) as u8, q5(px[2]) as u8, 0xff];
            }
        }
        SurfaceFormat::FMT_16_565 => {
            for px in row.as_chunks_mut::<4>().0 {
                *px = [
                    q5(px[0]) as u8,
                    expand6(u32::from(px[1]) >> 2) as u8,
                    q5(px[2]) as u8,
                    0xff,
                ];
            }
        }
        SurfaceFormat::FMT_8_A => {
            for px in row.as_chunks_mut::<4>().0 {
                *px = [0, 0, 0, px[3]];
            }
        }
        SurfaceFormat::FMT_1_A => {
            for px in row.as_chunks_mut::<4>().0 {
                *px = [0, 0, 0, if px[3] >= 0x80 { 0xff } else { 0 }];
            }
        }
        _ => {}
    }
}

#[inline(always)]
fn q5(c: u8) -> u32 {
    expand5(u32::from(c) >> 3)
}

/// Colour-key comparison value of a stored pixel for TRANSPARENT, matching
/// what spice-common compares in the surface's native depth.
#[inline(always)]
pub(crate) fn key_of(format: SurfaceFormat, px: u32) -> u32 {
    match format {
        SurfaceFormat::FMT_16_555 => rgb32_to_555(px),
        SurfaceFormat::FMT_16_565 => rgb32_to_565(px),
        SurfaceFormat::FMT_8_A | SurfaceFormat::FMT_1_A => px >> 24,
        _ => px & 0x00ff_ffff,
    }
}

/// spice-common `rgb_32_to_16_555`.
pub(crate) fn rgb32_to_555(c: u32) -> u32 {
    ((c >> 9) & 0x7c00) | ((c >> 6) & 0x03e0) | ((c >> 3) & 0x001f)
}

/// spice-common `rgb_32_to_16_565`.
pub(crate) fn rgb32_to_565(c: u32) -> u32 {
    ((c >> 8) & 0xf800) | ((c >> 5) & 0x07e0) | ((c >> 3) & 0x001f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rops_rowwise() {
        for r in 0..16u8 {
            let mut row = [0x12u8, 0x34, 0x56, 0x78, 0xff, 0x00, 0xaa, 0x55];
            let orig = row;
            let src = [0x0fu8, 0xf0, 0x33, 0xcc, 0x01, 0x02, 0x03, 0x04];
            rop_copy_row(Rop(r), &mut row, &src);
            for i in 0..2 {
                assert_eq!(get(&row, i), Rop(r).apply(get(&src, i), get(&orig, i)));
            }
            let mut row2 = orig;
            rop_solid_row(Rop(r), &mut row2, 0xdead_beef);
            for i in 0..2 {
                assert_eq!(get(&row2, i), Rop(r).apply(0xdead_beef, get(&orig, i)));
            }
        }
    }

    #[test]
    fn rop3_table() {
        let (p, s, d) = (0xf0u32, 0xccu32, 0xaau32);
        for code in 0..=255u8 {
            assert_eq!(rop3(code, p, s, d) & 0xff, u32::from(code));
        }
        // A few named ones from rop3.c.
        let (p, s, d) = (0x1234_5678, 0x9abc_def0, 0x0f0f_f0f0);
        assert_eq!(rop3(0xcc, p, s, d), s); // SRCCOPY
        assert_eq!(rop3(0xf0, p, s, d), p); // PATCOPY
        assert_eq!(rop3(0x66, p, s, d), s ^ d); // SRCINVERT
        assert_eq!(rop3(0x01, p, s, d), !(p | s | d)); // DPSoon
        assert_eq!(rop3(0x16, p, s, d), (!(p & s) & d) ^ s ^ p); // PSDPSanaxx
    }

    #[test]
    fn pixman_math() {
        assert_eq!(mul_un8(255, 255), 255);
        assert_eq!(mul_un8(128, 255), 128);
        assert_eq!(mul_un8(128, 128), 64);
        assert_eq!(over(0x8040_2010, 0xff00_00ff), 0xff40_208f);
    }

    #[test]
    fn formats() {
        assert_eq!(
            color_to_pixel(SurfaceFormat::FMT_16_555, 0x7fff),
            0xffff_ffff
        );
        assert_eq!(
            color_to_pixel(SurfaceFormat::FMT_16_565, 0xf800),
            0xffff_0000
        );
        assert_eq!(
            color_to_pixel(SurfaceFormat::FMT_8_A, 0x1234_5680),
            0x8000_0000
        );
        assert_eq!(
            color_to_pixel(SurfaceFormat::FMT_32_XRGB, 0x1234_5680),
            0x1234_5680
        );
        let mut row = [0x0fu8, 0xf7, 0x88, 0x00];
        normalize_row(SurfaceFormat::FMT_16_565, &mut row);
        assert_eq!(row, [0x08, 0xf7, 0x8c, 0xff]);
        // Quantised pixel round-trips through the 16-bit colour conversion.
        let px = get(&row, 0);
        assert_eq!(
            color_to_pixel(SurfaceFormat::FMT_16_565, rgb32_to_565(px)),
            px
        );
        assert_eq!(rgb32_to_555(0x00ff_ffff), 0x7fff);
    }
}
