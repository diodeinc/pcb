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
    let Some(last) = stackup
        .iter()
        .rposition(|m| crate::layers::is_copper(m.function))
    else {
        return Vec::new();
    };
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
            let cu_mm = pos(mat.thickness)
                .or_else(|| pos(mat.copper_weight_oz).map(|w| w * COPPER_MM_PER_OZ));
            if let Some(t) = cu_mm {
                attrs.push((".copper_weight".into(), um(t)));
            }
        }
        LayerType::Dielectric(_) | LayerType::SolderMask => {
            if let Some(t) = pos(mat.thickness) {
                attrs.push((".layer_dielectric".into(), mm(t)));
            }
            if let Some(er) = pos(mat.dielectric_constant) {
                attrs.push((".dielectric_constant".into(), mm(er)));
            }
            if let Some(df) = pos(mat.loss_tangent) {
                attrs.push((".loss_tangent".into(), mm(df)));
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
    let mut model = Vec::new();
    let mut step = Vec::new();
    if let Some(t) = build
        .overall_thickness
        .filter(|&t| t.is_finite() && t > 0.0)
    {
        let microns = um(t);
        model.push((".board_thickness".into(), microns.clone()));
        step.push((".board_thickness".into(), microns.clone()));
        match build.where_measured {
            Some(WhereMeasured::Metal) => step.push((".thickness_over_cu".into(), microns)),
            Some(WhereMeasured::Mask) => step.push((".thickness_over_sm".into(), microns)),
            _ => {}
        }
    }
    (model, step)
}

pub(super) fn user_attrs(drills: &DrillSummary) -> Vec<UserAttr> {
    if drills.has_castellated {
        vec![UserAttr {
            name: "castellated".into(),
            entity: "FEATURE",
            prompt: "Castellated Hole".into(),
        }]
    } else {
        Vec::new()
    }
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
        if let Some(kind) = match build.where_measured {
            Some(WhereMeasured::Metal) => Some("over plated copper"),
            Some(WhereMeasured::Mask) => Some("over mask on plated copper"),
            Some(WhereMeasured::Laminate) => Some("over laminate"),
            _ => None,
        } {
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

    let has_side = |pred: fn(LayerFunction) -> bool, target: IpcSide| {
        imported.layer_definitions.iter().any(|l| {
            pred(l.layer_function) && matches!(l.side, Some(s) if s == target || s == IpcSide::Both)
        })
    };
    let sides = |top: bool, bottom: bool, none: &'static str| match (top, bottom) {
        (true, true) => "Both",
        (true, false) => "Top",
        (false, true) => "Bottom",
        (false, false) => none,
    };
    let is_mask = |f| f == LayerFunction::Soldermask;
    let is_legend = |f| matches!(f, LayerFunction::Silkscreen | LayerFunction::Legend);
    requirements.push(node(
        "soldermask_sides",
        "Soldermask Sides",
        sides(
            has_side(is_mask, IpcSide::Top),
            has_side(is_mask, IpcSide::Bottom),
            "None",
        )
        .into(),
        None,
    ));
    requirements.push(node(
        "legend_sides",
        "Legend Sides",
        sides(
            has_side(is_legend, IpcSide::Top),
            has_side(is_legend, IpcSide::Bottom),
            "none",
        )
        .into(),
        None,
    ));

    if let Some(stackup) = &build.stackup {
        let color_for = |pred: fn(LayerFunction) -> bool, side: IpcSide| -> Option<String> {
            let mut found = stackup
                .iter()
                .filter(|m| {
                    pred(m.function) && matches!(m.side, Some(s) if s == side || s == IpcSide::Both)
                })
                .filter_map(|m| m.color.as_deref())
                .map(odb_color_name)
                .collect::<BTreeSet<_>>();
            (found.len() == 1).then(|| found.pop_first().unwrap())
        };
        for (name, display, pred, side) in [
            (
                "top_soldermask_color",
                "Top Soldermask Color",
                is_mask as fn(LayerFunction) -> bool,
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
            if let Some(c) = color_for(pred, side) {
                requirements.push(node(name, display, c, None));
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

fn odb_color_name(color: &str) -> String {
    match color {
        "Green" | "White" | "Yellow" | "Black" | "Blue" | "Red" => color.to_ascii_lowercase(),
        other => other.to_string(),
    }
}
