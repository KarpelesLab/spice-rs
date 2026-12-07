//! STROKE: zero-width SPICE paths.
//!
//! A port of spice-common's `canvas_draw_stroke` and the parts of `lines.c`
//! (the X11 `mi` line code) it reaches. spice-common always strokes with a
//! line width of 0 and `CapNotLast` (Win32 cosmetic lines are
//! endpoint-exclusive):
//!
//! - solid paths go through `miZeroLine`: Bresenham with the X11 default
//!   octant bias, clipped to the surface with exact error-term restarts;
//! - dashed (`STYLED`) paths go through `miZeroDashLine`, which X implements
//!   as a one-pixel-wide `miWideDash`: each dash is a small polygon, scan
//!   converted with the `mi` polygon rules, with miter (or, past the miter
//!   limit, bevel) joins between segments.
//!
//! Both are ported here, including the "careful rop" span-group
//! de-duplication `mi` applies to non-idempotent raster ops on dashed
//! polylines. Round/projecting caps, round joins and double dashes are not
//! ported: spice never selects them. Like spice-common, `back_mode` is
//! ignored.
//!
//! Coordinates are 28.4 fixed point and rounded with spice-common's
//! `fix_to_int`. Béziers are flattened with spice-common's subdivision
//! criterion, with the recursion depth capped. All arithmetic is done in
//! 64-bit (or 128-bit) integers, so extreme coordinates cannot overflow, and
//! the total work per command is bounded (see [`MAX_STROKE_POINTS`]).

use super::region::extents;
use super::surface::{BrushOp, Surface};
use super::types::{Brush, Clip, Point, Rect, Rop, RopInput, Ropd};
use crate::{Error, Result};

/// Most points (after Bézier flattening) accepted in one STROKE command.
pub const MAX_STROKE_POINTS: usize = 1 << 20;

/// Most dash entries accepted in a line style.
pub const MAX_DASHES: usize = 1024;

/// Bézier subdivision depth limit (at most `2^16` lines per curve).
/// spice-common recurses until the curve is flat, which never happens for
/// some degenerate curves (it overflows the stack).
const MAX_BEZIER_DEPTH: u32 = 16;

/// Work units (pixels, polygon rows, dash pieces) one STROKE may cost before
/// it is rejected.
const STROKE_BUDGET: u64 = 1 << 25;

/// Path segment flags (SPICE `PathFlags`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PathFlags(pub u8);

impl PathFlags {
    /// The segment starts a new sub-path at its first point.
    pub const BEGIN: PathFlags = PathFlags(1 << 0);
    /// The segment ends the current sub-path.
    pub const END: PathFlags = PathFlags(1 << 1);
    /// With [`PathFlags::END`]: close the sub-path back to its first point.
    pub const CLOSE: PathFlags = PathFlags(1 << 3);
    /// The points are cubic Bézier control points, three per curve.
    pub const BEZIER: PathFlags = PathFlags(1 << 4);

    /// `true` if all bits of `other` are set.
    pub const fn contains(self, other: PathFlags) -> bool {
        self.0 & other.0 == other.0
    }
}

impl core::ops::BitOr for PathFlags {
    type Output = PathFlags;
    fn bitor(self, rhs: PathFlags) -> PathFlags {
        PathFlags(self.0 | rhs.0)
    }
}

/// Line attribute flags (SPICE `LineFlags`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LineFlags(pub u8);

impl LineFlags {
    /// The dash pattern starts with its last entry's gap.
    pub const START_WITH_GAP: LineFlags = LineFlags(1 << 2);
    /// The line is dashed with [`Stroke::style`].
    pub const STYLED: LineFlags = LineFlags(1 << 3);

    /// `true` if all bits of `other` are set.
    pub const fn contains(self, other: LineFlags) -> bool {
        self.0 & other.0 == other.0
    }
}

impl core::ops::BitOr for LineFlags {
    type Output = LineFlags;
    fn bitor(self, rhs: LineFlags) -> LineFlags {
        LineFlags(self.0 | rhs.0)
    }
}

/// One segment of a path (SPICE `PathSeg`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathSegment {
    /// Segment flags.
    pub flags: PathFlags,
    /// Points in 28.4 fixed point (`x = 16` is pixel 1).
    pub points: Vec<Point>,
}

/// Parameters of a STROKE command.
#[derive(Clone, Copy, Debug)]
pub struct Stroke<'a> {
    /// The path.
    pub path: &'a [PathSegment],
    /// Line flags.
    pub line_flags: LineFlags,
    /// Dash pattern (28.4 fixed-point on/off lengths), used when
    /// `line_flags` contains [`LineFlags::STYLED`]. Each length is rounded
    /// to an integer and truncated to 8 bits, like spice-common. An empty
    /// pattern draws a solid line.
    pub style: &'a [i32],
    /// The brush.
    pub brush: Brush<'a>,
    /// Raster op (brush vs destination).
    pub fore_mode: Ropd,
    /// Unused (as in spice-common).
    pub back_mode: Ropd,
}

/// spice-common `fix_to_int`: round a 28.4 value, `.5` rounding down.
fn fix_to_int(v: i64) -> i64 {
    let rem = v & 0xf;
    let val = v >> 4;
    if rem > 8 { val + 1 } else { val }
}

fn fix_point(p: Point) -> Point {
    Point::new(
        fix_to_int(i64::from(p.x)) as i32,
        fix_to_int(i64::from(p.y)) as i32,
    )
}

/// Polylines of a path, as spice-common hands them to the line code.
struct Lines {
    out: Vec<Vec<Point>>,
    cur: Vec<Point>,
    total: usize,
}

impl Lines {
    fn push(&mut self, p: Point) -> Result<()> {
        self.total += 1;
        if self.total > MAX_STROKE_POINTS {
            return Err(Error::protocol("stroke: too many points"));
        }
        self.cur.push(p);
        Ok(())
    }

    /// spice-common `stroke_lines_draw`. Single points draw nothing with
    /// `CapNotLast`, so they are dropped.
    fn flush(&mut self) {
        if self.cur.len() >= 2 {
            self.out.push(std::mem::take(&mut self.cur));
        } else {
            self.cur.clear();
        }
    }

    /// spice-common `subdivide_bezier`, in 64/128-bit arithmetic.
    fn bezier(&mut self, p: [(i64, i64); 4], depth: u32) -> Result<()> {
        let [p0, p1, p2, p3] = p;
        let dot = |ax: i64, ay: i64, bx: i64, by: i64| {
            (i128::from(ax) * i128::from(bx) + i128::from(ay) * i128::from(by)) >> 4
        };
        let a2 = dot(p1.0 - p0.0, p1.1 - p0.1, p1.0 - p0.0, p1.1 - p0.1);
        let b2 = dot(p3.0 - p0.0, p3.1 - p0.1, p3.0 - p0.0, p3.1 - p0.1);
        let c2 = dot(p2.0 - p3.0, p2.1 - p3.1, p2.0 - p3.0, p2.1 - p3.1);
        let ab = dot(p1.0 - p0.0, p1.1 - p0.1, p3.0 - p0.0, p3.1 - p0.1);
        let cb = dot(p2.0 - p3.0, p2.1 - p3.1, p0.0 - p3.0, p0.1 - p3.1);
        let h1 = (a2 * b2 - ab * ab) >> 3;
        let h2 = (c2 * b2 - cb * cb) >> 3;
        if depth >= MAX_BEZIER_DEPTH || (h1 < b2 && h2 < b2) {
            // Deviation below half a pixel: a straight line.
            return self.push(Point::new(fix_to_int(p3.0) as i32, fix_to_int(p3.1) as i32));
        }
        // C integer division truncates toward zero, as Rust's does.
        let mid = |a: (i64, i64), b: (i64, i64)| ((a.0 + b.0) / 2, (a.1 + b.1) / 2);
        let p01 = mid(p0, p1);
        let p12 = mid(p1, p2);
        let p23 = mid(p2, p3);
        let p012 = mid(p01, p12);
        let p123 = mid(p12, p23);
        let p0123 = mid(p012, p123);
        self.bezier([p0, p01, p012, p0123], depth + 1)?;
        self.bezier([p0123, p123, p23, p3], depth + 1)
    }
}

/// Turns a path into integer polylines (the `canvas_draw_stroke` segment
/// loop). Malformed paths are rejected before anything is drawn.
fn flatten(path: &[PathSegment]) -> Result<Vec<Vec<Point>>> {
    let mut lines = Lines {
        out: Vec::new(),
        cur: Vec::new(),
        total: 0,
    };
    for seg in path {
        let mut pts = seg.points.as_slice();
        if seg.flags.contains(PathFlags::BEGIN) {
            lines.flush();
            let Some((&first, rest)) = pts.split_first() else {
                return Err(Error::protocol("stroke: BEGIN segment without points"));
            };
            lines.push(fix_point(first))?;
            pts = rest;
        }
        if seg.flags.contains(PathFlags::BEZIER) {
            if !pts.len().is_multiple_of(3) {
                return Err(Error::protocol(
                    "stroke: Bézier point count not a multiple of 3",
                ));
            }
            for c in pts.as_chunks::<3>().0 {
                let Some(&last) = lines.cur.last() else {
                    return Err(Error::protocol("stroke: Bézier without a start point"));
                };
                let f = |p: Point| (i64::from(p.x), i64::from(p.y));
                let p0 = (i64::from(last.x) << 4, i64::from(last.y) << 4);
                lines.bezier([p0, f(c[0]), f(c[1]), f(c[2])], 0)?;
            }
        } else {
            for &p in pts {
                lines.push(fix_point(p))?;
            }
        }
        if seg.flags.contains(PathFlags::END) {
            if seg.flags.contains(PathFlags::CLOSE)
                && let Some(&first) = lines.cur.first()
            {
                lines.push(first)?;
            }
            lines.flush();
        }
    }
    lines.flush();
    Ok(lines.out)
}

/// The resolved dash pattern (`gc.base.dash` / `dashOffset`).
struct Dashes {
    list: Vec<u8>,
    offset: i64,
}

fn dashes(stroke: &Stroke<'_>) -> Result<Option<Dashes>> {
    if !stroke.line_flags.contains(LineFlags::STYLED) || stroke.style.is_empty() {
        return Ok(None);
    }
    if stroke.style.len() > MAX_DASHES {
        return Err(Error::protocol("stroke: too many dash entries"));
    }
    // `unsigned char` in spice-common: rounded, then truncated to 8 bits.
    let mut list: Vec<u8> = stroke
        .style
        .iter()
        .map(|&s| fix_to_int(i64::from(s)) as u8)
        .collect();
    let mut offset = 0;
    if stroke.line_flags.contains(LineFlags::START_WITH_GAP) {
        list.rotate_left(1);
        offset = i64::from(list[0]);
    }
    if list.iter().all(|&d| d == 0) {
        // `mi` would loop forever on this.
        return Err(Error::protocol("stroke: dash pattern of zero length"));
    }
    Ok(Some(Dashes { list, offset }))
}

impl Surface {
    /// STROKE: draw a path with zero-width (one-pixel) lines, solid or
    /// dashed, combining the brush with the destination via `fore_mode`.
    ///
    /// Lines are endpoint-exclusive. Malformed paths (a Bézier without a
    /// start point or with a point count not a multiple of 3, a `BEGIN`
    /// segment without points), all-zero dash patterns and paths above
    /// [`MAX_STROKE_POINTS`] are rejected before drawing; a path whose
    /// rasterisation exceeds the per-command work limit fails part way.
    pub fn stroke(
        &mut self,
        bbox: &Rect,
        clip: &Clip<'_>,
        stroke: &Stroke<'_>,
    ) -> Result<Option<Rect>> {
        let region = self.region_for(bbox, clip)?;
        if region.is_empty() {
            return Ok(None);
        }
        let dashes = dashes(stroke)?;
        let lines = flatten(stroke.path)?;
        let rop = stroke.fore_mode.to_rop(RopInput::Brush, RopInput::Dest);
        if rop == Rop::NOOP || lines.is_empty() {
            return Ok(None);
        }
        let brush = self.resolve_brush(&stroke.brush)?;
        let window = extents(&region).unwrap_or_default();
        let mut p = Painter {
            surf: self,
            window,
            region,
            brush,
            rop,
            budget: STROKE_BUDGET,
            dirty: None,
            rects: Vec::new(),
            group: None,
            group_compacted: 0,
        };
        for l in &lines {
            match &dashes {
                Some(d) => p.wide_dash(l, d)?,
                None => p.zero_line(l)?,
            }
        }
        Ok(p.dirty)
    }
}

/// Rasterisation state: the `StrokeGC` of spice-common.
struct Painter<'s, 'b> {
    surf: &'s mut Surface,
    /// `dest_region`: bbox ∩ surface ∩ clip, banded.
    region: Vec<Rect>,
    /// Extents of `region`.
    window: Rect,
    brush: BrushOp<'b>,
    rop: Rop,
    budget: u64,
    dirty: Option<Rect>,
    /// Scratch for clipped spans.
    rects: Vec<Rect>,
    /// `mi` span group for careful rops: clipped `(y, x0, x1)` runs.
    group: Option<Vec<(i32, i32, i32)>>,
    group_compacted: usize,
}

/// A span `(y, x, width)` in unclipped coordinates.
type Span = (i64, i64, i64);

impl Painter<'_, '_> {
    fn spend(&mut self, n: u64) -> Result<()> {
        match self.budget.checked_sub(n) {
            Some(b) => {
                self.budget = b;
                Ok(())
            }
            None => {
                self.budget = 0;
                Err(Error::protocol("stroke: path too complex"))
            }
        }
    }

    /// `spice_canvas_clip_spans` + `stroke_fill_spans`: paints spans clipped
    /// to the destination region (or, with a span group, records them).
    fn fill_spans(&mut self, spans: &[Span]) {
        self.rects.clear();
        for &(y, x, w) in spans {
            clip_span(&self.region, y, x, x.saturating_add(w), &mut self.rects);
        }
        if self.rects.is_empty() {
            return;
        }
        if let Some(g) = &mut self.group {
            g.extend(self.rects.iter().map(|r| (r.top, r.left, r.right)));
            // Keep memory proportional to the covered area.
            if g.len() > 2 * self.group_compacted + 65536 {
                compact(g);
                self.group_compacted = g.len();
            }
            return;
        }
        self.paint_rects();
    }

    fn paint_rects(&mut self) {
        self.surf
            .draw_brush(&self.rects, None, &self.brush, self.rop);
        if let Some(d) = self.surf.finish_for(&self.rects) {
            self.dirty = Some(self.dirty.map_or(d, |o| o.union(&d)));
        }
    }

    /// `miFillUniqueSpanGroup`: paints the union of the recorded spans once.
    fn flush_group(&mut self) {
        let Some(mut g) = self.group.take() else {
            return;
        };
        self.group_compacted = 0;
        compact(&mut g);
        self.rects.clear();
        self.rects
            .extend(g.iter().map(|&(y, x0, x1)| Rect::new(x0, y, x1, y + 1)));
        if !self.rects.is_empty() {
            self.paint_rects();
        }
    }

    /// `miZeroLine` with `CapNotLast`, `CoordModeOrigin`.
    fn zero_line(&mut self, pts: &[Point]) -> Result<()> {
        let Some((&first, rest)) = pts.split_first() else {
            return Ok(());
        };
        let xright = i64::from(self.surf.width()) - 1;
        let ybottom = i64::from(self.surf.height()) - 1;
        let bounds = ClipBox {
            xmin: 0,
            ymin: 0,
            xmax: xright,
            ymax: ybottom,
        };
        let mut spans: Vec<Span> = Vec::new();
        let (mut x2, mut y2) = (i64::from(first.x), i64::from(first.y));
        let mut oc2 = bounds.outcode(x2, y2);
        for p in rest {
            if !spans.is_empty() {
                self.fill_spans(&spans);
                spans.clear();
            }
            let (x1, y1, oc1) = (x2, y2, oc2);
            x2 = i64::from(p.x);
            y2 = i64::from(p.y);
            oc2 = bounds.outcode(x2, y2);

            let mut octant = 0u32;
            let (mut adx, mut signdx) = (x2 - x1, 1);
            if adx < 0 {
                adx = -adx;
                signdx = -1;
                octant |= XDECREASING;
            }
            let (mut ady, mut signdy) = (y2 - y1, 1);
            if ady < 0 {
                ady = -ady;
                signdy = -1;
                octant |= YDECREASING;
            }
            let xmajor = adx > ady;
            let (e1, e2, mut e, mut length);
            if xmajor {
                e1 = ady << 1;
                e2 = e1 - (adx << 1);
                e = e1 - adx;
                length = adx;
            } else {
                e1 = adx << 1;
                e2 = e1 - (ady << 1);
                e = e1 - ady;
                length = ady;
                octant |= YMAJOR;
            }
            e -= i64::from((ZERO_LINE_BIAS >> octant) & 1);

            let (mut nx1, mut ny1, mut nx2, mut ny2) = (x1, y1, x2, y2);
            if oc1 | oc2 != 0 {
                let Some((pt1_clipped, pt2_clipped)) = bounds.clip_line(
                    [&mut nx1, &mut ny1, &mut nx2, &mut ny2],
                    adx,
                    ady,
                    octant,
                    oc1,
                    oc2,
                ) else {
                    continue;
                };
                length = if xmajor {
                    (nx2 - nx1).abs()
                } else {
                    (ny2 - ny1).abs()
                };
                // A clipped endpoint is drawn: the cap no longer matters.
                if pt2_clipped {
                    length += 1;
                }
                if pt1_clipped {
                    let clipdx = (nx1 - x1).abs();
                    let clipdy = (ny1 - y1).abs();
                    e += if xmajor {
                        clipdy * e2 + (clipdx - clipdy) * e1
                    } else {
                        clipdx * e2 + (clipdy - clipdx) * e1
                    };
                }
            }
            self.spend(length.max(0) as u64)?;

            let (mut x, mut y) = (nx1, ny1);
            let e3 = e2 - e1;
            e -= e1;
            let mut new_span = true;
            let mut current_y = 0;
            for _ in 0..length {
                // MI_OUTPUT_POINT
                match spans.last_mut() {
                    Some(s) if !new_span && y == current_y => {
                        s.1 = s.1.min(x);
                        s.2 += 1;
                    }
                    _ => {
                        spans.push((y, x, 1));
                        current_y = y;
                        new_span = false;
                    }
                }
                e += e1;
                if xmajor {
                    if e >= 0 {
                        y += signdy;
                        e += e3;
                    }
                    x += signdx;
                } else {
                    if e >= 0 {
                        x += signdx;
                        e += e3;
                    }
                    y += signdy;
                }
            }
        }
        if !spans.is_empty() {
            self.fill_spans(&spans);
        }
        Ok(())
    }

    /// `miWideDash` for `lineWidth = 1`, `LineOnOffDash`, `CapNotLast`,
    /// `JoinMiter` (what `miZeroDashLine` boils down to).
    fn wide_dash(&mut self, pts: &[Point], dashes: &Dashes) -> Result<()> {
        let npt = pts.len();
        if npt == 0 {
            return Ok(());
        }
        if npt >= 3 && careful_rop(self.rop) {
            self.group = Some(Vec::new());
        }
        let r = self.wide_dash_inner(pts, dashes);
        self.flush_group();
        r
    }

    fn wide_dash_inner(&mut self, pts: &[Point], dashes: &Dashes) -> Result<()> {
        let npt = pts.len();
        let (mut x2, mut y2) = (i64::from(pts[0].x), i64::from(pts[0].y));
        let self_join = pts[0] == pts[npt - 1];
        let mut first = true;
        let mut something_drawn = false;
        let (mut end_is_fg, mut first_is_fg, mut prev_is_fg) = (false, false, false);
        let mut left_face = Face::default();
        let mut right_face = Face::default();
        let mut prev_right_face = Face::default();
        let mut first_face = Face::default();
        let mut dash_index = 0usize;
        let mut dash_offset = 0i64;
        step_dash(
            dashes.offset,
            &mut dash_index,
            &dashes.list,
            &mut dash_offset,
        );
        for (i, p) in pts.iter().enumerate().skip(1) {
            let last = i == npt - 1;
            let (x1, y1) = (x2, y2);
            x2 = i64::from(p.x);
            y2 = i64::from(p.y);
            if x1 != x2 || y1 != y2 {
                something_drawn = true;
                let prev_dash_index = dash_index;
                self.wide_dash_segment(
                    &dashes.list,
                    &mut dash_offset,
                    &mut dash_index,
                    (x1, y1, x2, y2),
                    &mut left_face,
                    &mut right_face,
                )?;
                let start_is_fg = prev_dash_index & 1 == 0;
                end_is_fg = (dash_index & 1 == 1) ^ (dash_offset != 0);
                if start_is_fg {
                    if first || !prev_is_fg {
                        if first && self_join {
                            first_face = left_face;
                            first_is_fg = start_is_fg;
                        }
                    } else {
                        self.line_join(&mut left_face, &mut prev_right_face)?;
                    }
                }
                prev_right_face = right_face;
                prev_is_fg = end_is_fg;
                first = false;
            }
            if last && something_drawn && end_is_fg && self_join && first_is_fg {
                self.line_join(&mut first_face, &mut right_face)?;
            }
        }
        Ok(())
    }

    /// `miWideDashSegment` (on/off dashes, no caps).
    fn wide_dash_segment(
        &mut self,
        dash: &[u8],
        p_dash_offset: &mut i64,
        p_dash_index: &mut usize,
        (x1, y1, x2, y2): (i64, i64, i64, i64),
        left_face: &mut Face,
        right_face: &mut Face,
    ) -> Result<()> {
        let n = dash.len();
        let dx = x2 - x1;
        let dy = y2 - y1;
        let (fdx, fdy) = (dx as f64, dy as f64);
        let mut dash_index = *p_dash_index;
        let mut dash_remain = i64::from(dash[dash_index]) - *p_dash_offset;

        let l = 0.5;
        let (big_l, rdx, rdy);
        if dx == 0 {
            big_l = fdy.abs();
            rdx = 0.0;
            rdy = if dy < 0 { -l } else { l };
        } else if dy == 0 {
            big_l = fdx.abs();
            rdx = if dx < 0 { -l } else { l };
            rdy = 0.0;
        } else {
            big_l = fdx.hypot(fdy);
            let r = l / big_l;
            rdx = r * fdx;
            rdy = r * fdy;
        }
        let k = l * big_l;
        let mut l_remain = big_l;

        let mut slopes = [
            Slope { dx, dy, k },
            Slope {
                dx: -dy,
                dy: dx,
                k: 0.0,
            },
            Slope {
                dx: -dx,
                dy: -dy,
                k,
            },
            Slope {
                dx: dy,
                dy: -dx,
                k: 0.0,
            },
        ];
        let mut v = [Vertex::default(); 4];
        v[V_RIGHT] = Vertex { x: rdy, y: -rdx };
        v[V_TOP] = v[V_RIGHT];
        v[V_BOTTOM] = Vertex { x: -rdy, y: rdx };
        v[V_LEFT] = v[V_BOTTOM];

        // Off-window stretches of very long segments are skipped a whole
        // dash cycle at a time (shorter ones are walked exactly like `mi`).
        let skip = (big_l > LONG_SEGMENT)
            .then(|| visible_range(&self.window, (x1, y1), (fdx, fdy), big_l))
            .map(|(enter, exit)| (enter, exit, dash.iter().map(|&d| f64::from(d)).sum::<f64>()));

        while l_remain > dash_remain as f64 {
            if let Some((enter, exit, cycle)) = skip {
                let pos = big_l - l_remain;
                let cycles = if pos + cycle < enter {
                    ((enter - pos) / cycle).floor()
                } else if pos > exit {
                    ((l_remain - dash_remain as f64) / cycle).floor() - 1.0
                } else {
                    0.0
                };
                if cycles >= 1.0 {
                    let delta = cycles * cycle;
                    l_remain -= delta;
                    let (ddx, ddy) = ((delta * fdx) / big_l, (delta * fdy) / big_l);
                    for i in [V_RIGHT, V_BOTTOM] {
                        v[i].x += ddx;
                        v[i].y += ddy;
                    }
                    v[V_TOP] = v[V_RIGHT];
                    v[V_LEFT] = v[V_BOTTOM];
                    slopes[V_LEFT].k = -(v[V_RIGHT].x * fdx + v[V_RIGHT].y * fdy);
                    continue;
                }
            }
            self.spend(1)?;
            let dash_dx = (dash_remain as f64 * fdx) / big_l;
            let dash_dy = (dash_remain as f64 * fdy) / big_l;
            v[V_RIGHT].x += dash_dx;
            v[V_RIGHT].y += dash_dy;
            v[V_BOTTOM].x += dash_dx;
            v[V_BOTTOM].y += dash_dy;
            slopes[V_RIGHT].k = v[V_RIGHT].x * fdx + v[V_RIGHT].y * fdy;
            if dash_index & 1 == 0 {
                let poly = build_poly(&v, &slopes, x1, y1);
                self.fill_poly(&poly)?;
            }
            l_remain -= dash_remain as f64;
            dash_index += 1;
            if dash_index == n {
                dash_index = 0;
            }
            dash_remain = i64::from(dash[dash_index]);
            v[V_TOP] = v[V_RIGHT];
            v[V_LEFT] = v[V_BOTTOM];
            slopes[V_LEFT].k = -slopes[V_RIGHT].k;
        }

        if dash_index & 1 == 0 {
            v[V_TOP].x -= fdx;
            v[V_TOP].y -= fdy;
            v[V_LEFT].x -= fdx;
            v[V_LEFT].y -= fdy;
            v[V_RIGHT] = Vertex { x: rdy, y: -rdx };
            v[V_BOTTOM] = Vertex { x: -rdy, y: rdx };
            slopes[V_RIGHT].k = 0.0;
            slopes[V_LEFT].k += (dx * dx + dy * dy) as f64;
            let poly = build_poly(&v, &slopes, x2, y2);
            self.fill_poly(&poly)?;
        }
        // C `(int)` truncation.
        dash_remain = (dash_remain as f64 - l_remain) as i64;
        if dash_remain == 0 {
            dash_index += 1;
            if dash_index == n {
                dash_index = 0;
            }
            dash_remain = i64::from(dash[dash_index]);
        }

        *left_face = Face {
            x: x1,
            y: y1,
            dx,
            dy,
            xa: rdy,
            ya: -rdx,
            k,
        };
        *right_face = Face {
            x: x2,
            y: y2,
            dx: -dx,
            dy: -dy,
            xa: -rdy,
            ya: rdx,
            k,
        };
        *p_dash_index = dash_index;
        *p_dash_offset = i64::from(dash[dash_index]) - dash_remain;
        Ok(())
    }

    /// `miLineJoin` for `lineWidth = 1`, `JoinMiter`.
    fn line_join(&mut self, pl: &mut Face, pr: &mut Face) -> Result<()> {
        let denom = -(pl.dx as f64) * pr.dy as f64 + pr.dx as f64 * pl.dy as f64;
        if self.group.is_none() {
            // See if one of the lines will draw the joining pixel.
            if pl.dx > 0 || (pl.dx == 0 && pl.dy > 0) {
                return Ok(());
            }
            if pr.dx > 0 || (pr.dx == 0 && pr.dy > 0) {
                return Ok(());
            }
        }
        if denom == 0.0 {
            return Ok(());
        }
        let swapslopes = denom <= 0.0;
        let neg = |f: &mut Face| {
            f.xa = -f.xa;
            f.ya = -f.ya;
            f.dx = -f.dx;
            f.dy = -f.dy;
        };
        if swapslopes {
            neg(pr);
        } else {
            neg(pl);
        }
        let mut v = [Vertex::default(); 4];
        let mut s = [Slope::default(); 4];
        v[0] = Vertex { x: pr.xa, y: pr.ya };
        s[0] = Slope {
            dx: -pr.dy,
            dy: pr.dx,
            k: 0.0,
        };
        s[1] = Slope {
            dx: pl.dy,
            dy: -pl.dx,
            k: 0.0,
        };
        v[2] = Vertex { x: pl.xa, y: pl.ya };

        let my = (pl.dy as f64 * (pr.xa * pr.dy as f64 - pr.ya * pr.dx as f64)
            - pr.dy as f64 * (pl.xa * pl.dy as f64 - pl.ya * pl.dx as f64))
            / denom;
        let mx = if pl.dy != 0 {
            pl.xa + (my - pl.ya) * pl.dx as f64 / pl.dy as f64
        } else {
            pr.xa + (my - pr.ya) * pr.dx as f64 / pr.dy as f64
        };
        let count = if (mx * mx + my * my) * 4.0 > SQSECANT {
            // Past the miter limit: bevel.
            let dx = pr.xa - pl.xa;
            let dy = pr.ya - pl.ya;
            let scale = dx.abs().max(dy.abs());
            s[2].dx = ((dx * 65536.0) / scale) as i64;
            s[2].dy = ((dy * 65536.0) / scale) as i64;
            s[2].k = ((pl.xa + pr.xa) * s[2].dy as f64 - (pl.ya + pr.ya) * s[2].dx as f64) / 2.0;
            3
        } else {
            let sign = if swapslopes { -1 } else { 1 };
            s[2] = Slope {
                dx: sign * pl.dx,
                dy: sign * pl.dy,
                k: sign as f64 * pl.k,
            };
            v[3] = Vertex { x: mx, y: my };
            s[3] = Slope {
                dx: sign * pr.dx,
                dy: sign * pr.dy,
                k: sign as f64 * pr.k,
            };
            4
        };
        let poly = build_poly(&v[..count], &s[..count], pl.x, pl.y);
        self.fill_poly(&poly)
    }

    /// `miFillPolyHelper`.
    fn fill_poly(&mut self, poly: &Poly) -> Result<()> {
        let mut spans: Vec<Span> = Vec::new();
        let mut left = poly.left[..poly.nleft].iter();
        let mut right = poly.right[..poly.nright].iter();
        let (mut l, mut r) = (Edge::default(), Edge::default());
        let (mut lh, mut rh) = (0i64, 0i64);
        let mut y = poly.y;
        let mut lcount = poly.nleft;
        let mut rcount = poly.nright;
        while (lcount > 0 || lh != 0) && (rcount > 0 || rh != 0) {
            if lh == 0
                && let Some(e) = left.next()
            {
                l = *e;
                lh = e.height;
                lcount -= 1;
            }
            if rh == 0
                && let Some(e) = right.next()
            {
                r = *e;
                rh = e.height;
                rcount -= 1;
            }
            let mut height = lh.min(rh);
            lh -= height;
            rh -= height;
            if height > 0 {
                self.spend(height as u64)?;
            }
            while height > 0 {
                height -= 1;
                if r.x >= l.x {
                    spans.push((y, l.x, r.x - l.x + 1));
                }
                y = y.wrapping_add(1);
                l.step();
                r.step();
            }
        }
        self.fill_spans(&spans);
        Ok(())
    }
}

/// Segments longer than this (in pixels) get their invisible dashes skipped
/// a cycle at a time. X11 coordinates are 16-bit, so `mi` never walks more.
const LONG_SEGMENT: f64 = 65536.0;

/// Distance range along a segment (from `p`, direction `(dx, dy)` of length
/// `len`) whose points lie within `window` grown by a few pixels, or an
/// empty range (`enter > exit`) if none do.
fn visible_range(window: &Rect, p: (i64, i64), (dx, dy): (f64, f64), len: f64) -> (f64, f64) {
    const MARGIN: f64 = 4.0;
    let (mut enter, mut exit) = (0.0f64, len);
    for (o, d, lo, hi) in [
        (
            p.0 as f64,
            dx,
            f64::from(window.left),
            f64::from(window.right),
        ),
        (
            p.1 as f64,
            dy,
            f64::from(window.top),
            f64::from(window.bottom),
        ),
    ] {
        let (lo, hi) = (lo - MARGIN, hi + MARGIN);
        if d == 0.0 {
            if o < lo || o > hi {
                return (len, 0.0);
            }
            continue;
        }
        let a = (lo - o) * len / d;
        let b = (hi - o) * len / d;
        enter = enter.max(a.min(b));
        exit = exit.min(a.max(b));
    }
    (enter, exit)
}

/// Appends the parts of the run `[x0, x1)` on row `y` inside `region`.
fn clip_span(region: &[Rect], y: i64, x0: i64, x1: i64, out: &mut Vec<Rect>) {
    let Ok(y) = i32::try_from(y) else {
        return;
    };
    // Bands are sorted and disjoint, so `bottom` is non-decreasing.
    let start = region.partition_point(|r| r.bottom <= y);
    for r in &region[start..] {
        if r.top > y {
            break;
        }
        let l = x0.max(i64::from(r.left));
        let rr = x1.min(i64::from(r.right));
        if l < rr {
            out.push(Rect::new(l as i32, y, rr as i32, y + 1));
        }
    }
}

/// Sorts runs and merges overlapping or touching ones on the same row.
fn compact(g: &mut Vec<(i32, i32, i32)>) {
    g.sort_unstable();
    let mut out = 0;
    for i in 0..g.len() {
        let cur = g[i];
        if out > 0 {
            let prev = &mut g[out - 1];
            if prev.0 == cur.0 && cur.1 <= prev.2 {
                prev.2 = prev.2.max(cur.2);
                continue;
            }
        }
        g[out] = cur;
        out += 1;
    }
    g.truncate(out);
}

/// `miSpansCarefulRop`: raster ops for which painting a pixel twice differs
/// from painting it once.
fn careful_rop(rop: Rop) -> bool {
    (rop.0 & 0xc) == 0x8 || (rop.0 & 0x3) == 0x2
}

/// `miStepDash`. The caller guarantees the pattern is not all zeros.
fn step_dash(mut dist: i64, index: &mut usize, dash: &[u8], offset: &mut i64) {
    let n = dash.len();
    let mut di = *index;
    let off = *offset;
    if dist < i64::from(dash[di]) - off {
        *offset = off + dist;
        return;
    }
    dist -= i64::from(dash[di]) - off;
    di = (di + 1) % n;
    let total: i64 = dash.iter().map(|&d| i64::from(d)).sum();
    if total > 0 && total <= dist {
        dist %= total;
    }
    while dist >= i64::from(dash[di]) {
        dist -= i64::from(dash[di]);
        di = (di + 1) % n;
    }
    *index = di;
    *offset = dist;
}

// ---------------------------------------------------------------------------
// miZeroLine helpers
// ---------------------------------------------------------------------------

const XDECREASING: u32 = 4;
const YDECREASING: u32 = 2;
const YMAJOR: u32 = 1;

const fn octant(bits: u32) -> u32 {
    1 << bits
}

/// `DEFAULTZEROLINEBIAS`: octants 2, 3, 4 and 5 prefer an axial step when
/// the Bresenham error term is exactly zero.
const ZERO_LINE_BIAS: u32 = octant(YDECREASING | YMAJOR)
    | octant(XDECREASING | YDECREASING | YMAJOR)
    | octant(XDECREASING | YDECREASING)
    | octant(XDECREASING);

const OUT_LEFT: u32 = 0x08;
const OUT_RIGHT: u32 = 0x04;
const OUT_ABOVE: u32 = 0x02;
const OUT_BELOW: u32 = 0x01;

const T_2NDX: u32 = 1 << 0;
const T_2MDY: u32 = 0;
const T_DXNOTY: u32 = 1 << 1;
const T_DYNOTX: u32 = 0;
const T_SUBDXORY: u32 = 1 << 2;
const T_ADDDX: u32 = T_DXNOTY;
const T_SUBDX: u32 = T_DXNOTY | T_SUBDXORY;
const T_ADDDY: u32 = T_DYNOTX;
const T_SUBDY: u32 = T_DYNOTX | T_SUBDXORY;
const T_BIASSUBONE: u32 = 1 << 3;
const T_SUBBIAS: u32 = 0;
const T_DIV2DX: u32 = 1 << 4;
const T_DIV2DY: u32 = 0;
const T_ADDONE: u32 = 1 << 5;

const EQN1: u32 = T_2MDY | T_ADDDX | T_SUBBIAS | T_DIV2DX;
const EQN1B: u32 = T_2MDY | T_ADDDX | T_SUBBIAS | T_DIV2DX;
const EQN2: u32 = T_2MDY | T_ADDDX | T_BIASSUBONE | T_DIV2DX;
const EQN2B: u32 = T_2MDY | T_ADDDX | T_BIASSUBONE | T_DIV2DX;
const EQN3: u32 = T_2MDY | T_SUBDY | T_BIASSUBONE | T_DIV2DX | T_ADDONE;
const EQN3B: u32 = T_2MDY | T_ADDDY | T_BIASSUBONE | T_DIV2DX;
const EQN4: u32 = T_2MDY | T_SUBDY | T_SUBBIAS | T_DIV2DX | T_ADDONE;
const EQN4B: u32 = T_2MDY | T_ADDDY | T_SUBBIAS | T_DIV2DX;
const EQN5: u32 = T_2NDX | T_SUBDX | T_BIASSUBONE | T_DIV2DY | T_ADDONE;
const EQN5B: u32 = T_2NDX | T_ADDDX | T_BIASSUBONE | T_DIV2DY;
const EQN6: u32 = T_2NDX | T_SUBDX | T_SUBBIAS | T_DIV2DY | T_ADDONE;
const EQN6B: u32 = T_2NDX | T_ADDDX | T_SUBBIAS | T_DIV2DY;
const EQN7: u32 = T_2NDX | T_ADDDY | T_SUBBIAS | T_DIV2DY;
const EQN7B: u32 = T_2NDX | T_ADDDY | T_SUBBIAS | T_DIV2DY;
const EQN8: u32 = T_2NDX | T_ADDDY | T_BIASSUBONE | T_DIV2DY;
const EQN8B: u32 = T_2NDX | T_ADDDY | T_BIASSUBONE | T_DIV2DY;

/// Inclusive clip box of `miZeroLine` (the surface).
struct ClipBox {
    xmin: i64,
    ymin: i64,
    xmax: i64,
    ymax: i64,
}

impl ClipBox {
    /// `MIOUTCODES`.
    fn outcode(&self, x: i64, y: i64) -> u32 {
        let mut oc = 0;
        if x < self.xmin {
            oc |= OUT_LEFT;
        }
        if x > self.xmax {
            oc |= OUT_RIGHT;
        }
        if y < self.ymin {
            oc |= OUT_ABOVE;
        }
        if y > self.ymax {
            oc |= OUT_BELOW;
        }
        oc
    }

    /// `miZeroClipLine`: clips a Bresenham line to the box so that the
    /// clipped line covers exactly the pixels of the unclipped one. Returns
    /// whether each endpoint was clipped, or `None` if nothing is visible.
    fn clip_line(
        &self,
        [new_x1, new_y1, new_x2, new_y2]: [&mut i64; 4],
        adx: i64,
        ady: i64,
        octant: u32,
        mut oc1: u32,
        mut oc2: u32,
    ) -> Option<(bool, bool)> {
        let (mut x1, mut y1, mut x2, mut y2) = (*new_x1, *new_y1, *new_x2, *new_y2);
        let (mut x1o, mut y1o, mut x2o, mut y2o) = (x1, y1, x2, y2);
        let (mut clip1, mut clip2) = (0u32, 0u32);
        let mut swapped = false;
        let xmajor = octant & YMAJOR == 0;
        let bias = i64::from((ZERO_LINE_BIAS >> octant) & 1);
        // Each pass clips one endpoint against one edge; four edges per end
        // is the most a well-formed line needs.
        let mut passes = 0;
        loop {
            if oc1 & oc2 != 0 {
                return None;
            }
            if oc1 | oc2 == 0 {
                if swapped {
                    std::mem::swap(&mut x1, &mut x2);
                    std::mem::swap(&mut y1, &mut y2);
                    std::mem::swap(&mut clip1, &mut clip2);
                }
                break;
            }
            passes += 1;
            if passes > 16 {
                return None;
            }
            if oc1 == 0 {
                std::mem::swap(&mut x1, &mut x2);
                std::mem::swap(&mut y1, &mut y2);
                std::mem::swap(&mut x1o, &mut x2o);
                std::mem::swap(&mut y1o, &mut y2o);
                std::mem::swap(&mut oc1, &mut oc2);
                std::mem::swap(&mut clip1, &mut clip2);
                swapped = !swapped;
            }
            clip1 |= oc1;
            let mut negslope;
            let mut utmp;
            let eqn;
            let anchorval;
            let near = |d: i64| (0..=32767).contains(&d);
            let x_eqns = |near_end: bool| match (xmajor, near_end, swapped) {
                (true, true, false) => EQN1,
                (true, true, true) => EQN2,
                (false, true, false) => EQN3,
                (false, true, true) => EQN4,
                (true, false, false) => EQN2B,
                (true, false, true) => EQN1B,
                (false, false, false) => EQN4B,
                (false, false, true) => EQN3B,
            };
            let y_eqns = |near_end: bool| match (xmajor, near_end, swapped) {
                (true, true, false) => EQN5,
                (true, true, true) => EQN6,
                (false, true, false) => EQN7,
                (false, true, true) => EQN8,
                (true, false, false) => EQN6B,
                (true, false, true) => EQN5B,
                (false, false, false) => EQN8B,
                (false, false, true) => EQN7B,
            };
            if oc1 & (OUT_LEFT | OUT_RIGHT) != 0 {
                negslope = octant & YDECREASING != 0;
                let (edge, d_near, d_far) = if oc1 & OUT_LEFT != 0 {
                    (self.xmin, self.xmin - x1o, x2o - self.xmin)
                } else {
                    (self.xmax, x1o - self.xmax, self.xmax - x2o)
                };
                if near(d_near) {
                    utmp = d_near;
                    eqn = x_eqns(true);
                    anchorval = y1o;
                } else {
                    utmp = d_far;
                    eqn = x_eqns(false);
                    anchorval = y2o;
                    negslope = !negslope;
                }
                x1 = edge;
            } else {
                negslope = octant & XDECREASING != 0;
                let (edge, d_near, d_far) = if oc1 & OUT_ABOVE != 0 {
                    (self.ymin, self.ymin - y1o, y2o - self.ymin)
                } else {
                    (self.ymax, y1o - self.ymax, self.ymax - y2o)
                };
                if near(d_near) {
                    utmp = d_near;
                    eqn = y_eqns(true);
                    anchorval = x1o;
                } else {
                    utmp = d_far;
                    eqn = y_eqns(false);
                    anchorval = x2o;
                    negslope = !negslope;
                }
                y1 = edge;
            }
            if swapped {
                negslope = !negslope;
            }
            utmp <<= 1;
            utmp *= if eqn & T_2NDX != 0 { adx } else { ady };
            let term = if eqn & T_DXNOTY != 0 { adx } else { ady };
            if eqn & T_SUBDXORY != 0 {
                utmp -= term;
            } else {
                utmp += term;
            }
            if eqn & T_BIASSUBONE != 0 {
                utmp += bias - 1;
            } else {
                utmp -= bias;
            }
            let div = if eqn & T_DIV2DX != 0 {
                adx << 1
            } else {
                ady << 1
            };
            if div == 0 {
                return None;
            }
            utmp /= div;
            if eqn & T_ADDONE != 0 {
                utmp += 1;
            }
            if negslope {
                utmp = -utmp;
            }
            if eqn & T_2NDX != 0 {
                x1 = anchorval + utmp;
            } else {
                y1 = anchorval + utmp;
            }
            oc1 = self.outcode(x1, y1);
        }
        *new_x1 = x1;
        *new_y1 = y1;
        *new_x2 = x2;
        *new_y2 = y2;
        Some((clip1 != 0, clip2 != 0))
    }
}

// ---------------------------------------------------------------------------
// miWideDash helpers (polygon scan conversion)
// ---------------------------------------------------------------------------

const V_TOP: usize = 0;
const V_RIGHT: usize = 1;
const V_BOTTOM: usize = 2;
const V_LEFT: usize = 3;

/// `1/sin²(11/2)`: the miter limit constant.
const SQSECANT: f64 = 108.856472512142;

#[derive(Clone, Copy, Debug, Default)]
struct Vertex {
    x: f64,
    y: f64,
}

#[derive(Clone, Copy, Debug, Default)]
struct Slope {
    dx: i64,
    dy: i64,
    /// `x0 * dy - y0 * dx`
    k: f64,
}

#[derive(Clone, Copy, Debug, Default)]
struct Face {
    xa: f64,
    ya: f64,
    dx: i64,
    dy: i64,
    x: i64,
    y: i64,
    k: f64,
}

#[derive(Clone, Copy, Debug, Default)]
struct Edge {
    height: i64,
    x: i64,
    stepx: i64,
    signdx: i64,
    e: i64,
    dy: i64,
    dx: i64,
}

impl Edge {
    /// `MIPOLYSTEPLEFT` / `MIPOLYSTEPRIGHT`.
    fn step(&mut self) {
        self.x = self.x.wrapping_add(self.stepx);
        self.e = self.e.wrapping_add(self.dx);
        if self.e > 0 {
            self.x = self.x.wrapping_add(self.signdx);
            self.e = self.e.wrapping_sub(self.dy);
        }
    }
}

struct Poly {
    left: [Edge; 4],
    nleft: usize,
    right: [Edge; 4],
    nright: usize,
    /// First row.
    y: i64,
}

/// `ICEIL`, saturated so later integer arithmetic cannot overflow.
fn iceil(x: f64) -> i64 {
    const LIM: f64 = (1u64 << 60) as f64;
    x.ceil().clamp(-LIM, LIM) as i64
}

/// `miPolyBuildEdge`.
fn build_edge(y0: f64, k: f64, dx: i64, dy: i64, xi: i64, yi: i64, left: bool) -> (i64, Edge) {
    let (mut dx, mut dy, mut k) = (dx, dy, k);
    if dy < 0 {
        dy = -dy;
        dx = -dx;
        k = -k;
    }
    let y = iceil(y0);
    let xady = iceil(k).wrapping_add(y.wrapping_mul(dx));
    let x = if xady <= 0 {
        (xady.wrapping_neg() / dy).wrapping_neg() - 1
    } else {
        (xady - 1) / dy
    };
    let mut e = xady.wrapping_sub(x.wrapping_mul(dy));
    let mut edge = Edge {
        dy,
        ..Edge::default()
    };
    if dx >= 0 {
        edge.signdx = 1;
        edge.stepx = dx / dy;
        edge.dx = dx % dy;
    } else {
        edge.signdx = -1;
        edge.stepx = -(-dx / dy);
        edge.dx = -dx % dy;
        e = dy.wrapping_sub(e).wrapping_add(1);
    }
    edge.x = x.wrapping_add(i64::from(left)).wrapping_add(xi);
    edge.e = e.wrapping_sub(dy);
    (y.wrapping_add(yi), edge)
}

/// `StepAround`.
fn step_around(v: usize, incr: isize, max: usize) -> usize {
    let n = v as isize + incr;
    if n < 0 {
        max - 1
    } else if n as usize == max {
        0
    } else {
        n as usize
    }
}

/// `miPolyBuildPoly` for a convex polygon of 3 or 4 vertices relative to
/// `(xi, yi)`.
fn build_poly(v: &[Vertex], slopes: &[Slope], xi: i64, yi: i64) -> Poly {
    let count = v.len();
    let mut poly = Poly {
        left: [Edge::default(); 4],
        nleft: 0,
        right: [Edge::default(); 4],
        nright: 0,
        y: 0,
    };
    let (mut top, mut bottom) = (0, 0);
    let (mut miny, mut maxy) = (v[0].y, v[0].y);
    for (i, p) in v.iter().enumerate().skip(1) {
        if p.y < miny {
            top = i;
            miny = p.y;
        }
        if p.y >= maxy {
            bottom = i;
            maxy = p.y;
        }
    }
    let mut clockwise: isize = 1;
    let mut slopeoff: isize = 0;
    let j = step_around(top, -1, count);
    if slopes[j].dy.wrapping_mul(slopes[top].dx) > slopes[top].dy.wrapping_mul(slopes[j].dx) {
        clockwise = -1;
        slopeoff = -1;
    }
    let bottomy = iceil(maxy).wrapping_add(yi);
    let mut lasty = 0;
    let mut topy = 0;

    let mut s = step_around(top, slopeoff, count);
    let mut i = top;
    while i != bottom && poly.nright < 4 {
        if slopes[s].dy != 0 {
            let (y, e) = build_edge(
                v[i].y,
                slopes[s].k,
                slopes[s].dx,
                slopes[s].dy,
                xi,
                yi,
                false,
            );
            poly.right[poly.nright] = e;
            if poly.nright != 0 {
                poly.right[poly.nright - 1].height = y.wrapping_sub(lasty);
            } else {
                topy = y;
            }
            poly.nright += 1;
            lasty = y;
        }
        i = step_around(i, clockwise, count);
        s = step_around(s, clockwise, count);
    }
    if poly.nright != 0 {
        poly.right[poly.nright - 1].height = bottomy.wrapping_sub(lasty);
    }

    slopeoff = if slopeoff == 0 { -1 } else { 0 };
    let mut s = step_around(top, slopeoff, count);
    let mut i = top;
    while i != bottom && poly.nleft < 4 {
        if slopes[s].dy != 0 {
            let (y, e) = build_edge(
                v[i].y,
                slopes[s].k,
                slopes[s].dx,
                slopes[s].dy,
                xi,
                yi,
                true,
            );
            poly.left[poly.nleft] = e;
            if poly.nleft != 0 {
                poly.left[poly.nleft - 1].height = y.wrapping_sub(lasty);
            }
            poly.nleft += 1;
            lasty = y;
        }
        i = step_around(i, -clockwise, count);
        s = step_around(s, -clockwise, count);
    }
    if poly.nleft != 0 {
        poly.left[poly.nleft - 1].height = bottomy.wrapping_sub(lasty);
    }
    poly.y = topy;
    poly
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fix_rounding() {
        assert_eq!(fix_to_int(16), 1);
        assert_eq!(fix_to_int(16 + 8), 1);
        assert_eq!(fix_to_int(16 + 9), 2);
        // -0.5 rounds down too.
        assert_eq!(fix_to_int(-8), -1);
        assert_eq!(fix_to_int(-7), 0);
        assert_eq!(fix_to_int(-9), -1);
        assert_eq!(fix_to_int(i64::from(i32::MAX)), 1 << 27);
        assert_eq!(fix_to_int(i64::from(i32::MIN)), -(1 << 27));
    }

    #[test]
    fn dash_stepping() {
        let d = [2u8, 3];
        let (mut i, mut o) = (0, 0);
        step_dash(0, &mut i, &d, &mut o);
        assert_eq!((i, o), (0, 0));
        step_dash(1, &mut i, &d, &mut o);
        assert_eq!((i, o), (0, 1));
        step_dash(1, &mut i, &d, &mut o);
        assert_eq!((i, o), (1, 0));
        step_dash(5 * 1000 + 4, &mut i, &d, &mut o);
        assert_eq!((i, o), (0, 1));
        // Zero entries are skipped.
        let d = [0u8, 2, 0, 3];
        let (mut i, mut o) = (0, 0);
        step_dash(3, &mut i, &d, &mut o);
        assert_eq!((i, o), (3, 1));
    }

    #[test]
    fn compact_merges() {
        let mut g = vec![(1, 5, 7), (0, 0, 2), (1, 0, 5), (0, 4, 6), (0, 1, 3)];
        compact(&mut g);
        assert_eq!(g, vec![(0, 0, 3), (0, 4, 6), (1, 0, 7)]);
    }

    #[test]
    fn careful_rops() {
        let careful: Vec<u8> = (0..16).filter(|&r| careful_rop(Rop(r))).collect();
        // AND_REVERSE, XOR, NOR, EQUIV, INVERT, OR_REVERSE, NAND (X11 mi).
        assert_eq!(careful, vec![0x2, 0x6, 0x8, 0x9, 0xa, 0xb, 0xe]);
    }

    // Expected images below were produced by spice-common's own
    // `canvas_draw_stroke` path handling + `lines.c`, compiled against a
    // span-recording `lineGC`.

    use crate::canvas::SurfaceFormat;

    const B: PathFlags = PathFlags::BEGIN;
    const E: PathFlags = PathFlags::END;
    const C: PathFlags = PathFlags::CLOSE;
    const Z: PathFlags = PathFlags::BEZIER;
    const NONE: PathFlags = PathFlags(0);

    /// A segment with points in whole pixels.
    fn seg(flags: PathFlags, pts: &[(i32, i32)]) -> PathSegment {
        PathSegment {
            flags,
            points: pts
                .iter()
                .map(|&(x, y)| Point::new(x * 16, y * 16))
                .collect(),
        }
    }

    fn params<'a>(path: &'a [PathSegment], flags: LineFlags, style: &'a [i32]) -> Stroke<'a> {
        Stroke {
            path,
            line_flags: flags,
            style,
            brush: Brush::Solid(0x00ff_ffff),
            fore_mode: Ropd::OP_PUT,
            back_mode: Ropd::default(),
        }
    }

    fn surf(w: u32, h: u32) -> Surface {
        Surface::new(0, w, h, SurfaceFormat::FMT_32_XRGB).unwrap()
    }

    /// `#` for non-zero pixels.
    fn art(s: &Surface) -> String {
        (0..s.height())
            .map(|y| {
                (0..s.width())
                    .map(|x| {
                        if s.pixel(x, y).unwrap() != 0 {
                            '#'
                        } else {
                            '.'
                        }
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn draw(w: u32, h: u32, st: &Stroke<'_>) -> (Surface, Option<Rect>) {
        let mut s = surf(w, h);
        let d = s
            .stroke(&Rect::new(0, 0, w as i32, h as i32), &Clip::None, st)
            .unwrap();
        (s, d)
    }

    fn solid(w: u32, h: u32, path: &[PathSegment]) -> String {
        art(&draw(w, h, &params(path, LineFlags::default(), &[])).0)
    }

    #[test]
    fn horizontal_and_vertical_are_endpoint_exclusive() {
        let (s, d) = draw(
            8,
            3,
            &params(&[seg(B, &[(1, 1), (6, 1)])], LineFlags::default(), &[]),
        );
        assert_eq!(art(&s), "........\n.#####..\n........");
        assert_eq!(s.pixel(1, 1), Some(0x00ff_ffff));
        assert_eq!(d, Some(Rect::new(1, 1, 6, 2)));
        // Reversed direction covers the other end.
        assert_eq!(
            solid(8, 3, &[seg(B, &[(6, 1), (1, 1)])]),
            "........\n..#####.\n........"
        );
        assert_eq!(
            solid(4, 6, &[seg(B, &[(2, 0), (2, 4)])]),
            "..#.\n..#.\n..#.\n..#.\n....\n...."
        );
    }

    #[test]
    fn diagonal_bresenham() {
        assert_eq!(
            solid(8, 5, &[seg(B, &[(0, 0), (5, 3)])]),
            "#.......\n.##.....\n...##...\n........\n........"
        );
        // The octant bias makes the reverse line pick other pixels.
        assert_eq!(
            solid(8, 5, &[seg(B, &[(5, 3), (0, 0)])]),
            "........\n.##.....\n...##...\n.....#..\n........"
        );
        assert_eq!(
            solid(8, 7, &[seg(B, &[(1, 0), (4, 6)])]),
            ".#......\n..#.....\n..#.....\n...#....\n...#....\n....#...\n........"
        );
    }

    #[test]
    fn clipped_to_surface_with_exact_pixels() {
        // Both endpoints far outside: the visible part matches the
        // unclipped line.
        assert_eq!(
            solid(6, 6, &[seg(B, &[(-10, -4), (10, 6)])]),
            "......\n#.....\n.##...\n...##.\n.....#\n......"
        );
    }

    #[test]
    fn fixed_point_rounding() {
        // 1.5 rounds down, 1.5625 up (spice-common `fix_to_int`).
        let path = [PathSegment {
            flags: B,
            points: vec![Point::new(16 + 8, 16 + 9), Point::new(5 * 16 + 9, 16 + 9)],
        }];
        assert_eq!(solid(7, 3, &path), ".......\n.......\n.#####.");
    }

    #[test]
    fn dashed_lines() {
        let dash = [32, 32];
        let path = [seg(B, &[(0, 1), (13, 1)])];
        let (s, _) = draw(14, 3, &params(&path, LineFlags::STYLED, &dash));
        assert_eq!(art(&s), "..............\n##..##..##..#.\n..............");
        // START_WITH_GAP rotates the pattern and starts in the gap.
        let dash = [32, 48];
        let (s, _) = draw(
            14,
            3,
            &params(&path, LineFlags::STYLED | LineFlags::START_WITH_GAP, &dash),
        );
        assert_eq!(art(&s), "..............\n..###..###..#.\n..............");
        // Diagonal dashes are one-pixel-wide polygons.
        let path = [seg(B, &[(0, 0), (11, 7)])];
        let (s, _) = draw(12, 8, &params(&path, LineFlags::STYLED, &[48, 32]));
        assert_eq!(
            art(&s),
            "#...........\n.##.........\n............\n.....#......\n\
             ......#.....\n............\n.........##.\n............"
        );
        // STYLED without a pattern draws solid.
        let path = [seg(B, &[(0, 0), (4, 0)])];
        let (s, _) = draw(5, 1, &params(&path, LineFlags::STYLED, &[]));
        assert_eq!(art(&s), "####.");
    }

    #[test]
    fn closed_rectangle_touches_each_pixel_once() {
        let path = [seg(B | E | C, &[(1, 1), (7, 1), (7, 5), (1, 5)])];
        let mut st = params(&path, LineFlags::default(), &[]);
        st.fore_mode = Ropd::OP_XOR;
        let (s, d) = draw(9, 7, &st);
        assert_eq!(
            art(&s),
            ".........\n.#######.\n.#.....#.\n.#.....#.\n.#.....#.\n.#######.\n........."
        );
        assert_eq!(d, Some(Rect::new(1, 1, 8, 6)));
        // XOR twice restores the surface: every pixel was hit exactly once.
        let mut s2 = s.clone();
        s2.stroke(&Rect::new(0, 0, 9, 7), &Clip::None, &st).unwrap();
        assert!(s2.pixmap().data.iter().all(|&b| b == 0));
    }

    #[test]
    fn dashed_closed_path_with_xor_uses_span_group() {
        let path = [seg(B | E | C, &[(1, 1), (8, 1), (8, 5), (1, 5)])];
        let mut st = params(&path, LineFlags::STYLED, &[48, 16]);
        st.fore_mode = Ropd::OP_XOR;
        let (s, _) = draw(10, 7, &st);
        assert_eq!(
            art(&s),
            "..........\n.###.###..\n.#......#.\n........#.\n.#......#.\n.##.###...\n.........."
        );
    }

    #[test]
    fn bezier_is_flattened() {
        let path = [seg(B, &[(1, 8)]), seg(Z, &[(1, 1), (14, 1), (14, 8)])];
        assert_eq!(
            solid(16, 10, &path),
            "................\n................\n................\n.....#####......\n\
             ...##.....###...\n..#..........#..\n.#...........#..\n.#............#.\n\
             .#..............\n................"
        );
    }

    #[test]
    fn subpaths_and_clip() {
        let path = [
            seg(B, &[(0, 0), (4, 0)]),
            seg(E, &[]),
            seg(NONE, &[(0, 9)]), // no start point: ignored with the next BEGIN
            seg(B, &[(0, 2), (4, 2)]),
        ];
        assert_eq!(solid(5, 3, &path), "####.\n.....\n####.");
        let clip = [Rect::new(1, 0, 3, 1), Rect::new(2, 2, 9, 3)];
        let mut s = surf(5, 3);
        let d = s
            .stroke(
                &Rect::new(0, 0, 5, 3),
                &Clip::Rects(&clip),
                &params(&path, LineFlags::default(), &[]),
            )
            .unwrap();
        assert_eq!(art(&s), ".##..\n.....\n..##.");
        assert_eq!(d, Some(Rect::new(1, 0, 4, 3)));
        // The bounding box clips too.
        let mut s = surf(5, 3);
        let st = params(&path, LineFlags::default(), &[]);
        assert_eq!(
            s.stroke(&Rect::new(0, 1, 5, 2), &Clip::None, &st).unwrap(),
            None
        );
    }

    #[test]
    fn brushes_and_rops() {
        let path = [seg(B, &[(0, 0), (3, 0)])];
        let mut st = params(&path, LineFlags::default(), &[]);
        st.brush = Brush::None;
        st.fore_mode = Ropd::OP_INVERS;
        let (s, _) = draw(4, 1, &st);
        assert_eq!(s.pixel(0, 0), Some(0xffff_ffff));
        assert_eq!(s.pixel(3, 0), Some(0));
        let tile = crate::Pixmap::new(2, 1).unwrap();
        let mut tile = tile;
        tile.data.copy_from_slice(&[1, 0, 0, 0, 2, 0, 0, 0]);
        st.brush = Brush::Pattern {
            pixmap: &tile,
            pos: Point::new(1, 0),
        };
        st.fore_mode = Ropd::OP_PUT;
        let (s, _) = draw(4, 1, &st);
        assert_eq!(
            (0..4).map(|x| s.pixel(x, 0).unwrap()).collect::<Vec<_>>(),
            vec![2, 1, 2, 0]
        );
        // NOOP draws nothing.
        st.fore_mode = Ropd::default() | Ropd::OP_OR | Ropd::INVERS_BRUSH | Ropd::INVERS_RES;
        st.brush = Brush::Solid(0);
        let mut s = surf(4, 1);
        let r = s.stroke(&Rect::new(0, 0, 4, 1), &Clip::None, &st).unwrap();
        // OR with inverted brush and result: !(!0 | d) = 0 & !d = 0 → CLEAR.
        assert_eq!(r, Some(Rect::new(0, 0, 3, 1)));
    }

    #[test]
    fn malformed_paths_are_rejected_before_drawing() {
        let st = |p: &[PathSegment]| {
            let mut s = surf(4, 4);
            let r = s.stroke(
                &Rect::new(0, 0, 4, 4),
                &Clip::None,
                &params(p, LineFlags::default(), &[]),
            );
            (r, s.pixmap().data.iter().all(|&b| b == 0))
        };
        // Bézier without a start point.
        let (r, clean) = st(&[seg(Z, &[(0, 0), (1, 1), (2, 2)])]);
        assert!(r.is_err() && clean);
        // Not a multiple of 3, after a drawable sub-path.
        let (r, clean) = st(&[seg(B | E, &[(0, 0), (3, 3)]), seg(B | Z, &[(0, 0), (1, 1)])]);
        assert!(r.is_err() && clean);
        // BEGIN without a point.
        let (r, _) = st(&[seg(B, &[])]);
        assert!(r.is_err());
        // All-zero dash pattern (mi would loop forever).
        let mut s = surf(4, 4);
        let p = [seg(B, &[(0, 0), (3, 3)])];
        assert!(
            s.stroke(
                &Rect::new(0, 0, 4, 4),
                &Clip::None,
                &params(&p, LineFlags::STYLED, &[0, 4, 256 * 16])
            )
            .is_err()
        );
        let many = vec![0; MAX_DASHES + 1];
        assert!(
            s.stroke(
                &Rect::new(0, 0, 4, 4),
                &Clip::None,
                &params(&p, LineFlags::STYLED, &many)
            )
            .is_err()
        );
        // Empty paths and single points draw nothing.
        assert_eq!(st(&[]).0.unwrap(), None);
        assert_eq!(st(&[seg(B | E | C, &[(1, 1)])]).0.unwrap(), None);
    }

    #[test]
    fn hostile_inputs_are_bounded() {
        let mut s = surf(32, 32);
        let bbox = Rect::new(0, 0, 32, 32);
        let ext = [i32::MIN, i32::MAX, 0, -1, 1 << 30];
        // Extreme fixed-point coordinates, solid and dashed, all rops.
        let mut pts = Vec::new();
        for &x in &ext {
            for &y in &ext {
                pts.push(Point::new(x, y));
            }
        }
        let path = [PathSegment {
            flags: B | E | C,
            points: pts.clone(),
        }];
        for style in [&[][..], &[16, 16][..], &[i32::MAX, i32::MIN][..]] {
            for rop in [Ropd::OP_PUT, Ropd::OP_XOR] {
                let mut st = params(&path, LineFlags::STYLED, style);
                st.fore_mode = rop;
                let r = s.stroke(&bbox, &Clip::None, &st);
                if let Ok(Some(d)) = r {
                    assert!(d.left >= 0 && d.top >= 0 && d.right <= 32 && d.bottom <= 32);
                }
            }
        }
        // Extreme Bézier control points and degenerate (closed) curves, which
        // never become "flat" in spice-common.
        let path = [PathSegment {
            flags: B | Z,
            points: vec![
                Point::new(0, 0),
                Point::new(i32::MAX, i32::MIN),
                Point::new(i32::MIN, i32::MAX),
                Point::new(0, 0),
                Point::new(160, 160),
                Point::new(160, 160),
                Point::new(160, 160),
            ],
        }];
        let _ = s.stroke(
            &bbox,
            &Clip::None,
            &params(&path, LineFlags::default(), &[]),
        );
        // A million-point path is refused.
        let path = [PathSegment {
            flags: B,
            points: vec![Point::new(16, 16); MAX_STROKE_POINTS + 1],
        }];
        assert!(
            s.stroke(
                &bbox,
                &Clip::None,
                &params(&path, LineFlags::default(), &[])
            )
            .is_err()
        );
        // Many long lines through the surface exhaust the work budget.
        let mut pts = Vec::new();
        for i in 0..20_000 {
            pts.push(if i % 2 == 0 {
                Point::new(0, 0)
            } else {
                Point::new(31 * 16, 31 * 16)
            });
        }
        let path = [PathSegment {
            flags: B,
            points: pts,
        }];
        let mut big = Surface::new(0, 4000, 4000, SurfaceFormat::FMT_32_XRGB).unwrap();
        let bigbox = Rect::new(0, 0, 4000, 4000);
        let mut pts = Vec::new();
        for i in 0..20_000 {
            pts.push(if i % 2 == 0 {
                Point::new(0, 0)
            } else {
                Point::new(3999 * 16, 3999 * 16)
            });
        }
        let long = [PathSegment {
            flags: B,
            points: pts,
        }];
        assert!(
            big.stroke(
                &bigbox,
                &Clip::None,
                &params(&long, LineFlags::default(), &[])
            )
            .is_err()
        );
        // Dashed lines of 2^28 pixels with 1-pixel dashes: the invisible
        // dashes are skipped, the visible ones drawn.
        let far = [PathSegment {
            flags: B,
            points: vec![Point::new(i32::MIN, -1600), Point::new(i32::MAX, -1600)],
        }];
        let st = params(&far, LineFlags::STYLED, &[16]);
        assert_eq!(s.stroke(&bbox, &Clip::None, &st).unwrap(), None);
        let mut s2 = surf(8, 3);
        let across = [PathSegment {
            flags: B,
            points: vec![Point::new(i32::MIN, 16), Point::new(i32::MAX, 16)],
        }];
        // (A one-entry pattern is all "on" in spice-common: `mi` does not
        // double odd dash lists like the X server's dix layer does.)
        let st = params(&across, LineFlags::STYLED, &[16, 16]);
        let d = s2.stroke(&Rect::new(0, 0, 8, 3), &Clip::None, &st).unwrap();
        assert_eq!(d.map(|d| (d.top, d.bottom)), Some((1, 2)));
        let row: String = (0..8)
            .map(|x| {
                if s2.pixel(x, 1).unwrap() != 0 {
                    '#'
                } else {
                    '.'
                }
            })
            .collect();
        assert!(row == "#.#.#.#." || row == ".#.#.#.#", "{row}");
        let _ = s.stroke(
            &bbox,
            &Clip::None,
            &params(&path, LineFlags::STYLED, &[16, 32]),
        );
    }

    #[test]
    fn random_paths() {
        // Deterministic xorshift; checks no panic, damage inside the
        // surface, and no pixel changed outside the damage.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..400 {
            let (w, h) = (1 + rnd() % 24, 1 + rnd() % 24);
            let mut s = Surface::new(0, w as u32, h as u32, SurfaceFormat::FMT_32_XRGB).unwrap();
            let mut path = Vec::new();
            for _ in 0..rnd() % 5 {
                let mut points = Vec::new();
                for _ in 0..rnd() % 7 {
                    let c = |v: u64| match v % 16 {
                        0 => i32::MAX,
                        1 => i32::MIN,
                        _ => (v % 600) as i32 - 120,
                    };
                    points.push(Point::new(c(rnd()), c(rnd())));
                }
                path.push(PathSegment {
                    flags: PathFlags(rnd() as u8 & 0x1b),
                    points,
                });
            }
            let style: Vec<i32> = (0..rnd() % 4).map(|_| (rnd() % 100) as i32).collect();
            let st = Stroke {
                path: &path,
                line_flags: LineFlags(rnd() as u8 & 0x0c),
                style: &style,
                brush: Brush::Solid(rnd() as u32 | 1),
                fore_mode: Ropd(1 << (3 + rnd() % 8)),
                back_mode: Ropd(0),
            };
            let bbox = Rect::new(
                (rnd() % 10) as i32 - 3,
                (rnd() % 10) as i32 - 3,
                (rnd() % 30) as i32,
                (rnd() % 30) as i32,
            );
            let before = s.pixmap().clone();
            if let Ok(Some(d)) = s.stroke(&bbox, &Clip::None, &st) {
                assert!(d.left >= 0 && d.top >= 0);
                assert!(d.right <= w as i32 && d.bottom <= h as i32);
                assert!(d.intersect(&bbox).is_some());
                for y in 0..h as u32 {
                    for x in 0..w as u32 {
                        let inside =
                            d.intersect(&Rect::new(x as i32, y as i32, x as i32 + 1, y as i32 + 1));
                        if inside.is_none() {
                            assert_eq!(
                                s.pixel(x, y),
                                before
                                    .row(y)
                                    .get(x as usize * 4..x as usize * 4 + 4)
                                    .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                            );
                        }
                    }
                }
            }
        }
    }
}
