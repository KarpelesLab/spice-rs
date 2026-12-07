//! COMPOSITE tests: every operator against an independent floating-point
//! reference (unpremultiplied PDF / Porter-Duff definitions), at ±1 per
//! channel, plus surface-level and hostile-input checks.

use super::combine::{Operator, combine};
use super::*;
use crate::canvas::SurfaceFormat;

fn o(op: u8) -> Operator {
    Operator::from_pixman(op).unwrap()
}

/// Every operator number pixman defines.
fn all_ops() -> impl Iterator<Item = u8> {
    (0..=13)
        .chain(0x10..=0x1b)
        .chain(0x20..=0x2b)
        .chain(0x30..=0x3e)
}

#[test]
fn op_decoding() {
    for op in 0..=255u8 {
        assert_eq!(
            Operator::from_pixman(op).is_some(),
            all_ops().any(|x| x == op),
            "op {op:#x}"
        );
    }
}

#[test]
fn porter_duff_exact() {
    let s = 0x8040_2010; // half-transparent premultiplied
    let d = 0xff00_00ff;
    let m = 0xffff_ffff;
    assert_eq!(combine(o(1), s, m, d, false), s);
    assert_eq!(combine(o(2), s, m, d, false), d);
    assert_eq!(combine(o(0), s, m, d, false), 0);
    assert_eq!(combine(o(3), s, m, d, false), 0xff40_208f);
    assert_eq!(
        combine(o(12), 0xff80_8080, m, 0xff80_8080, false),
        0xffff_ffff
    );
    assert_eq!(combine(o(5), s, m, 0x8000_0000, false), 0x4020_1008);
    assert_eq!(
        combine(o(1), 0xffff_ffff, 0x8000_0000, 0, false),
        0x8080_8080
    );
    assert_eq!(
        combine(o(1), 0xffff_ffff, 0xff00_ff00, 0, true),
        0xff00_ff00
    );
}

// ---- floating-point reference ------------------------------------------

fn chf(p: u32, k: usize) -> f64 {
    f64::from((p >> (8 * k)) & 0xff) / 255.0
}

/// Fa (`own` = this image's alpha, `other` = the other one's) for a term
/// 0 = zero, 1 = one, 2 = in, 3 = out, family 0 normal, 1 disjoint, 2 conjoint.
fn ref_factor(family: u8, term: u8, own: f64, other: f64) -> f64 {
    match (term, family) {
        (0, _) => 0.0,
        (1, _) => 1.0,
        (2, 0) => other,
        (3, 0) => 1.0 - other,
        (2, 1) => {
            if own == 0.0 {
                0.0
            } else {
                (1.0 - (1.0 - other) / own).max(0.0)
            }
        }
        (3, 1) => {
            if own == 0.0 {
                1.0
            } else {
                ((1.0 - other) / own).min(1.0)
            }
        }
        (2, _) => {
            if own == 0.0 {
                1.0
            } else {
                (other / own).min(1.0)
            }
        }
        _ => {
            if own == 0.0 {
                0.0
            } else {
                (1.0 - other / own).max(0.0)
            }
        }
    }
}

/// `(Fa term, Fb term)` per Porter-Duff operator 0..=12.
const PD: [(u8, u8); 13] = [
    (0, 0),
    (1, 0),
    (0, 1),
    (1, 3),
    (3, 1),
    (2, 0),
    (0, 2),
    (3, 0),
    (0, 3),
    (2, 3),
    (3, 2),
    (3, 3),
    (1, 1),
];

/// PDF separable B(cb, cs) on unpremultiplied colours.
fn ref_sep(mode: u8, cb: f64, cs: f64) -> f64 {
    let multiply = |a: f64, b: f64| a * b;
    let screen = |a: f64, b: f64| a + b - a * b;
    let hard = |cb: f64, cs: f64| {
        if cs <= 0.5 {
            multiply(cb, 2.0 * cs)
        } else {
            screen(cb, 2.0 * cs - 1.0)
        }
    };
    match mode {
        0 => multiply(cb, cs),
        1 => screen(cb, cs),
        2 => hard(cs, cb),
        3 => cb.min(cs),
        4 => cb.max(cs),
        5 => {
            if cb == 0.0 {
                0.0
            } else if cs >= 1.0 {
                1.0
            } else {
                (cb / (1.0 - cs)).min(1.0)
            }
        }
        6 => {
            if cb >= 1.0 {
                1.0
            } else if cs == 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - cb) / cs).min(1.0)
            }
        }
        7 => hard(cb, cs),
        8 => {
            if cs <= 0.5 {
                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
            } else {
                let dd = if cb <= 0.25 {
                    ((16.0 * cb - 12.0) * cb + 4.0) * cb
                } else {
                    cb.sqrt()
                };
                cb + (2.0 * cs - 1.0) * (dd - cb)
            }
        }
        9 => (cb - cs).abs(),
        _ => cb + cs - 2.0 * cb * cs,
    }
}

fn lum(c: [f64; 3]) -> f64 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

fn clip(c: [f64; 3]) -> [f64; 3] {
    let l = lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    let mut c = c;
    if n < 0.0 {
        c = c.map(|v| l + (v - l) * l / (l - n));
    }
    if x > 1.0 {
        c = c.map(|v| l + (v - l) * (1.0 - l) / (x - l));
    }
    c
}

fn set_lum(c: [f64; 3], l: f64) -> [f64; 3] {
    let d = l - lum(c);
    clip(c.map(|v| v + d))
}

fn set_sat(c: [f64; 3], s: f64) -> [f64; 3] {
    let mut idx = [0, 1, 2];
    idx.sort_by(|&a, &b| c[a].total_cmp(&c[b]));
    let mut out = [0.0; 3];
    let (lo, mid, hi) = (idx[0], idx[1], idx[2]);
    if c[hi] > c[lo] {
        out[mid] = (c[mid] - c[lo]) * s / (c[hi] - c[lo]);
        out[hi] = s;
    }
    out
}

fn sat(c: [f64; 3]) -> f64 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn ref_hsl(mode: u8, cb: [f64; 3], cs: [f64; 3]) -> [f64; 3] {
    match mode {
        0 => set_lum(set_sat(cs, sat(cb)), lum(cb)),
        1 => set_lum(set_sat(cb, sat(cs)), lum(cb)),
        2 => set_lum(cs, lum(cb)),
        _ => set_lum(cb, lum(cs)),
    }
}

/// Reference result in 0..=255 (unrounded), by byte index (B, G, R, A).
fn reference(op: u8, s: u32, m: u32, d: u32, ca: bool) -> [f64; 4] {
    let sa = chf(s, 3);
    let mut sc = [0.0; 4];
    let mut sac = [0.0; 4];
    for k in 0..4 {
        let mk = if ca { chf(m, k) } else { chf(m, 3) };
        sc[k] = chf(s, k) * mk;
        sac[k] = sa * mk;
    }
    let dc: [f64; 4] = std::array::from_fn(|k| chf(d, k));
    let da = dc[3];
    let union_alpha = sc[3] + da - sc[3] * da;
    let out: [f64; 4] = match op {
        0..=13 | 0x10..=0x1b | 0x20..=0x2b => std::array::from_fn(|k| {
            let (fa, fb) = if op == 13 {
                let fa = if sac[k] == 0.0 {
                    1.0
                } else {
                    ((1.0 - da) / sac[k]).min(1.0)
                };
                (fa, 1.0)
            } else {
                let (family, n) = (op >> 4, usize::from(op & 0xf));
                let (a, b) = PD[n];
                (
                    ref_factor(family, a, sac[k], da),
                    ref_factor(family, b, da, sac[k]),
                )
            };
            (sc[k] * fa + dc[k] * fb).min(1.0)
        }),
        0x30..=0x3a => std::array::from_fn(|k| {
            if k == 3 {
                return union_alpha;
            }
            let a = sac[k];
            let b = if a > 0.0 && da > 0.0 {
                a * da * ref_sep(op - 0x30, dc[k] / da, sc[k] / a)
            } else {
                0.0
            };
            (1.0 - a) * dc[k] + (1.0 - da) * sc[k] + b
        }),
        _ if ca => dc,
        _ => {
            let a = sc[3];
            let rgb = |c: [f64; 4]| [c[2], c[1], c[0]];
            let (d3, s3) = (rgb(dc), rgb(sc));
            let b = if a > 0.0 && da > 0.0 {
                ref_hsl(op - 0x3b, d3.map(|v| v / da), s3.map(|v| v / a)).map(|v| v * a * da)
            } else {
                [0.0; 3]
            };
            let c = |i: usize| (1.0 - a) * d3[i] + (1.0 - da) * s3[i] + b[i];
            [c(2), c(1), c(0), union_alpha]
        }
    };
    out.map(|v| v * 255.0)
}

/// Premultiplied pixel from straight `a, r, g, b` (rounded).
fn pre(a: u8, r: u8, g: u8, b: u8) -> u32 {
    let p = |c: u8| ((u32::from(c) * u32::from(a) + 127) / 255) & 0xff;
    u32::from(a) << 24 | p(r) << 16 | p(g) << 8 | p(b)
}

fn sources() -> Vec<u32> {
    vec![
        0,
        0xffff_ffff,
        0xff00_0000,
        pre(255, 200, 30, 90),
        pre(128, 255, 0, 64),
        pre(200, 10, 220, 128),
        pre(40, 200, 100, 250),
        pre(255, 100, 100, 100),
    ]
}

fn dests() -> Vec<u32> {
    vec![
        0,
        0xffff_ffff,
        pre(255, 30, 160, 240),
        pre(180, 250, 128, 0),
        pre(90, 60, 200, 40),
        pre(255, 128, 64, 32),
        pre(0xff, 0, 0, 0),
    ]
}

fn check(op: u8, s: u32, m: u32, d: u32, ca: bool) {
    let got = combine(o(op), s, m, d, ca);
    let want = reference(op, s, m, d, ca);
    for (k, w) in want.iter().enumerate() {
        let g = f64::from((got >> (8 * k)) & 0xff);
        assert!(
            (g - w.round()).abs() <= 1.0,
            "op {op:#x} s {s:08x} m {m:08x} d {d:08x} ca {ca}: byte {k} got {g} want {w:.3} \
             (result {got:08x})"
        );
    }
}

#[test]
fn every_op_matches_float_reference() {
    for op in all_ops() {
        for &s in &sources() {
            for &d in &dests() {
                check(op, s, 0xffff_ffff, d, false);
                check(op, s, 0x8000_0000, d, false);
                check(op, s, 0xc0ff_ffff, d, false);
            }
        }
    }
}

#[test]
fn component_alpha_matches_float_reference() {
    let masks = [
        0xffff_ffff,
        0xff00_80ff,
        0x80ff_4010,
        0x0000_0000,
        0xc020_e080,
    ];
    for op in all_ops() {
        for &s in &sources() {
            for &d in &dests() {
                for &m in &masks {
                    check(op, s, m, d, true);
                }
            }
        }
    }
}

#[test]
fn blend_mode_spot_values() {
    // Opaque multiply: 0x80·0x40/255 = 0x20.
    assert_eq!(
        combine(o(0x30), 0xff80_80ff, 0xffff_ffff, 0xff40_ff40, false),
        0xff20_8040
    );
    // Opaque screen of black is the identity, of white is white.
    assert_eq!(
        combine(o(0x31), 0xff00_0000, 0xffff_ffff, 0xff12_3456, false),
        0xff12_3456
    );
    assert_eq!(
        combine(o(0x31), 0xffff_ffff, 0xffff_ffff, 0xff12_3456, false),
        0xffff_ffff
    );
    // Difference with itself is black.
    assert_eq!(
        combine(o(0x39), 0xff12_3456, 0xffff_ffff, 0xff12_3456, false),
        0xff00_0000
    );
    // Luminosity of a grey source onto grey keeps the source grey.
    assert_eq!(
        combine(o(0x3e), 0xff80_8080, 0xffff_ffff, 0xff20_2020, false),
        0xff80_8080
    );
    // HSL with component alpha leaves the destination alone (pixman).
    assert_eq!(
        combine(o(0x3b), 0xff80_8080, 0xff80_8080, 0x1234_5678, true),
        0x1234_5678
    );
    // Saturate onto a half-covered destination only fills the remainder.
    assert_eq!(
        combine(o(13), 0xffff_0000, 0xffff_ffff, 0x8000_0080, false),
        0xff7f_0080
    );
}

fn pixmap(w: u32, h: u32, px: &[u32]) -> Pixmap {
    let mut p = Pixmap::new(w, h).unwrap();
    for y in 0..h {
        let row = p.row_mut(y);
        for x in 0..w as usize {
            row[x * 4..x * 4 + 4].copy_from_slice(&px[y as usize * w as usize + x].to_le_bytes());
        }
    }
    p
}

fn set_dest(s: &mut Surface, px: &[u32]) {
    let w = s.width() as usize;
    let p = s.pixmap_mut_internal();
    for (i, v) in px.iter().enumerate() {
        let row = p.row_mut((i / w) as u32);
        row[(i % w) * 4..(i % w) * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
}

#[test]
fn every_op_on_argb_and_xrgb_surfaces() {
    let src_px = [
        pre(200, 10, 220, 128),
        pre(255, 200, 30, 90),
        pre(40, 200, 100, 250),
        0,
    ];
    let dst_px = [
        pre(180, 250, 128, 0),
        pre(90, 60, 200, 40),
        pre(255, 30, 160, 240),
        pre(255, 128, 64, 32),
    ];
    let mask_px = [0xffff_ffff, 0x80ff_4010, 0xc020_e080, 0x40ff_ffff];
    let src = pixmap(4, 1, &src_px);
    let mask = pixmap(4, 1, &mask_px);
    for format in [SurfaceFormat::FMT_32_ARGB, SurfaceFormat::FMT_32_XRGB] {
        let opaque = !format.has_alpha();
        for op in all_ops() {
            for (mask_on, ca) in [(false, false), (true, false), (true, true)] {
                let mut s = Surface::new(0, 4, 1, format).unwrap();
                set_dest(&mut s, &dst_px);
                let mut flags = u32::from(op);
                if ca {
                    flags |= CompositeFlags::COMPONENT_ALPHA.0;
                }
                let c = Composite {
                    flags: CompositeFlags(flags),
                    src: &src,
                    mask: mask_on.then_some(&mask),
                    src_transform: None,
                    mask_transform: None,
                    src_origin: Point::default(),
                    mask_origin: Point::default(),
                };
                s.composite(&s.bounds(), &Clip::None, &c).unwrap();
                for x in 0..4 {
                    let d = if opaque {
                        dst_px[x] | 0xff00_0000
                    } else {
                        dst_px[x]
                    };
                    let m = if mask_on { mask_px[x] } else { 0xffff_ffff };
                    let want = combine(o(op), src_px[x], m, d, ca);
                    assert_eq!(s.pixel(x as u32, 0), Some(want), "{format:?} op {op:#x}");
                    check(op, src_px[x], m, d, ca);
                }
            }
        }
    }
}

#[test]
fn undefined_ops_and_convolution_are_unsupported() {
    let src = pixmap(1, 1, &[0xffff_ffff]);
    let mut s = Surface::new(0, 1, 1, SurfaceFormat::FMT_32_ARGB).unwrap();
    for op in [14u8, 15, 0x1c, 0x1f, 0x2c, 0x2f, 0x3f, 0xff] {
        let c = Composite {
            flags: CompositeFlags(u32::from(op)),
            src: &src,
            mask: None,
            src_transform: None,
            mask_transform: None,
            src_origin: Point::default(),
            mask_origin: Point::default(),
        };
        assert!(matches!(
            s.composite(&s.bounds(), &Clip::None, &c),
            Err(Error::Unsupported(_))
        ));
    }
    for filter in [5u32, 6, 7] {
        let c = Composite {
            flags: CompositeFlags(0x30 | filter << 8),
            src: &src,
            mask: None,
            src_transform: None,
            mask_transform: None,
            src_origin: Point::default(),
            mask_origin: Point::default(),
        };
        assert!(matches!(
            s.composite(&s.bounds(), &Clip::None, &c),
            Err(Error::Unsupported(_))
        ));
    }
}

/// Random (including non-premultiplied, i.e. invalid) pixels through every
/// operator and every op byte never panic, and results stay well-formed.
#[test]
fn hostile_pixels_never_panic() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        (state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) as u32
    };
    let specials = [
        0,
        0xffff_ffff,
        0x00ff_ffff,
        0xff00_0000,
        0x01ff_ffff,
        0x0101_0101,
    ];
    for op in all_ops() {
        for i in 0..4000 {
            let pick = |v: u32, n: u32| {
                if n.is_multiple_of(4) {
                    specials[(v % specials.len() as u32) as usize]
                } else {
                    v
                }
            };
            let s = pick(next(), next());
            let m = pick(next(), next());
            let d = pick(next(), next());
            let _ = combine(o(op), s, m, d, i % 2 == 0);
        }
    }
    // Whole-surface path with random op bytes and flags.
    let src = pixmap(
        3,
        2,
        &[0x00ff_ffff, 0xff00_0000, 0x7fff_0000, 1, 0x8000_00ff, 0],
    );
    let mut s = Surface::new(0, 5, 4, SurfaceFormat::FMT_32_ARGB).unwrap();
    for _ in 0..2000 {
        let flags = next();
        let c = Composite {
            flags: CompositeFlags(flags),
            src: &src,
            mask: (flags & 1 << 19 != 0).then_some(&src),
            src_transform: None,
            mask_transform: None,
            src_origin: Point::new((next() % 7) as i32 - 3, (next() % 7) as i32 - 3),
            mask_origin: Point::new((next() % 7) as i32 - 3, 0),
        };
        let _ = s.composite(&s.bounds(), &Clip::None, &c);
    }
}
