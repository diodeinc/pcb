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

const PLACE_SCRIPT: &str = r#"
import sys

import pcbnew

# MODE: "place"; "reroute", to place on a board whose unlocked tracks are
# about to be routed again, so are in nothing's way; or "check", to place
# nothing and only report what is under the shroud or the DUT.
board_path, report_path, MODE = sys.argv[1:4]
BX0, BY0, BX1, BY1, DX0, DY0, DX1, DY1, UNDER, GAP, EDGE = [float(v) for v in sys.argv[4:15]]
# The upper shroud's footprint, on a bed whose fixture has one.
SHROUD = tuple(float(v) for v in sys.argv[15:19]) or None
STEP = 0.5
# How far onto the board a pad reaches before its part counts as on it.
ON = 0.05
board = pcbnew.LoadBoard(board_path)
mm = pcbnew.ToMM


def rect_of(fp):
    """The footprint's pads and courtyards, as (x0, y0, x1, y1) in mm."""
    boxes = [pad.GetBoundingBox() for pad in fp.Pads()]
    boxes += [
        item.GetBoundingBox()
        for item in fp.GraphicalItems()
        if item.GetLayer() in (pcbnew.F_CrtYd, pcbnew.B_CrtYd)
    ]
    if not boxes:
        boxes = [fp.GetBoundingBox()]
    return (
        mm(min(b.GetLeft() for b in boxes)),
        mm(min(b.GetTop() for b in boxes)),
        mm(max(b.GetRight() for b in boxes)),
        mm(max(b.GetBottom() for b in boxes)),
    )


def through(fp):
    return any(pad.HasHole() for pad in fp.Pads())


def overlaps(a, b, gap):
    return a[0] < b[2] + gap and b[0] < a[2] + gap and a[1] < b[3] + gap and b[1] < a[3] + gap


def inside(fp):
    """Whether any of the part's pads reach onto the board: one somebody
    placed. A connector may hang over the edge, its own origin and its
    pads' centres past it. A part beside the board may touch the edge, so
    a pad is on the board from ON in."""
    pads = [pad.GetBoundingBox() for pad in fp.Pads()]
    if not pads:
        at = fp.GetPosition()
        return BX0 <= mm(at.x) <= BX1 and BY0 <= mm(at.y) <= BY1
    return any(
        overlaps((mm(b.GetLeft()), mm(b.GetTop()), mm(b.GetRight()), mm(b.GetBottom())), (BX0, BY0, BX1, BY1), -ON)
        for b in pads
    )


placed = [fp for fp in board.GetFootprints() if inside(fp)]
loose = [fp for fp in board.GetFootprints() if not inside(fp)] if MODE != "check" else []

# What a part must keep off, by the face it is on: (rect, on top, on bottom).
obstacles = []
for fp in placed:
    both = through(fp)
    top = fp.GetLayer() == pcbnew.F_Cu
    obstacles.append((rect_of(fp), top or both, (not top) or both))
for track in board.GetTracks():
    if MODE == "reroute" and not track.IsLocked():
        continue
    b = track.GetBoundingBox()
    rect = (mm(b.GetLeft()), mm(b.GetTop()), mm(b.GetRight()), mm(b.GetBottom()))
    via = track.GetClass() == "PCB_VIA"
    obstacles.append((rect, via or track.GetLayer() == pcbnew.F_Cu, via or track.GetLayer() == pcbnew.B_Cu))

# Where each net already has pads.
anchors = {}
for fp in placed:
    for pad in fp.Pads():
        net = pad.GetNetname()
        if net and net != "GND":
            at = pad.GetPosition()
            anchors.setdefault(net, []).append((mm(at.x), mm(at.y)))


def pads_of(fp):
    out = []
    for pad in fp.Pads():
        net = pad.GetNetname()
        if net and net != "GND":
            at = pad.GetPosition()
            out.append((net, mm(at.x), mm(at.y)))
    return out


def airwire(fp):
    """How far each of the part's pads is from the nearest pad of its net."""
    total = 0.0
    for net, x, y in pads_of(fp):
        near = [((x - ax) ** 2 + (y - ay) ** 2) ** 0.5 for ax, ay in anchors.get(net, [])]
        total += min(near) if near else 0.0
    return total


def area(fp):
    r = rect_of(fp)
    return (r[2] - r[0]) * (r[3] - r[1])


lines = []
failed = []
for fp in sorted(loose, key=lambda fp: (-area(fp), fp.GetReference())):
    if fp.GetLayer() != pcbnew.F_Cu:
        fp.Flip(fp.GetPosition(), pcbnew.FLIP_DIRECTION_LEFT_RIGHT)
    both = through(fp)
    # Its target: the middle of the pads it connects to, or the middle of
    # the board's front edge.
    near = [p for net, _, _ in pads_of(fp) for p in anchors.get(net, [])]
    if near:
        target = (sum(p[0] for p in near) / len(near), sum(p[1] for p in near) / len(near))
    else:
        target = ((BX0 + BX1) / 2, BY0)
    best = None
    for turn in range(4):
        fp.SetOrientationDegrees(90.0 * turn)
        r = rect_of(fp)
        at = fp.GetPosition()
        # The rect, about the footprint's own position.
        rel = (r[0] - mm(at.x), r[1] - mm(at.y), r[2] - mm(at.x), r[3] - mm(at.y))
        big = both or max(r[2] - r[0], r[3] - r[1]) > UNDER
        spot = None
        nx = int((BX1 - BX0) / STEP)
        ny = int((BY1 - BY0) / STEP)
        for i in range(nx + 1):
            x = BX0 + i * STEP
            for j in range(ny + 1):
                y = BY0 + j * STEP
                d = (x - target[0]) ** 2 + (y - target[1]) ** 2
                if spot is not None and d >= spot[0]:
                    continue
                cand = (x + rel[0], y + rel[1], x + rel[2], y + rel[3])
                if cand[0] < BX0 + EDGE or cand[1] < BY0 + EDGE or cand[2] > BX1 - EDGE or cand[3] > BY1 - EDGE:
                    continue
                if big and overlaps(cand, (DX0, DY0, DX1, DY1), 0.0):
                    continue
                if SHROUD and overlaps(cand, SHROUD, 0.0):
                    continue
                if any(overlaps(cand, rect, GAP) for rect, top, bottom in obstacles if top or (both and bottom)):
                    continue
                spot = (d, x, y)
        if spot is None:
            continue
        fp.SetPosition(pcbnew.VECTOR2I(pcbnew.FromMM(spot[1]), pcbnew.FromMM(spot[2])))
        cost = (round(airwire(fp), 3), turn)
        if best is None or cost < best[0]:
            best = (cost, turn, spot[1], spot[2])
    if best is None:
        failed.append(fp.GetReference())
        continue
    _, turn, x, y = best
    fp.SetOrientationDegrees(90.0 * turn)
    fp.SetPosition(pcbnew.VECTOR2I(pcbnew.FromMM(x), pcbnew.FromMM(y)))
    obstacles.append((rect_of(fp), True, both))
    for net, px, py in pads_of(fp):
        anchors.setdefault(net, []).append((px, py))
    lines.append("%s at (%.1f, %.1f), turned %d°" % (fp.GetReference(), x, y, 90 * turn))

# A footprint on the top face under the fixture's upper shroud, which has
# holes for spring pins only, or, with board beside the DUT, under the DUT.
# One still beside the board is under neither, whatever its outline crosses.
# Each goes out with its path and name: whoever reads the report knows the
# generator's own spring pins from the parts somebody added.
covered = ([SHROUD] if SHROUD else []) + ([(DX0, DY0, DX1, DY1)] if UNDER == 0 else [])
under = []
for fp in board.GetFootprints():
    r = rect_of(fp)
    on_top = fp.GetLayer() == pcbnew.F_Cu and inside(fp)
    if on_top and any(overlaps(r, c, 0.0) for c in covered):
        outline = "%s (x %.1f to %.1f, y %.1f to %.1f mm)" % (fp.GetReference(), r[0], r[2], r[1], r[3])
        path = fp.GetFieldText("Path") if fp.HasField("Path") else ""
        under.append((outline, path, str(fp.GetFPID().GetLibItemName())))

if lines:
    pcbnew.SaveBoard(board_path, board)
with open(report_path, "w") as report:
    report.write(
        "\n".join(
            ["placed " + line for line in lines]
            + ["failed " + ref for ref in failed]
            + ["under %s\t%s\t%s" % (path, name, outline) for outline, path, name in sorted(under)]
        )
    )
"#;

const UNROUTE_SCRIPT: &str = r#"
import sys

import pcbnew

board_path, report_path = sys.argv[1:3]
board = pcbnew.LoadBoard(board_path)
loose = [track for track in board.GetTracks() if not track.IsLocked()]
for track in loose:
    board.Remove(track)
if loose:
    pcbnew.SaveBoard(board_path, board)
with open(report_path, "w") as report:
    report.write(str(len(loose)))
"#;

/// What a run of the placement script reports.
struct Report {
    /// The parts it moved onto the board, one line each.
    placed: Vec<String>,
    /// Parts on the top face under the fixture's upper shroud, or under
    /// the DUT of a board with a strip beside it, each with its outline in
    /// the board's frame: somebody's to move, or to cut the shroud for.
    under: Vec<String>,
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
/// placed, and stays. Returns the parts it moved, one line each. None of
/// them goes under the shroud or, on a board with a strip beside the DUT,
/// under the DUT, so [`under`] finds the same before and after.
pub fn place(board_path: &Path, regions: Regions, tracks: Tracks) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(board_path)
        .with_context(|| format!("read {}", board_path.display()))?;
    if !any_off_board(&text, regions.board) {
        return Ok(Vec::new());
    }
    let mode = match tracks {
        Tracks::Kept => "place",
        Tracks::Rerouted => "reroute",
    };
    Ok(run(board_path, regions, mode)?.placed)
}

/// The parts on the top face of the board at `board_path` that are under
/// the fixture's upper shroud, or under the DUT of a board with a strip
/// beside it, each with its outline in the board's frame. Places nothing
/// and leaves the board as it is: what to look at before placing parts or
/// taking the routing off.
///
/// Only a part somebody added can be under either, and only KiCad
/// measures one: a board with the generator's footprints alone, or with
/// nothing over it, needs no KiCad to say there are none.
pub fn under(board_path: &Path, regions: Regions) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(board_path)
        .with_context(|| format!("read {}", board_path.display()))?;
    let covered = regions.shroud.is_some() || regions.under_dut == 0.0;
    if !covered || !any_added(&text) {
        return Ok(Vec::new());
    }
    Ok(run(board_path, regions, "check")?.under)
}

/// The generator's own footprints, by the start of their names.
const OWN: [&str; 5] = [
    "806-22-001-30-0xx191",
    "Alignment_",
    "ToolingHole_",
    "Mate_Pad_",
    "Fiducial_",
];

/// Whether a footprint is a spring pin, hole, land or fiducial of the
/// generator's own, going by both its path in the project and its name
/// in its library. A connector somebody added as `J1.J` is not one.
fn generated(path: &str, name: &str) -> bool {
    let own_path = path.rsplit_once('.').is_some_and(|(parent, leaf)| {
        !parent.contains('.') && ["J", "H", "FID", "TP"].contains(&leaf)
    });
    own_path && OWN.iter().any(|own| name.starts_with(own))
}

/// Whether the board `text` has a footprint that is not the generator's
/// own: a part somebody added.
fn any_added(text: &str) -> bool {
    text.split("\n\t(footprint ").skip(1).any(|footprint| {
        // `"library:name"` opens a footprint.
        let id = footprint
            .strip_prefix('"')
            .and_then(|rest| rest.split_once('"'))
            .map_or("", |(id, _)| id);
        let name = id.rsplit_once(':').map_or(id, |(_, name)| name);
        let path = footprint
            .split_once("(property \"Path\" \"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .map_or("", |(path, _)| path);
        !generated(path, name)
    })
}

fn run(board_path: &Path, regions: Regions, mode: &str) -> Result<Report> {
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
        let [bx0, by0, bx1, by1] = regions.board;
        // Board the shroud leaves bare, a front strip say, was not room
        // enough. Less than a part keeps to the edge is no such board.
        let strip =
            bx0 + EDGE_MM < x0 || by0 + EDGE_MM < y0 || x1 + EDGE_MM < bx1 || y1 + EDGE_MM < by1;
        anyhow::bail!(
            "no room on the interposer for {}: the fixture's upper shroud covers x {x0:.1} to \
             {x1:.1}, y {y0:.1} to {y1:.1} mm and has holes for the spring pins only, so a new \
             part goes outside it{}. Otherwise place the part by hand, cut the shroud to clear \
             it, and route with --allow-under-shroud",
            failed.join(", "),
            if strip {
                ", and the board outside it has no room left. Move the parts there closer \
                 together, or write a new project with a wider --front-strip"
            } else {
                ". A panel larger than the bed's zone takes a --front-strip for such parts, set \
                 when its project is first written: write a new project for one"
            }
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
    Ok(Report {
        placed: lines("placed "),
        // Each as `path`, `name` and the part with its outline.
        under: lines("under ")
            .iter()
            .filter_map(|line| {
                let mut fields = line.splitn(3, '\t');
                let (path, name, outline) = (fields.next()?, fields.next()?, fields.next()?);
                (!generated(path, name)).then(|| outline.to_string())
            })
            .collect(),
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

/// Whether a footprint of the board `text` may sit off `board`, no pad of
/// it on the board: the only case that needs KiCad to place it. That is a
/// footprint whose origin is outside, or one every pad of which is farther
/// from the origin than the origin is from the edge, whichever way the
/// footprint is turned. KiCad measures the pads and settles the second.
fn any_off_board(text: &str, [x0, y0, x1, y1]: [f64; 4]) -> bool {
    // The `(at x y ...)` that follows `open`.
    let at = |node: &str, open: &str| {
        let (at, _) = node.split_once(open)?.1.split_once(')')?;
        let mut at = at.split(' ').filter_map(|v| v.parse::<f64>().ok());
        Some((at.next()?, at.next()?))
    };
    text.split("\n\t(footprint ").skip(1).any(|footprint| {
        let Some((x, y)) = at(footprint, "\n\t\t(at ") else {
            return false;
        };
        // How far in from the edge the origin is.
        let margin = (x - x0).min(x1 - x).min(y - y0).min(y1 - y);
        let mut pads = footprint.split("\n\t\t(pad ").skip(1).peekable();
        margin < 0.0
            || pads.peek().is_some()
                && pads
                    .all(|pad| at(pad, "\n\t\t\t(at ").is_none_or(|(px, py)| px.hypot(py) > margin))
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
        let part = |x: f64, pads: &[f64]| {
            let pads: String = pads
                .iter()
                .map(|px| format!("\n\t\t(pad \"1\" smd rect\n\t\t\t(at {px} 0 90)\n\t\t)"))
                .collect();
            format!(
                "(kicad_pcb\n\t(footprint \"a:b\"\n\t\t(layer \"F.Cu\")\n\t\t(uuid \"u\")\n\t\t(at {x} 3 90){pads}\n\t)\n)"
            )
        };
        let rect = [-5.0, 0.0, 105.0, 74.0];
        assert!(!any_off_board(&part(-4.5, &[]), rect));
        assert!(any_off_board(&part(120.0, &[]), rect));
        // With its origin on the board, half a millimetre in, a part may
        // still have every pad past the edge: not one with a pad nearer
        // the origin than that, nor one farther in.
        assert!(any_off_board(&part(-4.5, &[-0.51, 0.51]), rect));
        assert!(!any_off_board(&part(-4.5, &[-0.51, 0.0, 0.51]), rect));
        assert!(!any_off_board(&part(-4.0, &[-0.51, 0.51]), rect));
    }

    #[test]
    fn tells_a_part_somebody_added_from_the_generators_own() {
        let board = |footprints: &[(&str, &str)]| {
            let footprints: String = footprints
                .iter()
                .map(|(id, path)| {
                    format!(
                        "\n\t(footprint \"{id}\"\n\t\t(layer \"F.Cu\")\n\t\t(at 1 3)\n\t\t\
                         (property \"Reference\" \"X1\"\n\t\t\t(at 0 0 0)\n\t\t)\n\t\t\
                         (property \"Path\" \"{path}\"\n\t\t\t(at 0 0 0)\n\t\t)\n\t)"
                    )
                })
                .collect();
            format!("(kicad_pcb{footprints}\n)")
        };
        let own = [
            ("interposer:806-22-001-30-0xx191", "B0_TP1.J"),
            ("interposer:Mate_Pad_1.4mm", "LAND3.TP"),
            ("Fiducial_1mm_Mask2mm", "FID1.FID"),
        ];
        assert!(!any_added(&board(&own)));
        assert!(!any_added("(kicad_pcb)"));
        // A resistor; a connector at a path like a spring pin's; and a
        // spring pin's footprint somewhere of somebody's own.
        for added in [
            ("Resistor_SMD:R_0402_1005Metric", "R1.R"),
            ("Connector:PinHeader_1x06", "J1.J"),
            ("interposer:806-22-001-30-0xx191", "Probe.J1.J"),
        ] {
            assert!(any_added(&board(&[own[0], added, own[1]])), "{added:?}");
        }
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
