//! COMPOSITE: Render-style compositing (spice-common `canvas_draw_composite`,
//! which hands everything to pixman with the operator number taken verbatim
//! from the low byte of the flags, i.e. pixman's `pixman_op_t`).
//!
//! Supported operators: Porter-Duff `CLEAR` … `ADD` (0–12), `SATURATE` (13),
//! the disjoint (0x10–0x1b) and conjoint (0x20–0x2b) families, the PDF
//! separable blend modes `MULTIPLY` … `EXCLUSION` (0x30–0x3a) and the PDF
//! non-separable `HSL_HUE` … `HSL_LUMINOSITY` (0x3b–0x3e); see
//! `combine.rs` for the arithmetic and its rounding tolerance. Also supported:
//! an optional mask with or without component alpha (pixman has no
//! component-alpha HSL combiners and leaves the destination untouched, as
//! here), affine source/mask transforms, filters `FAST`/`NEAREST` (nearest)
//! and `GOOD`/`BEST`/`BILINEAR` (bilinear), all four repeat modes, and the
//! `*_OPAQUE` overrides.
//!
//! [`Error::Unsupported`] is returned for operator numbers pixman does not
//! define and for the `CONVOLUTION` (5) and `SEPARABLE_CONVOLUTION` (6)
//! filters: SPICE carries no filter parameters on the wire (spice-common calls
//! `pixman_image_set_filter(img, filter, NULL, 0)`), so there is no kernel to
//! convolve with.

mod combine;

use super::region::for_each_span;
use super::sample::{fetch, sample_fixed};
use super::surface::{Surface, check_pixmap};
use super::types::{Clip, CompositeFlags, Point, Rect, Transform};
use crate::{Error, Pixmap, Result};
use combine::{Operator, combine};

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

impl Surface {
    /// COMPOSITE: `dest = op(src IN mask, dest)` over the bounding box.
    pub fn composite(
        &mut self,
        bbox: &Rect,
        clip: &Clip<'_>,
        c: &Composite<'_>,
    ) -> Result<Option<Rect>> {
        let flags = c.flags;
        let op = Operator::from_pixman(flags.op())
            .ok_or_else(|| Error::unsupported(format!("composite operator {}", flags.op())))?;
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
        // pixman only uses the component-alpha combiners when there is a mask.
        let ca = mask.is_some() && flags.contains(CompositeFlags::COMPONENT_ALPHA);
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
mod tests;
