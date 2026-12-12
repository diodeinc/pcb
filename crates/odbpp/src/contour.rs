//! Polygon legality for surfaces, profiles and package outlines
//! (ODB++Design 8.1, "Surfaces" and "Self-Intersecting Polygons").

use std::borrow::Cow;
use std::f64::consts::{FRAC_PI_2, PI, TAU};

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct P {
    pub x: f64,
    pub y: f64,
}

impl P {
    fn sub(self, o: P) -> P {
        P {
            x: self.x - o.x,
            y: self.y - o.y,
        }
    }
    fn cross(self, o: P) -> f64 {
        self.x * o.y - self.y * o.x
    }
    fn len(self) -> f64 {
        self.x.hypot(self.y)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Edge {
    Line { to: P },
    Arc { to: P, center: P, cw: bool },
}

impl Edge {
    fn to(self) -> P {
        match self {
            Edge::Line { to } | Edge::Arc { to, .. } => to,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Polygon {
    /// Line of the `OB` record.
    pub line: usize,
    pub start: P,
    pub hole: bool,
    pub edges: Vec<Edge>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Problem {
    NotClosed,
    TooFewEdges(usize),
    ZeroLengthEdges(usize),
    InconsistentArc { start_radius: f64, end_radius: f64 },
    Degenerate,
    WrongOrientation,
    SelfIntersection(P),
}

/// Every legality problem of one polygon. `mm` is the size of one file unit
/// in millimeters (1 for `UNITS=MM`, 25.4 for `UNITS=INCH`).
pub(crate) fn check(polygon: &Polygon, mm: f64) -> Vec<Problem> {
    // Writers print a fixed number of decimals, so equal points print
    // identically; this only absorbs float parsing.
    let same = 1e-9;
    let mut problems = Vec::new();

    let end = polygon.edges.last().map_or(polygon.start, |e| e.to());
    let closed = end.sub(polygon.start).len() <= same;
    if !closed {
        problems.push(Problem::NotClosed);
    }

    let mut from = polygon.start;
    let mut zero = 0;
    let mut real_edges = 0;
    let mut has_arc = false;
    for edge in &polygon.edges {
        match *edge {
            Edge::Line { to } => {
                if to.sub(from).len() <= same {
                    zero += 1;
                } else {
                    real_edges += 1;
                }
            }
            Edge::Arc { to, center, .. } => {
                let (r0, r1) = (from.sub(center).len(), to.sub(center).len());
                if r0 <= same && r1 <= same {
                    zero += 1;
                } else {
                    has_arc = true;
                    real_edges += 1;
                    // 1 µm, or 0.1% of the radius for large arcs.
                    let tolerance = (0.001 / mm).max(r0.max(r1) * 1e-3);
                    if (r0 - r1).abs() > tolerance && !problems.iter().any(is_arc_problem) {
                        problems.push(Problem::InconsistentArc {
                            start_radius: r0,
                            end_radius: r1,
                        });
                    }
                }
            }
        }
        from = edge.to();
    }
    if zero > 0 {
        problems.push(Problem::ZeroLengthEdges(zero));
    }
    if !has_arc && real_edges < 3 {
        problems.push(Problem::TooFewEdges(real_edges));
        return problems;
    }
    let scale = bbox_size(polygon);
    // A self-intersecting polygon has no meaningful orientation.
    if let Some(at) = self_intersection(
        &flatten(polygon.start, &polygon.edges, 0.001 / mm),
        scale,
        closed,
    ) {
        problems.push(Problem::SelfIntersection(at));
        return problems;
    }
    if !closed {
        return problems;
    }
    let area = signed_area(polygon);
    if area.abs() <= (scale * 1e-9).powi(2) {
        problems.push(Problem::Degenerate);
    } else if (area < 0.0) == polygon.hole {
        // Islands run clockwise (negative area), holes counterclockwise.
        problems.push(Problem::WrongOrientation);
    }
    problems
}

/// An island's outline as edges, bucketed into horizontal bands so a point
/// tests only the edges at its height.
struct Ring {
    edges: Vec<(P, P)>,
    curved: bool,
    min: P,
    max: P,
    band: f64,
    bands: Vec<Vec<usize>>,
}

fn normalize_arcs(island: &Polygon, mm: f64) -> Cow<'_, Polygon> {
    // A rounded endpoint can lie off the start-radius circle. Use the same
    // endpoint-preserving chords for that edge in containment and contact
    // tests, retaining exact tangencies on every other arc.
    let mut corrected = None;
    let mut from = island.start;
    for (i, &edge) in island.edges.iter().enumerate() {
        if let Edge::Arc { center, to, .. } = edge
            && (from.sub(center).len() - to.sub(center).len()).abs() > 1e-10
        {
            let poly = corrected.get_or_insert_with(|| Polygon {
                edges: island.edges[..i].to_vec(),
                ..*island
            });
            let points = flatten(from, &[edge], 0.001 / mm);
            poly.edges
                .extend(points.into_iter().skip(1).map(|to| Edge::Line { to }));
        } else if let Some(poly) = &mut corrected {
            poly.edges.push(edge);
        }
        from = edge.to();
    }
    corrected.map_or(Cow::Borrowed(island), Cow::Owned)
}

fn ring(island: &Polygon, mm: f64) -> Ring {
    let points = flatten(island.start, &island.edges, 0.001 / mm);
    let n = points.len();
    let edges: Vec<(P, P)> = (0..n).map(|i| (points[i], points[(i + 1) % n])).collect();
    let (min, max) = bounds(island);
    let count = (n / 4).clamp(1, 2048);
    let band = ((max.y - min.y) / count as f64).max(1e-12);
    let mut bands = vec![Vec::new(); count];
    for (i, (a, b)) in edges.iter().enumerate() {
        let index = |y: f64| (((y - min.y) / band) as usize).min(count - 1);
        for list in &mut bands[index(a.y.min(b.y))..=index(a.y.max(b.y))] {
            list.push(i);
        }
    }
    Ring {
        edges,
        curved: island.edges.iter().any(|e| matches!(e, Edge::Arc { .. })),
        min,
        max,
        band,
        bands,
    }
}

/// Direct containers alternate island/hole in file order. In particular, a
/// second island inside the first is legal only inside an intervening hole.
pub(crate) fn check_nesting(polygons: &[Polygon], mm: f64) -> Result<(), (usize, Option<usize>)> {
    if polygons.len() < 2 {
        return Ok(());
    }
    let polygons: Vec<_> = polygons.iter().map(|p| normalize_arcs(p, mm)).collect();
    let areas: Vec<_> = polygons.iter().map(|p| signed_area(p).abs()).collect();
    // A zero-area polygon already failed its own check and has no defined interior.
    if areas.contains(&0.0) {
        return Ok(());
    }
    let rings: Vec<_> = polygons.iter().map(|p| ring(p, mm)).collect();
    let mut parents = vec![None::<usize>; rings.len()];
    let mut order: Vec<_> = (0..rings.len()).collect();
    order.sort_unstable_by(|&i, &j| rings[i].min.x.total_cmp(&rings[j].min.x));
    for (pos, &i) in order.iter().enumerate() {
        let a = &rings[i];
        for &j in &order[pos + 1..] {
            let b = &rings[j];
            if b.min.x > a.max.x {
                break;
            }
            if b.min.y > a.max.y || a.min.y > b.max.y {
                continue;
            }
            let (outer, inner) = if areas[i] >= areas[j] { (i, j) } else { (j, i) };
            let same_kind = polygons[i].hole == polygons[j].hole;
            let conflict = if same_kind && (a.curved || b.curved) {
                curved_contact(&polygons[i], &polygons[j])
            } else {
                boundaries_conflict(&rings[outer], &rings[inner], same_kind, mm)
            };
            if conflict {
                return if same_kind {
                    Err((i.max(j), Some(i.min(j))))
                } else {
                    Err((if polygons[i].hole { i } else { j }, None))
                };
            }
            if parents[inner].is_none_or(|p| areas[outer] < areas[p])
                && inside(&rings[outer], &rings[inner], mm)
            {
                parents[inner] = Some(outer);
            }
        }
    }
    for (i, parent) in parents.into_iter().enumerate() {
        match parent {
            Some(p) if p >= i || polygons[p].hole == polygons[i].hole => return Err((i, Some(p))),
            None if polygons[i].hole => return Err((i, None)),
            _ => {}
        }
    }
    Ok(())
}

// Chords can miss a tangent or invent a crossing. For curved siblings test
// the original arcs, restricting circle intersections to their swept angles.
fn curved_contact(a: &Polygon, b: &Polygon) -> bool {
    fn edges(p: &Polygon) -> impl Iterator<Item = (P, Edge)> + '_ {
        std::iter::once(p.start)
            .chain(p.edges.iter().map(|e| e.to()))
            .zip(p.edges.iter().copied())
    }
    edges(a).any(|(p, e)| {
        edges(b).any(|(q, f)| match (e, f) {
            (Edge::Arc { to, center, cw }, _) => arc_contact(p, to, center, cw, q, f),
            (_, Edge::Arc { to, center, cw }) => arc_contact(q, to, center, cw, p, e),
            (Edge::Line { to: s }, Edge::Line { to: t }) => {
                p.x.min(s.x) <= q.x.max(t.x)
                    && q.x.min(t.x) <= p.x.max(s.x)
                    && p.y.min(s.y) <= q.y.max(t.y)
                    && q.y.min(t.y) <= p.y.max(s.y)
                    && intersection(p, s, q, t, 1e-10, true).is_some()
            }
        })
    })
}

fn arc_contact(start: P, end: P, c: P, cw: bool, p: P, edge: Edge) -> bool {
    const EPS: f64 = 1e-10;
    let on_arc = |a: P, b: P, center: P, clockwise, point: P| {
        point.sub(a).len() <= EPS
            || sweep(a, point, center, clockwise).abs()
                <= sweep(a, b, center, clockwise).abs() + EPS
    };
    let contains = |point| on_arc(start, end, c, cw, point);
    let r = start.sub(c).len();
    match edge {
        Edge::Line { to } => {
            let d = to.sub(p);
            let len = d.len();
            if len == 0.0 {
                return false;
            }
            let v = c.sub(p);
            let distance = d.cross(v).abs() / len;
            if distance > r + EPS {
                return false;
            }
            let mid = (v.x * d.x + v.y * d.y) / len;
            let half = (r * r - distance * distance).max(0.).sqrt();
            [mid - half, mid + half].into_iter().any(|t| {
                t >= -EPS
                    && t <= len + EPS
                    && contains(P {
                        x: p.x + d.x * t / len,
                        y: p.y + d.y * t / len,
                    })
            })
        }
        Edge::Arc { to, center, cw } => {
            let d = center.sub(c);
            let len = d.len();
            let s = p.sub(center).len();
            if len > r + s + EPS || len < (r - s).abs() - EPS {
                return false;
            }
            let other = |point| on_arc(p, to, center, cw, point);
            if len <= EPS {
                return contains(p) || other(start);
            }
            let mid = (len * len + (r - s) * (r + s)) / (2. * len);
            let half = (r * r - mid * mid).max(0.).sqrt();
            [-half, half].into_iter().any(|h| {
                let point = P {
                    x: c.x + (mid * d.x - h * d.y) / len,
                    y: c.y + (mid * d.y + h * d.x) / len,
                };
                contains(point) && other(point)
            })
        }
    }
}

// Even with all vertices inside, an edge can cross a concave outline.
fn boundaries_conflict(a: &Ring, b: &Ring, same_kind: bool, mm: f64) -> bool {
    let tolerance = if same_kind { 1e-10 } else { 0.002 / mm };
    let band = |y: f64| (((y - a.min.y) / a.band) as usize).min(a.bands.len() - 1);
    b.edges.iter().any(|&(p, q)| {
        a.bands[band(p.y.min(q.y))..=band(p.y.max(q.y))]
            .iter()
            .flatten()
            .any(|&i| {
                let (s, t) = a.edges[i];
                if p.x.min(q.x) > s.x.max(t.x) || s.x.min(t.x) > p.x.max(q.x) {
                    return false;
                }
                if intersection(p, q, s, t, tolerance, same_kind).is_some() {
                    return true;
                }
                // At a vertex on the interior of pq, opposite sides mean a
                // crossing; a tangent returns to the same side.
                let d = q.sub(p);
                let v = s.sub(p);
                let eps = tolerance * d.len();
                if same_kind
                    || d.cross(v).abs() > 1e-10 * d.len()
                    || v.x * (s.x - q.x) + v.y * (s.y - q.y) >= 0.0
                {
                    return false;
                }
                let prev = a.edges[(i + a.edges.len() - 1) % a.edges.len()].0;
                let (before, after) = (d.cross(prev.sub(p)), d.cross(t.sub(p)));
                (before > eps && after < -eps) || (before < -eps && after > eps)
            })
    })
}

/// Whether `inner` lies inside `ring`: every vertex of the inner ring is
/// inside or within 2 µm of the outline, which absorbs the chords' 1 µm
/// error on either side and lets holes touch the island.
fn inside(ring: &Ring, inner: &Ring, mm: f64) -> bool {
    let tol = 0.002 / mm;
    let tol2 = tol * tol;
    let last = ring.bands.len() - 1;
    let check = |p: P| {
        if p.x < ring.min.x - tol
            || p.x > ring.max.x + tol
            || p.y < ring.min.y - tol
            || p.y > ring.max.y + tol
        {
            return false;
        }
        let b = (p.y - ring.min.y) / ring.band;
        let mut inside = false;
        if b >= 0.0 && (b as usize) < ring.bands.len() {
            for &i in &ring.bands[b as usize] {
                let (a, b) = ring.edges[i];
                if (a.y > p.y) != (b.y > p.y) && p.x < a.x + (p.y - a.y) / (b.y - a.y) * (b.x - a.x)
                {
                    inside = !inside;
                }
            }
        }
        if inside {
            return true;
        }
        let lo = (((p.y - tol - ring.min.y) / ring.band).max(0.0) as usize).min(last);
        let hi = (((p.y + tol - ring.min.y) / ring.band).max(0.0) as usize).min(last);
        (lo..=hi).any(|band| {
            ring.bands[band].iter().any(|&i| {
                let (a, b) = ring.edges[i];
                let (ab, ap) = (b.sub(a), p.sub(a));
                let t = ((ap.x * ab.x + ap.y * ab.y) / (ab.x * ab.x + ab.y * ab.y).max(1e-300))
                    .clamp(0.0, 1.0);
                let (dx, dy) = (p.x - (a.x + ab.x * t), p.y - (a.y + ab.y * t));
                dx * dx + dy * dy <= tol2
            })
        })
    };
    inner.edges.iter().all(|&(p, _)| check(p))
}

fn is_arc_problem(problem: &Problem) -> bool {
    matches!(problem, Problem::InconsistentArc { .. })
}

/// Signed sweep from `from` to `to` around `center`; a coincident start and
/// end is a full circle.
fn sweep(from: P, to: P, center: P, cw: bool) -> f64 {
    if to.sub(from).len() <= 1e-9 {
        return if cw { -TAU } else { TAU };
    }
    let a0 = (from.y - center.y).atan2(from.x - center.x);
    let a1 = (to.y - center.y).atan2(to.x - center.x);
    let ccw = (a1 - a0).rem_euclid(TAU);
    if cw { ccw - TAU } else { ccw }
}

/// Positive for counterclockwise. Arcs add their circular segment to the
/// chord's shoelace term.
fn signed_area(polygon: &Polygon) -> f64 {
    let mut area = 0.0;
    let mut from = polygon.start;
    for edge in &polygon.edges {
        let to = edge.to();
        area += from.cross(to) / 2.0;
        if let Edge::Arc { center, cw, .. } = *edge {
            let theta = sweep(from, to, center, cw);
            let r = from.sub(center).len();
            area += r * r / 2.0 * (theta - theta.sin());
        }
        from = to;
    }
    area
}

fn bbox_size(polygon: &Polygon) -> f64 {
    let (min, max) = bounds(polygon);
    (max.x - min.x).max(max.y - min.y).max(1e-12)
}

fn bounds(polygon: &Polygon) -> (P, P) {
    let (mut min, mut max) = (polygon.start, polygon.start);
    let mut include = |p: P| {
        min.x = min.x.min(p.x);
        min.y = min.y.min(p.y);
        max.x = max.x.max(p.x);
        max.y = max.y.max(p.y);
    };
    let mut from = polygon.start;
    for edge in &polygon.edges {
        let to = edge.to();
        include(to);
        if let Edge::Arc { center, cw, .. } = *edge {
            let r = from.sub(center).len().max(to.sub(center).len());
            let theta = sweep(from, to, center, cw);
            let a0 = (from.y - center.y).atan2(from.x - center.x);
            let full = theta.abs() >= TAU - 1e-9;
            for (angle, p) in [
                (
                    0.0,
                    P {
                        x: center.x + r,
                        y: center.y,
                    },
                ),
                (
                    FRAC_PI_2,
                    P {
                        x: center.x,
                        y: center.y + r,
                    },
                ),
                (
                    PI,
                    P {
                        x: center.x - r,
                        y: center.y,
                    },
                ),
                (
                    -FRAC_PI_2,
                    P {
                        x: center.x,
                        y: center.y - r,
                    },
                ),
            ] {
                let d = if cw {
                    (a0 - angle).rem_euclid(TAU)
                } else {
                    (angle - a0).rem_euclid(TAU)
                };
                if full || d <= theta.abs() {
                    include(p);
                }
            }
        }
        from = to;
    }
    (min, max)
}

/// Vertices of the polygon with arcs replaced by chords, without repeated
/// consecutive points, and without the closing point.
fn flatten(start: P, edges: &[Edge], tolerance: f64) -> Vec<P> {
    let mut points = Vec::with_capacity(edges.len() + 1);
    points.push(start);
    let mut from = start;
    for edge in edges {
        match *edge {
            Edge::Line { to } => points.push(to),
            Edge::Arc { to, center, cw } => {
                let r = from.sub(center).len();
                if r <= 1e-9 {
                    from = to;
                    continue;
                }
                let theta = sweep(from, to, center, cw);
                // Chords stay within `tolerance` of the arc, so an edge that
                // clears the arc by more never crosses its chords.
                let step = 2.0 * (1.0 - (tolerance / r).min(1.0)).acos();
                let steps = ((theta.abs() / step.max(1e-6)).ceil() as usize).clamp(1, 1024);
                if steps > 1 {
                    let (mut rx, mut ry) = (from.x - center.x, from.y - center.y);
                    let (s, c) = (theta / steps as f64).sin_cos();
                    for _ in 1..steps {
                        (rx, ry) = (rx * c - ry * s, rx * s + ry * c);
                        points.push(P {
                            x: center.x + rx,
                            y: center.y + ry,
                        });
                    }
                }
                points.push(to);
            }
        }
        from = edge.to();
    }
    points.dedup_by(|a, b| a.sub(*b).len() <= 1e-9);
    if points.len() > 1 && points[0].sub(*points.last().unwrap()).len() <= 1e-9 {
        points.pop();
    }
    points
}

/// The first point where two non-consecutive edges meet or touch.
/// An open chain has no edge from its last point back to its first.
fn self_intersection(points: &[P], scale: f64, closed: bool) -> Option<P> {
    let n = points.len();
    if n < 4 {
        return None;
    }
    let edge = |i: usize| (points[i], points[(i + 1) % n]);
    let n = if closed { n } else { n - 1 };
    let (mut min, mut max) = (points[0], points[0]);
    let (mut span_x, mut span_y) = (0.0, 0.0);
    for i in 0..n {
        let (a, b) = edge(i);
        min.x = min.x.min(a.x);
        min.y = min.y.min(a.y);
        max.x = max.x.max(a.x);
        max.y = max.y.max(a.y);
        span_x += (b.x - a.x).abs();
        span_y += (b.y - a.y).abs();
    }
    // Sweep along whichever axis has narrower edges relative to the polygon's span.
    let sweep_x = span_x / (max.x - min.x).max(1e-12) <= span_y / (max.y - min.y).max(1e-12);
    let mut order: Vec<(f64, f64, f64, f64, usize)> = (0..n)
        .map(|i| {
            let (a, b) = edge(i);
            let (x0, x1) = (a.x.min(b.x), a.x.max(b.x));
            let (y0, y1) = (a.y.min(b.y), a.y.max(b.y));
            if sweep_x {
                (x0, x1, y0, y1, i)
            } else {
                (y0, y1, x0, x1, i)
            }
        })
        .collect();
    order.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));

    let tolerance = scale * 1e-10;
    let mut best: Option<(usize, usize, P)> = None;
    for p in 0..n {
        let (_, hi, olo, ohi, i) = order[p];
        let limit = hi + tolerance;
        for &(qlo, _, qolo, qohi, j) in &order[p + 1..] {
            if qlo > limit {
                break;
            }
            if qohi + tolerance < olo || ohi + tolerance < qolo {
                continue;
            }
            let (i, j) = (i.min(j), i.max(j));
            if j == i + 1 || (closed && i == 0 && j == n - 1) {
                continue;
            }
            if best.is_some_and(|(bi, bj, _)| (i, j) >= (bi, bj)) {
                continue;
            }
            let (a, b) = edge(i);
            let (c, d) = edge(j);
            if let Some(at) = intersection(a, b, c, d, tolerance, true) {
                best = Some((i, j, at));
            }
        }
    }
    best.map(|(_, _, at)| at)
}

fn intersection(a: P, b: P, c: P, d: P, tolerance: f64, include_touch: bool) -> Option<P> {
    let side = |p: P, q: P, r: P| {
        let length = q.sub(p).len().max(1e-300);
        q.sub(p).cross(r.sub(p)) / length
    };
    let (d1, d2) = (side(c, d, a), side(c, d, b));
    let (d3, d4) = (side(a, b, c), side(a, b, d));
    let sign = |v: f64| {
        if v > tolerance {
            1
        } else if v < -tolerance {
            -1
        } else {
            0
        }
    };
    let (s1, s2, s3, s4) = (sign(d1), sign(d2), sign(d3), sign(d4));
    if s1 * s2 < 0 && s3 * s4 < 0 {
        let t = d1 / (d1 - d2);
        return Some(P {
            x: a.x + (b.x - a.x) * t,
            y: a.y + (b.y - a.y) * t,
        });
    }
    if !include_touch {
        return None;
    }
    let within = |p: P, q: P, r: P| {
        r.x >= p.x.min(q.x) - tolerance
            && r.x <= p.x.max(q.x) + tolerance
            && r.y >= p.y.min(q.y) - tolerance
            && r.y <= p.y.max(q.y) + tolerance
    };
    for (s, p, q, r) in [(s1, c, d, a), (s2, c, d, b), (s3, a, b, c), (s4, a, b, d)] {
        if s == 0 && within(p, q, r) {
            return Some(r);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(x: f64, y: f64) -> P {
        P { x, y }
    }

    fn poly(start: P, hole: bool, edges: Vec<Edge>) -> Polygon {
        Polygon {
            line: 1,
            start,
            hole,
            edges,
        }
    }

    #[test]
    fn open_polygon_does_not_report_phantom_orientation_or_crossing() {
        let open = poly(
            p(0.0, 0.0),
            false,
            vec![
                Edge::Line { to: p(0.0, 10.0) },
                Edge::Line { to: p(10.0, 10.0) },
                Edge::Line { to: p(5.0, 5.0) },
            ],
        );
        assert_eq!(check(&open, 1.0), vec![Problem::NotClosed]);
        // Real edges of an open chain still may not cross.
        let crossing = poly(
            p(0.0, 0.0),
            false,
            vec![
                Edge::Line { to: p(10.0, 10.0) },
                Edge::Line { to: p(0.0, 10.0) },
                Edge::Line { to: p(10.0, 0.0) },
            ],
        );
        assert_eq!(
            check(&crossing, 1.0),
            vec![Problem::NotClosed, Problem::SelfIntersection(p(5.0, 5.0))]
        );
    }

    #[test]
    fn zero_radius_arc_is_rejected_and_full_circle_uses_arc_bbox() {
        let zero_arc = poly(
            p(0.0, 0.0),
            false,
            vec![Edge::Arc {
                to: p(0.0, 0.0),
                center: p(0.0, 0.0),
                cw: true,
            }],
        );
        let probs = check(&zero_arc, 1.0);
        assert!(probs.contains(&Problem::ZeroLengthEdges(1)), "{probs:?}");
        assert!(probs.contains(&Problem::TooFewEdges(0)), "{probs:?}");

        let circle = poly(
            p(1000.0, 0.0),
            false,
            vec![Edge::Arc {
                to: p(1000.0, 0.0),
                center: p(0.0, 0.0),
                cw: true,
            }],
        );
        assert!((bbox_size(&circle) - 2000.0).abs() < 1e-6);
        assert!(check(&circle, 1.0).is_empty());
    }

    #[test]
    fn clustered_zigzag_stays_fast() {
        // 5,000 tiny teeth plus two long edges spanning 100 units: used to blow up
        // the average-edge-length uniform grid.
        let teeth = 2500usize;
        let mut edges = Vec::with_capacity(teeth * 2 + 3);
        let step = 1.0 / teeth as f64;
        for i in 0..teeth {
            let x = i as f64 * step;
            edges.push(Edge::Line {
                to: p(x + step * 0.5, 0.01),
            });
            edges.push(Edge::Line {
                to: p(x + step, 0.0),
            });
        }
        edges.push(Edge::Line { to: p(100.0, 0.0) });
        edges.push(Edge::Line {
            to: p(100.0, -10.0),
        });
        edges.push(Edge::Line { to: p(0.0, -10.0) });
        edges.push(Edge::Line { to: p(0.0, 0.0) });
        let zigzag = poly(p(0.0, 0.0), false, edges);
        assert!(check(&zigzag, 1.0).is_empty());
    }
}
