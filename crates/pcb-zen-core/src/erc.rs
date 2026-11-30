use std::collections::HashMap;

use pcb_sch::Schematic;
use starlark::codemap::ResolvedSpan;
use starlark::errors::EvalSeverity;

use crate::lang::net::NetValue;
use crate::lang::symbol::SymbolValue;
use crate::{Diagnostic, Diagnostics, EvalOutput};

pub(crate) fn pin_no_connect_body(
    component_name: &str,
    signal_name: &str,
    net_kind: &str,
    net_name: &str,
) -> String {
    format!(
        "Pin '{signal_name}' on component '{component_name}' is marked no_connect but was explicitly connected to {net_kind} net '{net_name}'; omit it from `pins` and Component() will wire NotConnected() automatically"
    )
}

pub fn run_schematic_erc(eval_output: &EvalOutput, schematic: &Schematic) -> Diagnostics {
    let module_tree = eval_output.module_tree();
    let mut no_connect_components: HashMap<Vec<String>, &SymbolValue> = HashMap::new();
    for (module_path, module) in &module_tree {
        for component in module.components() {
            if let Some(symbol) = component.symbol().downcast_ref::<SymbolValue>()
                && symbol.has_no_connect_signals()
            {
                let mut path = module_path.segments.clone();
                path.push(component.name().to_owned());
                no_connect_components.insert(path, symbol);
            }
        }
    }

    if no_connect_components.is_empty() {
        return Diagnostics::default();
    }

    let mut violations = Vec::new();
    for net in schematic.nets.values() {
        if net.kind == "NotConnected" {
            continue;
        }
        for port_ref in &net.ports {
            let Some((component_ref, signal_name)) =
                schematic.component_ref_and_pin_for_port(port_ref)
            else {
                continue;
            };
            let Some(symbol) = no_connect_components.get(&component_ref.instance_path) else {
                continue;
            };
            if symbol.is_signal_only_no_connect(&signal_name) {
                let component_name = component_ref
                    .instance_path
                    .last()
                    .cloned()
                    .unwrap_or_else(|| "<component>".to_owned());
                violations.push((net, component_name, signal_name));
            }
        }
    }

    if violations.is_empty() {
        return Diagnostics::default();
    }

    let mut net_metadata: HashMap<u64, (&str, &str, Option<ResolvedSpan>)> = HashMap::new();
    for module in module_tree.values() {
        for component in module.components() {
            for net_value in component.connections().values() {
                if let Some(net) = net_value.downcast_ref::<NetValue<'_>>() {
                    net_metadata.entry(net.id()).or_insert_with(|| {
                        (
                            net.name(),
                            net.declaration_path().unwrap_or_default(),
                            net.declaration_span(),
                        )
                    });
                }
            }
        }
    }

    let mut diagnostics = Diagnostics::default();
    for (net, component_name, signal_name) in violations {
        let meta = net_metadata.get(&net.id);
        let display_name = meta.map(|(n, _, _)| *n).unwrap_or(net.name.as_str());
        let path = meta.map(|(_, p, _)| *p).unwrap_or_default();
        let span = meta.and_then(|(_, _, s)| *s);
        let body = pin_no_connect_body(&component_name, &signal_name, &net.kind, display_name);
        diagnostics.diagnostics.push(
            Diagnostic::categorized(path, &body, "pin.no_connect", EvalSeverity::Warning)
                .with_span(span),
        );
    }
    diagnostics
}
