//! Scores one placement of a model on its footprint by how a real part would
//! sit there: pins in holes, leads on lands, body on the board and inside the
//! drawn outline.

use anyhow::Result;
use pcb_ir::geom::ContourSet;
use serde::Serialize;

use crate::footprint::FootprintData;
use crate::geometry;
use crate::raster::{self, LabelGrid, MaskGrid, RESOLUTION_MM};

/// Model surface this close to the board plane counts as touching it.
pub(super) const CONTACT_MM: f64 = 0.15;
/// Slack around a drill for pins that sit against its wall.
const DRILL_SLACK_MM: f64 = 0.10;
/// Largest gap between body and courtyard outline in KiCad's courtyard rules.
const MAX_COURTYARD_CLEARANCE_MM: f64 = 0.55;

/// Silkscreen keeps clear of the body and the lands, and adds pin-1 marks.
const SILK_CLEARANCE_MM: f64 = 0.5;

/// `[min_x, min_y, max_x, max_y]`.
pub(super) type Bounds = [f64; 4];

/// Lands or drills that parts of the model should line up with.
pub(super) struct Targets {
    labels: Option<LabelGrid>,
    centers: Vec<[f64; 2]>,
}

/// Model surface that falls on one target.
#[derive(Clone, Default)]
struct Hit {
    sum: [f64; 2],
    count: f64,
}

impl Targets {
    fn new(shapes: &[ContourSet]) -> Self {
        Self {
            labels: raster::rasterize_labels(shapes, RESOLUTION_MM),
            centers: shapes
                .iter()
                .map(|shape| {
                    let center = geometry::centroid(shape);
                    [center.x, center.y]
                })
                .collect(),
        }
    }

    fn index_at(&self, x: f64, y: f64) -> Option<usize> {
        self.labels.as_ref()?.index_at(x, y)
    }

    /// Distance from each target that was hit to the center of its hits.
    fn offsets<'a>(&'a self, hits: &'a [Hit]) -> impl Iterator<Item = [f64; 2]> + 'a {
        hits.iter()
            .zip(&self.centers)
            .filter(|(hit, _)| hit.count > 0.0)
            .map(|(hit, center)| {
                [
                    center[0] - hit.sum[0] / hit.count,
                    center[1] - hit.sum[1] / hit.count,
                ]
            })
    }

    /// Shifts `translation` until the surface points that fall on targets are
    /// centered on them, each target counting once.
    pub(super) fn center(&self, points: &[[f64; 3]], translation: [f64; 2]) -> [f64; 2] {
        const PASSES: usize = 4;
        let mut t = translation;
        for _ in 0..PASSES {
            let mut hits = vec![Hit::default(); self.centers.len()];
            for &[x, y, _] in points {
                let (x, y) = (x + t[0], y + t[1]);
                if let Some(i) = self.index_at(x, y) {
                    hits[i].add(x, y);
                }
            }
            let offsets: Vec<[f64; 2]> = self.offsets(&hits).collect();
            let count = offsets.len().max(1) as f64;
            for (axis, value) in t.iter_mut().enumerate() {
                *value += offsets.iter().map(|o| o[axis]).sum::<f64>() / count;
            }
        }
        t
    }

    /// Mean distance between targets and their hits, as a share of `limit_mm`.
    fn mean_offset(&self, hits: &[Hit], limit_mm: f64) -> f64 {
        if self.centers.is_empty() {
            return 0.0;
        }
        let (sum, count) = self
            .offsets(hits)
            .map(|[x, y]| (x.abs().max(y.abs()) / limit_mm).min(1.0))
            .fold((0.0, 0.0), |(sum, count), d| (sum + d, count + 1.0));
        if count > 0.0 { sum / count } else { 1.0 }
    }
}

impl Hit {
    fn add(&mut self, x: f64, y: f64) {
        self.sum[0] += x;
        self.sum[1] += y;
        self.count += 1.0;
    }
}

/// Everything on the footprint that a placement is checked against.
pub(super) struct Board {
    pub(super) lands: Targets,
    /// Pad number of each land. Lands with the same number are one net.
    land_numbers: Vec<String>,
    /// Connected drills first, then mechanical ones.
    pub(super) drills: Targets,
    connected_drills: usize,
    pub(super) land_mask: Option<MaskGrid>,
    pub(super) connected_drill_mask: Option<MaskGrid>,
    pub(super) drill_mask: Option<MaskGrid>,
    /// Outline of the body: Fab, or silkscreen when Fab has none.
    pub(super) body: Option<Bounds>,
    /// Outline errors up to this size carry no information.
    body_slack_mm: f64,
    pub(super) courtyard: Option<Bounds>,
}

impl Board {
    pub(super) fn new(fp: &FootprintData) -> Result<Self> {
        let openings = |slack_mm: f64| -> Result<Vec<ContourSet>> {
            fp.drills().map(|drill| drill.opening(slack_mm)).collect()
        };
        let holes = openings(0.0)?;
        let pin_holes = &holes[..fp.connected_holes.len()];
        let lands: Vec<ContourSet> = fp.lands.iter().map(|land| land.copper.clone()).collect();
        let land_mask = raster::rasterize_union(&lands, RESOLUTION_MM);
        let drill_mask = raster::rasterize_union(&holes, RESOLUTION_MM);
        let copper = [&land_mask, &drill_mask]
            .into_iter()
            .flatten()
            .map(|mask| mask.bounds)
            .reduce(raster::union_bounds);
        // Imported footprints often draw only a pin-1 mark on a layer.
        let is_outline = |b: &Bounds| {
            const MIN_SHARE: f64 = 0.35;
            copper.is_none_or(|c| {
                [0, 1]
                    .iter()
                    .all(|&i| b[i + 2] - b[i] >= MIN_SHARE * (c[i + 2] - c[i]))
            })
        };
        let fab = fp.fab.filter(is_outline);
        Ok(Self {
            lands: Targets::new(&lands),
            land_numbers: fp.lands.iter().map(|land| land.number.clone()).collect(),
            drills: Targets::new(&openings(DRILL_SLACK_MM)?),
            connected_drills: fp.connected_holes.len(),
            land_mask,
            connected_drill_mask: raster::rasterize_union(pin_holes, RESOLUTION_MM),
            drill_mask,
            body: fab.or_else(|| fp.silk.filter(is_outline)),
            body_slack_mm: if fab.is_some() {
                0.0
            } else {
                SILK_CLEARANCE_MM
            },
            courtyard: fp.courtyard.filter(is_outline),
        })
    }
}

/// The model in one rotation, cut by the board plane at height `z`.
pub(super) struct Seat<'a> {
    pub(super) z: f64,
    /// Lowest model surface over each raster pixel, sorted by height.
    pub(super) surface: &'a [[f64; 3]],
    /// Connected patches of surface touching the board.
    pub(super) contact_patches: LabelGrid,
    /// Extent of the model above the board.
    pub(super) full: Bounds,
    /// Extent of the upper half, which leaves out most gull-wing leads.
    pub(super) upper: Bounds,
    /// The model axis that points away from the board is +Z.
    pub(super) z_up: bool,
    /// The model axis that points away from the board is +Y.
    pub(super) y_up: bool,
}

impl<'a> Seat<'a> {
    fn split_at(&self, height: f64) -> (&'a [[f64; 3]], &'a [[f64; 3]]) {
        self.surface
            .split_at(self.surface.partition_point(|p| p[2] < self.z + height))
    }

    pub(super) fn below_board(&self) -> &'a [[f64; 3]] {
        self.split_at(-CONTACT_MM).0
    }

    pub(super) fn touching_board(&self) -> &'a [[f64; 3]] {
        let below = self.below_board().len();
        &self.split_at(CONTACT_MM).0[below..]
    }
}

/// How well one placement fits, each value in `0..=1`.
#[derive(Debug, Default, Serialize)]
pub struct Evidence {
    /// Every land has a lead or terminal on it.
    pub(super) lands_touched: f64,
    /// Share of lands joined to a land of another number by one patch of
    /// contact. The metal of a real part never does this, though a flat plastic
    /// underside can.
    pub(super) bridged_lands: f64,
    /// How far leads sit from the centers of their lands.
    pub(super) land_offset: f64,
    /// Share of connected drills with a pin through them.
    pub(super) pins_in_drills: f64,
    /// Share of mechanical drills with a peg through them.
    pub(super) pegs_in_drills: f64,
    /// How far pins sit from the centers of their drills.
    pub(super) drill_offset: f64,
    /// Share of the geometry below the board that misses every drill.
    pub(super) through_board: f64,
    /// Height of the body above the board when nothing touches it.
    pub(super) hover: f64,
    /// Outline match within about 0.15 mm, and within about 0.6 mm.
    pub(super) outline_close: f64,
    pub(super) outline_near: f64,
    /// Outline error relative to the size of the part.
    pub(super) outline_error: f64,
    /// The board plane is the STEP file's own Z = 0, and the part rests there.
    pub(super) at_datum: f64,
    pub(super) z_up: f64,
    pub(super) y_up: f64,
    /// Size of the XY offset. Only separates placements of a symmetric part.
    pub(super) shift: f64,
}

impl Evidence {
    pub(super) fn gather(board: &Board, seat: &Seat, translation: [f64; 2]) -> Self {
        const LAND_OFFSET_LIMIT_MM: f64 = 0.5;
        const DRILL_OFFSET_LIMIT_MM: f64 = 0.3;
        const HOVER_LIMIT_MM: f64 = 2.0;
        const SHIFT_LIMIT_MM: f64 = 20.0;
        const DATUM_MM: f64 = 0.03;
        // No more than the loose tolerance, so that a gap the check would flag
        // never earns the datum credit.
        const SEATED_MM: f64 = 0.20;

        let [tx, ty] = translation;
        let mut lands = vec![Hit::default(); board.lands.centers.len()];
        let mut drills = vec![Hit::default(); board.drills.centers.len()];

        let below = seat.below_board();
        let mut through_board = 0usize;
        for &[x, y, _] in below {
            let (x, y) = (x + tx, y + ty);
            match board.drills.index_at(x, y) {
                Some(i) => drills[i].add(x, y),
                None => through_board += 1,
            }
        }
        let mut touches_board = through_board > 0;
        let mut patches = Vec::new();
        for &[model_x, model_y, _] in seat.touching_board() {
            let (x, y) = (model_x + tx, model_y + ty);
            if board.drills.index_at(x, y).is_some() {
                continue;
            }
            touches_board = true;
            if let Some(i) = board.lands.index_at(x, y) {
                patches.push((seat.contact_patches.index_at(model_x, model_y), i));
                lands[i].add(x, y);
            }
        }
        let hover_mm = if touches_board {
            0.0
        } else {
            seat.split_at(CONTACT_MM)
                .1
                .iter()
                .find(|[x, y, _]| board.drills.index_at(x + tx, y + ty).is_none())
                .map_or(HOVER_LIMIT_MM, |p| (p[2] - seat.z).min(HOVER_LIMIT_MM))
        };

        let hit_share = |hits: &[Hit]| match hits.len() {
            0 => 1.0,
            n => hits.iter().filter(|hit| hit.count > 0.0).count() as f64 / n as f64,
        };
        let (pins, pegs) = drills.split_at(board.connected_drills);
        let outline = outline_error(board, seat, translation);
        let flag = |on: bool| f64::from(u8::from(on));
        Self {
            lands_touched: flag(lands.iter().all(|hit| hit.count > 0.0)),
            bridged_lands: bridged_lands(patches, &board.land_numbers)
                / board.lands.centers.len().max(1) as f64,
            land_offset: board.lands.mean_offset(&lands, LAND_OFFSET_LIMIT_MM),
            pins_in_drills: hit_share(pins),
            pegs_in_drills: hit_share(pegs),
            drill_offset: board.drills.mean_offset(&drills, DRILL_OFFSET_LIMIT_MM),
            through_board: through_board as f64 / (below.len() + 1) as f64,
            hover: hover_mm / HOVER_LIMIT_MM,
            outline_close: (-outline.mm / 0.15).exp(),
            outline_near: (-outline.mm / 0.6).exp(),
            outline_error: outline.relative,
            at_datum: flag(seat.z.abs() < DATUM_MM && hover_mm <= SEATED_MM),
            z_up: flag(seat.z_up),
            y_up: flag(seat.y_up),
            shift: (tx.hypot(ty) / SHIFT_LIMIT_MM).min(1.0),
        }
    }

    /// Log-odds that this placement is right against the others for the part.
    ///
    /// `scripts/fit.py` fits the weights to footprints whose stored transform is
    /// known; see "Fit the score weights" in the README. `shift` is set by hand:
    /// library models share the footprint's origin, so a fit would learn to answer
    /// zero instead of reading the geometry.
    pub(super) fn score(&self) -> f64 {
        3.12 * self.lands_touched - 1.67 * self.bridged_lands - 1.51 * self.land_offset
            + 2.70 * self.pins_in_drills
            + 2.04 * self.pegs_in_drills
            - 5.02 * self.drill_offset
            - 5.32 * self.through_board
            - 1.32 * self.hover
            + 2.68 * self.outline_close
            + 2.77 * self.outline_near
            - 4.60 * self.outline_error
            + 1.70 * self.at_datum
            + 3.66 * self.z_up
            + 2.31 * self.y_up
            - 0.50 * self.shift
    }
}

/// Counts lands that share a contact patch with a land of another number, given
/// `(patch, land)` pairs.
fn bridged_lands(mut patches: Vec<(Option<usize>, usize)>, numbers: &[String]) -> f64 {
    patches.sort_unstable();
    patches.dedup();
    let mut lands: Vec<usize> = patches
        .chunk_by(|a, b| a.0 == b.0)
        .filter(|patch| patch.iter().any(|p| numbers[p.1] != numbers[patch[0].1]))
        .flatten()
        .map(|&(_, land)| land)
        .collect();
    lands.sort_unstable();
    lands.dedup();
    lands.len() as f64
}

struct OutlineError {
    mm: f64,
    /// `mm` over half the outline's short side, at most 1.
    relative: f64,
}

/// Largest distance between an edge of the part and the edge drawn for it.
///
/// A Fab outline may show the whole part or only its body. A courtyard keeps
/// the same clearance on all sides, so its error is how uneven that clearance
/// is. The better of the two counts.
fn outline_error(board: &Board, seat: &Seat, [tx, ty]: [f64; 2]) -> OutlineError {
    let place = |b: Bounds| [b[0] + tx, b[1] + ty, b[2] + tx, b[3] + ty];
    let (full, upper) = (place(seat.full), place(seat.upper));
    let Some(outline) = board.body.or(board.courtyard) else {
        return OutlineError {
            mm: 0.0,
            relative: 0.0,
        };
    };
    let edge_error =
        |a: Bounds, b: Bounds| (0..4).map(|i| (a[i] - b[i]).abs()).fold(0.0_f64, f64::max);
    let mut mm = f64::INFINITY;
    if let Some(body) = board.body {
        mm = edge_error(body, full)
            .min(edge_error(body, upper))
            .max(board.body_slack_mm);
    }
    if let Some(yard) = board.courtyard {
        let clearances = [
            full[0] - yard[0],
            full[1] - yard[1],
            yard[2] - full[2],
            yard[3] - full[3],
        ];
        let least = clearances.into_iter().fold(f64::INFINITY, f64::min);
        let most = clearances.into_iter().fold(f64::NEG_INFINITY, f64::max);
        let even = (0.5 * (least + most)).clamp(0.0, MAX_COURTYARD_CLEARANCE_MM);
        mm = mm.min((most - even).max(even - least));
    }
    let short_side = (outline[2] - outline[0])
        .min(outline[3] - outline[1])
        .max(RESOLUTION_MM);
    OutlineError {
        mm,
        relative: (mm / (0.5 * short_side)).min(1.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lands_with_different_numbers_can_be_bridged() {
        let numbers = ["1", "9", "9", "2"].map(String::from);
        let bridged = |pairs: &[(usize, usize)]| {
            bridged_lands(pairs.iter().map(|&(p, l)| (Some(p), l)).collect(), &numbers)
        };
        // One lead across both parts of land 9, and separate leads on 1 and 2.
        assert_eq!(bridged(&[(0, 0), (1, 1), (1, 2), (1, 1), (2, 3)]), 0.0);
        // The same patch also reaches land 2.
        assert_eq!(bridged(&[(0, 0), (1, 1), (1, 2), (1, 3)]), 3.0);
    }
}
