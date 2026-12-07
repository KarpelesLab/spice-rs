//! Draw-op tests on small surfaces with exact expected pixels, plus hostile
//! and randomized inputs.

use super::*;
use crate::Pixmap;

const XRGB: SurfaceFormat = SurfaceFormat::FMT_32_XRGB;
const ARGB: SurfaceFormat = SurfaceFormat::FMT_32_ARGB;

fn surf(w: u32, h: u32, f: SurfaceFormat) -> Surface {
    Surface::new(1, w, h, f).unwrap()
}

/// Pixmap from rows of `0xAARRGGBB` values.
fn pm(rows: &[&[u32]]) -> Pixmap {
    let mut p = Pixmap::new(rows[0].len() as u32, rows.len() as u32).unwrap();
    for (y, r) in rows.iter().enumerate() {
        for (x, v) in r.iter().enumerate() {
            p.row_mut(y as u32)[x * 4..x * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
    }
    p
}

/// All pixels of a surface, row-major.
fn dump(s: &Surface) -> Vec<Vec<u32>> {
    (0..s.height())
        .map(|y| (0..s.width()).map(|x| s.pixel(x, y).unwrap()).collect())
        .collect()
}

fn fill_with(s: &mut Surface, r: Rect, brush: Brush<'_>, rop: Ropd) -> Option<Rect> {
    s.fill(
        &r,
        &Clip::None,
        &Fill {
            brush,
            rop,
            mask: None,
        },
    )
    .unwrap()
}

fn copy_params<'a>(src: &'a Pixmap, src_area: Rect) -> Copy<'a> {
    Copy {
        src,
        src_area,
        rop: Ropd::OP_PUT,
        scale_mode: ScaleMode::NEAREST,
        mask: None,
    }
}

#[test]
fn fill_solid_put() {
    let mut s = surf(4, 3, XRGB);
    let d = fill_with(
        &mut s,
        Rect::new(1, 1, 3, 5),
        Brush::Solid(0x0011_2233),
        Ropd::OP_PUT,
    );
    assert_eq!(d, Some(Rect::new(1, 1, 3, 3)));
    let c = 0x0011_2233;
    assert_eq!(
        dump(&s),
        [[0, 0, 0, 0], [0, c, c, 0], [0, c, c, 0]].map(Vec::from)
    );
}

#[test]
fn fill_rops() {
    let mut s = surf(2, 1, XRGB);
    fill_with(
        &mut s,
        Rect::new(0, 0, 2, 1),
        Brush::Solid(0x00f0_f0f0),
        Ropd::OP_PUT,
    );
    fill_with(
        &mut s,
        Rect::new(0, 0, 1, 1),
        Brush::Solid(0x00ff_00ff),
        Ropd::OP_XOR,
    );
    assert_eq!(dump(&s)[0], [0x000f_f00f, 0x00f0_f0f0]);
    // !brush & dest
    fill_with(
        &mut s,
        Rect::new(0, 0, 2, 1),
        Brush::Solid(0x0000_00ff),
        Ropd::OP_AND | Ropd::INVERS_BRUSH,
    );
    assert_eq!(dump(&s)[0], [0x000f_f000, 0x00f0_f000]);
    // `None OR dest` leaves pixels unchanged but still counts as drawn.
    assert!(fill_with(&mut s, Rect::new(0, 0, 2, 1), Brush::None, Ropd::OP_OR).is_some());
    assert_eq!(dump(&s)[0], [0x000f_f000, 0x00f0_f000]);
    // Brush::None still runs the rop: invert dest.
    fill_with(&mut s, Rect::new(1, 0, 2, 1), Brush::None, Ropd::OP_INVERS);
    assert_eq!(dump(&s)[0], [0x000f_f000, 0xff0f_0fff]);
    fill_with(
        &mut s,
        Rect::new(0, 0, 1, 1),
        Brush::None,
        Ropd::OP_WHITENESS,
    );
    assert_eq!(s.pixel(0, 0), Some(0xffff_ffff));
}

#[test]
fn fill_pattern_tiles() {
    let tile = pm(&[&[1, 2], &[3, 4]]);
    let mut s = surf(4, 3, XRGB);
    fill_with(
        &mut s,
        Rect::new(0, 0, 4, 3),
        Brush::Pattern {
            pixmap: &tile,
            pos: Point::new(1, -1),
        },
        Ropd::OP_PUT,
    );
    // Tile pixel (0,0) lands at (1,-1): x parity flips, y parity flips.
    assert_eq!(
        dump(&s),
        [[4, 3, 4, 3], [2, 1, 2, 1], [4, 3, 4, 3]].map(Vec::from)
    );
    let empty = Pixmap::new(0, 0).unwrap();
    let r = s.fill(
        &Rect::new(0, 0, 1, 1),
        &Clip::None,
        &Fill {
            brush: Brush::Pattern {
                pixmap: &empty,
                pos: Point::default(),
            },
            rop: Ropd::OP_PUT,
            mask: None,
        },
    );
    assert!(r.is_err());
}

#[test]
fn clip_rects_union_once() {
    // Two overlapping clip rects with XOR: the overlap must be toggled once.
    let mut s = surf(4, 1, XRGB);
    let clip = [Rect::new(0, 0, 3, 1), Rect::new(1, 0, 4, 1)];
    let d = s
        .fill(
            &Rect::new(0, 0, 4, 1),
            &Clip::Rects(&clip),
            &Fill {
                brush: Brush::Solid(0xff),
                rop: Ropd::OP_XOR,
                mask: None,
            },
        )
        .unwrap();
    assert_eq!(d, Some(Rect::new(0, 0, 4, 1)));
    assert_eq!(dump(&s)[0], [0xff; 4]);
    // Clip excluding part of the bbox.
    let mut s = surf(4, 2, XRGB);
    let clip = [Rect::new(2, 1, 9, 9)];
    s.fill(
        &Rect::new(0, 0, 4, 2),
        &Clip::Rects(&clip),
        &Fill {
            brush: Brush::Solid(7),
            rop: Ropd::OP_PUT,
            mask: None,
        },
    )
    .unwrap();
    assert_eq!(dump(&s), [[0, 0, 0, 0], [0, 0, 7, 7]].map(Vec::from));
    // Empty clip list draws nothing.
    let d = s
        .fill(
            &Rect::new(0, 0, 4, 2),
            &Clip::Rects(&[]),
            &Fill {
                brush: Brush::Solid(9),
                rop: Ropd::OP_PUT,
                mask: None,
            },
        )
        .unwrap();
    assert_eq!(d, None);
}

#[test]
fn fill_with_mask() {
    let bits = Bitmask::from_packed(3, 1, 1, &[0b1010_0000], false, true).unwrap();
    for invert in [false, true] {
        let mut s = surf(5, 1, XRGB);
        s.fill(
            &Rect::new(1, 0, 5, 1),
            &Clip::None,
            &Fill {
                brush: Brush::Solid(5),
                rop: Ropd::OP_PUT,
                mask: Some(Mask {
                    bitmap: &bits,
                    pos: Point::new(0, 0),
                    invert,
                }),
            },
        )
        .unwrap();
        // Mask covers x = 1..4; pixel 4 is outside the mask: never drawn.
        let want = if invert {
            [0, 0, 5, 0, 0]
        } else {
            [0, 5, 0, 5, 0]
        };
        assert_eq!(dump(&s)[0], want, "invert={invert}");
    }
    // Mask offset: pos (1, 0) shifts the bits left by one.
    let mut s = surf(3, 1, XRGB);
    s.blackness(
        &Rect::new(0, 0, 3, 1),
        &Clip::None,
        Some(&Mask {
            bitmap: &bits,
            pos: Point::new(1, 0),
            invert: false,
        }),
    )
    .unwrap();
    s.invers(
        &Rect::new(0, 0, 3, 1),
        &Clip::None,
        Some(&Mask {
            bitmap: &bits,
            pos: Point::new(1, 0),
            invert: false,
        }),
    )
    .unwrap();
    assert_eq!(dump(&s)[0], [0, 0xffff_ffff, 0]);
}

#[test]
fn copy_same_size_and_offsets() {
    let src = pm(&[&[1, 2, 3], &[4, 5, 6]]);
    let mut s = surf(4, 3, XRGB);
    // src_area (1,0)-(3,2) onto (2,1)-(4,3).
    let d = s
        .copy(
            &Rect::new(2, 1, 4, 3),
            &Clip::None,
            &copy_params(&src, Rect::new(1, 0, 3, 2)),
        )
        .unwrap();
    assert_eq!(d, Some(Rect::new(2, 1, 4, 3)));
    assert_eq!(
        dump(&s),
        [[0, 0, 0, 0], [0, 0, 2, 3], [0, 0, 5, 6]].map(Vec::from)
    );
    // src_area partially outside the source: those pixels stay untouched.
    let mut s = surf(3, 1, XRGB);
    fill_with(&mut s, Rect::new(0, 0, 3, 1), Brush::Solid(9), Ropd::OP_PUT);
    s.copy(
        &Rect::new(0, 0, 3, 1),
        &Clip::None,
        &copy_params(&src, Rect::new(-1, 1, 2, 2)),
    )
    .unwrap();
    assert_eq!(dump(&s)[0], [9, 4, 5]);
}

#[test]
fn copy_with_rop() {
    let src = pm(&[&[0x0f0f_0f0f, 0x0000_ffff]]);
    let mut s = surf(2, 1, XRGB);
    fill_with(
        &mut s,
        Rect::new(0, 0, 2, 1),
        Brush::Solid(0x00ff_ff00),
        Ropd::OP_PUT,
    );
    let mut c = copy_params(&src, Rect::new(0, 0, 2, 1));
    c.rop = Ropd::OP_AND | Ropd::INVERS_SRC; // !src & dest
    s.copy(&Rect::new(0, 0, 2, 1), &Clip::None, &c).unwrap();
    assert_eq!(dump(&s)[0], [0x00f0_f000, 0x00ff_0000]);
    // INVERS_BRUSH is irrelevant to COPY.
    let mut c = copy_params(&src, Rect::new(0, 0, 2, 1));
    c.rop = Ropd::OP_PUT | Ropd::INVERS_BRUSH;
    s.copy(&Rect::new(0, 0, 2, 1), &Clip::None, &c).unwrap();
    assert_eq!(dump(&s)[0], [0x0f0f_0f0f, 0x0000_ffff]);
    // A descriptor without an operator bit behaves as OP_PUT.
    fill_with(&mut s, Rect::new(0, 0, 2, 1), Brush::Solid(0), Ropd::OP_PUT);
    let mut c = copy_params(&src, Rect::new(0, 0, 2, 1));
    c.rop = Ropd(0);
    s.copy(&Rect::new(0, 0, 2, 1), &Clip::None, &c).unwrap();
    assert_eq!(dump(&s)[0], [0x0f0f_0f0f, 0x0000_ffff]);
}

#[test]
fn copy_scaled_nearest_and_interpolate() {
    let src = pm(&[&[1, 2], &[3, 4]]);
    let mut s = surf(4, 4, XRGB);
    s.copy(
        &Rect::new(0, 0, 4, 4),
        &Clip::None,
        &copy_params(&src, Rect::new(0, 0, 2, 2)),
    )
    .unwrap();
    assert_eq!(
        dump(&s),
        [[1, 1, 2, 2], [1, 1, 2, 2], [3, 3, 4, 4], [3, 3, 4, 4]].map(Vec::from)
    );
    // Downscale 4x4 -> 2x2 picks every other pixel (centres at 1.0, 3.0 -> index 0, 2).
    let big = pm(&[
        &[1, 2, 3, 4],
        &[5, 6, 7, 8],
        &[9, 10, 11, 12],
        &[13, 14, 15, 16],
    ]);
    let mut s = surf(2, 2, XRGB);
    s.copy(
        &Rect::new(0, 0, 2, 2),
        &Clip::None,
        &copy_params(&big, Rect::new(0, 0, 4, 4)),
    )
    .unwrap();
    assert_eq!(dump(&s), [[1, 3], [9, 11]].map(Vec::from));

    // Bilinear 1x2 -> 1x4 ... horizontal: black|white over 4 pixels.
    let bw = pm(&[&[0xff00_0000, 0xffff_ffff]]);
    let mut s = surf(4, 1, ARGB);
    let mut c = copy_params(&bw, Rect::new(0, 0, 2, 1));
    c.scale_mode = ScaleMode::INTERPOLATE;
    s.copy(&Rect::new(0, 0, 4, 1), &Clip::None, &c).unwrap();
    // Sample points 0.25, 0.75, 1.25, 1.75 → minus 0.5 → -0.25 (0.75 of px0,
    // 0.25 of transparent px-1), 0.25, 0.75, 1.25 (0.75 px1 + 0.25 transparent).
    let row = &dump(&s)[0];
    assert_eq!(row[1], 0xff3f_3f3f); // pixman truncates
    assert_eq!(row[2], 0xffbf_bfbf);
    assert_eq!(row[0], 0xbf00_0000);
    assert_eq!(row[3], 0xbfbf_bfbf);
}

#[test]
fn copy_scaled_with_rop_and_clip() {
    let src = pm(&[&[0xff]]);
    let mut s = surf(3, 1, XRGB);
    fill_with(
        &mut s,
        Rect::new(0, 0, 3, 1),
        Brush::Solid(0x0f),
        Ropd::OP_PUT,
    );
    let mut c = copy_params(&src, Rect::new(0, 0, 1, 1));
    c.rop = Ropd::OP_XOR;
    let clip = [Rect::new(1, 0, 2, 1)];
    s.copy(&Rect::new(0, 0, 3, 1), &Clip::Rects(&clip), &c)
        .unwrap();
    assert_eq!(dump(&s)[0], [0x0f, 0xf0, 0x0f]);
}

#[test]
fn opaque_src_then_brush() {
    let src = pm(&[&[0x00ff_0000, 0x0000_ff00]]);
    let mut s = surf(2, 1, XRGB);
    let o = Opaque {
        src: &src,
        src_area: Rect::new(0, 0, 2, 1),
        brush: Brush::Solid(0x0000_00ff),
        rop: Ropd::OP_OR,
        scale_mode: ScaleMode::NEAREST,
        mask: None,
    };
    s.opaque(&Rect::new(0, 0, 2, 1), &Clip::None, &o).unwrap();
    assert_eq!(dump(&s)[0], [0x00ff_00ff, 0x0000_ffff]);
    // INVERS_SRC here inverts the copied source (the rop's "dest").
    let o = Opaque {
        rop: Ropd::OP_AND | Ropd::INVERS_SRC,
        brush: Brush::Solid(0x00ff_ffff),
        ..o
    };
    s.opaque(&Rect::new(0, 0, 2, 1), &Clip::None, &o).unwrap();
    assert_eq!(dump(&s)[0], [0x0000_ffff, 0x00ff_00ff]);
}

#[test]
fn blackness_whiteness_invers() {
    let mut s = surf(3, 1, XRGB);
    s.whiteness(&Rect::new(0, 0, 2, 1), &Clip::None, None)
        .unwrap();
    assert_eq!(dump(&s)[0], [0xffff_ffff, 0xffff_ffff, 0]);
    s.blackness(&Rect::new(1, 0, 3, 1), &Clip::None, None)
        .unwrap();
    assert_eq!(dump(&s)[0], [0xffff_ffff, 0, 0]);
    s.invers(&Rect::new(0, 0, 3, 1), &Clip::None, None).unwrap();
    assert_eq!(dump(&s)[0], [0, 0xffff_ffff, 0xffff_ffff]);
}

#[test]
fn transparent_color_key() {
    let src = pm(&[&[0xff12_3456, 0x0012_3456, 0x0065_4321]]);
    let mut s = surf(3, 1, XRGB);
    fill_with(&mut s, Rect::new(0, 0, 3, 1), Brush::Solid(7), Ropd::OP_PUT);
    let t = Transparent {
        src: &src,
        src_area: Rect::new(0, 0, 3, 1),
        src_color: 0,
        true_color: 0xab12_3456, // alpha byte ignored
    };
    s.transparent(&Rect::new(0, 0, 3, 1), &Clip::None, &t)
        .unwrap();
    assert_eq!(dump(&s)[0], [7, 7, 0x0065_4321]);
    // Scaled (nearest): 3 -> 6.
    let mut s = surf(6, 1, XRGB);
    s.transparent(&Rect::new(0, 0, 6, 1), &Clip::None, &t)
        .unwrap();
    assert_eq!(dump(&s)[0], [0, 0, 0, 0, 0x0065_4321, 0x0065_4321]);
}

#[test]
fn alpha_blend_argb() {
    let src = pm(&[&[0x8080_0000, 0xff00_ff00]]); // half red (premultiplied), opaque green
    let mut s = surf(2, 1, ARGB);
    fill_with(
        &mut s,
        Rect::new(0, 0, 2, 1),
        Brush::Solid(0xff00_00ff),
        Ropd::OP_PUT,
    );
    let ab = AlphaBlend {
        flags: AlphaFlags::default(),
        alpha: 0xff,
        src: &src,
        src_area: Rect::new(0, 0, 2, 1),
    };
    s.alpha_blend(&Rect::new(0, 0, 2, 1), &Clip::None, &ab)
        .unwrap();
    // 0x80 + 0xff*(1-0x80/255)=0x7f → blue 0x7f, red 0x80.
    assert_eq!(dump(&s)[0], [0xff80_007f, 0xff00_ff00]);
    // Global alpha 0 draws nothing.
    let ab0 = AlphaBlend { alpha: 0, ..ab };
    assert_eq!(
        s.alpha_blend(&Rect::new(0, 0, 2, 1), &Clip::None, &ab0)
            .unwrap(),
        None
    );
    // Global alpha halves the opaque green over blue.
    let mut s = surf(1, 1, ARGB);
    fill_with(
        &mut s,
        Rect::new(0, 0, 1, 1),
        Brush::Solid(0xff00_00ff),
        Ropd::OP_PUT,
    );
    let ab = AlphaBlend {
        alpha: 0x80,
        src_area: Rect::new(1, 0, 2, 1),
        ..ab
    };
    s.alpha_blend(&Rect::new(0, 0, 1, 1), &Clip::None, &ab)
        .unwrap();
    assert_eq!(s.pixel(0, 0), Some(0xff00_807f));
}

#[test]
fn alpha_blend_xrgb_clears_alpha() {
    let src = pm(&[&[0x8080_0000]]);
    // Dest alpha byte 0 on xRGB is treated as opaque; result alpha ends 0xff
    // then gets cleared by clear_dest_alpha.
    let mut s = surf(2, 1, XRGB);
    fill_with(
        &mut s,
        Rect::new(0, 0, 2, 1),
        Brush::Solid(0x0000_00ff),
        Ropd::OP_PUT,
    );
    let ab = AlphaBlend {
        flags: AlphaFlags::default(),
        alpha: 0xff,
        src: &src,
        src_area: Rect::new(0, 0, 1, 1),
    };
    s.alpha_blend(&Rect::new(0, 0, 1, 1), &Clip::None, &ab)
        .unwrap();
    assert_eq!(dump(&s)[0], [0x0080_007f, 0x0000_00ff]);
    // DEST_HAS_ALPHA: dest alpha 0 is real → plain source result, kept.
    let mut s = surf(1, 1, XRGB);
    let ab = AlphaBlend {
        flags: AlphaFlags::DEST_HAS_ALPHA,
        ..ab
    };
    s.alpha_blend(&Rect::new(0, 0, 1, 1), &Clip::None, &ab)
        .unwrap();
    assert_eq!(s.pixel(0, 0), Some(0x8080_0000));
}

#[test]
fn rop3_ops() {
    let src = pm(&[&[0x00ff_00ff, 0x0000_ffff]]);
    let tile = pm(&[&[0x00f0_f0f0]]);
    let mut s = surf(2, 1, XRGB);
    fill_with(
        &mut s,
        Rect::new(0, 0, 2, 1),
        Brush::Solid(0x0012_3456),
        Ropd::OP_PUT,
    );
    let r = Rop3 {
        src: &src,
        src_area: Rect::new(0, 0, 2, 1),
        brush: Brush::Solid(0x00ff_ffff),
        rop3: 0xcc, // SRCCOPY
        scale_mode: ScaleMode::NEAREST,
        mask: None,
    };
    s.rop3(&Rect::new(0, 0, 2, 1), &Clip::None, &r).unwrap();
    assert_eq!(dump(&s)[0], [0x00ff_00ff, 0x0000_ffff]);
    // PATINVERT (P ^ D) with a pattern brush.
    let r2 = Rop3 {
        brush: Brush::Pattern {
            pixmap: &tile,
            pos: Point::new(-3, 7),
        },
        rop3: 0x5a,
        ..r
    };
    s.rop3(&Rect::new(0, 0, 2, 1), &Clip::None, &r2).unwrap();
    assert_eq!(dump(&s)[0], [0x000f_f00f, 0x00f0_0f0f]);
    // DSPDxax: (P ^ D) & S ^ D = "copy src where pattern bits".
    let r3 = Rop3 {
        brush: Brush::Solid(0x0000_00ff),
        rop3: 0xe2,
        ..r
    };
    s.rop3(&Rect::new(0, 0, 2, 1), &Clip::None, &r3).unwrap();
    let p = 0xffu32;
    let want: Vec<u32> = [(0x00ff_00ffu32, 0x000f_f00fu32), (0x0000_ffff, 0x00f0_0f0f)]
        .iter()
        .map(|&(sv, d)| ((p ^ d) & sv) ^ d)
        .collect();
    assert_eq!(dump(&s)[0], want);
    // Unscaled src_area outside the source is rejected (as spice-common does).
    let bad = Rop3 {
        src_area: Rect::new(1, 0, 3, 1),
        ..r
    };
    assert!(s.rop3(&Rect::new(0, 0, 2, 1), &Clip::None, &bad).is_err());
    // Scaled rop3 (1x1 → 2x1).
    let one = pm(&[&[0x0000_0001]]);
    let sc = Rop3 {
        src: &one,
        src_area: Rect::new(0, 0, 1, 1),
        rop3: 0xcc,
        ..r
    };
    s.rop3(&Rect::new(0, 0, 2, 1), &Clip::None, &sc).unwrap();
    assert_eq!(dump(&s)[0], [1, 1]);
}

fn numbered(w: u32, h: u32) -> Surface {
    let mut s = surf(w, h, XRGB);
    let mut rows = Vec::new();
    for y in 0..h {
        rows.push((0..w).map(|x| y * 100 + x).collect::<Vec<_>>());
    }
    let refs: Vec<&[u32]> = rows.iter().map(|r| r.as_slice()).collect();
    let src = pm(&refs);
    s.copy(
        &s.bounds(),
        &Clip::None,
        &copy_params(&src, Rect::new(0, 0, w as i32, h as i32)),
    )
    .unwrap();
    s
}

/// Reference: copy through a temporary buffer (no overlap issues).
fn copy_bits_ref(s: &Surface, bbox: Rect, src: Point) -> Vec<Vec<u32>> {
    let before = dump(s);
    let mut after = before.clone();
    for y in bbox.top.max(0)..bbox.bottom.min(s.height() as i32) {
        for x in bbox.left.max(0)..bbox.right.min(s.width() as i32) {
            let sx = x - bbox.left + src.x;
            let sy = y - bbox.top + src.y;
            if sx >= 0 && sy >= 0 && (sx as u32) < s.width() && (sy as u32) < s.height() {
                after[y as usize][x as usize] = before[sy as usize][sx as usize];
            }
        }
    }
    after
}

#[test]
fn copy_bits_overlap_all_directions() {
    for (dx, dy) in [
        (1, 0),
        (-1, 0),
        (0, 1),
        (0, -1),
        (2, 1),
        (-2, 1),
        (2, -1),
        (-2, -1),
        (3, 3),
    ] {
        let mut s = numbered(6, 5);
        let bbox = Rect::new(1 + dx.min(0) + 1, 1, 5, 4);
        let src = Point::new(bbox.left - dx, bbox.top - dy);
        let want = copy_bits_ref(&s, bbox, src);
        s.copy_bits(&bbox, &Clip::None, src).unwrap();
        assert_eq!(dump(&s), want, "d=({dx},{dy})");
    }
}

#[test]
fn copy_bits_multi_rect_clip() {
    // Several bands/rects in one region, in every direction.
    let clip = [
        Rect::new(0, 0, 2, 2),
        Rect::new(3, 0, 6, 2),
        Rect::new(1, 2, 5, 4),
        Rect::new(0, 4, 6, 6),
    ];
    for (dx, dy) in [(1, 1), (-1, 1), (1, -1), (-1, -1), (1, 0), (0, -1)] {
        let mut s = numbered(6, 6);
        let bbox = s.bounds();
        let src = Point::new(-dx, -dy);
        // Reference: per clip rect, from the original image.
        let before = dump(&s);
        let mut want = before.clone();
        let full = copy_bits_ref(&s, bbox, src);
        for y in 0..6 {
            for x in 0..6 {
                if clip
                    .iter()
                    .any(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
                {
                    want[y as usize][x as usize] = full[y as usize][x as usize];
                }
            }
        }
        s.copy_bits(&bbox, &Clip::Rects(&clip), src).unwrap();
        assert_eq!(dump(&s), want, "d=({dx},{dy})");
    }
}

#[test]
fn copy_bits_degenerate() {
    let mut s = numbered(3, 3);
    let before = dump(&s);
    assert_eq!(
        s.copy_bits(&Rect::new(0, 0, 3, 3), &Clip::None, Point::new(0, 0))
            .unwrap(),
        None
    );
    assert_eq!(
        s.copy_bits(
            &Rect::new(0, 0, 3, 3),
            &Clip::None,
            Point::new(i32::MIN, i32::MAX)
        )
        .unwrap(),
        None
    );
    assert_eq!(
        s.copy_bits(
            &Rect::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX),
            &Clip::None,
            Point::new(i32::MAX, 0)
        )
        .unwrap(),
        None
    );
    assert_eq!(dump(&s), before);
}

fn comp<'a>(op: u8, src: &'a Pixmap) -> Composite<'a> {
    Composite {
        flags: CompositeFlags(u32::from(op)),
        src,
        mask: None,
        src_transform: None,
        mask_transform: None,
        src_origin: Point::default(),
        mask_origin: Point::default(),
    }
}

#[test]
fn composite_basic() {
    let src = pm(&[&[0x8080_0000, 0xff00_ff00]]);
    let mut s = surf(2, 1, ARGB);
    fill_with(
        &mut s,
        Rect::new(0, 0, 2, 1),
        Brush::Solid(0xff00_00ff),
        Ropd::OP_PUT,
    );
    s.composite(&Rect::new(0, 0, 2, 1), &Clip::None, &comp(3, &src))
        .unwrap();
    assert_eq!(dump(&s)[0], [0xff80_007f, 0xff00_ff00]);
    // SRC with an a8-style mask (alpha only).
    let mask = pm(&[&[0x8000_0000, 0x0000_0000]]);
    let mut c = comp(1, &src);
    c.mask = Some(&mask);
    s.composite(&Rect::new(0, 0, 2, 1), &Clip::None, &c)
        .unwrap();
    assert_eq!(dump(&s)[0], [0x4040_0000, 0]);
    // SOURCE_OPAQUE.
    let mut c = comp(1, &src);
    c.flags = CompositeFlags(1 | CompositeFlags::SOURCE_OPAQUE.0);
    s.composite(&Rect::new(0, 0, 1, 1), &Clip::None, &c)
        .unwrap();
    assert_eq!(s.pixel(0, 0), Some(0xff80_0000));
    // Unsupported operators are reported.
    assert!(
        s.composite(&Rect::new(0, 0, 1, 1), &Clip::None, &comp(14, &src))
            .is_err()
    );
    assert!(
        s.composite(&Rect::new(0, 0, 1, 1), &Clip::None, &comp(0x3f, &src))
            .is_err()
    );
}

#[test]
fn composite_repeat_and_transform() {
    let src = pm(&[&[1, 2]]);
    // REPEAT_NORMAL tiles the source.
    let mut s = surf(5, 1, ARGB);
    let mut c = comp(1, &src);
    c.flags = CompositeFlags(1 | (1 << 14));
    c.src_origin = Point::new(1, 0);
    s.composite(&s.bounds(), &Clip::None, &c).unwrap();
    assert_eq!(dump(&s)[0], [2, 1, 2, 1, 2]);
    // REPEAT_NONE without transform leaves pixels outside the source alone.
    fill_with(&mut s, Rect::new(0, 0, 5, 1), Brush::Solid(9), Ropd::OP_PUT);
    let c = comp(1, &src);
    s.composite(&s.bounds(), &Clip::None, &c).unwrap();
    assert_eq!(dump(&s)[0], [1, 2, 9, 9, 9]);
    // 2x upscale via transform (dest→src scale 0.5), nearest filter (3).
    let mut c = comp(1, &src);
    c.flags = CompositeFlags(1 | (3 << 8));
    c.src_transform = Some(Transform {
        t00: 1 << 15,
        t11: 1 << 15,
        ..Transform::IDENTITY
    });
    s.composite(&Rect::new(0, 0, 5, 1), &Clip::None, &c)
        .unwrap();
    // Out of source with a transform reads transparent black.
    assert_eq!(dump(&s)[0], [1, 1, 2, 2, 0]);
    // Convolution filter is unsupported.
    let mut c = comp(1, &src);
    c.flags = CompositeFlags(1 | (5 << 8));
    assert!(s.composite(&s.bounds(), &Clip::None, &c).is_err());
}

#[test]
fn sixteen_bit_and_alpha_formats() {
    let mut s = surf(2, 1, SurfaceFormat::FMT_16_555);
    assert_eq!(s.pixel(0, 0), Some(0xff00_0000));
    fill_with(
        &mut s,
        Rect::new(0, 0, 2, 1),
        Brush::Solid(0x7c00),
        Ropd::OP_PUT,
    );
    assert_eq!(s.pixel(0, 0), Some(0xffff_0000));
    // XOR in 16-bit space: 0x7c00 ^ 0x7fff = 0x03ff.
    fill_with(
        &mut s,
        Rect::new(0, 0, 1, 1),
        Brush::Solid(0x7fff),
        Ropd::OP_XOR,
    );
    assert_eq!(s.pixel(0, 0), Some(0xff00_ffff));
    // 32-bit sources are quantised.
    let src = pm(&[&[0x0012_3456]]);
    s.copy(
        &Rect::new(1, 0, 2, 1),
        &Clip::None,
        &copy_params(&src, Rect::new(0, 0, 1, 1)),
    )
    .unwrap();
    assert_eq!(s.pixel(1, 0), Some(0xff10_3152));
    s.invers(&Rect::new(1, 0, 2, 1), &Clip::None, None).unwrap();
    assert_eq!(s.pixel(1, 0), Some(0xffef_cead));

    let mut s = surf(1, 1, SurfaceFormat::FMT_16_565);
    fill_with(
        &mut s,
        Rect::new(0, 0, 1, 1),
        Brush::Solid(0x07e0),
        Ropd::OP_PUT,
    );
    assert_eq!(s.pixel(0, 0), Some(0xff00_ff00));

    let mut s = surf(1, 1, SurfaceFormat::FMT_8_A);
    fill_with(
        &mut s,
        Rect::new(0, 0, 1, 1),
        Brush::Solid(0x1234_5680),
        Ropd::OP_PUT,
    );
    assert_eq!(s.pixel(0, 0), Some(0x8000_0000));
    s.invers(&Rect::new(0, 0, 1, 1), &Clip::None, None).unwrap();
    assert_eq!(s.pixel(0, 0), Some(0x7f00_0000));

    let mut s = surf(1, 1, SurfaceFormat::FMT_1_A);
    fill_with(&mut s, Rect::new(0, 0, 1, 1), Brush::Solid(1), Ropd::OP_PUT);
    assert_eq!(s.pixel(0, 0), Some(0xff00_0000));

    assert!(Surface::new(0, 1, 1, SurfaceFormat(7)).is_err());
    assert!(Surface::new(0, u32::MAX, u32::MAX, XRGB).is_err());
}

#[test]
fn unsupported_ops() {
    // Vector glyphs are the only unsupported TEXT flavour.
    let mut s = surf(1, 1, XRGB);
    let text = Text {
        glyphs: &[],
        bpp: 0,
        top_down: false,
        back_area: Rect::default(),
        fore_brush: Brush::Solid(1),
        back_brush: Brush::None,
        fore_mode: Ropd::OP_PUT,
        back_mode: Ropd::default(),
    };
    assert!(matches!(
        s.text(&Rect::new(0, 0, 1, 1), &Clip::None, &text),
        Err(crate::Error::Unsupported(_))
    ));
}

#[test]
fn canvas_surfaces_and_sources() {
    let mut c = Canvas::new();
    c.create_surface(0, 4, 4, XRGB).unwrap();
    c.create_surface(5, 2, 2, ARGB).unwrap();
    assert!(c.get(0).is_some() && c.get(5).is_some() && c.get(1).is_none());
    let mut ids: Vec<u32> = c.ids().collect();
    ids.sort();
    assert_eq!(ids, [0, 5]);
    // Replace keeps one entry.
    c.create_surface(5, 3, 3, ARGB).unwrap();
    assert_eq!(c.get(5).unwrap().width(), 3);

    let s0 = c.get_mut(0).unwrap();
    *s0 = numbered(4, 4);
    let (p, area) = c.source(0, Rect::new(2, 2, 4, 4)).unwrap();
    assert_eq!((p.width, p.height), (3, 3));
    assert_eq!(area, Rect::new(1, 1, 3, 3));
    // Copy from that source lands the same pixels as the original surface.
    let mut d = surf(2, 2, XRGB);
    d.copy(&Rect::new(0, 0, 2, 2), &Clip::None, &copy_params(&p, area))
        .unwrap();
    assert_eq!(dump(&d), [[202, 203], [302, 303]].map(Vec::from));
    // Out-of-surface source area: empty pixmap, area unchanged.
    let (p, area) = c.source(0, Rect::new(100, 100, 102, 102)).unwrap();
    assert_eq!((p.width, area), (0, Rect::new(100, 100, 102, 102)));
    assert!(c.source(9, Rect::new(0, 0, 1, 1)).is_none());

    // alpha_source: xRGB without the flag is made opaque.
    let (p, _) = c
        .alpha_source(0, Rect::new(0, 0, 1, 1), AlphaFlags::default())
        .unwrap();
    assert!(p.data.chunks(4).all(|px| px[3] == 0xff));
    let (p, _) = c
        .alpha_source(0, Rect::new(0, 0, 1, 1), AlphaFlags::SRC_SURFACE_HAS_ALPHA)
        .unwrap();
    assert!(p.data.chunks(4).all(|px| px[3] == 0));
    assert_eq!(c.snapshot(5).unwrap().width, 3);

    assert!(c.destroy_surface(5).is_some());
    assert!(c.destroy_surface(5).is_none());
    c.clear();
    assert!(c.get(0).is_none());
}

#[test]
fn malformed_source_pixmap_rejected() {
    let bad = Pixmap {
        width: 10,
        height: 10,
        stride: 40,
        data: vec![0; 20],
    };
    let mut s = surf(4, 4, XRGB);
    assert!(
        s.copy(
            &s.bounds(),
            &Clip::None,
            &copy_params(&bad, Rect::new(0, 0, 4, 4))
        )
        .is_err()
    );
    let bad = Pixmap { stride: 3, ..bad };
    assert!(
        s.composite(&s.bounds(), &Clip::None, &comp(1, &bad))
            .is_err()
    );
}

#[test]
fn hostile_rects_do_not_panic() {
    let extremes = [
        i32::MIN,
        i32::MIN + 1,
        -1,
        0,
        1,
        3,
        4,
        i32::MAX - 1,
        i32::MAX,
    ];
    let src = pm(&[&[1, 2], &[3, 4]]);
    let bits = Bitmask::from_packed(2, 2, 1, &[0xc0, 0x40], false, true).unwrap();
    let mut s = surf(4, 4, XRGB);
    for &a in &extremes {
        for &b in &extremes {
            let r = Rect::new(a, b, b, a);
            let r2 = Rect::new(a, a, b, b);
            for bbox in [r, r2] {
                for area in [r, r2, Rect::new(0, 0, 2, 2)] {
                    let mask = Mask {
                        bitmap: &bits,
                        pos: Point::new(a, b),
                        invert: a > 0,
                    };
                    let mut c = copy_params(&src, area);
                    c.mask = Some(mask);
                    let _ = s.copy(&bbox, &Clip::None, &c);
                    c.scale_mode = ScaleMode::INTERPOLATE;
                    let _ = s.copy(&bbox, &Clip::Rects(&[r, r2]), &c);
                    let _ = s.fill(
                        &bbox,
                        &Clip::None,
                        &Fill {
                            brush: Brush::Pattern {
                                pixmap: &src,
                                pos: Point::new(a, b),
                            },
                            rop: Ropd::OP_XOR,
                            mask: Some(mask),
                        },
                    );
                    let _ = s.alpha_blend(
                        &bbox,
                        &Clip::None,
                        &AlphaBlend {
                            flags: AlphaFlags::default(),
                            alpha: 0x80,
                            src: &src,
                            src_area: area,
                        },
                    );
                    let _ = s.transparent(
                        &bbox,
                        &Clip::None,
                        &Transparent {
                            src: &src,
                            src_area: area,
                            src_color: 0,
                            true_color: 1,
                        },
                    );
                    let _ = s.rop3(
                        &bbox,
                        &Clip::None,
                        &Rop3 {
                            src: &src,
                            src_area: area,
                            brush: Brush::Pattern {
                                pixmap: &src,
                                pos: Point::new(b, a),
                            },
                            rop3: 0x96,
                            scale_mode: ScaleMode::INTERPOLATE,
                            mask: Some(mask),
                        },
                    );
                    let _ = s.copy_bits(&bbox, &Clip::None, Point::new(a, b));
                    let mut cp = comp(3, &src);
                    cp.flags = CompositeFlags(3 | (1 << 8) | (3 << 14) | (2 << 16));
                    cp.mask = Some(&src);
                    cp.src_origin = Point::new(a, b);
                    cp.mask_origin = Point::new(b, a);
                    cp.src_transform = Some(Transform {
                        t00: a,
                        t01: b,
                        t02: a,
                        t10: b,
                        t11: a,
                        t12: b,
                    });
                    let _ = s.composite(&bbox, &Clip::None, &cp);
                }
            }
        }
    }
}

/// Tiny deterministic PRNG (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn coord(&mut self) -> i32 {
        match self.next() % 16 {
            0 => self.next() as i32,
            1 => i32::MIN,
            2 => i32::MAX,
            _ => (self.next() % 16) as i32 - 3,
        }
    }
    fn small(&mut self) -> i32 {
        (self.next() % 8) as i32 - 4
    }
    fn rect(&mut self) -> Rect {
        if self.next().is_multiple_of(6) {
            return Rect::new(self.coord(), self.coord(), self.coord(), self.coord());
        }
        let (x, y) = (self.coord(), self.coord());
        let (w, h) = ((self.next() % 16) as i32 - 2, (self.next() % 12) as i32 - 2);
        Rect::from_xywh(x, y, w, h)
    }
    fn pixmap(&mut self) -> Pixmap {
        let (w, h) = ((self.next() % 5) as u32, (self.next() % 5) as u32);
        let mut p = Pixmap::new(w, h).unwrap();
        for b in &mut p.data {
            *b = self.next() as u8;
        }
        p
    }
}

#[test]
fn randomized_ops_do_not_panic() {
    let formats = [
        XRGB,
        ARGB,
        SurfaceFormat::FMT_16_555,
        SurfaceFormat::FMT_16_565,
        SurfaceFormat::FMT_8_A,
        SurfaceFormat::FMT_1_A,
    ];
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let mut canvas = Canvas::new();
    for (i, f) in formats.iter().enumerate() {
        canvas.create_surface(i as u32, 12, 9, *f).unwrap();
    }
    let mut drawn = 0;
    for _ in 0..20000 {
        let id = (rng.next() % formats.len() as u64) as u32;
        let src = rng.pixmap();
        let tile = rng.pixmap();
        let mbits = rng.pixmap();
        let bits = Bitmask::from_pixmap_alpha(&mbits).unwrap();
        let mask = (rng.next().is_multiple_of(2)).then(|| Mask {
            bitmap: &bits,
            pos: Point::new(rng.small(), rng.small()),
            invert: rng.next().is_multiple_of(2),
        });
        let clips: Vec<Rect> = (0..rng.next() % 5).map(|_| rng.rect()).collect();
        let clip = if rng.next().is_multiple_of(2) {
            Clip::None
        } else {
            Clip::Rects(&clips)
        };
        let brush = match rng.next() % 3 {
            0 => Brush::None,
            1 => Brush::Solid(rng.next() as u32),
            _ => Brush::Pattern {
                pixmap: &tile,
                pos: Point::new(rng.coord(), rng.coord()),
            },
        };
        let bbox = rng.rect();
        let area = rng.rect();
        let rop = Ropd(rng.next() as u16 & 0x7ff);
        let scale_mode = ScaleMode((rng.next() % 3) as u8);
        let s = canvas.get_mut(id).unwrap();
        let r = match rng.next() % 12 {
            0 => s.fill(&bbox, &clip, &Fill { brush, rop, mask }),
            1 | 2 => s.copy(
                &bbox,
                &clip,
                &Copy {
                    src: &src,
                    src_area: area,
                    rop,
                    scale_mode,
                    mask,
                },
            ),
            3 => s.opaque(
                &bbox,
                &clip,
                &Opaque {
                    src: &src,
                    src_area: area,
                    brush,
                    rop,
                    scale_mode,
                    mask,
                },
            ),
            4 => s.blackness(&bbox, &clip, mask.as_ref()),
            5 => s.whiteness(&bbox, &clip, mask.as_ref()),
            6 => s.invers(&bbox, &clip, mask.as_ref()),
            7 => s.transparent(
                &bbox,
                &clip,
                &Transparent {
                    src: &src,
                    src_area: area,
                    src_color: 0,
                    true_color: rng.next() as u32,
                },
            ),
            8 => s.alpha_blend(
                &bbox,
                &clip,
                &AlphaBlend {
                    flags: AlphaFlags(rng.next() as u8 & 3),
                    alpha: rng.next() as u8,
                    src: &src,
                    src_area: area,
                },
            ),
            9 => s.rop3(
                &bbox,
                &clip,
                &Rop3 {
                    src: &src,
                    src_area: area,
                    brush,
                    rop3: rng.next() as u8,
                    scale_mode,
                    mask,
                },
            ),
            10 => s.copy_bits(&bbox, &clip, Point::new(rng.coord(), rng.coord())),
            _ => {
                let t = |r: &mut Rng| Transform {
                    t00: r.coord() << (r.next() % 17),
                    t01: r.coord(),
                    t02: r.coord(),
                    t10: r.coord(),
                    t11: r.coord() << (r.next() % 17),
                    t12: r.coord(),
                };
                let src_transform = (rng.next().is_multiple_of(2)).then(|| t(&mut rng));
                let mask_transform = (rng.next().is_multiple_of(2)).then(|| t(&mut rng));
                s.composite(
                    &bbox,
                    &clip,
                    &Composite {
                        flags: CompositeFlags(
                            (rng.next() as u32 & !0xff) | (rng.next() % 14) as u32,
                        ),
                        src: &src,
                        mask: (rng.next().is_multiple_of(2)).then_some(&tile),
                        src_transform,
                        mask_transform,
                        src_origin: Point::new(rng.coord(), rng.coord()),
                        mask_origin: Point::new(rng.coord(), rng.coord()),
                    },
                )
            }
        };
        if let Ok(Some(d)) = r {
            let b = s.bounds();
            assert_eq!(d.intersect(&b), Some(d), "dirty rect outside surface");
            drawn += 1;
        }
    }
    assert!(drawn > 2000, "only {drawn} ops drew anything");
}
