//! Library footprints: their size, and the text of one placed on a board.
//!
//! [`instantiate`] is the put half of the footprint lens whose get half is
//! `pcb_sexpr::board::transform_board_instance_footprint_to_standalone`. It
//! writes what KiCad 10 writes for a library footprint placed at a pose,
//! checked against pcbnew on every footprint of the standard library.

use anyhow::{Context, Result, bail};
use pcb_sch::kicad_identity::{footprint_kiid_path, uuid_for_path};
use pcb_sexpr::edit::{Edit, apply};
use pcb_sexpr::formatter::quote_string;
use pcb_sexpr::kicad::decode_embedded_payload;
use pcb_sexpr::kicad::footprint::embedded_file_checksum;
use pcb_sexpr::{Arena, Node, Span};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::board::{
    FORMAT_VERSION, Footprint, Property, child, child_list, child_numbers, child_text,
    format_version, number, tag,
};
use super::geometry::{heading, resized, rotate};
use super::hierplace::{Rect, merge};
use super::saved::{FOOTPRINT_ORDER, MANDATORY, PAD_ORDER, as_saved, before, double_text};
use super::view::{Flags, FootprintView};

/// A library footprint in the KiCad 10 format.
pub struct LibFootprint {
    pub text: String,
    /// The side the library geometry is already drawn on.
    back: bool,
    /// Bounding box around the origin, without the fabrication layers.
    pub bbox: Option<Rect>,
    /// The files the footprint embeds, such as its 3D model, by name.
    pub files: BTreeMap<String, EmbeddedFile>,
}

/// An embedded `(file ...)` with its payload, as a board holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedFile {
    /// The compressed, encoded file. KiCad keeps the payload as it is when
    /// it saves, while the checksum beside it depends on the KiCad version
    /// that wrote it. See [`same_file`].
    pub payload: String,
    /// Whether it is a 3D model, which only its footprint refers to.
    pub model: bool,
    pub text: String,
}

/// Whether two payloads hold the same file. The same bytes can be compressed
/// in more than one way, so payloads that differ as text are the same file
/// when they decode to the same bytes. One that does not decode is no file.
pub fn same_file(a: &str, b: &str) -> bool {
    let decoded = |payload: &str| decode_embedded_payload(payload.as_bytes()).ok();
    a == b || decoded(a).is_some_and(|file| Some(file) == decoded(b))
}

/// The names a board can hold a model called `name` by, best first: its own,
/// then `part-1a2b3c4d.step` with the start of its checksum, which goes on
/// again for each such name that another file has.
pub fn board_names(name: &str, payload: &str) -> impl Iterator<Item = String> {
    std::iter::successors(Some(name.to_string()), move |name| {
        let file = decode_embedded_payload(payload.as_bytes());
        let checksum = embedded_file_checksum(&file.unwrap_or_else(|_| payload.into()));
        let checksum = checksum[..8].to_lowercase();
        Some(match name.rsplit_once('.') {
            Some((stem, extension)) => format!("{stem}-{checksum}.{extension}"),
            None => format!("{name}-{checksum}"),
        })
    })
}

/// Library footprints by FPID.
pub type Library = BTreeMap<String, LibFootprint>;

/// What a footprint that stays on the board is compared with in its library.
#[derive(Debug, Default)]
pub struct Source {
    /// The payloads of the files it embeds, by name.
    pub files: BTreeMap<String, String>,
    /// The values of its fields, by name.
    pub fields: BTreeMap<String, String>,
}

/// Library footprints by FPID.
pub type Sources = BTreeMap<String, Source>;

/// The `.kicad_mod` files in `paths`, read as the files are, whatever KiCad
/// wrote them.
pub fn sources(paths: &BTreeMap<&str, &Path>) -> Result<Sources> {
    let mut sources = Sources::new();
    for (fpid, path) in paths {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read footprint {}", path.display()))?;
        let arena = Arena::new();
        let root = arena
            .parse(&text)
            .map_err(|e| anyhow::anyhow!("footprint {}: {e}", path.display()))?;
        let items = root.as_list().unwrap_or_default();
        let files = child_list(items, "embedded_files").unwrap_or_default();
        let files = files.iter().filter_map(|file| {
            let (name, file) = embedded_file(&text, file)?;
            Some((name, file.payload))
        });
        let fields = items.iter().filter_map(|item| {
            let name = property_name(item)?.to_string();
            Some((name, property_value(item)?.to_string()))
        });
        let source = Source {
            files: files.collect(),
            fields: fields.collect(),
        };
        sources.insert(fpid.to_string(), source);
    }
    Ok(sources)
}

impl LibFootprint {
    pub fn parse(text: String) -> Result<Self> {
        let arena = Arena::new();
        let root = arena.parse(&text)?;
        let items = root.as_list().context("footprint is not a list")?;
        if tag(root) != Some("footprint") || format_version(&text) != Some(FORMAT_VERSION) {
            bail!("not a footprint in KiCad format {FORMAT_VERSION}");
        }
        let files = child_list(items, "embedded_files");
        let files = files
            .unwrap_or_default()
            .iter()
            .filter_map(|file| embedded_file(&text, file))
            .collect();
        let back = child_text(items, "layer") == Some("B.Cu");
        Ok(Self {
            bbox: bbox(
                items,
                Pose {
                    back,
                    ..Pose::default()
                },
                Frame::Library,
            ),
            back,
            files,
            text,
        })
    }

    /// The footprint with the embedded models in `names` renamed.
    pub fn with_models_renamed(&self, names: &BTreeMap<String, String>) -> Result<Self> {
        let arena = Arena::new();
        let root = arena.parse(&self.text)?;
        let items = root.as_list().context("footprint is not a list")?;
        let files = child_list(items, "embedded_files").unwrap_or_default();
        let files = files
            .iter()
            .filter_map(|file| child(file.as_list()?, "name")?.as_list()?.get(1))
            .map(|name| (name, ""));
        let links = items
            .iter()
            .filter(|item| tag(item) == Some("model"))
            .filter_map(|model| Some((model.as_list()?.get(1)?, "kicad-embed://")));
        let edits = files.chain(links).filter_map(|(node, scheme)| {
            let name = names.get(node.as_atom()?.strip_prefix(scheme)?)?;
            Some(Edit {
                span: node.span(),
                text: quote_string(&format!("{scheme}{name}")),
            })
        });
        Self::parse(apply(&self.text, edits.collect()))
    }

    /// Transform from the authored side, rather than an assumed front side.
    fn transform(&self, pose: Pose) -> Pose {
        Pose {
            back: pose.back != self.back,
            ..pose
        }
    }

    /// The room the footprint takes among others: its bounding box, or for
    /// a footprint of text alone the half-millimetre square that KiCad
    /// gives a footprint with nothing to measure.
    pub fn room(&self) -> Rect {
        self.bbox.unwrap_or((-250_000, -250_000, 500_000, 500_000))
    }

    pub fn bbox_at(&self, pose: Pose) -> Option<Rect> {
        let arena = Arena::new();
        let root = arena.parse(&self.text).ok()?;
        bbox(root.as_list()?, self.transform(pose), Frame::Library)
    }
}

/// An embedded `(file ...)` node that carries data, by name.
pub fn embedded_file(src: &str, file: &Node<'_>) -> Option<(String, EmbeddedFile)> {
    let parts = file.as_list().filter(|_| tag(file) == Some("file"))?;
    let name = child_text(parts, "name")?;
    let data = child(parts, "data").filter(|data| data.as_list().is_some_and(|d| d.len() > 1))?;
    let payload: String = src[data.span().start..data.span().end]
        .split('|')
        .nth(1)
        .unwrap_or("")
        .split_ascii_whitespace()
        .collect();
    let model = child_text(parts, "type") == Some("model");
    let rest: Vec<String> = parts[1..]
        .iter()
        .filter(|part| tag(part) != Some("name"))
        .map(|part| {
            if tag(part) == Some("data") {
                data_text(&payload)
            } else {
                src[part.span().start..part.span().end].to_string()
            }
        })
        .collect();
    let text = format!("(file (name {}) {})", quote_string(name), rest.join(" "));
    Some((
        name.to_string(),
        EmbeddedFile {
            payload,
            model,
            text,
        },
    ))
}

/// The names of the files a placed footprint lists in its own
/// `(embedded_files ...)`. The board holds their payloads.
pub fn embedded_names<'a>(footprint: &'a [Node<'a>]) -> BTreeSet<&'a str> {
    let files = child_list(footprint, "embedded_files");
    files
        .unwrap_or_default()
        .iter()
        .filter_map(|file| child_text(file.as_list()?, "name"))
        .collect()
}

/// The `.kicad_mod` files in `sources` as KiCad 10 saves them, by FPID,
/// whatever wrote them: see [`as_saved`].
pub fn load(sources: &BTreeMap<&str, &Path>) -> Result<Library> {
    let read = |path: &Path| {
        let text = std::fs::read_to_string(path).context("Failed to read it")?;
        LibFootprint::parse(as_saved(&text)?)
    };
    sources
        .iter()
        .map(|(fpid, path)| {
            let footprint = read(path).with_context(|| format!("footprint {}", path.display()))?;
            Ok((fpid.to_string(), footprint))
        })
        .collect()
}

/// Where a footprint sits: position in nanometres, rotation in degrees, side.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Pose {
    pub x: i64,
    pub y: i64,
    pub rotation: f64,
    pub back: bool,
}

impl Pose {
    /// A point of a placed footprint, in millimetres, on the board. A placed
    /// footprint stores its points mirrored for its side but not rotated.
    fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        let (x, y) = rotate((nm(x), nm(y)), self.rotation);
        ((self.x + x) as f64, (self.y + y) as f64)
    }

    /// A point of a library footprint, in millimetres, on the board.
    fn place(&self, x: f64, y: f64) -> (f64, f64) {
        let (x, y) = self.stored(x, y);
        self.apply(x as f64 / 1e6, y as f64 / 1e6)
    }

    /// A point of a library footprint, in millimetres, where it is on the
    /// board, in nanometres: mirrored for the side, then turned once.
    fn board(&self, x: f64, y: f64) -> (i64, i64) {
        let mirrored = (nm(x), if self.back { -nm(y) } else { nm(y) });
        let (x, y) = rotate(mirrored, self.rotation);
        (self.x + x, self.y + y)
    }

    /// A point of a library footprint, in millimetres, as a board stores it,
    /// in nanometres. KiCad keeps points in board coordinates and turns them
    /// back when it saves, so off the four right angles a point can come back
    /// a nanometre from where the library has it.
    fn stored(&self, x: f64, y: f64) -> (i64, i64) {
        let mirrored = (nm(x), if self.back { -nm(y) } else { nm(y) });
        if self.is_cardinal() {
            mirrored
        } else {
            rotate(rotate(mirrored, self.rotation), -self.rotation)
        }
    }

    fn is_cardinal(&self) -> bool {
        self.rotation.rem_euclid(90.0) == 0.0
    }
}

pub fn nm(mm: f64) -> i64 {
    (mm * 1e6).round() as i64
}

/// Nanometres as KiCad writes millimetres.
pub fn mm(nm: i64) -> String {
    let (whole, frac) = (nm.unsigned_abs() / 1_000_000, nm.unsigned_abs() % 1_000_000);
    let sign = if nm < 0 { "-" } else { "" };
    if frac == 0 {
        return format!("{sign}{whole}");
    }
    format!(
        "{sign}{whole}.{}",
        format!("{frac:06}").trim_end_matches('0')
    )
}

/// The bounding box of a footprint's shapes and pads. Fabrication layers and
/// text do not count.
pub fn bbox(items: &[Node<'_>], pose: Pose, frame: Frame) -> Option<Rect> {
    items
        .iter()
        .filter_map(|item| item_bbox(item, pose, frame, |layer| !layer.ends_with(".Fab")))
        .reduce(merge)
}

/// Whose points a footprint's nodes hold: a library's, or a placed
/// footprint's, which are already mirrored for its side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame {
    Library,
    Board,
}

/// The bounding box of the board outline: the shapes on `Edge.Cuts`.
pub fn outline_bbox(items: &[Node<'_>]) -> Option<Rect> {
    items
        .iter()
        .filter_map(|item| {
            let on_outline = |layer: &str| layer == "Edge.Cuts";
            item_bbox(item, Pose::default(), Frame::Board, on_outline)
        })
        .filter(|rect| rect.2 > 0)
        .reduce(merge)
}

/// The bounding box of a pad, a shape or a track on a layer `on_layer` accepts.
pub fn item_bbox(
    item: &Node<'_>,
    pose: Pose,
    frame: Frame,
    on_layer: impl Fn(&str) -> bool,
) -> Option<Rect> {
    let list = item.as_list()?;
    let kind = tag(item)?;
    let on_board = |x: f64, y: f64| match frame {
        Frame::Library => pose.place(x, y),
        Frame::Board => pose.apply(x, y),
    };

    if kind == "pad" {
        let at = child_numbers(list, "at");
        let size = child_numbers(list, "size");
        let (x, y) = (*at.first()?, *at.get(1)?);
        let (cx, cy) = on_board(x, y);
        let stored = at.get(2).copied().unwrap_or(0.0);
        let angle = match frame {
            Frame::Library => pose.pad_angle(stored),
            Frame::Board => stored,
        };
        let (sin, cos) = angle.to_radians().sin_cos();
        let (w, h) = (size.first()? * 1e6 / 2.0, size.get(1)? * 1e6 / 2.0);
        let (hw, hh) = (
            (w * cos).abs() + (h * sin).abs(),
            (w * sin).abs() + (h * cos).abs(),
        );
        let anchor = bounds(&[(cx - hw, cy - hh), (cx + hw, cy + hh)], 0);
        // The shapes a custom pad is made of are drawn around its centre and
        // turn with it. A board stores the angle the pad has on the board.
        let turn = match frame {
            Frame::Library => stored,
            Frame::Board => stored - pose.rotation,
        };
        let around_pad = |px: f64, py: f64| {
            let (dx, dy) = rotate((nm(px), nm(py)), turn);
            on_board(x + dx as f64 / 1e6, y + dy as f64 / 1e6)
        };
        let shapes = child_list(list, "primitives");
        let shapes = shapes.unwrap_or_default().iter().filter_map(|shape| {
            let kind = tag(shape)?.strip_prefix("gr_")?;
            shape_bbox(shape.as_list()?, kind, &around_pad)
        });
        return Some(shapes.fold(anchor, merge));
    }

    let shape = match kind {
        "segment" => "line",
        "arc" => "arc",
        _ => kind.strip_prefix("fp_").or(kind.strip_prefix("gr_"))?,
    };
    if !on_layer(child_text(list, "layer")?) {
        return None;
    }
    shape_bbox(list, shape, &on_board)
}

/// The bounding box of the `shape` that `list` describes, each of whose
/// points `place` puts on the board, with its stroke.
fn shape_bbox(
    list: &[Node<'_>],
    shape: &str,
    place: &dyn Fn(f64, f64) -> (f64, f64),
) -> Option<Rect> {
    let point = |name: &str| {
        let xy = child_numbers(list, name);
        Some(place(*xy.first()?, *xy.get(1)?))
    };
    let width = child(list, "stroke")
        .and_then(|stroke| child_numbers(stroke.as_list()?, "width").first().copied())
        .or_else(|| child_numbers(list, "width").first().copied())
        .map_or(0, nm);
    let points = match shape {
        "line" => vec![point("start")?, point("end")?],
        "rect" => {
            let (start, end) = (child_numbers(list, "start"), child_numbers(list, "end"));
            let (x0, y0, x1, y1) = (*start.first()?, *start.get(1)?, *end.first()?, *end.get(1)?);
            [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
                .map(|(x, y)| place(x, y))
                .to_vec()
        }
        "circle" => {
            let (center, end) = (point("center")?, point("end")?);
            let radius = (end.0 - center.0).hypot(end.1 - center.1);
            vec![
                (center.0 - radius, center.1 - radius),
                (center.0 + radius, center.1 + radius),
            ]
        }
        "arc" => arc_points(point("start")?, point("mid")?, point("end")?),
        "poly" | "curve" => child(list, "pts")?
            .as_list()?
            .iter()
            .filter(|xy| tag(xy) == Some("xy"))
            .filter_map(|xy| {
                let xy: Vec<f64> = xy.as_list()?[1..].iter().filter_map(number).collect();
                Some(place(*xy.first()?, *xy.get(1)?))
            })
            .collect(),
        _ => return None,
    };
    (!points.is_empty()).then(|| bounds(&points, width / 2))
}

pub fn bounds(points: &[(f64, f64)], inflate: i64) -> Rect {
    let fold = |pick: fn(&(f64, f64)) -> f64, min: bool| {
        let values = points.iter().map(pick);
        let value = if min {
            values.fold(f64::INFINITY, f64::min)
        } else {
            values.fold(f64::NEG_INFINITY, f64::max)
        };
        value.round() as i64
    };
    let (left, right) = (
        fold(|p| p.0, true) - inflate,
        fold(|p| p.0, false) + inflate,
    );
    let (top, bottom) = (
        fold(|p| p.1, true) - inflate,
        fold(|p| p.1, false) + inflate,
    );
    (left, top, right - left, bottom - top)
}

/// The points that bound the arc through `start`, `mid` and `end`: its ends,
/// and the circle's extreme points that the arc passes.
fn arc_points(start: (f64, f64), mid: (f64, f64), end: (f64, f64)) -> Vec<(f64, f64)> {
    let mut points = vec![start, end];
    let (ax, ay, bx, by, cx, cy) = (start.0, start.1, mid.0, mid.1, end.0, end.1);
    let d = 2.0 * (ax * (by - cy) + bx * (cy - ay) + cx * (ay - by));
    if d.abs() < 1e-9 {
        return points;
    }
    let (a2, b2, c2) = (ax * ax + ay * ay, bx * bx + by * by, cx * cx + cy * cy);
    let ox = (a2 * (by - cy) + b2 * (cy - ay) + c2 * (ay - by)) / d;
    let oy = (a2 * (cx - bx) + b2 * (ax - cx) + c2 * (bx - ax)) / d;
    let radius = (ax - ox).hypot(ay - oy);
    let angle = |p: (f64, f64)| (p.1 - oy).atan2(p.0 - ox);
    let turn = std::f64::consts::TAU;
    // Whether `a` lies on the way from `from` to `to` by increasing angle.
    let between =
        |a: f64, from: f64, to: f64| (a - from).rem_euclid(turn) <= (to - from).rem_euclid(turn);
    let (from, to) = if between(angle(mid), angle(start), angle(end)) {
        (angle(start), angle(end))
    } else {
        (angle(end), angle(start))
    };
    for quarter in 0..4 {
        let a = quarter as f64 * turn / 4.0;
        if between(a, from, to) {
            points.push((ox + radius * a.cos(), oy + radius * a.sin()));
        }
    }
    points
}

/// The UUID of a new footprint, the same on every machine. The board can
/// still hold the UUID of an earlier footprint of this name, on a footprint
/// renamed since; `nth` counts past those.
pub fn footprint_uuid(path: &str, fpid: &str, nth: usize) -> String {
    uuid_for_path(&format!("{path}\0{fpid}{}", again(nth)))
}

/// The UUID of a new group, with `nth` as for [`footprint_uuid`].
pub fn group_uuid(path: &str, nth: usize) -> String {
    uuid_for_path(&format!("{path}\0{}", again(nth)))
}

fn again(nth: usize) -> String {
    match nth {
        0 => String::new(),
        nth => format!("\0{nth}"),
    }
}

/// The UUIDs of the items in `text`.
pub fn uuids(text: &str) -> impl Iterator<Item = &str> {
    let open = "(uuid \"";
    text.match_indices(open)
        .filter_map(move |(at, _)| text[at + open.len()..].split('"').next())
}

/// The UUID of something a footprint owns, such as its third pad.
pub fn child_uuid(footprint_uuid: &str, kind: &str, key: &str) -> String {
    uuid_for_path(&format!("{footprint_uuid}/{kind}/{key}"))
}

/// The UUID of a field the netlist sets, which marks it as the netlist's.
///
/// A field on a board is from the netlist, the library or a person, and only
/// the board can say which once the netlist no longer has it. KiCad keeps the
/// UUID when it saves, and gives a field someone adds a random one.
pub fn field_uuid(footprint_uuid: &str, name: &str) -> String {
    child_uuid(footprint_uuid, "field", name)
}

/// The UUID of a field that is the library's, or was the netlist's.
fn unmarked_uuid(footprint_uuid: &str, name: &str) -> String {
    child_uuid(footprint_uuid, "property", name)
}

/// A field on the board whose UUID does not say whose it is.
pub struct Mismarked<'a> {
    pub field: &'a Property<'a>,
    /// The UUID it should have.
    pub uuid: String,
    /// The netlist set it and no longer does. It has its library's value
    /// again, or goes when the library has none.
    pub dropped: bool,
}

/// The fields of `footprint` whose mark is not what `view` says. A field that
/// someone renamed has the mark of its old name; it is theirs, and gives the
/// mark up when the netlist sets a field of that name. KiCad's four fields
/// are on every footprint and need no mark.
pub fn mismarked<'a>(footprint: &'a Footprint<'a>, view: &FootprintView) -> Vec<Mismarked<'a>> {
    let mark = |name: &str| field_uuid(footprint.uuid, name);
    let set: BTreeMap<&str, String> = view
        .fields
        .iter()
        .map(|(name, _)| (name.as_str(), mark(name)))
        .collect();
    let fields = footprint.properties.iter();
    let fields = fields.filter(|field| !MANDATORY.contains(&field.name));
    fields
        .filter_map(|field| {
            let uuid = child_text(field.node.as_list()?, "uuid").unwrap_or_default();
            let own = mark(field.name);
            if set.contains_key(field.name) {
                return (uuid != own).then_some(Mismarked {
                    field,
                    uuid: own,
                    dropped: false,
                });
            }
            let dropped = uuid == own;
            (dropped || set.values().any(|mark| mark == uuid)).then(|| Mismarked {
                field,
                uuid: unmarked_uuid(footprint.uuid, field.name),
                dropped,
            })
        })
        .collect()
}

/// The field sync adds to a footprint that has none of that name: hidden, on
/// the silkscreen of the footprint's side, in KiCad's default text size.
pub fn new_field(name: &str, value: &str, back: bool, footprint_uuid: &str) -> String {
    format!(
        "(property {} {} (at 0 0 0) (layer \"{}.SilkS\") (hide yes) (uuid \"{}\") \
         (effects (font (size 1.27 1.27) (thickness {FIELD_THICKNESS}))))",
        quote_string(name),
        quote_string(value),
        if back { "B" } else { "F" },
        field_uuid(footprint_uuid, name),
    )
}

/// The stroke width of the text of a field that is not one of KiCad's four,
/// in millimetres. When KiCad loads such a field on a board, it starts from
/// the board's width for text on the fabrication layers, which this is
/// unless the designer changed it.
const FIELD_THICKNESS: &str = "0.15";

/// The `property` with that stroke width, unless it gives its own. A
/// library can leave it out; a board that KiCad saved never does.
fn with_thickness(property: &str) -> Result<String> {
    let arena = Arena::new();
    let root = arena.parse(property)?;
    let effects = child(root.as_list().unwrap_or_default(), "effects");
    let font = effects.and_then(|effects| child(effects.as_list()?, "font")?.as_list());
    let Some(font) = font.filter(|font| child(font, "thickness").is_none()) else {
        return Ok(property.to_string());
    };
    // KiCad writes it after the face, the size and the line spacing.
    let earlier = ["face", "size", "line_spacing"];
    let earlier = |part: &&Node<'_>| tag(part).is_none_or(|tag| earlier.contains(&tag));
    let at = font.iter().rev().find(earlier).map(|part| part.span().end);
    let at = at.context("font is empty")?;
    let width = Edit {
        span: Span::new(at, at),
        text: format!(" (thickness {FIELD_THICKNESS})"),
    };
    Ok(apply(property, vec![width]))
}

/// The words of `(attr ...)` in the order KiCad writes them.
pub(super) const ATTR_ORDER: &[&str] = &[
    "smd",
    "through_hole",
    "board_only",
    "exclude_from_pos_files",
    "exclude_from_bom",
    "allow_missing_courtyard",
    "dnp",
    "allow_soldermask_bridges",
];

/// The `(attr ...)` list for a footprint with `flags`, keeping the tokens of
/// `existing` that sync does not own. `None` when the list would be empty.
pub fn attr_text(existing: Option<&Node<'_>>, flags: Flags) -> Option<String> {
    let owned = [
        ("exclude_from_pos_files", flags.exclude_from_pos),
        ("exclude_from_bom", flags.exclude_from_bom),
        ("dnp", flags.dnp),
    ];
    let mut tokens: Vec<&str> = existing
        .and_then(|node| node.as_list())
        .map(|list| list[1..].iter().filter_map(Node::as_sym).collect())
        .unwrap_or_default();
    tokens.retain(|token| owned.iter().all(|(name, _)| name != token));
    tokens.extend(owned.iter().filter(|(_, set)| *set).map(|(name, _)| *name));
    tokens.sort_by_key(|token| {
        ATTR_ORDER
            .iter()
            .position(|o| o == token)
            .unwrap_or(ATTR_ORDER.len())
    });
    (!tokens.is_empty()).then(|| format!("(attr {})", tokens.join(" ")))
}

/// The flags a board footprint's `(attr ...)` sets.
pub fn attr_flags(attr: Option<&Node<'_>>) -> Flags {
    let has = |name: &str| {
        attr.and_then(|node| node.as_list())
            .is_some_and(|list| list[1..].iter().any(|token| token.as_sym() == Some(name)))
    };
    Flags {
        dnp: has("dnp"),
        exclude_from_bom: has("exclude_from_bom"),
        exclude_from_pos: has("exclude_from_pos_files"),
    }
}

/// What a footprint has on a board and not in a library. KiCad writes
/// them before `(attr ...)`.
const PLACED: &[&str] = &["uuid", "at", "path", "sheetname", "sheetfile"];

/// Whether KiCad writes a footprint's `(kind ...)` before its `(attr ...)`.
fn before_attr(kind: &str) -> bool {
    PLACED.contains(&kind) || before(FOOTPRINT_ORDER, "attr").contains(&kind)
}

/// The index of the footprint child after which `(attr ...)` goes.
pub fn attr_anchor(footprint: &[Node<'_>]) -> usize {
    let last = footprint
        .iter()
        .rposition(|item| tag(item).is_none_or(before_attr));
    last.unwrap_or(0)
}

/// The index of the pad child after which a `(name ...)` that the pad lacks
/// goes: the last that KiCad writes before it.
pub fn pad_anchor(pad: &[Node<'_>], name: &str) -> usize {
    let before = before(PAD_ORDER, name);
    let last = pad
        .iter()
        .rposition(|item| tag(item).is_none_or(|t| before.contains(&t)));
    last.unwrap_or(0)
}

/// `(name "value")`.
pub fn quoted(name: &str, value: &str) -> String {
    format!("({name} {})", quote_string(value))
}

/// The footprints a symbol accepts, which KiCad keeps on a footprint as a
/// property that is not a field. A new footprint has its library's, not
/// those of the footprint it replaces.
const FILTERS: &str = "ki_fp_filters";

/// The placed footprint a new one replaces. The new footprint keeps its
/// UUIDs, so what refers to it still does, and its fields as the designer
/// arranged them.
pub struct Donor<'a> {
    pub src: &'a str,
    pub footprint: &'a Footprint<'a>,
}

/// Where a new footprint goes.
#[derive(Clone, Copy)]
pub struct Spot<'a> {
    pub uuid: &'a str,
    pub pose: Pose,
    pub locked: bool,
    /// The layers the board has, when it is known: a footprint's zones are
    /// on those of their layers that the board has.
    pub board_layers: Option<&'a BTreeSet<&'a str>>,
}

/// What a pad has for each copper layer, in the order KiCad writes them in a
/// `(layer ...)` of the pad's `(padstack ...)`. The pad itself has those of
/// the front.
const PER_LAYER: &[&str] = &[
    "size",
    "rect_delta",
    "offset",
    "roundrect_rratio",
    "chamfer_ratio",
    "chamfer",
    "thermal_bridge_angle",
    "thermal_gap",
    "thermal_bridge_width",
    "clearance",
    "zone_connect",
];

/// The library footprint `src` seen from its other side: each pad whose
/// copper differs by layer has that of its front and that of its back
/// swapped. [`Placer`] mirrors what this leaves where it is.
fn turned_over(src: &str) -> Result<Cow<'_, str>> {
    if !src.contains("(padstack") {
        return Ok(Cow::Borrowed(src));
    }
    let arena = Arena::new();
    let root = arena.parse(src)?;
    let raw = |node: &Node<'_>| &src[node.span().start..node.span().end];
    let mut edits = Vec::new();
    let items = root.as_list().unwrap_or_default();
    for pad in items.iter().filter(|item| tag(item) == Some("pad")) {
        let list = pad.as_list().unwrap_or_default();
        let Some(padstack) = child(list, "padstack") else {
            continue;
        };
        let number = list.get(1).and_then(Node::as_atom).unwrap_or("");
        let stack = padstack.as_list().unwrap_or_default();
        let mode = child_text(stack, "mode").unwrap_or("");
        if mode != "front_inner_back" {
            bail!("pad {number} has a `{mode}` padstack, which sync cannot place on the back yet");
        }
        let mut layers = stack.iter().filter(|part| tag(part) == Some("layer"));
        let back_layer = layers.find(|layer| {
            let name = layer.as_list().and_then(|layer| layer.get(1));
            name.and_then(Node::as_atom) == Some("B.Cu")
        });
        let back = back_layer.and_then(Node::as_list).unwrap_or_default();
        let back_shape = child_list(back, "shape").and_then(|shape| shape.get(1));
        let (Some(front_shape), Some(back_shape)) = (list.get(3), back_shape) else {
            bail!("pad {number} has a padstack that does not say what its back is");
        };
        let drill = child_list(list, "drill").unwrap_or_default();
        let unknown = back[2..].iter().find(|part| {
            tag(part).is_none_or(|kind| kind != "shape" && !PER_LAYER.contains(&kind))
        });
        let custom = [front_shape, back_shape]
            .into_iter()
            .find(|shape| shape.as_sym() == Some("custom"));
        if let Some(part) = unknown.or(custom) {
            bail!(
                "pad {number} has `{}` in its padstack, which sync cannot place on the back yet",
                raw(part)
            );
        }

        // A layer KiCad has given what the front had always says how it
        // connects to zones, and the pad itself only when that is its own.
        let front = |kind: &str| child(if kind == "offset" { drill } else { list }, kind);
        let mut to_back = format!("(layer \"B.Cu\" (shape {})", raw(front_shape));
        for kind in PER_LAYER {
            match front(kind) {
                Some(part) => {
                    to_back.push_str(&format!(" {}", raw(part)));
                    edits.push(Edit::delete(part.span()));
                }
                None if *kind == "zone_connect" => to_back.push_str(" (zone_connect -1)"),
                None => {}
            }
        }
        to_back.push(')');
        let mut to_front = String::new();
        for part in &back[2..] {
            match tag(part) {
                Some("shape") => edits.push(Edit {
                    span: front_shape.span(),
                    text: raw(back_shape).to_string(),
                }),
                Some("offset") => edits.extend(drill.last().map(|last| Edit {
                    span: Span::new(last.span().end, last.span().end),
                    text: format!(" {}", raw(part)),
                })),
                Some("zone_connect") if child_numbers(back, "zone_connect") == [-1.0] => {}
                _ => to_front.push_str(&format!("{} ", raw(part))),
            }
        }
        if !to_front.is_empty() {
            edits.push(Edit {
                span: Span::new(padstack.span().start, padstack.span().start),
                text: to_front,
            });
        }
        edits.extend(back_layer.map(|layer| Edit {
            span: layer.span(),
            text: to_back,
        }));
    }
    Ok(Cow::Owned(apply(src, edits)))
}

/// `library` as the footprint of component `path`, at `spot`.
pub fn instantiate(
    library: &LibFootprint,
    path: &str,
    view: &FootprintView,
    spot: Spot<'_>,
    donor: Option<&Donor<'_>>,
) -> Result<String> {
    let Spot {
        uuid,
        pose,
        locked,
        board_layers,
    } = spot;
    let transform = library.transform(pose);
    let turned;
    let src = if transform.back {
        turned = turned_over(&library.text)?;
        turned.as_ref()
    } else {
        library.text.as_str()
    };
    let arena = Arena::new();
    let root = arena.parse(src)?;
    let items = root.as_list().context("footprint is not a list")?;
    let placer = Placer {
        src,
        pose: transform,
        board_layers,
    };
    let raw = |node: &Node<'_>| &src[node.span().start..node.span().end];
    let id = |kind: &str, key: &str| format!("(uuid \"{}\")", child_uuid(uuid, kind, key));

    // Fields: KiCad's four first, then the library's, then the replaced
    // footprint's, then the netlist's.
    let mismarked = donor.map_or_else(Vec::new, |donor| mismarked(donor.footprint, view));
    let mut fields: Vec<(String, String)> = Vec::new();
    let library_field = |name: &str| -> Result<Option<String>> {
        let Some(node) = items.iter().find(|item| property_name(item) == Some(name)) else {
            return Ok(None);
        };
        let hide = name == "Value" && child(node.as_list().unwrap_or_default(), "hide").is_none();
        let text = placer.emit(node, Angle::Text)?;
        Ok(Some(with_child(&text, &id("property", name), hide)?))
    };
    let donor_field = |name: &str| -> Result<Option<String>> {
        let Some((donor, property)) = donor.and_then(|d| Some((d, d.footprint.property(name)?)))
        else {
            return Ok(None);
        };
        let span = property.node.span();
        let mut text = donor.src[span.start..span.end].to_string();
        if let Some(wrong) = mismarked.iter().find(|wrong| wrong.field.name == name) {
            if wrong.dropped {
                let library = items.iter().find(|item| property_name(item) == Some(name));
                let Some(value) = library.and_then(property_value) else {
                    return Ok(None);
                };
                text = with_value(&text, value)?;
            }
            text = with_child(&text, &quoted("uuid", &wrong.uuid), false)?;
        }
        Ok(Some(text))
    };
    for name in ["Reference", "Value", "Datasheet", "Description"] {
        let text = match (donor_field(name)?, library_field(name)?) {
            (Some(text), _) | (None, Some(text)) => text,
            (None, None) => format!(
                "(property \"{name}\" \"\" (at 0 0 {}) (layer \"{}.Fab\") (hide yes) {} \
                 (effects (font (size 1.27 1.27)){}))",
                angle_text(pose.text_angle(0.0)),
                pose.side(),
                id("property", name),
                if pose.back { " (justify mirror)" } else { "" },
            ),
        };
        fields.push((name.to_string(), text));
    }
    let library_names = items.iter().filter_map(property_name);
    let donor_names = donor
        .iter()
        .flat_map(|d| d.footprint.properties.iter().map(|p| p.name));
    for name in library_names.chain(donor_names) {
        if name != FILTERS && !fields.iter().any(|(existing, _)| existing == name) {
            let text = match donor_field(name)? {
                Some(text) => Some(text),
                None => library_field(name)?
                    .map(|text| with_thickness(&text))
                    .transpose()?,
            };
            fields.extend(text.map(|text| (name.to_string(), text)));
        }
    }
    let values = [("Reference", &view.reference), ("Value", &view.value)]
        .into_iter()
        .chain(
            view.fields
                .iter()
                .map(|(name, value)| (name.as_str(), value)),
        );
    for (name, value) in values {
        match fields.iter_mut().find(|(existing, _)| existing == name) {
            Some((_, text)) => {
                *text = with_value(text, value)?;
                if !MANDATORY.contains(&name) {
                    let mark = quoted("uuid", &field_uuid(uuid, name));
                    *text = with_child(text, &mark, false)?;
                }
            }
            None => fields.push((name.to_string(), new_field(name, value, pose.back, uuid))),
        }
    }

    // Pads, each with the UUID of the pad it replaces, so what refers to a
    // pad still does: the nearest with its number, and among pads at one
    // place, such as concentric lands, the one most like it.
    struct NewPad<'a> {
        list: &'a [Node<'a>],
        number: &'a str,
        at: (i64, i64),
        uuid: String,
        /// The pad of the replaced footprint that this one replaces.
        replaces: Option<&'a [Node<'a>]>,
    }
    /// What tells the pads at one place apart: a pad's type and copper
    /// layers, then all its layers, shape and size.
    type Likeness<'a> = ((Option<&'a str>, Vec<String>), BTreeSet<String>, Vec<i64>);
    fn likeness<'a>(pad: &'a [Node<'a>], placed: impl Fn(&str) -> String) -> Likeness<'a> {
        let layers = child_list(pad, "layers").unwrap_or_default();
        let layers: BTreeSet<String> = layers
            .iter()
            .filter_map(Node::as_atom)
            .map(placed)
            .collect();
        let copper = layers.iter().filter(|layer| layer.ends_with(".Cu"));
        let kind = (
            pad.get(2).and_then(Node::as_atom),
            copper.cloned().collect(),
        );
        let size = child_numbers(pad, "size").into_iter().map(nm).collect();
        (kind, layers, size)
    }

    let mut pads: Vec<NewPad<'_>> = Vec::new();
    for item in items.iter().filter(|item| tag(item) == Some("pad")) {
        let list = item.as_list().unwrap_or_default();
        let number = list.get(1).and_then(Node::as_atom).unwrap_or("");
        let at = child_numbers(list, "at");
        pads.push(NewPad {
            list,
            number,
            at: transform.stored(
                at.first().copied().unwrap_or(0.0),
                at.get(1).copied().unwrap_or(0.0),
            ),
            uuid: String::new(),
            replaces: None,
        });
    }
    let mut inherited = BTreeSet::new();
    if let Some(donor) = donor {
        let mut pairs = Vec::new();
        for (i, old) in donor.footprint.pads.iter().enumerate() {
            let at = child_numbers(old.items, "at");
            let (Some(x), Some(y)) = (at.first(), at.get(1)) else {
                continue;
            };
            let (old_kind, old_layers, old_size) = likeness(old.items, str::to_owned);
            for (j, pad) in pads
                .iter()
                .enumerate()
                .filter(|(_, pad)| pad.number == old.number)
            {
                let (dx, dy) = ((nm(*x) - pad.at.0) as i128, (nm(*y) - pad.at.1) as i128);
                let (kind, layers, size) = likeness(pad.list, |layer| placer.layer(layer));
                let resized: i64 = old_size.iter().zip(&size).map(|(a, b)| (a - b).abs()).sum();
                let same_shape = old.items.get(3).and_then(Node::as_atom)
                    == pad.list.get(3).and_then(Node::as_atom);
                let unlike = (old_kind != kind, old_layers != layers, !same_shape, resized);
                pairs.push((dx * dx + dy * dy, unlike, i, j));
            }
        }
        pairs.sort();
        let mut used_old = BTreeSet::new();
        for (.., i, j) in pairs {
            let old_uuid = child_text(donor.footprint.pads[i].items, "uuid");
            if let Some(old_uuid) =
                old_uuid.filter(|_| !used_old.contains(&i) && !inherited.contains(&j))
            {
                used_old.insert(i);
                inherited.insert(j);
                pads[j].uuid = old_uuid.to_string();
                pads[j].replaces = Some(donor.footprint.pads[i].items);
            }
        }
    }
    // A pad that replaces none gets the first UUID of its number that no pad
    // has: one a pad of the replaced footprint had may be taken already.
    let mut taken: BTreeSet<String> = pads.iter().map(|pad| pad.uuid.clone()).collect();
    for index in (0..pads.len()).filter(|index| !inherited.contains(index)) {
        let number = pads[index].number;
        let mut ids = (0..).map(|nth| child_uuid(uuid, "pad", &format!("{number}/{nth}")));
        let free = ids.find(|id| !taken.contains(id)).unwrap_or_default();
        taken.insert(free.clone());
        pads[index].uuid = free;
    }
    // What a group can hold, by its UUID in the library: its UUID on the
    // board and the layers it is on.
    let mut placed: BTreeMap<&str, (String, Vec<u32>)> = BTreeMap::new();

    type PadKey = (NaturalKey, (i64, i64), Vec<i64>, Vec<u32>, String);
    let mut pad_texts: Vec<(PadKey, String)> = Vec::new();
    for pad in &pads {
        // What the pad is, then what it has in the order KiCad writes it.
        let (head, has): (Vec<_>, Vec<_>) = pad.list.iter().partition(|part| tag(part).is_none());
        let mut parts: Vec<(&str, String)> = Vec::new();
        for part in has {
            let kind = tag(part).unwrap_or("");
            if !matches!(kind, "uuid" | "net" | "pintype") {
                parts.push((kind, placer.emit(part, Angle::Pad)?));
            }
        }
        if let Some(net) = view.pads.get(pad.number).filter(|_| !pad.number.is_empty()) {
            parts.push(("net", quoted("net", &net.net)));
            if net.no_connect {
                parts.push(("pintype", quoted("pintype", "no_connect")));
            }
        }
        // A pad that is only on the layers it connects on says on which of
        // them zones reach it, which is KiCad's to work out: none at first.
        let unused = child_text(pad.list, "remove_unused_layers") == Some("yes");
        if unused && child(pad.list, "zone_layer_connections").is_none() {
            let kept = donor.zip(pad.replaces).and_then(|(donor, old)| {
                let reached = child(old, "zone_layer_connections")?;
                Some(donor.src[reached.span().start..reached.span().end].to_string())
            });
            let none = || "(zone_layer_connections)".to_string();
            parts.push(("zone_layer_connections", kept.unwrap_or_else(none)));
        }
        parts.push(("uuid", format!("(uuid \"{}\")", pad.uuid)));
        let order = |kind: &str| PAD_ORDER.iter().position(|name| *name == kind);
        parts.sort_by_key(|(kind, _)| order(kind).or(order("uuid")));
        let head = head.into_iter().map(|part| raw(part).to_string());
        let parts = head.chain(parts.into_iter().map(|(_, text)| text));
        let text = format!("({})", parts.collect::<Vec<_>>().join(" "));
        let layers = child_list(pad.list, "layers");
        let mut layers: Vec<u32> = layers
            .unwrap_or_default()
            .iter()
            .filter_map(Node::as_str)
            .map(|layer| layer_id(&placer.layer(layer)))
            .collect();
        layers.sort();
        placed.extend(
            child_text(pad.list, "uuid").map(|old| (old, (pad.uuid.clone(), layers.clone()))),
        );
        let size = child_numbers(pad.list, "size")
            .into_iter()
            .map(nm)
            .collect();
        let key = (
            natural_key(pad.number),
            pad.at,
            size,
            layers,
            pad.uuid.clone(),
        );
        pad_texts.push((key, text));
    }
    pad_texts.sort_by(|a, b| a.0.cmp(&b.0));

    // Graphics, in the order KiCad saves them.
    let mut graphics: Vec<(GraphicKey, String)> = Vec::new();
    for item in items.iter().filter(|item| is_graphic(item)) {
        let item_id = child_uuid(uuid, "item", &graphics.len().to_string());
        let (key, text) = placer.graphic(item, item_id)?;
        placed.extend(library_uuid(item).map(|old| (old, (key.5.clone(), vec![key.1]))));
        graphics.push((key, text));
    }
    graphics.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

    // Zones, in the order KiCad saves them, which depends on where they are.
    let mut zones: Vec<(ZoneKey, String)> = Vec::new();
    for item in items.iter().filter(|item| tag(item) == Some("zone")) {
        let zone_id = child_uuid(uuid, "zone", &zones.len().to_string());
        let text = with_child(&placer.zone(item)?, &format!("(uuid \"{zone_id}\")"), false)?;
        let key = zone_key(&text, zone_id)?;
        placed.extend(library_uuid(item).map(|old| (old, (key.4.clone(), key.1.clone()))));
        zones.push((key, text));
    }
    zones.sort_by(|a, b| a.0.cmp(&b.0));

    // Groups, each holding what its members became. KiCad orders them by the
    // layers their members are on, then by UUID, writes the members in the
    // order of their UUIDs, and writes no group without members.
    let group_lists: Vec<&[Node<'_>]> = items
        .iter()
        .filter(|item| tag(item) == Some("group"))
        .filter_map(Node::as_list)
        .collect();
    for (nth, group) in group_lists.iter().enumerate() {
        let id = child_uuid(uuid, "group", &nth.to_string());
        placed.extend(child_text(group, "uuid").map(|old| (old, (id, Vec::new()))));
    }
    // A group is on the layers of its members, which can be groups.
    for _ in 0..group_lists.len() {
        for group in &group_lists {
            let on = members(group).into_iter().filter_map(|old| placed.get(old));
            let layers: BTreeSet<u32> = on.flat_map(|(_, layers)| layers).copied().collect();
            if let Some(group) = child_text(group, "uuid").and_then(|old| placed.get_mut(old)) {
                group.1 = layers.into_iter().collect();
            }
        }
    }
    let mut groups: Vec<((&[u32], &str), String)> = Vec::new();
    for group in &group_lists {
        let Some((id, layers)) = child_text(group, "uuid").and_then(|old| placed.get(old)) else {
            continue;
        };
        let held = members(group);
        let mut held: Vec<&str> = held
            .iter()
            .filter_map(|old| Some(placed.get(old)?.0.as_str()))
            .collect();
        held.sort();
        if held.is_empty() {
            continue;
        }
        let name = group.get(1).and_then(Node::as_atom).unwrap_or("");
        let mut text = format!("(group {} (uuid \"{id}\")", quote_string(name));
        for part in group[2..]
            .iter()
            .filter(|part| !matches!(tag(part), Some("uuid" | "members")))
        {
            text.push_str(raw(part));
        }
        text.push_str("(members");
        for id in held {
            text.push_str(&format!(" \"{id}\""));
        }
        text.push_str("))");
        groups.push(((layers, id), text));
    }
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    let mut groups: Vec<String> = groups.into_iter().map(|(_, text)| text).collect();

    let mut out = format!(
        "(footprint {}{} (layer \"{}.Cu\") (uuid \"{uuid}\") (at {} {}{})",
        quote_string(&view.fpid),
        if locked { " (locked yes)" } else { "" },
        pose.side(),
        mm(pose.x),
        mm(pose.y),
        if pose.rotation == 0.0 {
            String::new()
        } else {
            // KiCad writes a footprint's own rotation between -180 and 180.
            let rotation = pose.rotation.rem_euclid(360.0);
            format!(
                " {}",
                angle_text(if rotation > 180.0 {
                    rotation - 360.0
                } else {
                    rotation
                })
            )
        },
    );
    // Flags the library footprint has no `(attr ...)` for get one where
    // KiCad writes it.
    let mut attr = match child(items, "attr") {
        Some(_) => None,
        None => attr_text(None, view.flags),
    };
    let mut header = Some(fields);
    let mut points = 0;
    let filters = items
        .iter()
        .find(|item| property_name(item) == Some(FILTERS));
    let flush = |out: &mut String, header: &mut Option<Vec<(String, String)>>| {
        let Some(fields) = header.take() else { return };
        for (_, text) in fields {
            out.push_str(&text);
        }
        out.extend(filters.map(raw));
        out.push_str(&format!("(path \"{}\")", footprint_kiid_path(path)));
    };
    for item in &items[2..] {
        let Some(list) = item.as_list() else { continue };
        let kind = tag(item).unwrap_or("");
        match kind {
            "version" | "generator" | "generator_version" | "layer" | "uuid" | "at" | "path"
            | "sheetname" | "sheetfile" | "locked" | "property" => continue,
            "descr" | "tags" => {
                out.push_str(raw(item));
                continue;
            }
            _ => flush(&mut out, &mut header),
        }
        if !before_attr(kind) {
            out.extend(attr.take());
        }
        match kind {
            "attr" => out.extend(attr_text(Some(item), view.flags)),
            "pad" => out.extend(
                std::mem::take(&mut pad_texts)
                    .into_iter()
                    .map(|(_, text)| text),
            ),
            _ if is_graphic(item) => {
                out.extend(
                    std::mem::take(&mut graphics)
                        .into_iter()
                        .map(|(_, text)| text),
                );
            }
            "zone" => out.extend(std::mem::take(&mut zones).into_iter().map(|(_, text)| text)),
            "group" => out.extend(std::mem::take(&mut groups)),
            // A point is placed as a graphic is, and KiCad gives it a UUID.
            "point" => {
                let text = placer.emit(item, Angle::Keep)?;
                out.push_str(&with_child(
                    &text,
                    &id("point", &points.to_string()),
                    false,
                )?);
                points += 1;
            }
            "image" | "table" => {
                bail!("a footprint with a {kind} cannot be placed yet");
            }
            // The board holds the payload; the footprint only names its files.
            "embedded_files" => {
                out.push_str("(embedded_files");
                for parts in list[1..].iter().filter_map(Node::as_list) {
                    // A board quotes the name; a library file may not.
                    let stub = parts
                        .iter()
                        .filter(|part| tag(part) != Some("data"))
                        .map(|part| {
                            match (
                                tag(part),
                                part.as_list().and_then(|name| name.get(1)?.as_atom()),
                            ) {
                                (Some("name"), Some(name)) => {
                                    format!("(name {})", quote_string(name))
                                }
                                _ => raw(part).to_string(),
                            }
                        });
                    out.push_str(&format!("({})", stub.collect::<Vec<_>>().join(" ")));
                }
                out.push(')');
            }
            _ => out.push_str(raw(item)),
        }
    }
    flush(&mut out, &mut header);
    out.extend(attr);
    out.push(')');
    Ok(out)
}

/// What KiCad orders a footprint's zones by: priority, layers, the number of
/// outline corners, the corners, and the UUID.
type ZoneKey = (i64, Vec<u32>, usize, Vec<(i64, i64)>, String);

fn zone_key(text: &str, uuid: String) -> Result<ZoneKey> {
    let arena = Arena::new();
    let root = arena.parse(text)?;
    let items = root.as_list().unwrap_or_default();
    let priority = child_numbers(items, "priority").first().copied();
    let mut layers: Vec<u32> = items
        .iter()
        .filter(|item| matches!(tag(item), Some("layer" | "layers")))
        .flat_map(|layers| &layers.as_list().unwrap_or_default()[1..])
        .filter_map(Node::as_str)
        .map(layer_id)
        .collect();
    layers.sort();
    let mut corners: Vec<(i64, i64)> = Vec::new();
    let polygons = items.iter().filter(|item| tag(item) == Some("polygon"));
    for pts in polygons.filter_map(|polygon| child_list(polygon.as_list()?, "pts")) {
        corners.extend(outline(pts)?.into_iter().map(|(x, y)| (nm(x), nm(y))));
    }
    Ok((
        priority.unwrap_or(0.0) as i64,
        layers,
        corners.len(),
        corners,
        uuid,
    ))
}

/// The corners of the outline `pts`, which KiCad orders outlines by. It
/// draws an arc with corners of its own: their number is what matters, so
/// the arc's middle stands in for those between its ends.
fn outline(pts: &[Node<'_>]) -> Result<Vec<(f64, f64)>> {
    let xy = |point: &Node<'_>| {
        let point = point.as_list()?;
        Some((number(point.get(1)?)?, number(point.get(2)?)?))
    };
    let mut corners = Vec::new();
    for point in pts {
        match (tag(point), point.as_list()) {
            (Some("xy"), _) => corners.extend(xy(point)),
            (Some("arc"), Some(arc)) => {
                let point = |name: &str| child(arc, name).and_then(xy);
                let (Some(start), Some(mid), Some(end)) =
                    (point("start"), point("mid"), point("end"))
                else {
                    bail!("an arc of an outline lacks a point");
                };
                let [a, b, c] = [start, mid, end].map(|(x, y)| (nm(x), nm(y)));
                corners.push(start);
                corners.extend(std::iter::repeat_n(mid, arc_segments(a, b, c)));
                corners.push(end);
            }
            _ => {}
        }
    }
    Ok(corners)
}

/// How many corners KiCad puts between the ends of an arc in an outline, to
/// stay within a micrometre of it.
fn arc_segments(start: (i64, i64), mid: (i64, i64), end: (i64, i64)) -> usize {
    let f = |(x, y): (i64, i64)| (x as f64, y as f64);
    let (a, b, c) = (f(start), f(mid), f(end));
    // The circle through the three points.
    let d = 2.0 * (a.0 * (b.1 - c.1) + b.0 * (c.1 - a.1) + c.0 * (a.1 - b.1));
    if d == 0.0 {
        return 0;
    }
    let sq = |p: (f64, f64)| p.0 * p.0 + p.1 * p.1;
    let ox = (sq(a) * (b.1 - c.1) + sq(b) * (c.1 - a.1) + sq(c) * (a.1 - b.1)) / d;
    let oy = (sq(a) * (c.0 - b.0) + sq(b) * (a.0 - c.0) + sq(c) * (b.0 - a.0)) / d;
    let radius = (a.0 - ox).hypot(a.1 - oy).round().max(1.0);
    let angle = |p: (f64, f64)| (p.1 - oy).atan2(p.0 - ox).to_degrees();
    let sweep = |from: f64, to: f64| (to - from).rem_euclid(360.0);
    // The way round that passes the middle.
    let mut central = sweep(angle(a), angle(c));
    if sweep(angle(a), angle(b)) > central {
        central = 360.0 - central;
    }
    let step = (2.0 * (1.0 - 1000.0 / radius).acos().to_degrees()).min(45.0);
    ((central / step).round() as usize).max(2)
}

/// The UUID an item has in the library file.
fn library_uuid<'a>(item: &Node<'a>) -> Option<&'a str> {
    child_text(item.as_list()?, "uuid")
}

/// The UUIDs of what a group holds.
fn members<'a>(group: &'a [Node<'a>]) -> Vec<&'a str> {
    let members = child_list(group, "members");
    let members = members.unwrap_or_default().iter().skip(1);
    members.filter_map(Node::as_atom).collect()
}

/// What KiCad keeps among a footprint's drawings.
fn is_graphic(node: &Node<'_>) -> bool {
    tag(node).is_some_and(|kind| kind.starts_with("fp_") || kind == "dimension")
}

/// How an `(at x y angle)` angle changes when its footprint is placed.
#[derive(Clone, Copy, PartialEq)]
enum Angle {
    Keep,
    /// A pad's angle is written board-absolute.
    Pad,
    /// So is a text's, and text on the back reads mirrored.
    Text,
}

/// The order KiCad saves a footprint's graphics in: kind, layer, shape, then
/// where it is on the board, its stroke width and its UUID.
type GraphicKey = (u8, u32, u8, Vec<i64>, i64, String);

/// Rewrites a library footprint's nodes for a pose.
struct Placer<'s> {
    src: &'s str,
    pose: Pose,
    /// The layers the board has, when it is known.
    board_layers: Option<&'s BTreeSet<&'s str>>,
}

impl Placer<'_> {
    fn raw(&self, node: &Node<'_>) -> &str {
        &self.src[node.span().start..node.span().end]
    }

    fn identity(&self) -> bool {
        !self.pose.back && self.pose.rotation == 0.0
    }

    /// Flipping a footprint reverses the active copper stack as well as
    /// exchanging front and back technical layers.
    fn layer(&self, layer: &str) -> String {
        if self.pose.back {
            if let Some(rest) = layer.strip_prefix("F.") {
                return format!("B.{rest}");
            }
            if let Some(rest) = layer.strip_prefix("B.") {
                return format!("F.{rest}");
            }
            if let Some(board) = self.board_layers
                && let Some(n) = inner_layer(layer)
                && board.contains(layer)
            {
                let count = board
                    .iter()
                    .filter_map(|l| inner_layer(l))
                    .max()
                    .unwrap_or(n);
                return format!("In{}.Cu", count - n + 1);
            }
        }
        layer.to_string()
    }

    /// A coordinate as the placed footprint stores it: mirrored on the back.
    fn y(&self, node: &Node<'_>) -> String {
        let text = self.raw(node);
        match text.strip_prefix('-') {
            _ if !self.pose.back => text.to_string(),
            Some(positive) => positive.to_string(),
            None if number(node) == Some(0.0) => text.to_string(),
            None => format!("-{text}"),
        }
    }

    /// A point as the placed footprint stores it.
    fn point(&self, x: &Node<'_>, y: &Node<'_>) -> (String, String) {
        if self.pose.is_cardinal() {
            return (self.raw(x).to_string(), self.y(y));
        }
        let (x, y) = (number(x).unwrap_or(0.0), number(y).unwrap_or(0.0));
        let (x, y) = self.pose.stored(x, y);
        (mm(x), mm(y))
    }

    fn flips_text(&self, text: &[Node<'_>]) -> bool {
        self.pose.back
            && child_text(text, "layer").is_some_and(|l| l.starts_with("F.") || l.starts_with("B."))
    }

    /// A text's `(effects ...)` with its `mirror` justification toggled.
    fn mirrored(&self, effects: &Node<'_>) -> Result<String> {
        let list = effects.as_list().unwrap_or_default();
        let mut justify: Vec<&str> = child_list(list, "justify")
            .map(|justify| justify[1..].iter().filter_map(Node::as_sym).collect())
            .unwrap_or_default();
        match justify.iter().position(|part| *part == "mirror") {
            Some(index) => drop(justify.remove(index)),
            None => justify.push("mirror"),
        }
        let mut parts: Vec<String> = list
            .iter()
            .filter(|part| tag(part) != Some("justify"))
            .map(|part| self.raw(part).to_string())
            .collect();
        if !justify.is_empty() {
            // KiCad writes the justification right after the font.
            let after_font = list.iter().position(|part| tag(part) == Some("font"));
            let at = after_font
                .map_or(parts.len(), |font| font + 1)
                .min(parts.len());
            parts.insert(at, format!("(justify {})", justify.join(" ")));
        }
        Ok(format!("({})", parts.join(" ")))
    }

    fn list(&self, list: &[Node<'_>], angle: Angle) -> Result<String> {
        let parts: Result<Vec<String>> = list.iter().map(|part| self.emit(part, angle)).collect();
        Ok(format!("({})", parts?.join(" ")))
    }

    /// `node` as the placed footprint stores it.
    fn emit(&self, node: &Node<'_>, angle: Angle) -> Result<String> {
        let (Some(list), false) = (node.as_list(), self.identity()) else {
            return Ok(self.raw(node).to_string());
        };
        let kind = tag(node).unwrap_or("");
        let back = self.pose.back;
        Ok(match kind {
            "model" => self.raw(node).to_string(),
            "layer" | "layers" if back => {
                let parts = list.iter().map(|part| match part.as_str() {
                    Some(layer) => quote_string(&self.layer(layer)),
                    None => self.raw(part).to_string(),
                });
                format!("({})", parts.collect::<Vec<_>>().join(" "))
            }
            "at" if list.len() >= 3 => {
                let local = list.get(3).and_then(number);
                let written = match angle {
                    Angle::Keep => local.map(angle_text),
                    Angle::Pad => Some(self.pose.pad_angle(local.unwrap_or(0.0)))
                        .filter(|angle| *angle != 0.0)
                        .map(angle_text),
                    Angle::Text => Some(angle_text(self.pose.text_angle(local.unwrap_or(0.0)))),
                };
                let rest = list.iter().skip(3).filter(|part| number(part).is_none());
                let (x, y) = self.point(&list[1], &list[2]);
                let parts = [x, y]
                    .into_iter()
                    .chain(written)
                    .chain(rest.map(|part| self.raw(part).to_string()));
                format!("(at {})", parts.collect::<Vec<_>>().join(" "))
            }
            "start" | "end" | "mid" | "center" | "xy" if list.len() == 3 && angle != Angle::Pad => {
                let (x, y) = self.point(&list[1], &list[2]);
                format!("({kind} {x} {y})")
            }
            "start" | "end" | "mid" | "center" | "xy" | "offset" if back && list.len() == 3 => {
                // Inside a pad, points turn with the pad and are only mirrored.
                format!("({kind} {} {})", self.raw(&list[1]), self.y(&list[2]))
            }
            "property" | "fp_text" => {
                // Text on a layer of the back side reads mirrored.
                let parts: Result<Vec<String>> = list
                    .iter()
                    .map(|part| match tag(part) {
                        Some("effects") if self.flips_text(list) => self.mirrored(part),
                        _ => self.emit(part, Angle::Text),
                    })
                    .collect();
                format!("({})", parts?.join(" "))
            }
            "chamfer" if back => {
                // Mirrored top to bottom, in the order KiCad names corners.
                let corners = ["top_left", "top_right", "bottom_left", "bottom_right"];
                let has = |corner: &str| list[1..].iter().any(|part| part.as_sym() == Some(corner));
                let mirrored = [2, 3, 0, 1].map(|from| has(corners[from]));
                let kept = corners.iter().zip(mirrored).filter(|(_, kept)| *kept);
                let names: Vec<&str> = kept.map(|(corner, _)| *corner).collect();
                format!("(chamfer {})", names.join(" "))
            }
            "padstack" if back => {
                // A layer of a padstack keeps its name: `turned_over` has
                // given it what it has on the back.
                let layer = |part: &Node<'_>| match part.as_list() {
                    Some([head, name, rest @ ..]) if head.as_sym() == Some("layer") => {
                        let rest: Result<Vec<String>> =
                            rest.iter().map(|part| self.emit(part, angle)).collect();
                        Ok(format!("(layer {} {})", self.raw(name), rest?.join(" ")))
                    }
                    _ => Ok(self.raw(part).to_string()),
                };
                let parts: Result<Vec<String>> = list.iter().map(layer).collect();
                format!("({})", parts?.join(" "))
            }
            "tenting" if back => {
                // What covers the front of the pad now covers its back.
                let side = |name: &str| {
                    let other = if name == "front" { "back" } else { "front" };
                    let part = list[1..]
                        .iter()
                        .find(|part| part.as_sym().or(tag(part)) == Some(other))?;
                    Some(self.raw(part).replacen(other, name, 1))
                };
                let sides = ["front", "back"].into_iter().filter_map(side);
                format!("(tenting {})", sides.collect::<Vec<_>>().join(" "))
            }
            "fp_arc" | "gr_arc" if back => {
                // Mirroring reverses an arc's direction, so its ends swap. An
                // arc of an outline keeps its ends: the outline goes on from
                // where it ends.
                let (start, end) = (child(list, "start"), child(list, "end"));
                let parts: Result<Vec<String>> = list
                    .iter()
                    .map(|part| match (tag(part), start, end) {
                        (Some("start"), _, Some(end)) => {
                            Ok(self.emit(end, angle)?.replacen("(end", "(start", 1))
                        }
                        (Some("end"), Some(start), _) => {
                            Ok(self.emit(start, angle)?.replacen("(start", "(end", 1))
                        }
                        _ => self.emit(part, angle),
                    })
                    .collect();
                format!("({})", parts?.join(" "))
            }
            // A trapezoid's deltas turn with its pad and are only mirrored.
            "rect_delta" if list.len() == 3 => {
                format!("(rect_delta {} {})", self.raw(&list[1]), self.y(&list[2]))
            }
            _ => self.list(list, angle)?,
        })
    }

    /// A graphic with its UUID, and where KiCad sorts it.
    fn graphic(&self, node: &Node<'_>, uuid: String) -> Result<(GraphicKey, String)> {
        let list = node.as_list().unwrap_or_default();
        let kind = tag(node).unwrap_or("");
        let layer = self.layer(child_text(list, "layer").unwrap_or(""));
        let point = |name: &str| {
            let xy = child_numbers(list, name);
            Some((*xy.first()?, *xy.get(1)?))
        };
        let on_board = |points: &[(f64, f64)]| -> Vec<i64> {
            let board = points.iter().map(|(x, y)| self.pose.place(*x, *y));
            board
                .flat_map(|(x, y)| [x.round() as i64, y.round() as i64])
                .collect()
        };
        let ends = |a: &str, b: &str| Some(on_board(&[point(a)?, point(b)?]));
        let polygon = |points: Vec<(f64, f64)>| {
            let mut key = vec![points.len() as i64];
            key.extend(on_board(&points));
            key
        };

        if kind == "dimension" {
            let (rank, text) = self.dimension(list, &uuid)?;
            return Ok(((rank, layer_id(&layer), 0, Vec::new(), 0, uuid), text));
        }
        let mut text = self.emit(node, Angle::Text)?;
        let (rank, shape, mut position) = match kind {
            "fp_line" => (0, 0, ends("start", "end")),
            "fp_rect" if !self.pose.is_cardinal() => {
                // KiCad keeps a rectangle only while its sides stay on the axes.
                let (start, end) = (point("start"), point("end"));
                let (start, end) = (start.context("rectangle")?, end.context("rectangle")?);
                // KiCad sorts by the points it draws a rounded corner with,
                // which the corner's ends and middle only stand in for.
                let radius = child_numbers(list, "radius").first().copied();
                let (pts, points) = self.diamond(start, end, radius.unwrap_or(0.0))?;
                let rest: Result<Vec<String>> = list[1..]
                    .iter()
                    .filter(|part| !matches!(tag(part), Some("start" | "end" | "radius")))
                    .map(|part| self.emit(part, Angle::Keep))
                    .collect();
                text = format!("(fp_poly {pts} {})", rest?.join(" "));
                (0, 4, Some(polygon(points)))
            }
            "fp_rect" => (0, 1, ends("start", "end")),
            "fp_arc" => {
                let swap = self.pose.back;
                let key = ends(
                    if swap { "end" } else { "start" },
                    if swap { "start" } else { "end" },
                );
                (
                    0,
                    2,
                    key.zip(ends("mid", "mid")).map(|(mut key, mid)| {
                        key.extend(mid);
                        key
                    }),
                )
            }
            "fp_circle" => (0, 3, ends("center", "end")),
            "fp_poly" => {
                let pts = child_list(list, "pts").unwrap_or_default();
                (0, 4, Some(polygon(outline(pts)?)))
            }
            "fp_curve" => (0, 5, Some(Vec::new())),
            "fp_text" => (2, 0, point("at").map(|at| on_board(&[at]))),
            "fp_text_box" => {
                text = self.text_box(list)?;
                (3, 0, Some(Vec::new()))
            }
            _ if self.identity() => (3, 0, Some(Vec::new())),
            _ => bail!("a footprint with a {kind} cannot be placed rotated or on the back yet"),
        };
        let width = child(list, "stroke")
            .and_then(|stroke| child_numbers(stroke.as_list()?, "width").first().copied())
            .map_or(0, nm);
        let key = (
            rank,
            layer_id(&layer),
            shape,
            position
                .take()
                .with_context(|| format!("{kind} has no position"))?,
            width,
            uuid.clone(),
        );
        Ok((
            key,
            with_child(&text, &format!("(uuid \"{uuid}\")"), false)?,
        ))
    }

    /// The polygon KiCad makes of a rectangle that no longer sits on the
    /// axes, as the placed footprint stores it: its corners, or the arcs of
    /// its rounded corners. Also its points as the library has them.
    fn diamond(
        &self,
        start: (f64, f64),
        end: (f64, f64),
        radius: f64,
    ) -> Result<(String, Vec<(f64, f64)>)> {
        let flip = if self.pose.back { -1 } else { 1 };
        let (x0, x1) = (nm(start.0).min(nm(end.0)), nm(start.0).max(nm(end.0)));
        let (y0, y1) = (
            (nm(start.1) * flip).min(nm(end.1) * flip),
            (nm(start.1) * flip).max(nm(end.1) * flip),
        );
        let r = nm(radius).min((x1 - x0).min(y1 - y0) / 2);
        let library = |(x, y): (i64, i64)| (x as f64 / 1e6, (y * flip) as f64 / 1e6);
        let xy = |name: &str, point: (i64, i64)| {
            let (x, y) = library(point);
            let (x, y) = self.pose.stored(x, y);
            format!("({name} {} {})", mm(x), mm(y))
        };
        if r <= 0 {
            let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
            let pts: Vec<String> = corners.iter().map(|corner| xy("xy", *corner)).collect();
            return Ok((
                format!("(pts {})", pts.join(" ")),
                corners.map(library).to_vec(),
            ));
        }
        if x1 - x0 == 2 * r || y1 - y0 == 2 * r {
            bail!("a footprint with an oval rectangle cannot be placed at this rotation yet");
        }
        // Clockwise from the top left, each arc through its middle.
        let k = (r as f64 * std::f64::consts::FRAC_1_SQRT_2).round() as i64;
        let arcs = [
            [(x0, y0 + r), (x0 + r - k, y0 + r - k), (x0 + r, y0)],
            [(x1 - r, y0), (x1 - r + k, y0 + r - k), (x1, y0 + r)],
            [(x1, y1 - r), (x1 - r + k, y1 - r + k), (x1 - r, y1)],
            [(x0 + r, y1), (x0 + r - k, y1 - r + k), (x0, y1 - r)],
        ];
        let pts: Vec<String> = arcs
            .iter()
            .map(|[start, mid, end]| {
                format!(
                    "(arc {} {} {})",
                    xy("start", *start),
                    xy("mid", *mid),
                    xy("end", *end)
                )
            })
            .collect();
        Ok((
            format!("(pts {})", pts.join(" ")),
            arcs.iter().flatten().copied().map(library).collect(),
        ))
    }

    /// A text box: its text turns with the footprint, and its angle is
    /// written against the footprint's.
    fn text_box(&self, list: &[Node<'_>]) -> Result<String> {
        let pose = self.pose;
        let local = child_numbers(list, "angle").first().copied().unwrap_or(0.0);
        let rotation = pose.rotation.rem_euclid(360.0);
        let turned = if pose.back { 180.0 - local } else { local };
        let on_board = (turned + rotation).rem_euclid(360.0);
        // KiCad keeps a footprint's angle above -180 and up to 180.
        let footprint = if rotation > 180.0 {
            rotation - 360.0
        } else {
            rotation
        };
        let written = match on_board - footprint {
            angle if angle >= 360.0 => angle - 360.0,
            angle => angle,
        };
        let rectangle = child(list, "start").is_some();
        let diamond = rectangle && !pose.is_cardinal();
        if (diamond || !rectangle) && on_board % 90.0 == 0.0 {
            // KiCad makes the outline a rectangle again.
            bail!("a footprint with a text box at an angle cannot be placed at this rotation yet");
        }
        let mut parts = Vec::new();
        for part in list {
            match tag(part) {
                Some("angle") => continue,
                Some("end") if diamond => continue,
                Some("start") if diamond => {
                    let point = |name: &str| {
                        let xy = child_numbers(list, name);
                        Some((*xy.first()?, *xy.get(1)?))
                    };
                    let (start, end) = (point("start"), point("end"));
                    let (start, end) = (start.context("text box")?, end.context("text box")?);
                    parts.push(self.diamond(start, end, 0.0)?.0);
                    continue;
                }
                Some("layer") if written != 0.0 => {
                    parts.push(format!("(angle {})", angle_text(written)));
                }
                _ => {}
            }
            parts.push(match tag(part) {
                Some("effects") if self.flips_text(list) => self.mirrored(part)?,
                _ => self.emit(part, Angle::Keep)?,
            });
        }
        Ok(format!("({})", parts.join(" ")))
    }

    /// A dimension, which a board stores in board coordinates, with its text
    /// where KiCad puts it again whenever the dimension moves. Also where
    /// KiCad sorts its kind.
    fn dimension(&self, list: &[Node<'_>], uuid: &str) -> Result<(u8, String)> {
        let pose = self.pose;
        let form = child(list, "type").and_then(|form| form.as_list()?.get(1)?.as_sym());
        let form = form.unwrap_or("aligned");
        let rank = match form {
            "aligned" => 5,
            "leader" => 6,
            "center" => 7,
            "radial" => 8,
            "orthogonal" => 9,
            _ => bail!("a footprint with a {form} dimension cannot be placed"),
        };
        let pts = child_list(list, "pts");
        let pts: Vec<(i64, i64)> = pts
            .unwrap_or_default()
            .iter()
            .filter(|xy| tag(xy) == Some("xy"))
            .filter_map(|xy| {
                let xy = xy.as_list()?;
                Some(pose.board(number(xy.get(1)?)?, number(xy.get(2)?)?))
            })
            .collect();
        let [start, end] = pts[..] else {
            bail!("a dimension does not have two points");
        };
        let add = |a: (i64, i64), b: (i64, i64)| (a.0 + b.0, a.1 + b.1);
        let sub = |a: (i64, i64), b: (i64, i64)| (a.0 - b.0, a.1 - b.1);

        // An aligned dimension measures on the other side once mirrored; one
        // along an axis keeps to the axes as it turns.
        let mut height = child_numbers(list, "height")
            .first()
            .map(|height| nm(*height));
        let orientation = child_numbers(list, "orientation").first().copied();
        let mut vertical = orientation.is_some_and(|orientation| orientation != 0.0);
        let turn = match pose.rotation.rem_euclid(360.0) {
            turn if turn > 180.0 => turn - 360.0,
            turn => turn,
        };
        if form == "orthogonal" {
            if !pose.is_cardinal() {
                // It would measure another length, and so read differently.
                bail!(
                    "a footprint with a dimension along an axis cannot be placed at this rotation yet"
                );
            }
            let mut negate = pose.back && !vertical;
            if turn > 45.0 && turn <= 135.0 {
                negate ^= vertical;
                vertical = !vertical;
            } else if (-135.0..-45.0).contains(&turn) {
                negate ^= !vertical;
                vertical = !vertical;
            } else if !(-135.0..=135.0).contains(&turn) {
                negate = !negate;
            }
            height = height.map(|height| if negate { -height } else { height });
        } else if pose.back {
            height = height.map(|height| -height);
        }
        let crossbar = height.and_then(|height| match form {
            "aligned" => {
                let along = sub(end, start);
                let across = if height > 0 {
                    (-along.1, along.0)
                } else {
                    (along.1, -along.0)
                };
                let (x, y) = resized(across, height);
                let by = (x * height.signum(), y * height.signum());
                Some((add(start, by), add(end, by)))
            }
            "orthogonal" => {
                let from = add(start, if vertical { (height, 0) } else { (0, height) });
                let to = if vertical {
                    (from.0, end.1)
                } else {
                    (end.0, from.1)
                };
                Some((from, to))
            }
            _ => None,
        });

        let style = child_list(list, "style");
        let style = style.unwrap_or_default();
        let mode = child_numbers(style, "text_position_mode").first().copied();
        let follows = child(style, "keep_text_aligned")
            .and_then(|keep| keep.as_list()?.get(1)?.as_sym())
            .is_some_and(|keep| keep != "no");
        let upright = |heading: f64| match (360.0 - heading).rem_euclid(360.0) {
            angle if angle > 90.0 && angle <= 270.0 => angle - 180.0,
            angle => angle,
        };
        let text = child_list(list, "gr_text");
        let mut written = None;
        if let Some(text) = text {
            let at = child_numbers(text, "at");
            let (Some(x), Some(y)) = (at.first(), at.get(1)) else {
                bail!("a dimension's text has no position");
            };
            let local = at.get(2).copied().unwrap_or(0.0);
            let mut position = pose.board(*x, *y);
            let mirrored = if pose.back { -local } else { local };
            let mut angle = (mirrored + pose.rotation).rem_euclid(360.0);
            if let Some((from, to)) = crossbar {
                let half = |length: i64| (length as f64 / 2.0).round() as i64;
                let centre = (half(to.0 - from.0), half(to.1 - from.1));
                match mode.unwrap_or(0.0) as i64 {
                    // Outside the crossbar, by the height of the text and its stroke.
                    0 => {
                        let font = child(text, "effects")
                            .and_then(|effects| child(effects.as_list()?, "font")?.as_list());
                        let font = font.unwrap_or_default();
                        let size = child_numbers(font, "size");
                        let tall = size.first().map_or(1_000_000, |size| nm(*size));
                        let wide = size.get(1).map_or(tall, |size| nm(*size));
                        let bold = child(font, "bold").is_some_and(|bold| {
                            bold.as_list().and_then(|b| b.get(1)?.as_sym()) != Some("no")
                        });
                        let part = |divisor: f64| (wide as f64 / divisor).round() as i64;
                        let stroke = match child_numbers(font, "thickness").first() {
                            Some(stroke) if nm(*stroke) > 1 => nm(*stroke),
                            _ if bold => part(5.0),
                            _ => part(8.0),
                        };
                        let widest = (tall.abs().min(wide.abs()) as f64 * 0.25).round() as i64;
                        let quarter = match centre.0 {
                            0 => -90.0 * centre.1.signum() as f64,
                            x if x < 0 => -90.0,
                            _ => 90.0,
                        };
                        let away = resized(rotate(centre, quarter), stroke.min(widest) + tall);
                        position = add(add(from, centre), away);
                    }
                    1 => position = add(from, centre),
                    _ => {}
                }
                if follows {
                    angle = upright(heading(centre));
                }
            } else if form == "radial" && follows {
                let length = child_numbers(list, "leader_length")
                    .first()
                    .map_or(0, |l| nm(*l));
                let knee = add(end, resized(sub(end, start), length));
                angle = upright(heading(sub(position, knee))).round();
            }
            let mut parts = Vec::new();
            for part in text {
                parts.push(match tag(part) {
                    Some("at") => format!(
                        "(at {} {} {})",
                        mm(position.0),
                        mm(position.1),
                        double_text(angle + 0.0)
                    ),
                    Some("uuid") => format!("(uuid \"{uuid}\")"),
                    Some("effects") if self.flips_text(text) => self.mirrored(part)?,
                    _ => self.emit(part, Angle::Keep)?,
                });
            }
            written = Some(format!("({})", parts.join(" ")));
        }

        let mut parts = Vec::new();
        for part in list {
            parts.push(match tag(part) {
                Some("uuid") => format!("(uuid \"{uuid}\")"),
                Some("pts") => format!(
                    "(pts (xy {} {}) (xy {} {}))",
                    mm(start.0),
                    mm(start.1),
                    mm(end.0),
                    mm(end.1)
                ),
                Some("height") => format!("(height {})", mm(height.unwrap_or(0))),
                Some("orientation") => format!("(orientation {})", u8::from(vertical)),
                Some("gr_text") => written.take().unwrap_or_default(),
                _ => self.emit(part, Angle::Keep)?,
            });
        }
        Ok((rank, format!("({})", parts.join(" "))))
    }

    /// A footprint's zone, whose outline a board stores in board coordinates.
    fn zone(&self, node: &Node<'_>) -> Result<String> {
        let Some(list) = node.as_list() else {
            return Ok(self.raw(node).to_string());
        };
        match tag(node) {
            // A corner, or a point of an arc between corners.
            Some(kind @ ("xy" | "start" | "mid" | "end")) if list.len() == 3 => {
                let (x, y) = (
                    number(&list[1]).unwrap_or(0.0),
                    number(&list[2]).unwrap_or(0.0),
                );
                let (x, y) = self.pose.board(x, y);
                Ok(format!("({kind} {} {})", mm(x), mm(y)))
            }
            // A zone is on those of its layers that the board has, which
            // KiCad lists in the order of their numbers.
            Some("layer" | "layers") => {
                let mut layers: Vec<String> = list[1..]
                    .iter()
                    .filter_map(Node::as_str)
                    .map(|layer| self.layer(layer))
                    .filter(|layer| {
                        self.board_layers
                            .is_none_or(|board| board.contains(layer.as_str()))
                    })
                    .collect();
                layers.sort_by_key(|layer| layer_id(layer));
                let names: Vec<String> = layers.iter().map(|layer| quote_string(layer)).collect();
                Ok(match names.as_slice() {
                    [] => self.raw(node).to_string(),
                    [one] => format!("(layer {one})"),
                    names => format!("(layers {})", names.join(" ")),
                })
            }
            _ => {
                let parts: Result<Vec<String>> = list.iter().map(|part| self.zone(part)).collect();
                Ok(format!("({})", parts?.join(" ")))
            }
        }
    }
}

impl Pose {
    fn side(&self) -> &'static str {
        if self.back { "B" } else { "F" }
    }

    /// The angle a board writes for a pad the library draws at `local` degrees.
    fn pad_angle(&self, local: f64) -> f64 {
        let angle = if self.back {
            self.rotation - local
        } else {
            self.rotation + local
        };
        angle.rem_euclid(360.0)
    }

    /// The angle a board writes for text the library draws at `local` degrees.
    fn text_angle(&self, local: f64) -> f64 {
        let angle = if self.back {
            self.rotation + 180.0 - local
        } else {
            self.rotation + local
        };
        angle.rem_euclid(360.0)
    }
}

pub(super) fn angle_text(degrees: f64) -> String {
    let text = format!("{degrees:.6}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn inner_layer(layer: &str) -> Option<u32> {
    layer.strip_prefix("In")?.strip_suffix(".Cu")?.parse().ok()
}

/// The layers KiCad 10 numbers one by one. Its inner copper layers and user
/// layers are numbered by rule.
pub(super) const FIXED_LAYERS: &[(&str, u32)] = &[
    ("F.Cu", 0),
    ("F.Mask", 1),
    ("B.Cu", 2),
    ("B.Mask", 3),
    ("F.SilkS", 5),
    ("B.SilkS", 7),
    ("F.Adhes", 9),
    ("B.Adhes", 11),
    ("F.Paste", 13),
    ("B.Paste", 15),
    ("Dwgs.User", 17),
    ("Cmts.User", 19),
    ("Eco1.User", 21),
    ("Eco2.User", 23),
    ("Edge.Cuts", 25),
    ("Margin", 27),
    ("B.CrtYd", 29),
    ("F.CrtYd", 31),
    ("B.Fab", 33),
    ("F.Fab", 35),
];

/// KiCad 10's number for a layer, which orders a footprint's graphics.
pub fn layer_id(name: &str) -> u32 {
    if let Some((_, id)) = FIXED_LAYERS.iter().find(|(fixed, _)| *fixed == name) {
        *id
    } else if let Some(n) = inner_layer(name) {
        2 * n + 2
    } else if let Some(n) = name
        .strip_prefix("User.")
        .and_then(|s| s.parse::<u32>().ok())
    {
        37 + 2 * n
    } else {
        u32::MAX
    }
}

/// A pad number split into digit runs and the text between them, so that pad
/// 2 sorts before pad 10 as in KiCad.
type NaturalKey = Vec<(String, u64)>;

fn natural_key(text: &str) -> NaturalKey {
    let mut key = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let split = rest
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(rest.len());
        let (word, tail) = rest.split_at(split);
        let digits = tail
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(tail.len());
        key.push((word.to_string(), tail[..digits].parse().unwrap_or(0)));
        rest = &tail[digits..];
    }
    key
}

/// An embedded file's `(data |...|)` in the 76-column lines KiCad saves.
fn data_text(payload: &str) -> String {
    let lines: Vec<&str> = payload
        .as_bytes()
        .chunks(76)
        .map(|line| std::str::from_utf8(line).unwrap_or(""))
        .collect();
    format!("(data |{}|)", lines.join("\n"))
}

fn property_name<'a>(node: &Node<'a>) -> Option<&'a str> {
    (tag(node) == Some("property")).then(|| node.as_list()?.get(1)?.as_atom())?
}

fn property_value<'a>(node: &Node<'a>) -> Option<&'a str> {
    node.as_list()?.get(2)?.as_atom()
}

/// `(property "name" "old" ...)` with its value replaced.
fn with_value(property: &str, value: &str) -> Result<String> {
    let arena = Arena::new();
    let root = arena.parse(property)?;
    let span = root
        .as_list()
        .and_then(|list| list.get(2))
        .context("property has no value")?
        .span();
    Ok(format!(
        "{}{}{}",
        &property[..span.start],
        quote_string(value),
        &property[span.end..]
    ))
}

/// The list `text` with its UUID replaced by `id`, where KiCad writes it:
/// before `(effects ...)` on text, after `(layer ...)` on a zone, last on
/// everything else. With `hide`, also hidden.
fn with_child(text: &str, id: &str, hide: bool) -> Result<String> {
    let arena = Arena::new();
    let root = arena.parse(text)?;
    let list = root.as_list().context("not a list")?;
    let zone = tag(root) == Some("zone");
    let mut out = String::from("(");
    let mut placed = false;
    for part in list {
        match tag(part) {
            Some("uuid") => continue,
            Some("effects") if !placed => {
                out.push_str(id);
                placed = true;
            }
            _ => {}
        }
        out.push_str(&text[part.span().start..part.span().end]);
        out.push(' ');
        if hide && tag(part) == Some("layer") {
            out.push_str("(hide yes)");
        }
        if zone && !placed && matches!(tag(part), Some("layer" | "layers")) {
            out.push_str(id);
            placed = true;
        }
    }
    if !placed {
        out.push_str(id);
    }
    out.push(')');
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::view::PadNet;

    fn spot(pose: Pose) -> Spot<'static> {
        Spot {
            uuid: "f",
            pose,
            locked: false,
            board_layers: None,
        }
    }

    #[test]
    fn millimetres_are_written_like_kicad() {
        assert_eq!(mm(146_885_000), "146.885");
        assert_eq!(mm(-500), "-0.0005");
        assert_eq!(mm(20_000_000), "20");
    }

    #[test]
    fn a_back_authored_footprint_flips_only_when_placed_on_the_front() {
        let library = LibFootprint::parse(format!(
            r#"(footprint "X" (version {FORMAT_VERSION}) (layer "B.Cu")
            (pad "1" smd rect (at 2 3) (size 1 1) (layers "B.Cu" "In1.Cu")))"#
        ))
        .unwrap();
        let layers = BTreeSet::from(["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]);
        for (back, at, copper) in [
            (true, "2 3", "\"B.Cu\" \"In1.Cu\""),
            (false, "2 -3", "\"F.Cu\" \"In2.Cu\""),
        ] {
            let spot = Spot {
                board_layers: Some(&layers),
                ..spot(Pose {
                    back,
                    ..Default::default()
                })
            };
            let placed = instantiate(&library, "X", &FootprintView::default(), spot, None).unwrap();
            assert!(
                placed.contains(&format!("(at {at}) (size 1 1) (layers {copper})")),
                "{placed}"
            );
        }
    }

    /// A custom pad is as large as the shapes it is made of, which are
    /// drawn around its centre and turn with it.
    #[test]
    fn the_bounds_of_a_custom_pad_include_its_shapes() {
        let library = |angle: &str| {
            LibFootprint::parse(format!(
                r#"(footprint "X" (version {FORMAT_VERSION}) (generator "pcbnew") (layer "F.Cu")
                    (pad "1" smd custom (at 10 0{angle}) (size 0.1 0.1) (layers "F.Cu")
                        (primitives (gr_poly (pts (xy 0 -1) (xy 4 -1) (xy 4 1) (xy 0 1)) (width 0) (fill yes)))))"#
            ))
            .unwrap()
        };
        let mm = |n: f64| nm(n);
        assert_eq!(
            library("").bbox,
            Some((mm(9.95), mm(-1.0), mm(4.05), mm(2.0)))
        );
        // KiCad turns a pad anticlockwise on screen, where y grows downwards.
        assert_eq!(
            library(" 90").bbox,
            Some((mm(9.0), mm(-4.0), mm(2.0), mm(4.05)))
        );
    }

    /// The first two payloads are `zstd --no-check` and `zstd --check` of
    /// the same bytes, the third of other bytes.
    #[test]
    fn payloads_that_decode_to_the_same_bytes_are_the_same_file() {
        let (plain, checked) = (
            "KLUv/QBYuQAASVNPLTEwMzAzLTIxOyBvbmUgbW9kZWw=",
            "KLUv/QRYuQAASVNPLTEwMzAzLTIxOyBvbmUgbW9kZWwn/pEU",
        );
        let other = "KLUv/QRY2QAASVNPLTEwMzAzLTIxOyBhbm90aGVyIG1vZGVsBNeP+A==";
        assert_ne!(plain, checked);
        assert!(same_file(plain, plain));
        assert!(same_file(plain, checked));
        assert!(!same_file(checked, other));
        assert!(
            !same_file(plain, "KLUv/SBX"),
            "a payload that does not decode"
        );
    }

    #[test]
    fn arc_bounds_include_the_extreme_it_passes() {
        // The upper half of a unit circle (y grows down).
        let points = arc_points((-1.0, 0.0), (0.0, -1.0), (1.0, 0.0));
        let rect = bounds(&points, 0);
        assert_eq!(rect, (-1, -1, 2, 1));
    }

    /// KiCad saves a board with a stroke width on every field that is not
    /// one of its four, also where the library gave none.
    #[test]
    fn a_library_field_without_a_stroke_width_gets_the_boards() {
        let font = |thickness: &str| format!("(effects (font (size 1.27 1.27){thickness}))");
        let library = LibFootprint::parse(format!(
            r#"(footprint "X" (version {FORMAT_VERSION}) (generator "pcbnew") (layer "F.Cu")
                (property "Datasheet" "" (at 0 0 0) (layer "F.Fab") (hide yes) {plain})
                (property "LCSC Part" "C1" (at 0 0 0) (layer "F.Fab") (hide yes) {plain})
                (property "Rating" "5V" (at 0 0 0) (layer "F.Fab") (hide yes) {thin}))"#,
            plain = font(""),
            thin = font(" (thickness 0.1)"),
        ))
        .unwrap();
        let view = FootprintView {
            fpid: "lib:X".to_string(),
            ..Default::default()
        };
        let text = instantiate(&library, "X", &view, spot(Pose::default()), None).unwrap();
        let font_of = |name: &str| {
            let at = text.find(&format!("(property \"{name}\"")).unwrap();
            let font = &text[at + text[at..].find("(font").unwrap()..];
            &font[..font.find("))").unwrap() + 2]
        };
        assert_eq!(font_of("Datasheet"), "(font (size 1.27 1.27))");
        assert_eq!(
            font_of("LCSC Part"),
            "(font (size 1.27 1.27) (thickness 0.15))"
        );
        assert_eq!(font_of("Rating"), "(font (size 1.27 1.27) (thickness 0.1))");
    }

    #[test]
    fn flags_the_library_lacks_go_after_its_margins() {
        let library = LibFootprint::parse(format!(
            r#"(footprint "X" (version {FORMAT_VERSION}) (generator "pcbnew") (layer "F.Cu") (solder_paste_margin_ratio -1) (duplicate_pad_numbers_are_jumpers no))"#
        ))
        .unwrap();
        let view = FootprintView {
            fpid: "lib:X".to_string(),
            flags: Flags {
                exclude_from_bom: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let text = instantiate(&library, "X", &view, spot(Pose::default()), None).unwrap();
        assert!(
            text.contains(
                "(solder_paste_margin_ratio -1)(attr exclude_from_bom)(duplicate_pad_numbers_are_jumpers no)"
            ),
            "{text}"
        );

        // The same place on a footprint that is already on a board.
        let arena = Arena::new();
        let placed = arena.parse(&text).unwrap().as_list().unwrap();
        let without: Vec<_> = placed
            .iter()
            .filter(|item| tag(item) != Some("attr"))
            .cloned()
            .collect();
        assert_eq!(
            tag(&without[attr_anchor(&without)]),
            Some("solder_paste_margin_ratio")
        );
    }

    #[test]
    fn a_net_goes_after_the_chamfered_corners() {
        let pad = r#"(pad "1" smd roundrect (at 0 0) (size 1 1) (layers "F.Cu") (roundrect_rratio 0) (chamfer_ratio 0.45) (chamfer bottom_left) (uuid "u"))"#;
        let arena = Arena::new();
        let pad = arena.parse(pad).unwrap().as_list().unwrap();
        assert_eq!(tag(&pad[pad_anchor(pad, "net")]), Some("chamfer"));
    }

    /// KiCad saves a footprint's zones in the order of their corners on the
    /// board, so turning the footprint around swaps two zones side by side.
    #[test]
    fn zones_are_in_the_order_of_where_they_land() {
        let zone = |name: &str, x: i32| {
            format!(
                r#"(zone (layer "F.Cu") (name "{name}") (polygon (pts (xy {x} -1) (xy {} -1) (xy {} 1) (xy {x} 1))))"#,
                x + 1,
                x + 1
            )
        };
        let library = LibFootprint::parse(format!(
            r#"(footprint "X" (version {FORMAT_VERSION}) (generator "pcbnew") (layer "F.Cu") {} {})"#,
            zone("left", -3),
            zone("right", 2)
        ))
        .unwrap();
        let view = FootprintView {
            fpid: "lib:X".to_string(),
            ..Default::default()
        };
        let order = |rotation: f64| {
            let pose = Pose {
                x: nm(10.0),
                y: nm(10.0),
                rotation,
                back: false,
            };
            let text = instantiate(&library, "X", &view, spot(pose), None).unwrap();
            text.find("\"left\"").unwrap() < text.find("\"right\"").unwrap()
        };
        assert!(order(0.0), "as the library has them");
        assert!(!order(180.0), "the right zone is now the one further left");
    }

    /// The library gains a second pad `1` ahead of the one the board has. The
    /// pad the board has keeps its UUID, and the new pad gets one of its own.
    #[test]
    fn a_pad_added_ahead_of_its_namesake_gets_its_own_uuid() {
        let pad = |x: i32| format!(r#"(pad "1" smd rect (at {x} 0) (size 1 1) (layers "F.Cu"))"#);
        let library = |pads: String| {
            let head = format!(r#"(footprint "X" (version {FORMAT_VERSION}) (generator "pcbnew")"#);
            LibFootprint::parse(format!(r#"{head} (layer "F.Cu") {pads})"#)).unwrap()
        };
        let view = FootprintView {
            fpid: "lib:X".to_string(),
            ..Default::default()
        };
        let uuids = |text: &str| -> Vec<(String, String)> {
            let arena = Arena::new();
            let root = arena.parse(text).unwrap();
            let pads = root.as_list().unwrap().iter();
            pads.filter(|item| tag(item) == Some("pad"))
                .map(|pad| {
                    let list = pad.as_list().unwrap();
                    let at = child_numbers(list, "at")[0];
                    (mm(nm(at)), child_text(list, "uuid").unwrap().to_string())
                })
                .collect()
        };
        let pose = Pose::default();
        let old = instantiate(&library(pad(2)), "X", &view, spot(pose), None).unwrap();
        let kept = uuids(&old)[0].1.clone();

        let arena = Arena::new();
        let src = format!("(kicad_pcb (version {FORMAT_VERSION}) {old})");
        let board = super::super::board::extract(arena.parse(&src).unwrap()).unwrap();
        let donor = Donor {
            src: &src,
            footprint: &board.footprints[0],
        };
        let wider = library(format!("{} {}", pad(0), pad(2)));
        let new = instantiate(&wider, "X", &view, spot(pose), Some(&donor)).unwrap();
        let new = uuids(&new);
        assert_eq!(new[1], ("2".to_string(), kept.clone()));
        assert_eq!(new[0].0, "0");
        assert_ne!(new[0].1, kept);
    }

    /// Flipping a footprint to the back mirrors each pad top to bottom, so
    /// the corners it has chamfered are the other two: what pcbnew writes
    /// for `L_Bourns_SDR0604` and its `(chamfer top_left top_right)`.
    #[test]
    fn a_pad_on_the_back_has_its_other_corners_chamfered() {
        let library = LibFootprint::parse(format!(
            r#"(footprint "X" (version {FORMAT_VERSION}) (generator "pcbnew") (layer "F.Cu")
                (pad "1" smd roundrect (at 0 -2) (size 1 1) (layers "F.Cu") (roundrect_rratio 0) (chamfer_ratio 0.2) (chamfer top_left top_right))
                (pad "2" smd roundrect (at 0 2) (size 1 1) (layers "F.Cu") (roundrect_rratio 0) (chamfer_ratio 0.2) (chamfer top_left bottom_right)))"#
        ))
        .unwrap();
        let view = FootprintView {
            fpid: "lib:X".to_string(),
            ..Default::default()
        };
        let placed = |back: bool| {
            let pose = Pose {
                back,
                ..Default::default()
            };
            instantiate(&library, "X", &view, spot(pose), None).unwrap()
        };
        let front = placed(false);
        assert!(front.contains("(chamfer top_left top_right)"), "{front}");
        assert!(front.contains("(chamfer top_left bottom_right)"), "{front}");
        let back = placed(true);
        assert!(
            back.contains("(chamfer bottom_left bottom_right)"),
            "{back}"
        );
        // KiCad names the corners in one order: top before bottom.
        assert!(back.contains("(chamfer top_right bottom_left)"), "{back}");
    }

    /// A library footprint of `body`, placed at `(x, y)` millimetres.
    fn placed_at(body: &str, x: f64, y: f64, rotation: f64, back: bool) -> Result<String> {
        let library = LibFootprint::parse(format!(
            r#"(footprint "X" (version {FORMAT_VERSION}) (generator "pcbnew") (layer "F.Cu") {body})"#
        ))?;
        let view = FootprintView {
            fpid: "lib:X".to_string(),
            ..Default::default()
        };
        let pose = Pose {
            x: nm(x),
            y: nm(y),
            rotation,
            back,
        };
        let board: BTreeSet<&str> = ["F.Cu", "B.Cu", "F.Paste", "B.Paste", "Dwgs.User"].into();
        let spot = Spot {
            board_layers: Some(&board),
            ..spot(pose)
        };
        instantiate(&library, "X", &view, spot, None)
    }

    #[track_caller]
    fn assert_has(text: &str, parts: &[&str]) {
        for part in parts {
            assert!(text.contains(part), "no `{part}` in {text}");
        }
    }

    /// A trapezoid pad's slant turns with the pad and is mirrored on the
    /// back, as pcbnew writes `D_SMA-SMB_Universal_Handsoldering`.
    #[test]
    fn a_trapezoid_on_the_back_slants_the_other_way() {
        let body = r#"(pad "1" smd trapezoid (at -2 0) (size 2 1.5) (rect_delta 0 0.3) (layers "F.Cu"))
            (pad "2" smd trapezoid (at 2 0 90) (size 2 1.5) (rect_delta 1 0) (layers "F.Cu"))"#;
        let front = placed_at(body, 0.0, 0.0, 90.0, false).unwrap();
        assert_has(&front, &["(rect_delta 0 0.3)", "(rect_delta 1 0)"]);
        let back = placed_at(body, 0.0, 0.0, 30.0, true).unwrap();
        assert_has(&back, &["(rect_delta 0 -0.3)", "(rect_delta 1 0)"]);
    }

    /// A text box keeps its corners while its footprint sits on the axes,
    /// becomes four corners off them, and reads from behind on the back:
    /// what pcbnew writes for `Raytac_MDBT42Q`.
    #[test]
    fn a_text_box_turns_with_its_footprint() {
        let body = r#"(fp_text_box "KEEP-OUT AREA" (start -6 -9) (end 6 -4.2) (margins 0.35 0.35 0.35 0.35)
            (layer "Dwgs.User") (uuid "86bce1e2-d9d0-4edc-b1c6-d29ff369dc0d")
            (effects (font (size 0.4 0.4) (thickness 0.1)) (justify top))
            (border yes) (stroke (width 0.1) (type solid)) (knockout no))"#;
        let turned = placed_at(body, 30.0, 20.0, 270.0, false).unwrap();
        assert_has(&turned, &["(start -6 -9) (end 6 -4.2) (margins"]);
        assert!(!turned.contains("(angle"), "{turned}");
        let slanted = placed_at(body, 50.0, 20.0, 30.0, false).unwrap();
        assert_has(
            &slanted,
            &["(pts (xy -5.999999 -9) (xy 6 -9.000001) (xy 6 -4.2) (xy -5.999999 -4.2)) (margins"],
        );
        let back = placed_at(body, 70.0, 20.0, 90.0, true).unwrap();
        assert_has(
            &back,
            &[
                "(start -6 9) (end 6 4.2)",
                "(angle 180) (layer \"Dwgs.User\")",
            ],
        );
        let both = placed_at(body, 90.0, 20.0, 30.0, true).unwrap();
        assert_has(
            &both,
            &[
                "(pts (xy -6 4.2) (xy 5.999999 4.2) (xy 5.999999 9) (xy -6 9.000001))",
                "(angle 180)",
            ],
        );
    }

    /// A rectangle with rounded corners that no longer sits on the axes
    /// becomes the four arcs of its corners, as pcbnew writes it.
    #[test]
    fn a_rounded_rectangle_off_the_axes_becomes_its_corners() {
        let body = r#"(fp_rect (start -4 -2) (end 4 2) (radius 0.5) (stroke (width 0.1) (type solid)) (fill no) (layer "F.Fab") (uuid "a"))"#;
        let straight = placed_at(body, 0.0, 0.0, 90.0, false).unwrap();
        assert_has(
            &straight,
            &["(fp_rect (start -4 -2) (end 4 2) (radius 0.5)"],
        );
        let slanted = placed_at(body, 0.0, 0.0, 30.0, false).unwrap();
        assert_has(
            &slanted,
            &[
                "(fp_poly (pts (arc (start -4 -1.5) (mid -3.853553 -1.853552) (end -3.5 -2))",
                "(arc (start 3.5 -2) (mid 3.853553 -1.853553) (end 4 -1.5))",
                "(arc (start 4 1.5) (mid 3.853553 1.853552) (end 3.5 2))",
                "(arc (start -3.5 2) (mid -3.853553 1.853553) (end -4 1.5))) (stroke",
            ],
        );
        assert!(!slanted.contains("(radius"), "{slanted}");
    }

    /// Mirroring swaps the ends of an arc and keeps its middle. KiCad finds
    /// the middle again from the ends and a centre, here 22 nm away; it
    /// saves this one as it is. An arc of `RaspberryPi_Pico_Common_SMD`.
    #[test]
    fn an_arc_on_the_back_is_the_library_arc_mirrored() {
        let body = r#"(fp_arc (start -10.579676 -25.19) (mid -10.357938 -25.493944) (end -10 -25.61) (stroke (width 0.12) (type solid)) (layer "F.SilkS") (uuid "a"))"#;
        let front = placed_at(body, 0.0, 0.0, 90.0, false).unwrap();
        assert_has(
            &front,
            &["(start -10.579676 -25.19) (mid -10.357938 -25.493944) (end -10 -25.61)"],
        );
        let back = placed_at(body, 0.0, 0.0, 0.0, true).unwrap();
        assert_has(
            &back,
            &["(start -10 25.61) (mid -10.357938 25.493944) (end -10.579676 25.19)"],
        );
    }

    const DIMENSION_STYLE: &str = r#"(format (prefix "") (suffix "") (units 3) (units_format 1) (precision 4))
        (style (thickness 0.1) (arrow_length 1.27) (text_position_mode 0) (arrow_direction outward)
            (extension_height 0.58642) (extension_offset 0.5) (keep_text_aligned yes))"#;

    fn dimension(form: &str, pts: &str, more: &str, at: &str) -> String {
        format!(
            r#"(dimension (type {form}) (layer "User.2") (uuid "5a6ff977-53c6-4f36-9f80-a0b8f1c6699c")
                (pts {pts}) {more} {DIMENSION_STYLE}
                (gr_text "56.0000 mm" (at {at}) (layer "User.2") (uuid "5a6ff977-53c6-4f36-9f80-a0b8f1c6699c")
                    (effects (font (size 1 1) (thickness 0.15)))))"#
        )
    }

    /// A board stores a footprint's dimension where it is on the board, and
    /// KiCad puts its text beside the line it measures along whenever the
    /// dimension moves: what pcbnew writes for `Smolhaj_Scale_0.1`.
    #[test]
    fn a_dimension_is_where_it_is_on_the_board() {
        let body = dimension(
            "aligned",
            "(xy 0 0) (xy -56 0)",
            "(height 15.25)",
            "-28 -16.4 0",
        );
        let front = placed_at(&body, 10.0, 20.0, 0.0, false).unwrap();
        assert_has(
            &front,
            &[
                "(pts (xy 10 20) (xy -46 20)) (height 15.25)",
                "(at -18 3.6 0)",
            ],
        );
        let slanted = placed_at(&body, 50.0, 20.0, 30.0, false).unwrap();
        assert_has(
            &slanted,
            &[
                "(pts (xy 50 20) (xy 1.502577 48)) (height 15.25)",
                "(at 17.551288 19.797184 29.99999929)",
            ],
        );
        // It measures on its other side once mirrored.
        let back = placed_at(&body, 90.0, 20.0, 30.0, true).unwrap();
        assert_has(
            &back,
            &[
                "(pts (xy 90 20) (xy 41.502577 48)) (height -15.25)",
                "(at 72.801288 46.210958 29.99999929)",
            ],
        );
        // Its text has the dimension's new UUID, as KiCad gives the two one.
        let id = child_uuid("f", "item", "0");
        assert_eq!(
            back.matches(&format!("(uuid \"{id}\")")).count(),
            2,
            "{back}"
        );
    }

    /// A dimension along an axis stays along one as its footprint turns by
    /// right angles, as pcbnew writes it, and would measure another length
    /// at any other angle, so there it is refused.
    #[test]
    fn a_dimension_along_an_axis_keeps_to_the_axes() {
        let body = dimension(
            "orthogonal",
            "(xy -3 5) (xy 4 7)",
            "(height 1.5) (orientation 0)",
            "0 0 0",
        );
        let turned = placed_at(&body, 30.0, 20.0, 90.0, false).unwrap();
        assert_has(
            &turned,
            &[
                "(pts (xy 35 23) (xy 37 16)) (height 1.5) (orientation 1)",
                "(at 35.35 19.5 90)",
            ],
        );
        let other = placed_at(&body, 130.0, 20.0, 270.0, false).unwrap();
        assert_has(
            &other,
            &[
                "(pts (xy 125 17) (xy 123 24)) (height -1.5) (orientation 1)",
                "(at 122.35 20.5 90)",
            ],
        );
        let back = placed_at(&body, 70.0, 20.0, 0.0, true).unwrap();
        assert_has(
            &back,
            &[
                "(pts (xy 67 15) (xy 74 13)) (height -1.5) (orientation 0)",
                "(at 70.5 12.35 0)",
            ],
        );
        let slanted = placed_at(&body, 0.0, 0.0, 30.0, false);
        assert!(format!("{:#}", slanted.unwrap_err()).contains("dimension along an axis"));
    }

    /// A zone's arc is placed like its corners, and the zone is on those of
    /// its layers that the board has: what pcbnew writes for
    /// `RaspberryPi_Pico_Common_SMD` on a board of two copper layers.
    #[test]
    fn a_zone_with_an_arc_lands_on_the_layers_the_board_has() {
        let body = r#"(zone (layers "F.Cu" "B.Cu" "In1.Cu" "In2.Cu" "F.Paste") (name "TP") (hatch full 0.5)
            (polygon (pts (xy -0.6 22.9) (xy 0 22.9)
                (arc (start 0 26.5) (mid -0.707107 26.207107) (end -1 25.5)) (xy -1 23.3))))"#;
        let front = placed_at(body, 130.0, 20.0, 270.0, false).unwrap();
        assert_has(
            &front,
            &[
                r#"(layers "F.Cu" "B.Cu" "F.Paste")"#,
                "(xy 107.1 19.4) (xy 107.1 20) (arc (start 103.5 20) (mid 103.792893 19.292893) (end 104.5 19)) (xy 106.7 19)",
            ],
        );
        let back = placed_at(body, 70.0, 20.0, 0.0, true).unwrap();
        assert_has(
            &back,
            &[
                r#"(layers "F.Cu" "B.Cu" "B.Paste")"#,
                "(xy 69.4 -2.9) (xy 70 -2.9) (arc (start 70 -6.5) (mid 69.292893 -6.207107) (end 69 -5.5)) (xy 69 -3.3)",
            ],
        );
    }

    /// KiCad orders a footprint's zones by how many corners they have, and
    /// counts the corners it draws an arc with. In
    /// `RaspberryPi_Pico_Common_SMD` a zone of eight corners and a quarter
    /// circle comes after those of eighteen corners and before those of
    /// thirty-three.
    #[test]
    fn a_zone_with_an_arc_is_ordered_by_the_corners_of_the_arc() {
        let corners = |name: &str, count: usize| {
            let pts: Vec<String> = (0..count)
                .map(|i| {
                    let angle = i as f64 * std::f64::consts::TAU / count as f64;
                    format!("(xy {:.3} {:.3})", 30.0 + angle.cos(), angle.sin())
                })
                .collect();
            format!(
                r#"(zone (layer "F.Cu") (name "{name}") (polygon (pts {})))"#,
                pts.join(" ")
            )
        };
        let arc = r#"(zone (layer "F.Cu") (name "arc") (polygon (pts (xy 9.4 42.9) (xy 10 42.9)
            (arc (start 10 46.5) (mid 9.292893 46.207107) (end 9 45.5)) (xy 9 43.3) (xy 9.002193 43.236994)
            (xy 9.041133 43.117148) (xy 9.115201 43.015201) (xy 9.217148 42.941133) (xy 9.336994 42.902193))))"#;
        let body = format!(
            "{} {arc} {}",
            corners("thirty-three", 33),
            corners("eighteen", 18)
        );
        let text = placed_at(&body, 0.0, 0.0, 0.0, false).unwrap();
        let at = |name: &str| text.find(&format!("\"{name}\"")).unwrap();
        assert!(
            at("eighteen") < at("arc") && at("arc") < at("thirty-three"),
            "{text}"
        );
    }

    /// A group names its members by UUID, and placing a footprint gives each
    /// of them a new one. The group on the board holds the same items, and a
    /// group left with none is not written, as KiCad writes none.
    #[test]
    fn a_group_holds_what_its_members_became() {
        let line = |layer: &str, uuid: &str| {
            format!(
                r#"(fp_line (start 0 0) (end 1 0) (stroke (width 0.1) (type solid)) (layer "{layer}") (uuid "{uuid}"))"#
            )
        };
        let library = LibFootprint::parse(format!(
            r#"(footprint "X" (version {FORMAT_VERSION}) (generator "pcbnew") (layer "F.Cu") {} {} {}
                (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu") (uuid "00000000-0000-0000-0000-00000000000c"))
                (group "silk" (uuid "00000000-0000-0000-0000-0000000000e1") (locked yes)
                    (members "00000000-0000-0000-0000-00000000000b" "00000000-0000-0000-0000-00000000000a" "00000000-0000-0000-0000-0000000000ff"))
                (group "copper" (uuid "00000000-0000-0000-0000-0000000000e2")
                    (members "00000000-0000-0000-0000-00000000000c" "00000000-0000-0000-0000-0000000000e1"))
                (group "gone" (uuid "00000000-0000-0000-0000-0000000000e3")
                    (members "00000000-0000-0000-0000-0000000000ff")))"#,
            line("F.SilkS", "00000000-0000-0000-0000-00000000000a"),
            line("F.SilkS", "00000000-0000-0000-0000-00000000000b"),
            line("F.Fab", "00000000-0000-0000-0000-00000000000d"),
        ))
        .unwrap();
        let view = FootprintView {
            fpid: "lib:X".to_string(),
            ..Default::default()
        };
        let text = instantiate(&library, "X", &view, spot(Pose::default()), None).unwrap();
        assert!(!text.contains("00000000-0000-0000-0000"), "{text}");

        let arena = Arena::new();
        let root = arena.parse(&text).unwrap();
        let items = root.as_list().unwrap();
        let uuids = |kind: &str, layer: &str| -> Vec<&str> {
            let on = |item: &&Node<'_>| {
                let list = item.as_list().unwrap_or_default();
                tag(item) == Some(kind) && child_text(list, "layer").is_none_or(|l| l == layer)
            };
            let mut uuids: Vec<&str> = items.iter().filter(on).filter_map(library_uuid).collect();
            uuids.sort();
            uuids
        };
        let groups: Vec<&[Node<'_>]> = items
            .iter()
            .filter(|item| tag(item) == Some("group"))
            .filter_map(Node::as_list)
            .collect();
        let name = |group: &[Node<'_>]| group[1].as_atom().map(str::to_string);
        // KiCad saves the group on copper before the one on silk alone.
        let names: Vec<_> = groups.iter().map(|group| name(group)).collect();
        assert_eq!(names, [Some("copper".into()), Some("silk".into())]);
        let (copper, silk) = (groups[0], groups[1]);

        assert_eq!(members(silk), uuids("fp_line", "F.SilkS"));
        assert_eq!(child_text(silk, "locked"), Some("yes"));
        let mut held = uuids("pad", "");
        held.extend(child_text(silk, "uuid"));
        held.sort();
        assert_eq!(members(copper), held);
    }

    /// Two lands share a number and a centre. Whatever order the library and
    /// the board list them in, each new pad takes the UUID of the old pad of
    /// its own type.
    #[test]
    fn a_replacement_pairs_concentric_pads_by_what_they_are() {
        let smd = r#"(pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu")"#;
        let circle = smd.replace("rect", "circle");
        let hole = r#"(pad "1" thru_hole circle (at 0 0) (size 2 2) (drill 1) (layers "*.Cu")"#;
        let library = LibFootprint::parse(format!(
            r#"(footprint "X" (version {FORMAT_VERSION}) (generator "pcbnew") (layer "F.Cu") {smd}) {circle}) {hole}))"#
        ))
        .unwrap();
        let board = format!(
            r#"(kicad_pcb (version {FORMAT_VERSION}) (generator "pcbnew") (footprint "lib:X" (layer "F.Cu") (uuid "f") (at 5 5) {hole} (uuid "hole")) {circle} (uuid "circle")) {smd} (uuid "smd"))))"#
        );
        let arena = Arena::new();
        let placed = crate::sync::board::extract(arena.parse(&board).unwrap()).unwrap();
        let donor = Donor {
            src: &board,
            footprint: &placed.footprints[0],
        };
        let view = FootprintView {
            fpid: "lib:X".to_string(),
            ..Default::default()
        };
        let pose = placed.footprints[0].pose;
        let text = instantiate(&library, "X", &view, spot(pose), Some(&donor)).unwrap();
        assert!(text.contains(&format!(r#"{smd} (uuid "smd")"#)), "{text}");
        assert!(
            text.contains(&format!(r#"{circle} (uuid "circle")"#)),
            "{text}"
        );
        assert!(text.contains(r#"(layers "*.Cu") (uuid "hole")"#), "{text}");
    }

    /// Pads that share a number and a place are told apart by the layers
    /// they are on, so a replacement leaves each with its UUID: lands on
    /// either side of a footprint on the back, which the library has as they
    /// are on the front, and openings without a number in paste and in mask.
    #[test]
    fn a_replacement_pairs_pads_at_one_place_by_their_layers() {
        let land = |side: &str| {
            format!(
                r#"(pad "1" smd circle (at 0 0) (size 2 2) (layers "{side}.Cu" "{side}.Mask"))"#
            )
        };
        let opening =
            |layer: &str| format!(r#"(pad "" smd rect (at 0 0) (size 1 1) (layers "{layer}"))"#);
        let cases = [
            (true, [land("F"), land("B")]),
            (false, [opening("F.Paste"), opening("F.Mask")]),
        ];
        for (back, pads) in cases {
            let library = LibFootprint::parse(format!(
                r#"(footprint "X" (version {FORMAT_VERSION}) (generator "pcbnew") (layer "F.Cu") {})"#,
                pads.concat()
            ))
            .unwrap();
            let view = FootprintView {
                fpid: "lib:X".to_string(),
                ..Default::default()
            };
            let pose = Pose {
                back,
                ..Default::default()
            };
            let first = instantiate(&library, "X", &view, spot(pose), None).unwrap();
            let board = format!("(kicad_pcb (version {FORMAT_VERSION}) {first})");
            let arena = Arena::new();
            let placed = crate::sync::board::extract(arena.parse(&board).unwrap()).unwrap();
            let donor = Donor {
                src: &board,
                footprint: &placed.footprints[0],
            };
            let again = instantiate(&library, "X", &view, spot(pose), Some(&donor)).unwrap();
            assert_eq!(again, first, "{pads:?}");
        }
    }

    /// A pad whose copper differs by layer has, on the back, what its back
    /// had as its own and what its front had in its `B.Cu` layer, each
    /// mirrored: what pcbnew writes when it flips the footprint.
    #[test]
    fn a_padstack_on_the_back_has_its_front_and_back_swapped() {
        let every = r#"(pad "1" thru_hole trapezoid (at 0 0) (size 2 1) (rect_delta 0.2 0) (drill 0.5 (offset 0.1 0.2))
            (layers "*.Cu" "F.Mask") (remove_unused_layers no) (clearance 0.3) (zone_connect 0)
            (thermal_bridge_width 0.3) (thermal_bridge_angle 30) (thermal_gap 0.4) (tenting (front yes) (back no))
            (padstack (mode front_inner_back) (layer "Inner" (shape circle) (size 1.2 1.2) (offset 0.1 0.2))
                (layer "B.Cu" (shape roundrect) (size 1.4 2.4) (offset 0.3 0.4) (roundrect_rratio 0.1) (chamfer_ratio 0.2)
                    (chamfer top_left bottom_right) (thermal_gap 0.7) (thermal_bridge_width 0.6) (clearance 0.9) (zone_connect 0))))"#;
        let back = placed_at(every, 100.0, 10.0, 180.0, true).unwrap();
        assert_has(
            &back,
            &[
                concat!(
                    r#"(pad "1" thru_hole roundrect (at 0 0 180) (size 1.4 2.4) (drill 0.5 (offset 0.3 -0.4)) "#,
                    r#"(layers "*.Cu" "B.Mask") (remove_unused_layers no) (roundrect_rratio 0.1) (chamfer_ratio 0.2) "#,
                    r#"(chamfer top_right bottom_left) (clearance 0.9) (zone_connect 0) (thermal_bridge_width 0.6) "#,
                    r#"(thermal_gap 0.7) (tenting (front no) (back yes)) (uuid "#
                ),
                concat!(
                    r#"(padstack (mode front_inner_back) (layer "Inner" (shape circle) (size 1.2 1.2) (offset 0.1 -0.2)) "#,
                    r#"(layer "B.Cu" (shape trapezoid) (size 2 1) (rect_delta 0.2 0) (offset 0.1 -0.2) "#,
                    r#"(thermal_bridge_angle 30) (thermal_gap 0.4) (thermal_bridge_width 0.3) (clearance 0.3) (zone_connect 0)))"#
                ),
            ],
        );
        // On the front the pad is as its library has it.
        let front = placed_at(every, 100.0, 10.0, 0.0, false).unwrap();
        assert_has(&front, &["thru_hole trapezoid (at 0 0) (size 2 1)"]);

        // A pin whose land is larger on the side its part is on. Each layer
        // that had the front's copper says how it connects to zones.
        let pin = r#"(pad "1" thru_hole circle (at 0 0) (size 1.83 1.83) (drill 0.533) (layers "*.Cu" "*.Mask" "F.Paste")
            (remove_unused_layers yes) (keep_end_layers yes) (thermal_bridge_angle 90)
            (padstack (mode front_inner_back) (layer "Inner" (shape circle) (size 1.2 1.2))
                (layer "B.Cu" (shape circle) (size 1.2 1.2) (zone_connect -1))))"#;
        let back = placed_at(pin, 100.0, 10.0, 180.0, true).unwrap();
        assert_has(
            &back,
            &[
                concat!(
                    r#"(pad "1" thru_hole circle (at 0 0 180) (size 1.2 1.2) (drill 0.533) (layers "*.Cu" "*.Mask" "B.Paste") "#,
                    r#"(remove_unused_layers yes) (keep_end_layers yes) (zone_layer_connections) (uuid "#
                ),
                concat!(
                    r#"(padstack (mode front_inner_back) (layer "Inner" (shape circle) (size 1.2 1.2)) "#,
                    r#"(layer "B.Cu" (shape circle) (size 1.83 1.83) (thermal_bridge_angle 90) (zone_connect -1)))"#
                ),
            ],
        );

        // Sync says what it cannot turn over instead of placing it wrong.
        let layered = pin.replace("front_inner_back", "custom");
        let error = placed_at(&layered, 0.0, 0.0, 0.0, true).unwrap_err();
        assert!(error.to_string().contains("`custom` padstack"), "{error}");
        assert!(placed_at(&layered, 0.0, 0.0, 0.0, false).is_ok());
    }

    /// Mirroring reverses a lone arc, so its ends swap. An arc that is part
    /// of an outline keeps its ends, for the outline to go on from where the
    /// arc ends: what pcbnew writes when it flips the footprint.
    #[test]
    fn an_arc_of_an_outline_on_the_back_keeps_its_ends() {
        let outline = "(pts (xy 0 0) (arc (start 4 0) (mid 5 2) (end 4 3)) (xy 0 3))";
        let body = format!(
            r#"(fp_poly {outline} (stroke (width 0.1) (type solid)) (fill yes) (layer "F.SilkS"))
            (pad "1" smd custom (at 0 0) (size 0.5 0.5) (layers "F.Cu") (options (clearance outline) (anchor circle))
                (primitives (gr_poly {outline} (width 0.1) (fill yes)) (gr_arc (start 0 1) (mid 1.5 2.5) (end 0 4) (width 0.2))))"#
        );
        let back = placed_at(&body, 100.0, 10.0, 180.0, true).unwrap();
        let mirrored = "(pts (xy 0 0) (arc (start 4 0) (mid 5 -2) (end 4 -3)) (xy 0 -3))";
        assert_has(
            &back,
            &[
                &format!("(fp_poly {mirrored}"),
                &format!("(gr_poly {mirrored}"),
                "(gr_arc (start 0 -4) (mid 1.5 -2.5) (end 0 -1)",
            ],
        );
    }

    /// A point of a footprint is where the footprint has it, on the side the
    /// footprint is on. KiCad 10.0 itself, flipping a footprint, mirrors the
    /// point as if it were placed on the board, which leaves it elsewhere.
    #[test]
    fn a_point_goes_where_its_footprint_goes() {
        let body = r#"(point (at 1.27 0.5) (size 2) (layer "F.Fab"))"#;
        let front = placed_at(body, 100.0, 50.0, 0.0, false).unwrap();
        assert_has(
            &front,
            &[r#"(point (at 1.27 0.5) (size 2) (layer "F.Fab") (uuid "#],
        );
        let back = placed_at(body, 100.0, 50.0, 0.0, true).unwrap();
        assert_has(
            &back,
            &[r#"(point (at 1.27 -0.5) (size 2) (layer "B.Fab") (uuid "#],
        );
    }

    /// KiCad writes what a pad has in one order, wherever the library has it
    /// and whatever sync adds: the pin's type after its name.
    #[test]
    fn a_pad_has_its_parts_in_the_order_kicad_writes_them() {
        let library = LibFootprint::parse(format!(
            r#"(footprint "X" (version {FORMAT_VERSION}) (generator "pcbnew") (layer "F.Cu")
                (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu") (pinfunction "NC") (teardrops (enabled yes))))"#
        ))
        .unwrap();
        let net = PadNet {
            net: "N".to_string(),
            no_connect: true,
        };
        let view = FootprintView {
            fpid: "lib:X".to_string(),
            pads: [("1".to_string(), net)].into(),
            ..Default::default()
        };
        let text = instantiate(&library, "X", &view, spot(Pose::default()), None).unwrap();
        assert_has(
            &text,
            &[
                r#"(layers "F.Cu") (net "N") (pinfunction "NC") (pintype "no_connect") (teardrops (enabled yes)) (uuid "#,
            ],
        );
    }

    /// The footprints a symbol accepts are not a field: KiCad writes them
    /// after the fields, without a place or a UUID. A replacement has its
    /// library's and not those of the footprint it replaces.
    #[test]
    fn a_replacement_has_the_filters_of_its_library() {
        let footprint = |filters: &str| {
            format!(
                r#"(footprint "X" (version {FORMAT_VERSION}) (generator "pcbnew") (layer "F.Cu") {filters}
                    (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu")))"#
            )
        };
        let board = format!(
            r#"(kicad_pcb (version {FORMAT_VERSION}) (generator "pcbnew") (footprint "lib:X" (layer "F.Cu") (uuid "f") (at 5 5)
                (property ki_fp_filters "R_*") (pad "1" smd rect (at 0 0) (size 2 2) (layers "F.Cu") (uuid "p"))))"#
        );
        let arena = Arena::new();
        let placed = crate::sync::board::extract(arena.parse(&board).unwrap()).unwrap();
        let donor = Donor {
            src: &board,
            footprint: &placed.footprints[0],
        };
        let view = FootprintView {
            fpid: "lib:X".to_string(),
            ..Default::default()
        };
        let replaced = |filters: &str| {
            let library = LibFootprint::parse(footprint(filters)).unwrap();
            let pose = placed.footprints[0].pose;
            instantiate(&library, "X", &view, spot(pose), Some(&donor)).unwrap()
        };
        let none = replaced("");
        assert!(!none.contains("ki_fp_filters"), "{none}");
        let own = replaced(r#"(property ki_fp_filters "C_*")"#);
        assert!(
            own.contains(r#"(property ki_fp_filters "C_*")(path "#),
            "{own}"
        );
        assert_eq!(own.matches("ki_fp_filters").count(), 1, "{own}");
    }
}
