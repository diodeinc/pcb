//! Rings from a 2D boolean, cleaned and turned into loops of lines and
//! arcs that OCCT reads as manifold shells.

use std::collections::HashSet;
use std::f64::consts::PI;

use pcb_ir::geom::{ContourBuf, ContourSet, PathOp};
use rayon::prelude::*;

use crate::geom::{BoxGrid, KICAD_MAX_ERROR, Vec2, circle_center, signed_area};
use crate::outline::{Edge, Loop, intersect, orient};

/// Points this close to a circle are refitted onto it. Polygonized arcs
/// have their vertices on the circle to well under a micrometre, so this
/// only has to cover the boolean's coordinate rounding.
const REFIT_TOLERANCE: f64 = 0.001;

/// How far a boolean's vertices stray from a circle its sources were
/// drawn on: pcb-ir flattens an arc to chords within a quarter of the
/// accuracy budget, a vertex where two such chords cross lies between
/// them and the circle, and the boolean's rounding comes on top.
const KNOWN_TOLERANCE: f64 = FLATTEN_SAG + REFIT_TOLERANCE;

/// How far a chord of an arc flattened by pcb-ir sags from its circle: a
/// quarter of the accuracy budget.
const FLATTEN_SAG: f64 = KICAD_MAX_ERROR / 4.0;

/// Circles this near touching were drawn to touch: board coordinates
/// are whole nanometres, and a centre or radius worked out from them is
/// good to a few.
const TOUCH_TOLERANCE: f64 = 1e-5;

/// A vertex this near the line through its neighbours is dropped: the
/// boolean's own resolution.
const SIMPLIFY_TOLERANCE: f64 = 0.0005;

/// Vertices closer than this are one vertex, and a ring passing through
/// the same vertex twice is split there. This is above OCCT's read
/// precision, so every edge that survives is one OCCT keeps too.
const VERTEX_TOLERANCE: f64 = 2e-4;

/// The rings of contours as point lists, with vertices closer than
/// `VERTEX_TOLERANCE` merged.
fn raw_rings(contours: &[ContourBuf]) -> Vec<Vec<Vec2>> {
    let mut rings = Vec::new();
    for contour in contours {
        let mut points: Vec<Vec2> = Vec::with_capacity(contour.cmds.len());
        for c in &contour.cmds {
            if !matches!(
                c.op,
                pcb_ir::geom::PathOp::MoveTo | pcb_ir::geom::PathOp::LineTo
            ) {
                continue;
            }
            let p = Vec2::new(c.p0.x, c.p0.y);
            if points
                .last()
                .is_none_or(|q| q.distance(p) > VERTEX_TOLERANCE)
            {
                points.push(p);
            }
        }
        while points.len() > 1 && points[0].distance(points[points.len() - 1]) <= VERTEX_TOLERANCE {
            points.pop();
        }
        if points.len() >= 3 {
            rings.push(points);
        }
    }
    rings
}

/// The rings of a boolean's output as point lists.
pub(crate) fn polygons_of(region: &ContourSet) -> Vec<Vec<Vec2>> {
    raw_rings(&region.to_contours())
}

/// The rings of contours, each split where it passes through a vertex
/// twice, so every ring is a simple loop.
fn simple_rings(contours: &[ContourBuf]) -> Vec<Vec<Vec2>> {
    let mut rings = Vec::new();
    for points in raw_rings(contours) {
        split_pinches(points, &mut rings);
    }
    rings
}

/// A ring under a square micrometre: one the boolean left behind, whose
/// winding OCCT cannot even tell.
fn is_sliver(ring: &[Vec2]) -> bool {
    ring.len() < 3 || signed_area(ring).abs() <= 1e-6
}

/// The rings of a boolean's output, cleaned: pinched rings are split,
/// near-collinear vertices dropped, and slivers discarded.
pub(crate) fn rings_of(contours: &[ContourBuf]) -> Vec<Vec<Vec2>> {
    simple_rings(contours)
        .into_iter()
        .filter_map(cleaned)
        .collect()
}

/// A ring with near-collinear vertices dropped, or `None` for a sliver.
pub(crate) fn cleaned(mut ring: Vec<Vec2>) -> Option<Vec<Vec2>> {
    simplify_ring(&mut ring);
    (!is_sliver(&ring)).then_some(ring)
}

/// One `(outer, holes)` per island of a region, with arcs refitted.
pub(crate) fn loops_of(region: &ContourSet) -> Vec<(Loop, Vec<Loop>)> {
    let known = Circles::default();
    nested_of(region).iter().map(|i| fit(i, &known)).collect()
}

/// The circles a boolean's sources were drawn on. Where its output runs
/// along one, the chords are an arc of that circle however they are
/// spaced. Strokes that share a joint each flatten its circle from their
/// own end, so their union follows it in uneven steps, in and out of the
/// circle, that no refit by spacing takes for an arc.
pub(crate) struct Circles {
    circles: Vec<(Vec2, f64)>,
    grid: BoxGrid,
}

impl Default for Circles {
    fn default() -> Self {
        Self::of(&[])
    }
}

impl Circles {
    /// The circles of the arcs in `contours`.
    pub(crate) fn of<'a>(contours: impl IntoIterator<Item = &'a ContourBuf>) -> Self {
        let mut circles = Vec::new();
        // Strokes that share a joint share its circle, to the nanometre.
        let mut seen = HashSet::new();
        for contour in contours {
            for cmd in contour.cmds.iter().filter(|c| c.op == PathOp::ArcTo) {
                let c = Vec2::new(cmd.p1.x, cmd.p1.y);
                let r = c.distance(Vec2::new(cmd.p0.x, cmd.p0.y));
                if seen.insert([c.x, c.y, r].map(|v| (v * 1e6).round() as i64)) {
                    circles.push((c, r));
                }
            }
        }
        let boxes: Vec<(Vec2, Vec2)> = circles
            .iter()
            .map(|&(c, r)| {
                let reach = Vec2::splat(r + KNOWN_TOLERANCE);
                (c - reach, c + reach)
            })
            .collect();
        Self {
            grid: BoxGrid::new(&boxes),
            circles,
        }
    }

    /// The circle the chord from `a` to `b` runs along, and whether it
    /// runs counter-clockwise. Arcs drawn to continue one another have
    /// circles a few microns apart, all within tolerance of the chord:
    /// it is a chord of the one its ends lie nearest.
    fn along(&self, a: Vec2, b: Vec2) -> Option<(u32, bool)> {
        let mid = (a + b) * 0.5;
        let length = a.distance(b);
        let candidates = self.grid.at(mid).iter().copied().filter_map(|k| {
            let (c, r) = self.circles[k as usize];
            let off = |p: Vec2| (p.distance(c) - r).abs();
            if off(a).max(off(b)).max(off(mid)) > KNOWN_TOLERANCE {
                return None;
            }
            // Along the circle, not across it: a chord shorter than the
            // tolerance has both ends near any circle it meets.
            let angle = (a - c).perp_dot(b - c).atan2((a - c).dot(b - c));
            // A piece of a flattened arc's chord lies on that chord's
            // line, which leaves the circle no steeper than the
            // flattening's sagitta allows, give or take the vertices
            // the simplification dropped. A straight edge that passes
            // this near the circle cuts through it more steeply.
            let slope = |sag: f64| (1.0 - sag / r).clamp(-1.0, 1.0).acos();
            let sag = r - ((b - a).perp_dot(c - a) / length).abs();
            let steepest = slope(FLATTEN_SAG) + (SIMPLIFY_TOLERANCE / length).atan();
            (angle.abs() * r >= 0.5 * length && slope(sag) <= steepest)
                .then_some((off(a).max(off(b)), (k, angle > 0.0)))
        });
        candidates
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, on)| on)
    }

    /// `ring` with each chord's known circle, turned to start where it
    /// joins or leaves one, so no arc spans the ring's start, and with
    /// each such vertex moved onto the circle. A vertex cut by a boolean
    /// lies where the neighbouring edge crossed a chord of the flattened
    /// circle; the corner of the shape drawn is where that edge meets
    /// the circle.
    fn traced(&self, ring: &[Vec2]) -> Traced {
        let mut points = ring.to_vec();
        let n = points.len();
        if self.circles.is_empty() || n < 3 {
            return Traced {
                points,
                along: vec![None; n],
            };
        }
        let mut along: Vec<_> = (0..n)
            .map(|i| self.along(points[i], points[(i + 1) % n]))
            .collect();
        let circle = |on: (u32, bool)| self.circles[on.0 as usize];
        let near = |corner: Option<Vec2>, v: Vec2| {
            corner.filter(|p| p.distance(v) <= 2.0 * KNOWN_TOLERANCE)
        };
        // Two circles that graze each other have no crossing where
        // their chords crossed, and no vertex is on both. The larger keeps
        // the vertex and the other gives up its chord there, as a line.
        for i in 0..n {
            let before = (i + n - 1) % n;
            if let (Some(j), Some(k)) = (along[before], along[i])
                && j.0 != k.0
                && near(meet_circles(circle(j), circle(k), points[i]), points[i]).is_none()
            {
                let smaller = if circle(j).1 < circle(k).1 { before } else { i };
                along[smaller] = None;
            }
        }
        let Some(seam) = (0..n).find(|&i| along[i] != along[(i + n - 1) % n]) else {
            return Traced { points, along };
        };
        points.rotate_left(seam);
        along.rotate_left(seam);
        // Each vertex is judged where the boolean left it.
        let cut = points.clone();
        for i in 0..n {
            let (before, after) = (along[(i + n - 1) % n], along[i]);
            if before == after {
                continue;
            }
            let (prev, v, next) = (cut[(i + n - 1) % n], cut[i], cut[(i + 1) % n]);
            let corner = match (before, after) {
                (Some(j), Some(k)) if j.0 != k.0 => near(meet_circles(circle(j), circle(k), v), v),
                (Some(k), None) => near(meet_line(circle(k), v, next), v),
                (None, Some(k)) => near(meet_line(circle(k), v, prev), v),
                _ => None,
            };
            points[i] = corner.unwrap_or_else(|| {
                let (c, r) = circle(before.or(after).unwrap());
                c + (v - c).normalize_or_zero() * r
            });
        }
        Traced { points, along }
    }
}

/// A ring of a boolean and, for each chord from a vertex to the next,
/// the known circle it runs along and whether counter-clockwise. Where
/// a run of chords along one circle begins and ends, the vertex is on
/// that circle.
struct Traced {
    points: Vec<Vec2>,
    along: Vec<Option<(u32, bool)>>,
}

/// Where the line from `v` towards `to` meets `circle` nearest `v`, short
/// of the middle of that segment.
fn meet_line((c, r): (Vec2, f64), v: Vec2, to: Vec2) -> Option<Vec2> {
    let d = to - v;
    let w = v - c;
    let (qa, qb, qc) = (d.length_squared(), d.dot(w), w.length_squared() - r * r);
    let root = (qb * qb - qa * qc).sqrt();
    [(-qb - root) / qa, (-qb + root) / qa]
        .into_iter()
        .filter(|t| t.is_finite() && *t < 0.5)
        .min_by(|a, b| a.abs().total_cmp(&b.abs()))
        .map(|t| v + d * t)
}

/// Where two circles cross nearest `v`. Circles drawn to touch, as a
/// stroke's cap and the edge it rounds off, meet where they touch.
/// Circles that only graze each other cross twice within reach of one
/// vertex, or not at all: neither is the corner the vertex stands for.
fn meet_circles((c1, r1): (Vec2, f64), (c2, r2): (Vec2, f64), v: Vec2) -> Option<Vec2> {
    let d = c1.distance(c2);
    let along = (c2 - c1) / d;
    let x = (d * d + r1 * r1 - r2 * r2) / (2.0 * d);
    let h = (r1 * r1 - x * x).sqrt();
    if h.is_nan() || h <= 2.0 * KNOWN_TOLERANCE {
        let touch = c1 + along * r1.copysign(x);
        return ((touch.distance(c2) - r2).abs() <= TOUCH_TOLERANCE).then_some(touch);
    }
    let base = c1 + along * x;
    [base + along.perp() * h, base - along.perp() * h]
        .into_iter()
        .min_by(|a, b| a.distance(v).total_cmp(&b.distance(v)))
}

/// An island of a region as point lists: its outer ring and its holes.
pub(crate) struct Nested {
    pub(crate) outer: Vec<Vec2>,
    pub(crate) holes: Vec<Vec<Vec2>>,
}

/// The islands of a region: every outer and hole a simple loop, so the
/// extruded shell is manifold.
pub(crate) fn nested_of(region: &ContourSet) -> Vec<Nested> {
    nest(rings_of(&region.to_contours()))
}

/// Cleaned rings sorted into islands. Nesting depth decides outer versus
/// hole; a hole belongs to the smallest ring containing it.
pub(crate) fn nest(rings: Vec<Vec<Vec2>>) -> Vec<Nested> {
    let n = rings.len();
    let areas: Vec<f64> = rings.iter().map(|r| signed_area(r).abs()).collect();
    let indexed: Vec<IndexedRing> = rings.iter().map(|r| IndexedRing::new(r)).collect();
    let boxes: Vec<(Vec2, Vec2)> = indexed.iter().map(|r| (r.lo, r.hi)).collect();
    let grid = BoxGrid::new(&boxes);
    let mut parent = vec![usize::MAX; n];
    let mut depth = vec![0usize; n];
    for i in 0..n {
        let probe = rings[i][0];
        let mut best = f64::INFINITY;
        for &j in grid.at(probe) {
            let j = j as usize;
            if i != j && areas[j] > areas[i] && indexed[j].contains(&rings[j], probe) {
                depth[i] += 1;
                if areas[j] < best {
                    best = areas[j];
                    parent[i] = j;
                }
            }
        }
    }
    let mut islands: Vec<Nested> = Vec::new();
    let mut island_of = vec![usize::MAX; n];
    let mut holes: Vec<(usize, Vec<Vec2>)> = Vec::new();
    for (i, ring) in rings.into_iter().enumerate() {
        if depth[i].is_multiple_of(2) {
            island_of[i] = islands.len();
            islands.push(Nested {
                outer: ring,
                holes: Vec::new(),
            });
        } else {
            holes.push((parent[i], ring));
        }
    }
    for (parent, ring) in holes {
        let owner = island_of[parent];
        if owner != usize::MAX {
            islands[owner].holes.push(ring);
        }
    }
    islands
}

/// The islands of a region with the boolean's vertices kept as they are,
/// for callers that snap them back onto curves they know.
pub(crate) fn raw_islands(region: &ContourSet) -> Vec<Nested> {
    let mut rings = simple_rings(&region.to_contours());
    rings.retain(|r| !is_sliver(r));
    nest(rings)
}

/// The loops of one island with arcs refitted, the outer counter-clockwise
/// and the holes clockwise. Rings are refitted in parallel.
pub(crate) fn fit(island: &Nested, known: &Circles) -> (Loop, Vec<Loop>) {
    let rings: Vec<Traced> = std::iter::once(&island.outer)
        .chain(&island.holes)
        .map(|r| known.traced(r))
        .collect();
    let pieces: Vec<Vec<Piece>> = rings
        .par_iter()
        .map(|r| refit_pieces(&r.points, &r.along, known))
        .collect();
    let refs: Vec<&[Piece]> = pieces.iter().map(Vec::as_slice).collect();
    let demote = crossing_arcs(&refs);
    let mut loops =
        rings
            .iter()
            .zip(pieces)
            .zip(&demote)
            .enumerate()
            .map(|(i, ((ring, pieces), d))| {
                Loop::new(orient(expand_pieces(&ring.points, pieces, d), i == 0))
            });
    let outer = loops.next().unwrap();
    (outer, loops.collect())
}

/// A face's loops with each arc between two lines replaced by the
/// lines' corner wherever that moves the outline no further than KiCad's
/// maximum error and keeps it clear of the rest of the face. Two strokes
/// meeting at a shallow angle round their joint with such an arc, an
/// edge and a circle the corner saves while looking the same.
pub(crate) fn miter_joints(outer: &Loop, holes: &[Loop]) -> (Loop, Vec<Loop>) {
    let loops: Vec<&[Edge]> = std::iter::once(outer)
        .chain(holes)
        .map(|l| l.edges.as_slice())
        .collect();
    // Each corner proposed, with the triangle of arc start, corner and
    // arc end it sweeps: the arc lies inside it.
    let proposed: Vec<(usize, usize, [Vec2; 3])> = loops
        .iter()
        .enumerate()
        .flat_map(|(l, e)| {
            (0..e.len()).filter_map(move |i| {
                let x = joint_corner(e, i)?;
                Some((l, i, [e[i].start(), x, e[i].end()]))
            })
        })
        .collect();
    if proposed.is_empty() {
        return (outer.clone(), holes.to_vec());
    }
    // Every edge of the face as chords, kept apart by edge.
    let mut chords: Vec<(usize, usize, Vec2, Vec2)> = Vec::new();
    for (l, e) in loops.iter().enumerate() {
        for (i, edge) in e.iter().enumerate() {
            let pts = edge_points(edge);
            chords.extend(pts.windows(2).map(|w| (l, i, w[0], w[1])));
        }
    }
    let boxes: Vec<(Vec2, Vec2)> = chords
        .iter()
        .map(|&(_, _, p, q)| (p.min(q), p.max(q)))
        .collect();
    let grid = BoxGrid::new(&boxes);
    let reach = |t: &[Vec2; 3]| {
        let pad = Vec2::splat(VERTEX_TOLERANCE);
        (
            t[0].min(t[1]).min(t[2]) - pad,
            t[0].max(t[1]).max(t[2]) + pad,
        )
    };
    let corner_grid = BoxGrid::new(
        &proposed
            .iter()
            .map(|(_, _, t)| reach(t))
            .collect::<Vec<_>>(),
    );
    let clear: Vec<bool> = proposed
        .iter()
        .enumerate()
        .map(|(k, &(l, i, t))| {
            let n = loops[l].len();
            let own = |cl: usize, ci: usize| {
                cl == l && (ci == i || ci == (i + 1) % n || ci == (i + n - 1) % n)
            };
            let edges = grid.near(reach(&t)).all(|c| {
                let (cl, ci, p, q) = chords[c];
                own(cl, ci) || segment_triangle_distance(p, q, &t) > VERTEX_TOLERANCE
            });
            let corners = corner_grid.near(reach(&t)).all(|j| {
                let u = proposed[j].2;
                j == k
                    || (0..3).all(|s| {
                        segment_triangle_distance(u[s], u[(s + 1) % 3], &t) > VERTEX_TOLERANCE
                    })
            });
            edges && corners
        })
        .collect();
    let mut corners: Vec<Vec<Option<Vec2>>> = loops.iter().map(|e| vec![None; e.len()]).collect();
    for (&(l, i, t), ok) in proposed.iter().zip(clear) {
        if ok {
            corners[l][i] = Some(t[1]);
        }
    }
    let mut mitered = loops.iter().zip(&corners).map(|(e, corners)| {
        let n = e.len();
        let edges = (0..n)
            .filter(|&i| corners[i].is_none())
            .map(|i| match e[i] {
                Edge::Line { a, b } => Edge::Line {
                    a: corners[(i + n - 1) % n].unwrap_or(a),
                    b: corners[(i + 1) % n].unwrap_or(b),
                },
                arc => arc,
            })
            .collect();
        Loop::new(edges)
    });
    let outer = mitered.next().unwrap();
    (outer, mitered.collect())
}

/// The corner that replaces arc `i` of a loop: where the lines either
/// side of it meet, if that moves the outline no further than KiCad's
/// maximum error.
fn joint_corner(e: &[Edge], i: usize) -> Option<Vec2> {
    let n = e.len();
    let (prev, next) = (e[(i + n - 1) % n], e[(i + 1) % n]);
    let (Edge::Arc { a, b, c, ccw }, Edge::Line { a: p, .. }, Edge::Line { b: q, .. }) =
        (e[i], prev, next)
    else {
        return None;
    };
    if n < 3 || e[i].sweep().abs() >= PI / 2.0 {
        return None;
    }
    let (d0, d1) = (a - p, q - b);
    let den = d0.perp_dot(d1);
    if den.abs() < 1e-12 {
        return None;
    }
    let x = p + d0 * ((b - p).perp_dot(d1) / den);
    // The lines only grow to meet at the corner, and it lies within the
    // arc's span. Old and new outline then sweep that span in order, so
    // how far the new one strays from the arc's circle is how far the
    // outline moves.
    let turn = if ccw { 1.0 } else { -1.0 };
    let r = e[i].radius();
    let within = (x - a).dot(d0) >= 0.0
        && (b - x).dot(d1) >= 0.0
        && turn * (a - c).perp_dot(x - c) >= 0.0
        && turn * (x - c).perp_dot(b - c) >= 0.0;
    // How far the segment from `p` to `q` comes inside the circle.
    let inside = |p: Vec2, q: Vec2| r - c.distance(closest_on_segment(c, p, q));
    let moved = (x.distance(c) - r).max(inside(a, x)).max(inside(x, b));
    (within && moved <= KICAD_MAX_ERROR).then_some(x)
}

/// An edge as points along it: a line's ends, an arc's chords within a
/// tenth of a micrometre.
fn edge_points(edge: &Edge) -> Vec<Vec2> {
    match *edge {
        Edge::Line { a, b } => vec![a, b],
        Edge::Arc { .. } => {
            let r = edge.radius();
            let step = 2.0 * (1.0 - (1e-4 / r).min(1.0)).acos();
            let n = ((edge.sweep().abs() / step).ceil() as usize).clamp(1, 4096);
            (0..=n)
                .map(|k| edge.point_at(k as f64 / n as f64))
                .collect()
        }
    }
}

fn closest_on_segment(p: Vec2, a: Vec2, b: Vec2) -> Vec2 {
    let d = b - a;
    let t = ((p - a).dot(d) / d.length_squared().max(1e-24)).clamp(0.0, 1.0);
    a + d * t
}

/// The distance between the segment from `p` to `q` and triangle `t`,
/// zero where they meet.
fn segment_triangle_distance(p: Vec2, q: Vec2, t: &[Vec2; 3]) -> f64 {
    let side = |a: Vec2, b: Vec2, x: Vec2| (b - a).perp_dot(x - a);
    let inside = |x: Vec2| {
        let s = [
            side(t[0], t[1], x),
            side(t[1], t[2], x),
            side(t[2], t[0], x),
        ];
        s.iter().all(|v| *v >= 0.0) || s.iter().all(|v| *v <= 0.0)
    };
    if inside(p) || inside(q) {
        return 0.0;
    }
    (0..3)
        .map(|s| {
            let (a, b) = (t[s], t[(s + 1) % 3]);
            let crosses =
                side(a, b, p) * side(a, b, q) < 0.0 && side(p, q, a) * side(p, q, b) < 0.0;
            if crosses {
                return 0.0;
            }
            [
                p.distance(closest_on_segment(p, a, b)),
                q.distance(closest_on_segment(q, a, b)),
                a.distance(closest_on_segment(a, p, q)),
                b.distance(closest_on_segment(b, p, q)),
            ]
            .into_iter()
            .fold(f64::INFINITY, f64::min)
        })
        .fold(f64::INFINITY, f64::min)
}

/// Drop vertices that lie within `SIMPLIFY_TOLERANCE` of the line through
/// their neighbours, as KiCad's `SimplifyOutlines` does before it refits
/// arcs. The tolerance is the boolean's own resolution: a flattened arc
/// of any radius drawn here, down to the caps of a 0.05 mm pen, bends
/// more than that between chords and keeps them for the refit.
fn simplify_ring(ring: &mut Vec<Vec2>) {
    if ring.len() < 4 {
        return;
    }
    let n = ring.len();
    let mut kept: Vec<Vec2> = Vec::with_capacity(n);
    for i in 0..n {
        let prev = *kept.last().unwrap_or(&ring[n - 1]);
        // The last vertex closes onto the first one kept, not onto a
        // dropped one, or a corner between them is cut off.
        let next = if i + 1 == n {
            kept.first().copied().unwrap_or(ring[0])
        } else {
            ring[i + 1]
        };
        let p = ring[i];
        let d = next - prev;
        let len = d.length();
        let deviation = if len < 1e-9 {
            p.distance(prev)
        } else {
            d.perp_dot(p - prev).abs() / len
        };
        // Only a vertex lying between its neighbours is dropped; a spike
        // folding back on itself is kept.
        let between = (p - prev).dot(next - p) > 0.0;
        if deviation > SIMPLIFY_TOLERANCE || !between {
            kept.push(p);
        }
    }
    if kept.len() >= 3 {
        *ring = kept;
    }
}

/// A ring's edges bucketed by horizontal band, so a point test on a
/// plane with thousands of holes only visits the edges at its height.
pub(crate) struct IndexedRing {
    pub(crate) lo: Vec2,
    pub(crate) hi: Vec2,
    /// Edge indices per band; empty for short rings, which are scanned.
    bands: Vec<Vec<u32>>,
    inv_band: f64,
}

impl IndexedRing {
    const SCAN_BELOW: usize = 64;

    pub(crate) fn new(ring: &[Vec2]) -> Self {
        let mut lo = Vec2::splat(f64::INFINITY);
        let mut hi = Vec2::splat(f64::NEG_INFINITY);
        for p in ring {
            lo = lo.min(*p);
            hi = hi.max(*p);
        }
        let n = ring.len();
        let mut bands = Vec::new();
        let mut inv_band = 0.0;
        if n >= Self::SCAN_BELOW && hi.y > lo.y {
            let count = (n / 8).clamp(1, 4096);
            inv_band = count as f64 / (hi.y - lo.y);
            bands = vec![Vec::new(); count];
            for k in 0..n {
                let (a, b) = (ring[k], ring[(k + 1) % n]);
                let first = (((a.y.min(b.y) - lo.y) * inv_band) as usize).min(count - 1);
                let last = (((a.y.max(b.y) - lo.y) * inv_band) as usize).min(count - 1);
                for band in &mut bands[first..=last] {
                    band.push(k as u32);
                }
            }
        }
        Self {
            lo,
            hi,
            bands,
            inv_band,
        }
    }

    /// The ring's edges whose bounding box meets `(lo, hi)`.
    pub(crate) fn edges_meeting(&self, ring: &[Vec2], (lo, hi): (Vec2, Vec2)) -> Vec<(Vec2, Vec2)> {
        let mut out = Vec::new();
        if lo.x > self.hi.x || hi.x < self.lo.x || lo.y > self.hi.y || hi.y < self.lo.y {
            return out;
        }
        let n = ring.len();
        let mut take = |k: usize| {
            let (a, b) = (ring[k], ring[(k + 1) % n]);
            if a.min(b).x <= hi.x && lo.x <= a.max(b).x && a.min(b).y <= hi.y && lo.y <= a.max(b).y
            {
                out.push((a, b));
            }
        };
        if self.bands.is_empty() {
            (0..n).for_each(&mut take);
            return out;
        }
        let band = |y: f64| (((y - self.lo.y) * self.inv_band) as usize).min(self.bands.len() - 1);
        let (first, last) = (band(lo.y.max(self.lo.y)), band(hi.y.min(self.hi.y)));
        for (bi, edges) in self.bands.iter().enumerate().take(last + 1).skip(first) {
            for &k in edges {
                // An edge lies in every band it spans; take it once,
                // from its first band inside the window.
                let (a, b) = (ring[k as usize], ring[(k as usize + 1) % n]);
                let top = band(a.y.min(b.y));
                if top == bi || (top < first && bi == first) {
                    take(k as usize);
                }
            }
        }
        out
    }

    pub(crate) fn contains(&self, ring: &[Vec2], p: Vec2) -> bool {
        if p.x < self.lo.x || p.x > self.hi.x || p.y < self.lo.y || p.y > self.hi.y {
            return false;
        }
        if self.bands.is_empty() {
            return crate::geom::point_in_polygon(p, ring);
        }
        let band = (((p.y - self.lo.y) * self.inv_band) as usize).min(self.bands.len() - 1);
        let n = ring.len();
        let mut inside = false;
        for &k in &self.bands[band] {
            let a = ring[k as usize];
            let b = ring[(k as usize + 1) % n];
            if (a.y > p.y) != (b.y > p.y) && p.x < (b.x - a.x) * (p.y - a.y) / (b.y - a.y) + a.x {
                inside = !inside;
            }
        }
        inside
    }
}

/// Split a ring at every vertex it passes through twice.
fn split_pinches(points: Vec<Vec2>, out: &mut Vec<Vec<Vec2>>) {
    let n = points.len();
    if n < 6 {
        out.push(points);
        return;
    }
    // Sort vertices to find coincident pairs without a quadratic scan.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|a, b| points[*a].x.total_cmp(&points[*b].x));
    for w in 0..n {
        let i = order[w];
        for &j in &order[w + 1..] {
            if points[j].x - points[i].x > VERTEX_TOLERANCE {
                break;
            }
            if points[i].distance(points[j]) <= VERTEX_TOLERANCE {
                let (lo, hi) = (i.min(j), i.max(j));
                let inner: Vec<Vec2> = points[lo..hi].to_vec();
                let mut rest: Vec<Vec2> = points[..lo].to_vec();
                rest.extend_from_slice(&points[hi..]);
                split_pinches(inner, out);
                split_pinches(rest, out);
                return;
            }
        }
    }
    out.push(points);
}

/// Replace runs of chords that lie on one circle with an arc, the way
/// KiCad refits its polygonized copper before writing STEP.
///
/// Chords along a `known` circle are an arc of it. Elsewhere only arcs
/// that look like a polygonized arc are taken: a bounded radius,
/// evenly spaced chords turning the same way, and at least three of them.
/// A run is found with a circle through three neighbouring vertices, which
/// is a poor estimate, then refitted through its ends and middle and
/// checked tightly, so vertices that merely pass near a circle stay
/// chords. A polygon that lies entirely on one circle becomes a single
/// circle.
#[cfg(test)]
pub(crate) fn refit_arcs(points: &[Vec2]) -> Vec<Edge> {
    let pieces = refit_pieces(points, &vec![None; points.len()], &Circles::default());
    let demote = crossing_arcs(&[&pieces]);
    expand_pieces(points, pieces, &demote[0])
}

/// A piece of a refitted ring: an edge and the range of ring vertices it
/// stands for, so an arc can be given back its chords.
#[derive(Clone, Copy)]
struct Piece {
    edge: Edge,
    start: usize,
    end: usize,
}

fn refit_pieces(points: &[Vec2], along: &[Option<(u32, bool)>], known: &Circles) -> Vec<Piece> {
    const MAX_RADIUS: f64 = 25.0;
    const MIN_STEP: f64 = 0.5 * PI / 180.0;
    /// Largest distance from a chord to its arc, with room above KiCad's
    /// default chord error for boards flattened more coarsely.
    const MAX_SAGITTA: f64 = 4.0 * KICAD_MAX_ERROR;
    /// Slack for the first estimate of a run's circle.
    const COARSE_TOLERANCE: f64 = 0.004;
    let n = points.len();
    let chord = |i: usize| Piece {
        edge: Edge::Line {
            a: points[i],
            b: points[(i + 1) % n],
        },
        start: i,
        end: i + 1,
    };
    if n < 5 {
        return (0..n).map(chord).collect();
    }
    // Chord step angle about a candidate centre, or None if the chord is
    // not on the circle.
    let step = |c: Vec2, r: f64, k: usize, tolerance: f64| -> Option<f64> {
        let p = points[k % n];
        let q = points[(k + 1) % n];
        if (p.distance(c) - r).abs() > tolerance || (q.distance(c) - r).abs() > tolerance {
            return None;
        }
        let turn = (p - c).perp_dot(q - c);
        let angle = turn.atan2((p - c).dot(q - c));
        // A flattened arc's chords stay within its chord error of it; the
        // corners of any isosceles trapezoid share a circle too, and its
        // sides would pass as an arc bulging far past them.
        let sagitta = r * (1.0 - (0.5 * angle).cos());
        (angle.abs() >= MIN_STEP && sagitta <= MAX_SAGITTA).then_some(angle)
    };
    let uniform = |angles: &[f64]| {
        let first = angles[0];
        angles.iter().all(|a| {
            a.signum() == first.signum() && (a.abs() - first.abs()).abs() <= 0.2 * first.abs()
        })
    };
    // The last vertex of the uniform run on the circle starting at `i`,
    // and the run's turning direction.
    let run = |c: Vec2, r: f64, i: usize, tolerance: f64| -> (usize, bool) {
        let mut angles = Vec::new();
        let mut end = i;
        while end + 1 < n {
            let Some(angle) = step(c, r, end, tolerance) else {
                break;
            };
            angles.push(angle);
            // Within a half turn: the corners of a rectangle share a
            // circle too, and three of its sides would pass as an arc.
            if !uniform(&angles) || angles.iter().sum::<f64>().abs() > PI + 1e-9 {
                angles.pop();
                break;
            }
            end += 1;
        }
        (end, angles.first().is_some_and(|a| *a > 0.0))
    };

    // The arc of a known circle that starts at vertex `i`. Its ends were
    // moved onto the circle when the ring was traced.
    let known_arc = |i: usize| -> Option<Piece> {
        let on = along[i]?;
        let mut end = i + 1;
        while end < n && along[end] == Some(on) {
            end += 1;
        }
        let (c, r) = known.circles[on.0 as usize];
        let (a, b) = (points[i], points[end % n]);
        let edge = if end - i == n {
            let a = c + (a - c).normalize() * r;
            Edge::Arc {
                a,
                b: a,
                c,
                ccw: on.1,
            }
        } else {
            Edge::Arc { a, b, c, ccw: on.1 }
        };
        Some(Piece {
            edge,
            start: i,
            end,
        })
    };
    if let Some(circle) = known_arc(0).filter(|p| p.end == n) {
        return vec![circle];
    }

    // Whole polygon on one circle.
    if n >= 8
        && let Some(c) = circle_center(points[0], points[n / 3], points[2 * n / 3])
    {
        let r = points[0].distance(c);
        if r <= MAX_RADIUS {
            let angles: Option<Vec<f64>> = (0..n).map(|k| step(c, r, k, REFIT_TOLERANCE)).collect();
            if let Some(angles) = angles
                && uniform(&angles)
            {
                let p = points[0];
                return vec![Piece {
                    edge: Edge::Arc {
                        a: p,
                        b: p,
                        c,
                        ccw: angles[0] > 0.0,
                    },
                    start: 0,
                    end: n,
                }];
            }
        }
    }

    let mut pieces: Vec<Piece> = Vec::with_capacity(n);
    let mut i = 0;
    while i < n {
        if let Some(arc) = known_arc(i) {
            i = arc.end;
            pieces.push(arc);
            continue;
        }
        let mut best: Option<(usize, Edge)> = None;
        if i + 3 < n
            && let Some(coarse) = circle_center(points[i], points[i + 1], points[i + 3])
            && points[i].distance(coarse) <= MAX_RADIUS
        {
            let (end, _) = run(coarse, points[i].distance(coarse), i, COARSE_TOLERANCE);
            if end - i >= 3
                && let Some(c) = circle_center(points[i], points[(i + end) / 2], points[end])
            {
                let r = points[i].distance(c);
                let (end, ccw) = run(c, r, i, REFIT_TOLERANCE);
                if end - i >= 3 {
                    let (a, b) = (points[i], points[end]);
                    best = Some((
                        end,
                        Edge::Arc {
                            a,
                            b,
                            c: centered(a, b, c, r),
                            ccw,
                        },
                    ));
                }
            }
        }
        match best {
            Some((end, edge)) => {
                pieces.push(Piece {
                    edge,
                    start: i,
                    end,
                });
                i = end;
            }
            None => {
                pieces.push(chord(i));
                i += 1;
            }
        }
    }
    merge_arcs(pieces)
}

/// The edges of a refitted ring, with the demoted pieces as chords.
fn expand_pieces(points: &[Vec2], pieces: Vec<Piece>, demote: &[bool]) -> Vec<Edge> {
    let n = points.len();
    let mut edges = Vec::with_capacity(n);
    for (k, piece) in pieces.into_iter().enumerate() {
        if demote[k] {
            for j in piece.start..piece.end {
                edges.push(Edge::Line {
                    a: points[j],
                    b: points[(j + 1) % n],
                });
            }
        } else {
            edges.push(piece.edge);
        }
    }
    edges
}

/// Per ring, the arcs that cross another edge of the solid anywhere but
/// a shared vertex. The chords of a boolean's output never cross, but an
/// arc bulges out to the circle they were cut from, and where two
/// features pass within that sagitta of each other (two fits of one
/// circle, a corner a few micrometres from a hole, two holes nearly
/// touching) the arcs do cross; those go back to chords.
fn crossing_arcs(rings: &[&[Piece]]) -> Vec<Vec<bool>> {
    let mut demote: Vec<Vec<bool>> = rings.iter().map(|r| vec![false; r.len()]).collect();
    // Every piece of every ring as `(ring, index)`, on a grid of cells.
    let flat: Vec<(usize, usize)> = rings
        .iter()
        .enumerate()
        .flat_map(|(j, r)| (0..r.len()).map(move |k| (j, k)))
        .collect();
    let piece = |f: usize| -> &Piece { &rings[flat[f].0][flat[f].1] };
    if !flat
        .iter()
        .any(|&(j, k)| matches!(rings[j][k].edge, Edge::Arc { .. }))
    {
        return demote;
    }
    let boxes: Vec<(Vec2, Vec2)> = (0..flat.len()).map(|f| piece(f).edge.bbox()).collect();
    let grid = BoxGrid::new(&boxes);
    let mut seen = vec![usize::MAX; flat.len()];
    for f in 0..flat.len() {
        let Edge::Arc { .. } = piece(f).edge else {
            continue;
        };
        let (rf, kf) = flat[f];
        for g in grid.near(boxes[f]) {
            if g == f || seen[g] == f {
                continue;
            }
            seen[g] = f;
            let (a, b) = (&boxes[f], &boxes[g]);
            if a.0.x > b.1.x || b.0.x > a.1.x || a.0.y > b.1.y || b.0.y > a.1.y {
                continue;
            }
            let (rg, kg) = flat[g];
            // Neighbours in one ring share a vertex; the two pieces of
            // a ring of two share both.
            let n = rings[rf].len();
            let shared = [
                (rf == rg && (kf + 1) % n == kg).then(|| piece(f).edge.end()),
                (rf == rg && (kg + 1) % n == kf).then(|| piece(g).edge.end()),
            ];
            let mut crossing = false;
            intersect(&piece(f).edge, &piece(g).edge, &mut |p| {
                if shared
                    .iter()
                    .flatten()
                    .all(|s| p.distance(*s) > VERTEX_TOLERANCE)
                {
                    crossing = true;
                }
            });
            if crossing {
                demote[rf][kf] = true;
                demote[rg][kg] |= matches!(piece(g).edge, Edge::Arc { .. });
            }
        }
    }
    demote
}

/// Join neighbouring arcs of one circle into one arc. Two arcs fitted
/// separately to the same circle differ by a hair, and nearly identical
/// circles cross twice, so left as two edges they can intersect.
fn merge_arcs(pieces: Vec<Piece>) -> Vec<Piece> {
    let same = |p: &Edge, q: &Edge| match (p, q) {
        (
            Edge::Arc { b, c, ccw, .. },
            Edge::Arc {
                a: a2,
                c: c2,
                ccw: ccw2,
                ..
            },
        ) => {
            ccw == ccw2
                && b == a2
                && c.distance(*c2) <= 2.0 * REFIT_TOLERANCE
                && (p.radius() - q.radius()).abs() <= 2.0 * REFIT_TOLERANCE
        }
        _ => false,
    };
    let joined = |p: &Edge, q: &Edge| {
        let (Edge::Arc { a, c, ccw, .. }, Edge::Arc { b, .. }) = (p, q) else {
            unreachable!()
        };
        Edge::Arc {
            a: *a,
            b: *b,
            c: centered(*a, *b, *c, p.radius()),
            ccw: *ccw,
        }
    };
    let mut out: Vec<Piece> = Vec::with_capacity(pieces.len());
    for piece in pieces {
        match out.last_mut() {
            Some(last)
                if same(&last.edge, &piece.edge) && !joined(&last.edge, &piece.edge).is_full() =>
            {
                last.edge = joined(&last.edge, &piece.edge);
                last.end = piece.end;
            }
            _ => out.push(piece),
        }
    }
    out
}

/// The centre nearest `c` of a circle of radius `r` through both `a` and
/// `b`, so an arc's ends lie exactly on its circle.
pub(crate) fn centered(a: Vec2, b: Vec2, c: Vec2, r: f64) -> Vec2 {
    let mid = (a + b) * 0.5;
    let half = b.distance(a) * 0.5;
    let normal = (b - a).perp() / (2.0 * half);
    let h = (r * r - half * half).max(0.0).sqrt();
    if (c - mid).dot(normal) >= 0.0 {
        mid + normal * h
    } else {
        mid - normal * h
    }
}
