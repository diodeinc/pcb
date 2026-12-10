//! Matrix row planning and per-step lowering: artwork, dielectric, V-cut/score
//! rout, drill, and document layers, plus regularized step profiles.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, Result, bail};
use gerberx2::from_artwork::{ArtworkDocument, ObjectAttributes};
use ipc2581::Symbol;
use ipc2581::types::{LayerFunction, LayerSpan, MountType, PackagePinMountType, Side as IpcSide};
use odbpp::from_artwork::{Lowered, Tag, lower_artwork_layer};
use odbpp::write::{Attr, Drill, DrillType2, Features, Layer, LayerType, Polygon, um};
use pcb_ir::dialects::ipc::{
    ArtworkScope, BoardArrayFabricationProfile, Design, FeatureKind, LayerId, LayoutPurpose,
    LayoutStepKind, SpecRef, StepDefinition,
};
use pcb_ir::dialects::nc;
use pcb_ir::geom::path::ContourBuf;
use pcb_ir::geom::region::simplify_shapes;
use pcb_ir::geom::{Affine2, BBox, ContourSet, FillRule, Point, Polarity, Resolution, Segment};
use rayon::prelude::*;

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
}

pub(super) type StepRows = Vec<Vec<Lowered<String>>>;
pub(super) type StepNc = Vec<Vec<(nc::Object, bool)>>;
type PlannedRow = (Layer, Vec<Lowered<String>>);

/// Plan every matrix row once for the model and lower each step onto it.
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_layers(
    imported: &Design,
    build: &BoardBuild,
    copper: &[Symbol],
    steps: &[PlannedStep<'_>],
    fab_profile: Option<&BoardArrayFabricationProfile>,
    single_board: bool,
    include_auxiliary_layers: bool,
    resolution: Resolution,
) -> Result<(Vec<Layer>, StepRows, StepNc, DrillSummary)> {
    let scope = if single_board {
        ArtworkScope::Board
    } else {
        ArtworkScope::ArrayFlattened
    };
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
    let mut planned = plans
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
                Some(place) => vec![place],
                None => {
                    let (top, bottom) = faces(plan.layer.side);
                    [(top, (0, rank)), (bottom, (2, 3 - rank))]
                        .into_iter()
                        .filter_map(|(on, place)| on.then_some(place))
                        .collect()
                }
            };
            Some((places, kind, plan))
        })
        .map(|(places, kind, plan)| {
            let is_vcut = matches!(plan.role, GerberLayerRole::Vcut | GerberLayerRole::Score);
            let per_step = lower_planned_layer_across_steps(
                imported,
                &primitives,
                plan,
                steps,
                part,
                resolution,
                is_vcut,
            )?;
            if is_vcut && per_step.iter().all(|l| l.features.is_empty()) {
                return Ok(Vec::new());
            }
            let span = is_vcut
                .then(|| rout_span(imported, copper, plan.layer.span))
                .flatten();
            let attrs = stackup_by_ref
                .get(&plan.layer.name)
                .map(|&(_, mat)| stackup::layer_attrs(kind, mat))
                .unwrap_or_default();
            let layer = Layer {
                name: imported.resolve(plan.layer.name).to_string(),
                kind,
                dielectric_name: None,
                span,
                attrs,
            };
            Ok(places
                .into_iter()
                .map(|place| (place, layer.clone(), per_step.clone()))
                .collect::<Vec<_>>())
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

    // 2. Dielectric rows interleaved between copper layers.
    for (idx, layer) in stackup::dielectric_rows(build) {
        planned.push(((1, idx), layer, vec![Lowered::default(); steps.len()]));
    }

    // 3. Drill rows across all steps, by plating and copper span.
    let (drills, step_ncs, summary) = drill_rows_across_steps(imported, copper, steps, scope)?;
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
fn lower_planned_layer_across_steps(
    imported: &Design,
    primitives: &StandardPrimitives<'_>,
    plan: &ExportLayerPlan<'_>,
    steps: &[PlannedStep<'_>],
    part: GerberPart,
    resolution: Resolution,
    force_vcut: bool,
) -> Result<Vec<Lowered<String>>> {
    let tag_fn = |meta: &ObjectAttributes| {
        let mut t = tag(meta);
        if force_vcut && !t.attrs.contains(&Attr::set(".vcut")) {
            t.attrs.push(Attr::set(".vcut"));
        }
        t
    };

    let artworks = steps
        .iter()
        .map(|step| step_plan_artwork(imported, primitives, plan, step.id, part, resolution))
        .collect::<Result<Vec<_>>>()?;

    if steps.len() > 1 && needs_layer_flattening(&artworks, steps) {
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
struct PressFitPins {
    components: HashSet<Symbol>,
    pins: HashSet<(Symbol, Symbol)>,
    locations: Vec<Point>,
}

impl PressFitPins {
    fn for_step(imported: &Design, step_id: u32) -> Self {
        let mut components = HashSet::new();
        let mut pins = HashSet::new();
        let mut locations = Vec::new();
        for comp in imported.components.iter().filter(|c| c.step == step_id) {
            let comp_pressfit = comp.source.mount_type == MountType::PressFit;
            if comp_pressfit && let Some(ref_des) = comp.source.ref_des {
                components.insert(ref_des);
            }
            let Some(pkg) = comp.package.and_then(|id| imported.package_definition(id)) else {
                continue;
            };
            let pkg_pins = pkg
                .source
                .pins
                .iter()
                .chain(pkg.source.topside.iter().flat_map(|t| t.pins.iter()));
            for pin in pkg_pins {
                if comp_pressfit || pin.mount_type == Some(PackagePinMountType::PressFit) {
                    if let Some(ref_des) = comp.source.ref_des {
                        pins.insert((ref_des, pin.number));
                    }
                    if let Some(loc) = pin.location {
                        locations.push(
                            comp.local_from_component
                                .transform_point(Point::new(loc.x, loc.y)),
                        );
                    }
                }
            }
        }
        Self {
            components,
            pins,
            locations,
        }
    }

    fn matches(&self, object: &nc::Object, center: Point) -> bool {
        if let Some(comp) = object.component {
            if self.components.contains(&comp) {
                return true;
            }
            if let Some(pin) = object.pin
                && self.pins.contains(&(comp, pin))
            {
                return true;
            }
        }
        self.locations
            .iter()
            .any(|p| (p.x - center.x).hypot(p.y - center.y) <= 0.01)
    }
}

fn has_laser_spec(imported: &Design, refs: &[SpecRef]) -> bool {
    refs.iter().any(|s| {
        imported.specs.get(&s.spec).is_some_and(|spec| {
            spec.items.iter().any(|item| {
                imported.resolve(item.element).eq_ignore_ascii_case("Tool")
                    && item
                        .item_type
                        .is_some_and(|ty| imported.resolve(ty).eq_ignore_ascii_case("LASER"))
            })
        })
    })
}

/// Every NC hole/slot of one step's drill and rout layers paired with whether
/// its source `SpecRef` chain declares a `Tool type="LASER"`.
fn nc_with_laser_for_step(imported: &Design, step_id: u32) -> Result<Vec<(nc::Object, bool)>> {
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
        let layer_laser = doc
            .layers
            .first()
            .is_some_and(|l| has_laser_spec(imported, l.spec_refs.slice(&doc.spec_refs)));
        let feature_laser: Vec<bool> = doc
            .layers
            .iter()
            .flat_map(|l| l.features.slice(&doc.features))
            .filter(|f| matches!(f.kind, FeatureKind::Hole | FeatureKind::Slot))
            .map(|f| {
                layer_laser
                    || has_laser_spec(imported, f.spec_refs.slice(&doc.spec_refs))
                    || f.set.is_some_and(|idx| {
                        has_laser_spec(
                            imported,
                            doc.feature_sets[idx as usize]
                                .spec_refs
                                .slice(&doc.spec_refs),
                        )
                    })
            })
            .collect();
        for (idx, object) in nc.objects.into_iter().enumerate() {
            out.push((
                object,
                feature_laser.get(idx).copied().unwrap_or(layer_laser),
            ));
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
) -> Result<(Vec<PlannedRow>, StepNc, DrillSummary)> {
    let edges = EdgeHoles::of(imported, scope)?;
    let mut summary = DrillSummary {
        step_has_pressfit: vec![false; steps.len()],
        ..DrillSummary::default()
    };
    let mut groups = BTreeMap::<(nc::Plating, XncSpanKey), (Layer, Vec<Lowered<String>>)>::new();
    let mut step_ncs = Vec::with_capacity(steps.len());

    for (step_idx, step) in steps.iter().enumerate() {
        let nc_objects = nc_with_laser_for_step(imported, step.id)?;
        let pressfit = PressFitPins::for_step(imported, step.id);

        for &(ref object, laser) in &nc_objects {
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
                Drill::Via if laser => DrillType2::Laser,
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
            let mut attrs = Vec::new();
            if castellated {
                summary.has_castellated = true;
                attrs.push(Attr::set("castellated"));
            }

            let span = xnc_span_key(copper, &object.span);
            let (_, per_step) = groups.entry((object.plating, span)).or_insert_with(|| {
                let (from, to) = span.layer_numbers(copper.len());
                let plating = match object.plating {
                    nc::Plating::Plated => "pth",
                    nc::Plating::NonPlated => "npth",
                };
                let copper_name = |index: usize| imported.resolve(copper[index - 1]).to_string();
                let mut layer_attrs = Vec::new();
                // A blind drill reaching the bottom copper layer without reaching
                // the top layer is drilled from the bottom side.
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
                    span: (!copper.is_empty()).then(|| (copper_name(from), copper_name(to))),
                    attrs: layer_attrs,
                };
                (layer, vec![Lowered::default(); steps.len()])
            });

            let lowered = &mut per_step[step_idx];
            let index = lowered
                .features
                .hole(start, end, diameter, drill, type2, &attrs);
            if let Some(net) = object.net {
                lowered
                    .nets
                    .push((imported.resolve(net).to_string(), index..index + 1));
            }
        }
        step_ncs.push(nc_objects);
    }

    Ok((groups.into_values().collect(), step_ncs, summary))
}

fn rout_span(
    imported: &Design,
    copper: &[Symbol],
    span: Option<LayerSpan>,
) -> Option<(String, String)> {
    if copper.is_empty() {
        return None;
    }
    let drill_span = match span {
        Some(span) => nc::DrillSpan::FromTo {
            from: span.from_layer,
            to: span.to_layer,
        },
        None => nc::DrillSpan::ThroughBoard,
    };
    let (from, to) = xnc_span_key(copper, &drill_span).layer_numbers(copper.len());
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
    let direct_children: HashSet<Symbol> = steps[root_index]
        .def
        .step_repeats
        .iter()
        .filter(|r| r.nx > 0 && r.ny > 0)
        .map(|r| r.step_ref)
        .collect();
    let deeper_children: HashSet<Symbol> = steps[..root_index]
        .iter()
        .flat_map(|s| s.def.step_repeats.iter())
        .filter(|r| r.nx > 0 && r.ny > 0)
        .map(|r| r.step_ref)
        .collect();

    let mut per_step = vec![Lowered::default(); steps.len()];
    if direct_children.is_disjoint(&deeper_children) {
        let doc = &imported.geometry;
        for (idx, step) in steps[..root_index].iter().enumerate() {
            if !direct_children.contains(&step.def.name) {
                continue;
            }
            let layout_step = &doc.layout.steps[step.id as usize];
            if layout_step.kind != LayoutStepKind::Panel {
                continue;
            }
            let contours: Vec<ContourBuf> = layout_step
                .profiles
                .indices()
                .flat_map(|p| {
                    doc.transformed_path_contours(
                        doc.profiles[p as usize].outer_path,
                        Affine2::IDENTITY,
                    )
                })
                .collect();
            if !contours.is_empty() {
                per_step[idx].features = stroke_contours(&contours, resolution)?;
            }
        }
    } else {
        let contours: Vec<ContourBuf> = fab_profile
            .assembly_panel_outlines
            .iter()
            .flatten()
            .cloned()
            .collect();
        per_step[root_index].features = stroke_contours(&contours, resolution)?;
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

fn stroke_contours(contours: &[ContourBuf], resolution: Resolution) -> Result<Features> {
    let symbol = format!("r{}", um(PROFILE_STROKE_WIDTH_MM));
    let mut features = Features::default();
    for contour in contours {
        for segment in contour.flattened_curves(resolution.accuracy)?.segments() {
            match segment {
                Segment::Line { start, end } => {
                    features.line(start, end, &symbol, Polarity::Dark, &[]);
                }
                Segment::Arc(arc) => {
                    features.arc(
                        arc.start,
                        arc.end,
                        arc.center,
                        arc.clockwise,
                        &symbol,
                        Polarity::Dark,
                        &[],
                    );
                }
                Segment::Ellipse(_) => unreachable!("flattened curves are lines and arcs"),
            }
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
            profile_from_contours(&fab.array_outlines, &fab.material_removal, true, resolution)?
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
                profile_from_contours(&outers, &cutouts, false, resolution)?
            } else if !step.repeats.is_empty() {
                fallback_bbox_profile(imported, step.def, &bboxes)?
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

    let mut out = Vec::with_capacity(best.len());
    for (i, ring) in best.into_iter().enumerate() {
        let poly = clean_polygon(ring);
        if poly.len() >= 3 {
            out.push((poly, i > 0));
        }
    }
    if out.is_empty() || out[0].1 {
        bail!("step profile produced no valid outer island");
    }
    Ok(out)
}

/// Convert a ring to a `Polygon`, dropping consecutive points that round
/// identically at ODB++'s 1 nm coordinate precision.
fn clean_polygon(ring: Vec<[f64; 2]>) -> Polygon {
    let key = |p: Point| ((p.x * 1e6).round() as i64, (p.y * 1e6).round() as i64);
    let mut poly: Polygon = Vec::with_capacity(ring.len());
    for [x, y] in ring {
        let p = Point::new(x, y);
        if poly.last().is_none_or(|&prev| key(prev) != key(p)) {
            poly.push(p);
        }
    }
    while poly.len() > 1 && key(poly[0]) == key(*poly.last().unwrap()) {
        poly.pop();
    }
    poly
}

/// Synthesize a bounding-box profile for a panel step that declares no
/// `<Profile>`, enclosing its placed child steps and its own layers.
fn fallback_bbox_profile(
    imported: &Design,
    step: &StepDefinition,
    child_bboxes: &HashMap<Symbol, BBox>,
) -> Result<Vec<(Polygon, bool)>> {
    let mut bbox = BBox::empty();
    if let Some(step_id) = imported.step_id(step.name) {
        bbox = bbox.union(imported.geometry.layout.steps[step_id as usize].bbox);
        for sl in &imported.step_layers {
            if sl.step == step_id {
                bbox = bbox.union(imported.geometry.layers[sl.document_layer as usize].bbox);
            }
        }
    }
    for repeat in &step.step_repeats {
        if repeat.nx == 0 || repeat.ny == 0 {
            continue;
        }
        let Some(&child_bbox) = child_bboxes.get(&repeat.step_ref) else {
            continue;
        };
        if child_bbox.is_empty() {
            continue;
        }
        let child_datum = imported
            .steps
            .iter()
            .find(|s| s.name == repeat.step_ref)
            .and_then(|s| s.datum)
            .map_or(Point::ZERO, |d| Point::new(d.x, d.y));
        let corners = [
            Point::new(child_bbox.min.x, child_bbox.min.y),
            Point::new(child_bbox.max.x, child_bbox.min.y),
            Point::new(child_bbox.max.x, child_bbox.max.y),
            Point::new(child_bbox.min.x, child_bbox.max.y),
        ];
        let (sin, cos) = repeat.angle.to_radians().sin_cos();
        for iy in 0..repeat.ny {
            for ix in 0..repeat.nx {
                let tx = repeat.x + f64::from(ix) * repeat.dx;
                let ty = repeat.y + f64::from(iy) * repeat.dy;
                for c in corners {
                    let (qx, qy) = (c.x - child_datum.x, c.y - child_datum.y);
                    let rx = cos * qx - sin * qy;
                    let ry = sin * qx + cos * qy;
                    let mx = if repeat.mirror { -rx } else { rx };
                    bbox.include_point(Point::new(tx + mx, ty + ry));
                }
            }
        }
    }
    if bbox.is_empty() {
        bail!(
            "Step '{}' has no profile or geometry to bound its ODB++ step",
            imported.resolve(step.name)
        );
    }
    let pad = if bbox.width() <= 0.0 || bbox.height() <= 0.0 {
        1.0
    } else {
        0.0
    };
    let (x0, y0) = (bbox.min.x - pad, bbox.min.y - pad);
    let (x1, y1) = (bbox.max.x + pad, bbox.max.y + pad);
    Ok(vec![(
        vec![
            Point::new(x0, y0),
            Point::new(x1, y0),
            Point::new(x1, y1),
            Point::new(x0, y1),
        ],
        false,
    )])
}
