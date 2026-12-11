//! The DUT's parts on its probed face, as outlines in the sheet frame.
//!
//! The probed face lies on the upper shroud, so every part on it hangs
//! into the shroud's top face and needs a pocket there ([`crate::shroud`]).
//! The outline is the part's IPC-2581 package outline, placed the way
//! IPC-2581C places a component: rotate counterclockwise, then mirror X
//! for a flipped part, then move to its location, as the imported design
//! places it (correcting KiCad releases that wrote flipped rotations in a
//! non-standard form).
//! Test pads and fiducials stand no taller than their copper, so they get
//! no pocket.

use anyhow::{Context, Result};
use ipc2581::Symbol;
use ipc2581::types::{LayerFunction, Side};
use pcb_ir::dialects::ipc::Design;
use pcb_ir::geom::{Affine2, Mirror, Point};
use pcb_ir::import::ipc2581::polygon_contour;

use crate::geom::segment_distance;

/// One part on the probed face of one board instance.
#[derive(Debug, Clone)]
pub struct Part {
    pub board: u32,
    pub refdes: String,
    /// Closed outline in the Y-down sheet frame, without the repeated
    /// first point.
    pub outline: Vec<[f64; 2]>,
}

/// Packages that are flat copper on the board: no pocket.
fn flat(package: &str) -> bool {
    ["TestPoint", "Fiducial", "MountingHole"]
        .iter()
        .any(|prefix| package.starts_with(prefix))
}

/// Maps a board-frame (Y-up) point to the sheet frame.
pub type ToSheet<'a> = &'a dyn Fn([f64; 2]) -> [f64; 2];

/// The parts on `side` of the design's Step named `step`, placed on each
/// board instance by `instances`: (board index, its placement in the sheet
/// frame).
pub fn probed_parts(
    design: &Design,
    step: &str,
    side: Side,
    instances: &[(u32, ToSheet)],
) -> Result<Vec<Part>> {
    let layout = &design.geometry.layout.steps;
    let mut parts = Vec::new();
    for component in &design.components {
        if design.resolve(layout[component.step as usize].source_step_ref) != step
            || component_side(design, component.source.layer_ref) != Some(side)
        {
            continue;
        }
        let Some(package) = component
            .package
            .map(|id| &design.packages[id.0 as usize].source)
        else {
            continue;
        };
        let Some(outline) = package
            .outline
            .as_ref()
            .filter(|_| !flat(design.resolve(package.name)))
        else {
            continue;
        };
        // The outline's own Xform turns, then mirrors X, then moves it.
        let outline_xform = outline.polygon_xform.unwrap_or_default();
        let mut local_from_outline = Affine2::placement(
            Point::new(outline_xform.x_offset, outline_xform.y_offset),
            outline_xform.rotation,
            Mirror::NONE,
            1.0,
        );
        if outline_xform.mirror {
            local_from_outline.m00 = -local_from_outline.m00;
            local_from_outline.m01 = -local_from_outline.m01;
        }
        let contour = polygon_contour(&outline.polygon)
            .transformed(component.local_from_component.concat(local_from_outline));
        let mut board_frame = Vec::new();
        for segment in contour.segments() {
            let (points, _) = segment
                .chords(CHORD_ERROR_MM)
                .context("flatten a package outline")?;
            board_frame.extend(points.into_iter().map(|p| [p.x, p.y]));
        }
        let refdes = component
            .source
            .ref_des
            .map(|r| design.resolve(r).to_string())
            .unwrap_or_default();
        for (board, to_sheet) in instances {
            parts.push(Part {
                board: *board,
                refdes: refdes.clone(),
                outline: board_frame.iter().map(|&p| to_sheet(p)).collect(),
            });
        }
    }
    Ok(parts)
}

/// How far a flattened outline strays from its arcs.
const CHORD_ERROR_MM: f64 = 0.01;

/// The copper face a component's layer names, if any.
fn component_side(design: &Design, layer_ref: Symbol) -> Option<Side> {
    design
        .layer_definitions
        .iter()
        .find(|layer| layer.name == layer_ref && layer.layer_function == LayerFunction::Conductor)
        .and_then(|layer| layer.side)
}

/// Distance from `p` to the closed outline's boundary, negative inside.
pub fn signed_distance(outline: &[[f64; 2]], p: [f64; 2]) -> f64 {
    let n = outline.len();
    let mut nearest = f64::MAX;
    let mut inside = false;
    for i in 0..n {
        let a = outline[i];
        let b = outline[(i + 1) % n];
        nearest = nearest.min(segment_distance(p, a, b));
        if (a[1] > p[1]) != (b[1] > p[1])
            && p[0] < a[0] + (p[1] - a[1]) / (b[1] - a[1]) * (b[0] - a[0])
        {
            inside = !inside;
        }
    }
    if inside { -nearest } else { nearest }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_distance_is_negative_inside() {
        let square = [[0.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0]];
        assert!((signed_distance(&square, [1.0, 1.0]) + 1.0).abs() < 1e-9);
        assert!((signed_distance(&square, [3.0, 1.0]) - 1.0).abs() < 1e-9);
    }
}
