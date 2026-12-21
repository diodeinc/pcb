//! The fixture plan: which boards one insertion tests, and which mate
//! land carries which contact. [`plan`] is a pure function of the
//! contact list and the constellation — same inputs, same plan, no IO.
//!
//! **Slots** are the supply side, derived from the constellation by
//! connector block. A USB block yields one `Pair` slot (its DP+DM
//! lands, unsplittable); a PWR block yields one `VtBank` slot (its two
//! Vt lands) and one `Vusb` unit slot; each low-speed land is its own
//! `Ls` unit slot. Detect and ground lands are not slots. S13 therefore
//! supplies 8 pair, 8 bank, 8 vusb, and 48 LS slots.
//!
//! **Demands** are the ask side, built per board instance from its
//! contacts: `usb_dp`+`usb_dm` pair up into one `Pair` demand (an
//! unpaired polarity pad degrades to a plain LS demand); `vtarget` pads
//! chunk into `VtBank` demands of up to two; `vusb` and low-speed
//! contacts are unit demands; `gnd` is never a demand — it rides the
//! bottom pour. A panel repeats one board design, so board 0's demand
//! counts are every board's, and the number of testable boards per
//! insertion is `min(slot count ÷ per-board count)` over the kinds.
//! When the panel packs more boards than that, the tested subset is
//! spread evenly across the sheet — a clumped prefix concentrates every
//! net far from half the perimeter and routes badly. A board whose
//! contact would put a pogo pad inside a fixed-feature keep-out (the A7
//! tile's corner tooling can sit under the board field on large sheets),
//! or outside the bed's envelope, is not selectable.
//!
//! **Assignment** runs per kind: demands and slots of one kind form a
//! square cost matrix (cost = centroid distance, dummy zero-cost rows
//! filling unused slots) solved exactly by the Hungarian algorithm, so
//! each kind's total wire length is minimal. Within a matched slot,
//! pair members take the land of their own polarity and bank members
//! take lands in order. `analog` contacts ride S13's generic LS lands.
//!
//! The **Switchyard** bed instead gives each tested board whole per-DUT
//! cells: as many as its signal contacts (USB, digital, analog) need
//! against one cell's lanes, so a wide board halves (or worse) the
//! boards one insertion tests. Board copies are matched to cells by the
//! same Hungarian solve over centroid distances. A board's VTarget
//! contacts land in one of its cells, its VLogic contacts in one, and
//! its SWD pair on one cell's S0 and S1 — each group on the cell its
//! lands are cheapest to reach from ([`CellUse::Split`]), or all three
//! on one primary cell ([`CellUse::Primary`]). A DUT's VTarget or VUSB
//! pads are one DUT net, and binding them to two cells would tie two
//! tester supplies together. Each USB pair (a DP and
//! its nearest DM) stays inside one cell. So do digital lines that work
//! together, so one tester controller runs the whole interface: NRST and
//! SWO beside the SWD pair, and each bus — test points whose names share
//! a stem, as `TP_UART_TX` and `TP_UART_RX` do — on the cell whose free
//! lanes are nearest. A bus wider than a cell is cut into cell-sized
//! runs, and one no cell can hold whole is matched line by line. Every
//! contact takes a land of
//! its own role — digital roles never reach the analog-only lands — and
//! a contact with no free land of its role is dropped, not failed. A
//! cell's VTarget lands are one bed net, so a board's VTarget contacts
//! and lands form one net, `B{board}.VTARGET`.
//!
//! Every binding gets a stable net name, `B{board}.{path}`.
//!
//! With sharing on, Switchyard's cells each take several boards as a bus
//! instead ([`crate::mux`]).

use anyhow::{Result, bail};

use crate::bed::Bed;
use crate::check::{Code, Finding, Refused};
use crate::contacts::{MIN_POGO_PITCH_MM, PanelContact};
use crate::geom::distance;
use crate::mux::Share;
use crate::pattern::{Land, Role};

/// One assignment row: a contact bound to a land under a net name.
#[derive(Debug, Clone)]
pub struct Binding {
    /// Index into the plan's `contacts`.
    pub contact: usize,
    /// Index into the constellation's lands; `None` for `gnd` contacts,
    /// which the pour carries.
    pub land: Option<usize>,
    pub net: String,
}

/// The computed fixture plan for one panel.
#[derive(Debug)]
pub struct Plan {
    pub boards_total: u32,
    /// Board instance indices one fixture insertion tests.
    pub tested: Vec<u32>,
    /// Per tested board, the bed cells it spans, the cheapest for its
    /// supplies and SWD together first; empty on
    /// beds without cells.
    pub cells: Vec<Vec<u32>>,
    pub contacts: Vec<PanelContact>,
    pub bindings: Vec<Binding>,
    /// Contacts of tested boards that found no land (indices into
    /// `contacts`).
    pub dropped: Vec<usize>,
    /// Lands bound to a net with no contact of their own: every VTarget
    /// land of a block one of the board's VTarget contacts uses, so the
    /// board draws its current through all of them in parallel
    /// ([`parallel_vtarget`]). (land index, net name).
    pub paralleled: Vec<(usize, String)>,
    /// The buses and reset groups, when boards share cells
    /// ([`crate::mux`]).
    pub mux: Option<crate::mux::Mux>,
}

/// Where a board spanning several Switchyard cells lands its supplies
/// and SWD.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CellUse {
    /// VTarget, VLogic and the SWD pair each on whichever of the board's
    /// cells is cheapest for that group alone.
    #[default]
    Split,
    /// All three on one primary cell, the cheapest for them together.
    Primary,
}

/// The contacts that move as one when choosing a board's cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    Vtarget,
    Vusb,
    Swd,
}

/// Slot kinds a demand can occupy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Pair,
    VtBank,
    Vusb,
    Ls,
}

/// A slot: one or two lands acting as a unit, with a centroid for costs.
struct Slot {
    kind: Kind,
    lands: Vec<usize>,
    at: [f64; 2],
}

/// A demand: one or two contacts of one board needing a slot of `kind`.
struct DemandRow {
    kind: Kind,
    contacts: Vec<usize>,
    at: [f64; 2],
}

/// The contacts whose pogo would sit over one of the bed's dowels or
/// screws, one finding per contact and feature. No interposer can be
/// built with one.
pub(crate) fn blocked(contacts: &[PanelContact], bed: Bed) -> Vec<Finding> {
    let pogo = crate::pogo::COURTYARD_RADIUS_MM;
    let alignment = bed.alignment();
    contacts
        .iter()
        .flat_map(|contact| {
            alignment.iter().filter_map(move |feature| {
                let reach = feature.keepout_dia / 2.0 + pogo;
                let gap = distance(contact.xy, feature.at);
                (gap < reach).then(|| {
                    Finding::new(
                        Code::BedKeepout,
                        format!(
                            "{} is {gap:.2} mm from the bed's {} {} hole at ({:.2}, {:.2}); its \
                             pogo needs {reach:.2} mm",
                            placed(contact),
                            feature.name,
                            if feature.clamps { "screw" } else { "alignment" },
                            feature.at[0],
                            feature.at[1],
                        ),
                    )
                    .on([contact.refdes.as_str()])
                    .board(contact.board)
                })
            })
        })
        .collect()
}

/// The contacts whose pogo would sit in one of `keepouts`, the
/// interposer's fixed-feature disks (center, radius), or with its
/// courtyard past `envelope`, one finding per contact. Each one's board
/// goes untested.
pub(crate) fn obstructed(
    contacts: &[PanelContact],
    keepouts: &[([f64; 2], f64)],
    envelope: Option<[f64; 4]>,
) -> Vec<Finding> {
    let pogo = crate::pogo::COURTYARD_RADIUS_MM;
    contacts
        .iter()
        .filter_map(|contact| {
            let [x, y] = contact.xy;
            let why = match envelope {
                Some([x0, y0, x1, y1])
                    if x - pogo < x0 || x + pogo > x1 || y - pogo < y0 || y + pogo > y1 =>
                {
                    format!(
                        "does not keep its pogo's {pogo:.1} mm inside the bed's envelope, x \
                         {x0:.1}–{x1:.1} and y {y0:.1}–{y1:.1} mm"
                    )
                }
                _ => {
                    let (center, radius) = keepouts
                        .iter()
                        .find(|(center, radius)| distance(contact.xy, *center) < *radius)?;
                    format!(
                        "is {:.2} mm from the interposer's tooling hole or fiducial at ({:.2}, \
                         {:.2}); its pogo needs {radius:.2} mm",
                        distance(contact.xy, *center),
                        center[0],
                        center[1],
                    )
                }
            };
            Some(
                Finding::new(
                    Code::Obstructed,
                    format!("{} {why}; its board goes untested", placed(contact)),
                )
                .on([contact.refdes.as_str()])
                .board(contact.board),
            )
        })
        .collect()
}

/// The pogos of different boards that crowd each other across the gap
/// between the boards: under [`MIN_POGO_PITCH_MM`], centre to centre, on
/// the sheet. Both are fitted all the same. Within a board
/// [`crate::contacts::audit`] has said so, once for every copy.
pub(crate) fn crowded(plan: &Plan) -> Vec<Finding> {
    let pogos: Vec<&PanelContact> = plan
        .bindings
        .iter()
        .map(|binding| &plan.contacts[binding.contact])
        .collect();
    let mut findings = Vec::new();
    for (i, a) in pogos.iter().enumerate() {
        for b in &pogos[i + 1..] {
            let pitch = distance(a.xy, b.xy);
            if a.board != b.board && pitch < MIN_POGO_PITCH_MM - 1e-6 {
                findings.push(
                    Finding::new(
                        Code::Pitch,
                        format!(
                            "{} and {} are {pitch:.2} mm apart, under the \
                             {MIN_POGO_PITCH_MM:.1} mm pogo pitch; both are probed, and their \
                             pogos crowd each other",
                            placed(a),
                            placed(b)
                        ),
                    )
                    .on([a.refdes.as_str(), b.refdes.as_str()]),
                );
            }
        }
    }
    findings
}

/// A contact, by its board, designator, path and place on the sheet.
fn placed(contact: &PanelContact) -> String {
    format!(
        "board {} {} ({}) at ({:.2}, {:.2})",
        contact.board, contact.refdes, contact.path, contact.xy[0], contact.xy[1],
    )
}

/// Compute the plan for a panel's contacts against a bed's lands.
/// `keepouts` are fixed-feature disks (center, radius) a pogo pad must
/// stay out of.
pub fn plan(
    contacts: Vec<PanelContact>,
    lands: &[Land],
    keepouts: &[([f64; 2], f64)],
    envelope: Option<[f64; 4]>,
    bed: Bed,
    cell_use: CellUse,
    share: Share,
) -> Result<Plan> {
    if contacts.is_empty() {
        bail!("panel has no ICT contacts; mark test points with the TestPoint `ict` config");
    }
    // A pogo over the bed's dowels or screws cannot be built at all, on
    // any board instance: fail rather than leave the board untested.
    let blocked = blocked(&contacts, bed);
    if !blocked.is_empty() {
        return Err(Refused {
            summary: Some(format!(
                "{} contact{} would put a pogo in a bed alignment or screw keep-out:",
                blocked.len(),
                if blocked.len() == 1 { "" } else { "s" },
            )),
            findings: blocked,
        }
        .into());
    }
    let boards_total = contacts.iter().map(|c| c.board).max().unwrap_or(0) + 1;
    let obstructed = obstructed(&contacts, keepouts, envelope);
    let valid: Vec<u32> = (0..boards_total)
        .filter(|&board| {
            obstructed
                .iter()
                .all(|finding| finding.board != Some(board))
        })
        .collect();
    if valid.is_empty() {
        bail!(
            "every board instance has a contact inside a fixed-feature keep-out or outside the \
             bed's envelope"
        );
    }

    let (tested, cells, mut bindings, dropped, mux) = match (bed, share) {
        (Bed::S13, Share::None) => {
            let (tested, bindings, dropped) = by_kind(&contacts, lands, &valid)?;
            (tested, Vec::new(), bindings, dropped, None)
        }
        (Bed::S13, _) => bail!("the S13 bed has no cells for boards to share"),
        (Bed::SwitchyardRev1, Share::None) => {
            let (tested, cells, bindings, dropped) = by_cell(&contacts, lands, &valid, cell_use);
            (tested, cells, bindings, dropped, None)
        }
        (Bed::SwitchyardRev1, Share::Bed) => {
            let (tested, cells, bindings, dropped, mux) =
                crate::mux::by_bus(&contacts, lands, &valid)?;
            (tested, cells, bindings, dropped, Some(mux))
        }
        (Bed::SwitchyardRev1, Share::Probe(count)) => {
            let (tested, cells, bindings, dropped, mux) =
                crate::mux::by_probe(&contacts, lands, &valid, count)?;
            (tested, cells, bindings, dropped, Some(mux))
        }
    };
    for (index, contact) in contacts.iter().enumerate() {
        if contact.role == Role::Gnd && tested.contains(&contact.board) {
            bindings.push(Binding {
                contact: index,
                land: None,
                net: "GND".into(),
            });
        }
    }
    bindings.sort_by_key(|binding| binding.contact);
    let paralleled = parallel_vtarget(&contacts, &bindings, lands);

    Ok(Plan {
        boards_total,
        tested,
        cells,
        contacts,
        bindings,
        dropped,
        paralleled,
        mux,
    })
}

/// The VTarget lands no contact took, in each block where one did, bound
/// to that land's net. A block's VTarget lands are one supply on the bed
/// (a Switchyard cell's two VT pogos, an S13 PWR bank), so a board with a
/// single VTarget test point still feeds through both pogos.
fn parallel_vtarget(
    contacts: &[PanelContact],
    bindings: &[Binding],
    lands: &[Land],
) -> Vec<(usize, String)> {
    let mut used: Vec<(u32, &str)> = Vec::new();
    for binding in bindings {
        if contacts[binding.contact].role != Role::Vtarget {
            continue;
        }
        if let Some(land) = binding.land
            && !used.iter().any(|&(block, _)| block == lands[land].block)
        {
            used.push((lands[land].block, binding.net.as_str()));
        }
    }
    let bound: Vec<usize> = bindings.iter().filter_map(|binding| binding.land).collect();
    (0..lands.len())
        .filter(|&land| lands[land].role == Role::Vtarget && !bound.contains(&land))
        .filter_map(|land| {
            used.iter()
                .find(|&&(block, _)| block == lands[land].block)
                .map(|&(_, net)| (land, net.to_string()))
        })
        .collect()
}

/// `testable` of the valid boards, spread evenly across the sheet.
fn spread(valid: &[u32], testable: usize) -> Vec<u32> {
    (0..testable)
        .map(|i| valid[i * valid.len() / testable])
        .collect()
}

/// S13: slots and demands matched per kind across the whole
/// constellation. Returns the tested boards and their non-GND bindings.
fn by_kind(
    contacts: &[PanelContact],
    lands: &[Land],
    valid: &[u32],
) -> Result<(Vec<u32>, Vec<Binding>, Vec<usize>)> {
    let slots = derive_slots(lands);
    let capacity = |kind: Kind| slots.iter().filter(|slot| slot.kind == kind).count();

    let per_board = board_demands(contacts, 0);
    let mut testable = valid.len();
    for kind in [Kind::Pair, Kind::VtBank, Kind::Vusb, Kind::Ls] {
        let need = per_board
            .iter()
            .filter(|demand| demand.kind == kind)
            .count();
        if need > 0 {
            let cap = capacity(kind);
            if cap < need {
                bail!(
                    "one board needs {need} {kind:?} slots but the constellation has {cap}; \
                     the panel is untestable"
                );
            }
            testable = testable.min(cap / need);
        }
    }
    let tested = spread(valid, testable);

    let mut demands: Vec<DemandRow> = Vec::new();
    for &board in &tested {
        demands.extend(board_demands(contacts, board));
    }
    let mut bindings: Vec<Binding> = Vec::new();
    for kind in [Kind::Pair, Kind::VtBank, Kind::Vusb, Kind::Ls] {
        let kind_demands: Vec<&DemandRow> = demands.iter().filter(|d| d.kind == kind).collect();
        let kind_slots: Vec<&Slot> = slots.iter().filter(|s| s.kind == kind).collect();
        if kind_demands.is_empty() {
            continue;
        }
        let n = kind_slots.len();
        let cost: Vec<Vec<i64>> = (0..n)
            .map(|i| {
                (0..n)
                    .map(|j| match kind_demands.get(i) {
                        Some(demand) => cost_of(demand.at, kind_slots[j].at),
                        None => 0,
                    })
                    .collect()
            })
            .collect();
        let matching = hungarian(&cost);
        for (i, demand) in kind_demands.iter().enumerate() {
            let slot = kind_slots[matching[i].expect("square matching is total")];
            for (member, contact_index) in demand.contacts.iter().enumerate() {
                let contact = &contacts[*contact_index];
                bindings.push(Binding {
                    contact: *contact_index,
                    land: Some(land_for(contact.role, member, slot, lands)),
                    net: net_name(contact),
                });
            }
        }
    }
    Ok((tested, bindings, Vec::new()))
}

/// Switchyard: each tested board takes `span` whole cells (blocks with
/// Vtarget lands), as many as its signal contacts need, board copies
/// matched to cells by centroid distance. Each supply reaches one cell's
/// supply lands only, so the DUT never ties two cells' supplies
/// together, and SWCLK and SWDIO take one cell's S0 and S1; `cell_use`
/// picks those cells ([`CellUse`]). A USB pair stays inside one cell.
/// Every contact takes a land of its own role; a contact whose role has
/// no free land left is dropped. Returns the tested boards, their cells
/// (cheapest for the supplies and SWD together first), their non-GND
/// bindings, and the dropped contacts.
fn by_cell(
    contacts: &[PanelContact],
    lands: &[Land],
    valid: &[u32],
    cell_use: CellUse,
) -> (Vec<u32>, Vec<Vec<u32>>, Vec<Binding>, Vec<usize>) {
    let bed = Cells::new(contacts, lands);
    let span = bed.span(valid.first().copied());
    let tested = spread(valid, (bed.cells.len() / span).min(valid.len()));

    // One row per board copy; zero-cost dummies square the matrix.
    let rows: Vec<u32> = tested
        .iter()
        .flat_map(|&board| std::iter::repeat_n(board, span))
        .collect();
    let columns: Vec<usize> = (0..bed.cells.len()).collect();
    let matched = assign(&columns, &columns, |row, j| {
        rows.get(row)
            .map_or(0, |&board| cost_of(bed.board_at(board), bed.cell_at(j)))
    });

    let mut board_cells = Vec::new();
    let mut bindings = Vec::new();
    let mut dropped = Vec::new();
    for (i, &board) in tested.iter().enumerate() {
        let own: Vec<usize> = (i * span..(i + 1) * span)
            .map(|row| matched[row].expect("square matching is total"))
            .collect();
        let mut binder = Binder::new(&bed, board, &mut bindings);
        let homes = binder.homes(own, cell_use);
        binder.free_lands(&homes);
        binder.swd(homes.swd);
        binder.usb(&homes.own);
        binder.lane_groups(&homes.own, homes.swd);
        dropped.extend(binder.by_role());
        board_cells.push(homes.own);
    }
    dropped.sort_unstable();
    (tested, board_cells, bindings, dropped)
}

/// Matches each of `rows` to a distinct one of `columns` at least total
/// `cost`, squaring the matrix with zero-cost dummies: each row's column,
/// or `None` where a row drew a dummy.
pub(crate) fn assign<R: Copy, C: Copy>(
    rows: &[R],
    columns: &[C],
    cost: impl Fn(R, C) -> i64,
) -> Vec<Option<C>> {
    let m = rows.len().max(columns.len());
    let matrix: Vec<Vec<i64>> = (0..m)
        .map(|i| {
            (0..m)
                .map(|j| match (rows.get(i), columns.get(j)) {
                    (Some(&row), Some(&column)) => cost(row, column),
                    _ => 0,
                })
                .collect()
        })
        .collect();
    let matching = hungarian(&matrix);
    (0..rows.len())
        .map(|i| {
            columns
                .get(matching[i].expect("square matching is total"))
                .copied()
        })
        .collect()
}

/// The Switchyard bed's cells and the panel's contacts on them.
pub(crate) struct Cells<'a> {
    contacts: &'a [PanelContact],
    lands: &'a [Land],
    /// Cell (block) ids, ascending; indexed by `j` below.
    pub(crate) cells: Vec<u32>,
}

/// Where one board's anchor groups land, and its cells.
struct Homes {
    /// The board's cells, cheapest for every group together first.
    own: Vec<u32>,
    vtarget: u32,
    vusb: u32,
    swd: u32,
}

impl<'a> Cells<'a> {
    pub(crate) fn new(contacts: &'a [PanelContact], lands: &'a [Land]) -> Self {
        let mut cells: Vec<u32> = lands
            .iter()
            .filter(|land| land.role == Role::Vtarget)
            .map(|land| land.block)
            .collect();
        cells.sort_unstable();
        cells.dedup();
        Self {
            contacts,
            lands,
            cells,
        }
    }

    pub(crate) fn cell_lands(&self, cell: u32) -> Vec<usize> {
        (0..self.lands.len())
            .filter(|&i| self.lands[i].block == cell)
            .collect()
    }

    pub(crate) fn board_contacts(&self, board: u32) -> Vec<usize> {
        (0..self.contacts.len())
            .filter(|&i| self.contacts[i].board == board)
            .collect()
    }

    pub(crate) fn board_at(&self, board: u32) -> [f64; 2] {
        centroid(
            self.board_contacts(board)
                .iter()
                .map(|&c| self.contacts[c].xy),
        )
    }

    pub(crate) fn cell_at(&self, j: usize) -> [f64; 2] {
        centroid(
            self.cell_lands(self.cells[j])
                .iter()
                .map(|&i| self.lands[i].xy),
        )
    }

    /// Cells per board. The cells are alike and the boards one design, so
    /// one board's signal counts against one cell's lanes size every
    /// board's span.
    fn span(&self, board: Option<u32>) -> usize {
        let (Some(board), Some(&cell)) = (board, self.cells.first()) else {
            return 1;
        };
        let lanes = self.cell_lands(cell);
        [Role::UsbDp, Role::UsbDm, Role::Ls, Role::Analog]
            .into_iter()
            .map(|role| {
                let need = self
                    .board_contacts(board)
                    .iter()
                    .filter(|&&c| self.contacts[c].role == role)
                    .count();
                let cap = lanes
                    .iter()
                    .filter(|&&l| self.lands[l].role == role)
                    .count();
                if cap == 0 { 1 } else { need.div_ceil(cap) }
            })
            .max()
            .unwrap_or(1)
            .clamp(1, self.cells.len())
    }

    /// What reaching cell `j`'s own lands costs the anchor group `group`
    /// of the contacts `mine`, in the group's track copper: VTarget to the
    /// middle of the cell's VTarget lands (it feeds both) in the wide power
    /// track, VLogic to the VL land, SWCLK and SWDIO to S0 and S1.
    fn group_cost(&self, mine: &[usize], j: usize, group: Group) -> i64 {
        let at = |pick: &dyn Fn(&Land) -> bool| -> Option<[f64; 2]> {
            let points: Vec<[f64; 2]> = self
                .cell_lands(self.cells[j])
                .into_iter()
                .filter(|&l| pick(&self.lands[l]))
                .map(|l| self.lands[l].xy)
                .collect();
            (!points.is_empty()).then(|| centroid(points.into_iter()))
        };
        mine.iter()
            .filter_map(|&c| {
                let contact = &self.contacts[c];
                let (target, weight) = match (group, contact.role, contact.ict.as_str()) {
                    (Group::Vtarget, Role::Vtarget, _) => {
                        (at(&|l| l.role == Role::Vtarget), VTARGET_WEIGHT)
                    }
                    (Group::Vusb, Role::Vusb, _) => (at(&|l| l.role == Role::Vusb), 1.0),
                    (Group::Swd, _, "swclk") => (at(&|l| l.label == "S0"), 1.0),
                    (Group::Swd, _, "swdio") => (at(&|l| l.label == "S1"), 1.0),
                    _ => return None,
                };
                target.map(|t| (weight * cost_of(contact.xy, t) as f64) as i64)
            })
            .sum()
    }
}

/// Binds one tested board's non-GND contacts to its cells' lands.
struct Binder<'a, 'b> {
    bed: &'b Cells<'a>,
    board: u32,
    /// The board's contacts still unbound.
    mine: Vec<usize>,
    /// Its cells' lands still free.
    free: Vec<usize>,
    bindings: &'b mut Vec<Binding>,
}

impl<'a, 'b> Binder<'a, 'b> {
    fn new(bed: &'b Cells<'a>, board: u32, bindings: &'b mut Vec<Binding>) -> Self {
        let mine = bed
            .board_contacts(board)
            .into_iter()
            .filter(|&c| bed.contacts[c].role != Role::Gnd)
            .collect();
        Self {
            bed,
            board,
            mine,
            free: Vec::new(),
            bindings,
        }
    }

    /// The board's cells `own` (indices into the bed's cells) in order, and
    /// each anchor group's: with a primary cell every group takes the
    /// cheapest cell for all of them together; split, each group takes its
    /// own cheapest.
    fn homes(&self, mut own: Vec<usize>, cell_use: CellUse) -> Homes {
        let bed = self.bed;
        let groups = [Group::Vtarget, Group::Vusb, Group::Swd];
        let all_cost = |j: usize| {
            groups
                .iter()
                .map(|&g| bed.group_cost(&self.mine, j, g))
                .sum::<i64>()
        };
        let board_at = bed.board_at(self.board);
        own.sort_by_key(|&j| (all_cost(j), cost_of(board_at, bed.cell_at(j)), bed.cells[j]));
        let home = |group: Group| -> u32 {
            if cell_use == CellUse::Primary {
                return bed.cells[own[0]];
            }
            let best = own
                .iter()
                .copied()
                .min_by_key(|&j| {
                    (
                        bed.group_cost(&self.mine, j, group),
                        all_cost(j),
                        bed.cells[j],
                    )
                })
                .expect("a board has a cell");
            bed.cells[best]
        };
        let [vtarget, vusb, swd] = groups.map(home);
        Homes {
            own: own.into_iter().map(|j| bed.cells[j]).collect(),
            vtarget,
            vusb,
            swd,
        }
    }

    /// The board's free lands. Its supplies are one DUT net each: they
    /// reach one cell's supply lands only, so no two tester supplies are
    /// tied together.
    fn free_lands(&mut self, homes: &Homes) {
        let lands = self.bed.lands;
        self.free = homes
            .own
            .iter()
            .flat_map(|&cell| self.bed.cell_lands(cell))
            .filter(|&l| match lands[l].role {
                Role::Vtarget => lands[l].block == homes.vtarget,
                Role::Vusb => lands[l].block == homes.vusb,
                _ => true,
            })
            .collect();
    }

    /// Bind `contact` to `land`, taking both. The cell's VTarget lands are
    /// one bed net, so the board's VTarget contacts share one interposer
    /// net too: any pogo can feed any land, and the board's current splits
    /// over every path.
    fn bind(&mut self, contact: usize, land: usize) {
        take(&mut self.mine, contact);
        take(&mut self.free, land);
        let net = match self.bed.contacts[contact].role {
            Role::Vtarget => format!("B{}.VTARGET", self.board),
            _ => net_name(&self.bed.contacts[contact]),
        };
        self.bindings.push(Binding {
            contact,
            land: Some(land),
            net,
        });
    }

    /// SWCLK and SWDIO on the SWD cell's S0 and S1.
    fn swd(&mut self, swd_home: u32) {
        let (contacts, lands) = (self.bed.contacts, self.bed.lands);
        for (ict, label) in [("swclk", "S0"), ("swdio", "S1")] {
            let contact = self.mine.iter().copied().find(|&c| contacts[c].ict == ict);
            let land = self
                .free
                .iter()
                .copied()
                .find(|&l| lands[l].block == swd_home && lands[l].label == label);
            if let (Some(contact), Some(land)) = (contact, land) {
                self.bind(contact, land);
            }
        }
    }

    /// USB pairs, each DP with its nearest DM, matched whole to cells.
    fn usb(&mut self, own: &[u32]) {
        let (contacts, lands) = (self.bed.contacts, self.bed.lands);
        let mut dms: Vec<usize> = self.with_role(Role::UsbDm);
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        for dp in self.with_role(Role::UsbDp) {
            if let Some(dm) = dms
                .iter()
                .copied()
                .min_by_key(|&dm| cost_of(contacts[dp].xy, contacts[dm].xy))
            {
                take(&mut dms, dm);
                pairs.push((dp, dm));
            }
        }
        let ports: Vec<(usize, usize)> = own
            .iter()
            .filter_map(|&cell| {
                let find = |role: Role| {
                    self.free
                        .iter()
                        .copied()
                        .find(|&l| lands[l].block == cell && lands[l].role == role)
                };
                Some((find(Role::UsbDp)?, find(Role::UsbDm)?))
            })
            .collect();
        if pairs.is_empty() || ports.is_empty() {
            return;
        }
        let matched = assign(&pairs, &ports, |(dp, dm), (p, q)| {
            cost_of(contacts[dp].xy, lands[p].xy) + cost_of(contacts[dm].xy, lands[q].xy)
        });
        for (&(dp, dm), port) in pairs.iter().zip(matched) {
            if let Some((p, q)) = port {
                self.bind(dp, p);
                self.bind(dm, q);
            }
        }
    }

    /// Digital lines that work together stay on one cell, so one tester
    /// controller runs the whole interface: the debug lines beside SWCLK
    /// and SWDIO first, then the buses, widest first. Each takes the cell
    /// whose free lanes are cheapest to reach; a bus with no cell left to
    /// hold it whole falls through to [`Self::by_role`].
    fn lane_groups(&mut self, own: &[u32], swd_home: u32) {
        let contacts = self.bed.contacts;
        let lanes = own
            .iter()
            .map(|&cell| self.lanes(cell).len())
            .max()
            .unwrap_or(0);
        let ls = self.with_role(Role::Ls);
        let (debug, rest): (Vec<usize>, Vec<usize>) =
            ls.into_iter().partition(|&c| is_debug(&contacts[c].ict));
        let mut groups: Vec<(Option<u32>, Vec<usize>)> = Vec::new();
        if !debug.is_empty() {
            groups.push((Some(swd_home), debug));
        }
        let mut buses = buses(contacts, rest.into_iter(), lanes);
        buses.sort_by_key(|bus| std::cmp::Reverse(bus.len()));
        groups.extend(buses.into_iter().map(|bus| (None, bus)));
        for (pinned, group) in groups {
            let best = pinned.and_then(|cell| self.fit(&group, cell)).or_else(|| {
                own.iter()
                    .filter_map(|&cell| self.fit(&group, cell).map(|fit| (fit, cell)))
                    .min_by_key(|&((total, _), cell)| (total, cell))
                    .map(|(fit, _)| fit)
            });
            if let Some((_, pairs)) = best {
                for (contact, land) in pairs {
                    self.bind(contact, land);
                }
            }
        }
    }

    /// The cell's free digital lanes.
    fn lanes(&self, cell: u32) -> Vec<usize> {
        let lands = self.bed.lands;
        self.free
            .iter()
            .copied()
            .filter(|&l| lands[l].block == cell && lands[l].role == Role::Ls)
            .collect()
    }

    /// `group` matched whole onto the cell's free lanes, and its total
    /// cost; `None` when they cannot hold it.
    fn fit(&self, group: &[usize], cell: u32) -> Option<(i64, Vec<(usize, usize)>)> {
        let (contacts, lands) = (self.bed.contacts, self.bed.lands);
        let have = self.lanes(cell);
        if have.len() < group.len() {
            return None;
        }
        let cost = |c: usize, l: usize| cost_of(contacts[c].xy, lands[l].xy);
        let pairs: Vec<(usize, usize)> = group
            .iter()
            .zip(assign(group, &have, cost))
            .map(|(&c, land)| (c, land.expect("the lanes hold the group")))
            .collect();
        let total = pairs.iter().map(|&(c, l)| cost(c, l)).sum();
        Some((total, pairs))
    }

    /// Every contact left takes a free land of its own role; returns those
    /// with none left.
    fn by_role(&mut self) -> Vec<usize> {
        let (contacts, lands) = (self.bed.contacts, self.bed.lands);
        let mut dropped = Vec::new();
        for role in [
            Role::UsbDp,
            Role::UsbDm,
            Role::Vtarget,
            Role::Vusb,
            Role::Ls,
            Role::Analog,
        ] {
            let want = self.with_role(role);
            if want.is_empty() {
                continue;
            }
            let have: Vec<usize> = self
                .free
                .iter()
                .copied()
                .filter(|&l| lands[l].role == role)
                .collect();
            let matched = assign(&want, &have, |c, l| cost_of(contacts[c].xy, lands[l].xy));
            for (&contact, land) in want.iter().zip(matched) {
                match land {
                    Some(land) => self.bind(contact, land),
                    None => dropped.push(contact),
                }
            }
        }
        dropped
    }

    fn with_role(&self, role: Role) -> Vec<usize> {
        self.mine
            .iter()
            .copied()
            .filter(|&c| self.bed.contacts[c].role == role)
            .collect()
    }
}

/// Remove `item` from `list`.
fn take(list: &mut Vec<usize>, item: usize) {
    let at = list.iter().position(|&x| x == item).expect("listed");
    list.remove(at);
}

/// Whether an `ict` role is one of the debug port's lines.
fn is_debug(ict: &str) -> bool {
    matches!(ict, "swclk" | "swdio" | "nrst" | "swo")
}

/// A contact's bus: its test point's name up to the first underscore,
/// under the module that holds it, with a leading `TP_` dropped — so
/// `TP_UART_TX` and `TP_UART_RX` are both `UART`, and the four
/// `TP_SPI_*` points are `SPI`.
fn bus_of(contact: &PanelContact) -> String {
    let mut parts: Vec<&str> = contact.path.split('.').collect();
    // The path ends in the test point's own part (`TP_UART_TX.TP`).
    if parts.len() > 1 {
        parts.pop();
    }
    let name = parts.pop().unwrap_or(&contact.refdes);
    let name = name.strip_prefix("TP_").unwrap_or(name);
    let stem = name.split('_').next().unwrap_or(name);
    parts.push(stem);
    parts.join(".")
}

/// The buses among `members`: contacts that share a [`bus_of`] name, two
/// or more, in name order. A bus wider than a cell's `lanes` is cut into
/// cell-sized runs.
fn buses(
    contacts: &[PanelContact],
    members: impl Iterator<Item = usize>,
    lanes: usize,
) -> Vec<Vec<usize>> {
    let mut by_bus: std::collections::BTreeMap<String, Vec<usize>> = Default::default();
    for c in members {
        by_bus.entry(bus_of(&contacts[c])).or_default().push(c);
    }
    let mut out = Vec::new();
    for mut bus in by_bus.into_values() {
        bus.sort_by(|&a, &b| contacts[a].path.cmp(&contacts[b].path));
        out.extend(
            bus.chunks(lanes.max(1))
                .filter(|run| run.len() > 1)
                .map(<[usize]>::to_vec),
        );
    }
    out
}

/// How much more a millimetre of VTarget track costs than one of signal
/// track when choosing a board's cells: their width ratio, since
/// the wide track takes that much more routing room.
const VTARGET_WEIGHT: f64 = crate::emit::POWER_TRACK_MM / crate::emit::SIGNAL_TRACK_MM;

/// Integer matching cost: distance in µm.
pub(crate) fn cost_of(a: [f64; 2], b: [f64; 2]) -> i64 {
    (distance(a, b) * 1000.0) as i64
}

pub(crate) fn centroid(points: impl Iterator<Item = [f64; 2]>) -> [f64; 2] {
    let (mut sum, mut n) = ([0.0, 0.0], 0.0);
    for p in points {
        sum[0] += p[0];
        sum[1] += p[1];
        n += 1.0;
    }
    let n = f64::max(n, 1.0);
    [sum[0] / n, sum[1] / n]
}

fn net_name(contact: &PanelContact) -> String {
    let name = if contact.path.is_empty() {
        contact.refdes.clone()
    } else {
        contact.path.clone()
    };
    format!("B{}.{}", contact.board, name)
}

/// Pick the member's land inside a slot: by polarity in pair slots, in
/// member order everywhere else.
fn land_for(role: Role, member: usize, slot: &Slot, lands: &[Land]) -> usize {
    if slot.kind == Kind::Pair {
        return *slot
            .lands
            .iter()
            .find(|&&land| lands[land].role == role)
            .expect("pair slot carries both polarities");
    }
    slot.lands[member.min(slot.lands.len() - 1)]
}

/// Group the constellation into slots by connector block.
fn derive_slots(lands: &[Land]) -> Vec<Slot> {
    let blocks = lands.iter().map(|land| land.block).max().unwrap_or(0) + 1;
    let mut slots = Vec::new();
    for block in 0..blocks {
        let members: Vec<usize> = (0..lands.len())
            .filter(|&i| lands[i].block == block)
            .collect();
        let of = |role: Role| -> Vec<usize> {
            members
                .iter()
                .copied()
                .filter(|&i| lands[i].role == role)
                .collect()
        };
        let centroid = |ids: &[usize]| -> [f64; 2] {
            let n = ids.len().max(1) as f64;
            [
                ids.iter().map(|&i| lands[i].xy[0]).sum::<f64>() / n,
                ids.iter().map(|&i| lands[i].xy[1]).sum::<f64>() / n,
            ]
        };
        let (dp, dm) = (of(Role::UsbDp), of(Role::UsbDm));
        if let (Some(&dp), Some(&dm)) = (dp.first(), dm.first()) {
            slots.push(Slot {
                kind: Kind::Pair,
                at: centroid(&[dp, dm]),
                lands: vec![dp, dm],
            });
        }
        let vt = of(Role::Vtarget);
        if !vt.is_empty() {
            slots.push(Slot {
                kind: Kind::VtBank,
                at: centroid(&vt),
                lands: vt,
            });
        }
        for land in of(Role::Vusb) {
            slots.push(Slot {
                kind: Kind::Vusb,
                at: lands[land].xy,
                lands: vec![land],
            });
        }
        for land in of(Role::Ls) {
            slots.push(Slot {
                kind: Kind::Ls,
                at: lands[land].xy,
                lands: vec![land],
            });
        }
    }
    slots
}

/// One board instance's demands, in a deterministic order.
fn board_demands(contacts: &[PanelContact], board: u32) -> Vec<DemandRow> {
    let mine: Vec<usize> = (0..contacts.len())
        .filter(|&i| contacts[i].board == board)
        .collect();
    let of = |role: Role| -> Vec<usize> {
        mine.iter()
            .copied()
            .filter(|&i| contacts[i].role == role)
            .collect()
    };
    let centroid = |ids: &[usize]| -> [f64; 2] {
        let n = ids.len().max(1) as f64;
        [
            ids.iter().map(|&i| contacts[i].xy[0]).sum::<f64>() / n,
            ids.iter().map(|&i| contacts[i].xy[1]).sum::<f64>() / n,
        ]
    };

    let mut demands = Vec::new();
    let (dp, dm) = (of(Role::UsbDp), of(Role::UsbDm));
    let pairs = dp.len().min(dm.len());
    for pair in 0..pairs {
        let members = vec![dp[pair], dm[pair]];
        demands.push(DemandRow {
            kind: Kind::Pair,
            at: centroid(&members),
            contacts: members,
        });
    }
    let mut ls: Vec<usize> = of(Role::Ls);
    ls.extend(of(Role::Analog));
    ls.extend(dp.into_iter().skip(pairs));
    ls.extend(dm.into_iter().skip(pairs));
    for chunk in of(Role::Vtarget).chunks(2) {
        demands.push(DemandRow {
            kind: Kind::VtBank,
            at: centroid(chunk),
            contacts: chunk.to_vec(),
        });
    }
    for contact in of(Role::Vusb) {
        demands.push(DemandRow {
            kind: Kind::Vusb,
            at: contacts[contact].xy,
            contacts: vec![contact],
        });
    }
    for contact in ls {
        demands.push(DemandRow {
            kind: Kind::Ls,
            at: contacts[contact].xy,
            contacts: vec![contact],
        });
    }
    demands
}

/// Square-matrix Hungarian algorithm (Jonker–Volgenant potentials);
/// returns each row's matched column. O(n³), exact.
fn hungarian(cost: &[Vec<i64>]) -> Vec<Option<usize>> {
    let n = cost.len();
    if n == 0 {
        return Vec::new();
    }
    let mut u = vec![0i64; n + 1];
    let mut v = vec![0i64; n + 1];
    let mut p = vec![0usize; n + 1];
    let mut way = vec![0usize; n + 1];
    for i in 1..=n {
        p[0] = i;
        let mut j0 = 0usize;
        let mut minv = vec![i64::MAX; n + 1];
        let mut used = vec![false; n + 1];
        loop {
            used[j0] = true;
            let i0 = p[j0];
            let mut delta = i64::MAX;
            let mut j1 = 0usize;
            for j in 1..=n {
                if used[j] {
                    continue;
                }
                let cur = cost[i0 - 1][j - 1] - u[i0] - v[j];
                if cur < minv[j] {
                    minv[j] = cur;
                    way[j] = j0;
                }
                if minv[j] < delta {
                    delta = minv[j];
                    j1 = j;
                }
            }
            for j in 0..=n {
                if used[j] {
                    u[p[j]] += delta;
                    v[j] -= delta;
                } else {
                    minv[j] -= delta;
                }
            }
            j0 = j1;
            if p[j0] == 0 {
                break;
            }
        }
        loop {
            let j1 = way[j0];
            p[j0] = p[j1];
            j0 = j1;
            if j0 == 0 {
                break;
            }
        }
    }
    let mut match_row = vec![None; n];
    for j in 1..=n {
        if p[j] != 0 {
            match_row[p[j] - 1] = Some(j - 1);
        }
    }
    match_row
}

/// Serialize a plan as the fixture-map JSON document.
pub fn to_json(
    plan: &Plan,
    panel: &crate::panel::Panel,
    lands: &[Land],
    placement: Option<&crate::single::Placement>,
    lay: Option<&crate::sheet::Lay>,
) -> String {
    let bindings: Vec<serde_json::Value> = plan
        .bindings
        .iter()
        .map(|binding| {
            let contact = &plan.contacts[binding.contact];
            let land = binding.land.map(|index| {
                let land = &lands[index];
                serde_json::json!({
                    "index": index,
                    "x": land.xy[0],
                    "y": land.xy[1],
                    "role": land.role.name(),
                    "block": land.block,
                })
            });
            serde_json::json!({
                "board": contact.board,
                "refdes": contact.refdes,
                "path": contact.path,
                "role": contact.role.name(),
                "x": contact.xy[0],
                "y": contact.xy[1],
                "net": binding.net,
                "land": land,
            })
        })
        .collect();
    let doc = serde_json::json!({
        // The DUT panel's own sheet, which a laid panel's is not the
        // bed's zone.
        "panel": {
            "width": lay.map_or(panel.width, |lay| lay.size[0]),
            "height": lay.map_or(panel.height, |lay| lay.size[1]),
        },
        // The face of the boards the pogos touch. Every position here is
        // in the bed's frame, as the bed sees the panel. A panel probed
        // on top lies face down: a point at x on the sheet seen from its
        // top (Y down) is first taken to `panel.width - x`.
        "probed_face": if panel.face_down { "top" } else { "bottom" },
        // How a panel larger than the bed's zone lies over it: the sheet,
        // turned over first when face down, is turned `quarter_turns`
        // clockwise about its own corner, and the turned sheet's near
        // corner put at `offset`.
        "lay": lay.map(|lay| serde_json::json!({
            "quarter_turns": lay.quarter_turns,
            "offset": lay.offset,
        })),
        "boards_total": plan.boards_total,
        "boards_tested": plan.tested,
        "cells": plan.cells,
        // Boards that share a cell, and the reset line that picks one
        // board of each bus.
        "buses": plan.mux.as_ref().map(|mux| mux.buses.iter().map(|bus| {
            serde_json::json!({
                "name": bus.name,
                "cell": bus.cell,
                "boards": bus.boards,
                // Nets with no land: a probe's, on a connector.
                "probe_nets": bus.probed,
            })
        }).collect::<Vec<_>>()),
        "supplies": plan.mux.as_ref().map(|mux| mux.supplies.iter().map(|supply| {
            serde_json::json!({ "cell": supply.cell, "boards": supply.boards })
        }).collect::<Vec<_>>()),
        "resets": plan.mux.as_ref().map(|mux| mux.resets.iter().map(|reset| {
            let land = &lands[reset.land];
            serde_json::json!({
                "net": reset.net,
                "boards": reset.boards,
                "land": {
                    "index": reset.land,
                    "x": land.xy[0],
                    "y": land.xy[1],
                    "label": land.label,
                    "block": land.block,
                },
            })
        }).collect::<Vec<_>>()),
        // A single board's frame on the sheet: sheet = R(quarter_turns ·
        // 90°) · M · (x, -y) + offset, M negating x face down.
        "placement": placement.map(|p| serde_json::json!({
            "quarter_turns": p.quarter_turns,
            "mirrored": p.mirrored,
            "offset": p.offset,
        })),
        "bindings": bindings,
        // VTarget lands fed in parallel with a bound one, no contact of
        // their own.
        "paralleled": plan.paralleled.iter().map(|(index, net)| {
            let land = &lands[*index];
            serde_json::json!({
                "net": net,
                "land": {
                    "index": index,
                    "x": land.xy[0],
                    "y": land.xy[1],
                    "role": land.role.name(),
                    "block": land.block,
                },
            })
        }).collect::<Vec<_>>(),
        "dropped": plan.dropped.iter().map(|&contact| {
            let contact = &plan.contacts[contact];
            serde_json::json!({
                "board": contact.board,
                "refdes": contact.refdes,
                "path": contact.path,
                "role": contact.ict,
            })
        }).collect::<Vec<_>>(),
    });
    serde_json::to_string_pretty(&doc).expect("fixture map serializes") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpaired_polarity_degrades_to_ls() {
        use crate::contacts::PanelContact;
        let lands = crate::pattern::oriented_s13(74.0, 105.0);
        // One board with a lone usb_dp and no usb_dm.
        let contacts = vec![
            PanelContact {
                board: 0,
                refdes: "TP1".into(),
                path: "TP_DP.TP".into(),
                role: Role::UsbDp,
                ict: "usb_dp".into(),
                xy: [30.0, 50.0],
            },
            PanelContact {
                board: 0,
                refdes: "TP2".into(),
                path: "TP_SWDIO.TP".into(),
                role: Role::Ls,
                ict: "swdio".into(),
                xy: [32.0, 50.0],
            },
        ];
        let plan = plan(
            contacts,
            &lands,
            &[],
            None,
            Bed::S13,
            CellUse::Split,
            Share::None,
        )
        .expect("plans without panicking");
        assert_eq!(plan.bindings.len(), 2);
        for binding in &plan.bindings {
            // Both bind to ordinary LS lands.
            assert_eq!(lands[binding.land.unwrap()].role, Role::Ls);
        }
    }

    #[test]
    fn pogo_in_an_alignment_or_screw_keepout_fails() {
        let lands = Bed::SwitchyardRev1.lands(105.0, 74.0).unwrap();
        let contact = |xy| PanelContact {
            board: 2,
            refdes: "TP7".into(),
            path: "TP_SWDIO.TP".into(),
            role: Role::Ls,
            ict: "swdio".into(),
            xy,
        };
        // The MH7 screw at (52.5, 31.25): Ø6 keep-out plus the pogo's
        // 1.5 mm courtyard.
        let err = plan(
            vec![contact([52.5, 35.7])],
            &lands,
            &[],
            Bed::SwitchyardRev1.envelope(),
            Bed::SwitchyardRev1,
            CellUse::Split,
            Share::None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("board 2 TP7 (TP_SWDIO.TP)"), "{err}");
        assert!(err.contains("MH7 screw hole"), "{err}");
        let err = plan(
            vec![contact([28.5, 28.0])],
            &lands,
            &[],
            Bed::SwitchyardRev1.envelope(),
            Bed::SwitchyardRev1,
            CellUse::Split,
            Share::None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("DW1 alignment hole"), "{err}");
        // Clear of every feature: plans (the contact is just untested
        // where no cell takes it).
        assert!(
            plan(
                vec![contact([52.5, 35.8])],
                &lands,
                &[],
                Bed::SwitchyardRev1.envelope(),
                Bed::SwitchyardRev1,
                CellUse::Split,
                Share::None,
            )
            .is_ok()
        );
    }

    #[test]
    fn switchyard_cells_bind_by_role() {
        let lands = Bed::SwitchyardRev1.lands(105.0, 74.0).unwrap();
        // One board over cell 0 (column R1, inner rows): the rev-1 contact
        // set plus a third VTarget, which has no VT land left; supplies
        // never claim a second cell.
        let roles = [
            ("vtarget", Role::Vtarget),
            ("vtarget", Role::Vtarget),
            ("vtarget", Role::Vtarget),
            ("vusb", Role::Vusb),
            ("gnd", Role::Gnd),
            ("usb_dp", Role::UsbDp),
            ("usb_dm", Role::UsbDm),
            ("swdio", Role::Ls),
            ("swclk", Role::Ls),
            ("nrst", Role::Ls),
            ("ls", Role::Ls),
            ("analog", Role::Analog),
            ("analog", Role::Analog),
        ];
        let contacts: Vec<PanelContact> = roles
            .iter()
            .enumerate()
            .map(|(i, (ict, role))| PanelContact {
                board: 0,
                refdes: format!("TP{}", i + 1),
                path: format!("TP{}.TP", i + 1),
                role: *role,
                ict: (*ict).into(),
                xy: [80.0 + i as f64, 50.0],
            })
            .collect();
        let plan = plan(
            contacts,
            &lands,
            &[],
            Bed::SwitchyardRev1.envelope(),
            Bed::SwitchyardRev1,
            CellUse::Split,
            Share::None,
        )
        .unwrap();
        assert_eq!(plan.tested, vec![0]);
        assert_eq!(plan.cells, vec![vec![0]]);
        assert_eq!(plan.dropped.len(), 1);
        assert_eq!(plan.contacts[plan.dropped[0]].role, Role::Vtarget);
        let land_of = |ict: &str| {
            plan.bindings
                .iter()
                .find(|b| plan.contacts[b.contact].ict == ict)
                .and_then(|b| b.land)
                .map(|land| lands[land])
                .unwrap()
        };
        // VTarget contacts share one net.
        let vt: Vec<&str> = plan
            .bindings
            .iter()
            .filter(|b| plan.contacts[b.contact].role == Role::Vtarget)
            .map(|b| b.net.as_str())
            .collect();
        assert_eq!(vt, ["B0.VTARGET", "B0.VTARGET"]);
        // Nearest cell, SWD on its default lanes.
        assert_eq!(land_of("swclk").block, 0);
        assert_eq!(land_of("swclk").label, "S0");
        assert_eq!(land_of("swdio").label, "S1");
        for binding in &plan.bindings {
            let contact = &plan.contacts[binding.contact];
            match binding.land {
                None => assert_eq!(contact.role, Role::Gnd),
                // Role-faithful: digital never lands on S4/S5.
                Some(land) => assert_eq!(lands[land].role, contact.role),
            }
        }
    }

    /// fynkit-label: one VTarget test point 7 mm from cell 6's VT lands,
    /// SWD 5–6 mm from cell 4's S0/S1, five digital contacts so the board
    /// spans both.
    fn fynkit(cell_use: CellUse) -> (Plan, Vec<Land>) {
        let lands = Bed::SwitchyardRev1.lands(105.0, 74.0).unwrap();
        let contacts: Vec<PanelContact> = [
            ("vtarget", Role::Vtarget, [13.75, 62.2]),
            ("gnd", Role::Gnd, [13.75, 58.8]),
            ("swclk", Role::Ls, [42.85, 41.0]),
            ("swdio", Role::Ls, [43.65, 45.4]),
            ("nrst", Role::Ls, [40.45, 45.5]),
            ("ls", Role::Ls, [29.05, 49.9]),
            ("ls", Role::Ls, [50.45, 54.7]),
        ]
        .iter()
        .enumerate()
        .map(|(i, &(ict, role, xy))| PanelContact {
            board: 0,
            refdes: format!("TP{}", i + 1),
            path: format!("TP{}.TP", i + 1),
            role,
            ict: ict.into(),
            xy,
        })
        .collect();
        let plan = plan(
            contacts,
            &lands,
            &[],
            Bed::SwitchyardRev1.envelope(),
            Bed::SwitchyardRev1,
            cell_use,
            Share::None,
        )
        .unwrap();
        (plan, lands)
    }

    fn cell_of(plan: &Plan, lands: &[Land], ict: &str) -> u32 {
        let binding = plan
            .bindings
            .iter()
            .find(|b| plan.contacts[b.contact].ict == ict)
            .unwrap();
        lands[binding.land.unwrap()].block
    }

    /// The single VTarget contact feeds both of its cell's VT lands.
    fn assert_vtarget_paralleled(plan: &Plan, lands: &[Land], cell: u32) {
        let vt: Vec<usize> = plan
            .bindings
            .iter()
            .filter(|b| plan.contacts[b.contact].role == Role::Vtarget)
            .filter_map(|b| b.land)
            .chain(plan.paralleled.iter().map(|(land, _)| *land))
            .collect();
        assert_eq!(vt.len(), 2);
        assert!(
            vt.iter()
                .all(|&l| lands[l].block == cell && lands[l].role == Role::Vtarget)
        );
        assert!(plan.paralleled.iter().all(|(_, net)| net == "B0.VTARGET"));
        assert!(plan.dropped.is_empty());
    }

    #[test]
    fn switchyard_split_cells_put_each_group_nearest() {
        let (plan, lands) = fynkit(CellUse::Split);
        assert_vtarget_paralleled(&plan, &lands, 6);
        assert_eq!(cell_of(&plan, &lands, "swclk"), 4);
        assert_eq!(cell_of(&plan, &lands, "swdio"), 4);
    }

    /// The debug port's four lines share one cell and the UART pair
    /// another, though nearer lanes would split both.
    #[test]
    fn switchyard_debug_lines_and_buses_keep_to_one_cell() {
        let lands = Bed::SwitchyardRev1.lands(105.0, 74.0).unwrap();
        let contacts: Vec<PanelContact> = [
            ("TP_VBAT", "vtarget", Role::Vtarget, [24.075, 15.85]),
            ("TP_GND", "gnd", Role::Gnd, [60.475, 43.0]),
            ("TP_BOOT", "ls", Role::Ls, [36.575, 16.8]),
            ("TP_UART_TX", "ls", Role::Ls, [40.075, 16.8]),
            ("TP_UART_RX", "ls", Role::Ls, [43.575, 16.8]),
            ("TP_NRST", "nrst", Role::Ls, [47.075, 16.9]),
            ("TP_SWO", "swo", Role::Ls, [50.075, 15.5]),
            ("TP_SWCLK", "swclk", Role::Ls, [52.175, 17.9]),
            ("TP_SWDIO", "swdio", Role::Ls, [55.175, 16.7]),
            ("TP_LED_YELLOW", "ls", Role::Ls, [84.975, 24.4]),
        ]
        .iter()
        .enumerate()
        .map(|(i, &(name, ict, role, xy))| PanelContact {
            board: 0,
            refdes: format!("TP{}", i + 1),
            path: format!("{name}.TP"),
            role,
            ict: ict.into(),
            xy,
        })
        .collect();
        let plan = plan(
            contacts,
            &lands,
            &[],
            Bed::SwitchyardRev1.envelope(),
            Bed::SwitchyardRev1,
            CellUse::Split,
            Share::None,
        )
        .unwrap();
        assert!(plan.dropped.is_empty());
        let cell = |name: &str| {
            let binding = plan
                .bindings
                .iter()
                .find(|b| plan.contacts[b.contact].path == format!("{name}.TP"))
                .unwrap();
            lands[binding.land.unwrap()].block
        };
        let debug = cell("TP_SWCLK");
        for name in ["TP_SWDIO", "TP_NRST", "TP_SWO"] {
            assert_eq!(cell(name), debug, "{name}");
        }
        assert_eq!(cell("TP_UART_TX"), cell("TP_UART_RX"));
        assert_ne!(cell("TP_UART_TX"), debug);
    }

    #[test]
    fn buses_share_a_name_stem_and_split_at_a_cell() {
        let contact = |path: &str| PanelContact {
            board: 0,
            refdes: "TP".into(),
            path: path.into(),
            role: Role::Ls,
            ict: "ls".into(),
            xy: [0.0, 0.0],
        };
        let contacts: Vec<PanelContact> = [
            "HOST.TP_ZONE_A0.TP",
            "HOST.TP_ZONE_A1.TP",
            "HOST.TP_ZONE_A2.TP",
            "HOST.TP_ZONE_A3.TP",
            "HOST.TP_ZONE_EN_N.TP",
            "HOST.TP_SPI_CLK.TP",
            "HOST.TP_SPI_CS.TP",
            "HOST.TP_IRQ.TP",
            "POWER.TP_SPI_X.TP",
        ]
        .into_iter()
        .map(contact)
        .collect();
        // The fifth ZONE line has no cell-mate; IRQ and the other
        // module's SPI line are alone.
        assert_eq!(
            buses(&contacts, 0..contacts.len(), 4),
            vec![vec![5, 6], vec![0, 1, 2, 3]]
        );
    }

    #[test]
    fn switchyard_primary_cell_follows_the_vtarget_track() {
        let (plan, lands) = fynkit(CellUse::Primary);
        assert_eq!(plan.cells, vec![vec![6, 4]]);
        assert_vtarget_paralleled(&plan, &lands, 6);
        assert_eq!(cell_of(&plan, &lands, "swclk"), 6);
    }

    /// A board with more signals than one cell's lanes, repeated on a
    /// panel with more boards than cells.
    fn wide_board(boards: u32) -> Vec<PanelContact> {
        let roles = [
            ("vtarget", Role::Vtarget),
            ("vusb", Role::Vusb),
            ("gnd", Role::Gnd),
            ("usb_dp", Role::UsbDp),
            ("usb_dm", Role::UsbDm),
            ("usb_dp", Role::UsbDp),
            ("usb_dm", Role::UsbDm),
            ("swclk", Role::Ls),
            ("swdio", Role::Ls),
            ("ls", Role::Ls),
            ("ls", Role::Ls),
            ("ls", Role::Ls),
            ("analog", Role::Analog),
        ];
        (0..boards)
            .flat_map(|board| {
                roles
                    .iter()
                    .enumerate()
                    .map(move |(i, (ict, role))| PanelContact {
                        board,
                        refdes: format!("TP{}", i + 1),
                        path: format!("TP{}.TP", i + 1),
                        role: *role,
                        ict: (*ict).into(),
                        // Two USB ports far apart on each board: DP/DM at
                        // i = 3/4 and 5/6.
                        xy: [
                            10.0 + 22.0 * (board % 4) as f64
                                + if i == 5 || i == 6 { 15.0 } else { i as f64 },
                            20.0 + 30.0 * (board / 4) as f64
                                + if i == 4 || i == 6 { 1.0 } else { 0.0 },
                        ],
                    })
            })
            .collect()
    }

    #[test]
    fn switchyard_board_spans_cells() {
        let lands = Bed::SwitchyardRev1.lands(105.0, 74.0).unwrap();
        let plan = plan(
            wide_board(8),
            &lands,
            &[],
            Bed::SwitchyardRev1.envelope(),
            Bed::SwitchyardRev1,
            CellUse::Primary,
            Share::None,
        )
        .unwrap();
        // Two USB pairs and five digital lines need two cells a board, so
        // eight cells test four of the eight boards.
        assert_eq!(plan.tested.len(), 4);
        assert!(plan.dropped.is_empty(), "{:?}", plan.dropped);
        let mut all: Vec<u32> = plan.cells.iter().flatten().copied().collect();
        all.sort_unstable();
        assert_eq!(all, (0..8).collect::<Vec<_>>());
        for (&board, own) in plan.tested.iter().zip(&plan.cells) {
            assert_eq!(own.len(), 2);
            let land_of = |contact: usize| {
                plan.bindings
                    .iter()
                    .find(|b| b.contact == contact)
                    .and_then(|b| b.land)
                    .map(|land| lands[land])
            };
            let mine = |role: Role| -> Vec<usize> {
                (0..plan.contacts.len())
                    .filter(|&c| plan.contacts[c].board == board && plan.contacts[c].role == role)
                    .collect()
            };
            // Supplies and SWD on the primary cell only.
            for role in [Role::Vtarget, Role::Vusb] {
                for c in mine(role) {
                    assert_eq!(land_of(c).unwrap().block, own[0]);
                }
            }
            for c in mine(Role::Ls) {
                let land = land_of(c).unwrap();
                match plan.contacts[c].ict.as_str() {
                    "swclk" => assert_eq!((land.block, land.label), (own[0], "S0")),
                    "swdio" => assert_eq!((land.block, land.label), (own[0], "S1")),
                    _ => {}
                }
            }
            // Each USB pair shares one cell, the two pairs different ones.
            let dp = mine(Role::UsbDp);
            let dm = mine(Role::UsbDm);
            for (&p, &m) in dp.iter().zip(&dm) {
                assert_eq!(land_of(p).unwrap().block, land_of(m).unwrap().block);
            }
            assert_ne!(land_of(dp[0]).unwrap().block, land_of(dp[1]).unwrap().block);
            // No secondary-cell supply land carries anything.
            for binding in &plan.bindings {
                if let Some(land) = binding.land
                    && lands[land].block == own[1]
                {
                    assert!(!matches!(lands[land].role, Role::Vtarget | Role::Vusb));
                }
            }
        }
    }

    #[test]
    fn s13_slot_budget() {
        let lands = crate::pattern::oriented_s13(74.0, 105.0);
        let slots = derive_slots(&lands);
        let count = |kind: Kind| slots.iter().filter(|slot| slot.kind == kind).count();
        assert_eq!(count(Kind::Pair), 8);
        assert_eq!(count(Kind::VtBank), 8);
        assert_eq!(count(Kind::Vusb), 8);
        assert_eq!(count(Kind::Ls), 48);
    }
}
