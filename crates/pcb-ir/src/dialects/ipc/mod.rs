//! The IPC-2581 source dialect.
//!
//! A [`Design`] is one imported file: every Step's features, kept once in
//! Step-local coordinates as a [`Document`], with the layout graph, layers,
//! stackup, components and specs that give them meaning. Occurrences of a
//! Step, a component or a feature are queries over a design, not stored
//! copies.
//!
//! Lowering flows out of this dialect: [`process`] normalizes documents,
//! [`lower`] produces one document's per-layer
//! [`artwork`](crate::dialects::artwork), [`step_graph`] lowers a design's
//! Steps once each into artwork that keeps their hierarchy, [`relief`]
//! computes V-score route reliefs, and [`analysis`] derives board/panel views
//! from the layout graph.

pub mod analysis;
pub mod attributes;
pub mod balancing_region;
pub(crate) mod classify;
pub mod design;
pub mod document;
mod fabrication;
pub mod feature;
pub mod layout;
pub mod lower;
mod materialize;
pub mod process;
pub mod relief;
mod source_defects;
pub mod spec;
pub(crate) mod stackup;
pub mod step_graph;
pub mod surface_layers;
pub mod validate;
pub(crate) mod xform;

pub use analysis::{
    ArtworkScope, ProfileOccurrenceRole, ProfileSet, SimpleBoardArrayLayout, board_bbox,
    board_instance_count, board_step, board_step_count, layout_steps_by_kind, panel_bbox,
    panel_step_count, profile_occurrences_for, root_panel_step, root_step,
    simple_board_array_layout,
};
pub use attributes::{
    ARRAY_SEPARATION_ATTRIBUTE_NAME, ARRAY_SEPARATION_MOUSE_BITE_VALUE,
    COPPER_BALANCE_ATTRIBUTE_NAME, CopperBalanceKind, MARKING_AREA_ATTRIBUTE_NAME,
    MARKING_AREA_BOARD_SERIAL_QR_VALUE, MARKING_AREA_MODULE_ATTRIBUTE_NAME,
    MARKING_AREA_SERIAL_DATA_MATRIX_VALUE, MARKING_AREA_SERIAL_TEXT_VALUE,
    MARKING_AREA_SYMBOL_ATTRIBUTE_NAME,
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
pub use fabrication::{
    FabricationDrill, FabricationNc, FabricationPlan, board_array_fabrication_profile,
    board_array_fabrication_profile_with_debug, board_array_vscore_lines, vscore_lines,
};
pub use feature::{
    CopperBalanceVoid, Feature, FeatureBucket, FeatureDomain, FeatureIntent, FeatureKind,
    FeatureOperation, FeaturePlacementGroup, FeatureRole, FeatureSet, FeatureSpan, FiducialKind,
    PinRef, PlatingKind, PrimitiveRef, SimpleShape, SourceRef,
};
pub use layout::{
    FAB_PANEL_STEP_NAME, LayoutGraph, LayoutInstance, LayoutMargins, LayoutPurpose, LayoutRepeat,
    LayoutStep, LayoutStepKind, StepProfile, StepProfileCutout,
};
pub use lower::{
    ArtworkTarget, BoardArrayFabricationProfile, contour_flash_aperture, lower_layer_to_artwork,
    lower_layer_to_artwork_objects_with, lower_layer_to_artwork_with, lower_to_nc,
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

/// A closed rectangle, counterclockwise when `x0 < x1` and `y0 < y1`.
#[cfg(test)]
pub(crate) fn test_rect(x0: f64, y0: f64, x1: f64, y1: f64) -> crate::geom::ContourBuf {
    use crate::geom::{PathCmd, Point};
    crate::geom::ContourBuf::new(vec![
        PathCmd::move_to(Point::new(x0, y0)),
        PathCmd::line_to(Point::new(x1, y0)),
        PathCmd::line_to(Point::new(x1, y1)),
        PathCmd::line_to(Point::new(x0, y1)),
        PathCmd::close(),
    ])
}

/// A conductor layer over `features`, with no sets.
#[cfg(test)]
pub(crate) fn test_layer(features: crate::geom::Span) -> Layer {
    Layer {
        name: "F.Cu".to_string(),
        source_layer_ref: test_symbol(100),
        layer_function: ipc2581::types::LayerFunction::Conductor,
        spec_refs: crate::geom::Span::EMPTY,
        sets: crate::geom::Span::EMPTY,
        features,
        bbox: crate::geom::BBox::empty(),
    }
}

/// A dark set on layer 0 with no net, specs or copper-balance role.
#[cfg(test)]
pub(crate) fn test_set(source_set_index: u32, features: crate::geom::Span) -> FeatureSet {
    FeatureSet {
        layer: 0,
        source_set_index,
        source_geometry_ref: None,
        component_ref: None,
        geometry_usage: None,
        net: None,
        polarity: crate::geom::Polarity::Dark,
        copper_balance: false,
        copper_balance_void: None,
        spec_refs: crate::geom::Span::EMPTY,
        features,
        bbox: crate::geom::BBox::empty(),
    }
}
