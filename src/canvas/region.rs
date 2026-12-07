//! Destination regions: bounding box ∩ surface ∩ clip, as disjoint banded
//! rectangles (pixman-style y-x banding), plus span iteration through masks.

use super::types::{Bitmask, Clip, Mask, Rect};
use crate::{Error, Result};

/// Upper bound on clip rectangles accepted per command. Merging is
/// `O(bands × rects)`, so this keeps hostile inputs from stalling the client.
pub const MAX_CLIP_RECTS: usize = 8192;

/// Computes the region a command may touch: `bound ∩ union(clip)`, where
/// `bound` is already the bounding box clamped to the surface. The result is
/// disjoint rectangles sorted by `(top, left)`, grouped in bands of equal
/// `top`/`bottom`.
pub(crate) fn clip_region(bound: Rect, clip: &Clip<'_>) -> Result<Vec<Rect>> {
    match clip {
        Clip::None => Ok(if bound.is_empty() {
            Vec::new()
        } else {
            vec![bound]
        }),
        Clip::Rects(rects) => {
            if rects.len() > MAX_CLIP_RECTS {
                return Err(Error::protocol("clip: too many rectangles"));
            }
            let clipped: Vec<Rect> = rects.iter().filter_map(|r| r.intersect(&bound)).collect();
            Ok(union(clipped))
        }
    }
}

/// Union of arbitrary (possibly overlapping) non-empty rectangles into a
/// banded, disjoint list with vertically coalesced bands.
pub(crate) fn union(mut rects: Vec<Rect>) -> Vec<Rect> {
    if rects.len() <= 1 {
        return rects;
    }
    let mut ys: Vec<i32> = rects.iter().flat_map(|r| [r.top, r.bottom]).collect();
    ys.sort_unstable();
    ys.dedup();
    rects.sort_unstable_by_key(|r| r.top);

    let mut out: Vec<Rect> = Vec::new();
    let mut active: Vec<Rect> = Vec::new();
    let mut next = 0;
    let mut spans: Vec<(i32, i32)> = Vec::new();
    // Index in `out` where the previous band starts.
    let mut prev_band = 0;
    for w in ys.windows(2) {
        let (y0, y1) = (w[0], w[1]);
        active.retain(|r| r.bottom > y0);
        while next < rects.len() && rects[next].top <= y0 {
            active.push(rects[next]);
            next += 1;
        }
        if active.is_empty() {
            continue;
        }
        spans.clear();
        spans.extend(active.iter().map(|r| (r.left, r.right)));
        spans.sort_unstable();
        let mut merged = 0;
        for i in 1..spans.len() {
            if spans[i].0 <= spans[merged].1 {
                spans[merged].1 = spans[merged].1.max(spans[i].1);
            } else {
                merged += 1;
                spans[merged] = spans[i];
            }
        }
        spans.truncate(merged + 1);

        // Coalesce with the previous band when it touches and matches.
        let prev = &out[prev_band..];
        if !prev.is_empty()
            && prev[0].bottom == y0
            && prev.len() == spans.len()
            && prev
                .iter()
                .zip(&spans)
                .all(|(r, s)| r.left == s.0 && r.right == s.1)
        {
            for r in &mut out[prev_band..] {
                r.bottom = y1;
            }
            continue;
        }
        prev_band = out.len();
        out.extend(spans.iter().map(|&(l, r)| Rect::new(l, y0, r, y1)));
    }
    out
}

/// Bounding box of a region, or `None` if it is empty.
pub(crate) fn extents(rects: &[Rect]) -> Option<Rect> {
    let first = *rects.first()?;
    Some(rects.iter().fold(first, |a, r| a.union(r)))
}

/// A mask positioned in destination coordinates.
pub(crate) struct PlacedMask<'a> {
    bits: &'a Bitmask,
    /// Mask x = dest x + `dx`.
    dx: i64,
    /// Mask y = dest y + `dy`.
    dy: i64,
    invert: bool,
}

impl<'a> PlacedMask<'a> {
    /// Places `mask` so that `mask.pos` lines up with `(origin_x, origin_y)`.
    pub(crate) fn new(mask: &Mask<'a>, origin_x: i32, origin_y: i32) -> Self {
        PlacedMask {
            bits: mask.bitmap,
            dx: i64::from(mask.pos.x) - i64::from(origin_x),
            dy: i64::from(mask.pos.y) - i64::from(origin_y),
            invert: mask.invert,
        }
    }
}

/// Calls `f(y, x0, x1)` for every horizontal run of pixels inside `rects`
/// (and inside the mask, if any). Runs are visited in region order.
pub(crate) fn for_each_span(
    rects: &[Rect],
    mask: Option<&PlacedMask<'_>>,
    mut f: impl FnMut(i32, i32, i32),
) {
    for r in rects {
        for y in r.top..r.bottom {
            match mask {
                None => f(y, r.left, r.right),
                Some(m) => mask_spans(m, y, r.left, r.right, &mut f),
            }
        }
    }
}

fn mask_spans(m: &PlacedMask<'_>, y: i32, x0: i32, x1: i32, f: &mut impl FnMut(i32, i32, i32)) {
    let my = i64::from(y) + m.dy;
    if my < 0 || my >= i64::from(m.bits.height()) {
        return;
    }
    // Restrict to the mask's horizontal extent.
    let mw = i64::from(m.bits.width());
    let lo = i64::from(x0).max(-m.dx);
    let hi = i64::from(x1).min(mw - m.dx);
    if lo >= hi {
        return;
    }
    let row = m.bits.row(my as u32);
    let want = !m.invert;
    let mut run_start: Option<i64> = None;
    for x in lo..hi {
        let mx = (x + m.dx) as usize;
        let bit = row[mx / 8] & (0x80 >> (mx % 8)) != 0;
        match (bit == want, run_start) {
            (true, None) => run_start = Some(x),
            (false, Some(s)) => {
                f(y, s as i32, x as i32);
                run_start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = run_start {
        f(y, s as i32, hi as i32);
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::Point;
    use super::*;

    fn area(rs: &[Rect]) -> i64 {
        rs.iter().map(|r| r.width() * r.height()).sum()
    }

    fn assert_disjoint(rs: &[Rect]) {
        for (i, a) in rs.iter().enumerate() {
            for b in &rs[i + 1..] {
                assert!(a.intersect(b).is_none(), "{a:?} overlaps {b:?}");
            }
        }
    }

    #[test]
    fn union_overlapping() {
        let rs = union(vec![Rect::new(0, 0, 10, 10), Rect::new(5, 5, 15, 15)]);
        assert_disjoint(&rs);
        assert_eq!(area(&rs), 100 + 100 - 25);
        let rs = union(vec![Rect::new(0, 0, 10, 10), Rect::new(0, 0, 10, 10)]);
        assert_eq!(rs, vec![Rect::new(0, 0, 10, 10)]);
        // Stacked rects with identical spans coalesce.
        let rs = union(vec![Rect::new(0, 0, 4, 2), Rect::new(0, 2, 4, 5)]);
        assert_eq!(rs, vec![Rect::new(0, 0, 4, 5)]);
        // Side-by-side rects merge horizontally.
        let rs = union(vec![Rect::new(0, 0, 2, 2), Rect::new(2, 0, 4, 2)]);
        assert_eq!(rs, vec![Rect::new(0, 0, 4, 2)]);
    }

    #[test]
    fn clip_bounds() {
        let bound = Rect::new(0, 0, 8, 8);
        let clip = [
            Rect::new(-5, -5, 2, 2),
            Rect::new(6, 6, 100, 100),
            Rect::new(3, 3, 2, 2),
        ];
        let rs = clip_region(bound, &Clip::Rects(&clip)).unwrap();
        assert_eq!(rs, vec![Rect::new(0, 0, 2, 2), Rect::new(6, 6, 8, 8)]);
        assert!(clip_region(bound, &Clip::Rects(&[])).unwrap().is_empty());
        let many = vec![Rect::new(0, 0, 1, 1); MAX_CLIP_RECTS + 1];
        assert!(clip_region(bound, &Clip::Rects(&many)).is_err());
    }

    #[test]
    fn spans_through_mask() {
        let bits = Bitmask::from_packed(4, 1, 1, &[0b1011_0000], false, true).unwrap();
        let mask = Mask {
            bitmap: &bits,
            pos: Point::new(0, 0),
            invert: false,
        };
        let pm = PlacedMask::new(&mask, 10, 0);
        let mut got = Vec::new();
        for_each_span(&[Rect::new(8, 0, 20, 2)], Some(&pm), |y, a, b| {
            got.push((y, a, b))
        });
        assert_eq!(got, vec![(0, 10, 11), (0, 12, 14)]);
        let inv = Mask {
            invert: true,
            ..mask
        };
        let pm = PlacedMask::new(&inv, 10, 0);
        got.clear();
        for_each_span(&[Rect::new(8, 0, 20, 2)], Some(&pm), |y, a, b| {
            got.push((y, a, b))
        });
        assert_eq!(got, vec![(0, 11, 12)]);
    }
}
