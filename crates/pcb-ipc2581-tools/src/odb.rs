//! ODB++ export of the canonical board: the fabrication layers the Gerber
//! export images, the drill layers, and the board profile, in one step.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use ipc2581::types::Side as IpcSide;
use odbpp::from_artwork::{lower_artwork_layer, polygons};
use odbpp::write::{Features, Layer, LayerType, Model, Tool};
use pcb_ir::dialects::ipc::{ArtworkScope, Design, profile_occurrences_for};
use pcb_ir::dialects::nc;
use pcb_ir::geom::{Polarity, Resolution};
use rayon::prelude::*;

use crate::gerber::{
    GerberLayerRole, export_layer_plans, gerber_part_for_ipc_view, plan_artwork,
    standard_primitives,
};
use crate::manufacturing::drill::{XncSpanKey, nc_from_design, xnc_span_key};

const VIEW: ArtworkScope = ArtworkScope::Board;

/// The board as an ODB++ product model named `name`, matrix rows top to
/// bottom with drill layers last.
pub fn build_odb_model(imported: &Design, name: &str, resolution: Resolution) -> Result<Model> {
    let copper = imported.copper_stack();
    let part = gerber_part_for_ipc_view(imported, VIEW)?;
    let primitives = standard_primitives(imported);
    let plans = export_layer_plans(imported, &imported.layer_definitions, false);

    let mut layers = plans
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
            let features = lower_artwork_layer(&artwork, resolution.accuracy)?;
            Ok((
                place,
                Layer {
                    name: imported.resolve(plan.layer.name).to_string(),
                    kind,
                    span: None,
                    features,
                    tools: Vec::new(),
                },
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    layers.sort_by_key(|(place, _)| *place);
    let mut layers: Vec<Layer> = layers.into_iter().map(|(_, layer)| layer).collect();
    layers.extend(drill_layers(imported, &copper)?);

    let mut profile = Vec::new();
    for occurrence in profile_occurrences_for(&imported.geometry, VIEW.profile_set()) {
        let doc = &imported.geometry;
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

    Ok(Model {
        name: name.to_string(),
        step: "pcb".to_string(),
        profile,
        layers,
        source: format!("pcb {}", env!("CARGO_PKG_VERSION")),
        date: chrono::Local::now().format("%Y%m%d.%H%M%S").to_string(),
    })
}

/// One drill layer per plating and span, between the copper layers it joins.
fn drill_layers(imported: &Design, copper: &[ipc2581::Symbol]) -> Result<Vec<Layer>> {
    let mut groups = BTreeMap::<(nc::Plating, XncSpanKey), (Features, Vec<Tool>)>::new();
    for object in nc_from_design(imported, VIEW)?.objects {
        let (features, tools) = groups
            .entry((object.plating, xnc_span_key(copper, &object.span)))
            .or_default();
        let diameter = match object.geometry {
            nc::Geometry::Drill { at, diameter } => {
                features.pad(
                    at,
                    &format!("r{}", odbpp::write::um(diameter)),
                    Polarity::Dark,
                );
                diameter
            }
            nc::Geometry::Slot {
                start,
                end,
                diameter,
            } => {
                let symbol = format!("r{}", odbpp::write::um(diameter));
                features.line(start, end, &symbol, Polarity::Dark);
                diameter
            }
        };
        let tool = Tool {
            plated: object.plating == nc::Plating::Plated,
            via: object.function == nc::Function::Via,
            diameter,
        };
        if !tools.contains(&tool) {
            tools.push(tool);
        }
    }
    let name = |index: usize| imported.resolve(copper[index - 1]).to_string();
    Ok(groups
        .into_iter()
        .map(|((plating, span), (features, tools))| {
            let (from, to) = span.layer_numbers(copper.len());
            let plating = match plating {
                nc::Plating::Plated => "pth",
                nc::Plating::NonPlated => "npth",
            };
            Layer {
                name: match span {
                    XncSpanKey::ThroughBoard => format!("drill_{plating}"),
                    XncSpanKey::FromTo { .. } => format!("drill_{plating}_l{from}_l{to}"),
                },
                kind: LayerType::Drill,
                span: (!copper.is_empty()).then(|| (name(from), name(to))),
                features,
                tools,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc2581::Ipc2581;

    fn usb_micro_b() -> Model {
        // Git may check the fixture out with CRLF on Windows.
        let xml = include_str!("commands/dfm/fixtures/usb_micro_b.xml").replace("\r\n", "\n");
        let resolution = Resolution::default();
        let imported =
            pcb_ir::import::ipc2581::import_design(&Ipc2581::parse(&xml).unwrap(), resolution)
                .unwrap();
        build_odb_model(&imported, "usb_micro_b", resolution).unwrap()
    }

    #[test]
    fn board_exports_a_valid_model_stacked_top_to_bottom() {
        let model = usb_micro_b();
        let dir = tempfile::tempdir().unwrap();
        let report = model.write(dir.path()).unwrap();
        assert_eq!(report.errors(), 0);

        let rows: Vec<_> = model
            .layers
            .iter()
            .map(|l| (l.name.as_str(), l.kind))
            .collect();
        assert_eq!(
            rows,
            [
                ("F.Silkscreen", LayerType::SilkScreen),
                ("F.Paste", LayerType::SolderPaste),
                ("F.Mask", LayerType::SolderMask),
                ("F.Cu", LayerType::Signal),
                ("B.Cu", LayerType::Signal),
                ("B.Mask", LayerType::SolderMask),
                ("B.Paste", LayerType::SolderPaste),
                ("B.Silkscreen", LayerType::SilkScreen),
                ("drill_pth", LayerType::Drill),
            ]
        );
        let drill = model.layers.last().unwrap();
        assert_eq!(drill.span, Some(("F.Cu".into(), "B.Cu".into())));
        // The four shield slots, the board's only holes, are drawn as lines.
        let features =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/drill_pth/features"))
                .unwrap();
        assert_eq!(features.lines().filter(|l| l.starts_with("L ")).count(), 4);
    }

    #[test]
    fn a_model_the_validator_rejects_is_not_written() {
        let mut model = usb_micro_b();
        model.layers.push(model.layers[0].clone());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.tgz");
        let error = model.write(&out).unwrap_err().to_string();
        assert!(
            error.starts_with("refusing to write an invalid ODB++ product model"),
            "{error}"
        );
        assert!(!out.exists());
    }
}
