//! Derived physical occurrences and source-backed relationships.
//!
//! This is a view over [`Design`](crate::dialects::ipc::Design), not another design representation:
//! geometry remains owned once by the canonical IPC document and final images
//! are composed on demand for the requested layout scope.

use ipc2581::Symbol;
use ipc2581::types::{LayerFunction, PackagePinMountType, PackagePinType};

use crate::dialects::Side;
use crate::dialects::assembly::{ComponentOccurrenceId, LayoutOccurrenceId, Population};
use crate::dialects::ipc::{FeatureOccurrenceId, FeatureSpan, LayerId, PlatingKind};
use crate::geom::{ContourSet, Point};

/// A relationship whose uncertainty is part of the result rather than hidden
/// behind a guessed nearest object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Association<T> {
    Resolved(T),
    Unresolved,
    Ambiguous(Vec<T>),
    Conflicting(Vec<T>),
}

impl<T> Association<T> {
    pub fn resolved(&self) -> Option<&T> {
        match self {
            Self::Resolved(value) => Some(value),
            Self::Unresolved | Self::Ambiguous(_) | Self::Conflicting(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LandId(pub FeatureOccurrenceId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PhysicalTerminationId(pub u32);

/// One contact of one component occurrence. Terminations of a component
/// share a pad when they name the same pin, so one pin drawn as several
/// lands is one pad, or when their lands have exactly equal padstack and
/// location, so stacked pins such as USB-C A1 and B12 are one pad. No
/// geometric tolerance applies. Pads are numbered in termination order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PadId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PasteRegionId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PasteIslandId {
    pub source: FeatureOccurrenceId,
    pub island: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MaskOpeningId {
    pub source: FeatureOccurrenceId,
    pub island: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HoleId(pub FeatureOccurrenceId);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssociationBasis {
    SourceIdentity,
    ExactGeometry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhysicalHoleKind {
    Round,
    Square,
    Slot,
}

#[derive(Debug, Clone)]
pub struct HoleProtectionEvidence {
    pub source: FeatureOccurrenceId,
    pub layer: LayerId,
    pub function: LayerFunction,
    pub side: Side,
    pub span: FeatureSpan,
    pub spec_refs: Vec<Symbol>,
}

#[derive(Debug, Clone)]
pub struct PhysicalLand {
    pub id: LandId,
    pub layer: LayerId,
    pub side: Side,
    pub at: Point,
    pub image: ContourSet,
    pub board: Option<LayoutOccurrenceId>,
    pub component: Association<ComponentOccurrenceId>,
    pub component_refs: Vec<Symbol>,
    pub pin: Option<Symbol>,
    pub padstack: Option<Symbol>,
    pub primitive: Option<Symbol>,
    pub net: Option<Symbol>,
}

/// One explicitly identified electrical package contact on the board.
///
/// Copper-layer replicas share a termination only when their IPC component,
/// pin, padstack, and location identities are exactly equal.
#[derive(Debug, Clone)]
pub struct PhysicalTermination {
    pub id: PhysicalTerminationId,
    pub pad: PadId,
    pub component: ComponentOccurrenceId,
    pub pin: Symbol,
    pub pin_type: PackagePinType,
    pub mount_type: Option<PackagePinMountType>,
    pub padstack: Symbol,
    pub at: Point,
    pub side: Side,
    pub population: Population,
    pub lands: Vec<LandId>,
    /// The net its lands name: `Unresolved` when none names one, and
    /// `Conflicting` lists the nets, in land order, when they disagree. A
    /// land with no net names none and disagrees with nothing.
    pub net: Association<Symbol>,
}

#[derive(Debug, Clone)]
pub struct PasteIsland {
    pub id: PasteIslandId,
    pub layer: LayerId,
    pub side: Side,
    pub at: Point,
    pub image: ContourSet,
    pub board: Option<LayoutOccurrenceId>,
    pub component: Association<ComponentOccurrenceId>,
    pub pin: Option<Symbol>,
    pub padstack: Option<Symbol>,
    pub population: Population,
    /// The electrical termination this paste feeds. IPC component, pin,
    /// padstack, and location identity decides when it names a termination.
    /// Otherwise the island links to the one termination whose source lands
    /// on its mounting side it overlaps; lands of no termination do not
    /// count. When the paste names components, found or not, only their
    /// terminations count, and overlapping only other components' is
    /// `Conflicting`.
    pub termination: Association<PhysicalTerminationId>,
    pub termination_basis: Option<AssociationBasis>,
}

/// One connected component of the paste printed on one side of one board:
/// the union of its paste islands, so overlapping and duplicate features
/// count once and clears stay cut out.
#[derive(Debug, Clone)]
pub struct PasteRegion {
    pub id: PasteRegionId,
    pub side: Side,
    pub board: Option<LayoutOccurrenceId>,
    pub image: ContourSet,
    /// The islands of [`AssemblyView::paste_islands`] that each overlap this
    /// region more than any other.
    pub islands: Vec<PasteIslandId>,
    /// The pad its islands' termination links name: `Resolved` when they
    /// name one pad, `Ambiguous` when they name several, and `Conflicting`
    /// when any island's link is.
    pub pad: Association<PadId>,
    /// `SourceIdentity` only when every island links by identity.
    pub pad_basis: Option<AssociationBasis>,
    /// The population of the linked pad's component and of every component
    /// an island resolves to; `Conflicting` lists the states when they
    /// disagree.
    pub population: Association<Population>,
}

#[derive(Debug, Clone)]
pub struct MaskOpening {
    pub id: MaskOpeningId,
    pub layer: LayerId,
    pub side: Side,
    pub image: ContourSet,
    pub board: Option<LayoutOccurrenceId>,
    pub lands: Association<LandId>,
}

#[derive(Debug, Clone)]
pub struct PhysicalHole {
    pub id: HoleId,
    pub layer: LayerId,
    pub source_name: Option<Symbol>,
    pub kind: PhysicalHoleKind,
    pub at: Point,
    pub finished_diameter: Option<f64>,
    pub assembly_side: Side,
    pub image: ContourSet,
    pub board: Option<LayoutOccurrenceId>,
    pub plating: PlatingKind,
    pub padstack: Option<Symbol>,
    pub net: Option<Symbol>,
    pub span: FeatureSpan,
    pub spec_refs: Vec<Symbol>,
    /// The termination its evidence names. Without evidence, the terminations
    /// whose source lands it overlaps, or only those of its own padstack when
    /// it overlaps any.
    pub termination: Association<PhysicalTerminationId>,
    pub termination_basis: Option<AssociationBasis>,
    /// The pad of `termination`: `Resolved` when several candidate
    /// terminations are one pad.
    pub pad: Association<PadId>,
    pub protection: Vec<HoleProtectionEvidence>,
    /// One explicit result per copper layer the opening geometrically reaches,
    /// or one resolved result per land where it reaches several lands of one
    /// pad ([`PadId`]). Where a hole that names its padstack reaches several of
    /// that padstack's lands, only those at its own location count. Associations
    /// use source geometry before routing and clears, so links can name lands
    /// with no surviving final copper.
    pub lands: Vec<LayerLandAssociation>,
}

#[derive(Debug, Clone)]
pub struct LayerLandAssociation {
    pub layer: LayerId,
    pub land: Association<LandId>,
}

/// The physical facts used by manufacturing and DFM consumers in one common
/// coordinate frame for a selected layout scope.
#[derive(Debug, Clone, Default)]
pub struct PhysicalView {
    /// Lands before routing and clears. Hole-linked IDs resolve here.
    pub source_lands: Vec<PhysicalLand>,
    /// Surviving copper, with the same IDs as `source_lands`.
    pub lands: Vec<PhysicalLand>,
    /// Electrical contacts derived from surviving lands.
    pub terminations: Vec<PhysicalTermination>,
    pub paste_islands: Vec<PasteIsland>,
    pub mask_openings: Vec<MaskOpening>,
    pub holes: Vec<PhysicalHole>,
}

/// The part of [`PhysicalView`] that component assembly consumes, as
/// [`Design::assembly_view`](crate::dialects::ipc::Design::assembly_view) derives it.
#[derive(Debug, Clone, Default)]
pub struct AssemblyView {
    /// Surviving copper, as in [`PhysicalView::lands`].
    pub lands: Vec<PhysicalLand>,
    pub terminations: Vec<PhysicalTermination>,
    pub paste_islands: Vec<PasteIsland>,
    /// The paste of each side and board as disjoint regions, in island order.
    pub paste_regions: Vec<PasteRegion>,
    pub holes: Vec<AssemblyHole>,
}

/// A drilled opening and the termination it serves, as in [`PhysicalHole`].
#[derive(Debug, Clone)]
pub struct AssemblyHole {
    pub id: HoleId,
    /// The hole's opening, as in [`PhysicalHole::image`].
    pub image: ContourSet,
    pub plating: PlatingKind,
    pub termination: Association<PhysicalTerminationId>,
    pub termination_basis: Option<AssociationBasis>,
    pub pad: Association<PadId>,
}

mod derive;
pub mod unused_via_lands;
