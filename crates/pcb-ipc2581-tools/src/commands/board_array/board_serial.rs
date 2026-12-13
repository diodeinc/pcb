//! Where each board's own serial is marked after fabrication: one square on
//! one side, sized for a QR code and declared on the board cell, so the
//! board Step stays as its designer released it.
//!
//! The mark is an inverse QR code: its dark modules are printed light and its
//! light ones are the bare solder mask. The square is the symbol alone, and
//! the mask around it is the symbol's quiet zone, so that is kept bare too.
//! A design's QR part is the place when it leaves the board bare there and
//! around it, which a part filled with legend ink does not. Otherwise it is
//! the clearest free square on the top, else on the bottom, else nowhere.

use pcb_ir::dialects::Side as Face;
use pcb_ir::dialects::ipc::{
    ArtworkScope, ComponentDefinition, FeatureSpan, LayerId, side_for_layer,
};
use pcb_ir::import::ipc2581::package_outline_contour;

use super::*;
use crate::generated::SerialMarking;
use crate::geometry::composite::outer_copper;

/// A version 1 QR code, which holds a serial's link.
const SYMBOL: &str = "qr_21x21";
/// The symbol's modules a side.
const SYMBOL_MODULES: f64 = 21.0;
/// The modules of quiet zone a QR code keeps around it.
const QUIET_MODULES: f64 = 4.0;
/// The smallest module a QR part is used with: a part turned too far holds
/// a smaller symbol than a free square would.
const MIN_MODULE_MM: f64 = 0.2;
/// The side of an area placed here; a design's QR part may be larger.
const DEFAULT_SIDE_MM: f64 = 5.0;
/// Room past which a place is no better for having more.
const AMPLE_ROOM_MM: f64 = 1.0;
/// How far apart the places tried are.
const LATTICE_MM: f64 = 0.25;
/// The bare board kept around an area placed here, in steps of the lattice:
/// 1 mm on every side, square at its corners as a quiet zone is, which also
/// keeps the area off the board's edge, where tabs break off.
const MARGIN_STEPS: usize = 4;
const _: () = assert!(MARGIN_STEPS as f64 * LATTICE_MM >= quiet_mm(DEFAULT_SIDE_MM));

/// A square on one side, in the board's frame.
struct Area {
    face: Face,
    bounds: BBox,
}

/// Declare the area each board's serial is marked in, when the board has
/// room for one. `board_to_cell` moves the board's frame into its cell's.
pub(super) fn add_board_serial_area(
    geometry: &mut BoardArrayGeneratedGeometry,
    used_layer_names: &mut HashSet<String>,
    ipc: &Ipc2581,
    board_to_cell: Point,
    resolution: Resolution,
) -> Result<()> {
    let design = import_design(ipc, resolution)?;
    let Some(area) = find(ipc, &design, resolution)? else {
        return Ok(());
    };
    let side = if area.face == Face::Bottom {
        Side::Bottom
    } else {
        Side::Top
    };
    let layer = geometry.marking_layer(used_layer_names, side);
    let bounds = BBox::new(
        area.bounds.min + board_to_cell,
        area.bounds.max + board_to_cell,
    );
    let features =
        crate::copper_balance::ipc_region_features(&ContourSet::rectangle(bounds, resolution))?;
    geometry
        .add_layer_feature(GeneratedFeatureScope::BoardCell, &layer, features)
        .serial_marking = Some(SerialMarking::BoardQr {
        symbol: SYMBOL,
        module_mm: module_mm(bounds.width()),
    });
    Ok(())
}

/// The widest module, to a micrometer, the symbol fits a square of this
/// side with.
fn module_mm(side_mm: f64) -> f64 {
    ((side_mm + EPSILON) / SYMBOL_MODULES * 1000.0).floor() / 1000.0
}

/// The quiet zone around a symbol of this side: bare mask this far out.
const fn quiet_mm(side_mm: f64) -> f64 {
    QUIET_MODULES * side_mm / SYMBOL_MODULES
}

fn find(ipc: &Ipc2581, design: &Design, resolution: Resolution) -> Result<Option<Area>> {
    let substrate = eligibility::board_substrate(design, resolution)?;
    if let Some(area) = part_area(design, &substrate, resolution)? {
        return Ok(Some(area));
    }
    // Courtyards say where the parts sit; without usable ones, or with one
    // the source left incomplete, no square is known to be free.
    let Ok((courtyards, _)) = eligibility::validate_courtyard_references(ipc)
        .and_then(|()| eligibility::courtyard_evidence(design, resolution))
    else {
        return Ok(None);
    };
    // A hole is in the way where it is open: a via under the mask is not.
    // A stackup that cannot tell what covers a hole leaves each one in the way
    // on the sides it reaches. Outer copper tells how deep a hole goes; without
    // it every hole counts.
    let open = match outer_copper(design) {
        Ok(copper) => Some(
            (design.surface_openings(ArtworkScope::Board, copper, resolution))
                .or_else(|_| design.surface_drills(ArtworkScope::Board, copper, resolution))?,
        ),
        Err(_) => None,
    };
    for (index, face) in [Face::Top, Face::Bottom].into_iter().enumerate() {
        let mut taken = side_image(design, face, resolution, |function| {
            matches!(
                function,
                LayerFunction::Silkscreen
                    | LayerFunction::Legend
                    | LayerFunction::Soldermask
                    | LayerFunction::Rout
            ) || function == LayerFunction::Drill && open.is_none()
        })?;
        if let Some(open) = &open {
            taken.union_assign(&open[index])?;
        }
        taken.union_assign(&part_outlines(design, face, resolution)?)?;
        for courtyard in (courtyards.iter()).filter(|courtyard| on_face(courtyard.side, face)) {
            taken.union_assign(&courtyard.region)?;
        }
        if let Some(bounds) = clearest_square(&substrate, &taken) {
            return Ok(Some(Area { face, bounds }));
        }
    }
    Ok(None)
}

/// Whether what is on `side` is on `face`: a layer that names neither face,
/// as a mask on side ALL, is on both.
fn on_face(side: Face, face: Face) -> bool {
    side == face || side == Face::None
}

/// Whether what a drill or rout layer cuts opens onto `face`: all does but
/// that of a layer whose span is known to stop short of the side's outer
/// copper, as a cavity cut into the other side.
fn opens_onto(design: &Design, layer: &ipc2581::types::Layer, face: Face) -> bool {
    let (Some(span), Ok(copper)) = (layer.span, outer_copper(design)) else {
        return true;
    };
    let span = FeatureSpan::FromTo {
        from: span.from_layer,
        to: span.to_layer,
    };
    let surface = copper[usize::from(face == Face::Bottom)];
    (design.span_opens_onto(span, surface, copper)).unwrap_or(true)
}

/// What the board's layers of these functions draw on one side, with what
/// those that cut the board open onto it.
fn side_image(
    design: &Design,
    face: Face,
    resolution: Resolution,
    functions: impl Fn(LayerFunction) -> bool,
) -> Result<ContourSet> {
    let mut image = ContourSet::empty(resolution);
    for (index, layer) in design.layer_definitions.iter().enumerate() {
        let on = match layer.layer_function {
            LayerFunction::Drill | LayerFunction::Rout => opens_onto(design, layer, face),
            _ => on_face(side_for_layer(layer.side), face),
        };
        if functions(layer.layer_function) && on {
            image.union_assign(&design.composed_layer_image(
                LayerId(index as u32),
                ArtworkScope::Board,
                resolution,
            )?)?;
        }
    }
    Ok(image)
}

/// The side a part is mounted on.
fn part_face(design: &Design, component: &ComponentDefinition) -> Option<Face> {
    (design.layer_definitions.iter())
        .find(|layer| layer.name == component.source.layer_ref)
        .map(|layer| side_for_layer(layer.side))
        .filter(|face| matches!(face, Face::Top | Face::Bottom))
}

/// Where one side's parts sit by their packages' outlines, which is all that
/// says so of a part with no courtyard.
fn part_outlines(design: &Design, face: Face, resolution: Resolution) -> Result<ContourSet> {
    let mut outlines = Vec::new();
    for occurrence in design.component_occurrences(ArtworkScope::Board)? {
        let Some(component) = design.component_definition(occurrence.id.component) else {
            continue;
        };
        let outline = (component.package)
            .and_then(|package| design.package_definition(package))
            .and_then(|package| package.source.outline.as_ref());
        if let (Some(outline), Some(to_board), Some(on)) = (
            outline,
            occurrence.board_from_component,
            part_face(design, component),
        ) && on == face
        {
            outlines.push(package_outline_contour(outline).transformed(to_board));
        }
    }
    Ok(ContourSet::from_filled_contours(&outlines, resolution)?)
}

/// The first QR part of the design that leaves the board bare for a mark,
/// with it and the quiet zone around it on the board and free of legend ink:
/// the square of its size, or the largest upright one inside it when the part
/// is turned.
fn part_area(
    design: &Design,
    substrate: &ContourSet,
    resolution: Resolution,
) -> Result<Option<Area>> {
    for occurrence in design.component_occurrences(ArtworkScope::Board)? {
        let Some(component) = design.component_definition(occurrence.id.component) else {
            continue;
        };
        let Some(part_side_mm) = (component.source.package_ref)
            .and_then(|package| qr_part_side_mm(design.resolve(package)))
        else {
            continue;
        };
        let Some(face) = part_face(design, component) else {
            continue;
        };
        let Some(to_board) = occurrence.board_from_component else {
            continue;
        };
        let center = to_board.transform_point(Point::ZERO);
        let along = to_board.transform_point(Point::new(1.0, 0.0)) - center;
        let half = part_side_mm / (along.x.abs() + along.y.abs()) / 2.0;
        if module_mm(2.0 * half) + EPSILON < MIN_MODULE_MM {
            continue;
        }
        let square = |half: f64| {
            let half = Point::new(half, half);
            ContourSet::rectangle(BBox::new(center - half, center + half), resolution)
        };
        let legend = side_image(design, face, resolution, |function| {
            matches!(function, LayerFunction::Silkscreen | LayerFunction::Legend)
        })?;
        let bare = square(half + quiet_mm(2.0 * half));
        if bare.difference(substrate)?.is_empty() && legend.intersection(&bare)?.is_empty() {
            return Ok(Some(Area {
                face,
                bounds: square(half).bbox(),
            }));
        }
    }
    Ok(None)
}

/// The side of a stdlib `QR` part, from its footprint's name, as `QR_5mm`.
fn qr_part_side_mm(package: &str) -> Option<f64> {
    let (side, _) = package.strip_prefix("QR_")?.split_once("mm")?;
    side.parse()
        .ok()
        .filter(|side: &f64| side.is_finite() && *side > 0.0)
}

/// The square of the default side whose margin is inside `substrate` and
/// clear of `taken` with the most room to spare, up to ample room; among
/// equals, the one nearest the board's middle.
///
/// Squares are tried on a lattice, each with its margin. Every point of one
/// is within half a lattice diagonal of a lattice point in it, so one whose
/// lattice points all have that much room to spare is clear throughout.
fn clearest_square(substrate: &ContourSet, taken: &ContourSet) -> Option<BBox> {
    let bounds = substrate.bbox();
    let span = (DEFAULT_SIDE_MM / LATTICE_MM).round() as usize + 2 * MARGIN_STEPS;
    let count = |length_mm: f64| ((length_mm + EPSILON) / LATTICE_MM).floor() as usize + 1;
    if substrate.is_empty() {
        return None;
    }
    let (columns, rows) = (count(bounds.width()), count(bounds.height()));
    if columns <= span || rows <= span {
        return None;
    }
    let board = substrate.prepare_query();
    let taken = (!taken.is_empty()).then(|| taken.prepare_query());
    let reach = LATTICE_MM * std::f64::consts::FRAC_1_SQRT_2;
    let at = |column: usize, row: usize| {
        Point::new(
            bounds.min.x + column as f64 * LATTICE_MM,
            bounds.min.y + row as f64 * LATTICE_MM,
        )
    };

    // The room each lattice point has beyond what a square over it needs.
    let mut room = vec![f64::NEG_INFINITY; columns * rows];
    for row in 0..rows {
        for column in 0..columns {
            let point = at(column, row);
            let Some(inside) = board.signed_distance(point).map(|edge| -edge.mm) else {
                continue;
            };
            let clear = (taken.as_ref())
                .and_then(|taken| taken.signed_distance(point))
                .map_or(f64::INFINITY, |taken| taken.mm);
            room[row * columns + column] = inside.min(clear) - reach;
        }
    }
    // The least room over each square's lattice points: along its rows,
    // then across them.
    let least = |values: &[f64]| values.iter().copied().fold(f64::INFINITY, f64::min);
    let wide = columns - span;
    let along: Vec<f64> = (0..rows)
        .flat_map(|row| {
            let room = &room[row * columns..(row + 1) * columns];
            (0..wide).map(move |column| least(&room[column..=column + span]))
        })
        .collect();

    let middle = bounds.center();
    let mut best: Option<(f64, f64, Point)> = None;
    for row in 0..rows - span {
        for column in 0..wide {
            let room = (row..=row + span)
                .map(|row| along[row * wide + column])
                .fold(f64::INFINITY, f64::min);
            if room < 0.0 {
                continue;
            }
            let room = room.min(AMPLE_ROOM_MM);
            let corner = at(column + MARGIN_STEPS, row + MARGIN_STEPS);
            let off = (corner.x + DEFAULT_SIDE_MM / 2.0 - middle.x)
                .hypot(corner.y + DEFAULT_SIDE_MM / 2.0 - middle.y);
            if best.is_none_or(|(most, nearest, _)| {
                room > most || (room == most && off < nearest - EPSILON)
            }) {
                best = Some((room, off, corner));
            }
        }
    }
    best.map(|(_, _, corner)| {
        BBox::new(
            corner,
            corner + Point::new(DEFAULT_SIDE_MM, DEFAULT_SIDE_MM),
        )
    })
}
