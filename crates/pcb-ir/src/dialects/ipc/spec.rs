use crate::dialects::ipc::{Document, Feature};
use crate::geom::PaintKind;
use crate::geom::Span;
use ipc2581::Symbol;

#[derive(Debug, Clone)]
pub struct Spec {
    pub name: Symbol,
    /// Spans `doc.spec_items`.
    pub items: Span,
}

#[derive(Debug, Clone)]
pub struct SpecItem {
    pub kind: SpecItemKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecItemKind {
    General,
    Dielectric,
    Conductor,
    SurfaceFinish,
    VCut,
    Impedance,
    Other,
}

/// A reference from a layer or feature set to a named spec.
#[derive(Debug, Clone)]
pub struct SpecRef {
    pub spec: Symbol,
}

impl Document {
    /// The impedance spec a trace (a stroked conductor) is routed to, referenced by the trace, its
    /// set or its layer.
    pub fn impedance_spec(&self, feature: &Feature) -> Option<Symbol> {
        let first = feature.paths.slice(&self.arena.paths).first()?;
        if first.paint.kind() != PaintKind::Stroke {
            return None;
        }
        let set = self.feature_set(feature);
        let layer = set.and_then(|set| self.layers.get(set.layer as usize));
        [
            Some(feature.spec_refs),
            set.map(|set| set.spec_refs),
            layer.map(|layer| layer.spec_refs),
        ]
        .into_iter()
        .flatten()
        .flat_map(|refs| refs.slice(&self.spec_refs))
        .map(|spec_ref| spec_ref.spec)
        .find(|&name| {
            self.specs.iter().any(|spec| {
                spec.name == name
                    && spec
                        .items
                        .slice(&self.spec_items)
                        .iter()
                        .any(|item| item.kind == SpecItemKind::Impedance)
            })
        })
    }
}
