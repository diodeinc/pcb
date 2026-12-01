use crate::lang::r#enum::EnumValue;
use crate::lang::eval::frozen_context;
use crate::lang::interface::InterfaceValue;
use crate::lang::io_direction::IoDirection;
use crate::lang::module::{ModulePath, find_moved_span};
use crate::lang::net::{NetValue, net_kind_requires_name};
use crate::lang::part::PartValue;
use crate::lang::spice_model::SpiceModelValue;
use crate::lang::symbol::SymbolValue;
use crate::lang::type_info::TypeInfo;
use crate::moved::{
    Remapper, collect_existing_paths, is_valid_moved_depth, path_depth, scoped_path,
};
use crate::{Diagnostic, Diagnostics, FrozenComponentValue, ModuleValue, NetId, WithDiagnostics};
use itertools::Itertools;
use pcb_sch::physical::PhysicalValue;
use pcb_sch::position::{MirrorAxis, Position};
use pcb_sch::{AttributeValue, Instance, InstanceKind, InstanceRef, ModuleRef, Net, Schematic};
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use starlark::environment::FrozenModule;
use starlark::errors::EvalSeverity;
use starlark::values::{Value, dict::StarlarkDict, list::StarlarkList};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

#[derive(Default)]
struct NetInfo {
    name: Option<String>,
    ports: Vec<InstanceRef>,
    properties: HashMap<String, AttributeValue>,
    kind: Option<String>,
}

struct ConvertedCompModel {
    instance_ref: InstanceRef,
    definition: String,
    name: String,
    net_ids: Vec<NetId>,
    arg_str: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchematicBuildMode {
    Full,
    Compact,
}

struct ConvertedModule {
    instance_ref: InstanceRef,
    parent_link: Option<(InstanceRef, String)>,
    instances: Vec<(InstanceRef, Instance)>,
    introduced_nets: Vec<(NetId, Option<String>, String)>,
    port_refs: Vec<InstanceRef>,
    comp_models: Vec<ConvertedCompModel>,
}

pub(crate) struct ModuleConverter<'v> {
    schematic: Schematic,
    net_to_info: HashMap<NetId, NetInfo>,
    comp_models: Vec<ConvertedCompModel>,
    module_instances: Vec<(InstanceRef, &'v ModuleValue<'v>)>,
    net_name_aliases: HashMap<String, String>,
    net_property_conflicts: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModuleSignature {
    parameters: Vec<ParameterInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ParameterInfo {
    name: String,
    typ: TypeInfo,
    optional: bool,
    has_default: bool,
    is_config: bool,
    help: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    direction: Option<IoDirection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_value: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_values: Option<Vec<JsonValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_display: Option<Vec<String>>,
}

fn serialize_value(value: Value) -> JsonValue {
    if let Some(list) = StarlarkList::from_value(value) {
        return JsonValue::Array(list.values().map(serialize_value).collect());
    }
    if let Some(dict) = StarlarkDict::from_value(value) {
        return JsonValue::Object(
            dict.entries()
                .map(|(k, v)| {
                    (
                        k.unpack_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| k.to_string()),
                        serialize_value(v),
                    )
                })
                .collect(),
        );
    }
    if let Some(net) = value.downcast_ref::<NetValue<'_>>() {
        let props: serde_json::Map<_, _> = net
            .properties()
            .iter()
            .map(|(k, v)| (k.clone(), serialize_value(*v)))
            .collect();
        return json!({ "Net": { "id": net.id(), "kind": net.net_kind_name(), "name": net.name(), "properties": props } });
    }
    if let Some(iface) = value.downcast_ref::<InterfaceValue<'_>>() {
        let fields: serde_json::Map<_, _> = iface
            .fields()
            .iter()
            .map(|(k, v)| (k.clone(), serialize_value(*v)))
            .collect();
        return json!({ "Interface": { "fields": fields } });
    }
    if let Some(ev) = value.downcast_ref::<EnumValue>() {
        return JsonValue::String(ev.value().to_string());
    }
    if let Some(&pv) = value.downcast_ref::<PhysicalValue>() {
        return JsonValue::String(pv.to_string());
    }
    value
        .to_json_value()
        .unwrap_or_else(|_| json!({ "Unsupported": value.get_type() }))
}

fn find_net_field_path(value: Value<'_>, target: &str) -> Option<Vec<String>> {
    if let Some(net) = value.downcast_ref::<NetValue<'_>>() {
        return (net.name() == target).then(Vec::new);
    }
    let iface = value.downcast_ref::<InterfaceValue<'_>>()?;
    for (k, v) in iface.fields().iter() {
        if let Some(mut path) = find_net_field_path(*v, target) {
            path.insert(0, k.clone());
            return Some(path);
        }
    }
    None
}

fn resolve_net_id_along_path(value: Value<'_>, path: &[String]) -> Option<NetId> {
    let Some((head, tail)) = path.split_first() else {
        return value.downcast_ref::<NetValue<'_>>().map(|n| n.id());
    };
    let next = *value
        .downcast_ref::<InterfaceValue<'_>>()?
        .fields()
        .get(head)?;
    resolve_net_id_along_path(next, tail)
}

impl<'v> ModuleConverter<'v> {
    pub(crate) fn new() -> Self {
        Self {
            schematic: Schematic::new(),
            net_to_info: HashMap::new(),
            comp_models: Vec::new(),
            module_instances: Vec::new(),
            net_name_aliases: HashMap::new(),
            net_property_conflicts: Vec::new(),
        }
    }

    pub(crate) fn build(
        mut self,
        modules: &'v BTreeMap<ModulePath, FrozenModule>,
        mode: SchematicBuildMode,
    ) -> WithDiagnostics<Schematic> {
        let module_tree: BTreeMap<ModulePath, &'v ModuleValue<'v>> = modules
            .iter()
            .map(|(path, fm)| (path.clone(), &frozen_context(fm).module))
            .collect();
        let root_module = module_tree[&ModulePath::root()];
        let root_modref = ModuleRef::new(root_module.source_path(), root_module.path().name());
        self.schematic.set_root_ref(InstanceRef::new(
            ModuleRef::new(root_module.source_path(), "<root>"),
            Vec::new(),
        ));

        let entries: Vec<(&ModulePath, &FrozenModule)> = modules.iter().collect();
        let convert_one = |(path, fm): &(&ModulePath, &FrozenModule)| {
            convert_module_standalone(path, &frozen_context(fm).module, &root_modref, mode)
        };
        #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
        let converted: anyhow::Result<Vec<_>> = if entries.len() >= 8 {
            entries.par_iter().map(convert_one).collect()
        } else {
            entries.iter().map(convert_one).collect()
        };
        #[cfg(not(all(feature = "native", not(target_arch = "wasm32"))))]
        let converted: anyhow::Result<Vec<_>> = entries.iter().map(convert_one).collect();

        let converted = match converted {
            Ok(c) => c,
            Err(err) => {
                let mut diagnostics = Diagnostics::default();
                diagnostics.push(err.into());
                return WithDiagnostics {
                    output: None,
                    diagnostics,
                };
            }
        };

        self.schematic
            .instances
            .reserve(converted.iter().map(|c| c.instances.len()).sum());
        self.module_instances.reserve(converted.len());

        let include_symbol_values = mode == SchematicBuildMode::Full;
        for (cm, (_, fm)) in converted.into_iter().zip(entries.iter()) {
            let module = &frozen_context(fm).module;
            for (net_id, scoped_name, kind) in cm.introduced_nets {
                let info = self.net_to_info.entry(net_id).or_default();
                if let Some(scoped_name) = scoped_name {
                    match &info.name {
                        Some(canonical) if *canonical != scoped_name => {
                            self.net_name_aliases.insert(scoped_name, canonical.clone());
                        }
                        None => info.name = Some(scoped_name),
                        _ => {}
                    }
                }
                info.kind.get_or_insert(kind);
            }
            let mut port_refs = cm.port_refs.into_iter();
            for component in module.components() {
                if let Some(symbol) = component.symbol().downcast_ref::<SymbolValue>() {
                    let connections = component.connections();
                    for (signal_name, _) in symbol.signal_to_pads() {
                        if let Some(net_val) = connections.get(signal_name) {
                            let net = net_val.downcast_ref::<NetValue<'_>>().unwrap();
                            self.apply_port_net(
                                net,
                                Some(port_refs.next().unwrap()),
                                include_symbol_values,
                            );
                        }
                    }
                }
            }
            self.comp_models.extend(cm.comp_models);
            for (inst_ref, inst) in cm.instances {
                self.schematic.add_instance(inst_ref, inst);
            }
            if let Some((parent_ref, child_name)) = cm.parent_link
                && let Some(parent_inst) = self.schematic.instances.get_mut(&parent_ref)
            {
                parent_inst.add_child(child_name, cm.instance_ref.clone());
            }
            self.module_instances.push((cm.instance_ref, module));
        }

        let mut unused_io_diags = Diagnostics::default();
        self.diagnose_unused_module_io(&module_tree, &mut unused_io_diags);

        for (&net_id, info) in &mut self.net_to_info {
            if info.kind.as_deref() == Some("NotConnected") && info.ports.is_empty() {
                continue;
            }
            if info.kind.as_deref().is_none_or(net_kind_requires_name) && info.name.is_none() {
                let mut diagnostics = Diagnostics::default();
                diagnostics.push(Diagnostic::new(
                    "Net is unnamed",
                    EvalSeverity::Error,
                    Path::new(root_module.source_path()),
                ));
                return WithDiagnostics {
                    output: None,
                    diagnostics,
                };
            }
            let kind = info.kind.take().unwrap_or_else(|| "Net".to_string());
            let name = info.name.clone().unwrap_or_default();
            self.schematic.add_net(Net {
                kind,
                id: net_id,
                name,
                ports: std::mem::take(&mut info.ports),
                properties: std::mem::take(&mut info.properties),
            });
        }

        for model in &self.comp_models {
            let comp_inst = self
                .schematic
                .instances
                .get_mut(&model.instance_ref)
                .unwrap();
            comp_inst.add_attribute(crate::attrs::MODEL_DEF, model.definition.clone());
            comp_inst.add_attribute(crate::attrs::MODEL_NAME, model.name.clone());
            let net_names = model
                .net_ids
                .iter()
                .map(|id| {
                    AttributeValue::String(self.net_to_info[id].name.clone().unwrap_or_default())
                })
                .collect();
            comp_inst.add_attribute(crate::attrs::MODEL_NETS, AttributeValue::Array(net_names));
            comp_inst.add_attribute(
                crate::attrs::MODEL_ARGS,
                AttributeValue::String(model.arg_str.clone()),
            );
        }

        self.schematic.assign_reference_designators_in_place();

        let (mut diagnostics, mut filtered_moved_paths) =
            self.validate_and_filter_moved_directives();
        self.diagnose_missing_bom_part_components(&mut diagnostics);
        diagnostics.diagnostics.extend(unused_io_diags.diagnostics);
        diagnose_ignored_schematic_option(&module_tree, &mut diagnostics);
        self.diagnose_not_connected_multi_port(root_module.source_path(), &mut diagnostics);

        let mut seen = HashSet::new();
        for conflict in std::mem::take(&mut self.net_property_conflicts) {
            if seen.insert(conflict.body.clone()) {
                diagnostics.push(conflict);
            }
        }
        for (scoped, canonical) in &self.net_name_aliases {
            filtered_moved_paths
                .entry(scoped.clone())
                .or_insert_with(|| canonical.clone());
        }

        self.schematic.moved_paths = filtered_moved_paths;
        if mode == SchematicBuildMode::Full {
            self.post_process_all_positions();
        }
        WithDiagnostics {
            output: Some(self.schematic),
            diagnostics,
        }
    }

    fn diagnose_not_connected_multi_port(
        &self,
        root_source_path: &str,
        diagnostics: &mut Diagnostics,
    ) {
        for net in self
            .schematic
            .nets
            .values()
            .filter(|n| n.kind == "NotConnected")
        {
            let ports: BTreeSet<(String, String)> = net
                .ports
                .iter()
                .filter_map(|port_ref| {
                    let (comp_ref, pin_name) =
                        self.schematic.component_ref_and_pin_for_port(port_ref)?;
                    let refdes = self
                        .schematic
                        .instances
                        .get(&comp_ref)
                        .and_then(|inst| inst.reference_designator.clone())
                        .unwrap_or_else(|| comp_ref.instance_path.join("."));
                    Some((refdes, pin_name))
                })
                .collect();
            report_not_connected_multi_port(root_source_path, ports, diagnostics);
        }
    }

    fn diagnose_missing_bom_part_components(&self, diagnostics: &mut Diagnostics) {
        for inst in self.schematic.instances.values() {
            if inst.kind != InstanceKind::Component
                || inst.dnp()
                || inst.skip_bom()
                || inst.part().is_some()
            {
                continue;
            }
            let name = inst
                .reference_designator
                .as_deref()
                .unwrap_or(inst.type_ref.module_name.as_ref());
            let kind = if inst.string_attr(&[crate::attrs::BOM_MPN]).is_some() {
                "bom.underspecified"
            } else if is_generic_bom_exempt(
                inst.component_type().as_deref(),
                inst.string_attr(&["connector_type", "Connector_type"])
                    .as_deref(),
            ) {
                continue;
            } else {
                "bom.unspecified"
            };
            diagnostics.push(Diagnostic::categorized(
                &inst.type_ref.source_path.to_string_lossy(),
                &missing_bom_body(kind, name),
                kind,
                EvalSeverity::Warning,
            ));
        }
    }

    fn diagnose_unused_module_io(
        &self,
        module_tree: &BTreeMap<ModulePath, &'v ModuleValue<'v>>,
        diagnostics: &mut Diagnostics,
    ) {
        let mut net_modules: HashSet<(NetId, &[String])> =
            HashSet::with_capacity(self.net_to_info.len() * 2);
        for (&net_id, info) in &self.net_to_info {
            for port in &info.ports {
                let mut len = port.instance_path.len();
                while net_modules.insert((net_id, &port.instance_path[..len])) && len > 0 {
                    len -= 1;
                }
            }
        }

        for (path, module) in module_tree {
            let segs = path.segments.as_slice();
            for param in module.signature().iter().filter(|p| !p.is_config) {
                let Some(actual) = param.actual_value else {
                    continue;
                };
                let (has_net, used) = check_net_ids_used(actual, segs, &net_modules);
                if !has_net || used {
                    continue;
                }
                let body = if path.is_root() {
                    format!("io() '{}' is not connected to any ports", param.name)
                } else {
                    format!(
                        "io() '{}' in module '{path}' is not connected to any ports",
                        param.name
                    )
                };
                let diag_path = param
                    .declaration_call_stack
                    .frames
                    .iter()
                    .rev()
                    .find_map(|f| f.location.as_ref())
                    .map(|loc| loc.file.filename().to_string())
                    .unwrap_or_else(|| module.source_path().to_string());
                diagnostics.push(
                    Diagnostic::categorized(
                        &diag_path,
                        &body,
                        "module.io.unused",
                        EvalSeverity::Warning,
                    )
                    .with_span(param.declaration_span)
                    .with_call_stack(Some(param.declaration_call_stack.clone())),
                );
            }
        }
    }

    fn apply_port_net(
        &mut self,
        net: &NetValue<'_>,
        port_ref: Option<InstanceRef>,
        include_symbol_values: bool,
    ) {
        let net_info = self.net_to_info.entry(net.id()).or_default();
        net_info
            .kind
            .get_or_insert_with(|| net.net_kind_name().to_string());

        if let Some(port_ref) = port_ref {
            net_info.ports.push(port_ref.clone());
            if net_info.kind.as_deref() == Some("NotConnected")
                && net.original_name_opt().is_none()
                && net_info.ports.len() == 1
            {
                net_info.name = stable_single_port_not_connected_scoped_name(&port_ref);
            }
            if net_info.name.is_none() && !net.name().is_empty() {
                let mod_len = port_ref.instance_path.len().saturating_sub(2);
                let segs = &port_ref.instance_path[..mod_len];
                net_info.name = Some(if segs.is_empty() {
                    net.name().to_string()
                } else {
                    format!("{}.{}", segs.join("."), net.name())
                });
            }
        } else if net_info.name.is_none() && !net.name().is_empty() {
            net_info.name = Some(net.name().to_string());
        }

        let render = |v: &AttributeValue| match v {
            AttributeValue::String(s) => s.clone(),
            other => format!("{other:?}"),
        };
        for (key, val) in net.properties().iter() {
            let checked = matches!(key.as_str(), "impedance" | "differential_impedance");
            if !include_symbol_values && !checked {
                continue;
            }
            match net_info.properties.get(key.as_str()) {
                None => {
                    net_info
                        .properties
                        .insert(key.clone(), to_attribute_value(*val));
                }
                Some(existing) if checked => {
                    let attr_value = to_attribute_value(*val);
                    if *existing != attr_value {
                        self.net_property_conflicts.push(
                            Diagnostic::categorized(
                                net.declaration_path().unwrap_or_default(),
                                &format!(
                                    "Net '{}' has conflicting values for '{key}': keeping {}, ignoring {}",
                                    net_info.name.as_deref().unwrap_or(net.name()),
                                    render(existing),
                                    render(&attr_value),
                                ),
                                "net.property_conflict",
                                EvalSeverity::Warning,
                            )
                            .with_span(net.declaration_span()),
                        );
                    }
                }
                Some(_) => {}
            }
        }
    }

    fn post_process_all_positions(&mut self) {
        if self
            .module_instances
            .iter()
            .all(|(_, m)| m.positions().is_empty())
        {
            return;
        }
        let remapper = Remapper::from_path_map(self.schematic.moved_paths.clone());
        let net_names: HashSet<String> = self
            .net_to_info
            .values()
            .filter_map(|info| info.name.clone())
            .collect();

        for (instance_ref, module) in &self.module_instances {
            if module.positions().is_empty() {
                continue;
            }
            let module_path = instance_ref.instance_path.join(".");
            let prefix = format!("{module_path}.");
            for (key, pos) in module.positions().iter() {
                let scoped_key = scoped_path(&module_path, key);
                let remapped_key = remapper
                    .remap(&scoped_key)
                    .unwrap_or_else(|| scoped_key.clone());
                let is_canonical = remapped_key == scoped_key;
                let final_key = remapped_key.strip_prefix(&prefix).unwrap_or(&remapped_key);
                let position = Position {
                    x: pos.x,
                    y: pos.y,
                    rotation: pos.rotation,
                    mirror: pos
                        .mirror
                        .as_deref()
                        .and_then(MirrorAxis::from_comment_value),
                };
                let symbol_key = if self.is_instance_position(final_key, instance_ref) {
                    Some(format!("comp:{final_key}"))
                } else {
                    self.find_net_symbol_key(final_key, module, instance_ref, &net_names)
                };
                if let (Some(symbol_key), Some(inst)) =
                    (symbol_key, self.schematic.instances.get_mut(instance_ref))
                    && (!inst.symbol_positions.contains_key(&symbol_key) || is_canonical)
                {
                    inst.symbol_positions.insert(symbol_key, position);
                }
            }
        }
    }

    fn is_instance_position(&self, key: &str, instance_ref: &InstanceRef) -> bool {
        let key_without_unit = key.split('@').next().unwrap_or(key);
        key_without_unit
            .split('.')
            .try_fold(instance_ref, |cur, part| {
                self.schematic.instances.get(cur)?.children.get(part)
            })
            .is_some_and(|final_ref| self.schematic.instances.contains_key(final_ref))
    }

    fn find_net_symbol_key(
        &self,
        key: &str,
        module: &ModuleValue,
        instance_ref: &InstanceRef,
        net_names: &HashSet<String>,
    ) -> Option<String> {
        let (net_part, suffix) = key.rsplit_once('.').unwrap_or((key, "1"));

        let segments: Vec<&str> = net_part.split('.').collect();
        for split_idx in 1..segments.len() {
            let valid_mod = segments[..split_idx]
                .iter()
                .try_fold(instance_ref, |cur, part| {
                    let child_ref = self.schematic.instances.get(cur)?.children.get(*part)?;
                    (self.schematic.instances.get(child_ref)?.kind == InstanceKind::Module)
                        .then_some(child_ref)
                })
                .is_some();
            if valid_mod && net_names.contains(&segments[split_idx..].join(".")) {
                return Some(format!("sym:{net_part}#{suffix}"));
            }
        }

        for param in module.signature().iter().filter(|p| !p.is_config) {
            if let (Some(def), Some(actual)) = (param.default_value, param.actual_value)
                && let Some(field_path) = find_net_field_path(def, net_part)
                && let Some(net_id) = resolve_net_id_along_path(actual, &field_path)
                && let Some(name) = self
                    .net_to_info
                    .get(&net_id)
                    .and_then(|i| i.name.as_deref())
            {
                return Some(format!("sym:{name}#{suffix}"));
            }
        }

        let fq_name = if instance_ref.instance_path.is_empty() {
            net_part.to_string()
        } else {
            format!("{}.{net_part}", instance_ref.instance_path.join("."))
        };
        net_names
            .contains(&fq_name)
            .then(|| format!("sym:{fq_name}#{suffix}"))
    }

    fn validate_and_filter_moved_directives(&self) -> (Diagnostics, HashMap<String, String>) {
        if self
            .module_instances
            .iter()
            .all(|(_, m)| m.moved_directives().is_empty())
        {
            return (Diagnostics::default(), HashMap::new());
        }
        let mut diagnostics = Diagnostics::default();
        let mut filtered = HashMap::new();
        let existing = collect_existing_paths(&self.schematic.instances, &self.schematic.nets);
        validate_moved_directives(
            self.module_instances
                .iter()
                .map(|(r, m)| (r.instance_path.join("."), *m)),
            &existing,
            &mut diagnostics,
            Some(&mut filtered),
        );
        (diagnostics, filtered)
    }
}

fn validate_moved_directives<'v>(
    modules: impl Iterator<Item = (String, &'v ModuleValue<'v>)>,
    existing: &HashSet<String>,
    diagnostics: &mut Diagnostics,
    mut filtered: Option<&mut HashMap<String, String>>,
) {
    for (module_path, module) in modules {
        for (old, (new, auto_generated)) in module.moved_directives().iter() {
            let old_scoped = scoped_path(&module_path, old);
            let new_scoped = scoped_path(&module_path, new);
            if *auto_generated {
                if let Some(f) = filtered.as_deref_mut()
                    && existing.contains(&new_scoped)
                {
                    f.insert(old_scoped, new_scoped);
                }
                continue;
            }
            let warn = if !is_valid_moved_depth(old, new) {
                Some((
                    format!(
                        "moved(\"{old}\", \"{new}\"): at least one path must be a direct child (no dots; depth 1), but got depths {} and {}",
                        path_depth(old),
                        path_depth(new)
                    ),
                    "moved.invalid_depth",
                    false,
                ))
            } else if existing.contains(&old_scoped) {
                Some((
                    format!("moved() references path '{old}' that still exists."),
                    "moved.old_path_exists",
                    false,
                ))
            } else if !existing.contains(&new_scoped) {
                Some((
                    format!("moved() references path '{new}' that doesn't exist."),
                    "moved.new_path_missing",
                    true,
                ))
            } else {
                if let Some(f) = filtered.as_deref_mut() {
                    f.insert(old_scoped, new_scoped);
                }
                None
            };
            if let Some((body, kind, highlight_new)) = warn {
                let span = find_moved_span(module.source_path(), old, new, highlight_new);
                diagnostics.push(
                    Diagnostic::categorized(
                        module.source_path(),
                        &body,
                        kind,
                        EvalSeverity::Warning,
                    )
                    .with_span(span),
                );
            }
        }
    }
}

fn convert_module_standalone<'v>(
    path: &ModulePath,
    module: &'v ModuleValue<'v>,
    root_modref: &ModuleRef,
    mode: SchematicBuildMode,
) -> anyhow::Result<ConvertedModule> {
    let instance_ref = InstanceRef::new(root_modref.clone(), path.segments.clone());
    let parent_link = path.parent().map(|p| {
        (
            InstanceRef::new(root_modref.clone(), p.segments),
            module.path().name(),
        )
    });

    let mut inst = Instance::module(ModuleRef::new(module.source_path(), "<root>"));
    if mode == SchematicBuildMode::Full || path.is_root() {
        for (k, v) in module.properties().iter() {
            inst.add_attribute(k.clone(), to_attribute_value(*v));
        }
        let is_dnp = module.properties().get("dnp").is_some_and(|v| {
            v.unpack_str()
                .map(|s| s.eq_ignore_ascii_case("true") || s == "1")
                .unwrap_or_else(|| v.unpack_bool().unwrap_or(false))
        });
        if is_dnp {
            inst.add_attribute(crate::attrs::DNP.to_string(), AttributeValue::Boolean(true));
        }
    }

    let sig = module.signature();
    let include_sig = match mode {
        SchematicBuildMode::Full => !sig.is_empty(),
        SchematicBuildMode::Compact => !sig.is_empty() && path.is_root(),
    };
    if include_sig {
        let parameters = sig
            .iter()
            .map(|p| ParameterInfo {
                name: p.name.clone(),
                typ: TypeInfo::from_value(p.type_value),
                optional: p.optional,
                has_default: p.default_value.is_some(),
                is_config: p.is_config,
                help: p.help.clone(),
                direction: p.direction,
                value: p.actual_value.map(serialize_value),
                default_value: p.default_value.map(serialize_value),
                allowed_values: p
                    .allowed_values
                    .as_ref()
                    .map(|vs| vs.iter().copied().map(serialize_value).collect()),
                allowed_display: p.allowed_display(),
            })
            .collect();
        inst.add_attribute(
            crate::attrs::SIGNATURE,
            AttributeValue::Json(
                serde_json::to_value(ModuleSignature { parameters }).unwrap_or_default(),
            ),
        );
    }

    let module_path = instance_ref.instance_path.join(".");
    let introduced_nets = module
        .introduced_nets()
        .iter()
        .map(|(&net_id, net)| {
            let local = net.name.as_str();
            let scoped = (!local.is_empty()).then(|| scoped_path(&module_path, local));
            (net_id, scoped, net.kind.clone())
        })
        .collect();

    let components = module.components();
    let mut instances = Vec::with_capacity(1 + components.size_hint().0 * 4);
    let mut port_refs = Vec::new();
    let mut comp_models = Vec::new();
    for component in components {
        let child_ref = instance_ref.append(component.name().to_string());
        convert_component_standalone(
            component,
            &child_ref,
            mode,
            &mut instances,
            &mut port_refs,
            &mut comp_models,
        )?;
        inst.add_child(component.name().to_string(), child_ref);
    }
    instances.push((instance_ref.clone(), inst));

    Ok(ConvertedModule {
        instance_ref,
        parent_link,
        instances,
        introduced_nets,
        port_refs,
        comp_models,
    })
}

fn convert_component_standalone<'v>(
    component: &'v FrozenComponentValue<'v>,
    instance_ref: &InstanceRef,
    mode: SchematicBuildMode,
    instances: &mut Vec<(InstanceRef, Instance)>,
    port_refs: &mut Vec<InstanceRef>,
    comp_models: &mut Vec<ConvertedCompModel>,
) -> anyhow::Result<()> {
    let comp_type_ref = ModuleRef::new(component.source_path(), component.name());
    let mut comp_inst = Instance::component(comp_type_ref.clone());

    let full = mode == SchematicBuildMode::Full;
    for (k, v) in [
        (crate::attrs::PREFIX, Some(component.prefix())),
        (
            crate::attrs::BOM_MPN,
            component
                .part()
                .is_none()
                .then(|| component.bom_mpn())
                .flatten(),
        ),
        (crate::attrs::TYPE, component.ctype()),
    ] {
        if let Some(v) = v {
            comp_inst.add_attribute(k, AttributeValue::String(v.to_owned()));
        }
    }
    if full {
        for (k, v) in [
            (crate::attrs::FOOTPRINT, Some(component.footprint())),
            (crate::attrs::MPN, component.mpn()),
            (crate::attrs::MANUFACTURER, component.manufacturer()),
            (crate::attrs::DATASHEET, component.datasheet()),
            (crate::attrs::DESCRIPTION, component.description()),
        ] {
            if let Some(v) = v {
                comp_inst.add_attribute(k, AttributeValue::String(v.to_owned()));
            }
        }
    }
    if let Some(part) = component.part() {
        comp_inst.add_attribute(
            crate::attrs::PART,
            AttributeValue::Json(part.to_json_value()),
        );
    }
    for (k, v) in component.properties().iter() {
        if k != crate::attrs::PART
            && (full || matches!(k.as_str(), "connector_type" | "Connector_type"))
        {
            comp_inst.add_attribute(k.clone(), to_attribute_value(*v));
        }
    }
    for (k, flag) in [
        (crate::attrs::DNP, component.dnp()),
        (crate::attrs::SKIP_BOM, component.skip_bom()),
        (crate::attrs::SKIP_POS, full && component.skip_pos()),
    ] {
        if flag {
            comp_inst.add_attribute(k.to_string(), AttributeValue::Boolean(true));
        }
    }

    if mode == SchematicBuildMode::Full
        && let Some(model_val) = component.spice_model()
    {
        let model = model_val
            .downcast_ref::<SpiceModelValue<'_>>()
            .ok_or_else(|| {
                anyhow::anyhow!("Expected spice model for component {}", component.name())
            })?;
        comp_models.push(ConvertedCompModel {
            instance_ref: instance_ref.clone(),
            definition: model.definition.clone(),
            name: model.name.clone(),
            net_ids: model
                .nets()
                .iter()
                .map(|n| n.downcast_ref::<NetValue<'_>>().unwrap().id())
                .collect(),
            arg_str: model
                .args()
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .join(" "),
        });
    }

    if let Some(symbol) = component.symbol().downcast_ref::<SymbolValue>() {
        if full {
            comp_inst.internal_connectivity = symbol.internal_connectivity().clone();
            for (k, v) in [
                (crate::attrs::SYMBOL_NAME, symbol.name()),
                (crate::attrs::SYMBOL_PATH, symbol.source_uri()),
                (crate::attrs::SYMBOL_VALUE, symbol.raw_sexp()),
            ] {
                if let Some(v) = v {
                    comp_inst.add_attribute(k.to_string(), AttributeValue::String(v.to_string()));
                }
            }
            if let Some(ver) = symbol.source_format_version() {
                comp_inst.add_attribute(
                    pcb_sch::ATTR_SYMBOL_FORMAT_VERSION.to_string(),
                    AttributeValue::Number(ver as f64),
                );
            }
        } else if symbol.is_multi_unit()
            && let Some(raw) = symbol.raw_sexp()
        {
            comp_inst.add_attribute(
                crate::attrs::SYMBOL_VALUE.to_string(),
                AttributeValue::String(raw.to_string()),
            );
        }

        let connections = component.connections();
        for (signal_name, pads) in symbol.signal_to_pads() {
            let connected = if let Some(net_val) = connections.get(signal_name) {
                net_val.downcast_ref::<NetValue<'_>>().ok_or_else(|| {
                    anyhow::anyhow!("Expected net value for pin '{signal_name}', found '{net_val}'")
                })?;
                true
            } else {
                false
            };
            if !full && !connected {
                continue;
            }
            let pin_inst_ref = instance_ref.append(signal_name.clone());
            let mut pin_inst = Instance::port(comp_type_ref.clone());
            pin_inst.add_attribute(
                crate::attrs::PADS,
                AttributeValue::Array(pads.iter().cloned().map(AttributeValue::String).collect()),
            );
            instances.push((pin_inst_ref.clone(), pin_inst));
            if full {
                comp_inst.add_child(signal_name.clone(), pin_inst_ref.clone());
            }
            if connected {
                port_refs.push(pin_inst_ref);
            }
        }
    }

    instances.push((instance_ref.clone(), comp_inst));
    Ok(())
}

fn is_generic_bom_exempt(ctype: Option<&str>, connector_type: Option<&str>) -> bool {
    matches!(
        ctype,
        Some(
            "resistor"
                | "capacitor"
                | "led"
                | "ferrite_bead"
                | "inductor"
                | "rectifier"
                | "zener"
                | "tvs"
                | "crystal"
        )
    ) || (ctype == Some("connector")
        && connector_type.is_some_and(|t| t.eq_ignore_ascii_case("pin header")))
}

fn missing_bom_body(kind: &str, name: &str) -> String {
    if kind == "bom.underspecified" {
        format!(
            "Component '{name}' is included in the BOM but is missing manufacturer information. Set `Manufacturer_Name` on the symbol, or pass `part=Part(...)`."
        )
    } else {
        format!(
            "Component '{name}' is included in the BOM but is missing part information. Set `Manufacturer_Part_Number` and `Manufacturer_Name` on the symbol, or pass `part=Part(...)`."
        )
    }
}

fn report_not_connected_multi_port(
    root_source_path: &str,
    ports: BTreeSet<(String, String)>,
    diagnostics: &mut Diagnostics,
) {
    if ports.len() <= 1 {
        return;
    }
    let rendered = ports
        .iter()
        .take(8)
        .map(|(r, p)| format!("{r}.{p}"))
        .join(", ");
    let suffix = if ports.len() <= 8 {
        String::new()
    } else {
        format!(", … (+{} more)", ports.len() - 8)
    };
    diagnostics.push(Diagnostic::categorized(
        root_source_path,
        &format!(
            "NotConnected net connects to {} ports: {rendered}{suffix}. NotConnected nets should connect to at most one port.",
            ports.len()
        ),
        "net.notconnected.multi_port",
        EvalSeverity::Warning,
    ));
}

fn diagnose_ignored_schematic_option<'v>(
    module_tree: &BTreeMap<ModulePath, &'v ModuleValue<'v>>,
    diagnostics: &mut Diagnostics,
) {
    let linked = |m: &ModuleValue| m.properties().contains_key(pcb_sch::ATTR_SCHEMATIC_PATH);
    if !linked(module_tree[&ModulePath::root()]) {
        return;
    }
    for (path, module) in module_tree {
        let Some((file, span)) = module.call_site.as_ref().filter(|_| linked(module)) else {
            continue;
        };
        for opt in ["collapse", "embed"]
            .into_iter()
            .filter(|o| module.properties().contains_key(*o))
        {
            diagnostics.push(
                Diagnostic::categorized(
                    file,
                    &format!("`schematic=\"{opt}\"` is ignored: '{path}' declares Project() in a linked schematic"),
                    "module.schematic.ignored",
                    EvalSeverity::Warning,
                )
                .with_span(Some(*span)),
            );
        }
    }
}

fn stable_single_port_not_connected_scoped_name(port: &InstanceRef) -> Option<String> {
    let path = &port.instance_path;
    if path.is_empty() {
        return None;
    }
    let sanitize = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if !c.is_ascii() || c.is_whitespace() || c == '.' || c == '@' {
                    '_'
                } else {
                    c
                }
            })
            .collect()
    };
    let (prefix, local) = if path.len() >= 2 {
        (
            path[..path.len() - 2].join("."),
            format!(
                "NC_{}_{}",
                sanitize(&path[path.len() - 2]),
                sanitize(&path[path.len() - 1])
            ),
        )
    } else {
        (
            String::new(),
            format!("NC_{}", sanitize(path.last().unwrap())),
        )
    };
    Some(scoped_path(&prefix, &local))
}

fn check_net_ids_used(
    value: Value,
    segs: &[String],
    net_modules: &HashSet<(NetId, &[String])>,
) -> (bool, bool) {
    if let Some(net) = value.downcast_ref::<NetValue<'_>>() {
        return (true, net_modules.contains(&(net.id(), segs)));
    }
    if let Some(iface) = value.downcast_ref::<InterfaceValue<'_>>() {
        let mut has_any = false;
        for field in iface.fields().values() {
            let (h, u) = check_net_ids_used(*field, segs, net_modules);
            if u {
                return (true, true);
            }
            has_any |= h;
        }
        return (has_any, false);
    }
    (false, false)
}

fn to_attribute_value(v: Value<'_>) -> AttributeValue {
    if let Some(s) = v.unpack_str() {
        AttributeValue::String(s.to_string())
    } else if let Some(n) = v.unpack_i32() {
        AttributeValue::Number(n as f64)
    } else if let Some(b) = v.unpack_bool() {
        AttributeValue::Boolean(b)
    } else if let Some(&pv) = v.downcast_ref::<PhysicalValue>() {
        AttributeValue::String(pv.to_string())
    } else if let Some(ev) = v.downcast_ref::<EnumValue>() {
        AttributeValue::String(ev.value().to_string())
    } else if let Some(part) = v.downcast_ref::<PartValue>() {
        AttributeValue::Json(part.to_json_value())
    } else if let Some(list) = StarlarkList::from_value(v) {
        AttributeValue::Array(
            list.values()
                .map(|item| {
                    if let Some(s) = item.unpack_str() {
                        AttributeValue::String(s.to_string())
                    } else if let Some(n) = item.unpack_i32() {
                        AttributeValue::Number(n as f64)
                    } else if let Some(b) = item.unpack_bool() {
                        AttributeValue::Boolean(b)
                    } else if let Some(part) = item.downcast_ref::<PartValue>() {
                        AttributeValue::Json(part.to_json_value())
                    } else {
                        AttributeValue::String(item.to_string())
                    }
                })
                .collect(),
        )
    } else {
        AttributeValue::String(v.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst_ref(path: &[&str]) -> InstanceRef {
        InstanceRef {
            module: ModuleRef::new("/test.zen", "<root>"),
            instance_path: path.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    #[test]
    fn stable_single_port_not_connected_scoped_name_root_two_segments() {
        assert_eq!(
            stable_single_port_not_connected_scoped_name(&inst_ref(&["R1", "P2"])).as_deref(),
            Some("NC_R1_P2")
        );
    }

    #[test]
    fn stable_single_port_not_connected_scoped_name_with_module_prefix() {
        assert_eq!(
            stable_single_port_not_connected_scoped_name(&inst_ref(&["Power", "DcDc", "U1", "SW"]))
                .as_deref(),
            Some("Power.DcDc.NC_U1_SW")
        );
    }

    #[test]
    fn stable_single_port_not_connected_scoped_name_one_segment() {
        assert_eq!(
            stable_single_port_not_connected_scoped_name(&inst_ref(&["SW"])).as_deref(),
            Some("NC_SW")
        );
    }

    #[test]
    fn stable_single_port_not_connected_scoped_name_empty_path_returns_none() {
        assert_eq!(
            stable_single_port_not_connected_scoped_name(&inst_ref(&[])),
            None
        );
    }

    #[test]
    fn stable_single_port_not_connected_scoped_name_sanitizes_fragments() {
        assert_eq!(
            stable_single_port_not_connected_scoped_name(&inst_ref(&[
                "Top",
                "U1@A.B",
                "PF0 OSC_IN"
            ]))
            .as_deref(),
            Some("Top.NC_U1_A_B_PF0_OSC_IN")
        );
    }
}
