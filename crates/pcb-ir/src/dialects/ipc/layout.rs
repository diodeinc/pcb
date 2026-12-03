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
        // Each placement with the index its copy takes, `None` for the root.
        let mut parents = vec![(instance, None)];
        while let Some((old, new)) = parents.pop() {
            for repeat in self.repeats.iter() {
                if repeat.parent_instance != Some(old) {
                    continue;
                }
                let repeat_index = graph.repeats.len() as u32;
                let first = graph.instances.len() as u32;
                for index in repeat.instances.indices() {
                    let child = self.instances.get(index as usize)?;
                    parents.push((index, Some(graph.instances.len() as u32)));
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
