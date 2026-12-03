//! What a fabrication drawing states, read from the design.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, Result};
use ipc2581::types::{LayerFunction, WhereMeasured};
use ipc2581::{Ipc2581, Symbol};
use pcb_ir::dialects::ipc::analysis::ProfileOccurrence;
use pcb_ir::dialects::ipc::lower::nc_linear_slot;
use pcb_ir::dialects::ipc::relief::VScoreLine;
use pcb_ir::dialects::ipc::{
    ArtworkScope, Feature, FeatureKind, FeatureSpan, FiducialKind, PlatingKind,
    ProfileOccurrenceRole, ProfileSet, SimpleShape, profile_occurrences_for,
};
use pcb_ir::dialects::ipc::{Design, Document, LayerId, LayoutStepKind};
use pcb_ir::dialects::{LayerRole, Side};
use pcb_ir::geom::{BBox, ContourBuf, Point, Resolution};

use crate::accessors::castellations::EdgeHoles;
use crate::accessors::{
    BoardArrayGridInfo, ColorInfo, IpcAccessor, StackupDetails, StackupLayerInfo, StackupLayerType,
};
use crate::layers::{ir_side, is_copper, layer_role};

pub struct Source<'a> {
    ipc: &'a Ipc2581,
    pub imported: &'a Design,
    accessor: IpcAccessor<'a>,
    pub resolution: Resolution,
    pub stackup: Option<StackupDetails>,
}

impl<'a> Source<'a> {
    pub fn new(ipc: &'a Ipc2581, imported: &'a Design, resolution: Resolution) -> Self {
        let accessor = IpcAccessor::new(ipc);
        Self {
            ipc,
            imported,
            stackup: accessor.stackup_details(),
            accessor,
            resolution,
        }
    }

    /// The same file, drawn through another layout of it.
    pub fn with_design<'b>(&self, imported: &'b Design) -> Source<'b>
    where
        'a: 'b,
    {
        Source::new(self.ipc, imported, self.resolution)
    }

    pub fn thickness(&self) -> Option<f64> {
        self.stackup.as_ref()?.overall_thickness_mm
    }
}

// What the drawing requires where the design data states nothing.

/// IPC-6012 performance class.
const CLASS: u8 = 2;
/// Included angle of a V-score, in degrees.
pub const SCORE_ANGLE: f64 = 30.0;
/// The web a V-score leaves, as a share of thickness, and the thinnest, mm.
const SCORE_WEB: f64 = 1.0 / 3.0;
const THINNEST_WEB: f64 = 0.25;

pub fn score_web(thickness: f64) -> Option<f64> {
    let web = thickness * SCORE_WEB;
    (web >= THINNEST_WEB).then_some(web)
}

/// Sizes compare by the micrometre: two that differ by less are one size.
pub fn micrometres(length: f64) -> i64 {
    (length * 1000.0).round() as i64
}

pub fn mm(value: f64) -> String {
    // To the micrometre first, so equal lengths letter alike; never "-0.00".
    let micrometres = (value * 1000.0).round();
    format!("{:.2}", (micrometres / 10.0).round() / 100.0 + 0.0)
}

/// To the micrometre, lettered to two places where that says it all.
pub fn mm_fine(value: f64) -> String {
    let text = format!("{:.3}", (value * 1000.0).round() / 1000.0 + 0.0);
    text.strip_suffix('0').map_or(text.clone(), str::to_string)
}

pub fn size_mm(bounds: BBox) -> String {
    format!("{} × {} mm", mm(bounds.width()), mm(bounds.height()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HoleKind {
    Via,
    Plated,
    NonPlated,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Hit {
    Hole(Point),
    /// A slot's centre line.
    Slot {
        start: Point,
        end: Point,
    },
    Routed(Vec<ContourBuf>),
}

impl Hit {
    pub fn center(&self) -> Point {
        match self {
            Self::Hole(at) => *at,
            Self::Slot { start, end } => (*start + *end) * 0.5,
            Self::Routed(contours) => {
                let bounds = contours.iter().map(|contour| contour.bbox);
                bounds.fold(BBox::empty(), BBox::union).center()
            }
        }
    }
}

/// One row of a drill table: every hole of one size, kind and span.
#[derive(Debug, Clone)]
pub struct DrillTool {
    /// Finished diameter; a slot's width.
    pub diameter: f64,
    /// A slot's overall length.
    pub slot_length: Option<f64>,
    pub kind: HoleKind,
    /// First and last copper layer the hole connects, counted from one.
    pub layers: (usize, usize),
    pub layer_count: usize,
    /// Plated half-holes: a board's edge cuts through every one.
    pub castellated: bool,
    pub hits: Vec<Hit>,
}

impl DrillTool {
    fn is_through(&self) -> bool {
        self.layers == (1, self.layer_count.max(1))
    }

    fn is_blind(&self) -> bool {
        let outer = self.layers.0 == 1 || self.layers.1 == self.layer_count;
        self.kind == HoleKind::Via && !self.is_through() && outer
    }

    fn is_buried(&self) -> bool {
        self.kind == HoleKind::Via && !self.is_through() && !self.is_blind()
    }

    pub fn usage(&self) -> &'static str {
        match self.kind {
            HoleKind::NonPlated => "NPTH",
            HoleKind::Plated => "PTH",
            HoleKind::Via if self.is_blind() => "BLIND VIA",
            HoleKind::Via if self.is_buried() => "BURIED VIA",
            HoleKind::Via => "VIA",
        }
    }

    pub fn span(&self) -> Option<String> {
        (!self.is_through()).then(|| format!("L{}-L{}", self.layers.0, self.layers.1))
    }

    pub fn shape(&self) -> Option<String> {
        let length = self.slot_length?;
        let routed = self.hits.iter().any(|hit| matches!(hit, Hit::Routed(_)));
        Some(if routed {
            "ROUTED PER DATA".to_string()
        } else {
            format!("SLOT {} × {}", mm_fine(self.diameter), mm_fine(length))
        })
    }
}

pub fn hole_count(tools: &[DrillTool]) -> usize {
    tools.iter().map(|tool| tool.hits.len()).sum()
}

/// Counted from one. An end the span leaves unnamed is its side's outer layer.
pub fn span_layers(imported: &Design, copper: &[Symbol], span: FeatureSpan) -> (usize, usize) {
    let number = |layer: Symbol| {
        let name = imported.resolve(layer);
        let mut copper = copper.iter();
        let place = copper.position(|copper| imported.resolve(*copper) == name);
        place.map(|index| index + 1)
    };
    let last = copper.len().max(1);
    let (from, to) = match span {
        FeatureSpan::ThroughBoard | FeatureSpan::Unknown => (None, None),
        FeatureSpan::Layer(layer) => (number(layer), number(layer)),
        FeatureSpan::FromTo { from, to } => (from.and_then(number), to.and_then(number)),
    };
    let (from, to) = (from.unwrap_or(1), to.unwrap_or(last));
    (from.min(to), from.max(to))
}

/// The drill table of what `scope` materializes, smallest tool first.
pub fn drill_tools(imported: &Design, scope: ArtworkScope) -> Result<Vec<DrillTool>> {
    let edges = EdgeHoles::of(imported, scope)?;
    let copper = imported.copper_stack();
    let layer_count = copper.len().max(1);
    let mut tools = BTreeMap::new();
    for (index, layer) in imported.layer_definitions.iter().enumerate() {
        if !matches!(
            layer.layer_function,
            LayerFunction::Drill | LayerFunction::Rout
        ) {
            continue;
        }
        let name = imported.resolve(layer.name);
        let doc = imported
            .materialize_layer(LayerId(index as u32), scope)
            .with_context(|| format!("failed to extract IPC-2581 drill layer '{name}'"))?;
        let features = doc.layers.iter();
        for feature in features.flat_map(|layer| layer.features.slice(&doc.features)) {
            let Some((diameter, slot_length, hit)) = opening(&doc, feature) else {
                continue;
            };
            let kind = match feature.intent.plating {
                PlatingKind::Via | PlatingKind::ViaCapped => HoleKind::Via,
                PlatingKind::Plated => HoleKind::Plated,
                PlatingKind::NonPlated | PlatingKind::None | PlatingKind::Unknown => {
                    HoleKind::NonPlated
                }
            };
            let layers = span_layers(imported, &copper, feature.intent.span);
            let castellated = match hit {
                Hit::Hole(at) => kind == HoleKind::Plated && edges.cuts(at, diameter),
                _ => false,
            };
            let key = (
                micrometres(diameter),
                slot_length.map(micrometres),
                kind,
                layers,
                matches!(hit, Hit::Routed(_)),
                castellated,
            );
            tools
                .entry(key)
                .or_insert_with(|| DrillTool {
                    diameter,
                    slot_length,
                    kind,
                    layers,
                    layer_count,
                    castellated,
                    hits: Vec::new(),
                })
                .hits
                .push(hit);
        }
    }
    Ok(tools.into_values().collect())
}

/// A feature's width, its length where it is not round, and where it is cut.
fn opening(doc: &Document, feature: &Feature) -> Option<(f64, Option<f64>, Hit)> {
    match (feature.kind, feature.shape) {
        (FeatureKind::Hole, Some(SimpleShape::Circle { diameter })) if diameter > 0.0 => {
            Some((diameter, None, Hit::Hole(feature.center)))
        }
        (FeatureKind::Slot, Some(SimpleShape::Oval { .. })) => {
            let (diameter, start, end) = nc_linear_slot(feature)?;
            let length = start.distance_to(end);
            // An oval as wide as it is long, as lettered, is one plunge.
            Some(if length >= 0.0005 {
                (diameter, Some(length + diameter), Hit::Slot { start, end })
            } else {
                (diameter, None, Hit::Hole(start))
            })
        }
        (FeatureKind::Hole | FeatureKind::Slot, _) => {
            let contours = doc.placed_feature_contours(feature);
            let bounds = contours.iter().map(|contour| contour.bbox);
            let bounds = bounds.fold(BBox::empty(), BBox::union);
            (!bounds.is_empty()).then(|| {
                let (short, long) = (
                    bounds.width().min(bounds.height()),
                    bounds.width().max(bounds.height()),
                );
                (short, Some(long), Hit::Routed(contours))
            })
        }
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct FabLayer {
    pub id: LayerId,
    pub name: String,
    pub role: LayerRole,
    pub side: Side,
    /// "L2" for the second copper layer.
    pub number: Option<usize>,
}

impl FabLayer {
    pub fn description(&self) -> String {
        let side = match self.side {
            Side::Top => "TOP ",
            Side::Bottom => "BOTTOM ",
            Side::Inner => "INNER ",
            Side::None => "",
        };
        let what = match self.role {
            LayerRole::Copper => "COPPER",
            LayerRole::Soldermask => "SOLDER MASK",
            LayerRole::Legend => "LEGEND",
            _ => unreachable!("fab_layers lists no other layer"),
        };
        format!("{side}{what}")
    }
}

/// The copper, mask and legend layers as they are built up, top to bottom.
pub fn fab_layers(imported: &Design) -> Vec<FabLayer> {
    let copper = imported.copper_stack();
    let mut layers = imported
        .layer_definitions
        .iter()
        .enumerate()
        .filter_map(|(index, layer)| {
            let role = layer_role(layer.layer_function);
            let side = ir_side(layer.side);
            let number = copper
                .iter()
                .position(|copper| *copper == layer.name)
                .map(|index| index + 1);
            let rank = match (role, side) {
                (LayerRole::Legend, Side::Top) => (0, 0),
                (LayerRole::Soldermask, Side::Top) => (1, 0),
                (LayerRole::Copper, _) => (2, number?),
                (LayerRole::Soldermask, Side::Bottom) => (3, 0),
                (LayerRole::Legend, Side::Bottom) => (4, 0),
                _ => return None,
            };
            let layer = FabLayer {
                id: LayerId(index as u32),
                name: imported.resolve(layer.name).to_string(),
                role,
                side,
                number,
            };
            Some((rank, layer))
        })
        .collect::<Vec<_>>();
    layers.sort_by_key(|(rank, _)| *rank);
    layers.into_iter().map(|(_, layer)| layer).collect()
}

pub fn stack_rows(stackup: &StackupDetails) -> Vec<&StackupLayerInfo> {
    stackup
        .layers
        .iter()
        .filter(|layer| layer.layer_type != StackupLayerType::Other)
        .collect()
}

/// Finished thickness of one ounce per square foot of copper.
const COPPER_MM_PER_OZ: f64 = 0.0348;

/// The foil weight where the thickness is within a tenth of one, else in µm.
pub fn copper_weight(thickness_mm: f64) -> String {
    let oz = thickness_mm / COPPER_MM_PER_OZ;
    // Inner foil is commonly written as its 15 µm finished thickness.
    if (thickness_mm - 0.0152).abs() < 0.0005 {
        return "1/2 oz".to_string();
    }
    let stock = [
        (1.0 / 3.0, "1/3"),
        (0.5, "1/2"),
        (1.0, "1"),
        (1.5, "1.5"),
        (2.0, "2"),
        (3.0, "3"),
        (4.0, "4"),
    ];
    let stocked = stock
        .iter()
        .find(|(weight, _)| (oz - weight).abs() <= 0.1 * weight);
    match stocked {
        Some((_, name)) => format!("{name} oz"),
        None => format!("{:.0} µm", thickness_mm * 1000.0),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ink {
    /// `0xRRGGBB`, where the design says enough to show one.
    pub color: Option<u32>,
    pub name: String,
}

const INKS: [(&str, u32); 10] = [
    ("green", 0x1a6b3a),
    ("black", 0x1c1c1c),
    ("white", 0xf4f4f0),
    ("blue", 0x1c3f94),
    ("red", 0xa3231f),
    ("yellow", 0xd9b310),
    ("purple", 0x4b2a7b),
    ("matte black", 0x242424),
    ("matte green", 0x2a5d3c),
    ("orange", 0xd2691e),
];

const UNSTATED: &str = "NOT SPECIFIED";

impl Ink {
    fn stock(role: LayerRole) -> Self {
        let name = match role {
            LayerRole::Soldermask => "green",
            LayerRole::Legend => "white",
            _ => unreachable!("only a mask and a legend are inked"),
        };
        let stocked = INKS.iter().find(|(stocked, _)| *stocked == name);
        Self {
            color: stocked.map(|(_, color)| *color),
            name: name.to_uppercase(),
        }
    }

    /// Exporters write an unchosen colour as words, a custom one as a hex code.
    pub fn of(color: Option<&ColorInfo>) -> Self {
        let rgb = |(red, green, blue): (u8, u8, u8)| u32::from_be_bytes([0, red, green, blue]);
        let unstated = ["not specified", "unknown", "undefined", ""];
        let name = color
            .and_then(|color| color.name.as_deref())
            .map(|name| name.trim().to_string())
            .filter(|name| !unstated.contains(&name.to_lowercase().as_str()));
        let Some(name) = name else {
            let color = color.and_then(|color| color.rgb).map(rgb);
            let name = if color.is_some() {
                "PER DATA"
            } else {
                UNSTATED
            };
            return Self {
                color,
                name: name.to_string(),
            };
        };
        if let Some(hex) = name.strip_prefix('#') {
            // Six digits and an optional alpha, or the short form doubled.
            let digits = hex.chars().filter(char::is_ascii_hexdigit).count();
            let hex = match (hex.len(), digits == hex.len()) {
                (6 | 8, true) => hex[..6].to_uppercase(),
                (3 | 4, true) => hex[..3].chars().flat_map(|digit| [digit, digit]).collect(),
                _ => return Self::of(None),
            };
            let color = u32::from_str_radix(&hex, 16).ok();
            let name = match color {
                Some(0x000000) => "BLACK".to_string(),
                Some(0xffffff) => "WHITE".to_string(),
                _ => format!("PER DATA #{hex}"),
            };
            return Self { color, name };
        }
        let stocked = INKS
            .iter()
            .find(|(stocked, _)| stocked.eq_ignore_ascii_case(&name))
            .map(|(_, color)| *color);
        Self {
            color: stocked.or_else(|| color.and_then(ColorInfo::rgb_color).map(rgb)),
            name: name.to_uppercase(),
        }
    }
}

/// A board has one mask ink and one legend ink: either side names it for both.
pub fn layer_ink(source: &Source<'_>, role: LayerRole, side: Side) -> Option<Ink> {
    let of_role = |layer: &ipc2581::types::Layer| layer_role(layer.layer_function) == role;
    let on = |layer: &ipc2581::types::Layer, side: Side| ir_side(layer.side) == side;
    let layers = &source.imported.layer_definitions;
    if !layers.iter().any(|layer| of_role(layer) && on(layer, side)) {
        return None;
    }
    let inks = source.accessor.stackup_inks();
    let stated = [Side::Top, Side::Bottom]
        .into_iter()
        .filter_map(|side| {
            let mut inks = inks.iter();
            inks.find(|(layer, _)| of_role(layer) && on(layer, side))
        })
        .map(|(_, ink)| Ink::of(Some(ink)))
        .find(|ink| ink.name != UNSTATED);
    Some(stated.unwrap_or_else(|| Ink::stock(role)))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Chip {
    Color(u32),
    Absent,
    Unstated,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpecRow {
    pub label: &'static str,
    pub chip: Option<Chip>,
    pub value: String,
}

pub fn row(label: &'static str, value: impl Into<String>) -> SpecRow {
    SpecRow {
        label,
        chip: None,
        value: value.into(),
    }
}

fn sides_row(label: &'static str, top: Option<Ink>, bottom: Option<Ink>) -> SpecRow {
    let sides = match (&top, &bottom) {
        (Some(_), Some(_)) => "BOTH SIDES",
        (Some(_), None) => "TOP ONLY",
        (None, Some(_)) => "BOTTOM ONLY",
        (None, None) => "",
    };
    let Some(ink) = top.or(bottom) else {
        return SpecRow {
            label,
            chip: Some(Chip::Absent),
            value: "NONE".to_string(),
        };
    };
    SpecRow {
        label,
        chip: Some(ink.color.map_or(Chip::Unstated, Chip::Color)),
        value: format!("{} · {sides}", ink.name),
    }
}

/// What is delivered and the board's size, which head a specification.
pub fn board_rows(board: BBox, array: Option<&ArrayData>) -> Vec<SpecRow> {
    let mut rows = Vec::new();
    if let Some(array) = array {
        let (boards, size) = (array.boards.len(), size_mm(array.bounds));
        rows.push(row("DELIVERY", format!("ARRAY OF {boards} · {size}")));
    }
    rows.push(row("BOARD SIZE", size_mm(board)));
    rows
}

/// `head`, then what the whole build shares: copper, finish, inks, holes.
pub fn specification(
    source: &Source<'_>,
    layers: &[(FabLayer, bool)],
    tools: &[DrillTool],
    head: Vec<SpecRow>,
) -> Vec<SpecRow> {
    let mut rows = head;

    let stackup = source.stackup.as_ref();
    let copper = stackup
        .map(stack_rows)
        .unwrap_or_default()
        .into_iter()
        .filter(|layer| layer.layer_type == StackupLayerType::Conductor)
        .collect::<Vec<_>>();
    // A conductor with no thickness and no artwork is not a layer of the board.
    let weighed = |layer: &FabLayer| {
        let mut copper = copper.iter();
        let row = copper.find(|row| row.name == layer.name);
        row.is_some_and(|row| row.thickness_mm.is_some_and(|thickness| thickness > 0.0))
    };
    let copper_layers = layers
        .iter()
        .filter(|(layer, has_artwork)| {
            layer.role == LayerRole::Copper && (*has_artwork || weighed(layer))
        })
        .count();
    rows.push(row("COPPER LAYERS", copper_layers.to_string()));

    let thickness = source.thickness();
    if let Some(thickness) = thickness {
        let declared = source
            .ipc
            .ecad()
            .and_then(|ecad| ecad.cad_data.stackups.first());
        let tolerance = declared.and_then(|stackup| {
            let (plus, minus) = (stackup.tol_plus?, stackup.tol_minus?);
            (plus > 0.0 || minus > 0.0).then(|| {
                let unit = if stackup.tol_percent { " %" } else { "" };
                let letter = |value: f64| {
                    if stackup.tol_percent {
                        value.to_string()
                    } else {
                        mm_fine(value)
                    }
                };
                if (plus - minus).abs() < 1e-9 {
                    format!(" ±{}{unit}", letter(plus))
                } else {
                    format!(" +{}{unit} / -{}{unit}", letter(plus), letter(minus))
                }
            })
        });
        let over = match declared.and_then(|stackup| stackup.where_measured) {
            Some(WhereMeasured::Mask) => " OVER MASK",
            Some(WhereMeasured::Metal) => " OVER COPPER",
            Some(WhereMeasured::Laminate) => " OVER LAMINATE",
            Some(WhereMeasured::Other) | None => "",
        };
        rows.push(row(
            "THICKNESS",
            format!(
                "{} mm{}{over}",
                mm_fine(thickness),
                tolerance.unwrap_or_default()
            ),
        ));
    }

    // Outer copper, then inner; each as one weight where the layers agree.
    let weights = |layers: &[&StackupLayerInfo]| {
        let mut weights = layers
            .iter()
            .filter_map(|layer| layer.thickness_mm.filter(|thickness| *thickness > 0.0))
            .map(copper_weight)
            .collect::<Vec<_>>();
        weights.dedup();
        match weights.as_slice() {
            [] => None,
            [one] => Some(one.clone()),
            _ => Some("PER LAYER STACK".to_string()),
        }
    };
    if let [top, inner @ .., bottom] = copper.as_slice() {
        match (weights(&[*top, *bottom]), weights(inner)) {
            (Some(outer), Some(inner)) => {
                rows.push(row("COPPER", format!("OUTER {outer} · INNER {inner}")));
            }
            (Some(outer), None) => rows.push(row("COPPER", outer)),
            _ => {}
        }
    } else if let Some(only) = weights(&copper) {
        rows.push(row("COPPER", only));
    }

    let finish = stackup.and_then(|stackup| stackup.surface_finish.as_ref());
    rows.push(match finish {
        Some(finish) => {
            let (red, green, blue) = finish.rgb_color();
            SpecRow {
                label: "SURFACE FINISH",
                chip: Some(Chip::Color(u32::from_be_bytes([0, red, green, blue]))),
                value: finish.name.to_uppercase(),
            }
        }
        None => SpecRow {
            label: "SURFACE FINISH",
            chip: Some(Chip::Unstated),
            value: UNSTATED.to_string(),
        },
    });

    // An empty mask layer still masks its side; an empty legend prints nothing.
    let mask = |side| layer_ink(source, LayerRole::Soldermask, side);
    rows.push(sides_row(
        "SOLDER MASK",
        mask(Side::Top),
        mask(Side::Bottom),
    ));
    let legend = |side| {
        let printed = layers.iter().any(|(layer, has_artwork)| {
            layer.role == LayerRole::Legend && layer.side == side && *has_artwork
        });
        layer_ink(source, LayerRole::Legend, side).filter(|_| printed)
    };
    rows.push(sides_row("LEGEND", legend(Side::Top), legend(Side::Bottom)));

    let holes = match tools.first() {
        None => "NONE".to_string(),
        Some(smallest) => {
            let size = |tool: &DrillTool| micrometres(tool.diameter);
            let sizes = tools.iter().map(size).collect::<HashSet<_>>().len();
            format!(
                "{} · {sizes} SIZE{} · MIN DIA {}",
                hole_count(tools),
                if sizes == 1 { "" } else { "S" },
                mm_fine(smallest.diameter)
            )
        }
    };
    rows.push(row("HOLES", holes));
    rows
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fiducial {
    pub at: Point,
    pub diameter: f64,
    pub side: Side,
    /// The board whose cell it is in, by place in [`ArrayData::boards`].
    pub board: Option<usize>,
}

pub struct ArrayData {
    pub grid: Option<BoardArrayGridInfo>,
    pub bounds: BBox,
    pub boards: Vec<BBox>,
    pub outlines: Vec<Vec<ContourBuf>>,
    /// Material routed out of the array, V-score reliefs among it.
    pub removal: Vec<ContourBuf>,
    pub scores: Vec<VScoreLine>,
    pub fiducials: Vec<Fiducial>,
    /// The array's own holes: tooling and tab perforations.
    pub tools: Vec<DrillTool>,
    /// The tooling holes, each with its tool's place in `tools`, left to
    /// right.
    pub tooling: Vec<(Point, usize)>,
    /// The perforated tab nearest the datum, of a routed array.
    pub tab: Option<TabDetail>,
}

#[derive(Debug, Clone, Copy)]
pub struct TabDetail {
    /// The tab's perforations and the routed slots either side of them.
    pub bounds: BBox,
    pub holes: usize,
    pub diameter: f64,
    /// Centre to centre of neighbouring perforations.
    pub pitch: f64,
}

impl ArrayData {
    pub fn of(source: &Source<'_>) -> Result<Option<Self>> {
        let imported = source.imported;
        let geometry = &imported.geometry;
        if pcb_ir::dialects::ipc::root_panel_step(geometry).is_none() {
            return Ok(None);
        }
        let occurrences = profile_occurrences_for(geometry, ProfileSet::FabricationOutlines);
        let of_role = |role: ProfileOccurrenceRole| {
            let occurrences = occurrences.iter();
            occurrences.filter(move |occurrence| occurrence.role == role)
        };
        let bbox = |occurrence: &ProfileOccurrence<'_>| {
            geometry.transformed_path_bbox(occurrence.profile.outer_path, occurrence.transform)
        };
        let bounds = of_role(ProfileOccurrenceRole::RootPanel)
            .map(bbox)
            .fold(BBox::empty(), BBox::union);
        anyhow::ensure!(
            !bounds.is_empty(),
            "IPC-2581 array has no profile to draw; draw its board with --layout-target board"
        );
        // What else the step a board is placed in carries is that board's.
        let cells = of_role(ProfileOccurrenceRole::BoardInstance)
            .enumerate()
            .filter_map(|(board, occurrence)| {
                let instance = geometry
                    .layout
                    .instances
                    .get(occurrence.instance? as usize)?;
                Some((instance.parent_instance?, board))
            })
            .collect::<HashMap<_, _>>();
        let fiducials = fiducials(imported, &cells)?;
        let scores = pcb_ir::dialects::ipc::board_array_vscore_lines(imported)?;
        let profile = pcb_ir::dialects::ipc::board_array_fabrication_profile(
            imported,
            geometry,
            &scores,
            source.resolution,
        )?;
        let tools = drill_tools(imported, ArtworkScope::ArraySupport)?;
        let (rows, apart): (Vec<_>, Vec<_>) = tools.iter().map(perforations).unzip();
        let mut tooling = apart
            .into_iter()
            .enumerate()
            .flat_map(|(tool, holes)| holes.into_iter().map(move |at| (at, tool)))
            .collect::<Vec<_>>();
        tooling.sort_by(|a, b| a.0.x.total_cmp(&b.0.x).then(a.0.y.total_cmp(&b.0.y)));
        let routed = scores.is_empty() && !profile.material_removal.is_empty();
        let tab = tools
            .iter()
            .zip(rows)
            .filter(|_| routed)
            .filter_map(|(tool, rows)| tab(tool, rows, bounds.min))
            .min_by(|a, b| a.diameter.total_cmp(&b.diameter));
        Ok(Some(Self {
            // Of the layout drawn, which need not be the file's own.
            grid: pcb_ir::dialects::ipc::simple_board_array_layout(geometry)
                .map(crate::accessors::board::board_array_grid_from_ir),
            bounds,
            boards: of_role(ProfileOccurrenceRole::BoardInstance)
                .map(bbox)
                .collect(),
            outlines: profile.array_outlines,
            removal: profile.material_removal,
            scores,
            fiducials,
            tools,
            tooling,
            tab,
        }))
    }

    pub fn separation(&self) -> &'static str {
        match (self.scores.is_empty(), self.removal.is_empty()) {
            (false, true) => "V-SCORE",
            (false, false) => "V-SCORE, ROUTED RELIEFS",
            (true, false) if self.tab.is_some() => "ROUTED, PERFORATED TABS",
            (true, false) => "ROUTED, TABS",
            (true, true) => "NONE",
        }
    }

    pub fn central_board(&self) -> Option<usize> {
        let middle = self.bounds.center();
        let reach = |board: usize| self.boards[board].center().distance_to(middle);
        (0..self.boards.len()).min_by(|a, b| reach(*a).total_cmp(&reach(*b)))
    }

    /// From the board's lower-left corner; nothing where the boards differ.
    pub fn board_fiducials(&self, side: Side) -> Vec<Fiducial> {
        let Some(board) = self.central_board() else {
            return Vec::new();
        };
        let fiducials = self.fiducials.iter();
        fiducials
            .filter(|fiducial| fiducial.board == Some(board) && fiducial.side == side)
            .map(|fiducial| Fiducial {
                at: fiducial.at - self.boards[board].min,
                ..*fiducial
            })
            .collect()
    }
}

/// The row of `rows` nearest `datum`, as the tab a detail shows.
fn tab(tool: &DrillTool, rows: Vec<Vec<Point>>, datum: Point) -> Option<TabDetail> {
    let from_datum = |row: &Vec<Point>| {
        let distances = row.iter().map(|hole| hole.distance_to(datum));
        distances.fold(f64::INFINITY, f64::min)
    };
    let row = rows
        .into_iter()
        .min_by(|a, b| from_datum(a).total_cmp(&from_datum(b)))?;
    let pairs = row.iter().enumerate();
    let pitch = pairs
        .flat_map(|(index, hole)| row[index + 1..].iter().map(|next| hole.distance_to(*next)))
        .fold(f64::INFINITY, f64::min);
    let bounds = row.iter().fold(BBox::empty(), |bounds, hole| {
        bounds.union(BBox::from_point(*hole))
    });
    let half = bounds.width().max(bounds.height()) / 2.0 + 3.0;
    Some(TabDetail {
        bounds: BBox::from_point(bounds.center()).expand(half),
        holes: row.len(),
        diameter: tool.diameter,
        pitch,
    })
}

/// The holes of `tool` as rows of perforations and the rest, which are
/// tooling: a row is three or more unplated round holes, each within a few
/// diameters of the next.
pub fn perforations(tool: &DrillTool) -> (Vec<Vec<Point>>, Vec<Point>) {
    /// The widest a row of perforations is pitched, in hole diameters.
    const WIDEST_PITCH: f64 = 4.0;
    let mut loose = tool.hits.iter().map(Hit::center).collect::<Vec<_>>();
    if tool.kind != HoleKind::NonPlated || tool.slot_length.is_some() {
        return (Vec::new(), loose);
    }
    let reach = WIDEST_PITCH * tool.diameter;
    loose.sort_by(|a, b| a.x.total_cmp(&b.x));
    let mut groups = Vec::new();
    while let Some(first) = loose.pop() {
        let mut group = vec![first];
        let mut grown = 0;
        while grown < group.len() {
            let from = group[grown];
            grown += 1;
            // Sorted by X, so only a window of the rest can be in reach.
            let within = loose.partition_point(|hole| hole.x < from.x - reach)
                ..loose.partition_point(|hole| hole.x <= from.x + reach);
            group.extend(loose.extract_if(within, |hole| hole.distance_to(from) <= reach));
        }
        groups.push(group);
    }
    let (rows, apart): (Vec<_>, Vec<_>) = groups.into_iter().partition(|group| group.len() >= 3);
    (rows, apart.into_iter().flatten().collect())
}

/// Fiducials on outer copper; `cells` maps a cell's step instance to its board.
fn fiducials(imported: &Design, cells: &HashMap<u32, usize>) -> Result<Vec<Fiducial>> {
    let mut fiducials = Vec::new();
    for (index, layer) in imported.layer_definitions.iter().enumerate() {
        let side = ir_side(layer.side);
        if !is_copper(layer.layer_function) || !matches!(side, Side::Top | Side::Bottom) {
            continue;
        }
        let doc = imported.materialize_layer(LayerId(index as u32), ArtworkScope::ArraySupport)?;
        let is_fiducial = |feature: &&Feature| feature.fiducial_kind != FiducialKind::Unknown;
        fiducials.extend(
            doc.features
                .iter()
                .filter(is_fiducial)
                .filter_map(|feature| {
                    let Some(SimpleShape::Circle { diameter }) = feature.shape else {
                        return None;
                    };
                    Some(Fiducial {
                        at: feature.bbox.center(),
                        diameter,
                        side,
                        board: feature
                            .source_instance
                            .and_then(|cell| cells.get(&cell).copied()),
                    })
                }),
        );
    }
    // Top before bottom, then left to right: the order they are tagged in.
    fiducials.sort_by(|a, b| {
        let key =
            |fiducial: &Fiducial| (fiducial.side == Side::Bottom, fiducial.at.x, fiducial.at.y);
        let (a, b) = (key(a), key(b));
        a.0.cmp(&b.0)
            .then(a.1.total_cmp(&b.1))
            .then(a.2.total_cmp(&b.2))
    });
    Ok(fiducials)
}

/// A fabrication panel `fab-panel create` tiled assembly panels onto: the
/// stock, its process margins, and where each assembly panel stands on it.
pub struct ComboPanel {
    pub stock: BBox,
    /// What the margins leave, where the profile is the whole stock.
    pub usable: Option<BBox>,
    pub gap: Option<f64>,
    /// In placement order: top row first, left to right.
    pub panels: Vec<PlacedPanel>,
    pub types: Vec<PanelType>,
    pub frame: Vec<ContourBuf>,
    pub outlines: Vec<ContourBuf>,
    /// Routed out inside the assembly panels.
    pub removal: Vec<ContourBuf>,
}

#[derive(Debug, Clone, Copy)]
pub struct PlacedPanel {
    /// Its place in [`ComboPanel::types`].
    pub kind: usize,
    pub bounds: BBox,
    /// Where the panel's own datum, the lower left of its extents, lands.
    pub datum: Point,
    /// Counter-clockwise, in degrees.
    pub angle: f64,
}

pub struct PanelType {
    /// The layout step, and one placement of it to draw it from.
    pub step: u32,
    pub instance: u32,
    pub name: String,
}

impl PanelType {
    /// A, B, …
    pub fn letter(index: usize) -> String {
        let letter = char::from(b'A' + (index % 26) as u8);
        if index < 26 {
            letter.to_string()
        } else {
            format!("{letter}{}", index / 26)
        }
    }
}

impl ComboPanel {
    pub fn of(source: &Source<'_>) -> Result<Option<Self>> {
        let imported = source.imported;
        let geometry = &imported.geometry;
        let Some((_, step)) = pcb_ir::dialects::ipc::root_panel_step(geometry) else {
            return Ok(None);
        };
        if step.purpose != pcb_ir::dialects::ipc::LayoutPurpose::FabricationPanel {
            return Ok(None);
        }
        let root_name = imported.resolve(step.source_step_ref);
        let attribute = |name: &str| {
            let steps = source.ipc.ecad()?.cad_data.steps.iter();
            let mut steps = steps.filter(|step| source.ipc.resolve(step.name) == root_name);
            let attributes = steps.next()?.nonstandard_attributes.iter();
            let mut attributes =
                attributes.filter(|attribute| source.ipc.resolve(attribute.name) == name);
            let value = source.ipc.resolve(attributes.next()?.value?);
            Some(value.to_string())
        };
        let number = |name: &str| attribute(name)?.parse::<f64>().ok();
        let scores = pcb_ir::dialects::ipc::board_array_vscore_lines(imported)?;
        let profile = pcb_ir::dialects::ipc::board_array_fabrication_profile(
            imported,
            geometry,
            &scores,
            source.resolution,
        )?;
        let frame = profile
            .array_outlines
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let stock = frame
            .iter()
            .map(|contour| contour.bbox)
            .fold(BBox::empty(), BBox::union);
        anyhow::ensure!(
            !stock.is_empty(),
            "IPC-2581 fabrication panel has no profile to draw"
        );
        let margins = ["top", "right", "bottom", "left"]
            .map(|side| number(&format!("diode.fab_panel.edge_margin_{side}_mm")));
        let usable = match margins {
            [Some(top), Some(right), Some(bottom), Some(left)]
                if attribute("diode.fab_panel.output_region").as_deref() != Some("usable") =>
            {
                Some(BBox::new(
                    Point::new(stock.min.x + left, stock.min.y + bottom),
                    Point::new(stock.max.x - right, stock.max.y - top),
                ))
            }
            _ => None,
        };

        let layout = &geometry.layout;
        let mut types: Vec<PanelType> = Vec::new();
        let mut panels = Vec::new();
        for (index, instance) in layout.instances.iter().enumerate() {
            let child = &layout.steps[instance.child_step as usize];
            if instance.parent_instance.is_some() || child.kind != LayoutStepKind::Panel {
                continue;
            }
            let profiles = child
                .profiles
                .indices()
                .filter_map(|profile| geometry.profiles.get(profile as usize));
            let local = profiles
                .map(|profile| profile.bbox)
                .fold(BBox::empty(), BBox::union);
            let local = if local.is_empty() { child.bbox } else { local };
            let kind = match types
                .iter()
                .position(|kind| kind.step == instance.child_step)
            {
                Some(kind) => kind,
                None => {
                    // Named for the board it places.
                    let board = layout.instances.iter().filter(|board| {
                        layout.steps[board.child_step as usize].kind == LayoutStepKind::Board
                            && placed_under(layout, board.parent_instance, index as u32)
                    });
                    let board = board.map(|board| board.child_step).next();
                    let name = board.map_or(child.source_step_ref, |board| {
                        layout.steps[board as usize].source_step_ref
                    });
                    types.push(PanelType {
                        step: instance.child_step,
                        instance: index as u32,
                        name: display_name(imported.resolve(name)).to_string(),
                    });
                    types.len() - 1
                }
            };
            let transform = instance.transform;
            panels.push(PlacedPanel {
                kind,
                bounds: local.transformed(transform),
                datum: transform.transform_point(local.min),
                angle: transform
                    .m10
                    .atan2(transform.m00)
                    .to_degrees()
                    .rem_euclid(360.0),
            });
        }
        anyhow::ensure!(
            !panels.is_empty(),
            "IPC-2581 fabrication panel places no assembly panel"
        );
        // Lettered in the order the inputs were given: fab_0_, fab_1_, …
        let input = |kind: &PanelType| {
            let name = imported.resolve(layout.steps[kind.step as usize].source_step_ref);
            let digits = name.strip_prefix("fab_").unwrap_or_default();
            let digits = digits
                .split('_')
                .next()
                .and_then(|digits| digits.parse::<u32>().ok());
            (digits.unwrap_or(u32::MAX), name.to_string())
        };
        let mut order = (0..types.len()).collect::<Vec<_>>();
        order.sort_by_cached_key(|&kind| input(&types[kind]));
        for panel in &mut panels {
            panel.kind = order
                .iter()
                .position(|&kind| kind == panel.kind)
                .unwrap_or(panel.kind);
        }
        let mut types = types.into_iter().map(Some).collect::<Vec<_>>();
        let types = order
            .iter()
            .filter_map(|&kind| types[kind].take())
            .collect::<Vec<_>>();
        // In rows from the top, each left to right: a panel whose middle is
        // level with the top panel left in a row is in that row.
        panels.sort_by(|a, b| b.bounds.max.y.total_cmp(&a.bounds.max.y));
        let mut rows: Vec<Vec<PlacedPanel>> = Vec::new();
        for panel in panels {
            match rows.last_mut() {
                Some(row) if panel.bounds.center().y > row[0].bounds.min.y => row.push(panel),
                _ => rows.push(vec![panel]),
            }
        }
        let panels = rows
            .into_iter()
            .flat_map(|mut row| {
                row.sort_by(|a, b| a.bounds.min.x.total_cmp(&b.bounds.min.x));
                row
            })
            .collect();
        Ok(Some(Self {
            stock,
            usable,
            gap: number("diode.fab_panel.gap_mm"),
            panels,
            types,
            frame,
            outlines: profile
                .assembly_panel_outlines
                .into_iter()
                .flatten()
                .collect(),
            removal: profile.material_removal,
        }))
    }

    /// How many panels are of one type, and their `P` numbers in runs:
    /// "P1–P3, P5".
    pub fn panels_of(&self, kind: usize) -> (usize, String) {
        let numbers = self.panels.iter().enumerate();
        let numbers = numbers
            .filter(|(_, panel)| panel.kind == kind)
            .map(|(index, _)| index + 1);
        let mut runs: Vec<(usize, usize)> = Vec::new();
        for number in numbers {
            match runs.last_mut() {
                Some((_, last)) if *last + 1 == number => *last = number,
                _ => runs.push((number, number)),
            }
        }
        let count = runs.iter().map(|(first, last)| last - first + 1).sum();
        let runs = runs.iter().map(|&(first, last)| match last - first {
            0 => format!("P{first}"),
            1 => format!("P{first}, P{last}"),
            _ => format!("P{first}–P{last}"),
        });
        (count, runs.collect::<Vec<_>>().join(", "))
    }

    /// The layout as if the file were about one type of assembly panel.
    pub fn rooted(&self, imported: &Design, kind: usize) -> Result<Design> {
        let mut design = imported.clone();
        design.geometry.layout = imported
            .geometry
            .layout
            .rooted_at(self.types[kind].instance)
            .context("assembly panel placement cannot be inverted")?;
        Ok(design)
    }
}

/// Whether the placement `parent` is `ancestor` or placed under it.
fn placed_under(
    layout: &pcb_ir::dialects::ipc::LayoutGraph,
    mut parent: Option<u32>,
    ancestor: u32,
) -> bool {
    while let Some(instance) = parent {
        if instance == ancestor {
            return true;
        }
        parent = layout
            .instances
            .get(instance as usize)
            .and_then(|instance| instance.parent_instance);
    }
    false
}

/// Notes for a combo panel: the assembly panels are routed out and shipped.
pub fn combo_notes(source: &Source<'_>, combo: &ComboPanel, scored: bool) -> Vec<String> {
    let mut notes = notes(source, None);
    let last = combo.panels.len();
    let panels = if last == 1 {
        "P1".to_string()
    } else {
        format!("P1–P{last}")
    };
    notes.push(format!(
        "ROUT EACH ASSEMBLY PANEL ({panels}) OUT ALONG ITS PROFILE AND DELIVER THE ASSEMBLY PANELS. \
         THE FRAME AROUND THEM IS SCRAP."
    ));
    notes.push(if scored {
        "ROUT THE CUTOUTS INSIDE THE ASSEMBLY PANELS AND SCORE PER EACH TYPE'S ARRAY SHEET. \
         DO NOT MOVE SCORES OR TABS."
            .to_string()
    } else {
        "ROUT THE CUTOUTS INSIDE THE ASSEMBLY PANELS. LEAVE THE BOARD TABS IN; DO NOT MOVE OR ADD TABS."
            .to_string()
    });
    notes.push(
        "TOOLING, FIDUCIALS AND COUPONS OF YOUR OWN ONLY IN THE FRAME, CLEAR OF THE ASSEMBLY PANELS."
            .to_string(),
    );
    notes.push(
        "EACH TYPE'S SHEETS DIMENSION ITS PANEL FROM THE PANEL DATUM; THE PLACEMENT TABLE \
         LOCATES EVERY PANEL DATUM FROM THE COMBO PANEL DATUM."
            .to_string(),
    );
    notes
}

/// The board the drawn layout places, by the name its designer gave it.
pub fn design_name(source: &Source<'_>) -> String {
    let geometry = &source.imported.geometry;
    pcb_ir::dialects::ipc::board_step(geometry)
        .map(|(_, step)| display_name(source.imported.resolve(step.source_step_ref)).to_string())
        .unwrap_or_else(|| "UNNAMED".to_string())
}

/// A name without the `fab_N_` prefix `fab-panel create` gives each input's.
pub fn display_name(name: &str) -> &str {
    let Some(rest) = name.strip_prefix("fab_") else {
        return name;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    match rest[digits..].strip_prefix('_') {
        Some(name) if digits > 0 && !name.is_empty() => name,
        _ => name,
    }
}

pub fn design_revision(source: &Source<'_>) -> Option<String> {
    let header = source.ipc.bom()?.header.as_ref()?;
    let revision = source.ipc.resolve(header.revision).trim();
    // An unexpanded build variable is not a revision.
    (!revision.is_empty() && !revision.contains("${")).then(|| revision.to_string())
}

pub fn design_date(source: &Source<'_>) -> Option<String> {
    let history = source.ipc.history_record()?;
    let changed = source.ipc.resolve(history.last_change);
    let day = changed.split('T').next()?;
    (!day.is_empty()).then(|| day.to_string())
}

/// The plated half-holes among `tools`, as the note a fabricator plans for.
pub fn castellation_note(tools: &[DrillTool], of: Option<&str>) -> Option<String> {
    let castellated = tools.iter().filter(|tool| tool.castellated);
    let (holes, sizes) = castellated.fold((0, Vec::new()), |(holes, mut sizes), tool| {
        sizes.push(format!("DIA {}", mm_fine(tool.diameter)));
        (holes + tool.hits.len(), sizes)
    });
    (holes > 0).then(|| {
        let of = of.map(|of| format!(" ON {of}")).unwrap_or_default();
        let plural = if holes == 1 { "" } else { "S" };
        format!(
            "CASTELLATED EDGES{of}: {holes} PLATED HALF-HOLE{plural} PER BOARD, {}. \
             PLATE THROUGH, THEN ROUT; LEAVE NO BURRS IN THE CUT BARRELS.",
            sizes.join(", ")
        )
    })
}

pub fn notes(source: &Source<'_>, array: Option<&ArrayData>) -> Vec<String> {
    // A board built on polyimide is a flexible one, bought to its own standard.
    let materials = source.accessor.material_info();
    let flexible = materials.is_some_and(|materials| {
        let mut names = materials.dielectric.iter();
        names.any(|name| {
            let name = name.to_lowercase();
            name.contains("polyimide") || name.contains("kapton")
        })
    });
    let standard = if flexible { "IPC-6013" } else { "IPC-6012" };
    let mut notes = vec![
        format!("FABRICATE AND INSPECT TO {standard} / IPC-A-600 CLASS {CLASS}."),
        "DESIGN DATA GOVERNS. DIMENSIONS ARE mm, FOR REFERENCE.".to_string(),
        "100 % ELECTRICAL TEST AGAINST THE NETLIST.".to_string(),
        "DO NOT ADD OR REMOVE COPPER WITHOUT APPROVAL.".to_string(),
    ];
    if let Some(array) = array {
        notes.push(if array.scores.is_empty() {
            "DELIVER AS ARRAY PER THE ARRAY SHEET. DO NOT MOVE OR ADD TABS.".to_string()
        } else {
            "DELIVER AS ARRAY PER THE ARRAY SHEET. DO NOT MOVE SCORES.".to_string()
        });
    }
    notes
}
