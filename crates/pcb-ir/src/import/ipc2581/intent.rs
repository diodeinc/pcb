//! What a layer function says about its features: role, domain, operation,
//! material, span and side.

use super::*;
use crate::dialects::ipc::classify::layer_class;

/// Fill in whatever intent extraction left open from the feature's kind and
/// the layer it sits on.
pub(super) fn complete_feature_intent(layer: &Layer, feature: &mut GeometryFeature) {
    let layer_domain = layer_class(layer.layer_function).1;
    if feature.intent.domain == FeatureDomain::Unknown {
        feature.intent.domain = layer_domain;
    }
    if feature.intent.operation == FeatureOperation::Unknown {
        feature.intent.operation = match feature.kind {
            FeatureKind::Hole => FeatureOperation::Drill,
            FeatureKind::Slot => FeatureOperation::Route,
            _ => operation_for_domain(layer_domain),
        };
    }
    if feature.intent.material == FeatureMaterial::Unknown {
        feature.intent.material = material_for_domain(feature.intent.domain);
    }
    if feature.intent.span == FeatureSpan::Unknown {
        feature.intent.span = span_for_layer(layer, layer_domain);
    }
    if feature.intent.side == crate::dialects::Side::None {
        feature.intent.side = side_for_layer(layer.side);
    }
    if feature.intent.role == FeatureRole::Unknown {
        feature.intent.role = role_for_feature(feature);
    }
    // Only drilled and padstack features can be plated at all.
    if feature.intent.plating == PlatingKind::Unknown
        && !matches!(
            feature.kind,
            FeatureKind::Hole | FeatureKind::Slot | FeatureKind::Padstack
        )
    {
        feature.intent.plating = PlatingKind::None;
    }
    feature.reclassify();
}

pub(super) fn operation_for_domain(domain: FeatureDomain) -> FeatureOperation {
    match domain {
        FeatureDomain::Copper => FeatureOperation::AddMaterial,
        FeatureDomain::Soldermask => FeatureOperation::OpenMask,
        FeatureDomain::Paste => FeatureOperation::AddMaterial,
        FeatureDomain::Legend => FeatureOperation::Print,
        FeatureDomain::Drill => FeatureOperation::Drill,
        FeatureDomain::Rout => FeatureOperation::Route,
        FeatureDomain::VCut | FeatureDomain::Score => FeatureOperation::Score,
        FeatureDomain::Profile => FeatureOperation::Profile,
        FeatureDomain::Mechanical => FeatureOperation::Mark,
        FeatureDomain::Unknown | FeatureDomain::Other => FeatureOperation::Unknown,
    }
}

pub(super) fn material_for_domain(domain: FeatureDomain) -> FeatureMaterial {
    match domain {
        FeatureDomain::Copper => FeatureMaterial::Copper,
        FeatureDomain::Soldermask => FeatureMaterial::Soldermask,
        FeatureDomain::Paste => FeatureMaterial::Paste,
        FeatureDomain::Legend => FeatureMaterial::Ink,
        FeatureDomain::Drill
        | FeatureDomain::Rout
        | FeatureDomain::VCut
        | FeatureDomain::Score
        | FeatureDomain::Profile => FeatureMaterial::Substrate,
        FeatureDomain::Mechanical | FeatureDomain::Other => FeatureMaterial::Other,
        FeatureDomain::Unknown => FeatureMaterial::Unknown,
    }
}

pub(super) fn span_for_layer(layer: &Layer, domain: FeatureDomain) -> FeatureSpan {
    if let Some(span) = layer.span {
        return FeatureSpan::FromTo {
            from: span.from_layer,
            to: span.to_layer,
        };
    }

    match domain {
        FeatureDomain::Drill
        | FeatureDomain::Rout
        | FeatureDomain::VCut
        | FeatureDomain::Score
        | FeatureDomain::Profile => FeatureSpan::ThroughBoard,
        FeatureDomain::Unknown => FeatureSpan::Unknown,
        _ => FeatureSpan::Layer(layer.name),
    }
}

pub(super) fn role_for_feature(feature: &GeometryFeature) -> FeatureRole {
    match feature.kind {
        FeatureKind::Hole => FeatureRole::Hole,
        FeatureKind::Slot => FeatureRole::Slot,
        _ => match feature.intent.domain {
            FeatureDomain::VCut | FeatureDomain::Score => FeatureRole::ArraySeparation,
            FeatureDomain::Rout => FeatureRole::Route,
            FeatureDomain::Profile => FeatureRole::BoardOutline,
            FeatureDomain::Copper | FeatureDomain::Unknown => FeatureRole::Conductor,
            _ => FeatureRole::Other,
        },
    }
}

pub(super) fn plating_kind(status: PlatingStatus) -> PlatingKind {
    match status {
        PlatingStatus::Plated => PlatingKind::Plated,
        PlatingStatus::NonPlated => PlatingKind::NonPlated,
        PlatingStatus::Via => PlatingKind::Via,
        PlatingStatus::ViaCapped => PlatingKind::ViaCapped,
    }
}
