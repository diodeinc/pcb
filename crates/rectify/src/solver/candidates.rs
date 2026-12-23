//! Proposes placements of a model on its footprint: a rotation, the height at
//! which the board plane cuts the model, and an XY translation.

use crate::mesh::MeshData;
use crate::pose::{EulerPose, apply_mat};
use crate::raster::{self, MaskGrid, PoseRaster, RESOLUTION_MM};

use super::CandidateResult;
use super::evidence::{Board, Bounds, CONTACT_MM, Evidence, LEAD_MM, Seat};

/// The best placement of the model in one rotation.
pub(super) fn best_for_pose(
    board: &Board,
    mesh: &MeshData,
    pose: EulerPose,
) -> Option<CandidateResult> {
    placements(board, mesh, pose)
        .into_iter()
        .map(|(candidate, _)| candidate)
        .max_by(|a, b| a.score.total_cmp(&b.score))
}

/// Every placement of the model in one rotation that is worth scoring.
pub(super) fn placements(
    board: &Board,
    mesh: &MeshData,
    pose: EulerPose,
) -> Vec<(CandidateResult, Evidence)> {
    let Some(raster) = raster::rasterize_mesh_bottom(mesh, pose, RESOLUTION_MM) else {
        return Vec::new();
    };
    let to_board = raster::board_frame_matrix(pose);
    let vertices: Vec<[f64; 3]> = (0..mesh.num_vertices())
        .map(|i| apply_mat(&to_board, mesh.vertex(i)))
        .collect();
    let top = vertices.iter().map(|v| v[2]).fold(f64::MIN, f64::max);
    let points_up = |axis| apply_mat(&to_board, axis)[2] > 0.5;
    let surface = raster.surface_by_height();

    let mut out = Vec::new();
    for z in seat_heights(&surface, top) {
        let seat = Seat {
            z,
            surface: &surface,
            lead_patches: raster
                .label_patches(|h, material| ((h - z).abs() <= LEAD_MM).then_some(material)),
            below_patches: raster.label_patches(|h, _| (h < z - CONTACT_MM).then_some(0)),
            full: bounds_above(&vertices, z - 1e-3),
            upper: bounds_above(&vertices, 0.5 * (z + top)),
            z_up: points_up([0.0, 0.0, 1.0]),
            y_up: points_up([0.0, 1.0, 0.0]),
        };
        for (translation, source) in translations(board, &raster, &seat) {
            let evidence = Evidence::gather(board, &seat, translation);
            let candidate = CandidateResult {
                pose,
                translation,
                z_offset: 0.0 - z,
                score: evidence.score(),
                translation_source: source.into(),
            };
            out.push((candidate, evidence));
        }
    }
    out
}

fn bounds_above(vertices: &[[f64; 3]], z: f64) -> Bounds {
    vertices
        .iter()
        .filter(|v| v[2] >= z)
        .fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |b, v| {
            [
                b[0].min(v[0]),
                b[1].min(v[1]),
                b[2].max(v[0]),
                b[3].max(v[1]),
            ]
        })
}

/// Heights where the board plane could cut the model: its lowest point, the
/// STEP file's Z = 0, and the flat undersides that could rest on the board.
fn seat_heights(surface: &[[f64; 3]], top: f64) -> Vec<f64> {
    const FLAT_MM: f64 = 0.05;
    const MIN_FLAT_MM2: f64 = 0.3;
    /// A datum just under the part is a seating gap, not a different height.
    const MAX_DATUM_GAP_MM: f64 = 0.6;
    const LOWEST: usize = 5;
    const LARGEST: usize = 3;

    let Some(lowest) = surface.first().map(|p| p[2]) else {
        return Vec::new();
    };
    let count_below = |z: f64| surface.partition_point(|p| p[2] <= z);
    let min_pixels = ((MIN_FLAT_MM2 / RESOLUTION_MM.powi(2)) as usize).max(surface.len() / 100);
    let mut flats: Vec<(usize, f64)> = Vec::new();
    let mut i = 0;
    while i < surface.len() {
        let z = surface[i][2];
        let pixels = count_below(z + FLAT_MM) - i;
        if pixels >= min_pixels {
            flats.push((pixels, z));
            i = count_below(z + 2.0 * FLAT_MM);
        } else {
            i += (pixels / 8).max(1);
        }
    }

    let mut heights = Vec::new();
    if lowest <= MAX_DATUM_GAP_MM && top > 0.0 {
        heights.push(0.0);
    }
    heights.push(lowest);
    heights.extend(flats.iter().take(LOWEST).map(|flat| flat.1));
    flats.sort_by_key(|flat| std::cmp::Reverse(flat.0));
    heights.extend(flats.iter().take(LARGEST).map(|flat| flat.1));

    let mut distinct: Vec<f64> = Vec::new();
    for z in heights {
        if distinct.iter().all(|kept| (kept - z).abs() > 0.03) {
            distinct.push(z);
        }
    }
    distinct
}

/// Translations that line the part up with its outline, drills, or lands.
fn translations(board: &Board, raster: &PoseRaster, seat: &Seat) -> Vec<([f64; 2], &'static str)> {
    let mut found = Vec::new();
    if let Some(body) = board.body {
        found.push((raster::centroid_translation(body, seat.full), "outline"));
        found.push((
            raster::centroid_translation(body, seat.upper),
            "outline_body",
        ));
    }
    if let Some(yard) = board.courtyard {
        found.push((raster::centroid_translation(yard, seat.full), "courtyard"));
    }
    let correlate = |target: &Option<MaskGrid>, feature: &Option<MaskGrid>| match (target, feature)
    {
        (Some(target), Some(feature)) => raster::fft_translation_candidates(target, feature),
        _ => Vec::new(),
    };

    let pins = raster.mask_where(|z| z < seat.z - CONTACT_MM);
    for target in [&board.connected_drill_mask, &board.drill_mask] {
        for t in correlate(target, &pins) {
            found.push((board.drills.center(seat.below_board(), t), "drills"));
        }
    }
    let contact = raster.mask_where(|z| (z - seat.z).abs() <= CONTACT_MM);
    if let (Some(lands), Some(contact)) = (&board.land_mask, &contact) {
        let t = raster::centroid_translation(lands.bounds, contact.bounds);
        found.push((t, "land_bounds"));
    }
    for t in correlate(&board.land_mask, &contact) {
        found.push((t, "land_overlap"));
        found.push((board.lands.center(seat.touching_board(), t), "lands"));
    }

    let mut distinct: Vec<([f64; 2], &'static str)> = Vec::new();
    for (t, source) in found {
        let is_new =
            |kept: &([f64; 2], &str)| (kept.0[0] - t[0]).abs().max((kept.0[1] - t[1]).abs()) > 0.02;
        if distinct.iter().all(is_new) {
            distinct.push((t, source));
        }
    }
    distinct
}
