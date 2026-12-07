//! `display` channel messages (`DisplayChannel` in `spice.proto`).
//!
//! [`DisplayMessage::parse`] turns a server → client message body into a
//! typed value; the free functions at the bottom ([`init`],
//! [`stream_report`], ...) build the client → server messages.
//!
//! # Image references
//!
//! `Image *` fields (`src_bitmap`, pattern brushes, masks, composite
//! sources) are **not** decoded here. They are exposed as [`ImagePtr`]: a
//! `u32` offset from the start of the message body that was passed to
//! [`DisplayMessage::parse`]. The offset has already been checked to lie
//! within the body (`offset <= body.len()`); the image layer decodes the
//! `Image` (descriptor + payload) found at `&body[ptr.0 as usize..]`, e.g.
//! via `ptr.resolve(&Reader::new(body))`. Nested pointers inside an image
//! (a bitmap's `Palette *`) are offsets from the same body start.
//!
//! Everything else (paths, line styles, glyph strings) is resolved and
//! bounds-checked here. Video stream payloads and glyph rasters borrow from
//! the body.

use super::OutMessage;
use crate::Result;
use crate::wire::consts::{
    AlphaFlags, CompositeFlags, DisplayMsg, DisplayMsgc, GlScanoutFlags, ImageCompression,
    ImageScaleMode, LineFlags, PathFlags, Ropd, StreamFlags, StringFlags, SurfaceFlags, SurfaceFmt,
    VideoCodecType,
};
use crate::wire::reader::Reader;
use crate::wire::types::{
    Brush, ChannelWait, Clip, DisplayBase, Head, ImagePtr, Point, Point16, PointFix, QMask, Rect,
    ResourceId, Transform,
};
use crate::wire::writer::Writer;

/// Reads a nullable `Image *` field, checking that the target offset lies
/// inside the message.
fn image_ptr(r: &mut Reader<'_>) -> Result<Option<ImagePtr>> {
    let off = r.u32()?;
    if off == 0 {
        return Ok(None);
    }
    r.at(off)?;
    Ok(Some(ImagePtr(off)))
}

/// Reads a `u32` byte count followed by that many bytes.
fn sized_bytes<'a>(r: &mut Reader<'a>) -> Result<&'a [u8]> {
    let n = r.u32()?;
    let n = r.check_count(u64::from(n), 1)?;
    r.bytes(n)
}

// ---------------------------------------------------------------------------
// Non-drawing server messages
// ---------------------------------------------------------------------------

/// `SPICE_MSG_DISPLAY_MODE` (legacy).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Mode {
    /// Horizontal resolution.
    pub x_res: u32,
    /// Vertical resolution.
    pub y_res: u32,
    /// Bits per pixel.
    pub bits: u32,
}

/// `SPICE_MSG_DISPLAY_COPY_BITS`: copy `base.bbox` from `src_pos` on the
/// same surface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CopyBits {
    /// Target surface, destination box and clip.
    pub base: DisplayBase,
    /// Top-left corner of the source area.
    pub src_pos: Point,
}

/// `SPICE_MSG_DISPLAY_STREAM_CREATE`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamCreate {
    /// Surface the stream draws on.
    pub surface_id: u32,
    /// Stream id (`< SPICE_MAX_NUM_STREAMS` for a sane server).
    pub id: u32,
    /// Stream flags.
    pub flags: StreamFlags,
    /// Video codec.
    pub codec_type: VideoCodecType,
    /// Server timestamp.
    pub stamp: u64,
    /// Encoded frame width.
    pub stream_width: u32,
    /// Encoded frame height.
    pub stream_height: u32,
    /// Source width (before scaling to `dest`).
    pub src_width: u32,
    /// Source height.
    pub src_height: u32,
    /// Destination rectangle on the surface.
    pub dest: Rect,
    /// Initial clip.
    pub clip: Clip,
}

/// `SPICE_MSG_DISPLAY_STREAM_DATA`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamData<'a> {
    /// Stream id.
    pub id: u32,
    /// Multimedia time at which the frame should be shown.
    pub multi_media_time: u32,
    /// Encoded frame.
    pub data: &'a [u8],
}

/// `SPICE_MSG_DISPLAY_STREAM_DATA_SIZED`: a frame whose size and
/// destination differ from the stream's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamDataSized<'a> {
    /// Stream id.
    pub id: u32,
    /// Multimedia time at which the frame should be shown.
    pub multi_media_time: u32,
    /// Frame width.
    pub width: u32,
    /// Frame height.
    pub height: u32,
    /// Destination rectangle on the surface.
    pub dest: Rect,
    /// Encoded frame.
    pub data: &'a [u8],
}

/// `SPICE_MSG_DISPLAY_STREAM_CLIP`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamClip {
    /// Stream id.
    pub id: u32,
    /// New clip.
    pub clip: Clip,
}

/// `SPICE_MSG_DISPLAY_SURFACE_CREATE`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SurfaceCreate {
    /// Surface id (0 is the primary surface in practice).
    pub surface_id: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Pixel format.
    pub format: SurfaceFmt,
    /// Flags (`PRIMARY`, ...).
    pub flags: SurfaceFlags,
}

/// `SPICE_MSG_DISPLAY_MONITORS_CONFIG`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MonitorsConfig {
    /// Maximum number of monitors the guest allows.
    pub max_allowed: u16,
    /// Monitor heads.
    pub heads: Vec<Head>,
}

/// `SPICE_MSG_DISPLAY_STREAM_ACTIVATE_REPORT`: start sending
/// [`stream_report`] messages for this stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct StreamActivateReport {
    /// Stream id.
    pub stream_id: u32,
    /// Report id, echoed in `STREAM_REPORT`.
    pub unique_id: u32,
    /// Maximum number of frames per report.
    pub max_window_size: u32,
    /// Maximum time between reports.
    pub timeout_ms: u32,
}

/// `SPICE_MSG_DISPLAY_GL_SCANOUT_UNIX`. The DMA-BUF fd travels out of band
/// (SCM_RIGHTS) and is not available to this client.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GlScanoutUnix {
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
    /// Stride in bytes.
    pub stride: u32,
    /// `drm_fourcc.h` format.
    pub drm_fourcc_format: u32,
    /// Flags.
    pub flags: GlScanoutFlags,
}

/// One plane of [`GlScanout2Unix`] (the fd itself is out of band).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GlPlane {
    /// Offset in the buffer.
    pub offset: u32,
    /// Stride in bytes.
    pub stride: u32,
}

/// `SPICE_MSG_DISPLAY_GL_SCANOUT2_UNIX`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GlScanout2Unix {
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
    /// `drm_fourcc.h` format.
    pub fourcc: u32,
    /// Flags.
    pub flags: GlScanoutFlags,
    /// DRM format modifier.
    pub modifier: u64,
    /// Planes.
    pub planes: Vec<GlPlane>,
}

/// `SPICE_MSG_DISPLAY_GL_DRAW`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GlDraw {
    /// X.
    pub x: u32,
    /// Y.
    pub y: u32,
    /// Width.
    pub w: u32,
    /// Height.
    pub h: u32,
}

// ---------------------------------------------------------------------------
// Drawing messages
// ---------------------------------------------------------------------------

/// `DRAW_FILL`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrawFill {
    /// Target surface, box and clip.
    pub base: DisplayBase,
    /// Fill brush.
    pub brush: Brush,
    /// Raster operation.
    pub rop: Ropd,
    /// Optional mask.
    pub mask: QMask,
}

/// `DRAW_OPAQUE`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrawOpaque {
    /// Target surface, box and clip.
    pub base: DisplayBase,
    /// Source image (NULL is allowed by the protocol).
    pub src_bitmap: Option<ImagePtr>,
    /// Source area within the image.
    pub src_area: Rect,
    /// Brush.
    pub brush: Brush,
    /// Raster operation.
    pub rop: Ropd,
    /// Scaling filter.
    pub scale_mode: ImageScaleMode,
    /// Optional mask.
    pub mask: QMask,
}

/// `DRAW_COPY` and `DRAW_BLEND` (identical layouts).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrawCopy {
    /// Target surface, box and clip.
    pub base: DisplayBase,
    /// Source image (NULL is allowed by the protocol).
    pub src_bitmap: Option<ImagePtr>,
    /// Source area within the image.
    pub src_area: Rect,
    /// Raster operation.
    pub rop: Ropd,
    /// Scaling filter.
    pub scale_mode: ImageScaleMode,
    /// Optional mask.
    pub mask: QMask,
}

/// `DRAW_BLACKNESS`, `DRAW_WHITENESS` and `DRAW_INVERS`: an operation that
/// only has a mask.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrawMasked {
    /// Target surface, box and clip.
    pub base: DisplayBase,
    /// Optional mask.
    pub mask: QMask,
}

/// `DRAW_ROP3`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrawRop3 {
    /// Target surface, box and clip.
    pub base: DisplayBase,
    /// Source image (NULL is allowed by the protocol).
    pub src_bitmap: Option<ImagePtr>,
    /// Source area within the image.
    pub src_area: Rect,
    /// Brush.
    pub brush: Brush,
    /// Ternary raster op code.
    pub rop3: u8,
    /// Scaling filter.
    pub scale_mode: ImageScaleMode,
    /// Optional mask.
    pub mask: QMask,
}

/// One `PathSegment`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathSegment {
    /// Segment flags.
    pub flags: PathFlags,
    /// Points (28.4 fixed point).
    pub points: Vec<PointFix>,
}

/// `LineAttr`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineAttr {
    /// Line flags.
    pub flags: LineFlags,
    /// Dash pattern (28.4 fixed point segment lengths). Empty unless
    /// `flags` contains `STYLED` and the style pointer is non-NULL.
    pub style: Vec<i32>,
}

/// `DRAW_STROKE`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrawStroke {
    /// Target surface, box and clip.
    pub base: DisplayBase,
    /// Path segments (resolved from the `Path *` pointer).
    pub path: Vec<PathSegment>,
    /// Line attributes.
    pub attr: LineAttr,
    /// Brush.
    pub brush: Brush,
    /// Foreground raster operation.
    pub fore_mode: Ropd,
    /// Background raster operation.
    pub back_mode: Ropd,
}

/// One raster glyph of a [`GlyphString`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RasterGlyph<'a> {
    /// Where the glyph origin is rendered.
    pub render_pos: Point,
    /// Glyph origin within the raster.
    pub glyph_origin: Point,
    /// Raster width in pixels.
    pub width: u16,
    /// Raster height in rows.
    pub height: u16,
    /// Raster data: `height` rows of `ceil(width * bpp / 8)` bytes, where
    /// bpp is [`GlyphString::bpp`].
    pub data: &'a [u8],
}

/// `String`: a run of raster glyphs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GlyphString<'a> {
    /// String flags (raster depth, row order).
    pub flags: StringFlags,
    /// Glyphs. Empty if `flags` names no raster depth.
    pub glyphs: Vec<RasterGlyph<'a>>,
}

impl GlyphString<'_> {
    /// Bits per glyph pixel selected by `flags` (1, 4 or 8), or `None` when
    /// no raster depth flag is set. Precedence follows the C demarshaller:
    /// A1, then A4, then A8.
    pub fn bpp(&self) -> Option<u32> {
        string_bpp(self.flags)
    }
}

fn string_bpp(flags: StringFlags) -> Option<u32> {
    if flags.contains(StringFlags::RASTER_A1) {
        Some(1)
    } else if flags.contains(StringFlags::RASTER_A4) {
        Some(4)
    } else if flags.contains(StringFlags::RASTER_A8) {
        Some(8)
    } else {
        None
    }
}

/// `DRAW_TEXT`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrawText<'a> {
    /// Target surface, box and clip.
    pub base: DisplayBase,
    /// Glyphs (resolved from the `String *` pointer).
    pub string: GlyphString<'a>,
    /// Background area.
    pub back_area: Rect,
    /// Foreground brush.
    pub fore_brush: Brush,
    /// Background brush.
    pub back_brush: Brush,
    /// Foreground raster operation.
    pub fore_mode: Ropd,
    /// Background raster operation.
    pub back_mode: Ropd,
}

/// `DRAW_TRANSPARENT`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrawTransparent {
    /// Target surface, box and clip.
    pub base: DisplayBase,
    /// Source image (NULL is allowed by the protocol).
    pub src_bitmap: Option<ImagePtr>,
    /// Source area within the image.
    pub src_area: Rect,
    /// Source colour treated as transparent.
    pub src_color: u32,
    /// Same colour in true-colour form.
    pub true_color: u32,
}

/// `DRAW_ALPHA_BLEND`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrawAlphaBlend {
    /// Target surface, box and clip.
    pub base: DisplayBase,
    /// Alpha flags.
    pub alpha_flags: AlphaFlags,
    /// Global alpha.
    pub alpha: u8,
    /// Source image (NULL is allowed by the protocol).
    pub src_bitmap: Option<ImagePtr>,
    /// Source area within the image.
    pub src_area: Rect,
}

/// `DRAW_COMPOSITE` (XRender-style composite).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrawComposite {
    /// Target surface, box and clip.
    pub base: DisplayBase,
    /// Operator, filters, repeat modes and presence flags.
    pub flags: CompositeFlags,
    /// Source image (NULL is allowed by the protocol).
    pub src_bitmap: Option<ImagePtr>,
    /// Mask image; present on the wire only with `HAS_MASK`.
    pub mask_bitmap: Option<ImagePtr>,
    /// Source transform; present only with `HAS_SRC_TRANSFORM`.
    pub src_transform: Option<Transform>,
    /// Mask transform; present only with `HAS_MASK_TRANSFORM`.
    pub mask_transform: Option<Transform>,
    /// Source origin.
    pub src_origin: Point16,
    /// Mask origin.
    pub mask_origin: Point16,
}

impl DrawComposite {
    /// The compositing operator (`flags & 0xff`, a `pixman_op_t`).
    pub fn op(&self) -> u8 {
        (self.flags.0 & 0xff) as u8
    }
    /// Source filter (bits 8..11).
    pub fn src_filter(&self) -> u8 {
        ((self.flags.0 >> 8) & 7) as u8
    }
    /// Mask filter (bits 11..14).
    pub fn mask_filter(&self) -> u8 {
        ((self.flags.0 >> 11) & 7) as u8
    }
    /// Source repeat mode (bits 14..16).
    pub fn src_repeat(&self) -> u8 {
        ((self.flags.0 >> 14) & 3) as u8
    }
    /// Mask repeat mode (bits 16..18).
    pub fn mask_repeat(&self) -> u8 {
        ((self.flags.0 >> 16) & 3) as u8
    }
}

/// A parsed display channel server → client message.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DisplayMessage<'a> {
    /// `MODE`.
    Mode(Mode),
    /// `MARK`: the primary surface has content worth showing.
    Mark,
    /// `RESET`.
    Reset,
    /// `COPY_BITS`.
    CopyBits(CopyBits),
    /// `INVAL_LIST`: drop these images from the pixmap cache.
    InvalList(Vec<ResourceId>),
    /// `INVAL_ALL_PIXMAPS`: wait for these channels, then clear the pixmap
    /// cache.
    InvalAllPixmaps(Vec<ChannelWait>),
    /// `INVAL_PALETTE`: drop one palette from the cache.
    InvalPalette(u64),
    /// `INVAL_ALL_PALETTES`.
    InvalAllPalettes,
    /// `STREAM_CREATE`.
    StreamCreate(StreamCreate),
    /// `STREAM_DATA`.
    StreamData(StreamData<'a>),
    /// `STREAM_CLIP`.
    StreamClip(StreamClip),
    /// `STREAM_DESTROY` (stream id).
    StreamDestroy(u32),
    /// `STREAM_DESTROY_ALL`.
    StreamDestroyAll,
    /// `DRAW_FILL`.
    DrawFill(DrawFill),
    /// `DRAW_OPAQUE`.
    DrawOpaque(DrawOpaque),
    /// `DRAW_COPY`.
    DrawCopy(DrawCopy),
    /// `DRAW_BLEND`.
    DrawBlend(DrawCopy),
    /// `DRAW_BLACKNESS`.
    DrawBlackness(DrawMasked),
    /// `DRAW_WHITENESS`.
    DrawWhiteness(DrawMasked),
    /// `DRAW_INVERS`.
    DrawInvers(DrawMasked),
    /// `DRAW_ROP3`.
    DrawRop3(DrawRop3),
    /// `DRAW_STROKE`.
    DrawStroke(DrawStroke),
    /// `DRAW_TEXT`.
    DrawText(DrawText<'a>),
    /// `DRAW_TRANSPARENT`.
    DrawTransparent(DrawTransparent),
    /// `DRAW_ALPHA_BLEND`.
    DrawAlphaBlend(DrawAlphaBlend),
    /// `SURFACE_CREATE`.
    SurfaceCreate(SurfaceCreate),
    /// `SURFACE_DESTROY` (surface id).
    SurfaceDestroy(u32),
    /// `STREAM_DATA_SIZED`.
    StreamDataSized(StreamDataSized<'a>),
    /// `MONITORS_CONFIG`.
    MonitorsConfig(MonitorsConfig),
    /// `DRAW_COMPOSITE`.
    DrawComposite(DrawComposite),
    /// `STREAM_ACTIVATE_REPORT`.
    StreamActivateReport(StreamActivateReport),
    /// `GL_SCANOUT_UNIX`.
    GlScanoutUnix(GlScanoutUnix),
    /// `GL_DRAW`.
    GlDraw(GlDraw),
    /// `QUALITY_INDICATOR` (opaque payload).
    QualityIndicator(&'a [u8]),
    /// `GL_SCANOUT2_UNIX`.
    GlScanout2Unix(GlScanout2Unix),
}

impl<'a> DisplayMessage<'a> {
    /// Parses a display message. Returns `Ok(None)` if `msg_type` is not a
    /// display channel message id.
    ///
    /// [`ImagePtr`] fields in the result are offsets into `data`; see the
    /// [module documentation](self).
    pub fn parse(msg_type: u16, data: &'a [u8]) -> Result<Option<Self>> {
        let mut r = Reader::new(data);
        let r = &mut r;
        let m = match DisplayMsg(msg_type) {
            DisplayMsg::MODE => DisplayMessage::Mode(Mode {
                x_res: r.u32()?,
                y_res: r.u32()?,
                bits: r.u32()?,
            }),
            DisplayMsg::MARK => DisplayMessage::Mark,
            DisplayMsg::RESET => DisplayMessage::Reset,
            DisplayMsg::COPY_BITS => DisplayMessage::CopyBits(CopyBits {
                base: DisplayBase::parse(r)?,
                src_pos: Point::parse(r)?,
            }),
            DisplayMsg::INVAL_LIST => {
                let n = r.u16()?;
                let n = r.check_count(u64::from(n), ResourceId::SIZE)?;
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(ResourceId::parse(r)?);
                }
                DisplayMessage::InvalList(v)
            }
            DisplayMsg::INVAL_ALL_PIXMAPS => {
                let n = r.u8()?;
                let n = r.check_count(u64::from(n), ChannelWait::SIZE)?;
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(ChannelWait::parse(r)?);
                }
                DisplayMessage::InvalAllPixmaps(v)
            }
            DisplayMsg::INVAL_PALETTE => DisplayMessage::InvalPalette(r.u64()?),
            DisplayMsg::INVAL_ALL_PALETTES => DisplayMessage::InvalAllPalettes,
            DisplayMsg::STREAM_CREATE => DisplayMessage::StreamCreate(StreamCreate {
                surface_id: r.u32()?,
                id: r.u32()?,
                flags: StreamFlags(r.u8()?),
                codec_type: VideoCodecType(r.u8()?),
                stamp: r.u64()?,
                stream_width: r.u32()?,
                stream_height: r.u32()?,
                src_width: r.u32()?,
                src_height: r.u32()?,
                dest: Rect::parse(r)?,
                clip: Clip::parse(r)?,
            }),
            DisplayMsg::STREAM_DATA => DisplayMessage::StreamData(StreamData {
                id: r.u32()?,
                multi_media_time: r.u32()?,
                data: sized_bytes(r)?,
            }),
            DisplayMsg::STREAM_CLIP => DisplayMessage::StreamClip(StreamClip {
                id: r.u32()?,
                clip: Clip::parse(r)?,
            }),
            DisplayMsg::STREAM_DESTROY => DisplayMessage::StreamDestroy(r.u32()?),
            DisplayMsg::STREAM_DESTROY_ALL => DisplayMessage::StreamDestroyAll,
            DisplayMsg::DRAW_FILL => DisplayMessage::DrawFill(DrawFill {
                base: DisplayBase::parse(r)?,
                brush: Brush::parse(r)?,
                rop: Ropd(r.u16()?),
                mask: QMask::parse(r)?,
            }),
            DisplayMsg::DRAW_OPAQUE => DisplayMessage::DrawOpaque(DrawOpaque {
                base: DisplayBase::parse(r)?,
                src_bitmap: image_ptr(r)?,
                src_area: Rect::parse(r)?,
                brush: Brush::parse(r)?,
                rop: Ropd(r.u16()?),
                scale_mode: ImageScaleMode(r.u8()?),
                mask: QMask::parse(r)?,
            }),
            DisplayMsg::DRAW_COPY => DisplayMessage::DrawCopy(parse_copy(r)?),
            DisplayMsg::DRAW_BLEND => DisplayMessage::DrawBlend(parse_copy(r)?),
            DisplayMsg::DRAW_BLACKNESS => DisplayMessage::DrawBlackness(parse_masked(r)?),
            DisplayMsg::DRAW_WHITENESS => DisplayMessage::DrawWhiteness(parse_masked(r)?),
            DisplayMsg::DRAW_INVERS => DisplayMessage::DrawInvers(parse_masked(r)?),
            DisplayMsg::DRAW_ROP3 => DisplayMessage::DrawRop3(DrawRop3 {
                base: DisplayBase::parse(r)?,
                src_bitmap: image_ptr(r)?,
                src_area: Rect::parse(r)?,
                brush: Brush::parse(r)?,
                rop3: r.u8()?,
                scale_mode: ImageScaleMode(r.u8()?),
                mask: QMask::parse(r)?,
            }),
            DisplayMsg::DRAW_STROKE => {
                let base = DisplayBase::parse(r)?;
                let mut p = r.ptr_nonnull("stroke path")?;
                let path = parse_path(&mut p)?;
                DisplayMessage::DrawStroke(DrawStroke {
                    base,
                    path,
                    attr: parse_line_attr(r)?,
                    brush: Brush::parse(r)?,
                    fore_mode: Ropd(r.u16()?),
                    back_mode: Ropd(r.u16()?),
                })
            }
            DisplayMsg::DRAW_TEXT => {
                let base = DisplayBase::parse(r)?;
                let mut s = r.ptr_nonnull("text string")?;
                let string = parse_string(&mut s)?;
                DisplayMessage::DrawText(DrawText {
                    base,
                    string,
                    back_area: Rect::parse(r)?,
                    fore_brush: Brush::parse(r)?,
                    back_brush: Brush::parse(r)?,
                    fore_mode: Ropd(r.u16()?),
                    back_mode: Ropd(r.u16()?),
                })
            }
            DisplayMsg::DRAW_TRANSPARENT => DisplayMessage::DrawTransparent(DrawTransparent {
                base: DisplayBase::parse(r)?,
                src_bitmap: image_ptr(r)?,
                src_area: Rect::parse(r)?,
                src_color: r.u32()?,
                true_color: r.u32()?,
            }),
            DisplayMsg::DRAW_ALPHA_BLEND => DisplayMessage::DrawAlphaBlend(DrawAlphaBlend {
                base: DisplayBase::parse(r)?,
                alpha_flags: AlphaFlags(r.u8()?),
                alpha: r.u8()?,
                src_bitmap: image_ptr(r)?,
                src_area: Rect::parse(r)?,
            }),
            DisplayMsg::SURFACE_CREATE => DisplayMessage::SurfaceCreate(SurfaceCreate {
                surface_id: r.u32()?,
                width: r.u32()?,
                height: r.u32()?,
                format: SurfaceFmt(r.u32()?),
                flags: SurfaceFlags(r.u32()?),
            }),
            DisplayMsg::SURFACE_DESTROY => DisplayMessage::SurfaceDestroy(r.u32()?),
            DisplayMsg::STREAM_DATA_SIZED => DisplayMessage::StreamDataSized(StreamDataSized {
                id: r.u32()?,
                multi_media_time: r.u32()?,
                width: r.u32()?,
                height: r.u32()?,
                dest: Rect::parse(r)?,
                data: sized_bytes(r)?,
            }),
            DisplayMsg::MONITORS_CONFIG => {
                let n = r.u16()?;
                let max_allowed = r.u16()?;
                let n = r.check_count(u64::from(n), Head::SIZE)?;
                let mut heads = Vec::with_capacity(n);
                for _ in 0..n {
                    heads.push(Head::parse(r)?);
                }
                DisplayMessage::MonitorsConfig(MonitorsConfig { max_allowed, heads })
            }
            DisplayMsg::DRAW_COMPOSITE => DisplayMessage::DrawComposite(parse_composite(r)?),
            DisplayMsg::STREAM_ACTIVATE_REPORT => {
                DisplayMessage::StreamActivateReport(StreamActivateReport {
                    stream_id: r.u32()?,
                    unique_id: r.u32()?,
                    max_window_size: r.u32()?,
                    timeout_ms: r.u32()?,
                })
            }
            // `unix_fd drm_dma_buf_fd` occupies no bytes on the wire.
            DisplayMsg::GL_SCANOUT_UNIX => DisplayMessage::GlScanoutUnix(GlScanoutUnix {
                width: r.u32()?,
                height: r.u32()?,
                stride: r.u32()?,
                drm_fourcc_format: r.u32()?,
                flags: GlScanoutFlags(r.u32()?),
            }),
            DisplayMsg::GL_DRAW => DisplayMessage::GlDraw(GlDraw {
                x: r.u32()?,
                y: r.u32()?,
                w: r.u32()?,
                h: r.u32()?,
            }),
            DisplayMsg::QUALITY_INDICATOR => DisplayMessage::QualityIndicator(data),
            DisplayMsg::GL_SCANOUT2_UNIX => {
                let width = r.u32()?;
                let height = r.u32()?;
                let fourcc = r.u32()?;
                let flags = GlScanoutFlags(r.u32()?);
                let n = r.u8()?;
                let modifier = r.u64()?;
                // Each plane: fd (0 bytes on the wire), offset, stride.
                let n = r.check_count(u64::from(n), 8)?;
                let mut planes = Vec::with_capacity(n);
                for _ in 0..n {
                    planes.push(GlPlane {
                        offset: r.u32()?,
                        stride: r.u32()?,
                    });
                }
                DisplayMessage::GlScanout2Unix(GlScanout2Unix {
                    width,
                    height,
                    fourcc,
                    flags,
                    modifier,
                    planes,
                })
            }
            _ => return Ok(None),
        };
        Ok(Some(m))
    }

    /// The message type id of this message.
    pub fn msg_type(&self) -> DisplayMsg {
        match self {
            DisplayMessage::Mode(_) => DisplayMsg::MODE,
            DisplayMessage::Mark => DisplayMsg::MARK,
            DisplayMessage::Reset => DisplayMsg::RESET,
            DisplayMessage::CopyBits(_) => DisplayMsg::COPY_BITS,
            DisplayMessage::InvalList(_) => DisplayMsg::INVAL_LIST,
            DisplayMessage::InvalAllPixmaps(_) => DisplayMsg::INVAL_ALL_PIXMAPS,
            DisplayMessage::InvalPalette(_) => DisplayMsg::INVAL_PALETTE,
            DisplayMessage::InvalAllPalettes => DisplayMsg::INVAL_ALL_PALETTES,
            DisplayMessage::StreamCreate(_) => DisplayMsg::STREAM_CREATE,
            DisplayMessage::StreamData(_) => DisplayMsg::STREAM_DATA,
            DisplayMessage::StreamClip(_) => DisplayMsg::STREAM_CLIP,
            DisplayMessage::StreamDestroy(_) => DisplayMsg::STREAM_DESTROY,
            DisplayMessage::StreamDestroyAll => DisplayMsg::STREAM_DESTROY_ALL,
            DisplayMessage::DrawFill(_) => DisplayMsg::DRAW_FILL,
            DisplayMessage::DrawOpaque(_) => DisplayMsg::DRAW_OPAQUE,
            DisplayMessage::DrawCopy(_) => DisplayMsg::DRAW_COPY,
            DisplayMessage::DrawBlend(_) => DisplayMsg::DRAW_BLEND,
            DisplayMessage::DrawBlackness(_) => DisplayMsg::DRAW_BLACKNESS,
            DisplayMessage::DrawWhiteness(_) => DisplayMsg::DRAW_WHITENESS,
            DisplayMessage::DrawInvers(_) => DisplayMsg::DRAW_INVERS,
            DisplayMessage::DrawRop3(_) => DisplayMsg::DRAW_ROP3,
            DisplayMessage::DrawStroke(_) => DisplayMsg::DRAW_STROKE,
            DisplayMessage::DrawText(_) => DisplayMsg::DRAW_TEXT,
            DisplayMessage::DrawTransparent(_) => DisplayMsg::DRAW_TRANSPARENT,
            DisplayMessage::DrawAlphaBlend(_) => DisplayMsg::DRAW_ALPHA_BLEND,
            DisplayMessage::SurfaceCreate(_) => DisplayMsg::SURFACE_CREATE,
            DisplayMessage::SurfaceDestroy(_) => DisplayMsg::SURFACE_DESTROY,
            DisplayMessage::StreamDataSized(_) => DisplayMsg::STREAM_DATA_SIZED,
            DisplayMessage::MonitorsConfig(_) => DisplayMsg::MONITORS_CONFIG,
            DisplayMessage::DrawComposite(_) => DisplayMsg::DRAW_COMPOSITE,
            DisplayMessage::StreamActivateReport(_) => DisplayMsg::STREAM_ACTIVATE_REPORT,
            DisplayMessage::GlScanoutUnix(_) => DisplayMsg::GL_SCANOUT_UNIX,
            DisplayMessage::GlDraw(_) => DisplayMsg::GL_DRAW,
            DisplayMessage::QualityIndicator(_) => DisplayMsg::QUALITY_INDICATOR,
            DisplayMessage::GlScanout2Unix(_) => DisplayMsg::GL_SCANOUT2_UNIX,
        }
    }

    /// The `DisplayBase` (surface, bounding box, clip) of a drawing command
    /// (including `COPY_BITS`), or `None` for other messages.
    pub fn base(&self) -> Option<&DisplayBase> {
        Some(match self {
            DisplayMessage::CopyBits(m) => &m.base,
            DisplayMessage::DrawFill(m) => &m.base,
            DisplayMessage::DrawOpaque(m) => &m.base,
            DisplayMessage::DrawCopy(m) | DisplayMessage::DrawBlend(m) => &m.base,
            DisplayMessage::DrawBlackness(m)
            | DisplayMessage::DrawWhiteness(m)
            | DisplayMessage::DrawInvers(m) => &m.base,
            DisplayMessage::DrawRop3(m) => &m.base,
            DisplayMessage::DrawStroke(m) => &m.base,
            DisplayMessage::DrawText(m) => &m.base,
            DisplayMessage::DrawTransparent(m) => &m.base,
            DisplayMessage::DrawAlphaBlend(m) => &m.base,
            DisplayMessage::DrawComposite(m) => &m.base,
            _ => return None,
        })
    }
}

fn parse_copy(r: &mut Reader<'_>) -> Result<DrawCopy> {
    Ok(DrawCopy {
        base: DisplayBase::parse(r)?,
        src_bitmap: image_ptr(r)?,
        src_area: Rect::parse(r)?,
        rop: Ropd(r.u16()?),
        scale_mode: ImageScaleMode(r.u8()?),
        mask: QMask::parse(r)?,
    })
}

fn parse_masked(r: &mut Reader<'_>) -> Result<DrawMasked> {
    Ok(DrawMasked {
        base: DisplayBase::parse(r)?,
        mask: QMask::parse(r)?,
    })
}

fn parse_composite(r: &mut Reader<'_>) -> Result<DrawComposite> {
    let base = DisplayBase::parse(r)?;
    let flags = CompositeFlags(r.u32()?);
    let src_bitmap = image_ptr(r)?;
    let mask_bitmap = if flags.contains(CompositeFlags::HAS_MASK) {
        image_ptr(r)?
    } else {
        None
    };
    let src_transform = if flags.contains(CompositeFlags::HAS_SRC_TRANSFORM) {
        Some(Transform::parse(r)?)
    } else {
        None
    };
    let mask_transform = if flags.contains(CompositeFlags::HAS_MASK_TRANSFORM) {
        Some(Transform::parse(r)?)
    } else {
        None
    };
    Ok(DrawComposite {
        base,
        flags,
        src_bitmap,
        mask_bitmap,
        src_transform,
        mask_transform,
        src_origin: Point16::parse(r)?,
        mask_origin: Point16::parse(r)?,
    })
}

/// `Path`: `num_segments` then the segments, laid out back to back (the
/// `@ptr_array` attribute only affects the C in-memory form).
fn parse_path(r: &mut Reader<'_>) -> Result<Vec<PathSegment>> {
    let n = r.u32()?;
    // A segment is at least flags (1) + count (4).
    let n = r.check_count(u64::from(n), 5)?;
    let mut segs = Vec::with_capacity(n);
    for _ in 0..n {
        let flags = PathFlags(r.u8()?);
        let count = r.u32()?;
        let count = r.check_count(u64::from(count), 8)?;
        let mut points = Vec::with_capacity(count);
        for _ in 0..count {
            points.push(PointFix::parse(r)?);
        }
        segs.push(PathSegment { flags, points });
    }
    Ok(segs)
}

/// `LineAttr`: `flags`, then (only if `STYLED`) `style_nseg` and a pointer
/// to `style_nseg` fixed-point values.
fn parse_line_attr(r: &mut Reader<'_>) -> Result<LineAttr> {
    let flags = LineFlags(r.u8()?);
    let mut style = Vec::new();
    if flags.contains(LineFlags::STYLED) {
        let nseg = r.u8()?;
        if let Some(mut s) = r.ptr()? {
            let n = s.check_count(u64::from(nseg), 4)?;
            style.reserve_exact(n);
            for _ in 0..n {
                style.push(s.i32()?);
            }
        }
    }
    Ok(LineAttr { flags, style })
}

/// `String`: `length`, `flags`, then `length` raster glyphs back to back
/// whose raster size depends on the depth selected by `flags`.
fn parse_string<'a>(r: &mut Reader<'a>) -> Result<GlyphString<'a>> {
    let length = r.u16()?;
    let flags = StringFlags(r.u8()?);
    let Some(bpp) = string_bpp(flags) else {
        return Ok(GlyphString {
            flags,
            glyphs: Vec::new(),
        });
    };
    // A glyph header is 2 points + 2 × u16 = 20 bytes.
    let n = r.check_count(u64::from(length), 20)?;
    let mut glyphs = Vec::with_capacity(n);
    for _ in 0..n {
        let render_pos = Point::parse(r)?;
        let glyph_origin = Point::parse(r)?;
        let width = r.u16()?;
        let height = r.u16()?;
        let row = (u64::from(bpp) * u64::from(width)).div_ceil(8);
        let size = r.check_count(row * u64::from(height), 1)?;
        glyphs.push(RasterGlyph {
            render_pos,
            glyph_origin,
            width,
            height,
            data: r.bytes(size)?,
        });
    }
    Ok(GlyphString { flags, glyphs })
}

// ---------------------------------------------------------------------------
// Client → server builders
// ---------------------------------------------------------------------------

/// Body of `SPICE_MSGC_DISPLAY_INIT`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DisplayInit {
    /// Pixmap cache id.
    pub pixmap_cache_id: u8,
    /// Pixmap cache size, in pixels.
    pub pixmap_cache_size: i64,
    /// GLZ dictionary id.
    pub glz_dictionary_id: u8,
    /// GLZ dictionary window size, in pixels.
    pub glz_dictionary_window_size: i32,
}

/// Builds `INIT`.
pub fn init(m: &DisplayInit) -> OutMessage {
    let mut w = Writer::with_capacity(14);
    w.u8(m.pixmap_cache_id)
        .i64(m.pixmap_cache_size)
        .u8(m.glz_dictionary_id)
        .i32(m.glz_dictionary_window_size);
    OutMessage::new(DisplayMsgc::INIT, w.into_vec())
}

/// Body of `SPICE_MSGC_DISPLAY_STREAM_REPORT`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct StreamReport {
    /// Stream id.
    pub stream_id: u32,
    /// `unique_id` from `STREAM_ACTIVATE_REPORT`.
    pub unique_id: u32,
    /// mm_time of the first frame in the report.
    pub start_frame_mm_time: u32,
    /// mm_time of the last frame in the report.
    pub end_frame_mm_time: u32,
    /// Frames received. `0` together with `num_drops == u32::MAX` means
    /// "this stream cannot be decoded" (see [`StreamReport::unsupported`]).
    pub num_frames: u32,
    /// Frames dropped because they arrived late.
    pub num_drops: u32,
    /// `end_frame_mm_time - client mm_time`.
    pub last_frame_delay: i32,
    /// Audio playback latency, or `u32::MAX` if there is no playback.
    pub audio_delay: u32,
}

impl StreamReport {
    /// A report telling the server the stream cannot be decoded.
    pub fn unsupported(stream_id: u32, unique_id: u32) -> Self {
        StreamReport {
            stream_id,
            unique_id,
            num_frames: 0,
            num_drops: u32::MAX,
            audio_delay: u32::MAX,
            ..Default::default()
        }
    }
}

/// Builds `STREAM_REPORT`.
pub fn stream_report(m: &StreamReport) -> OutMessage {
    let mut w = Writer::with_capacity(32);
    w.u32(m.stream_id)
        .u32(m.unique_id)
        .u32(m.start_frame_mm_time)
        .u32(m.end_frame_mm_time)
        .u32(m.num_frames)
        .u32(m.num_drops)
        .i32(m.last_frame_delay)
        .u32(m.audio_delay);
    OutMessage::new(DisplayMsgc::STREAM_REPORT, w.into_vec())
}

/// Builds `PREFERRED_COMPRESSION`.
pub fn preferred_compression(c: ImageCompression) -> OutMessage {
    OutMessage::new(DisplayMsgc::PREFERRED_COMPRESSION, vec![c.0])
}

/// Builds `GL_DRAW_DONE`.
pub fn gl_draw_done() -> OutMessage {
    OutMessage::empty(DisplayMsgc::GL_DRAW_DONE)
}

/// Builds `PREFERRED_VIDEO_CODEC_TYPE`, most preferred first. The count
/// field is a `u8`, so at most 255 codecs are sent.
pub fn preferred_video_codec_type(codecs: &[VideoCodecType]) -> OutMessage {
    let codecs = &codecs[..codecs.len().min(u8::MAX as usize)];
    let mut w = Writer::with_capacity(1 + codecs.len());
    w.u8(codecs.len() as u8);
    for c in codecs {
        w.u8(c.0);
    }
    OutMessage::new(DisplayMsgc::PREFERRED_VIDEO_CODEC_TYPE, w.into_vec())
}
