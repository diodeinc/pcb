//! Stackup layer classification, dielectric rows, layer/step/model attributes,
//! `misc/metadata.xml`, and `misc/userattr` shared by single boards and panels.

use std::collections::BTreeSet;

use ipc2581::types::{LayerFunction, Side as IpcSide, WhereMeasured};
use odbpp::write::{
    Dielectric, Layer, LayerType, Metadata, MetadataNode, StepMetadata, UserAttr, mm, um,
};
use pcb_ir::dialects::ipc::Design;

use super::PlannedStep;
use super::layers::DrillSummary;
use crate::manufacturing::{BoardBuild, StackupMaterial};

/// Finished thickness of one ounce per square foot of copper, in millimetres.
const COPPER_MM_PER_OZ: f64 = 0.0348;

pub(super) type AttrList = Vec<(String, String)>;

pub(super) fn copper_layer_type(function: LayerFunction) -> LayerType {
    match function {
        LayerFunction::Plane => LayerType::PowerGround,
        LayerFunction::Mixed => LayerType::Mixed,
        _ => LayerType::Signal,
    }
}

/// Dielectric matrix rows between the outer copper layers, each paired with its
/// stackup index.
pub(super) fn dielectric_rows(build: &BoardBuild) -> Vec<(usize, Layer)> {
    let Some(stackup) = &build.stackup else {
        return Vec::new();
    };
    let Some(first) = stackup
        .iter()
        .position(|m| crate::layers::is_copper(m.function))
    else {
        return Vec::new();
    };
    let last = stackup
        .iter()
        .rposition(|m| crate::layers::is_copper(m.function))
        .unwrap_or(first);
    stackup
        .iter()
        .enumerate()
        .take(last)
        .skip(first + 1)
        .filter(|(_, m)| m.function.is_dielectric())
        .map(|(idx, mat)| {
            let kind = LayerType::Dielectric(match mat.function {
                LayerFunction::DielCore => Dielectric::Core,
                LayerFunction::DielPreg => Dielectric::Prepreg,
                _ => Dielectric::None,
            });
            (
                idx,
                Layer {
                    name: mat.name.clone(),
                    kind,
                    dielectric_name: mat.material.as_deref().and_then(clean_material_name),
                    span: None,
                    attrs: layer_attrs(kind, mat),
                },
            )
        })
        .collect()
}

pub(super) fn layer_attrs(kind: LayerType, mat: &StackupMaterial) -> AttrList {
    let mut attrs = Vec::new();
    let pos = |v: Option<f64>| v.filter(|&x| x.is_finite() && x > 0.0);
    match kind {
        LayerType::Signal | LayerType::PowerGround | LayerType::Mixed => {
            if let Some(t) = pos(mat.thickness)
                .or_else(|| pos(mat.copper_weight_oz).map(|w| w * COPPER_MM_PER_OZ))
            {
                attrs.push((".copper_weight".into(), um(t)));
            }
        }
        LayerType::Dielectric(_) | LayerType::SolderMask => {
            for (k, v) in [
                (".layer_dielectric", mat.thickness),
                (".dielectric_constant", mat.dielectric_constant),
                (".loss_tangent", mat.loss_tangent),
            ] {
                if let Some(v) = pos(v) {
                    attrs.push((k.into(), mm(v)));
                }
            }
        }
        LayerType::SolderPaste => {
            if let Some(t) = pos(mat.thickness) {
                attrs.push((".layer_dielectric".into(), mm(t)));
            }
        }
        _ => {}
    }
    attrs
}

/// `.board_thickness`, `.thickness_over_cu`, and `.thickness_over_sm` in
/// microns (`UNITS=MIL_MICRON` under `UNITS=MM`).
pub(super) fn thickness_attrs(build: &BoardBuild) -> (AttrList, AttrList) {
    let Some(t) = build
        .overall_thickness
        .filter(|&t| t.is_finite() && t > 0.0)
    else {
        return (Vec::new(), Vec::new());
    };
    let microns = um(t);
    let mut step = vec![(".board_thickness".into(), microns.clone())];
    match build.where_measured {
        Some(WhereMeasured::Metal) => step.push((".thickness_over_cu".into(), microns.clone())),
        Some(WhereMeasured::Mask) => step.push((".thickness_over_sm".into(), microns.clone())),
        _ => {}
    }
    (vec![(".board_thickness".into(), microns)], step)
}

pub(super) fn user_attrs(drills: &DrillSummary) -> Vec<UserAttr> {
    if !drills.has_castellated {
        return Vec::new();
    }
    vec![UserAttr {
        name: "castellated".into(),
        entity: "FEATURE",
        prompt: "Castellated Hole".into(),
    }]
}

pub(super) fn board_metadata(
    imported: &Design,
    build: &BoardBuild,
    steps: &[PlannedStep<'_>],
    drills: &DrillSummary,
) -> Metadata {
    let node = |name, display, value: String, units| MetadataNode {
        name,
        display,
        value,
        units,
    };
    let mut header = Vec::new();
    if build.copper_count > 0 {
        header.push(node(
            "layer_count",
            "Layer Count",
            build.copper_count.to_string(),
            None,
        ));
    }

    let mut requirements = Vec::new();
    if let Some(t) = build
        .overall_thickness
        .filter(|&t| t.is_finite() && t > 0.0)
    {
        requirements.push(node(
            "board_thickness",
            "Board Thickness",
            mm(t),
            Some("MM"),
        ));
        let kind = match build.where_measured {
            Some(WhereMeasured::Metal) => Some("over plated copper"),
            Some(WhereMeasured::Mask) => Some("over mask on plated copper"),
            Some(WhereMeasured::Laminate) => Some("over laminate"),
            _ => None,
        };
        if let Some(kind) = kind {
            requirements.push(node(
                "board_thickness_type",
                "Board Thickness Type",
                kind.into(),
                None,
            ));
        }
        for (name, display, tol) in [
            (
                "board_thickness_tol_plus",
                "Board Thickness Tol Plus",
                build.thickness_tol_plus_mm,
            ),
            (
                "board_thickness_tol_minus",
                "Board Thickness Tol Minus",
                build.thickness_tol_minus_mm,
            ),
        ] {
            if let Some(v) = tol.filter(|&v| v.is_finite() && v > 0.0) {
                requirements.push(node(name, display, mm(v), Some("MM")));
            }
        }
    }

    let is_mask: fn(LayerFunction) -> bool = |f| f == LayerFunction::Soldermask;
    let is_legend: fn(LayerFunction) -> bool =
        |f| matches!(f, LayerFunction::Silkscreen | LayerFunction::Legend);
    // The faces the layer matrix places each layer on.
    let on = |side: Option<IpcSide>, target: IpcSide| {
        let (top, bottom) = super::layers::faces(side);
        if target == IpcSide::Top { top } else { bottom }
    };
    let has_side = |pred: fn(LayerFunction) -> bool, target: IpcSide| {
        (imported.layer_definitions.iter()).any(|l| pred(l.layer_function) && on(l.side, target))
    };
    for (name, display, pred, none) in [
        ("soldermask_sides", "Soldermask Sides", is_mask, "None"),
        ("legend_sides", "Legend Sides", is_legend, "none"),
    ] {
        let side = match (
            has_side(pred, IpcSide::Top),
            has_side(pred, IpcSide::Bottom),
        ) {
            (true, true) => "Both",
            (true, false) => "Top",
            (false, true) => "Bottom",
            (false, false) => none,
        };
        requirements.push(node(name, display, side.into(), None));
    }

    if let Some(stackup) = &build.stackup {
        for (name, display, pred, side) in [
            (
                "top_soldermask_color",
                "Top Soldermask Color",
                is_mask,
                IpcSide::Top,
            ),
            (
                "bottom_soldermask_color",
                "Bottom Soldermask Color",
                is_mask,
                IpcSide::Bottom,
            ),
            (
                "top_legend_color",
                "Top Legend Color",
                is_legend,
                IpcSide::Top,
            ),
            (
                "bottom_legend_color",
                "Bottom Legend Color",
                is_legend,
                IpcSide::Bottom,
            ),
        ] {
            let mut found: BTreeSet<String> = stackup
                .iter()
                .filter(|m| pred(m.function) && on(m.side, side))
                .filter_map(|m| m.color.as_deref())
                .map(odb_color_name)
                .collect();
            if found.len() == 1 {
                requirements.push(node(name, display, found.pop_first().unwrap(), None));
            }
        }
    }

    if drills.has_plated_slots {
        requirements.push(node("plated_slots", "Plated Slots", "yes".into(), None));
    }

    let odb_finish = build.finish.map(|finish| match finish {
        "Immersion silver" => "Immersion Silver",
        "Immersion tin" => "White Tin",
        other => other,
    });
    let step_meta = steps
        .iter()
        .enumerate()
        .map(|(idx, step)| {
            let mut meta = StepMetadata {
                step: step.name.clone(),
                ..StepMetadata::default()
            };
            let bbox = imported.geometry.layout.steps[step.id as usize].bbox;
            if !bbox.is_empty() {
                meta.header.push(node(
                    "part_x_size",
                    "Part X Size",
                    mm(bbox.width()),
                    Some("MM"),
                ));
                meta.header.push(node(
                    "part_y_size",
                    "Part Y Size",
                    mm(bbox.height()),
                    Some("MM"),
                ));
            }
            if let Some(finish) = odb_finish {
                meta.manufacturing.push(node(
                    "surface_finish_pads",
                    "Surface Finish Pads",
                    finish.into(),
                    None,
                ));
            }
            if drills.step_plugs_vias[idx] {
                meta.manufacturing
                    .push(node("plug_vias", "Plug Vias", "yes".into(), None));
            }
            if drills.step_has_pressfit[idx] {
                meta.assembly.push(node(
                    "pressfit_technology",
                    "Pressfit Technology",
                    "yes".into(),
                    None,
                ));
            }
            meta
        })
        .collect();

    Metadata {
        header,
        requirements,
        steps: step_meta,
    }
}

fn clean_material_name(raw: &str) -> Option<String> {
    let cleaned = raw
        .split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_ascii() && !c.is_ascii_control())
                .collect::<String>()
        })
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!cleaned.is_empty()
        && !cleaned.eq_ignore_ascii_case("not specified")
        && !cleaned.eq_ignore_ascii_case("user defined"))
    .then_some(cleaned)
}

fn odb_color_name(color: &str) -> String {
    match color {
        "Green" | "White" | "Yellow" | "Black" | "Blue" | "Red" => color.to_ascii_lowercase(),
        other => other.to_string(),
    }
}
