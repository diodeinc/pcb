//! Extract a panel's ICT contacts, instantiated per board.
//!
//! The board-array file carries the board's components once (in the
//! repeated board step) and the placement grid as step repeats; the BOM
//! carries each component's `Ict` role. A component with a role but not on
//! the `TestPoint_ICT` footprint is a finding ([`audit`]), since its pad
//! may be too small for a pogo, and is probed only under
//! [`Footprints::Any`]. This joins the three into one
//! contact list in the interposer's Y-down sheet frame — one entry per
//! fixture-facing test point per board instance.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use ipc2581::types::{Component, LayerFunction, Side, Step};
use ipc2581::{Ipc2581, Symbol};
use pcb_ir::dialects::assembly::LayoutOccurrenceId;
use pcb_ir::dialects::ipc::{ArtworkScope, Design};
use pcb_ir::geom::{Affine2, Point};

use crate::check::{Code, Finding, Refused};
use crate::geom::distance;
use crate::pattern::Role;

/// One ICT contact of one board instance.
#[derive(Debug, Clone)]
pub struct PanelContact {
    /// Board instance index, in the order the layout places them.
    pub board: u32,
    pub refdes: String,
    /// The component's zen `Path`, when the export carries one.
    pub path: String,
    pub role: Role,
    /// The `ict` name the role was parsed from (`swclk`, `ls`, …).
    pub ict: String,
    /// Position in the Y-down sheet frame.
    pub xy: [f64; 2],
}

/// Parse an `ict` role name into the fixture vocabulary. Low-speed debug
/// roles collapse into [`Role::Ls`] (the contact keeps its `ict` name for
/// beds that pin them); unknown names are `None`.
pub(crate) fn parse_role(name: &str) -> Option<Role> {
    Some(match name {
        "usb_dp" => Role::UsbDp,
        "usb_dm" => Role::UsbDm,
        "vusb" => Role::Vusb,
        "vtarget" => Role::Vtarget,
        "gnd" => Role::Gnd,
        "ls" | "swdio" | "swclk" | "nrst" | "swo" => Role::Ls,
        "analog" => Role::Analog,
        _ => return None,
    })
}

/// The panel's board step and where the panel places each instance of it:
/// the transform from the board's own (Y-up) frame to the sheet's Y-up
/// frame, in the order the layout places them. However deep the array
/// nests the board and however it turns it.
pub(crate) fn board_instances<'a>(
    ipc: &'a Ipc2581,
    design: &Design,
) -> Result<(&'a Step, Vec<Affine2>)> {
    let mut placed: BTreeMap<LayoutOccurrenceId, (u32, Affine2)> = BTreeMap::new();
    for occurrence in design.component_occurrences(ArtworkScope::ArrayFlattened)? {
        if occurrence.id.layout == LayoutOccurrenceId::Root {
            continue;
        }
        let component = &design.components[occurrence.id.component.0 as usize];
        let Some(component_from_local) = component.local_from_component.inverse() else {
            continue;
        };
        placed.entry(occurrence.id.layout).or_insert((
            component.step,
            occurrence.root_from_component.concat(component_from_local),
        ));
    }
    let Some(&(step, _)) = placed.values().next() else {
        bail!("panel has no repeated board step with components");
    };
    if placed.values().any(|&(other, _)| other != step) {
        bail!("panel repeats more than one board step with components");
    }
    let transforms: Vec<Affine2> = placed.into_values().map(|(_, t)| t).collect();
    if transforms.iter().any(|t| t.determinant() < 0.0) {
        bail!("mirrored board instances are not supported");
    }
    let board_step = ipc_step(
        ipc,
        design,
        design.geometry.layout.steps[step as usize].source_step_ref,
    )?;
    Ok((board_step, transforms))
}

/// The parsed file's Step that the design names `name`.
pub(crate) fn ipc_step<'a>(ipc: &'a Ipc2581, design: &Design, name: Symbol) -> Result<&'a Step> {
    let name = design.resolve(name);
    ipc.ecad()
        .context("file has no ECAD section")?
        .cad_data
        .steps
        .iter()
        .find(|step| ipc.resolve(step.name) == name)
        .with_context(|| format!("file has no step `{name}`"))
}

/// A board-frame (Y-up) point on the sheet, Y-down.
pub(crate) fn to_sheet(transform: &Affine2, sheet_height: f64, [x, y]: [f64; 2]) -> [f64; 2] {
    let at = transform.transform_point(Point::new(x, y));
    [at.x, sheet_height - at.y]
}

/// Every board instance's bounding box `[x0, y0, x1, y1]` in the Y-down
/// sheet frame, in the order the layout places them.
pub fn board_outlines(ipc: &Ipc2581, design: &Design, sheet_height: f64) -> Result<Vec<[f64; 4]>> {
    let (board_step, transforms) = board_instances(ipc, design)?;
    let profile = board_step
        .profile
        .as_ref()
        .context("board step has no profile")?;
    let points = profile.polygon.points();
    Ok(transforms
        .iter()
        .map(|transform| {
            points.iter().fold(
                [f64::MAX, f64::MAX, f64::MIN, f64::MIN],
                |[x0, y0, x1, y1], p| {
                    let [x, y] = to_sheet(transform, sheet_height, [p.x, p.y]);
                    [x0.min(x), y0.min(y), x1.max(x), y1.max(y)]
                },
            )
        })
        .collect())
}

/// Extract every board instance's ICT contacts, in the sheet frame seen
/// from the panel's top. `sheet_height` is the panel height used for the
/// Y flip (from [`crate::panel::extract`]).
pub fn extract_contacts(
    ipc: &Ipc2581,
    design: &Design,
    sheet_height: f64,
    footprints: Footprints,
) -> Result<Vec<PanelContact>> {
    let (board_step, transforms) = board_instances(ipc, design)?;

    let found = board_contacts(ipc, board_step, footprints);
    let mut contacts = Vec::new();
    for (board, transform) in transforms.iter().enumerate() {
        for contact in &found {
            contacts.push(PanelContact {
                board: board as u32,
                xy: to_sheet(transform, sheet_height, contact.at),
                ..contact.contact.clone()
            });
        }
    }
    // A fixture probes one face; which one is the caller's to lay down
    // ([`probed_face`]).
    probed_face(ipc, design, footprints)?;
    Ok(contacts)
}

/// The face of the boards the panel's ICT contacts are on, which the
/// fixture probes: the bottom, or the top for a panel to lay face down.
/// Contacts on both faces fail.
pub fn probed_face(ipc: &Ipc2581, design: &Design, footprints: Footprints) -> Result<Side> {
    let (board_step, _) = board_instances(ipc, design)?;
    let found = board_contacts(ipc, board_step, footprints);
    let on = |side: Side| -> Vec<&str> {
        found
            .iter()
            .filter(|contact| contact.side == Some(side))
            .map(|contact| contact.contact.refdes.as_str())
            .collect()
    };
    let (top, bottom) = (on(Side::Top), on(Side::Bottom));
    if let Some(finding) = both_faces("panel", &top, &bottom) {
        return Err(Refused::one(finding).into());
    }
    Ok(if top.is_empty() {
        Side::Bottom
    } else {
        Side::Top
    })
}

/// One probed test point of the board step, in the board's own (Y-up)
/// frame.
pub(crate) struct BoardContact {
    /// The contact, with board 0 and no sheet position yet.
    pub contact: PanelContact,
    pub at: [f64; 2],
    pub side: Option<Side>,
}

/// The finding for test points on both faces of a `what`, when there are
/// some on each.
pub(crate) fn both_faces(what: &str, top: &[&str], bottom: &[&str]) -> Option<Finding> {
    (!top.is_empty() && !bottom.is_empty()).then(|| {
        Finding::new(
            Code::Faces,
            format!(
                "the {what} has ICT contacts on both faces (top: {}; bottom: {}); a fixture \
                 probes one",
                top.join(", "),
                bottom.join(", ")
            ),
        )
        .on(top.iter().chain(bottom).copied())
    })
}

/// The board step's test points that `footprints` admits and that a pogo
/// can reach without crowding another, in component order. What it leaves
/// out, and why, is [`audit`]'s to say.
pub(crate) fn board_contacts(
    ipc: &Ipc2581,
    board_step: &Step,
    footprints: Footprints,
) -> Vec<BoardContact> {
    let roles = bom_roles(ipc, footprints);
    let located = || {
        board_step.components.iter().filter_map(|component| {
            let refdes = ipc.resolve(component.ref_des?);
            let role = roles.get(refdes)?;
            Some((component, refdes, role))
        })
    };
    let points: Vec<(&str, [f64; 2], bool)> = located()
        .map(|(component, refdes, role)| {
            let at = [component.location.x, component.location.y];
            (refdes, at, role.fitted)
        })
        .collect();
    let dropped = crowded(&points);
    located()
        .filter(|(_, refdes, _)| !dropped.contains_key(*refdes))
        .filter_map(|(component, refdes, BomRole { ict, path, .. })| {
            let role = parse_role(ict)?;
            Some(BoardContact {
                contact: PanelContact {
                    board: 0,
                    refdes: refdes.to_string(),
                    path: path.clone(),
                    role,
                    ict: ict.clone(),
                    xy: [0.0, 0.0],
                },
                at: [component.location.x, component.location.y],
                side: component_side(ipc, component),
            })
        })
        .collect()
}

/// The copper face a component is placed on, when its layer names one.
pub(crate) fn component_side(ipc: &Ipc2581, component: &Component) -> Option<Side> {
    let ecad = ipc.ecad()?;
    ecad.cad_data
        .layers
        .iter()
        .find(|layer| {
            layer.name == component.layer_ref && layer.layer_function == LayerFunction::Conductor
        })
        .and_then(|layer| layer.side)
}

/// Which footprints of test points with an `Ict` role get a pogo.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Footprints {
    /// Only the TestPoint ICT variant's footprint; others are skipped.
    #[default]
    IctOnly,
    /// Any footprint.
    Any,
}

/// A test point's BOM role: its `Ict` name, zen path, and whether it sits
/// on the TestPoint ICT footprint.
#[derive(Debug, Clone)]
pub(crate) struct BomRole {
    pub ict: String,
    pub path: String,
    /// The footprint, when the BOM names one.
    pub package: Option<String>,
    pub fitted: bool,
}

/// A BOM item's `Ict` role and zen path, when it has a role.
fn item_role(ipc: &Ipc2581, item: &ipc2581::types::BomItem) -> Option<(String, String)> {
    let chars = item.characteristics.as_ref()?;
    let mut ict = None;
    let mut path = String::new();
    for textual in &chars.textuals {
        let (Some(name), Some(value)) = (textual.name, textual.value) else {
            continue;
        };
        let name = ipc.resolve(name);
        if name.eq_ignore_ascii_case("ict") {
            ict = Some(ipc.resolve(value).to_string());
        } else if name.eq_ignore_ascii_case("path") {
            path = ipc.resolve(value).to_string();
        }
    }
    Some((ict?, path))
}

/// The test points each BOM item with a role lists, where it lists more
/// than one, and the role. An export that groups parts alike in value
/// and footprint, as KiCad's does unless told to group by `Path`, puts
/// every ICT test point in one item: all then carry the first one's role
/// and path, whatever their own are.
fn merged(ipc: &Ipc2581) -> Vec<(Vec<String>, String)> {
    let Some(bom) = ipc.bom() else {
        return Vec::new();
    };
    bom.items
        .iter()
        .filter_map(|item| {
            let (ict, _) = item_role(ipc, item)?;
            let mut points: Vec<String> = item
                .reference_designators()
                .map(|ref_des| ipc.resolve(ref_des.name).to_string())
                .filter(|refdes| !refdes.is_empty())
                .collect();
            points.sort_by_key(|refdes| natural(refdes));
            (points.len() > 1).then_some((points, ict))
        })
        .collect()
}

/// Designator → role from the BOM, for the test points `footprints`
/// admits.
pub(crate) fn bom_roles(ipc: &Ipc2581, footprints: Footprints) -> BTreeMap<String, BomRole> {
    let mut roles = BTreeMap::new();
    let Some(bom) = ipc.bom() else {
        return roles;
    };
    for item in &bom.items {
        let Some((ict, path)) = item_role(ipc, item) else {
            continue;
        };
        for ref_des in item.reference_designators() {
            let refdes = ipc.resolve(ref_des.name).to_string();
            if refdes.is_empty() {
                continue;
            }
            let package = ref_des.package_ref.map(|package| ipc.resolve(package));
            let fitted = package.is_some_and(is_ict_package);
            if !fitted && footprints == Footprints::IctOnly {
                continue;
            }
            roles.insert(
                refdes,
                BomRole {
                    ict: ict.clone(),
                    path: path.clone(),
                    package: package.map(str::to_string),
                    fitted,
                },
            );
        }
    }
    roles
}

/// The pitch two pogos need: their courtyards may touch, not overlap.
pub const MIN_POGO_PITCH_MM: f64 = 2.0 * crate::pogo::COURTYARD_RADIUS_MM;

/// The test points off the ICT footprint to leave unprobed because a pogo
/// on them would crowd another contact: closer than
/// [`MIN_POGO_PITCH_MM`], centre to centre, in the board's own frame.
/// ICT-footprint points always keep theirs; the rest are admitted fewest
/// conflicts first (then by designator), each only if it clears every
/// point already admitted. Each one dropped, with the point it crowds
/// and their pitch.
pub(crate) fn crowded(points: &[(&str, [f64; 2], bool)]) -> BTreeMap<String, (String, f64)> {
    let near = |a: [f64; 2], b: [f64; 2]| distance(a, b) < MIN_POGO_PITCH_MM - 1e-6;
    let mut kept: Vec<(&str, [f64; 2])> = points
        .iter()
        .filter(|(_, _, fitted)| *fitted)
        .map(|(refdes, at, _)| (*refdes, *at))
        .collect();
    let mut loose: Vec<(usize, &str, [f64; 2])> = points
        .iter()
        .filter(|(_, _, fitted)| !*fitted)
        .map(|(refdes, at, _)| {
            let conflicts = points
                .iter()
                .filter(|(other, at2, _)| other != refdes && near(*at, *at2))
                .count();
            (conflicts, *refdes, *at)
        })
        .collect();
    loose.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| natural(a.1).cmp(&natural(b.1))));
    let mut dropped = BTreeMap::new();
    for (_, refdes, at) in loose {
        if let Some((other, at2)) = kept.iter().find(|(_, at2)| near(at, *at2)) {
            dropped.insert(refdes.to_string(), (other.to_string(), distance(at, *at2)));
        } else {
            kept.push((refdes, at));
        }
    }
    dropped
}

/// What the board step's test points get wrong whatever the bed: a role
/// on a footprint that is not the TestPoint ICT variant, points under the
/// pogo pitch, and roles nobody knows. `footprints` decides which are
/// probed all the same, and so what each finding says happens.
pub(crate) fn audit(ipc: &Ipc2581, board_step: &Step, footprints: Footprints) -> Vec<Finding> {
    let roles = bom_roles(ipc, Footprints::Any);
    let located: Vec<(&str, [f64; 2], &BomRole)> = board_step
        .components
        .iter()
        .filter_map(|component| {
            let refdes = ipc.resolve(component.ref_des?);
            let at = [component.location.x, component.location.y];
            Some((refdes, at, roles.get(refdes)?))
        })
        .collect();
    let admitted: Vec<(&str, [f64; 2], &BomRole)> = located
        .iter()
        .filter(|(_, _, role)| role.fitted || footprints == Footprints::Any)
        .copied()
        .collect();
    let points: Vec<(&str, [f64; 2], bool)> = admitted
        .iter()
        .map(|&(refdes, at, role)| (refdes, at, role.fitted))
        .collect();
    let dropped = crowded(&points);

    let mut findings = Vec::new();
    for (points, role) in merged(ipc) {
        findings.push(
            Finding::new(
                Code::Merged,
                format!(
                    "{} are one BOM item in this export, so each has the role `{role}` whatever \
                     its own is; export the board with `kicad-cli pcb export ipc2581 \
                     --bom-col-int-id Path`, which keeps each test point's own role",
                    points.join(", ")
                ),
            )
            .on(points),
        );
    }
    // A pad not sized for a pogo may be missed once tolerances stack up,
    // or crowd its neighbours: said whether it is probed or not.
    for (refdes, _, role) in located.iter().filter(|(_, _, role)| !role.fitted) {
        let action = match footprints {
            Footprints::IctOnly => "not probed (pass --probe-non-ict-footprints to probe it)",
            Footprints::Any => "probing it anyway, but its pad may be too small for a pogo",
        };
        findings.push(
            Finding::new(
                Code::Footprint,
                format!(
                    "{refdes} has ict role `{}` but footprint `{}`, not the TestPoint ICT \
                     variant; {action}",
                    role.ict,
                    role.package.as_deref().unwrap_or("none")
                ),
            )
            .on([*refdes]),
        );
    }
    for (refdes, (other, pitch)) in &dropped {
        findings.push(
            Finding::new(
                Code::Pitch,
                format!(
                    "{refdes} not probed: {pitch:.2} mm from {other}, under the \
                     {MIN_POGO_PITCH_MM:.1} mm pogo pitch"
                ),
            )
            .on([refdes.as_str(), other.as_str()]),
        );
    }
    let probed: Vec<(&str, [f64; 2], &BomRole)> = admitted
        .into_iter()
        .filter(|(refdes, _, _)| !dropped.contains_key(*refdes))
        .collect();
    // What is left under the pitch is on the ICT footprint, and probed:
    // nothing yields, and the two pogos' lands meet. A pogo stands only
    // on a point whose role a bed knows, and never two on a pair known to
    // be on opposite faces; a point whose layer names no face may be on
    // either.
    let sides: BTreeMap<&str, Option<Side>> = board_step
        .components
        .iter()
        .filter_map(|component| {
            let refdes = ipc.resolve(component.ref_des?);
            Some((refdes, component_side(ipc, component)))
        })
        .collect();
    let pogos: Vec<(&str, [f64; 2])> = probed
        .iter()
        .filter(|(_, _, role)| parse_role(&role.ict).is_some())
        .map(|(refdes, at, _)| (*refdes, *at))
        .collect();
    for (i, (a, at)) in pogos.iter().enumerate() {
        for (b, at2) in &pogos[i + 1..] {
            let pitch = distance(*at, *at2);
            let face = |refdes: &str| sides.get(refdes).copied().flatten();
            let opposite = matches!(
                (face(a), face(b)),
                (Some(Side::Top), Some(Side::Bottom)) | (Some(Side::Bottom), Some(Side::Top))
            );
            if !opposite && pitch < MIN_POGO_PITCH_MM - 1e-6 {
                findings.push(
                    Finding::new(
                        Code::Pitch,
                        format!(
                            "{a} and {b} are {pitch:.2} mm apart, under the \
                             {MIN_POGO_PITCH_MM:.1} mm pogo pitch; both are probed, and their \
                             pogos crowd each other"
                        ),
                    )
                    .on([*a, *b]),
                );
            }
        }
    }
    for (refdes, _, role) in &probed {
        if parse_role(&role.ict).is_none() {
            findings.push(
                Finding::new(
                    Code::Role,
                    format!("skipped {refdes}: unrecognized ict role {}", role.ict),
                )
                .on([*refdes]),
            );
        }
    }
    findings
}

/// A designator's sort key: its letters, then its number.
fn natural(refdes: &str) -> (String, u64) {
    let split = refdes
        .find(|c: char| c.is_ascii_digit())
        .unwrap_or(refdes.len());
    (
        refdes[..split].to_string(),
        refdes[split..].parse().unwrap_or(0),
    )
}

/// The `TestPoint` ICT variant's footprint, allowing the `_<n>` suffix
/// board-array creation appends when deduplicating package names.
/// Mirrors `pcb_ipc2581_tools::commands::ict::is_ict_package`.
fn is_ict_package(name: &str) -> bool {
    const FOOTPRINT: &str = "TestPoint_ICT";
    match name.strip_prefix(FOOTPRINT) {
        Some("") => true,
        Some(rest) => rest
            .strip_prefix('_')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crowded_pads_yield_to_ict_footprints_and_to_each_other() {
        // TP1 is the ICT footprint; TP2 sits 2.5 mm from it, so it goes.
        // TP3 and TP4 are 2.2 mm apart, clear of TP1: TP4 also crowds TP5,
        // so TP3 (one conflict) is admitted first and TP4 goes; TP5, 3 mm
        // from TP4 and clear of the rest, stays.
        let points = [
            ("TP1", [0.0, 0.0], true),
            ("TP2", [2.5, 0.0], false),
            ("TP3", [10.0, 0.0], false),
            ("TP4", [12.2, 0.0], false),
            ("TP5", [14.0, 0.0], false),
        ];
        let dropped: Vec<String> = crowded(&points).into_keys().collect();
        assert_eq!(dropped, ["TP2", "TP4"]);
    }

    #[test]
    fn spaced_pads_and_crowded_ict_footprints_are_all_kept() {
        let points = [
            ("TP1", [0.0, 0.0], true),
            ("TP2", [2.0, 0.0], true),
            ("TP3", [5.0, 0.0], false),
        ];
        assert!(crowded(&points).is_empty());
    }
}
