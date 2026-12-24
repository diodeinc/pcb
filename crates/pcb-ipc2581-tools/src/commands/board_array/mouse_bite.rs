//! Routed slots and perforated tabs for a board array: the material the
//! router removes around every board instance, the tabs left bridging each
//! slot, and their break holes. The array spec turns the removal into profile
//! cutouts and the holes into non-plated drills.
//!
//! The routing window includes only material available to every copy, so
//! geometry is built once in board coordinates and repeated with the cell.
//! Each tab comes from
//! the single-tab builder in pcb-ir, given the board, the cell's frame and a
//! local window of both; the holes and break rows are the builder's, and the
//! removal is the builder's own routed void of the slot around every neck, so
//! the panel emits the construction each tab was certified with. The emitted
//! panel is then checked as a whole: every board is connected to the frame
//! before the break rows are cut, and every board is free of the frame and of
//! each other after.

use std::sync::OnceLock;

use anyhow::{Context, Result, bail, ensure};
use ipc2581::types::Polygon;
use pcb_ir::geom::{
    Affine2, BBox, ContourBuf, ContourSet, LineCap, Point, Resolution, StrokeStyle,
    attachment::{BoundaryQuery, QueryTolerance, material_after_break, transform_region},
    mouse_bite::{Attachment, Npth, SparkFunShallow, TabGeometry, build, routed_void},
    path::stroke_to_fill,
    region::ring_signed_area,
};
use rayon::prelude::*;

use super::placement::{Placement, Preset, select};
use super::xml::poly_segment;

pub struct Tabs {
    /// Connected routed voids in panel coordinates, one profile cutout each.
    pub cutouts: Vec<ContourSet>,
    /// Break perforations in panel coordinates.
    pub holes: Vec<Npth>,
    pub per_board: usize,
    /// How the tabs fall short of holding the board, when they do.
    pub warning: Option<String>,
}

/// Tab and slot geometry for `placement`'s board, which sits in `cell` in its
/// own coordinates and is repeated at `offsets` inside `stock`. Sites the
/// builder rejects are dropped and the placement is re-solved without them;
/// corners placement held back are tried once no straight-edge site is left.
/// The tabs are the best the outline allows: a board they cannot hold within
/// the limit is still panelized, with a warning; only a board with no site
/// at all fails.
pub(super) fn generate(
    placement: &Placement,
    cell: BBox,
    stock: &ContourSet,
    offsets: &[Point],
    preset: &Preset,
    resolution: Resolution,
) -> Result<Tabs> {
    let cell = Cell::new(placement, cell, resolution)?;
    let mut candidates = &placement.sites.candidates;
    // Corners placement has not already joined to the candidates.
    let mut corners = Some(&placement.sites.corners).filter(|c| !c.is_empty());
    // Every site is built at most once.
    let mut cache: Vec<_> = candidates.iter().map(|_| OnceLock::new()).collect();
    let mut kept: Vec<usize> = (0..candidates.len()).collect();
    let mut dropped = Vec::new();
    let mut selection = placement.selection.clone();
    let strict = resolution.strict();
    let slot = placement.slot.difference(cell.board)?;
    let (tabs, inside, voids) = loop {
        // No straight-edge tab could be built: hold the board at its corners.
        if selection.chosen.is_empty()
            && let Some(corners) = corners.take()
        {
            candidates = corners;
            cache = candidates.iter().map(|_| OnceLock::new()).collect();
            kept = (0..candidates.len()).collect();
            let sites: Vec<_> = candidates.iter().map(|c| c.site).collect();
            selection = select::select_with_recovery(
                &sites,
                &placement.loads,
                &placement.model,
                preset.component_relief,
            );
            continue;
        }
        ensure!(
            !selection.chosen.is_empty(),
            "no tab site on the board outline: {}{}",
            why_no_site(placement, preset),
            dropped_note(&dropped)
        );
        let tab = |c: usize| {
            cache[c]
                .get_or_init(|| cell.tab(candidates[c].site, preset, resolution))
                .as_ref()
        };
        let built = selection
            .chosen
            .iter()
            .map(|&k| tab(kept[k]))
            .collect::<Result<Vec<_>, _>>();
        let rejected = match built {
            Ok(tabs) => {
                let necks = ContourSet::union_all(strict, tabs.iter().map(|tab| tab.neck.clone()))?;
                let routed = routed_void(&slot, &necks)?;
                let voids = if preset.component_relief {
                    routable_components(&routed)
                } else {
                    routed.connected_components()
                };
                let Some(i) = blocked_clearance(&placement.clearance, &voids, &tabs)? else {
                    break (tabs, candidates[kept[selection.chosen[0]]].site, voids);
                };
                vec![(
                    kept[selection.chosen[i]],
                    "tab shoulder enters component clearance".to_owned(),
                )]
            }
            // Solving costs far more than building, so find every site that
            // cannot be built before solving again.
            Err(_) => kept
                .par_iter()
                .filter_map(|&c| Some((c, format!("{:#}", tab(c).err()?))))
                .collect::<Vec<_>>(),
        };
        for (c, error) in &rejected {
            let point = candidates[*c].site.point;
            dropped.push(format!("site at ({:.2}, {:.2}): {error}", point.x, point.y));
        }
        kept.retain(|k| rejected.iter().all(|(c, _)| c != k));
        let sites: Vec<_> = kept.iter().map(|&i| candidates[i].site).collect();
        selection = select::select_with_recovery(
            &sites,
            &placement.loads,
            &placement.model,
            preset.component_relief,
        );
    };
    let warning = (!selection.satisfied()).then(|| {
        format!(
            "mouse-bite tabs may not hold the board: {}{}",
            selection
                .violations
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
            dropped_note(&dropped)
        )
    });
    let perforations =
        ContourSet::union_all(strict, tabs.iter().map(|tab| tab.perforations.clone()))?;

    let placed = |region: &ContourSet, offset: Point| {
        Ok::<_, anyhow::Error>(transform_region(region, Affine2::translation(offset))?)
    };
    let cutouts = offsets
        .iter()
        .flat_map(|&offset| voids.iter().map(move |void| placed(void, offset)))
        .collect::<Result<Vec<_>>>()?;
    let perforations = ContourSet::union_all(
        strict,
        offsets
            .iter()
            .map(|&offset| placed(&perforations, offset))
            .collect::<Result<Vec<_>>>()?,
    )?;
    let break_rows = offsets
        .iter()
        .flat_map(|&offset| {
            tabs.iter().map(move |tab| {
                tab.break_path
                    .clone()
                    .transformed(Affine2::translation(offset))
            })
        })
        .collect::<Vec<_>>();
    let witnesses = std::iter::once(rail_witness(stock)?)
        .chain(
            offsets
                .iter()
                .map(|&offset| inside.point + offset - inside.outward_normal * WITNESS_DEPTH_MM),
        )
        .collect::<Vec<_>>();
    check_release(stock, &cutouts, &perforations, &break_rows, &witnesses)?;
    Ok(Tabs {
        cutouts,
        holes: offsets
            .iter()
            .flat_map(|&offset| {
                tabs.iter().flat_map(|tab| &tab.npth).map(move |hole| Npth {
                    center: hole.center + offset,
                    ..*hole
                })
            })
            .collect(),
        per_board: tabs.len(),
        warning,
    })
}

/// Check the actual cutouts once per cell, including all cutter fillets.
/// Only a neck within the cutter diameter can affect `routed_void` here.
fn blocked_clearance(
    clearance: &ContourSet,
    voids: &[ContourSet],
    tabs: &[&TabGeometry],
) -> Result<Option<usize>> {
    if clearance.is_empty() {
        return Ok(None);
    }
    let mut remaining = clearance.clone();
    for cut in voids {
        remaining = remaining.difference(cut)?;
    }
    // Coincident pocket and model offsets can differ by their polygonization error.
    let conflict = remaining.disk_erode(remaining.uncertainty_mm)?;
    if conflict.is_empty() {
        return Ok(None);
    }
    let nearby = conflict.disk_dilate(2.0 * SparkFunShallow::CUTTER_RADIUS_MM)?;
    for (i, tab) in tabs.iter().enumerate() {
        if !nearby.intersection(&tab.neck)?.is_empty() {
            return Ok(Some(i));
        }
    }
    bail!("routed slot leaves frame material inside component clearance")
}

/// What keeps tabs off the outline: how much of it each obstacle covers.
fn why_no_site(placement: &Placement, preset: &Preset) -> String {
    let prepared = &placement.prepared;
    let mut blocked: Vec<(&str, f64)> = Vec::new();
    for interval in &prepared.intervals {
        let mut labels: Vec<&str> = interval
            .obstacles
            .iter()
            .map(|&k| prepared.evidence[k].label.as_str())
            .collect();
        labels.sort_unstable();
        labels.dedup();
        for label in labels {
            let length = interval.end_mm - interval.start_mm;
            match blocked.iter_mut().find(|(l, _)| *l == label) {
                Some((_, mm)) => *mm += length,
                None => blocked.push((label, length)),
            }
        }
    }
    blocked.sort_by(|a, b| b.1.total_cmp(&a.1));
    format!(
        "a {:.2} mm tab must clear everything from {:.2} mm inside the outline to {:.2} mm \
         outside it{}",
        preset.tab_width_mm,
        preset.inward_mm,
        preset.routing_gap_mm + preset.frame_landing_mm,
        blocked
            .iter()
            .map(|(label, mm)| format!("; {label} is in the way along {mm:.2} mm"))
            .collect::<String>()
    )
}

fn dropped_note(dropped: &[String]) -> String {
    if dropped.is_empty() {
        String::new()
    } else {
        format!("; sites dropped: {}", dropped.join("; "))
    }
}

/// Boards and stock are the polygon model itself, with no external
/// uncertainty beyond what their regions already carry.
const TOLERANCE: QueryTolerance = QueryTolerance {
    boundary_mm: 0.0,
    numerical_mm: pcb_ir::geom::tol::EPSILON_MM,
};
/// How far inside the board a witness point sits.
const WITNESS_DEPTH_MM: f64 = 1.0;
/// Half-size of the window a tab is built in: the drill row, neck, shoulders
/// and frame landing all lie within a few millimetres of the site.
const LOCAL_MM: f64 = 10.0;

/// One board in its cell, in the board's own coordinates: everything a tab of
/// that board is built against.
struct Cell<'a> {
    /// The board's outer boundary, filled: slots follow it, and a board's own
    /// holes stay the board's.
    board: &'a ContourSet,
    /// Cell material beyond the slot, continuous with the rails around it.
    frame: ContourSet,
    region: ContourSet,
}

impl<'a> Cell<'a> {
    fn new(placement: &'a Placement, cell: BBox, resolution: Resolution) -> Result<Self> {
        let region = ContourSet::rectangle(cell, resolution.strict());
        let frame = region.difference(&placement.slot)?;
        ensure!(
            routable_components(&frame).len() == 1,
            "the routed slot cuts frame material loose from the rails around the board"
        );
        Ok(Self {
            board: &placement.board,
            frame,
            region,
        })
    }

    /// One tab at `site`, built in a window around it so the cost of a tab
    /// does not grow with the board.
    fn tab(
        &self,
        site: select::Site,
        preset: &Preset,
        resolution: Resolution,
    ) -> Result<TabGeometry> {
        let (point, normal) = (site.point, site.outward_normal);
        let window = ContourSet::rectangle(
            BBox::new(
                point - Point::new(LOCAL_MM, LOCAL_MM),
                point + Point::new(LOCAL_MM, LOCAL_MM),
            ),
            resolution,
        );
        let board = self.board.intersection(&window)?;
        // The middle of the landing, beyond the slot.
        let landing_end = preset.routing_gap_mm + preset.frame_landing_mm;
        let support_anchor = point + normal * (preset.routing_gap_mm + landing_end) / 2.0;
        // The frame the tab lands on; a small board's window can also hold
        // frame beyond its far side or inside its notches.
        let support = self
            .frame
            .intersection(&window)?
            .connected_components()
            .into_iter()
            .find(|piece| piece.contains_point(support_anchor))
            .context("the tab's landing is not frame material")?;
        let stock = self.region.intersection(&window)?;
        let query = BoundaryQuery::new(&board, TOLERANCE)?;
        let projection = query
            .boundaries()
            .map(|id| query.project(id, point))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .min_by(|a, b| a.distance.mm.total_cmp(&b.distance.mm))
            .context("board has no boundary")?;
        Ok(build(Attachment {
            stock: &stock,
            board: &board,
            support: &support,
            boundary: projection.site.boundary,
            station_mm: projection.site.station_mm,
            support_anchor,
            board_witness: point - normal * WITNESS_DEPTH_MM,
            tolerance: TOLERANCE,
        })?)
    }
}

/// A point on the bottom edge rail, away from the rounded corners. No slot
/// reaches a rail: each is cut from its own board's margin.
fn rail_witness(stock: &ContourSet) -> Result<Point> {
    let bbox = stock.bbox();
    let point = Point::new(bbox.center().x, bbox.min.y + 1.0);
    ensure!(
        stock.contains_point(point),
        "the bottom rail is not stock at its middle"
    );
    Ok(point)
}

/// Connected pieces of `region` at the cutter's own significance: an island
/// smaller than the cutter radius squared is residue of booleans along
/// coincident edges, not something a router can cut or leave behind.
fn routable_components(region: &ContourSet) -> Vec<ContourSet> {
    region
        .connected_components()
        .into_iter()
        .filter(|piece| {
            ring_signed_area(&piece.rings[0]) > SparkFunShallow::CUTTER_RADIUS_MM.powi(2)
        })
        .collect()
}

/// Every board must connect to the frame through its tabs, and cutting every
/// break row must free every board from the frame and from each other.
fn check_release(
    stock: &ContourSet,
    cutouts: &[ContourSet],
    perforations: &ContourSet,
    break_rows: &[ContourBuf],
    witnesses: &[Point],
) -> Result<()> {
    let resolution = stock.resolution.strict();
    let routed = ContourSet::union_all(resolution, cutouts.iter().cloned())?;
    let retained = stock.difference(&routed)?.difference(perforations)?;
    let boards = 1..witnesses.len();
    let held = material_after_break(
        &retained,
        &ContourSet::empty(resolution),
        witnesses,
        TOLERANCE,
    )?;
    ensure!(
        boards
            .clone()
            .all(|i| held.connected(0, i) == Ok(Some(true))),
        "not every board is connected to the frame through its tabs"
    );
    let rows = stroke_to_fill(
        break_rows,
        StrokeStyle::new(BREAK_PROBE_MM, LineCap::Round),
        resolution.accuracy,
    )?
    .context("break rows have no width")?;
    let rows = ContourSet::from_filled_contours(&rows, resolution)?;
    let released = material_after_break(&retained, &rows, witnesses, TOLERANCE)?;
    ensure!(
        boards
            .clone()
            .all(|i| released.connected(0, i) == Ok(Some(false)))
            && boards
                .clone()
                .flat_map(|i| boards.clone().filter(move |&j| j > i).map(move |j| (i, j)))
                .all(|(i, j)| released.connected(i, j) == Ok(Some(false))),
        "breaking every tab row does not separate every board from the frame and from each other"
    );
    Ok(())
}

/// Width of the virtual removal along a break row: a polygon topology probe,
/// not a kerf.
const BREAK_PROBE_MM: f64 = 0.002;

/// One simply connected routed void as an IPC-2581 polygon.
pub fn cutout_polygon(cutout: &ContourSet) -> Result<Polygon> {
    let [ring] = cutout.rings.as_slice() else {
        bail!(
            "a routed void has {} rings; each must be a single loop",
            cutout.rings.len()
        );
    };
    ensure!(
        ring_signed_area(ring) > 0.0 && ring.len() >= 3,
        "a routed void has no area"
    );
    Ok(Polygon::new(
        ipc2581::types::Point {
            x: ring[0][0],
            y: ring[0][1],
        },
        ring[1..]
            .iter()
            .chain(std::iter::once(&ring[0]))
            .map(|p| poly_segment(p[0], p[1])),
    ))
}
