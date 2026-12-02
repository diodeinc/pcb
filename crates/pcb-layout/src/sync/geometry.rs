//! Points in nanometres, and the arithmetic KiCad does on them.
//!
//! KiCad keeps a board in whole nanometres and rounds after each step, so
//! what it writes depends on the steps it takes. These are those steps.

use std::f64::consts::{FRAC_1_SQRT_2, PI};

/// A point or a vector, in nanometres.
pub type Point = (i64, i64);

pub fn add(a: Point, b: Point) -> Point {
    (a.0 + b.0, a.1 + b.1)
}

pub fn sub(a: Point, b: Point) -> Point {
    (a.0 - b.0, a.1 - b.1)
}

pub fn dot(a: Point, b: Point) -> i128 {
    i128::from(a.0) * i128::from(b.0) + i128::from(a.1) * i128::from(b.1)
}

pub fn cross(a: Point, b: Point) -> i128 {
    i128::from(a.0) * i128::from(b.1) - i128::from(a.1) * i128::from(b.0)
}

/// `a * b / c` to the nearest whole number, as KiCad rounds it.
pub fn rescale(a: i128, b: i128, c: i128) -> i128 {
    let product = a * b;
    if (product < 0) != (c < 0) {
        (product - c / 2) / c
    } else {
        (product + c / 2) / c
    }
}

pub fn float((x, y): Point) -> (f64, f64) {
    (x as f64, y as f64)
}

/// An angle in degrees brought to at least 0 and less than 360.
pub fn normalized(mut degrees: f64) -> f64 {
    while degrees < 0.0 {
        degrees += 360.0;
    }
    while degrees >= 360.0 {
        degrees -= 360.0;
    }
    degrees
}

/// The sine and cosine of an angle in degrees. KiCad has those of the eight
/// directions exactly.
pub fn sin_cos(degrees: f64) -> (f64, f64) {
    let half = FRAC_1_SQRT_2;
    match normalized(degrees) {
        0.0 => (0.0, 1.0),
        45.0 => (half, half),
        90.0 => (1.0, 0.0),
        135.0 => (half, -half),
        180.0 => (0.0, -1.0),
        225.0 => (-half, -half),
        270.0 => (-1.0, 0.0),
        315.0 => (-half, half),
        _ => (degrees * (PI / 180.0)).sin_cos(),
    }
}

/// A point turned by `degrees`, as KiCad turns it: positive is anticlockwise
/// on screen, and the result is rounded to a nanometre.
pub fn rotate((x, y): Point, degrees: f64) -> Point {
    let (sin, cos) = sin_cos(normalized(degrees));
    let (x, y) = (x as f64, y as f64);
    (
        (y * sin + x * cos).round() as i64,
        (y * cos - x * sin).round() as i64,
    )
}

/// `point` turned by `degrees` about `centre`.
pub fn turned(point: Point, centre: Point, degrees: f64) -> Point {
    add(rotate(sub(point, centre), degrees), centre)
}

/// The angle of the direction `(x, y)` in degrees, as KiCad has it.
pub fn heading((x, y): Point) -> f64 {
    match (x, y) {
        (0, 0) => 0.0,
        (x, 0) => {
            if x >= 0 {
                0.0
            } else {
                -180.0
            }
        }
        (0, y) => {
            if y >= 0 {
                90.0
            } else {
                -90.0
            }
        }
        (x, y) if x == y => {
            if x >= 0 {
                45.0
            } else {
                -135.0
            }
        }
        (x, y) if x == -y => {
            if x >= 0 {
                -45.0
            } else {
                135.0
            }
        }
        (x, y) => (y as f64).atan2(x as f64) / (PI / 180.0),
    }
}

/// A vector made `length` long, as KiCad does it: each side from the whole
/// length, rounded to a nanometre.
pub fn resized((x, y): Point, length: i64) -> Point {
    if (x, y) == (0, 0) {
        return (0, 0);
    }
    let (wide, tall) = if x.abs() == y.abs() {
        let side = length.abs() as f64 * FRAC_1_SQRT_2;
        (side, side)
    } else {
        let whole = dot((x, y), (x, y));
        let share = |side: i64| {
            rescale(
                dot((length, 0), (length, 0)),
                dot((side, 0), (side, 0)),
                whole,
            )
        };
        ((share(x) as f64).sqrt(), (share(y) as f64).sqrt())
    };
    let side = |length: f64, negative: bool| {
        let length = length.round() as i64;
        if negative { -length } else { length }
    };
    (
        side(wide, x < 0) * length.signum(),
        side(tall, y < 0) * length.signum(),
    )
}

/// The centre of the arc through three points, as KiCad finds it: it takes
/// a centre on a round ten or hundred nanometres when its estimate of the
/// error allows that.
pub fn arc_centre(start: Point, mid: Point, end: Point) -> Point {
    let (a, m, e) = (float(start), float(mid), float(end));
    let rounded = |(x, y): (f64, f64)| (x.round() as i64, y.round() as i64);
    let halfway = |p: (f64, f64), q: (f64, f64)| ((p.0 + q.0) / 2.0, (p.1 + q.1) / 2.0);
    let spread = |v: [f64; 3]| {
        v.iter().copied().fold(f64::MIN, f64::max) - v.iter().copied().fold(f64::MAX, f64::min)
    };
    if spread([a.0, m.0, e.0]) < 5.0 && spread([a.1, m.1, e.1]) < 5.0 {
        return rounded(((a.0 + m.0 + e.0) / 3.0, (a.1 + m.1 + e.1) / 3.0));
    }
    let (mut dx1, dy1, mut dx2, dy2) = (m.0 - a.0, m.1 - a.1, e.0 - m.0, e.1 - m.1);
    if (dx1 == 0.0 && dy2 == 0.0) || (dy1 == 0.0 && dx2 == 0.0) {
        return rounded(halfway(a, e));
    }
    if dx1 == 0.0 {
        dx1 = f64::EPSILON;
    }
    if dx2 == 0.0 {
        dx2 = -f64::EPSILON;
    }
    let (mut slope1, mut slope2) = (dy1 / dx1, dy2 / dx2);
    // The error of each term, from half a nanometre in each coordinate.
    let error1 = slope1 * (0.5 / dy1).hypot(0.5 / dx1);
    let error2 = slope2 * (0.5 / dy2).hypot(0.5 / dx2);
    if slope1 == slope2 {
        if a == e {
            return rounded(halfway(a, m));
        }
        slope1 += f64::EPSILON;
        slope2 -= f64::EPSILON;
    }
    if slope1 == 0.0 {
        slope1 = 1e-10;
    }
    if slope2 == 0.0 {
        slope2 = 1e-10;
    }
    let sq = |v: f64| v * v;
    let half = FRAC_1_SQRT_2;
    let (rel1, rel2) = (error1 / slope1, error2 / slope2);
    let term1 = slope1 * slope2 * (a.1 - e.1);
    let term1_error = term1 * (sq(rel1) + sq(rel2) + sq(half / (a.1 - e.1))).sqrt();
    let term2 = slope2 * (a.0 + m.0);
    let term2_error = term2 * (sq(rel2) + sq(half / (a.0 + m.0))).sqrt();
    let term3 = slope1 * (m.0 + e.0);
    let term3_error = term3 * (sq(rel1) + sq(half / (m.0 + e.0))).sqrt();
    let below = 2.0 * (slope2 - slope1);
    let below_error = 2.0 * (sq(error2) + sq(error1)).sqrt();
    let above = term1 + term2 - term3;
    let above_error = (sq(term1_error) + sq(term2_error) + sq(term3_error)).sqrt();
    let x = above / below;
    let x_error = x * (sq(above_error / above) + sq(below_error / below)).sqrt();
    let across = (a.0 + m.0) / 2.0 - x;
    let across_error = (1.0 / 8.0 + sq(x_error)).sqrt();
    let first = across / slope1;
    let first_error = first * (sq(across_error / across) + sq(rel1)).sqrt();
    let y = first + (a.1 + m.1) / 2.0;
    let y_error = (sq(first_error) + 1.0 / 8.0).sqrt();
    let round_to = |v: f64, step: f64| ((v + step / 2.0) / step).floor() * step;
    for step in [100.0, 10.0] {
        let (round_x, round_y) = (round_to(x, step), round_to(y, step));
        if (round_x - x).abs() < x_error && (round_y - y).abs() < y_error {
            return rounded((round_x, round_y));
        }
    }
    rounded((x, y))
}

/// The angle in degrees that KiCad turns by from `start` to `end` about
/// `centre`: more than nothing, and a whole turn between a point and itself.
pub fn sweep(centre: Point, start: Point, end: Point) -> f64 {
    let from = heading(sub(start, centre));
    let mut to = heading(sub(end, centre));
    if to == from {
        to = from + 360.0;
    }
    while to < from {
        to += 360.0;
    }
    to - from
}

/// The middle of the arc about `centre` from `start` to `end`, the way
/// KiCad turns from one to the other.
pub fn middle(centre: Point, start: Point, end: Point) -> Point {
    turned(start, centre, -sweep(centre, start, end) / 2.0)
}

/// Whether KiCad swaps the ends of the arc from `start` through `mid` to
/// `end` when it loads it, because the arc turns the other way.
pub fn reversed(start: Point, mid: Point, end: Point) -> bool {
    // Three points in a line are on no circle.
    if cross(sub(mid, start), sub(end, start)) == 0 {
        return false;
    }
    let centre = arc_centre(start, mid, end);
    let turning = middle(centre, start, end);
    let apart = |a: Point, b: Point| {
        let (x, y) = float(sub(a, b));
        x * x + y * y
    };
    apart(turning, mid) > apart(turning, centre)
}
