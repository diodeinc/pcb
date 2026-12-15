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

const STITCH_SCRIPT: &str = include_str!("../scripts/stitch.py");

/// Stitch the routed board's GND with vias and refill its zones, drilling
/// the escape `sites` (mm) reserved before routing first. Returns the
/// number of vias placed; GND pads no via could reach are reported as
/// warnings.
pub fn stitch(board_path: &Path, sites: &[[f64; 2]]) -> Result<usize> {
    let sites = sites
        .iter()
        .map(|[x, y]| format!("{x},{y}"))
        .collect::<Vec<_>>()
        .join(";");
    let report = tempfile::NamedTempFile::new().context("create stitch report file")?;
    pcb_kicad::PythonScriptBuilder::new(STITCH_SCRIPT)
        .arg(board_path.to_string_lossy())
        .arg(report.path().to_string_lossy())
        .arg(sites)
        .run()
        .context("stitch GND vias")?;
    let report = std::fs::read_to_string(report.path()).context("read stitch report")?;
    let mut lines = report.lines();
    let count = lines
        .next()
        .unwrap_or_default()
        .parse()
        .context("parse stitch report")?;
    for orphan in lines {
        let (x, y) = orphan.split_once(' ').unwrap_or((orphan, ""));
        eprintln!(
            "warning: GND pad at ({x}, {y}) is cut off from the main GND pour: routed traces \
             surround it and no legal via can bridge it"
        );
    }
    Ok(count)
}

const UNCONNECTED_SCRIPT: &str = include_str!("../scripts/unconnected.py");

/// Connections the finished board still lacks, by KiCad's connectivity:
/// unrouted signal legs and GND copper the stitching could not join.
pub fn unconnected(board_path: &Path) -> Result<usize> {
    let report = tempfile::NamedTempFile::new().context("create connectivity report file")?;
    pcb_kicad::PythonScriptBuilder::new(UNCONNECTED_SCRIPT)
        .arg(board_path.to_string_lossy())
        .arg(report.path().to_string_lossy())
        .run()
        .context("count unconnected items")?;
    let count = std::fs::read_to_string(report.path()).context("read connectivity report")?;
    count.trim().parse().context("parse connectivity report")
}
