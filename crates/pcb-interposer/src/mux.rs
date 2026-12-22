//! Shared buses: every board of a panel on a bed with fewer cells than
//! the panel has boards.
//!
//! The boards are sorted into **buses**, one per cell. The boards of a bus
//! share everything the cell offers: each test point is one net across
//! them, on one land, so they share a supply, SWCLK, SWDIO and every other
//! line. What keeps them apart is reset. The boards are also sorted into
//! **reset groups**, one board of each bus to a group, and each group's
//! NRST test points share one net on a digital lane of its own. The tester
//! holds every group but one in reset, which leaves one board awake on
//! each bus, and works through the groups in turn. A board held in reset
//! must leave its lines undriven; that is the design's to guarantee.
//!
//! Buses follow the panel's grid: the boards that share an x, or those
//! that share a y, whichever makes more buses that the bed can still
//! find reset lanes for, since a shorter bus loads its lines less and
//! takes fewer turns. A group is then the boards at one place along
//! their buses. A panel that is no grid is cut into even runs.
//!
//! Each bus takes the cell nearest it. SWCLK and SWDIO land on the cell's
//! S0 and S1, the supplies on its supply lands, and other digital lines
//! on the lanes left. A USB pair cannot be shared and is dropped, as is a
//! line with no lane left. An analog line is a voltage at its pad whether
//! or not its board is held in reset, so a bus of two boards or more
//! drops it too, where sharing would tie the boards' pads together; a bus
//! of one board keeps it. Reset lanes come from cells with no bus first,
//! then from bus cells' spare lanes.
//!
//! Nets are named `BUS{cell}.{path}` and `RST{group}`.
//!
//! # Probe buses
//!
//! Where a probe plugged into the interposer does the programming, and
//! not the bed ([`by_probe`]), the shape turns over. A probe drives hard,
//! so buses are few and long, one a probe: the panel's grid the other
//! way. A bus's SWCLK and SWDIO reach no land; they are nets for a
//! connector added by hand. Every board has a reset line of its own on a
//! digital lane, so the bed can wake one board of a bus, or one board of
//! the panel. A bus's other digital lines share a lane each, for the bed
//! to read. Supplies do not follow the buses: the boards are sorted into
//! as many supply groups as the bed has cells, each on its cell's supply
//! lands, so no cell feeds more boards than it must.
//!
//! Nets are named `BUS{n}.{path}`, `B{board}.{path}` for a reset and
//! `PWR{cell}.{path}`.

use anyhow::{Result, bail};

use crate::contacts::PanelContact;
use crate::geom::distance;
use crate::pattern::{Land, Role};
use crate::plan::{Binding, Cells, assign, centroid, cost_of};

/// How the boards of a panel share the bed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Share {
    /// They do not: a board takes cells of its own.
    #[default]
    None,
    /// The bed programs them, several to a cell ([`by_bus`]).
    Bed,
    /// Probes plugged into the interposer program them, on this many
    /// buses, or as many as the panel's grid has rows ([`by_probe`]).
    Probe(Option<usize>),
}

/// The boards that share one bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bus {
    pub name: String,
    /// The cell that carries it, when the bed drives it.
    pub cell: Option<u32>,
    /// Its boards, in reset-group order.
    pub boards: Vec<u32>,
    /// Its nets that reach no land: a probe's, for a connector.
    pub probed: Vec<String>,
}

/// The boards that share one cell's supply lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Supply {
    pub cell: u32,
    pub boards: Vec<u32>,
}

/// The boards that share one reset line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reset {
    pub net: String,
    /// The land that drives it (an index into the bed's lands).
    pub land: usize,
    pub boards: Vec<u32>,
}

/// A shared-bus plan's buses and reset groups.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mux {
    pub buses: Vec<Bus>,
    pub resets: Vec<Reset>,
    /// The supply groups, where they are not the buses.
    pub supplies: Vec<Supply>,
}

/// What [`by_bus`] returns: the tested boards, each one's cells, the
/// non-GND bindings, the dropped contacts, and the buses.
pub(crate) type Bused = (Vec<u32>, Vec<Vec<u32>>, Vec<Binding>, Vec<usize>, Mux);

/// Board centers closer than this along an axis are one row or column.
const GRID_MM: f64 = 1.0;

/// What choosing a bus cell's lane for a reset costs over a spare cell's,
/// in the matching's µm: more than any distance on a bed.
const BUS_CELL_PENALTY: i64 = 1_000_000_000;

/// Whether an `ict` role is a reset line.
fn is_reset(ict: &str) -> bool {
    ict == "nrst"
}

/// Fail unless `board` brings the test points a shared bus needs.
fn debug_port(bed: &Cells, contacts: &[PanelContact], board: u32) -> Result<()> {
    let has = |ict: &str| {
        bed.board_contacts(board)
            .iter()
            .any(|&c| contacts[c].ict == ict)
    };
    let missing: Vec<&str> = ["swclk", "swdio", "nrst"]
        .into_iter()
        .filter(|ict| !has(ict))
        .collect();
    if !missing.is_empty() {
        bail!(
            "sharing a bus between boards needs each to bring test points with the ict roles \
             swclk, swdio and nrst; the board has no {}",
            missing.join(" or ")
        );
    }
    Ok(())
}

/// A contact's name in a net: its path, or its designator without one.
fn name_of(contact: &PanelContact) -> &str {
    if contact.path.is_empty() {
        &contact.refdes
    } else {
        &contact.path
    }
}

/// Plan the `valid` boards onto `count` buses for probes plugged into the
/// interposer, or onto the fewer of the panel grid's rows and columns.
pub(crate) fn by_probe(
    contacts: &[PanelContact],
    lands: &[Land],
    valid: &[u32],
    count: Option<usize>,
) -> Result<Bused> {
    let bed = Cells::new(contacts, lands);
    debug_port(&bed, contacts, valid[0])?;
    let cells = bed.cells.len();
    let at: Vec<(u32, [f64; 2])> = valid.iter().map(|&b| (b, bed.board_at(b))).collect();
    let grids = [along(&at, 0), along(&at, 1)];
    let mut buses = match count {
        Some(0) => bail!("a panel needs at least one probe bus"),
        Some(count) => grids
            .iter()
            .find(|grid| grid.len() == count)
            .cloned()
            .unwrap_or_else(|| runs(&at, count)),
        None => grids
            .iter()
            .min_by_key(|grid| grid.len())
            .cloned()
            .expect("two grids"),
    };
    // Front to back, then left to right.
    let middle = |bus: &Vec<u32>| centroid(bus.iter().map(|&b| bed.board_at(b)));
    buses.sort_by(|a, b| {
        let (a, b) = (middle(a), middle(b));
        a[1].total_cmp(&b[1]).then(a[0].total_cmp(&b[0]))
    });

    let mut bindings = Vec::new();
    let mut dropped = Vec::new();
    let mut taken: Vec<usize> = Vec::new();
    let mut mux = Mux::default();

    // Supplies: as many groups as cells allow, along the grid if it has
    // that few rows, each on the cell nearest it.
    let supplied = grids
        .iter()
        .filter(|grid| grid.len() <= cells)
        .max_by_key(|grid| grid.len())
        .cloned()
        .unwrap_or_else(|| runs(&at, cells));
    let group_at: Vec<[f64; 2]> = supplied.iter().map(middle).collect();
    let rows: Vec<usize> = (0..supplied.len()).collect();
    let columns: Vec<usize> = (0..cells).collect();
    let matched = assign(&rows, &columns, |i, j| cost_of(group_at[i], bed.cell_at(j)));
    let mut cell_of: Vec<(u32, u32)> = Vec::new();
    for (group, j) in supplied.iter().zip(&matched) {
        let cell = bed.cells[j.expect("a supply group has a cell")];
        let mut free = bed.cell_lands(cell);
        let mut fed = false;
        for &c0 in &bed.board_contacts(group[0]) {
            let contact = &contacts[c0];
            if !contact.role.is_power() {
                continue;
            }
            let members: Vec<usize> = group
                .iter()
                .flat_map(|&b| bed.board_contacts(b))
                .filter(|&c| contacts[c].refdes == contact.refdes)
                .collect();
            let middle = centroid(members.iter().map(|&c| contacts[c].xy));
            let land = free
                .iter()
                .copied()
                .filter(|&l| lands[l].role == contact.role)
                .min_by_key(|&l| (cost_of(middle, lands[l].xy), l));
            let Some(land) = land else {
                dropped.extend(members);
                continue;
            };
            // A cell's VTarget lands are one bed net, as in `by_bus`.
            let net = if contact.role == Role::Vtarget {
                format!("PWR{cell}.VTARGET")
            } else {
                free.retain(|&l| l != land);
                format!("PWR{cell}.{}", name_of(contact))
            };
            taken.push(land);
            fed = true;
            bindings.extend(members.into_iter().map(|contact| Binding {
                contact,
                land: Some(land),
                net: net.clone(),
            }));
        }
        if fed {
            mux.supplies.push(Supply {
                cell,
                boards: group.clone(),
            });
        }
        cell_of.extend(group.iter().map(|&b| (b, cell)));
    }

    // What wants a digital lane: every board's reset, and each bus's
    // lines besides the probe's.
    struct Want {
        members: Vec<usize>,
        at: [f64; 2],
        net: String,
        reset: Option<u32>,
    }
    let mut wants: Vec<Want> = Vec::new();
    for (n, bus) in buses.iter().enumerate() {
        let mut probed = Vec::new();
        for &c0 in &bed.board_contacts(bus[0]) {
            let contact = &contacts[c0];
            if contact.role == Role::Gnd || contact.role.is_power() || is_reset(&contact.ict) {
                continue;
            }
            let members: Vec<usize> = bus
                .iter()
                .flat_map(|&b| bed.board_contacts(b))
                .filter(|&c| contacts[c].refdes == contact.refdes)
                .collect();
            let net = format!("BUS{n}.{}", name_of(contact));
            match (contact.role, contact.ict.as_str()) {
                (_, "swclk" | "swdio") => {
                    probed.push(net.clone());
                    bindings.extend(members.into_iter().map(|contact| Binding {
                        contact,
                        land: None,
                        net: net.clone(),
                    }));
                }
                (Role::Ls, _) => wants.push(Want {
                    at: centroid(members.iter().map(|&c| contacts[c].xy)),
                    members,
                    net,
                    reset: None,
                }),
                // A USB pair or an analog line cannot be shared.
                _ => dropped.extend(members),
            }
        }
        for &board in bus {
            let mut resets = bed
                .board_contacts(board)
                .into_iter()
                .filter(|&c| is_reset(&contacts[c].ict));
            if let Some(c) = resets.next() {
                wants.push(Want {
                    members: vec![c],
                    at: contacts[c].xy,
                    net: format!("B{board}.{}", name_of(&contacts[c])),
                    reset: Some(board),
                });
            }
            // One reset line a board.
            dropped.extend(resets);
        }
        mux.buses.push(Bus {
            name: format!("BUS{n}"),
            cell: None,
            boards: bus.clone(),
            probed,
        });
    }
    let lanes: Vec<usize> = (0..lands.len())
        .filter(|&l| lands[l].role == Role::Ls && bed.cells.contains(&lands[l].block))
        .collect();
    if wants.len() > lanes.len() {
        bail!(
            "{} boards on {} probe buses need {} digital lines, a reset each and each bus's \
             other lines; the bed has {}",
            valid.len(),
            buses.len(),
            wants.len(),
            lanes.len()
        );
    }
    let rows: Vec<usize> = (0..wants.len()).collect();
    let matched = assign(&rows, &lanes, |w, l| cost_of(wants[w].at, lands[l].xy));
    for (want, land) in wants.into_iter().zip(matched) {
        let land = land.expect("a lane for every line");
        if let Some(board) = want.reset {
            mux.resets.push(Reset {
                net: want.net.clone(),
                land,
                boards: vec![board],
            });
            if !cell_of.iter().any(|&(b, _)| b == board) {
                cell_of.push((board, lands[land].block));
            }
        }
        bindings.extend(want.members.into_iter().map(|contact| Binding {
            contact,
            land: Some(land),
            net: want.net.clone(),
        }));
    }
    mux.resets.sort_by_key(|reset| reset.boards[0]);

    let mut tested: Vec<u32> = valid.to_vec();
    tested.sort_unstable();
    dropped.sort_unstable();
    let board_cells = tested
        .iter()
        .map(|board| {
            cell_of
                .iter()
                .filter(|(b, _)| b == board)
                .map(|&(_, cell)| cell)
                .collect()
        })
        .collect();
    Ok((tested, board_cells, bindings, dropped, mux))
}

/// Plan the `valid` boards onto shared buses.
pub(crate) fn by_bus(contacts: &[PanelContact], lands: &[Land], valid: &[u32]) -> Result<Bused> {
    let bed = Cells::new(contacts, lands);
    let first = valid[0];
    debug_port(&bed, contacts, first)?;
    // The lanes a bus cell has to spare for resets: S2 and S3, less the
    // board's other digital lines.
    let other_digital = bed
        .board_contacts(first)
        .iter()
        .filter(|&&c| {
            contacts[c].role == Role::Ls
                && !matches!(contacts[c].ict.as_str(), "swclk" | "swdio" | "nrst")
        })
        .count();
    let spare = 2usize.saturating_sub(other_digital);
    let cells = bed.cells.len();
    let fits = |buses: &[Vec<u32>]| -> bool {
        let groups = buses.iter().map(Vec::len).max().unwrap_or(0);
        buses.len() <= cells && (cells - buses.len()) * 4 + buses.len() * spare >= groups
    };
    let at: Vec<(u32, [f64; 2])> = valid.iter().map(|&b| (b, bed.board_at(b))).collect();
    let mut grids = [along(&at, 0), along(&at, 1)];
    grids.sort_by_key(|buses| std::cmp::Reverse(buses.len()));
    let Some(buses) = grids
        .into_iter()
        .chain((1..=cells).rev().map(|count| runs(&at, count)))
        .find(|buses| fits(buses))
    else {
        bail!(
            "the bed's {cells} cells cannot share {} boards: no split into buses leaves a reset \
             lane for each board of a bus",
            valid.len()
        );
    };

    // Each bus on the cell nearest it.
    let bus_at: Vec<[f64; 2]> = buses
        .iter()
        .map(|bus| centroid(bus.iter().map(|&b| bed.board_at(b))))
        .collect();
    let rows: Vec<usize> = (0..buses.len()).collect();
    let columns: Vec<usize> = (0..cells).collect();
    let matched = assign(&rows, &columns, |i, j| cost_of(bus_at[i], bed.cell_at(j)));

    let mut bindings = Vec::new();
    let mut dropped = Vec::new();
    let mut taken: Vec<usize> = Vec::new();
    let mut mux = Mux::default();
    for (bus, j) in buses.iter().zip(&matched) {
        let cell = bed.cells[j.expect("a bus has a cell")];
        let mut free = bed.cell_lands(cell);
        // The first board's test points stand for the bus's.
        for &c0 in &bed.board_contacts(bus[0]) {
            let contact = &contacts[c0];
            if contact.role == Role::Gnd || is_reset(&contact.ict) {
                continue;
            }
            let members: Vec<usize> = bus
                .iter()
                .flat_map(|&b| bed.board_contacts(b))
                .filter(|&c| contacts[c].refdes == contact.refdes)
                .collect();
            let middle = centroid(members.iter().map(|&c| contacts[c].xy));
            let nearest = |pick: &dyn Fn(&Land) -> bool| {
                free.iter()
                    .copied()
                    .filter(|&l| pick(&lands[l]))
                    .min_by_key(|&l| (cost_of(middle, lands[l].xy), l))
            };
            let land = match (contact.role, contact.ict.as_str()) {
                (_, "swclk") => nearest(&|l| l.label == "S0"),
                (_, "swdio") => nearest(&|l| l.label == "S1"),
                (Role::UsbDp | Role::UsbDm, _) => None,
                // Reset disconnects nothing analog: shared, the boards'
                // pads would be one node.
                (Role::Analog, _) if bus.len() > 1 => None,
                // S0 and S1 stay the SWD pair's.
                (Role::Ls, _) => {
                    nearest(&|l| l.role == Role::Ls && !matches!(l.label, "S0" | "S1"))
                }
                (role, _) => nearest(&|l| l.role == role),
            };
            let Some(land) = land else {
                dropped.extend(members);
                continue;
            };
            // A cell's VTarget lands are one bed net, so the bus's VTarget
            // contacts are one net too, as in `plan::Binder::bind`.
            if contact.role != Role::Vtarget
                || free
                    .iter()
                    .filter(|&&l| lands[l].role == Role::Vtarget)
                    .count()
                    > 1
            {
                free.retain(|&l| l != land);
            }
            taken.push(land);
            let name = name_of(contact);
            let net = match contact.role {
                Role::Vtarget => format!("BUS{cell}.VTARGET"),
                _ => format!("BUS{cell}.{name}"),
            };
            bindings.extend(members.into_iter().map(|contact| Binding {
                contact,
                land: Some(land),
                net: net.clone(),
            }));
        }
        mux.buses.push(Bus {
            name: format!("BUS{cell}"),
            cell: Some(cell),
            boards: bus.clone(),
            probed: Vec::new(),
        });
    }

    // Reset groups: the boards at one place along their buses.
    let depth = buses.iter().map(Vec::len).max().unwrap_or(0);
    let groups: Vec<Vec<u32>> = (0..depth)
        .map(|g| buses.iter().filter_map(|bus| bus.get(g).copied()).collect())
        .collect();
    let resets_of = |group: &[u32]| -> Vec<usize> {
        // One reset line a board; a second NRST test point has no lane.
        group
            .iter()
            .filter_map(|&b| {
                bed.board_contacts(b)
                    .into_iter()
                    .find(|&c| is_reset(&contacts[c].ict))
            })
            .collect()
    };
    let group_at: Vec<[f64; 2]> = groups
        .iter()
        .map(|group| centroid(resets_of(group).iter().map(|&c| contacts[c].xy)))
        .collect();
    let bus_cells: Vec<u32> = mux.buses.iter().filter_map(|bus| bus.cell).collect();
    let lanes: Vec<usize> = (0..lands.len())
        .filter(|&l| {
            lands[l].role == Role::Ls && bed.cells.contains(&lands[l].block) && !taken.contains(&l)
        })
        .filter(|&l| !bus_cells.contains(&lands[l].block) || !matches!(lands[l].label, "S0" | "S1"))
        .collect();
    let rows: Vec<usize> = (0..groups.len()).collect();
    let matched = assign(&rows, &lanes, |g, l| {
        let penalty = if bus_cells.contains(&lands[l].block) {
            BUS_CELL_PENALTY
        } else {
            0
        };
        (distance(group_at[g], lands[l].xy) * 1000.0) as i64 + penalty
    });
    for (g, (group, land)) in groups.iter().zip(matched).enumerate() {
        let land = land.expect("the grouping left a lane for every reset group");
        let net = format!("RST{g}");
        let wired = resets_of(group);
        dropped.extend(
            group
                .iter()
                .flat_map(|&b| bed.board_contacts(b))
                .filter(|c| is_reset(&contacts[*c].ict) && !wired.contains(c)),
        );
        bindings.extend(wired.into_iter().map(|contact| Binding {
            contact,
            land: Some(land),
            net: net.clone(),
        }));
        mux.resets.push(Reset {
            net,
            land,
            boards: group.clone(),
        });
    }

    let mut tested: Vec<(u32, u32)> = mux
        .buses
        .iter()
        .flat_map(|bus| {
            let cell = bus.cell.expect("a bed bus has a cell");
            bus.boards.iter().map(move |&b| (b, cell))
        })
        .collect();
    tested.sort_unstable();
    dropped.sort_unstable();
    Ok((
        tested.iter().map(|&(board, _)| board).collect(),
        tested.iter().map(|&(_, cell)| vec![cell]).collect(),
        bindings,
        dropped,
        mux,
    ))
}

/// The boards split into buses along `axis`: those whose centers share
/// that coordinate, each bus ordered along the other axis.
fn along(at: &[(u32, [f64; 2])], axis: usize) -> Vec<Vec<u32>> {
    let mut sorted = at.to_vec();
    sorted.sort_by(|a, b| a.1[axis].total_cmp(&b.1[axis]));
    let mut buses: Vec<Vec<(u32, [f64; 2])>> = Vec::new();
    let mut last = f64::MIN;
    for item in sorted {
        if item.1[axis] - last > GRID_MM {
            buses.push(Vec::new());
        }
        last = item.1[axis];
        buses.last_mut().expect("pushed").push(item);
    }
    buses
        .into_iter()
        .map(|mut bus| {
            bus.sort_by(|a, b| a.1[1 - axis].total_cmp(&b.1[1 - axis]));
            bus.into_iter().map(|(board, _)| board).collect()
        })
        .collect()
}

/// The boards cut into `count` runs, left to right, their sizes within
/// one of each other; one run a board when there are fewer boards.
fn runs(at: &[(u32, [f64; 2])], count: usize) -> Vec<Vec<u32>> {
    let mut sorted = at.to_vec();
    sorted.sort_by(|a, b| a.1[0].total_cmp(&b.1[0]).then(a.1[1].total_cmp(&b.1[1])));
    let boards: Vec<u32> = sorted.into_iter().map(|(board, _)| board).collect();
    let count = count.min(boards.len());
    (0..count)
        .map(|run| boards[run * boards.len() / count..(run + 1) * boards.len() / count].to_vec())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_are_as_many_as_asked() {
        let at: Vec<(u32, [f64; 2])> = (0..9).map(|b| (b, [f64::from(b), 0.0])).collect();
        let sizes = |count| runs(&at, count).iter().map(Vec::len).collect::<Vec<_>>();
        assert_eq!(sizes(4), [2, 2, 2, 3]);
        assert_eq!(sizes(8), [1, 1, 1, 1, 1, 1, 1, 2]);
        assert_eq!(sizes(12), [1; 9]);
        assert_eq!(runs(&at, 4).concat(), (0..9).collect::<Vec<_>>());
    }
    use crate::bed::Bed;

    /// `boards` boards, 12 mm apart along x, each with the debug port's
    /// three test points and `extra` more digital ones.
    fn row(boards: u32, extra: usize, reset: bool) -> Vec<PanelContact> {
        let mut roles = vec![("TP1", "swclk"), ("TP2", "swdio")];
        if reset {
            roles.push(("TP3", "nrst"));
        }
        roles.extend(
            [("TP4", "ls"), ("TP5", "ls"), ("TP6", "ls")]
                .into_iter()
                .take(extra),
        );
        (0..boards)
            .flat_map(|board| {
                roles
                    .clone()
                    .into_iter()
                    .enumerate()
                    .map(move |(k, (refdes, ict))| PanelContact {
                        board,
                        refdes: refdes.into(),
                        path: String::new(),
                        role: Role::Ls,
                        ict: ict.into(),
                        xy: [10.0 + 12.0 * f64::from(board), 20.0 + 4.0 * k as f64],
                    })
            })
            .collect()
    }

    fn plan(contacts: &[PanelContact]) -> Result<Bused> {
        let lands = Bed::SwitchyardRev1.lands(105.0, 74.0).unwrap();
        let boards = contacts.iter().map(|c| c.board).max().unwrap() + 1;
        by_bus(contacts, &lands, &(0..boards).collect::<Vec<_>>())
    }

    #[test]
    fn a_board_without_a_reset_cannot_share() {
        let err = plan(&row(4, 0, false)).unwrap_err().to_string();
        assert!(err.contains("no nrst"), "{err}");
    }

    #[test]
    fn few_boards_take_a_cell_each_and_one_reset() {
        // Six boards in a row are six buses of one: a cell each, as
        // without sharing, and one reset line for the lot.
        let (tested, cells, bindings, dropped, mux) = plan(&row(6, 1, true)).unwrap();
        assert_eq!(tested, [0, 1, 2, 3, 4, 5]);
        assert_eq!(mux.buses.len(), 6);
        assert_eq!(mux.resets.len(), 1);
        assert_eq!(mux.resets[0].boards.len(), 6);
        assert!(dropped.is_empty());
        assert_eq!(bindings.len(), 6 * 4);
        let distinct: std::collections::BTreeSet<&Vec<u32>> = cells.iter().collect();
        assert_eq!(distinct.len(), 6);
    }

    #[test]
    fn a_shared_bus_drops_an_analog_line() {
        let with_analog = |boards: u32| {
            let mut contacts = row(boards, 0, true);
            contacts.extend((0..boards).map(|board| PanelContact {
                board,
                refdes: "TP7".into(),
                path: String::new(),
                role: Role::Analog,
                ict: "analog".into(),
                xy: [10.0 + 12.0 * f64::from(board), 36.0],
            }));
            contacts
        };
        let analog = |contacts: &[PanelContact], c: usize| contacts[c].role == Role::Analog;

        // Six boards are six buses of one: each keeps its analog line,
        // on a land of its own.
        let contacts = with_analog(6);
        let (_, _, bindings, dropped, _) = plan(&contacts).unwrap();
        assert!(dropped.is_empty());
        let lands: std::collections::BTreeSet<usize> = bindings
            .iter()
            .filter(|b| analog(&contacts, b.contact))
            .map(|b| b.land.unwrap())
            .collect();
        assert_eq!(lands.len(), 6);

        // Twelve boards share buses, and a shared bus drops the line
        // rather than tie its boards' pads together.
        let contacts = with_analog(12);
        let (_, _, bindings, dropped, mux) = plan(&contacts).unwrap();
        assert!(mux.buses.iter().any(|bus| bus.boards.len() > 1));
        for bus in &mux.buses {
            for &board in &bus.boards {
                let c = (0..contacts.len())
                    .find(|&c| contacts[c].board == board && analog(&contacts, c))
                    .unwrap();
                assert_eq!(dropped.contains(&c), bus.boards.len() > 1, "board {board}");
            }
        }
        let mut nets = std::collections::BTreeSet::new();
        for binding in bindings.iter().filter(|b| analog(&contacts, b.contact)) {
            assert!(nets.insert(&binding.net), "{} is shared", binding.net);
        }
    }

    #[test]
    fn a_row_longer_than_the_bed_is_cut_into_runs() {
        // Twelve boards in one row: no grid has eight buses or fewer with
        // reset lanes to spare, so the row is cut. With three more
        // digital lines a board, a bus cell has no lane to spare, and
        // only a cell without a bus can carry resets.
        let lands = Bed::SwitchyardRev1.lands(105.0, 74.0).unwrap();
        let (tested, _, bindings, dropped, mux) = plan(&row(12, 3, true)).unwrap();
        assert_eq!(tested.len(), 12);
        assert!(mux.buses.len() < 8);
        let bus_cells: Vec<u32> = mux.buses.iter().filter_map(|bus| bus.cell).collect();
        for reset in &mux.resets {
            assert!(!bus_cells.contains(&lands[reset.land].block));
        }
        // One board of a bus on each reset line, and every board on one.
        let mut held: Vec<u32> = mux.resets.iter().flat_map(|r| r.boards.clone()).collect();
        held.sort_unstable();
        assert_eq!(held, tested);
        for bus in &mux.buses {
            for reset in &mux.resets {
                assert!(
                    bus.boards
                        .iter()
                        .filter(|b| reset.boards.contains(b))
                        .count()
                        <= 1
                );
            }
        }
        // S2 and S3 take two of the three other lines; the third has no
        // lane on any bus.
        assert_eq!(dropped.len(), 12);
        assert_eq!(bindings.len(), 12 * 5);
        // No land carries two nets.
        let mut nets: std::collections::BTreeMap<usize, &str> = Default::default();
        for binding in &bindings {
            let net = nets.entry(binding.land.unwrap()).or_insert(&binding.net);
            assert_eq!(*net, binding.net);
        }
    }

    /// A `columns` × `rows` grid of boards, 14 mm by 9 mm apart, each with
    /// a supply, the debug port, a reset and a UART line.
    fn grid(columns: u32, rows: u32) -> Vec<PanelContact> {
        let points = [
            ("TP1", "vusb", Role::Vusb),
            ("TP2", "swclk", Role::Ls),
            ("TP3", "swdio", Role::Ls),
            ("TP4", "nrst", Role::Ls),
            ("TP5", "ls", Role::Ls),
        ];
        (0..columns * rows)
            .flat_map(|board| {
                points
                    .into_iter()
                    .enumerate()
                    .map(move |(k, (refdes, ict, role))| PanelContact {
                        board,
                        refdes: refdes.into(),
                        path: String::new(),
                        role,
                        ict: ict.into(),
                        xy: [
                            5.0 + 14.0 * f64::from(board % columns) + 2.5 * k as f64,
                            4.0 + 9.0 * f64::from(board / columns),
                        ],
                    })
            })
            .collect()
    }

    fn probe(contacts: &[PanelContact], count: Option<usize>) -> Result<Bused> {
        let lands = Bed::SwitchyardRev1.lands(105.0, 74.0).unwrap();
        let boards = contacts.iter().map(|c| c.board).max().unwrap() + 1;
        by_probe(contacts, &lands, &(0..boards).collect::<Vec<_>>(), count)
    }

    #[test]
    fn probe_buses_run_the_long_way_and_supplies_the_short() {
        let lands = Bed::SwitchyardRev1.lands(105.0, 74.0).unwrap();
        let contacts = grid(7, 3);
        let (tested, cells, bindings, dropped, mux) = probe(&contacts, None).unwrap();
        assert_eq!(tested.len(), 21);
        assert!(dropped.is_empty());
        // Three buses of seven, front to back, and nothing of the probe's
        // on a land.
        assert_eq!(mux.buses.len(), 3);
        for (n, bus) in mux.buses.iter().enumerate() {
            assert_eq!(bus.cell, None);
            assert_eq!(
                bus.boards,
                (7 * n as u32..7 * n as u32 + 7).collect::<Vec<_>>()
            );
            assert_eq!(bus.probed, [format!("BUS{n}.TP2"), format!("BUS{n}.TP3")]);
        }
        for binding in &bindings {
            let ict = contacts[binding.contact].ict.as_str();
            assert_eq!(binding.land.is_none(), matches!(ict, "swclk" | "swdio"));
        }
        // Seven supply groups of three, each on a cell's logic supply.
        assert_eq!(mux.supplies.len(), 7);
        let mut fed = std::collections::BTreeSet::new();
        for supply in &mux.supplies {
            assert_eq!(supply.boards.len(), 3);
            assert!(fed.insert(supply.cell));
        }
        for (board, own) in tested.iter().zip(&cells) {
            let supply = mux.supplies.iter().find(|s| s.boards.contains(board));
            assert_eq!(own, &[supply.unwrap().cell]);
        }
        // A reset lane a board and a UART lane a bus: 24 lands, each one
        // net.
        assert_eq!(mux.resets.len(), 21);
        let mut lanes = std::collections::BTreeMap::new();
        for binding in &bindings {
            if let Some(land) = binding.land
                && lands[land].role == Role::Ls
            {
                let net = lanes.entry(land).or_insert(&binding.net);
                assert_eq!(*net, &binding.net);
            }
        }
        assert_eq!(lanes.len(), 21 + 3);
        assert_eq!(bindings.iter().filter(|b| b.net == "BUS1.TP5").count(), 7);
    }

    #[test]
    fn probe_buses_can_be_counted_out() {
        // One probe for the lot; two, which is no row count, cuts runs.
        let contacts = grid(7, 3);
        let (.., mux) = probe(&contacts, Some(1)).unwrap();
        assert_eq!(mux.buses.len(), 1);
        assert_eq!(mux.buses[0].boards.len(), 21);
        let (.., mux) = probe(&contacts, Some(2)).unwrap();
        assert_eq!(mux.buses.len(), 2);
        assert!(probe(&contacts, Some(0)).is_err());
    }

    #[test]
    fn more_resets_than_digital_lanes_fail() {
        // 35 boards want 35 reset lanes and five UART lanes of the bed's 32.
        let err = probe(&grid(7, 5), None).unwrap_err().to_string();
        assert!(err.contains("need 40 digital lines"), "{err}");
        assert!(err.contains("the bed has 32"), "{err}");
    }
}
