//! Turns the pads, drills and graphics of a footprint into geometry in the
//! footprint's frame, where Y points down and KiCad turns a positive angle
//! counter-clockwise on screen.

use std::f64::consts::TAU;

use anyhow::{Result, bail};
use pcb_ir::geom::path::stroke_to_fill;

use pcb_ir::geom::{
    Affine2, ContourBuf, ContourSet, FillRule, Mirror, PathCmd, Point, Resolution, Segment,
    StrokeStyle, shapes, tol,
};
use pcb_sexpr::Sexpr;

use crate::footprint::{find_list, read_number, read_xy};

/// A drilled hole. A slot runs from one end to the other; both ends of a round
/// hole are its center.
#[derive(Debug, Clone)]
pub struct Drill {
    pub ends: [Point; 2],
    pub diameter: f64,
}

impl Drill {
    fn new([width, height]: [f64; 2], place: Affine2) -> Option<Self> {
        let diameter = width.min(height);
        let reach = Point::new(width - diameter, height - diameter) * 0.5;
        (diameter > 0.0).then(|| Self {
            ends: [-reach, reach].map(|end| place.transform_point(end)),
            diameter,
        })
    }

    pub fn center(&self) -> Point {
        self.ends[0].midpoint(self.ends[1])
    }

    pub fn length(&self) -> f64 {
        self.ends[0].distance_to(self.ends[1]) + self.diameter
    }

    /// The opening, widened by `slack_mm` all around.
    pub fn opening(&self, slack_mm: f64) -> Result<ContourSet> {
        let [start, end] = self.ends;
        let line = ContourBuf::new(vec![PathCmd::move_to(start), PathCmd::line_to(end)]);
        fill(stroke(&line, self.diameter + 2.0 * slack_mm)?)
    }
}

/// The hole of a through-hole pad. One that gives no drill size counts as a
/// hole as large as the pad.
pub fn pad_drill(pad: &[Sexpr]) -> Option<Drill> {
    let place = placement(pad)?;
    let sizes: Vec<f64> = find_list(pad, "drill")
        .unwrap_or_default()
        .iter()
        .filter_map(read_number)
        .collect();
    let size = match sizes[..] {
        [] => read_xy(find_list(pad, "size")?).into(),
        [diameter] => [diameter, diameter],
        [width, height, ..] => [width, height],
    };
    Drill::new(size, place)
}

/// The copper of a pad. `None` when the pad has no size.
pub fn pad_copper(pad: &[Sexpr]) -> Result<Option<ContourSet>> {
    let (Some(place), Some(size)) = (placement(pad), find_list(pad, "size")) else {
        return Ok(None);
    };
    let (w, h) = read_xy(size);
    if w <= 0.0 || h <= 0.0 {
        return Ok(None);
    }
    // `(drill (offset x y))` moves the copper; the hole stays at `(at ...)`.
    let offset = find_list(pad, "drill")
        .and_then(|drill| find_list(drill, "offset"))
        .map_or(Point::ZERO, xy);
    let place = place.concat(Affine2::translation(offset));

    let shape = pad.get(3).and_then(Sexpr::atom_text).unwrap_or_default();
    let copper = match &*shape {
        "rect" => fill(shapes::rect(w, h)),
        "circle" => fill(shapes::circle(w)),
        "oval" => fill(shapes::obround(w, h)),
        "roundrect" => rounded_copper(pad, w, h),
        "trapezoid" => {
            let (dy, dx) = find_list(pad, "rect_delta").map_or((0.0, 0.0), read_xy);
            let (x, y, dx, dy) = (w / 2.0, h / 2.0, dx / 2.0, dy / 2.0);
            fill(shapes::closed_polygon(vec![
                Point::new(-x - dx, y + dy),
                Point::new(x + dx, y - dy),
                Point::new(x - dx, -y + dy),
                Point::new(-x + dx, -y - dy),
            ]))
        }
        "custom" => custom_copper(pad, w, h),
        _ => bail!("unknown pad shape {shape:?}"),
    }?;
    let contours = copper
        .to_contours()
        .into_iter()
        .map(|contour| contour.transformed(place));
    fill(contours).map(Some)
}

/// Where the pad's own frame lies on the footprint.
fn placement(pad: &[Sexpr]) -> Option<Affine2> {
    let at = find_list(pad, "at")?;
    let angle = at.get(3).and_then(read_number).unwrap_or(0.0);
    Some(Affine2::placement(xy(at), -angle, Mirror::NONE, 1.0))
}

fn fill(contours: impl IntoIterator<Item = ContourBuf>) -> Result<ContourSet> {
    let contours: Vec<ContourBuf> = contours.into_iter().collect();
    Ok(ContourSet::from_contours(
        &contours,
        FillRule::NonZero,
        Resolution::default(),
    )?)
}

fn stroke(path: &ContourBuf, width: f64) -> Result<Vec<ContourBuf>> {
    let accuracy = Resolution::default().accuracy;
    let outline = stroke_to_fill(
        std::slice::from_ref(path),
        StrokeStyle::round(width),
        accuracy,
    )?;
    Ok(outline.unwrap_or_default())
}

/// A rectangle whose corners are each chamfered or rounded.
fn rounded_copper(pad: &[Sexpr], w: f64, h: f64) -> Result<ContourSet> {
    let part = |name, default| {
        let ratio = find_list(pad, name)
            .and_then(|l| l.get(1))
            .and_then(read_number);
        ratio.unwrap_or(default) * w.min(h)
    };
    let cut = find_list(pad, "chamfer").unwrap_or_default();
    let chamfered = ["bottom_right", "top_right", "top_left", "bottom_left"]
        .map(|corner| cut.iter().any(|c| c.as_sym() == Some(corner)));
    let radius = part("roundrect_rratio", 0.25);
    let rounded = fill(shapes::rounded_rect(w, h, radius, chamfered.map(|c| !c)))?;
    let chamfer = part("chamfer_ratio", 0.0);
    let chamfered = fill(shapes::chamfered_rect(w, h, chamfer, chamfered))?;
    Ok(rounded.intersection(&chamfered)?)
}

/// The anchor of a custom pad and all of its primitives.
fn custom_copper(pad: &[Sexpr], w: f64, h: f64) -> Result<ContourSet> {
    let anchor = find_list(pad, "options")
        .and_then(|options| find_list(options, "anchor"))
        .and_then(|anchor| anchor.get(1)?.as_sym());
    let mut contours = Vec::from_iter(match anchor {
        Some("rect") => shapes::rect(w, h),
        _ => shapes::circle(w),
    });
    let primitives = find_list(pad, "primitives").unwrap_or_default();
    for primitive in primitives.iter().filter_map(Sexpr::as_list) {
        let Some(path) = graphic_path(primitive) else {
            continue;
        };
        let (width, filled) = graphic_paint(primitive);
        contours.extend(stroke(&path, width)?);
        if filled {
            contours.push(path);
        }
    }
    Ok(ContourSet::from_filled_contours(
        &contours,
        Resolution::default(),
    )?)
}

/// The path a `gr_*` or `fp_*` item draws. `None` when it is not a graphic or
/// lacks points.
pub fn graphic_path(item: &[Sexpr]) -> Option<ContourBuf> {
    let (_, kind) = item.first()?.as_sym()?.split_once('_')?;
    let point = |name| find_list(item, name).map(xy);
    let mut path = Vec::new();
    match kind {
        "line" => path.extend([
            PathCmd::move_to(point("start")?),
            PathCmd::line_to(point("end")?),
        ]),
        "arc" => {
            let [start, mid, end] = match point("mid") {
                // KiCad ignores an `angle` next to the three points.
                Some(mid) => [point("start")?, mid, point("end")?],
                // KiCad 5: `start` is the center, `end` the start of the arc.
                None => {
                    let angle = find_list(item, "angle")?;
                    let center = point("start")?;
                    let from = point("end")?;
                    let sweep = angle.get(1).and_then(read_number)?;
                    let turned = |degrees| {
                        let turn = Affine2::placement(center, degrees, Mirror::NONE, 1.0);
                        turn.transform_point(from - center)
                    };
                    [from, turned(sweep * 0.5), turned(sweep)]
                }
            };
            path.extend([PathCmd::move_to(start), arc_through(start, mid, end)]);
        }
        "circle" => {
            let (center, end) = (point("center")?, point("end")?);
            path.extend([
                PathCmd::move_to(end),
                PathCmd::arc_to(end, center, false),
                PathCmd::close(),
            ]);
        }
        "rect" => {
            let (a, c) = (point("start")?, point("end")?);
            let corners = vec![a, Point::new(c.x, a.y), c, Point::new(a.x, c.y)];
            return shapes::closed_polygon(corners);
        }
        "poly" => {
            for part in find_list(item, "pts")?.iter().filter_map(Sexpr::as_list) {
                let (start, arc) = match part.first().and_then(Sexpr::as_sym) {
                    Some("xy") => (xy(part), None),
                    Some("arc") => {
                        let point = |name| find_list(part, name).map(xy);
                        let (start, end) = (point("start")?, point("end")?);
                        (start, Some(arc_through(start, point("mid")?, end)))
                    }
                    _ => continue,
                };
                path.push(match path.is_empty() {
                    true => PathCmd::move_to(start),
                    false => PathCmd::line_to(start),
                });
                path.extend(arc);
            }
            path.push(PathCmd::close());
        }
        "curve" => {
            const CHORDS: usize = 32;
            let [_, a, b, c, d] = find_list(item, "pts")? else {
                return None;
            };
            let (a, b) = (xy(a.as_list()?), xy(b.as_list()?));
            let (c, d) = (xy(c.as_list()?), xy(d.as_list()?));
            path.push(PathCmd::move_to(a));
            path.extend((1..=CHORDS).map(|i| {
                let t = i as f64 / CHORDS as f64;
                let u = 1.0 - t;
                let ends = a * (u * u * u) + d * (t * t * t);
                PathCmd::line_to(ends + b * (3.0 * u * u * t) + c * (3.0 * u * t * t))
            }));
        }
        _ => return None,
    }
    Some(ContourBuf::new(path))
}

/// Whether a path is one circle. Some libraries draw circles as arcs of 359
/// degrees.
pub fn is_circle(path: &ContourBuf) -> bool {
    matches!(path.segments().next(), Some(Segment::Arc(arc)) if arc.sweep_radians() > 0.95 * TAU)
}

/// The stroke width of a custom pad's primitive, and whether it is filled.
fn graphic_paint(item: &[Sexpr]) -> (f64, bool) {
    let kind = item.first().and_then(Sexpr::as_sym).unwrap_or_default();
    let width = find_list(find_list(item, "stroke").unwrap_or(item), "width")
        .and_then(|width| width.get(1))
        .and_then(read_number)
        .unwrap_or(0.0);
    // KiCad plots hatched primitives solid.
    let filled = matches!(kind, "gr_circle" | "gr_rect" | "gr_poly")
        && match find_list(item, "fill").and_then(|fill| fill.get(1)?.as_sym()) {
            Some(fill) => !matches!(fill, "no" | "none"),
            None => kind == "gr_poly" || width == 0.0,
        };
    // KiCad draws a shape that has neither a stroke nor a fill 0.1 mm wide.
    let width = if width <= 0.0 && !filled { 0.1 } else { width };
    (width, filled)
}

/// The arc from `start` through `mid` to `end`; a line when they are collinear.
fn arc_through(start: Point, mid: Point, end: Point) -> PathCmd {
    let (m, e) = (mid - start, end - start);
    let cross = m.x * e.y - m.y * e.x;
    if cross.abs() <= tol::EPSILON_MM {
        return PathCmd::line_to(end);
    }
    let (mm, ee) = (m.x * m.x + m.y * m.y, e.x * e.x + e.y * e.y);
    let center = start + Point::new(e.y * mm - m.y * ee, m.x * ee - e.x * mm) * (0.5 / cross);
    PathCmd::arc_to(end, center, cross < 0.0)
}

fn xy(list: &[Sexpr]) -> Point {
    let (x, y) = read_xy(list);
    Point::new(x, y)
}

/// Center of a region's area.
pub fn centroid(region: &ContourSet) -> Point {
    let (sum, twice_area) = region
        .edges()
        .fold((Point::ZERO, 0.0), |(sum, area), (a, b)| {
            let cross = a.x * b.y - a.y * b.x;
            (sum + (a + b) * cross, area + cross)
        });
    sum / (3.0 * twice_area)
}

pub fn bounds(region: &ContourSet) -> [f64; 4] {
    let bbox = region.bbox();
    [bbox.min.x, bbox.min.y, bbox.max.x, bbox.max.y]
}
