//! The board as sync reads it: one arena parse, indexed by what the netlist owns.
//!
//! Every entry keeps the [`Node`] it came from, so a change is an edit to that
//! node's span and the rest of the file is never rewritten.

use anyhow::{Context, Result, bail};
use pcb_kicad::KiCadCliBuilder;
use pcb_sch::kicad_identity::{footprint_kiid_path, uuid_for_path};
use pcb_sexpr::edit::{Edit, apply};
use pcb_sexpr::{Arena, Node, Span};
use std::collections::BTreeMap;
use std::path::Path;

use super::footprint::{Pose, layer_id, nm};
use super::view::View;

/// The format this engine reads and writes: KiCad 10.
pub const FORMAT_VERSION: i64 = 20260206;

/// The format of KiCad 9. Sync reads a library footprint and a module
/// layout in it, by turning what it takes from them into the KiCad 10
/// format.
pub const KICAD_9: i64 = 20241229;

pub struct Board<'a> {
    pub root: &'a Node<'a>,
    pub items: &'a [Node<'a>],
    pub footprints: Vec<Footprint<'a>>,
    pub groups: Vec<Group<'a>>,
}

pub struct Footprint<'a> {
    pub node: &'a Node<'a>,
    pub items: &'a [Node<'a>],
    pub fpid: &'a str,
    pub uuid: &'a str,
    /// The KIID path, `/<uuid>/<uuid>` on a managed footprint.
    pub kiid_path: &'a str,
    pub pose: Pose,
    pub locked: bool,
    pub properties: Vec<Property<'a>>,
    pub attr: Option<&'a Node<'a>>,
    pub pads: Vec<Pad<'a>>,
}

pub struct Property<'a> {
    pub name: &'a str,
    pub value: &'a Node<'a>,
    pub node: &'a Node<'a>,
}

pub struct Pad<'a> {
    pub number: &'a str,
    pub items: &'a [Node<'a>],
}

pub struct Group<'a> {
    pub name: &'a str,
    pub uuid: &'a str,
    pub node: &'a Node<'a>,
    pub members: Option<&'a Node<'a>>,
}

/// The tag of a list node: `footprint` for `(footprint ...)`.
pub fn tag<'a>(node: &Node<'a>) -> Option<&'a str> {
    node.as_list()?.first()?.as_sym()
}

/// The first child list `(name ...)` of `items`, as a node.
pub fn child<'a>(items: &'a [Node<'a>], name: &str) -> Option<&'a Node<'a>> {
    items.iter().find(|item| tag(item) == Some(name))
}

/// What the first child list `(name ...)` of `items` holds, its name first.
pub fn child_list<'a>(items: &'a [Node<'a>], name: &str) -> Option<&'a [Node<'a>]> {
    child(items, name)?.as_list()
}

/// The first argument of the child list `(name arg ...)`, as text.
pub fn child_text<'a>(items: &'a [Node<'a>], name: &str) -> Option<&'a str> {
    child(items, name)?.as_list()?.get(1)?.as_atom()
}

pub fn number(node: &Node<'_>) -> Option<f64> {
    node.as_float().or_else(|| node.as_int().map(|n| n as f64))
}

/// The numbers of the child list `(name 1 2 ...)`.
pub fn child_numbers(items: &[Node<'_>], name: &str) -> Vec<f64> {
    child_list(items, name)
        .map(|list| list[1..].iter().filter_map(number).collect())
        .unwrap_or_default()
}

/// The format version a KiCad file declares in its header.
pub fn format_version(text: &str) -> Option<i64> {
    let head = text.get(..256).unwrap_or(text);
    let digits = head.split_once("(version")?.1.trim_start();
    digits
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// `text`, the board at `path`, as KiCad 10 text. A board from an older
/// KiCad is upgraded with `kicad-cli` in a copy, so nothing is written to
/// `path`.
pub fn current(text: String, path: &Path) -> Result<String> {
    match format_version(&text) {
        Some(FORMAT_VERSION) => Ok(text),
        Some(version) if version < FORMAT_VERSION => saved_by_kicad(&text)
            .and_then(|upgraded| tracks_in_save_order(&upgraded))
            .with_context(|| format!("Failed to upgrade {} to KiCad 10", path.display())),
        Some(version) => bail!(
            "{} is in KiCad format {version}, newer than {FORMAT_VERSION} (KiCad 10), \
             which is the format layout sync reads and writes",
            path.display()
        ),
        None => bail!("{} is not a KiCad board", path.display()),
    }
}

/// The board `text` with its tracks in the order KiCad saves them.
///
/// KiCad's first save of a board from an older version leaves the tracks in
/// the order of the net numbers that version stored. Every later save has
/// them in this order, so this is the board KiCad saves back unchanged.
pub fn tracks_in_save_order(text: &str) -> Result<String> {
    let arena = Arena::new();
    let root = arena
        .parse(text)
        .map_err(|e| anyhow::anyhow!("Failed to parse board: {e}"))?;
    let items = root.as_list().context("board is not a list")?;
    let order = Order::new(items, &[]);
    let tracks = items
        .iter()
        .filter(|item| matches!(tag(item), Some("segment" | "via" | "arc")));
    let mut tracks: Vec<(Slot, Span)> = tracks
        .filter_map(|item| Some((order.slot(item)?, item.span())))
        .collect();
    let places: Vec<Span> = tracks.iter().map(|(_, span)| *span).collect();
    tracks.sort_by(|a, b| a.0.cmp(&b.0));
    let moved = places
        .into_iter()
        .zip(tracks)
        .filter(|(place, (_, from))| place != from);
    let edits = moved.map(|(place, (_, from))| Edit {
        span: place,
        text: text[from.start..from.end].to_string(),
    });
    Ok(apply(text, edits.collect()))
}

/// The board `text` as KiCad 10 saves it after loading it.
pub fn saved_by_kicad(text: &str) -> Result<String> {
    let dir = tempfile::tempdir()?;
    let copy = dir.path().join("board.kicad_pcb");
    std::fs::write(&copy, text)?;
    KiCadCliBuilder::new()
        .command("pcb")
        .subcommand("upgrade")
        .arg("--force")
        .arg(copy.to_string_lossy())
        .suppress_error_output(true)
        .run()?;
    let saved = std::fs::read_to_string(copy)?;
    if format_version(&saved) != Some(FORMAT_VERSION) {
        bail!("`kicad-cli` did not save KiCad format {FORMAT_VERSION}; install KiCad 10");
    }
    Ok(saved)
}

pub fn extract<'a>(root: &'a Node<'a>) -> Result<Board<'a>> {
    let items = root.as_list().context("board is not a list")?;
    if tag(root) != Some("kicad_pcb") {
        bail!("not a KiCad board: expected (kicad_pcb ...)");
    }
    let version = child(items, "version").and_then(|node| node.as_list()?.get(1)?.as_int());
    if version != Some(FORMAT_VERSION) {
        bail!("board is not in KiCad format {FORMAT_VERSION} (KiCad 10)");
    }

    let mut board = Board {
        root,
        items,
        footprints: Vec::new(),
        groups: Vec::new(),
    };
    for node in items {
        let Some(list) = node.as_list() else { continue };
        match tag(node) {
            Some("footprint") => board.footprints.push(footprint(node, list)),
            Some("group") => board.groups.push(Group {
                name: list.get(1).and_then(Node::as_str).unwrap_or(""),
                uuid: child_text(list, "uuid").unwrap_or(""),
                node,
                members: child(list, "members"),
            }),
            _ => {}
        }
    }
    Ok(board)
}

fn footprint<'a>(node: &'a Node<'a>, items: &'a [Node<'a>]) -> Footprint<'a> {
    let at = child_numbers(items, "at");
    let mut footprint = Footprint {
        node,
        items,
        fpid: items.get(1).and_then(Node::as_atom).unwrap_or(""),
        uuid: child_text(items, "uuid").unwrap_or(""),
        kiid_path: child_text(items, "path").unwrap_or(""),
        pose: Pose {
            x: nm(at.first().copied().unwrap_or(0.0)),
            y: nm(at.get(1).copied().unwrap_or(0.0)),
            rotation: at.get(2).copied().unwrap_or(0.0),
            back: child_text(items, "layer") == Some("B.Cu"),
        },
        locked: child_text(items, "locked") == Some("yes"),
        properties: Vec::new(),
        attr: child(items, "attr"),
        pads: Vec::new(),
    };
    for item in items {
        let Some(list) = item.as_list() else { continue };
        match tag(item) {
            Some("property") => {
                if let (Some(name), Some(value)) =
                    (list.get(1).and_then(Node::as_atom), list.get(2))
                {
                    footprint.properties.push(Property {
                        name,
                        value,
                        node: item,
                    });
                }
            }
            Some("pad") => footprint.pads.push(Pad {
                number: list.get(1).and_then(Node::as_atom).unwrap_or(""),
                items: list,
            }),
            _ => {}
        }
    }
    footprint
}

impl<'a> Footprint<'a> {
    pub fn property(&self, name: &str) -> Option<&Property<'a>> {
        self.properties
            .iter()
            .find(|property| property.name == name)
    }

    pub fn text(&self, name: &str) -> Option<&'a str> {
        self.property(name)?.value.as_atom()
    }
}

impl<'a> Pad<'a> {
    pub fn net_name(&self) -> Option<&'a str> {
        child_text(self.items, "net").filter(|net| !net.is_empty())
    }

    pub fn pintype_name(&self) -> Option<&'a str> {
        child_text(self.items, "pintype").filter(|t| !t.is_empty())
    }
}

impl<'a> Group<'a> {
    pub fn member_uuids(&self) -> Vec<&'a str> {
        self.members
            .and_then(|node| node.as_list())
            .map(|list| list[1..].iter().filter_map(Node::as_atom).collect())
            .unwrap_or_default()
    }

    /// Groups the designer made in KiCad's board-level tools are not sync's.
    pub fn is_module_group(&self) -> bool {
        !self.name.is_empty() && !self.name.starts_with("group-board")
    }
}

/// Where KiCad saves a top-level item: the variants are the sections of the
/// file in order, and their fields order the items within a section.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Slot {
    Footprint {
        layers: Vec<u32>,
        uuid: String,
    },
    /// `shape` is a shape's ends, type and other points, then its stroke
    /// width. A text has its font, then how it is drawn and where as
    /// `shape`, then what it says.
    Drawing {
        kind: u8,
        layer: u32,
        font: String,
        shape: Vec<i64>,
        text: String,
        uuid: String,
    },
    /// `net` counts the nets in the order the file first names them.
    Track {
        net: usize,
        layer: u32,
        kind: u8,
        uuid: String,
    },
    Zone {
        layers: Vec<u32>,
        uuid: String,
    },
    Group {
        layers: Vec<u32>,
        uuid: String,
    },
}

/// What the place of an item in a saved board depends on besides the item.
pub struct Order<'a> {
    nets: BTreeMap<&'a str, usize>,
    by_uuid: BTreeMap<&'a str, &'a Node<'a>>,
    /// The board's copper layers from front to back.
    copper: Vec<u32>,
    /// The mask layers the board's vias are open on.
    open_masks: Vec<u32>,
}

impl<'a> Order<'a> {
    /// The order among the top-level `items` of a board and the `new` ones it gets.
    pub fn new(items: &'a [Node<'a>], new: &'a [Node<'a>]) -> Self {
        let mut names: Vec<&str> = Vec::new();
        let mut by_uuid = BTreeMap::new();
        for item in items.iter().chain(new) {
            let Some(list) = item.as_list() else { continue };
            by_uuid.extend(child_text(list, "uuid").map(|uuid| (uuid, item)));
            let pads = list.iter().filter(|part| tag(part) == Some("pad"));
            let nets = pads.filter_map(|pad| child_text(pad.as_list()?, "net"));
            names.extend(nets.chain(child_text(list, "net")));
        }
        let mut nets = BTreeMap::from([("", 0)]);
        for name in names {
            let rank = nets.len();
            nets.entry(name).or_insert(rank);
        }

        let setup = child_list(items, "setup").unwrap_or_default();
        let tenting = child_list(setup, "tenting");
        let tented = |side: &str| tenting.is_none_or(|t| child_text(t, side) == Some("yes"));
        let layers = child_list(items, "layers").unwrap_or_default();
        let names = layers
            .iter()
            .filter_map(|layer| layer.as_list()?.get(1)?.as_atom());
        let copper = names
            .filter(|name| name.ends_with(".Cu"))
            .map(layer_id)
            .collect();
        let open_masks = [("front", "F.Mask"), ("back", "B.Mask")]
            .into_iter()
            .filter(|(side, _)| !tented(side))
            .map(|(_, mask)| layer_id(mask))
            .collect();
        Self {
            nets,
            by_uuid,
            copper,
            open_masks,
        }
    }

    /// The layers KiCad counts an item on, in the order of their numbers.
    /// `outer` are the groups the item was reached through: a group that is
    /// inside itself, which KiCad does not write, is on no layer through itself.
    fn layers(&self, node: &Node<'_>, outer: &[&str]) -> Vec<u32> {
        let list = node.as_list().unwrap_or_default();
        let named = |name: &str| -> Vec<u32> {
            let layers = child_list(list, name);
            let layers = layers.map(|layers| layers[1..].iter().filter_map(Node::as_atom));
            layers.into_iter().flatten().map(layer_id).collect()
        };
        let mut layers = match tag(node) {
            // A through via is on every copper layer, another via on the
            // ones from its first layer to its last. Either is on the mask
            // of an outer layer it reaches, unless the board tents its vias.
            Some("via") => {
                let position = |layer| self.copper.iter().position(|other| *other == layer);
                let ends = named("layers");
                let through = list.get(1).is_none_or(|kind| kind.as_atom().is_none());
                let span = match (
                    ends.first().copied().and_then(position),
                    ends.last().copied().and_then(position),
                ) {
                    (Some(first), Some(last)) if !through => first.min(last)..=first.max(last),
                    _ => 0..=self.copper.len().saturating_sub(1),
                };
                let copper = self.copper.get(span).unwrap_or_default();
                let masks = self
                    .open_masks
                    .iter()
                    .filter(|mask| copper.contains(&(**mask - 1)));
                copper.iter().chain(masks).copied().collect()
            }
            Some("group") => {
                let members = child_list(list, "members");
                let members = members.map(|members| members[1..].iter().filter_map(Node::as_atom));
                let uuid = child_text(list, "uuid").unwrap_or("");
                if outer.contains(&uuid) {
                    return Vec::new();
                }
                let outer = [outer, &[uuid]].concat();
                let nodes = members
                    .into_iter()
                    .flatten()
                    .filter_map(|uuid| self.by_uuid.get(uuid));
                nodes
                    .flat_map(|member| self.layers(member, &outer))
                    .collect()
            }
            _ => [named("layer"), named("layers")].concat(),
        };
        layers.sort();
        layers.dedup();
        layers
    }

    /// The slot of a top-level item. `None` for what sync neither adds nor
    /// sorts around, such as the board's settings.
    pub fn slot(&self, node: &Node<'_>) -> Option<Slot> {
        let list = node.as_list()?;
        let kind = tag(node)?;
        let uuid = child_text(list, "uuid").unwrap_or("").to_string();
        let layers = self.layers(node, &[]);
        let layer = layers.first().copied().unwrap_or(u32::MAX);
        let track = |kind: u8| {
            let net = child_text(list, "net").unwrap_or("");
            // A via sorts by the layer it starts on, the first it names.
            let first =
                child(list, "layers").and_then(|layers| layers.as_list()?.get(1)?.as_atom());
            Some(Slot::Track {
                net: self.nets.get(net).copied().unwrap_or(usize::MAX),
                layer: first.map_or(layer, layer_id),
                kind,
                uuid: uuid.clone(),
            })
        };
        match kind {
            "footprint" => Some(Slot::Footprint { layers, uuid }),
            "segment" => track(0),
            "via" => track(1),
            "arc" => track(2),
            "zone" => Some(Slot::Zone { layers, uuid }),
            "group" => Some(Slot::Group { layers, uuid }),
            _ => {
                let rank = drawing_rank(kind)?;
                let (font, shape, text) = match kind {
                    "gr_text" => text_order(list),
                    _ if rank == 0 => {
                        (String::new(), shape_order(&kind[3..], list)?, String::new())
                    }
                    _ => Default::default(),
                };
                Some(Slot::Drawing {
                    kind: rank,
                    layer,
                    font,
                    shape,
                    text,
                    uuid,
                })
            }
        }
    }
}

/// The drawings a board can receive from a fragment, in KiCad's item order.
pub(super) fn drawing_rank(kind: &str) -> Option<u8> {
    Some(match kind {
        "gr_line" | "gr_rect" | "gr_circle" | "gr_arc" | "gr_poly" | "gr_curve" => 0,
        "image" => 1,
        "gr_text" => 2,
        "gr_text_box" => 3,
        "table" => 4,
        "dimension" => 5,
        "barcode" => 6,
        _ => return None,
    })
}

/// How KiCad compares a board's texts on one layer: by font, size, stroke
/// width, angle, line spacing, alignment and style, then by position, then by
/// what they say.
fn text_order(list: &[Node<'_>]) -> (String, Vec<i64>, String) {
    let effects = child_list(list, "effects");
    let effects = effects.unwrap_or_default();
    let font = child_list(effects, "font");
    let font = font.unwrap_or_default();
    let justify = child_list(effects, "justify");
    let justify: Vec<&str> = justify
        .unwrap_or_default()
        .iter()
        .filter_map(Node::as_atom)
        .collect();
    let side = |before: &str, after: &str| {
        i64::from(justify.contains(&after)) - i64::from(justify.contains(&before))
    };
    let yes = |name: &str| i64::from(child_text(font, name) == Some("yes"));
    let one = |list: &[Node<'_>], name: &str, default: f64| {
        nm(child_numbers(list, name)
            .first()
            .copied()
            .unwrap_or(default))
    };
    let size = child_numbers(font, "size");
    let at = child_numbers(list, "at");
    let nth = |numbers: &[f64], index: usize| nm(numbers.get(index).copied().unwrap_or(0.0));
    let shape = vec![
        // A font's size is written as its height, then its width.
        nth(&size, 1),
        nth(&size, 0),
        one(font, "thickness", 0.0),
        nth(&at, 2),
        one(font, "line_spacing", 1.0),
        side("left", "right"),
        side("top", "bottom"),
        yes("italic"),
        yes("bold"),
        i64::from(justify.contains(&"mirror")),
        nth(&at, 0),
        nth(&at, 1),
    ];
    let face = child_text(font, "face").unwrap_or("").to_string();
    let text = list.get(1).and_then(Node::as_atom).unwrap_or("");
    (face, shape, text.to_string())
}

/// How near two lengths are, in nanometres, for KiCad to take them for the
/// same when it compares shapes.
const NEAR: i64 = 2;

/// What KiCad compares exactly is counted in steps too far apart to be near.
const EXACT: i64 = NEAR + 1;

/// How KiCad compares a board's shapes on one layer: by their two ends, then
/// their type, then their other points, then their stroke and whether they
/// are filled.
fn shape_order(shape: &str, list: &[Node<'_>]) -> Option<Vec<i64>> {
    let point = |name: &str| -> Vec<i64> {
        let xy = child_numbers(list, name);
        if xy.is_empty() {
            vec![0, 0]
        } else {
            xy.into_iter().take(2).map(nm).collect()
        }
    };
    let numbers = |point: &Node<'_>| -> Vec<i64> {
        let point = point.as_list().unwrap_or_default();
        point.iter().filter_map(number).map(nm).collect()
    };
    let (ends, kind, rest) = match shape {
        "line" => ([point("start"), point("end")].concat(), 0, Vec::new()),
        "rect" => ([point("start"), point("end")].concat(), 1, Vec::new()),
        "arc" => ([point("start"), point("end")].concat(), 2, point("mid")),
        "circle" => ([point("center"), point("end")].concat(), 3, Vec::new()),
        "poly" => {
            // An outline is corners and arcs, and KiCad compares the points
            // it draws them with, so a corner is not a point of an arc.
            let pts = child_list(list, "pts");
            let parts = pts.unwrap_or_default()[1..].iter();
            let parts = parts.filter_map(|part| match tag(part)? {
                "xy" => Some([vec![0], numbers(part)].concat()),
                "arc" => {
                    let ends = ["start", "mid", "end"].map(|end| child(part.as_list()?, end));
                    let ends = ends.into_iter().flatten().flat_map(numbers);
                    Some([vec![EXACT], ends.collect()].concat())
                }
                _ => None,
            });
            let parts: Vec<Vec<i64>> = parts.collect();
            let count = parts.len() as i64 * EXACT;
            (vec![0; 4], 4, [vec![count], parts.concat()].concat())
        }
        "curve" => {
            // A curve's points are its start, its two controls and its end.
            let pts = child_list(list, "pts");
            let pts = pts.unwrap_or_default().iter();
            let pts: Vec<i64> = pts
                .filter(|xy| tag(xy) == Some("xy"))
                .flat_map(numbers)
                .collect();
            let ends = [pts.get(..2)?, pts.get(6..8)?].concat();
            (ends, 5, pts[2..6].to_vec())
        }
        _ => return None,
    };
    let stroke = child_list(list, "stroke").unwrap_or_default();
    let width = child_numbers(stroke, "width").first().copied();
    let style = match child_text(stroke, "type") {
        Some("solid") => 1,
        Some("dash") => 2,
        Some("dot") => 3,
        Some("dash_dot") => 4,
        Some("dash_dot_dot") => 5,
        _ => 0,
    };
    let fill = match child_text(list, "fill") {
        Some("yes" | "solid") => 2,
        Some("hatch") => 5,
        Some("reverse_hatch") => 6,
        Some("cross_hatch") => 7,
        _ => 1,
    };
    // KiCad draws a shape that has neither a stroke nor a fill 0.1 mm wide.
    let width = width.map(nm).filter(|width| *width > 0 || fill != 1);
    let stroke = vec![width.unwrap_or(100_000), style * EXACT, fill * EXACT];
    Some([ends, vec![kind * EXACT], rest, stroke].concat())
}

/// The top-level shapes and texts among `items` that KiCad drops when it
/// saves the board, because it has another just like them. It keeps the
/// first of them, and reads neither their uuid nor their net.
///
/// Two shapes are alike when they are on the same layer and their ends,
/// type, other points, stroke and fill are the same, where lengths within
/// 2 nm of each other are the same. Two texts are alike when all of what
/// [`text_order`] compares is the same.
pub fn duplicates<'a, 'n>(items: &'a [Node<'n>]) -> Vec<&'a Node<'n>> {
    // Whether a drawing is a text, its layer, and what `Slot::Drawing` has
    // of it: its font, how it is drawn and what it says.
    type Drawing = (bool, u32, String, Vec<i64>, String);
    // KiCad saves the drawings from a set in this order, so one that orders
    // with neither side of another is not saved. Being near is not being
    // equal, so which shapes go depends on how the set is searched; this
    // searches it as a sorted list.
    let order = |a: &Drawing, b: &Drawing| {
        let ((is_text, layer, font, drawn, says), (b_is_text, b_layer, b_font, b_drawn, b_says)) =
            (a, b);
        let near = if *is_text { 0 } else { NEAR };
        let far = drawn
            .iter()
            .zip(b_drawn)
            .find(|(a, b)| (**a - **b).abs() > near);
        let drawn = far.map_or(drawn.len().cmp(&b_drawn.len()), |(a, b)| a.cmp(b));
        let before = (is_text, layer, font).cmp(&(b_is_text, b_layer, b_font));
        before.then(drawn).then(says.cmp(b_says))
    };
    let mut kept: Vec<Drawing> = Vec::new();
    let mut duplicates = Vec::new();
    for item in items {
        let Some(list) = item.as_list() else { continue };
        let (font, shape, text) = match tag(item).and_then(|kind| kind.strip_prefix("gr_")) {
            Some("text") => text_order(list),
            Some(kind) => match shape_order(kind, list) {
                Some(shape) => (String::new(), shape, String::new()),
                None => continue,
            },
            None => continue,
        };
        let layers = ["layer", "layers"].map(|name| child(list, name));
        let layers = layers.into_iter().flatten().filter_map(Node::as_list);
        let layers = layers.flat_map(|layers| layers[1..].iter().filter_map(Node::as_atom));
        let layer = layers.map(layer_id).min().unwrap_or(u32::MAX);
        let drawing = (tag(item) == Some("gr_text"), layer, font, shape, text);
        match kept.binary_search_by(|other| order(other, &drawing)) {
            Ok(_) => duplicates.push(item),
            Err(at) => kept.insert(at, drawing),
        }
    }
    duplicates
}

/// Which board footprint belongs to which component.
#[derive(Debug, Default)]
pub struct Alignment {
    /// Component path to the index of its footprint in [`Board::footprints`].
    pub managed: BTreeMap<String, usize>,
    /// Footprints that name a component path but whose KIID path is not that
    /// path's, so they are not a footprint sync made.
    pub unexpected: Vec<(usize, String)>,
    /// More footprints with the path of one already in `managed`: copies
    /// a designer made, which stay while the component does.
    pub duplicates: Vec<(usize, String)>,
}

/// Match board footprints to component paths: by their `Path` field, or on
/// boards from before that field, by the trailing UUID of their KIID path.
pub fn align(view: &View, board: &Board<'_>) -> Alignment {
    let by_kiid: BTreeMap<String, &str> = view
        .footprints
        .keys()
        .map(|path| (uuid_for_path(path), path.as_str()))
        .collect();
    let mut alignment = Alignment::default();
    for (index, footprint) in board.footprints.iter().enumerate() {
        let (path, named) = match footprint.text("Path").filter(|path| !path.is_empty()) {
            Some(path) => (path, true),
            None => {
                let uuid = footprint.kiid_path.rsplit('/').next().unwrap_or("");
                match by_kiid.get(uuid) {
                    Some(path) => (*path, false),
                    None => continue,
                }
            }
        };
        if footprint.kiid_path != footprint_kiid_path(path) {
            if named {
                alignment.unexpected.push((index, path.to_string()));
            }
        } else if alignment.managed.contains_key(path) {
            alignment.duplicates.push((index, path.to_string()));
        } else {
            alignment.managed.insert(path.to_string(), index);
        }
    }
    alignment
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether the top-level items of `board` are in the order KiCad saves them.
    fn in_save_order(board: &str) -> bool {
        let arena = Arena::new();
        let items = arena.parse(board).unwrap().as_list().unwrap();
        let order = Order::new(items, &[]);
        let slots: Vec<Slot> = items.iter().filter_map(|item| order.slot(item)).collect();
        slots.len() > 1 && slots.is_sorted()
    }

    /// These are in the order KiCad 10 saved them in a four-layer board.
    #[test]
    fn a_via_is_saved_with_the_tracks_of_the_layer_it_starts_on() {
        let board = r#"(kicad_pcb (version 20260206)
            (layers (0 "F.Cu" signal) (4 "In1.Cu" signal) (6 "In2.Cu" signal) (2 "B.Cu" signal))
            (segment (start 0 0) (end 1 0) (width 0.2) (layer "F.Cu") (net "VCC") (uuid "da4d"))
            (via (at 1 0) (size 1) (drill 0.5) (layers "F.Cu" "B.Cu") (net "VCC") (uuid "d62e"))
            (segment (start 1 0) (end 2 0) (width 0.2) (layer "B.Cu") (net "VCC") (uuid "05a5"))
            (via blind (at 2 0) (size 1) (drill 0.5) (layers "In1.Cu" "B.Cu") (net "VCC") (uuid "7a4e"))
            (via blind (at 3 0) (size 1) (drill 0.5) (layers "In1.Cu" "In2.Cu") (net "VCC") (uuid "a642"))
            (via blind (at 3 0) (size 1) (drill 0.5) (layers "In2.Cu" "B.Cu") (net "VCC") (uuid "776b")))"#;
        assert!(in_save_order(board));
    }

    /// KiCad compares how two texts are drawn before where they are.
    #[test]
    fn texts_are_saved_by_how_they_are_drawn_before_where() {
        let text = |x: u32, height: &str, uuid: &str| {
            format!(
                r#"(gr_text "T" (at {x} 0 0) (layer "F.SilkS") (uuid "{uuid}")
                    (effects (font (size {height} 1) (thickness 0.15))))"#
            )
        };
        let small_on_the_right = text(9, "1", "b");
        let large_on_the_left = text(1, "2", "a");
        let board = |first: &str, second: &str| format!("(kicad_pcb {first} {second})");
        assert!(in_save_order(&board(
            &small_on_the_right,
            &large_on_the_left
        )));
        assert!(!in_save_order(&board(
            &large_on_the_left,
            &small_on_the_right
        )));
    }

    /// KiCad's first save of an older board has its tracks by the net numbers
    /// the old file gave them. Later saves have them by the order in which
    /// the footprints' pads name the nets.
    #[test]
    fn tracks_follow_the_order_the_pads_name_their_nets_in() {
        let pads = r#"(footprint "lib:X" (layer "F.Cu") (uuid "f") (at 0 0)
            (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu") (net "B") (uuid "p1"))
            (pad "2" smd rect (at 2 0) (size 1 1) (layers "F.Cu") (net "A") (uuid "p2")))"#;
        let track = |net: &str| {
            format!(
                r#"(segment (start 0 0) (end 1 0) (width 0.2) (layer "F.Cu") (net "{net}") (uuid "{net}"))"#
            )
        };
        let (a, b) = (track("A"), track("B"));
        let first_save = format!("(kicad_pcb (version 20260206) {pads} {a} {b})");
        let later_saves = format!("(kicad_pcb (version 20260206) {pads} {b} {a})");
        assert_eq!(tracks_in_save_order(&first_save).unwrap(), later_saves);
        assert_eq!(tracks_in_save_order(&later_saves).unwrap(), later_saves);
    }
}
