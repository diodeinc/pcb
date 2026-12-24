//! KiCad schematic (`.kicad_sch`) helpers.

use crate::Sexpr;
use std::collections::BTreeMap;

/// Extract all `(property "NAME" "VALUE" ...)` pairs from a placed schematic symbol.
pub fn schematic_properties(symbol: &[Sexpr]) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for node in symbol.iter().skip(1) {
        let Some(items) = node.as_list() else {
            continue;
        };
        if items.first().and_then(Sexpr::as_sym) != Some("property") {
            continue;
        }
        let Some(name) = items.get(1).and_then(Sexpr::as_str) else {
            continue;
        };
        let value = items
            .get(2)
            .and_then(Sexpr::as_str)
            .unwrap_or_default()
            .to_string();
        out.insert(name.to_string(), value);
    }
    out
}
