//! Shared wire structures from `spice.proto` (`Point`, `Rect`, `Clip`,
//! `Brush`, `QMask`, `DisplayBase`, ...).
//!
//! `Image *` pointer fields are kept as raw offsets ([`ImagePtr`]) from the
//! message start; resolve them with [`Reader::at`] when decoding the image.

use super::consts::{BrushType, ClipType, ImageFlags, ImageType, MaskFlags};
use super::reader::Reader;
use super::writer::Writer;
use crate::{Error, Result};

/// Upper bound on the number of clip rectangles accepted in one message.
///
/// The count is also bounded by the message size; this only keeps a single
/// clip from producing a pathologically long list.
pub const MAX_CLIP_RECTS: usize = 1 << 16;

/// A non-NULL `Image *` pointer: an offset from the start of the message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImagePtr(pub u32);

impl ImagePtr {
    fn read(r: &mut Reader<'_>) -> Result<Option<ImagePtr>> {
        let off = r.u32()?;
        if off == 0 {
            return Ok(None);
        }
        // Validate eagerly so later resolution cannot fail on bounds.
        r.at(off)?;
        Ok(Some(ImagePtr(off)))
    }

    /// Returns a reader over the message positioned at the image.
    pub fn resolve<'a>(self, msg: &Reader<'a>) -> Result<Reader<'a>> {
        msg.at(self.0)
    }
}

/// `Point`: two `int32`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Point {
    /// X.
    pub x: i32,
    /// Y.
    pub y: i32,
}

impl Point {
    /// Wire size in bytes.
    pub const SIZE: usize = 8;

    /// Parses a `Point`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Point {
            x: r.i32()?,
            y: r.i32()?,
        })
    }

    /// Serializes a `Point`.
    pub fn write(&self, w: &mut Writer) {
        w.i32(self.x).i32(self.y);
    }
}

/// `Point16`: two `int16`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Point16 {
    /// X.
    pub x: i16,
    /// Y.
    pub y: i16,
}

impl Point16 {
    /// Wire size in bytes.
    pub const SIZE: usize = 4;

    /// Parses a `Point16`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Point16 {
            x: r.i16()?,
            y: r.i16()?,
        })
    }

    /// Serializes a `Point16`.
    pub fn write(&self, w: &mut Writer) {
        w.i16(self.x).i16(self.y);
    }
}

/// `PointFix`: two 28.4 fixed-point `int32`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PointFix {
    /// X in 28.4 fixed point.
    pub x: i32,
    /// Y in 28.4 fixed point.
    pub y: i32,
}

impl PointFix {
    /// Parses a `PointFix`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        Ok(PointFix {
            x: r.i32()?,
            y: r.i32()?,
        })
    }
}

/// `Rect`: `top, left, bottom, right` (in that wire order), exclusive
/// bottom/right.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    /// Top edge.
    pub top: i32,
    /// Left edge.
    pub left: i32,
    /// Bottom edge (exclusive).
    pub bottom: i32,
    /// Right edge (exclusive).
    pub right: i32,
}

impl Rect {
    /// Wire size in bytes.
    pub const SIZE: usize = 16;

    /// Parses a `Rect`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Rect {
            top: r.i32()?,
            left: r.i32()?,
            bottom: r.i32()?,
            right: r.i32()?,
        })
    }

    /// Serializes a `Rect`.
    pub fn write(&self, w: &mut Writer) {
        w.i32(self.top)
            .i32(self.left)
            .i32(self.bottom)
            .i32(self.right);
    }

    /// Width, or 0 if the rectangle is empty or inverted.
    pub fn width(&self) -> u32 {
        (i64::from(self.right) - i64::from(self.left)).clamp(0, u32::MAX as i64) as u32
    }

    /// Height, or 0 if the rectangle is empty or inverted.
    pub fn height(&self) -> u32 {
        (i64::from(self.bottom) - i64::from(self.top)).clamp(0, u32::MAX as i64) as u32
    }

    /// `true` if the rectangle covers no pixel.
    pub fn is_empty(&self) -> bool {
        self.width() == 0 || self.height() == 0
    }
}

/// `Transform`: a 2x3 matrix of 16.16 fixed-point values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Transform {
    /// `t00, t01, t02, t10, t11, t12`.
    pub t: [u32; 6],
}

impl Transform {
    /// Parses a `Transform`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        let mut t = [0u32; 6];
        for v in &mut t {
            *v = r.u32()?;
        }
        Ok(Transform { t })
    }
}

/// `Clip`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Clip {
    /// No clipping.
    #[default]
    None,
    /// Clip to the union of these rectangles.
    Rects(Vec<Rect>),
}

impl Clip {
    /// Parses a `Clip`. An unknown clip type is a protocol error because
    /// what follows it cannot be located.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        match ClipType(r.u8()?) {
            ClipType::NONE => Ok(Clip::None),
            ClipType::RECTS => {
                let n = r.u32()?;
                let n = r.check_count(u64::from(n), Rect::SIZE)?;
                if n > MAX_CLIP_RECTS {
                    return Err(Error::protocol(format!("{n} clip rectangles")));
                }
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(Rect::parse(r)?);
                }
                Ok(Clip::Rects(v))
            }
            t => Err(Error::protocol(format!("unknown clip type {}", t.0))),
        }
    }
}

/// `DisplayBase`: the header of every drawing command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisplayBase {
    /// Target surface.
    pub surface_id: u32,
    /// Bounding box of the operation.
    pub bbox: Rect,
    /// Clip.
    pub clip: Clip,
}

impl DisplayBase {
    /// Parses a `DisplayBase`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        Ok(DisplayBase {
            surface_id: r.u32()?,
            bbox: Rect::parse(r)?,
            clip: Clip::parse(r)?,
        })
    }
}

/// `Pattern`: an image tiled from `pos`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pattern {
    /// The pattern image.
    pub image: ImagePtr,
    /// Pattern origin.
    pub pos: Point,
}

impl Pattern {
    /// Parses a `Pattern` (the image pointer must be non-NULL).
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        let image =
            ImagePtr::read(r)?.ok_or_else(|| Error::protocol("NULL pattern image pointer"))?;
        Ok(Pattern {
            image,
            pos: Point::parse(r)?,
        })
    }
}

/// `Brush`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Brush {
    /// No brush.
    #[default]
    None,
    /// Solid colour (native surface pixel value).
    Solid(u32),
    /// Image pattern.
    Pattern(Pattern),
}

impl Brush {
    /// Parses a `Brush`. Unknown brush types are a protocol error.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        match BrushType(r.u8()?) {
            BrushType::NONE => Ok(Brush::None),
            BrushType::SOLID => Ok(Brush::Solid(r.u32()?)),
            BrushType::PATTERN => Ok(Brush::Pattern(Pattern::parse(r)?)),
            t => Err(Error::protocol(format!("unknown brush type {}", t.0))),
        }
    }
}

/// `QMask`: an optional 1-bpp mask image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QMask {
    /// Mask flags.
    pub flags: MaskFlags,
    /// Mask origin.
    pub pos: Point,
    /// The mask image, if any.
    pub bitmap: Option<ImagePtr>,
}

impl QMask {
    /// Parses a `QMask`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        Ok(QMask {
            flags: MaskFlags(r.u8()?),
            pos: Point::parse(r)?,
            bitmap: ImagePtr::read(r)?,
        })
    }
}

/// `ImageDescriptor`: the common header of every `Image`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageDescriptor {
    /// Cache id.
    pub id: u64,
    /// Encoding.
    pub image_type: ImageType,
    /// Cache flags.
    pub flags: ImageFlags,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl ImageDescriptor {
    /// Wire size in bytes.
    pub const SIZE: usize = 18;

    /// Parses an `ImageDescriptor`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        Ok(ImageDescriptor {
            id: r.u64()?,
            image_type: ImageType(r.u8()?),
            flags: ImageFlags(r.u8()?),
            width: r.u32()?,
            height: r.u32()?,
        })
    }
}

/// `Palette`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Palette {
    /// Cache id.
    pub unique: u64,
    /// Entries (native 32-bit pixel values).
    pub ents: Vec<u32>,
}

impl Palette {
    /// Parses a `Palette`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        let unique = r.u64()?;
        let n = r.u16()?;
        let n = r.check_count(u64::from(n), 4)?;
        let mut ents = Vec::with_capacity(n);
        for _ in 0..n {
            ents.push(r.u32()?);
        }
        Ok(Palette { unique, ents })
    }
}

/// `ResourceID` (entries of `DISPLAY_INVAL_LIST`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ResourceId {
    /// `SpiceResourceType`.
    pub resource_type: u8,
    /// Resource id.
    pub id: u64,
}

impl ResourceId {
    /// Wire size in bytes.
    pub const SIZE: usize = 9;

    /// Parses a `ResourceID`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        Ok(ResourceId {
            resource_type: r.u8()?,
            id: r.u64()?,
        })
    }
}

/// `ChannelWait` / `WaitForChannel`: wait until the given channel has
/// processed the message with `message_serial`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ChannelWait {
    /// Channel type.
    pub channel_type: u8,
    /// Channel id.
    pub channel_id: u8,
    /// Serial to wait for.
    pub message_serial: u64,
}

impl ChannelWait {
    /// Wire size in bytes.
    pub const SIZE: usize = 10;

    /// Parses a `ChannelWait`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        Ok(ChannelWait {
            channel_type: r.u8()?,
            channel_id: r.u8()?,
            message_serial: r.u64()?,
        })
    }
}

/// `ChannelId` (entries of `MAIN_CHANNELS_LIST`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ChannelId {
    /// Channel type.
    pub channel_type: u8,
    /// Channel id.
    pub id: u8,
}

impl ChannelId {
    /// Wire size in bytes.
    pub const SIZE: usize = 2;

    /// Parses a `ChannelId`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        Ok(ChannelId {
            channel_type: r.u8()?,
            id: r.u8()?,
        })
    }
}

/// `Head` (entries of `DISPLAY_MONITORS_CONFIG`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Head {
    /// Monitor id.
    pub monitor_id: u32,
    /// Surface id.
    pub surface_id: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
    /// X offset.
    pub x: u32,
    /// Y offset.
    pub y: u32,
    /// Flags.
    pub flags: u32,
}

impl Head {
    /// Wire size in bytes.
    pub const SIZE: usize = 28;

    /// Parses a `Head`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Head {
            monitor_id: r.u32()?,
            surface_id: r.u32()?,
            width: r.u32()?,
            height: r.u32()?,
            x: r.u32()?,
            y: r.u32()?,
            flags: r.u32()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::consts::Ropd;

    fn rect_bytes(w: &mut Writer, t: i32, l: i32, b: i32, r: i32) {
        Rect {
            top: t,
            left: l,
            bottom: b,
            right: r,
        }
        .write(w);
    }

    #[test]
    fn display_base_with_clip_rects() {
        let mut w = Writer::new();
        w.u32(7);
        rect_bytes(&mut w, 1, 2, 3, 4);
        w.u8(1).u32(2);
        rect_bytes(&mut w, 0, 0, 10, 10);
        rect_bytes(&mut w, 5, 5, 6, 6);
        let buf = w.into_vec();
        let mut r = Reader::new(&buf);
        let b = DisplayBase::parse(&mut r).unwrap();
        assert_eq!(b.surface_id, 7);
        assert_eq!(
            b.bbox,
            Rect {
                top: 1,
                left: 2,
                bottom: 3,
                right: 4
            }
        );
        match b.clip {
            Clip::Rects(v) => assert_eq!(v.len(), 2),
            _ => panic!("expected rects"),
        }
        assert!(r.is_empty());
    }

    #[test]
    fn clip_lying_count_errors() {
        let mut w = Writer::new();
        w.u8(1).u32(u32::MAX);
        let buf = w.into_vec();
        assert!(Clip::parse(&mut Reader::new(&buf)).is_err());
        assert!(Clip::parse(&mut Reader::new(&[9])).is_err());
        assert_eq!(Clip::parse(&mut Reader::new(&[0])).unwrap(), Clip::None);
    }

    #[test]
    fn brush_and_mask_pointers() {
        // [brush: PATTERN, ptr=28, pos][qmask flags, pos, ptr=0][ropd][image]
        let mut w = Writer::new();
        w.u8(2).u32(28).i32(3).i32(4);
        w.u8(1).i32(0).i32(0).u32(0);
        w.u16(Ropd::OP_PUT.0);
        w.u8(0xaa);
        let buf = w.into_vec();
        let mut r = Reader::new(&buf);
        let brush = Brush::parse(&mut r).unwrap();
        let Brush::Pattern(p) = brush else {
            panic!("expected pattern")
        };
        assert_eq!(p.pos, Point { x: 3, y: 4 });
        assert_eq!(p.image.resolve(&r).unwrap().u8().unwrap(), 0xaa);
        let m = QMask::parse(&mut r).unwrap();
        assert!(m.flags.contains(MaskFlags::INVERS));
        assert_eq!(m.bitmap, None);
        assert_eq!(Ropd(r.u16().unwrap()), Ropd::OP_PUT);

        // Pattern pointing outside the message.
        let mut w = Writer::new();
        w.u8(2).u32(1000).i32(0).i32(0);
        let buf = w.into_vec();
        assert!(Brush::parse(&mut Reader::new(&buf)).is_err());
        // NULL pattern.
        let mut w = Writer::new();
        w.u8(2).u32(0).i32(0).i32(0);
        let buf = w.into_vec();
        assert!(Brush::parse(&mut Reader::new(&buf)).is_err());
        // Solid.
        let buf = [1, 0x11, 0x22, 0x33, 0x44];
        assert_eq!(
            Brush::parse(&mut Reader::new(&buf)).unwrap(),
            Brush::Solid(0x4433_2211)
        );
    }

    #[test]
    fn rect_dims_saturate() {
        let r = Rect {
            top: 10,
            left: i32::MIN,
            bottom: 0,
            right: i32::MAX,
        };
        assert_eq!(r.width(), u32::MAX);
        assert_eq!(r.height(), 0);
        assert!(r.is_empty());
    }
}
