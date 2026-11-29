//! The IPC-2581 source dialect.
//!
//! A [`Design`] is one imported file: every Step's features, kept once in
//! Step-local coordinates as a [`Document`], with the layout graph, layers,
//! stackup, components and specs that give them meaning. Occurrences of a
//! Step, a component or a feature are queries over a design, not stored
//! copies.
//!
//! Lowering flows out of this dialect: [`process`] normalizes documents,
//! [`lower`] produces per-layer [`artwork`](crate::dialects::artwork) and
//! fabrication profiles, [`relief`] computes V-score route reliefs, and
//! [`analysis`] derives board/panel views from the layout graph.

pub mod analysis;
pub mod attributes;
pub mod balancing_region;
pub(crate) mod classify;
pub mod design;
pub mod document;
pub mod feature;
pub mod layout;
pub mod lower;
mod materialize;
pub mod process;
pub mod relief;
mod source_defects;
pub mod spec;
pub(crate) mod stackup;
pub mod surface_layers;
pub mod validate;

pub use analysis::{
    ArtworkScope, ProfileOccurrenceRole, ProfileSet, SimpleBoardArrayLayout, board_bbox,
    board_instance_count, board_step_count, layout_steps_by_kind, panel_bbox, panel_step_count,
    profile_occurrences_for, root_panel_step, root_step, simple_board_array_layout,
};
pub use attributes::{
    ARRAY_SEPARATION_ATTRIBUTE_NAME, ARRAY_SEPARATION_MOUSE_BITE_VALUE,
    COPPER_BALANCE_ATTRIBUTE_NAME, CopperBalanceKind,
};
pub use balancing_region::{
    BalancingRegionOptions, BoardArrayBalancingInput, BoardArrayBalancingResult,
    BoardArrayCopperLayer, BoardArraySupportDocument, BoardArraySupportLayerGeometry,
    BoardArraySupportLayerPolicy, DEFAULT_BALANCING_CLEARANCE_MM, DEFAULT_BALANCING_GAP_RADIUS_MM,
    DEFAULT_BALANCING_REGULARIZATION_RADIUS_MM, board_array_balancing_region,
    collect_board_array_balancing_input, collect_fab_panel_balancing_input,
    inspect_board_array_balancing_input,
};
pub use classify::{is_copper, layer_role, side_for_layer};
pub use design::{
    ComponentDefinition, Design, FeatureDefinitionId, FeatureOccurrence, FeatureOccurrenceId,
    LayerId, PackageDefinition, StepDefinition, feature_occurrence_id,
};
pub use document::{Document, Layer};
pub use feature::{
    CopperBalanceVoid, Feature, FeatureBucket, FeatureDomain, FeatureIntent, FeatureKind,
    FeatureMaterial, FeatureOperation, FeaturePlacementGroup, FeatureRole, FeatureSet, FeatureSpan,
    FiducialKind, PinRef, PlatingKind, PrimitiveRef, SimpleShape, SourceRef,
};
pub use layout::{
    FAB_PANEL_STEP_NAME, LayoutInstance, LayoutMargins, LayoutPurpose, LayoutRepeat, LayoutStep,
    LayoutStepKind, StepProfile, StepProfileCutout,
};
pub use lower::{
    ArtworkTarget, BoardArrayFabricationProfile, BoardArrayReliefFeatures,
    FabricationProfileOptions, board_array_fabrication_profile, contour_flash_aperture,
    lower_layer_to_artwork, lower_layer_to_artwork_objects_with, lower_layer_to_artwork_with,
    lower_to_nc,
};
pub use source_defects::FlippedRotationDefect;
pub use spec::{Spec, SpecItem, SpecItemKind, SpecRef};
pub use surface_layers::{
    PhysicalLayer, SurfaceLayerError, TwoSidedSurfaceLayers, resolve_two_sided_surface_layers,
};
pub use validate::validate_artwork_ready;

/// A symbol that equals another exactly when their indices are equal. The
/// dialect compares names and never resolves them, so tests need no text.
#[cfg(test)]
pub(crate) fn test_symbol(index: u32) -> ipc2581::Symbol {
    let mut interner = ipc2581::Interner::new();
    (0..=index)
        .map(|index| interner.intern(&index.to_string()))
        .last()
        .expect("the range is never empty")
}
