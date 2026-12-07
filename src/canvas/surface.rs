//! A drawable surface and the SPICE draw operations on it.
//!
//! Every operation follows spice-common's `canvas_base.c` / `sw_canvas.c`:
//! the target region is `bbox ∩ surface ∩ clip (∩ mask)`, the `ropd`
//! descriptor is reduced to a binary [`Rop`] the same way, and pixels are
//! combined with the same integer arithmetic as pixman where it matters.
//! Each method returns the bounding box of the pixels it may have changed,
//! or `None` if nothing was drawn.

use super::raster::{
    color_to_pixel, get, key_of, normalize_row, over, rgb32_to_555, rgb32_to_565, rop_copy_row,
    rop_solid_row, rop3, scale_px, tile_row,
};
use super::region::{PlacedMask, clip_region, extents, for_each_span};
use super::sample::Scaler;
use super::types::{
    AlphaFlags, Brush, Clip, Mask, Point, Rect, Rop, RopInput, Ropd, ScaleMode, SurfaceFormat,
};
use crate::{Error, Pixmap, Result};

/// A SPICE surface: a pixel buffer plus its declared format.
///
/// Pixels are always stored as BGRA ([`Pixmap`]); the format decides how they
/// are interpreted, like the pixman image behind a spice-common canvas:
///
/// - `32_ARGB`: premultiplied alpha.
/// - `32_xRGB`: the alpha byte is *not* alpha. It holds whatever the drawing
///   commands put there (spice-common keeps it too, and ALPHA_BLEND with
///   `SRC_SURFACE_HAS_ALPHA` / `DEST_HAS_ALPHA` reads it). Treat these
///   surfaces as opaque when displaying them.
/// - `16_555` / `16_565`: channels are stored bit-replicated from their 5/6
///   bits (e.g. `0x1f` → `0xff`), alpha `0xff`.
/// - `8_A` / `1_A`: only the alpha byte is used (`1_A` is `0x00`/`0xff`);
///   colour bytes are zero.
#[derive(Clone, Debug)]
pub struct Surface {
    id: u32,
    format: SurfaceFormat,
    pixmap: Pixmap,
}

/// Parameters of a FILL command.
#[derive(Clone, Copy, Debug)]
pub struct Fill<'a> {
    /// The brush.
    pub brush: Brush<'a>,
    /// Raster op (brush vs destination).
    pub rop: Ropd,
    /// Optional mask.
    pub mask: Option<Mask<'a>>,
}

/// Parameters of a COPY or BLEND command (spice-common draws both alike).
#[derive(Clone, Copy, Debug)]
pub struct Copy<'a> {
    /// Decoded source image.
    pub src: &'a Pixmap,
    /// Area of `src` mapped onto the bounding box (scaled if sizes differ).
    pub src_area: Rect,
    /// Raster op (source vs destination).
    pub rop: Ropd,
    /// Filter used when scaling.
    pub scale_mode: ScaleMode,
    /// Optional mask.
    pub mask: Option<Mask<'a>>,
}

/// Parameters of an OPAQUE command: the source is copied, then the brush is
/// combined with it using `rop` (brush vs source).
#[derive(Clone, Copy, Debug)]
pub struct Opaque<'a> {
    /// Decoded source image.
    pub src: &'a Pixmap,
    /// Area of `src` mapped onto the bounding box.
    pub src_area: Rect,
    /// The brush.
    pub brush: Brush<'a>,
    /// Raster op (brush vs source).
    pub rop: Ropd,
    /// Filter used when scaling.
    pub scale_mode: ScaleMode,
    /// Optional mask.
    pub mask: Option<Mask<'a>>,
}

/// Parameters of a TRANSPARENT command (colour-keyed copy).
#[derive(Clone, Copy, Debug)]
pub struct Transparent<'a> {
    /// Decoded source image.
    pub src: &'a Pixmap,
    /// Area of `src` mapped onto the bounding box (nearest scaling).
    pub src_area: Rect,
    /// Key colour in the source's original format (unused, as in spice-common).
    pub src_color: u32,
    /// Key colour as `0x00RRGGBB`; matching source pixels are skipped.
    pub true_color: u32,
}

/// Parameters of an ALPHA_BLEND command.
#[derive(Clone, Copy, Debug)]
pub struct AlphaBlend<'a> {
    /// Flags; only [`AlphaFlags::DEST_HAS_ALPHA`] is used here (resolve
    /// `SRC_SURFACE_HAS_ALPHA` with [`Canvas::alpha_source`](super::Canvas::alpha_source)).
    pub flags: AlphaFlags,
    /// Global opacity applied on top of the source alpha.
    pub alpha: u8,
    /// Decoded source, premultiplied, alpha byte = effective alpha.
    pub src: &'a Pixmap,
    /// Area of `src` mapped onto the bounding box (nearest scaling).
    pub src_area: Rect,
}

/// Parameters of a ROP3 command.
#[derive(Clone, Copy, Debug)]
pub struct Rop3<'a> {
    /// Decoded source image.
    pub src: &'a Pixmap,
    /// Area of `src` mapped onto the bounding box.
    pub src_area: Rect,
    /// The brush (pattern operand).
    pub brush: Brush<'a>,
    /// Ternary raster op code (Windows numbering).
    pub rop3: u8,
    /// Filter used when scaling.
    pub scale_mode: ScaleMode,
    /// Optional mask.
    pub mask: Option<Mask<'a>>,
}

/// Rejects pixmaps whose buffer does not match their declared geometry, so
/// row accesses below cannot go out of bounds.
pub(crate) fn check_pixmap(p: &Pixmap, what: &str) -> Result<()> {
    let ok = (p.width as usize).checked_mul(4).is_some_and(|line| {
        p.stride >= line
            && (p.height == 0
                || p.stride
                    .checked_mul(p.height as usize - 1)
                    .and_then(|v| v.checked_add(line))
                    .is_some_and(|need| p.data.len() >= need))
    });
    if ok {
        Ok(())
    } else {
        Err(Error::protocol(format!("canvas: malformed {what} pixmap")))
    }
}

/// Resolved brush operand.
enum BrushOp<'a> {
    Solid(u32),
    Tile { pixmap: &'a Pixmap, pos: Point },
}

impl Surface {
    /// Creates a zeroed surface (16-bit formats get alpha `0xff`). Fails on an
    /// unknown format or a size above [`Pixmap::MAX_PIXELS`].
    pub fn new(id: u32, width: u32, height: u32, format: SurfaceFormat) -> Result<Self> {
        if !format.is_valid() {
            return Err(Error::unsupported(format!("surface format {}", format.0)));
        }
        let pixmap = match format {
            SurfaceFormat::FMT_16_555 | SurfaceFormat::FMT_16_565 => {
                Pixmap::new_opaque(width, height)
            }
            _ => Pixmap::new(width, height),
        }
        .ok_or_else(|| Error::protocol("surface too large"))?;
        Ok(Surface { id, format, pixmap })
    }

    /// Surface id.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Declared pixel format.
    pub fn format(&self) -> SurfaceFormat {
        self.format
    }

    /// Width in pixels.
    pub fn width(&self) -> u32 {
        self.pixmap.width
    }

    /// Height in pixels.
    pub fn height(&self) -> u32 {
        self.pixmap.height
    }

    /// The pixels (see the type docs for per-format meaning).
    pub fn pixmap(&self) -> &Pixmap {
        &self.pixmap
    }

    /// Consumes the surface, returning its pixels.
    pub fn into_pixmap(self) -> Pixmap {
        self.pixmap
    }

    /// The whole surface as a rectangle.
    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.pixmap.width as i32, self.pixmap.height as i32)
    }

    /// Pixel at `(x, y)` as `0xAARRGGBB`, or `None` outside the surface.
    pub fn pixel(&self, x: u32, y: u32) -> Option<u32> {
        (x < self.pixmap.width && y < self.pixmap.height)
            .then(|| get(self.pixmap.row(y), x as usize))
    }

    fn region(&self, bbox: &Rect, clip: &Clip<'_>) -> Result<Vec<Rect>> {
        match bbox.intersect(&self.bounds()) {
            Some(b) => clip_region(b, clip),
            None => Ok(Vec::new()),
        }
    }

    /// Restores per-format invariants over `rects` and returns their extents.
    fn finish(&mut self, rects: &[Rect]) -> Option<Rect> {
        if !matches!(
            self.format,
            SurfaceFormat::FMT_32_XRGB | SurfaceFormat::FMT_32_ARGB
        ) {
            for r in rects {
                for y in r.top..r.bottom {
                    let row = self.pixmap.row_mut(y as u32);
                    normalize_row(
                        self.format,
                        &mut row[r.left as usize * 4..r.right as usize * 4],
                    );
                }
            }
        }
        extents(rects)
    }

    #[inline]
    fn span_mut(&mut self, y: i32, x0: i32, x1: i32) -> &mut [u8] {
        &mut self.pixmap.row_mut(y as u32)[x0 as usize * 4..x1 as usize * 4]
    }

    fn resolve_brush<'b>(&self, brush: &Brush<'b>) -> Result<BrushOp<'b>> {
        Ok(match *brush {
            // spice-common runs the rop with a zero operand.
            Brush::None => BrushOp::Solid(0),
            Brush::Solid(c) => BrushOp::Solid(color_to_pixel(self.format, c)),
            Brush::Pattern { pixmap, pos } => {
                check_pixmap(pixmap, "pattern")?;
                if pixmap.width == 0 || pixmap.height == 0 {
                    return Err(Error::protocol("canvas: empty pattern"));
                }
                BrushOp::Tile { pixmap, pos }
            }
        })
    }

    /// spice-common `draw_brush`: combine the brush into `rects` with `rop`.
    fn draw_brush(
        &mut self,
        rects: &[Rect],
        mask: Option<&PlacedMask<'_>>,
        brush: &BrushOp<'_>,
        rop: Rop,
    ) {
        match *brush {
            BrushOp::Solid(color) => for_each_span(rects, mask, |y, x0, x1| {
                rop_solid_row(rop, self.span_mut(y, x0, x1), color)
            }),
            BrushOp::Tile { pixmap, pos } => {
                let mut scratch = Vec::new();
                let (tw, th) = (i64::from(pixmap.width), i64::from(pixmap.height));
                for_each_span(rects, mask, |y, x0, x1| {
                    let ty = (i64::from(y) - i64::from(pos.y)).rem_euclid(th) as u32;
                    let tx = (i64::from(x0) - i64::from(pos.x)).rem_euclid(tw) as usize;
                    tile_row(
                        pixmap.row(ty),
                        tw as usize,
                        tx,
                        (x1 - x0) as usize,
                        &mut scratch,
                    );
                    rop_copy_row(rop, self.span_mut(y, x0, x1), &scratch);
                })
            }
        }
    }

    /// Copies (or scales) `src_area` of `src` onto `bbox` within `rects`,
    /// combining with `rop`. Same-size copies skip pixels outside `src`;
    /// scaled ones read them as transparent black (pixman `REPEAT_NONE`).
    #[allow(clippy::too_many_arguments)]
    fn blit(
        &mut self,
        rects: &[Rect],
        mask: Option<&PlacedMask<'_>>,
        bbox: &Rect,
        src: &Pixmap,
        src_area: &Rect,
        scale_mode: ScaleMode,
        rop: Rop,
    ) {
        if bbox.same_size(src_area) {
            let ox = i64::from(bbox.left) - i64::from(src_area.left);
            let oy = i64::from(bbox.top) - i64::from(src_area.top);
            let (sw, sh) = (i64::from(src.width), i64::from(src.height));
            for_each_span(rects, mask, |y, x0, x1| {
                let sy = i64::from(y) - oy;
                if sy < 0 || sy >= sh {
                    return;
                }
                let sx0 = (i64::from(x0) - ox).max(0);
                let sx1 = (i64::from(x1) - ox).min(sw);
                if sx0 >= sx1 {
                    return;
                }
                let (dx0, dx1) = ((sx0 + ox) as i32, (sx1 + ox) as i32);
                let s = &src.row(sy as u32)[sx0 as usize * 4..sx1 as usize * 4];
                rop_copy_row(rop, self.span_mut(y, dx0, dx1), s);
            });
        } else {
            let scaler = Scaler::new(src, src_area, bbox, scale_mode);
            let mut scratch = Vec::new();
            for_each_span(rects, mask, |y, x0, x1| {
                scaler.row(y, x0, x1, &mut scratch);
                rop_copy_row(rop, self.span_mut(y, x0, x1), &scratch);
            });
        }
    }

    /// FILL: combine the brush into the bounding box.
    pub fn fill(&mut self, bbox: &Rect, clip: &Clip<'_>, fill: &Fill<'_>) -> Result<Option<Rect>> {
        let rop = fill.rop.to_rop(RopInput::Brush, RopInput::Dest);
        let rects = self.region(bbox, clip)?;
        if rop == Rop::NOOP || rects.is_empty() {
            return Ok(None);
        }
        let brush = self.resolve_brush(&fill.brush)?;
        let mask = fill
            .mask
            .as_ref()
            .map(|m| PlacedMask::new(m, bbox.left, bbox.top));
        self.draw_brush(&rects, mask.as_ref(), &brush, rop);
        Ok(self.finish(&rects))
    }

    /// COPY: copy `src_area` of the source onto the bounding box (scaling if
    /// the sizes differ), combined with the destination via `rop`.
    pub fn copy(&mut self, bbox: &Rect, clip: &Clip<'_>, copy: &Copy<'_>) -> Result<Option<Rect>> {
        let rop = copy.rop.to_rop(RopInput::Src, RopInput::Dest);
        let rects = self.region(bbox, clip)?;
        if rop == Rop::NOOP || rects.is_empty() {
            return Ok(None);
        }
        check_pixmap(copy.src, "source")?;
        let mask = copy
            .mask
            .as_ref()
            .map(|m| PlacedMask::new(m, bbox.left, bbox.top));
        self.blit(
            &rects,
            mask.as_ref(),
            bbox,
            copy.src,
            &copy.src_area,
            copy.scale_mode,
            rop,
        );
        Ok(self.finish(&rects))
    }

    /// BLEND: identical to [`Surface::copy`] in spice-common.
    pub fn blend(
        &mut self,
        bbox: &Rect,
        clip: &Clip<'_>,
        blend: &Copy<'_>,
    ) -> Result<Option<Rect>> {
        self.copy(bbox, clip, blend)
    }

    /// OPAQUE: copy the source, then combine the brush into it with `rop`.
    pub fn opaque(
        &mut self,
        bbox: &Rect,
        clip: &Clip<'_>,
        opaque: &Opaque<'_>,
    ) -> Result<Option<Rect>> {
        let rop = opaque.rop.to_rop(RopInput::Brush, RopInput::Src);
        let rects = self.region(bbox, clip)?;
        if rop == Rop::NOOP || rects.is_empty() {
            return Ok(None);
        }
        check_pixmap(opaque.src, "source")?;
        let brush = self.resolve_brush(&opaque.brush)?;
        let mask = opaque
            .mask
            .as_ref()
            .map(|m| PlacedMask::new(m, bbox.left, bbox.top));
        self.blit(
            &rects,
            mask.as_ref(),
            bbox,
            opaque.src,
            &opaque.src_area,
            opaque.scale_mode,
            Rop::COPY,
        );
        self.draw_brush(&rects, mask.as_ref(), &brush, rop);
        Ok(self.finish(&rects))
    }

    fn solid(
        &mut self,
        bbox: &Rect,
        clip: &Clip<'_>,
        mask: Option<&Mask<'_>>,
        value: u32,
        rop: Rop,
    ) -> Result<Option<Rect>> {
        let rects = self.region(bbox, clip)?;
        if rects.is_empty() {
            return Ok(None);
        }
        let mask = mask.map(|m| PlacedMask::new(m, bbox.left, bbox.top));
        self.draw_brush(&rects, mask.as_ref(), &BrushOp::Solid(value), rop);
        Ok(self.finish(&rects))
    }

    /// BLACKNESS: set pixels to `0`.
    pub fn blackness(
        &mut self,
        bbox: &Rect,
        clip: &Clip<'_>,
        mask: Option<&Mask<'_>>,
    ) -> Result<Option<Rect>> {
        self.solid(bbox, clip, mask, 0, Rop::COPY)
    }

    /// WHITENESS: set every bit of the pixels.
    pub fn whiteness(
        &mut self,
        bbox: &Rect,
        clip: &Clip<'_>,
        mask: Option<&Mask<'_>>,
    ) -> Result<Option<Rect>> {
        self.solid(bbox, clip, mask, 0xffff_ffff, Rop::COPY)
    }

    /// INVERS: invert every bit of the pixels.
    pub fn invers(
        &mut self,
        bbox: &Rect,
        clip: &Clip<'_>,
        mask: Option<&Mask<'_>>,
    ) -> Result<Option<Rect>> {
        self.solid(bbox, clip, mask, 0, Rop::INVERT)
    }

    /// TRANSPARENT: copy source pixels except those equal to the key colour
    /// (compared in the surface's depth, ignoring alpha).
    pub fn transparent(
        &mut self,
        bbox: &Rect,
        clip: &Clip<'_>,
        t: &Transparent<'_>,
    ) -> Result<Option<Rect>> {
        let rects = self.region(bbox, clip)?;
        if rects.is_empty() {
            return Ok(None);
        }
        check_pixmap(t.src, "source")?;
        let format = self.format;
        let key = match format {
            SurfaceFormat::FMT_16_555 => rgb32_to_555(t.true_color),
            SurfaceFormat::FMT_16_565 => rgb32_to_565(t.true_color),
            SurfaceFormat::FMT_32_XRGB | SurfaceFormat::FMT_32_ARGB => t.true_color & 0xff_ffff,
            _ => 0,
        };
        let keyed = |dst: &mut [u8], src: &[u8]| {
            for (d, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0)
            {
                if key_of(format, u32::from_le_bytes(*s)) != key {
                    *d = *s;
                }
            }
        };
        self.with_source_rows(&rects, bbox, t.src, &t.src_area, ScaleMode::NEAREST, keyed);
        Ok(self.finish(&rects))
    }

    /// Feeds `f(dest_span, src_span)` for each span, reading the source
    /// unscaled (skipping pixels outside it) or nearest/bilinear-scaled
    /// (transparent black outside it).
    fn with_source_rows(
        &mut self,
        rects: &[Rect],
        bbox: &Rect,
        src: &Pixmap,
        src_area: &Rect,
        mode: ScaleMode,
        mut f: impl FnMut(&mut [u8], &[u8]),
    ) {
        if bbox.same_size(src_area) {
            let ox = i64::from(bbox.left) - i64::from(src_area.left);
            let oy = i64::from(bbox.top) - i64::from(src_area.top);
            let (sw, sh) = (i64::from(src.width), i64::from(src.height));
            for_each_span(rects, None, |y, x0, x1| {
                let sy = i64::from(y) - oy;
                if sy < 0 || sy >= sh {
                    return;
                }
                let sx0 = (i64::from(x0) - ox).max(0);
                let sx1 = (i64::from(x1) - ox).min(sw);
                if sx0 >= sx1 {
                    return;
                }
                let s = &src.row(sy as u32)[sx0 as usize * 4..sx1 as usize * 4];
                f(self.span_mut(y, (sx0 + ox) as i32, (sx1 + ox) as i32), s);
            });
        } else {
            let scaler = Scaler::new(src, src_area, bbox, mode);
            let mut scratch = Vec::new();
            for_each_span(rects, None, |y, x0, x1| {
                scaler.row(y, x0, x1, &mut scratch);
                f(self.span_mut(y, x0, x1), &scratch);
            });
        }
    }

    /// ALPHA_BLEND: premultiplied `src × alpha OVER dest`, like pixman.
    ///
    /// On a `32_xRGB` surface without `DEST_HAS_ALPHA` the destination is
    /// read as opaque, and afterwards the alpha bytes of the bounding box are
    /// cleared if the first one is `0xff` (spice-common `clear_dest_alpha`).
    /// Scaling always uses nearest-neighbour, as in spice-common.
    pub fn alpha_blend(
        &mut self,
        bbox: &Rect,
        clip: &Clip<'_>,
        ab: &AlphaBlend<'_>,
    ) -> Result<Option<Rect>> {
        let rects = self.region(bbox, clip)?;
        if ab.alpha == 0 || rects.is_empty() {
            return Ok(None);
        }
        check_pixmap(ab.src, "source")?;
        let dest_has_alpha = ab.flags.contains(AlphaFlags::DEST_HAS_ALPHA);
        let xrgb = self.format == SurfaceFormat::FMT_32_XRGB;
        let force_dest_opaque = !self.format.has_alpha() && !(xrgb && dest_has_alpha);
        let alpha = u32::from(ab.alpha);
        let blend = |dst: &mut [u8], src: &[u8]| {
            for (d, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0)
            {
                let s = scale_px(u32::from_le_bytes(*s), alpha);
                let mut dv = u32::from_le_bytes(*d);
                if force_dest_opaque {
                    dv |= 0xff00_0000;
                }
                *d = over(s, dv).to_le_bytes();
            }
        };
        self.with_source_rows(
            &rects,
            bbox,
            ab.src,
            &ab.src_area,
            ScaleMode::NEAREST,
            blend,
        );
        if xrgb && !dest_has_alpha {
            self.clear_dest_alpha(bbox);
        }
        Ok(self.finish(&rects))
    }

    /// spice-common `clear_dest_alpha`.
    fn clear_dest_alpha(&mut self, bbox: &Rect) {
        let Some(r) = bbox.intersect(&self.bounds()) else {
            return;
        };
        if self.pixmap.row(r.top as u32)[r.left as usize * 4 + 3] != 0xff {
            return;
        }
        for y in r.top..r.bottom {
            for px in self.span_mut(y, r.left, r.right).as_chunks_mut::<4>().0 {
                px[3] = 0;
            }
        }
    }

    /// ROP3: `dest = rop3(pattern, source, dest)` bitwise.
    ///
    /// For an unscaled source, `src_area` must lie inside the source image
    /// (spice-common rejects the command otherwise).
    pub fn rop3(&mut self, bbox: &Rect, clip: &Clip<'_>, r: &Rop3<'_>) -> Result<Option<Rect>> {
        let rects = self.region(bbox, clip)?;
        if rects.is_empty() {
            return Ok(None);
        }
        check_pixmap(r.src, "source")?;
        let same = bbox.same_size(&r.src_area);
        if same
            && (r.src_area.left < 0
                || r.src_area.top < 0
                || i64::from(r.src_area.right) > i64::from(r.src.width)
                || i64::from(r.src_area.bottom) > i64::from(r.src.height))
        {
            return Err(Error::protocol("rop3: source area outside source image"));
        }
        let brush = self.resolve_brush(&r.brush)?;
        let code = r.rop3;
        let mask = r
            .mask
            .as_ref()
            .map(|m| PlacedMask::new(m, bbox.left, bbox.top));
        let scaler = (!same).then(|| Scaler::new(r.src, &r.src_area, bbox, r.scale_mode));
        let ox = i64::from(bbox.left) - i64::from(r.src_area.left);
        let oy = i64::from(bbox.top) - i64::from(r.src_area.top);
        let mut srow = Vec::new();
        let mut prow = Vec::new();
        for_each_span(&rects, mask.as_ref(), |y, x0, x1| {
            match &scaler {
                Some(s) => s.row(y, x0, x1, &mut srow),
                None => {
                    // In bounds: src_area ⊂ src and [x0, x1) ⊂ bbox.
                    let sy = (i64::from(y) - oy) as u32;
                    let sx0 = (i64::from(x0) - ox) as usize;
                    srow.clear();
                    srow.extend_from_slice(&r.src.row(sy)[sx0 * 4..(sx0 + (x1 - x0) as usize) * 4]);
                }
            }
            match brush {
                BrushOp::Solid(c) => {
                    prow.clear();
                    for _ in x0..x1 {
                        prow.extend_from_slice(&c.to_le_bytes());
                    }
                }
                BrushOp::Tile { pixmap, pos } => {
                    let (tw, th) = (i64::from(pixmap.width), i64::from(pixmap.height));
                    let ty = (i64::from(y) - i64::from(pos.y)).rem_euclid(th) as u32;
                    let tx = (i64::from(x0) - i64::from(pos.x)).rem_euclid(tw) as usize;
                    tile_row(
                        pixmap.row(ty),
                        tw as usize,
                        tx,
                        (x1 - x0) as usize,
                        &mut prow,
                    );
                }
            }
            let dst = self.span_mut(y, x0, x1);
            for ((d, s), p) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(srow.as_chunks::<4>().0)
                .zip(prow.as_chunks::<4>().0)
            {
                let v = rop3(
                    code,
                    u32::from_le_bytes(*p),
                    u32::from_le_bytes(*s),
                    u32::from_le_bytes(*d),
                );
                *d = v.to_le_bytes();
            }
        });
        Ok(self.finish(&rects))
    }

    /// COPY_BITS: move the pixels at `src_pos` (same size as `bbox`) onto
    /// `bbox` within this surface, handling overlap like spice-common.
    pub fn copy_bits(
        &mut self,
        bbox: &Rect,
        clip: &Clip<'_>,
        src_pos: Point,
    ) -> Result<Option<Rect>> {
        let dx = i64::from(bbox.left) - i64::from(src_pos.x);
        let dy = i64::from(bbox.top) - i64::from(src_pos.y);
        if dx == 0 && dy == 0 {
            return Ok(None);
        }
        // Keep only destination pixels whose source lies inside the surface.
        let (w, h) = (i64::from(self.width()), i64::from(self.height()));
        let clamp = |v: i64| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let src_ok = Rect::new(clamp(dx), clamp(dy), clamp(dx + w), clamp(dy + h));
        let rects: Vec<Rect> = self
            .region(bbox, clip)?
            .iter()
            .filter_map(|r| r.intersect(&src_ok))
            .collect();
        if rects.is_empty() {
            return Ok(None);
        }
        let (dx, dy) = (dx as i32, dy as i32);
        let n = rects.len();
        // Same rect order as sw_canvas.c `copy_region`.
        if dy > 0 {
            if dx >= 0 {
                for r in rects.iter().rev() {
                    self.copy_rect(r, dx, dy);
                }
            } else {
                let mut i = n;
                while i > 0 {
                    let top = rects[i - 1].top;
                    let mut start = i - 1;
                    while start > 0 && rects[start - 1].top == top {
                        start -= 1;
                    }
                    for r in &rects[start..i] {
                        self.copy_rect(r, dx, dy);
                    }
                    i = start;
                }
            }
        } else if dx > 0 {
            let mut i = 0;
            while i < n {
                let top = rects[i].top;
                let mut end = i;
                while end < n && rects[end].top == top {
                    end += 1;
                }
                for r in rects[i..end].iter().rev() {
                    self.copy_rect(r, dx, dy);
                }
                i = end;
            }
        } else {
            for r in &rects {
                self.copy_rect(r, dx, dy);
            }
        }
        Ok(extents(&rects))
    }

    /// spice-common `spice_pixman_copy_rect`: copy the rect at `dest - (dx,
    /// dy)` onto `dest`, rows ordered so overlapping moves are safe.
    fn copy_rect(&mut self, dest: &Rect, dx: i32, dy: i32) {
        let stride = self.pixmap.stride;
        let len = (dest.right - dest.left) as usize * 4;
        let row = |x: i32, y: i32| y as usize * stride + x as usize * 4;
        let mut copy = |y: i32| {
            let s = row(dest.left - dx, y - dy);
            self.pixmap.data.copy_within(s..s + len, row(dest.left, y));
        };
        if dy > 0 {
            (dest.top..dest.bottom).rev().for_each(&mut copy);
        } else {
            (dest.top..dest.bottom).for_each(&mut copy);
        }
    }

    /// STROKE: not implemented yet.
    pub fn stroke(&mut self) -> Result<Option<Rect>> {
        Err(Error::unsupported("draw_stroke"))
    }

    /// TEXT: not implemented yet.
    pub fn text(&mut self) -> Result<Option<Rect>> {
        Err(Error::unsupported("draw_text"))
    }

    pub(crate) fn pixmap_mut_internal(&mut self) -> &mut Pixmap {
        &mut self.pixmap
    }

    pub(crate) fn region_for(&self, bbox: &Rect, clip: &Clip<'_>) -> Result<Vec<Rect>> {
        self.region(bbox, clip)
    }

    pub(crate) fn finish_for(&mut self, rects: &[Rect]) -> Option<Rect> {
        self.finish(rects)
    }
}
