//! The board's artwork and drill rows, and its profile.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use gerberx2::from_artwork::ObjectAttributes;
use ipc2581::types::Side as IpcSide;
use odbpp::from_artwork::{Tag, lower_artwork_layer, polygons};
use odbpp::write::{Drill, Features, Layer, LayerType, Polygon};
use pcb_ir::dialects::ipc::{ArtworkScope, Design, profile_occurrences_for};
use pcb_ir::dialects::nc;
use pcb_ir::geom::Resolution;
use rayon::prelude::*;

use super::Row;
use crate::gerber::{
    GerberLayerRole, export_layer_plans, gerber_part_for_ipc_view, plan_artwork,
    standard_primitives,
};
use crate::manufacturing::drill::{XncSpanKey, nc_from_design, xnc_span_key};

const VIEW: ArtworkScope = ArtworkScope::Board;

/// The board's rows top to bottom, drill layers last.
pub(super) fn board_rows(imported: &Design, resolution: Resolution) -> Result<Vec<Row>> {
    let copper = imported.copper_stack();
    let part = gerber_part_for_ipc_view(imported, VIEW)?;
    let primitives = standard_primitives(imported);
    let plans = export_layer_plans(imported, &imported.layer_definitions, false);

    let mut rows = plans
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
            let artwork = plan_artwork(imported, &primitives, plan, part, VIEW, resolution)?;
            let lowered = lower_artwork_layer(&artwork, resolution.accuracy, tag)?;
            Ok((
                place,
                Row {
                    layer: Layer {
                        name: imported.resolve(plan.layer.name).to_string(),
                        kind,
                        span: None,
                        attrs: Vec::new(),
                    },
                    features: lowered.features,
                    nets: lowered.nets,
                },
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    rows.sort_by_key(|(place, _)| *place);
    let mut rows: Vec<Row> = rows.into_iter().map(|(_, row)| row).collect();
    rows.extend(drill_rows(imported, &copper)?);
    Ok(rows)
}

/// What an artwork object's Gerber attributes say in ODB++.
pub(super) fn tag(meta: &ObjectAttributes) -> Tag<String> {
    Tag {
        attrs: Vec::new(),
        net: meta.net.clone(),
    }
}

/// One drill layer per plating and span, between the copper layers it joins.
fn drill_rows(imported: &Design, copper: &[ipc2581::Symbol]) -> Result<Vec<Row>> {
    let mut groups = BTreeMap::<(nc::Plating, XncSpanKey), Row>::new();
    for object in nc_from_design(imported, VIEW)?.objects {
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
        let span = xnc_span_key(copper, &object.span);
        let row = groups.entry((object.plating, span)).or_insert_with(|| {
            let (from, to) = span.layer_numbers(copper.len());
            let plating = match object.plating {
                nc::Plating::Plated => "pth",
                nc::Plating::NonPlated => "npth",
            };
            let name = |index: usize| imported.resolve(copper[index - 1]).to_string();
            Row {
                layer: Layer {
                    name: match span {
                        XncSpanKey::ThroughBoard => format!("drill_{plating}"),
                        XncSpanKey::FromTo { .. } => format!("drill_{plating}_l{from}_l{to}"),
                    },
                    kind: LayerType::Drill,
                    span: (!copper.is_empty()).then(|| (name(from), name(to))),
                    attrs: Vec::new(),
                },
                features: Features::default(),
                nets: Vec::new(),
            }
        });
        let index = row.features.hole(start, end, diameter, drill, &[]);
        if let Some(net) = object.net {
            row.nets
                .push((imported.resolve(net).to_string(), index..index + 1));
        }
    }
    Ok(groups.into_values().collect())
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
