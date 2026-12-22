//! A panel laid over the bed's zone.
//!
//! A bed with an envelope cuts the interposer to its own zone
//! ([`crate::bed::Bed::fit`]), which is the whole panel when the panel is
//! the zone's sheet and can be located where it lies. Any other sheet is
//! laid over the zone here ([`placed`]). It turns
//! by quarter turns and slides in [`STEP_MM`] steps until no pogo sits on
//! one of the bed's alignment features or fiducials. The sheet may
//! overhang the zone on three sides; past the zone's far edge (largest y)
//! the bench has no room. Among the lays that fit, one that leaves two of
//! the sheet's tooling holes clear of the bed's screws and dowels for the
//! DUT's locating pins comes first: a sheet the size of the zone has its
//! corner holes on the bed's corner screws until it slides. Then the
//! sheet's long side runs along the zone's, for the least overhang; then
//! the smallest interposer wins, counting each pogo over one of the bed's
//! lands as so much more board (a pogo and a land back to back leave
//! neither a via beside it); then the lay whose contacts sit nearest the
//! zone's middle.
//!
//! The interposer then covers the sheet and the zone both, plus a strip
//! along the front (smallest y) for parts added by hand, which the
//! fixture's upper shroud stops short of.

use anyhow::{Result, bail};

use crate::bed::Bed;
use crate::contacts::PanelContact;
use crate::geom::distance;
use crate::panel::{Outline, Panel};
use crate::pattern::{A7_H, A7_W, Land};

/// How far a sheet's side may be off the zone's and still be the zone's.
const SHEET_TOL_MM: f64 = 0.1;

/// Lay search resolution.
const STEP_MM: f64 = 0.5;

/// How far short of the zone's far edge the search slides a sheet before
/// giving up.
const SLIDE_MM: f64 = 20.0;

/// A pogo nearer than this to a land's centre, on the board's other
/// face, leaves neither a via site beside it: the fewer the better.
const LAND_CLEAR_MM: f64 = 3.0;

/// The board area worth spending to move one pogo off a land.
const CROWDED_MM2: f64 = 200.0;

/// How the sheet's frame maps onto the bed's: the sheet turned
/// `quarter_turns` clockwise (Y down) about its own corner, then moved so
/// that the turned sheet's near corner sits at `offset`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lay {
    pub quarter_turns: u8,
    pub offset: [f64; 2],
    /// The sheet's own width and height.
    pub size: [f64; 2],
}

impl Lay {
    /// A sheet-frame point in the bed's frame.
    pub fn apply(&self, p: [f64; 2]) -> [f64; 2] {
        let [x, y] = turn(p, self.size, self.quarter_turns);
        [x + self.offset[0], y + self.offset[1]]
    }

    /// The turned sheet's width and height.
    fn turned(&self) -> [f64; 2] {
        let [w, h] = self.size;
        if self.quarter_turns.is_multiple_of(2) {
            [w, h]
        } else {
            [h, w]
        }
    }

    /// The sheet's rectangle `[x0, y0, x1, y1]` in the bed's frame.
    pub fn rect(&self) -> [f64; 4] {
        let [w, h] = self.turned();
        let [x, y] = self.offset;
        [x, y, x + w, y + h]
    }

    /// A sheet-frame box in the bed's frame.
    pub fn apply_box(&self, [x0, y0, x1, y1]: [f64; 4]) -> [f64; 4] {
        let (a, b) = (self.apply([x0, y0]), self.apply([x1, y1]));
        [
            a[0].min(b[0]),
            a[1].min(b[1]),
            a[0].max(b[0]),
            a[1].max(b[1]),
        ]
    }
}

/// A point of a `w` × `h` sheet after `quarter_turns`, with the turned
/// sheet's near corner back at the origin.
fn turn([x, y]: [f64; 2], [w, h]: [f64; 2], quarter_turns: u8) -> [f64; 2] {
    match quarter_turns % 4 {
        0 => [x, y],
        1 => [h - y, x],
        2 => [w - x, h - y],
        _ => [y, w - x],
    }
}

/// Whether `panel` is some other sheet than `bed`'s zone.
fn foreign(panel: &Panel, bed: Bed) -> bool {
    bed.envelope().is_some_and(|[x0, y0, x1, y1]| {
        (panel.width - (x1 - x0)).abs() > SHEET_TOL_MM
            || (panel.height - (y1 - y0)).abs() > SHEET_TOL_MM
    })
}

/// Whether `lay` leaves two of `panel`'s tooling holes for the DUT's
/// locating pins ([`crate::shroud::pin_sites`]), with a pogo at each of
/// `contacts` and the shroud the lay and `front_strip` give.
fn located(
    panel: &Panel,
    contacts: &[PanelContact],
    lay: &Lay,
    bed: Bed,
    lands: &[Land],
    front_strip: f64,
) -> bool {
    let holes: Vec<([f64; 2], f64)> = panel
        .tooling()
        .into_iter()
        .map(|(p, dia)| (lay.apply(p), dia))
        .collect();
    let pogos: Vec<[f64; 2]> = contacts
        .iter()
        .map(|contact| lay.apply(contact.xy))
        .collect();
    let (envelope, shrouded) = extent(lay, bed, front_strip);
    let shroud = crate::shroud::grown(shrouded.unwrap_or(envelope), bed);
    crate::shroud::pin_sites(&holes, shroud, bed, &pogos, lands)
}

/// `panel`'s lay over `bed`'s zone, when it takes one. Any sheet but the
/// zone's own does. The zone's own stays where the bed fits it
/// ([`Bed::fit`]) unless its tooling holes there leave no two for the
/// locating pins and a lay does: an A7 sheet's corner holes are on the
/// bed's corner screws until it slides, whichever way round its file
/// holds it. `front_strip` is what [`fit`] will add along the front.
pub fn placed(
    panel: &Panel,
    contacts: &[PanelContact],
    bed: Bed,
    front_strip: f64,
) -> Result<Option<Lay>> {
    if foreign(panel, bed) {
        return lay(panel, contacts, bed, front_strip).map(Some);
    }
    if bed.envelope().is_none() {
        return Ok(None);
    }
    let lands = bed.lands(A7_H, A7_W)?;
    let flush = Lay {
        quarter_turns: 0,
        offset: [0.0, 0.0],
        size: [panel.width, panel.height],
    };
    if located(panel, contacts, &flush, bed, &lands, front_strip) {
        return Ok(None);
    }
    Ok(lay(panel, contacts, bed, front_strip)
        .ok()
        .filter(|lay| located(panel, contacts, lay, bed, &lands, front_strip)))
}

/// Lay `panel`, with its `contacts` in the sheet frame, over `bed`'s
/// zone, for an interposer with `front_strip` mm more along its front.
pub fn lay(panel: &Panel, contacts: &[PanelContact], bed: Bed, front_strip: f64) -> Result<Lay> {
    let Some([ex0, ey0, ex1, ey1]) = bed.envelope() else {
        bail!("the {bed:?} bed has no zone to lay a panel over");
    };
    let size = [panel.width, panel.height];
    let r = crate::pogo::COURTYARD_RADIUS_MM;
    let alignment = bed.alignment();
    let fiducials: Vec<([f64; 2], f64)> = bed
        .fiducials()
        .into_iter()
        .map(|at| (at, 1.0 + r + 0.5))
        .collect();
    let center = [(ex0 + ex1) / 2.0, (ey0 + ey1) / 2.0];
    let lands = bed.lands(A7_H, A7_W)?;
    let um = |d: f64| (d * 1000.0).round() as i64;

    let mut best: Option<((i64, i64, i64, i64), Lay)> = None;
    for quarter_turns in 0..4u8 {
        let pts: Vec<[f64; 2]> = contacts
            .iter()
            .map(|contact| turn(contact.xy, size, quarter_turns))
            .collect();
        let mut lay = Lay {
            quarter_turns,
            offset: [0.0, 0.0],
            size,
        };
        let [w, h] = lay.turned();
        // Along x the sheet covers the zone or sits inside it; along y it
        // ends at the zone's far edge, or slides short of it.
        let (ox0, ox1) = ((ex1 - w).min(ex0), (ex1 - w).max(ex0));
        let (oy0, oy1) = if h >= ey1 - ey0 - SHEET_TOL_MM {
            (ey1 - h - SLIDE_MM, ey1 - h)
        } else {
            (ey0, ey1 - h)
        };
        let steps = |lo: f64, hi: f64| ((hi - lo) / STEP_MM).floor() as i64;
        for i in 0..=steps(ox0, ox1) {
            for j in 0..=steps(oy0, oy1) {
                // From the far edge back, so a flush sheet is tried first.
                lay.offset = [ox0 + i as f64 * STEP_MM, oy1 - j as f64 * STEP_MM];
                let at = |p: [f64; 2]| [p[0] + lay.offset[0], p[1] + lay.offset[1]];
                let fits = pts.iter().all(|&p| {
                    let p = at(p);
                    alignment
                        .iter()
                        .all(|a| distance(p, a.at) >= a.keepout_dia / 2.0 + r)
                        && fiducials.iter().all(|(f, reach)| distance(p, *f) >= *reach)
                });
                if !fits {
                    continue;
                }
                let [x0, y0, x1, y1] = lay.rect();
                let area = (x1.max(ex1) - x0.min(ex0)) * (y1.max(ey1) - y0.min(ey0));
                let middle = {
                    let n = pts.len().max(1) as f64;
                    let sum = pts
                        .iter()
                        .fold([0.0, 0.0], |s, p| [s[0] + p[0], s[1] + p[1]]);
                    at([sum[0] / n, sum[1] / n])
                };
                let crowded = pts
                    .iter()
                    .filter(|&&p| {
                        let p = at(p);
                        (p[0] - ex0 > -LAND_CLEAR_MM && p[0] - ex1 < LAND_CLEAR_MM)
                            && lands.iter().any(|l| distance(p, l.xy) < LAND_CLEAR_MM)
                    })
                    .count() as i64;
                // The sheet's long side along the zone's, for the least
                // overhang; then a small interposer with few pogos over
                // lands, a pogo worth CROWDED_MM2 of board.
                let across = i64::from((w >= h) != (ex1 - ex0 >= ey1 - ey0));
                let unlocated =
                    i64::from(!located(panel, contacts, &lay, bed, &lands, front_strip));
                let score = (
                    unlocated,
                    across,
                    um((area + CROWDED_MM2 * crowded as f64) / 100.0),
                    um(distance(middle, center)),
                );
                if best.as_ref().is_none_or(|(s, _)| score < *s) {
                    best = Some((score, lay));
                }
            }
        }
    }
    let Some((_, lay)) = best else {
        bail!(
            "no way to lay the {} × {} mm panel over the {bed:?} bed keeps every pogo clear of \
             its alignment features and fiducials",
            panel.width,
            panel.height
        );
    };
    Ok(lay)
}

/// What the DUT plate keeps back from the front strip.
const STRIP_GAP_MM: f64 = 0.5;

/// What the interposer of a panel laid by `lay` spans: the sheet and the
/// bed's zone together, with `front_strip` mm more along the front. With
/// a strip, also what of it the fixture's upper shroud covers: the DUT
/// plate stops just short of the strip.
fn extent(lay: &Lay, bed: Bed, front_strip: f64) -> ([f64; 4], Option<[f64; 4]>) {
    let [ex0, ey0, ex1, ey1] = bed.envelope().expect("a laid panel's bed has a zone");
    let [sx0, sy0, sx1, sy1] = lay.rect();
    let [x0, y0, x1, y1] = [
        sx0.min(ex0),
        sy0.min(ey0) - front_strip,
        sx1.max(ex1),
        sy1.max(ey1),
    ];
    let shrouded = (front_strip > 0.0).then_some([x0, y0 + front_strip + STRIP_GAP_MM, x1, y1]);
    ([x0, y0, x1, y1], shrouded)
}

/// The interposer for a panel laid by `lay`: cut to the sheet and the
/// bed's zone together, with `front_strip` mm more along the front. The
/// panel's own holes and fiducials go, as [`Bed::fit`] has it.
pub fn fit(panel: Panel, lay: &Lay, bed: Bed, front_strip: f64) -> Panel {
    let (envelope, shrouded) = extent(lay, bed, front_strip);
    let [x0, y0, x1, y1] = envelope;
    let corners = [[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
    Panel {
        width: A7_H,
        height: A7_W,
        outline: (0..4)
            .map(|i| Outline::Line {
                start: corners[i],
                end: corners[(i + 1) % 4],
            })
            .collect(),
        holes: Vec::new(),
        tile_holes: Vec::new(),
        fids_top: bed.fiducials(),
        fids_bottom: Vec::new(),
        mouse_bites: panel.mouse_bites.iter().map(|&at| lay.apply(at)).collect(),
        envelope: Some(envelope),
        shrouded,
        face_down: panel.face_down,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern::Role;

    const BED: Bed = Bed::SwitchyardRev1;

    /// A sheet with Ø2.1 tooling holes at `holes`.
    fn sheet(width: f64, height: f64, holes: &[[f64; 2]]) -> Panel {
        Panel {
            width,
            height,
            outline: Vec::new(),
            holes: holes.iter().map(|&at| (at, 2.1)).collect(),
            tile_holes: Vec::new(),
            fids_top: Vec::new(),
            fids_bottom: Vec::new(),
            mouse_bites: Vec::new(),
            envelope: None,
            shrouded: None,
            face_down: false,
        }
    }

    fn contacts(at: &[[f64; 2]]) -> Vec<PanelContact> {
        at.iter()
            .map(|&xy| PanelContact {
                board: 0,
                refdes: "TP1".into(),
                path: String::new(),
                role: Role::Ls,
                ict: "ls".into(),
                xy,
            })
            .collect()
    }

    /// Whether `lay` leaves `panel` two holes for its locating pins.
    fn pinned(panel: &Panel, contacts: &[PanelContact], lay: &Lay) -> bool {
        let lands = BED.lands(A7_H, A7_W).expect("lands");
        located(panel, contacts, lay, BED, &lands, 0.0)
    }

    /// An A7 sheet as the panelizer makes it: portrait, with a tooling
    /// hole 3 mm in from each corner. Laid flush over Switchyard's zone,
    /// every hole is on one of the bed's corner screws, 3.2 mm in.
    #[test]
    fn a_sheet_slides_until_two_tooling_holes_clear_the_screws() {
        let panel = sheet(
            74.0,
            105.0,
            &[[3.0, 3.0], [71.0, 3.0], [3.0, 102.0], [71.0, 102.0]],
        );
        let contacts = contacts(&[[20.0, 40.0]]);
        let lay = lay(&panel, &contacts, BED, 0.0).expect("a lay");
        assert!(pinned(&panel, &contacts, &lay), "{lay:?}");
        // The least slide that does it, in the search's half-millimetre
        // steps: 5.25 mm from a screw's centre is what a pin needs.
        assert_eq!(lay.offset, [0.0, -5.5]);
        let flush = Lay {
            offset: [0.0, 0.0],
            ..lay
        };
        assert!(!pinned(&panel, &contacts, &flush));
    }

    /// The zone's own sheet, as a file may hold an A7: landscape. With a
    /// tooling hole 3 mm in from each corner it slides as the panelizer's
    /// portrait A7 does; with holes clear of the screws, or with none that
    /// a slide could clear, it stays where the bed fits it.
    #[test]
    fn the_zones_own_sheet_slides_only_to_be_located() {
        let contacts = contacts(&[[40.0, 54.0]]);
        let placed = |height: f64, holes: &[[f64; 2]]| {
            placed(&sheet(105.0, height, holes), &contacts, BED, 0.0).expect("no error")
        };

        let corners = |height: f64| {
            let far = height - 3.0;
            [[3.0, 3.0], [102.0, 3.0], [3.0, far], [102.0, far]]
        };
        let lay = placed(74.0, &corners(74.0)).expect("a lay");
        assert_eq!(lay.quarter_turns % 2, 0, "{lay:?}");
        assert_eq!(lay.offset, [0.0, -5.5]);
        assert_eq!(placed(74.0, &[[3.0, 55.0], [102.0, 55.0]]), None);
        assert_eq!(placed(74.0, &[]), None);

        // A sheet a hair under the zone's height is still the zone's, and
        // slides the same way: it is not turned on end to find room.
        let panel = sheet(105.0, 73.95, &corners(73.95));
        let lay = placed(73.95, &corners(73.95)).expect("a lay");
        assert_eq!(lay.quarter_turns % 2, 0, "{lay:?}");
        assert!(lay.offset[1] > -6.0, "{lay:?}");
        assert!(pinned(&panel, &contacts, &lay), "{lay:?}");
    }

    /// The least slide that takes a hole off a corner screw, 5.5 mm, puts
    /// this sheet's other hole over one of the bed's lands, where a pin's
    /// relief through the interposer cannot go. The lay slides on until
    /// both holes are clear.
    #[test]
    fn a_lay_keeps_locating_holes_off_the_beds_lands() {
        let panel = sheet(105.0, 74.0, &[[3.0, 71.0], [40.5333, 51.0]]);
        let contacts = contacts(&[[38.5, 54.0]]);
        let short = Lay {
            quarter_turns: 0,
            offset: [0.0, -5.5],
            size: [105.0, 74.0],
        };
        assert!(!pinned(&panel, &contacts, &short));
        let lay = placed(&panel, &contacts, BED, 0.0)
            .expect("no error")
            .expect("a lay");
        assert!(pinned(&panel, &contacts, &lay), "{lay:?}");
    }

    /// Holes 1.75 mm from the sheet's front edge are too near the shroud's
    /// edge for a pin once the sheet slides out past the zone's front,
    /// where the shroud ends with the sheet. Turned half round they are
    /// at the back, inside the zone, and take the pins.
    #[test]
    fn a_lay_keeps_locating_holes_inside_the_shroud() {
        let panel = sheet(105.0, 73.95, &[[3.0, 1.75], [102.0, 1.75]]);
        let contacts = contacts(&[[40.0, 54.0]]);
        let forward = Lay {
            quarter_turns: 0,
            offset: [0.0, -3.95],
            size: [105.0, 73.95],
        };
        assert!(!pinned(&panel, &contacts, &forward));
        let lay = placed(&panel, &contacts, BED, 0.0)
            .expect("no error")
            .expect("a lay");
        assert_eq!(lay.quarter_turns, 2, "{lay:?}");
        assert!(pinned(&panel, &contacts, &lay), "{lay:?}");
    }

    /// A sheet a millimetre short of A7 has the fixture connector plate's
    /// corner holes beside its own, a millimetre off. Those are not holes
    /// in the panel: the two a lay leaves clear are the panel's.
    #[test]
    fn a_lay_counts_only_holes_the_panel_has() {
        let plate = [[71.0, 102.0], [3.0, 102.0]];
        let own = [[3.0, 3.0], [71.0, 3.0], [3.0, 101.0], [71.0, 101.0]];
        let mut panel = sheet(74.0, 104.0, &[own.as_slice(), &plate].concat());
        panel.tile_holes = plate.to_vec();
        let contacts = contacts(&[[18.5, 52.0], [55.5, 52.0]]);
        let lay = lay(&panel, &contacts, BED, 0.0).expect("a lay");
        assert!(
            pinned(&sheet(74.0, 104.0, &own), &contacts, &lay),
            "{lay:?}"
        );
    }

    #[test]
    fn a_turned_sheet_keeps_its_corner_at_the_offset() {
        let lay = Lay {
            quarter_turns: 1,
            offset: [-10.0, 5.0],
            size: [148.0, 210.0],
        };
        // The sheet's far-left corner turns to the near-left one.
        assert_eq!(lay.apply([0.0, 210.0]), [-10.0, 5.0]);
        assert_eq!(lay.apply([148.0, 0.0]), [200.0, 153.0]);
        assert_eq!(lay.rect(), [-10.0, 5.0, 200.0, 153.0]);
        for quarter_turns in 0..4 {
            let lay = Lay {
                quarter_turns,
                ..lay
            };
            let [x0, y0, x1, y1] = lay.rect();
            for corner in [[0.0, 0.0], [148.0, 0.0], [148.0, 210.0], [0.0, 210.0]] {
                let [x, y] = lay.apply(corner);
                assert!((x == x0 || x == x1) && (y == y0 || y == y1));
            }
        }
    }
}
