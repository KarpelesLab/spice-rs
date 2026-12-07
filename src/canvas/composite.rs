//! COMPOSITE: Render-style Porter-Duff compositing (spice-common
//! `canvas_draw_composite`, which hands everything to pixman).
//!
//! Supported: operators `CLEAR` … `ADD` (pixman ops 0–12), optional mask with
//! or without component alpha, affine source/mask transforms, filters
//! `FAST`/`NEAREST` (nearest) and `GOOD`/`BEST`/`BILINEAR` (bilinear), all four
//! repeat modes, and the `*_OPAQUE` overrides. Unsupported (returns
//! [`Error::Unsupported`]): `SATURATE`, the disjoint/conjoint operators, the
//! PDF blend modes, and convolution filters.

use super::raster::mul_un8;
use super::region::for_each_span;
use super::sample::{fetch, sample_fixed};
use super::surface::{Surface, check_pixmap};
use super::types::{Clip, CompositeFlags, Point, Rect, Transform};
use crate::{Error, Pixmap, Result};

/// Parameters of a COMPOSITE command.
#[derive(Clone, Copy, Debug)]
pub struct Composite<'a> {
    /// Operator, filters, repeat modes and opacity overrides. The `HAS_*`
    /// bits are ignored in favour of the `Option` fields below.
    pub flags: CompositeFlags,
    /// Decoded source (premultiplied).
    pub src: &'a Pixmap,
    /// Optional mask (its alpha byte, or every channel with component alpha).
    pub mask: Option<&'a Pixmap>,
    /// Destination → source transform.
    pub src_transform: Option<Transform>,
    /// Destination → mask transform.
    pub mask_transform: Option<Transform>,
    /// Source point aligned with the bounding box origin.
    pub src_origin: Point,
    /// Mask point aligned with the bounding box origin.
    pub mask_origin: Point,
}

/// pixman operator numbers handled here.
mod op {
    pub const CLEAR: u8 = 0;
    pub const SRC: u8 = 1;
    pub const DST: u8 = 2;
    pub const OVER: u8 = 3;
    pub const OVER_REVERSE: u8 = 4;
    pub const IN: u8 = 5;
    pub const IN_REVERSE: u8 = 6;
    pub const OUT: u8 = 7;
    pub const OUT_REVERSE: u8 = 8;
    pub const ATOP: u8 = 9;
    pub const ATOP_REVERSE: u8 = 10;
    pub const XOR: u8 = 11;
    pub const ADD: u8 = 12;
}

/// How one input image is read.
struct Fetcher<'a> {
    img: &'a Pixmap,
    origin: Point,
    transform: Option<Transform>,
    bilinear: bool,
    repeat: u8,
}

fn filter_is_bilinear(filter: u8) -> Result<bool> {
    match filter {
        0 | 3 => Ok(false),
        1 | 2 | 4 => Ok(true),
        f => Err(Error::unsupported(format!("composite filter {f}"))),
    }
}

impl Fetcher<'_> {
    /// pixman shrinks the composite area to an untransformed, non-repeating
    /// image's bounds, so destination pixels outside it are left untouched.
    fn clips(&self, i: i64, j: i64) -> bool {
        if self.transform.is_some() || self.repeat != super::sample::REPEAT_NONE {
            return false;
        }
        let x = i64::from(self.origin.x) + i;
        let y = i64::from(self.origin.y) + j;
        x < 0 || y < 0 || x >= i64::from(self.img.width) || y >= i64::from(self.img.height)
    }

    /// Pixel for destination offset `(i, j)` from the bounding box origin.
    fn at(&self, i: i64, j: i64) -> u32 {
        let x = i64::from(self.origin.x) + i;
        let y = i64::from(self.origin.y) + j;
        match self.transform {
            None => fetch(self.img, x, y, self.repeat),
            Some(t) => {
                // pixman_transform_point_3d on the pixel centre.
                let px = i128::from(x) * 65536 + 32768;
                let py = i128::from(y) * 65536 + 32768;
                let tx = |a: i32, b: i32, c: i32| {
                    let v =
                        (i128::from(a) * px + i128::from(b) * py + i128::from(c) * 65536 + 0x8000)
                            >> 16;
                    v.clamp(i128::from(i64::MIN / 4), i128::from(i64::MAX / 4)) as i64
                };
                let vx = tx(t.t00, t.t01, t.t02);
                let vy = tx(t.t10, t.t11, t.t12);
                sample_fixed(self.img, vx, vy, self.bilinear, self.repeat)
            }
        }
    }
}

/// `(Fa, Fb)` for an operator given dest alpha `da` and source alpha `sa`.
#[inline]
fn factors(op: u8, da: u32, sa: u32) -> (u32, u32) {
    match op {
        op::CLEAR => (0, 0),
        op::SRC => (255, 0),
        op::DST => (0, 255),
        op::OVER => (255, 255 - sa),
        op::OVER_REVERSE => (255 - da, 255),
        op::IN => (da, 0),
        op::IN_REVERSE => (0, sa),
        op::OUT => (255 - da, 0),
        op::OUT_REVERSE => (0, 255 - sa),
        op::ATOP => (da, 255 - sa),
        op::ATOP_REVERSE => (255 - da, sa),
        op::XOR => (255 - da, 255 - sa),
        _ => (255, 255), // ADD
    }
}

/// Combines one pixel: `result = min(1, s·m·Fa + d·Fb)` per channel, where
/// the source alpha feeding `Fb` is per channel for component alpha.
#[inline]
fn combine(op: u8, s: u32, m: u32, d: u32, component_alpha: bool) -> u32 {
    let sa = s >> 24;
    let ma = m >> 24;
    let da = d >> 24;
    let mut out = 0;
    for sh in [0, 8, 16, 24] {
        let mc = if component_alpha {
            (m >> sh) & 0xff
        } else {
            ma
        };
        let sc = mul_un8((s >> sh) & 0xff, mc);
        let sac = mul_un8(sa, mc);
        let (fa, fb) = factors(op, da, sac);
        let v = mul_un8(sc, fa) + mul_un8((d >> sh) & 0xff, fb);
        out |= v.min(255) << sh;
    }
    out
}

impl Surface {
    /// COMPOSITE: `dest = op(src IN mask, dest)` over the bounding box.
    pub fn composite(
        &mut self,
        bbox: &Rect,
        clip: &Clip<'_>,
        c: &Composite<'_>,
    ) -> Result<Option<Rect>> {
        let flags = c.flags;
        let op = flags.op();
        if op > op::ADD {
            return Err(Error::unsupported(format!("composite operator {op}")));
        }
        check_pixmap(c.src, "source")?;
        let src = Fetcher {
            img: c.src,
            origin: c.src_origin,
            transform: c.src_transform,
            bilinear: filter_is_bilinear(flags.src_filter())?,
            repeat: flags.src_repeat(),
        };
        let mask = match c.mask {
            Some(m) => {
                check_pixmap(m, "mask")?;
                Some(Fetcher {
                    img: m,
                    origin: c.mask_origin,
                    transform: c.mask_transform,
                    bilinear: filter_is_bilinear(flags.mask_filter())?,
                    repeat: flags.mask_repeat(),
                })
            }
            None => None,
        };
        let rects = self.region_for(bbox, clip)?;
        if rects.is_empty() {
            return Ok(None);
        }
        let src_opaque = flags.contains(CompositeFlags::SOURCE_OPAQUE);
        let mask_opaque = flags.contains(CompositeFlags::MASK_OPAQUE);
        let dest_opaque = flags.contains(CompositeFlags::DEST_OPAQUE) || !self.format().has_alpha();
        let ca = flags.contains(CompositeFlags::COMPONENT_ALPHA);
        let (bx, by) = (i64::from(bbox.left), i64::from(bbox.top));
        let pixmap = self.pixmap_mut_internal();
        for_each_span(&rects, None, |y, x0, x1| {
            let j = i64::from(y) - by;
            let row = pixmap.row_mut(y as u32);
            for x in x0..x1 {
                let i = i64::from(x) - bx;
                if src.clips(i, j) || mask.as_ref().is_some_and(|m| m.clips(i, j)) {
                    continue;
                }
                let mut s = src.at(i, j);
                if src_opaque {
                    s |= 0xff00_0000;
                }
                let m = match &mask {
                    Some(f) => {
                        let m = f.at(i, j);
                        if mask_opaque { m | 0xff00_0000 } else { m }
                    }
                    None => 0xffff_ffff,
                };
                let o = x as usize * 4;
                let mut d = u32::from_le_bytes([row[o], row[o + 1], row[o + 2], row[o + 3]]);
                if dest_opaque {
                    d |= 0xff00_0000;
                }
                row[o..o + 4].copy_from_slice(&combine(op, s, m, d, ca).to_le_bytes());
            }
        });
        Ok(self.finish_for(&rects))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combine_ops() {
        let s = 0x8040_2010; // half-transparent premultiplied
        let d = 0xff00_00ff;
        let m = 0xffff_ffff;
        assert_eq!(combine(op::SRC, s, m, d, false), s);
        assert_eq!(combine(op::DST, s, m, d, false), d);
        assert_eq!(combine(op::CLEAR, s, m, d, false), 0);
        assert_eq!(combine(op::OVER, s, m, d, false), 0xff40_208f);
        assert_eq!(
            combine(op::ADD, 0xff80_8080, m, 0xff80_8080, false),
            0xffff_ffff
        );
        assert_eq!(combine(op::IN, s, m, 0x8000_0000, false), 0x4020_1008);
        // Half mask halves an OVER source.
        assert_eq!(
            combine(op::SRC, 0xffff_ffff, 0x8000_0000, 0, false),
            0x8080_8080
        );
        // Component alpha: per-channel mask.
        assert_eq!(
            combine(op::SRC, 0xffff_ffff, 0xff00_ff00, 0, true),
            0xff00_ff00
        );
    }
}
