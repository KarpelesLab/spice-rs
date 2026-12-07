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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::consts::{MaskFlags, ResourceType};
    use crate::wire::types::Pattern;

    const R1: Rect = Rect {
        top: 1,
        left: 2,
        bottom: 30,
        right: 40,
    };
    const R2: Rect = Rect {
        top: 5,
        left: 6,
        bottom: 7,
        right: 8,
    };

    fn parse(t: DisplayMsg, b: &[u8]) -> DisplayMessage<'_> {
        DisplayMessage::parse(t.0, b)
            .expect("parse ok")
            .expect("known id")
    }

    /// `DisplayBase` with surface 1, box `R1` and the given clip.
    fn base(w: &mut Writer, clip: Option<&[Rect]>) {
        w.u32(1);
        R1.write(w);
        match clip {
            None => {
                w.u8(0);
            }
            Some(rs) => {
                w.u8(1).u32(rs.len() as u32);
                for r in rs {
                    r.write(w);
                }
            }
        }
    }

    fn base_val(clip: Option<&[Rect]>) -> DisplayBase {
        DisplayBase {
            surface_id: 1,
            bbox: R1,
            clip: clip.map_or(Clip::None, |c| Clip::Rects(c.to_vec())),
        }
    }

    /// A `QMask` without bitmap.
    fn no_mask(w: &mut Writer) {
        w.u8(0).i32(0).i32(0).u32(0);
    }

    /// Writes a placeholder pointer and returns its position for patching.
    fn ptr_slot(w: &mut Writer) -> usize {
        let at = w.len();
        w.u32(0);
        at
    }

    /// Points the slot at the current end and appends a fake image.
    fn fake_image(w: &mut Writer, slot: usize, tag: u8) {
        let off = w.len() as u32;
        w.patch_u32(slot, off);
        w.bytes(&[tag; 18]);
    }

    fn transform_bytes(w: &mut Writer, base: u32) {
        for i in 0..6 {
            w.u32(base + i);
        }
    }

    /// One golden body per message type; `strict` means the body has no
    /// pointer targets or opaque tail, so every strict prefix must fail.
    struct Golden {
        t: DisplayMsg,
        body: Vec<u8>,
        strict: bool,
    }

    fn g(t: DisplayMsg, w: Writer, strict: bool) -> Golden {
        Golden {
            t,
            body: w.into_vec(),
            strict,
        }
    }

    fn golden_fill() -> Writer {
        // base (no clip) | brush PATTERN(ptr, pos) | ropd | qmask(flags, pos, ptr) | images
        let mut w = Writer::new();
        base(&mut w, None);
        w.u8(2);
        let pat = ptr_slot(&mut w);
        w.i32(-3).i32(4);
        w.u16(Ropd::OP_XOR.0);
        w.u8(1).i32(9).i32(10);
        let mask = ptr_slot(&mut w);
        fake_image(&mut w, pat, 0xa1);
        fake_image(&mut w, mask, 0xa2);
        w
    }

    fn golden_copy() -> Writer {
        let mut w = Writer::new();
        base(&mut w, Some(&[R2]));
        let src = ptr_slot(&mut w);
        R2.write(&mut w);
        w.u16(Ropd::OP_PUT.0).u8(ImageScaleMode::NEAREST.0);
        no_mask(&mut w);
        fake_image(&mut w, src, 0xc0);
        w
    }

    fn golden_stroke() -> Writer {
        // base | path ptr | line attr (STYLED, nseg=2, style ptr) | brush SOLID | modes
        // | path: 2 segments | style: 2 × fixed
        let mut w = Writer::new();
        base(&mut w, None);
        let path = ptr_slot(&mut w);
        w.u8(LineFlags::STYLED.0).u8(2);
        let style = ptr_slot(&mut w);
        w.u8(1).u32(0x00ff_00ff);
        w.u16(Ropd::OP_PUT.0).u16(Ropd::OP_OR.0);
        let off = w.len() as u32;
        w.patch_u32(path, off);
        w.u32(2);
        w.u8((PathFlags::BEGIN | PathFlags::BEZIER).0).u32(3);
        for i in 0..3 {
            w.i32(i * 16).i32(i * 32);
        }
        w.u8((PathFlags::END | PathFlags::CLOSE).0).u32(0);
        let off = w.len() as u32;
        w.patch_u32(style, off);
        w.i32(0x40).i32(0x20);
        w
    }

    fn golden_text() -> Writer {
        // base | string ptr | back_area | fore brush SOLID | back brush NONE | modes
        // | string: 2 A1 glyphs (9x2 → 2 bytes/row, 3x1 → 1 byte)
        let mut w = Writer::new();
        base(&mut w, None);
        let s = ptr_slot(&mut w);
        R2.write(&mut w);
        w.u8(1).u32(0xffff_ffff);
        w.u8(0);
        w.u16(Ropd::OP_PUT.0).u16(0);
        let off = w.len() as u32;
        w.patch_u32(s, off);
        w.u16(2)
            .u8((StringFlags::RASTER_A1 | StringFlags::RASTER_TOP_DOWN).0);
        w.i32(10).i32(20).i32(0).i32(-2).u16(9).u16(2);
        w.bytes(&[1, 2, 3, 4]);
        w.i32(19).i32(20).i32(1).i32(-1).u16(3).u16(1);
        w.bytes(&[0xe0]);
        w
    }

    fn golden_composite() -> Writer {
        let mut w = Writer::new();
        base(&mut w, None);
        let flags = CompositeFlags::HAS_MASK
            | CompositeFlags::HAS_SRC_TRANSFORM
            | CompositeFlags::HAS_MASK_TRANSFORM
            | CompositeFlags(3); // op = 3 (OVER)
        w.u32(flags.0);
        let src = ptr_slot(&mut w);
        let mask = ptr_slot(&mut w);
        transform_bytes(&mut w, 0x10000);
        transform_bytes(&mut w, 0x20000);
        w.i16(-1).i16(2).i16(3).i16(-4);
        fake_image(&mut w, src, 0x51);
        fake_image(&mut w, mask, 0x52);
        w
    }

    fn goldens() -> Vec<Golden> {
        let mut v = vec![];
        let mut w = Writer::new();
        w.u32(1024).u32(768).u32(32);
        v.push(g(DisplayMsg::MODE, w, true));
        v.push(g(DisplayMsg::MARK, Writer::new(), true));
        v.push(g(DisplayMsg::RESET, Writer::new(), true));

        let mut w = Writer::new();
        base(&mut w, Some(&[R1, R2]));
        w.i32(-5).i32(6);
        v.push(g(DisplayMsg::COPY_BITS, w, true));

        let mut w = Writer::new();
        w.u16(2).u8(1).u64(0x1122).u8(1).u64(u64::MAX);
        v.push(g(DisplayMsg::INVAL_LIST, w, true));

        let mut w = Writer::new();
        w.u8(1).u8(2).u8(0).u64(99);
        v.push(g(DisplayMsg::INVAL_ALL_PIXMAPS, w, true));

        let mut w = Writer::new();
        w.u64(0xdead);
        v.push(g(DisplayMsg::INVAL_PALETTE, w, true));
        v.push(g(DisplayMsg::INVAL_ALL_PALETTES, Writer::new(), true));

        let mut w = Writer::new();
        w.u32(0).u32(7).u8(1).u8(VideoCodecType::VP8.0).u64(123456);
        w.u32(640).u32(480).u32(320).u32(240);
        R1.write(&mut w);
        w.u8(1).u32(1);
        R2.write(&mut w);
        v.push(g(DisplayMsg::STREAM_CREATE, w, true));

        let mut w = Writer::new();
        w.u32(7).u32(5000).u32(3).bytes(&[0xff, 0xd8, 0xff]);
        v.push(g(DisplayMsg::STREAM_DATA, w, true));

        let mut w = Writer::new();
        w.u32(7).u8(0);
        v.push(g(DisplayMsg::STREAM_CLIP, w, true));

        let mut w = Writer::new();
        w.u32(7);
        v.push(g(DisplayMsg::STREAM_DESTROY, w, true));
        v.push(g(DisplayMsg::STREAM_DESTROY_ALL, Writer::new(), true));

        v.push(g(DisplayMsg::DRAW_FILL, golden_fill(), false));

        let mut w = Writer::new();
        base(&mut w, None);
        let src = ptr_slot(&mut w);
        R2.write(&mut w);
        w.u8(1).u32(0x0012_3456);
        w.u16(Ropd::OP_AND.0).u8(0);
        no_mask(&mut w);
        fake_image(&mut w, src, 0xb0);
        v.push(g(DisplayMsg::DRAW_OPAQUE, w, false));

        v.push(g(DisplayMsg::DRAW_COPY, golden_copy(), false));
        v.push(g(DisplayMsg::DRAW_BLEND, golden_copy(), false));

        for t in [
            DisplayMsg::DRAW_BLACKNESS,
            DisplayMsg::DRAW_WHITENESS,
            DisplayMsg::DRAW_INVERS,
        ] {
            let mut w = Writer::new();
            base(&mut w, None);
            no_mask(&mut w);
            v.push(g(t, w, true));
        }

        let mut w = Writer::new();
        base(&mut w, None);
        let src = ptr_slot(&mut w);
        R2.write(&mut w);
        w.u8(0);
        w.u8(0x96).u8(1);
        no_mask(&mut w);
        fake_image(&mut w, src, 0xd0);
        v.push(g(DisplayMsg::DRAW_ROP3, w, false));

        v.push(g(DisplayMsg::DRAW_STROKE, golden_stroke(), false));
        v.push(g(DisplayMsg::DRAW_TEXT, golden_text(), false));

        let mut w = Writer::new();
        base(&mut w, None);
        let src = ptr_slot(&mut w);
        R2.write(&mut w);
        w.u32(0xff00ff).u32(0x00ff_00ff);
        fake_image(&mut w, src, 0xe0);
        v.push(g(DisplayMsg::DRAW_TRANSPARENT, w, false));

        let mut w = Writer::new();
        base(&mut w, None);
        w.u8(AlphaFlags::SRC_SURFACE_HAS_ALPHA.0).u8(0x80);
        let src = ptr_slot(&mut w);
        R2.write(&mut w);
        fake_image(&mut w, src, 0xf0);
        v.push(g(DisplayMsg::DRAW_ALPHA_BLEND, w, false));

        let mut w = Writer::new();
        w.u32(0)
            .u32(1920)
            .u32(1080)
            .u32(SurfaceFmt::FMT_32_XRGB.0)
            .u32(SurfaceFlags::PRIMARY.0);
        v.push(g(DisplayMsg::SURFACE_CREATE, w, true));

        let mut w = Writer::new();
        w.u32(3);
        v.push(g(DisplayMsg::SURFACE_DESTROY, w, true));

        let mut w = Writer::new();
        w.u32(7).u32(6000).u32(160).u32(120);
        R2.write(&mut w);
        w.u32(2).bytes(&[9, 8]);
        v.push(g(DisplayMsg::STREAM_DATA_SIZED, w, true));

        let mut w = Writer::new();
        w.u16(2).u16(4);
        w.u32(0).u32(0).u32(1024).u32(768).u32(0).u32(0).u32(0);
        w.u32(1).u32(0).u32(800).u32(600).u32(1024).u32(0).u32(0);
        v.push(g(DisplayMsg::MONITORS_CONFIG, w, true));

        v.push(g(DisplayMsg::DRAW_COMPOSITE, golden_composite(), false));

        let mut w = Writer::new();
        w.u32(7).u32(42).u32(30).u32(100);
        v.push(g(DisplayMsg::STREAM_ACTIVATE_REPORT, w, true));

        let mut w = Writer::new();
        w.u32(800).u32(600).u32(3200).u32(0x3432_5258).u32(1);
        v.push(g(DisplayMsg::GL_SCANOUT_UNIX, w, true));

        let mut w = Writer::new();
        w.u32(1).u32(2).u32(3).u32(4);
        v.push(g(DisplayMsg::GL_DRAW, w, true));

        let mut w = Writer::new();
        w.bytes(b"q");
        v.push(g(DisplayMsg::QUALITY_INDICATOR, w, false));

        let mut w = Writer::new();
        w.u32(800).u32(600).u32(0x3432_5258).u32(0).u8(2).u64(7);
        w.u32(0).u32(3200).u32(4096).u32(1600);
        v.push(g(DisplayMsg::GL_SCANOUT2_UNIX, w, true));
        v
    }

    fn find(gs: &[Golden], t: DisplayMsg) -> &[u8] {
        &gs.iter().find(|g| g.t == t).expect("golden").body
    }

    #[test]
    fn every_message_type_has_a_golden() {
        let gs = goldens();
        for g in &gs {
            let m = parse(g.t, &g.body);
            assert_eq!(m.msg_type(), g.t);
        }
        // Every server message id of DisplayChannel in spice.proto.
        assert_eq!(gs.len(), 35);
    }

    #[test]
    fn simple_messages() {
        let gs = goldens();
        let get = |t: DisplayMsg| parse(t, find(&gs, t));
        assert_eq!(
            get(DisplayMsg::MODE),
            DisplayMessage::Mode(Mode {
                x_res: 1024,
                y_res: 768,
                bits: 32
            })
        );
        assert_eq!(get(DisplayMsg::MARK), DisplayMessage::Mark);
        assert_eq!(get(DisplayMsg::RESET), DisplayMessage::Reset);
        assert_eq!(
            get(DisplayMsg::INVAL_ALL_PALETTES),
            DisplayMessage::InvalAllPalettes
        );
        assert_eq!(
            get(DisplayMsg::STREAM_DESTROY_ALL),
            DisplayMessage::StreamDestroyAll
        );
        let cb = get(DisplayMsg::COPY_BITS);
        assert_eq!(cb.base(), Some(&base_val(Some(&[R1, R2]))));
        assert_eq!(
            cb,
            DisplayMessage::CopyBits(CopyBits {
                base: base_val(Some(&[R1, R2])),
                src_pos: Point { x: -5, y: 6 }
            })
        );
        assert_eq!(
            get(DisplayMsg::INVAL_LIST),
            DisplayMessage::InvalList(vec![
                ResourceId {
                    resource_type: ResourceType::PIXMAP.0,
                    id: 0x1122
                },
                ResourceId {
                    resource_type: 1,
                    id: u64::MAX
                }
            ])
        );
        assert_eq!(
            get(DisplayMsg::INVAL_ALL_PIXMAPS),
            DisplayMessage::InvalAllPixmaps(vec![ChannelWait {
                channel_type: 2,
                channel_id: 0,
                message_serial: 99
            }])
        );
        assert_eq!(
            get(DisplayMsg::INVAL_PALETTE),
            DisplayMessage::InvalPalette(0xdead)
        );
        assert_eq!(
            get(DisplayMsg::SURFACE_CREATE),
            DisplayMessage::SurfaceCreate(SurfaceCreate {
                surface_id: 0,
                width: 1920,
                height: 1080,
                format: SurfaceFmt::FMT_32_XRGB,
                flags: SurfaceFlags::PRIMARY
            })
        );
        assert_eq!(
            get(DisplayMsg::SURFACE_DESTROY),
            DisplayMessage::SurfaceDestroy(3)
        );
        assert_eq!(
            get(DisplayMsg::MONITORS_CONFIG),
            DisplayMessage::MonitorsConfig(MonitorsConfig {
                max_allowed: 4,
                heads: vec![
                    Head {
                        monitor_id: 0,
                        surface_id: 0,
                        width: 1024,
                        height: 768,
                        x: 0,
                        y: 0,
                        flags: 0
                    },
                    Head {
                        monitor_id: 1,
                        surface_id: 0,
                        width: 800,
                        height: 600,
                        x: 1024,
                        y: 0,
                        flags: 0
                    }
                ]
            })
        );
        assert_eq!(
            get(DisplayMsg::STREAM_ACTIVATE_REPORT),
            DisplayMessage::StreamActivateReport(StreamActivateReport {
                stream_id: 7,
                unique_id: 42,
                max_window_size: 30,
                timeout_ms: 100
            })
        );
        assert_eq!(
            get(DisplayMsg::GL_SCANOUT_UNIX),
            DisplayMessage::GlScanoutUnix(GlScanoutUnix {
                width: 800,
                height: 600,
                stride: 3200,
                drm_fourcc_format: 0x3432_5258,
                flags: GlScanoutFlags::Y0TOP
            })
        );
        assert_eq!(
            get(DisplayMsg::GL_SCANOUT2_UNIX),
            DisplayMessage::GlScanout2Unix(GlScanout2Unix {
                width: 800,
                height: 600,
                fourcc: 0x3432_5258,
                flags: GlScanoutFlags::EMPTY,
                modifier: 7,
                planes: vec![
                    GlPlane {
                        offset: 0,
                        stride: 3200
                    },
                    GlPlane {
                        offset: 4096,
                        stride: 1600
                    }
                ]
            })
        );
        assert_eq!(
            get(DisplayMsg::GL_DRAW),
            DisplayMessage::GlDraw(GlDraw {
                x: 1,
                y: 2,
                w: 3,
                h: 4
            })
        );
        assert_eq!(
            get(DisplayMsg::QUALITY_INDICATOR),
            DisplayMessage::QualityIndicator(b"q")
        );
        assert_eq!(get(DisplayMsg::MARK).base(), None);
    }

    #[test]
    fn unknown_ids_are_none() {
        for t in [0u16, 1, 4, 7, 100, 109, 121, 127, 301, 324, 1000] {
            assert_eq!(DisplayMessage::parse(t, &[0; 64]).unwrap(), None, "{t}");
        }
    }

    #[test]
    fn stream_messages() {
        let gs = goldens();
        let get = |t: DisplayMsg| parse(t, find(&gs, t));
        assert_eq!(
            get(DisplayMsg::STREAM_CREATE),
            DisplayMessage::StreamCreate(StreamCreate {
                surface_id: 0,
                id: 7,
                flags: StreamFlags::TOP_DOWN,
                codec_type: VideoCodecType::VP8,
                stamp: 123456,
                stream_width: 640,
                stream_height: 480,
                src_width: 320,
                src_height: 240,
                dest: R1,
                clip: Clip::Rects(vec![R2]),
            })
        );
        assert_eq!(
            get(DisplayMsg::STREAM_DATA),
            DisplayMessage::StreamData(StreamData {
                id: 7,
                multi_media_time: 5000,
                data: &[0xff, 0xd8, 0xff]
            })
        );
        assert_eq!(
            get(DisplayMsg::STREAM_DATA_SIZED),
            DisplayMessage::StreamDataSized(StreamDataSized {
                id: 7,
                multi_media_time: 6000,
                width: 160,
                height: 120,
                dest: R2,
                data: &[9, 8]
            })
        );
        assert_eq!(
            get(DisplayMsg::STREAM_CLIP),
            DisplayMessage::StreamClip(StreamClip {
                id: 7,
                clip: Clip::None
            })
        );
        assert_eq!(
            get(DisplayMsg::STREAM_DESTROY),
            DisplayMessage::StreamDestroy(7)
        );

        // Lying data_size.
        let mut w = Writer::new();
        w.u32(7).u32(0).u32(4).bytes(&[1, 2, 3]);
        assert!(DisplayMessage::parse(DisplayMsg::STREAM_DATA.0, w.as_slice()).is_err());
        let mut w = Writer::new();
        w.u32(7).u32(0).u32(1).u32(1);
        R2.write(&mut w);
        w.u32(u32::MAX).bytes(&[0; 8]);
        assert!(DisplayMessage::parse(DisplayMsg::STREAM_DATA_SIZED.0, w.as_slice()).is_err());
        // Trailing bytes after the payload are ignored.
        let mut w = Writer::new();
        w.u32(7).u32(0).u32(1).bytes(&[1, 2, 3]);
        let b = w.into_vec();
        let DisplayMessage::StreamData(d) = parse(DisplayMsg::STREAM_DATA, &b) else {
            panic!()
        };
        assert_eq!(d.data, &[1]);
    }

    #[test]
    fn fill_pattern_brush_and_mask_resolve() {
        let w = golden_fill();
        let body = w.as_slice();
        // Fixed part: base 21 + brush 13 + ropd 2 + qmask 13 = 49; images at 49 and 67.
        assert_eq!(body.len(), 49 + 36);
        let m = parse(DisplayMsg::DRAW_FILL, body);
        assert_eq!(m.base(), Some(&base_val(None)));
        let DisplayMessage::DrawFill(f) = m else {
            panic!()
        };
        assert_eq!(
            f.brush,
            Brush::Pattern(Pattern {
                image: ImagePtr(49),
                pos: Point { x: -3, y: 4 }
            })
        );
        assert_eq!(f.rop, Ropd::OP_XOR);
        assert_eq!(f.mask.flags, MaskFlags::INVERS);
        assert_eq!(f.mask.pos, Point { x: 9, y: 10 });
        assert_eq!(f.mask.bitmap, Some(ImagePtr(67)));
        let r = Reader::new(body);
        assert_eq!(ImagePtr(49).resolve(&r).unwrap().u8().unwrap(), 0xa1);
        assert_eq!(ImagePtr(67).resolve(&r).unwrap().u8().unwrap(), 0xa2);
    }

    #[test]
    fn image_ops() {
        let gs = goldens();
        let get = |t: DisplayMsg| parse(t, find(&gs, t));
        // base with one clip rect = 4 + 16 + 1 + 4 + 16 = 41; + ptr 4 + rect 16 +
        // ropd 2 + scale 1 + mask 13 = 77.
        let expect = DrawCopy {
            base: base_val(Some(&[R2])),
            src_bitmap: Some(ImagePtr(77)),
            src_area: R2,
            rop: Ropd::OP_PUT,
            scale_mode: ImageScaleMode::NEAREST,
            mask: QMask::default(),
        };
        assert_eq!(
            get(DisplayMsg::DRAW_COPY),
            DisplayMessage::DrawCopy(expect.clone())
        );
        assert_eq!(
            get(DisplayMsg::DRAW_BLEND),
            DisplayMessage::DrawBlend(expect)
        );

        // base 21 + ptr 4 + rect 16 + brush 5 + ropd 2 + scale 1 + mask 13 = 62.
        assert_eq!(
            get(DisplayMsg::DRAW_OPAQUE),
            DisplayMessage::DrawOpaque(DrawOpaque {
                base: base_val(None),
                src_bitmap: Some(ImagePtr(62)),
                src_area: R2,
                brush: Brush::Solid(0x0012_3456),
                rop: Ropd::OP_AND,
                scale_mode: ImageScaleMode::INTERPOLATE,
                mask: QMask::default(),
            })
        );
        // base 21 + ptr 4 + rect 16 + brush 1 + rop3 1 + scale 1 + mask 13 = 57.
        assert_eq!(
            get(DisplayMsg::DRAW_ROP3),
            DisplayMessage::DrawRop3(DrawRop3 {
                base: base_val(None),
                src_bitmap: Some(ImagePtr(57)),
                src_area: R2,
                brush: Brush::None,
                rop3: 0x96,
                scale_mode: ImageScaleMode::NEAREST,
                mask: QMask::default(),
            })
        );
        // base 21 + ptr 4 + rect 16 + 2 × u32 = 49.
        assert_eq!(
            get(DisplayMsg::DRAW_TRANSPARENT),
            DisplayMessage::DrawTransparent(DrawTransparent {
                base: base_val(None),
                src_bitmap: Some(ImagePtr(49)),
                src_area: R2,
                src_color: 0xff00ff,
                true_color: 0x00ff_00ff,
            })
        );
        // base 21 + 2 + ptr 4 + rect 16 = 43.
        assert_eq!(
            get(DisplayMsg::DRAW_ALPHA_BLEND),
            DisplayMessage::DrawAlphaBlend(DrawAlphaBlend {
                base: base_val(None),
                alpha_flags: AlphaFlags::SRC_SURFACE_HAS_ALPHA,
                alpha: 0x80,
                src_bitmap: Some(ImagePtr(43)),
                src_area: R2,
            })
        );
        let masked = DrawMasked {
            base: base_val(None),
            mask: QMask::default(),
        };
        assert_eq!(
            get(DisplayMsg::DRAW_BLACKNESS),
            DisplayMessage::DrawBlackness(masked.clone())
        );
        assert_eq!(
            get(DisplayMsg::DRAW_WHITENESS),
            DisplayMessage::DrawWhiteness(masked.clone())
        );
        assert_eq!(
            get(DisplayMsg::DRAW_INVERS),
            DisplayMessage::DrawInvers(masked)
        );

        // NULL src_bitmap is accepted.
        let mut w = Writer::new();
        base(&mut w, None);
        w.u32(0);
        R2.write(&mut w);
        w.u16(0).u8(0);
        no_mask(&mut w);
        let DisplayMessage::DrawCopy(c) = parse(DisplayMsg::DRAW_COPY, w.as_slice()) else {
            panic!()
        };
        assert_eq!(c.src_bitmap, None);
    }

    #[test]
    fn stroke_path_and_style() {
        let w = golden_stroke();
        let DisplayMessage::DrawStroke(s) = parse(DisplayMsg::DRAW_STROKE, w.as_slice()) else {
            panic!()
        };
        assert_eq!(s.base, base_val(None));
        assert_eq!(s.path.len(), 2);
        assert_eq!(s.path[0].flags, PathFlags::BEGIN | PathFlags::BEZIER);
        assert_eq!(
            s.path[0].points,
            vec![
                PointFix { x: 0, y: 0 },
                PointFix { x: 16, y: 32 },
                PointFix { x: 32, y: 64 }
            ]
        );
        assert_eq!(s.path[1].flags, PathFlags::END | PathFlags::CLOSE);
        assert!(s.path[1].points.is_empty());
        assert_eq!(
            s.attr,
            LineAttr {
                flags: LineFlags::STYLED,
                style: vec![0x40, 0x20]
            }
        );
        assert_eq!(s.brush, Brush::Solid(0x00ff_00ff));
        assert_eq!(s.fore_mode, Ropd::OP_PUT);
        assert_eq!(s.back_mode, Ropd::OP_OR);

        // Unstyled: no nseg/style pointer on the wire.
        let mut w = Writer::new();
        base(&mut w, None);
        let path = ptr_slot(&mut w);
        w.u8(0).u8(0).u16(0).u16(0);
        let off = w.len() as u32;
        w.patch_u32(path, off);
        w.u32(0);
        let DisplayMessage::DrawStroke(s) = parse(DisplayMsg::DRAW_STROKE, w.as_slice()) else {
            panic!()
        };
        assert!(s.path.is_empty());
        assert_eq!(s.attr, LineAttr::default());
        assert_eq!(s.brush, Brush::None);
    }

    /// A `DRAW_TEXT` with a single 3x2 glyph of the given depth.
    fn text_one_glyph(flags: StringFlags, raster: usize) -> Writer {
        let mut w = Writer::new();
        base(&mut w, None);
        // string follows base 21 + ptr 4 + rect 16 + 2 brushes 2 + modes 4.
        w.u32(21 + 4 + 16 + 2 + 4);
        R2.write(&mut w);
        w.u8(0).u8(0).u16(0).u16(0);
        w.u16(1).u8(flags.0);
        w.i32(0).i32(0).i32(0).i32(0).u16(3).u16(2);
        w.bytes(&vec![7; raster]);
        w
    }

    #[test]
    fn text_glyphs() {
        let w = golden_text();
        let DisplayMessage::DrawText(t) = parse(DisplayMsg::DRAW_TEXT, w.as_slice()) else {
            panic!()
        };
        assert_eq!(t.base, base_val(None));
        assert_eq!(t.back_area, R2);
        assert_eq!(t.fore_brush, Brush::Solid(0xffff_ffff));
        assert_eq!(t.back_brush, Brush::None);
        assert_eq!(t.fore_mode, Ropd::OP_PUT);
        assert_eq!(t.string.bpp(), Some(1));
        assert_eq!(
            t.string.glyphs,
            vec![
                RasterGlyph {
                    render_pos: Point { x: 10, y: 20 },
                    glyph_origin: Point { x: 0, y: -2 },
                    width: 9,
                    height: 2,
                    data: &[1, 2, 3, 4]
                },
                RasterGlyph {
                    render_pos: Point { x: 19, y: 20 },
                    glyph_origin: Point { x: 1, y: -1 },
                    width: 3,
                    height: 1,
                    data: &[0xe0]
                }
            ]
        );

        // A4: width 3 → 2 bytes per row; A8: width 3 → 3 bytes per row.
        for (flag, row) in [(StringFlags::RASTER_A4, 2), (StringFlags::RASTER_A8, 3)] {
            let w = text_one_glyph(flag, row * 2);
            let DisplayMessage::DrawText(t) = parse(DisplayMsg::DRAW_TEXT, w.as_slice()) else {
                panic!()
            };
            assert_eq!(t.string.glyphs[0].data.len(), row * 2);
            let w = text_one_glyph(flag, row * 2 - 1);
            assert!(DisplayMessage::parse(DisplayMsg::DRAW_TEXT.0, w.as_slice()).is_err());
        }

        // No depth flag: glyphs are not present on the wire.
        let w = text_one_glyph(StringFlags::RASTER_TOP_DOWN, 0);
        let DisplayMessage::DrawText(t) = parse(DisplayMsg::DRAW_TEXT, w.as_slice()) else {
            panic!()
        };
        assert!(t.string.glyphs.is_empty());
        assert_eq!(t.string.bpp(), None);
    }

    #[test]
    fn composite_with_transforms() {
        let w = golden_composite();
        let DisplayMessage::DrawComposite(c) = parse(DisplayMsg::DRAW_COMPOSITE, w.as_slice())
        else {
            panic!()
        };
        // base 21 + flags 4 + 2 ptrs 8 + 2 transforms 48 + origins 8 = 89.
        assert_eq!(c.src_bitmap, Some(ImagePtr(89)));
        assert_eq!(c.mask_bitmap, Some(ImagePtr(107)));
        assert_eq!(
            c.src_transform.unwrap().t,
            [0x10000, 0x10001, 0x10002, 0x10003, 0x10004, 0x10005]
        );
        assert_eq!(c.mask_transform.unwrap().t[5], 0x20005);
        assert_eq!(c.src_origin, Point16 { x: -1, y: 2 });
        assert_eq!(c.mask_origin, Point16 { x: 3, y: -4 });
        assert_eq!(c.op(), 3);
        assert_eq!(c.src_filter(), 0);

        // Only HAS_SRC_TRANSFORM: no mask pointer, one transform.
        let mut w = Writer::new();
        base(&mut w, None);
        let flags = CompositeFlags::HAS_SRC_TRANSFORM
            | CompositeFlags::SRC_FILTER1
            | CompositeFlags::SRC_REPEAT0
            | CompositeFlags::MASK_REPEAT1;
        w.u32(flags.0);
        w.u32(0);
        transform_bytes(&mut w, 1);
        w.i16(5).i16(6).i16(7).i16(8);
        let DisplayMessage::DrawComposite(c) = parse(DisplayMsg::DRAW_COMPOSITE, w.as_slice())
        else {
            panic!()
        };
        assert_eq!(c.src_bitmap, None);
        assert_eq!(c.mask_bitmap, None);
        assert_eq!(c.src_transform.unwrap().t, [1, 2, 3, 4, 5, 6]);
        assert_eq!(c.mask_transform, None);
        assert_eq!(c.src_origin, Point16 { x: 5, y: 6 });
        assert_eq!(c.mask_origin, Point16 { x: 7, y: 8 });
        assert_eq!(c.src_filter(), 2);
        assert_eq!(c.src_repeat(), 1);
        assert_eq!(c.mask_repeat(), 2);
        assert_eq!(c.mask_filter(), 0);

        // No flags at all: base + flags + src ptr + origins.
        let mut w = Writer::new();
        base(&mut w, None);
        w.u32(0).u32(0).u32(0).u32(0);
        let DisplayMessage::DrawComposite(c) = parse(DisplayMsg::DRAW_COMPOSITE, w.as_slice())
        else {
            panic!()
        };
        assert_eq!(c.src_transform, None);
        assert_eq!(c.mask_origin, Point16::default());
    }

    fn assert_err(t: DisplayMsg, w: &Writer) {
        assert!(
            DisplayMessage::parse(t.0, w.as_slice()).is_err(),
            "{t:?} should fail"
        );
    }

    #[test]
    fn bad_pointers_error() {
        // Image pointer beyond the end (copy src ptr at 41).
        for v in [10_000, u32::MAX] {
            let mut w = golden_copy();
            w.patch_u32(41, v);
            assert_err(DisplayMsg::DRAW_COPY, &w);
        }
        // Mask bitmap pointer beyond the end (qmask ptr at 21+13+2+9 = 45).
        let mut w = golden_fill();
        w.patch_u32(45, 86);
        assert_err(DisplayMsg::DRAW_FILL, &w);
        // Pattern brush pointer NULL / beyond end (at 22).
        for v in [0, 1000] {
            let mut w = golden_fill();
            w.patch_u32(22, v);
            assert_err(DisplayMsg::DRAW_FILL, &w);
        }
        // Composite mask pointer beyond the end (at 29).
        let mut w = golden_composite();
        w.patch_u32(29, 0x7fff_ffff);
        assert_err(DisplayMsg::DRAW_COMPOSITE, &w);

        // Stroke: NULL path, path beyond end, style beyond end, style too short.
        let len = golden_stroke().len() as u32;
        for (at, v) in [(21, 0), (21, len + 1), (27, len + 1), (27, len - 4)] {
            let mut w = golden_stroke();
            w.patch_u32(at, v);
            assert_err(DisplayMsg::DRAW_STROKE, &w);
        }
        // NULL style pointer: styled but no dashes.
        let mut w = golden_stroke();
        w.patch_u32(27, 0);
        let DisplayMessage::DrawStroke(s) = parse(DisplayMsg::DRAW_STROKE, w.as_slice()) else {
            panic!()
        };
        assert!(s.attr.style.is_empty());
        // Path segment count / point count lies (path at 21+4+6+5+4 = 40).
        let mut w = golden_stroke();
        w.patch_u32(40, u32::MAX);
        assert_err(DisplayMsg::DRAW_STROKE, &w);
        let mut w = golden_stroke();
        w.patch_u32(45, 0x1000_0000);
        assert_err(DisplayMsg::DRAW_STROKE, &w);

        // Text: NULL string, string beyond end.
        for v in [0, 10_000] {
            let mut w = golden_text();
            w.patch_u32(21, v);
            assert_err(DisplayMsg::DRAW_TEXT, &w);
        }
        // Glyph count lies (string at 21+4+16+5+1+4 = 51).
        let mut b = golden_text().into_vec();
        b[51] = 0xff;
        b[52] = 0xff;
        assert!(DisplayMessage::parse(DisplayMsg::DRAW_TEXT.0, &b).is_err());
        // Glyph raster larger than the message (width/height at 51+3+16).
        let mut w = golden_text();
        w.patch_u32(51 + 3 + 16, 0xffff_ffff);
        assert_err(DisplayMsg::DRAW_TEXT, &w);
    }

    #[test]
    fn lying_counts_error() {
        let mut w = Writer::new();
        w.u16(u16::MAX).u8(1).u64(1);
        assert_err(DisplayMsg::INVAL_LIST, &w);
        let mut w = Writer::new();
        w.u8(200).u8(0).u8(0);
        assert_err(DisplayMsg::INVAL_ALL_PIXMAPS, &w);
        let mut w = Writer::new();
        w.u16(3).u16(4).bytes(&[0; 28 * 2]);
        assert_err(DisplayMsg::MONITORS_CONFIG, &w);
        let mut w = Writer::new();
        w.u32(7).u8(1).u32(u32::MAX);
        assert_err(DisplayMsg::STREAM_CLIP, &w);
        let mut w = Writer::new();
        w.u32(7).u8(2);
        assert_err(DisplayMsg::STREAM_CLIP, &w);
        let mut w = Writer::new();
        w.u32(0).u32(0).u32(0).u32(0).u8(255).u64(0);
        assert_err(DisplayMsg::GL_SCANOUT2_UNIX, &w);
    }

    #[test]
    fn truncation_errors() {
        for g in goldens() {
            for n in 0..g.body.len() {
                let res = DisplayMessage::parse(g.t.0, &g.body[..n]);
                if g.strict {
                    assert!(res.is_err(), "{:?} truncated to {n} parsed", g.t);
                }
            }
        }
        // Image-bearing ops fail as soon as the fixed part is cut.
        let w = golden_copy();
        for n in 0..77 {
            assert!(DisplayMessage::parse(DisplayMsg::DRAW_COPY.0, &w.as_slice()[..n]).is_err());
        }
        // Pointer-bearing ops fail once the pointed-to data is cut.
        let w = golden_stroke();
        for n in 0..w.len() {
            assert!(DisplayMessage::parse(DisplayMsg::DRAW_STROKE.0, &w.as_slice()[..n]).is_err());
        }
        let w = golden_text();
        for n in 0..w.len() {
            assert!(DisplayMessage::parse(DisplayMsg::DRAW_TEXT.0, &w.as_slice()[..n]).is_err());
        }
    }

    /// Deterministic xorshift64* PRNG.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    #[test]
    fn randomized_mutation_never_panics() {
        let gs = goldens();
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut ok = 0usize;
        for _ in 0..40_000 {
            let g = &gs[rng.below(gs.len())];
            let mut b = g.body.clone();
            for _ in 0..1 + rng.below(4) {
                match rng.below(6) {
                    0 if !b.is_empty() => {
                        let i = rng.below(b.len());
                        b[i] = rng.next() as u8;
                    }
                    1 if b.len() >= 4 => {
                        // Overwrite a u32 with an "interesting" value.
                        let i = rng.below(b.len() - 3);
                        let len = b.len() as u32;
                        let v =
                            [0, 1, len - 1, len, len + 1, u32::MAX, 0x8000_0000, 255][rng.below(8)];
                        b[i..i + 4].copy_from_slice(&v.to_le_bytes());
                    }
                    2 => {
                        let n = rng.below(b.len() + 1);
                        b.truncate(n);
                    }
                    3 => {
                        for _ in 0..rng.below(32) {
                            b.push(rng.next() as u8);
                        }
                    }
                    4 if !b.is_empty() => {
                        let i = rng.below(b.len());
                        b[i] ^= 1 << rng.below(8);
                    }
                    _ => {}
                }
            }
            if let Ok(Some(m)) = DisplayMessage::parse(g.t.0, &b) {
                assert_eq!(m.msg_type(), g.t);
                ok += 1;
            }
        }
        assert!(ok > 1000, "mutations should still often parse ({ok})");

        // Pure noise over every id.
        for _ in 0..20_000 {
            let t = rng.below(400) as u16;
            let n = rng.below(128);
            let b: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            let _ = DisplayMessage::parse(t, &b);
        }
    }

    #[test]
    fn builders_golden() {
        let m = init(&DisplayInit {
            pixmap_cache_id: 1,
            pixmap_cache_size: 0x0102_0304_0506_0708,
            glz_dictionary_id: 2,
            glz_dictionary_window_size: -1,
        });
        assert_eq!(m.msg_type, 101);
        assert_eq!(
            m.data,
            [1, 8, 7, 6, 5, 4, 3, 2, 1, 2, 0xff, 0xff, 0xff, 0xff]
        );

        let m = stream_report(&StreamReport {
            stream_id: 1,
            unique_id: 2,
            start_frame_mm_time: 3,
            end_frame_mm_time: 4,
            num_frames: 5,
            num_drops: 6,
            last_frame_delay: -7,
            audio_delay: 8,
        });
        assert_eq!(m.msg_type, 102);
        assert_eq!(
            m.data,
            [
                1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0, 5, 0, 0, 0, 6, 0, 0, 0, 0xf9, 0xff,
                0xff, 0xff, 8, 0, 0, 0
            ]
        );
        let u = StreamReport::unsupported(3, 4);
        assert_eq!((u.num_frames, u.num_drops), (0, u32::MAX));

        assert_eq!(
            preferred_compression(ImageCompression::LZ4),
            OutMessage {
                msg_type: 103,
                data: vec![7]
            }
        );
        assert_eq!(gl_draw_done(), OutMessage::empty(104u16));
        assert_eq!(
            preferred_video_codec_type(&[VideoCodecType::H264, VideoCodecType::MJPEG]),
            OutMessage {
                msg_type: 105,
                data: vec![2, 3, 1]
            }
        );
        let many = vec![VideoCodecType::VP9; 300];
        let m = preferred_video_codec_type(&many);
        assert_eq!(m.data.len(), 256);
        assert_eq!(m.data[0], 255);
    }
}
