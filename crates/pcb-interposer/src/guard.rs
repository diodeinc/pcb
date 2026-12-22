//! Routing guards around GND pads and alignment keep-outs, run on the
//! board via KiCad's python.
//!
//! The router sees GND as a pour and assumes every GND pad is connected,
//! so it is free to hug a GND land with signal traces until the fill
//! around the land is a sealed sliver; with a foreign pogo pad over the
//! land on the opposite face, no stitch via can reach it either. Before
//! routing, [`add`] rings every GND pad with a keep-out (no tracks, no
//! vias) on the pad's own layer, wide enough for the thermal gap, spokes,
//! and a minimum-width ring of fill, notched wherever it would close off
//! a neighboring foreign pad. A ring is not enough where foreign pads
//! leave the pad no via site of its own (a land under a signal pogo):
//! routed traces around the ring can still seal it. So every GND pad also
//! gets an escape, reserved before any track exists: on a land, a site on
//! its rim, where the via's copper laps the land's and the bed's pogo
//! still lands on unbroken gold, or its center when foreign pads block
//! the rim (never in a soldered pogo's pad — a via would wick it); else
//! the nearest legal via site within 4 mm with a
//! no-tracks corridor to it on the pad's face. The site is guarded on
//! both faces and handed to the stitch pass, which drills it first. The
//! bed's alignment features carry
//! their copper keep-out as pad clearance, which the router does not
//! see, so they get a guard on both faces too; fiducials, netless, get
//! one on their face, and a no-via band runs along the board edge.
//! [`remove`] takes the guards out again after
//! routing, before stitching.
//!
//! Over inner GND planes a GND pad reaches GND through a via, not the
//! pour around it, so it gets no ring or corridor (see [`Rings`]):
//! reserved at the board's uniform 0.6 mm, those would wall off most of
//! the routing room. It gets no guard at all ([`Rings::None`]), or, where
//! routing sealed a pad that way, only a via site overlapping it
//! ([`Rings::Sites`]); each costs some boards the other routes cleanly.
//!
//! High-voltage tracks and vias are under solder mask, so the pour keeps
//! its own clearance to them; a high-voltage pad's exposed clearance
//! comes from the board's custom rules, which pcbnew reports as the pad's
//! own.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;

use crate::script::{self, Rules};

/// Whether GND pads get guarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rings {
    /// The pour is the pads' only path to GND: ring each and reserve its
    /// escape via.
    Pour,
    /// Inner GND planes: reserve only a via site overlapping each pad.
    Sites,
    /// Inner GND planes: no GND guard; the stitch pass finds each pad a
    /// via after routing.
    None,
}

/// Guard the alignment keep-outs, fiducials and board edge, and with
/// [`Rings::Pour`] ring every GND pad of the board with a routing
/// keep-out reaching past the pad edge by the thermal gap, a ring of fill
/// and the fill's clearance to foreign tracks; reserve each pad's escape
/// via site. Returns the sites (mm), for [`crate::stitch::stitch`].
pub fn add(board_path: &Path, rings: Rings, rules: &Rules) -> Result<Vec<[f64; 2]>> {
    #[derive(Deserialize)]
    struct Reply {
        sites: Vec<[f64; 2]>,
    }
    let rings = match rings {
        Rings::Pour => "rings",
        Rings::Sites => "sites",
        Rings::None => "none",
    };
    let reply: Reply = script::run(
        &script::GUARD_ADD,
        &json!({ "board": board_path, "rules": rules, "rings": rings }),
    )
    .context("add GND pad routing guards")?;
    Ok(reply.sites)
}

/// Remove the keep-outs [`add`] and [`crate::repair::rip_up`] placed.
pub fn remove(board_path: &Path, rules: &Rules) -> Result<()> {
    script::run(
        &script::GUARD_REMOVE,
        &json!({ "board": board_path, "rules": rules }),
    )
    .context("remove GND pad routing guards")
}
