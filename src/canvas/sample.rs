//! Image sampling: pixman-compatible nearest and bilinear filtering, repeat
//! modes, and the scaled-blit sampler used by COPY/OPAQUE/BLEND/ROP3/
//! TRANSPARENT/ALPHA_BLEND when source and destination sizes differ.

use super::raster::get;
use super::types::{Rect, ScaleMode};
use crate::Pixmap;

/// pixman repeat modes.
pub(crate) const REPEAT_NONE: u8 = 0;
pub(crate) const REPEAT_NORMAL: u8 = 1;
pub(crate) const REPEAT_PAD: u8 = 2;
pub(crate) const REPEAT_REFLECT: u8 = 3;

/// Bits of sub-pixel precision pixman uses for bilinear weights.
const BILINEAR_BITS: u32 = 7;

/// Maps coordinate `c` into `[0, size)` per the repeat mode, or `None` if it
/// falls outside with `REPEAT_NONE` (or the image is empty).
#[inline]
pub(crate) fn wrap(c: i64, size: u32, repeat: u8) -> Option<u32> {
    let n = i64::from(size);
    if n == 0 {
        return None;
    }
    let v = match repeat {
        REPEAT_NORMAL => c.rem_euclid(n),
        REPEAT_PAD => c.clamp(0, n - 1),
        REPEAT_REFLECT => {
            let m = c.rem_euclid(2 * n);
            if m >= n { 2 * n - m - 1 } else { m }
        }
        _ => {
            if c < 0 || c >= n {
                return None;
            }
            c
        }
    };
    Some(v as u32)
}

/// Pixel at `(x, y)` with the given repeat mode; transparent black outside.
#[inline]
pub(crate) fn fetch(src: &Pixmap, x: i64, y: i64, repeat: u8) -> u32 {
    match (wrap(x, src.width, repeat), wrap(y, src.height, repeat)) {
        (Some(x), Some(y)) => get(src.row(y), x as usize),
        _ => 0,
    }
}

/// pixman `bilinear_interpolation` with 7-bit weights (`distx`, `disty` in
/// `0..128`).
#[inline]
pub(crate) fn bilinear(tl: u32, tr: u32, bl: u32, br: u32, distx: u32, disty: u32) -> u32 {
    let dx = distx << (8 - BILINEAR_BITS);
    let dy = disty << (8 - BILINEAR_BITS);
    let wxy = u64::from(dx * dy);
    let wxiy = u64::from(dx * (256 - dy));
    let wixy = u64::from((256 - dx) * dy);
    let wixiy = u64::from((256 - dx) * (256 - dy));
    let mut out = 0;
    for sh in [0, 8, 16, 24] {
        let c = |p: u32| u64::from((p >> sh) & 0xff);
        let v = (c(tl) * wixiy + c(tr) * wxiy + c(bl) * wixy + c(br) * wxy) >> 16;
        out |= (v as u32) << sh;
    }
    out
}

/// Samples at 16.16 fixed-point source position `(vx, vy)` (pixel centres at
/// `n + 0.5`), with nearest or bilinear filtering.
#[inline]
pub(crate) fn sample_fixed(
    src: &Pixmap,
    vx: i64,
    vy: i64,
    bilinear_filter: bool,
    repeat: u8,
) -> u32 {
    if bilinear_filter {
        let x = vx - 0x8000;
        let y = vy - 0x8000;
        let (x1, y1) = (x >> 16, y >> 16);
        let distx = ((x >> (16 - BILINEAR_BITS)) & ((1 << BILINEAR_BITS) - 1)) as u32;
        let disty = ((y >> (16 - BILINEAR_BITS)) & ((1 << BILINEAR_BITS) - 1)) as u32;
        bilinear(
            fetch(src, x1, y1, repeat),
            fetch(src, x1 + 1, y1, repeat),
            fetch(src, x1, y1 + 1, repeat),
            fetch(src, x1 + 1, y1 + 1, repeat),
            distx,
            disty,
        )
    } else {
        // pixman: pixman_fixed_to_int(v - pixman_fixed_e)
        fetch(src, (vx - 1) >> 16, (vy - 1) >> 16, repeat)
    }
}

/// The fixed-point image of a pixel-centre offset (0.5) under scale `f`,
/// rounded like pixman's `pixman_transform_point_3d`.
fn half(f: i64) -> i64 {
    ((i128::from(f) * 32768 + 0x8000) >> 16) as i64
}

/// Scales `src_area` of a source onto a destination box, mirroring
/// spice-common's `__scale_image` (pixman scale transform, `REPEAT_NONE`).
pub(crate) struct Scaler<'a> {
    src: &'a Pixmap,
    dest_x: i64,
    dest_y: i64,
    /// Fixed-point source x of destination column 0, and per-column step.
    x0: i64,
    fsx: i64,
    y0: i64,
    fsy: i64,
    bilinear: bool,
}

impl<'a> Scaler<'a> {
    /// `dest` must be non-empty.
    pub(crate) fn new(src: &'a Pixmap, src_area: &Rect, dest: &Rect, mode: ScaleMode) -> Self {
        let dw = dest.width().max(1);
        let dh = dest.height().max(1);
        let fsx = src_area.width() * 65536 / dw;
        let fsy = src_area.height() * 65536 / dh;
        Scaler {
            src,
            dest_x: i64::from(dest.left),
            dest_y: i64::from(dest.top),
            x0: i64::from(src_area.left) * 65536 + half(fsx),
            fsx,
            y0: i64::from(src_area.top) * 65536 + half(fsy),
            fsy,
            bilinear: mode != ScaleMode::NEAREST,
        }
    }

    /// Writes the samples for destination pixels `x0..x1` of row `y` into
    /// `out` (cleared first).
    pub(crate) fn row(&self, y: i32, x0: i32, x1: i32, out: &mut Vec<u8>) {
        out.clear();
        let vy = self.y0 + (i64::from(y) - self.dest_y) * self.fsy;
        let mut vx = self.x0 + (i64::from(x0) - self.dest_x) * self.fsx;
        if !self.bilinear {
            // Resolve the source row once.
            let sy = (vy - 1) >> 16;
            let row = (sy >= 0 && sy < i64::from(self.src.height)).then(|| self.src.row(sy as u32));
            let w = i64::from(self.src.width);
            for _ in x0..x1 {
                let sx = (vx - 1) >> 16;
                let px = match row {
                    Some(r) if sx >= 0 && sx < w => {
                        let i = sx as usize * 4;
                        [r[i], r[i + 1], r[i + 2], r[i + 3]]
                    }
                    _ => [0; 4],
                };
                out.extend_from_slice(&px);
                vx += self.fsx;
            }
        } else {
            for _ in x0..x1 {
                let px = sample_fixed(self.src, vx, vy, true, REPEAT_NONE);
                out.extend_from_slice(&px.to_le_bytes());
                vx += self.fsx;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_modes() {
        assert_eq!(wrap(-1, 4, REPEAT_NONE), None);
        assert_eq!(wrap(-1, 4, REPEAT_NORMAL), Some(3));
        assert_eq!(wrap(-1, 4, REPEAT_PAD), Some(0));
        assert_eq!(wrap(-1, 4, REPEAT_REFLECT), Some(0));
        assert_eq!(wrap(4, 4, REPEAT_REFLECT), Some(3));
        assert_eq!(wrap(9, 4, REPEAT_REFLECT), Some(1));
        assert_eq!(wrap(0, 0, REPEAT_NORMAL), None);
    }

    #[test]
    fn bilinear_weights() {
        let a = 0xff00_00ff;
        let b = 0xff00_ff00;
        assert_eq!(bilinear(a, b, a, b, 0, 0), a);
        assert_eq!(bilinear(a, b, a, b, 64, 0), 0xff00_7f7f);
        assert_eq!(bilinear(a, b, a, b, 64, 64), 0xff00_7f7f);
    }

    #[test]
    fn nearest_upscale_2x() {
        let mut src = Pixmap::new(2, 1).unwrap();
        src.data.copy_from_slice(&[1, 1, 1, 1, 2, 2, 2, 2]);
        let s = Scaler::new(
            &src,
            &Rect::new(0, 0, 2, 1),
            &Rect::new(10, 0, 14, 1),
            ScaleMode::NEAREST,
        );
        let mut out = Vec::new();
        s.row(0, 10, 14, &mut out);
        assert_eq!(
            out.chunks(4).map(|c| c[0]).collect::<Vec<_>>(),
            [1, 1, 2, 2]
        );
        s.row(0, 12, 13, &mut out);
        assert_eq!(out, [2, 2, 2, 2]);
    }
}
