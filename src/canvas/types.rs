//! Canvas-level geometry and draw-parameter types.
//!
//! These mirror the SPICE draw command structures (`spice.proto`) but are
//! independent of the wire layer: the display channel converts wire types
//! into these before calling into the canvas.

use crate::{Error, Pixmap, Result};

/// A rectangle with exclusive `right`/`bottom` edges (SPICE `Rect`).
///
/// Server-supplied rectangles may be inverted, empty or far outside any
/// surface; every canvas operation clamps them, so any value is accepted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    /// Left edge (inclusive).
    pub left: i32,
    /// Top edge (inclusive).
    pub top: i32,
    /// Right edge (exclusive).
    pub right: i32,
    /// Bottom edge (exclusive).
    pub bottom: i32,
}

impl Rect {
    /// Builds a rectangle from its edges.
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    /// Builds a rectangle from an origin and a size (saturating on overflow).
    pub const fn from_xywh(x: i32, y: i32, width: i32, height: i32) -> Self {
        Rect {
            left: x,
            top: y,
            right: x.saturating_add(width),
            bottom: y.saturating_add(height),
        }
    }

    /// Width as `i64` (negative for inverted rectangles; never overflows).
    pub const fn width(&self) -> i64 {
        self.right as i64 - self.left as i64
    }

    /// Height as `i64` (negative for inverted rectangles; never overflows).
    pub const fn height(&self) -> i64 {
        self.bottom as i64 - self.top as i64
    }

    /// `true` when the rectangle covers no pixel.
    pub const fn is_empty(&self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    /// Intersection of two rectangles, or `None` if it is empty.
    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let r = Rect {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        (!r.is_empty()).then_some(r)
    }

    /// Smallest rectangle containing both (empty inputs are ignored).
    pub fn union(&self, other: &Rect) -> Rect {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        Rect {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    /// `true` when both rectangles have the same width and height.
    pub const fn same_size(&self, other: &Rect) -> bool {
        self.width() == other.width() && self.height() == other.height()
    }
}

/// A point (SPICE `Point` / `Point16`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Point {
    /// Horizontal coordinate.
    pub x: i32,
    /// Vertical coordinate.
    pub y: i32,
}

impl Point {
    /// Builds a point.
    pub const fn new(x: i32, y: i32) -> Self {
        Point { x, y }
    }
}

/// Clip applied to a draw command (SPICE `Clip`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Clip<'a> {
    /// No clipping beyond the bounding box and surface bounds.
    #[default]
    None,
    /// Draw only inside the union of these rectangles (an empty list draws
    /// nothing). Rectangles may overlap; they are merged first.
    Rects(&'a [Rect]),
}

/// SPICE raster-operation descriptor (`ropd` flags), as sent on the wire.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Ropd(pub u16);

impl Ropd {
    /// Invert the source operand.
    pub const INVERS_SRC: Ropd = Ropd(1 << 0);
    /// Invert the brush operand.
    pub const INVERS_BRUSH: Ropd = Ropd(1 << 1);
    /// Invert the destination operand.
    pub const INVERS_DEST: Ropd = Ropd(1 << 2);
    /// `result = operand`.
    pub const OP_PUT: Ropd = Ropd(1 << 3);
    /// `result = operand | dest`.
    pub const OP_OR: Ropd = Ropd(1 << 4);
    /// `result = operand & dest`.
    pub const OP_AND: Ropd = Ropd(1 << 5);
    /// `result = operand ^ dest`.
    pub const OP_XOR: Ropd = Ropd(1 << 6);
    /// `result = 0`.
    pub const OP_BLACKNESS: Ropd = Ropd(1 << 7);
    /// `result = !0`.
    pub const OP_WHITENESS: Ropd = Ropd(1 << 8);
    /// `result = !dest`.
    pub const OP_INVERS: Ropd = Ropd(1 << 9);
    /// Invert the result.
    pub const INVERS_RES: Ropd = Ropd(1 << 10);

    /// `true` if all bits of `other` are set.
    pub const fn contains(self, other: Ropd) -> bool {
        self.0 & other.0 == other.0
    }

    /// Converts the descriptor to a binary raster op, exactly like
    /// spice-common's `ropd_descriptor_to_rop`. `src` names the operand that
    /// plays the role of the rop source and `dest` the one being combined with.
    pub fn to_rop(self, src: RopInput, dest: RopInput) -> Rop {
        let inv = |i: RopInput| match i {
            RopInput::Src => Ropd::INVERS_SRC.0,
            RopInput::Brush => Ropd::INVERS_BRUSH.0,
            RopInput::Dest => Ropd::INVERS_DEST.0,
        };
        let d = self.0;
        let s_inv = d & inv(src) != 0;
        let d_inv = d & inv(dest) != 0;
        let r_inv = d & Ropd::INVERS_RES.0 != 0;
        let has = |f: Ropd| d & f.0 != 0;
        if has(Ropd::OP_PUT) {
            return if s_inv != r_inv {
                Rop::COPY_INVERTED
            } else {
                Rop::COPY
            };
        }
        if has(Ropd::OP_OR) {
            return match (r_inv, s_inv, d_inv) {
                (true, true, true) => Rop::AND,
                (true, true, false) => Rop::AND_REVERSE,
                (true, false, true) => Rop::AND_INVERTED,
                (true, false, false) => Rop::NOR,
                (false, true, true) => Rop::NAND,
                (false, true, false) => Rop::OR_INVERTED,
                (false, false, true) => Rop::OR_REVERSE,
                (false, false, false) => Rop::OR,
            };
        }
        if has(Ropd::OP_AND) {
            return match (r_inv, s_inv, d_inv) {
                (true, true, true) => Rop::OR,
                (true, true, false) => Rop::OR_REVERSE,
                (true, false, true) => Rop::OR_INVERTED,
                (true, false, false) => Rop::NAND,
                (false, true, true) => Rop::NOR,
                (false, true, false) => Rop::AND_INVERTED,
                (false, false, true) => Rop::AND_REVERSE,
                (false, false, false) => Rop::AND,
            };
        }
        if has(Ropd::OP_XOR) {
            return if r_inv ^ s_inv ^ d_inv {
                Rop::EQUIV
            } else {
                Rop::XOR
            };
        }
        if has(Ropd::OP_BLACKNESS) {
            return Rop::CLEAR;
        }
        if has(Ropd::OP_WHITENESS) {
            return Rop::SET;
        }
        if has(Ropd::OP_INVERS) {
            return Rop::INVERT;
        }
        Rop::COPY
    }
}

impl core::ops::BitOr for Ropd {
    type Output = Ropd;
    fn bitor(self, rhs: Ropd) -> Ropd {
        Ropd(self.0 | rhs.0)
    }
}

/// Which operand of a draw command plays a role in [`Ropd::to_rop`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RopInput {
    /// The source image.
    Src,
    /// The brush.
    Brush,
    /// The destination surface.
    Dest,
}

/// A binary raster operation on `src` and `dst` (spice-common `SpiceROP`,
/// same numbering as X11 GX functions). Only the low 4 bits are meaningful.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rop(pub u8);

impl Rop {
    /// `0`
    pub const CLEAR: Rop = Rop(0x0);
    /// `src & dst`
    pub const AND: Rop = Rop(0x1);
    /// `src & !dst`
    pub const AND_REVERSE: Rop = Rop(0x2);
    /// `src`
    pub const COPY: Rop = Rop(0x3);
    /// `!src & dst`
    pub const AND_INVERTED: Rop = Rop(0x4);
    /// `dst`
    pub const NOOP: Rop = Rop(0x5);
    /// `src ^ dst`
    pub const XOR: Rop = Rop(0x6);
    /// `src | dst`
    pub const OR: Rop = Rop(0x7);
    /// `!src & !dst`
    pub const NOR: Rop = Rop(0x8);
    /// `!src ^ dst`
    pub const EQUIV: Rop = Rop(0x9);
    /// `!dst`
    pub const INVERT: Rop = Rop(0xa);
    /// `src | !dst`
    pub const OR_REVERSE: Rop = Rop(0xb);
    /// `!src`
    pub const COPY_INVERTED: Rop = Rop(0xc);
    /// `!src | dst`
    pub const OR_INVERTED: Rop = Rop(0xd);
    /// `!src | !dst`
    pub const NAND: Rop = Rop(0xe);
    /// `!0`
    pub const SET: Rop = Rop(0xf);

    /// Applies the operation to one 32-bit value.
    pub const fn apply(self, src: u32, dst: u32) -> u32 {
        match self.0 & 0xf {
            0x0 => 0,
            0x1 => src & dst,
            0x2 => src & !dst,
            0x3 => src,
            0x4 => !src & dst,
            0x5 => dst,
            0x6 => src ^ dst,
            0x7 => src | dst,
            0x8 => !src & !dst,
            0x9 => !src ^ dst,
            0xa => !dst,
            0xb => src | !dst,
            0xc => !src,
            0xd => !src | dst,
            0xe => !src | !dst,
            _ => !0,
        }
    }
}

/// Image scaling filter (SPICE `image_scale_mode`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ScaleMode(pub u8);

impl ScaleMode {
    /// Bilinear interpolation.
    pub const INTERPOLATE: ScaleMode = ScaleMode(0);
    /// Nearest neighbour.
    pub const NEAREST: ScaleMode = ScaleMode(1);
}

/// A brush (SPICE `Brush`).
#[derive(Clone, Copy, Debug, Default)]
pub enum Brush<'a> {
    /// No brush: the raster op still runs with a zero operand (it may e.g.
    /// invert the destination), like spice-common.
    #[default]
    None,
    /// A solid colour in the surface's pixel format (`0xAARRGGBB` for 32-bit
    /// surfaces, `x1r5g5b5`/`r5g6b5` in the low 16 bits for 16-bit ones, the
    /// low byte for `8_A`, the low bit for `1_A`).
    Solid(u32),
    /// A tiled image; `pos` is the destination point where the tile's
    /// top-left pixel lands.
    Pattern {
        /// The decoded tile.
        pixmap: &'a Pixmap,
        /// Tile origin in surface coordinates.
        pos: Point,
    },
}

/// A packed 1-bit-per-pixel mask image (SPICE `QMask` bitmap).
///
/// Bits are stored MSB-first, top-down; a set bit means "draw".
#[derive(Clone, PartialEq, Eq)]
pub struct Bitmask {
    width: u32,
    height: u32,
    stride: usize,
    data: Vec<u8>,
}

impl Bitmask {
    /// Builds a mask from packed 1-bit rows.
    ///
    /// `lsb_first` selects SPICE `1BIT_LE` (leftmost pixel in bit 0) versus
    /// `1BIT_BE` (leftmost pixel in bit 7). `top_down = false` means the first
    /// row in `data` is the bottom one. Fails if `data` is too short or the
    /// size exceeds [`Pixmap::MAX_PIXELS`].
    pub fn from_packed(
        width: u32,
        height: u32,
        stride: usize,
        data: &[u8],
        lsb_first: bool,
        top_down: bool,
    ) -> Result<Self> {
        let mut out = Self::new(width, height)?;
        let line = out.stride;
        if height == 0 || line == 0 {
            return Ok(out);
        }
        {
            let need = stride
                .checked_mul(height as usize - 1)
                .and_then(|v| v.checked_add(line))
                .ok_or_else(|| Error::protocol("mask: size overflow"))?;
            if stride < line || data.len() < need {
                return Err(Error::protocol("mask: bitmap data too short"));
            }
        }
        for y in 0..height as usize {
            let src_y = if top_down { y } else { height as usize - 1 - y };
            let src = &data[src_y * stride..src_y * stride + line];
            let dst = &mut out.data[y * line..(y + 1) * line];
            for (d, s) in dst.iter_mut().zip(src) {
                *d = if lsb_first { s.reverse_bits() } else { *s };
            }
        }
        Ok(out)
    }

    /// Builds a mask from a pixmap (e.g. a `1_A` surface): a pixel is set when
    /// its alpha byte is `>= 0x80`.
    pub fn from_pixmap_alpha(pixmap: &Pixmap) -> Result<Self> {
        let mut out = Self::new(pixmap.width, pixmap.height)?;
        for y in 0..pixmap.height {
            let row = pixmap.row(y);
            let base = y as usize * out.stride;
            for (x, px) in row.as_chunks::<4>().0.iter().enumerate() {
                if px[3] >= 0x80 {
                    out.data[base + x / 8] |= 0x80 >> (x % 8);
                }
            }
        }
        Ok(out)
    }

    fn new(width: u32, height: u32) -> Result<Self> {
        if u64::from(width) * u64::from(height) > Pixmap::MAX_PIXELS {
            return Err(Error::protocol("mask: too large"));
        }
        let stride = (width as usize).div_ceil(8);
        Ok(Bitmask {
            width,
            height,
            stride,
            data: vec![0; stride * height as usize],
        })
    }

    /// Width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Whether pixel `(x, y)` is set (`false` outside the mask).
    pub fn get(&self, x: u32, y: u32) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        self.data[y as usize * self.stride + x as usize / 8] & (0x80 >> (x % 8)) != 0
    }

    /// Packed row `y` (MSB-first).
    pub(crate) fn row(&self, y: u32) -> &[u8] {
        let s = y as usize * self.stride;
        &self.data[s..s + self.stride]
    }
}

impl core::fmt::Debug for Bitmask {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Bitmask")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// A draw mask (SPICE `QMask`): restricts drawing to the set pixels of
/// `bitmap` (or the clear ones when `invert`), placed so that mask pixel
/// `pos` lines up with the top-left corner of the command's bounding box.
/// Pixels outside the bitmap are never drawn.
#[derive(Clone, Copy, Debug)]
pub struct Mask<'a> {
    /// The mask bits.
    pub bitmap: &'a Bitmask,
    /// Mask pixel corresponding to the bounding box origin.
    pub pos: Point,
    /// Draw where bits are clear instead of set (`MASK_FLAGS_INVERS`).
    pub invert: bool,
}

/// Surface pixel format (SPICE `surface_fmt`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SurfaceFormat(pub u32);

impl SurfaceFormat {
    /// Invalid.
    pub const INVALID: SurfaceFormat = SurfaceFormat(0);
    /// 1-bit alpha.
    pub const FMT_1_A: SurfaceFormat = SurfaceFormat(1);
    /// 8-bit alpha.
    pub const FMT_8_A: SurfaceFormat = SurfaceFormat(8);
    /// 16-bit `x1r5g5b5`.
    pub const FMT_16_555: SurfaceFormat = SurfaceFormat(16);
    /// 16-bit `r5g6b5`.
    pub const FMT_16_565: SurfaceFormat = SurfaceFormat(80);
    /// 32-bit `x8r8g8b8` (alpha byte ignored).
    pub const FMT_32_XRGB: SurfaceFormat = SurfaceFormat(32);
    /// 32-bit premultiplied `a8r8g8b8`.
    pub const FMT_32_ARGB: SurfaceFormat = SurfaceFormat(96);

    /// `true` for the six formats the canvas supports.
    pub const fn is_valid(self) -> bool {
        matches!(self.0, 1 | 8 | 16 | 80 | 32 | 96)
    }

    /// `true` if the alpha byte of a stored pixel is meaningful.
    pub const fn has_alpha(self) -> bool {
        matches!(self.0, 1 | 8 | 96)
    }
}

/// `alpha_flags` of an ALPHA_BLEND command.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct AlphaFlags(pub u8);

impl AlphaFlags {
    /// Treat the destination alpha byte as real alpha even on `32_xRGB`.
    pub const DEST_HAS_ALPHA: AlphaFlags = AlphaFlags(1 << 0);
    /// The source surface's alpha byte is real alpha even on `32_xRGB`
    /// (honoured by [`Canvas::alpha_source`](super::Canvas::alpha_source)).
    pub const SRC_SURFACE_HAS_ALPHA: AlphaFlags = AlphaFlags(1 << 1);

    /// `true` if all bits of `other` are set.
    pub const fn contains(self, other: AlphaFlags) -> bool {
        self.0 & other.0 == other.0
    }
}

/// `composite_flags` of a COMPOSITE command.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CompositeFlags(pub u32);

impl CompositeFlags {
    /// Component-alpha mask.
    pub const COMPONENT_ALPHA: CompositeFlags = CompositeFlags(1 << 18);
    /// A mask image is present.
    pub const HAS_MASK: CompositeFlags = CompositeFlags(1 << 19);
    /// A source transform is present.
    pub const HAS_SRC_TRANSFORM: CompositeFlags = CompositeFlags(1 << 20);
    /// A mask transform is present.
    pub const HAS_MASK_TRANSFORM: CompositeFlags = CompositeFlags(1 << 21);
    /// Treat the source as opaque (`x8r8g8b8`).
    pub const SOURCE_OPAQUE: CompositeFlags = CompositeFlags(1 << 22);
    /// Treat the mask as opaque.
    pub const MASK_OPAQUE: CompositeFlags = CompositeFlags(1 << 23);
    /// Treat the destination as opaque.
    pub const DEST_OPAQUE: CompositeFlags = CompositeFlags(1 << 24);

    /// `true` if all bits of `other` are set.
    pub const fn contains(self, other: CompositeFlags) -> bool {
        self.0 & other.0 == other.0
    }
    /// The pixman operator (bits 0..8).
    pub const fn op(self) -> u8 {
        self.0 as u8
    }
    /// The pixman source filter (bits 8..11).
    pub const fn src_filter(self) -> u8 {
        ((self.0 >> 8) & 7) as u8
    }
    /// The pixman mask filter (bits 11..14).
    pub const fn mask_filter(self) -> u8 {
        ((self.0 >> 11) & 7) as u8
    }
    /// The pixman source repeat mode (bits 14..16).
    pub const fn src_repeat(self) -> u8 {
        ((self.0 >> 14) & 3) as u8
    }
    /// The pixman mask repeat mode (bits 16..18).
    pub const fn mask_repeat(self) -> u8 {
        ((self.0 >> 16) & 3) as u8
    }
}

/// A 2×3 affine transform in 16.16 fixed point (SPICE `Transform`), mapping
/// destination to source coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Transform {
    /// Row 0, column 0.
    pub t00: i32,
    /// Row 0, column 1.
    pub t01: i32,
    /// Row 0, column 2 (translation).
    pub t02: i32,
    /// Row 1, column 0.
    pub t10: i32,
    /// Row 1, column 1.
    pub t11: i32,
    /// Row 1, column 2 (translation).
    pub t12: i32,
}

impl Transform {
    /// The identity transform.
    pub const IDENTITY: Transform = Transform {
        t00: 1 << 16,
        t01: 0,
        t02: 0,
        t10: 0,
        t11: 1 << 16,
        t12: 0,
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_basics() {
        let a = Rect::new(0, 0, 10, 10);
        let b = Rect::new(5, 5, 20, 20);
        assert_eq!(a.intersect(&b), Some(Rect::new(5, 5, 10, 10)));
        assert_eq!(a.intersect(&Rect::new(10, 0, 20, 10)), None);
        assert_eq!(a.union(&b), Rect::new(0, 0, 20, 20));
        assert!(Rect::new(5, 5, 4, 10).is_empty());
        assert_eq!(Rect::new(i32::MIN, 0, i32::MAX, 1).width(), u32::MAX as i64);
        assert_eq!(Rect::from_xywh(i32::MAX, 0, 5, 1).right, i32::MAX);
    }

    /// Exhaustively cross-check `to_rop` against the boolean meaning of the
    /// descriptor for every operator and inversion combination.
    #[test]
    fn ropd_semantics() {
        let ops = [Ropd::OP_PUT, Ropd::OP_OR, Ropd::OP_AND, Ropd::OP_XOR];
        for op in ops {
            for bits in 0..8u16 {
                let mut d = op;
                if bits & 1 != 0 {
                    d = d | Ropd::INVERS_SRC;
                }
                if bits & 2 != 0 {
                    d = d | Ropd::INVERS_DEST;
                }
                if bits & 4 != 0 {
                    d = d | Ropd::INVERS_RES;
                }
                let rop = d.to_rop(RopInput::Src, RopInput::Dest);
                for (s, t) in [(0u32, 0u32), (0, !0), (!0, 0), (!0, !0)] {
                    let si = if bits & 1 != 0 { !s } else { s };
                    let ti = if bits & 2 != 0 { !t } else { t };
                    let mut want = match op {
                        Ropd::OP_PUT => si,
                        Ropd::OP_OR => si | ti,
                        Ropd::OP_AND => si & ti,
                        _ => si ^ ti,
                    };
                    // OP_PUT ignores INVERS_DEST, as in spice-common.
                    if op == Ropd::OP_PUT && bits & 2 != 0 {
                        want = si;
                    }
                    if bits & 4 != 0 {
                        want = !want;
                    }
                    assert_eq!(rop.apply(s, t), want, "{d:?} -> {rop:?}");
                }
            }
        }
        assert_eq!(
            Ropd::OP_BLACKNESS.to_rop(RopInput::Src, RopInput::Dest),
            Rop::CLEAR
        );
        assert_eq!(
            Ropd::OP_WHITENESS.to_rop(RopInput::Src, RopInput::Dest),
            Rop::SET
        );
        assert_eq!(
            Ropd::OP_INVERS.to_rop(RopInput::Src, RopInput::Dest),
            Rop::INVERT
        );
        assert_eq!(Ropd(0).to_rop(RopInput::Src, RopInput::Dest), Rop::COPY);
        // Brush inversion only counts when the brush is an operand.
        let d = Ropd::OP_PUT | Ropd::INVERS_BRUSH;
        assert_eq!(d.to_rop(RopInput::Src, RopInput::Dest), Rop::COPY);
        assert_eq!(
            d.to_rop(RopInput::Brush, RopInput::Dest),
            Rop::COPY_INVERTED
        );
    }

    #[test]
    fn bitmask_orders() {
        let be = Bitmask::from_packed(3, 2, 1, &[0b1010_0000, 0b0100_0000], false, true).unwrap();
        assert!(be.get(0, 0) && !be.get(1, 0) && be.get(2, 0) && be.get(1, 1));
        let le = Bitmask::from_packed(3, 2, 1, &[0b0000_0101, 0b0000_0010], true, false).unwrap();
        assert!(le.get(0, 1) && le.get(2, 1) && le.get(1, 0) && !le.get(0, 0));
        assert!(Bitmask::from_packed(16, 2, 1, &[0; 4], false, true).is_err());
        assert!(Bitmask::from_packed(8, 2, 1, &[0; 1], false, true).is_err());
        assert!(Bitmask::from_packed(u32::MAX, u32::MAX, 1, &[], false, true).is_err());
        assert!(!be.get(100, 100));
    }
}
