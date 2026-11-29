//! What an IPC layer's declared function and side mean in the IR's own
//! vocabulary.

use ipc2581::types::LayerFunction;

use crate::dialects::ipc::feature::FeatureDomain;
use crate::dialects::{LayerRole, Side};

pub fn is_copper(function: LayerFunction) -> bool {
    matches!(
        function,
        LayerFunction::Conductor
            | LayerFunction::CondFilm
            | LayerFunction::CondFoil
            | LayerFunction::Plane
            | LayerFunction::Signal
            | LayerFunction::Mixed
    )
}

pub fn layer_role(function: LayerFunction) -> LayerRole {
    layer_class(function).0
}

/// A layer function's rendering role and the finer fabrication domain of the
/// features on it.
pub(crate) fn layer_class(function: LayerFunction) -> (LayerRole, FeatureDomain) {
    use LayerRole;
    match function {
        function if is_copper(function) => (LayerRole::Copper, FeatureDomain::Copper),
        LayerFunction::Solderpaste | LayerFunction::Pastemask => {
            (LayerRole::Paste, FeatureDomain::Paste)
        }
        LayerFunction::Soldermask => (LayerRole::Soldermask, FeatureDomain::Soldermask),
        LayerFunction::Silkscreen | LayerFunction::Legend => {
            (LayerRole::Legend, FeatureDomain::Legend)
        }
        LayerFunction::Drill => (LayerRole::Drill, FeatureDomain::Drill),
        LayerFunction::Rout => (LayerRole::Profile, FeatureDomain::Rout),
        LayerFunction::VCut => (LayerRole::Profile, FeatureDomain::VCut),
        LayerFunction::Score => (LayerRole::Profile, FeatureDomain::Score),
        LayerFunction::BoardOutline => (LayerRole::Profile, FeatureDomain::Profile),
        LayerFunction::EdgeChamfer | LayerFunction::EdgePlating => {
            (LayerRole::Profile, FeatureDomain::Other)
        }
        LayerFunction::Assembly
        | LayerFunction::BoardFab
        | LayerFunction::Courtyard
        | LayerFunction::Document
        | LayerFunction::Graphic
        | LayerFunction::Fixture
        | LayerFunction::Probe
        | LayerFunction::Rework => (LayerRole::Mechanical, FeatureDomain::Mechanical),
        _ => (LayerRole::Other, FeatureDomain::Other),
    }
}

/// An IPC layer side in the IR's vocabulary; a layer on both or neither
/// outer side has none.
pub fn side_for_layer(side: Option<ipc2581::types::ecad::Side>) -> Side {
    match side {
        Some(ipc2581::types::ecad::Side::Top) => Side::Top,
        Some(ipc2581::types::ecad::Side::Bottom) => Side::Bottom,
        Some(ipc2581::types::ecad::Side::Internal) => Side::Inner,
        _ => Side::None,
    }
}
