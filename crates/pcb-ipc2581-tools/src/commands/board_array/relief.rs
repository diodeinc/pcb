//! Component clearance in the stock already reserved by the packing plan.
use std::collections::HashMap;

use anyhow::{Context, Result, ensure};
use glam::{DVec2, DVec3};
use ipc2581::Ipc2581;
use pcb_ir::dialects::{
    Side,
    assembly::Population,
    ipc::{ArtworkScope, Design, analysis::board_step},
};
use pcb_ir::geom::{
    Affine2, BBox, ContourSet, FillRule, Point, Resolution, attachment::transform_region,
    region::ring_signed_area,
};
use pcb_step::scene::model_transform;
use rayon::prelude::*;
use triangulate::colored_mesh::tessellate_step_bytes;

use super::eligibility::Evidence;
use crate::models::{
    ComponentModelRef, MODEL_ATTRIBUTE_PREFIX, component_model_refs, decode_model,
};

pub(super) const CLEARANCE_MM: f64 = 0.5;

pub(super) fn pockets(
    overhang: &ContourSet,
    clearance: &ContourSet,
    board: &ContourSet,
    nominal: &ContourSet,
    web_mm: f64,
) -> Result<ContourSet> {
    if overhang.is_empty() {
        return Ok(overhang.clone());
    }
    // A detached lip can oppose even a straight edge. At an attached
    // pocket's mouth, closing against that edge would eat tab landings.
    let radius = web_mm / 2.0;
    let notches = convex_hull(board)?.difference(nominal)?;
    let mut opposing = Vec::new();
    for pocket in clearance.connected_components() {
        opposing.push(if pocket.intersection(nominal)?.is_empty() {
            pocket
        } else {
            pocket.intersection(&notches)?
        });
    }
    let opposing = ContourSet::union_all(board.resolution, opposing)?;
    let expanded = overhang.disk_dilate(CLEARANCE_MM + radius)?;
    let expanded = ContourSet::union_all(
        board.resolution,
        expanded
            .connected_components()
            .into_iter()
            .map(|pocket| smooth_pocket(pocket, radius))
            .collect::<Result<Vec<_>>>()?,
    )?;
    if opposing.is_empty() {
        return Ok(expanded.disk_erode(radius)?);
    }
    // Include the opposing wall through the full web width, plus
    // the erosion radius, without closing unrelated outline slots.
    let nearby = nominal
        .disk_dilate(radius)?
        .intersection(&opposing.disk_dilate(web_mm + radius)?)?;
    Ok(expanded.union(&nearby)?.disk_erode(radius)?)
}

fn convex_hull(region: &ContourSet) -> Result<ContourSet> {
    let mut points: Vec<_> = region
        .rings
        .iter()
        .flatten()
        .copied()
        .map(DVec2::from_array)
        .collect();
    points.sort_unstable_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
    let mut hull = Vec::<DVec2>::new();
    for _ in 0..2 {
        let start = hull.len();
        for &p in &points {
            while hull.len() >= start + 2 {
                let a = hull[hull.len() - 2];
                let b = hull[hull.len() - 1];
                if (b - a).perp_dot(p - a) > 0.0 {
                    break;
                }
                hull.pop();
            }
            hull.push(p);
        }
        hull.pop();
        points.reverse();
    }
    Ok(ContourSet::from_rings(
        vec![hull.iter().map(|p| p.to_array()).collect()],
        FillRule::NonZero,
        region.resolution,
    )?)
}

/// Bridge shallow scallops (e.g. successive antenna turns). Check each
/// concavity independently so deeper recesses retain their material.
fn smooth_pocket(pocket: ContourSet, radius: f64) -> Result<ContourSet> {
    let bays = convex_hull(&pocket)?.difference(&pocket)?;
    if bays.is_empty() {
        return Ok(pocket);
    }
    let limit = pocket.disk_dilate(radius)?;
    let mut filled = vec![pocket];
    for bay in bays.connected_components() {
        if bay.difference(&limit)?.is_empty() {
            filled.push(bay);
        }
    }
    Ok(ContourSet::union_all(bays.resolution, filled)?)
}

/// A placement courtyard need not enclose the model (e.g. an SMA barrel).
/// Cull against the transformed mesh bounds, including at board notches.
pub(super) fn model_evidence(
    ipc: &Ipc2581,
    design: &Design,
    board: &ContourSet,
    thickness_mm: f64,
) -> Result<Vec<Evidence>> {
    let (_, step) = board_step(&design.geometry).context("missing board step")?;
    let source = ipc
        .ecad()
        .context("missing ECAD section")?
        .cad_data
        .steps
        .iter()
        .find(|s| s.name == step.source_step_ref)
        .context("missing board step")?;
    let payloads: HashMap<_, _> = source
        .nonstandard_attributes
        .iter()
        .filter_map(|a| {
            Some((
                ipc.resolve(a.name).strip_prefix(MODEL_ATTRIBUTE_PREFIX)?,
                ipc.resolve(a.value?),
            ))
        })
        .collect();
    if payloads.is_empty() {
        return Ok(Vec::new());
    }
    let boundary = board.prepare_query();
    let inside = |bounds: BBox| {
        boundary.segments_meeting(bounds).next().is_none()
            && boundary.contains_regular_point(bounds.center())
    };

    let mut models: Vec<(ComponentModelRef, Vec<Affine2>)> = Vec::new();
    let mut placements = Vec::new();
    for occurrence in design.component_occurrences(ArtworkScope::Board)? {
        let component = design
            .component_definition(occurrence.id.component)
            .unwrap();
        let Some(id) = component.source.ref_des else {
            continue;
        };
        if occurrence.population == Population::DoNotPopulate
            || design
                .preferred_bom_reference(component)
                .and_then(|r| design.bom_item(r))
                .is_some_and(|item| item.category == Some(ipc2581::types::BomCategory::Document))
        {
            continue;
        }
        let refs = component_model_refs(
            component
                .source
                .nonstandard_attributes
                .iter()
                .filter_map(|a| Some((design.resolve(a.name), design.resolve(a.value?)))),
        )
        .unwrap_or_else(|err| {
            log::warn!(
                "{}: skipping invalid model references: {err}",
                design.resolve(id)
            );
            Vec::new()
        });
        if refs.is_empty() {
            continue;
        }
        // Match the STEP scene: IPC mirroring sets the local X axis,
        // but the mounting face determines the model's handedness.
        let side = design
            .layer_definitions
            .iter()
            .find(|layer| layer.name == component.source.layer_ref)
            .and_then(|layer| layer.side);
        let mut at = occurrence.root_from_component;
        if (at.determinant() < 0.0) != (crate::layers::ir_side(side) == Side::Bottom) {
            at.m01 = -at.m01;
            at.m11 = -at.m11;
        }
        let indices = refs
            .into_iter()
            .map(|model| {
                let index = models
                    .iter()
                    .position(|(m, _)| m == &model)
                    .unwrap_or_else(|| {
                        models.push((model, Vec::new()));
                        models.len() - 1
                    });
                models[index].1.push(at);
                index
            })
            .collect::<Vec<_>>();
        placements.push((id, at, indices));
    }

    // Without a region assignment there is no known far face. Keep all
    // depths for the overhang check, never for generating a pocket.
    let outline = (design.stackups.len() > 1).then(|| super::placement::filled_outline(board));
    let depth = if outline.is_some() {
        f64::INFINITY
    } else {
        thickness_mm
    };
    // Project once in footprint coordinates, regardless of array size.
    let projections = models
        .par_iter()
        .map(|(model, instances)| {
            let data = payloads.get(model.sha256.as_str())?;
            project(model, data, board.resolution, depth, |bounds| {
                instances.iter().all(|&at| inside(bounds.transformed(at)))
            })
            .inspect_err(|err| {
                log::warn!("{}: skipping model: {err}", model.sha256);
            })
            .ok()
        })
        .collect::<Vec<_>>();
    let mut evidence = Vec::new();
    for (id, at, indices) in placements {
        let parts = indices
            .into_iter()
            .filter_map(|i| projections[i].as_ref())
            .filter(|part| !part.is_empty() && !inside(part.bbox().transformed(at)))
            .map(|part| transform_region(part, at))
            .collect::<Result<Vec<_>, _>>()?;
        if parts.is_empty() {
            continue;
        }
        let region = ContourSet::union_all(board.resolution, parts)?;
        let name = design.resolve(id);
        if let Some(outline) = &outline {
            ensure!(
                region.difference(outline)?.is_empty(),
                "unsupported input: cannot determine {name}'s overhang clearance with multiple stackups; export a single-stackup board"
            );
        }
        evidence.push(Evidence {
            id: format!("model:{name}"),
            label: format!("{name}'s body"),
            side: Side::None,
            region,
        });
    }
    Ok(evidence)
}

/// Model-local Z points out of the mounting face on either board side.
/// Clip before projecting so tall housings and mated parts clear the frame.
fn project(
    model: &ComponentModelRef,
    data: &str,
    resolution: Resolution,
    thickness_mm: f64,
    interior: impl FnOnce(BBox) -> bool,
) -> Result<ContourSet> {
    ensure!(
        model
            .offset_mm
            .into_iter()
            .chain(model.rotate_deg)
            .chain(model.scale)
            .all(f64::is_finite),
        "invalid model transform"
    );
    let bytes = decode_model(&model.sha256, data)?;
    let (mesh, stats) = tessellate_step_bytes(&bytes).map_err(anyhow::Error::msg)?;
    ensure!(stats.is_complete(), "incomplete STEP mesh");
    let transform = model_transform(
        DVec2::ZERO,
        0.0,
        false,
        model.offset_mm.into(),
        model.rotate_deg.into(),
        (0.0, 0.0),
    );
    let scale = DVec3::from_array(model.scale);
    let mut bounds = BBox::empty();
    let parts = mesh
        .submeshes
        .into_iter()
        .map(|part| {
            let points: Vec<_> = part
                .positions
                .iter()
                .map(|&v| {
                    let p = transform.transform_point3(DVec3::from_array(v.map(f64::from)) * scale);
                    bounds.include_point(Point::new(p.x, p.y));
                    p
                })
                .collect();
            (points, part.indices)
        })
        .collect::<Vec<_>>();
    ensure!(bounds.is_valid(), "invalid STEP bounds");
    if interior(bounds) {
        return Ok(ContourSet::empty(resolution));
    }
    let center = bounds.center();
    let bottom = -thickness_mm - CLEARANCE_MM;
    let mut faces = Vec::new();
    let mut cap = Vec::new();
    let mut clipped = Vec::with_capacity(5);
    let mut slab = Vec::with_capacity(5);
    for (points, indices) in parts {
        for indices in indices.as_chunks::<3>().0 {
            let triangle = indices.map(|i| points[i as usize]);
            if triangle.iter().all(|p| p.z > CLEARANCE_MM) || triangle.iter().all(|p| p.z < bottom)
            {
                continue;
            }
            clip_z(&triangle, bottom, true, &mut clipped);
            // A solid spanning both planes can have only vertical walls in
            // the slab. Close its lower section with oriented edge fans:
            // radial edges cancel under nonzero fill, preserving holes.
            if triangle.iter().any(|p| p.z <= bottom) {
                for (&a, &b) in clipped.iter().zip(clipped.iter().cycle().skip(1)) {
                    if a.z == bottom && b.z == bottom && a != b {
                        cap.push(vec![
                            [center.x, center.y],
                            a.truncate().to_array(),
                            b.truncate().to_array(),
                        ]);
                    }
                }
            }
            clip_z(&clipped, CLEARANCE_MM, false, &mut slab);
            let mut ring: Vec<_> = slab.iter().map(|p| p.truncate().to_array()).collect();
            let area = ring_signed_area(&ring);
            if area < 0.0 {
                ring.reverse();
            }
            if area != 0.0 {
                faces.push(ring);
            }
        }
    }
    // Collapse adjacent faces in batches before overlaying complex parts.
    let mut batches = faces
        .into_par_iter()
        .chunks(2048)
        .map(|rings| ContourSet::from_rings(rings, FillRule::NonZero, resolution))
        .collect::<Result<Vec<_>, _>>()?;
    batches.push(ContourSet::from_rings(cap, FillRule::NonZero, resolution)?);
    Ok(ContourSet::union_all(resolution, batches)?)
}

fn clip_z(input: &[DVec3], z: f64, above: bool, output: &mut Vec<DVec3>) {
    output.clear();
    let inside = |p: DVec3| if above { p.z >= z } else { p.z <= z };
    for (&a, &b) in input.iter().zip(input.iter().cycle().skip(1)) {
        if inside(a) {
            output.push(a);
        }
        if inside(a) != inside(b) {
            let (lo, hi) = if a.z < b.z { (a, b) } else { (b, a) };
            let mut crossing = lo.lerp(hi, (z - lo.z) / (hi.z - lo.z));
            crossing.z = z;
            output.push(crossing);
        }
    }
}
