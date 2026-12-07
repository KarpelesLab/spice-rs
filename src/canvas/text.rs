//! TEXT: raster glyph strings (spice-common `sw_canvas.c`
//! `canvas_draw_text` and `canvas_base.c` `canvas_get_str_mask`).

use super::raster::{color_to_pixel, get, over, scale_px};
use super::region::extents;
use super::surface::{BrushOp, Surface};
use super::types::{Brush, Clip, Point, Rect, Rop, Ropd, SurfaceFormat};
use crate::{Error, Result};

/// One raster glyph (SPICE `RasterGlyph`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Glyph<'a> {
    /// Where the glyph origin is rendered.
    pub render_pos: Point,
    /// Offset of the raster's top-left corner from `render_pos`.
    pub glyph_origin: Point,
    /// Raster width in pixels.
    pub width: u16,
    /// Raster height in rows.
    pub height: u16,
    /// `height` rows of `ceil(width * bpp / 8)` bytes; pixels MSB-first
    /// (1 bpp) or high nibble first (4 bpp).
    pub data: &'a [u8],
}

/// Parameters of a TEXT command.
#[derive(Clone, Copy, Debug)]
pub struct Text<'a> {
    /// The glyphs.
    pub glyphs: &'a [Glyph<'a>],
    /// Bits per glyph pixel: 1, 4 or 8. Anything else (vector glyphs) is
    /// unsupported.
    pub bpp: u8,
    /// Glyph rows are stored top-down. spice-common ignores this flag and
    /// always reads rows bottom-up; it is honoured here.
    pub top_down: bool,
    /// Area filled with `back_brush` first, unless it has zero width or
    /// height.
    pub back_area: Rect,
    /// Brush painted through the glyphs.
    pub fore_brush: Brush<'a>,
    /// Brush filling `back_area`.
    pub back_brush: Brush<'a>,
    /// Must be [`Ropd::OP_PUT`] when `back_area` is used.
    pub fore_mode: Ropd,
    /// Unused (as in spice-common).
    pub back_mode: Ropd,
}

/// A glyph's raster box (`canvas_raster_glyph_box`), as `i64` edges.
fn glyph_box(g: &Glyph<'_>) -> [i64; 4] {
    let left = i64::from(g.render_pos.x) + i64::from(g.glyph_origin.x);
    let top = i64::from(g.render_pos.y) + i64::from(g.glyph_origin.y);
    [
        left,
        top,
        left + i64::from(g.width),
        top + i64::from(g.height),
    ]
}

fn clamp_rect([l, t, r, b]: [i64; 4]) -> Rect {
    let c = |v: i64| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    Rect::new(c(l), c(t), c(r), c(b))
}

fn row_bytes(width: u16, bpp: u8) -> usize {
    (usize::from(width) * usize::from(bpp)).div_ceil(8)
}

impl Surface {
    /// TEXT, like spice-common's software canvas:
    ///
    /// 1. If the back area is not empty, it is filled with the back brush
    ///    (always `COPY`: `back_mode` is ignored, and `fore_mode` must be
    ///    exactly [`Ropd::OP_PUT`], otherwise the command is rejected).
    /// 2. The glyphs are merged into one alpha mask (`max` of overlapping
    ///    values; 1-bpp glyphs give `0`/`0xff`, 4-bpp ones `nibble << 4`,
    ///    8-bpp ones their byte) and the fore brush is composited through it
    ///    with pixman `OVER`: glyph alpha is coverage, blended rather than
    ///    thresholded. `fore_mode` plays no other role.
    ///
    /// Everything is clipped to `bbox ∩ clip`. On `32_xRGB` surfaces the
    /// alpha bytes of the string's bounding box are then cleared like after
    /// ALPHA_BLEND, and that box is part of the returned damage. Pattern
    /// brushes are treated as opaque. Glyph data shorter
    /// than its size is rejected before drawing; a `bpp` other than 1, 4 or
    /// 8 (vector glyphs) is [`Error::Unsupported`].
    pub fn text(&mut self, bbox: &Rect, clip: &Clip<'_>, text: &Text<'_>) -> Result<Option<Rect>> {
        let bpp = text.bpp;
        if !matches!(bpp, 1 | 4 | 8) {
            return Err(Error::unsupported("draw_text: vector glyphs"));
        }
        for g in text.glyphs {
            if g.data.len() < row_bytes(g.width, bpp) * usize::from(g.height) {
                return Err(Error::protocol("draw_text: glyph data too short"));
            }
        }
        // spice-common only stops early when `bbox ∩ clip` is empty; a box
        // off the surface still clears the string's alpha below.
        let dest_empty = bbox.is_empty()
            || match clip {
                Clip::None => false,
                Clip::Rects(r) => !r.iter().any(|r| r.intersect(bbox).is_some()),
            };
        if dest_empty {
            return Ok(None);
        }
        let rects = self.region_for(bbox, clip)?;
        let b = text.back_area;
        // spice-common `rect_is_empty`: inverted areas are not "empty".
        let use_back = b.top != b.bottom && b.left != b.right;
        if use_back && text.fore_mode != Ropd::OP_PUT {
            return Err(Error::protocol(
                "draw_text: back area with a fore mode other than OP_PUT",
            ));
        }
        let back_brush = if use_back {
            Some(self.resolve_brush(&text.back_brush)?)
        } else {
            None
        };
        let fore = match text.fore_brush {
            // spice-common: no pixman brush, no glyphs.
            Brush::None => None,
            ref br => Some(match self.resolve_brush(br)? {
                BrushOp::Solid(c) => BrushOp::Solid(match self.format() {
                    SurfaceFormat::FMT_8_A | SurfaceFormat::FMT_1_A => 0xff00_0000,
                    f => color_to_pixel(f, c) | 0xff00_0000,
                }),
                t => t,
            }),
        };

        let mut dirty = None;
        if let Some(brush) = back_brush {
            let back: Vec<Rect> = rects.iter().filter_map(|r| r.intersect(&b)).collect();
            if !back.is_empty() {
                self.draw_brush(&back, None, &brush, Rop::COPY);
                dirty = self.finish_for(&back);
            }
        }

        let (Some(fore), Some((first, rest))) = (fore, text.glyphs.split_first()) else {
            return Ok(dirty);
        };
        let bounds = rest.iter().fold(glyph_box(first), |a, g| {
            let r = glyph_box(g);
            [
                a[0].min(r[0]),
                a[1].min(r[1]),
                a[2].max(r[2]),
                a[3].max(r[3]),
            ]
        });
        let bounds = clamp_rect(bounds);
        if let Some(area) = extents(&rects).and_then(|e| e.intersect(&bounds)) {
            let mask = build_mask(text, &area);
            let (painted, touched) = self.paint_mask(&rects, &area, &mask, &fore);
            self.finish_for(&painted);
            if let Some(d) = touched {
                dirty = Some(dirty.map_or(d, |o: Rect| o.union(&d)));
            }
        }
        if self.format() == SurfaceFormat::FMT_32_XRGB {
            self.clear_dest_alpha(&bounds);
            // Report the box whose alpha may have changed, so callers that
            // keep shown surfaces opaque (the display channel) fix it up.
            if let Some(c) = bounds.intersect(&self.bounds()) {
                dirty = Some(dirty.map_or(c, |o: Rect| o.union(&c)));
            }
        }
        Ok(dirty)
    }

    /// Composites `fore` IN `mask` OVER the surface within `rects ∩ area`,
    /// returning the rectangles visited and the extents of the pixels
    /// actually painted.
    fn paint_mask(
        &mut self,
        rects: &[Rect],
        area: &Rect,
        mask: &[u8],
        fore: &BrushOp<'_>,
    ) -> (Vec<Rect>, Option<Rect>) {
        let aw = area.width() as usize;
        let mut painted = Vec::new();
        let mut touched: Option<Rect> = None;
        for r in rects.iter().filter_map(|r| r.intersect(area)) {
            painted.push(r);
            for y in r.top..r.bottom {
                let mrow = &mask[(y - area.top) as usize * aw..][..aw];
                let row = self.pixmap_mut_internal().row_mut(y as u32);
                for x in r.left..r.right {
                    let m = u32::from(mrow[(x - area.left) as usize]);
                    if m == 0 {
                        continue;
                    }
                    let p = Rect::new(x, y, x + 1, y + 1);
                    touched = Some(touched.map_or(p, |t| t.union(&p)));
                    let s = match *fore {
                        BrushOp::Solid(c) => c,
                        BrushOp::Tile { pixmap, pos } => {
                            let tx = (i64::from(x) - i64::from(pos.x))
                                .rem_euclid(i64::from(pixmap.width));
                            let ty = (i64::from(y) - i64::from(pos.y))
                                .rem_euclid(i64::from(pixmap.height));
                            get(pixmap.row(ty as u32), tx as usize) | 0xff00_0000
                        }
                    };
                    let px = &mut row[x as usize * 4..x as usize * 4 + 4];
                    // pixman's OVER fast paths use the stored alpha byte
                    // even on `x8r8g8b8` destinations.
                    let d = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                    px.copy_from_slice(&over(scale_px(s, m), d).to_le_bytes());
                }
            }
        }
        (painted, touched)
    }
}

/// `canvas_get_str_mask`, restricted to `area`: one byte of alpha per pixel.
fn build_mask(text: &Text<'_>, area: &Rect) -> Vec<u8> {
    let aw = area.width() as usize;
    let mut mask = vec![0u8; aw * area.height() as usize];
    let bpp = text.bpp;
    for g in text.glyphs {
        let bx = glyph_box(g);
        let Some(vis) = clamp_rect(bx).intersect(area) else {
            continue;
        };
        let stride = row_bytes(g.width, bpp);
        let h = usize::from(g.height);
        for y in vis.top..vis.bottom {
            let r = (i64::from(y) - bx[1]) as usize;
            // Rows are bottom-up unless flagged top-down.
            let src_row = if text.top_down { r } else { h - 1 - r };
            let src = &g.data[src_row * stride..][..stride];
            let mrow = &mut mask[(y - area.top) as usize * aw..][..aw];
            for x in vis.left..vis.right {
                let c = (i64::from(x) - bx[0]) as usize;
                let v = match bpp {
                    1 => {
                        if src[c / 8] & (0x80 >> (c % 8)) != 0 {
                            0xff
                        } else {
                            0
                        }
                    }
                    4 => {
                        let byte = src[c / 2];
                        if c.is_multiple_of(2) {
                            byte & 0xf0
                        } else {
                            byte << 4
                        }
                    }
                    _ => src[c],
                };
                let m = &mut mrow[(x - area.left) as usize];
                *m = (*m).max(v);
            }
        }
    }
    mask
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Pixmap;

    const XRGB: SurfaceFormat = SurfaceFormat::FMT_32_XRGB;
    const ARGB: SurfaceFormat = SurfaceFormat::FMT_32_ARGB;

    fn glyph(x: i32, y: i32, width: u16, height: u16, data: &[u8]) -> Glyph<'_> {
        Glyph {
            render_pos: Point::new(x, y),
            glyph_origin: Point::new(0, 0),
            width,
            height,
            data,
        }
    }

    fn text<'a>(glyphs: &'a [Glyph<'a>], bpp: u8, color: u32) -> Text<'a> {
        Text {
            glyphs,
            bpp,
            top_down: false,
            back_area: Rect::default(),
            fore_brush: Brush::Solid(color),
            back_brush: Brush::None,
            fore_mode: Ropd::OP_PUT,
            back_mode: Ropd::default(),
        }
    }

    fn draw(s: &mut Surface, t: &Text<'_>) -> Result<Option<Rect>> {
        let b = s.bounds();
        s.text(&b, &Clip::None, t)
    }

    fn px(s: &Surface) -> Vec<Vec<u32>> {
        (0..s.height())
            .map(|y| (0..s.width()).map(|x| s.pixel(x, y).unwrap()).collect())
            .collect()
    }

    #[test]
    fn a1_glyph_bottom_up_msb_first() {
        let mut s = Surface::new(0, 6, 3, XRGB).unwrap();
        // Rows are stored bottom-up.
        let data = [0b1000_0000, 0b0100_0000, 0b1111_0000];
        let g = [glyph(1, 0, 4, 3, &data)];
        let d = draw(&mut s, &text(&g, 1, 0x00ff_ffff)).unwrap();
        assert_eq!(d, Some(Rect::new(1, 0, 5, 3)));
        // Painted opaque, then the string box's alpha is cleared (32_xRGB,
        // first pixel opaque), like spice-common's `clear_dest_alpha`.
        let w = 0x00ff_ffff;
        assert_eq!(
            px(&s),
            vec![
                vec![0, w, w, w, w, 0],
                vec![0, 0, w, 0, 0, 0],
                vec![0, w, 0, 0, 0, 0],
            ]
        );
        // With top_down the rows are taken in order.
        let mut s = Surface::new(0, 6, 3, ARGB).unwrap();
        let mut t = text(&g, 1, 0x00ff_ffff);
        t.top_down = true;
        draw(&mut s, &t).unwrap();
        let o = 0xffff_ffff;
        assert_eq!(
            px(&s),
            vec![
                vec![0, o, 0, 0, 0, 0],
                vec![0, 0, o, 0, 0, 0],
                vec![0, o, o, o, o, 0],
            ]
        );
    }

    #[test]
    fn a4_and_a8_are_alpha_blended() {
        let mut s = Surface::new(0, 4, 1, ARGB).unwrap();
        // Nibbles map to `n << 4` (0xf → 0xf0), high nibble first.
        let g = [glyph(0, 0, 3, 1, &[0xf8, 0x10])];
        draw(&mut s, &text(&g, 4, 0x00ff_0000)).unwrap();
        assert_eq!(px(&s), vec![vec![0xf0f0_0000, 0x8080_0000, 0x1010_0000, 0]]);

        let mut s = Surface::new(0, 1, 2, ARGB).unwrap();
        let g = [glyph(0, 0, 1, 2, &[0x40, 0xff])];
        draw(&mut s, &text(&g, 8, 0x0000_ff00)).unwrap();
        assert_eq!(px(&s), vec![vec![0xff00_ff00], vec![0x4000_4000]]);

        // OVER an opaque destination.
        let mut s = Surface::new(0, 1, 1, XRGB).unwrap();
        s.fill(
            &Rect::new(0, 0, 1, 1),
            &Clip::None,
            &super::super::Fill {
                brush: Brush::Solid(0xff00_00ff),
                rop: Ropd::OP_PUT,
                mask: None,
            },
        )
        .unwrap();
        let g = [glyph(0, 0, 1, 1, &[0x80])];
        draw(&mut s, &text(&g, 8, 0x00ff_0000)).unwrap();
        // Half red over blue; the alpha stays opaque, then is cleared.
        assert_eq!(s.pixel(0, 0), Some(0x0080_007f));
    }

    #[test]
    fn overlapping_glyphs_take_the_max() {
        let mut s = Surface::new(0, 2, 1, ARGB).unwrap();
        let g = [
            glyph(0, 0, 2, 1, &[0x40, 0xc0]),
            glyph(0, 0, 2, 1, &[0x80, 0x10]),
        ];
        draw(&mut s, &text(&g, 8, 0x00ff_ffff)).unwrap();
        assert_eq!(px(&s), vec![vec![0x8080_8080, 0xc0c0_c0c0]]);
    }

    #[test]
    fn back_area_then_glyphs() {
        let mut s = Surface::new(0, 4, 2, XRGB).unwrap();
        let g = [glyph(1, 1, 1, 1, &[0x80])];
        let mut t = text(&g, 1, 0x00ff_ffff);
        t.back_area = Rect::new(0, 0, 4, 2);
        t.back_brush = Brush::Solid(0x0000_00ff);
        t.back_mode = Ropd::OP_XOR; // ignored, as in spice-common
        let d = draw(&mut s, &t).unwrap();
        assert_eq!(d, Some(Rect::new(0, 0, 4, 2)));
        let b = 0x0000_00ff;
        assert_eq!(px(&s), vec![vec![b; 4], vec![b, 0x00ff_ffff, b, b]]);

        // A back area needs fore_mode == OP_PUT ...
        t.fore_mode = Ropd::OP_XOR;
        assert!(draw(&mut s, &t).is_err());
        // ... even an inverted one (spice-common `rect_is_empty`).
        t.back_area = Rect::new(3, 0, 1, 2);
        assert!(draw(&mut s, &t).is_err());
        // A zero-width one is skipped.
        t.back_area = Rect::new(1, 0, 1, 2);
        assert!(draw(&mut s, &t).is_ok());

        // No fore brush: only the back area.
        let mut s = Surface::new(0, 2, 1, ARGB).unwrap();
        let mut t = text(&g, 1, 0);
        t.fore_brush = Brush::None;
        t.back_area = Rect::new(0, 0, 1, 1);
        t.back_brush = Brush::Solid(0x1234_5678);
        assert_eq!(draw(&mut s, &t).unwrap(), Some(Rect::new(0, 0, 1, 1)));
        assert_eq!(px(&s), vec![vec![0x1234_5678, 0]]);
    }

    #[test]
    fn clip_and_bbox() {
        let mut s = Surface::new(0, 4, 2, ARGB).unwrap();
        let data = [0xff; 8];
        let g = [glyph(0, 0, 4, 2, &data)];
        let clip = [Rect::new(1, 0, 2, 1), Rect::new(3, 1, 9, 9)];
        let t = text(&g, 8, 0x00ff_ffff);
        let d = s
            .text(&Rect::new(0, 0, 4, 2), &Clip::Rects(&clip), &t)
            .unwrap();
        assert_eq!(d, Some(Rect::new(1, 0, 4, 2)));
        let o = 0xffff_ffff;
        assert_eq!(px(&s), vec![vec![0, o, 0, 0], vec![0, 0, 0, o]]);
        let mut s = Surface::new(0, 4, 2, ARGB).unwrap();
        let d = s.text(&Rect::new(2, 1, 3, 2), &Clip::None, &t).unwrap();
        assert_eq!(d, Some(Rect::new(2, 1, 3, 2)));
        assert_eq!(px(&s), vec![vec![0; 4], vec![0, 0, o, 0]]);
    }

    #[test]
    fn pattern_fore_brush_is_opaque() {
        let mut tile = Pixmap::new(2, 1).unwrap();
        tile.data.copy_from_slice(&[1, 0, 0, 0, 2, 0, 0, 0]);
        let mut s = Surface::new(0, 3, 1, ARGB).unwrap();
        let g = [glyph(0, 0, 3, 1, &[0xe0])];
        let mut t = text(&g, 1, 0);
        t.fore_brush = Brush::Pattern {
            pixmap: &tile,
            pos: Point::new(1, 0),
        };
        draw(&mut s, &t).unwrap();
        assert_eq!(px(&s), vec![vec![0xff00_0002, 0xff00_0001, 0xff00_0002]]);
    }

    #[test]
    fn hostile_glyphs() {
        let mut s = Surface::new(0, 8, 8, XRGB).unwrap();
        // Data shorter than width × height.
        let g = [glyph(0, 0, 9, 2, &[0xff, 0xff, 0xff])];
        assert!(draw(&mut s, &text(&g, 1, 1)).is_err());
        assert!(s.pixmap().data.iter().all(|&b| b == 0));
        // Unknown depth.
        assert!(matches!(
            draw(&mut s, &text(&[], 2, 1)),
            Err(Error::Unsupported(_))
        ));
        // No glyphs.
        assert_eq!(draw(&mut s, &text(&[], 8, 1)).unwrap(), None);
        // Extreme positions: the mask only covers the surface.
        let big = vec![0xffu8; 65535];
        let g = [
            Glyph {
                render_pos: Point::new(i32::MAX, i32::MAX),
                glyph_origin: Point::new(i32::MAX, i32::MAX),
                width: 65535,
                height: 1,
                data: &big,
            },
            Glyph {
                render_pos: Point::new(i32::MIN, i32::MIN),
                glyph_origin: Point::new(i32::MIN, i32::MIN),
                width: 1,
                height: 1,
                data: &big,
            },
            glyph(-3, 7, 65535, 1, &big),
        ];
        let mut a = Surface::new(0, 8, 8, ARGB).unwrap();
        let d = draw(&mut a, &text(&g, 8, 0x00ff_ffff)).unwrap();
        assert_eq!(d, Some(Rect::new(0, 7, 8, 8)));
        // On 32_xRGB the damage includes the string box (alpha clearing).
        let d = draw(&mut s, &text(&g, 8, 0x00ff_ffff)).unwrap();
        assert_eq!(d, Some(Rect::new(0, 0, 8, 8)));
    }

    #[test]
    fn random_text() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let formats = [
            XRGB,
            ARGB,
            SurfaceFormat::FMT_16_555,
            SurfaceFormat::FMT_16_565,
            SurfaceFormat::FMT_8_A,
            SurfaceFormat::FMT_1_A,
        ];
        let pool: Vec<u8> = (0..4096).map(|_| rnd() as u8).collect();
        let c = |v: u64| (v % 30) as i32 - 5;
        for _ in 0..500 {
            let (w, h) = (1 + rnd() % 20, 1 + rnd() % 20);
            let fmt = formats[(rnd() % formats.len() as u64) as usize];
            let mut s = Surface::new(0, w as u32, h as u32, fmt).unwrap();
            let bpp = [1, 4, 8, 3][(rnd() % 4) as usize];
            let mut glyphs = Vec::new();
            for _ in 0..rnd() % 5 {
                let gw = (rnd() % 16) as u16;
                let gh = (rnd() % 16) as u16;
                let need = (usize::from(gw) * usize::from(bpp)).div_ceil(8) * usize::from(gh);
                let off = (rnd() % 2048) as usize;
                let len = if rnd() % 8 == 0 { need / 2 } else { need };
                glyphs.push(Glyph {
                    render_pos: Point::new((rnd() % 40) as i32 - 10, (rnd() % 40) as i32 - 10),
                    glyph_origin: Point::new((rnd() % 8) as i32 - 4, (rnd() % 8) as i32 - 4),
                    width: gw,
                    height: gh,
                    data: &pool[off..off + len],
                });
            }
            let t = Text {
                glyphs: &glyphs,
                bpp,
                top_down: rnd() % 2 == 0,
                back_area: Rect::new(c(rnd()), c(rnd()), c(rnd()), c(rnd())),
                fore_brush: Brush::Solid(rnd() as u32),
                back_brush: Brush::Solid(rnd() as u32),
                fore_mode: if rnd() % 4 == 0 {
                    Ropd::OP_XOR
                } else {
                    Ropd::OP_PUT
                },
                back_mode: Ropd(rnd() as u16),
            };
            let bbox = Rect::new(c(rnd()), c(rnd()), c(rnd()), c(rnd()));
            let before = s.pixmap().clone();
            if let Ok(Some(d)) = s.text(&bbox, &Clip::None, &t) {
                assert!(d.left >= 0 && d.top >= 0);
                assert!(d.right <= w as i32 && d.bottom <= h as i32);
                if fmt == ARGB {
                    for y in 0..h as u32 {
                        for x in 0..w as u32 {
                            let p = Rect::new(x as i32, y as i32, x as i32 + 1, y as i32 + 1);
                            if p.intersect(&d).is_none() {
                                assert_eq!(s.pixel(x, y), Some(get(before.row(y), x as usize)));
                            }
                        }
                    }
                }
            }
        }
    }
}
