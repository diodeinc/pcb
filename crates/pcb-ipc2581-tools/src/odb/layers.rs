//! Matrix row planning and per-step lowering: artwork, dielectric, V-cut/score
//! rout, drill, and document layers, plus regularized step profiles.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, Result, bail};
use gerberx2::from_artwork::{ArtworkDocument, ObjectAttributes};
use ipc2581::Symbol;
use ipc2581::types::{LayerFunction, MountType, PackagePinMountType, Side as IpcSide};
use odbpp::from_artwork::{Lowered, Tag, lower_artwork_layer};
use odbpp::write::{Attr, Drill, DrillType2, Features, Layer, LayerType, Polygon, um};
use pcb_ir::dialects::ipc::{
    ArtworkScope, BoardArrayFabricationProfile, Design, FeatureKind, FeatureRole, LayerId,
    LayoutPurpose, LayoutStepKind, PlatingKind, SpecRef,
};
use pcb_ir::dialects::nc;
use pcb_ir::geom::dfm::BBoxIndex;
use pcb_ir::geom::path::ContourBuf;
use pcb_ir::geom::region::simplify_shapes;
use pcb_ir::geom::{
    Affine2, BBox, ContourSet, FillRule, GeometryAccuracy, Point, Polarity, Resolution,
};
use rayon::prelude::*;

use super::nets::segment_distance;
use super::{PlannedStep, stackup};
use crate::accessors::castellations::EdgeHoles;
use crate::gerber::{
    ExportLayerPlan, GerberLayerRole, GerberPart, StandardPrimitives, export_layer_plans,
    gerber_part_for_ipc_view, plan_artwork, standard_primitives, step_plan_artwork,
};
use crate::manufacturing::drill::{XncSpanKey, xnc_span_key};
use crate::manufacturing::{BoardBuild, StackupMaterial};

/// Stroke width used for assembly panel outline drawings, matching Gerber.
const PROFILE_STROKE_WIDTH_MM: f64 = 0.05;

/// Facts discovered while lowering drills, for `misc/metadata.xml` and `misc/userattr`.
#[derive(Debug, Default)]
pub(super) struct DrillSummary {
    pub has_castellated: bool,
    pub has_plated_slots: bool,
    pub step_has_pressfit: Vec<bool>,
    pub step_plugs_vias: Vec<bool>,
}

pub(super) type StepRows = Vec<Vec<Lowered<String>>>;
pub(super) type StepNc = Vec<Vec<(nc::Object, HoleSpecs)>>;
type PlannedRow = (Layer, Vec<Lowered<String>>);
/// The row of backdrills `bd`: the matrix runs top to bottom, so one drilled
/// from the bottom is bottom2top, and its stop layer is named as its row is.
fn backdrill_row(imported: &Design, copper: &[Symbol], bd: Backdrill, steps: usize) -> PlannedRow {
    let name = |n: usize| imported.resolve(copper[n - 1]).to_string();
    let stop = odbpp::write::legal_name(&name(bd.stop)).to_ascii_uppercase();
    let mut attrs = vec![(".backdrill_penetrate_stop_layer".into(), stop)];
    if bd.drilled_from_bottom() {
        attrs.push((".drill_layer_direction".into(), "bottom2top".into()));
    }
    let layer = Layer {
        name: format!("backdrill_l{}_l{}", bd.from, bd.to),
        kind: LayerType::Backdrill,
        dielectric_name: None,
        span: Some((name(bd.from.min(bd.to)), name(bd.from.max(bd.to)))),
        attrs,
    };
    (layer, vec![Lowered::default(); steps])
}

/// A hole fill or coating layer's protection, the copper it spans by number
/// from 1 (`None` when it lies on a side), and its document row if it gets one.
type Mark = (Protection, Option<(usize, usize)>, Option<Layer>);
/// A [`Mark`] with the hole centres it marks in each step.
type ProtectionLayer = (
    Protection,
    Option<(usize, usize)>,
    Option<Layer>,
    Vec<HashSet<(i64, i64)>>,
);

/// Plan every matrix row once for the model and lower each step onto it.
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_layers(
    imported: &Design,
    build: &BoardBuild,
    copper: &[Symbol],
    steps: &[PlannedStep<'_>],
    fab_profile: Option<&BoardArrayFabricationProfile>,
    scope: ArtworkScope,
    include_auxiliary_layers: bool,
    impedances: &[(Symbol, Symbol)],
    resolution: Resolution,
) -> Result<(Vec<Layer>, StepRows, StepNc, DrillSummary)> {
    let part = gerber_part_for_ipc_view(imported, scope)?;
    let primitives = standard_primitives(imported);
    let plans = export_layer_plans(
        imported,
        &imported.layer_definitions,
        include_auxiliary_layers,
    );

    let stackup_by_ref: HashMap<Symbol, (usize, &StackupMaterial)> = build
        .stackup
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .enumerate()
        .map(|(i, m)| (m.layer_ref, (i, m)))
        .collect();

    // 1. Physical artwork, V-cut/score rout, and auxiliary document layers.
    let mut planned: Vec<_> = pcb_ir::pool()
        .install(|| {
            plans
                .par_iter()
                .enumerate()
                .filter_map(|(plan_idx, plan)| {
                    let (kind, rank, place) = match plan.role {
                        GerberLayerRole::Legend => (LayerType::SilkScreen, 0, None),
                        GerberLayerRole::Paste => (LayerType::SolderPaste, 1, None),
                        GerberLayerRole::Soldermask => (LayerType::SolderMask, 2, None),
                        GerberLayerRole::Copper => {
                            let pos = stackup_by_ref
                                .get(&plan.layer.name)
                                .map(|&(idx, _)| idx)
                                .or_else(|| copper.iter().position(|c| *c == plan.layer.name))?;
                            (
                                stackup::copper_layer_type(plan.layer.layer_function),
                                3,
                                Some((1, pos)),
                            )
                        }
                        GerberLayerRole::Vcut | GerberLayerRole::Score => {
                            (LayerType::Rout, 0, Some((4, plan_idx)))
                        }
                        GerberLayerRole::AssemblyDrawing
                        | GerberLayerRole::FabricationDrawing
                        | GerberLayerRole::Glue
                        | GerberLayerRole::AuxiliaryDrawing => {
                            (LayerType::Document, 0, Some((5, plan_idx)))
                        }
                        _ => return None,
                    };
                    let places = match place {
                        Some(p) => vec![p],
                        None => {
                            let (top, bot) = faces(plan.layer.side);
                            [(top, (0, rank)), (bot, (2, 3 - rank))]
                                .into_iter()
                                .filter_map(|(on, p)| on.then_some(p))
                                .collect()
                        }
                    };
                    Some((places, kind, plan))
                })
                .map(|(places, kind, plan)| {
                    let is_vcut =
                        matches!(plan.role, GerberLayerRole::Vcut | GerberLayerRole::Score);
                    let per_step = lower_planned_layer_across_steps(
                        imported,
                        &primitives,
                        plan,
                        steps,
                        part,
                        resolution,
                        is_vcut,
                        impedances,
                    )?;
                    if is_vcut && per_step.iter().all(|l| l.features.is_empty()) {
                        return Ok(Vec::new());
                    }
                    let span = is_vcut
                        .then(|| {
                            let ds = plan.layer.span.map_or(nc::DrillSpan::ThroughBoard, |s| {
                                nc::DrillSpan::FromTo {
                                    from: s.from_layer,
                                    to: s.to_layer,
                                }
                            });
                            copper_span_names(imported, copper, xnc_span_key(copper, &ds))
                        })
                        .flatten();
                    let layer = Layer {
                        name: imported.resolve(plan.layer.name).to_string(),
                        kind,
                        dielectric_name: None,
                        span,
                        attrs: stackup_by_ref
                            .get(&plan.layer.name)
                            .map(|&(_, m)| stackup::layer_attrs(kind, m))
                            .unwrap_or_default(),
                    };
                    let mut rows = Vec::with_capacity(places.len());
                    for &place in &places[..places.len() - 1] {
                        rows.push((place, layer.clone(), per_step.clone()));
                    }
                    if let Some(&last) = places.last() {
                        rows.push((last, layer, per_step));
                    }
                    Ok(rows)
                })
                .collect::<Result<Vec<_>>>()
        })?
        .into_iter()
        .flatten()
        .collect();

    // 2. Dielectric rows interleaved between copper layers.
    for (idx, layer) in stackup::dielectric_rows(build) {
        planned.push(((1, idx), layer, vec![Lowered::default(); steps.len()]));
    }

    // 3. Drill rows across all steps, by plating and copper span, then the
    // documents of the vias filled, capped or plugged, as KiCad orders them.
    let protection = hole_protection(imported, copper, steps)?;
    let (drills, step_ncs, summary) =
        drill_rows_across_steps(imported, copper, steps, scope, protection)?;
    for (idx, (layer, per_step)) in drills.into_iter().enumerate() {
        planned.push(((3, idx), layer, per_step));
    }

    // 4. Fabrication panel assembly-panel outline drawing.
    if let Some(fab) = fab_profile
        && let Some((layer, per_step)) =
            assembly_panel_outline_row(imported, steps, fab, resolution)?
    {
        planned.push(((5, usize::MAX), layer, per_step));
    }

    planned.sort_by_key(|(place, _, _)| *place);

    let mut layers = Vec::with_capacity(planned.len());
    let mut step_rows: StepRows = (0..steps.len())
        .map(|_| Vec::with_capacity(planned.len()))
        .collect();
    for (_, layer, per_step) in planned {
        layers.push(layer);
        for (dst, lowered) in step_rows.iter_mut().zip(per_step) {
            dst.push(lowered);
        }
    }
    Ok((layers, step_rows, step_ncs, summary))
}

/// Lower one planned layer across all steps natively.
///
/// ODB++ paints nested steps before the parent step's own features. When a
/// non-root step emits clear (`Polarity::Clear`) geometry and another step or
/// repeated instance also paints this layer, ODB++ cannot express cross-step
/// final cutouts natively, so only that layer falls back to flattened artwork
/// on the root step.
#[allow(clippy::too_many_arguments)]
fn lower_planned_layer_across_steps(
    imported: &Design,
    primitives: &StandardPrimitives<'_>,
    plan: &ExportLayerPlan<'_>,
    steps: &[PlannedStep<'_>],
    part: GerberPart,
    resolution: Resolution,
    force_vcut: bool,
    impedances: &[(Symbol, Symbol)],
) -> Result<Vec<Lowered<String>>> {
    let tag_fn = |meta: &ObjectAttributes| {
        let mut t = tag(meta);
        if force_vcut && !t.attrs.contains(&Attr::set(".vcut")) {
            t.attrs.push(Attr::set(".vcut"));
        }
        if let Some(spec) = &meta.impedance
            && let Some(id) = impedances
                .iter()
                .position(|&(layer, s)| layer == plan.layer.name && imported.resolve(s) == spec)
        {
            t.attrs.push(Attr::set(".imp_line"));
            t.attrs
                .push(Attr::number(".imp_constraint_id", id as i64 + 1));
        }
        t
    };

    let artworks = steps
        .iter()
        .map(|step| step_plan_artwork(imported, primitives, plan, step.id, part, resolution))
        .collect::<Result<Vec<_>>>()?;

    if needs_layer_flattening(&artworks, steps) {
        let flat = plan_artwork(
            imported,
            primitives,
            plan,
            part,
            ArtworkScope::ArrayFlattened,
            resolution,
        )?;
        let lowered = lower_artwork_layer(&flat, resolution.accuracy, tag_fn)?;
        let mut per_step = vec![Lowered::default(); steps.len()];
        *per_step.last_mut().expect("non-empty steps") = lowered;
        return Ok(per_step);
    }

    artworks
        .iter()
        .map(|art| lower_artwork_layer(art, resolution.accuracy, tag_fn))
        .collect()
}

/// The faces a mask, paste or legend layer lies on, as (top, bottom): both
/// only when its side says so, the bottom when it says bottom, and otherwise
/// the top.
pub(super) fn faces(side: Option<IpcSide>) -> (bool, bool) {
    match side {
        Some(IpcSide::Both | IpcSide::All) => (true, true),
        Some(IpcSide::Bottom) => (false, true),
        _ => (true, false),
    }
}

fn needs_layer_flattening(artworks: &[ArtworkDocument], steps: &[PlannedStep<'_>]) -> bool {
    let root_index = steps.len().saturating_sub(1);
    let has_clear = |art: &ArtworkDocument| {
        art.objects.iter().any(|o| o.polarity == Polarity::Clear)
            || art
                .blocks
                .iter()
                .any(|b| b.objects.iter().any(|o| o.polarity == Polarity::Clear))
    };
    let non_empty_count = artworks.iter().filter(|a| !a.objects.is_empty()).count();
    artworks[..root_index].iter().enumerate().any(|(idx, art)| {
        has_clear(art) && (non_empty_count > 1 || placement_count(steps, steps[idx].def.name) > 1)
    })
}

fn placement_count(steps: &[PlannedStep<'_>], target: Symbol) -> usize {
    let mut counts: HashMap<Symbol, usize> = HashMap::new();
    for step in steps.iter().rev() {
        let parent_count = *counts.get(&step.def.name).unwrap_or(&1);
        for r in &step.def.step_repeats {
            let n = r.nx as usize * r.ny as usize;
            if n > 0 {
                *counts.entry(r.step_ref).or_insert(0) += parent_count * n;
            }
        }
    }
    *counts.get(&target).unwrap_or(&0)
}

/// The (copper layer, impedance spec) of each impedance-controlled trace,
/// by layer then spec name: `.imp_constraint_id` is the index plus one.
pub(super) fn impedance_constraints(imported: &Design, copper: &[Symbol]) -> Vec<(Symbol, Symbol)> {
    let doc = &imported.geometry;
    let mut out: Vec<_> = doc
        .features
        .iter()
        .filter_map(|f| {
            let spec = doc.impedance_spec(f)?;
            let layer = doc.layers.get(doc.feature_set(f)?.layer as usize)?;
            Some((layer.source_layer_ref, spec))
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .filter(|(layer, _)| copper.contains(layer))
        .collect();
    out.sort_by_cached_key(|&(layer, spec)| {
        let pos = copper.iter().position(|&c| c == layer);
        (pos, imported.resolve(spec).to_string())
    });
    out
}

/// What an artwork object's Gerber attributes say in ODB++.
fn tag(meta: &ObjectAttributes) -> Tag<String> {
    let mut attrs = Vec::new();
    if let Some(func) = &meta.aperture_function {
        let parts: Vec<&str> = func.iter().map(String::as_str).collect();
        match parts.as_slice() {
            ["SMDPad", rest @ ..] => {
                attrs.push(Attr::set(".smd"));
                attrs.push(Attr::option(".pad_usage", 0)); // toeprint
                if rest == ["SMDef"] {
                    attrs.push(Attr::set(".soldermask_define_no_edits"));
                }
            }
            ["ComponentPad" | "WasherPad"] => attrs.push(Attr::option(".pad_usage", 0)), // toeprint
            ["ViaPad"] => attrs.push(Attr::option(".pad_usage", 1)),                     // via
            ["FiducialPad", "Global" | "Panel"] => attrs.push(Attr::option(".pad_usage", 2)),
            ["FiducialPad", "Local"] => attrs.push(Attr::option(".pad_usage", 3)),
            ["OtherPad", "BadBoardMark"] => attrs.push(Attr::option(".board_mark", 0)),
            ["CopperBalancing"] => attrs.push(Attr::set(".pattern_fill")),
            ["Other", "Vcut" | "Score"] => attrs.push(Attr::set(".vcut")),
            _ => {}
        }
    }
    if meta.teardrop {
        attrs.push(Attr::set(".tear_drop"));
    }
    Tag {
        attrs,
        net: meta.net.clone(),
    }
}

/// Press-fit components, pins, and their step-local positions.
#[derive(Default)]
struct PressFitPins {
    components: HashSet<Symbol>,
    pins: HashSet<(Symbol, Symbol)>,
    locations: Vec<Point>,
}

impl PressFitPins {
    fn for_step(imported: &Design, step_id: u32) -> Self {
        let mut out = Self::default();
        for comp in imported.components.iter().filter(|c| c.step == step_id) {
            let comp_pf = comp.source.mount_type == MountType::PressFit;
            if comp_pf && let Some(ref_des) = comp.source.ref_des {
                out.components.insert(ref_des);
            }
            let Some(pkg) = comp.package.and_then(|id| imported.package_definition(id)) else {
                continue;
            };
            let pins = pkg
                .source
                .pins
                .iter()
                .chain(pkg.source.topside.iter().flat_map(|t| &t.pins));
            for pin in
                pins.filter(|p| comp_pf || p.mount_type == Some(PackagePinMountType::PressFit))
            {
                if let Some(ref_des) = comp.source.ref_des {
                    out.pins.insert((ref_des, pin.number));
                }
                if let Some(loc) = pin.location {
                    out.locations.push(
                        comp.local_from_component
                            .transform_point(Point::new(loc.x, loc.y)),
                    );
                }
            }
        }
        out
    }

    fn matches(&self, object: &nc::Object, center: Point) -> bool {
        object.component.is_some_and(|comp| {
            self.components.contains(&comp)
                || object
                    .pin
                    .is_some_and(|pin| self.pins.contains(&(comp, pin)))
        }) || self
            .locations
            .iter()
            .any(|p| (p.x - center.x).hypot(p.y - center.y) <= 0.01)
    }
}

/// What a hole's `SpecRef`s and plating say of how it is drilled.
#[derive(Debug, Clone, Default)]
pub(super) struct HoleSpecs {
    /// Minus and plus tolerance of the finished size, in mm.
    pub tolerance: (f64, f64),
    pub laser: bool,
    /// Plated `VIA_CAPPED`: capped when also filled.
    pub capped: bool,
    /// One per side at most, each from a `Spec` of its own.
    pub backdrills: Vec<Backdrill>,
}

/// A backdrill removing a hole's plating from copper layer `from` through
/// `to`, short of `stop`, by copper number from 1, and leaving at most
/// `max_stub` mm of it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Backdrill {
    pub from: usize,
    pub to: usize,
    pub stop: usize,
    pub max_stub: f64,
}

impl HoleSpecs {
    fn of<'a>(
        imported: &Design,
        copper: &[Symbol],
        refs: impl Iterator<Item = &'a SpecRef>,
    ) -> Self {
        let mut specs = Self::default();
        for spec in refs.filter_map(|r| imported.specs.get(&r.spec)) {
            specs.laser |= spec.items.iter().any(|item| {
                imported.resolve(item.element).eq_ignore_ascii_case("Tool")
                    && item
                        .item_type
                        .is_some_and(|ty| imported.resolve(ty).eq_ignore_ascii_case("LASER"))
            });
            specs
                .backdrills
                .extend(Backdrill::of(imported, copper, spec));
        }
        specs
    }
}

impl Backdrill {
    /// Whether it is drilled from the bottom side, toward its stop layer.
    pub fn drilled_from_bottom(&self) -> bool {
        self.from > self.stop
    }

    /// The IPC-2581C `Backdrill` start and must-not-cut layers and maximum
    /// stub of one `Spec`. It reaches the copper layer next to the one it must
    /// not cut, so without that layer its depth is unknown and it is left out.
    fn of(imported: &Design, copper: &[Symbol], spec: &ipc2581::types::Spec) -> Option<Self> {
        let (mut start, mut stop, mut max_stub) = (None, None, 0.0);
        let number =
            |layer: Option<Symbol>| Some(copper.iter().position(|c| Some(*c) == layer)? + 1);
        for item in spec
            .items
            .iter()
            .filter(|item| imported.resolve(item.element) == "Backdrill")
        {
            let property = item.properties.first();
            match item.item_type.map(|ty| imported.resolve(ty)) {
                Some("START_LAYER") => start = number(property.and_then(|p| p.layer_ref)),
                Some("MUST_NOT_CUT_LAYER") => stop = number(property.and_then(|p| p.layer_ref)),
                Some("MAX_STUB_LENGTH") => {
                    let mm_per_unit =
                        match property.and_then(|p| p.unit).map(|u| imported.resolve(u)) {
                            Some("INCH") => 25.4,
                            Some("MILS") => 0.0254,
                            Some("MICRON") => 0.001,
                            _ => 1.0,
                        };
                    max_stub = property.and_then(|p| p.value).unwrap_or(0.0) * mm_per_unit;
                }
                _ => {}
            }
        }
        let (from, stop) = (start?, stop?);
        let to = match from.cmp(&stop) {
            std::cmp::Ordering::Less => stop - 1,
            std::cmp::Ordering::Greater => stop + 1,
            std::cmp::Ordering::Equal => return None,
        };
        Some(Self {
            from,
            to,
            stop,
            max_stub,
        })
    }
}

/// Every NC hole/slot of one step's drill and rout layers, with what the
/// `SpecRef`s of its layer, set and feature say of how it is drilled.
fn nc_with_specs_for_step(
    imported: &Design,
    copper: &[Symbol],
    step_id: u32,
) -> Result<Vec<(nc::Object, HoleSpecs)>> {
    let mut out = Vec::new();
    for (layer_index, layer) in imported.layer_definitions.iter().enumerate() {
        if !matches!(
            layer.layer_function,
            LayerFunction::Drill | LayerFunction::Rout
        ) {
            continue;
        }
        let layer_name = imported.resolve(layer.name);
        let doc = imported
            .materialize_step_layer(step_id, LayerId(layer_index as u32))
            .with_context(|| {
                format!("failed to extract IPC-2581 drill/rout layer '{layer_name}'")
            })?;
        let mut nc = nc::Document::new();
        pcb_ir::dialects::ipc::lower_to_nc(&doc, &mut nc).map_err(anyhow::Error::msg)?;
        let layer_refs = doc
            .layers
            .first()
            .map_or(&[][..], |l| l.spec_refs.slice(&doc.spec_refs));
        let mut feature_specs = doc
            .layers
            .iter()
            .flat_map(|l| l.features.slice(&doc.features))
            .filter(|f| matches!(f.kind, FeatureKind::Hole | FeatureKind::Slot))
            .map(|f| {
                let set_refs = f.set.map_or(&[][..], |idx| {
                    doc.feature_sets[idx as usize]
                        .spec_refs
                        .slice(&doc.spec_refs)
                });
                let refs = layer_refs
                    .iter()
                    .chain(set_refs)
                    .chain(f.spec_refs.slice(&doc.spec_refs));
                HoleSpecs {
                    capped: f.intent.plating == PlatingKind::ViaCapped,
                    tolerance: f.tolerance.map(f64::from).into(),
                    ..HoleSpecs::of(imported, copper, refs)
                }
            });
        for object in nc.objects {
            let specs = feature_specs
                .next()
                .unwrap_or_else(|| HoleSpecs::of(imported, copper, layer_refs.iter()));
            out.push((object, specs));
        }
    }
    Ok(out)
}

/// One drill layer per `(plating, span)` found in any step, populated per step.
fn drill_rows_across_steps(
    imported: &Design,
    copper: &[Symbol],
    steps: &[PlannedStep<'_>],
    scope: ArtworkScope,
    protection: Vec<ProtectionLayer>,
) -> Result<(Vec<PlannedRow>, StepNc, DrillSummary)> {
    let edges = EdgeHoles::of(imported, scope)?;
    let mut summary = DrillSummary {
        step_has_pressfit: vec![false; steps.len()],
        step_plugs_vias: vec![false; steps.len()],
        ..DrillSummary::default()
    };
    let mut groups = BTreeMap::<(nc::Plating, XncSpanKey), (Layer, Vec<Lowered<String>>)>::new();
    let mut backdrills = BTreeMap::<(usize, usize, usize), (Layer, Vec<Lowered<String>>)>::new();
    let mut documents: Vec<_> = protection
        .iter()
        .map(|(_, _, row, _)| {
            row.clone()
                .map(|row| (row, vec![Lowered::default(); steps.len()]))
        })
        .collect();
    let mut step_ncs = Vec::with_capacity(steps.len());

    for (step_idx, step) in steps.iter().enumerate() {
        let nc_objects = nc_with_specs_for_step(imported, copper, step.id)?;
        let in_pads = vias_in_pads(imported, copper, step.id, &nc_objects)?;
        let pressfit = PressFitPins::for_step(imported, step.id);

        for (index, (object, specs)) in nc_objects.iter().enumerate() {
            let drill = match (object.plating, object.function) {
                (nc::Plating::NonPlated, _) => Drill::NonPlated,
                (nc::Plating::Plated, nc::Function::Via) => Drill::Via,
                (nc::Plating::Plated, _) => Drill::Plated,
            };
            let (start, end, diameter, is_slot) = match object.geometry {
                nc::Geometry::Drill { at, diameter } => (at, at, diameter, false),
                nc::Geometry::Slot {
                    start,
                    end,
                    diameter,
                } => (start, end, diameter, true),
            };
            if is_slot && object.plating == nc::Plating::Plated {
                summary.has_plated_slots = true;
            }
            let center = Point::new((start.x + end.x) / 2.0, (start.y + end.y) / 2.0);
            let type2 = match drill {
                Drill::Via if specs.laser => DrillType2::Laser,
                Drill::Plated
                    if object.function == nc::Function::Component
                        && pressfit.matches(object, center) =>
                {
                    summary.step_has_pressfit[step_idx] = true;
                    DrillType2::PressFit
                }
                _ => DrillType2::Standard,
            };
            let castellated = !is_slot
                && object.plating == nc::Plating::Plated
                && object.function == nc::Function::Component
                && edges.cuts_in_step(step.id, start, diameter);
            summary.has_castellated |= castellated;
            let mut attrs = Vec::new();
            if castellated {
                attrs.push(Attr::set("castellated"));
            }
            let span = xnc_span_key(copper, &object.span);
            if drill == Drill::Via && !is_slot {
                if in_pads.contains(&index) {
                    attrs.push(Attr::set(".via_in_pad"));
                }
                // A mark protects the via under it only where the via is: a
                // mark on one copper layer the vias ending there, a spanned
                // one the vias within its span, and a sided one the vias
                // reaching its face, so stacked vias keep their own.
                let (from, to) = span.layer_numbers(copper.len());
                let key = hole_key(start);
                let mut kinds: Vec<_> = specs
                    .capped
                    .then_some(Protection::Cap { top: None })
                    .into_iter()
                    .collect();
                for ((kind, marked, _, centers), document) in protection.iter().zip(&mut documents)
                {
                    let reaches = match (*kind, *marked) {
                        (_, Some((a, b))) if a == b => from == a || to == a,
                        (_, Some((a, b))) => a <= from && to <= b,
                        (Protection::Plug { top } | Protection::Cover { top }, None) => {
                            if top {
                                from == 1
                            } else {
                                to == copper.len()
                            }
                        }
                        _ => true,
                    };
                    if reaches && centers[step_idx].contains(&key) {
                        // A cap on one layer caps the end of the via there.
                        kinds.push(match (*kind, *marked) {
                            (Protection::Cap { .. }, Some((a, b))) if a == b => Protection::Cap {
                                top: Some(from == a),
                            },
                            (kind, _) => kind,
                        });
                        summary.step_plugs_vias[step_idx] |=
                            matches!(kind, Protection::Fill | Protection::Plug { .. });
                        if let Some((_, per_step)) = document {
                            per_step[step_idx].features.hole(
                                start,
                                end,
                                diameter,
                                (drill, type2, (0.0, 0.0)),
                                &[],
                            );
                        }
                    }
                }
                for (name, top) in [(".ipc_via_type_top", true), (".ipc_via_type_bottom", false)] {
                    if let Some(kind) = ipc_via_type(&kinds, top) {
                        attrs.push(Attr::text(name, kind));
                    }
                }
            }

            // A backdrill gets a row of its own.
            if object.plating == nc::Plating::Plated {
                for &bd in &specs.backdrills {
                    let (_, per_step) = backdrills
                        .entry((bd.from, bd.to, bd.stop))
                        .or_insert_with(|| backdrill_row(imported, copper, bd, steps.len()));
                    // IPC-2581 gives no backdrill diameter, so the hole is
                    // drawn at its own, as KiCad's ODB++ draws it.
                    let stub = (bd.max_stub * 1e3).round() as i64;
                    per_step[step_idx].features.hole(
                        start,
                        end,
                        diameter,
                        (Drill::NonPlated, DrillType2::Standard, (0.0, 0.0)),
                        &[Attr::number(".backdrill_max_stub_drill", stub)],
                    );
                }
            }

            let (_, per_step) = groups.entry((object.plating, span)).or_insert_with(|| {
                let (from, to) = span.layer_numbers(copper.len());
                let plating = match object.plating {
                    nc::Plating::Plated => "pth",
                    nc::Plating::NonPlated => "npth",
                };
                // A blind drill reaching the bottom copper layer without reaching
                // the top layer is drilled from the bottom side.
                let mut layer_attrs = Vec::new();
                if matches!(span, XncSpanKey::FromTo { .. }) && from > 1 && to == copper.len() {
                    layer_attrs.push((".drill_layer_direction".into(), "bottom2top".into()));
                }
                let layer = Layer {
                    name: match span {
                        XncSpanKey::ThroughBoard => format!("drill_{plating}"),
                        XncSpanKey::FromTo { .. } => format!("drill_{plating}_l{from}_l{to}"),
                    },
                    kind: LayerType::Drill,
                    dielectric_name: None,
                    span: copper_span_names(imported, copper, span),
                    attrs: layer_attrs,
                };
                (layer, vec![Lowered::default(); steps.len()])
            });

            let lowered = &mut per_step[step_idx];
            let index = lowered.features.hole(
                start,
                end,
                diameter,
                (drill, type2, specs.tolerance),
                &attrs,
            );
            if let Some(net) = object.net {
                lowered
                    .nets
                    .push((imported.resolve(net).to_string(), index..index + 1));
            }
        }
        step_ncs.push(nc_objects);
    }

    let documents = documents
        .into_iter()
        .flatten()
        .filter(|(_, per_step)| per_step.iter().any(|lowered| !lowered.features.is_empty()));
    Ok((
        groups
            .into_values()
            .chain(backdrills.into_values())
            .chain(documents)
            .collect(),
        step_ncs,
        summary,
    ))
}

/// What a hole fill or coating layer does to the holes it marks, after
/// IPC-4761.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protection {
    Fill,
    /// On one side only when it marks a single copper layer.
    Cap {
        top: Option<bool>,
    },
    Plug {
        top: bool,
    },
    Cover {
        top: bool,
    },
}

impl Protection {
    /// The protection a layer marks, the copper it spans, and its document
    /// row if it gets one, by its function and whether it spans copper or
    /// lies on its sides, one entry per side. Covering and tenting are both
    /// sided nonconductive coatings, which the mask already images; a sided
    /// conductive coating is surface finish.
    fn of(imported: &Design, copper: &[Symbol], layer: &ipc2581::types::ecad::Layer) -> Vec<Mark> {
        let ends = layer
            .span
            .as_ref()
            .and_then(|span| Some((span.from_layer?, span.to_layer?)));
        let span = ends.map(|(from, to)| {
            (
                imported.resolve(from).to_string(),
                imported.resolve(to).to_string(),
            )
        });
        let numbers = ends.and_then(|(from, to)| {
            let number = |l: Symbol| Some(copper.iter().position(|&c| c == l)? + 1);
            let (a, b) = (number(from)?, number(to)?);
            Some((a.min(b), a.max(b)))
        });
        let row = |name: String| Layer {
            name,
            kind: LayerType::Document,
            dielectric_name: None,
            span: span.clone(),
            attrs: Vec::new(),
        };
        let spanned = |name: &str| {
            span.as_ref()
                .map(|(from, to)| row(format!("{name}_{from}-{to}")))
        };
        let (top, bottom) = faces(layer.side);
        let sides = [(top, true), (bottom, false)]
            .into_iter()
            .filter(|(on, _)| *on);
        match (layer.layer_function, span.is_some()) {
            (LayerFunction::HoleFill, true) => vec![(Self::Fill, numbers, spanned("filling"))],
            (LayerFunction::CoatingCond, true) => {
                vec![(Self::Cap { top: None }, numbers, spanned("capping"))]
            }
            (LayerFunction::HoleFill, false) => sides
                .map(|(_, top)| {
                    let face = if top { "front" } else { "back" };
                    let row = row(format!("plugging_{face}"));
                    (Self::Plug { top }, None, Some(row))
                })
                .collect(),
            (LayerFunction::CoatingNonCond, false) => sides
                .map(|(_, top)| (Self::Cover { top }, None, None))
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// The IPC-4761 type of one side of a via, as KiCad derives it, where fill
/// or plugging says it; covering alone is left to the mask.
fn ipc_via_type(protection: &[Protection], top: bool) -> Option<&'static str> {
    let covered = protection.contains(&Protection::Cover { top });
    if protection.contains(&Protection::Fill) {
        let capped = protection
            .iter()
            .any(|p| matches!(p, Protection::Cap { top: side } if side.is_none_or(|s| s == top)));
        Some(if capped {
            "7"
        } else if covered {
            "6"
        } else {
            "5"
        })
    } else if protection.contains(&Protection::Plug { top }) {
        Some(if covered { "4" } else { "3" })
    } else {
        None
    }
}

/// Every hole fill or coating layer that protects holes.
fn hole_protection(
    imported: &Design,
    copper: &[Symbol],
    steps: &[PlannedStep<'_>],
) -> Result<Vec<ProtectionLayer>> {
    let mut out = Vec::new();
    for (index, layer) in imported.layer_definitions.iter().enumerate() {
        let marks = Protection::of(imported, copper, layer);
        if marks.is_empty() {
            continue;
        }
        let centers: Vec<HashSet<_>> = steps
            .iter()
            .map(|step| {
                let occurrences =
                    imported.step_feature_occurrences(step.id, LayerId(index as u32))?;
                Ok(occurrences
                    .iter()
                    .filter_map(|occurrence| {
                        let feature = imported.feature_definition(occurrence.id.feature)?;
                        let center = feature.bbox.center();
                        Some(hole_key(occurrence.root_from_local.transform_point(center)))
                    })
                    .collect())
            })
            .collect::<Result<_>>()?;
        for (kind, span, row) in marks {
            out.push((kind, span, row, centers.clone()));
        }
    }
    Ok(out)
}

/// The indices of the via holes of one step whose drill touches a component pad's copper
/// on an outer layer they reach, as KiCad finds via-in-pad: neither a pour
/// nor the land of a non-plated hole counts.
fn vias_in_pads(
    imported: &Design,
    copper: &[Symbol],
    step_id: u32,
    nc_objects: &[(nc::Object, HoleSpecs)],
) -> Result<HashSet<usize>> {
    // IPC-2581 places features to the nanometre and KiCad's test is exact,
    // so a drill within the default imaging's error of a pad's edge is
    // decided again on its copper imaged to a nanometre: a drill touching a
    // pad's corner reaches it by microns at most, and a tangent one not at all.
    const EXACT_MM: f64 = 1e-6;
    let exact = Resolution::new(0.0, GeometryAccuracy::new(EXACT_MM)?);
    let coarse = Resolution::default();
    let band = coarse.accuracy.max_error_mm() + coarse.tolerance_mm;
    let distance = |region: &ContourSet, at: Point| {
        if region.contains_point(at) {
            return 0.0;
        }
        (region.edges())
            .map(|(a, b)| segment_distance(at, a, b))
            .fold(f64::INFINITY, f64::min)
    };
    let mut found = HashSet::new();
    let mut outer = vec![1, copper.len()];
    outer.dedup();
    for number in outer {
        let Some(layer) = copper
            .get(number.wrapping_sub(1))
            .and_then(|c| imported.layer_id(imported.resolve(*c)))
        else {
            continue;
        };
        let pads: Vec<_> = imported
            .step_feature_occurrences(step_id, layer)?
            .into_iter()
            .filter_map(|occurrence| {
                let feature = imported.feature_definition(occurrence.id.feature)?;
                let component_pad = feature.kind == FeatureKind::Padstack
                    && feature.polarity == Polarity::Dark
                    && feature.intent.role != FeatureRole::Via
                    && !matches!(
                        feature.intent.plating,
                        PlatingKind::NonPlated | PlatingKind::Via | PlatingKind::ViaCapped
                    );
                component_pad.then(|| {
                    (
                        occurrence,
                        feature.bbox.transformed(occurrence.root_from_local),
                    )
                })
            })
            .collect();
        if pads.is_empty() {
            continue;
        }
        let index = BBoxIndex::new(pads.iter().map(|(_, bbox)| *bbox).collect());
        let mut regions = [HashMap::new(), HashMap::new()];
        let mut distance_to = |fine: bool, pad: usize, at: Point| -> Result<f64> {
            let region = match regions[fine as usize].entry(pad) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let resolution = if fine { exact } else { coarse };
                    e.insert(imported.feature_region(pads[pad].0, resolution)?)
                }
            };
            Ok(distance(region, at))
        };
        for (i, (object, _)) in nc_objects.iter().enumerate() {
            let nc::Geometry::Drill { at, diameter } = object.geometry else {
                continue;
            };
            let (from, to) = xnc_span_key(copper, &object.span).layer_numbers(copper.len());
            if object.function != nc::Function::Via || !(from..=to).contains(&number) {
                continue;
            }
            let r = diameter / 2.0;
            let hole = BBox::new(at - Point::new(r, r), at + Point::new(r, r));
            for pad in index.query(hole) {
                let d = distance_to(false, pad, at)?;
                let touches = if (d - r).abs() > band {
                    d < r
                } else {
                    distance_to(true, pad, at)? < r - EXACT_MM
                };
                if touches {
                    found.insert(i);
                    break;
                }
            }
        }
    }
    Ok(found)
}

/// A hole centre to the micron, to find the protection marked over it.
fn hole_key(at: Point) -> (i64, i64) {
    ((at.x * 1e3).round() as i64, (at.y * 1e3).round() as i64)
}

fn copper_span_names(
    imported: &Design,
    copper: &[Symbol],
    span: XncSpanKey,
) -> Option<(String, String)> {
    if copper.is_empty() {
        return None;
    }
    let (from, to) = span.layer_numbers(copper.len());
    Some((
        imported.resolve(copper[from - 1]).to_string(),
        imported.resolve(copper[to - 1]).to_string(),
    ))
}

/// For a fabrication panel, emit an `assembly_panel_outlines` document layer
/// tracing each direct child assembly panel's outer profile (matching Gerber's
/// `Assembly_Panel_Outlines.gm1`). Placed natively on the child assembly panel
/// steps when they appear only at depth 1, otherwise on the root fab panel.
fn assembly_panel_outline_row(
    imported: &Design,
    steps: &[PlannedStep<'_>],
    fab_profile: &BoardArrayFabricationProfile,
    resolution: Resolution,
) -> Result<Option<(Layer, Vec<Lowered<String>>)>> {
    if fab_profile.purpose != LayoutPurpose::FabricationPanel
        || fab_profile.assembly_panel_outlines.is_empty()
    {
        return Ok(None);
    }
    let root_index = steps.len() - 1;
    let repeat_refs = |slice: &[PlannedStep<'_>]| -> HashSet<Symbol> {
        slice
            .iter()
            .flat_map(|s| &s.def.step_repeats)
            .filter(|r| r.nx > 0 && r.ny > 0)
            .map(|r| r.step_ref)
            .collect()
    };
    let direct_children = repeat_refs(&steps[root_index..]);
    let deeper_children = repeat_refs(&steps[..root_index]);

    let mut per_step = vec![Lowered::default(); steps.len()];
    if direct_children.is_disjoint(&deeper_children) {
        let doc = &imported.geometry;
        for (idx, step) in steps[..root_index].iter().enumerate() {
            let layout_step = &doc.layout.steps[step.id as usize];
            if !direct_children.contains(&step.def.name)
                || layout_step.kind != LayoutStepKind::Panel
            {
                continue;
            }
            let contours = layout_step.profiles.indices().flat_map(|p| {
                doc.transformed_path_contours(
                    doc.profiles[p as usize].outer_path,
                    Affine2::IDENTITY,
                )
            });
            per_step[idx].features = stroke_contours(contours, resolution)?;
        }
    } else {
        let contours = fab_profile
            .assembly_panel_outlines
            .iter()
            .flatten()
            .cloned();
        per_step[root_index].features = stroke_contours(contours, resolution)?;
    }

    if per_step.iter().all(|l| l.features.is_empty()) {
        return Ok(None);
    }
    Ok(Some((
        Layer {
            name: "assembly_panel_outlines".to_string(),
            kind: LayerType::Document,
            dielectric_name: None,
            span: None,
            attrs: Vec::new(),
        },
        per_step,
    )))
}

fn stroke_contours(
    contours: impl IntoIterator<Item = ContourBuf>,
    resolution: Resolution,
) -> Result<Features> {
    let symbol = format!("r{}", um(PROFILE_STROKE_WIDTH_MM));
    let mut features = Features::default();
    for contour in contours {
        for segment in contour.flattened_curves(resolution.accuracy)?.segments() {
            features.segment(segment, &symbol, Polarity::Dark, &[]);
        }
    }
    Ok(features)
}

/// Build one valid ODB++ step profile (one island, any strictly-interior holes)
/// per step. The root panel step uses the fabrication profile (stock outline
/// minus cutouts and V-score reliefs); every other step uses its own `<Profile>`.
pub(super) fn step_profiles(
    imported: &Design,
    steps: &[PlannedStep<'_>],
    fab_profile: Option<&BoardArrayFabricationProfile>,
    resolution: Resolution,
) -> Result<Vec<Vec<(Polygon, bool)>>> {
    let doc = &imported.geometry;
    let root_index = steps.len() - 1;
    let mut profiles = Vec::with_capacity(steps.len());
    let mut bboxes = HashMap::<Symbol, BBox>::new();

    for (idx, step) in steps.iter().enumerate() {
        let profile = if idx == root_index
            && let Some(fab) = fab_profile
            && !fab.array_outlines.is_empty()
        {
            profile_from_contours(&fab.array_outlines, &fab.material_removal, true, resolution)
                .with_context(|| format!("step `{}`", step.name))?
        } else {
            let layout_step = &doc.layout.steps[step.id as usize];
            let mut outers = Vec::new();
            let mut cutouts = Vec::new();
            for p_idx in layout_step.profiles.indices() {
                let sp = &doc.profiles[p_idx as usize];
                outers.push(doc.transformed_path_contours(sp.outer_path, Affine2::IDENTITY));
                for c in sp.cutouts.slice(&doc.profile_cutouts) {
                    cutouts.extend(doc.transformed_path_contours(c.path, Affine2::IDENTITY));
                }
            }
            if !outers.is_empty() {
                profile_from_contours(&outers, &cutouts, false, resolution)
                    .with_context(|| format!("step `{}`", step.name))?
            } else if !step.repeats.is_empty() {
                // A root panel without `<Profile>` still loses its routed material.
                let stock =
                    ContourSet::rectangle(fallback_bbox(imported, step, &bboxes)?, resolution);
                let removal = fab_profile
                    .filter(|_| idx == root_index)
                    .map_or(&[][..], |fab| &fab.material_removal[..]);
                profile_from_contours(&[stock.to_contours()], removal, true, resolution)
                    .with_context(|| format!("step `{}`", step.name))?
            } else {
                bail!("the board has no profile to bound its ODB++ step");
            }
        };

        let mut bbox = BBox::empty();
        for (poly, _) in &profile {
            for &p in poly {
                bbox.include_point(p);
            }
        }
        bboxes.insert(step.def.name, bbox);
        profiles.push(profile);
    }

    Ok(profiles)
}

/// Regularize outer outline contours minus removal contours into a single ODB++
/// step profile surface (one island followed by strictly-interior holes).
fn profile_from_contours(
    outers: &[Vec<ContourBuf>],
    removals: &[ContourBuf],
    removals_are_regularized: bool,
    resolution: Resolution,
) -> Result<Vec<(Polygon, bool)>> {
    let stock_regions = outers
        .iter()
        .filter(|c| !c.is_empty())
        .map(|c| ContourSet::from_filled_contours(c, resolution))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let stock = ContourSet::union_all(resolution, stock_regions)?;
    let region = if removals.is_empty() {
        stock
    } else {
        let removal = if removals_are_regularized {
            ContourSet::from_contours(removals, FillRule::NonZero, resolution)?
        } else {
            ContourSet::from_filled_contours(removals, resolution)?
        };
        stock.difference(&removal)?
    };
    let mut shapes = simplify_shapes(region.into_rings(), FillRule::NonZero);
    shapes.retain(|shape| !shape.is_empty());
    let best = match <[_; 1]>::try_from(shapes) {
        Ok([shape]) => shape,
        Err(shapes) if shapes.is_empty() => {
            bail!("step profile enclosed no area after subtracting cutouts")
        }
        Err(shapes) => bail!(
            "step profile splits into {} separate pieces; an ODB++ profile is one island",
            shapes.len()
        ),
    };

    let out: Vec<_> = best
        .into_iter()
        .enumerate()
        .filter_map(|(i, ring)| {
            let poly = clean_polygon(ring);
            (poly.len() >= 3).then_some((poly, i > 0))
        })
        .collect();
    if out.first().is_none_or(|(_, hole)| *hole) {
        bail!("step profile produced no valid outer island");
    }
    Ok(out)
}

/// Convert a ring to a `Polygon`, dropping consecutive points that round
/// identically at ODB++'s 1 nm coordinate precision.
fn clean_polygon(ring: Vec<[f64; 2]>) -> Polygon {
    let key = |p: Point| ((p.x * 1e6).round() as i64, (p.y * 1e6).round() as i64);
    let mut poly: Polygon = ring.into_iter().map(|[x, y]| Point::new(x, y)).collect();
    poly.dedup_by(|a, b| key(*a) == key(*b));
    while poly.len() > 1 && key(poly[0]) == key(*poly.last().unwrap()) {
        poly.pop();
    }
    poly
}

/// The bounding box of a panel step that declares no `<Profile>`, enclosing
/// its placed child steps and its own layers.
fn fallback_bbox(
    imported: &Design,
    step: &PlannedStep<'_>,
    child_bboxes: &HashMap<Symbol, BBox>,
) -> Result<BBox> {
    let mut bbox = imported.geometry.layout.steps[step.id as usize].bbox;
    for sl in imported.step_layers.iter().filter(|sl| sl.step == step.id) {
        bbox = bbox.union(imported.geometry.layers[sl.document_layer as usize].bbox);
    }
    for r in step
        .def
        .step_repeats
        .iter()
        .filter(|r| r.nx > 0 && r.ny > 0)
    {
        let Some(&cb) = child_bboxes.get(&r.step_ref).filter(|b| !b.is_empty()) else {
            continue;
        };
        let datum = imported
            .steps
            .iter()
            .find(|s| s.name == r.step_ref)
            .and_then(|s| s.datum)
            .map_or(Point::ZERO, |d| Point::new(d.x, d.y));
        let (sin, cos) = r.angle.to_radians().sin_cos();
        let mirror = if r.mirror { -1.0 } else { 1.0 };
        let corners = [
            (cb.min.x, cb.min.y),
            (cb.max.x, cb.min.y),
            (cb.max.x, cb.max.y),
            (cb.min.x, cb.max.y),
        ]
        .map(|(x, y)| {
            let (qx, qy) = (x - datum.x, y - datum.y);
            Point::new(mirror * (cos * qx - sin * qy), sin * qx + cos * qy)
        });
        for iy in [0, r.ny - 1] {
            for ix in [0, r.nx - 1] {
                let (tx, ty) = (r.x + f64::from(ix) * r.dx, r.y + f64::from(iy) * r.dy);
                for c in corners {
                    bbox.include_point(Point::new(tx + c.x, ty + c.y));
                }
            }
        }
    }
    if bbox.is_empty() {
        bail!(
            "Step '{}' has no profile or geometry to bound its ODB++ step",
            step.name
        );
    }
    let pad = if bbox.width() <= 0.0 || bbox.height() <= 0.0 {
        1.0
    } else {
        0.0
    };
    Ok(BBox::new(
        Point::new(bbox.min.x - pad, bbox.min.y - pad),
        Point::new(bbox.max.x + pad, bbox.max.y + pad),
    ))
}
