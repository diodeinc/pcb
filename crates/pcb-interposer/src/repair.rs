//! Rip-up of routed vias that break the board's clearance rules, run on
//! the board via KiCad's python.
//!
//! FreeRouting is handed the high-voltage clearance matrix (see
//! [`crate::dsn`]) but does not always hold it for vias, and reports the
//! board clean regardless; it also keeps only its default clearance to
//! the board edge. [`violations`] checks every via the way the board's
//! rules do: the exposed high-voltage clearance between a via and any
//! pad of another net when either carries high voltage, and the copper-
//! to-edge clearance. [`rip_up`] removes each offending via's net (a GND
//! via alone: stitching replaces it) and rings each pad it came too close
//! to with a no-via guard, so the next routing pass has to route around
//! it; [`crate::guard::remove`] takes those guards out with the rest.
//!
//! What is locked is not the router's: a locked track of a ripped-up net
//! stays, for the next pass to route to, and a locked via that breaks a
//! clearance is counted but left where somebody put it.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;

use crate::script::{self, Rules};

/// How many vias of the board break the bed's high-voltage clearance at
/// a pad or the copper-to-edge clearance.
pub fn violations(board_path: &Path, rules: &Rules) -> Result<usize> {
    run(board_path, rules, false).context("check via clearances")
}

/// Rip up the nets of every via [`violations`] counts that is not locked,
/// but for their locked tracks, and guard the pads the vias came too
/// close to; returns how many vias it took up.
pub fn rip_up(board_path: &Path, rules: &Rules) -> Result<usize> {
    run(board_path, rules, true).context("rip up vias breaking clearance")
}

fn run(board_path: &Path, rules: &Rules, rip: bool) -> Result<usize> {
    #[derive(Deserialize)]
    struct Reply {
        violations: usize,
    }
    let reply: Reply = script::run(
        &script::REPAIR,
        &json!({ "board": board_path, "rules": rules, "rip": rip }),
    )?;
    Ok(reply.violations)
}
