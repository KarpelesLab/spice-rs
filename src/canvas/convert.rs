//! Conversions from the wire draw-command types ([`crate::wire::types`],
//! [`crate::wire::consts`]) to the canvas parameter types.
//!
//! The canvas types stay independent of the wire layer; these impls are the
//! glue the display channel uses. Parts that need decoded images (pattern
//! brushes, mask bitmaps) take the decoded data as an extra argument.

use super::stroke::{LineFlags, PathFlags, PathSegment};
use super::text::Glyph;
use super::types::{
    AlphaFlags, Bitmask, Brush, Clip, CompositeFlags, Mask, Point, Rect, Ropd, ScaleMode,
    SurfaceFormat, Transform,
};
use crate::wire::msg::display as wmsg;
use crate::wire::{consts, types as wire};
use crate::{Error, Pixmap, Result};

impl From<wire::Rect> for Rect {
    fn from(r: wire::Rect) -> Self {
        Rect::new(r.left, r.top, r.right, r.bottom)
    }
}

impl From<wire::Point> for Point {
    fn from(p: wire::Point) -> Self {
        Point::new(p.x, p.y)
    }
}

impl From<wire::Point16> for Point {
    fn from(p: wire::Point16) -> Self {
        Point::new(i32::from(p.x), i32::from(p.y))
    }
}

impl From<consts::Ropd> for Ropd {
    fn from(r: consts::Ropd) -> Self {
        Ropd(r.0)
    }
}

impl From<consts::ImageScaleMode> for ScaleMode {
    fn from(m: consts::ImageScaleMode) -> Self {
        ScaleMode(m.0)
    }
}

impl From<consts::SurfaceFmt> for SurfaceFormat {
    fn from(f: consts::SurfaceFmt) -> Self {
        SurfaceFormat(f.0)
    }
}

impl From<consts::AlphaFlags> for AlphaFlags {
    fn from(f: consts::AlphaFlags) -> Self {
        AlphaFlags(f.0)
    }
}

impl From<consts::CompositeFlags> for CompositeFlags {
    fn from(f: consts::CompositeFlags) -> Self {
        CompositeFlags(f.0)
    }
}

impl From<wire::Transform> for Transform {
    /// The wire carries the 16.16 fixed-point entries as `uint32`; they are
    /// reinterpreted as signed (pixman `pixman_fixed_t`).
    fn from(t: wire::Transform) -> Self {
        let [t00, t01, t02, t10, t11, t12] = t.t.map(u32::cast_signed);
        Transform {
            t00,
            t01,
            t02,
            t10,
            t11,
            t12,
        }
    }
}

impl From<consts::PathFlags> for PathFlags {
    fn from(f: consts::PathFlags) -> Self {
        PathFlags(f.0)
    }
}

impl From<consts::LineFlags> for LineFlags {
    fn from(f: consts::LineFlags) -> Self {
        LineFlags(f.0)
    }
}

impl From<&wmsg::PathSegment> for PathSegment {
    /// Points stay in 28.4 fixed point.
    fn from(s: &wmsg::PathSegment) -> Self {
        PathSegment {
            flags: s.flags.into(),
            points: s.points.iter().map(|p| Point::new(p.x, p.y)).collect(),
        }
    }
}

impl<'a> From<&wmsg::RasterGlyph<'a>> for Glyph<'a> {
    fn from(g: &wmsg::RasterGlyph<'a>) -> Self {
        Glyph {
            render_pos: g.render_pos.into(),
            glyph_origin: g.glyph_origin.into(),
            width: g.width,
            height: g.height,
            data: g.data,
        }
    }
}

/// Glyph depth of a wire string for [`Text::bpp`](super::Text::bpp)
/// (`0` for vector glyphs) and whether its rows are top-down.
pub(crate) fn string_format(s: &wmsg::GlyphString<'_>) -> (u8, bool) {
    (
        s.bpp().map_or(0, |b| b as u8),
        s.flags.contains(consts::StringFlags::RASTER_TOP_DOWN),
    )
}

/// A wire [`Clip`](wire::Clip) converted to canvas rectangles. [`Clip`]
/// borrows its rectangles, so this owns them; borrow it with
/// [`OwnedClip::as_clip`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum OwnedClip {
    /// No clipping.
    #[default]
    None,
    /// Clip to the union of these rectangles.
    Rects(Vec<Rect>),
}

impl OwnedClip {
    /// Borrows this clip as a canvas [`Clip`].
    pub fn as_clip(&self) -> Clip<'_> {
        match self {
            OwnedClip::None => Clip::None,
            OwnedClip::Rects(r) => Clip::Rects(r),
        }
    }
}

impl From<&wire::Clip> for OwnedClip {
    fn from(c: &wire::Clip) -> Self {
        match c {
            wire::Clip::None => OwnedClip::None,
            wire::Clip::Rects(r) => OwnedClip::Rects(r.iter().map(|&r| r.into()).collect()),
        }
    }
}

impl From<wire::Clip> for OwnedClip {
    fn from(c: wire::Clip) -> Self {
        OwnedClip::from(&c)
    }
}

impl<'a> From<&'a OwnedClip> for Clip<'a> {
    fn from(c: &'a OwnedClip) -> Self {
        c.as_clip()
    }
}

impl<'a> Brush<'a> {
    /// Converts a wire brush. A pattern brush needs its image already
    /// decoded and passed as `pattern`; it is an error if it is missing.
    /// `pattern` is ignored for the other brush kinds.
    pub fn from_wire(brush: &wire::Brush, pattern: Option<&'a Pixmap>) -> Result<Self> {
        Ok(match *brush {
            wire::Brush::None => Brush::None,
            wire::Brush::Solid(c) => Brush::Solid(c),
            wire::Brush::Pattern(p) => Brush::Pattern {
                pixmap: pattern.ok_or_else(|| Error::protocol("pattern brush without an image"))?,
                pos: p.pos.into(),
            },
        })
    }
}

impl<'a> Mask<'a> {
    /// Builds a mask from a wire [`QMask`](wire::QMask) and its decoded
    /// bitmap (the image `mask.bitmap` points to).
    pub fn from_wire(mask: &wire::QMask, bitmap: &'a Bitmask) -> Self {
        Mask {
            bitmap,
            pos: mask.pos.into(),
            invert: mask.flags.contains(consts::MaskFlags::INVERS),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry() {
        let r = wire::Rect {
            top: 2,
            left: 1,
            bottom: 4,
            right: 3,
        };
        assert_eq!(Rect::from(r), Rect::new(1, 2, 3, 4));
        assert_eq!(Point::from(wire::Point { x: -5, y: 7 }), Point::new(-5, 7));
        assert_eq!(
            Point::from(wire::Point16 {
                x: -32768,
                y: 32767
            }),
            Point::new(-32768, 32767)
        );
    }

    #[test]
    fn flags_and_enums() {
        let r = consts::Ropd::OP_XOR | consts::Ropd::INVERS_SRC;
        assert_eq!(Ropd::from(r), Ropd(Ropd::OP_XOR.0 | Ropd::INVERS_SRC.0));
        // Every named wire bit maps to the same canvas bit.
        for (w, c) in [
            (consts::Ropd::INVERS_SRC, Ropd::INVERS_SRC),
            (consts::Ropd::INVERS_BRUSH, Ropd::INVERS_BRUSH),
            (consts::Ropd::INVERS_DEST, Ropd::INVERS_DEST),
            (consts::Ropd::OP_PUT, Ropd::OP_PUT),
            (consts::Ropd::OP_OR, Ropd::OP_OR),
            (consts::Ropd::OP_AND, Ropd::OP_AND),
            (consts::Ropd::OP_XOR, Ropd::OP_XOR),
            (consts::Ropd::OP_BLACKNESS, Ropd::OP_BLACKNESS),
            (consts::Ropd::OP_WHITENESS, Ropd::OP_WHITENESS),
            (consts::Ropd::OP_INVERS, Ropd::OP_INVERS),
            (consts::Ropd::INVERS_RES, Ropd::INVERS_RES),
        ] {
            assert_eq!(Ropd::from(w), c);
        }
        assert_eq!(
            ScaleMode::from(consts::ImageScaleMode::NEAREST),
            ScaleMode::NEAREST
        );
        assert_eq!(
            ScaleMode::from(consts::ImageScaleMode::INTERPOLATE),
            ScaleMode::INTERPOLATE
        );
        for (w, c) in [
            (consts::SurfaceFmt::INVALID, SurfaceFormat::INVALID),
            (consts::SurfaceFmt::FMT_1_A, SurfaceFormat::FMT_1_A),
            (consts::SurfaceFmt::FMT_8_A, SurfaceFormat::FMT_8_A),
            (consts::SurfaceFmt::FMT_16_555, SurfaceFormat::FMT_16_555),
            (consts::SurfaceFmt::FMT_16_565, SurfaceFormat::FMT_16_565),
            (consts::SurfaceFmt::FMT_32_XRGB, SurfaceFormat::FMT_32_XRGB),
            (consts::SurfaceFmt::FMT_32_ARGB, SurfaceFormat::FMT_32_ARGB),
        ] {
            assert_eq!(SurfaceFormat::from(w), c);
        }
        let a = AlphaFlags::from(consts::AlphaFlags::SRC_SURFACE_HAS_ALPHA);
        assert!(a.contains(AlphaFlags::SRC_SURFACE_HAS_ALPHA));
        assert!(!a.contains(AlphaFlags::DEST_HAS_ALPHA));
        let c = CompositeFlags::from(consts::CompositeFlags(3) | consts::CompositeFlags::HAS_MASK);
        assert_eq!(c.op(), 3);
        assert!(c.contains(CompositeFlags::HAS_MASK));
    }

    #[test]
    fn transform_is_signed_fixed_point() {
        let t = wire::Transform {
            t: [
                1 << 16,
                0,
                (-5i32 << 16).cast_unsigned(),
                0,
                1 << 16,
                u32::MAX,
            ],
        };
        let c = Transform::from(t);
        assert_eq!(c.t00, 1 << 16);
        assert_eq!(c.t02, -5 << 16);
        assert_eq!(c.t12, -1);
        let id = wire::Transform {
            t: [1 << 16, 0, 0, 0, 1 << 16, 0],
        };
        assert_eq!(Transform::from(id), Transform::IDENTITY);
    }

    #[test]
    fn clip() {
        assert_eq!(OwnedClip::from(wire::Clip::None).as_clip(), Clip::None);
        let w = wire::Clip::Rects(vec![wire::Rect {
            top: 0,
            left: 1,
            bottom: 2,
            right: 3,
        }]);
        let o = OwnedClip::from(&w);
        let want = [Rect::new(1, 0, 3, 2)];
        assert_eq!(Clip::from(&o), Clip::Rects(&want));
        assert_eq!(
            OwnedClip::from(wire::Clip::Rects(vec![])).as_clip(),
            Clip::Rects(&[])
        );
    }

    #[test]
    fn brush() {
        let pm = Pixmap::new(1, 1).unwrap();
        assert!(matches!(
            Brush::from_wire(&wire::Brush::None, None),
            Ok(Brush::None)
        ));
        assert!(matches!(
            Brush::from_wire(&wire::Brush::Solid(0xff00_ff00), Some(&pm)),
            Ok(Brush::Solid(0xff00_ff00))
        ));
        let pat = wire::Brush::Pattern(wire::Pattern {
            image: wire::ImagePtr(40),
            pos: wire::Point { x: 3, y: -4 },
        });
        assert!(Brush::from_wire(&pat, None).is_err());
        match Brush::from_wire(&pat, Some(&pm)).unwrap() {
            Brush::Pattern { pixmap, pos } => {
                assert!(std::ptr::eq(pixmap, &pm));
                assert_eq!(pos, Point::new(3, -4));
            }
            b => panic!("{b:?}"),
        }
    }

    #[test]
    fn mask() {
        let bits = Bitmask::from_packed(8, 1, 1, &[0xff], false, true).unwrap();
        let mut q = wire::QMask {
            flags: consts::MaskFlags::EMPTY,
            pos: wire::Point { x: 1, y: 2 },
            bitmap: Some(wire::ImagePtr(9)),
        };
        let m = Mask::from_wire(&q, &bits);
        assert!(!m.invert);
        assert_eq!(m.pos, Point::new(1, 2));
        q.flags = consts::MaskFlags::INVERS;
        assert!(Mask::from_wire(&q, &bits).invert);
    }
}
