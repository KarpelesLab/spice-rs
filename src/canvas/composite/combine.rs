//! Per-pixel combiners for every pixman operator (`pixman_op_t`), on
//! premultiplied `0xAARRGGBB` pixels.
//!
//! The math follows the Porter-Duff, disjoint/conjoint (Fa/Fb factor), PDF
//! separable and PDF non-separable (HSL) definitions in the form pixman's
//! 32-bit combiners use them: everything is integer, 8-bit products are
//! rounded with pixman's `x·y/255` (`mul_un8`) and blend results are kept
//! in 255² units and divided once with `DIV_ONE_UN8` rounding.
//!
//! * Operators 0–12 follow pixman's arithmetic step for step (bit-exact).
//! * SATURATE and the disjoint/conjoint families use pixman's factor
//!   formulas with its `DIV_UN8` rounding, in the same order of operations.
//! * The blend modes accumulate the whole result in 255² units before one
//!   rounding (pixman rounds some terms separately and truncates a few
//!   intermediate quotients), so they may differ from pixman by ±1 per
//!   channel. The tests check every operator, with and without (component
//!   alpha) masks, against a floating-point reference at ±1.

use crate::canvas::raster::mul_un8;

/// Which part of a Porter-Duff factor an operator uses for `Fa` or `Fb`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Term {
    /// 0.
    Zero,
    /// 1.
    One,
    /// The "IN" part (the other image's coverage).
    In,
    /// The "OUT" part (one minus the other image's coverage).
    Out,
}

/// How the IN/OUT parts are derived from the two alphas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Family {
    /// Classic Porter-Duff: IN = αb, OUT = 1 − αb.
    Normal,
    /// Disjoint coverage: OUT = min(1, (1 − αb)/αa), IN = max(0, 1 − (1 − αb)/αa).
    Disjoint,
    /// Conjoint coverage: OUT = max(0, 1 − αb/αa), IN = min(1, αb/αa).
    Conjoint,
}

/// PDF separable blend modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Separable {
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
}

/// PDF non-separable blend modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hsl {
    Hue,
    Saturation,
    Color,
    Luminosity,
}

/// A decoded pixman operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operator {
    /// `result = min(1, s·Fa + d·Fb)`.
    PorterDuff { family: Family, a: Term, b: Term },
    /// `result = min(1, s·min(1, (1 − αd)/αs) + d)`.
    Saturate,
    /// `result = (1 − αs)·d + (1 − αd)·s + B(s, d)` per channel.
    Separable(Separable),
    /// Same frame as [`Operator::Separable`], with a colour-vector blend.
    NonSeparable(Hsl),
}

impl Operator {
    /// Decodes a pixman operator number; `None` for numbers pixman does not
    /// define (14, 15, 0x1c–0x1f, 0x2c–0x2f, ≥ 0x3f).
    pub(crate) fn from_pixman(op: u8) -> Option<Self> {
        use Term::*;
        let pd = |n: u8| -> (Term, Term) {
            match n {
                0 => (Zero, Zero), // CLEAR
                1 => (One, Zero),  // SRC
                2 => (Zero, One),  // DST
                3 => (One, Out),   // OVER
                4 => (Out, One),   // OVER_REVERSE
                5 => (In, Zero),   // IN
                6 => (Zero, In),   // IN_REVERSE
                7 => (Out, Zero),  // OUT
                8 => (Zero, Out),  // OUT_REVERSE
                9 => (In, Out),    // ATOP
                10 => (Out, In),   // ATOP_REVERSE
                11 => (Out, Out),  // XOR
                _ => (One, One),   // ADD
            }
        };
        let porter_duff = |family, n| {
            let (a, b) = pd(n);
            Operator::PorterDuff { family, a, b }
        };
        Some(match op {
            0..=12 => porter_duff(Family::Normal, op),
            13 => Operator::Saturate,
            0x10..=0x1b => porter_duff(Family::Disjoint, op - 0x10),
            0x20..=0x2b => porter_duff(Family::Conjoint, op - 0x20),
            0x30..=0x3a => Operator::Separable(match op {
                0x30 => Separable::Multiply,
                0x31 => Separable::Screen,
                0x32 => Separable::Overlay,
                0x33 => Separable::Darken,
                0x34 => Separable::Lighten,
                0x35 => Separable::ColorDodge,
                0x36 => Separable::ColorBurn,
                0x37 => Separable::HardLight,
                0x38 => Separable::SoftLight,
                0x39 => Separable::Difference,
                _ => Separable::Exclusion,
            }),
            0x3b..=0x3e => Operator::NonSeparable(match op {
                0x3b => Hsl::Hue,
                0x3c => Hsl::Saturation,
                0x3d => Hsl::Color,
                _ => Hsl::Luminosity,
            }),
            _ => return None,
        })
    }
}

/// pixman `DIV_UN8`: `a·255/b` rounded. Callers guarantee `b > 0`.
#[inline]
fn div_un8(a: u32, b: u32) -> u32 {
    (a * 255 + b / 2) / b
}

/// pixman `DIV_ONE_UN8`: `x/255` rounded, for `x` in `0..=255²`.
#[inline]
fn div_one_un8(x: i64) -> u32 {
    let x = x.clamp(0, 255 * 255) as u32 + 0x80;
    (x + (x >> 8)) >> 8
}

/// One factor (`Fa` with `own = αs, other = αd`, or `Fb` with them swapped).
#[inline]
fn factor(family: Family, term: Term, own: u32, other: u32) -> u32 {
    match (term, family) {
        (Term::Zero, _) => 0,
        (Term::One, _) => 255,
        (Term::In, Family::Normal) => other,
        (Term::Out, Family::Normal) => 255 - other,
        (Term::Out, Family::Disjoint) => {
            let b = 255 - other;
            if b >= own { 255 } else { div_un8(b, own) }
        }
        (Term::In, Family::Disjoint) => {
            let b = 255 - other;
            if b >= own { 0 } else { 255 - div_un8(b, own) }
        }
        (Term::Out, Family::Conjoint) => {
            if other >= own {
                0
            } else {
                255 - div_un8(other, own)
            }
        }
        (Term::In, Family::Conjoint) => {
            if other >= own {
                255
            } else {
                div_un8(other, own)
            }
        }
    }
}

/// `B(s, d)` of a separable mode in 255² units, from premultiplied channel
/// values (`d`, `s`) and alphas (`ad`, `as_`), all `0..=255`.
fn blend(mode: Separable, d: i64, ad: i64, s: i64, as_: i64) -> i64 {
    match mode {
        Separable::Multiply => s * d,
        Separable::Screen => s * ad + d * as_ - s * d,
        Separable::Overlay => hard_light(d, ad, s, as_, 2 * d < ad),
        Separable::HardLight => hard_light(d, ad, s, as_, 2 * s < as_),
        Separable::Darken => (s * ad).min(d * as_),
        Separable::Lighten => (s * ad).max(d * as_),
        Separable::ColorDodge => {
            if d == 0 {
                0
            } else if as_ * d >= ad * (as_ - s) || as_ - s <= 0 {
                ad * as_
            } else {
                as_ * as_ * d / (as_ - s)
            }
        }
        Separable::ColorBurn => {
            if d >= ad {
                ad * as_
            } else if as_ * (ad - d) >= s * ad || s <= 0 {
                0
            } else {
                as_ * ad - as_ * as_ * (ad - d) / s
            }
        }
        Separable::SoftLight => soft_light(d, ad, s, as_),
        Separable::Difference => (s * ad - d * as_).abs(),
        Separable::Exclusion => s * ad + d * as_ - 2 * d * s,
    }
}

/// Multiply/screen split shared by overlay and hard light.
#[inline]
fn hard_light(d: i64, ad: i64, s: i64, as_: i64, low: bool) -> i64 {
    if low {
        2 * s * d
    } else {
        as_ * ad - 2 * (ad - d) * (as_ - s)
    }
}

/// PDF soft light, premultiplied, scaled by 255² (pixman computes this one in
/// floating point; here the square root is taken in 16.16 fixed point).
fn soft_light(d: i64, ad: i64, s: i64, as_: i64) -> i64 {
    if 2 * s < as_ {
        if ad == 0 {
            d * as_
        } else {
            d * as_ - d * (ad - d) * (as_ - 2 * s) / ad
        }
    } else if ad == 0 {
        0
    } else if 4 * d <= ad {
        d * as_ + (2 * s - as_) * d * (16 * d * d - 12 * d * ad + 3 * ad * ad) / (ad * ad)
    } else {
        // Inputs are bytes, so d·ad < 2¹⁶ and the shift cannot overflow.
        let root = ((d * ad).max(0) as u64) << 32;
        let root = root.isqrt() as i64; // √(d·ad) in 16.16
        d * as_ + (root - (d << 16)) * (2 * s - as_) / 65536
    }
}

/// `R·0.30 + G·0.59 + B·0.11` (colour order `[r, g, b]`).
#[inline]
fn lum(c: [i64; 3]) -> i64 {
    (c[0] * 30 + c[1] * 59 + c[2] * 11) / 100
}

#[inline]
fn sat(c: [i64; 3]) -> i64 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

/// PDF `ClipColor`, with `a` the alpha that the colour must not exceed.
fn clip_color(c: &mut [i64; 3], a: i64) {
    let l = lum(*c);
    let min = c[0].min(c[1]).min(c[2]);
    let max = c[0].max(c[1]).max(c[2]);
    if min < 0 {
        if l - min <= 0 {
            *c = [0; 3];
        } else {
            for v in c.iter_mut() {
                *v = l + (*v - l) * l / (l - min);
            }
        }
    }
    if max > a {
        if max - l <= 0 {
            *c = [a; 3];
        } else {
            for v in c.iter_mut() {
                *v = l + (*v - l) * (a - l) / (max - l);
            }
        }
    }
}

/// PDF `SetLum` followed by `ClipColor`.
fn set_lum(c: &mut [i64; 3], a: i64, l: i64) {
    let delta = l - lum(*c);
    for v in c.iter_mut() {
        *v += delta;
    }
    clip_color(c, a);
}

/// PDF `SetSat`.
fn set_sat(c: &mut [i64; 3], s: i64) {
    let mut idx = [0usize, 1, 2];
    idx.sort_by_key(|&i| c[i]);
    let [lo, mid, hi] = idx;
    if c[hi] > c[lo] {
        c[mid] = (c[mid] - c[lo]) * s / (c[hi] - c[lo]);
        c[hi] = s;
    } else {
        c[mid] = 0;
        c[hi] = 0;
    }
    c[lo] = 0;
}

/// `sa·da·B(Cs, Cb)` of an HSL mode in 255² units (`[r, g, b]` order).
/// Luminosities are taken of the already scaled colours (pixman scales a
/// truncated 8-bit luminosity, which costs up to a unit of precision).
fn blend_hsl(mode: Hsl, d: [i64; 3], da: i64, s: [i64; 3], sa: i64) -> [i64; 3] {
    let mul = |c: [i64; 3], k: i64| c.map(|v| v * k);
    match mode {
        Hsl::Hue => {
            let mut c = mul(s, da);
            set_sat(&mut c, sat(d) * sa);
            set_lum(&mut c, sa * da, lum(mul(d, sa)));
            c
        }
        Hsl::Saturation => {
            let mut c = mul(d, sa);
            set_sat(&mut c, sat(s) * da);
            set_lum(&mut c, sa * da, lum(mul(d, sa)));
            c
        }
        Hsl::Color => {
            let mut c = mul(s, da);
            set_lum(&mut c, sa * da, lum(mul(d, sa)));
            c
        }
        Hsl::Luminosity => {
            let mut c = mul(d, sa);
            set_lum(&mut c, sa * da, lum(mul(s, da)));
            c
        }
    }
}

/// Byte `k` (0 = blue … 3 = alpha) of a pixel.
#[inline(always)]
fn ch(p: u32, k: usize) -> u32 {
    (p >> (8 * k)) & 0xff
}

/// Combines one pixel: `dest = op(src IN mask, dest)`.
///
/// With `component_alpha`, every mask channel weighs its own source channel
/// and the source alpha seen by that channel is `αs·m[k]` (pixman's
/// `combine_mask_ca`); otherwise the mask alpha weighs all four channels.
/// pixman has no component-alpha variant of the HSL modes and leaves the
/// destination unchanged for them; so does this.
#[inline]
pub(crate) fn combine(op: Operator, s: u32, m: u32, d: u32, component_alpha: bool) -> u32 {
    let sa = s >> 24;
    let ma = m >> 24;
    // Masked source and per-channel source alpha, by byte index.
    let mut sc = [0u32; 4];
    let mut sac = [0u32; 4];
    for k in 0..4 {
        let mk = if component_alpha { ch(m, k) } else { ma };
        sc[k] = mul_un8(ch(s, k), mk);
        sac[k] = mul_un8(sa, mk);
    }
    let dc = [ch(d, 0), ch(d, 1), ch(d, 2), ch(d, 3)];
    let da = dc[3];
    let pack = |c: [u32; 4]| c[0] | c[1] << 8 | c[2] << 16 | c[3] << 24;
    match op {
        Operator::PorterDuff { family, a, b } => pack(std::array::from_fn(|k| {
            let fa = factor(family, a, sac[k], da);
            let fb = factor(family, b, da, sac[k]);
            (mul_un8(sc[k], fa) + mul_un8(dc[k], fb)).min(255)
        })),
        Operator::Saturate => pack(std::array::from_fn(|k| {
            let room = 255 - da;
            let fa = if sac[k] > room {
                div_un8(room, sac[k])
            } else {
                255
            };
            (mul_un8(sc[k], fa) + dc[k]).min(255)
        })),
        Operator::Separable(mode) => {
            let (da, sa) = (i64::from(da), i64::from(sc[3]));
            pack(std::array::from_fn(|k| {
                if k == 3 {
                    return div_one_un8(255 * da + 255 * sa - sa * da);
                }
                let (dk, sk, ak) = (i64::from(dc[k]), i64::from(sc[k]), i64::from(sac[k]));
                div_one_un8((255 - ak) * dk + (255 - da) * sk + blend(mode, dk, da, sk, ak))
            }))
        }
        Operator::NonSeparable(_) if component_alpha => d,
        Operator::NonSeparable(mode) => {
            let (da, sa) = (i64::from(da), i64::from(sc[3]));
            let rgb = |c: [u32; 4]| [i64::from(c[2]), i64::from(c[1]), i64::from(c[0])];
            let (d3, s3) = (rgb(dc), rgb(sc));
            let c = blend_hsl(mode, d3, da, s3, sa);
            let out = |i: usize| div_one_un8((255 - sa) * d3[i] + (255 - da) * s3[i] + c[i]);
            pack([
                out(2),
                out(1),
                out(0),
                div_one_un8(255 * da + 255 * sa - sa * da),
            ])
        }
    }
}
