//! The board's artwork, dielectric, auxiliary, and drill rows, and its profile.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, Result, bail};
use gerberx2::from_artwork::ObjectAttributes;
use ipc2581::types::{LayerFunction, MountType, PackagePinMountType, Side as IpcSide};
use odbpp::from_artwork::{Tag, lower_artwork_layer, polygons};
use odbpp::write::{Attr, Dielectric, Drill, DrillType2, Features, Layer, LayerType, Polygon};
use pcb_ir::dialects::ipc::{ArtworkScope, Design, FeatureKind, LayerId, profile_occurrences_for};
use pcb_ir::dialects::nc;
use pcb_ir::geom::{Point, Resolution};
use rayon::prelude::*;

use super::Row;
use crate::accessors::castellations::EdgeHoles;
use crate::gerber::{
    GerberLayerRole, export_layer_plans, gerber_part_for_ipc_view, plan_artwork,
    standard_primitives,
};
use crate::manufacturing::drill::{XncSpanKey, xnc_span_key};
use crate::manufacturing::{BoardBuild, StackupMaterial};

const VIEW: ArtworkScope = ArtworkScope::Board;

/// Finished thickness of one ounce per square foot of copper, in microns.
const COPPER_UM_PER_OZ: f64 = 34.8;

/// Facts discovered while lowering drills, needed for model-level metadata and
/// `misc/userattr`.
#[derive(Debug, Default)]
pub(super) struct DrillSummary {
    pub has_castellated: bool,
    pub has_plated_slots: bool,
    pub has_pressfit: bool,
}

/// The board's rows top to bottom: physical layers (with dielectrics between
/// copper), drill layers, then optional auxiliary document layers.
pub(super) fn board_rows(
    imported: &Design,
    build: &BoardBuild,
    include_auxiliary_layers: bool,
    resolution: Resolution,
) -> Result<(Vec<Row>, DrillSummary)> {
    let copper = imported.copper_stack();
    let part = gerber_part_for_ipc_view(imported, VIEW)?;
    let primitives = standard_primitives(imported);
    let plans = export_layer_plans(
        imported,
        &imported.layer_definitions,
        include_auxiliary_layers,
    );

    let stackup_by_ref: HashMap<ipc2581::Symbol, (usize, &StackupMaterial)> = build
        .stackup
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .enumerate()
        .map(|(i, m)| (m.layer_ref, (i, m)))
        .collect();

    let mut rows = plans
        .par_iter()
        .enumerate()
        .filter_map(|(plan_idx, plan)| {
            let (kind, rank, auxiliary) = match plan.role {
                GerberLayerRole::Legend => (LayerType::SilkScreen, 0, false),
                GerberLayerRole::Paste => (LayerType::SolderPaste, 1, false),
                GerberLayerRole::Soldermask => (LayerType::SolderMask, 2, false),
                GerberLayerRole::Copper => (copper_layer_type(plan.layer.layer_function), 3, false),
                GerberLayerRole::AssemblyDrawing
                | GerberLayerRole::FabricationDrawing
                | GerberLayerRole::Glue
                | GerberLayerRole::AuxiliaryDrawing => (LayerType::Document, plan_idx, true),
                _ => return None,
            };
            let place = if auxiliary {
                (4, rank)
            } else if matches!(
                kind,
                LayerType::Signal | LayerType::PowerGround | LayerType::Mixed
            ) {
                let pos = stackup_by_ref
                    .get(&plan.layer.name)
                    .map(|&(idx, _)| idx)
                    .or_else(|| copper.iter().position(|c| *c == plan.layer.name))?;
                (1, pos)
            } else if plan.layer.side == Some(IpcSide::Bottom) {
                (2, 3 - rank)
            } else {
                (0, rank)
            };
            Some((place, kind, plan))
        })
        .map(|(place, kind, plan)| {
            let artwork = plan_artwork(imported, &primitives, plan, part, VIEW, resolution)?;
            let lowered = lower_artwork_layer(&artwork, resolution.accuracy, tag)?;
            let attrs = stackup_by_ref
                .get(&plan.layer.name)
                .map(|&(_, mat)| layer_attrs(kind, mat))
                .unwrap_or_default();
            Ok((
                place,
                Row {
                    layer: Layer {
                        name: imported.resolve(plan.layer.name).to_string(),
                        kind,
                        dielectric_name: None,
                        span: None,
                        attrs,
                    },
                    features: lowered.features,
                    nets: lowered.nets,
                },
            ))
        })
        .collect::<Result<Vec<_>>>()?;

    if let Some(stackup) = &build.stackup {
        let first_cu = stackup
            .iter()
            .position(|m| crate::layers::is_copper(m.function));
        let last_cu = stackup
            .iter()
            .rposition(|m| crate::layers::is_copper(m.function));
        if let (Some(first), Some(last)) = (first_cu, last_cu) {
            for (idx, mat) in stackup.iter().enumerate().take(last).skip(first + 1) {
                if !mat.function.is_dielectric() {
                    continue;
                }
                let kind = LayerType::Dielectric(dielectric_kind(mat.function));
                rows.push((
                    (1, idx),
                    Row {
                        layer: Layer {
                            name: mat.name.clone(),
                            kind,
                            dielectric_name: mat.material.as_deref().and_then(clean_material_name),
                            span: None,
                            attrs: layer_attrs(kind, mat),
                        },
                        features: Features::default(),
                        nets: Vec::new(),
                    },
                ));
            }
        }
    }

    let (drills, summary) = drill_rows(imported, &copper)?;
    for (idx, row) in drills.into_iter().enumerate() {
        rows.push(((3, idx), row));
    }
    rows.sort_by_key(|(place, _)| *place);
    Ok((rows.into_iter().map(|(_, row)| row).collect(), summary))
}

fn copper_layer_type(function: LayerFunction) -> LayerType {
    match function {
        LayerFunction::Plane => LayerType::PowerGround,
        LayerFunction::Mixed => LayerType::Mixed,
        _ => LayerType::Signal,
    }
}

fn dielectric_kind(function: LayerFunction) -> Dielectric {
    match function {
        LayerFunction::DielCore => Dielectric::Core,
        LayerFunction::DielPreg => Dielectric::Prepreg,
        _ => Dielectric::None,
    }
}

fn clean_material_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| c.is_ascii() && !c.is_ascii_control())
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("not specified")
        || trimmed.eq_ignore_ascii_case("user defined")
    {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn layer_attrs(kind: LayerType, mat: &StackupMaterial) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    match kind {
        LayerType::Signal | LayerType::PowerGround | LayerType::Mixed => {
            let cu_um = mat
                .thickness
                .filter(|&t| t.is_finite() && t > 0.0)
                .map(|t| t * 1000.0)
                .or_else(|| {
                    mat.copper_weight_oz
                        .filter(|&w| w.is_finite() && w > 0.0)
                        .map(|w| w * COPPER_UM_PER_OZ)
                });
            if let Some(um) = cu_um {
                attrs.push((".copper_weight".into(), decimal(um, 3)));
            }
        }
        LayerType::Dielectric(_) | LayerType::SolderMask => {
            if let Some(t) = mat.thickness.filter(|&t| t.is_finite() && t > 0.0) {
                attrs.push((".layer_dielectric".into(), decimal(t, 6)));
            }
            if let Some(er) = mat
                .dielectric_constant
                .filter(|&v| v.is_finite() && v > 0.0)
            {
                attrs.push((".dielectric_constant".into(), decimal(er, 6)));
            }
            if let Some(df) = mat.loss_tangent.filter(|&v| v.is_finite() && v > 0.0) {
                attrs.push((".loss_tangent".into(), decimal(df, 6)));
            }
        }
        LayerType::SolderPaste => {
            if let Some(t) = mat.thickness.filter(|&t| t.is_finite() && t > 0.0) {
                attrs.push((".layer_dielectric".into(), decimal(t, 6)));
            }
        }
        _ => {}
    }
    attrs
}

/// What an artwork object's Gerber attributes say in ODB++.
pub(super) fn tag(meta: &ObjectAttributes) -> Tag<String> {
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
            ["ComponentPad"] => {
                attrs.push(Attr::option(".pad_usage", 0)); // toeprint
            }
            ["ViaPad"] => {
                attrs.push(Attr::option(".pad_usage", 1)); // via
            }
            ["FiducialPad", "Global" | "Panel"] => {
                attrs.push(Attr::option(".pad_usage", 2)); // g_fiducial
            }
            ["FiducialPad", "Local"] => {
                attrs.push(Attr::option(".pad_usage", 3)); // l_fiducial
            }
            ["OtherPad", "BadBoardMark"] => {
                attrs.push(Attr::option(".board_mark", 0)); // bbm
            }
            ["CopperBalancing"] => {
                attrs.push(Attr::set(".pattern_fill"));
            }
            ["Other", "Vcut" | "Score"] => {
                attrs.push(Attr::set(".vcut"));
            }
            _ => {}
        }
    }
    Tag {
        attrs,
        net: meta.net.clone(),
    }
}

/// Press-fit components, pins, and their board-space locations from the source.
struct PressFitPins {
    components: HashSet<ipc2581::Symbol>,
    pins: HashSet<(ipc2581::Symbol, ipc2581::Symbol)>,
    locations: Vec<Point>,
}

impl PressFitPins {
    fn from_design(imported: &Design) -> Self {
        let mut components = HashSet::new();
        let mut pins = HashSet::new();
        let mut locations = Vec::new();
        let Ok(occurrences) = imported.component_occurrences(VIEW) else {
            return Self {
                components,
                pins,
                locations,
            };
        };
        for occ in occurrences {
            let Some(comp) = imported.component_definition(occ.id.component) else {
                continue;
            };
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
                            occ.root_from_component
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

fn spec_is_laser(imported: &Design, spec_ref: ipc2581::Symbol) -> bool {
    imported.specs.get(&spec_ref).is_some_and(|spec| {
        spec.items.iter().any(|item| {
            imported.resolve(item.element).eq_ignore_ascii_case("Tool")
                && item
                    .item_type
                    .is_some_and(|ty| imported.resolve(ty).eq_ignore_ascii_case("LASER"))
        })
    })
}

/// Every NC hole/slot of the design's drill and rout layers paired with
/// whether its source `SpecRef` chain declares a `Tool type="LASER"`.
fn nc_with_laser(imported: &Design) -> Result<Vec<(nc::Object, bool)>> {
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
            .materialize_layer(LayerId(layer_index as u32), VIEW)
            .with_context(|| {
                format!("failed to extract IPC-2581 drill/rout layer '{layer_name}'")
            })?;
        let mut nc = nc::Document::new();
        pcb_ir::dialects::ipc::lower_to_nc(&doc, &mut nc).map_err(anyhow::Error::msg)?;
        let layer_laser = doc.layers.first().is_some_and(|l| {
            l.spec_refs
                .slice(&doc.spec_refs)
                .iter()
                .any(|s| spec_is_laser(imported, s.spec))
        });
        let feature_laser: Vec<bool> = doc
            .layers
            .iter()
            .flat_map(|l| l.features.slice(&doc.features))
            .filter(|f| matches!(f.kind, FeatureKind::Hole | FeatureKind::Slot))
            .map(|f| {
                layer_laser
                    || f.spec_refs
                        .slice(&doc.spec_refs)
                        .iter()
                        .any(|s| spec_is_laser(imported, s.spec))
                    || f.set.is_some_and(|set_idx| {
                        doc.feature_sets[set_idx as usize]
                            .spec_refs
                            .slice(&doc.spec_refs)
                            .iter()
                            .any(|s| spec_is_laser(imported, s.spec))
                    })
            })
            .collect();
        for (idx, object) in nc.objects.into_iter().enumerate() {
            let laser = feature_laser.get(idx).copied().unwrap_or(layer_laser);
            out.push((object, laser));
        }
    }
    Ok(out)
}

/// One drill layer per plating and span, between the copper layers it joins.
fn drill_rows(imported: &Design, copper: &[ipc2581::Symbol]) -> Result<(Vec<Row>, DrillSummary)> {
    let edges = EdgeHoles::of(imported, VIEW)?;
    let pressfit = PressFitPins::from_design(imported);
    let mut summary = DrillSummary::default();
    let mut groups = BTreeMap::<(nc::Plating, XncSpanKey), Row>::new();

    for (object, laser) in nc_with_laser(imported)? {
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
                    && pressfit.matches(&object, center) =>
            {
                summary.has_pressfit = true;
                DrillType2::PressFit
            }
            _ => DrillType2::Standard,
        };
        let castellated = !is_slot
            && object.plating == nc::Plating::Plated
            && object.function == nc::Function::Component
            && edges.cuts(start, diameter);
        let mut attrs = Vec::new();
        if castellated {
            summary.has_castellated = true;
            attrs.push(Attr::set("castellated"));
        }

        let span = xnc_span_key(copper, &object.span);
        let row = groups.entry((object.plating, span)).or_insert_with(|| {
            let (from, to) = span.layer_numbers(copper.len());
            let plating = match object.plating {
                nc::Plating::Plated => "pth",
                nc::Plating::NonPlated => "npth",
            };
            let name = |index: usize| imported.resolve(copper[index - 1]).to_string();
            let mut layer_attrs = Vec::new();
            // A blind drill reaching the bottom copper layer without reaching
            // the top layer is drilled from the bottom side.
            if matches!(span, XncSpanKey::FromTo { .. }) && from > 1 && to == copper.len() {
                layer_attrs.push((".drill_layer_direction".into(), "bottom2top".into()));
            }
            Row {
                layer: Layer {
                    name: match span {
                        XncSpanKey::ThroughBoard => format!("drill_{plating}"),
                        XncSpanKey::FromTo { .. } => format!("drill_{plating}_l{from}_l{to}"),
                    },
                    kind: LayerType::Drill,
                    dielectric_name: None,
                    span: (!copper.is_empty()).then(|| (name(from), name(to))),
                    attrs: layer_attrs,
                },
                features: Features::default(),
                nets: Vec::new(),
            }
        });
        let index = row
            .features
            .hole_typed(start, end, diameter, drill, type2, &attrs);
        if let Some(net) = object.net {
            row.nets
                .push((imported.resolve(net).to_string(), index..index + 1));
        }
    }
    Ok((groups.into_values().collect(), summary))
}

/// The board profile: each outline an island, followed by its cutouts.
pub(super) fn board_profile(
    imported: &Design,
    resolution: Resolution,
) -> Result<Vec<(Polygon, bool)>> {
    let mut profile = Vec::new();
    let doc = &imported.geometry;
    for occurrence in profile_occurrences_for(doc, VIEW.profile_set()) {
        let contours = |path| doc.transformed_path_contours(path, occurrence.transform);
        for polygon in polygons(
            &contours(occurrence.profile.outer_path),
            resolution.accuracy,
        )? {
            profile.push((polygon, false));
        }
        for cutout in occurrence.profile.cutouts.slice(&doc.profile_cutouts) {
            for polygon in polygons(&contours(cutout.path), resolution.accuracy)? {
                profile.push((polygon, true));
            }
        }
    }
    if profile.is_empty() {
        bail!("the board has no profile to bound its ODB++ step");
    }
    Ok(profile)
}

/// Plain decimal without scientific notation or trailing zeros.
pub(super) fn decimal(value: f64, places: usize) -> String {
    let mut text = format!("{value:.places$}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if text == "-0" { "0".into() } else { text }
}
