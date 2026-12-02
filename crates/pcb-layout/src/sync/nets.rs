//! The nets KiCad gives the copper of a board when it loads it.
//!
//! KiCad joins copper that touches into clusters of pads, tracks, vias and
//! shapes, and in a cluster whose pads are all of one net gives everything
//! that net. A cluster with pads of several nets it leaves alone. A via that
//! touches nothing but the fills of zones takes the net of a fill, unless a
//! fill of its own net is among them.
//!
//! [`propagated`] is that rule for a KiCad 9 board, with copper touching
//! where its shapes overlap, but for an arc or a ring, which KiCad joins to
//! pads, vias and tracks by other rules: see [`Shape::curve_touches`]. KiCad
//! has no rule of its own in two places, and this has one: copper that joins
//! no pad and has several nets keeps them, where KiCad takes the net of the
//! item that is first in memory, and an arc is on an upright pad wherever
//! its line crosses the pad's outline, where KiCad misses some crossings. A
//! pad or via is taken as the one outline it has on every layer: layers that
//! have another shape, or only the hole, are not looked at.

use pcb_sexpr::Node;
use std::collections::{BTreeMap, BTreeSet};

use super::board::{child, child_numbers, child_text, number, tag};
use super::footprint::nm;
use super::geometry::rotate;

type Point = (f64, f64);

/// An outline grown by a radius: one point for a circle, two for a line with
/// round ends, more for a filled polygon, whose corners the radius rounds.
/// It has a point at least.
struct Shape {
    points: Vec<Point>,
    radius: f64,
    /// `(left, top, right, bottom)`.
    bbox: [f64; 4],
    form: Form,
}

/// What KiCad takes a shape for, where that decides what it touches.
#[derive(Clone, Copy, PartialEq)]
enum Form {
    /// Copper that touches what it overlaps.
    Plain,
    /// A straight line with a stroke, which a track and an oval pad are.
    Line,
    /// A pad that is a rectangle with its sides along the board's.
    Upright,
    /// A piece of an arc: two points of its line, and half its stroke.
    Arc,
    /// A piece of the line around a circle, as of an arc.
    Ring,
}

impl Shape {
    fn new(points: Vec<Point>, radius: f64) -> Self {
        let bbox = bbox(&points, radius);
        Shape {
            points,
            radius,
            bbox,
            form: Form::Plain,
        }
    }

    /// What KiCad says of whether a piece of an arc or a ring touches
    /// `other`, where it does not go by whether the two overlap:
    ///
    /// - an upright pad, only where the line of the curve crosses the pad's
    ///   outline, so not a curve that is all within the pad;
    /// - a disc, which a round pad and a via are, only where the curve
    ///   reaches its rim;
    /// - a straight line, where it reaches the line of a ring and not only
    ///   the ring's stroke.
    fn curve_touches(&self, other: &Shape) -> Option<bool> {
        let (&[a, b], Form::Arc | Form::Ring) = (&self.points[..], self.form) else {
            return None;
        };
        match (other.form, &other.points[..]) {
            (Form::Upright, corners) => {
                Some(edges(corners).any(|side| segment_distance((a, b), side) == 0.0))
            }
            (Form::Plain, &[centre]) => {
                let from = |p: Point| (p.0 - centre.0).hypot(p.1 - centre.1);
                let (near, far) = (point_segment(centre, (a, b)), from(a).max(from(b)));
                let rim = other.radius;
                Some(near - self.radius < rim && rim < far + self.radius)
            }
            (Form::Line, &[c, d]) if self.form == Form::Ring => {
                let gap = segment_distance((a, b), (c, d));
                Some(gap == 0.0 || gap < other.radius)
            }
            _ => None,
        }
    }

    /// Whether the two overlap. Shapes that only meet at their edges do not.
    fn touches(&self, other: &Shape) -> bool {
        if apart(&self.bbox, &other.bbox) {
            return false;
        }
        let curve = self.curve_touches(other);
        if let Some(touches) = curve.or_else(|| other.curve_touches(self)) {
            return touches;
        }
        if inside(self.points[0], &other.points) || inside(other.points[0], &self.points) {
            return true;
        }
        let reach = self.radius + other.radius;
        edges(&self.points).any(|s| {
            // A polygon has many sides, and few of them are near this one.
            let near = bbox(&[s.0, s.1], reach);
            let sides = edges(&other.points).filter(|t| !apart(&near, &bbox(&[t.0, t.1], 0.0)));
            let mut gaps = sides.map(|t| segment_distance(s, t));
            gaps.any(|gap| gap == 0.0 || gap < reach)
        })
    }
}

/// The copper KiCad joins into clusters.
struct Copper {
    /// Where the item starts in the board text.
    at: usize,
    net: i64,
    /// A bit for each copper layer the item is on.
    layers: u64,
    /// The box around its shapes.
    bbox: [f64; 4],
    shapes: Vec<Shape>,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A pad, and whether it counts towards the net of its cluster: one
    /// with a net that a pin gave it.
    Pad { counts: bool },
    /// A via, and whether it keeps its net wherever it is.
    Via { free: bool },
    /// A track or a shape.
    Drawn,
}

impl Copper {
    /// The copper of the item at `at` in the text, when it has any.
    fn new(at: usize, net: i64, layers: u64, shapes: Vec<Shape>, kind: Kind) -> Option<Self> {
        let boxes = shapes.iter().map(|shape| shape.bbox);
        let bbox = boxes.reduce(join).filter(|_| layers != 0)?;
        Some(Copper {
            at,
            net,
            layers,
            bbox,
            shapes,
            kind,
        })
    }

    /// Whether KiCad may give the item another net.
    fn loose(&self) -> bool {
        matches!(self.kind, Kind::Drawn | Kind::Via { free: false })
    }

    fn touches(&self, other: &Copper) -> bool {
        if self.layers & other.layers == 0 || apart(&self.bbox, &other.bbox) {
            return false;
        }
        // KiCad does not join two items that both keep their nets.
        if !self.loose() && !other.loose() && self.net != other.net {
            return false;
        }
        let mut shapes = self.shapes.iter();
        shapes.any(|a| other.shapes.iter().any(|b| a.touches(b)))
    }
}

/// One outline of a zone's fill on a layer.
struct Fill {
    net: i64,
    layer: u64,
    points: Vec<Point>,
}

/// The sides of the outline through `points`: one between two points, and
/// all the way round between more.
fn edges(points: &[Point]) -> impl Iterator<Item = (Point, Point)> + Clone + '_ {
    let count = match points.len() {
        0 => 0,
        1 | 2 => 1,
        sides => sides,
    };
    (0..count).map(|i| (points[i], points[(i + 1) % points.len()]))
}

fn cross(o: Point, a: Point, b: Point) -> f64 {
    (a.0 - o.0) * (b.1 - o.1) - (a.1 - o.1) * (b.0 - o.0)
}

fn point_segment(p: Point, (a, b): (Point, Point)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length = dx * dx + dy * dy;
    let along = match length {
        0.0 => 0.0,
        _ => (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / length).clamp(0.0, 1.0),
    };
    (p.0 - a.0 - along * dx).hypot(p.1 - a.1 - along * dy)
}

fn segment_distance(s: (Point, Point), t: (Point, Point)) -> f64 {
    let crossing = cross(t.0, t.1, s.0) * cross(t.0, t.1, s.1) < 0.0
        && cross(s.0, s.1, t.0) * cross(s.0, s.1, t.1) < 0.0;
    if crossing {
        return 0.0;
    }
    let ends = [
        point_segment(s.0, t),
        point_segment(s.1, t),
        point_segment(t.0, s),
        point_segment(t.1, s),
    ];
    ends.into_iter().fold(f64::MAX, f64::min)
}

/// Whether `p` is within the outline through `points`.
fn inside(p: Point, points: &[Point]) -> bool {
    let crossings = edges(points).filter(|(a, b)| {
        (a.1 > p.1) != (b.1 > p.1) && p.0 < a.0 + (p.1 - a.1) / (b.1 - a.1) * (b.0 - a.0)
    });
    points.len() > 2 && crossings.count() % 2 == 1
}

/// How far `p` is from the outline through `points`: nothing within it.
fn point_distance(p: Point, points: &[Point]) -> f64 {
    let sides = edges(points).map(|side| point_segment(p, side));
    match inside(p, points) {
        true => 0.0,
        false => sides.fold(f64::MAX, f64::min),
    }
}

fn bbox(points: &[Point], grow: f64) -> [f64; 4] {
    let low = |pick: fn(&Point) -> f64| points.iter().map(pick).fold(f64::MAX, f64::min) - grow;
    let high = |pick: fn(&Point) -> f64| points.iter().map(pick).fold(f64::MIN, f64::max) + grow;
    [low(|p| p.0), low(|p| p.1), high(|p| p.0), high(|p| p.1)]
}

/// Whether two boxes have nothing in common.
fn apart(a: &[f64; 4], b: &[f64; 4]) -> bool {
    a[0] > b[2] || b[0] > a[2] || a[1] > b[3] || b[1] > a[3]
}

/// The box around two boxes.
fn join(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

fn float((x, y): (i64, i64)) -> Point {
    (x as f64, y as f64)
}

/// The first two numbers of `(name x y ...)`, in nanometres.
fn xy(list: &[Node<'_>], name: &str) -> Option<(i64, i64)> {
    let numbers = child_numbers(list, name);
    Some((nm(*numbers.first()?), nm(*numbers.get(1)?)))
}

/// Half of the first number of `(name width ...)`, in nanometres.
fn half(list: &[Node<'_>], name: &str) -> f64 {
    let wide = child_numbers(list, name).first().copied();
    nm(wide.unwrap_or(0.0)) as f64 / 2.0
}

/// Points along the arc from `start` through `mid` to `end`: half a degree
/// apart at least, and nearer together where that keeps the lines between
/// them within a micrometre of the arc.
fn arc(start: Point, mid: Point, end: Point) -> Vec<Point> {
    let twice = 2.0 * cross(start, mid, end);
    let square = |p: Point| p.0 * p.0 + p.1 * p.1;
    let (a, b, c) = (square(start), square(mid), square(end));
    let centre = (
        (a * (mid.1 - end.1) + b * (end.1 - start.1) + c * (start.1 - mid.1)) / twice,
        (a * (end.0 - mid.0) + b * (start.0 - end.0) + c * (mid.0 - start.0)) / twice,
    );
    let radius = (start.0 - centre.0).hypot(start.1 - centre.1);
    // Three points in a line are on no circle.
    if !radius.is_finite() {
        return vec![start, mid, end];
    }
    let angle = |p: Point| (p.1 - centre.1).atan2(p.0 - centre.0);
    let turn = std::f64::consts::TAU;
    // The way round that passes the middle.
    let (from, by) = (angle(start), (angle(mid) - angle(start)).rem_euclid(turn));
    let to = match (angle(end) - from).rem_euclid(turn) {
        to if to >= by => to,
        to => to - turn,
    };
    let step = 2.0 * (1.0 - (1000.0 / radius).min(1.0)).acos();
    let steps = (to.abs() / step.max(turn / 720.0)).ceil().max(1.0);
    let point = |nth: f64| {
        let at = from + to * nth / steps;
        (centre.0 + radius * at.cos(), centre.1 + radius * at.sin())
    };
    (0..=steps as usize).map(|nth| point(nth as f64)).collect()
}

/// A line along `points` that reaches `radius` to either side.
fn line(points: &[Point], radius: f64) -> Vec<Shape> {
    let sides = points.windows(2).map(|ends| Shape {
        form: Form::Line,
        ..Shape::new(ends.to_vec(), radius)
    });
    sides.collect()
}

/// The line along the `points` of an arc or a ring, in pieces.
fn curve(points: &[Point], radius: f64, form: Form) -> Vec<Shape> {
    let pieces = line(points, radius).into_iter();
    pieces.map(|piece| Shape { form, ..piece }).collect()
}

/// The copper a shape draws: `gr_line`, `gr_rect`, `gr_circle`, `gr_arc`,
/// `gr_poly` or `gr_curve`, with its points put on the board by `place`.
fn graphic(shape: &Node<'_>, place: &dyn Fn((i64, i64)) -> Point) -> Vec<Shape> {
    let list = shape.as_list().unwrap_or_default();
    let at = |names: &[&str]| -> Vec<Point> {
        let points = names.iter().filter_map(|name| xy(list, name));
        points.map(place).collect()
    };
    let stroke = child(list, "stroke").and_then(|stroke| stroke.as_list());
    let radius = half(stroke.unwrap_or(list), "width");
    let filled = matches!(child_text(list, "fill"), Some("yes" | "solid"));
    // What `points` go around when the shape is filled, and the line around
    // it when it is not.
    let closed = |mut points: Vec<Point>| match filled {
        true if points.is_empty() => Vec::new(),
        true => vec![Shape::new(points, radius)],
        false => {
            points.extend(points.first().copied());
            line(&points, radius)
        }
    };
    // The points of `(pts ...)`, which has arcs among them in a polygon.
    let pts = || -> Vec<Point> {
        let pts = child(list, "pts").and_then(|pts| pts.as_list());
        let parts = pts.unwrap_or_default().iter();
        let points = parts.flat_map(|part| match (tag(part), part.as_list()) {
            (Some("xy"), Some(point)) => {
                let x = point.get(1).and_then(number).map(nm);
                let y = point.get(2).and_then(number).map(nm);
                x.zip(y).map(place).into_iter().collect()
            }
            (Some("arc"), Some(bend)) => {
                let ends = ["start", "mid", "end"].map(|name| xy(bend, name).map(place));
                match ends {
                    [Some(start), Some(mid), Some(end)] => arc(start, mid, end),
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        });
        points.collect()
    };
    match tag(shape).unwrap_or("") {
        "gr_line" => line(&at(&["start", "end"]), radius),
        "gr_arc" => match at(&["start", "mid", "end"])[..] {
            [start, mid, end] => curve(&arc(start, mid, end), radius, Form::Arc),
            _ => Vec::new(),
        },
        "gr_rect" => match (xy(list, "start"), xy(list, "end")) {
            (Some(a), Some(b)) => closed([a, (b.0, a.1), b, (a.0, b.1)].map(place).to_vec()),
            _ => Vec::new(),
        },
        // A ring, and within it a disc when the circle is filled.
        "gr_circle" => match at(&["center", "end"])[..] {
            [centre, end] => {
                let (x, y) = (end.0 - centre.0, end.1 - centre.1);
                let disc = filled.then(|| Shape::new(vec![centre], x.hypot(y)));
                // Two halves, each an arc by a point a quarter of the way.
                let far = (centre.0 - x, centre.1 - y);
                let mut around = arc(end, (centre.0 - y, centre.1 + x), far);
                around.extend(arc(far, (centre.0 + y, centre.1 - x), end));
                let ring = match filled && radius == 0.0 {
                    true => Vec::new(),
                    false => curve(&around, radius, Form::Ring),
                };
                disc.into_iter().chain(ring).collect()
            }
            _ => Vec::new(),
        },
        "gr_poly" => closed(pts()),
        "gr_curve" => match pts()[..] {
            // Thirty-two lines along the curve.
            [a, b, c, d] => {
                let along = (0..=32).map(|nth| {
                    let (t, u) = (nth as f64 / 32.0, 1.0 - nth as f64 / 32.0);
                    let mix = |p: fn(&Point) -> f64| {
                        u * u * u * p(&a)
                            + 3.0 * u * u * t * p(&b)
                            + 3.0 * u * t * t * p(&c)
                            + t * t * t * p(&d)
                    };
                    (mix(|p| p.0), mix(|p| p.1))
                });
                line(&along.collect::<Vec<Point>>(), radius)
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// The number of an item's net in a KiCad 9 board, where 0 is no net.
fn net(list: &[Node<'_>]) -> i64 {
    let net = child(list, "net").and_then(|net| net.as_list()?.get(1)?.as_int());
    net.unwrap_or(0)
}

const FRONT: u64 = 1;
const BACK: u64 = 1 << 63;

/// The bit of a copper layer, in the order of the stack.
fn layer_bit(name: &str) -> Option<u64> {
    match name {
        "F.Cu" => Some(FRONT),
        "B.Cu" => Some(BACK),
        _ => {
            let inner: u32 = name.strip_prefix("In")?.strip_suffix(".Cu")?.parse().ok()?;
            (1..=30).contains(&inner).then(|| 1 << inner)
        }
    }
}

/// The copper layers a pad or a shape names, of those the board has.
fn named_layers(list: &[Node<'_>], board: u64) -> u64 {
    let lists = list
        .iter()
        .filter(|part| matches!(tag(part), Some("layer" | "layers")));
    let names = lists.flat_map(|layers| &layers.as_list().unwrap_or_default()[1..]);
    let bits = names.filter_map(Node::as_atom).map(|name| match name {
        "*.Cu" => u64::MAX,
        "F&B.Cu" => FRONT | BACK,
        name => layer_bit(name).unwrap_or(0),
    });
    bits.fold(0, |all, bit| all | bit) & board
}

/// The outline of the pad `list` of `size`, which is a `circle`, an `oval`,
/// or a `rect`, `trapezoid` or `roundrect`. `place` puts a point that is
/// told from the middle of the pad on the board.
fn pad_outline(
    list: &[Node<'_>],
    outline: &str,
    size: (i64, i64),
    place: &dyn Fn((i64, i64)) -> Point,
) -> Vec<Shape> {
    let (half_x, half_y) = (size.0 / 2, size.1 / 2);
    let least = size.0.min(size.1) as f64;
    let ratio = |name: &str| child_numbers(list, name).first().copied().unwrap_or(0.0);
    let cut = child(list, "chamfer").and_then(|cut| cut.as_list());
    let cut = cut.unwrap_or_default().iter().skip(1);
    let cut: Vec<&str> = cut.filter_map(Node::as_atom).collect();
    match outline {
        "oval" if half_x != half_y => {
            let radius = half_x.min(half_y);
            let reach = (half_x - radius, half_y - radius);
            line(&[place((-reach.0, -reach.1)), place(reach)], radius as f64)
        }
        "circle" | "oval" => vec![Shape::new(vec![place((0, 0))], half_x as f64)],
        // Around the pad, each corner cut off or rounded.
        "roundrect" if !cut.is_empty() => {
            let round = (least * ratio("roundrect_rratio")).round();
            let cut_off = (least * ratio("chamfer_ratio")).round();
            let corners = [
                ("top_left", -1.0, -1.0),
                ("top_right", 1.0, -1.0),
                ("bottom_right", 1.0, 1.0),
                ("bottom_left", -1.0, 1.0),
            ];
            let points = corners.into_iter().flat_map(|(name, x, y)| {
                let corner = (x * half_x as f64, y * half_y as f64);
                let is_cut = cut.contains(&name);
                let depth = if is_cut { cut_off } else { round };
                // Where the corner ends on the side above or below it, and
                // on the one beside it. Going round, the corners are come to
                // by the one and by the other in turn.
                let upright = (corner.0, corner.1 - y * depth);
                let level = (corner.0 - x * depth, corner.1);
                let (from, to) = match x * y > 0.0 {
                    true => (upright, level),
                    false => (level, upright),
                };
                let bulge = depth * (1.0 - std::f64::consts::FRAC_1_SQRT_2);
                let mid = (corner.0 - x * bulge, corner.1 - y * bulge);
                match is_cut || depth == 0.0 {
                    true => vec![from, to],
                    false => arc(from, mid, to),
                }
            });
            let points = points.map(|(x, y)| place((x.round() as i64, y.round() as i64)));
            vec![Shape::new(points.collect(), 0.0)]
        }
        // Four corners, and along each side a line that rounds them.
        _ => {
            let radius = match outline {
                "roundrect" => (least * ratio("roundrect_rratio")).round() as i64,
                _ => 0,
            };
            let slant = match outline {
                "trapezoid" => xy(list, "rect_delta").map_or((0, 0), |d| (d.0 / 2, d.1 / 2)),
                _ => (0, 0),
            };
            let (x, y) = (half_x - radius, half_y - radius);
            let corners = [
                (-x - slant.1, y + slant.0),
                (x + slant.1, y - slant.0),
                (x - slant.1, -y + slant.0),
                (-x + slant.1, -y - slant.0),
            ];
            let [a, b, c, d] = corners.map(place);
            let upright = (a.1 == b.1 && b.0 == c.0 && c.1 == d.1 && d.0 == a.0)
                || (a.0 == b.0 && b.1 == c.1 && c.0 == d.0 && d.1 == a.1);
            let within = Shape {
                form: if upright { Form::Upright } else { Form::Plain },
                ..Shape::new(vec![a, b, c, d], 0.0)
            };
            let sides = match radius {
                0 => Vec::new(),
                _ => line(&[a, b, c, d, a], radius as f64),
            };
            std::iter::once(within).chain(sides).collect()
        }
    }
}

/// The copper of a pad of a footprint at `origin`, turned by `turn` degrees,
/// when it has any.
fn pad(pad: &Node<'_>, origin: (i64, i64), turn: f64, board: u64) -> Option<Copper> {
    let list = pad.as_list()?;
    let (form, outline) = (list.get(2)?.as_sym()?, list.get(3)?.as_sym()?);
    let size = xy(list, "size")?;
    let drill = child(list, "drill").and_then(|drill| drill.as_list());
    let hole = drill.unwrap_or_default().iter().skip(1);
    let hole: Vec<i64> = hole.filter_map(number).map(nm).collect();
    // A hole without plating that leaves no ring has no copper.
    let ring = match hole[..] {
        [] => true,
        [wide] => size.0 > wide || size.1 > wide,
        [wide, high, ..] => size.0 > wide || size.1 > high,
    };
    if form == "np_thru_hole" && !ring {
        return None;
    }
    let at = child_numbers(list, "at");
    let local = (nm(*at.first()?), nm(*at.get(1)?));
    // A board has the angle of a pad as it is on the board.
    let angle = at.get(2).copied().unwrap_or(0.0);
    let add = |a: (i64, i64), b: (i64, i64)| (a.0 + b.0, a.1 + b.1);
    let offset = drill.and_then(|drill| xy(drill, "offset"));
    let offset = rotate(offset.unwrap_or((0, 0)), angle);
    let centre = add(add(origin, rotate(local, turn)), offset);
    let place = |point: (i64, i64)| float(add(centre, rotate(point, angle)));

    // A custom pad is its anchor and what is drawn around it.
    let options = child(list, "options").and_then(|options| options.as_list());
    let anchor = options.and_then(|options| child_text(options, "anchor"));
    let (outline, drawn) = match outline {
        "custom" => (anchor.unwrap_or("circle"), child(list, "primitives")),
        _ => (outline, None),
    };
    let mut shapes = pad_outline(list, outline, size, &place);
    // A curve that a pad draws touches what it overlaps.
    let drawn = drawn.and_then(|drawn| drawn.as_list()).unwrap_or_default();
    let drawn = drawn.iter().flat_map(|shape| graphic(shape, &place));
    shapes.extend(drawn.map(|shape| match shape.form {
        Form::Arc | Form::Ring => Shape {
            form: Form::Plain,
            ..shape
        },
        _ => shape,
    }));

    // The pad of a pin that may be joined to any net, and is to none yet,
    // has a net of its own that is not one to give.
    let name = child(list, "net").and_then(|net| net.as_list()?.get(2)?.as_atom());
    let short = name.map(|name| name.rsplit('/').next().unwrap_or(name));
    let free = child_text(list, "pintype") == Some("free")
        && short.is_some_and(|name| name.starts_with("unconnected-("));
    let net = net(list);
    let kind = Kind::Pad {
        counts: net > 0 && !free,
    };
    Copper::new(
        pad.span().start,
        net,
        named_layers(list, board),
        shapes,
        kind,
    )
}

/// The copper of the KiCad 9 board of `items`, and the fills of its zones.
fn read(items: &[Node<'_>]) -> (Vec<Copper>, Vec<Fill>) {
    let layers = child(items, "layers").and_then(|layers| layers.as_list());
    let names = layers.unwrap_or_default().iter();
    let names = names.filter_map(|layer| layer.as_list()?.get(1)?.as_atom());
    let board = names.filter_map(layer_bit).fold(0, |all, bit| all | bit);

    let mut copper: Vec<Copper> = Vec::new();
    let mut fills: Vec<Fill> = Vec::new();
    for item in items {
        let Some(list) = item.as_list() else { continue };
        let kind = tag(item).unwrap_or("");
        let at = |names: &[&str]| -> Vec<Point> {
            let points = names.iter().filter_map(|name| xy(list, name));
            points.map(float).collect()
        };
        let (layers, shapes, kind) = match kind {
            "footprint" => {
                // A footprint that does not say where it is, is at the
                // board's origin.
                let place = child_numbers(list, "at");
                let origin = match place[..] {
                    [x, y, ..] => (nm(x), nm(y)),
                    _ => (0, 0),
                };
                let turn = place.get(2).copied().unwrap_or(0.0);
                let pads = list.iter().filter(|part| tag(part) == Some("pad"));
                copper.extend(pads.filter_map(|part| pad(part, origin, turn, board)));
                continue;
            }
            "zone" => {
                let outlines = list
                    .iter()
                    .filter(|part| tag(part) == Some("filled_polygon"));
                for fill in outlines.filter_map(|fill| fill.as_list()) {
                    let pts = child(fill, "pts").and_then(|pts| pts.as_list());
                    let points = pts.unwrap_or_default().iter().filter_map(|point| {
                        let point = point.as_list().filter(|_| tag(point) == Some("xy"))?;
                        let (x, y) = (number(point.get(1)?)?, number(point.get(2)?)?);
                        Some(float((nm(x), nm(y))))
                    });
                    fills.push(Fill {
                        net: net(list),
                        layer: named_layers(fill, board),
                        points: points.collect(),
                    });
                }
                continue;
            }
            "segment" => {
                let track = line(&at(&["start", "end"]), half(list, "width"));
                (named_layers(list, board), track, Kind::Drawn)
            }
            "arc" => {
                let track = match at(&["start", "mid", "end"])[..] {
                    [start, mid, end] => {
                        curve(&arc(start, mid, end), half(list, "width"), Form::Arc)
                    }
                    _ => Vec::new(),
                };
                (named_layers(list, board), track, Kind::Drawn)
            }
            "via" => {
                let circle = Shape::new(at(&["at"]), half(list, "size"));
                // A via is on the layers from one that it names to the other.
                let layers = match named_layers(list, u64::MAX) {
                    0 => 0,
                    ends => {
                        let below = u64::MAX << ends.trailing_zeros();
                        below & (u64::MAX >> ends.leading_zeros()) & board
                    }
                };
                let free = child(list, "free").is_some() && child_text(list, "free") != Some("no");
                let shapes = Vec::from_iter((!circle.points.is_empty()).then_some(circle));
                (layers, shapes, Kind::Via { free })
            }
            "gr_line" | "gr_rect" | "gr_circle" | "gr_arc" | "gr_poly" | "gr_curve" => (
                named_layers(list, board),
                graphic(item, &float),
                Kind::Drawn,
            ),
            _ => continue,
        };
        copper.extend(Copper::new(
            item.span().start,
            net(list),
            layers,
            shapes,
            kind,
        ));
    }
    (copper, fills)
}

/// The copper that touches, each in one cluster.
fn clusters(copper: &[Copper]) -> Vec<Vec<&Copper>> {
    fn find(root: &mut [usize], mut index: usize) -> usize {
        while root[index] != index {
            root[index] = root[root[index]];
            index = root[index];
        }
        index
    }
    let mut root: Vec<usize> = (0..copper.len()).collect();
    // From left to right, only what starts before an item ends can touch it.
    let mut order: Vec<usize> = (0..copper.len()).collect();
    order.sort_by(|a, b| copper[*a].bbox[0].total_cmp(&copper[*b].bbox[0]));
    for (nth, &a) in order.iter().enumerate() {
        let near = order[nth + 1..].iter();
        for &b in near.take_while(|b| copper[**b].bbox[0] <= copper[a].bbox[2]) {
            if copper[a].touches(&copper[b]) {
                let (a, b) = (find(&mut root, a), find(&mut root, b));
                root[a] = b;
            }
        }
    }
    let mut clusters: BTreeMap<usize, Vec<&Copper>> = BTreeMap::new();
    for (index, item) in copper.iter().enumerate() {
        clusters
            .entry(find(&mut root, index))
            .or_default()
            .push(item);
    }
    clusters.into_values().collect()
}

/// The net that `via`, which touches no other copper, takes from the fills
/// it is on: the lowest of their nets, unless one of them is of its own net.
fn net_from_fills(via: &Copper, fills: &[Fill]) -> Option<i64> {
    let circle = via.shapes.first()?;
    let touched = fills.iter().filter(|fill| {
        fill.layer & via.layers != 0
            && point_distance(circle.points[0], &fill.points) < circle.radius
    });
    let nets: BTreeSet<i64> = touched.map(|fill| fill.net).collect();
    nets.first().copied().filter(|_| !nets.contains(&via.net))
}

/// The tracks, vias and copper shapes that KiCad gives another net when it
/// loads the KiCad 9 board of `items`, by where each starts in the text,
/// with the number of the net.
pub fn propagated(items: &[Node<'_>]) -> BTreeMap<usize, i64> {
    let (copper, fills) = read(items);
    let mut changed: BTreeMap<usize, i64> = BTreeMap::new();
    for cluster in clusters(&copper) {
        let nets = |pick: fn(&Copper) -> bool| -> BTreeSet<i64> {
            let picked = cluster.iter().filter(|item| pick(item));
            picked.map(|item| item.net).collect()
        };
        let single = |nets: BTreeSet<i64>| nets.first().copied().filter(|_| nets.len() == 1);
        let pads = nets(|item| item.kind == Kind::Pad { counts: true });
        let net = match cluster[..] {
            [via] if via.kind == (Kind::Via { free: false }) => net_from_fills(via, &fills),
            // The net of the pads, or without a pad the one net there is.
            // KiCad cannot tell which of the nets of several pads is meant.
            _ if pads.is_empty() => single(nets(|item| item.net > 0)),
            _ => single(pads),
        };
        let Some(net) = net else { continue };
        let loose = cluster
            .iter()
            .filter(|item| item.loose() && item.net != net);
        changed.extend(loose.map(|item| (item.at, net)));
    }
    changed
}

#[cfg(test)]
mod tests {
    //! `kicad-cli pcb upgrade` of KiCad 10 gives these boards the same nets,
    //! but for the two that are marked.

    use super::*;

    /// The copper of a KiCad 9 board of two layers that KiCad gives another
    /// net, by uuid.
    fn moved(items: &[String]) -> Vec<(String, i64)> {
        let layers = r#"(layers (0 "F.Cu" signal) (2 "B.Cu" signal))"#;
        let text = format!("(kicad_pcb (version 20241229) {layers} {})", items.concat());
        let arena = pcb_sexpr::Arena::new();
        let root = arena.parse(&text).unwrap();
        let items = root.as_list().unwrap();
        let nets = propagated(items);
        let named = items.iter().filter_map(|item| {
            let uuid = child_text(item.as_list()?, "uuid")?;
            Some((uuid.to_string(), *nets.get(&item.span().start)?))
        });
        named.collect()
    }

    const VIN: &str = r#"(net 2 "VIN")"#;

    /// A pad of 4 by 2.
    fn pad(shape: &str, at: &str, net: &str) -> String {
        format!(r#"(pad "1" smd {shape} (at {at}) (size 4 2) (layers "F.Cu") {net} (uuid "p"))"#)
    }

    fn footprint(at: &str, pad: String) -> String {
        format!(r#"(footprint "F" (layer "F.Cu") (at {at}) {pad})"#)
    }

    fn via(uuid: &str, at: &str, net: i64) -> String {
        format!(
            r#"(via (at {at}) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (net {net}) (uuid "{uuid}"))"#
        )
    }

    fn track(uuid: &str, from: &str, to: &str, layer: &str, net: i64) -> String {
        format!(
            r#"(segment (start {from}) (end {to}) (width 0.2) (layer "{layer}") (net {net}) (uuid "{uuid}"))"#
        )
    }

    fn arc_track(net: i64) -> String {
        format!(
            r#"(arc (start 11.5 10) (mid 13 11.5) (end 14.5 10) (width 0.2) (layer "F.Cu") (net {net}) (uuid "a"))"#
        )
    }

    fn fill(net: i64, layer: &str) -> String {
        let pts = "(pts (xy 20 20) (xy 30 20) (xy 30 30) (xy 20 30))";
        format!(
            r#"(zone (net {net}) (layer "{layer}") (uuid "z{net}") (filled_polygon (layer "{layer}") {pts}))"#
        )
    }

    fn change(uuid: &str, net: i64) -> (String, i64) {
        (uuid.to_string(), net)
    }

    #[test]
    fn copper_that_touches_a_pad_takes_its_net() {
        // The pad reaches from 8 to 12 across and from 9 to 11 down.
        let vin = footprint("10 10", pad("rect", "0 0", VIN));
        let on_pad = [
            vin.clone(),
            via("v", "11.5 10", 1),
            // On the other side of the board, from the via.
            track("s", "11.5 10", "20 10", "B.Cu", 1),
            // Under the pad, and not from the via.
            track("t", "9 10", "9 20", "B.Cu", 1),
        ];
        assert_eq!(moved(&on_pad), [change("v", 2), change("s", 2)]);

        // A footprint turns its pads about itself, anticlockwise.
        let turned = footprint("10 10 90", pad("rect", "5 0 90", VIN));
        let about = [turned, via("up", "10 3.5", 1), via("right", "13.5 10", 1)];
        assert_eq!(moved(&about), [change("up", 2)]);

        // A via that keeps its place in a net keeps it on a pad too.
        let free = via("v", "11.5 10", 1).replace("(net 1)", "(free yes) (net 1)");
        assert_eq!(moved(&[vin.clone(), free]), []);

        // A pad that no pin gave a net gives none.
        let bare = footprint("10 10", pad("rect", "0 0", ""));
        assert_eq!(moved(&[bare, via("v", "11.5 10", 1)]), []);

        // A via that ends where the pad does is not on it, unless a track
        // joins the two.
        let beside = via("v", "12.3 10", 1);
        assert_eq!(moved(&[vin.clone(), beside.clone()]), []);
        let joined = track("s", "11 10", "12.3 10", "F.Cu", 1);
        assert_eq!(
            moved(&[vin.clone(), beside, joined]),
            [change("v", 2), change("s", 2)]
        );

        // A shape in copper is copper like a track.
        let line = r#"(gr_line (start 11 10) (end 20 10) (stroke (width 0.2) (type solid)) (layer "F.Cu") (net 1) (uuid "l"))"#;
        assert_eq!(
            moved(&[vin, line.to_string(), via("v", "20 10", 1)]),
            [change("l", 2), change("v", 2)]
        );
    }

    #[test]
    fn copper_that_joins_pads_of_several_nets_keeps_its_net() {
        let pads = [
            footprint("10 10", pad("rect", "0 0", VIN)),
            footprint("20 10", pad("rect", "0 0", r#"(net 3 "VOUT")"#)),
        ];
        let joined = [
            pads.concat(),
            track("s", "10 10", "20 10", "F.Cu", 1),
            via("v", "15 10", 0),
        ];
        assert_eq!(moved(&joined), []);

        // Each pad gives its net to what touches it alone.
        let apart = [
            pads.concat(),
            track("s", "10 10", "14 10", "F.Cu", 1),
            track("t", "20 10", "16 10", "F.Cu", 1),
        ];
        assert_eq!(moved(&apart), [change("s", 2), change("t", 3)]);
    }

    #[test]
    fn copper_without_a_pad_takes_the_one_net_it_has() {
        let stub = |net: i64| {
            [
                track("s", "0 0", "5 0", "F.Cu", 1),
                track("t", "5 0", "5 5", "F.Cu", net),
            ]
        };
        assert_eq!(moved(&stub(0)), [change("t", 1)]);
        // KiCad gives both the net of the one it has first in memory.
        assert_eq!(moved(&stub(2)), []);
    }

    #[test]
    fn a_via_that_only_a_fill_touches_takes_its_net() {
        let on = |fills: &[String], via: String| moved(&[fills.concat(), via]);
        let two = [fill(3, "F.Cu"), fill(2, "B.Cu")];
        assert_eq!(on(&two[..1], via("v", "25 25", 1)), [change("v", 3)]);
        // The lowest of the nets, which may be none.
        assert_eq!(on(&two, via("v", "25 25", 1)), [change("v", 2)]);
        let none = [fill(0, "F.Cu"), fill(2, "B.Cu")];
        assert_eq!(on(&none, via("v", "25 25", 1)), [change("v", 0)]);
        // A fill of its own net keeps it there.
        assert_eq!(on(&two, via("v", "25 25", 3)), []);

        // The fill ends at 20, and the via reaches 0.3 from its middle.
        assert_eq!(on(&two[..1], via("v", "19.8 25", 1)), [change("v", 3)]);
        assert_eq!(on(&two[..1], via("v", "19.7 25", 1)), []);

        // A track is not a fill, and gives the via nothing without a pad.
        let tracked = [
            fill(2, "F.Cu"),
            via("v", "25 25", 1),
            track("s", "25 25", "40 25", "B.Cu", 1),
        ];
        assert_eq!(moved(&tracked), []);
    }

    #[test]
    fn a_pad_is_the_shape_kicad_draws() {
        let on = |shape: &str, pad_at: &str, at: &str| {
            let pad = footprint("10 10", pad(shape, pad_at, VIN));
            !moved(&[pad, via("v", at, 1)]).is_empty()
        };
        let round = "roundrect (roundrect_rratio 0.5)";
        // Turned, the pad has a corner at 12.232 9.866 that the oval and
        // the rounded rectangle do not have. All of them end at 11.732 9.
        let (corner, end) = ("12.369 9.903", "11.905 8.9");
        assert!(on("rect", "0 0 30", corner));
        assert!(!on("oval", "0 0 30", corner));
        assert!(!on(round, "0 0 30", corner));
        for shape in ["rect", "oval", round] {
            assert!(on(shape, "0 0 30", end), "{shape}");
        }

        // A corner that is cut off 0.6 along each side, with the others
        // square or round.
        let cut = |ratio: &str| {
            format!("roundrect (roundrect_rratio {ratio}) (chamfer_ratio 0.3) (chamfer top_left)")
        };
        assert!(on("rect", "0 0", "7.85 8.85"));
        assert!(!on(&cut("0"), "0 0", "7.85 8.85"));
        assert!(on(&cut("0"), "0 0", "8.2 9.2"));
        assert!(on(&cut("0"), "0 0", "12.15 11.15"));
        assert!(!on(&cut("0.5"), "0 0", "12.15 11.15"));
    }

    #[test]
    fn a_custom_pad_is_what_is_drawn_around_its_anchor() {
        let on = |shapes: &str, at: &str| {
            let custom = pad("custom", "0 0", VIN).replace(
                "(size 4 2)",
                &format!(
                    "(size 0.1 0.1) (options (clearance outline) (anchor circle)) (primitives {shapes})"
                ),
            );
            !moved(&[footprint("10 10", custom), via("v", at, 1)]).is_empty()
        };
        // A polygon with a notch in it, and a line from it.
        let notched = "(gr_poly (pts (xy -2 -2) (xy 2 -2) (xy 2 2) (xy 1 2) (xy 1 -1) (xy -2 -1)) \
            (width 0.1) (fill yes)) (gr_line (start 2 2) (end 6 2) (width 0.4))";
        assert!(on(notched, "11.5 11"));
        assert!(on(notched, "9 8.5"));
        assert!(!on(notched, "9 11"));
        assert!(on(notched, "15 12"));
        assert!(!on(notched, "15 11"));

        // A circle of 3 drawn 0.2 wide is a ring, and filled a disc.
        let ring = "(gr_circle (center 0 0) (end 3 0) (width 0.2) (fill no))";
        assert!(on(ring, "13.3 10"));
        assert!(!on(ring, "13.5 10"));
        assert!(!on(ring, "11.5 10"));
        let disc = "(gr_circle (center 0 0) (end 3 0) (width 0.2) (fill yes))";
        assert!(on(disc, "11.5 10"));
        assert!(on(disc, "13.35 10"));
        assert!(!on(disc, "13.5 10"));

        // An arc goes by its middle point, here below the pad.
        let arc = "(gr_arc (start 3 0) (mid 0 3) (end -3 0) (width 0.2))";
        assert!(on(arc, "10 13"));
        assert!(!on(arc, "10 7"));

        let rect =
            |fill: &str| format!("(gr_rect (start -3 -3) (end 3 3) (width 0.2) (fill {fill}))");
        assert!(on(&rect("no"), "13.3 10"));
        assert!(!on(&rect("no"), "11.5 11.5"));
        assert!(on(&rect("yes"), "11.5 11.5"));
        assert!(!on(&rect("yes"), "13.5 10"));

        // A shape without points draws nothing.
        for fill in ["yes", "no"] {
            let empty = format!("(gr_poly (pts) (width 0.2) (fill {fill})) (gr_line (width 0.2))");
            assert!(!on(&empty, "11.5 10"), "{fill}");
        }
    }

    #[test]
    fn shapes_drawn_without_width_touch_what_they_overlap() {
        // The pad is a polygon too: one of its corners is cut off.
        let cut = "roundrect (roundrect_rratio 0) (chamfer_ratio 0.3) (chamfer top_left)";
        let on = |left: &str, top: &str, bottom: &str| {
            let filled = format!(
                r#"(gr_poly (pts (xy {left} {top}) (xy 14 {top}) (xy 14 {bottom}) (xy {left} {bottom})) (stroke (width 0) (type solid)) (fill yes) (layer "F.Cu") (net 1) (uuid "g"))"#
            );
            moved(&[footprint("10 10", pad(cut, "0 0", VIN)), filled])
        };
        assert_eq!(on("11", "9.5", "10.5"), [change("g", 2)]);
        // Around the whole pad, and along the edge it ends at.
        assert_eq!(on("7", "8", "12"), [change("g", 2)]);
        assert_eq!(on("12", "9.5", "10.5"), [change("g", 2)]);
        assert_eq!(on("12.1", "9.5", "10.5"), []);
    }

    #[test]
    fn a_track_that_is_an_arc_touches_what_its_curve_does() {
        let end = track("s", "14.5 10", "20 10", "F.Cu", 1);
        assert_eq!(moved(&[arc_track(0), end]), [change("a", 1)]);
        let middle = via("v", "13 11.5", 1);
        assert_eq!(moved(&[arc_track(0), middle]), [change("a", 1)]);
        // Between its ends, where a straight track would be.
        let chord = via("v", "13 10.3", 1);
        assert_eq!(moved(&[arc_track(0), chord]), []);

        // KiCad does not find this arc on the pad, and does find one that
        // starts 0.5 to either side.
        let vin = footprint("10 10", pad("rect", "0 0", VIN));
        assert_eq!(moved(&[vin, arc_track(1)]), [change("a", 2)]);
    }

    #[test]
    fn an_arc_or_a_ring_touches_what_kicad_joins_it_to() {
        let gnd = |shape: &str, at: &str, size: &str, turn: &str| {
            format!(
                r#"(footprint "F" (layer "F.Cu") (at {at} {turn}) (pad "1" smd {shape} (at 0 0 {turn}) (size {size}) (layers "F.Cu") (net 1 "GND") (uuid "p")))"#
            )
        };
        let joins = |curve: &str, rest: &[String]| {
            let moved = moved(&[curve.to_string(), rest.concat()]);
            moved.contains(&change("c", 1))
        };
        // A ring of 3 about 30,30, drawn 0.2 wide: copper from 2.9 to 3.1.
        let circle = |fill: &str, width: &str| {
            format!(
                r#"(gr_circle (center 30 30) (end 33 30) (stroke (width {width}) (type default)) (fill {fill}) (layer "F.Cu") (uuid "c"))"#
            )
        };
        let ring = circle("no", "0.2");
        let middle = gnd("rect", "30 30", "0.5 0.5", "");

        // An upright pad whose corners are 2.95 from the middle is in the
        // stroke, and not on the line. Turned, it is no rectangle to KiCad.
        let corners = |turn: &str| gnd("rect", "30 30", "4.1719 4.1719", turn);
        assert!(!joins(&ring, &[corners("")]));
        assert!(!joins(&ring, &[corners("90")]));
        assert!(joins(&ring, &[corners("30")]));
        assert!(joins(&ring, &[gnd("rect", "30 30", "4.3 4.3", "")]));
        // The ring is all within the pad.
        assert!(!joins(&ring, &[gnd("rect", "30 30", "10 10", "")]));
        assert!(joins(&ring, &[gnd("rect", "30 30", "10 10", "30")]));
        // A rounded pad is a rectangle, and a line along each of its sides.
        let round = |at: &str, size: &str| {
            gnd("roundrect", at, size, "").replace("(layers", "(roundrect_rratio 0.25) (layers")
        };
        assert!(!joins(&ring, &[round("31.475 30", "2.95 1")]));
        assert!(joins(&ring, &[round("30 30", "10 10")]));

        // A round pad, by its rim.
        assert!(joins(&ring, &[gnd("circle", "32.45 30", "1 1", "")]));
        assert!(joins(&ring, &[gnd("circle", "33.55 30", "1 1", "")]));
        assert!(!joins(&ring, &[gnd("circle", "30 30", "10 10", "")]));

        // A track that ends in the stroke, and one that ends on the line.
        let to = |end: &str| [middle.clone(), track("s", "30 30", end, "F.Cu", 1)];
        assert!(!joins(&ring, &to("32.85 30")));
        assert!(joins(&ring, &to("32.95 30")));
        assert!(!joins(&ring, &[gnd("oval", "31.475 30", "2.95 1", "")]));

        // What a custom pad draws: a line is a line, and a curve is copper
        // that touches what it overlaps.
        let draws = |drawn: &str| {
            let custom = format!("(options (anchor circle)) (primitives {drawn}) (layers");
            gnd("custom", "30 30", "0.4 0.4", "").replace("(layers", &custom)
        };
        assert!(!joins(
            &ring,
            &[draws("(gr_line (start 0 0) (end 2.85 0) (width 0.2))")]
        ));
        assert!(joins(
            &ring,
            &[draws("(gr_line (start 0 0) (end 2.95 0) (width 0.2))")]
        ));
        let within = "(gr_circle (center 0 0) (end 2.82 0) (width 0.2) (fill no))";
        assert!(joins(&ring, &[draws(within)]));

        // The stroke of a disc is a ring around it.
        let far = gnd("rect", "40 30", "1 1", "");
        let from = |end: &str| [far.clone(), track("s", "40 30", end, "F.Cu", 1)];
        assert!(!joins(&circle("yes", "0.4"), &from("33.25 30")));
        assert!(joins(&circle("yes", "0.4"), &from("33.05 30")));
        assert!(joins(&circle("yes", "0"), &from("33.05 30")));

        // A quarter of the ring, as a track: a track reaches its stroke.
        let arc = r#"(arc (start 33 30) (mid 32.1213 32.1213) (end 30 33) (width 0.2) (layer "F.Cu") (net 0) (uuid "c"))"#;
        let within = [
            middle.clone(),
            track("s", "30 30", "32.015 32.015", "F.Cu", 1),
        ];
        assert!(joins(arc, &within));
        assert!(!joins(arc, &[corners("")]));
        assert!(!joins(arc, &[gnd("rect", "30 30", "10 10", "")]));
        assert!(!joins(arc, &[gnd("circle", "30 30", "10 10", "")]));
        assert!(joins(arc, &[gnd("rect", "33 30", "1 1", "")]));
        assert!(!joins(arc, &[gnd("rect", "33 29.45", "1 1", "")]));
        assert!(joins(arc, &[gnd("circle", "33 29.45", "1 1", "")]));
    }
}
