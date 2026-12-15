use std::collections::BTreeMap;
use std::sync::Arc;

use pcb_sexpr::Sexpr;
use serde::{Deserialize, Serialize};

pub type Id = String;
pub(crate) type LibId = String;

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SchDocument {
    pub pages: Vec<SchPage>,
    /// UUIDs of the project's top-level schematic pages, in project order.
    pub root_page_ids: Vec<Id>,
    /// KiCad 10 project bus aliases (`schematic.bus_aliases`).
    pub bus_aliases: BTreeMap<String, Vec<String>>,
    /// The project file stem, which names this project's symbol and sheet instances.
    #[serde(default)]
    pub project_name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SymbolLibrary {
    pub definitions: BTreeMap<LibId, SymbolDefinition>,
    /// Library children that this crate does not interpret.
    pub unsupported: Vec<Sexpr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SymbolDefinition {
    pub lib_id: LibId,
    /// Raw KiCad library-symbol S-expression. We keep this opaque until the
    /// editor needs to own symbol graphics and pin definitions directly.
    pub sexpr: Arc<Sexpr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchPage {
    pub id: Id,
    pub file_name: Option<String>,
    pub library: SymbolLibrary,
    pub paper: Paper,
    pub items: Vec<SchItem>,
}

impl SchPage {
    pub fn new(id: impl Into<Id>) -> Self {
        Self {
            id: id.into(),
            file_name: None,
            library: SymbolLibrary::default(),
            paper: Paper::default(),
            items: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Paper {
    Named { name: String, portrait: bool },
    Custom { width_mm: f64, height_mm: f64 },
}

impl Default for Paper {
    fn default() -> Self {
        Self::Named {
            name: "A4".to_string(),
            portrait: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SchItem {
    Symbol(Symbol),
    Wire(Wire),
    Junction(Junction),
    NoConnect(NoConnect),
    Label(Label),
    Sheet(Box<Sheet>),
    Graphic(Graphic),
    /// A KiCad top-level item that this crate does not interpret.
    Unsupported(Sexpr),
}

impl SchItem {
    /// Return the KiCad UUID for a typed item.
    ///
    /// Unsupported items remain opaque and do not expose a typed identity.
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Symbol(item) => Some(&item.id),
            Self::Wire(item) => Some(&item.id),
            Self::Junction(item) => Some(&item.id),
            Self::NoConnect(item) => Some(&item.id),
            Self::Label(item) => Some(&item.id),
            Self::Sheet(item) => Some(&item.id),
            Self::Graphic(item) => Some(&item.id),
            Self::Unsupported(_) => None,
        }
    }
}

/// A non-electrical sheet annotation with a stable KiCad identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Graphic {
    pub id: Id,
    pub kind: GraphicKind,
    /// Children not modeled here, including stroke, fill, margins, and simulation flags.
    /// As with wires and sheets, these survive geometry edits unchanged.
    pub unsupported: Vec<Sexpr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum GraphicKind {
    Rectangle {
        start: Point,
        end: Point,
    },
    Polyline {
        points: Vec<Point>,
    },
    Circle {
        center: Point,
        radius: f64,
    },
    Arc {
        start: Point,
        mid: Point,
        end: Point,
    },
    Text(Box<GraphicText>),
    /// KiCad stores the border in world coordinates. Text rotation does not
    /// rotate the border; its opposite corner is `text.at + size`.
    TextBox {
        text: Box<GraphicText>,
        size: Point,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphicText {
    pub text: String,
    pub at: Point,
    /// KiCad text angle in degrees (not restricted to symbol quarter-turns).
    pub angle: f64,
    pub effects: TextEffects,
    pub justify: Option<FieldJustify>,
    pub hidden: bool,
}

impl GraphicKind {
    pub(crate) fn kicad_tag(&self) -> &'static str {
        match self {
            Self::Rectangle { .. } => "rectangle",
            Self::Polyline { .. } => "polyline",
            Self::Circle { .. } => "circle",
            Self::Arc { .. } => "arc",
            Self::Text(_) => "text",
            Self::TextBox { .. } => "text_box",
        }
    }
}

impl Graphic {
    /// Reference point used by editor move operations. Empty programmatically
    /// constructed polylines have no anchor; parsed polylines have at least two points.
    pub fn anchor(&self) -> Option<Point> {
        match &self.kind {
            GraphicKind::Rectangle { start, .. } | GraphicKind::Arc { start, .. } => Some(*start),
            GraphicKind::Polyline { points } => points.first().copied(),
            GraphicKind::Circle { center, .. } => Some(*center),
            GraphicKind::Text(text) | GraphicKind::TextBox { text, .. } => Some(text.at),
        }
    }

    /// Translate all world-space geometry without changing dimensions, text
    /// angles, styling, UUIDs, or extension fields. Graphics have no terminals.
    pub fn translate(&mut self, delta: Point) {
        let shift = |point: &mut Point| {
            point.x += delta.x;
            point.y += delta.y;
        };
        match &mut self.kind {
            GraphicKind::Rectangle { start, end } => {
                shift(start);
                shift(end);
            }
            GraphicKind::Polyline { points } => points.iter_mut().for_each(shift),
            GraphicKind::Circle { center, .. } => shift(center),
            GraphicKind::Arc { start, mid, end } => {
                shift(start);
                shift(mid);
                shift(end);
            }
            GraphicKind::Text(text) | GraphicKind::TextBox { text, .. } => shift(&mut text.at),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sheet {
    pub id: Id,
    /// Whether this logical sheet instance is physically present in its parent source.
    #[serde(default = "default_true")]
    pub placed: bool,
    pub at: Option<Point>,
    pub size: Option<Point>,
    pub name: Option<SymbolField>,
    pub file: SymbolField,
    /// The Zener module path this sheet instance places, relative to the
    /// module of the page instance that contains the sheet. Managed paths and
    /// local net names on the child page are relative to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<SymbolField>,
    pub pins: Vec<SheetPin>,
    /// Direct child expressions not represented by the semantic fields above.
    pub unsupported: Vec<Sexpr>,
    /// Per-parent-sheet-instance page numbers from `(instances (project ... (path ... (page ...))))`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<SheetInstance>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SheetInstance {
    pub project: String,
    /// Parent sheet UUID path, e.g. `/root-uuid`.
    pub path: String,
    pub page: String,
    pub unsupported: Vec<Sexpr>,
}

impl Sheet {
    pub fn file_name(&self) -> &str {
        &self.file.value
    }

    /// The non-empty module path this sheet adds to its child's prefix.
    pub fn module_path(&self) -> Option<&str> {
        self.path
            .as_ref()
            .map(|field| field.value.as_str())
            .filter(|path| !path.is_empty())
    }

    pub fn bounds(&self) -> Option<(Point, Point)> {
        let at = self.at?;
        let size = self.size?;
        Some((at, Point::new(at.x + size.x, at.y + size.y)))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SheetPin {
    pub id: Id,
    pub name: String,
    pub at: Point,
    pub rotation: Rotation,
    pub shape: LabelShape,
    /// Text effects; the justification is derived from `rotation` (the sheet side).
    #[serde(default)]
    pub effects: TextEffects,
    /// Direct child expressions not represented by the semantic fields above.
    pub unsupported: Vec<Sexpr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Symbol {
    pub id: Id,
    pub lib_id: LibId,
    /// Page-local embedded definition override; `lib_id` remains the library identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lib_name: Option<String>,
    pub unit: u32,
    pub body_style: u32,
    pub at: Point,
    pub rotation: Rotation,
    pub mirror: Option<MirrorAxis>,
    #[serde(default)]
    pub exclude_from_sim: bool,
    #[serde(default)]
    pub dnp: bool,
    #[serde(default = "default_true")]
    pub in_bom: bool,
    #[serde(default = "default_true")]
    pub on_board: bool,
    #[serde(default = "default_true")]
    pub in_pos_files: bool,
    pub fields_autoplaced: bool,
    pub fields: BTreeMap<String, SymbolField>,
    pub pins: Vec<PinInstance>,
    /// Direct child expressions not represented by the semantic fields above.
    pub unsupported: Vec<Sexpr>,
    /// Per-sheet-instance annotations from `(instances (project ... (path ...)))`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<SymbolInstance>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SymbolInstance {
    pub project: String,
    /// Sheet UUID path, e.g. `/root-uuid/sheet-uuid`.
    pub path: String,
    pub reference: Option<String>,
    pub unit: Option<u32>,
    pub unsupported: Vec<Sexpr>,
}

impl Symbol {
    pub fn library_key(&self) -> &str {
        self.lib_name.as_deref().unwrap_or(&self.lib_id)
    }

    pub fn reference(&self) -> Option<&str> {
        self.field_value("Reference")
    }

    pub fn field(&self, name: &str) -> Option<&SymbolField> {
        self.fields.get(name)
    }

    pub fn field_value(&self, name: &str) -> Option<&str> {
        self.field(name).map(|field| field.value.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SymbolField {
    pub private: bool,
    pub name: String,
    pub value: String,
    /// Absolute schematic editor position in millimeters.
    pub at: Point,
    pub rotation_deg: f64,
    pub effects: TextEffects,
    pub justify: Option<FieldJustify>,
    pub hidden: bool,
    #[serde(default)]
    pub show_name: bool,
    pub do_not_autoplace: bool,
    /// Direct child expressions not represented by the semantic fields above.
    pub unsupported: Vec<Sexpr>,
}

/// KiCad's mandatory symbol fields, in field-id order. KiCad strips their
/// text of surrounding whitespace on load.
pub(crate) const MANDATORY_FIELDS: [&str; 5] = [
    "Reference",
    "Value",
    "Footprint",
    "Datasheet",
    "Description",
];

impl SymbolField {
    pub fn new(name: impl Into<String>, value: impl Into<String>, at: Point) -> Self {
        let name = name.into();
        let mut value = value.into();
        if MANDATORY_FIELDS.contains(&name.as_str()) {
            value = value.trim().to_owned();
        }
        Self {
            private: false,
            name,
            value,
            at,
            rotation_deg: 0.0,
            effects: TextEffects::default(),
            justify: None,
            hidden: false,
            show_name: false,
            do_not_autoplace: false,
            unsupported: Vec::new(),
        }
    }

    pub fn with_hidden(mut self, hidden: bool) -> Self {
        self.hidden = hidden;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Label {
    pub id: Id,
    pub text: String,
    /// Electrical anchor point in schematic editor coordinates.
    pub at: Point,
    pub kind: LabelKind,
    /// KiCad's label spin abstraction: orientation plus anchor justification.
    pub spin: LabelSpin,
    pub effects: TextEffects,
    pub fields_autoplaced: bool,
    pub fields: BTreeMap<String, SymbolField>,
    /// Direct child expressions not represented by the semantic fields above.
    pub unsupported: Vec<Sexpr>,
}

impl Label {
    pub fn new(id: impl Into<Id>, text: impl Into<String>, at: Point) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            at,
            kind: LabelKind::Local,
            spin: LabelSpin::default(),
            effects: TextEffects::default(),
            fields_autoplaced: false,
            fields: BTreeMap::new(),
            unsupported: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum LabelKind {
    #[default]
    Local,
    Global {
        shape: LabelShape,
    },
    Hierarchical {
        shape: LabelShape,
    },
    /// A connectable KiCad netclass/directive flag. It carries no net name.
    Directive {
        shape: LabelShape,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum LabelShape {
    Input,
    Output,
    #[default]
    Bidirectional,
    TriState,
    Passive,
    Dot,
    Round,
    Diamond,
    Rectangle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
pub enum LabelSpin {
    Left,
    Up,
    #[default]
    Right,
    Bottom,
}

impl LabelSpin {
    pub const fn horizontal_justify(self) -> FieldHorizontalJustify {
        match self {
            Self::Left | Self::Bottom => FieldHorizontalJustify::Right,
            Self::Up | Self::Right => FieldHorizontalJustify::Left,
        }
    }

    pub const fn is_vertical(self) -> bool {
        matches!(self, Self::Up | Self::Bottom)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextEffects {
    pub font_size: TextSize,
    pub thickness: Option<f64>,
    pub bold: bool,
    pub italic: bool,
    /// Font children not represented by the semantic fields above.
    pub font_unsupported: Vec<Sexpr>,
    /// Effects children not represented by the semantic fields above.
    pub unsupported: Vec<Sexpr>,
}

impl Default for TextEffects {
    fn default() -> Self {
        Self {
            font_size: TextSize::new(1.27, 1.27),
            thickness: None,
            bold: false,
            italic: false,
            font_unsupported: Vec::new(),
            unsupported: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TextSize {
    pub x: f64,
    pub y: f64,
}

impl TextSize {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FieldJustify {
    pub horizontal: Option<FieldHorizontalJustify>,
    pub vertical: Option<FieldVerticalJustify>,
}

impl FieldJustify {
    pub const fn new(
        horizontal: Option<FieldHorizontalJustify>,
        vertical: Option<FieldVerticalJustify>,
    ) -> Self {
        Self {
            horizontal,
            vertical,
        }
    }

    pub const fn left() -> Self {
        Self::new(Some(FieldHorizontalJustify::Left), None)
    }

    pub const fn right() -> Self {
        Self::new(Some(FieldHorizontalJustify::Right), None)
    }

    pub const fn top() -> Self {
        Self::new(None, Some(FieldVerticalJustify::Top))
    }

    pub const fn bottom() -> Self {
        Self::new(None, Some(FieldVerticalJustify::Bottom))
    }

    pub const fn centered() -> Self {
        Self::new(
            Some(FieldHorizontalJustify::Center),
            Some(FieldVerticalJustify::Center),
        )
    }

    pub const fn is_empty(self) -> bool {
        self.horizontal.is_none() && self.vertical.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FieldHorizontalJustify {
    Left,
    Right,
    Center,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FieldVerticalJustify {
    Top,
    Bottom,
    Center,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PinInstance {
    pub number: String,
    pub id: Id,
    pub alternate: Option<String>,
    /// Direct child expressions not represented by the semantic fields above.
    pub unsupported: Vec<Sexpr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Wire {
    pub id: Id,
    pub a: Point,
    pub b: Point,
    /// Direct child expressions not represented by the semantic fields above.
    pub unsupported: Vec<Sexpr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Junction {
    pub id: Id,
    pub at: Point,
    /// Direct child expressions not represented by the semantic fields above.
    pub unsupported: Vec<Sexpr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoConnect {
    pub id: Id,
    pub at: Point,
    /// Direct child expressions not represented by the semantic fields above.
    pub unsupported: Vec<Sexpr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct Point {
    /// KiCad schematic X coordinate in millimeters.
    pub x: f64,
    /// KiCad schematic Y coordinate in millimeters. Positive Y points down the page.
    pub y: f64,
}

impl Point {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Rotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl Rotation {
    pub fn from_degrees(degrees: i64) -> Option<Self> {
        match degrees.rem_euclid(360) {
            0 => Some(Self::Deg0),
            90 => Some(Self::Deg90),
            180 => Some(Self::Deg180),
            270 => Some(Self::Deg270),
            _ => None,
        }
    }

    pub const fn degrees(self) -> i64 {
        match self {
            Self::Deg0 => 0,
            Self::Deg90 => 90,
            Self::Deg180 => 180,
            Self::Deg270 => 270,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirrorAxis {
    X,
    Y,
}
