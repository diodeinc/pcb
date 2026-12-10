//! Standard symbols (ODB++Design 8.1, Appendix A) as images centred on their
//! origin, in millimetres.
//!
//! Angles in symbol names (thermal gaps, moire lines) run counter-clockwise
//! from +x, as the appendix's angle diagrams draw them and Genesis-derived
//! viewers render them. Shapes with gaps are built as the exact remaining
//! copper, with arcs, falling back to a polygon boolean only when the gaps
//! cut the ring in a way the analytic pieces do not describe.

use std::f64::consts::{FRAC_1_SQRT_2, PI, TAU};

use pcb_ir::dialects::artwork::{Aperture, ApertureShape};
use pcb_ir::geom::{
    Affine2, Arc, ContourBuf, ContourSet, FillRule, Mirror, PathCmd, Point, Segment, StrokeStyle,
    path::stroke_to_fill, shapes,
};

use crate::symbol::{SymbolName, classify};
use crate::text;

/// A standard symbol's image, centred on its origin, in millimetres.
#[derive(Debug, Clone, PartialEq)]
pub enum StandardImage {
    /// Exactly an artwork aperture.
    Aperture(Aperture),
    /// A filled region, read with the given fill rule.
    Region(Vec<ContourBuf>, FillRule),
    /// Draws nothing, as `null`.
    Empty,
}

/// The image of standard symbol `name`, given without its unit suffix, where
/// one symbol unit is `unit_mm` millimetres (0.001 for microns, 0.0254 for
/// mils). `None` when `name` is not a standard symbol, an error when its
/// parameters do not fit it.
pub fn standard_image(name: &str, unit_mm: f64) -> Option<Result<StandardImage, String>> {
    let prefix = match classify(name) {
        SymbolName::User(_) => return None,
        SymbolName::MalformedStandard { reason, .. } => {
            return Some(Err(format!("standard symbol `{name}`: {reason}")));
        }
        SymbolName::Standard { prefix } => prefix,
    };
    let params = Params::parse(&name[prefix.len()..], unit_mm);
    Some(image(prefix, &params).map_err(|reason| format!("standard symbol `{name}`: {reason}")))
}

/// Parameters of a name `classify` accepted.
struct Params<'a> {
    tokens: [&'a str; 9],
    len: usize,
    unit: f64,
}

impl<'a> Params<'a> {
    fn parse(rest: &'a str, unit: f64) -> Self {
        let mut tokens = [""; 9];
        let mut len = 0;
        for tok in rest.split('x') {
            if len < tokens.len() {
                tokens[len] = tok;
                len += 1;
            }
        }
        Self { tokens, len, unit }
    }

    fn get(&self, i: usize) -> Option<&'a str> {
        (i < self.len).then(|| self.tokens[i])
    }

    fn num(&self, i: usize) -> f64 {
        self.get(i)
            .and_then(|t| {
                text::number(
                    t.strip_prefix("ra")
                        .or_else(|| t.strip_prefix("ro"))
                        .unwrap_or(t),
                )
            })
            .unwrap_or(0.0)
    }

    /// Size parameter `i` in millimetres, zero when absent.
    fn mm(&self, i: usize) -> f64 {
        self.num(i) * self.unit
    }

    fn count(&self, i: usize) -> usize {
        self.num(i) as usize
    }

    /// `r<rad>` or `c<rad>` at `i` with its corner digits at `i + 1`:
    /// (radius, chamfered, mask with bit `k - 1` for corner `k`).
    fn corners(&self, i: usize) -> Option<(f64, bool, u8)> {
        let token = self.get(i)?;
        let radius = text::number(&token[1..])? * self.unit;
        let mask = self.get(i + 1).map_or(ALL, |digits| {
            digits.bytes().fold(0, |mask, b| mask | 1 << (b - b'1'))
        });
        Some((radius, token.starts_with('c'), mask))
    }
}

const ALL: u8 = 0b1111;

fn image(prefix: &str, p: &Params) -> Result<StandardImage, String> {
    use ApertureShape::*;
    let m = |i| p.mm(i);
    let (w, h) = (m(0), m(1));
    Ok(match prefix {
        "null" => StandardImage::Empty,
        // A drill wheel's hole draws as its diameter.
        "r" | "hole" => aperture(Circle { diameter: w }),
        "s" => aperture(Rectangle {
            width: w,
            height: w,
        }),
        "rect" => match p.corners(2) {
            Some((r, false, ALL)) if r > 0.0 => aperture(RoundRect {
                width: w,
                height: h,
                radius: r,
            }),
            Some((r, chamfer, mask)) if r > 0.0 => {
                fill(vec![corner_rect(w, h, r, chamfer, mask)], FillRule::NonZero)
            }
            _ => aperture(Rectangle {
                width: w,
                height: h,
            }),
        },
        "oval" if w == h => aperture(Circle { diameter: w }),
        "oval" => aperture(Obround {
            width: w,
            height: h,
        }),
        "el" if w == h => aperture(Circle { diameter: w }),
        "el" => fill(
            shapes::ellipse(w, h).into_iter().collect(),
            FillRule::NonZero,
        ),
        "di" if w == h => aperture(Polygon {
            diameter: w,
            vertices: 4,
            rotation_degrees: 0.0,
        }),
        "di" => polygon(&[
            (w / 2.0, 0.0),
            (0.0, h / 2.0),
            (-w / 2.0, 0.0),
            (0.0, -h / 2.0),
        ]),
        // The corner size runs from the bounding box corner to each vertex.
        "oct" => fill(vec![corner_rect(w, h, m(2), true, ALL)], FillRule::NonZero),
        "donut_r" => StandardImage::Aperture(Aperture {
            shape: Circle { diameter: w },
            hole_diameter: h,
        }),
        "donut_s" => {
            let (outer, hole) = rect_ring(w, w, (w - h) / 2.0, p.corners(2));
            donut(Some(outer), hole)
        }
        "donut_sr" => donut(shapes::rect(w, w), shapes::circle(h)),
        "donut_rc" => {
            let (outer, inner) = rect_ring(w, h, m(2), p.corners(3));
            donut(Some(outer), inner)
        }
        "donut_o" => {
            let lw = m(2);
            donut(
                shapes::obround(w, h),
                shapes::obround(w - 2.0 * lw, h - 2.0 * lw),
            )
        }
        "hex_l" | "hex_s" => {
            let r = m(2);
            let (x, y) = (w / 2.0, h / 2.0);
            if prefix == "hex_l" && r > x || prefix == "hex_s" && r > y {
                return Err(format!("corner size {} exceeds half the hexagon", p.num(2)));
            }
            if prefix == "hex_l" {
                polygon(&[
                    (x, 0.0),
                    (x - r, y),
                    (r - x, y),
                    (-x, 0.0),
                    (r - x, -y),
                    (x - r, -y),
                ])
            } else {
                polygon(&[
                    (x, r - y),
                    (x, y - r),
                    (0.0, y),
                    (-x, y - r),
                    (-x, r - y),
                    (0.0, -y),
                ])
            }
        }
        // Butterflies fill the upper left and lower right quarters.
        "bfr" => {
            let r = w / 2.0;
            let quarter = |s: f64| {
                ContourBuf::new(vec![
                    PathCmd::move_to(Point::ZERO),
                    PathCmd::line_to(Point::new(0.0, s * r)),
                    PathCmd::arc_to(Point::new(-s * r, 0.0), Point::ZERO, false),
                    PathCmd::close(),
                ])
            };
            fill(vec![quarter(1.0), quarter(-1.0)], FillRule::NonZero)
        }
        "bfs" => {
            let s = w / 2.0;
            fill(
                vec![boxed(-s, 0.0, 0.0, s), boxed(0.0, -s, s, 0.0)],
                FillRule::NonZero,
            )
        }
        "tri" => polygon(&[(-w / 2.0, -h / 2.0), (w / 2.0, -h / 2.0), (0.0, h / 2.0)]),
        // The round end is on the long axis: right when wider, else on top
        // (the appendix only draws the wide case).
        "oval_h" => {
            let (x, y) = (w / 2.0, h / 2.0);
            let outline = if w > h {
                Pen::new(Point::new(-x, -y))
                    .line(Point::new(x - y, -y))
                    .arc(Point::new(x - y, y), Point::new(x - y, 0.0), false)
                    .line(Point::new(-x, y))
            } else {
                Pen::new(Point::new(-x, -y))
                    .line(Point::new(x, -y))
                    .line(Point::new(x, y - x))
                    .arc(Point::new(-x, y - x), Point::new(0.0, y - x), false)
            };
            fill(vec![outline.close()], FillRule::NonZero)
        }
        "moire" => moire(m(0), m(1), p.count(2), m(3), m(4), p.num(5)),
        "hplate" | "rhplate" => {
            let c = m(2);
            if c > w {
                return Err(format!("cut {} exceeds width {}", p.num(2), p.num(0)));
            }
            let (x, y) = (w / 2.0, h / 2.0);
            let points = if prefix == "hplate" {
                [(-x, -y), (x - c, -y), (x, 0.0), (x - c, y), (-x, y)]
            } else {
                [(-x, -y), (x, -y), (x - c, 0.0), (x, y), (-x, y)]
            };
            fill(vec![plate(&points, m(3), m(4))?], FillRule::NonZero)
        }
        "fhplate" => {
            let (vc, hc) = (m(2), m(3));
            if hc > w || 2.0 * vc > h {
                return Err("cuts exceed the plate".into());
            }
            let (x, y) = (w / 2.0, h / 2.0);
            let points = [
                (-x, -y),
                (x - hc, -y),
                (x, vc - y),
                (x, y - vc),
                (x - hc, y),
                (-x, y),
            ];
            fill(vec![plate(&points, m(4), m(5))?], FillRule::NonZero)
        }
        "radhplate" => radhplate(w, h, m(2), m(3))?,
        "dshape" => dshape(w, h, m(2), m(3))?,
        "cross" => {
            let style = p.tokens[6];
            let ra = match text::number(&style[1..]) {
                Some(ra) => ra * p.unit,
                None => m(7),
            };
            let cross = Cross {
                round: style.starts_with('r'),
                ra,
            };
            cross.cross(w, h, m(2), m(3), p.num(4), p.num(5))?
        }
        "dogbone" => {
            let cross = Cross {
                round: p.tokens[5] == "r",
                ra: m(6),
            };
            cross.dogbone(w, h, m(2), m(3), p.num(4))?
        }
        "dpack" => dpack(w, h, m(2), m(3), p.count(4), p.count(5), m(6))?,
        _ => thermal(prefix, p)?,
    })
}

fn aperture(shape: ApertureShape) -> StandardImage {
    StandardImage::Aperture(Aperture::solid(shape))
}

fn fill(contours: Vec<ContourBuf>, rule: FillRule) -> StandardImage {
    if contours.is_empty() {
        StandardImage::Empty
    } else {
        StandardImage::Region(contours, rule)
    }
}

fn donut(outer: Option<ContourBuf>, hole: Option<ContourBuf>) -> StandardImage {
    fill(outer.into_iter().chain(hole).collect(), FillRule::EvenOdd)
}

/// Outer and inner contours of a `w` × `h` rectangular ring with wall width
/// `lw` and optional rounded corners. Inner corners keep the wall width round
/// the bends.
fn rect_ring(
    w: f64,
    h: f64,
    lw: f64,
    corners: Option<(f64, bool, u8)>,
) -> (ContourBuf, Option<ContourBuf>) {
    let (r, _, mask) = corners.unwrap_or((0.0, false, ALL));
    let outer = corner_rect(w, h, r, false, mask);
    let (iw, ih) = (w - 2.0 * lw, h - 2.0 * lw);
    let inner = (iw > 0.0 && ih > 0.0).then(|| corner_rect(iw, ih, (r - lw).max(0.0), false, mask));
    (outer, inner)
}

fn polygon(points: &[(f64, f64)]) -> StandardImage {
    fill(
        vec![plate(points, 0.0, 0.0).expect("polygon vertices")],
        FillRule::NonZero,
    )
}

/// The box with corners `(x0, y0)` and `(x1, y1)`, counter-clockwise.
fn boxed(x0: f64, y0: f64, x1: f64, y1: f64) -> ContourBuf {
    let (x0, x1, y0, y1) = (x0.min(x1), x0.max(x1), y0.min(y1), y0.max(y1));
    shapes::closed_polygon(vec![
        Point::new(x0, y0),
        Point::new(x1, y0),
        Point::new(x1, y1),
        Point::new(x0, y1),
    ])
    .expect("four corners")
}

/// A contour drawn a command at a time; commands that would not move are
/// dropped, so a zero radius or length leaves no degenerate segment.
struct Pen {
    cmds: Vec<PathCmd>,
    at: Point,
}

impl Pen {
    fn new(at: Point) -> Self {
        Self {
            cmds: vec![PathCmd::move_to(at)],
            at,
        }
    }

    fn push(mut self, to: Point, cmd: PathCmd) -> Self {
        if to.distance_to(self.at) > 1e-12 {
            self.cmds.push(cmd);
            self.at = to;
        }
        self
    }

    fn line(self, to: Point) -> Self {
        self.push(to, PathCmd::line_to(to))
    }

    fn arc(self, to: Point, center: Point, clockwise: bool) -> Self {
        self.push(to, PathCmd::arc_to(to, center, clockwise))
    }

    /// Follow `path` from its start, or backwards from its end.
    fn path(mut self, path: &[Segment], reverse: bool) -> Self {
        let mut add = |s: &Segment| {
            let to = if reverse { s.start() } else { s.end() };
            self.cmds.push(s.to_path_cmd(reverse));
            self.at = to;
        };
        if reverse {
            path.iter().rev().for_each(&mut add);
        } else {
            path.iter().for_each(&mut add);
        }
        self
    }

    fn close(mut self) -> ContourBuf {
        self.cmds.push(PathCmd::close());
        ContourBuf::new(self.cmds)
    }
}

fn left(d: Point) -> Point {
    Point::new(-d.y, d.x)
}

fn cross(a: Point, b: Point) -> f64 {
    a.x * b.y - a.y * b.x
}

fn dot(a: Point, b: Point) -> f64 {
    a.x * b.x + a.y * b.y
}

fn unit(v: Point) -> Point {
    v / v.length()
}

fn direction(degrees: f64) -> Point {
    let a = degrees.to_radians();
    Point::new(a.cos(), a.sin())
}

/// Counter-clockwise turn from angle `from` to angle `to`, in `[0, 2π)`,
/// with a hair below 2π read as no turn.
fn ccw(from: f64, to: f64) -> f64 {
    let t = (to - from).rem_euclid(TAU);
    if t > TAU - 1e-9 { 0.0 } else { t }
}

/// Counter-clockwise turn from angle `from` to the polar angle of `p`.
fn turn(from: f64, p: Point) -> f64 {
    ccw(from, p.angle_from(Point::ZERO))
}

/// A `w` by `h` rectangle, counter-clockwise, with the corners in `mask`
/// rounded, or chamfered, by `r`. Bit `k - 1` selects ODB++ corner `k`;
/// corners count counter-clockwise from the top right (1 top right, 2 top
/// left, 3 bottom left, 4 bottom right).
fn corner_rect(w: f64, h: f64, r: f64, chamfer: bool, mask: u8) -> ContourBuf {
    if r <= 0.0 || mask == 0 {
        return shapes::rect(w, h).expect("positive rectangle");
    }
    let (x, y) = (w / 2.0, h / 2.0);
    let (up, down) = (Point::new(0.0, 1.0), Point::new(0.0, -1.0));
    let (rightward, leftward) = (Point::new(1.0, 0.0), Point::new(-1.0, 0.0));
    // Each corner with the directions the outline arrives and leaves by.
    let corners = [
        (Point::new(x, y), up, leftward),
        (Point::new(-x, y), leftward, down),
        (Point::new(-x, -y), down, rightward),
        (Point::new(x, -y), rightward, up),
    ];
    let mut pen: Option<Pen> = None;
    for (k, (corner, arrive, leave)) in corners.into_iter().enumerate() {
        let r = if mask & 1 << k != 0 { r } else { 0.0 };
        let (from, to) = (corner - arrive * r, corner + leave * r);
        let at = match pen.take() {
            None => Pen::new(from),
            Some(pen) => pen.line(from),
        };
        pen = Some(match chamfer {
            true => at.line(to),
            false => at.arc(to, from + leave * r, false),
        });
    }
    pen.expect("four corners").close()
}

/// The polygon through `points`, counter-clockwise, with each corner of at
/// most a right angle rounded by `ra` and every other corner by `ro`, a
/// reflex one from outside. Two fillets may share a side in unequal amounts.
fn plate(points: &[(f64, f64)], ra: f64, ro: f64) -> Result<ContourBuf, String> {
    let mut pts: Vec<Point> = points.iter().map(|&(x, y)| Point::new(x, y)).collect();
    pts.dedup_by(|a, b| a.distance_to(*b) < 1e-12);
    if pts.len() > 1 && pts[0].distance_to(pts[pts.len() - 1]) < 1e-12 {
        pts.pop();
    }
    if ra == 0.0 && ro == 0.0 {
        return shapes::closed_polygon(pts).ok_or_else(|| "empty plate".into());
    }
    let n = pts.len();
    let mut pen: Option<Pen> = None;
    let mut first = 0.0;
    let mut previous = 0.0;
    for i in 0..n {
        let (prev, p, next) = (pts[(i + n - 1) % n], pts[i], pts[(i + 1) % n]);
        let (u1, u2) = (unit(p - prev), unit(next - p));
        let bend = cross(u1, u2).atan2(dot(u1, u2));
        let r = if bend >= PI / 2.0 - 1e-9 { ra } else { ro };
        let tan = (bend.abs() / 2.0).tan();
        let t = r * tan;
        if i == 0 {
            first = t;
        } else if previous + t > p.distance_to(prev) + 1e-12 {
            return Err("plate corner radii overlap".into());
        }
        previous = t;
        let (from, to) = (p - u1 * t, p + u2 * t);
        let at = match pen.take() {
            None => Pen::new(from),
            Some(pen) => pen.line(from),
        };
        pen = Some(if t > 0.0 {
            at.arc(to, from + left(u1) * (bend.signum() * t / tan), bend < 0.0)
        } else {
            at
        });
    }
    if previous + first > pts[n - 1].distance_to(pts[0]) + 1e-12 {
        return Err("plate corner radii overlap".into());
    }
    Ok(pen.expect("a polygon").close())
}

fn radhplate(w: f64, h: f64, ms: f64, ra: f64) -> Result<StandardImage, String> {
    let (x, y, b) = (w / 2.0, h / 2.0, ms / 2.0);
    // The right edge consists of three tangent semicircles. The two
    // outward lobes split the height left by the middle notch (p. 198).
    let lobe = (y - b) / 2.0;
    let axis = x - lobe;
    if lobe <= 0.0 || lobe + b > w || ra > y || ra + lobe > w {
        return Err("middle curve does not fit the plate".into());
    }
    let outline = Pen::new(Point::new(ra - x, -y))
        .line(Point::new(axis, -y))
        .arc(Point::new(axis, -b), Point::new(axis, -b - lobe), false)
        .arc(Point::new(axis, b), Point::new(axis, 0.0), true)
        .arc(Point::new(axis, y), Point::new(axis, b + lobe), false)
        .line(Point::new(ra - x, y))
        .arc(Point::new(-x, y - ra), Point::new(ra - x, y - ra), false)
        .line(Point::new(-x, ra - y))
        .arc(Point::new(ra - x, -y), Point::new(ra - x, ra - y), false)
        .close();
    Ok(fill(vec![outline], FillRule::NonZero))
}

/// The right side bulges by `relief` in one arc through the ends of the top
/// and bottom sides; `ra` rounds the left corners.
fn dshape(w: f64, h: f64, relief: f64, ra: f64) -> Result<StandardImage, String> {
    let (x, y) = (w / 2.0, h / 2.0);
    if relief > w {
        return Err(format!("relief exceeds width {w}"));
    }
    let pen = Pen::new(Point::new(ra - x, -y)).line(Point::new(x - relief, -y));
    let pen = if relief > 0.0 {
        let radius = (relief * relief + y * y) / (2.0 * relief);
        pen.arc(
            Point::new(x - relief, y),
            Point::new(x - radius, 0.0),
            false,
        )
    } else {
        pen.line(Point::new(x, y))
    };
    let outline = pen
        .line(Point::new(ra - x, y))
        .arc(Point::new(-x, y - ra), Point::new(ra - x, y - ra), false)
        .line(Point::new(-x, ra - y))
        .arc(Point::new(ra - x, -y), Point::new(ra - x, ra - y), false)
        .close();
    Ok(fill(vec![outline], FillRule::NonZero))
}

/// Line segments of the stencil cross and dogbone: round or square ends,
/// inside corners rounded by `ra`.
struct Cross {
    round: bool,
    ra: f64,
}

impl Cross {
    /// A bar of width `width` whose full extent, ends included, runs from
    /// `from` to `to`.
    fn bar(&self, from: Point, to: Point, width: f64) -> Option<ContourBuf> {
        let len = from.distance_to(to);
        let shape = if self.round {
            shapes::obround(len.max(width), width)
        } else {
            shapes::rect(len, width)
        }?;
        let angle = (to - from).angle_from(Point::ZERO).to_degrees();
        Some(shape.transformed(Affine2::placement(
            from.midpoint(to),
            angle,
            Mirror::NONE,
            1.0,
        )))
    }

    /// The material filling the inside corner at `k` between an edge running
    /// along `sx` in x and one running along `sy` in y, where `room_x` and
    /// `room_y` of straight edge are left.
    fn fillet(&self, k: Point, sx: f64, sy: f64, room_x: f64, room_y: f64) -> Option<ContourBuf> {
        let r = self.ra.min(room_x).min(room_y);
        (r > 0.0).then(|| {
            let px = k + Point::new(sx * r, 0.0);
            let py = k + Point::new(0.0, sy * r);
            let (first, second) = if sx * sy > 0.0 { (px, py) } else { (py, px) };
            ContourBuf::new(vec![
                PathCmd::move_to(k),
                PathCmd::line_to(first),
                PathCmd::arc_to(second, k + Point::new(sx * r, sy * r), true),
                PathCmd::close(),
            ])
        })
    }

    /// Straight-edge room a horizontal bar `hs` wide across `w` leaves
    /// beyond `x` towards `sx`.
    fn room(&self, w: f64, hs: f64, sx: f64, x: f64) -> f64 {
        w / 2.0 - if self.round { hs / 2.0 } else { 0.0 } - sx * x
    }

    /// Cross points are percentages of the travel that keeps the crossing
    /// line inside the symbol, from the left and from the bottom. A round
    /// line's end cap that stops short of the cross point is filled to it
    /// (the appendix's "indentation is ignored").
    fn cross(
        &self,
        w: f64,
        h: f64,
        hs: f64,
        vs: f64,
        hc: f64,
        vc: f64,
    ) -> Result<StandardImage, String> {
        if hs >= h || vs >= w {
            return Err("line widths must be less than the sides".into());
        }
        let x = -w / 2.0 + vs / 2.0 + hc / 100.0 * (w - vs);
        let y = -h / 2.0 + hs / 2.0 + vc / 100.0 * (h - hs);
        let mut parts: Vec<ContourBuf> = self
            .bar(Point::new(-w / 2.0, y), Point::new(w / 2.0, y), hs)
            .into_iter()
            .collect();
        parts.extend(self.bar(Point::new(x, -h / 2.0), Point::new(x, h / 2.0), vs));
        if self.round {
            let (ex, ey) = (w / 2.0 - hs / 2.0, h / 2.0 - vs / 2.0);
            if x.abs() > ex {
                parts.push(boxed(ex.copysign(x), y - hs / 2.0, x, y + hs / 2.0));
            }
            if y.abs() > ey {
                parts.push(boxed(x - vs / 2.0, ey.copysign(y), x + vs / 2.0, y));
            }
        }
        for (sx, sy) in [(1.0, 1.0), (-1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)] {
            let k = Point::new(x + sx * vs / 2.0, y + sy * hs / 2.0);
            let room_x = self.room(w, hs, sx, k.x);
            let room_y = self.room(h, vs, sy, k.y);
            parts.extend(self.fillet(k, sx, sy, room_x, room_y));
        }
        Ok(fill(parts, FillRule::NonZero))
    }

    /// Top and bottom bars joined by a vertical one at `hc` percent of its
    /// travel from the left.
    fn dogbone(&self, w: f64, h: f64, hs: f64, vs: f64, hc: f64) -> Result<StandardImage, String> {
        if 2.0 * hs >= h || vs >= w {
            return Err("line widths must be less than the sides".into());
        }
        let x = -w / 2.0 + vs / 2.0 + hc / 100.0 * (w - vs);
        let yb = h / 2.0 - hs / 2.0;
        let mut parts = vec![boxed(x - vs / 2.0, -yb, x + vs / 2.0, yb)];
        for sy in [1.0, -1.0] {
            let y = sy * yb;
            parts.extend(self.bar(Point::new(-w / 2.0, y), Point::new(w / 2.0, y), hs));
            let ex = w / 2.0 - hs / 2.0;
            if self.round && x.abs() > ex {
                parts.push(boxed(ex.copysign(x), y - hs / 2.0, x, y + hs / 2.0));
            }
            for sx in [1.0, -1.0] {
                let k = Point::new(x + sx * vs / 2.0, sy * (h / 2.0 - hs));
                let room_x = self.room(w, hs, sx, k.x);
                parts.extend(self.fillet(k, sx, -sy, room_x, h / 2.0 - hs));
            }
        }
        Ok(fill(parts, FillRule::NonZero))
    }
}

/// `hn` by `vn` pads filling `w` by `h` with gaps `hg` and `vg`.
fn dpack(
    w: f64,
    h: f64,
    hg: f64,
    vg: f64,
    hn: usize,
    vn: usize,
    ra: f64,
) -> Result<StandardImage, String> {
    let pw = (w - hg * (hn - 1) as f64) / hn as f64;
    let ph = (h - vg * (vn - 1) as f64) / vn as f64;
    if pw <= 0.0 || ph <= 0.0 {
        return Err("gaps leave no room for the pads".into());
    }
    let pad = corner_rect(pw, ph, ra.min(pw / 2.0).min(ph / 2.0), false, ALL);
    let pads = (0..hn)
        .flat_map(|i| (0..vn).map(move |j| (i, j)))
        .map(|(i, j)| {
            let at = Point::new(
                (pw - w) / 2.0 + i as f64 * (pw + hg),
                (ph - h) / 2.0 + j as f64 * (ph + vg),
            );
            pad.clone().transformed(Affine2::translation(at))
        })
        .collect();
    Ok(fill(pads, FillRule::NonZero))
}

/// A dot `rw` across and `nr` rings `rw` wide, ring `i`'s inner edge at
/// `i * (rg + rw / 2)` so that `rg` runs from the middle of one ring to the
/// edge of the next, under a crosshair of two round-ended lines `ll` long
/// and `lw` wide at `la` and `la + 90` degrees. This is the image the
/// appendix's example draws.
fn moire(rw: f64, rg: f64, nr: usize, lw: f64, ll: f64, la: f64) -> StandardImage {
    let mut parts: Vec<ContourBuf> = shapes::circle(rw).into_iter().collect();
    for i in 1..=nr {
        let inner = i as f64 * (rg + rw / 2.0);
        parts.extend(shapes::circle(2.0 * (inner + rw)));
        parts.extend(
            shapes::circle(2.0 * inner)
                .map(|c| c.transformed(Affine2::placement(Point::ZERO, 0.0, Mirror::X, 1.0))),
        );
    }
    if lw > 0.0 {
        for angle in [la, la + 90.0] {
            parts.extend(
                shapes::obround(ll + lw, lw).map(|c| {
                    c.transformed(Affine2::placement(Point::ZERO, angle, Mirror::NONE, 1.0))
                }),
            );
        }
    }
    fill(parts, FillRule::NonZero)
}

/// A cut: the half-strip a thermal gap clears starts at `.0` and runs along
/// unit direction `.1`.
type Cut = (Point, Point);

/// Parameters along the line through `at` in unit direction `dir` where it
/// first and last crosses `outline`.
fn crossings(outline: &[Segment], at: Point, dir: Point) -> Option<(f64, f64)> {
    let mut span: Option<(f64, f64)> = None;
    let mut add = |t: f64| span = Some(span.map_or((t, t), |(lo, hi)| (lo.min(t), hi.max(t))));
    for segment in outline {
        match *segment {
            Segment::Line { start, end } => {
                let e = end - start;
                let den = cross(dir, e);
                if den.abs() <= 1e-12 * e.length() {
                    continue;
                }
                let w = start - at;
                if (-1e-9..=1.0 + 1e-9).contains(&(cross(w, dir) / den)) {
                    add(cross(w, e) / den);
                }
            }
            Segment::Arc(arc) => {
                let w = at - arc.center;
                let b = dot(dir, w);
                let disc = b * b - (dot(w, w) - arc.radius().powi(2));
                if disc < 0.0 {
                    continue;
                }
                for t in [-b - disc.sqrt(), -b + disc.sqrt()] {
                    let along = turn(arc.start.angle_from(arc.center), at + dir * t - arc.center);
                    if along <= arc.sweep_radians() + 1e-9 {
                        add(t);
                    }
                }
            }
            Segment::Ellipse(_) => {}
        }
    }
    span
}

/// The stretch of a convex outline around the origin, counter-clockwise
/// from `from` to `to`, both on it.
fn sub_path(outline: &[Segment], from: Point, to: Point) -> Vec<Segment> {
    let n = outline.len();
    let start = |i: usize| outline[i].start().angle_from(Point::ZERO);
    let locate = |p: Point| {
        (0..n)
            .find(|&i| turn(start(i), p) <= turn(start(i), outline[i].end()) + 1e-12)
            .unwrap_or(0)
    };
    let part = |segment: Segment, a: Point, b: Point| match segment {
        Segment::Arc(arc) => Segment::Arc(Arc::new(a, b, arc.center, false)),
        _ => Segment::Line { start: a, end: b },
    };
    let (i, j) = (locate(from), locate(to));
    let mut path = Vec::new();
    if i == j
        && turn(from.angle_from(Point::ZERO), to)
            <= turn(from.angle_from(Point::ZERO), outline[i].end())
    {
        path.push(part(outline[i], from, to));
    } else {
        path.push(part(outline[i], from, outline[i].end()));
        let mut k = (i + 1) % n;
        while k != j {
            path.push(outline[k]);
            k = (k + 1) % n;
        }
        path.push(part(outline[j], outline[j].start(), to));
    }
    path.retain(|s| s.start().distance_to(s.end()) > 1e-12);
    path
}

/// The two ends of a stretch of outline between gaps, each with how far
/// along its gap's side line it lies.
type Stretch = [(Point, f64); 2];

/// Where the sides of the gaps, `half` either side of each cut, leave a
/// convex outline around the origin: the stretch from cut `k` to cut
/// `k + 1`, or `None` where the gaps meet and swallow it. `None` overall
/// when a cut does not end inside the outline.
fn stretches(outline: &[Segment], cuts: &[Cut], half: f64) -> Option<Vec<Option<Stretch>>> {
    let mut ends = Vec::with_capacity(cuts.len());
    for &(o, d) in cuts {
        let far = |at: Point| {
            let (lo, hi) = crossings(outline, at, d)?;
            (lo < 0.0 && hi > 0.0).then(|| (at + d * hi, hi))
        };
        let side = left(d) * half;
        ends.push((
            far(o)?.0.angle_from(Point::ZERO),
            far(o + side)?,
            far(o - side)?,
        ));
    }
    let n = ends.len();
    Some(
        (0..n)
            .map(|k| {
                let (from, a, _) = ends[k];
                let (to, _, b) = ends[(k + 1) % n];
                let sector = if n == 1 { TAU } else { ccw(from, to) };
                let (ta, tb) = (turn(from, a.0), turn(from, b.0));
                (0.0 < ta && ta < tb && tb < sector).then_some([a, b])
            })
            .collect(),
    )
}

/// The ring between convex outlines `outer` and `inner` around the origin
/// less a half-strip `gap` wide along each cut, one contour per piece:
/// outer stretch, side, inner stretch backwards, side; or, where the sides
/// meet short of the hole, outer stretch and the two sides to where they
/// meet. `None` when the cuts do not end inside the hole.
fn cut_ring(
    outer: &[Segment],
    inner: &[Segment],
    cuts: &[Cut],
    gap: f64,
) -> Option<Vec<ContourBuf>> {
    let half = gap / 2.0;
    let (outs, ins) = (stretches(outer, cuts, half)?, stretches(inner, cuts, half)?);
    let n = cuts.len();
    let mut pieces = Vec::new();
    for k in 0..n {
        let Some([(a, ta), (b, tb)]) = outs[k] else {
            continue;
        };
        let pen = Pen::new(a).path(&sub_path(outer, a, b), false);
        let pen = match ins[k] {
            Some([(ai, _), (bi, _)]) => pen.line(bi).path(&sub_path(inner, ai, bi), true).line(ai),
            None => {
                let ((o1, d1), (o2, d2)) = (cuts[k], cuts[(k + 1) % n]);
                let (at1, at2) = (o1 + left(d1) * half, o2 - left(d2) * half);
                let den = cross(d1, d2);
                if den.abs() < 1e-12 {
                    return None;
                }
                let t1 = cross(at2 - at1, d2) / den;
                let x = at1 + d1 * t1;
                let t2 = dot(x - at2, d2);
                let beyond_hole = |at: Point, d: Point, t: f64| {
                    crossings(inner, at, d).is_some_and(|(_, hi)| hi <= t + 1e-12)
                };
                if t1 >= ta || t2 >= tb || !beyond_hole(at1, d1, t1) || !beyond_hole(at2, d2, t2) {
                    return None;
                }
                pen.line(x)
            }
        };
        pieces.push(pen.close());
    }
    Some(pieces)
}

/// The convex closed `centre` line, counter-clockwise around the origin,
/// stroked `width` wide with round ends where it stops `reach` short of
/// each cut's axis (overlapping at joins, read non-zero). `None` when the
/// cuts do not end inside the centre line.
fn round_pieces(
    centre: &[Segment],
    cuts: &[Cut],
    reach: f64,
    width: f64,
) -> Option<Vec<ContourBuf>> {
    let runs: Vec<ContourBuf> = stretches(centre, cuts, reach)?
        .into_iter()
        .flatten()
        .filter_map(|[(a, _), (b, _)]| {
            let segs = sub_path(centre, a, b);
            let first = segs.first()?;
            let mut cmds = Vec::with_capacity(segs.len() + 1);
            cmds.push(PathCmd::move_to(first.start()));
            cmds.extend(segs.into_iter().map(|s| s.to_path_cmd(false)));
            Some(ContourBuf::new(cmds))
        })
        .collect();
    Some(
        stroke_to_fill(
            &runs,
            StrokeStyle::round(width),
            super::composition_resolution().accuracy,
        )
        .ok()
        .flatten()
        .unwrap_or_default(),
    )
}

/// The image of thermal `prefix`. Its parameters start
/// `<size>x<size>x<angle>x<spokes>x<gap>`; the gaps are centred on rays at
/// `angle + k * 360 / spokes` degrees counter-clockwise.
fn thermal(prefix: &str, p: &Params) -> Result<StandardImage, String> {
    let m = |i| p.mm(i);
    let (od, id) = (m(0), m(1));
    let (w, h, lw) = (m(0), m(1), m(5));
    let (angle, spokes, gap) = (p.num(2), p.count(3), m(4));
    let rays: Vec<Point> = (0..spokes)
        .map(|k| direction(angle + 360.0 * k as f64 / spokes as f64))
        .collect();
    let from_origin: Vec<Cut> = rays.iter().map(|&d| (Point::ZERO, d)).collect();
    let corner = |d: Point| (d.x.abs() - d.y.abs()).abs() < 1e-9;
    match prefix {
        // Rounded ends: copper arcs whose end caps clear each gap's axis by
        // half the gap, so the gap is the space between neighbouring caps.
        "thr" => round(
            shapes::circle((od + id) / 2.0),
            &from_origin,
            gap,
            (od - id) / 2.0,
        ),
        "s_thr" => round(
            shapes::rect((od + id) / 2.0, (od + id) / 2.0),
            &from_origin,
            gap,
            (od - id) / 2.0,
        ),
        "oblong_ths" if p.tokens[6] == "r" => {
            round(shapes::obround(w - lw, h - lw), &from_origin, gap, lw)
        }
        "ths" => cut(shapes::circle(od), shapes::circle(id), &from_origin, gap),
        "sr_ths" => cut(shapes::rect(od, od), shapes::circle(id), &from_origin, gap),
        "s_ths" => {
            let (outer, hole) = rect_ring(od, od, (od - id) / 2.0, p.corners(5));
            cut(Some(outer), hole, &from_origin, gap)
        }
        "o_ths" | "oblong_ths" => cut(
            shapes::obround(w, h),
            shapes::obround(w - 2.0 * lw, h - 2.0 * lw),
            &from_origin,
            gap,
        ),
        // A gap towards a corner runs through it, at 45 degrees from the
        // middle of the nearer end of the long side.
        "rc_ths" => {
            let shift = |d: Point| match (corner(d), w > h) {
                (false, _) => Point::ZERO,
                (true, true) => Point::new(((w - h) / 2.0).copysign(d.x), 0.0),
                (true, false) => Point::new(0.0, ((h - w) / 2.0).copysign(d.y)),
            };
            let cuts: Vec<Cut> = rays.iter().map(|&d| (shift(d), d)).collect();
            let (outer, inner) = rect_ring(w, h, lw, p.corners(6));
            cut(Some(outer), inner, &cuts, gap)
        }
        // Open corners: a gap towards a corner takes out the corner square
        // that leaves `gap` between the ends of the sides; others cut from
        // the middle.
        "s_tho" | "rc_tho" => {
            let (w, h, a) = match prefix {
                "s_tho" => (od, od, (od - id) / 2.0),
                _ => (w, h, lw),
            };
            let t = gap * FRAC_1_SQRT_2 + a;
            let reach = w + h;
            let cutters = rays
                .iter()
                .filter_map(|&d| match corner(d) {
                    true => {
                        let (x, y) = ((w / 2.0).copysign(d.x), (h / 2.0).copysign(d.y));
                        Some(boxed(
                            x - t.copysign(d.x),
                            y - t.copysign(d.y),
                            x + d.x * t,
                            y + d.y * t,
                        ))
                    }
                    false => (gap > 0.0).then(|| strip((Point::ZERO, d), gap, reach)),
                })
                .collect::<Vec<_>>();
            let mut ring = vec![shapes::rect(w, h).ok_or("no outline")?];
            ring.extend(shapes::rect(w - 2.0 * a, h - 2.0 * a));
            ring_less(&ring, &cutters)
        }
        _ => unreachable!("every standard prefix has an image"),
    }
}

fn round(
    centre: Option<ContourBuf>,
    cuts: &[Cut],
    gap: f64,
    width: f64,
) -> Result<StandardImage, String> {
    let centre: Vec<Segment> = centre.ok_or("no centre line")?.segments().collect();
    round_pieces(&centre, cuts, (gap + width) / 2.0, width)
        .map(|pieces| fill(pieces, FillRule::NonZero))
        .ok_or_else(|| "gap too wide for the ring".into())
}

fn cut(
    outer: Option<ContourBuf>,
    inner: Option<ContourBuf>,
    cuts: &[Cut],
    gap: f64,
) -> Result<StandardImage, String> {
    let outer = outer.ok_or("no outline")?;
    if cuts.is_empty() || gap == 0.0 {
        return Ok(donut(Some(outer), inner));
    }
    let segments = |c: &ContourBuf| c.segments().collect::<Vec<_>>();
    if let Some(inner) = &inner
        && let Some(pieces) = cut_ring(&segments(&outer), &segments(inner), cuts, gap)
    {
        return Ok(fill(pieces, FillRule::NonZero));
    }
    let reach = 2.0 * (outer.bbox.width() + outer.bbox.height());
    let strips: Vec<ContourBuf> = cuts.iter().map(|&c| strip(c, gap, reach)).collect();
    ring_less(
        &[outer].into_iter().chain(inner).collect::<Vec<_>>(),
        &strips,
    )
}

/// The half-strip `width` wide that cut `c` clears, `reach` long.
fn strip((o, d): Cut, width: f64, reach: f64) -> ContourBuf {
    let n = left(d) * (width / 2.0);
    let end = o + d * reach;
    shapes::closed_polygon(vec![o - n, end - n, end + n, o + n]).expect("four corners")
}

/// The even-odd `ring` less the union of `cutters`, by polygon boolean.
fn ring_less(ring: &[ContourBuf], cutters: &[ContourBuf]) -> Result<StandardImage, String> {
    let resolution = super::composition_resolution();
    let set = |contours: &[ContourBuf], rule| {
        ContourSet::from_contours(contours, rule, resolution).map_err(|e| e.to_string())
    };
    let left = set(ring, FillRule::EvenOdd)?
        .difference(&set(cutters, FillRule::NonZero)?)
        .map_err(|e| e.to_string())?;
    Ok(fill(left.to_contours(), FillRule::EvenOdd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcb_ir::geom::{GeometryAccuracy, Resolution};

    const UM: f64 = 0.001;

    fn image(name: &str) -> StandardImage {
        standard_image(name, UM)
            .expect("standard")
            .expect("well formed")
    }

    fn set(image: &StandardImage) -> ContourSet {
        let (contours, rule) = match image {
            StandardImage::Aperture(aperture) => (aperture.contours(), FillRule::EvenOdd),
            StandardImage::Region(contours, rule) => (contours.clone(), *rule),
            StandardImage::Empty => (Vec::new(), FillRule::NonZero),
        };
        let resolution = Resolution::new(1e-9, GeometryAccuracy::new(1e-7).unwrap());
        ContourSet::from_contours(&contours, rule, resolution).unwrap()
    }

    fn area(name: &str) -> f64 {
        set(&image(name)).area()
    }

    fn close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() <= 1e-6 * expected.abs().max(1.0),
            "{actual} != {expected}"
        );
    }

    #[test]
    fn units_and_apertures() {
        let circle = |d| StandardImage::Aperture(Aperture::circle(d));
        assert_eq!(standard_image("r1000", UM), Some(Ok(circle(1.0))));
        assert_eq!(standard_image("r10", 0.0254), Some(Ok(circle(0.254))));
        assert_eq!(
            image("donut_r1000x400"),
            StandardImage::Aperture(Aperture {
                shape: ApertureShape::Circle { diameter: 1.0 },
                hole_diameter: 0.4,
            })
        );
        assert_eq!(
            image("rect1200x800xr150"),
            StandardImage::Aperture(Aperture::solid(ApertureShape::RoundRect {
                width: 1.2,
                height: 0.8,
                radius: 0.15,
            }))
        );
        assert_eq!(
            image("oval1000x500"),
            StandardImage::Aperture(Aperture::solid(ApertureShape::Obround {
                width: 1.0,
                height: 0.5,
            }))
        );
        // The hole is transparent.
        assert!(!set(&image("donut_r1000x400")).contains_point(Point::new(0.1, 0.0)));
        assert!(set(&image("donut_r1000x400")).contains_point(Point::new(0.4, 0.0)));
    }

    #[test]
    fn corner_lists_count_counter_clockwise_from_top_right() {
        // Corners 1 (top right) and 3 (bottom left) rounded.
        let rounded = set(&image("rect1000x500xr200x13"));
        let near = |x: f64, y: f64| Point::new(0.49 * x, 0.24 * y);
        assert!(!rounded.contains_point(near(1.0, 1.0)));
        assert!(rounded.contains_point(near(-1.0, 1.0)));
        assert!(!rounded.contains_point(near(-1.0, -1.0)));
        assert!(rounded.contains_point(near(1.0, -1.0)));
        close(rounded.area(), 0.5 - 2.0 * (0.04 - PI * 0.04 / 4.0));
        // A corner radius may exceed half the height when no neighbour shares it.
        close(
            area("rect1000x500xr400x2"),
            0.5 - (0.16 - PI * 0.16 / 4.0) + 0.0,
        );

        // Chamfers: all corners, then corner 2 (top left) alone.
        close(area("rect1000x500xc100"), 0.5 - 4.0 * 0.01 / 2.0);
        let chamfered = set(&image("rect1000x500xc100x2"));
        assert!(!chamfered.contains_point(near(-1.0, 1.0)));
        assert!(chamfered.contains_point(near(1.0, 1.0)));
        close(chamfered.area(), 0.5 - 0.005);
    }

    #[test]
    fn round_thermal_areas() {
        // Squared ends: the ring less four half-strips along the axes.
        let (ro, ri, a): (f64, f64, f64) = (0.5, 0.3, 0.05);
        let strip = |r: f64| a * (r * r - a * a).sqrt() + r * r * (a / r).asin();
        let ring = PI * (ro * ro - ri * ri);
        close(
            area("ths1000x600x0x4x100"),
            ring - 4.0 * (strip(ro) - strip(ri)),
        );

        // Rounded ends: arcs on the mid circle whose caps clear the gaps.
        let (rc, lw, reach) = (0.4, 0.2, (0.1 + 0.2) / 2.0);
        let sweep = TAU / 3.0 - 2.0 * f64::asin(reach / rc);
        let thr = 3.0 * (lw * rc * sweep + PI * lw * lw / 4.0);
        close(area("thr1000x600x10x3x100"), thr);
    }

    #[test]
    fn thermal_angles_run_counter_clockwise() {
        let one_spoke = set(&image("ths1000x600x30x1x100"));
        let mid = |degrees: f64| direction(degrees) * 0.4;
        assert!(!one_spoke.contains_point(mid(30.0)));
        assert!(one_spoke.contains_point(mid(-30.0)));
        assert!(one_spoke.contains_point(mid(210.0)));
    }

    #[test]
    fn open_corners_leave_the_gap_between_side_ends() {
        // Each corner square has side gap / sqrt(2) + air gap.
        let (od, id, gap) = (1.0, 0.6, 0.1);
        let (air, t) = ((od - id) / 2.0, gap * FRAC_1_SQRT_2 + (od - id) / 2.0);
        let expected = od * od - id * id - 4.0 * (t * t - (t - air) * (t - air));
        let tho = set(&image("s_tho1000x600x45x4x100"));
        assert!((tho.area() - expected).abs() < 1e-5);
        // With no inner square there is only the outer square and its cuts.
        let solid = set(&image("s_tho1000x0x45x1x100"));
        assert!(!solid.contains_point(Point::new(0.4, 0.4)));
        assert!(solid.contains_point(Point::new(-0.4, -0.4)));
    }

    #[test]
    fn stencil_plate_matches_appendix_example() {
        let shape = set(&image("radhplate500x500x150xra100"));
        assert!(!shape.contains_point(Point::new(0.12, 0.0))); // middle notch
        assert!(shape.contains_point(Point::new(0.24, 0.1625))); // upper lobe
        assert!(!shape.contains_point(Point::new(-0.24, 0.24))); // rounded left corner
        // A 150 µm fillet fits on the 200 µm edge: its neighbour is sharp.
        let plate = set(&image("hplate1000x1000x800xra150xro0"));
        assert!(!plate.contains_point(Point::new(-0.465, -0.465)));
    }

    /// The analytic pieces against the same ring less the same half-strips
    /// by polygon boolean.
    #[test]
    fn cut_rings_match_boolean() {
        let cases = [
            ("ths1000x600x0x4x100", "donut_r1000x600", 0.0f64),
            ("ths1000x200x15x12x150", "donut_r1000x200", 0.0),
            ("ths1000x600x45x1x80", "donut_r1000x600", 0.0),
            ("s_ths1000x600x45x4x100", "donut_s1000x600", 0.0),
            (
                "s_ths1000x600x0x3x100xr300x124",
                "donut_s1000x600xr300x124",
                0.0,
            ),
            ("sr_ths1000x700x45x4x100", "donut_sr1000x700", 0.0),
            ("rc_ths1600x1000x45x4x100x150", "donut_rc1600x1000x150", 0.3),
            (
                "rc_ths1000x1600x0x2x100x150xr300",
                "donut_rc1000x1600x150xr300",
                0.3,
            ),
            ("o_ths2000x1000x30x4x200x200", "donut_o2000x1000x200", 0.0),
            (
                "oblong_ths1200x800x90x2x50x100xs",
                "donut_o1200x800x100",
                0.0,
            ),
        ];
        for (thermal, ring, shift) in cases {
            let StandardImage::Region(_, FillRule::NonZero) = image(thermal) else {
                panic!("{thermal} is not analytic");
            };
            let p = Params::parse(
                thermal.trim_start_matches(|c: char| !c.is_ascii_digit()),
                UM,
            );
            let cuts: Vec<Cut> = (0..p.count(3))
                .map(|k| {
                    let d = direction(p.num(2) + 360.0 * k as f64 / p.count(3) as f64);
                    let corner = (d.x.abs() - d.y.abs()).abs() < 1e-9;
                    let o = match corner && shift > 0.0 {
                        true if p.mm(0) > p.mm(1) => Point::new(shift.copysign(d.x), 0.0),
                        true => Point::new(0.0, shift.copysign(d.y)),
                        false => Point::ZERO,
                    };
                    (o, d)
                })
                .collect();
            let strips: Vec<ContourBuf> = cuts.iter().map(|&c| strip(c, p.mm(4), 10.0)).collect();
            let expected = set(&image(ring)).difference(&set(&fill(strips, FillRule::NonZero)));
            let (got, want) = (area(thermal), expected.unwrap().area());
            assert!((got - want).abs() <= 1e-6, "{thermal}: {got} != {want}");
        }
    }

    #[test]
    fn names() {
        assert_eq!(standard_image("null7", UM), Some(Ok(StandardImage::Empty)));
        assert!(matches!(standard_image("rect100", UM), Some(Err(_))));
        assert!(matches!(
            standard_image("thr100x200x0x4x10", UM),
            Some(Err(_))
        ));
        assert_eq!(standard_image("my_pad", UM), None);
        assert_eq!(standard_image("rectangle", UM), None);
    }
}
