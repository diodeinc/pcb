//! Derived views over the IPC layout graph.
//!
//! Nothing in this module is independent IR state: board/panel bounds,
//! profile occurrences, and simple-array descriptions are all computed from
//! the layout graph on demand.

use crate::dialects::ipc::Document;
use crate::dialects::ipc::layout::{
    LayoutMargins, LayoutRepeat, LayoutStep, LayoutStepKind, StepProfile,
};
use crate::geom::{Affine2, BBox};

/// Which geometry a layer extraction materializes.
///
/// Every scope materializes a well-defined image: there is no scope that
/// silently leaves nested `StepRepeat` content out of a layer it claims to
/// describe. The symbolic layout graph is not a scope — it carries no layer
/// artwork at all, and is reached through [`ProfileSet::LayoutBoundaries`]
/// over an extracted layout document instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkScope {
    /// Canonical board-step geometry only.
    Board,
    /// Root array-step geometry only, with no repeated child board materialization.
    ArrayLocal,
    /// Root array and nested non-board array support geometry, excluding board materialization.
    ArraySupport,
    /// Root array-step geometry plus repeated child board/sub-array geometry in array coordinates.
    ArrayFlattened,
}

impl ArtworkScope {
    pub fn profile_set(self) -> ProfileSet {
        match self {
            Self::Board => ProfileSet::BoardOutlines,
            Self::ArrayLocal => ProfileSet::RootOnly,
            Self::ArraySupport => ProfileSet::RootOnly,
            Self::ArrayFlattened => ProfileSet::FabricationOutlines,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileSet {
    /// The canonical board step profile only.
    BoardOutlines,
    /// Physical outlines for manufacturing exports.
    ///
    /// For a panel root, this means the root panel profile plus final board
    /// instance profiles. Nested panel boundaries are intentionally excluded.
    FabricationOutlines,
    /// Every placed profile boundary in the layout graph, including nested
    /// panel/subpanel boundaries.
    LayoutBoundaries,
    /// Only the root step profile.
    RootOnly,
}

pub fn board_bbox(doc: &Document) -> Option<BBox> {
    board_step(doc)
        .map(|(_, step)| step.bbox)
        .filter(|bbox| !bbox.is_empty())
        .or_else(|| {
            layout_steps_by_kind(doc, LayoutStepKind::Board)
                .map(|(_, step)| step.bbox)
                .find(|bbox| !bbox.is_empty())
        })
}

/// The board the root is or first places, else the first board declared: a
/// layout rooted at one of several assembly panels names that panel's board.
pub fn board_step(doc: &Document) -> Option<(u32, &LayoutStep)> {
    let is_board = |index: u32| {
        let step = doc.layout.steps.get(index as usize)?;
        (step.kind == LayoutStepKind::Board).then_some((index, step))
    };
    let root = doc.layout.root_step.and_then(is_board);
    let placed = || {
        let mut instances = doc.layout.instances.iter();
        instances.find_map(|instance| is_board(instance.child_step))
    };
    root.or_else(placed)
        .or_else(|| layout_steps_by_kind(doc, LayoutStepKind::Board).next())
}

pub fn panel_bbox(doc: &Document) -> Option<BBox> {
    root_panel_step(doc)
        .map(|(_, step)| step.bbox)
        .filter(|bbox| !bbox.is_empty())
        .or_else(|| {
            layout_steps_by_kind(doc, LayoutStepKind::Panel)
                .map(|(_, step)| step.bbox)
                .find(|bbox| !bbox.is_empty())
        })
}

pub fn root_step(doc: &Document) -> Option<(u32, &LayoutStep)> {
    let index = doc.layout.root_step?;
    doc.layout
        .steps
        .get(index as usize)
        .map(|step| (index, step))
}

pub fn root_panel_step(doc: &Document) -> Option<(u32, &LayoutStep)> {
    root_step(doc).filter(|(_, step)| step.kind == LayoutStepKind::Panel)
}

pub fn layout_steps_by_kind(
    doc: &Document,
    kind: LayoutStepKind,
) -> impl Iterator<Item = (u32, &LayoutStep)> {
    doc.layout
        .steps
        .iter()
        .enumerate()
        .filter_map(move |(index, step)| (step.kind == kind).then_some((index as u32, step)))
}

fn layout_child_repeats(
    doc: &Document,
    parent_step: u32,
    parent_instance: Option<u32>,
) -> impl Iterator<Item = &LayoutRepeat> {
    doc.layout.repeats.iter().filter(move |repeat| {
        repeat.parent_step == parent_step && repeat.parent_instance == parent_instance
    })
}

/// Indices of the repeat's instances the layout graph holds.
fn layout_repeat_instances(doc: &Document, repeat: &LayoutRepeat) -> impl Iterator<Item = u32> {
    let count = doc.layout.instances.len();
    repeat
        .instances
        .indices()
        .filter(move |&index| (index as usize) < count)
}

pub fn board_step_count(doc: &Document) -> usize {
    layout_steps_by_kind(doc, LayoutStepKind::Board).count()
}

pub fn board_instance_count(doc: &Document) -> usize {
    let steps = &doc.layout.steps;
    doc.layout
        .instances
        .iter()
        .filter_map(|instance| steps.get(instance.child_step as usize))
        .filter(|step| step.kind == LayoutStepKind::Board)
        .count()
}

pub fn panel_step_count(doc: &Document) -> usize {
    layout_steps_by_kind(doc, LayoutStepKind::Panel).count()
}

/// Derived description of a simple rectangular board array: the common
/// `array -> board_cell -> board` or `array -> board` shapes, reported in the
/// root panel's frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SimpleBoardArrayLayout {
    pub board_step: u32,
    pub columns: u32,
    pub rows: u32,
    pub board_width: f64,
    pub board_height: f64,
    pub pitch_x: Option<f64>,
    pub pitch_y: Option<f64>,
    pub board_margin: Option<LayoutMargins>,
    pub edge_rail_width: Option<f64>,
    pub edge_rail: LayoutMargins,
    pub margins: LayoutMargins,
}

const SIMPLE_BOARD_ARRAY_EPSILON: f64 = 1e-6;

pub fn simple_board_array_layout(doc: &Document) -> Option<SimpleBoardArrayLayout> {
    let (array_step_index, array_step) = root_panel_step(doc)?;
    let array_bbox = array_step.bbox;
    if array_bbox.is_empty() || array_bbox.width() <= 0.0 || array_bbox.height() <= 0.0 {
        return None;
    }

    let mut root_repeats = layout_child_repeats(doc, array_step_index, None);
    let array_repeat = root_repeats.next()?;
    if root_repeats.next().is_some()
        || array_repeat.nx == 0
        || array_repeat.ny == 0
        || array_repeat.mirror
    {
        return None;
    }

    // Auto arrays can place their complete, unchanged packing turned as a
    // whole. Recognize that rigid wrapper without treating it as a one-cell array.
    let turns = simple_quarter_turns(array_repeat.angle)?;
    if turns != 0
        && array_repeat.nx == 1
        && array_repeat.ny == 1
        && let Some(array) = simple_turned_packing_array(doc, array_bbox, array_repeat, turns)
    {
        return Some(array);
    }

    let child_step = doc.layout.steps.get(array_repeat.child_step as usize)?;
    match child_step.kind {
        LayoutStepKind::Board => simple_direct_board_array(doc, array_step, array_repeat),
        LayoutStepKind::Panel => simple_board_cell_array(doc, array_step, array_repeat),
        _ => None,
    }
}

fn simple_turned_packing_array(
    doc: &Document,
    array_bbox: BBox,
    wrapper: &LayoutRepeat,
    turns: u32,
) -> Option<SimpleBoardArrayLayout> {
    let packing = doc.layout.steps.get(wrapper.child_step as usize)?;
    let instance = layout_repeat_instances(doc, wrapper).next()?;
    let transform = doc.layout.instances[instance as usize].transform;
    let bounds = packing.bbox.transformed(transform);
    if packing.kind != LayoutStepKind::Panel
        || !simple_array_nearly_zero(bounds.min.distance_to(array_bbox.min))
        || !simple_array_nearly_zero(bounds.max.distance_to(array_bbox.max))
    {
        return None;
    }
    let mut repeats = layout_child_repeats(doc, wrapper.child_step, Some(instance));
    let mut repeat = repeats.next()?.clone();
    if repeats.next().is_some() || repeat.mirror {
        return None;
    }
    repeat.bbox = repeat.bbox.transformed(transform.inverse()?);
    let mut array = simple_board_cell_array(doc, packing, &repeat)?;
    if turns % 2 == 1 {
        std::mem::swap(&mut array.columns, &mut array.rows);
        std::mem::swap(&mut array.board_width, &mut array.board_height);
        std::mem::swap(&mut array.pitch_x, &mut array.pitch_y);
    }
    array.board_margin = array
        .board_margin
        .map(|margins| simple_turn_margins(margins, turns));
    array.edge_rail = simple_turn_margins(array.edge_rail, turns);
    array.margins = simple_turn_margins(array.margins, turns);
    Some(array)
}

fn simple_direct_board_array(
    doc: &Document,
    array_step: &LayoutStep,
    repeat: &LayoutRepeat,
) -> Option<SimpleBoardArrayLayout> {
    let board_step = doc.layout.steps.get(repeat.child_step as usize)?;
    if board_step.kind != LayoutStepKind::Board {
        return None;
    }
    let turns = simple_quarter_turns(repeat.angle)?;
    let (board_width, board_height) =
        simple_turn_dimensions(simple_step_dimensions(board_step)?, turns);
    let instance_count = layout_repeat_instances(doc, repeat).count() as u32;
    if instance_count != repeat.nx.saturating_mul(repeat.ny) || repeat.bbox.is_empty() {
        return None;
    }

    let pitch_x = (repeat.nx > 1)
        .then_some(repeat.dx)
        .filter(|pitch| simple_valid_pitch(*pitch, board_width));
    let pitch_y = (repeat.ny > 1)
        .then_some(repeat.dy)
        .filter(|pitch| simple_valid_pitch(*pitch, board_height));
    if (repeat.nx > 1 && pitch_x.is_none()) || (repeat.ny > 1 && pitch_y.is_none()) {
        return None;
    }

    let margins = simple_margins_between(repeat.bbox, array_step.bbox)?;
    let horizontal_gap = pitch_x.map(|pitch| simple_clamp_zero(pitch - board_width));
    let vertical_gap = pitch_y.map(|pitch| simple_clamp_zero(pitch - board_height));
    let edge_rail_width = simple_edge_rail_width(margins, horizontal_gap, vertical_gap);
    let board_margin =
        edge_rail_width.and_then(|edge| simple_board_margin_from_margins(margins, edge));
    let edge_rail = edge_rail_width.map(simple_margins_all).unwrap_or(margins);

    Some(SimpleBoardArrayLayout {
        board_step: repeat.child_step,
        columns: repeat.nx,
        rows: repeat.ny,
        board_width,
        board_height,
        pitch_x,
        pitch_y,
        board_margin,
        edge_rail_width,
        edge_rail,
        margins,
    })
}

fn simple_board_cell_array(
    doc: &Document,
    array_step: &LayoutStep,
    repeat: &LayoutRepeat,
) -> Option<SimpleBoardArrayLayout> {
    let board_cell_step = doc.layout.steps.get(repeat.child_step as usize)?;
    let (cell_width, cell_height) = simple_step_dimensions(board_cell_step)?;
    // The grid steps in the parent's frame over turned cells.
    let turns = simple_quarter_turns(repeat.angle)?;
    let (span_x, span_y) = simple_turn_dimensions((cell_width, cell_height), turns);
    let pitch_x = (repeat.nx > 1)
        .then_some(repeat.dx)
        .filter(|pitch| simple_valid_pitch(*pitch, span_x));
    let pitch_y = (repeat.ny > 1)
        .then_some(repeat.dy)
        .filter(|pitch| simple_valid_pitch(*pitch, span_y));
    if (repeat.nx > 1 && pitch_x.is_none()) || (repeat.ny > 1 && pitch_y.is_none()) {
        return None;
    }

    let first_cell_instance = layout_repeat_instances(doc, repeat).next()?;
    let mut board_repeats = layout_child_repeats(doc, repeat.child_step, Some(first_cell_instance));
    let board_repeat = board_repeats.next()?;
    // A single placement has no pitch, whatever its `dx` and `dy` say.
    if board_repeats.next().is_some()
        || board_repeat.nx != 1
        || board_repeat.ny != 1
        || !simple_array_nearly_zero(board_repeat.angle)
        || board_repeat.mirror
    {
        return None;
    }

    let board_step = doc.layout.steps.get(board_repeat.child_step as usize)?;
    if board_step.kind != LayoutStepKind::Board {
        return None;
    }
    let (board_width, board_height) = simple_step_dimensions(board_step)?;
    if cell_width + SIMPLE_BOARD_ARRAY_EPSILON < board_width
        || cell_height + SIMPLE_BOARD_ARRAY_EPSILON < board_height
    {
        return None;
    }

    // Where the board really sits in the cell: its repeat places the board's
    // Datum, not its origin, so read the placement back from the instances.
    let board_instance = layout_repeat_instances(doc, board_repeat).next()?;
    let cell_to_root = doc.layout.instances[first_cell_instance as usize].transform;
    let board_to_root = doc.layout.instances[board_instance as usize].transform;
    let board_min = cell_to_root
        .inverse()?
        .concat(board_to_root)
        .transform_point(board_step.bbox.min);
    let board_left = board_min.x - board_cell_step.bbox.min.x;
    let board_bottom = board_min.y - board_cell_step.bbox.min.y;
    let board_margin = simple_board_margin_from_cell(
        board_left,
        board_bottom,
        board_width,
        board_height,
        cell_width,
        cell_height,
    )?;
    let (board_width, board_height) = simple_turn_dimensions((board_width, board_height), turns);

    let edge_margins = simple_margins_between(repeat.bbox, array_step.bbox)?;
    let edge_rail_width = simple_average_if_consistent(vec![
        edge_margins.left,
        edge_margins.right,
        edge_margins.bottom,
        edge_margins.top,
    ]);

    Some(SimpleBoardArrayLayout {
        board_step: board_repeat.child_step,
        columns: repeat.nx,
        rows: repeat.ny,
        board_width,
        board_height,
        pitch_x,
        pitch_y,
        board_margin: Some(simple_turn_margins(board_margin, turns)),
        edge_rail_width,
        edge_rail: edge_margins,
        margins: edge_margins,
    })
}

/// Counterclockwise quarter turns for an angle that is a multiple of 90 degrees.
fn simple_quarter_turns(angle: f64) -> Option<u32> {
    let turns = (angle / 90.0).round();
    simple_array_nearly_equal(angle, turns * 90.0).then(|| (turns as i64).rem_euclid(4) as u32)
}

fn simple_turn_dimensions((width, height): (f64, f64), turns: u32) -> (f64, f64) {
    if turns % 2 == 1 {
        (height, width)
    } else {
        (width, height)
    }
}

/// Margins of a rectangle turned counterclockwise by `turns` quarter turns.
fn simple_turn_margins(margins: LayoutMargins, turns: u32) -> LayoutMargins {
    (0..turns).fold(margins, |m, _| LayoutMargins {
        top: m.right,
        right: m.bottom,
        bottom: m.left,
        left: m.top,
    })
}

fn simple_margins_all(value: f64) -> LayoutMargins {
    LayoutMargins {
        top: value,
        right: value,
        bottom: value,
        left: value,
    }
}

fn simple_step_dimensions(step: &LayoutStep) -> Option<(f64, f64)> {
    (!step.bbox.is_empty() && step.bbox.width() > 0.0 && step.bbox.height() > 0.0)
        .then_some((step.bbox.width(), step.bbox.height()))
}

fn simple_valid_pitch(pitch: f64, span: f64) -> bool {
    pitch.is_finite() && pitch + SIMPLE_BOARD_ARRAY_EPSILON >= span && pitch > 0.0
}

fn simple_board_margin_from_cell(
    board_left: f64,
    board_bottom: f64,
    board_width: f64,
    board_height: f64,
    cell_width: f64,
    cell_height: f64,
) -> Option<LayoutMargins> {
    simple_margins(
        board_left,
        cell_width - board_left - board_width,
        board_bottom,
        cell_height - board_bottom - board_height,
    )
}

fn simple_margins_between(inner: BBox, outer: BBox) -> Option<LayoutMargins> {
    simple_margins(
        inner.min.x - outer.min.x,
        outer.max.x - inner.max.x,
        inner.min.y - outer.min.y,
        outer.max.y - inner.max.y,
    )
}

/// Margins that are none of them negative past the epsilon, clamped to zero.
fn simple_margins(left: f64, right: f64, bottom: f64, top: f64) -> Option<LayoutMargins> {
    [left, right, bottom, top]
        .iter()
        .all(|value| value.is_finite() && *value >= -SIMPLE_BOARD_ARRAY_EPSILON)
        .then(|| LayoutMargins {
            top: simple_clamp_zero(top),
            right: simple_clamp_zero(right),
            bottom: simple_clamp_zero(bottom),
            left: simple_clamp_zero(left),
        })
}

fn simple_edge_rail_width(
    margins: LayoutMargins,
    horizontal_gap: Option<f64>,
    vertical_gap: Option<f64>,
) -> Option<f64> {
    let mut candidates = Vec::new();
    if let Some(gap) = horizontal_gap {
        candidates.push((margins.left + margins.right - gap) / 2.0);
    }
    if let Some(gap) = vertical_gap {
        candidates.push((margins.bottom + margins.top - gap) / 2.0);
    }

    simple_average_if_consistent(candidates)
}

fn simple_board_margin_from_margins(
    margins: LayoutMargins,
    edge_rail_width: f64,
) -> Option<LayoutMargins> {
    simple_margins(
        margins.left - edge_rail_width,
        margins.right - edge_rail_width,
        margins.bottom - edge_rail_width,
        margins.top - edge_rail_width,
    )
}

fn simple_average_if_consistent(candidates: Vec<f64>) -> Option<f64> {
    if candidates.is_empty()
        || candidates
            .iter()
            .any(|candidate| !candidate.is_finite() || *candidate < -SIMPLE_BOARD_ARRAY_EPSILON)
    {
        return None;
    }

    let average = candidates.iter().sum::<f64>() / candidates.len() as f64;
    candidates
        .iter()
        .all(|candidate| simple_array_nearly_equal(*candidate, average))
        .then_some(simple_clamp_zero(average))
}

fn simple_array_nearly_zero(value: f64) -> bool {
    value.abs() <= SIMPLE_BOARD_ARRAY_EPSILON
}

fn simple_array_nearly_equal(a: f64, b: f64) -> bool {
    (a - b).abs() <= SIMPLE_BOARD_ARRAY_EPSILON
}

fn simple_clamp_zero(value: f64) -> f64 {
    if simple_array_nearly_zero(value) {
        0.0
    } else {
        value
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileOccurrenceRole {
    Unplaced,
    RootBoard,
    RootPanel,
    RootStep,
    BoardDefinition,
    BoardInstance,
    PanelInstance,
    StepInstance,
}

#[derive(Debug, Clone, Copy)]
pub struct ProfileOccurrence<'a> {
    pub profile: &'a StepProfile,
    pub step: Option<u32>,
    pub instance: Option<u32>,
    pub transform: Affine2,
    pub role: ProfileOccurrenceRole,
    pub depth: u32,
}

pub fn profile_occurrences_for(
    doc: &Document,
    profile_set: ProfileSet,
) -> Vec<ProfileOccurrence<'_>> {
    if profile_set == ProfileSet::BoardOutlines {
        return board_profile_occurrences(doc);
    }

    let Some((root_index, root)) = root_step(doc) else {
        return doc
            .profiles
            .iter()
            .map(|profile| ProfileOccurrence {
                profile,
                step: None,
                instance: None,
                transform: Affine2::IDENTITY,
                role: ProfileOccurrenceRole::Unplaced,
                depth: 0,
            })
            .collect();
    };

    let mut occurrences = step_profile_occurrences(
        doc,
        (root_index, root),
        None,
        Affine2::IDENTITY,
        root_profile_role(root.kind),
        0,
    )
    .collect::<Vec<_>>();
    if profile_set == ProfileSet::RootOnly {
        return occurrences;
    }

    for (instance_index, instance) in doc.layout.instances.iter().enumerate() {
        let Some(step) = doc.layout.steps.get(instance.child_step as usize) else {
            continue;
        };
        if !include_instance_profiles(profile_set, root.kind, step.kind) {
            continue;
        }

        occurrences.extend(step_profile_occurrences(
            doc,
            (instance.child_step, step),
            Some(instance_index as u32),
            instance.transform,
            instance_profile_role(step.kind),
            instance_depth(doc, instance_index as u32),
        ));
    }
    occurrences
}

/// One placement of a step's profiles.
fn step_profile_occurrences<'a>(
    doc: &'a Document,
    (step_index, step): (u32, &LayoutStep),
    instance: Option<u32>,
    transform: Affine2,
    role: ProfileOccurrenceRole,
    depth: u32,
) -> impl Iterator<Item = ProfileOccurrence<'a>> {
    step.profiles
        .indices()
        .filter_map(|index| doc.profiles.get(index as usize))
        .map(move |profile| ProfileOccurrence {
            profile,
            step: Some(step_index),
            instance,
            transform,
            role,
            depth,
        })
}

fn include_instance_profiles(
    profile_set: ProfileSet,
    root_kind: LayoutStepKind,
    child_kind: LayoutStepKind,
) -> bool {
    match profile_set {
        ProfileSet::FabricationOutlines => {
            root_kind == LayoutStepKind::Panel && child_kind == LayoutStepKind::Board
        }
        ProfileSet::LayoutBoundaries => true,
        ProfileSet::BoardOutlines | ProfileSet::RootOnly => false,
    }
}

fn board_profile_occurrences(doc: &Document) -> Vec<ProfileOccurrence<'_>> {
    let Some(board) = board_step(doc) else {
        return Vec::new();
    };
    let role = if doc.layout.root_step == Some(board.0) {
        ProfileOccurrenceRole::RootBoard
    } else {
        ProfileOccurrenceRole::BoardDefinition
    };
    step_profile_occurrences(doc, board, None, Affine2::IDENTITY, role, 0).collect()
}

fn root_profile_role(kind: LayoutStepKind) -> ProfileOccurrenceRole {
    match kind {
        LayoutStepKind::Board => ProfileOccurrenceRole::RootBoard,
        LayoutStepKind::Panel => ProfileOccurrenceRole::RootPanel,
        _ => ProfileOccurrenceRole::RootStep,
    }
}

fn instance_profile_role(kind: LayoutStepKind) -> ProfileOccurrenceRole {
    match kind {
        LayoutStepKind::Board => ProfileOccurrenceRole::BoardInstance,
        LayoutStepKind::Panel => ProfileOccurrenceRole::PanelInstance,
        _ => ProfileOccurrenceRole::StepInstance,
    }
}

fn instance_depth(doc: &Document, instance_index: u32) -> u32 {
    let mut depth = 1;
    let mut remaining = doc.layout.instances.len();
    let mut parent = doc
        .layout
        .instances
        .get(instance_index as usize)
        .and_then(|instance| instance.parent_instance);

    while let Some(parent_index) = parent {
        if remaining == 0 {
            break;
        }
        remaining -= 1;
        depth += 1;
        parent = doc
            .layout
            .instances
            .get(parent_index as usize)
            .and_then(|instance| instance.parent_instance);
    }
    depth
}
