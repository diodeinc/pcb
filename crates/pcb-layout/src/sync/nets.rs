//! The nets KiCad gives the copper of a board when it loads it.
//!
//! KiCad joins copper that touches into clusters of pads, tracks, vias and
//! shapes, and in a cluster whose pads are all of one net gives everything
//! that net. A cluster with pads of several nets it leaves alone. A via that
//! touches nothing but the fills of zones takes the net of a fill, unless a
//! fill of its own net is among them.
//!
//! [`propagated`] is that rule for a KiCad 9 board, and [`joined`] for the
//! copper around pads of a KiCad 10 board, with copper touching where it
//! overlaps: see [`super::shape`]. That is not always what KiCad
//! says. KiCad takes an arc or the line around a circle to be off a pad or
//! a via that its stroke alone reaches, or that it is wholly within, and
//! here they are joined, as the copper is. Copper that joins no pad and has
//! several nets keeps them, where KiCad takes the net of the item that is
//! first in memory. Vias use the same outline throughout their span.

use pcb_sexpr::edit::Edit;
use pcb_sexpr::formatter::quote_string;
use pcb_sexpr::{Node, Span};
use std::collections::{BTreeMap, BTreeSet};

use super::board::{child, child_list, child_numbers, child_text, number, tag};
use super::footprint::nm;
use super::geometry::{Point, add, rotate, sub};
use super::shape::{Bbox, Shape, apart, arc, curve, join, path};
use std::f64::consts::FRAC_1_SQRT_2;

/// The copper KiCad joins into clusters.
struct Copper {
    /// Where the item starts in the board text.
    at: usize,
    net: i64,
    /// The box around its shapes.
    bbox: Bbox,
    /// Each shape and the layers on which it is actually drawn.
    shapes: Vec<(u64, Shape)>,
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
    fn new(at: usize, net: i64, shapes: Vec<(u64, Shape)>, kind: Kind) -> Option<Self> {
        let bbox = shapes.iter().map(|(_, shape)| shape.bbox).reduce(join)?;
        Some(Copper {
            at,
            net,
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
        if apart(&self.bbox, &other.bbox) {
            return false;
        }
        // KiCad does not join two items that both keep their nets.
        if !self.loose() && !other.loose() && self.net != other.net {
            return false;
        }
        self.shapes.iter().any(|(on, a)| {
            other
                .shapes
                .iter()
                .any(|(also, b)| on & also != 0 && a.touches(b))
        })
    }
}

/// One outline of a zone's fill on a layer.
struct Fill {
    net: i64,
    layer: u64,
    outline: Shape,
}

/// The first two numbers of `(name x y ...)`, in nanometres.
fn xy(list: &[Node<'_>], name: &str) -> Option<Point> {
    let numbers = child_numbers(list, name);
    Some((nm(*numbers.first()?), nm(*numbers.get(1)?)))
}

/// The first number of `(name length ...)` in nanometres, or nothing.
fn length_of(list: &[Node<'_>], name: &str) -> i64 {
    child_numbers(list, name).first().map_or(0, |n| nm(*n))
}

/// The start, middle and end of the arc `list`, when it has them.
fn bend(list: &[Node<'_>]) -> Option<[Point; 3]> {
    Some([xy(list, "start")?, xy(list, "mid")?, xy(list, "end")?])
}

/// The points of `(pts ...)`: its corners, and points along the arcs
/// between them.
fn outline(list: &[Node<'_>]) -> Vec<Point> {
    let pts = child_list(list, "pts");
    let parts = pts.unwrap_or_default().iter();
    let points = parts.flat_map(|part| match (tag(part), part.as_list()) {
        (Some("xy"), Some(point)) => {
            let x = point.get(1).and_then(number).map(nm);
            let y = point.get(2).and_then(number).map(nm);
            x.zip(y).into_iter().collect()
        }
        (Some("arc"), Some(list)) => bend(list).map_or(Vec::new(), |[a, b, c]| arc(a, b, c)),
        _ => Vec::new(),
    });
    points.collect()
}

/// The width KiCad gives a shape that has neither a stroke nor a fill.
const DEFAULT_STROKE: i64 = 100_000;

/// The copper a shape draws: a `gr_line`, `gr_rect`, `gr_circle`, `gr_arc`,
/// `gr_poly` or `gr_curve`, with its points put on the board by `place`.
fn graphic(shape: &Node<'_>, place: &dyn Fn(Point) -> Point) -> Vec<Shape> {
    let list = shape.as_list().unwrap_or_default();
    let kind = tag(shape).unwrap_or("");
    let stroke = child_list(list, "stroke");
    let width = length_of(stroke.unwrap_or(list), "width");
    // A file that does not say has a polygon filled, and a rectangle or a
    // circle that has no stroke.
    let filled = match child_text(list, "fill") {
        Some(fill) => !matches!(fill, "no" | "none"),
        None => kind == "gr_poly" || (width == 0 && matches!(kind, "gr_rect" | "gr_circle")),
    };
    let width = match width <= 0 && !filled {
        true => DEFAULT_STROKE,
        false => width.max(0),
    };
    let placed = |points: Vec<Point>| -> Vec<Point> { points.into_iter().map(place).collect() };
    let line = |points: Vec<Point>| path(&placed(points), width);
    // What is within the outline through `points` when the shape is filled,
    // and the line around it when it is not. The stroke of a filled shape
    // is around it.
    let closed = |mut points: Vec<Point>| match filled {
        true => Vec::from_iter(Shape::new(placed(points), width)),
        false => {
            points.extend(points.first().copied());
            line(points)
        }
    };
    match kind {
        "gr_line" => line(Vec::from_iter(
            xy(list, "start").into_iter().chain(xy(list, "end")),
        )),
        "gr_arc" => bend(list).map_or(Vec::new(), |[a, b, c]| line(arc(a, b, c))),
        "gr_rect" => match (xy(list, "start"), xy(list, "end")) {
            (Some(a), Some(b)) => closed(vec![a, (b.0, a.1), b, (a.0, b.1)]),
            _ => Vec::new(),
        },
        "gr_circle" => match (xy(list, "center"), xy(list, "end")) {
            (Some(centre), Some(end)) if filled => {
                let (x, y) = sub(end, centre);
                let radius = (x as f64).hypot(y as f64).round() as i64;
                Vec::from_iter(Shape::new(placed(vec![centre]), 2 * radius + width))
            }
            (Some(centre), Some(end)) => line(arc(end, sub(add(centre, centre), end), end)),
            _ => Vec::new(),
        },
        "gr_poly" => closed(outline(list)),
        "gr_curve" => match outline(list)[..] {
            [a, b, c, d] => line(curve([a, b, c, d])),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// The nets a KiCad 10 board names, numbered in the order the board names
/// them, which is how KiCad numbers them when it reads the board. A KiCad 9
/// board numbers its nets itself, and has none here.
type Numbers<'a> = BTreeMap<&'a str, i64>;

fn numbers<'a>(items: &'a [Node<'a>]) -> Numbers<'a> {
    let mut numbers = Numbers::new();
    for list in items.iter().filter_map(Node::as_list) {
        let pads = list.iter().filter(|part| tag(part) == Some("pad"));
        let on_pads = pads.filter_map(|pad| name(pad.as_list()?));
        for name in on_pads.chain(name(list)) {
            let next = numbers.len() as i64 + 1;
            numbers.entry(name).or_insert(next);
        }
    }
    numbers
}

/// The name of an item's net, when it says one.
fn name<'a>(list: &'a [Node<'a>]) -> Option<&'a str> {
    let net = child_list(list, "net")?;
    net[1..]
        .iter()
        .find_map(Node::as_str)
        .filter(|name| !name.is_empty())
}

/// The number of an item's net, where 0 is no net: the one it has in a
/// KiCad 9 board, or the one in `numbers` of the net it names.
fn net(list: &[Node<'_>], numbers: &Numbers<'_>) -> i64 {
    let said = child_list(list, "net").and_then(|net| net.get(1)?.as_int());
    let named = || name(list).and_then(|name| numbers.get(name).copied());
    said.or_else(named).unwrap_or(0)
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
    size: Point,
    place: &dyn Fn(Point) -> Point,
) -> Option<Shape> {
    let (half_x, half_y) = (size.0 / 2, size.1 / 2);
    let least = size.0.min(size.1);
    // What a pad that does not say has for `name`, and no more than half.
    let part = |name: &str, unsaid: f64| {
        let ratio = child_numbers(list, name).first().copied().unwrap_or(unsaid);
        (least as f64 * ratio.clamp(0.0, 0.5)).round() as i64
    };
    let cut = child_list(list, "chamfer");
    let cut = cut.unwrap_or_default().iter().skip(1);
    let cut: Vec<&str> = cut.filter_map(Node::as_atom).collect();
    match outline {
        "oval" if size.0 != size.1 => {
            let reach = (half_x - least / 2, half_y - least / 2);
            Shape::new(vec![place((-reach.0, -reach.1)), place(reach)], least)
        }
        "circle" | "oval" => Shape::new(vec![place((0, 0))], size.0),
        // Around the pad, each corner cut off or rounded.
        "roundrect" if !cut.is_empty() => {
            let (round, cut_off) = (part("roundrect_rratio", 0.25), part("chamfer_ratio", 0.2));
            let corners = [
                ("top_left", -1, -1),
                ("top_right", 1, -1),
                ("bottom_right", 1, 1),
                ("bottom_left", -1, 1),
            ];
            let points = corners.into_iter().flat_map(|(name, x, y)| {
                let corner = (x * half_x, y * half_y);
                let is_cut = cut.contains(&name);
                let depth = if is_cut { cut_off } else { round };
                // Where the corner ends on the side above or below it, and
                // on the one beside it. Going round, the corners are come to
                // by the one and by the other in turn.
                let upright = (corner.0, corner.1 - y * depth);
                let level = (corner.0 - x * depth, corner.1);
                let (from, to) = match x * y > 0 {
                    true => (upright, level),
                    false => (level, upright),
                };
                let bulge = (depth as f64 * (1.0 - FRAC_1_SQRT_2)).round() as i64;
                let mid = (corner.0 - x * bulge, corner.1 - y * bulge);
                match is_cut || depth == 0 {
                    true => vec![from, to],
                    false => arc(from, mid, to),
                }
            });
            Shape::new(points.map(place).collect(), 0)
        }
        // Four corners, which a radius rounds.
        _ => {
            let radius = match outline {
                "roundrect" => part("roundrect_rratio", 0.25),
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
            Shape::new(corners.map(place).to_vec(), 2 * radius)
        }
    }
}

/// The copper of a pad of a footprint at `origin`, turned by `turn` degrees,
/// when it has any.
fn pad(
    pad: &Node<'_>,
    origin: Point,
    turn: f64,
    board: u64,
    numbers: &Numbers<'_>,
) -> Option<Copper> {
    let list = pad.as_list()?;
    let form = list.get(2)?.as_sym()?;
    let drill = child_list(list, "drill").unwrap_or_default();
    let hole: Vec<i64> = drill.iter().skip(1).filter_map(number).map(nm).collect();
    let hole = match hole[..] {
        [] => (0, 0),
        [wide] => (wide, wide),
        [wide, high, ..] => (wide, high),
    };
    let at = child_numbers(list, "at");
    let local = (nm(*at.first()?), nm(*at.get(1)?));
    // A board has the angle of a pad as it is on the board.
    let angle = at.get(2).copied().unwrap_or(0.0);
    let centre = add(origin, rotate(local, turn));
    let mut shapes = Vec::new();
    let mut land = |on: u64, fields: &[Node<'_>], outline: &str, offset: Point| {
        let size = xy(fields, "size").unwrap_or_default();
        if on == 0 || size == (0, 0) {
            return;
        }
        // An unplated hole without an annular ring contributes no copper.
        let ring = match outline {
            "circle" => size.0 > hole.0,
            "oval" => size.0 > hole.0 || size.1 > hole.1,
            _ => true,
        };
        if form == "np_thru_hole" && offset == (0, 0) && !ring {
            return;
        }
        let land_centre = add(centre, rotate(offset, angle));
        let place = |point| add(land_centre, rotate(point, angle));
        let anchor = if outline == "custom" {
            let drawn = child_list(fields, "primitives").unwrap_or_default();
            shapes.extend(
                drawn
                    .iter()
                    .flat_map(|p| graphic(p, &place))
                    .map(|s| (on, s)),
            );
            child_list(fields, "options")
                .and_then(|o| child_text(o, "anchor"))
                .unwrap_or("circle")
        } else {
            outline
        };
        shapes.extend(pad_outline(fields, anchor, size, &place).map(|s| (on, s)));
    };
    let mut remaining = named_layers(list, board);
    let mut inner = None;
    let mut override_land = |on, fields: &[Node<'_>]| {
        land(
            on,
            fields,
            child_text(fields, "shape").unwrap_or("circle"),
            xy(fields, "offset").unwrap_or_default(),
        );
    };
    for layer in child_list(list, "padstack")
        .unwrap_or_default()
        .iter()
        .filter(|p| tag(p) == Some("layer"))
    {
        let fields = layer.as_list()?;
        match fields.get(1)?.as_atom()? {
            "Inner" => inner = Some(fields),
            name => {
                let on = layer_bit(name).unwrap_or(0);
                override_land(remaining & on, fields);
                remaining &= !on;
            }
        }
    }
    if let Some(fields) = inner {
        // KiCad also uses the inner land on the back when no B.Cu land is given.
        override_land(remaining & !FRONT, fields);
        remaining &= FRONT;
    }
    land(
        remaining,
        list,
        list.get(3)?.as_sym()?,
        xy(drill, "offset").unwrap_or_default(),
    );

    // The pad of a pin that may be joined to any net, and is to none yet,
    // has a net of its own that is not one to give.
    let short = name(list).map(|name| name.rsplit('/').next().unwrap_or(name));
    let free = child_text(list, "pintype") == Some("free")
        && short.is_some_and(|name| name.starts_with("unconnected-("));
    let net = net(list, numbers);
    let kind = Kind::Pad {
        counts: net > 0 && !free,
    };
    Copper::new(pad.span().start, net, shapes, kind)
}

/// The copper of the board of `items`, and the fills of its zones.
fn read(items: &[Node<'_>], numbers: &Numbers<'_>) -> (Vec<Copper>, Vec<Fill>) {
    let layers = child_list(items, "layers");
    let names = layers.unwrap_or_default().iter();
    let names = names.filter_map(|layer| layer.as_list()?.get(1)?.as_atom());
    let board = names.filter_map(layer_bit).fold(0, |all, bit| all | bit);

    let mut copper: Vec<Copper> = Vec::new();
    let mut fills: Vec<Fill> = Vec::new();
    for item in items {
        let Some(list) = item.as_list() else { continue };
        let width = length_of(list, "width");
        let (layers, shapes, kind) = match tag(item).unwrap_or("") {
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
                copper.extend(pads.filter_map(|part| pad(part, origin, turn, board, numbers)));
                continue;
            }
            "zone" => {
                let outlines = list
                    .iter()
                    .filter(|part| tag(part) == Some("filled_polygon"));
                for fill in outlines.filter_map(|fill| fill.as_list()) {
                    fills.extend(Shape::new(outline(fill), 0).map(|outline| Fill {
                        net: net(list, numbers),
                        layer: named_layers(fill, board),
                        outline,
                    }));
                }
                continue;
            }
            "segment" => {
                let ends = xy(list, "start").zip(xy(list, "end"));
                let track = ends.map_or(Vec::new(), |(a, b)| path(&[a, b], width));
                (named_layers(list, board), track, Kind::Drawn)
            }
            "arc" => {
                let track = bend(list).map_or(Vec::new(), |[a, b, c]| path(&arc(a, b, c), width));
                (named_layers(list, board), track, Kind::Drawn)
            }
            "via" => {
                let disc =
                    xy(list, "at").and_then(|at| Shape::new(vec![at], length_of(list, "size")));
                // A via is on the layers from one that it names to the other.
                let layers = match named_layers(list, u64::MAX) {
                    0 => 0,
                    ends => {
                        let below = u64::MAX << ends.trailing_zeros();
                        below & (u64::MAX >> ends.leading_zeros()) & board
                    }
                };
                let free = child(list, "free").is_some() && child_text(list, "free") != Some("no");
                (layers, Vec::from_iter(disc), Kind::Via { free })
            }
            "gr_line" | "gr_rect" | "gr_circle" | "gr_arc" | "gr_poly" | "gr_curve" => (
                named_layers(list, board),
                graphic(item, &|point| point),
                Kind::Drawn,
            ),
            _ => continue,
        };
        if layers != 0 {
            let shapes = shapes.into_iter().map(|s| (layers, s)).collect();
            copper.extend(Copper::new(
                item.span().start,
                net(list, numbers),
                shapes,
                kind,
            ));
        }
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
    order.sort_by_key(|index| copper[*index].bbox[0]);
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
    let (layers, disc) = via.shapes.first()?;
    let touched = fills
        .iter()
        .filter(|fill| fill.layer & layers != 0 && disc.touches(&fill.outline));
    let nets: BTreeSet<i64> = touched.map(|fill| fill.net).collect();
    nets.first().copied().filter(|_| !nets.contains(&via.net))
}

/// The tracks, vias and copper shapes that KiCad gives another net when it
/// loads the board of `items`, by where each starts in the text, with the
/// number of the net. With `around`, only the copper that is joined to one
/// of the pads that start there.
fn moved(
    items: &[Node<'_>],
    numbers: &Numbers<'_>,
    around: Option<&BTreeSet<usize>>,
) -> BTreeMap<usize, i64> {
    let (copper, fills) = read(items, numbers);
    let mut changed: BTreeMap<usize, i64> = BTreeMap::new();
    for cluster in clusters(&copper) {
        let near = |around: &BTreeSet<usize>| cluster.iter().any(|item| around.contains(&item.at));
        if !around.is_none_or(near) {
            continue;
        }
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

/// The tracks, vias and copper shapes that KiCad gives another net when it
/// loads the KiCad 9 board of `items`, by where each starts in the text,
/// with the number of the net.
pub fn propagated(items: &[Node<'_>]) -> BTreeMap<usize, i64> {
    moved(items, &Numbers::new(), None)
}

/// The tracks, vias and copper shapes of the KiCad 10 board of `items` that
/// are joined to one of the pads that start at `pads` and are not on its
/// net, by where each starts in the text, with the name of the net KiCad
/// gives it when it loads the board.
pub fn joined<'a>(items: &'a [Node<'a>], pads: &BTreeSet<usize>) -> BTreeMap<usize, &'a str> {
    if pads.is_empty() {
        return BTreeMap::new();
    }
    let numbers = numbers(items);
    let names: BTreeMap<i64, &str> = numbers.iter().map(|(name, net)| (*net, *name)).collect();
    let moved = moved(items, &numbers, Some(pads)).into_iter();
    moved
        .filter_map(|(at, net)| Some((at, *names.get(&net)?)))
        .collect()
}

/// The edit that puts the track, via or shape `list` on the net `name`. A
/// shape that says no net says its net before its uuid.
pub fn on_net(list: &[Node<'_>], name: &str) -> Option<Edit> {
    let text = format!("(net {})", quote_string(name));
    match (child(list, "net"), child(list, "uuid")) {
        (Some(net), _) => Some(Edit {
            span: net.span(),
            text,
        }),
        (None, Some(uuid)) => Some(Edit {
            span: Span::new(uuid.span().start, uuid.span().start),
            text: format!("{text} "),
        }),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    //! `kicad-cli pcb upgrade` of KiCad 10 gives these boards the same nets,
    //! but for those that are marked.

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
    fn a_track_touches_only_the_land_on_its_layer() {
        let pad = format!(
            r#"(pad "1" thru_hole circle (at 0 0) (size 4 4) (drill 0.3) (layers "*.Cu") {VIN}
            (padstack (mode front_inner_back) (layer "B.Cu" (shape circle) (size 0.8 0.8) (offset -1 0))))"#
        );
        let board = [
            footprint("10 10", pad),
            track("front", "11.5 10", "20 10", "F.Cu", 1),
            track("clear", "11.5 10", "20 10", "B.Cu", 1),
            track("back", "9 10", "8 10", "B.Cu", 1),
        ];
        assert_eq!(moved(&board), [change("front", 2), change("back", 2)]);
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

    /// A KiCad 10 board names its nets. The copper joined to the pads that
    /// are asked about takes their net, and the rest is left as it is.
    #[test]
    fn copper_joined_to_a_pad_of_a_kicad_10_board_takes_its_net() {
        let pad = |at: &str, net: &str| {
            let pad = pad("rect", "0 0", &format!(r#"(net "{net}")"#));
            footprint(at, pad)
        };
        let track = |uuid: &str, y: i64, net: &str| {
            format!(
                r#"(segment (start 10 {y}) (end 20 {y}) (width 0.2) (layer "F.Cu") (net "{net}") (uuid "{uuid}"))"#
            )
        };
        let items = [
            pad("10 10", "VIN"),
            pad("10 30", "VOUT"),
            track("s", 10, "OLD"),
            track("t", 30, "OLD"),
            track("u", 50, "OLD"),
        ];
        let layers = r#"(layers (0 "F.Cu" signal) (2 "B.Cu" signal))"#;
        let text = format!("(kicad_pcb (version 20260206) {layers} {})", items.concat());
        let arena = pcb_sexpr::Arena::new();
        let root = arena.parse(&text).unwrap();
        let items = root.as_list().unwrap();
        let start = |item: usize| items[item].span().start;
        let pad_of = |footprint: usize| {
            let parts = items[footprint].as_list().unwrap();
            child(parts, "pad").unwrap().span().start
        };
        let both = BTreeSet::from([pad_of(3), pad_of(4)]);
        let nets = BTreeMap::from([(start(5), "VIN"), (start(6), "VOUT")]);
        assert_eq!(joined(items, &both), nets);
        let first = BTreeSet::from([pad_of(3)]);
        assert_eq!(joined(items, &first), BTreeMap::from([(start(5), "VIN")]));
        assert_eq!(joined(items, &BTreeSet::new()), BTreeMap::new());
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
    fn a_ring_touches_what_its_copper_overlaps() {
        // A ring of 3 about 10,10, drawn 0.2 wide: copper from 2.9 to 3.1.
        let ring = r#"(gr_circle (center 10 10) (end 13 10) (stroke (width 0.2) (type default)) (fill no) (layer "F.Cu") (uuid "c"))"#;
        let joins = |size: &str| {
            let pad = pad("rect", "0 0", VIN).replace("(size 4 2)", &format!("(size {size})"));
            moved(&[footprint("10 10", pad), ring.to_string()]) == [change("c", 2)]
        };
        // A pad whose corners are 2.83 from the middle is within the ring.
        assert!(!joins("4 4"));
        // Corners at 2.95 are in the stroke and short of the line, and a pad
        // of 10 has the whole ring on it. KiCad joins neither.
        assert!(joins("4.1719 4.1719"));
        assert!(joins("10 10"));
    }
}
