use std::collections::{BTreeMap, BTreeSet, HashSet};

use anyhow::Result;
use pcb_sch::{InstanceKind, InstanceRef, ModuleRef, Schematic};

use super::{
    ComponentIdentity, ComponentNode, ComponentOrigin, ConnectionGroup, ConnectionOrigin,
    ConnectivityGraph, Terminal,
};
use crate::{component_slots, root_interface};

type ComponentPaths<'a> = HashSet<(&'a ModuleRef, &'a [String])>;

fn component_paths(netlist: &Schematic) -> ComponentPaths<'_> {
    netlist
        .instances
        .iter()
        .filter(|(_, inst)| inst.kind == InstanceKind::Component)
        .map(|(inst_ref, _)| (&inst_ref.module, inst_ref.instance_path.as_slice()))
        .collect()
}

pub(super) fn reduce(netlist: &Schematic) -> Result<ConnectivityGraph> {
    let (components, groups) = rayon::join(
        || -> Result<Vec<ComponentNode>> {
            let mut components = component_slots::component_slot_keys(netlist)?
                .into_iter()
                .map(|slot| ComponentNode {
                    managed_slot: Some(slot),
                    origin: ComponentOrigin::Zener,
                })
                .collect::<Vec<_>>();
            components.sort();
            Ok(components)
        },
        || -> Result<Vec<ConnectionGroup>> {
            let interface_ports = match &netlist.root_ref {
                Some(root) => root_interface::ports_by_net(netlist, root)?,
                None => BTreeMap::new(),
            };
            let comp_paths = component_paths(netlist);
            let mut nets = named_connected_nets(netlist).collect::<Vec<_>>();
            nets.sort_by(|a, b| a.name.cmp(&b.name));
            let build_group = |net: &pcb_sch::Net| {
                let name = net.name.as_str();
                let mut terminals = net
                    .ports
                    .iter()
                    .filter_map(|port| component_terminal_fast(netlist, &comp_paths, port))
                    .collect::<BTreeSet<_>>();
                if let Some(ports) = interface_ports.get(name) {
                    terminals.extend(
                        ports
                            .iter()
                            .map(|port| Terminal::InterfacePort { name: port.clone() }),
                    );
                }
                ConnectionGroup {
                    names: BTreeSet::from([name.to_string()]),
                    terminals,
                    origins: BTreeSet::from([ConnectionOrigin::ZenerNet {
                        name: name.to_string(),
                    }]),
                }
            };
            Ok(if nets.len() >= 64 {
                use rayon::prelude::*;
                nets.into_par_iter().map(build_group).collect()
            } else {
                nets.into_iter().map(build_group).collect()
            })
        },
    );

    Ok(ConnectivityGraph {
        components: components?,
        groups: groups?,
    })
}

/// Component pins on named nets, restricted to the given managed component paths.
pub(crate) fn connected_terminals_for_components(
    netlist: &Schematic,
    wanted_components: &HashSet<&str>,
) -> BTreeSet<Terminal> {
    if wanted_components.is_empty() {
        return BTreeSet::new();
    }
    let comp_paths = component_paths(netlist);
    named_connected_nets(netlist)
        .flat_map(|net| &net.ports)
        .filter_map(|port| {
            let terminal = component_terminal_fast(netlist, &comp_paths, port)?;
            match &terminal {
                Terminal::ComponentPin {
                    component: ComponentIdentity::ManagedPath(path),
                    ..
                } if wanted_components.contains(path.as_str()) => Some(terminal),
                _ => None,
            }
        })
        .collect()
}

pub(crate) fn not_connected_terminals(netlist: &Schematic) -> BTreeSet<Terminal> {
    let comp_paths = component_paths(netlist);
    netlist
        .nets
        .values()
        .filter(|net| net.kind == "NotConnected")
        .flat_map(|net| &net.ports)
        .filter_map(|port| component_terminal_fast(netlist, &comp_paths, port))
        .collect()
}

pub(crate) fn named_connected_nets(netlist: &Schematic) -> impl Iterator<Item = &pcb_sch::Net> {
    netlist
        .nets
        .values()
        .filter(|net| net.kind != "NotConnected" && !net.name.is_empty())
}

fn component_terminal_fast(
    netlist: &Schematic,
    comp_paths: &ComponentPaths<'_>,
    port: &InstanceRef,
) -> Option<Terminal> {
    let path = port.instance_path.as_slice();
    let comp_len = (1..path.len())
        .rev()
        .find(|&len| comp_paths.contains(&(&port.module, &path[..len])))?;
    let component_path = crate::canonical_component_path(&path[..comp_len])?;
    let pin_path = &path[comp_len..];
    let pin_name = if pin_path.len() == 1 {
        pin_path[0].clone()
    } else {
        pin_path.join(".")
    };
    let pin_numbers = component_slots::port_pad_numbers(netlist, port)
        .into_iter()
        .filter(|number| !number.is_empty())
        .collect();
    Some(Terminal::ComponentPin {
        component: ComponentIdentity::ManagedPath(component_path),
        pin_name,
        pin_numbers,
    })
}
