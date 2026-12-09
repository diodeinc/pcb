//! Polygon legality for surfaces, profiles and package outlines
//! (ODB++Design 8.1, "Surfaces" and "Self-Intersecting Polygons").

use std::collections::HashMap;
use std::f64::consts::TAU;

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
    if end.sub(polygon.start).len() > same {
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
                has_arc = true;
                real_edges += 1;
                let (r0, r1) = (from.sub(center).len(), to.sub(center).len());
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
    if let Some(at) = self_intersection(&flatten(polygon, 0.001 / mm), scale) {
        problems.push(Problem::SelfIntersection(at));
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
pub(crate) struct Ring {
    edges: Vec<(P, P)>,
    min_y: f64,
    band: f64,
    bands: Vec<Vec<usize>>,
}

pub(crate) fn ring(island: &Polygon, mm: f64) -> Ring {
    let points = flatten(island, 0.001 / mm);
    let n = points.len();
    let edges: Vec<(P, P)> = (0..n).map(|i| (points[i], points[(i + 1) % n])).collect();
    let min_y = points.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
    let max_y = points.iter().map(|p| p.y).fold(f64::NEG_INFINITY, f64::max);
    let count = ((n as f64).sqrt().ceil() as usize).clamp(1, 1024);
    let band = ((max_y - min_y) / count as f64).max(1e-12);
    let mut bands = vec![Vec::new(); count];
    for (i, (a, b)) in edges.iter().enumerate() {
        let index = |y: f64| (((y - min_y) / band) as usize).min(count - 1);
        for list in &mut bands[index(a.y.min(b.y))..=index(a.y.max(b.y))] {
            list.push(i);
        }
    }
    Ring {
        edges,
        min_y,
        band,
        bands,
    }
}

/// Whether `hole` lies inside the island `ring`: every point of the hole is
/// inside or within 2 µm of the outline, which absorbs the chords' 1 µm
/// error on either side and lets holes touch the island.
pub(crate) fn hole_inside(ring: &Ring, hole: &Polygon, mm: f64) -> bool {
    let tolerance = 0.002 / mm;
    // Coarse chords suffice for the hole: they stay inside its area.
    flatten(hole, 0.05 / mm).iter().all(|&p| {
        let band = (p.y - ring.min_y) / ring.band;
        let mut inside = false;
        if band >= 0.0 && (band as usize) < ring.bands.len() {
            for &i in &ring.bands[band as usize] {
                let (a, b) = ring.edges[i];
                if (a.y > p.y) != (b.y > p.y) && p.x < a.x + (p.y - a.y) / (b.y - a.y) * (b.x - a.x)
                {
                    inside = !inside;
                }
            }
        }
        inside
            || ring.edges.iter().any(|&(a, b)| {
                let (ab, ap) = (b.sub(a), p.sub(a));
                let t = ((ap.x * ab.x + ap.y * ab.y) / (ab.x * ab.x + ab.y * ab.y).max(1e-300))
                    .clamp(0.0, 1.0);
                p.sub(P {
                    x: a.x + ab.x * t,
                    y: a.y + ab.y * t,
                })
                .len()
                    <= tolerance
            })
    })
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
    let (mut min, mut max) = (polygon.start, polygon.start);
    for edge in &polygon.edges {
        let p = edge.to();
        min = P {
            x: min.x.min(p.x),
            y: min.y.min(p.y),
        };
        max = P {
            x: max.x.max(p.x),
            y: max.y.max(p.y),
        };
    }
    (max.x - min.x).max(max.y - min.y).max(1e-12)
}

/// Vertices of the polygon with arcs replaced by chords, without repeated
/// consecutive points, and without the closing point.
fn flatten(polygon: &Polygon, tolerance: f64) -> Vec<P> {
    let mut points = vec![polygon.start];
    let mut from = polygon.start;
    for edge in &polygon.edges {
        match *edge {
            Edge::Line { to } => points.push(to),
            Edge::Arc { to, center, cw } => {
                let theta = sweep(from, to, center, cw);
                let r = from.sub(center).len();
                let a0 = (from.y - center.y).atan2(from.x - center.x);
                // Chords stay within `tolerance` of the arc, so an edge that
                // clears the arc by more never crosses its chords.
                let step = 2.0 * (1.0 - (tolerance / r).min(1.0)).acos();
                let steps = ((theta.abs() / step.max(1e-6)).ceil() as usize).clamp(1, 1024);
                for step in 1..steps {
                    let a = a0 + theta * step as f64 / steps as f64;
                    points.push(P {
                        x: center.x + r * a.cos(),
                        y: center.y + r * a.sin(),
                    });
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
fn self_intersection(points: &[P], scale: f64) -> Option<P> {
    let n = points.len();
    if n < 4 {
        return None;
    }
    let edge = |i: usize| (points[i], points[(i + 1) % n]);
    let (mut min, mut max) = (points[0], points[0]);
    for p in points {
        min = P {
            x: min.x.min(p.x),
            y: min.y.min(p.y),
        };
        max = P {
            x: max.x.max(p.x),
            y: max.y.max(p.y),
        };
    }
    // Cells as large as the average edge keep each edge to a few cells, so
    // the grid stays linear in size even for hatch fills whose perimeter is
    // many times their extent.
    let perimeter: f64 = (0..n).map(|i| edge(i).1.sub(edge(i).0).len()).sum();
    let cell = (perimeter / n as f64).max(scale * 1e-6);
    let key = |p: P| {
        (
            ((p.x - min.x) / cell).floor() as i64,
            ((p.y - min.y) / cell).floor() as i64,
        )
    };
    let mut grid: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for i in 0..n {
        let (a, b) = edge(i);
        traverse(a, b, min, cell, key(a), key(b), |k| {
            grid.entry(k).or_default().push(i);
        });
    }
    let tolerance = scale * 1e-10;
    let mut best: Option<(usize, P)> = None;
    for members in grid.values() {
        for (index, &i) in members.iter().enumerate() {
            for &j in &members[index + 1..] {
                let (i, j) = (i.min(j), i.max(j));
                if j == i + 1 || (i == 0 && j == n - 1) {
                    continue;
                }
                let (a, b) = edge(i);
                let (c, d) = edge(j);
                if let Some(at) = touch(a, b, c, d, tolerance)
                    && best.is_none_or(|(k, _)| i < k)
                {
                    best = Some((i, at));
                }
            }
        }
    }
    best.map(|(_, at)| at)
}

/// Visit every grid cell the segment from `a` to `b` passes through, from
/// `start` (the cell of `a`) to `end` (the cell of `b`).
fn traverse(
    a: P,
    b: P,
    origin: P,
    cell: f64,
    start: (i64, i64),
    end: (i64, i64),
    mut visit: impl FnMut((i64, i64)),
) {
    let (mut x, mut y) = start;
    visit((x, y));
    // Per axis: the step direction, the segment parameter at which the next
    // cell boundary is crossed, and the parameter span of one cell.
    let axis = |delta: f64, from: f64, origin: f64, index: i64| {
        if delta == 0.0 {
            return (0, f64::INFINITY, f64::INFINITY);
        }
        let boundary = (index + i64::from(delta > 0.0)) as f64 * cell + origin;
        let step = if delta > 0.0 { 1 } else { -1 };
        (step, (boundary - from) / delta, cell / delta.abs())
    };
    let (step_x, mut next_x, delta_x) = axis(b.x - a.x, a.x, origin.x, x);
    let (step_y, mut next_y, delta_y) = axis(b.y - a.y, a.y, origin.y, y);
    let limit = (end.0 - start.0).abs() + (end.1 - start.1).abs();
    for _ in 0..limit {
        if (x, y) == end {
            break;
        }
        if next_x < next_y {
            x += step_x;
            next_x += delta_x;
        } else {
            y += step_y;
            next_y += delta_y;
        }
        visit((x, y));
    }
}

/// Where segments `ab` and `cd` meet, touching included.
fn touch(a: P, b: P, c: P, d: P, tolerance: f64) -> Option<P> {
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
