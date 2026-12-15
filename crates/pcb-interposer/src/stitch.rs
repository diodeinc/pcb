//! Post-route GND stitching, run on the routed board via KiCad's python.
//!
//! One placement rule, borrowed from KiCad master's via-stitch generator:
//! inflate every copper item — routed tracks, pads, signal and GND alike —
//! by (via radius + clearance) and walk the merged envelope's contours,
//! dropping a via every pitch of arc length. That single rule yields a
//! guard fence along every trace, a ring around every pogo and land (so
//! every GND pad gets its nearby via), and it is what keeps GND whole:
//! any pour fragment a routed trace slices off carries fence vias that
//! bridge it through the opposite face. A second contour — the board
//! outline deflated — adds the perimeter ring. Candidates are accepted
//! against one validity mask (board interior minus inflated foreign
//! copper and holes) with a minimum via-to-via spacing.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;

use crate::script::{self, Rules};

/// Stitch the routed board's GND with vias and refill its zones, drilling
/// the escape `sites` (mm) reserved before routing first. Returns the
/// number of vias placed; GND pads no via could reach are reported as
/// warnings.
pub fn stitch(board_path: &Path, sites: &[[f64; 2]], rules: &Rules) -> Result<usize> {
    #[derive(Deserialize)]
    struct Reply {
        stitched: usize,
        orphans: Vec<[f64; 2]>,
    }
    let reply: Reply = script::run(
        &script::STITCH,
        &json!({ "board": board_path, "rules": rules, "sites": sites }),
    )
    .context("stitch GND vias")?;
    for [x, y] in reply.orphans {
        eprintln!(
            "warning: GND pad at ({x:.2}, {y:.2}) is cut off from the main GND pour: routed \
             traces surround it and no legal via can bridge it"
        );
    }
    Ok(reply.stitched)
}

/// Connections the finished board still lacks, by KiCad's connectivity:
/// unrouted signal legs and GND copper the stitching could not join.
pub fn unconnected(board_path: &Path) -> Result<usize> {
    #[derive(Deserialize)]
    struct Reply {
        unconnected: usize,
    }
    let reply: Reply = script::run(&script::UNCONNECTED, &script::board(board_path))
        .context("count unconnected items")?;
    Ok(reply.unconnected)
}
