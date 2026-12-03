//! Copper as shapes, and whether two of them touch.
//!
//! A shape is a point, a line or what is within an outline, with all that
//! is within half a width of it: a via is a point so grown, a track a line,
//! and a pad with round corners a rectangle. Two shapes touch when their
//! copper overlaps, or when the points, lines and outlines they are grown
//! from meet. Copper that its width only brings edge to edge does not
//! touch. A curve is lines within a micrometre of it. The test is in whole
//! numbers, so the answer is the same on every machine.

use std::f64::consts::TAU;

use super::geometry::{Point, add, cross, dot, float, sub};

/// `(left, top, right, bottom)`.
pub type Bbox = [i64; 4];

/// A straight line between two points.
type Side = (Point, Point);

pub struct Shape {
    points: Vec<Point>,
    /// How far across the copper is at a point: twice how far it reaches.
    width: i64,
    /// The box around the copper.
    pub bbox: Bbox,
}

/// Whether two boxes have nothing in common.
pub fn apart(a: &Bbox, b: &Bbox) -> bool {
    a[0] > b[2] || b[0] > a[2] || a[1] > b[3] || b[1] > a[3]
}

/// The box around two boxes.
pub fn join(a: Bbox, b: Bbox) -> Bbox {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

fn grown(bbox: Bbox, by: i64) -> Bbox {
    [bbox[0] - by, bbox[1] - by, bbox[2] + by, bbox[3] + by]
}

/// Whether `p` is on the line from `a` to `b`, or nearer to it than half of
/// `reach`.
fn within((a, b): Side, p: Point, reach: i64) -> bool {
    let (line, to) = (sub(b, a), sub(p, a));
    let (along, whole) = (dot(line, to), dot(line, line));
    // The square of how far it is, as one number over another.
    let (above, below) = if along <= 0 {
        (dot(to, to), 1)
    } else if along >= whole {
        (dot(sub(p, b), sub(p, b)), 1)
    } else {
        let beside = cross(line, to);
        (beside.saturating_mul(beside), whole)
    };
    // Only a board of several metres has numbers too large for this.
    let reach = i128::from(reach);
    above == 0 || above.saturating_mul(4) < (reach * reach).saturating_mul(below)
}

/// Whether two lines cross, or come nearer than half of `reach`.
fn meet(s: Side, t: Side, reach: i64) -> bool {
    let turn = |(a, b): Side, p: Point| cross(sub(b, a), sub(p, a)).signum();
    let crossing = turn(s, t.0) * turn(s, t.1) < 0 && turn(t, s.0) * turn(t, s.1) < 0;
    // Lines that do not cross are nearest at an end of one of them.
    let ends = [(s, t.0), (s, t.1), (t, s.0), (t, s.1)];
    crossing || ends.iter().any(|(side, p)| within(*side, *p, reach))
}

impl Shape {
    /// The copper within half of `width` of `points`: of the one point, of
    /// the line between two, or of what more of them go around. There is
    /// none without a point.
    pub fn new(points: Vec<Point>, width: i64) -> Option<Self> {
        let across = || points.iter().map(|p| p.0);
        let down = || points.iter().map(|p| p.1);
        let around = [
            across().min()?,
            down().min()?,
            across().max()?,
            down().max()?,
        ];
        Some(Shape {
            bbox: grown(around, (width + 1) / 2),
            points,
            width,
        })
    }

    /// The line between two points, and all the way round between more.
    fn sides(&self) -> impl Iterator<Item = Side> + '_ {
        let points = &self.points;
        let count = if points.len() > 2 { points.len() } else { 1 };
        (0..count).map(|i| (points[i], points[(i + 1) % points.len()]))
    }

    /// Whether `p` is within the outline, when the shape has one. A point
    /// on the outline is on a side, which [`Shape::sides_meet`] finds.
    fn holds(&self, p: Point) -> bool {
        let crossings = self.sides().filter(|&(a, b)| {
            let turn = cross(sub(b, a), sub(p, a));
            (a.1 > p.1) != (b.1 > p.1) && turn != 0 && (turn > 0) == (b.1 > a.1)
        });
        self.points.len() > 2 && crossings.count() % 2 == 1
    }

    /// Whether a side of one is in reach of a side of the other.
    fn sides_meet(&self, other: &Shape) -> bool {
        let reach = self.width + other.width;
        // An outline has many sides, and few of them are near the other
        // shape. Those of `shape`, each with the box that is `grow` around
        // it.
        let near = |shape: &Shape, to: &Shape, grow: i64| -> Vec<(Bbox, Side)> {
            let around = grown(to.bbox, (shape.width + 1) / 2);
            let boxed = shape.sides().map(|(a, b)| {
                let low = (a.0.min(b.0), a.1.min(b.1));
                let high = (a.0.max(b.0), a.1.max(b.1));
                ([low.0, low.1, high.0, high.1], (a, b))
            });
            let near = boxed.filter(|(bbox, _)| !apart(bbox, &around));
            near.map(|(bbox, side)| (grown(bbox, grow), side)).collect()
        };
        let mut mine = near(self, other, (reach + 1) / 2);
        let mut theirs = near(other, self, 0);
        mine.sort_by_key(|(bbox, _)| bbox[0]);
        theirs.sort_by_key(|(bbox, _)| bbox[0]);
        // From left to right, only what starts before a side ends is near.
        let mut from = 0;
        mine.iter().any(|(mine, side)| {
            while from < theirs.len() && theirs[from].0[2] < mine[0] {
                from += 1;
            }
            let rest = theirs[from..].iter();
            let mut near = rest
                .take_while(|(bbox, _)| bbox[0] <= mine[2])
                .filter(|(bbox, _)| !apart(mine, bbox));
            near.any(|(_, other)| meet(*side, *other, reach))
        })
    }

    pub fn touches(&self, other: &Shape) -> bool {
        !apart(&self.bbox, &other.bbox)
            && (self.holds(other.points[0])
                || other.holds(self.points[0])
                || self.sides_meet(other))
    }
}

/// The line along `points` that is `width` across, in pieces.
pub fn path(points: &[Point], width: i64) -> Vec<Shape> {
    let pieces = points.windows(2);
    pieces
        .filter_map(|ends| Shape::new(ends.to_vec(), width))
        .collect()
}

/// How far the lines along a curve may be from it, in nanometres.
const FLATNESS: f64 = 1000.0;

/// The most lines a curve is made of: more than any curve on a board needs.
const MOST_STEPS: f64 = 65536.0;

/// Points along the arc from `start` through `mid` to `end`, near enough
/// that the lines between them are within a micrometre of the arc. An arc
/// that ends where it starts is all of its circle, with its middle across
/// from its start.
pub fn arc(start: Point, mid: Point, end: Point) -> Vec<Point> {
    // From the start, where the numbers are small.
    let (b, c) = (float(sub(mid, start)), float(sub(end, start)));
    let twice = 2.0 * (b.0 * c.1 - b.1 * c.0);
    let square = |p: (f64, f64)| p.0 * p.0 + p.1 * p.1;
    let centre = if start == end {
        (b.0 / 2.0, b.1 / 2.0)
    } else if twice == 0.0 {
        // Three points in a line are on no circle.
        return vec![start, mid, end];
    } else {
        (
            (square(b) * c.1 - square(c) * b.1) / twice,
            (square(c) * b.0 - square(b) * c.0) / twice,
        )
    };
    let radius = centre.0.hypot(centre.1);
    let angle = |p: (f64, f64)| (p.1 - centre.1).atan2(p.0 - centre.0);
    // The way round that passes the middle.
    let from = angle((0.0, 0.0));
    let by = (angle(b) - from).rem_euclid(TAU);
    let to = match (angle(c) - from).rem_euclid(TAU) {
        _ if start == end => TAU,
        to if to >= by => to,
        to => to - TAU,
    };
    // An arc of a radius too large to tell from a line is one line.
    let step = 2.0 * (1.0 - (FLATNESS / radius).min(1.0)).acos();
    let steps = match step {
        0.0 => 1,
        step => (to.abs() / step).ceil().clamp(1.0, MOST_STEPS) as usize,
    };
    let between = (1..steps).map(|nth| {
        let (sin, cos) = (from + to * nth as f64 / steps as f64).sin_cos();
        let (x, y) = (centre.0 + radius * cos, centre.1 + radius * sin);
        add(start, (x.round() as i64, y.round() as i64))
    });
    let ends = |point| std::iter::once(point);
    ends(start).chain(between).chain(ends(end)).collect()
}

/// Points along the curve from the first of `points` to the last, which
/// the two between them bend: near enough that the lines between them are
/// within a micrometre of the curve.
pub fn curve(points: [Point; 4]) -> Vec<Point> {
    let [a, b, c, d] = points.map(float);
    // How far the curve bends: the most that three points in a row are
    // out of line.
    let bend = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| {
        (p.0 - 2.0 * q.0 + r.0).hypot(p.1 - 2.0 * q.1 + r.1)
    };
    let steps = (0.75 * bend(a, b, c).max(bend(b, c, d)) / FLATNESS).sqrt();
    let steps = steps.ceil().clamp(1.0, MOST_STEPS) as usize;
    let at = |nth: usize| {
        let t = nth as f64 / steps as f64;
        let u = 1.0 - t;
        let mix = |a: f64, b: f64, c: f64, d: f64| {
            u * u * u * a + 3.0 * u * u * t * b + 3.0 * u * t * t * c + t * t * t * d
        };
        let (x, y) = (mix(a.0, b.0, c.0, d.0), mix(a.1, b.1, c.1, d.1));
        (x.round() as i64, y.round() as i64)
    };
    let between = (1..steps).map(at);
    let ends = |point| std::iter::once(point);
    ends(points[0])
        .chain(between)
        .chain(ends(points[3]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(points: &[Point], width: i64) -> Shape {
        Shape::new(points.to_vec(), width).unwrap()
    }

    #[test]
    fn copper_touches_where_it_overlaps() {
        let disc = |x: i64| shape(&[(x, 0)], 600);
        // Two discs that reach 300 each: a nanometre in, and edge to edge.
        assert!(disc(0).touches(&disc(599)));
        assert!(!disc(0).touches(&disc(600)));

        // A track that ends within a pad, across it, and beside it.
        let pad = shape(&[(0, 0), (4000, 0), (4000, 2000), (0, 2000)], 0);
        let track = |from: Point, to: Point| shape(&[from, to], 200);
        assert!(pad.touches(&track((2000, 1000), (2000, 1500))));
        assert!(pad.touches(&track((2000, -500), (2000, 2500))));
        assert!(pad.touches(&track((-500, 2099), (4500, 2099))));
        assert!(!pad.touches(&track((-500, 2100), (4500, 2100))));
        // Round corners: the pad grown from a smaller one reaches less far
        // at a corner than along a side.
        let round = shape(&[(500, 500), (3500, 500), (3500, 1500), (500, 1500)], 1000);
        assert!(round.touches(&track((4099, 0), (4099, 2000))));
        assert!(pad.touches(&track((4050, -50), (4060, -60))));
        assert!(!round.touches(&track((4050, -50), (4060, -60))));
    }

    #[test]
    fn outlines_that_share_a_point_touch() {
        // A side that goes 3 across for 4 down, and a corner that is on it.
        let slanted = shape(&[(0, 0), (3000, 4000), (-5000, 4000)], 0);
        let corner = |x: i64| shape(&[(x, 2000), (9000, 0), (9000, 4000)], 0);
        assert!(slanted.touches(&corner(1500)));
        assert!(!slanted.touches(&corner(1501)));
        assert!(slanted.touches(&corner(1499)));
        // A line around an outline touches what is on the line, and not
        // what is within it.
        let around = [(0, 0), (9000, 0), (9000, 9000), (0, 9000), (0, 0)];
        let within = shape(&[(4500, 4500)], 600);
        assert!(shape(&around[..4], 0).touches(&within));
        assert!(path(&around, 200).iter().all(|side| !side.touches(&within)));
    }

    #[test]
    fn a_curve_is_lines_within_a_micrometre_of_it() {
        // A quarter of a circle of 20 mm, nearly, as a curve.
        let k = 11_045_695;
        let quarter = [
            (20_000_000, 0),
            (20_000_000, k),
            (k, 20_000_000),
            (0, 20_000_000),
        ];
        let along = curve(quarter);
        assert_eq!((along[0], along[along.len() - 1]), (quarter[0], quarter[3]));
        // The middle of a line is nearer the centre than its ends are by
        // the square of its length over eight times the radius.
        let sag = |ends: &[Point]| {
            let (x, y) = float(sub(ends[1], ends[0]));
            (x * x + y * y) / (8.0 * 20e6)
        };
        let worst = along.windows(2).map(sag).fold(0.0, f64::max);
        assert!(worst < 1000.0 && worst > 100.0, "{worst}");
        // A straight curve is one line.
        let straight = curve([(0, 0), (1000, 0), (2000, 0), (3000, 0)]);
        assert_eq!(straight, [(0, 0), (3000, 0)]);
    }

    #[test]
    fn an_arc_is_points_on_its_circle_the_way_its_middle_is() {
        // A quarter of a circle of a millimetre about 5,5, and the rest.
        let (start, end) = ((6_000_000, 5_000_000), (5_000_000, 6_000_000));
        let on_circle = |points: &[Point]| {
            points.iter().all(|p| {
                let (x, y) = ((p.0 - 5_000_000) as f64, (p.1 - 5_000_000) as f64);
                (x.hypot(y) - 1e6).abs() < 2.0
            })
        };
        let quarter = arc(start, (5_707_107, 5_707_107), end);
        assert_eq!((quarter[0], quarter[quarter.len() - 1]), (start, end));
        assert!(on_circle(&quarter) && quarter.iter().all(|p| p.0 >= 5_000_000));
        let rest = arc(start, (4_292_893, 4_292_893), end);
        assert!(on_circle(&rest) && rest.len() > 2 * quarter.len());
        assert!(rest.iter().any(|p| p.0 < 4_100_000));
        // Three points that are a nanometre out of line over a millimetre
        // are on a circle of 125 m, which is a line.
        let flat = arc((0, 0), (500_000, 1), (1_000_000, 0));
        assert_eq!(flat, [(0, 0), (1_000_000, 0)]);
        // All the way round, and back where it started.
        let whole = arc(start, (4_000_000, 5_000_000), start);
        assert!(on_circle(&whole) && whole.len() > 3 * quarter.len());
        let reaches = |x: i64, y: i64| {
            let near = |p: &Point| (p.0 - x).abs() < 60_000 && (p.1 - y).abs() < 60_000;
            whole.iter().any(near)
        };
        assert!(reaches(4_000_000, 5_000_000) && reaches(5_000_000, 4_000_000));
        assert!(reaches(5_000_000, 6_000_000));
    }
}
