//! Points in nanometres, which is what KiCad keeps a board in, and the
//! arithmetic on them. Each result is rounded to a nanometre.

use std::f64::consts::PI;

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

pub fn float((x, y): Point) -> (f64, f64) {
    (x as f64, y as f64)
}

/// A point turned by `degrees` the way KiCad turns: positive is
/// anticlockwise on screen, where y grows downwards.
pub fn rotate(point: Point, degrees: f64) -> Point {
    let (sin, cos) = degrees.to_radians().sin_cos();
    let (x, y) = float(point);
    (
        (y * sin + x * cos).round() as i64,
        (y * cos - x * sin).round() as i64,
    )
}

/// `point` turned by `degrees` about `centre`.
pub fn turned(point: Point, centre: Point, degrees: f64) -> Point {
    add(rotate(sub(point, centre), degrees), centre)
}

/// The angle of the direction `(x, y)` in degrees. It is divided as KiCad
/// divides it, so that an angle written to a board has the same digits.
pub fn heading((x, y): Point) -> f64 {
    (y as f64).atan2(x as f64) / (PI / 180.0)
}

/// A vector made `length` long. One of no length stays so.
pub fn resized(vector: Point, length: i64) -> Point {
    let (x, y) = float(vector);
    let scale = match x.hypot(y) {
        0.0 => 0.0,
        whole => length as f64 / whole,
    };
    ((x * scale).round() as i64, (y * scale).round() as i64)
}

/// The middle of the arc about `centre` from `start` to `end`, the way
/// KiCad turns from one to the other. Between a point and itself that is a
/// whole turn.
pub fn middle(centre: Point, start: Point, end: Point) -> Point {
    let from = heading(sub(start, centre));
    let to = heading(sub(end, centre));
    let by = match (to - from).rem_euclid(360.0) {
        0.0 => 360.0,
        by => by,
    };
    turned(start, centre, -by / 2.0)
}

/// Whether KiCad swaps the ends of the arc from `start` through `mid` to
/// `end` when it loads it, because the arc turns the other way.
pub fn reversed(start: Point, mid: Point, end: Point) -> bool {
    cross(sub(mid, start), sub(end, start)) < 0
}
