//! Which layers a drilled or coated feature spans, by the stackup.

use std::collections::HashSet;

use anyhow::{Result, bail, ensure};
use ipc2581::Symbol;

use super::{Design, FeatureSpan, is_copper, side_for_layer};
use crate::dialects::Side;

pub(crate) fn feature_spans_layer(
    span: FeatureSpan,
    target: Symbol,
    layer_order: &[Symbol],
) -> bool {
    // Source-land links retain candidates for unresolved spans, unlike exact
    // assembly evidence. Resolve known spans with the same physical predicate.
    if let FeatureSpan::FromTo { .. } | FeatureSpan::Unknown = span
        && span_endpoints(span).is_none_or(|ends| ends.iter().any(|end| !layer_order.contains(end)))
    {
        return true;
    }
    feature_definitely_spans_layer(span, target, Some(layer_order))
}

pub(crate) fn feature_definitely_spans_layer(
    span: FeatureSpan,
    target: Symbol,
    stackup: Option<&[Symbol]>,
) -> bool {
    let (from, to) = match span {
        FeatureSpan::Unknown | FeatureSpan::FromTo { from: None, .. } => return false,
        FeatureSpan::ThroughBoard => return true,
        FeatureSpan::Layer(layer) => return layer == target,
        FeatureSpan::FromTo { to: None, .. } => return false,
        FeatureSpan::FromTo {
            from: Some(from),
            to: Some(to),
        } => (from, to),
    };
    if target == from || target == to {
        return true;
    }
    let Some(layers) = stackup else {
        return false;
    };
    let Some((from, to)) = span_range_in_stackup([from, to], layers) else {
        return false;
    };
    layers
        .iter()
        .position(|layer| *layer == target)
        .is_some_and(|target| (from..=to).contains(&target))
}

pub(crate) fn feature_spans_overlap(
    left: FeatureSpan,
    right: FeatureSpan,
    stackup: Option<&[Symbol]>,
) -> bool {
    if matches!(left, FeatureSpan::ThroughBoard) {
        return matches!(right, FeatureSpan::ThroughBoard) || span_endpoints(right).is_some();
    }
    if matches!(right, FeatureSpan::ThroughBoard) {
        return span_endpoints(left).is_some();
    }
    let Some(left) = span_endpoints(left) else {
        return false;
    };
    let Some(right) = span_endpoints(right) else {
        return false;
    };
    let ranges = stackup.and_then(|layers| {
        Some((
            span_range_in_stackup(left, layers)?,
            span_range_in_stackup(right, layers)?,
        ))
    });
    match ranges {
        // A span occupies the depth between its terminal layers, so spans that
        // only meet at a shared terminal layer, such as stacked microvias,
        // share none. A single-layer span has no depth of its own and meets
        // every span that reaches its layer.
        Some((left, right)) => {
            let (first, last) = (left.0.max(right.0), left.1.min(right.1));
            first < last || (first == last && (left.0 == left.1 || right.0 == right.1))
        }
        // Without a resolved order, a shared terminal layer is the only evidence.
        None => left.iter().any(|layer| right.contains(layer)),
    }
}

fn span_endpoints(span: FeatureSpan) -> Option<[Symbol; 2]> {
    match span {
        FeatureSpan::Layer(layer) => Some([layer, layer]),
        FeatureSpan::FromTo {
            from: Some(from),
            to: Some(to),
        } => Some([from, to]),
        FeatureSpan::Unknown | FeatureSpan::ThroughBoard | FeatureSpan::FromTo { .. } => None,
    }
}

fn span_range_in_stackup(span: [Symbol; 2], stackup: &[Symbol]) -> Option<(usize, usize)> {
    let from = stackup.iter().position(|layer| *layer == span[0])?;
    let to = stackup.iter().position(|layer| *layer == span[1])?;
    Some((from.min(to), from.max(to)))
}

/// Resolve physical order, distinguishing absent, invalid, and ambiguous stacks.
/// Unnumbered stacks and tied sequence numbers retain their source order, as in
/// the canonical IPC view.
pub fn physical_stackup_layers(
    stackups: &[ipc2581::types::Stackup],
    declarations: &[ipc2581::types::Layer],
) -> Result<Option<Vec<Symbol>>> {
    let stackup = match stackups {
        [] => return Ok(None),
        [stackup] => stackup,
        _ => bail!(
            "physical layer spans require exactly one stackup; per-step stackup selection is unsupported"
        ),
    };
    let mut layers = stackup.layers.iter().collect::<Vec<_>>();
    ensure!(!layers.is_empty(), "physical stackup contains no layers");
    if layers.iter().all(|layer| layer.layer_number.is_some()) {
        layers.sort_by_key(|layer| layer.layer_number);
    } else {
        ensure!(
            layers.iter().all(|layer| layer.layer_number.is_none()),
            "physical stackup mixes numbered and unnumbered layers"
        );
    }
    let order = layers
        .into_iter()
        .map(|layer| layer.layer_ref)
        .collect::<Vec<_>>();
    let unique = order.iter().copied().collect::<HashSet<_>>();
    ensure!(
        unique.len() == order.len(),
        "physical stackup repeats a layer reference"
    );
    let mut copper = HashSet::new();
    for layer in declarations
        .iter()
        .filter(|layer| is_copper(layer.layer_function))
    {
        ensure!(
            copper.insert(layer.name),
            "duplicate copper layer declarations make physical spans ambiguous"
        );
        ensure!(
            unique.contains(&layer.name),
            "physical stackup omits declared copper layers"
        );
    }
    Ok(Some(order))
}

impl Design {
    /// The copper layers top to bottom, as exports number them: by the
    /// stackup when it places every one, else outer sides first and last
    /// with the inner layers between them as declared.
    ///
    /// This always answers, so a file with no usable stackup still numbers
    /// its layers one way everywhere; span queries that must be exact refuse
    /// such a stackup instead.
    pub fn copper_stack(&self) -> Vec<Symbol> {
        let mut copper = self
            .layer_definitions
            .iter()
            .filter(|layer| is_copper(layer.layer_function))
            .collect::<Vec<_>>();
        copper.sort_by_key(|layer| match side_for_layer(layer.side) {
            Side::Top => 0,
            Side::Bottom => 2,
            Side::Inner | Side::None => 1,
        });
        let mut copper = copper
            .into_iter()
            .map(|layer| layer.name)
            .collect::<Vec<_>>();
        let Some(stackup) = self.stackups.first() else {
            return copper;
        };
        // A sequence orders the stack only when every layer has its own.
        let mut stack = stackup.layers.iter().collect::<Vec<_>>();
        let numbers = stack
            .iter()
            .filter_map(|layer| layer.layer_number)
            .collect::<HashSet<_>>();
        if numbers.len() == stack.len() {
            stack.sort_by_key(|layer| layer.layer_number);
        }
        let place = |name: Symbol| stack.iter().position(|layer| layer.layer_ref == name);
        // A stackup that leaves a copper layer out orders none of them.
        if copper.iter().all(|name| place(*name).is_some()) {
            copper.sort_by_key(|name| place(*name));
        }
        copper
    }
}
