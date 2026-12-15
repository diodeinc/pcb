//! Places for parts added to an interposer's Zener project by hand.
//!
//! A layout sync puts a part that is new to the source beside the board,
//! not on it. [`place`] moves every such part onto the top face: to the
//! free spot nearest the pads it connects to, turned whichever quarter
//! turn leaves it the least to route. It works through the parts largest
//! first, so a connector takes its place before the resistors that hang
//! off it, and each part placed is something the next can sit beside.
//!
//! A part keeps clear of every footprint and track already there, of the
//! board's edge, and, when it has through holes, of the bottom face's
//! lands too. Under the DUT there is only the spring pins' working height,
//! so only small surface-mount parts go there; anything over
//! [`UNDER_DUT_MM`] in either direction, or with a through hole, stays
//! outside the DUT's shadow, and fails with advice when the board has no
//! room there. On a board with a strip beside the DUT every part goes to
//! the strip.
//!
//! A fixture's upper shroud lies on the top face and is solid but for the
//! spring pins' holes, so no part goes under its footprint either. Where
//! that covers the whole interposer (a panel that fits the bed's zone, a
//! single board) there is no place to find: the part is somebody's to
//! place, and the shroud theirs to cut to clear it.
//!
//! This is a first guess. Parts other than the spring pins are somebody's
//! own, and so is where they go: a part with any pad on the board is one
//! somebody placed, and stays, a connector hung over the edge included.
//! Routing moves no footprint either; [`poses`] and [`moved`] hold it to
//! that.
//!
//! A project keeps the outline its board was written with, or one somebody
//! has drawn since. [`outline`] reads it, so that a run whose arguments
//! describe another board (a wider front strip) places nothing where that
//! board would be.
//!
//! [`unroute`] takes the routing off a board that is to be routed again:
//! every track and via that is not locked, which leaves the generator's
//! own straps and loops.

use std::path::Path;

use anyhow::{Context, Result};

use crate::Regions;

/// The largest footprint, along either axis, that may sit under the DUT:
/// about a 1210 chip, well under 2 mm tall.
pub const UNDER_DUT_MM: f64 = 4.0;

/// What a placed part keeps to its neighbours and to the board's edge.
const GAP_MM: f64 = 0.5;
const EDGE_MM: f64 = 1.0;

const PLACE_SCRIPT: &str = include_str!("../scripts/place.py");

const UNROUTE_SCRIPT: &str = include_str!("../scripts/unroute.py");

/// What [`place`] did and found.
#[derive(Debug, Default)]
pub struct Placed {
    /// The parts it moved onto the board, one line each.
    pub placed: Vec<String>,
    /// Parts on the top face under the fixture's upper shroud, or under
    /// the DUT of a board with a strip beside it, each with its outline in
    /// the board's frame: somebody's to move, or to cut the shroud for.
    pub under: Vec<String>,
}

/// What the tracks on the board are to a part looking for a place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tracks {
    /// In its way, every one.
    Kept,
    /// About to be routed again ([`unroute`]): only the locked ones are.
    Rerouted,
}

/// Move the parts that sit wholly off the board at `board_path` onto it,
/// as a first guess; a part with a pad on the board is one somebody
/// placed, and stays.
pub fn place(board_path: &Path, regions: Regions, tracks: Tracks) -> Result<Placed> {
    let text = std::fs::read_to_string(board_path)
        .with_context(|| format!("read {}", board_path.display()))?;
    if !any_off_board(&text, regions.board) {
        return Ok(Placed::default());
    }
    let mode = match tracks {
        Tracks::Kept => "place",
        Tracks::Rerouted => "reroute",
    };
    run(board_path, regions, mode)
}

/// The parts on the top face under the shroud or the DUT of the board at
/// `board_path` ([`Placed::under`]). Places nothing and leaves the board
/// as it is: what to look at before taking its routing off.
pub fn under(board_path: &Path, regions: Regions) -> Result<Vec<String>> {
    Ok(run(board_path, regions, "check")?.under)
}

fn run(board_path: &Path, regions: Regions, mode: &str) -> Result<Placed> {
    let report = tempfile::NamedTempFile::new().context("create placement report file")?;
    let under = regions.under_dut;
    let numbers = regions
        .board
        .into_iter()
        .chain(regions.dut)
        .chain([under, GAP_MM, EDGE_MM])
        .chain(regions.shroud.into_iter().flatten());
    pcb_kicad::PythonScriptBuilder::new(PLACE_SCRIPT)
        .arg(board_path.to_string_lossy())
        .arg(report.path().to_string_lossy())
        .arg(mode)
        .args(numbers.map(|v| v.to_string()))
        .run()
        .context("place new parts")?;
    let report = std::fs::read_to_string(report.path()).context("read placement report")?;
    let failed: Vec<&str> = report
        .lines()
        .filter_map(|line| line.strip_prefix("failed "))
        .collect();
    if let (false, Some([x0, y0, x1, y1])) = (failed.is_empty(), regions.shroud) {
        anyhow::bail!(
            "no room on the interposer for {}: the fixture's upper shroud covers x {x0:.1} to \
             {x1:.1}, y {y0:.1} to {y1:.1} mm and has holes for the spring pins only, so a new \
             part goes outside it. A panel larger than the bed's zone takes a --front-strip for \
             such parts, set when its project is first written: write a new project for one. \
             Otherwise place the part by hand, cut the shroud to clear it, and route with \
             --allow-under-shroud",
            failed.join(", ")
        );
    }
    if !failed.is_empty() {
        anyhow::bail!(
            "no room on the interposer for {}: a part over {under} mm or with through holes has \
             to sit outside the DUT's shadow; place it by hand, or on a panel larger than the \
             bed's zone make room with a wider --front-strip",
            failed.join(", ")
        );
    }
    let lines = |prefix: &str| -> Vec<String> {
        report
            .lines()
            .filter_map(|line| line.strip_prefix(prefix))
            .map(str::to_string)
            .collect()
    };
    Ok(Placed {
        placed: lines("placed "),
        under: lines("under "),
    })
}

/// The bounds `[x0, y0, x1, y1]` of what is drawn on the board `text`'s
/// Edge.Cuts: where the board is, whatever outline this run's arguments
/// would give it.
pub fn outline(text: &str) -> Option<[f64; 4]> {
    let mut bounds: Option<[f64; 4]> = None;
    for graphic in text.split("\n\t(gr_").skip(1) {
        let graphic = graphic.split("\n\t)").next().unwrap_or(graphic);
        if !graphic.contains("(layer \"Edge.Cuts\")") {
            continue;
        }
        for open in ["(start ", "(mid ", "(end ", "(xy "] {
            for point in graphic.split(open).skip(1) {
                let mut xy = point
                    .split(')')
                    .next()
                    .unwrap_or_default()
                    .split(' ')
                    .filter_map(|v| v.parse::<f64>().ok());
                let (Some(x), Some(y)) = (xy.next(), xy.next()) else {
                    continue;
                };
                let [x0, y0, x1, y1] = bounds.unwrap_or([x, y, x, y]);
                bounds = Some([x0.min(x), y0.min(y), x1.max(x), y1.max(y)]);
            }
        }
    }
    bounds
}

/// Where every footprint of the board `text` is: its `(at …)`, by its
/// path in the project, or its uuid without one. Routing must leave
/// these as they were ([`moved`]).
pub fn poses(text: &str) -> std::collections::BTreeMap<String, String> {
    text.split("\n\t(footprint ")
        .skip(1)
        .filter_map(|footprint| {
            let field = |open: &str| {
                let (_, rest) = footprint.split_once(open)?;
                Some(rest[..rest.find(['"', ')'])?].to_string())
            };
            let layer = field("\n\t\t(layer \"")?;
            let at = field("\n\t\t(at ")?;
            let name = field("(property \"Path\" \"")
                .filter(|path| !path.is_empty())
                .or_else(|| field("\n\t\t(uuid \""))?;
            Some((name, format!("{at} on {layer}")))
        })
        .collect()
}

/// The footprints that are not where `before` has them, or are gone.
pub fn moved(before: &std::collections::BTreeMap<String, String>, text: &str) -> Vec<String> {
    let after = poses(text);
    before
        .iter()
        .filter(|(name, pose)| after.get(*name) != Some(pose))
        .map(|(name, _)| name.clone())
        .collect()
}

/// Whether a footprint of the board `text` sits outside `board`: the
/// only case that needs KiCad to place it.
fn any_off_board(text: &str, [x0, y0, x1, y1]: [f64; 4]) -> bool {
    text.split("\n\t(footprint ").skip(1).any(|footprint| {
        let at = footprint
            .split_once("\n\t\t(at ")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(at, _)| at.split(' ').filter_map(|v| v.parse::<f64>().ok()));
        let Some(mut at) = at else {
            return false;
        };
        match (at.next(), at.next()) {
            (Some(x), Some(y)) => !(x0..=x1).contains(&x) || !(y0..=y1).contains(&y),
            _ => false,
        }
    })
}

/// Remove every track and via of the board at `board_path` that is not
/// locked. Returns how many went.
pub fn unroute(board_path: &Path) -> Result<usize> {
    let report = tempfile::NamedTempFile::new().context("create unroute report file")?;
    pcb_kicad::PythonScriptBuilder::new(UNROUTE_SCRIPT)
        .arg(board_path.to_string_lossy())
        .arg(report.path().to_string_lossy())
        .run()
        .context("remove the board's routing")?;
    let count = std::fs::read_to_string(report.path()).context("read unroute report")?;
    count.trim().parse().context("parse unroute report")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_footprint_beside_the_board() {
        let board = |x: f64| {
            format!(
                "(kicad_pcb\n\t(footprint \"a:b\"\n\t\t(layer \"F.Cu\")\n\t\t(uuid \"u\")\n\t\t(at {x} 3 90)\n\t)\n)"
            )
        };
        let rect = [-5.0, 0.0, 105.0, 74.0];
        assert!(!any_off_board(&board(-4.5), rect));
        assert!(any_off_board(&board(120.0), rect));
    }

    #[test]
    fn reads_the_outline_the_board_has() {
        let line = |layer: &str, start: &str, end: &str| {
            format!(
                "\n\t(gr_line\n\t\t(start {start})\n\t\t(end {end})\n\t\t(stroke\n\t\t\t(width 0.1)\n\t\t)\n\t\t(layer \"{layer}\")\n\t)"
            )
        };
        let board = format!(
            "(kicad_pcb{}{}{}\n\t(gr_arc\n\t\t(start 140 74)\n\t\t(mid 141.4 73.4)\n\t\t(end 142 72)\n\t\t(layer \"Edge.Cuts\")\n\t)\n)",
            line("Edge.Cuts", "-68 -91.5", "142 -91.5"),
            // The shroud's area, drawn for whoever places parts: not the board's edge.
            line("Dwgs.User", "-200 -300", "500 600"),
            line("Edge.Cuts", "-68 -91.5", "-68 74"),
        );
        assert_eq!(outline(&board), Some([-68.0, -91.5, 142.0, 74.0]));
        assert_eq!(outline("(kicad_pcb)"), None);
    }

    #[test]
    fn a_moved_footprint_is_found() {
        let board = |x: f64, layer: &str| {
            format!(
                "(kicad_pcb\n\t(footprint \"a:b\"\n\t\t(layer \"{layer}\")\n\t\t(uuid \"u\")\n\t\t(at {x} 3 90)\n\t\t(property \"Path\" \"J1.J\"\n\t\t\t(at 0 0 0)\n\t\t)\n\t)\n)"
            )
        };
        let before = poses(&board(4.0, "F.Cu"));
        assert_eq!(before["J1.J"], "4 3 90 on F.Cu");
        assert!(moved(&before, &board(4.0, "F.Cu")).is_empty());
        assert_eq!(moved(&before, &board(4.5, "F.Cu")), ["J1.J"]);
        assert_eq!(moved(&before, &board(4.0, "B.Cu")), ["J1.J"]);
        assert_eq!(moved(&before, "(kicad_pcb)"), ["J1.J"]);
    }
}
