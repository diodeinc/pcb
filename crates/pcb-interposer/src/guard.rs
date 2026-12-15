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

pub(crate) const GUARD_NAME: &str = "routing-guard";

/// The GND pour's clearance to foreign copper.
const ZONE_CLEARANCE_MM: f64 = 0.25;

const ADD_SCRIPT: &str = include_str!("../scripts/guard_add.py");

const REMOVE_SCRIPT: &str = include_str!("../scripts/guard_remove.py");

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
/// keep-out reaching past the pad edge by the thermal gap (0.3), a ring
/// of fill above its 0.25 minimum thickness (0.35), and the fill's
/// clearance to foreign tracks; reserve each pad's escape via site.
/// `clearance` is the board's uniform clearance, when it has one; the
/// pour's own (0.25) otherwise. Returns the sites (mm), for
/// [`crate::stitch::stitch`].
pub fn add(board_path: &Path, rings: Rings, clearance: Option<f64>) -> Result<Vec<[f64; 2]>> {
    let clearance = clearance.unwrap_or(ZONE_CLEARANCE_MM);
    let margin = 0.3 + 0.35 + clearance;
    let sites = tempfile::NamedTempFile::new().context("create escape site file")?;
    run(
        ADD_SCRIPT,
        board_path,
        &[
            margin.to_string(),
            clearance.to_string(),
            sites.path().to_string_lossy().into_owned(),
            match rings {
                Rings::Pour => "rings",
                Rings::Sites => "sites",
                Rings::None => "none",
            }
            .into(),
        ],
    )
    .context("add GND pad routing guards")?;
    std::fs::read_to_string(sites.path())
        .context("read escape sites")?
        .lines()
        .map(|line| {
            let (x, y) = line.split_once(' ').context("malformed escape site")?;
            Ok([x.parse()?, y.parse()?])
        })
        .collect()
}

/// Remove the keep-outs [`add`] placed.
pub fn remove(board_path: &Path) -> Result<()> {
    run(REMOVE_SCRIPT, board_path, &[]).context("remove GND pad routing guards")
}

fn run(script: &str, board_path: &Path, args: &[String]) -> Result<()> {
    pcb_kicad::PythonScriptBuilder::new(script)
        .arg(board_path.to_string_lossy())
        .arg(GUARD_NAME)
        .args(args.iter().cloned())
        .run()
}
