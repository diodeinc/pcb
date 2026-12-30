//! The board as parsed from a `.kicad_pcb` file: only the fields that
//! produce STEP geometry, in flat arrays, in KiCad's own y-down millimetre
//! frame. Everything is borrowed from the source text.

use std::borrow::Cow;

use crate::Error;
use crate::geom::{
    KICAD_MAX_ERROR, Vec2, Vec3, bezier_point, ccw_sweep, chord_count, circle_center, rotate_kicad,
};
use crate::sexpr::{Item, Parser, unescape};

pub struct Board<'a> {
    pub(crate) version: u32,
    pub(crate) standalone_footprint: bool,
    pub(crate) thickness: f64,
    pub(crate) copper_layers: Vec<&'a str>,
    pub(crate) copper_layer_roles: Vec<Option<&'a str>>,
    pub(crate) stackup: Option<Stackup>,
    pub(crate) authored_stackup: Option<AuthoredStackup<'a>>,
    pub(crate) aux_origin: Vec2,
    pub(crate) grid_origin: Vec2,
    /// Board-wide via fill and cap defaults from `(setup ...)`.
    pub(crate) fill_vias: bool,
    pub(crate) cap_vias: bool,
    pub(crate) footprints: Vec<Footprint<'a>>,
    pub(crate) models: Vec<ModelRef<'a>>,
    pub(crate) holes: Vec<Hole<'a>>,
    pub(crate) vias: Vec<Via>,
    pub(crate) edges: Vec<RawEdge>,
    pub(crate) embedded: Vec<Embedded<'a>>,
    /// Indices of board-wide files; footprint-local files belong to their footprint only.
    pub(crate) board_files: Vec<usize>,
    /// Text variables the title block defines: TITLE, REVISION, COMMENT1..
    pub(crate) title_block: Vec<(String, String)>,
    pub(crate) pads: Vec<Pad>,
    /// Custom pad primitives, in pad-local coordinates.
    pub(crate) primitives: Vec<Primitive>,
    pub(crate) primitive_points: Vec<Vec2>,
    pub(crate) tracks: Vec<Track>,
    pub(crate) fills: Vec<Fill>,
    /// Polygon points of every zone fill, referenced by range.
    pub(crate) fill_points: Vec<Vec2>,
    /// Graphics and text on the silkscreen, solder mask and paste layers.
    pub(crate) shapes: Vec<Shape>,
    pub(crate) shape_points: Vec<Vec2>,
    pub(crate) texts: Vec<Text>,
    /// Solder mask expansion around pads from `(setup ...)`, in mm.
    pub(crate) mask_expansion: f64,
    pub(crate) paste_margin: f64,
    pub(crate) paste_ratio: f64,
    /// Dash and gap lengths of dashed strokes as multiples of the stroke
    /// width, from the plot parameters.
    pub(crate) dash_ratio: f64,
    pub(crate) gap_ratio: f64,
    /// Whether vias are tented by default on the front and back.
    pub(crate) tent: [bool; 2],
    /// Net ids by name; 0 is no net.
    pub(crate) nets: std::collections::HashMap<&'a str, u32>,
    /// Net names by number, declared by files before KiCad 10.
    net_codes: std::collections::HashMap<i32, &'a str>,
}

/// A layer drawn on the outside of the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tech {
    FrontSilk,
    BackSilk,
    FrontMask,
    BackMask,
    FrontPaste,
    BackPaste,
    /// Index among the copper layers.
    Copper(u8),
}

impl Tech {
    fn from_layer(name: &str) -> Option<Self> {
        match name {
            "F.SilkS" => Some(Self::FrontSilk),
            "B.SilkS" => Some(Self::BackSilk),
            "F.Mask" => Some(Self::FrontMask),
            "B.Mask" => Some(Self::BackMask),
            "F.Paste" => Some(Self::FrontPaste),
            "B.Paste" => Some(Self::BackPaste),
            _ => None,
        }
    }

    fn of_layer(name: &str, copper: &[&str]) -> Option<Self> {
        Self::from_layer(name)
            .or_else(|| copper_layer_index(copper, name).map(|i| Self::Copper(i.min(62) as u8)))
    }

    pub(crate) fn front(self) -> bool {
        matches!(self, Self::FrontSilk | Self::FrontMask | Self::FrontPaste)
    }

    pub(crate) fn silk(self) -> bool {
        matches!(self, Self::FrontSilk | Self::BackSilk)
    }
}

/// A graphic on a silkscreen, mask, paste or copper layer, in board
/// coordinates.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Shape {
    pub(crate) layer: Tech,
    pub(crate) kind: ShapeKind,
    /// Stroke width; zero for an unstroked filled shape.
    pub(crate) width: f64,
    pub(crate) style: LineStyle,
    pub(crate) filled: bool,
    /// Net id (`0` = no net) for copper-layer graphics; `0` otherwise.
    pub(crate) net: u32,
    /// Drawn by a DNP footprint.
    pub(crate) dnp: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ShapeKind {
    Line {
        a: Vec2,
        b: Vec2,
    },
    Arc {
        a: Vec2,
        mid: Vec2,
        b: Vec2,
    },
    /// `end` is on the circle, where a dashed stroke starts.
    Circle {
        center: Vec2,
        end: Vec2,
    },
    /// Indices into `shape_points`; rectangles are closed polygons and
    /// curves open ones.
    Poly {
        points: (u32, u32),
        closed: bool,
    },
}

/// The dash pattern of a stroke, as `(stroke (type ...))` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LineStyle {
    #[default]
    Solid,
    Dash,
    Dot,
    DashDot,
    DashDotDot,
}

impl LineStyle {
    fn from_name(name: &str) -> Self {
        match name {
            "dash" => Self::Dash,
            "dot" => Self::Dot,
            "dash_dot" => Self::DashDot,
            "dash_dot_dot" => Self::DashDotDot,
            _ => Self::Solid,
        }
    }

    /// The on/off lengths of one period for a stroke `width` wide, the
    /// way KiCad plots them from the board's dash and gap ratios; empty
    /// for a solid stroke.
    pub(crate) fn pattern(self, width: f64, dash_ratio: f64, gap_ratio: f64) -> Vec<f64> {
        let dash = (dash_ratio - 1.0).max(1.0) * width;
        let gap = (gap_ratio + 1.0).max(1.0) * width;
        let dot = 0.2 * width;
        match self {
            Self::Solid => Vec::new(),
            Self::Dash => vec![dash, gap],
            Self::Dot => vec![dot, gap],
            Self::DashDot => vec![dash, gap, dot, gap],
            Self::DashDotDot => vec![dash, gap, dot, gap, dot, gap],
        }
    }
}

/// A text on a silkscreen, mask or paste layer, in board coordinates.
#[derive(Debug, Clone)]
pub(crate) struct Text {
    pub(crate) text: String,
    pub(crate) at: Vec2,
    pub(crate) layer: Tech,
    pub(crate) style: crate::font::TextStyle,
    /// The width a text box wraps its lines to; free text is never
    /// rewrapped.
    pub(crate) column: Option<f64>,
    pub(crate) knockout: Knockout,
    /// Drawn by a DNP footprint.
    pub(crate) dnp: bool,
}

/// Whether a text is drawn as glyphs or cut out of a filled hull.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Knockout {
    No,
    /// The text's bounding box grown by KiCad's knockout margin.
    Hull,
    /// A text box's frame, as a range into `shape_points`.
    Frame((u32, u32)),
}

/// Copper and dielectric layers top to bottom, plus the mask colour.
pub(crate) struct Stackup {
    pub(crate) layers: Vec<StackLayer>,
    /// Front and back solder mask thickness; zero when not given.
    pub(crate) mask_thickness: [f64; 2],
    pub(crate) front_mask_color: Option<[f64; 3]>,
    pub(crate) back_mask_color: Option<[f64; 3]>,
    pub(crate) front_silk_color: Option<[f64; 3]>,
    pub(crate) back_silk_color: Option<[f64; 3]>,
    pub(crate) core_color: Option<[f64; 3]>,
    /// sRGB colour of the copper finish, when it has one.
    pub(crate) finish_color: Option<[f64; 3]>,
}

#[derive(Clone, Copy)]
pub(crate) struct StackLayer {
    pub(crate) copper: bool,
    pub(crate) thickness: f64,
}

/// Full authored stackup metadata parsed from `(setup (stackup ...))`.
#[derive(Debug, Clone, Default)]
pub(crate) struct AuthoredStackup<'a> {
    pub(crate) layers: Vec<AuthoredStackupLayer<'a>>,
    pub(crate) copper_finish: Option<Cow<'a, str>>,
    pub(crate) dielectric_constraints: Option<bool>,
    pub(crate) edge_connector: Option<Cow<'a, str>>,
    pub(crate) castellated_pads: bool,
    pub(crate) edge_plating: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AuthoredStackupLayer<'a> {
    pub(crate) name: Cow<'a, str>,
    pub(crate) sublayer_index: usize,
    pub(crate) layer_type: Option<Cow<'a, str>>,
    pub(crate) thickness: Option<f64>,
    pub(crate) color: Option<Cow<'a, str>>,
    pub(crate) material: Option<Cow<'a, str>>,
    pub(crate) epsilon_r: Option<f64>,
    pub(crate) loss_tangent: Option<f64>,
}

impl AuthoredStackupLayer<'_> {
    fn has_no_props(&self) -> bool {
        self.layer_type.is_none()
            && self.thickness.is_none()
            && self.color.is_none()
            && self.material.is_none()
            && self.epsilon_r.is_none()
            && self.loss_tangent.is_none()
    }
}

pub(crate) struct Footprint<'a> {
    pub(crate) reference: &'a str,
    pub(crate) lib_id: Cow<'a, str>,
    pub(crate) value: Cow<'a, str>,
    pub(crate) uuid: &'a str,
    pub(crate) kicad_path: Option<Cow<'a, str>>,
    pub(crate) description: Option<Cow<'a, str>>,
    pub(crate) properties: Vec<(Cow<'a, str>, Cow<'a, str>)>,
    pub(crate) at: Vec2,
    pub(crate) rotation: f64,
    pub(crate) back: bool,
    pub(crate) dnp: bool,
    pub(crate) mount: Mount,
    pub(crate) has_tht_pad: bool,
    pub(crate) exclude_from_bom: bool,
    pub(crate) exclude_from_pos: bool,
    pub(crate) board_only: bool,
    pub(crate) nets: Vec<&'a str>,
    /// Pad bounds in the footprint's own frame.
    pub(crate) extent: Option<(Vec2, Vec2)>,
    pub(crate) models: std::ops::Range<u32>,
    pub(crate) embedded: std::ops::Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mount {
    Smd,
    ThroughHole,
    Unspecified,
}

/// The front and back answer of a `(tenting ...)`-style setting, in the
/// old `front back none` form or the `(front yes) (back no)` form.
/// Consumes the setting's list.
fn parse_front_back<'a>(p: &mut Parser<'a>) -> Result<[Option<bool>; 2], Error> {
    let mut out = [None, None];
    while let Some(side) = p.atom()? {
        match side {
            "front" => out[0] = Some(true),
            "back" => out[1] = Some(true),
            "none" => out = [None, None],
            _ => {}
        }
    }
    while let Some(side) = p.open()? {
        let value = parse_yes_no(p.atom()?);
        match side {
            "front" => out[0] = value,
            "back" => out[1] = value,
            _ => {}
        }
        p.skip()?;
    }
    Ok(out)
}

/// One 3D model attached to a footprint, with its KiCad placement transform.
#[derive(Debug, Clone)]
pub struct FootprintModel {
    pub file: crate::ModelFile,
    pub hidden: bool,
    pub offset_mm: [f64; 3],
    pub rotate_deg: [f64; 3],
    pub scale: [f64; 3],
}

pub(crate) struct ModelRef<'a> {
    pub(crate) name: &'a str,
    pub(crate) hidden: bool,
    pub(crate) offset: Vec3,
    pub(crate) rotate: Vec3,
    pub(crate) scale: Vec3,
}

impl ModelRef<'_> {
    pub(crate) fn path(&self) -> Cow<'_, str> {
        unescape(self.name)
    }
}

/// A drill: a circle, or a stadium of radius `r` swept from `a` to `b`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Hole<'a> {
    pub(crate) a: Vec2,
    pub(crate) b: Vec2,
    pub(crate) r: f64,
    pub(crate) machining: Machining,
    /// Net of the plated pad drilled by it; 0 for an unplated hole.
    pub(crate) net: u32,
    pub(crate) plated: bool,
    /// Index of the footprint, and number of the pad, drilled.
    pub(crate) footprint: u32,
    pub(crate) pin: &'a str,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Via {
    pub(crate) at: Vec2,
    pub(crate) drill: f64,
    /// Copper layer indices, top first.
    pub(crate) top: u32,
    pub(crate) bottom: u32,
    /// Filled or capped: the bore is solid and is not cut.
    pub(crate) filled: bool,
    pub(crate) machining: Machining,
    /// Annular ring diameter.
    pub(crate) size: f64,
    pub(crate) net: u32,
    pub(crate) unconnected: Unconnected,
    /// Front and back tenting stated on the via; the board's default
    /// applies where absent.
    pub(crate) tented: [Option<bool>; 2],
}

/// Where a pad or via is left off copper layers that nothing connects
/// to, as KiCad's `UNCONNECTED_LAYER_MODE`. The ends are the drill's
/// first and last copper layers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Unconnected {
    #[default]
    KeepAll,
    RemoveAll,
    /// Removed except at the ends.
    KeepEnds,
    /// On the ends alone, connected or not.
    EndsOnly,
}

/// A pad's copper, in board coordinates. The shape sits at `at + offset`
/// (offset rotated with the pad); the hole, if any, sits at `at`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Pad {
    pub(crate) at: Vec2,
    pub(crate) rotation: f64,
    pub(crate) shape: PadShape,
    pub(crate) size: Vec2,
    pub(crate) offset: Vec2,
    /// Copper layers the pad is on, one bit per copper layer index.
    pub(crate) layers: u64,
    /// Copper layers of the whole pad, every padstack shape included.
    pub(crate) span: u64,
    pub(crate) kind: PadKind,
    pub(crate) net: u32,
    pub(crate) has_hole: bool,
    /// Drill size; zero without a hole.
    pub(crate) drill: Vec2,
    /// What a plated through hole does on layers nothing connects to.
    pub(crate) unconnected: Unconnected,
    pub(crate) primitives: std::ops::Range<u32>,
    /// Whether the pad opens the front and back solder mask.
    pub(crate) mask: [bool; 2],
    /// Its own or its footprint's mask margin; the board's applies otherwise.
    pub(crate) mask_margin: Option<f64>,
    pub(crate) paste: [bool; 2],
    /// Its own or its footprint's; the board's applies otherwise.
    pub(crate) paste_margin: Option<f64>,
    pub(crate) paste_ratio: Option<f64>,
    /// Index of the pad's footprint.
    pub(crate) footprint: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PadKind {
    Smd,
    ThroughHole,
    NoPlate,
    Connect,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum PadShape {
    Circle,
    Rect,
    Oval,
    Trapezoid {
        delta: Vec2,
    },
    /// Rounded and optionally chamfered rectangle; ratios are of the
    /// shorter side, corners are top-left, top-right, bottom-left,
    /// bottom-right as KiCad orders them.
    RoundRect {
        round_ratio: f64,
        chamfer_ratio: f64,
        chamfer: [bool; 4],
    },
    Custom {
        anchor_circle: bool,
    },
}

/// A custom pad primitive in pad-local coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Primitive {
    Line {
        a: Vec2,
        b: Vec2,
        width: f64,
    },
    Arc {
        a: Vec2,
        mid: Vec2,
        b: Vec2,
        width: f64,
    },
    Circle {
        center: Vec2,
        radius: f64,
        width: f64,
        filled: bool,
    },
    Rect {
        a: Vec2,
        b: Vec2,
        width: f64,
        filled: bool,
    },
    Poly {
        /// Range into `Board::primitive_points`.
        points: (u32, u32),
        width: f64,
        filled: bool,
    },
    /// A cubic Bezier, stroked.
    Curve {
        control: [Vec2; 4],
        width: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Track {
    pub(crate) a: Vec2,
    /// Arc midpoint; equal to `a` for a straight segment.
    pub(crate) mid: Vec2,
    pub(crate) b: Vec2,
    pub(crate) width: f64,
    pub(crate) layer: u32,
    pub(crate) net: u32,
}

/// One filled zone polygon on one copper layer.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Fill {
    pub(crate) layer: u32,
    pub(crate) net: u32,
    pub(crate) points: std::ops::Range<u32>,
}

/// Material removed around a drill after plating.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Machining {
    pub(crate) front: Option<Mouth>,
    pub(crate) back: Option<Mouth>,
    pub(crate) backdrills: [Option<Backdrill>; 2],
}

/// Post-machining at one face. Sizes are radii; depth is measured from
/// the outer copper surface, as KiCad does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Mouth {
    Counterbore {
        r: f64,
        depth: f64,
    },
    /// `depth` of `None` runs the cone to its apex.
    Countersink {
        r: f64,
        depth: Option<f64>,
        half_angle: f64,
    },
}

/// A larger drill from one outer copper layer down through `end`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Backdrill {
    pub(crate) r: f64,
    pub(crate) start: u32,
    pub(crate) end: u32,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum RawEdge {
    Line { a: Vec2, b: Vec2 },
    Arc { a: Vec2, mid: Vec2, b: Vec2 },
    Circle { center: Vec2, radius: f64 },
}

pub(crate) struct Embedded<'a> {
    pub(crate) name: &'a str,
    /// Base64 text as written, whitespace included.
    pub(crate) data: &'a [u8],
    /// Whether the file is a font rather than a model.
    pub(crate) font: bool,
}

pub(crate) const DEFAULT_THICKNESS: f64 = 1.6;
pub(crate) const COPPER_ROLES: &[&str] = &["signal", "power", "mixed", "jumper", "ground"];
/// First file format version carrying via fill, cap and cover state.
const VIA_PROTECTION_VERSION: u32 = 20250228;
const DEFAULT_COPPER_THICKNESS: f64 = 0.035;
const DEFAULT_MASK_THICKNESS: f64 = 0.01;
/// KiCad's dashed-line ratios, from ISO 128-2.
const DEFAULT_DASH_RATIO: f64 = 12.0;
const DEFAULT_GAP_RATIO: f64 = 3.0;
const DEFAULT_MASK_COLOR: [f64; 3] = [0.08, 0.2, 0.14];
/// KiCad's board core, the body's colour when the mask is a layer of its own.
pub const DEFAULT_CORE_COLOR: [f64; 3] = [0.42, 0.45, 0.29];
const MASK_DARKEN: f64 = 0.2;

/// Z extents derived from the stackup the way KiCad's exporter derives
/// them: `z = 0` is the bottom of the lowest dielectric, whichever body is
/// drawn, so copper and models keep their heights in both.
pub(crate) struct Physical {
    /// Top of the dielectrics plus inner copper, KiCad's body `[0, core_top]`.
    pub(crate) core_top: f64,
    /// `(bottom, top)` of a body that also takes in the outer copper and
    /// mask, so it is as thick as the board is made; only when no copper
    /// is drawn.
    pub(crate) full: Option<(f64, f64)>,
    /// `(z_min, z_max)` of each copper layer, top first.
    pub(crate) copper_z: Vec<(f64, f64)>,
}

impl Physical {
    /// `(bottom, top)` of the outer copper surfaces, where machining depths
    /// are measured from.
    /// They are where the copper prisms end, so a single copper layer is
    /// one foil, not one on each side. A lone foil sits below the core,
    /// leaving the core's top as the front surface.
    pub(crate) fn copper_surface(&self) -> (f64, f64) {
        match self.copper_z[..] {
            [(bottom, _)] => (bottom, self.core_top),
            [(_, top), .., (bottom, _)] => (bottom, top),
            [] => (0.0, self.core_top),
        }
    }

    /// `(bottom, top)` of the body solid.
    pub(crate) fn body(&self) -> (f64, f64) {
        self.full.unwrap_or((0.0, self.core_top))
    }

    /// `(bottom, top)` of the board's outer faces: models sit on them and
    /// the mask, paste and silkscreen faces are drawn just outside them.
    pub(crate) fn surface(&self) -> (f64, f64) {
        if self.full.is_some() {
            self.body()
        } else {
            // The copper is outside the core except on a board whose core
            // fell back to the stated thickness; never sit inside it.
            let (bottom, top) = self.copper_surface();
            (bottom.min(0.0), top.max(self.core_top))
        }
    }
}

impl<'a> Board<'a> {
    /// Parse a `.kicad_pcb` board, or a standalone `.kicad_mod` footprint
    /// (`(footprint ...)` or legacy KiCad 5 `(module ...)`), which is placed
    /// at the origin of a minimal two-layer board of the default thickness.
    /// Standalone footprints have no `Edge.Cuts` outline; [`Scene::build`](crate::scene::Scene::build)
    /// renders their pads, drills, silkscreen, paste and models directly unless
    /// [`OutlinePolicy::Synthesize`](crate::OutlinePolicy::Synthesize) requests
    /// a synthesized board body.
    pub fn parse(src: &'a [u8]) -> Result<Self, Error> {
        Self::parse_with(src, true, true)
    }

    /// Whether this board was synthesized from a standalone `.kicad_mod`
    /// footprint rather than a `.kicad_pcb` board file.
    pub fn is_standalone_footprint(&self) -> bool {
        self.standalone_footprint
    }

    /// All footprints, including those without a model, in board order and
    /// in the default export frame (millimetres, y up).
    pub fn footprint_placements(
        &self,
    ) -> impl Iterator<Item = (Cow<'_, str>, [f64; 2], crate::Side)> {
        let frame = crate::outline::Frame { origin: Vec2::ZERO };
        self.footprints.iter().map(move |fp| {
            let side = if fp.back {
                crate::Side::Back
            } else {
                crate::Side::Front
            };
            (unescape(fp.reference), frame.point(fp.at).to_array(), side)
        })
    }

    /// One footprint's 3D models, in declaration order.
    pub fn footprint_models(&self, footprint: usize) -> impl Iterator<Item = FootprintModel> {
        let fp = &self.footprints[footprint];
        let range = fp.models.start as usize..fp.models.end as usize;
        self.models[range].iter().map(move |model| FootprintModel {
            file: self.model_file(fp, model.path()),
            hidden: model.hidden,
            offset_mm: model.offset.to_array(),
            rotate_deg: model.rotate.to_array(),
            scale: model.scale.to_array(),
        })
    }

    /// Copper layer names from top (`F.Cu`) to bottom (`B.Cu`).
    pub fn copper_layers(&self) -> &[&str] {
        &self.copper_layers
    }

    /// Parse a board; with `copper` false, pad copper, tracks and copper zone
    /// fills are skipped, which is a fifth of the parse time on large
    /// boards and all an export without copper needs; with `graphics`
    /// false, silkscreen, mask and paste graphics and text are skipped.
    pub fn parse_with(src: &'a [u8], copper: bool, graphics: bool) -> Result<Self, Error> {
        std::str::from_utf8(src).map_err(|_| Error::Utf8)?;
        let src = src.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(src);
        let mut p = Parser::new(src);
        let mut board = Board {
            version: 0,
            standalone_footprint: false,
            thickness: DEFAULT_THICKNESS,
            copper_layers: Vec::new(),
            copper_layer_roles: Vec::new(),
            stackup: None,
            authored_stackup: None,
            aux_origin: Vec2::ZERO,
            grid_origin: Vec2::ZERO,
            fill_vias: false,
            cap_vias: false,
            footprints: Vec::new(),
            models: Vec::new(),
            holes: Vec::new(),
            vias: Vec::new(),
            edges: Vec::new(),
            embedded: Vec::new(),
            board_files: Vec::new(),
            title_block: Vec::new(),
            pads: Vec::new(),
            primitives: Vec::new(),
            primitive_points: Vec::new(),
            tracks: Vec::new(),
            fills: Vec::new(),
            fill_points: Vec::new(),
            shapes: Vec::new(),
            shape_points: Vec::new(),
            texts: Vec::new(),
            mask_expansion: 0.0,
            paste_margin: 0.0,
            paste_ratio: 0.0,
            dash_ratio: DEFAULT_DASH_RATIO,
            gap_ratio: DEFAULT_GAP_RATIO,
            tent: [false; 2],
            nets: std::collections::HashMap::new(),
            net_codes: std::collections::HashMap::new(),
        };
        let mut scratch = FootprintScratch {
            copper,
            graphics,
            ..FootprintScratch::default()
        };

        match p.open()? {
            Some("kicad_pcb") => {}
            // A `.kicad_mod` footprint (`(footprint ...)` or legacy KiCad 5
            // `(module ...)`): alone at the origin of a two-layer board, as
            // KiCad's footprint editor shows it.
            Some(root @ ("footprint" | "module")) => {
                board.standalone_footprint = true;
                board.copper_layers = vec!["F.Cu", "B.Cu"];
                board.copper_layer_roles = vec![Some("signal"), Some("signal")];
                scratch.legacy = root == "module";
                board.parse_footprint(&mut p, &mut scratch)?;
                if !p.at_end() {
                    return Err(Error::Syntax("trailing data after footprint"));
                }
                return Ok(board);
            }
            _ => return Err(Error::Syntax("expected kicad_pcb, footprint, or module")),
        }
        while let Some(name) = p.open()? {
            match name {
                "version" => {
                    board.version = p.atom()?.and_then(|v| v.parse().ok()).unwrap_or(0);
                    p.skip()?;
                }
                "general" => board.parse_general(&mut p)?,
                "layers" => board.parse_layers(&mut p)?,
                "setup" => board.parse_setup(&mut p)?,
                "footprint" | "module" => {
                    scratch.legacy = name == "module";
                    board.parse_footprint(&mut p, &mut scratch)?;
                }
                "via" => board.parse_via(&mut p)?,
                "net" => {
                    let code = p.atom()?.and_then(|c| c.parse().ok());
                    if let (Some(code), Some(name)) = (code, p.atom()?) {
                        board.net_codes.insert(code, name);
                    }
                    p.skip()?;
                }
                "segment" | "arc" if copper => board.parse_track(&mut p, name == "arc")?,
                "zone" if copper || graphics => board.parse_zone(&mut p, copper)?,
                "embedded_files" => {
                    let start = board.embedded.len();
                    board.parse_embedded_files(&mut p)?;
                    board.board_files.extend(start..board.embedded.len());
                }
                "title_block" if graphics => board.parse_title_block(&mut p)?,
                "gr_text" if graphics => {
                    let value = p.atom()?.unwrap_or("");
                    board.texts.extend(parse_text(&mut p, value, false)?);
                }
                "gr_text_box" if graphics => {
                    let (shapes, points) = (&mut board.shapes, &mut board.shape_points);
                    parse_text_box(&mut p, 0.0, &mut board.texts, shapes, points)?;
                }
                _ => {
                    let mut shapes = (graphics || copper)
                        .then_some((&mut board.shapes, &mut board.shape_points));
                    if let Some(net) = parse_graphic(
                        &mut p,
                        name,
                        "gr_",
                        false,
                        &board.copper_layers,
                        &mut board.edges,
                        &mut shapes,
                    )? && copper
                    {
                        let id = board.net_id(board.net_name(net));
                        board.shapes.last_mut().unwrap().net = id;
                    }
                }
            }
        }
        if !p.at_end() {
            return Err(Error::Syntax("trailing data after board"));
        }
        Ok(board)
    }

    /// The title block as the text variables KiCad derives from it.
    fn parse_title_block(&mut self, p: &mut Parser<'a>) -> Result<(), Error> {
        while let Some(name) = p.open()? {
            let key = match name {
                "title" => "TITLE".to_owned(),
                "date" => "ISSUE_DATE".to_owned(),
                "rev" => "REVISION".to_owned(),
                "company" => "COMPANY".to_owned(),
                "comment" => format!("COMMENT{}", p.atom()?.unwrap_or("")),
                _ => {
                    p.skip()?;
                    continue;
                }
            };
            let value = unescape(p.atom()?.unwrap_or("")).into_owned();
            self.title_block.push((key, value));
            p.skip()?;
        }
        Ok(())
    }

    fn parse_general(&mut self, p: &mut Parser<'a>) -> Result<(), Error> {
        while let Some(name) = p.open()? {
            if name == "thickness" {
                self.thickness = p.f64("board thickness")?;
            }
            p.skip()?;
        }
        Ok(())
    }

    fn parse_layers(&mut self, p: &mut Parser<'a>) -> Result<(), Error> {
        while p.open()?.is_some() {
            if let Some(layer) = p.atom()? {
                let role = p.atom()?;
                // Older boards name copper layers freely, e.g. Top and Bottom.
                if layer.ends_with(".Cu") || role.is_some_and(|r| COPPER_ROLES.contains(&r)) {
                    self.copper_layers.push(layer);
                    self.copper_layer_roles.push(role);
                }
            }
            p.skip()?;
        }
        Ok(())
    }

    fn parse_setup(&mut self, p: &mut Parser<'a>) -> Result<(), Error> {
        while let Some(name) = p.open()? {
            match name {
                "stackup" => self.parse_stackup(p)?,
                "aux_axis_origin" => {
                    self.aux_origin = p.xy("aux_axis_origin")?;
                    p.skip()?;
                }
                "grid_origin" => {
                    self.grid_origin = p.xy("grid_origin")?;
                    p.skip()?;
                }
                "filling" => {
                    self.fill_vias = p.atom()? == Some("yes");
                    p.skip()?;
                }
                "capping" => {
                    self.cap_vias = p.atom()? == Some("yes");
                    p.skip()?;
                }
                "pad_to_mask_clearance" => {
                    self.mask_expansion = p.f64("pad_to_mask_clearance")?;
                    p.skip()?;
                }
                "pad_to_paste_clearance" => {
                    self.paste_margin = p.f64("pad_to_paste_clearance")?;
                    p.skip()?;
                }
                "pad_to_paste_clearance_ratio" => {
                    self.paste_ratio = p.f64("pad_to_paste_clearance_ratio")?;
                    p.skip()?;
                }
                "tenting" => {
                    let [front, back] = parse_front_back(p)?;
                    self.tent = [front.unwrap_or(false), back.unwrap_or(false)];
                }
                "pcbplotparams" => {
                    while let Some(param) = p.open()? {
                        match param {
                            "dashed_line_dash_ratio" => {
                                self.dash_ratio = p.f64("dashed_line_dash_ratio")?
                            }
                            "dashed_line_gap_ratio" => {
                                self.gap_ratio = p.f64("dashed_line_gap_ratio")?
                            }
                            _ => {}
                        }
                        p.skip()?;
                    }
                }
                _ => p.skip()?,
            }
        }
        Ok(())
    }

    fn parse_stackup(&mut self, p: &mut Parser<'a>) -> Result<(), Error> {
        let mut stackup = Stackup {
            layers: Vec::new(),
            mask_thickness: [0.0; 2],
            front_mask_color: None,
            back_mask_color: None,
            front_silk_color: None,
            back_silk_color: None,
            core_color: None,
            finish_color: None,
        };
        let mut authored = AuthoredStackup::default();
        while let Some(name) = p.open()? {
            match name {
                "copper_finish" => {
                    let finish = p.atom()?.map(unescape);
                    stackup.finish_color = finish.as_deref().and_then(finish_color);
                    authored.copper_finish = finish;
                    p.skip()?;
                }
                "dielectric_constraints" => {
                    authored.dielectric_constraints = parse_yes_no(p.atom()?);
                    p.skip()?;
                }
                "edge_connector" => {
                    authored.edge_connector = p.atom()?.map(unescape);
                    p.skip()?;
                }
                "castellated_pads" => {
                    authored.castellated_pads = parse_yes_no(p.atom()?).unwrap_or(true);
                    p.skip()?;
                }
                "edge_plating" => {
                    authored.edge_plating = parse_yes_no(p.atom()?).unwrap_or(true);
                    p.skip()?;
                }
                "layer" => {
                    let Some(first) = p.atom()? else {
                        p.skip()?;
                        continue;
                    };
                    let layer_name = if first == "dielectric" {
                        match p.atom()? {
                            Some(num) => Cow::Owned(format!("dielectric {num}")),
                            None => Cow::Borrowed(first),
                        }
                    } else {
                        unescape(first)
                    };
                    let is_dielectric = is_dielectric_name(&layer_name);
                    let new_sublayer = |sublayer_index| AuthoredStackupLayer {
                        name: layer_name.clone(),
                        sublayer_index,
                        ..Default::default()
                    };
                    let mut sublayers = vec![new_sublayer(0)];
                    while let Some(item) = p.next_item()? {
                        match item {
                            Item::Atom("addsublayer") if is_dielectric => {
                                sublayers.push(new_sublayer(sublayers.len()));
                            }
                            Item::Atom(_) => {}
                            Item::Open("addsublayer") if is_dielectric => {
                                p.skip()?;
                                sublayers.push(new_sublayer(sublayers.len()));
                            }
                            Item::Open(field) => {
                                let cur = sublayers.last_mut().unwrap();
                                match field {
                                    "type" => cur.layer_type = p.atom()?.map(unescape),
                                    "thickness" => {
                                        cur.thickness = Some(p.f64("stackup thickness")?)
                                    }
                                    "color" => cur.color = p.atom()?.map(unescape),
                                    "material" => cur.material = p.atom()?.map(unescape),
                                    "epsilon_r" => {
                                        cur.epsilon_r = Some(p.f64("stackup epsilon_r")?)
                                    }
                                    "loss_tangent" => {
                                        cur.loss_tangent = Some(p.f64("stackup loss_tangent")?)
                                    }
                                    _ => {}
                                }
                                p.skip()?;
                            }
                        }
                    }
                    while sublayers.len() > 1
                        && sublayers
                            .last()
                            .is_some_and(AuthoredStackupLayer::has_no_props)
                    {
                        sublayers.pop();
                    }
                    for sub in sublayers {
                        let layer_type = sub.layer_type.as_deref().unwrap_or("");
                        if layer_type == "copper" {
                            stackup.layers.push(StackLayer {
                                copper: true,
                                thickness: sub.thickness.unwrap_or(0.0),
                            });
                        } else if matches!(layer_type, "core" | "prepreg") || is_dielectric {
                            stackup.layers.push(StackLayer {
                                copper: false,
                                thickness: sub.thickness.unwrap_or(0.0),
                            });
                            if layer_type == "core"
                                && let Some(c) = sub.color.as_deref().and_then(mask_color)
                            {
                                stackup.core_color = Some(c);
                            }
                        } else if let Some(slot) = match layer_name.as_ref() {
                            "F.Mask" => Some(&mut stackup.front_mask_color),
                            "B.Mask" => Some(&mut stackup.back_mask_color),
                            "F.SilkS" => Some(&mut stackup.front_silk_color),
                            "B.SilkS" => Some(&mut stackup.back_silk_color),
                            _ => None,
                        } {
                            *slot = sub.color.as_deref().and_then(mask_color);
                        }
                        if let Some(side) =
                            ["F.Mask", "B.Mask"].iter().position(|&n| n == layer_name)
                        {
                            stackup.mask_thickness[side] = sub.thickness.unwrap_or(0.0);
                        }
                        authored.layers.push(sub);
                    }
                }
                _ => p.skip()?,
            }
        }
        if stackup.layers.iter().any(|l| l.copper) {
            self.stackup = Some(stackup);
        }
        self.authored_stackup = Some(authored);
        Ok(())
    }

    fn parse_footprint(
        &mut self,
        p: &mut Parser<'a>,
        scratch: &mut FootprintScratch<'a>,
    ) -> Result<(), Error> {
        let lib_id = p.atom()?.map(unescape).unwrap_or(Cow::Borrowed(""));
        let mut fp = Footprint {
            reference: "",
            lib_id,
            value: Cow::Borrowed(""),
            uuid: "",
            kicad_path: None,
            description: None,
            properties: Vec::new(),
            at: Vec2::ZERO,
            rotation: 0.0,
            back: false,
            dnp: false,
            mount: Mount::Unspecified,
            has_tht_pad: false,
            exclude_from_bom: false,
            exclude_from_pos: false,
            board_only: false,
            nets: Vec::new(),
            extent: None,
            models: self.models.len() as u32..self.models.len() as u32,
            embedded: self.embedded.len()..self.embedded.len(),
        };
        scratch.holes.clear();
        scratch.edges.clear();
        scratch.pads.clear();
        scratch.shapes.clear();
        scratch.shape_points.clear();
        scratch.texts.clear();
        scratch.value = Cow::Borrowed("");
        let mut mask_margin = None;
        let mut paste_margin = None;
        let mut paste_ratio = None;
        let mut virtual_attr = false;

        while let Some(name) = p.open()? {
            match name {
                "version" if self.standalone_footprint => {
                    self.version = p.atom()?.and_then(|v| v.parse().ok()).unwrap_or(0);
                    p.skip()?;
                }
                "at" => {
                    fp.at = p.xy("footprint at")?;
                    fp.rotation = p.f64_or(0.0)?;
                    p.skip()?;
                }
                "layer" => {
                    fp.back = p.atom()?.is_some_and(|l| {
                        l.starts_with("B.")
                            || (self.copper_layers.len() > 1
                                && self.copper_layers.last() == Some(&l))
                    });
                    p.skip()?;
                }
                "uuid" | "tstamp" => {
                    fp.uuid = p.atom()?.unwrap_or("");
                    p.skip()?;
                }
                "descr" => {
                    fp.description = p.atom()?.filter(|s| !s.is_empty()).map(unescape);
                    p.skip()?;
                }
                "path" => {
                    fp.kicad_path = p.atom()?.filter(|s| !s.is_empty()).map(unescape);
                    p.skip()?;
                }
                "attr" => {
                    while let Some(a) = p.atom()? {
                        match a {
                            "smd" => fp.mount = Mount::Smd,
                            "through_hole" => fp.mount = Mount::ThroughHole,
                            "dnp" => fp.dnp = true,
                            "exclude_from_bom" => fp.exclude_from_bom = true,
                            "exclude_from_pos_files" => fp.exclude_from_pos = true,
                            "board_only" => fp.board_only = true,
                            "virtual" => {
                                fp.exclude_from_bom = true;
                                fp.exclude_from_pos = true;
                                virtual_attr = true;
                            }
                            _ => {}
                        }
                    }
                    p.skip()?;
                }
                "property" => {
                    let key = p.atom()?;
                    let value = p.atom()?.unwrap_or("");
                    match key {
                        Some("Reference") => fp.reference = value,
                        Some("Value") => scratch.value = unescape(value),
                        Some(k) => fp.properties.push((unescape(k), unescape(value))),
                        None => {}
                    }
                    if scratch.graphics {
                        scratch.texts.extend(parse_text(p, value, true)?);
                    } else {
                        p.skip()?;
                    }
                }
                "fp_text" => {
                    let kind = p.atom()?;
                    let value = p.atom()?.unwrap_or("");
                    if kind == Some("reference") && fp.reference.is_empty() {
                        fp.reference = value;
                    }
                    if kind == Some("value") && scratch.value.is_empty() {
                        scratch.value = unescape(value);
                    }
                    if scratch.graphics {
                        scratch.texts.extend(parse_text(p, value, true)?);
                    } else {
                        p.skip()?;
                    }
                }
                "fp_text_box" if scratch.graphics => {
                    let (shapes, points) = (&mut scratch.shapes, &mut scratch.shape_points);
                    parse_text_box(p, fp.rotation, &mut scratch.texts, shapes, points)?;
                }
                "solder_mask_margin" => {
                    mask_margin = Some(p.f64("solder_mask_margin")?);
                    p.skip()?;
                }
                "solder_paste_margin" => {
                    paste_margin = Some(p.f64("solder_paste_margin")?);
                    p.skip()?;
                }
                "solder_paste_ratio" => {
                    paste_ratio = Some(p.f64("solder_paste_ratio")?);
                    p.skip()?;
                }
                "pad" => {
                    let (hole, pads, net) = parse_pad(
                        p,
                        fp.rotation,
                        scratch.legacy,
                        &self.copper_layers,
                        &mut self.primitives,
                        &mut self.primitive_points,
                    )?;
                    let net_name = self.net_name(net).filter(|n| !n.is_empty());
                    let net = match pads.first() {
                        Some(pad) if scratch.copper && pad.kind != PadKind::NoPlate => {
                            self.net_id(net_name)
                        }
                        _ => 0,
                    };
                    if let Some(mut hole) = hole {
                        hole.net = net;
                        hole.footprint = self.footprints.len() as u32;
                        scratch.holes.push(hole);
                    }
                    if !pads.is_empty()
                        && let Some(net) = net_name
                        && !fp.nets.contains(&net)
                    {
                        fp.nets.push(net);
                    }
                    let last_bit = 1u64 << self.copper_layers.len().saturating_sub(1).min(63);
                    for pad in &pads {
                        grow_extent(
                            &mut fp.extent,
                            pad,
                            fp.rotation,
                            &self.primitives,
                            &self.primitive_points,
                        );
                        if pad.kind == PadKind::ThroughHole
                            || (self.copper_layers.len() > 1
                                && pad.layers & 1 != 0
                                && pad.layers & last_bit != 0)
                        {
                            fp.has_tht_pad = true;
                        }
                    }
                    // Pads are copper, and also what opens the mask.
                    if scratch.copper || scratch.graphics {
                        scratch
                            .pads
                            .extend(pads.into_iter().map(|pad| Pad { net, ..pad }));
                    }
                }
                "model" => {
                    if let Some(model) = parse_model(p)? {
                        self.models.push(model);
                    }
                }
                "embedded_files" => self.parse_embedded_files(p)?,
                _ => {
                    let mut shapes = (scratch.graphics || scratch.copper)
                        .then_some((&mut scratch.shapes, &mut scratch.shape_points));
                    if let Some(net) = parse_graphic(
                        p,
                        name,
                        "fp_",
                        scratch.legacy,
                        &self.copper_layers,
                        &mut scratch.edges,
                        &mut shapes,
                    )? && scratch.copper
                    {
                        let id = self.net_id(self.net_name(net));
                        scratch.shapes.last_mut().unwrap().net = id;
                    }
                }
            }
        }

        if scratch.legacy && fp.mount == Mount::Unspecified && !virtual_attr {
            fp.mount = Mount::ThroughHole;
        }
        if self.standalone_footprint {
            fp.at = Vec2::ZERO;
        }
        let place = |local: Vec2| fp.at + rotate_kicad(local, fp.rotation);
        let base = self.shape_points.len() as u32;
        self.shape_points
            .extend(scratch.shape_points.iter().map(|p| place(*p)));
        for shape in &scratch.shapes {
            let kind = match shape.kind {
                ShapeKind::Line { a, b } => ShapeKind::Line {
                    a: place(a),
                    b: place(b),
                },
                ShapeKind::Arc { a, mid, b } => ShapeKind::Arc {
                    a: place(a),
                    mid: place(mid),
                    b: place(b),
                },
                ShapeKind::Circle { center, end } => ShapeKind::Circle {
                    center: place(center),
                    end: place(end),
                },
                ShapeKind::Poly { points, closed } => ShapeKind::Poly {
                    points: (points.0 + base, points.1 + base),
                    closed,
                },
            };
            self.shapes.push(Shape {
                kind,
                dnp: fp.dnp,
                ..*shape
            });
        }
        for text in &scratch.texts {
            let mut content = text
                .text
                .replace("${REFERENCE}", fp.reference)
                .replace("${VALUE}", &scratch.value);
            if scratch.legacy {
                content = content
                    .replace("%R", fp.reference)
                    .replace("%V", &scratch.value);
            }
            let knockout = match text.knockout {
                Knockout::Frame((a, b)) => Knockout::Frame((a + base, b + base)),
                other => other,
            };
            self.texts.push(Text {
                text: content,
                at: place(text.at),
                knockout,
                dnp: fp.dnp,
                ..text.clone()
            });
        }
        for hole in &scratch.holes {
            self.holes.push(Hole {
                a: place(hole.a),
                b: place(hole.b),
                ..*hole
            });
        }
        for edge in &scratch.edges {
            self.edges.push(match *edge {
                RawEdge::Line { a, b } => RawEdge::Line {
                    a: place(a),
                    b: place(b),
                },
                RawEdge::Arc { a, mid, b } => RawEdge::Arc {
                    a: place(a),
                    mid: place(mid),
                    b: place(b),
                },
                RawEdge::Circle { center, radius } => RawEdge::Circle {
                    center: place(center),
                    radius,
                },
            });
        }
        for pad in &scratch.pads {
            self.pads.push(Pad {
                at: place(pad.at),
                mask_margin: pad.mask_margin.or(mask_margin),
                paste_margin: pad.paste_margin.or(paste_margin),
                paste_ratio: pad.paste_ratio.or(paste_ratio),
                footprint: self.footprints.len() as u32,
                ..pad.clone()
            });
        }
        fp.models.end = self.models.len() as u32;
        fp.embedded.end = self.embedded.len();
        fp.value = std::mem::take(&mut scratch.value);
        self.footprints.push(fp);
        Ok(())
    }

    fn parse_via(&mut self, p: &mut Parser<'a>) -> Result<(), Error> {
        let mut via = Via {
            at: Vec2::ZERO,
            drill: 0.0,
            top: 0,
            bottom: self.copper_layers.len().saturating_sub(1) as u32,
            filled: false,
            machining: Machining::default(),
            size: 0.0,
            net: 0,
            unconnected: Unconnected::KeepAll,
            tented: [None; 2],
        };
        let mut placed = false;
        let mut filling = None;
        let mut capping = None;
        while let Some(name) = p.open()? {
            match name {
                "at" => {
                    via.at = p.xy("via at")?;
                    placed = true;
                }
                "drill" => via.drill = p.f64("via drill")?.abs(),
                "size" => via.size = p.f64("via size")?.abs(),
                "net" => via.net = self.net_id(self.net_name(net_atoms(p)?)),
                // As KiCad reads them: each flag sets the mode when yes
                // and is ignored when no.
                "remove_unused_layers" | "keep_end_layers" | "start_end_only" => {
                    if p.atom()? != Some("no") {
                        via.unconnected = match name {
                            "remove_unused_layers" => Unconnected::RemoveAll,
                            "keep_end_layers" => Unconnected::KeepEnds,
                            _ => Unconnected::EndsOnly,
                        };
                    }
                }
                "layers" => {
                    let top = p.atom()?;
                    let bottom = p.atom()?;
                    match (self.copper_index(top), self.copper_index(bottom)) {
                        (Some(a), Some(b)) => {
                            via.top = a.min(b);
                            via.bottom = a.max(b);
                        }
                        _ => return Err(Error::Syntax("via references an unknown copper layer")),
                    }
                }
                "filling" => filling = parse_yes_no(p.atom()?),
                "capping" => capping = parse_yes_no(p.atom()?),
                "tenting" => {
                    via.tented = parse_front_back(p)?;
                    continue;
                }
                _ => {
                    if parse_machining(p, name, &self.copper_layers, &mut via.machining)? {
                        continue;
                    }
                }
            }
            p.skip()?;
        }
        // Files older than the via protection format default to unfilled
        // rather than inheriting the board setting, as KiCad reads them.
        let legacy = self.version < VIA_PROTECTION_VERSION;
        let default_fill = !legacy && self.fill_vias;
        let default_cap = !legacy && self.cap_vias;
        via.filled = filling.unwrap_or(default_fill) || capping.unwrap_or(default_cap);
        if placed && via.drill > 0.0 {
            self.vias.push(via);
        }
        Ok(())
    }

    fn parse_track(&mut self, p: &mut Parser<'a>, arc: bool) -> Result<(), Error> {
        let mut track = Track {
            a: Vec2::ZERO,
            mid: Vec2::ZERO,
            b: Vec2::ZERO,
            width: 0.0,
            layer: u32::MAX,
            net: 0,
        };
        let mut has_mid = false;
        while let Some(name) = p.open()? {
            match name {
                "start" => track.a = p.xy("track start")?,
                "mid" => {
                    track.mid = p.xy("track mid")?;
                    has_mid = true;
                }
                "end" => track.b = p.xy("track end")?,
                "width" => track.width = p.f64("track width")?,
                "layer" => track.layer = self.copper_index(p.atom()?).unwrap_or(u32::MAX),
                "net" => track.net = self.net_id(self.net_name(net_atoms(p)?)),
                _ => {}
            }
            p.skip()?;
        }
        if !arc || !has_mid {
            track.mid = track.a;
        }
        if track.layer != u32::MAX && track.width > 0.0 {
            self.tracks.push(track);
        }
        Ok(())
    }

    /// A zone's fills: `fills` on copper, filled polygons in `shapes` on the
    /// silkscreen, mask and paste layers.
    fn parse_zone(&mut self, p: &mut Parser<'a>, copper: bool) -> Result<(), Error> {
        let mut net = 0;
        while let Some(name) = p.open()? {
            match name {
                "net" => {
                    net = self.net_id(self.net_name(net_atoms(p)?));
                    p.skip()?;
                }
                "filled_polygon" => {
                    let mut layer = None;
                    let mut corners = Vec::new();
                    while let Some(field) = p.open()? {
                        match field {
                            "layer" => {
                                layer = p
                                    .atom()?
                                    .and_then(|l| Tech::of_layer(l, &self.copper_layers));
                            }
                            // Copper fills are most of a large board's points.
                            "pts" if copper || !matches!(layer, Some(Tech::Copper(_))) => {
                                let mut pts = Vec::new();
                                parse_pts(p, &mut pts)?;
                                flatten_pts(&pts, &mut corners);
                                continue;
                            }
                            _ => {}
                        }
                        p.skip()?;
                    }
                    let Some(layer) = layer.filter(|_| corners.len() >= 3) else {
                        continue;
                    };
                    if let Tech::Copper(layer) = layer {
                        let start = self.fill_points.len() as u32;
                        self.fill_points.extend(corners);
                        self.fills.push(Fill {
                            layer: layer.into(),
                            net,
                            points: start..self.fill_points.len() as u32,
                        });
                    } else {
                        let start = self.shape_points.len() as u32;
                        self.shape_points.extend(corners);
                        self.shapes.push(Shape {
                            layer,
                            kind: ShapeKind::Poly {
                                points: (start, self.shape_points.len() as u32),
                                closed: true,
                            },
                            width: 0.0,
                            style: LineStyle::Solid,
                            filled: true,
                            net: 0,
                            dnp: false,
                        });
                    }
                }
                _ => p.skip()?,
            }
        }
        Ok(())
    }

    /// The net a `(net ...)` list names, as KiCad reads it. KiCad 10
    /// writes the name alone, so `(net "0")` is the net named 0. Older
    /// files declare every net at the top and write its number, and pads
    /// add the name: a pad whose name disagrees with the number is on no
    /// net, and an undeclared number leaves only the pad's name. Number 0
    /// is declared as the empty name, which is no net.
    fn net_name(&self, (code, name): NetAtoms<'a>) -> Option<&'a str> {
        match code.and_then(|code| self.net_codes.get(&code.parse().ok()?)) {
            Some(&declared) => name.is_none_or(|n| n == declared).then_some(declared),
            None => name,
        }
    }

    /// Id of the net named `name`; no name or an empty one is net 0.
    fn net_id(&mut self, name: Option<&'a str>) -> u32 {
        match name {
            None | Some("") => 0,
            Some(name) => {
                let next = self.nets.len() as u32 + 1;
                *self.nets.entry(name).or_insert(next)
            }
        }
    }

    fn copper_index(&self, layer: Option<&str>) -> Option<u32> {
        copper_layer_index(&self.copper_layers, layer?).map(|i| i as u32)
    }

    fn parse_embedded_files(&mut self, p: &mut Parser<'a>) -> Result<(), Error> {
        while let Some(name) = p.open()? {
            if name != "file" {
                p.skip()?;
                continue;
            }
            let mut file_name = None;
            let mut data = None;
            let mut font = false;
            while let Some(field) = p.open()? {
                match field {
                    "name" => file_name = p.atom()?,
                    "type" => font = p.atom()? == Some("font"),
                    "data" => data = p.bar()?,
                    _ => {}
                }
                p.skip()?;
            }
            if let (Some(name), Some(data)) = (file_name, data) {
                self.embedded.push(Embedded { name, data, font });
            }
        }
        Ok(())
    }

    /// Copper and dielectric layers, top to bottom, from the stackup or
    /// KiCad's default construction for boards without one.
    fn physical_layers(&self) -> Vec<StackLayer> {
        if let Some(stackup) = &self.stackup {
            return stackup.layers.clone();
        }
        let copper_count = self.copper_layers.len().max(2);
        let dielectric = (self.thickness
            - DEFAULT_COPPER_THICKNESS * copper_count as f64
            - DEFAULT_MASK_THICKNESS * 2.0)
            / (copper_count - 1) as f64;
        let mut layers = Vec::with_capacity(copper_count * 2 - 1);
        for i in 0..copper_count {
            if i > 0 {
                layers.push(StackLayer {
                    copper: false,
                    thickness: dielectric,
                });
            }
            layers.push(StackLayer {
                copper: true,
                thickness: DEFAULT_COPPER_THICKNESS,
            });
        }
        layers
    }

    /// The title block's fields and the project's `extra` variables, for
    /// `${NAME}` in text.
    pub(crate) fn text_variables(&self, extra: &[(String, String)]) -> Vec<(String, String)> {
        self.title_block.iter().chain(extra).cloned().collect()
    }

    /// The board's z extents. `full_body` makes the body the whole
    /// manufactured thickness; see [`Physical::full`].
    pub(crate) fn physical(&self, full_body: bool) -> Physical {
        let layers = self.physical_layers();
        let copper_count = layers.iter().filter(|l| l.copper).count();
        let mut copper_z = Vec::with_capacity(copper_count);
        // Walk bottom-up. Outer copper sits outside the body; inner copper
        // is part of it.
        let mut z = 0.0;
        let mut seen_copper = 0;
        for layer in layers.iter().rev() {
            if layer.copper {
                seen_copper += 1;
                if seen_copper == 1 {
                    copper_z.push((-layer.thickness, 0.0));
                } else if seen_copper == copper_count {
                    copper_z.push((z, z + layer.thickness));
                } else {
                    copper_z.push((z, z + layer.thickness));
                    z += layer.thickness;
                }
            } else {
                z += layer.thickness;
            }
        }
        copper_z.reverse();
        let nominal = if self.thickness > 0.01 {
            self.thickness
        } else {
            DEFAULT_THICKNESS
        };
        let fell_back = z < 0.01;
        let core_top = if fell_back { nominal } else { z };
        // The full body rises from the bottom of the back mask by the
        // stackup's sum, or by the stated thickness when there is no
        // stackup or its core is too thin to use, so a fallback core never
        // has the outer layers added to it a second time.
        let mut physical = Physical {
            core_top,
            full: None,
            copper_z,
        };
        if full_body {
            let mask = self
                .stackup
                .as_ref()
                .map_or([DEFAULT_MASK_THICKNESS; 2], |s| s.mask_thickness);
            let (bottom, top) = physical.copper_surface();
            let bottom = bottom - mask[1];
            let top = if self.stackup.is_none() || fell_back {
                bottom + nominal
            } else {
                top.max(core_top) + mask[0]
            };
            physical.full = Some((bottom, top));
        }
        physical
    }

    /// Board body colour: the front mask colour.
    pub(crate) fn body_color(&self) -> [f64; 3] {
        self.mask_color(true)
    }

    /// The body colour when the mask is exported as its own layer: the
    /// stackup's core colour, or KiCad's default board green.
    pub(crate) fn core_color(&self) -> [f64; 3] {
        self.stackup
            .as_ref()
            .and_then(|s| s.core_color)
            .unwrap_or(DEFAULT_CORE_COLOR)
    }

    /// Solder mask colour of one side, darkened as KiCad darkens it.
    pub(crate) fn mask_color(&self, front: bool) -> [f64; 3] {
        let stackup = self.stackup.as_ref();
        stackup
            .and_then(|s| {
                if front {
                    s.front_mask_color
                } else {
                    s.back_mask_color
                }
            })
            .map(|c| c.map(|v| v * (1.0 - MASK_DARKEN)))
            .unwrap_or(DEFAULT_MASK_COLOR)
    }

    /// sRGB colour of exposed copper: its finish's colour as KiCad's VRML
    /// export draws it, ENIG gold when the stackup names none.
    pub fn copper_color(&self) -> [f64; 3] {
        self.stackup
            .as_ref()
            .and_then(|s| s.finish_color)
            .unwrap_or(ENIG_COLOR)
    }

    /// Silkscreen colour of one side; white unless the stackup says.
    pub(crate) fn silk_color(&self, front: bool) -> [f64; 3] {
        let stackup = self.stackup.as_ref();
        stackup
            .and_then(|s| {
                if front {
                    s.front_silk_color
                } else {
                    s.back_silk_color
                }
            })
            .unwrap_or([1.0; 3])
    }
}

#[derive(Default)]
struct FootprintScratch<'a> {
    copper: bool,
    graphics: bool,
    /// Legacy KiCad 5 `(module ...)` footprint.
    legacy: bool,
    holes: Vec<Hole<'a>>,
    edges: Vec<RawEdge>,
    pads: Vec<Pad>,
    shapes: Vec<Shape>,
    shape_points: Vec<Vec2>,
    texts: Vec<Text>,
    /// The footprint's Value field, for `${VALUE}` in its texts.
    value: Cow<'a, str>,
}

pub(crate) fn linear_to_srgb(v: f64) -> f64 {
    if v <= 0.0031308 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

pub(crate) fn is_dielectric_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("dielectric")
        || name
            .get(..11)
            .is_some_and(|p| p.eq_ignore_ascii_case("dielectric "))
}

const ENIG_COLOR: [f64; 3] = [178.0 / 255.0, 156.0 / 255.0, 0.0];

/// The colour of a KiCad copper finish, as its VRML export draws it.
fn finish_color(name: &str) -> Option<[f64; 3]> {
    let rgb: [u8; 3] = match name {
        "ENIG" | "ENEPIG" | "Immersion gold" | "Hard gold" => return Some(ENIG_COLOR),
        "HAL SnPb" | "HAL lead-free" | "HASL" | "HASL Lead-free" | "Immersion tin"
        | "Immersion nickel" => [160, 160, 160],
        "Immersion silver" => [213, 213, 213],
        "OSP" | "HT_OSP" => [184, 115, 50],
        _ => return None,
    };
    Some(rgb.map(|c| c as f64 / 255.0))
}

fn mask_color(name: &str) -> Option<[f64; 3]> {
    if let Some(hex) = name.strip_prefix('#') {
        if hex.len() < 6 {
            return None;
        }
        let channel = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
        return Some([channel(0)?, channel(2)?, channel(4)?].map(|c| c as f64 / 255.0));
    }
    let rgb: [u8; 3] = match name {
        "Green" => [20, 51, 36],
        "Red" => [181, 19, 21],
        "Blue" => [2, 59, 162],
        "Purple" => [32, 2, 53],
        "Black" => [11, 11, 11],
        "White" => [245, 245, 245],
        "Yellow" => [194, 195, 0],
        "User defined" => [128, 128, 128],
        _ => return None,
    };
    Some(rgb.map(|c| c as f64 / 255.0))
}

/// A pad's copper shape: the pad's own, or one padstack layer's.
#[derive(Clone)]
struct PadGeometry {
    shape: PadShape,
    size: Vec2,
    offset: Vec2,
    primitives: std::ops::Range<u32>,
}

fn pad_shape(name: Option<&str>) -> PadShape {
    match name {
        Some("circle") => PadShape::Circle,
        Some("oval") => PadShape::Oval,
        Some("trapezoid") => PadShape::Trapezoid { delta: Vec2::ZERO },
        Some("roundrect") => PadShape::RoundRect {
            round_ratio: 0.25,
            chamfer_ratio: 0.0,
            chamfer: [false; 4],
        },
        Some("custom") => PadShape::Custom {
            anchor_circle: false,
        },
        _ => PadShape::Rect,
    }
}

/// Parse one field of a pad's copper shape, at the pad or in a padstack
/// layer, through its closing paren. False, with nothing consumed, when
/// `name` is not one.
fn parse_shape_field(
    p: &mut Parser<'_>,
    name: &str,
    legacy: bool,
    g: &mut PadGeometry,
    primitives: &mut Vec<Primitive>,
    primitive_points: &mut Vec<Vec2>,
) -> Result<bool, Error> {
    let shape = &mut g.shape;
    match name {
        "shape" => {
            let new = pad_shape(p.atom()?);
            if std::mem::discriminant(&new) != std::mem::discriminant(shape) {
                *shape = new;
            }
        }
        "size" => g.size = p.xy("pad size")?,
        "offset" => g.offset = p.xy("pad offset")?,
        "rect_delta" => {
            if let PadShape::Trapezoid { delta } = shape {
                *delta = p.xy("rect_delta")?;
            }
        }
        "roundrect_rratio" => {
            if let PadShape::RoundRect { round_ratio, .. } = shape {
                *round_ratio = p.f64("roundrect_rratio")?;
            }
        }
        "chamfer_ratio" => {
            if let PadShape::RoundRect { chamfer_ratio, .. } = shape {
                *chamfer_ratio = p.f64("chamfer_ratio")?;
            }
        }
        "chamfer" => {
            if let PadShape::RoundRect { chamfer, .. } = shape {
                while let Some(corner) = p.atom()? {
                    match corner {
                        "top_left" => chamfer[0] = true,
                        "top_right" => chamfer[1] = true,
                        "bottom_left" => chamfer[2] = true,
                        "bottom_right" => chamfer[3] = true,
                        _ => {}
                    }
                }
            }
        }
        "options" => {
            while let Some(field) = p.open()? {
                if field == "anchor"
                    && let PadShape::Custom { anchor_circle } = shape
                {
                    *anchor_circle = p.atom()? == Some("circle");
                }
                p.skip()?;
            }
            return Ok(true);
        }
        "primitives" => {
            let first = primitives.len() as u32;
            parse_primitives(p, legacy, primitives, primitive_points)?;
            g.primitives = first..primitives.len() as u32;
            return Ok(true);
        }
        _ => return Ok(false),
    }
    p.skip()?;
    Ok(true)
}

/// One pad: its drill (footprint-local, following
/// `PAD::GetEffectiveHoleShape`: centred on the pad position, a slot along
/// the pad's stored absolute orientation) and its copper. A padstack with
/// other shapes on some copper layers comes back as one pad per shape,
/// each on its own layers and opening the mask and paste on its own side.
fn parse_pad<'a>(
    p: &mut Parser<'a>,
    footprint_rotation: f64,
    legacy: bool,
    copper_layers: &[&str],
    primitives: &mut Vec<Primitive>,
    primitive_points: &mut Vec<Vec2>,
) -> Result<ParsedPad<'a>, Error> {
    let number = p.atom()?.unwrap_or("");
    let kind = match p.atom()? {
        Some("thru_hole") => PadKind::ThroughHole,
        Some("np_thru_hole") => PadKind::NoPlate,
        Some("connect") => PadKind::Connect,
        _ => PadKind::Smd,
    };
    let mut geometry = PadGeometry {
        shape: pad_shape(p.atom()?),
        size: Vec2::ZERO,
        offset: Vec2::ZERO,
        primitives: 0..0,
    };
    let mut stack: Vec<(u64, PadGeometry)> = Vec::new();
    let mut at = Vec2::ZERO;
    let mut rotation = 0.0;
    let mut drill = Vec2::ZERO;
    let mut layers = 0u64;
    let mut net = (None, None);
    let mut unconnected = Unconnected::KeepAll;
    let mut machining = Machining::default();
    let mut mask = [false; 2];
    let mut mask_margin = None;
    let mut paste = [false; 2];
    let mut paste_margin = None;
    let mut paste_ratio = None;
    while let Some(name) = p.open()? {
        match name {
            "at" => {
                at = p.xy("pad at")?;
                rotation = p.f64_or(0.0)?;
            }
            "net" => net = net_atoms(p)?,
            "layers" => {
                while let Some(layer) = p.atom()? {
                    layers |= copper_layer_mask(layer, copper_layers);
                    match layer {
                        "F.Mask" => mask[0] = true,
                        "B.Mask" => mask[1] = true,
                        "*.Mask" | "F&B.Mask" => mask = [true; 2],
                        "F.Paste" => paste[0] = true,
                        "B.Paste" => paste[1] = true,
                        "*.Paste" | "F&B.Paste" => paste = [true; 2],
                        _ => {}
                    }
                }
            }
            "solder_mask_margin" => mask_margin = Some(p.f64("solder_mask_margin")?),
            "solder_paste_margin" => paste_margin = Some(p.f64("solder_paste_margin")?),
            "solder_paste_margin_ratio" => paste_ratio = Some(p.f64("solder_paste_margin_ratio")?),
            // As KiCad reads them, each in turn setting the mode.
            "remove_unused_layers" => {
                unconnected = match p.atom()? {
                    Some("no") => Unconnected::KeepAll,
                    _ => Unconnected::RemoveAll,
                }
            }
            "keep_end_layers" => {
                unconnected = match p.atom()? {
                    Some("no") => Unconnected::RemoveAll,
                    _ => Unconnected::KeepEnds,
                }
            }
            "drill" => {
                match p.atom()? {
                    Some("oval") => {
                        drill.x = p.f64("drill width")?;
                        drill.y = p.f64_or(drill.x)?;
                    }
                    Some(size) => {
                        drill.x = size.parse().map_err(|_| Error::Number("drill"))?;
                        drill.y = drill.x;
                    }
                    None => {}
                }
                while let Some(field) = p.open()? {
                    if field == "offset" {
                        geometry.offset = p.xy("drill offset")?;
                    }
                    p.skip()?;
                }
                continue;
            }
            // `(mode front_inner_back)` names `Inner` and `B.Cu`; `(mode
            // custom)` names copper layers. Either way the pad's own shape
            // is the front's, and stands wherever no layer is named.
            "padstack" => {
                let last = copper_layers.len().saturating_sub(1).min(63);
                let inner = copper_layer_mask("*.Cu", copper_layers) & !1 & !(1u64 << last);
                while let Some(field) = p.open()? {
                    if field != "layer" {
                        p.skip()?;
                        continue;
                    }
                    let layer = p.atom()?.unwrap_or("");
                    let on = match layer {
                        "Inner" => inner,
                        _ => copper_layer_mask(layer, copper_layers),
                    };
                    let mut own = geometry.clone();
                    while let Some(field) = p.open()? {
                        if !parse_shape_field(
                            p,
                            field,
                            legacy,
                            &mut own,
                            primitives,
                            primitive_points,
                        )? {
                            p.skip()?;
                        }
                    }
                    if on != 0 {
                        stack.push((on, own));
                    }
                }
                continue;
            }
            _ => {
                if parse_shape_field(p, name, legacy, &mut geometry, primitives, primitive_points)?
                    || parse_machining(p, name, copper_layers, &mut machining)?
                {
                    continue;
                }
            }
        }
        p.skip()?;
    }
    let has_hole =
        matches!(kind, PadKind::ThroughHole | PadKind::NoPlate) && drill.x > 0.0 && drill.y > 0.0;
    let hole = has_hole.then(|| {
        let half = drill * 0.5;
        let (r, half_len) = if half.x > half.y {
            (half.y, Vec2::new(half.x - half.y, 0.0))
        } else {
            (half.x, Vec2::new(0.0, half.y - half.x))
        };
        // The pad's angle is absolute; the hole is placed with the
        // footprint, so only the pad's own share of it is applied here.
        let half_len = rotate_kicad(half_len, rotation - footprint_rotation);
        Hole {
            a: at - half_len,
            b: at + half_len,
            r,
            machining,
            net: 0,
            plated: kind != PadKind::NoPlate,
            footprint: 0,
            pin: number,
        }
    });
    // A pad on the mask or paste layers alone still opens them.
    let has_aperture = mask.contains(&true) || paste.contains(&true);
    let pad = Pad {
        at,
        rotation,
        shape: geometry.shape,
        size: geometry.size,
        offset: geometry.offset,
        layers,
        span: layers,
        kind,
        net: 0,
        has_hole,
        drill,
        unconnected,
        primitives: geometry.primitives.clone(),
        mask,
        mask_margin,
        paste,
        paste_margin,
        paste_ratio,
        footprint: 0,
    };
    let pads = if (layers == 0 && !has_aperture) || pad.size.x <= 0.0 || pad.size.y <= 0.0 {
        Vec::new()
    } else if stack.is_empty() {
        vec![pad]
    } else {
        // One pad per shape, each opening the mask and paste of the outer
        // layer it is on.
        let last = 1u64 << copper_layers.len().saturating_sub(1).min(63);
        let opens = |on: u64, side: [bool; 2]| [side[0] && on & 1 != 0, side[1] && on & last != 0];
        let own = !stack.iter().fold(0, |all, (on, _)| all | on);
        std::iter::once((own, geometry))
            .chain(stack)
            .map(|(on, g)| (on & layers, g))
            .filter(|(on, g)| *on != 0 && g.size.x > 0.0 && g.size.y > 0.0)
            .map(|(on, g)| Pad {
                shape: g.shape,
                size: g.size,
                offset: g.offset,
                primitives: g.primitives,
                layers: on,
                mask: opens(on, mask),
                paste: opens(on, paste),
                ..pad.clone()
            })
            .collect()
    };
    Ok((hole, pads, net))
}

/// A legacy copper declaration such as `(0 Top signal)` answers both to
/// its authored name and to KiCad's canonical name for that side.
fn copper_layer_index(layers: &[&str], name: &str) -> Option<usize> {
    layers
        .iter()
        .position(|c| *c == name)
        .or_else(|| match name {
            "F.Cu" if !layers.is_empty() => Some(0),
            "B.Cu" if layers.len() > 1 => Some(layers.len() - 1),
            _ => None,
        })
}

/// Copper layers named by one `(layers ...)` entry: a layer name, `*.Cu`
/// for all of them, or `F&B.Cu` for the outer two.
fn copper_layer_mask(name: &str, copper_layers: &[&str]) -> u64 {
    let all = (1u64 << copper_layers.len().min(63)) - 1;
    match name {
        "*.Cu" => all,
        "F&B.Cu" => {
            let last = copper_layers.len().saturating_sub(1).min(63);
            1 | (1u64 << last)
        }
        _ => copper_layer_index(copper_layers, name).map_or(0, |i| 1u64 << i.min(63)),
    }
}

/// Convert a KiCad 5 `(start center) (end arc_start) (angle sweep_deg)` arc
/// into the three-point `(start, mid, end)` form used by KiCad 6+.
fn legacy_arc(start: Vec2, mid: Option<Vec2>, end: Vec2, angle: Option<f64>) -> (Vec2, Vec2, Vec2) {
    match (mid, angle) {
        (None, Some(sweep)) => {
            let r = end - start;
            (
                end,
                start + rotate_kicad(r, -sweep * 0.5),
                start + rotate_kicad(r, -sweep),
            )
        }
        (mid, _) => (start, mid.unwrap_or(Vec2::ZERO), end),
    }
}

/// Apply polygon and KiCad 5 default fill/stroke rules when `(fill ...)` is omitted.
fn resolve_fill_width(kind: &str, filled: Option<bool>, width: f64, legacy: bool) -> (bool, f64) {
    let filled = filled
        .unwrap_or(kind == "poly" || (legacy && width == 0.0 && matches!(kind, "rect" | "circle")));
    let width = if legacy && width <= 0.0 && !filled {
        0.1
    } else {
        width
    };
    (filled, width)
}

/// Advance to the next child list, absorbing both bare `hide` and `(hide [yes|no])`.
fn next_or_hide<'a>(p: &mut Parser<'a>, hidden: &mut bool) -> Result<Option<&'a str>, Error> {
    loop {
        while let Some(flag) = p.atom()? {
            if flag == "hide" {
                *hidden = true;
            }
        }
        let Some(field) = p.open()? else {
            return Ok(None);
        };
        if field == "hide" {
            *hidden = p.atom()? != Some("no");
            p.skip()?;
            continue;
        }
        return Ok(Some(field));
    }
}

fn parse_primitives(
    p: &mut Parser<'_>,
    legacy: bool,
    out: &mut Vec<Primitive>,
    all_points: &mut Vec<Vec2>,
) -> Result<(), Error> {
    while let Some(kind) = p.open()? {
        let mut start = Vec2::ZERO;
        let mut mid = None;
        let mut end = Vec2::ZERO;
        let mut center = Vec2::ZERO;
        let mut angle = None;
        let mut width = 0.0;
        let mut filled = None;
        let mut points: Vec<Vec2> = Vec::new();
        while let Some(field) = p.open()? {
            match field {
                "start" => start = p.xy("start")?,
                "mid" => mid = Some(p.xy("mid")?),
                "end" => end = p.xy("end")?,
                "center" => center = p.xy("center")?,
                "angle" => angle = Some(p.f64("angle")?),
                "width" => width = p.f64("width")?,
                "stroke" => {
                    width = parse_stroke(p)?.0;
                    continue;
                }
                "fill" => filled = Some(matches!(p.atom()?, Some("yes" | "solid"))),
                "pts" => {
                    let mut pts = Vec::new();
                    parse_pts(p, &mut pts)?;
                    flatten_pts(&pts, &mut points);
                    continue;
                }
                _ => {}
            }
            p.skip()?;
        }
        let form = kind.strip_prefix("gr_").unwrap_or("");
        let (filled, width) = resolve_fill_width(form, filled, width, legacy);
        match kind {
            "gr_line" => out.push(Primitive::Line {
                a: start,
                b: end,
                width,
            }),
            "gr_arc" => {
                let (a, mid, b) = legacy_arc(start, mid, end, angle);
                out.push(Primitive::Arc { a, mid, b, width });
            }
            "gr_circle" => out.push(Primitive::Circle {
                center,
                radius: center.distance(end),
                width,
                filled,
            }),
            "gr_rect" => out.push(Primitive::Rect {
                a: start,
                b: end,
                width,
                filled,
            }),
            "gr_curve" if points.len() == 4 => out.push(Primitive::Curve {
                control: [points[0], points[1], points[2], points[3]],
                width,
            }),
            "gr_poly" if points.len() >= 3 => {
                let start = all_points.len() as u32;
                all_points.extend_from_slice(&points);
                out.push(Primitive::Poly {
                    points: (start, all_points.len() as u32),
                    width,
                    filled,
                });
            }
            _ => {}
        }
    }
    Ok(())
}

/// A pad's drill, its copper, and its net as written.
type ParsedPad<'a> = (Option<Hole<'a>>, Vec<Pad>, NetAtoms<'a>);

/// A `(net ...)` list's number and name. As KiCad reads it, an unquoted
/// first atom is the number and a quoted one is the name.
type NetAtoms<'a> = (Option<&'a str>, Option<&'a str>);

fn net_atoms<'a>(p: &mut Parser<'a>) -> Result<NetAtoms<'a>, Error> {
    if p.at_quoted() {
        return Ok((None, p.atom()?));
    }
    Ok((p.atom()?, p.atom()?))
}

fn parse_yes_no(atom: Option<&str>) -> Option<bool> {
    match atom {
        Some("yes") => Some(true),
        Some("no") => Some(false),
        _ => None,
    }
}

/// Parse one post-machining or backdrill list if `name` is one, consuming
/// it. Returns `false`, consuming nothing, otherwise.
fn parse_machining(
    p: &mut Parser<'_>,
    name: &str,
    copper_layers: &[&str],
    machining: &mut Machining,
) -> Result<bool, Error> {
    match name {
        "front_post_machining" | "back_post_machining" => {
            let mode = p.atom()?.unwrap_or("");
            let mut size = 0.0;
            let mut depth = None;
            let mut angle = None;
            while let Some(field) = p.open()? {
                match field {
                    "size" => size = p.f64("post machining size")?,
                    "depth" => depth = Some(p.f64("post machining depth")?),
                    "angle" => angle = Some(p.f64("post machining angle")?),
                    _ => {}
                }
                p.skip()?;
            }
            let mouth = match mode {
                "counterbore" if size > 0.0 => {
                    depth.filter(|d| *d > 0.0).map(|depth| Mouth::Counterbore {
                        r: size * 0.5,
                        depth,
                    })
                }
                "countersink" if size > 0.0 => {
                    angle.filter(|a| *a > 0.0).map(|angle| Mouth::Countersink {
                        r: size * 0.5,
                        depth: depth.filter(|d| *d > 0.0),
                        half_angle: (angle * 0.5).to_radians(),
                    })
                }
                _ => None,
            };
            if name.starts_with("front") {
                machining.front = mouth;
            } else {
                machining.back = mouth;
            }
            Ok(true)
        }
        "backdrill" | "tertiary_drill" => {
            let mut size = 0.0;
            let mut layers = (None, None);
            while let Some(field) = p.open()? {
                match field {
                    "size" => size = p.f64("backdrill size")?,
                    "layers" => {
                        let index = |layer: Option<&str>| copper_layer_index(copper_layers, layer?);
                        layers = (index(p.atom()?), index(p.atom()?));
                    }
                    _ => {}
                }
                p.skip()?;
            }
            if let (Some(start), Some(end)) = layers
                && size > 0.0
            {
                let slot = if name == "backdrill" { 0 } else { 1 };
                machining.backdrills[slot] = Some(Backdrill {
                    r: size * 0.5,
                    start: start as u32,
                    end: end as u32,
                });
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn grow_extent(
    extent: &mut Option<(Vec2, Vec2)>,
    pad: &Pad,
    footprint_rotation: f64,
    primitives: &[Primitive],
    primitive_points: &[Vec2],
) {
    let relative_deg = pad.rotation - footprint_rotation;
    let (sin, cos) = relative_deg.to_radians().sin_cos();
    let half = pad.size * 0.5;
    let to_fp = |local: Vec2| pad.at + rotate_kicad(local + pad.offset, relative_deg);
    let mut grow = |p: Vec2, pad_half: Vec2| {
        let (lo, hi) = (p - pad_half, p + pad_half);
        *extent = Some(match *extent {
            None => (lo, hi),
            Some((a, b)) => (a.min(lo), b.max(hi)),
        });
    };
    grow(
        to_fp(Vec2::ZERO),
        Vec2::new(
            (half.x * cos).abs() + (half.y * sin).abs(),
            (half.x * sin).abs() + (half.y * cos).abs(),
        ),
    );
    if let PadShape::Trapezoid { delta } = pad.shape {
        let (dx, dy) = (delta.x * 0.5, delta.y * 0.5);
        for c in [
            Vec2::new(-half.x - dy, half.y + dx),
            Vec2::new(half.x + dy, half.y - dx),
            Vec2::new(half.x - dy, -half.y + dx),
            Vec2::new(-half.x + dy, -half.y - dx),
        ] {
            grow(to_fp(c), Vec2::ZERO);
        }
    }
    for primitive in &primitives[pad.primitives.start as usize..pad.primitives.end as usize] {
        match *primitive {
            Primitive::Line { a, b, width } => {
                let r = Vec2::splat(width.max(0.0) * 0.5);
                grow(to_fp(a), r);
                grow(to_fp(b), r);
            }
            Primitive::Arc { a, mid, b, width } => {
                let r = Vec2::splat(width.max(0.0) * 0.5);
                let (fa, fm, fb) = (to_fp(a), to_fp(mid), to_fp(b));
                for pt in [fa, fm, fb] {
                    grow(pt, r);
                }
                if let Some(c) = circle_center(fa, fm, fb) {
                    let rad = fa.distance(c);
                    let angle = |p: Vec2| (p.y - c.y).atan2(p.x - c.x);
                    let (a0, am, a1) = (angle(fa), angle(fm), angle(fb));
                    let ccw = ccw_sweep(a0, a1);
                    let (start, sweep) = if ccw_sweep(a0, am) <= ccw {
                        (a0, ccw)
                    } else {
                        (a1, ccw_sweep(a1, a0))
                    };
                    for (theta, dir) in [
                        (0.0, Vec2::X),
                        (std::f64::consts::FRAC_PI_2, Vec2::Y),
                        (std::f64::consts::PI, Vec2::NEG_X),
                        (3.0 * std::f64::consts::FRAC_PI_2, Vec2::NEG_Y),
                    ] {
                        if ccw_sweep(start, theta) <= sweep {
                            grow(c + dir * rad, r);
                        }
                    }
                }
            }
            Primitive::Circle {
                center,
                radius,
                width,
                ..
            } => grow(
                to_fp(center),
                Vec2::splat(radius.abs() + width.max(0.0) * 0.5),
            ),
            Primitive::Rect { a, b, width, .. } => {
                let r = Vec2::splat(width.max(0.0) * 0.5);
                for c in [a, Vec2::new(b.x, a.y), b, Vec2::new(a.x, b.y)] {
                    grow(to_fp(c), r);
                }
            }
            Primitive::Poly { points, width, .. } => {
                let r = Vec2::splat(width.max(0.0) * 0.5);
                for &p in &primitive_points[points.0 as usize..points.1 as usize] {
                    grow(to_fp(p), r);
                }
            }
            Primitive::Curve { control, width } => {
                let r = Vec2::splat(width.max(0.0) * 0.5);
                for i in 0..=BEZIER_SEGMENTS {
                    grow(
                        to_fp(bezier_point(control, i as f64 / BEZIER_SEGMENTS as f64)),
                        r,
                    );
                }
            }
        }
    }
}

fn parse_model<'a>(p: &mut Parser<'a>) -> Result<Option<ModelRef<'a>>, Error> {
    let Some(name) = p.atom()?.filter(|n| !n.is_empty()) else {
        p.skip()?;
        return Ok(None);
    };
    let mut model = ModelRef {
        name,
        hidden: false,
        offset: Vec3::ZERO,
        rotate: Vec3::ZERO,
        scale: Vec3::ONE,
    };
    while let Some(field) = next_or_hide(p, &mut model.hidden)? {
        match field {
            "offset" | "at" | "scale" | "rotate" => {
                while let Some(inner) = p.open()? {
                    if inner == "xyz" {
                        let x = p.f64("xyz")?;
                        let y = p.f64("xyz")?;
                        let z = p.f64("xyz")?;
                        let v = Vec3::new(x, y, z);
                        match field {
                            "offset" => model.offset = v,
                            // KiCad 5 stored the model offset as `(at (xyz ...))` in inches.
                            "at" => model.offset = v * 25.4,
                            "scale" => model.scale = v,
                            _ => model.rotate = v,
                        }
                    }
                    p.skip()?;
                }
                continue;
            }
            _ => {}
        }
        p.skip()?;
    }
    Ok(Some(model))
}

/// One graphic item, appended to `out` as line and arc edges if it lies on
/// `Edge.Cuts`. `prefix` is `gr_` for board items and `fp_` for footprint
/// items. On silkscreen, mask, paste, or copper layers it joins `shapes` when
/// those are wanted. Returns the raw `(net ...)` atoms when a copper-layer
/// shape was appended so the caller can resolve its net id.
fn parse_graphic<'a>(
    p: &mut Parser<'a>,
    name: &str,
    prefix: &str,
    legacy: bool,
    copper_layers: &[&str],
    out: &mut Vec<RawEdge>,
    shapes: &mut Option<(&mut Vec<Shape>, &mut Vec<Vec2>)>,
) -> Result<Option<NetAtoms<'a>>, Error> {
    let Some(kind) = name.strip_prefix(prefix) else {
        p.skip()?;
        return Ok(None);
    };
    match kind {
        "line" | "arc" | "circle" | "rect" | "poly" | "curve" => {}
        _ => {
            p.skip()?;
            return Ok(None);
        }
    }
    let mut start = Vec2::ZERO;
    let mut mid = None;
    let mut end = Vec2::ZERO;
    let mut center = Vec2::ZERO;
    let mut angle = None;
    let mut on_edge = false;
    let mut tech = None;
    let mut width = 0.0;
    let mut style = LineStyle::Solid;
    let mut filled = None;
    let mut radius = 0.0;
    let mut net = (None, None);
    let mut pts: Vec<PolyPoint> = Vec::new();
    while let Some(field) = p.open()? {
        match field {
            "start" => start = p.xy("start")?,
            "mid" => mid = Some(p.xy("mid")?),
            "end" => end = p.xy("end")?,
            "center" => center = p.xy("center")?,
            "angle" => angle = Some(p.f64("angle")?),
            "radius" => radius = p.f64("radius")?,
            "layer" => {
                let layer = p.atom()?.unwrap_or("");
                on_edge = layer == "Edge.Cuts";
                tech = Tech::of_layer(layer, copper_layers);
            }
            "net" => net = net_atoms(p)?,
            "width" => width = p.f64("width")?,
            "stroke" => {
                (width, style) = parse_stroke(p)?;
                continue;
            }
            "fill" => filled = Some(matches!(p.atom()?, Some("yes" | "solid"))),
            "pts" => {
                parse_pts(p, &mut pts)?;
                continue;
            }
            _ => {}
        }
        p.skip()?;
    }
    let (filled, width) = resolve_fill_width(kind, filled, width, legacy);
    let arc_mid = if kind == "arc" {
        let (a, m, b) = legacy_arc(start, mid, end, angle);
        start = a;
        end = b;
        m
    } else {
        Vec2::ZERO
    };
    let mut copper_net = None;
    if let (Some(layer), Some((shapes, points))) = (tech, shapes.as_mut()) {
        let polygon = |points: &mut Vec<Vec2>, corners: &[Vec2], closed: bool| {
            let first = points.len() as u32;
            points.extend_from_slice(corners);
            ShapeKind::Poly {
                points: (first, points.len() as u32),
                closed,
            }
        };
        let shape = match kind {
            "line" => ShapeKind::Line { a: start, b: end },
            "arc" => ShapeKind::Arc {
                a: start,
                mid: arc_mid,
                b: end,
            },
            "circle" => ShapeKind::Circle { center, end },
            "rect" => polygon(points, &rounded_rect_points(start, end, radius), true),
            "curve" => {
                let control = bezier_control_points(&pts)?;
                let corners: Vec<Vec2> = (0..=BEZIER_SEGMENTS)
                    .map(|i| bezier_point(control, i as f64 / BEZIER_SEGMENTS as f64))
                    .collect();
                polygon(points, &corners, false)
            }
            _ => {
                let mut corners = Vec::new();
                flatten_pts(&pts, &mut corners);
                polygon(points, &corners, true)
            }
        };
        shapes.push(Shape {
            layer,
            kind: shape,
            width,
            style,
            filled,
            net: 0,
            dnp: false,
        });
        if matches!(layer, Tech::Copper(_)) && (net.0.is_some() || net.1.is_some()) {
            copper_net = Some(net);
        }
    }
    if !on_edge {
        return Ok(copper_net);
    }
    match kind {
        "line" => out.push(RawEdge::Line { a: start, b: end }),
        "arc" => out.push(RawEdge::Arc {
            a: start,
            mid: arc_mid,
            b: end,
        }),
        "circle" => out.push(RawEdge::Circle {
            center,
            radius: center.distance(end),
        }),
        "rect" => rounded_rect_edges(start, end, radius, out),
        "curve" => {
            let control = bezier_control_points(&pts)?;
            let mut prev = control[0];
            for i in 1..=BEZIER_SEGMENTS {
                let next = bezier_point(control, i as f64 / BEZIER_SEGMENTS as f64);
                out.push(RawEdge::Line { a: prev, b: next });
                prev = next;
            }
        }
        _ => push_polygon(&pts, out),
    }
    Ok(copper_net)
}

/// The rest of a text item after its value: position, layer, effects.
/// Consumes the item's list. Returns `None` for hidden text and text off
/// the silkscreen and mask layers. Footprint text keeps itself upright
/// unless unlocked.
fn parse_text<'a>(
    p: &mut Parser<'a>,
    value: &str,
    in_footprint: bool,
) -> Result<Option<Text>, Error> {
    let mut at = Vec2::ZERO;
    let mut angle = 0.0;
    let mut layer = None;
    let mut hidden = false;
    let mut knockout = false;
    let mut keep_upright = in_footprint;
    let mut style = default_style(0, 0);
    while let Some(field) = next_or_hide(p, &mut hidden)? {
        match field {
            "at" => {
                at = p.xy("text at")?;
                // `(at x y [angle] [unlocked])`: the angle is optional.
                let mut rest = p.atom()?;
                angle = match rest {
                    None | Some("unlocked") => 0.0,
                    Some(a) => {
                        rest = p.atom()?;
                        a.parse().map_err(|_| Error::Number("text angle"))?
                    }
                };
                if rest == Some("unlocked") {
                    keep_upright = false;
                }
            }
            "layer" => {
                layer = p.atom()?.and_then(Tech::from_layer);
                knockout = p.atom()? == Some("knockout");
            }
            "unlocked" => keep_upright = p.atom()? == Some("no"),
            "effects" => {
                hidden |= parse_effects(p, &mut style)?;
                continue;
            }
            _ => {}
        }
        p.skip()?;
    }
    let Some(layer) = layer else {
        return Ok(None);
    };
    if hidden || value.is_empty() {
        return Ok(None);
    }
    if keep_upright {
        // Keep the angle in (-90, 90] so the text reads upright.
        while angle > 90.0 {
            angle -= 180.0;
        }
        while angle <= -90.0 {
            angle += 180.0;
        }
    }
    style.angle = angle;
    Ok(Some(Text {
        text: unescape(value).into_owned(),
        at,
        layer,
        style,
        column: None,
        knockout: if knockout {
            Knockout::Hull
        } else {
            Knockout::No
        },
        dnp: false,
    }))
}

/// The size of the ink in an unstyled KiCad stroke-font label, in mm.
pub fn stroke_label_size(text: &str, height: f64) -> Option<(f64, f64)> {
    let mut style = default_style(0, 0);
    style.size = Vec2::splat(height);
    let mut ink = crate::font::strokes(text, Vec2::ZERO, &style)
        .into_iter()
        .flatten();
    let first = ink.next()?;
    let (min, max) = ink.fold((first, first), |(min, max), p| (min.min(p), max.max(p)));
    let size = max - min + Vec2::splat(style.pen_width());
    Some((size.x, size.y))
}

fn default_style(halign: i8, valign: i8) -> crate::font::TextStyle {
    crate::font::TextStyle {
        size: Vec2::new(1.0, 1.0),
        thickness: 0.0,
        bold: false,
        italic: false,
        halign,
        valign,
        mirror: false,
        angle: 0.0,
        face: None,
    }
}

/// The `(effects ...)` of a text, already opened: font and
/// justification into `style`. The list starts from KiCad's centred,
/// unmirrored defaults whatever the item had before. Consumes the list;
/// returns whether the text is hidden.
fn parse_effects(p: &mut Parser<'_>, style: &mut crate::font::TextStyle) -> Result<bool, Error> {
    let mut hidden = false;
    (style.halign, style.valign, style.mirror) = (0, 0, false);
    while let Some(effect) = next_or_hide(p, &mut hidden)? {
        match effect {
            "font" => {
                loop {
                    // Older files write bold and italic as bare words,
                    // newer ones as lists.
                    while let Some(flag) = p.atom()? {
                        match flag {
                            "bold" => style.bold = true,
                            "italic" => style.italic = true,
                            _ => {}
                        }
                    }
                    let Some(f) = p.open()? else {
                        break;
                    };
                    match f {
                        "face" => style.face = p.atom()?.map(|f| unescape(f).into_owned()),
                        "size" => {
                            let size = p.xy("font size")?;
                            style.size = Vec2::new(size.y, size.x);
                        }
                        "thickness" => style.thickness = p.f64("font thickness")?,
                        "bold" => style.bold = p.atom()? != Some("no"),
                        "italic" => style.italic = p.atom()? != Some("no"),
                        _ => {}
                    }
                    p.skip()?;
                }
                continue;
            }
            "justify" => {
                while let Some(j) = p.atom()? {
                    match j {
                        "left" => style.halign = -1,
                        "right" => style.halign = 1,
                        "top" => style.valign = -1,
                        "bottom" => style.valign = 1,
                        "mirror" => style.mirror = true,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        p.skip()?;
    }
    Ok(hidden)
}

/// A `(stroke ...)` list, already opened: its width and line style.
/// Consumes the list.
fn parse_stroke(p: &mut Parser<'_>) -> Result<(f64, LineStyle), Error> {
    let mut width = 0.0;
    let mut style = LineStyle::Solid;
    while let Some(f) = p.open()? {
        match f {
            "width" => width = p.f64("stroke width")?,
            "type" => style = LineStyle::from_name(p.atom()?.unwrap_or("")),
            _ => {}
        }
        p.skip()?;
    }
    Ok((width, style))
}

/// A `gr_text_box` or `fp_text_box`, lowered to a text anchored where
/// KiCad anchors it in the box, wrapping to the box's width, plus the
/// border as a stroked polygon. Coordinates are the item's own frame;
/// `rotation` is the parent footprint's, which the box's text angle is
/// relative to.
fn parse_text_box<'a>(
    p: &mut Parser<'a>,
    rotation: f64,
    texts: &mut Vec<Text>,
    shapes: &mut Vec<Shape>,
    points: &mut Vec<Vec2>,
) -> Result<(), Error> {
    let value = p.atom()?.unwrap_or("");
    let mut start = Vec2::ZERO;
    let mut end = Vec2::ZERO;
    let mut pts: Vec<PolyPoint> = Vec::new();
    let mut margins = None;
    let mut angle = 0.0;
    let mut layer = None;
    let mut hidden = false;
    let mut border = true;
    let mut knockout = false;
    let mut width = 0.0;
    let mut style = default_style(-1, 0);
    while let Some(field) = next_or_hide(p, &mut hidden)? {
        match field {
            "start" => start = p.xy("start")?,
            "end" => end = p.xy("end")?,
            "pts" => {
                parse_pts(p, &mut pts)?;
                continue;
            }
            "margins" => {
                let (l, t) = (p.f64("margins")?, p.f64("margins")?);
                let (r, b) = (p.f64("margins")?, p.f64("margins")?);
                margins = Some([l, t, r, b]);
            }
            "angle" => angle = p.f64("angle")?,
            "layer" => layer = p.atom()?.and_then(Tech::from_layer),
            "border" => border = p.atom()? != Some("no"),
            "knockout" => knockout = p.atom()? != Some("no"),
            "stroke" => {
                width = parse_stroke(p)?.0;
                continue;
            }
            "effects" => {
                hidden |= parse_effects(p, &mut style)?;
                continue;
            }
            _ => {}
        }
        p.skip()?;
    }
    let Some(layer) = layer else {
        return Ok(());
    };
    if hidden {
        return Ok(());
    }
    // Files before the explicit margins keep KiCad's legacy margin.
    let [left, top, right, bottom] = margins.unwrap_or([width * 0.5 + style.size.y * 0.75; 4]);
    // The text is laid out in the box grown by half its border, as
    // KiCad takes the box's corners from its bounding box; the border
    // and the knockout hull are the box itself.
    let half = Vec2::splat(width.max(0.0) * 0.5);
    let (frame, corners) = if pts.is_empty() {
        let (lo, hi) = (start.min(end), start.max(end));
        let frame = vec![lo, Vec2::new(hi.x, lo.y), hi, Vec2::new(lo.x, hi.y)];
        (frame, rect_corners_in_sequence(lo - half, hi + half, angle))
    } else {
        let mut flat = Vec::new();
        flatten_pts(&pts, &mut flat);
        let corners = poly_corners_in_sequence(&flat, angle);
        (flat, corners)
    };
    let Some(corners) = corners else {
        return Ok(());
    };
    // The text anchor is the box corner or edge midpoint its
    // justification names, moved in by the margins on that side; a
    // mirrored text's left and right swap.
    let halign = if style.mirror {
        -style.halign
    } else {
        style.halign
    };
    let anchor = |i: usize, j: usize| (corners[i] + corners[j]) * 0.5;
    let at = match (halign, style.valign) {
        (-1, -1) => corners[0],
        (0, -1) => anchor(0, 1),
        (1, -1) => corners[1],
        (-1, 0) => anchor(0, 3),
        (1, 0) => anchor(1, 2),
        (-1, _) => corners[3],
        (0, _) => anchor(3, 2),
        (1, _) => corners[2],
        _ => (corners[0] + corners[2]) * 0.5,
    };
    let offset = Vec2::new(
        match halign {
            -1 => left,
            1 => -right,
            _ => 0.0,
        },
        match style.valign {
            -1 => top,
            1 => -bottom,
            _ => 0.0,
        },
    );
    let horizontal = (angle.rem_euclid(180.0)).abs() < 1e-9;
    let column = corners[0].distance(corners[1])
        - if horizontal {
            left + right
        } else {
            top + bottom
        };
    let first = points.len() as u32;
    points.extend_from_slice(&frame);
    let frame = (first, points.len() as u32);
    style.angle = angle + rotation;
    texts.push(Text {
        text: unescape(value).into_owned(),
        at: at + rotate_kicad(offset, angle),
        layer,
        style,
        column: Some(column),
        knockout: if knockout {
            Knockout::Frame(frame)
        } else {
            Knockout::No
        },
        dnp: false,
    });
    if border && width > 0.0 {
        shapes.push(Shape {
            layer,
            kind: ShapeKind::Poly {
                points: frame,
                closed: true,
            },
            width,
            style: LineStyle::Solid,
            filled: false,
            net: 0,
            dnp: false,
        });
    }
    Ok(())
}

/// A rectangle's corners in reading order for a text at `angle`:
/// top-left, top-right, bottom-right, bottom-left as the text sees
/// them. A non-cardinal angle turns the rectangle about its centre.
fn rect_corners_in_sequence(lo: Vec2, hi: Vec2, angle: f64) -> Option<[Vec2; 4]> {
    let (tl, tr) = (lo, Vec2::new(hi.x, lo.y));
    let (br, bl) = (hi, Vec2::new(lo.x, hi.y));
    let angle = angle.rem_euclid(360.0);
    let cardinal = (angle / 90.0 - (angle / 90.0).round()).abs() < 1e-9;
    if !cardinal {
        let center = (lo + hi) * 0.5;
        return Some([tl, tr, br, bl].map(|c| center + rotate_kicad(c - center, angle)));
    }
    Some(match (angle / 90.0).round() as i32 % 4 {
        0 => [tl, tr, br, bl],
        1 => [bl, tl, tr, br],
        2 => [br, bl, tl, tr],
        _ => [tr, br, bl, tl],
    })
}

/// KiCad's corner order for a polygon text box: the extreme points,
/// sequenced by the text angle's quadrant.
fn poly_corners_in_sequence(pts: &[Vec2], angle: f64) -> Option<[Vec2; 4]> {
    let first = *pts.first()?;
    let pick = |better: fn(Vec2, Vec2) -> bool| {
        pts.iter()
            .fold(first, |best, &p| if better(p, best) { p } else { best })
    };
    let min_x = pick(|p, b| p.x < b.x);
    let max_x = pick(|p, b| p.x > b.x);
    let min_y = pick(|p, b| p.y < b.y);
    let max_y = pick(|p, b| p.y > b.y);
    let angle = angle.rem_euclid(360.0);
    Some(if angle < 90.0 {
        [min_x, min_y, max_x, max_y]
    } else if angle < 180.0 {
        [max_y, min_x, min_y, max_x]
    } else if angle < 270.0 {
        [max_x, max_y, min_x, min_y]
    } else {
        [min_y, max_x, max_y, min_x]
    })
}

enum PolyPoint {
    Point(Vec2),
    Arc([Vec2; 3]),
}

/// The `(pts ...)` list of a polygon, already opened: `xy` points and
/// three-point `arc` entries.
fn parse_pts<'a>(p: &mut Parser<'a>, pts: &mut Vec<PolyPoint>) -> Result<(), Error> {
    while let Some(pt) = p.open()? {
        match pt {
            "xy" => pts.push(PolyPoint::Point(p.xy("xy")?)),
            "arc" => {
                let mut a = [Vec2::ZERO; 3];
                while let Some(f) = p.open()? {
                    match f {
                        "start" => a[0] = p.xy("arc start")?,
                        "mid" => a[1] = p.xy("arc mid")?,
                        "end" => a[2] = p.xy("arc end")?,
                        _ => {}
                    }
                    p.skip()?;
                }
                pts.push(PolyPoint::Arc(a));
                continue;
            }
            _ => {}
        }
        p.skip()?;
    }
    Ok(())
}

/// The vertices of a polygon whose arcs are flattened to chords.
fn flatten_pts(pts: &[PolyPoint], out: &mut Vec<Vec2>) {
    for pt in pts {
        match *pt {
            PolyPoint::Point(p) => out.push(p),
            PolyPoint::Arc([a, mid, b]) => {
                let Some(c) = circle_center(a, mid, b) else {
                    out.push(a);
                    out.push(b);
                    continue;
                };
                let r = a.distance(c);
                let from = (a - c).y.atan2((a - c).x);
                let to_mid = ccw_sweep(from, (mid - c).y.atan2((mid - c).x));
                let to_end = ccw_sweep(from, (b - c).y.atan2((b - c).x));
                let sweep = if to_mid < to_end {
                    to_end
                } else {
                    to_end - std::f64::consts::TAU
                };
                let n = chord_count(r, sweep, KICAD_MAX_ERROR);
                for k in 0..n {
                    let angle = from + sweep * k as f64 / n as f64;
                    out.push(c + Vec2::new(angle.cos(), angle.sin()) * r);
                }
                out.push(b);
            }
        }
    }
}

/// Close a polygon whose vertices may be joined by arcs.
/// The corners of a rectangle with its corners rounded by `radius`, which
/// KiCad clamps to half the shorter side. Each corner is one arc.
fn rounded_rect_corners(start: Vec2, end: Vec2, radius: f64) -> (Vec2, Vec2, f64) {
    let lo = start.min(end);
    let hi = start.max(end);
    let r = radius.max(0.0).min((hi.x - lo.x).min(hi.y - lo.y) * 0.5);
    (lo, hi, r)
}

/// A rectangle's outline as edges: four lines, and four arcs when the
/// corners are rounded.
fn rounded_rect_edges(start: Vec2, end: Vec2, radius: f64, out: &mut Vec<RawEdge>) {
    let (lo, hi, r) = rounded_rect_corners(start, end, radius);
    if r <= 1e-9 {
        let corners = [lo, Vec2::new(hi.x, lo.y), hi, Vec2::new(lo.x, hi.y)];
        for i in 0..4 {
            out.push(RawEdge::Line {
                a: corners[i],
                b: corners[(i + 1) % 4],
            });
        }
        return;
    }
    let d = r * (1.0 - std::f64::consts::FRAC_1_SQRT_2);
    // Around the rectangle: each side between its two arc ends, then the
    // arc at the corner that follows it.
    let sides = [
        (Vec2::new(lo.x + r, lo.y), Vec2::new(hi.x - r, lo.y)),
        (Vec2::new(hi.x, lo.y + r), Vec2::new(hi.x, hi.y - r)),
        (Vec2::new(hi.x - r, hi.y), Vec2::new(lo.x + r, hi.y)),
        (Vec2::new(lo.x, hi.y - r), Vec2::new(lo.x, lo.y + r)),
    ];
    let arcs = [
        (
            Vec2::new(hi.x - r, lo.y),
            Vec2::new(hi.x - d, lo.y + d),
            Vec2::new(hi.x, lo.y + r),
        ),
        (
            Vec2::new(hi.x, hi.y - r),
            Vec2::new(hi.x - d, hi.y - d),
            Vec2::new(hi.x - r, hi.y),
        ),
        (
            Vec2::new(lo.x + r, hi.y),
            Vec2::new(lo.x + d, hi.y - d),
            Vec2::new(lo.x, hi.y - r),
        ),
        (
            Vec2::new(lo.x, lo.y + r),
            Vec2::new(lo.x + d, lo.y + d),
            Vec2::new(lo.x + r, lo.y),
        ),
    ];
    for i in 0..4 {
        let (a, b) = sides[i];
        if a.distance(b) > 1e-9 {
            out.push(RawEdge::Line { a, b });
        }
        let (a, mid, b) = arcs[i];
        out.push(RawEdge::Arc { a, mid, b });
    }
}

/// A rectangle as a polygon, rounded corners sampled. A sharp rectangle
/// keeps KiCad's corner order from `start`, which is where each edge's
/// dash pattern begins.
fn rounded_rect_points(start: Vec2, end: Vec2, radius: f64) -> Vec<Vec2> {
    let (lo, hi, r) = rounded_rect_corners(start, end, radius);
    if r <= 1e-9 {
        return vec![
            start,
            Vec2::new(end.x, start.y),
            end,
            Vec2::new(start.x, end.y),
        ];
    }
    const STEPS: usize = 8;
    let centers = [
        (Vec2::new(hi.x - r, lo.y + r), -std::f64::consts::FRAC_PI_2),
        (Vec2::new(hi.x - r, hi.y - r), 0.0),
        (Vec2::new(lo.x + r, hi.y - r), std::f64::consts::FRAC_PI_2),
        (Vec2::new(lo.x + r, lo.y + r), std::f64::consts::PI),
    ];
    let mut points = Vec::with_capacity(4 * (STEPS + 1));
    for (c, from) in centers {
        for k in 0..=STEPS {
            let angle = from + std::f64::consts::FRAC_PI_2 * k as f64 / STEPS as f64;
            points.push(c + Vec2::new(angle.cos(), angle.sin()) * r);
        }
    }
    points
}

fn push_polygon(pts: &[PolyPoint], out: &mut Vec<RawEdge>) {
    let first = match pts.first() {
        Some(PolyPoint::Point(p)) => *p,
        Some(PolyPoint::Arc(a)) => a[0],
        None => return,
    };
    let mut prev = None;
    for pt in pts {
        match *pt {
            PolyPoint::Point(p) => {
                if let Some(q) = prev {
                    out.push(RawEdge::Line { a: q, b: p });
                }
                prev = Some(p);
            }
            PolyPoint::Arc([a, mid, b]) => {
                if let Some(q) = prev
                    && q.distance(a) > 1e-6
                {
                    out.push(RawEdge::Line { a: q, b: a });
                }
                out.push(RawEdge::Arc { a, mid, b });
                prev = Some(b);
            }
        }
    }
    if let Some(q) = prev
        && q.distance(first) > 1e-6
    {
        out.push(RawEdge::Line { a: q, b: first });
    }
}

fn bezier_control_points(pts: &[PolyPoint]) -> Result<[Vec2; 4], Error> {
    let mut out = [Vec2::ZERO; 4];
    let mut n = 0;
    for pt in pts {
        if let PolyPoint::Point(p) = pt
            && n < 4
        {
            out[n] = *p;
            n += 1;
        }
    }
    if n != 4 {
        return Err(Error::Outline("bezier needs four control points"));
    }
    Ok(out)
}

pub(crate) const BEZIER_SEGMENTS: usize = 24;
