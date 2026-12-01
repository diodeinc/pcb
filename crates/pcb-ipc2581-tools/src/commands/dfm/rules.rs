use anyhow::Result;

use super::design::HoleClass;
use super::pdk::{
    AssemblyDiagnostic, BOARD_OUTLINE_RULE_ID, CopperWeight, DrilledHoleKind, HoleKind,
    LayerPosition, Length, LengthLimit, PartialDepth, Pdk, PlatedHoleKind, Profile, ProfileStatus,
    Ratio, RatioLimit, RuleConditions, RuleEntry, SizeLimit, SlotPlating, SoldermaskColor,
    StackupBuild, SurfaceFinish, ThicknessLimit,
};
use super::report::{Severity, ViewRecipe};
use crate::accessors::nominal_copper_weight;

#[derive(Debug, Clone)]
pub(super) struct Rule {
    pub id: String,
    pub authored_id: String,
    pub title: String,
    pub severity: Severity,
    pub comparison: Comparison,
    pub limit: LimitValue,
    pub kind: RuleKind,
    pub conditions: Conditions,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Conditions {
    pub minimum_copper_layers: Option<u32>,
    pub maximum_copper_layers: Option<u32>,
    pub layer: Option<LayerPosition>,
    pub copper_weight_oz: Option<f64>,
    pub assumed_board_thickness: Option<Length>,
    pub assumed_outer_copper_weight_oz: Option<f64>,
    pub assumed_inner_copper_weight_oz: Option<f64>,
}

impl Conditions {
    pub fn requires_stackup(&self) -> bool {
        self.minimum_copper_layers.is_some()
            || self.maximum_copper_layers.is_some()
            || self.copper_weight_oz.is_some()
    }

    pub fn applies_to_design(&self, design: &super::design::Design) -> bool {
        if self.minimum_copper_layers.is_none() && self.maximum_copper_layers.is_none() {
            return true;
        }
        design.stackup.as_ref().is_some_and(|s| {
            let n = s.copper_layers.len() as u32;
            self.minimum_copper_layers.is_none_or(|m| n >= m)
                && self.maximum_copper_layers.is_none_or(|m| n <= m)
        })
    }

    pub fn applies_to_layer(&self, layer: &super::design::CopperLayer) -> bool {
        if self.layer.is_some_and(|p| p != layer.position) {
            return false;
        }
        let Some(req) = self.copper_weight_oz else {
            return true;
        };
        let oz = layer.copper_weight_oz.or(match layer.position {
            LayerPosition::Outer => self.assumed_outer_copper_weight_oz,
            LayerPosition::Inner => self.assumed_inner_copper_weight_oz,
        });
        oz.is_some_and(|w| {
            nominal_copper_weight(w, layer.position == LayerPosition::Outer) == Some(req)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Comparison {
    Minimum,
    Maximum,
}

impl Comparison {
    pub fn label(self) -> &'static str {
        match self {
            Self::Minimum => "minimum",
            Self::Maximum => "maximum",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) enum LimitValue {
    Length(Length),
    Count(u32),
    Ratio(Ratio),
    Allowed(Allowed),
}

#[derive(Debug, Clone)]
pub(super) enum Allowed {
    CopperWeights(Vec<CopperWeight>),
    Thickness(ThicknessLimit),
    Finishes(Vec<SurfaceFinish>),
    Colors(Vec<SoldermaskColor>),
    Size(SizeLimit),
    StackupTemplates {
        tolerance: Length,
        builds: Vec<StackupBuild>,
        thickness: Vec<(Conditions, ThicknessLimit)>,
    },
    DrillSpans(Vec<PartialDepth>),
    EvenCopperLayers,
}

fn join<'a>(it: impl IntoIterator<Item = &'a str>) -> String {
    it.into_iter().collect::<Vec<_>>().join(", ")
}

impl Allowed {
    pub fn describe(&self) -> String {
        match self {
            Self::CopperWeights(w) => join(w.iter().map(CopperWeight::original)),
            Self::Thickness(l) => l.describe(),
            Self::Finishes(f) => join(f.iter().map(|v| v.label())),
            Self::Colors(c) => join(c.iter().map(SoldermaskColor::name)),
            Self::Size(l) => l.describe(),
            Self::StackupTemplates { tolerance, .. } => format!(
                "each dielectric gap within ± {} of a stackup template for the build",
                tolerance.original()
            ),
            Self::DrillSpans(s) => {
                join(std::iter::once("through").chain(s.iter().map(|d| d.label())))
            }
            Self::EvenCopperLayers => "an even copper layer count".to_owned(),
        }
    }
}

impl LimitValue {
    pub fn length(&self) -> &Length {
        let Self::Length(v) = self else {
            unreachable!()
        };
        v
    }
    pub fn count(&self) -> u32 {
        let Self::Count(v) = self else { unreachable!() };
        *v
    }
    pub fn ratio(&self) -> f64 {
        let Self::Ratio(v) = self else { unreachable!() };
        v.value()
    }
    pub fn allowed(&self) -> &Allowed {
        let Self::Allowed(v) = self else {
            unreachable!()
        };
        v
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RuleKind {
    AssemblyDiagnostic(AssemblyDiagnostic),
    CopperLayerCount,
    CopperLayerParity,
    HoleDiameter(HoleClass),
    HoleAspectRatio(HoleClass),
    SlotWidth(SlotPlating),
    HolePairClearance(HoleClass, HoleClass),
    HoleToBoardEdgeClearance(HoleClass),
    SlotToBoardEdgeClearance(SlotPlating),
    AnnularRing(HoleClass),
    PlatedSlotEnclosure,
    HoleToCopperClearance(HoleClass),
    SlotToCopperClearance(SlotPlating),
    LineworkToCopperClearance(Linework),
    BoardArrayPairClearance,
    CopperFeatureWidth(CopperUse),
    CopperClearance(CopperUse),
    SoldermaskWeb,
    CopperWeight(LayerPosition),
    BoardThickness,
    DielectricGaps,
    SurfaceFinish,
    SoldermaskColor,
    BoardSize,
    BoardOutline,
    DrillSpans,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CopperUse {
    Functional,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Linework {
    VScore,
    BoardEdge,
}

pub(super) struct Semantics {
    pub subject: &'static str,
    pub quantity: &'static str,
    pub method: &'static str,
    pub finding_title: String,
    pub quantity_label: String,
    pub witness_roles: Option<[&'static str; 2]>,
    pub pools: Pools,
    pub view: ViewRecipe,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Pools(u32);

impl Pools {
    pub const NONE: Self = Self(0);
    pub const STACKUP: Self = Self(1 << 0);
    pub const HOLES: Self = Self(1 << 1);
    pub const COPPER: Self = Self(1 << 2);
    pub const CONDUCTOR_OWNERSHIP: Self = Self(1 << 3);
    pub const HOLE_LANDS: Self = Self(1 << 6);
    pub const SLOT_LANDS: Self = Self(1 << 7);
    pub const RESOLVED_DRILL_SPANS: Self = Self(1 << 8);
    pub const MASKS: Self = Self(1 << 9);
    pub const SCORES: Self = Self(1 << 10);
    pub const BOARD_OUTLINES: Self = Self(1 << 11);
    pub const BOARD_ARRAYS: Self = Self(1 << 12);
    pub const SLOTS: Self = Self(1 << 13);
    pub const COMPONENTS: Self = Self(1 << 14);
    pub const COMPONENT_TERMINATIONS: Self = Self(1 << 15);
    pub const SLOT_WIDTHS: Self = Self(1 << 16);
    pub const NET_SHORTS: Self = Self(1 << 17);
    pub fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

impl std::ops::BitOr for Pools {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl RuleKind {
    pub fn semantics(self) -> Semantics {
        use Pools as P;
        const DRILLS: &[&str] = &["drills", "board_outlines"];
        const COPPER: &[&str] = &["copper", "board_outlines"];
        const COPPER_DRILLS: &[&str] = &["copper", "drills", "board_outlines"];
        const STACKUP: &[&str] = &["stackup"];
        let spatial = !matches!(
            self,
            Self::CopperLayerCount
                | Self::CopperLayerParity
                | Self::AssemblyDiagnostic(_)
                | Self::CopperWeight(_)
                | Self::BoardThickness
                | Self::DielectricGaps
                | Self::SurfaceFinish
                | Self::SoldermaskColor
                | Self::BoardSize
                | Self::BoardOutline
                | Self::DrillSpans
        );
        macro_rules! sem {
            ($($p:pat => [$vk:expr, $vt:expr, $vf:expr; $sub:expr, $qty:expr, $m:expr; $ft:expr, $ql:expr; $w:expr; $pl:expr]),+ $(,)?) => {
                match self {
                    $($p => Semantics {
                        subject: $sub, quantity: $qty, method: $m,
                        finding_title: $ft.into(), quantity_label: $ql.into(),
                        witness_roles: $w, pools: $pl,
                        view: ViewRecipe { kind: $vk, title: $vt, spatial, features: ($vf as &[&str]).to_vec() },
                    }),+
                }
            };
        }
        sem! {
            Self::AssemblyDiagnostic(d) => ["assembly_readiness", "Assembly readiness", &[]; "component", "assembly_diagnostic_count", "assembly_component_diagnostics"; assembly_title(d), "assembly diagnostic count"; None; P::COMPONENTS | if d == AssemblyDiagnostic::MissingPhysicalTerminations { P::COMPONENT_TERMINATIONS } else { P::NONE }],
            Self::CopperLayerCount => ["copper_layer_count", "Copper layer count", STACKUP; "stackup", "copper_layer_count", "physical_stackup_conductive_layer_count"; "Copper layer count is outside the supported range", "copper layer count"; None; P::STACKUP],
            Self::CopperLayerParity => ["copper_layer_count", "Copper layer count", STACKUP; "stackup", "copper_layer_count", "physical_stackup_conductive_layer_count_parity"; "Copper layer count is odd", "copper layer count"; None; P::STACKUP],
            Self::HoleDiameter(c) => ["hole_diameter", "Hole diameter", DRILLS; "hole", "hole_diameter", "ipc_hole_diameter"; format!("{} hole is below minimum diameter", c.label()), format!("{} hole diameter", c.label()); Some(["hole_boundary", "hole_boundary"]); P::HOLES],
            Self::HoleAspectRatio(c) => ["hole_aspect_ratio", "Plated-hole aspect ratio", DRILLS; "hole", "plated_hole_aspect_ratio", "physical_drilled_span_thickness_over_finished_hole_diameter"; format!("{} hole exceeds maximum aspect ratio", c.label()), format!("{} hole aspect ratio", c.label()); None; P::STACKUP | P::HOLES],
            Self::SlotWidth(p) => ["slot_width", "Slot width", DRILLS; "slot", "slot_width", "ipc_slot_width_or_outline_medial_axis_width"; format!("{} slot is below minimum width", slot_label(p)), format!("{} routed slot width", slot_label(p)); Some(["first_slot_boundary", "second_slot_boundary"]); P::SLOTS | P::SLOT_WIDTHS],
            Self::HolePairClearance(a, b) => ["hole_clearance", "Hole-to-hole clearance", DRILLS; "hole", "hole_edge_to_hole_edge_clearance", "circle_edge_distance"; format!("{}-to-{} hole clearance is below minimum", a.label(), b.label()), format!("{}-to-{} hole edge-to-edge clearance", a.label(), b.label()); Some(["first_hole_boundary", "second_hole_boundary"]); P::HOLES],
            Self::HoleToBoardEdgeClearance(c) => ["hole_to_board_edge_clearance", "Hole-to-board-edge clearance", DRILLS; "hole", "hole_edge_to_board_edge_clearance", "circle_to_enclosing_physical_profile_boundary"; format!("{} hole is too close to the board edge", c.label()), format!("{} hole-to-board-edge clearance", c.label()); Some(["hole_boundary", "board_outline"]); P::HOLES | P::BOARD_OUTLINES],
            Self::SlotToBoardEdgeClearance(p) => ["slot_to_board_edge_clearance", "Slot-to-board-edge clearance", DRILLS; "slot", "slot_edge_to_board_edge_clearance", "materialized_slot_to_enclosing_physical_profile_boundary"; format!("{} slot is too close to the board edge", slot_label(p)), format!("{} routed-slot-to-board-edge clearance", slot_label(p)); Some(["slot_boundary", "board_outline"]); P::SLOTS | P::BOARD_OUTLINES],
            Self::PlatedSlotEnclosure => ["plated_slot_enclosure", "Plated-slot copper enclosure", COPPER_DRILLS; "slot_layer_pair", "plated_slot_copper_enclosure", "materialized_slot_to_cavity_filled_copper_boundary"; "Plated-slot copper enclosure is below minimum", "plated-slot copper enclosure"; Some(["slot_boundary", "copper_boundary"]); P::STACKUP | P::SLOTS | P::COPPER | P::SLOT_LANDS | P::RESOLVED_DRILL_SPANS],
            Self::AnnularRing(c) => ["annular_ring", "Annular ring", COPPER_DRILLS; "hole_layer_pair", "annular_ring", "maximal_centered_disk_minus_hole_radius"; format!("{} annular ring is below minimum", c.label()), format!("{} annular ring", c.label()); Some(["hole_boundary", "copper_boundary"]); P::HOLES | P::COPPER | P::HOLE_LANDS],
            Self::HoleToCopperClearance(c) => ["hole_to_copper_clearance", "Hole-to-copper clearance", COPPER_DRILLS; "hole_layer_pair", "hole_edge_to_unrelated_copper_clearance", "analytic_circle_to_attributed_composed_copper_distance"; format!("{} hole clearance to unrelated copper is below minimum", c.label()), format!("{} hole edge-to-unrelated-copper clearance", c.label()); Some(["drilled_hole", "offending_copper"]); P::HOLES | P::COPPER | P::NET_SHORTS | P::HOLE_LANDS | P::RESOLVED_DRILL_SPANS],
            Self::SlotToCopperClearance(p) => ["slot_to_copper_clearance", "Slot-to-copper clearance", COPPER_DRILLS; "slot_layer_pair", "slot_edge_to_unrelated_copper_clearance", "materialized_slot_to_attributed_composed_copper_distance"; format!("{} slot clearance to unrelated copper is below minimum", slot_label(p)), format!("{} slot edge-to-unrelated-copper clearance", slot_label(p)); Some(["routed_slot", "offending_copper"]); P::STACKUP | P::SLOTS | P::COPPER | P::NET_SHORTS | P::SLOT_LANDS | P::RESOLVED_DRILL_SPANS],
            Self::LineworkToCopperClearance(Linework::VScore) => ["vscore_clearance", "V-score clearance", &["copper", "scores", "board_outlines"]; "score_layer_pair", "vscore_centerline_to_copper_clearance", "segment_to_filled_region_boundary"; "V-score centerline is too close to copper", "V-score centerline-to-copper clearance"; Some(["vscore_centerline", "copper_boundary"]); P::SCORES | P::COPPER],
            Self::LineworkToCopperClearance(Linework::BoardEdge) => ["board_edge_clearance", "Board-edge clearance", COPPER; "outline_layer_pair", "board_edge_to_copper_clearance", "segment_to_filled_region_boundary"; "Board edge is too close to copper", "board-edge-to-copper clearance"; Some(["board_outline", "copper_boundary"]); P::BOARD_OUTLINES | P::COPPER],
            Self::BoardArrayPairClearance => ["array_spacing", "Array spacing", &["array_outlines"]; "array_pair", "board_array_outline_spacing", "filled_profile_boundary_distance"; "Board arrays are too close together", "board-array outline spacing"; Some(["first_board_array", "second_board_array"]); P::BOARD_ARRAYS],
            Self::CopperFeatureWidth(cu) => ["copper_width", "Copper width", COPPER; "copper_layer", "copper_feature_width", "opening_candidate_then_medial_axis_width"; match cu { CopperUse::Functional => "Copper feature is below minimum width", CopperUse::Text => "Copper text detail is below minimum width" }, "copper feature width"; Some(["first_boundary", "second_boundary"]); P::COPPER],
            Self::CopperClearance(cu) => ["copper_clearance", "Copper clearance", COPPER; "conductor_pair", "copper_to_copper_clearance", "distinct_conductor_boundary_distance"; match cu { CopperUse::Functional => "Copper spacing is below minimum", CopperUse::Text => "Copper text spacing is below minimum" }, "copper-to-copper clearance"; Some(["first_conductor", "second_conductor"]); P::COPPER | P::CONDUCTOR_OWNERSHIP | P::NET_SHORTS | P::HOLES | P::SLOTS],
            Self::SoldermaskWeb => ["soldermask_web", "Soldermask web", &["mask_openings", "board_outlines"]; "soldermask_layer", "soldermask_web_width", "closing_candidate_then_medial_axis_width"; "Soldermask web is below minimum", "soldermask web width"; Some(["first_boundary", "second_boundary"]); P::MASKS],
            Self::CopperWeight(p) => ["copper_weight", "Copper weight", STACKUP; "copper_layer", "copper_weight", "physical_stackup_standard_copper_weight"; format!("Copper weight is not supported on an {} layer", position_label(p)), format!("{} copper weight", position_label(p)); None; P::STACKUP],
            Self::BoardThickness => ["board_thickness", "Board thickness", STACKUP; "stackup", "finished_board_thickness", "physical_stackup_thickness_against_nominal_tolerance"; "Board thickness is not a supported finished thickness", "finished board thickness"; None; P::STACKUP],
            Self::DielectricGaps => ["dielectric_gaps", "Dielectric gaps", STACKUP; "stackup", "dielectric_gaps", "physical_stackup_dielectric_gaps_against_stackup_templates"; "Stackup matches no stackup template for its build", "copper-to-copper dielectric gaps"; None; P::STACKUP],
            Self::SurfaceFinish => ["surface_finish", "Surface finish", &[]; "board", "surface_finish", "ipc_2581_surface_finish_spec"; "Surface finish is not supported", "surface finish"; None; P::NONE],
            Self::SoldermaskColor => ["soldermask_color", "Soldermask color", &[]; "soldermask_layer", "soldermask_color", "ipc_2581_soldermask_spec_color"; "Soldermask color is not supported", "soldermask color"; None; P::NONE],
            Self::BoardSize => ["board_size", "Board size", &[]; "board", "board_extents", "layout_profile_bounding_box"; "Board size is outside the supported range", "board extents"; None; P::NONE],
            Self::BoardOutline => ["board_outline", "Board outline", &[]; "board", "missing_board_outline_count", "layout_profile_presence"; "Board has no outline", "missing board outline count"; None; P::NONE],
            Self::DrillSpans => ["drill_spans", "Drill spans", DRILLS; "hole", "unsupported_drill_span_count", "declared_drill_span_against_profile_support"; "Drill span the profile does not state it drills", "blind or buried hole and slot count"; None; P::HOLES | P::SLOTS],
        }
    }
}

impl Rule {
    pub fn finding_title(&self) -> String {
        match (self.kind, self.comparison) {
            (RuleKind::CopperLayerCount, Comparison::Minimum) => {
                "Copper layer count is below the minimum".into()
            }
            (RuleKind::CopperLayerCount, Comparison::Maximum) => {
                "Copper layer count exceeds the maximum".into()
            }
            (kind, _) => kind.semantics().finding_title,
        }
    }

    pub fn pools(&self, has_stackup: bool) -> Pools {
        let spans = matches!(
            self.kind,
            RuleKind::HoleToCopperClearance(_)
                | RuleKind::AnnularRing(_)
                | RuleKind::HolePairClearance(_, _)
                | RuleKind::DrillSpans
        );
        let p = self.kind.semantics().pools;
        if self.conditions.requires_stackup() || (spans && has_stackup) {
            p | Pools::STACKUP
        } else {
            p
        }
    }
}

pub(super) fn pools(rules: &[Rule], has_stackup: bool) -> Pools {
    rules.iter().fold(Pools::NONE, |u, r| {
        let p = r.pools(has_stackup);
        u | if r.kind == RuleKind::LineworkToCopperClearance(Linework::BoardEdge) {
            p | Pools::HOLES | Pools::HOLE_LANDS
        } else {
            p
        }
    })
}

pub(super) fn position_label(p: LayerPosition) -> &'static str {
    match p {
        LayerPosition::Outer => "outer",
        LayerPosition::Inner => "inner",
    }
}

fn assembly_title(d: AssemblyDiagnostic) -> &'static str {
    match d {
        AssemblyDiagnostic::MissingPopulation => "Components have explicit population states",
        AssemblyDiagnostic::ConflictingPopulation => "Components have consistent population states",
        AssemblyDiagnostic::MissingReferenceDesignator => "Components have reference designators",
        AssemblyDiagnostic::MissingPackage => "Populated components have resolved packages",
        AssemblyDiagnostic::MissingPhysicalTerminations => {
            "Populated solder-mounted components have physical terminations"
        }
        AssemblyDiagnostic::NonstandardBottomRotation => {
            "Bottom-side component rotations are in standard form"
        }
    }
}

pub(super) fn lower(pdk: &Pdk, selected_profile: Option<&str>) -> Result<Vec<Rule>> {
    use {Allowed as A, RuleKind as K};
    pdk.validate_rule_references()?;
    let (pname, profile) = pdk.selected_profile(selected_profile)?;
    anyhow::ensure!(
        profile.status != ProfileStatus::MetadataOnly,
        "PDK profile '{pname}' is metadata-only; executable numeric rules are required before it can run DFM checks"
    );
    let mut rules: Vec<_> = pdk
        .rules
        .assembly
        .diagnostic
        .iter()
        .filter(|r| r.metadata.applies_to(pname))
        .map(|r| {
            let d = r.select.diagnostic;
            let sev = if d == AssemblyDiagnostic::NonstandardBottomRotation {
                Severity::Warning
            } else {
                Severity::Error
            };
            Rule {
                severity: sev,
                ..builtin_rule(
                    &r.metadata.id,
                    assembly_title(d),
                    LimitValue::Count(0),
                    K::AssemblyDiagnostic(d),
                )
            }
        })
        .collect();
    rules.extend(support(profile));

    let sel = (pname, profile);
    let (dr, cu, st, bd) = (
        &pdk.rules.drilling,
        &pdk.rules.copper,
        &pdk.rules.stackup,
        &pdk.rules.board,
    );
    macro_rules! slen {
        ($($f:expr => |$s:ident| ($t:expr, $k:expr);)+) => {$(
            for r in $f {
                let $s = &r.select;
                rules.extend(lower_length(r, sel, format!("Minimum {}", $t), $k));
            }
        )+};
    }
    macro_rules! prop {
        ($($f:expr => ($t:expr, $k:expr, $a:expr);)+) => {$(
            for r in $f {
                rules.extend(lower_one(r, sel, $t, $k, |l| LimitValue::Allowed(($a)(l))));
            }
        )+};
    }
    let (hc, dhc, sl) = (hole_class, drilled_hole_class, slot_label);
    slen! {
        &dr.hole_diameter => |s| (format!("{} hole diameter", dhc(s.hole).label()), K::HoleDiameter(dhc(s.hole)));
    }
    for r in &dr.hole_aspect_ratio {
        let c = match r.select.hole {
            PlatedHoleKind::Via => HoleClass::Via,
            PlatedHoleKind::Pth => HoleClass::Pth,
        };
        let t = format!("Maximum {} hole aspect ratio", c.label());
        rules.extend(lower_one(
            r,
            sel,
            &t,
            K::HoleAspectRatio(c),
            |l: &RatioLimit| LimitValue::Ratio(l.maximum.clone()),
        ));
    }
    slen! {
        &dr.slot_width => |s| (format!("{} routed slot width", sl(s.plating)), K::SlotWidth(s.plating));
        &dr.hole_to_hole_clearance => |s| (format!("{}-to-{} hole clearance", hc(s.first_hole).label(), hc(s.second_hole).label()), K::HolePairClearance(hc(s.first_hole), hc(s.second_hole)));
        &dr.hole_to_board_edge_clearance => |s| (format!("{} hole-to-board-edge clearance", hc(s.hole).label()), K::HoleToBoardEdgeClearance(hc(s.hole)));
        &dr.slot_to_board_edge_clearance => |s| (format!("{} routed-slot-to-board-edge clearance", sl(s.plating)), K::SlotToBoardEdgeClearance(s.plating));
        &cu.annular_ring => |s| (format!("{} annular ring", hc(s.hole).label()), K::AnnularRing(hc(s.hole)));
        &cu.hole_clearance => |s| (format!("{} hole-to-copper clearance", hc(s.hole).label()), K::HoleToCopperClearance(hc(s.hole)));
        &cu.slot_clearance => |s| (format!("{} slot-to-copper clearance", sl(s.plating)), K::SlotToCopperClearance(s.plating));
    }
    for (rs, title, kind) in [
        (
            &cu.plated_slot_enclosure,
            "plated-slot copper enclosure",
            K::PlatedSlotEnclosure,
        ),
        (
            &cu.board_edge_clearance,
            "board-edge-to-copper clearance",
            K::LineworkToCopperClearance(Linework::BoardEdge),
        ),
        (
            &cu.vscore_clearance,
            "V-score centerline-to-copper clearance",
            K::LineworkToCopperClearance(Linework::VScore),
        ),
        (
            &pdk.rules.soldermask.web,
            "soldermask web",
            K::SoldermaskWeb,
        ),
        (
            &pdk.rules.panelization.board_spacing,
            "spacing between board-array outlines",
            K::BoardArrayPairClearance,
        ),
    ] {
        for r in rs {
            rules.extend(lower_length(r, sel, format!("Minimum {title}"), kind));
        }
    }
    for (rs, title, kind) in [
        (
            &cu.feature_width,
            "Minimum copper feature width",
            K::CopperFeatureWidth as fn(_) -> K,
        ),
        (
            &cu.clearance,
            "Minimum copper-to-copper clearance",
            K::CopperClearance,
        ),
    ] {
        for r in rs {
            for rule in lower_length(r, sel, title.into(), kind(CopperUse::Functional)) {
                let id = required_tier(&rule.id).map_or_else(
                    || format!("{}.text", rule.id),
                    |q| format!("{q}.text.preferred"),
                );
                let text = Rule {
                    id,
                    title: format!("{} (text)", rule.title),
                    severity: Severity::Warning,
                    kind: kind(CopperUse::Text),
                    ..rule.clone()
                };
                rules.extend([rule, text]);
            }
        }
    }
    prop! {
        &st.board_thickness => ("Standard finished board thickness", K::BoardThickness, |l: &ThicknessLimit| A::Thickness(l.clone()));
    }
    for r in &st.copper_weight {
        let p = r.select.position;
        let t = format!("Allowed {} copper weight", position_label(p));
        rules.extend(lower_one(r, sel, &t, K::CopperWeight(p), |l| {
            LimitValue::Allowed(A::CopperWeights(l.allowed.clone()))
        }));
    }
    let thickness: Vec<_> = rules
        .iter()
        .filter_map(|r| match &r.limit {
            LimitValue::Allowed(A::Thickness(l)) => Some((r.conditions.clone(), l.clone())),
            _ => None,
        })
        .collect();
    prop! {
        &st.dielectric_gaps => ("Stackup template dielectric gaps", K::DielectricGaps, |l: &super::pdk::DielectricGapLimit| A::StackupTemplates { tolerance: l.tolerance.clone(), builds: pdk.stackup_builds.clone(), thickness: thickness.clone() });
        &bd.surface_finish => ("Allowed surface finish", K::SurfaceFinish, |l: &super::pdk::AllowedLimit<SurfaceFinish>| A::Finishes(l.allowed.clone()));
        &bd.soldermask_color => ("Allowed soldermask color", K::SoldermaskColor, |l: &super::pdk::AllowedLimit<SoldermaskColor>| A::Colors(l.allowed.clone()));
        &bd.size => ("Board size", K::BoardSize, |l: &SizeLimit| A::Size(l.clone()));
    }
    Ok(rules)
}

fn builtin_rule(id: &str, title: &str, limit: LimitValue, kind: RuleKind) -> Rule {
    Rule {
        id: id.into(),
        authored_id: id.into(),
        title: title.into(),
        severity: Severity::Error,
        comparison: Comparison::Maximum,
        limit,
        kind,
        conditions: Conditions::default(),
    }
}

pub(super) fn board_outline() -> Rule {
    builtin_rule(
        BOARD_OUTLINE_RULE_ID,
        "Board outline",
        LimitValue::Count(0),
        RuleKind::BoardOutline,
    )
}

pub(super) const DRILL_SPANS_RULE_ID: &str = "profile.support.drill_spans";

pub(super) fn drill_spans(profile: &Profile) -> Rule {
    let lim = LimitValue::Allowed(Allowed::DrillSpans(profile.support.drill_spans.clone()));
    builtin_rule(
        DRILL_SPANS_RULE_ID,
        "Profile drill spans",
        lim,
        RuleKind::DrillSpans,
    )
}

pub(super) fn support(profile: &Profile) -> Vec<Rule> {
    use {Allowed as A, Comparison as C, LimitValue as L, RuleKind as K};
    let s = &profile.support;
    let cond = conditions(&RuleConditions::default(), profile);
    let mut out = Vec::new();
    let mut add = |key: &str, title: &str, comparison, limit, kind| {
        let id = format!("profile.support.{key}");
        let authored_id = id
            .trim_end_matches(".minimum")
            .trim_end_matches(".maximum")
            .into();
        out.push(Rule {
            id,
            authored_id,
            title: format!("Profile {title}"),
            severity: Severity::Error,
            comparison,
            limit,
            kind,
            conditions: cond.clone(),
        });
    };
    if let Some(r) = &s.copper_layers {
        if let Some(m) = r.minimum() {
            add(
                "copper_layers.minimum",
                "minimum copper layer count",
                C::Minimum,
                L::Count(m),
                K::CopperLayerCount,
            );
        }
        if let Some(m) = r.maximum() {
            add(
                "copper_layers.maximum",
                "maximum copper layer count",
                C::Maximum,
                L::Count(m),
                K::CopperLayerCount,
            );
        }
    }
    let mut opt = |key, title, lim: Option<A>, kind| {
        if let Some(lim) = lim {
            add(key, title, C::Maximum, L::Allowed(lim), kind);
        }
    };
    opt(
        "even_copper_layers",
        "even copper layer count",
        s.even_copper_layers.then_some(A::EvenCopperLayers),
        K::CopperLayerParity,
    );
    opt(
        "outer_copper_weight",
        "outer copper weight",
        s.outer_copper_weight.clone().map(A::CopperWeights),
        K::CopperWeight(LayerPosition::Outer),
    );
    opt(
        "inner_copper_weight",
        "inner copper weight",
        s.inner_copper_weight.clone().map(A::CopperWeights),
        K::CopperWeight(LayerPosition::Inner),
    );
    opt(
        "board_thickness",
        "finished board thickness",
        s.board_thickness.clone().map(A::Thickness),
        K::BoardThickness,
    );
    opt(
        "surface_finish",
        "surface finish",
        s.surface_finish.clone().map(A::Finishes),
        K::SurfaceFinish,
    );
    opt(
        "soldermask_color",
        "soldermask color",
        s.soldermask_color.clone().map(A::Colors),
        K::SoldermaskColor,
    );
    out
}

fn lower_entry<E: RuleEntry>(
    entry: &E,
    pname: &str,
    lower: impl Fn(&str, &str, &E::Limit, &RuleConditions) -> Vec<Rule>,
) -> Vec<Rule> {
    let (meta, limit, cases) = entry.parts();
    if !meta.applies_to(pname) {
        return Vec::new();
    }
    match limit {
        Some(l) => lower(&meta.id, &meta.id, l, &RuleConditions::default()),
        None => cases
            .iter()
            .flat_map(|c| {
                lower(
                    &format!("{}.{}", meta.id, c.id),
                    &meta.id,
                    &c.limit,
                    &c.when,
                )
            })
            .collect(),
    }
}

fn lower_length<E: RuleEntry<Limit = LengthLimit>>(
    entry: &E,
    (pname, profile): (&str, &Profile),
    title: String,
    kind: RuleKind,
) -> Vec<Rule> {
    lower_entry(entry, pname, |id, authored, lim, when| {
        let cond = conditions(when, profile);
        let tier = |suf: &str, t: String, sev, l: &Length| Rule {
            id: format!("{id}{suf}"),
            authored_id: authored.into(),
            title: t,
            severity: sev,
            comparison: Comparison::Minimum,
            limit: LimitValue::Length(l.clone()),
            kind,
            conditions: cond.clone(),
        };
        lim.minimum
            .as_ref()
            .map(|m| tier("", title.clone(), Severity::Error, m))
            .into_iter()
            .chain(lim.preferred.as_ref().map(|p| {
                tier(
                    ".preferred",
                    format!("{title} (preferred)"),
                    Severity::Warning,
                    p,
                )
            }))
            .collect()
    })
}

fn lower_one<E: RuleEntry>(
    entry: &E,
    (pname, profile): (&str, &Profile),
    title: &str,
    kind: RuleKind,
    val: impl Fn(&E::Limit) -> LimitValue,
) -> Vec<Rule> {
    lower_entry(entry, pname, |id, authored, lim, when| {
        vec![Rule {
            id: id.into(),
            authored_id: authored.into(),
            title: title.into(),
            severity: Severity::Error,
            comparison: Comparison::Maximum,
            limit: val(lim),
            kind,
            conditions: conditions(when, profile),
        }]
    })
}

pub(super) fn required_tier(id: &str) -> Option<&str> {
    id.strip_suffix(".preferred")
}

fn conditions(rule: &RuleConditions, profile: &Profile) -> Conditions {
    let (cl, cu, d) = (
        rule.copper_layers.as_ref(),
        rule.copper.as_ref(),
        &profile.defaults,
    );
    Conditions {
        minimum_copper_layers: cl.and_then(super::pdk::CountRange::minimum),
        maximum_copper_layers: cl.and_then(super::pdk::CountRange::maximum),
        layer: cu.map(|c| c.position),
        copper_weight_oz: cu.and_then(|c| c.weight.as_ref()).map(CopperWeight::ounces),
        assumed_board_thickness: d.board_thickness.clone(),
        assumed_outer_copper_weight_oz: d.outer_copper_weight.as_ref().map(CopperWeight::ounces),
        assumed_inner_copper_weight_oz: d.inner_copper_weight.as_ref().map(CopperWeight::ounces),
    }
}

fn hole_class(k: HoleKind) -> HoleClass {
    match k {
        HoleKind::Via => HoleClass::Via,
        HoleKind::Pth => HoleClass::Pth,
        HoleKind::Npth => HoleClass::Npth,
    }
}

fn drilled_hole_class(k: DrilledHoleKind) -> HoleClass {
    match k {
        DrilledHoleKind::Via => HoleClass::Via,
        DrilledHoleKind::Pth => HoleClass::Pth,
        DrilledHoleKind::Npth => HoleClass::Npth,
        DrilledHoleKind::MouseBite => HoleClass::MouseBite,
    }
}

pub(super) fn slot_label(p: SlotPlating) -> &'static str {
    match p {
        SlotPlating::Plated => "plated",
        SlotPlating::Nonplated => "non-plated",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lowers_profile_selected_hole_clearance_tiers_and_conditions() {
        let pdk = Pdk::parse(
            r#"schema_version = 2
default_profile = "a"

[pdk]
id = "test"
name = "Test"
revision = "1"

[profiles.a]
name = "A"

[profiles.b]
name = "B"

[[rules.copper.hole_clearance]]
id = "via-clearance"
profiles = ["a"]
select = { hole = "via" }
cases = [
  { id = "outer-1oz", when = { copper = { position = "outer", weight = "1 oz" } }, limit = { minimum = "0.20 mm", preferred = "0.25 mm" } },
  { id = "inner", when = { copper = { position = "inner" } }, limit = { minimum = "0.18 mm" } },
]

[[rules.copper.hole_clearance]]
id = "npth-clearance"
profiles = ["b"]
select = { hole = "npth" }
limit = { minimum = "0.30 mm" }
"#,
        )
        .unwrap();

        let lowered = lower(&pdk, Some("a")).unwrap();
        assert_eq!(lowered.len(), 3);
        assert_eq!(lowered[0].id, "via-clearance.outer-1oz");
        assert_eq!(lowered[1].id, "via-clearance.outer-1oz.preferred");
        assert_eq!(lowered[2].id, "via-clearance.inner");
        assert_eq!(lowered[0].severity, Severity::Error);
        assert_eq!(lowered[1].severity, Severity::Warning);
        assert_eq!(lowered[0].conditions.layer, Some(LayerPosition::Outer));
        assert_eq!(lowered[0].conditions.copper_weight_oz, Some(1.0));
        assert_eq!(lowered[2].conditions.layer, Some(LayerPosition::Inner));
        assert!(matches!(
            lowered[0].kind,
            RuleKind::HoleToCopperClearance(HoleClass::Via)
        ));
        assert_eq!(lowered[1].limit.length().millimeters(), 0.25);
    }

    #[test]
    fn a_stated_thickness_matches_the_standard_weight_it_approximates() {
        use super::super::design::CopperLayer;
        use super::super::report::LayerRef;
        let layer = |thickness_mm: f64| CopperLayer {
            layer: LayerRef {
                name: "L".to_owned(),
                function: "SIGNAL".to_owned(),
                side: Some("top"),
            },
            position: LayerPosition::Outer,
            copper_weight_oz: Some(thickness_mm / 0.0348),
            image: pcb_ir::geom::ContourSet::empty(pcb_ir::geom::Resolution::default()),
            boundary: pcb_ir::geom::ContourSet::empty(pcb_ir::geom::Resolution::default())
                .prepare_query(),
            scene_source: None,
            conductors: Vec::new(),
            conductors_near: pcb_ir::geom::dfm::BBoxIndex::new(Vec::new()),
            net_shorts: Vec::new(),
            piece_pairs: 0,
            lands: Vec::new(),
        };
        let weighs = |ounces: f64, thickness_mm: f64| {
            Conditions {
                copper_weight_oz: Some(ounces),
                ..Conditions::default()
            }
            .applies_to_layer(&layer(thickness_mm))
        };
        // 1.4 mil foil, 0.07 mm, and 0.5 oz as finished: none is within
        // 0.01 oz of the nominal weight its stackup means.
        for (ounces, thickness_mm) in [(1.0, 0.03556), (2.0, 0.07), (0.5, 0.0152)] {
            assert!(
                weighs(ounces, thickness_mm),
                "{thickness_mm} mm is {ounces} oz"
            );
        }
        assert!(weighs(1.0, 0.030), "1 oz as finished");
        assert!(!weighs(1.0, 0.0152) && !weighs(0.5, 0.035) && !weighs(2.0, 0.035));
        assert!(!weighs(1.0, 0.07) && !weighs(3.0, 0.07) && weighs(3.0, 0.105));
    }

    #[test]
    fn lowers_preferred_only_limit_to_warning() {
        let pdk = Pdk::parse(
            r#"schema_version = 2
default_profile = "standard"

[pdk]
id = "test"
name = "Test"
revision = "1"

[profiles.standard]
name = "Standard"

[[rules.soldermask.web]]
id = "soldermask.minimum_web"
limit = { preferred = "4 mil" }
"#,
        )
        .unwrap();

        let lowered = lower(&pdk, None).unwrap();
        assert_eq!(lowered.len(), 1);
        assert_eq!(lowered[0].id, "soldermask.minimum_web.preferred");
        assert_eq!(lowered[0].severity, Severity::Warning);
        assert_eq!(lowered[0].limit.length().millimeters(), 0.1016);
    }
}
