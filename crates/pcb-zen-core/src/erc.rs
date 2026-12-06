use pcb_sch::Schematic;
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

pub fn run_schematic_erc(eval_output: &EvalOutput, _schematic: &Schematic) -> Diagnostics {
    let mut diagnostics = Diagnostics::default();
    for module in eval_output.module_tree().values() {
        for component in module.components() {
            let Some(symbol) = component.symbol().downcast_ref::<SymbolValue>() else {
                continue;
            };
            if !symbol.has_no_connect_signals() {
                continue;
            }
            for (signal_name, net_value) in component.connections() {
                let Some(net) = net_value.downcast_ref::<NetValue<'_>>() else {
                    continue;
                };
                let net_kind = net.net_kind_name();
                if net_kind == "NotConnected" || !symbol.is_signal_only_no_connect(signal_name) {
                    continue;
                }
                let body = pin_no_connect_body(component.name(), signal_name, net_kind, net.name());
                diagnostics.diagnostics.push(
                    Diagnostic::categorized(
                        net.declaration_path().unwrap_or_default(),
                        &body,
                        "pin.no_connect",
                        EvalSeverity::Warning,
                    )
                    .with_span(net.declaration_span()),
                );
            }
        }
    }
    diagnostics
}
