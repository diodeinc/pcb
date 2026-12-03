use crate::geom::{Affine2, BBox, Span};
use ipc2581::Symbol;

/// Name of the root Step of a generated fabrication panel.
pub const FAB_PANEL_STEP_NAME: &str = "fab_panel";

/// Canonical IPC layout graph, mirroring IPC-2581 panelization: reusable
/// `Step` definitions placed by `StepRepeat`s. Flattened board or
/// board-array geometry is a derived view, not independent IR state.
#[derive(Debug, Clone, Default)]
pub struct LayoutGraph {
    /// Root step selected by IPC Content/StepRef or by parser fallback.
    pub root_step: Option<u32>,
    /// Reusable step definitions. Indices are referenced by repeats and instances.
    pub steps: Vec<LayoutStep>,
    /// Compact parent-to-child repeat records. Instances for one repeat are contiguous.
    pub repeats: Vec<LayoutRepeat>,
    /// Materialized placements. Nested panel children reference their parent instance.
    pub instances: Vec<LayoutInstance>,
}

impl LayoutGraph {
    /// The part of the graph that `instance` places, rooted at its step and
    /// in that step's own frame, as if the file were about that step: one
    /// assembly panel of a fabrication panel drawn on its own.
    pub fn rooted_at(&self, instance: u32) -> Option<Self> {
        let root = self.instances.get(instance as usize)?;
        let frame = root.transform.inverse()?;
        let mut graph = Self {
            root_step: Some(root.child_step),
            steps: self.steps.clone(),
            ..Self::default()
        };
        // Each placement with the index its copy takes, `None` for the root,
        // taken depth first in repeat order, as the file is walked.
        let mut parents = vec![(instance, None)];
        while let Some((old, new)) = parents.pop() {
            let mut children = Vec::new();
            for repeat in self.repeats.iter() {
                if repeat.parent_instance != Some(old) {
                    continue;
                }
                let repeat_index = graph.repeats.len() as u32;
                let first = graph.instances.len() as u32;
                for index in repeat.instances.indices() {
                    let child = self.instances.get(index as usize)?;
                    children.push((index, Some(graph.instances.len() as u32)));
                    graph.instances.push(LayoutInstance {
                        repeat: repeat_index,
                        parent_instance: new,
                        transform: frame.concat(child.transform),
                        bbox: child.bbox.transformed(frame),
                        ..child.clone()
                    });
                }
                graph.repeats.push(LayoutRepeat {
                    parent_instance: new,
                    instances: Span::new(first, graph.instances.len() as u32 - first),
                    bbox: repeat.bbox.transformed(frame),
                    ..repeat.clone()
                });
            }
            parents.extend(children.into_iter().rev());
        }
        Some(graph)
    }
}

/// Reusable IPC step definition.
///
/// A step owns its local profile/layer features. A board array is represented
/// by a panel step with child board instances, not by duplicating board data.
#[derive(Debug, Clone)]
pub struct LayoutStep {
    pub source_step_ref: Symbol,
    pub kind: LayoutStepKind,
    pub purpose: LayoutPurpose,
    /// Spans `doc.profiles`.
    pub profiles: Span,
    pub bbox: BBox,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutStepKind {
    Board,
    Panel,
    Coupon,
    Tooling,
    Ic,
    Unknown,
}

/// Manufacturing purpose of a layout step after source interpretation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LayoutPurpose {
    #[default]
    Product,
    FabricationPanel,
}

/// Compact placement edge from a parent step or parent instance to a child step.
#[derive(Debug, Clone)]
pub struct LayoutRepeat {
    pub parent_step: u32,
    pub parent_instance: Option<u32>,
    pub child_step: u32,
    pub source_step_ref: Symbol,
    pub x: f64,
    pub y: f64,
    pub nx: u32,
    pub ny: u32,
    pub dx: f64,
    pub dy: f64,
    pub angle: f64,
    pub mirror: bool,
    /// Spans `doc.layout.instances`.
    pub instances: Span,
    pub bbox: BBox,
}

/// One materialized placement of a child step.
///
/// `transform` maps from the child step's local coordinate system into the
/// root layout coordinate system.
#[derive(Debug, Clone)]
pub struct LayoutInstance {
    pub repeat: u32,
    pub parent_instance: Option<u32>,
    pub child_step: u32,
    pub source_step_ref: Symbol,
    pub transform: Affine2,
    pub repeat_index_x: u32,
    pub repeat_index_y: u32,
    pub bbox: BBox,
}

/// A step's physical outline: one outer path plus material cutouts.
#[derive(Debug, Clone)]
pub struct StepProfile {
    /// Index into `doc.arena.paths`.
    pub outer_path: u32,
    /// Spans `doc.profile_cutouts`.
    pub cutouts: Span,
    pub bbox: BBox,
}

#[derive(Debug, Clone)]
pub struct StepProfileCutout {
    /// Index into `doc.arena.paths`.
    pub path: u32,
    pub bbox: BBox,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutMargins {
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
    pub left: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An assembly panel placing subpanel A, then subpanel B, each with a
    /// board of its own, re-rooted: A's board comes first, as in the file.
    #[test]
    fn a_rooted_layout_keeps_its_placements_depth_first() {
        let mut names = ipc2581::Interner::new();
        let mut step = |name: &str, kind| LayoutStep {
            source_step_ref: names.intern(name),
            kind,
            purpose: LayoutPurpose::Product,
            profiles: Span::new(0, 0),
            bbox: BBox::empty(),
        };
        let steps = vec![
            step("fab_panel", LayoutStepKind::Panel),
            step("assembly", LayoutStepKind::Panel),
            step("a", LayoutStepKind::Panel),
            step("b", LayoutStepKind::Panel),
            step("board_a", LayoutStepKind::Board),
            step("board_b", LayoutStepKind::Board),
        ];
        // (parent instance, child step) of each placement, one per repeat.
        let placements = [
            (None, 1),
            (Some(0), 2),
            (Some(0), 3),
            (Some(1), 4),
            (Some(2), 5),
        ];
        let mut graph = LayoutGraph {
            root_step: Some(0),
            steps,
            ..LayoutGraph::default()
        };
        for (index, (parent, child)) in placements.into_iter().enumerate() {
            let parent_step = parent.map_or(0, |parent: u32| placements[parent as usize].1);
            graph.repeats.push(LayoutRepeat {
                parent_step,
                parent_instance: parent,
                child_step: child,
                source_step_ref: graph.steps[child as usize].source_step_ref,
                x: 0.0,
                y: 0.0,
                nx: 1,
                ny: 1,
                dx: 0.0,
                dy: 0.0,
                angle: 0.0,
                mirror: false,
                instances: Span::new(index as u32, 1),
                bbox: BBox::empty(),
            });
            graph.instances.push(LayoutInstance {
                repeat: index as u32,
                parent_instance: parent,
                child_step: child,
                source_step_ref: graph.steps[child as usize].source_step_ref,
                transform: Affine2::IDENTITY,
                repeat_index_x: 0,
                repeat_index_y: 0,
                bbox: BBox::empty(),
            });
        }

        let rooted = graph.rooted_at(0).unwrap();
        let children = rooted.instances.iter().map(|instance| instance.child_step);
        assert_eq!(children.collect::<Vec<_>>(), [2, 3, 4, 5]);
        let parents = rooted
            .instances
            .iter()
            .map(|instance| instance.parent_instance);
        assert_eq!(parents.collect::<Vec<_>>(), [None, None, Some(0), Some(1)]);
    }
}
