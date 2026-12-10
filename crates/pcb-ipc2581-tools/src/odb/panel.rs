//! Multi-step ODB++ export for board arrays and fabrication panels: one ODB++
//! step per IPC-2581 Step, linked by `STEP-REPEAT` records, with per-step
//! profiles, V-score/score rout layers, and per-step drill/rout layers.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result, bail};
use ipc2581::Symbol;
use ipc2581::types::{LayerFunction, Side as IpcSide};
use odbpp::from_artwork::{Tag, lower_artwork_layer};
use odbpp::write::{Attr, Drill, Features, Layer, LayerType, Model, Polygon, Repeat, Step};
use pcb_ir::dialects::artwork::{
    Document as ArtworkDoc, Geometry as ArtworkGeometry, Layer as ArtworkLayer,
    Object as ArtworkObject, PaintOrder, PaintStage,
};
use pcb_ir::dialects::ipc::step_graph;
use pcb_ir::dialects::ipc::{
    ArtworkScope, BoardArrayFabricationProfile, Design, LayerId, LayoutPurpose, LayoutStepKind,
    StepDefinition,
};
use pcb_ir::dialects::{LayerRole, Side as IrSide, nc};
use pcb_ir::geom::path::ContourBuf;
use pcb_ir::geom::region::{ring_signed_area, simplify_shapes};
use pcb_ir::geom::{
    Affine2, BBox, ContourSet, FillRule, Paint, Point, Polarity, Resolution, Span, StrokeStyle,
};
use rayon::prelude::*;

use crate::gerber::{
    ExportLayerPlan, GerberLayerRole, export_layer_plans, gerber_part_for_ipc_view, plan_artwork,
    standard_primitives, step_plan_artwork,
};
use crate::manufacturing::drill::{XncSpanKey, xnc_span_key};

/// Stroke width used for assembly panel outline drawings, matching Gerber.
const PROFILE_STROKE_WIDTH_MM: f64 = 0.05;

/// Build a multi-step ODB++ model rooted at the design's primary IPC-2581 Step.
pub(super) fn build_panel_model(
    imported: &Design,
    name: &str,
    resolution: Resolution,
) -> Result<Model> {
    let steps_in_order = collect_steps(imported)?;
    let step_count = steps_in_order.len();

    let copper = imported.copper_stack();
    let part = gerber_part_for_ipc_view(imported, ArtworkScope::ArrayFlattened)?;
    let primitives = standard_primitives(imported);
    let plans = export_layer_plans(imported, &imported.layer_definitions, false);

    // 1. Physical artwork layers (top-to-bottom), matching `odb/layers.rs`.
    let mut artwork_rows = plans
        .par_iter()
        .filter_map(|plan| {
            let (kind, rank) = match plan.role {
                GerberLayerRole::Legend => (LayerType::SilkScreen, 0),
                GerberLayerRole::Paste => (LayerType::SolderPaste, 1),
                GerberLayerRole::Soldermask => (LayerType::SolderMask, 2),
                GerberLayerRole::Copper => (LayerType::Signal, 3),
                _ => return None,
            };
            let place = match (kind, plan.layer.side) {
                (LayerType::Signal, _) => (1, copper.iter().position(|c| *c == plan.layer.name)?),
                (_, Some(IpcSide::Bottom)) => (2, 3 - rank),
                _ => (0, rank),
            };
            Some((place, kind, plan))
        })
        .map(|(place, kind, plan)| {
            let per_step = lower_planned_layer_across_steps(
                imported,
                &primitives,
                plan,
                &steps_in_order,
                part,
                resolution,
                super::layers::tag,
            )?;
            Ok((
                place,
                Layer {
                    name: imported.resolve(plan.layer.name).to_string(),
                    kind,
                    span: None,
                    dielectric_name: None,
                    attrs: Vec::new(),
                },
                per_step,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    artwork_rows.sort_by_key(|(place, _, _)| *place);

    let mut layers: Vec<Layer> = Vec::new();
    let mut step_features: Vec<Vec<Features>> = vec![Vec::new(); step_count];
    for (_, layer, per_step) in artwork_rows {
        layers.push(layer);
        for (dst, features) in step_features.iter_mut().zip(per_step) {
            dst.push(features);
        }
    }

    // 2. Drill and rout NC layers per (plating, span), populated per step.
    for (layer, per_step) in drill_rows_across_steps(imported, &copper, &steps_in_order)? {
        layers.push(layer);
        for (dst, features) in step_features.iter_mut().zip(per_step) {
            dst.push(features);
        }
    }

    // 3. V-score and score layers as `ROUT` with `.vcut` feature attribute.
    let vcut_rows = plans
        .par_iter()
        .filter(|plan| matches!(plan.role, GerberLayerRole::Vcut | GerberLayerRole::Score))
        .map(|plan| {
            let per_step = lower_planned_layer_across_steps(
                imported,
                &primitives,
                plan,
                &steps_in_order,
                part,
                resolution,
                |meta| {
                    let mut tag = super::layers::tag(meta);
                    if !tag.attrs.contains(&Attr::set(".vcut")) {
                        tag.attrs.push(Attr::set(".vcut"));
                    }
                    tag
                },
            )?;
            if per_step.iter().all(Features::is_empty) {
                return Ok(None);
            }
            let span = rout_span(imported, &copper, plan.layer.span);
            Ok(Some((
                Layer {
                    name: imported.resolve(plan.layer.name).to_string(),
                    kind: LayerType::Rout,
                    span,
                    dielectric_name: None,
                    attrs: Vec::new(),
                },
                per_step,
            )))
        })
        .collect::<Result<Vec<_>>>()?;
    for (layer, per_step) in vcut_rows.into_iter().flatten() {
        layers.push(layer);
        for (dst, features) in step_features.iter_mut().zip(per_step) {
            dst.push(features);
        }
    }

    // 4. Fabrication profile (stock outline + cutouts + V-score reliefs) and
    // assembly panel outlines for fabrication panels.
    let score_lines = pcb_ir::dialects::ipc::board_array_vscore_lines(imported)?;
    let fab_profile = pcb_ir::dialects::ipc::board_array_fabrication_profile(
        imported,
        &imported.geometry,
        &score_lines,
        resolution,
    )?;
    if let Some((layer, per_step)) =
        assembly_panel_outline_row(imported, &steps_in_order, &fab_profile, resolution)?
    {
        layers.push(layer);
        for (dst, features) in step_features.iter_mut().zip(per_step) {
            dst.push(features);
        }
    }

    // 5. Profiles and STEP-REPEAT records per step (children first, root last).
    let profiles = build_step_profiles(imported, &steps_in_order, &fab_profile, resolution)?;
    let steps = steps_in_order
        .into_iter()
        .zip(profiles)
        .zip(step_features)
        .map(|(((step, _), profile), features)| {
            let datum = step.datum.map_or(Point::ZERO, |d| Point::new(d.x, d.y));
            let repeats = step
                .step_repeats
                .iter()
                .filter(|r| r.nx > 0 && r.ny > 0)
                .map(|r| Repeat {
                    step: imported.resolve(r.step_ref).to_string(),
                    at: Point::new(r.x, r.y),
                    dx: r.dx,
                    dy: r.dy,
                    nx: r.nx as usize,
                    ny: r.ny as usize,
                    angle: odb_cw_angle(r.angle),
                    mirror: r.mirror,
                })
                .collect();
            Step {
                name: imported.resolve(step.name).to_string(),
                datum,
                profile,
                features,
                repeats,
                attrs: Vec::new(),
                eda: None,
                netlist: None,
            }
        })
        .collect();

    Ok(Model {
        name: name.to_string(),
        layers,
        steps,
        attrs: Vec::new(),
        metadata: Default::default(),
        user_attrs: Vec::new(),
        source: format!("pcb {}", env!("CARGO_PKG_VERSION")),
        date: chrono::Local::now().format("%Y%m%d.%H%M%S").to_string(),
    })
}

/// Reachable IPC-2581 Steps in topological order (children before parents,
/// root last), skipping zero-count repeats and rejecting cycles.
fn collect_steps(imported: &Design) -> Result<Vec<(&StepDefinition, u32)>> {
    let root = step_graph::root_step(imported, false)?;
    let mut visiting = HashSet::new();
    let mut visited = HashSet::new();
    let mut order = Vec::new();
    visit_step(imported, root, &mut visiting, &mut visited, &mut order)?;
    Ok(order)
}

fn visit_step<'a>(
    imported: &'a Design,
    step: &'a StepDefinition,
    visiting: &mut HashSet<Symbol>,
    visited: &mut HashSet<Symbol>,
    order: &mut Vec<(&'a StepDefinition, u32)>,
) -> Result<()> {
    if visited.contains(&step.name) {
        return Ok(());
    }
    if !visiting.insert(step.name) {
        bail!(
            "StepRepeat cycle references Step '{}'",
            imported.resolve(step.name)
        );
    }
    for repeat in &step.step_repeats {
        if repeat.nx == 0 || repeat.ny == 0 {
            continue;
        }
        let child = imported
            .steps
            .iter()
            .find(|s| s.name == repeat.step_ref)
            .with_context(|| format!("unknown Step '{}'", imported.resolve(repeat.step_ref)))?;
        visit_step(imported, child, visiting, visited, order)?;
    }
    visiting.remove(&step.name);
    visited.insert(step.name);
    let step_id = imported.step_id(step.name).with_context(|| {
        format!(
            "source Step '{}' is missing from the canonical layout graph",
            imported.resolve(step.name)
        )
    })?;
    order.push((step, step_id));
    Ok(())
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
    primitives: &crate::gerber::StandardPrimitives<'_>,
    plan: &ExportLayerPlan<'_>,
    steps: &[(&StepDefinition, u32)],
    part: crate::gerber::GerberPart,
    resolution: Resolution,
    tag: impl Fn(&gerberx2::from_artwork::ObjectAttributes) -> Tag<String> + Copy,
) -> Result<Vec<Features>> {
    let artworks = steps
        .iter()
        .map(|&(_, step_id)| {
            step_plan_artwork(imported, primitives, plan, step_id, part, resolution)
        })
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
        let lowered = lower_artwork_layer(&flat, resolution.accuracy, tag)?;
        let mut per_step = vec![Features::default(); steps.len()];
        *per_step.last_mut().expect("non-empty steps") = lowered.features;
        return Ok(per_step);
    }

    artworks
        .iter()
        .map(|art| Ok(lower_artwork_layer(art, resolution.accuracy, tag)?.features))
        .collect()
}

/// Whether any non-root step has clear geometry that could be overwritten by a
/// later sibling repeat or parent step's features under ODB++'s paint order.
fn needs_layer_flattening(
    artworks: &[gerberx2::from_artwork::ArtworkDocument],
    steps: &[(&StepDefinition, u32)],
) -> bool {
    let root_index = steps.len().saturating_sub(1);
    let has_clear = |art: &gerberx2::from_artwork::ArtworkDocument| {
        art.objects.iter().any(|o| o.polarity == Polarity::Clear)
            || art
                .blocks
                .iter()
                .any(|b| b.objects.iter().any(|o| o.polarity == Polarity::Clear))
    };
    let non_empty_count = artworks.iter().filter(|a| !a.objects.is_empty()).count();
    artworks[..root_index].iter().enumerate().any(|(idx, art)| {
        if !has_clear(art) {
            return false;
        }
        // Multiple steps draw on this layer, or this step itself is placed more
        // than once so a later instance could overlap an earlier one's clear.
        non_empty_count > 1 || placement_count(steps, steps[idx].0.name) > 1
    })
}

fn placement_count(steps: &[(&StepDefinition, u32)], target: Symbol) -> usize {
    let mut counts: HashMap<Symbol, usize> = HashMap::new();
    for &(step, _) in steps.iter().rev() {
        let parent_count = *counts.get(&step.name).unwrap_or(&1);
        for r in &step.step_repeats {
            let n = r.nx as usize * r.ny as usize;
            if n > 0 {
                *counts.entry(r.step_ref).or_insert(0) += parent_count * n;
            }
        }
    }
    *counts.get(&target).unwrap_or(&0)
}

/// One drill layer per `(plating, span)` found in any reachable step, populated
/// per step so holes, slots, and breakout drills repeat via `STEP-REPEAT`.
fn drill_rows_across_steps(
    imported: &Design,
    copper: &[Symbol],
    steps: &[(&StepDefinition, u32)],
) -> Result<Vec<(Layer, Vec<Features>)>> {
    let step_ncs = steps
        .iter()
        .map(|&(_, step_id)| nc_from_step(imported, step_id))
        .collect::<Result<Vec<_>>>()?;

    let mut keys = BTreeSet::<(nc::Plating, XncSpanKey)>::new();
    for doc in &step_ncs {
        for object in &doc.objects {
            keys.insert((object.plating, xnc_span_key(copper, &object.span)));
        }
    }

    let mut rows = Vec::with_capacity(keys.len());
    for (plating, span) in keys {
        let (from, to) = span.layer_numbers(copper.len());
        let plating_name = match plating {
            nc::Plating::Plated => "pth",
            nc::Plating::NonPlated => "npth",
        };
        let copper_name = |index: usize| imported.resolve(copper[index - 1]).to_string();
        let layer = Layer {
            name: match span {
                XncSpanKey::ThroughBoard => format!("drill_{plating_name}"),
                XncSpanKey::FromTo { .. } => format!("drill_{plating_name}_l{from}_l{to}"),
            },
            kind: LayerType::Drill,
            span: (!copper.is_empty()).then(|| (copper_name(from), copper_name(to))),
            dielectric_name: None,
            attrs: Vec::new(),
        };
        let mut per_step = Vec::with_capacity(steps.len());
        for doc in &step_ncs {
            let mut features = Features::default();
            for object in &doc.objects {
                if object.plating != plating || xnc_span_key(copper, &object.span) != span {
                    continue;
                }
                let drill = match (object.plating, object.function) {
                    (nc::Plating::NonPlated, _) => Drill::NonPlated,
                    (nc::Plating::Plated, nc::Function::Via) => Drill::Via,
                    (nc::Plating::Plated, _) => Drill::Plated,
                };
                let (start, end, diameter) = match object.geometry {
                    nc::Geometry::Drill { at, diameter } => (at, at, diameter),
                    nc::Geometry::Slot {
                        start,
                        end,
                        diameter,
                    } => (start, end, diameter),
                };
                features.hole(start, end, diameter, drill, &[]);
            }
            per_step.push(features);
        }
        rows.push((layer, per_step));
    }
    Ok(rows)
}

fn nc_from_step(imported: &Design, step_id: u32) -> Result<nc::Document> {
    let mut nc = nc::Document::new();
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
        pcb_ir::dialects::ipc::lower_to_nc(&doc, &mut nc).map_err(anyhow::Error::msg)?;
    }
    Ok(nc)
}

fn rout_span(
    imported: &Design,
    copper: &[Symbol],
    span: Option<ipc2581::types::LayerSpan>,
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
    steps: &[(&StepDefinition, u32)],
    fab_profile: &BoardArrayFabricationProfile,
    resolution: Resolution,
) -> Result<Option<(Layer, Vec<Features>)>> {
    if fab_profile.purpose != LayoutPurpose::FabricationPanel
        || fab_profile.assembly_panel_outlines.is_empty()
    {
        return Ok(None);
    }
    let root_index = steps.len() - 1;
    let root = steps[root_index].0;
    let direct_children: HashSet<Symbol> = root
        .step_repeats
        .iter()
        .filter(|r| r.nx > 0 && r.ny > 0)
        .map(|r| r.step_ref)
        .collect();
    let deeper_children: HashSet<Symbol> = steps[..root_index]
        .iter()
        .flat_map(|(s, _)| s.step_repeats.iter())
        .filter(|r| r.nx > 0 && r.ny > 0)
        .map(|r| r.step_ref)
        .collect();
    let native = direct_children.is_disjoint(&deeper_children);

    let mut per_step = vec![Features::default(); steps.len()];
    if native {
        let doc = &imported.geometry;
        for (idx, &(step, step_id)) in steps[..root_index].iter().enumerate() {
            if !direct_children.contains(&step.name) {
                continue;
            }
            let layout_step = &doc.layout.steps[step_id as usize];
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
                per_step[idx] = stroke_contours(&contours, resolution)?;
            }
        }
    } else {
        let contours: Vec<ContourBuf> = fab_profile
            .assembly_panel_outlines
            .iter()
            .flatten()
            .cloned()
            .collect();
        per_step[root_index] = stroke_contours(&contours, resolution)?;
    }

    if per_step.iter().all(Features::is_empty) {
        return Ok(None);
    }
    Ok(Some((
        Layer {
            name: "assembly_panel_outlines".to_string(),
            kind: LayerType::Document,
            span: None,
            dielectric_name: None,
            attrs: Vec::new(),
        },
        per_step,
    )))
}

fn stroke_contours(contours: &[ContourBuf], resolution: Resolution) -> Result<Features> {
    let mut artwork = ArtworkDoc::<(), ()>::new();
    let layer = artwork.push_layer(ArtworkLayer {
        name: "assembly_panel_outlines".to_string(),
        role: LayerRole::Profile,
        side: IrSide::None,
        objects: Span::EMPTY,
        bbox: BBox::empty(),
        meta: (),
    });
    let path = artwork.push_path(
        Paint::Stroke(StrokeStyle::round(PROFILE_STROKE_WIDTH_MM)),
        contours.to_vec(),
    );
    let bbox = artwork.path_bbox(path);
    artwork.push_object(
        layer,
        ArtworkObject {
            polarity: Polarity::Dark,
            order: PaintOrder {
                stage: PaintStage::Overlay,
            },
            geometry: ArtworkGeometry::Stroke { path },
            bbox,
            meta: (),
        },
    );
    Ok(lower_artwork_layer(&artwork, resolution.accuracy, |_| Tag::<String>::default())?.features)
}

/// Build one valid ODB++ step profile (one island, any interior holes) per step.
/// Non-root steps use their own IPC `<Profile>`; the root panel step uses the
/// fabrication profile (stock outline minus cutouts and V-score reliefs).
fn build_step_profiles(
    imported: &Design,
    steps: &[(&StepDefinition, u32)],
    fab_profile: &BoardArrayFabricationProfile,
    resolution: Resolution,
) -> Result<Vec<Vec<(Polygon, bool)>>> {
    let doc = &imported.geometry;
    let root_index = steps.len() - 1;
    let mut profiles: Vec<Vec<(Polygon, bool)>> = Vec::with_capacity(steps.len());
    let mut bboxes: HashMap<Symbol, BBox> = HashMap::new();

    for (idx, &(step, step_id)) in steps.iter().enumerate() {
        let profile = if idx == root_index && !fab_profile.array_outlines.is_empty() {
            profile_from_contours(
                &fab_profile.array_outlines,
                &fab_profile.material_removal,
                true,
                resolution,
            )?
        } else {
            let layout_step = &doc.layout.steps[step_id as usize];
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
            } else {
                fallback_bbox_profile(imported, step, &bboxes)?
            }
        };

        let mut bbox = BBox::empty();
        for (poly, _) in &profile {
            for &p in poly {
                bbox.include_point(p);
            }
        }
        bboxes.insert(step.name, bbox);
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
    let shapes = simplify_shapes(region.into_rings(), FillRule::NonZero);
    // ODB++ step profiles allow one island with any number of holes. Pick the
    // largest outer shell so a valid profile is always emitted.
    let best = shapes
        .into_iter()
        .filter(|shape| !shape.is_empty())
        .max_by(|a, b| {
            ring_signed_area(&a[0])
                .abs()
                .total_cmp(&ring_signed_area(&b[0]).abs())
        })
        .context("step profile enclosed no area after subtracting cutouts")?;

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

/// Convert a ring to a `Polygon`, dropping consecutive points that would round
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

/// Synthesize a bounding-box profile for a step that declares no `<Profile>` of
/// its own, enclosing every placed child step's profile and its own layers.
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
        let rad = repeat.angle.to_radians();
        let (sin, cos) = rad.sin_cos();
        for iy in 0..repeat.ny {
            for ix in 0..repeat.nx {
                let tx = repeat.x + f64::from(ix) * repeat.dx;
                let ty = repeat.y + f64::from(iy) * repeat.dy;
                for c in corners {
                    let qx = c.x - child_datum.x;
                    let qy = c.y - child_datum.y;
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

/// Convert IPC-2581 CCW degrees to ODB++ CW degrees in `[0, 360)`.
fn odb_cw_angle(ipc_ccw_deg: f64) -> f64 {
    let cw = (-ipc_ccw_deg).rem_euclid(360.0);
    if cw < 0.5e-6 || (360.0 - cw) < 0.5e-6 {
        0.0
    } else {
        cw
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::odb::{OdbExportOptions, build_odb_model};

    const MULTI_STEP_PANEL_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="USERDEF" level="1"/>
    <StepRef name="fab_panel"/>
    <LayerRef name="F.Cu"/>
    <LayerRef name="In1.Cu"/>
    <LayerRef name="In2.Cu"/>
    <LayerRef name="B.Cu"/>
    <LayerRef name="Drill_Thru"/>
    <LayerRef name="Drill_Blind"/>
    <LayerRef name="Drill_Buried"/>
    <LayerRef name="Breakout_Drill"/>
    <LayerRef name="V_Cut_Layer"/>
    <LayerRef name="Score_Layer"/>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="r1"><Circle diameter="1.0"/></EntryStandard>
      <EntryStandard id="rect1"><RectCenter width="3.0" height="1.2"/></EntryStandard>
    </DictionaryStandard>
    <DictionaryLineDesc units="MILLIMETER">
      <EntryLineDesc id="l03"><LineDesc lineEnd="ROUND" lineWidth="0.3"/></EntryLineDesc>
    </DictionaryLineDesc>
  </Content>
  <Ecad name="panel_test">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="F.Cu" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="In1.Cu" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="In2.Cu" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="B.Cu" layerFunction="SIGNAL" side="BOTTOM" polarity="POSITIVE"/>
      <Layer name="Drill_Thru" layerFunction="DRILL" side="ALL" polarity="POSITIVE">
        <Span fromLayer="F.Cu" toLayer="B.Cu"/>
      </Layer>
      <Layer name="Drill_Blind" layerFunction="DRILL" side="ALL" polarity="POSITIVE">
        <Span fromLayer="F.Cu" toLayer="In1.Cu"/>
      </Layer>
      <Layer name="Drill_Buried" layerFunction="DRILL" side="ALL" polarity="POSITIVE">
        <Span fromLayer="In1.Cu" toLayer="In2.Cu"/>
      </Layer>
      <Layer name="Breakout_Drill" layerFunction="DRILL" side="ALL" polarity="POSITIVE">
        <Span fromLayer="F.Cu" toLayer="B.Cu"/>
      </Layer>
      <Layer name="V_Cut_Layer" layerFunction="V_CUT" side="NONE" polarity="POSITIVE"/>
      <Layer name="Score_Layer" layerFunction="SCORE" side="NONE" polarity="POSITIVE"/>
      <Stackup name="stack" overallThickness="1.6" tolPlus="0.16" tolMinus="0.16">
        <StackupGroup name="main" thickness="1.6" tolPlus="0.16" tolMinus="0.16">
          <StackupLayer layerOrGroupRef="F.Cu" thickness="0.035" tolPlus="0" tolMinus="0" sequence="1"/>
          <StackupLayer layerOrGroupRef="In1.Cu" thickness="0.035" tolPlus="0" tolMinus="0" sequence="2"/>
          <StackupLayer layerOrGroupRef="In2.Cu" thickness="0.035" tolPlus="0" tolMinus="0" sequence="3"/>
          <StackupLayer layerOrGroupRef="B.Cu" thickness="0.035" tolPlus="0" tolMinus="0" sequence="4"/>
        </StackupGroup>
      </Stackup>
      <Step name="unit_board">
        <Datum x="5.0" y="3.0"/>
        <Profile>
          <Polygon>
            <PolyBegin x="2.0" y="1.0"/>
            <PolyStepSegment x="16.0" y="1.0"/>
            <PolyStepSegment x="16.0" y="11.0"/>
            <PolyStepSegment x="2.0" y="11.0"/>
            <PolyStepSegment x="2.0" y="1.0"/>
          </Polygon>
        </Profile>
        <LayerFeature layerRef="F.Cu">
          <Set polarity="POSITIVE">
            <Pad padUsage="TOEPRINT">
              <Xform rotation="25" mirror="false"/>
              <Location x="8.0" y="6.0"/>
              <StandardPrimitiveRef id="rect1"/>
            </Pad>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="Drill_Thru">
          <Set>
            <Hole name="h1" diameter="1.0" platingStatus="PLATED" plusTol="0.05" minusTol="0.05" x="4.0" y="3.0"/>
            <SlotCavity name="s1" platingStatus="PLATED" plusTol="0.05" minusTol="0.05">
              <Location x="12.0" y="8.0"/>
              <Xform rotation="20.0"/>
              <Oval width="2.2" height="0.6"/>
            </SlotCavity>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="Drill_Blind">
          <Set>
            <Hole name="bv1" diameter="0.4" platingStatus="VIA" plusTol="0.05" minusTol="0.05" x="6.5" y="7.5"/>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="Drill_Buried">
          <Set>
            <Hole name="bur1" diameter="0.5" platingStatus="VIA" plusTol="0.05" minusTol="0.05" x="8.5" y="3.5"/>
          </Set>
        </LayerFeature>
      </Step>
      <Step name="sub_array">
        <Datum x="2.0" y="4.0"/>
        <Profile>
          <Polygon>
            <PolyBegin x="0.0" y="0.0"/>
            <PolyStepSegment x="95.0" y="0.0"/>
            <PolyStepSegment x="95.0" y="55.0"/>
            <PolyStepSegment x="0.0" y="55.0"/>
            <PolyStepSegment x="0.0" y="0.0"/>
          </Polygon>
          <Cutout>
            <PolyBegin x="44.0" y="42.0"/>
            <PolyStepSegment x="52.0" y="42.0"/>
            <PolyStepSegment x="52.0" y="48.0"/>
            <PolyStepSegment x="44.0" y="48.0"/>
            <PolyStepSegment x="44.0" y="42.0"/>
          </Cutout>
        </Profile>
        <StepRepeat stepRef="unit_board" x="12.0" y="10.0" nx="2" ny="2" dx="22.0" dy="18.0" angle="30.0" mirror="false"/>
        <StepRepeat stepRef="unit_board" x="68.0" y="24.0" nx="2" ny="1" dx="20.0" dy="0.0" angle="135.0" mirror="true"/>
        <LayerFeature layerRef="Breakout_Drill">
          <Set>
            <Hole name="mb1" diameter="0.8" platingStatus="NONPLATED" plusTol="0.05" minusTol="0.05" x="45.0" y="5.0"/>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="V_Cut_Layer">
          <Set polarity="POSITIVE">
            <Features>
              <Line startX="0.0" startY="26.0" endX="95.0" endY="26.0">
                <LineDescRef id="l03"/>
              </Line>
            </Features>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="Score_Layer">
          <Set polarity="POSITIVE">
            <Features>
              <Line startX="56.0" startY="0.0" endX="56.0" endY="55.0">
                <LineDescRef id="l03"/>
              </Line>
            </Features>
          </Set>
        </LayerFeature>
      </Step>
      <Step name="fab_panel">
        <Profile>
          <Polygon>
            <PolyBegin x="0.0" y="0.0"/>
            <PolyStepSegment x="180.0" y="0.0"/>
            <PolyStepSegment x="180.0" y="130.0"/>
            <PolyStepSegment x="0.0" y="130.0"/>
            <PolyStepSegment x="0.0" y="0.0"/>
          </Polygon>
          <Cutout>
            <PolyBegin x="5.0" y="5.0"/>
            <PolyStepSegment x="12.0" y="5.0"/>
            <PolyStepSegment x="12.0" y="12.0"/>
            <PolyStepSegment x="5.0" y="12.0"/>
            <PolyStepSegment x="5.0" y="5.0"/>
          </Cutout>
        </Profile>
        <StepRepeat stepRef="sub_array" x="15.0" y="15.0" nx="1" ny="1" dx="0.0" dy="0.0" angle="0.0" mirror="false"/>
        <StepRepeat stepRef="sub_array" x="170.0" y="20.0" nx="1" ny="1" dx="0.0" dy="0.0" angle="90.0" mirror="true"/>
        <LayerFeature layerRef="F.Cu">
          <Set polarity="POSITIVE">
            <Pad padUsage="GLOBAL_FIDUCIAL">
              <Location x="175.0" y="125.0"/>
              <StandardPrimitiveRef id="r1"/>
            </Pad>
          </Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>
"#;

    #[test]
    fn multi_step_panel_preserves_hierarchy_transforms_spans_vcut_and_profiles() {
        let ipc = ipc2581::Ipc2581::parse(MULTI_STEP_PANEL_XML).unwrap();
        let imported = pcb_ir::import::ipc2581::import_design(&ipc, Resolution::default()).unwrap();
        let model = build_odb_model(
            &imported,
            "panel_test",
            &OdbExportOptions::default(),
            Resolution::default(),
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let report = model.write(dir.path()).unwrap();
        assert_eq!(report.errors(), 0);
        assert_eq!(report.warnings(), 0);

        // Steps stay hierarchical in topological order (children before parents).
        let step_names: Vec<&str> = model.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(step_names, ["unit_board", "sub_array", "fab_panel"]);

        // Datums and STEP-REPEAT transforms (IPC CCW -> ODB CW, multiple grids, mirror).
        let unit_hdr =
            std::fs::read_to_string(dir.path().join("steps/unit_board/stephdr")).unwrap();
        assert!(unit_hdr.contains("X_DATUM=5\nY_DATUM=3\n"), "{unit_hdr}");
        let sub_hdr = std::fs::read_to_string(dir.path().join("steps/sub_array/stephdr")).unwrap();
        assert!(sub_hdr.contains("X_DATUM=2\nY_DATUM=4\n"), "{sub_hdr}");
        assert!(
            sub_hdr.contains("NX=2\nNY=2\nANGLE=330\nFLIP=NO\nMIRROR=NO\n"),
            "{sub_hdr}"
        );
        assert!(
            sub_hdr.contains("NX=2\nNY=1\nANGLE=225\nFLIP=NO\nMIRROR=YES\n"),
            "{sub_hdr}"
        );
        let fab_hdr = std::fs::read_to_string(dir.path().join("steps/fab_panel/stephdr")).unwrap();
        assert!(
            fab_hdr.contains("ANGLE=270\nFLIP=NO\nMIRROR=YES\n"),
            "{fab_hdr}"
        );

        // Drill spans and V-cut/score rout layers with `.vcut` attribute.
        let find_layer = |name: &str| model.layers.iter().find(|l| l.name == name).unwrap();
        assert_eq!(
            find_layer("drill_pth").span,
            Some(("F.Cu".into(), "B.Cu".into()))
        );
        assert_eq!(
            find_layer("drill_pth_l1_l2").span,
            Some(("F.Cu".into(), "In1.Cu".into()))
        );
        assert_eq!(
            find_layer("drill_pth_l2_l3").span,
            Some(("In1.Cu".into(), "In2.Cu".into()))
        );
        assert_eq!(
            find_layer("drill_npth").span,
            Some(("F.Cu".into(), "B.Cu".into()))
        );
        for rout_name in ["V_Cut_Layer", "Score_Layer"] {
            let layer = find_layer(rout_name);
            assert_eq!(layer.kind, LayerType::Rout);
            assert_eq!(layer.span, Some(("F.Cu".into(), "B.Cu".into())));
            let feats = std::fs::read_to_string(dir.path().join(format!(
                "steps/sub_array/layers/{}/features",
                rout_name.to_ascii_lowercase()
            )))
            .unwrap();
            assert!(feats.contains("@0 .vcut\n"), "{feats}");
            assert!(
                feats
                    .lines()
                    .any(|l| l.starts_with("L ") && l.ends_with(";0"))
            );
        }

        // Fabrication panel emits `assembly_panel_outlines` natively on the child
        // assembly panel step (`sub_array`), not flattened onto `fab_panel`.
        assert_eq!(
            find_layer("assembly_panel_outlines").kind,
            LayerType::Document
        );
        let sub_outlines = std::fs::read_to_string(
            dir.path()
                .join("steps/sub_array/layers/assembly_panel_outlines/features"),
        )
        .unwrap();
        assert!(sub_outlines.lines().any(|l| l.starts_with("L ")));
        let root_outlines = std::fs::read_to_string(
            dir.path()
                .join("steps/fab_panel/layers/assembly_panel_outlines/features"),
        )
        .unwrap();
        assert!(!root_outlines.lines().any(|l| l.starts_with("L ")));

        // Root step profile keeps the panel cutout hole; `Board` scope exports only
        // the single canonical board step.
        let root_profile =
            std::fs::read_to_string(dir.path().join("steps/fab_panel/profile")).unwrap();
        assert!(
            root_profile
                .lines()
                .any(|l| l.starts_with("OB ") && l.ends_with(" I"))
        );
        assert!(
            root_profile
                .lines()
                .any(|l| l.starts_with("OB ") && l.ends_with(" H"))
        );

        let board_only = build_odb_model(
            &imported,
            "board_only",
            &OdbExportOptions {
                scope: ArtworkScope::Board,
                include_auxiliary_layers: false,
            },
            Resolution::default(),
        )
        .unwrap();
        assert_eq!(board_only.steps.len(), 1);
        assert_eq!(board_only.steps[0].name, "pcb");
        assert!(board_only.steps[0].repeats.is_empty());
        assert!(board_only.layers.iter().all(|l| l.kind != LayerType::Rout));
    }
}
