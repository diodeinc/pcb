#![allow(clippy::needless_lifetimes)]

use allocative::Allocative;
use anyhow::anyhow;
use pcb_sch::physical::PhysicalValue;
use pcb_sexpr::kicad::footprint::FootprintSummary;
use starlark::{
    any::ProvidesStaticType,
    codemap::ResolvedSpan,
    collections::SmallMap,
    environment::GlobalsBuilder,
    errors::EvalSeverity,
    eval::Evaluator,
    values::{
        Absent, Freeze, Heap, NoSerialize, StarlarkRepresentations, StarlarkType, StarlarkValue,
        Trace, Value, ValueError, ValueTyped,
        dict::{AllocDict, StarlarkDict},
        list::{AllocList, StarlarkList},
        none::NoneType,
        starlark_value,
    },
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    path::{Path, PathBuf},
};
use tracing::info_span;

use crate::{
    config::ManifestPart,
    erc::pin_no_connect_body,
    lang::{
        evaluator_ext::EvaluatorExt,
        spice_model::{SpiceModelValue, resolve_spice_subcircuit, validate_spice_model},
    },
};

use super::footprint::{footprint_summary, resolve_file_backed_footprint};
use super::net::{ConnectionIntent, NetValue, generate_net_id};
use super::part::PartValue;
use super::path::normalize_path_to_package_uri;
use super::symbol::SymbolValue;
use super::validation::validate_identifier_name;

fn err(msg: impl Display) -> starlark::Error {
    starlark::Error::new_other(anyhow!("{msg}"))
}

#[derive(Clone, Debug, Trace, ProvidesStaticType, Allocative, Freeze)]
#[repr(C)]
pub struct ComponentData<'v> {
    pub(crate) part: Option<PartValue>,
    pub(crate) bom_mpn: Option<String>,
    pub(crate) spice_model: Option<Value<'v>>,
    pub(crate) dnp: bool,
    pub(crate) skip_bom: bool,
    pub(crate) skip_pos: bool,
    pub(crate) datasheet: Option<String>,
    pub(crate) component_datasheet: Option<String>,
    pub(crate) symbol_datasheet: Option<String>,
    pub(crate) properties: SmallMap<String, Value<'v>>,
}

#[derive(Clone, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[repr(C)]
pub struct ComponentGen<'v, T> {
    name: String,
    ctype: Option<String>,
    footprint: String,
    prefix: String,
    connections: SmallMap<String, Value<'v>>,
    data: T,
    source_path: String,
    /// File of the `Component()` call, which `declaration_span` points into. It
    /// is not `source_path` when a loaded function makes the call.
    declaration_path: String,
    #[allocative(skip)]
    declaration_span: Option<ResolvedSpan>,
    symbol: Value<'v>,
    description: Option<String>,
}

pub type ComponentValue<'v> = ComponentGen<'v, RefCell<ComponentData<'v>>>;
pub type FrozenComponentValue<'v> = ComponentGen<'v, ComponentData<'v>>;

impl<'v> Freeze<'v> for ComponentValue<'v> {
    type Frozen<'fv> = FrozenComponentValue<'fv>;

    fn freeze<'fv>(
        self,
        freezer: &starlark::values::Freezer<'v, 'fv>,
    ) -> starlark::values::FreezeResult<FrozenComponentValue<'fv>> {
        Ok(FrozenComponentValue {
            name: self.name,
            ctype: self.ctype,
            footprint: self.footprint,
            prefix: self.prefix,
            connections: self.connections.freeze(freezer)?,
            data: self.data.into_inner().freeze(freezer)?,
            source_path: self.source_path,
            declaration_path: self.declaration_path,
            declaration_span: self.declaration_span,
            symbol: self.symbol.freeze(freezer)?,
            description: self.description,
        })
    }
}

impl<'v, T> ComponentGen<'v, T> {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn prefix(&self) -> &str {
        &self.prefix
    }
    pub fn ctype(&self) -> Option<&str> {
        self.ctype.as_deref()
    }
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }
    pub fn footprint(&self) -> &str {
        &self.footprint
    }
    pub fn connections(&self) -> &SmallMap<String, Value<'v>> {
        &self.connections
    }
    pub fn source_path(&self) -> &str {
        &self.source_path
    }
    pub fn declaration_path(&self) -> &str {
        &self.declaration_path
    }
    pub fn declaration_span(&self) -> Option<ResolvedSpan> {
        self.declaration_span
    }
    pub fn symbol(&self) -> &Value<'v> {
        &self.symbol
    }

    fn fmt_debug(
        &self,
        data: &ComponentData<'_>,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        let mut debug = f.debug_struct("Component");
        debug.field("name", &self.name);
        if let Some(part) = &data.part {
            debug
                .field("mpn", &part.mpn())
                .field("manufacturer", &part.manufacturer());
        }
        if let Some(ctype) = &self.ctype {
            debug.field("type", ctype);
        }
        debug
            .field("footprint", &self.footprint)
            .field("prefix", &self.prefix);
        if !self.connections.is_empty() {
            let conns: BTreeMap<_, _> = self
                .connections
                .iter()
                .map(|(k, v)| (k.as_str(), v))
                .collect();
            debug.field("connections", &conns);
        }
        if !data.properties.is_empty() {
            let props: BTreeMap<_, _> = data
                .properties
                .iter()
                .map(|(k, v)| (k.as_str(), v))
                .collect();
            debug.field("properties", &props);
        }
        debug.field("symbol", &self.symbol);
        if let Some(spice_model) = &data.spice_model {
            debug.field("spice_model", spice_model);
        }
        debug.finish()
    }

    fn fmt_display(
        &self,
        data: &ComponentData<'_>,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        let name = data
            .part
            .as_ref()
            .map(PartValue::mpn)
            .or(self.ctype.as_deref())
            .unwrap_or("<unknown>");
        writeln!(f, "Component({name})")?;
        if !data.properties.is_empty() {
            let props: BTreeMap<_, _> = data.properties.iter().collect();
            writeln!(f, "Properties:")?;
            for (key, value) in props {
                writeln!(f, "  {key}: {value:?}")?;
            }
        }
        Ok(())
    }
}

impl std::fmt::Debug for ComponentValue<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.fmt_debug(&self.data.borrow(), f)
    }
}
impl std::fmt::Debug for FrozenComponentValue<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.fmt_debug(&self.data, f)
    }
}
impl Display for ComponentValue<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.fmt_display(&self.data.borrow(), f)
    }
}
impl Display for FrozenComponentValue<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.fmt_display(&self.data, f)
    }
}

impl<'v> FrozenComponentValue<'v> {
    pub fn mpn(&self) -> Option<&str> {
        self.data.part.as_ref().map(PartValue::mpn)
    }
    pub fn manufacturer(&self) -> Option<&str> {
        self.data.part.as_ref().map(PartValue::manufacturer)
    }
    pub fn bom_mpn(&self) -> Option<&str> {
        self.data.bom_mpn.as_deref()
    }
    pub fn part(&self) -> Option<&PartValue> {
        self.data.part.as_ref()
    }
    pub fn dnp(&self) -> bool {
        self.data.dnp
    }
    pub fn skip_bom(&self) -> bool {
        self.data.skip_bom
    }
    pub fn skip_pos(&self) -> bool {
        self.data.skip_pos
    }
    pub fn datasheet(&self) -> Option<&str> {
        self.data.datasheet.as_deref()
    }
    pub fn properties(&self) -> &SmallMap<String, Value<'v>> {
        &self.data.properties
    }
    pub fn spice_model(&self) -> Option<&Value<'v>> {
        self.data.spice_model.as_ref()
    }
}

const LEGACY_COMPONENT_PROPERTY_KEYS: &[(&str, &str)] = &[
    ("do_not_populate", "dnp"),
    ("Do_not_populate", "dnp"),
    ("DNP", "dnp"),
    ("dnp", "dnp"),
    ("Exclude_from_bom", "skip_bom"),
    ("exclude_from_bom", "skip_bom"),
    ("Exclude_from_pos_files", "skip_pos"),
    ("exclude_from_pos_files", "skip_pos"),
    ("type", "type"),
    ("Type", "type"),
    ("datasheet", "datasheet"),
    ("description", "description"),
    ("Description", "description"),
];

const LEGACY_COMPONENT_SOURCING_PROPERTY_KEYS: &[&str] =
    &["mpn", "Mpn", "manufacturer", "Manufacturer"];

const COMPONENT_FIXED_ATTRS: &[&str] = &[
    "name",
    "prefix",
    "mpn",
    "manufacturer",
    "part",
    "datasheet",
    "spice_model",
    "dnp",
    "skip_bom",
    "skip_pos",
    "type",
    "properties",
    "pins",
];

fn non_empty_string(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.to_owned())
}

fn first_property_string<'v>(props: &SmallMap<String, Value<'v>>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| props.get(*k)?.unpack_str().and_then(non_empty_string))
}

fn consolidate_bool_property<'v>(
    kwarg: Option<Value<'v>>,
    props: &SmallMap<String, Value<'v>>,
    legacy_keys: &[&str],
) -> Option<bool> {
    kwarg.and_then(Value::unpack_bool).or_else(|| {
        legacy_keys.iter().find_map(|&k| {
            let v = props.get(k)?;
            v.unpack_bool().or_else(|| {
                let s = v.unpack_str()?;
                if s.eq_ignore_ascii_case("true") || s == "1" {
                    Some(true)
                } else if s.eq_ignore_ascii_case("false") || s == "0" {
                    Some(false)
                } else {
                    None
                }
            })
        })
    })
}

fn warn_legacy_component_inputs<'v>(
    eval: &Evaluator<'v, '_, '_>,
    component_name: &str,
    mpn_val: Option<Value<'v>>,
    manufacturer_val: Option<Value<'v>>,
    props: &SmallMap<String, Value<'v>>,
) {
    let part_hint = "pass `part=Part(mpn=..., manufacturer=...)` to Component() instead";
    let mut diags: Vec<(String, EvalSeverity)> = LEGACY_COMPONENT_PROPERTY_KEYS
        .iter()
        .filter(|(k, _)| props.contains_key(*k))
        .map(|(k, kw)| {
            (
                format!("Component '{component_name}': `properties[\"{k}\"]` is no longer supported; pass `{kw}=...` to Component() instead"),
                EvalSeverity::Error,
            )
        })
        .collect();
    for k in LEGACY_COMPONENT_SOURCING_PROPERTY_KEYS {
        if props.contains_key(*k) {
            diags.push((
                format!("Component '{component_name}': `properties[\"{k}\"]` is no longer supported; {part_hint}"),
                EvalSeverity::Error,
            ));
        }
    }
    for (kw, present) in [
        ("mpn", mpn_val.is_some()),
        ("manufacturer", manufacturer_val.is_some()),
    ] {
        if present {
            diags.push((
                format!("Component '{component_name}': `{kw}=...` is deprecated; {part_hint}"),
                EvalSeverity::Advice,
            ));
        }
    }
    if diags.is_empty() {
        return;
    }
    let (path, span) = diagnostic_location(eval);
    for (msg, sev) in diags {
        eval.add_diagnostic(
            crate::Diagnostic::categorized(&path, &msg, "deprecated.component_property", sev)
                .with_span(span)
                .with_call_stack(Some(eval.call_stack())),
        );
    }
}

fn resolve_component_sourcing<'v>(
    part_from_kwarg: Option<&PartValue>,
    explicit_mpn: Option<String>,
    explicit_manufacturer: Option<String>,
    props: &SmallMap<String, Value<'v>>,
    symbol: &SymbolValue,
    manifest_parts: Option<&[ManifestPart]>,
) -> (Option<PartValue>, Vec<PartValue>, Option<String>) {
    let manifest_alts = || {
        manifest_parts
            .map(|parts| parts.iter().cloned().map(PartValue::from).collect())
            .unwrap_or_default()
    };
    if let Some(part) = part_from_kwarg {
        return (
            Some(part.clone()),
            manifest_alts(),
            Some(part.mpn().to_owned()),
        );
    }

    let sym_field = |k| {
        symbol
            .properties()
            .get(k)
            .and_then(|s| pcb_eda::usable_kicad_field_value(s))
            .map(ToOwned::to_owned)
    };
    let mpn = explicit_mpn
        .or_else(|| first_property_string(props, &["mpn", "Mpn"]))
        .or_else(|| sym_field("Manufacturer_Part_Number"));
    let manufacturer = explicit_manufacturer
        .or_else(|| first_property_string(props, &["manufacturer", "Manufacturer"]))
        .or_else(|| sym_field("Manufacturer_Name"));

    if let Some((primary, alts)) = manifest_parts
        .filter(|_| mpn.is_none())
        .and_then(|parts| parts.split_first())
    {
        return (
            Some(PartValue::from(primary.clone())),
            alts.iter().cloned().map(PartValue::from).collect(),
            Some(primary.mpn.clone()),
        );
    }

    let part = match (&mpn, &manufacturer) {
        (Some(mpn), Some(mfr)) => Some(PartValue::new(mpn.clone(), mfr.clone(), vec![], None)),
        _ => None,
    };
    (part, vec![], mpn)
}

fn resolve_symbol_source_path(
    symbol: &SymbolValue,
    eval_ctx: &crate::EvalContext,
    missing_msg: &str,
) -> starlark::Result<PathBuf> {
    let uri = symbol.source_uri().ok_or_else(|| err(missing_msg))?;
    eval_ctx
        .resolution()
        .resolve_package_uri(uri)
        .map_err(|e| err(format!("Failed to resolve symbol library '{uri}': {e}")))
}

fn resolve_symbol_datasheet(
    symbol: &SymbolValue,
    eval_ctx: &crate::EvalContext,
) -> starlark::Result<Option<String>> {
    let Some(prop) = symbol
        .properties()
        .get("Datasheet")
        .and_then(|v| pcb_eda::usable_kicad_field_value(v))
    else {
        return Ok(None);
    };
    if prop.starts_with("http://")
        || prop.starts_with("https://")
        || prop.starts_with(pcb_sch::PACKAGE_URI_PREFIX)
    {
        return Ok(Some(prop.to_owned()));
    }
    let symbol_source = resolve_symbol_source_path(
        symbol,
        eval_ctx,
        "`symbol` datasheet path can only be inferred when the symbol is loaded from a file",
    )?;
    let Ok(resolved) = eval_ctx.get_config().resolve_path(prop, &symbol_source) else {
        return Ok(None);
    };
    Ok(Some(
        eval_ctx
            .resolution()
            .format_package_uri(&resolved)
            .unwrap_or_else(|| resolved.to_string_lossy().into_owned()),
    ))
}

fn resolve_component_datasheet(
    part: Option<&PartValue>,
    component_datasheet: Option<&str>,
    symbol_datasheet: Option<&str>,
) -> Option<String> {
    part.and_then(PartValue::datasheet)
        .or(component_datasheet)
        .or(symbol_datasheet)
        .map(ToOwned::to_owned)
}

fn parse_sim_pins(pins: &str) -> starlark::Result<Vec<(String, String)>> {
    let mut mappings = Vec::new();
    let mut seen = BTreeSet::new();
    for token in pins.split_whitespace() {
        let Some((sym_pin, model_pin)) = token.split_once('=') else {
            return Err(err(format!(
                "Invalid Sim.Pins token '{token}'; expected '<symbol-pin>=<model-pin>'"
            )));
        };
        if sym_pin.is_empty() || model_pin.is_empty() || model_pin.contains('=') {
            return Err(err(format!(
                "Invalid Sim.Pins token '{token}'; expected '<symbol-pin>=<model-pin>'"
            )));
        }
        if !seen.insert(sym_pin.to_owned()) {
            return Err(err(format!("Duplicate symbol pin '{sym_pin}' in Sim.Pins")));
        }
        mappings.push((sym_pin.to_owned(), model_pin.to_owned()));
    }
    Ok(mappings)
}

fn parse_sim_params(params: &str) -> starlark::Result<SmallMap<String, String>> {
    let mut parsed = SmallMap::new();
    let mut chars = params.chars().peekable();
    while chars.peek().is_some() {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            break;
        }
        let mut key = String::new();
        while let Some(c) = chars.next_if(|c| !c.is_whitespace() && *c != '=') {
            key.push(c);
        }
        if key.is_empty() {
            return Err(err("Invalid Sim.Params syntax"));
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.next_if_eq(&'=').is_none() {
            parsed.insert(key, "1".to_owned());
            continue;
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let Some(&next) = chars.peek() else {
            return Err(err(format!("Missing value for Sim.Params key '{key}'")));
        };
        let value = if next == '"' {
            chars.next();
            let mut val = String::new();
            let mut terminated = false;
            while let Some(ch) = chars.next() {
                if ch == '"' {
                    terminated = true;
                    break;
                } else if ch == '\\' && chars.peek() == Some(&'"') {
                    chars.next();
                    val.push('"');
                } else {
                    val.push(ch);
                }
            }
            if !terminated {
                return Err(err("Unterminated quoted value in Sim.Params"));
            }
            val
        } else {
            let mut val = String::new();
            while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                val.push(c);
            }
            val
        };
        parsed.insert(key, value);
    }
    Ok(parsed)
}

fn resolve_symbol_spice_model<'v>(
    symbol: &SymbolValue,
    connections: &SmallMap<String, Value<'v>>,
    eval_ctx: &crate::EvalContext,
    heap: Heap<'v>,
) -> starlark::Result<Option<Value<'v>>> {
    let field = |k| {
        symbol
            .properties()
            .get(k)
            .and_then(|v| pcb_eda::usable_kicad_field_value(v))
    };
    let (Some(dev), Some(lib), Some(name), Some(pins)) = (
        field("Sim.Device"),
        field("Sim.Library"),
        field("Sim.Name"),
        field("Sim.Pins"),
    ) else {
        return Ok(None);
    };
    if !dev.eq_ignore_ascii_case("SUBCKT") {
        return Ok(None);
    }

    let symbol_source = resolve_symbol_source_path(
        symbol,
        eval_ctx,
        "Symbol-derived spice_model requires `symbol` to be loaded from a file",
    )?;
    let mut model_pin_to_signal: SmallMap<String, String> = SmallMap::new();
    for (sym_pin, model_pin) in parse_sim_pins(pins)? {
        let signal = symbol.pad_to_signal().get(&sym_pin).ok_or_else(|| {
            err(format!(
                "Sim.Pins references unknown symbol pin '{sym_pin}'"
            ))
        })?;
        if let Some(existing) = model_pin_to_signal.get(&model_pin) {
            if existing != signal {
                return Err(err(format!(
                    "Sim.Pins maps model pin '{model_pin}' to multiple symbol signals: {existing}, {signal}"
                )));
            }
            continue;
        }
        model_pin_to_signal.insert(model_pin, signal.clone());
    }

    let (definition, circuit) = resolve_spice_subcircuit(eval_ctx, &symbol_source, lib, name)?;
    let mut nets = Vec::with_capacity(circuit.nets.len());
    for model_pin in &circuit.nets {
        let signal = model_pin_to_signal
            .get(model_pin)
            .ok_or_else(|| err(format!("Sim.Pins does not map model pin '{model_pin}'")))?;
        let net = connections.get(signal.as_str()).copied().ok_or_else(|| {
            err(format!(
                "Sim.Pins mapped model pin '{model_pin}' to unconnected symbol signal '{signal}'"
            ))
        })?;
        nets.push(net);
    }
    for model_pin in model_pin_to_signal.keys() {
        if !circuit.nets.iter().any(|p| p == model_pin) {
            return Err(err(format!(
                "Sim.Pins references unknown model pin '{model_pin}'"
            )));
        }
    }

    let args = parse_sim_params(field("Sim.Params").unwrap_or(""))?;
    validate_spice_model(&circuit, nets.len(), &args)?;
    Ok(Some(
        heap.alloc(SpiceModelValue {
            definition,
            name: name.to_owned(),
            nets,
            args,
        })
        .to_value(),
    ))
}

fn diagnostic_location(eval: &Evaluator<'_, '_, '_>) -> (String, Option<ResolvedSpan>) {
    eval.call_stack_top_location()
        .map(|loc| (loc.file.filename().to_string(), Some(loc.resolve_span())))
        .unwrap_or_else(|| (eval.source_path().unwrap_or_default(), None))
}

fn apply_explicit_jumper_connections<'v>(
    component_name: &str,
    symbol: &SymbolValue,
    connections: &mut SmallMap<String, Value<'v>>,
) -> starlark::Result<()> {
    for group in symbol.explicit_jumper_signal_groups() {
        let connected: Vec<(&str, Value<'v>, u64)> = group
            .iter()
            .filter_map(|sig| {
                let net = *connections.get(*sig)?;
                Some((*sig, net, net.downcast_ref::<NetValue>()?.net_id()))
            })
            .collect();
        let Some(&(_, net, first_id)) = connected.first() else {
            continue;
        };
        if connected.iter().any(|&(_, _, id)| id != first_id) {
            let assignments: Vec<String> = connected
                .iter()
                .map(|&(sig, v, _)| {
                    let desc = match v.downcast_ref::<NetValue>() {
                        Some(n) if !n.name().is_empty() => {
                            format!("{} '{}'", n.net_kind_name(), n.name())
                        }
                        _ => "unnamed net".to_string(),
                    };
                    format!("{sig} -> {desc}")
                })
                .collect();
            return Err(err(format!(
                "Jumpered pins {} on component {component_name} are internally connected but were assigned to different nets: {}. Use one net for the group or explicitly tie the labels together before import.",
                group.join(", "),
                assignments.join(", ")
            )));
        }
        for sig in group {
            connections.entry(sig.to_owned()).or_insert(net);
        }
    }
    Ok(())
}

fn warn_pin_net_compatibility<'v>(
    eval: &Evaluator<'v, '_, '_>,
    component_name: &str,
    symbol: &SymbolValue,
    signal_name: &str,
    net: Value<'v>,
) {
    let Some(net_val) = net.downcast_ref::<NetValue>() else {
        return;
    };
    let (net_kind, net_name) = (net_val.net_kind_name(), net_val.name());
    let pin_types = symbol.signal_pin_types(signal_name);
    if pin_types.is_empty() {
        return;
    }

    let accepts = |pt: &str| match pt {
        "no_connect" => net_kind == "NotConnected",
        "power_in" | "power_out" => matches!(net_kind, "Power" | "Ground" | "NotConnected"),
        _ => true,
    };
    let (kind, message) = if symbol.is_signal_only_no_connect(signal_name) {
        (
            "pin.no_connect",
            pin_no_connect_body(component_name, signal_name, net_kind, net_name),
        )
    } else if pin_types.iter().any(|pt| accepts(pt)) {
        return;
    } else if net_kind == "Net"
        && pin_types
            .iter()
            .any(|pt| matches!(pt.as_str(), "power_in" | "power_out"))
    {
        (
            "pin.power_net",
            format!(
                "Pin '{signal_name}' on component '{component_name}' is a power pin but is connected to plain Net '{net_name}'; consider using Power() or Ground()"
            ),
        )
    } else {
        return;
    };

    let (path, span) = net_val
        .declaration_path()
        .map(|p| (p.to_string(), net_val.declaration_span()))
        .unwrap_or_else(|| diagnostic_location(eval));
    eval.add_diagnostic(
        crate::Diagnostic::categorized(&path, &message, kind, EvalSeverity::Warning)
            .with_span(span)
            .with_call_stack(Some(eval.call_stack())),
    );
}

fn append_alternatives_property<'v>(
    props: &mut SmallMap<String, Value<'v>>,
    alternatives: Vec<PartValue>,
    heap: Heap<'v>,
) -> starlark::Result<()> {
    if alternatives.is_empty() {
        return Ok(());
    }
    let mut vals = Vec::new();
    if let Some(existing) = props.get("alternatives").copied() {
        let list = StarlarkList::from_value(existing)
            .ok_or_else(|| err("`properties[\"alternatives\"]` must be a list of Part values"))?;
        for v in list.values() {
            if v.downcast_ref::<PartValue>().is_none() {
                return Err(err(
                    "`properties[\"alternatives\"]` must contain only Part values",
                ));
            }
            vals.push(v);
        }
    }
    vals.extend(alternatives.into_iter().map(|p| heap.alloc(p).to_value()));
    props.insert(
        "alternatives".to_string(),
        heap.alloc(AllocList(vals)).to_value(),
    );
    Ok(())
}

fn infer_footprint_stem_from_property(value: &str) -> Option<String> {
    let t = value.trim();
    if t.is_empty() || t.contains('/') || t.contains('\\') {
        return None;
    }
    match t.split_once(':') {
        Some((lib, fp)) if !lib.is_empty() && lib == fp => Some(lib.to_owned()),
        Some(_) => None,
        None => Some(t.to_owned()),
    }
}

fn resolve_component_footprint(
    explicit: Option<String>,
    symbol: &SymbolValue,
    eval_ctx: &crate::EvalContext,
) -> starlark::Result<String> {
    if let Some(explicit) = explicit {
        return Ok(explicit);
    }
    let symbol_source = resolve_symbol_source_path(
        symbol,
        eval_ctx,
        "`footprint` is required unless `symbol` is loaded from a file and has a usable `Footprint` property",
    )?;
    let fp_prop = symbol
        .properties()
        .get("Footprint")
        .and_then(|v| pcb_eda::usable_kicad_field_value(v))
        .ok_or_else(|| {
            err("`footprint` is required unless symbol property `Footprint` can be inferred")
        })?;

    if let Some(stem) = infer_footprint_stem_from_property(fp_prop) {
        let candidate = symbol_source
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(format!("{stem}.kicad_mod"));
        if !eval_ctx.file_provider().exists(&candidate) {
            return Err(err(format!(
                "Inferred footprint file not found: {}",
                candidate.display()
            )));
        }
        return Ok(candidate.to_string_lossy().into_owned());
    }

    let trimmed = fp_prop.trim();
    if let Some((lib, fp)) = trimmed.split_once(':')
        && !lib.is_empty()
        && !fp.is_empty()
        && !fp.contains(':')
        && lib != fp
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && let Some(current_file) = eval_ctx.get_source_path()
    {
        let footprint_path = format!("@stdlib/kicad-footprints/{lib}.pretty/{fp}.kicad_mod");
        let candidate = eval_ctx
            .resolve_path_cached(&footprint_path, current_file)
            .map_err(|e| {
                err(format!(
                    "Failed to resolve bundled KiCad footprint '{footprint_path}': {e}"
                ))
            })?;
        if !eval_ctx.file_provider().exists(&candidate) {
            return Err(err(format!(
                "Bundled KiCad footprint not found: {footprint_path}"
            )));
        }
        return Ok(candidate.to_string_lossy().into_owned());
    }

    Err(err(format!(
        "`Footprint` property '{fp_prop}' is not inferable; expected '<stem>', legacy '<stem>:<stem>', or KiCad '<lib>:<footprint>'"
    )))
}

/// Whether `flag` is set in the component's footprint file. It is not in one
/// that cannot be read; footprint validation reports that.
fn footprint_flag(
    footprint: &str,
    ctx: &crate::EvalContext,
    flag: fn(&FootprintSummary) -> bool,
) -> bool {
    ctx.get_source_path()
        .and_then(|source_path| {
            resolve_file_backed_footprint(footprint, source_path, ctx.resolution())
        })
        .and_then(|path| footprint_summary(&path, ctx.file_provider(), Some(ctx.caches())))
        .is_some_and(|summary| flag(&summary))
}

fn validate_spice_model_value<'v>(value: Value<'v>) -> starlark::Result<()> {
    if value.downcast_ref::<SpiceModelValue>().is_none() {
        return Err(err(format!(
            "`spice_model` must be a SpiceModel, got {}",
            value.get_type()
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, StarlarkRepresentations)]
pub enum ComponentView<'v> {
    Mutable(ValueTyped<'v, ComponentValue<'v>>),
    Frozen(ValueTyped<'v, FrozenComponentValue<'v>>),
}

impl<'v> ComponentView<'v> {
    fn with_fields<R>(
        self,
        f: impl FnOnce(&str, &str, Option<&str>, &SmallMap<String, Value<'v>>, &ComponentData<'v>) -> R,
    ) -> R {
        match self {
            ComponentView::Mutable(c) => f(
                &c.name,
                &c.prefix,
                c.ctype.as_deref(),
                &c.connections,
                &c.data.borrow(),
            ),
            ComponentView::Frozen(c) => f(
                &c.name,
                &c.prefix,
                c.ctype.as_deref(),
                &c.connections,
                &c.data,
            ),
        }
    }
}

#[starlark_value(type = "Component")]
impl<'v> StarlarkType<'v> for ComponentView<'v> {
    #[allow(non_snake_case, clippy::too_many_arguments)]
    #[starlark(constructor)]
    fn Component(
        #[starlark(require = named)] name: Value<'v>,
        #[starlark(require = named, default = Absent)] footprint: Option<Value<'v>>,
        #[starlark(require = named, default = Absent)] pin_defs: Option<Value<'v>>,
        #[starlark(require = named)] pins: Value<'v>,
        #[starlark(require = named, default = Absent)] prefix: Option<Value<'v>>,
        #[starlark(require = named, default = Absent)] symbol: Option<Value<'v>>,
        #[starlark(require = named, default = Absent)] mpn: Option<Value<'v>>,
        #[starlark(require = named, default = Absent)] manufacturer: Option<Value<'v>>,
        #[starlark(require = named, default = Absent)] part: Option<Value<'v>>,
        #[starlark(require = named, default = Absent)] r#type: Option<Value<'v>>,
        #[starlark(require = named, default = Absent)] properties: Option<Value<'v>>,
        #[starlark(require = named, default = Absent)] spice_model: Option<Value<'v>>,
        #[starlark(require = named, default = Absent)] dnp: Option<Value<'v>>,
        #[starlark(require = named, default = Absent)] skip_bom: Option<Value<'v>>,
        #[starlark(require = named, default = Absent)] skip_pos: Option<Value<'v>>,
        #[starlark(require = named, default = Absent)] datasheet: Option<Value<'v>>,
        #[starlark(require = named, default = Absent)] description: Option<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let module_has_dnp = eval
            .module_value()
            .and_then(|m| m.properties().get("dnp")?.unpack_bool())
            .unwrap_or(false);

        let name = name
            .unpack_str()
            .ok_or_else(|| err("`name` must be a string"))?
            .to_owned();
        let _span = info_span!("component", name = %name).entered();
        validate_identifier_name(&name, "Component name")?;

        let explicit_footprint = match footprint {
            Some(v) if !v.is_none() => Some(
                v.unpack_str()
                    .ok_or_else(|| err("`footprint` must be a string"))?
                    .to_owned(),
            ),
            _ => None,
        };
        let conn_dict = StarlarkDict::from_value(pins)
            .ok_or_else(|| err("`pins` must be a dict mapping pin names to Net"))?;
        let prefix = prefix.and_then(|v| v.unpack_str().map(ToOwned::to_owned));

        let final_symbol: SymbolValue = if let Some(pin_defs) = pin_defs {
            let dict_ref = StarlarkDict::from_value(pin_defs)
                .ok_or_else(|| err("`pin_defs` must be a dict of name -> pad"))?;
            let mut pad_to_signal = SmallMap::new();
            for (k, v) in dict_ref.entries() {
                let pin = k
                    .unpack_str()
                    .ok_or_else(|| err("pin name must be a string"))?
                    .to_owned();
                let pad = v
                    .unpack_str()
                    .ok_or_else(|| err("pad must be a string"))?
                    .to_owned();
                pad_to_signal.insert(pad, pin);
            }
            match symbol.and_then(|s| s.downcast_ref::<SymbolValue>()) {
                Some(sym) => sym.with_pad_to_signal(pad_to_signal),
                None => SymbolValue::from_pad_map(pad_to_signal),
            }
        } else if let Some(sym) = symbol {
            if sym.get_type() != "Symbol" {
                return Err(err(
                    "Use Symbol(library = \"...\") to load a symbol from a library.",
                ));
            }
            sym.downcast_ref::<SymbolValue>()
                .ok_or_else(|| err("Failed to downcast Symbol value"))?
                .clone()
        } else {
            return Err(err(
                "Either `pin_defs` or a Symbol value for `symbol` must be provided",
            ));
        };

        let ctx = eval
            .eval_context()
            .ok_or_else(|| err("Component() requires an evaluation context"))?;
        let footprint = normalize_path_to_package_uri(
            &resolve_component_footprint(explicit_footprint, &final_symbol, ctx)?,
            Some(ctx),
        );

        let mut connections = SmallMap::new();
        for (k, v) in conn_dict.entries() {
            let sig = k
                .unpack_str()
                .ok_or_else(|| err("pin names must be strings"))?
                .to_owned();
            if !final_symbol.has_signal(&sig) {
                return Err(err(format!(
                    "Unknown pin name '{sig}' (expected one of: {})",
                    final_symbol.signal_names().collect::<Vec<_>>().join(", ")
                )));
            }
            if v.get_type() != "Net" {
                return Err(err(format!(
                    "Pin '{sig}' must be connected to a Net, got {}",
                    v.get_type()
                )));
            }
            warn_pin_net_compatibility(eval, &name, &final_symbol, &sig, v);
            connections.insert(sig, v);
        }

        apply_explicit_jumper_connections(&name, &final_symbol, &mut connections)?;

        let missing_pins: Vec<&str> = final_symbol
            .signal_to_pads()
            .iter()
            .map(|(sig, _)| sig.as_str())
            .filter(|sig| {
                if connections.contains_key(*sig) {
                    return false;
                }
                if final_symbol.is_signal_only_no_connect(sig) {
                    let (declaration_path, declaration_span) = diagnostic_location(eval);
                    connections.insert(
                        (*sig).to_owned(),
                        eval.heap()
                            .alloc(NetValue {
                                net_id: generate_net_id(),
                                name: String::new(),
                                template_name: None,
                                original_name: None,
                                assignment_inferable: false,
                                was_bound: std::sync::OnceLock::new(),
                                inferred_name: std::sync::OnceLock::new(),
                                declaration_path,
                                declaration_span,
                                type_name: "Net".to_string(),
                                connection_intent: ConnectionIntent::Open,
                                properties: SmallMap::new(),
                            })
                            .to_value(),
                    );
                    false
                } else {
                    true
                }
            })
            .collect();
        if !missing_pins.is_empty() {
            return Err(err(format!(
                "Unconnected pin(s): {}",
                missing_pins.join(", ")
            )));
        }

        let mut properties_map = SmallMap::new();
        if let Some(pv) = properties.filter(|v| !v.is_none()) {
            let dict = StarlarkDict::from_value(pv)
                .ok_or_else(|| err("`properties` must be a dict when provided"))?;
            for (k, v) in dict.entries() {
                properties_map.insert(
                    k.unpack_str()
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| k.to_string()),
                    v,
                );
            }
        }
        properties_map.shift_remove("Footprint");
        let legacy_val = properties_map
            .shift_remove("Value")
            .or(properties_map.shift_remove("Val"));
        if let Some(val) = legacy_val
            && !properties_map.contains_key(crate::attrs::VALUE)
        {
            properties_map.insert(crate::attrs::VALUE.to_owned(), val);
        }

        warn_legacy_component_inputs(eval, &name, mpn, manufacturer, &properties_map);
        if let Some(sym_name) = final_symbol.name() {
            properties_map.insert(
                "symbol_name".to_string(),
                eval.heap().alloc(sym_name).to_value(),
            );
        }
        if let Some(sm) = spice_model {
            validate_spice_model_value(sm)?;
        }

        let part_from_kwarg = match part {
            Some(v) if !v.is_none() => Some(
                v.downcast_ref::<PartValue>()
                    .ok_or_else(|| err(format!("`part` must be a Part, got {}", v.get_type())))?
                    .clone(),
            ),
            _ => None,
        };
        for (kw, val) in [("mpn", mpn), ("manufacturer", manufacturer)] {
            if let Some(v) = val.filter(|v| !v.is_none() && v.unpack_str().is_none()) {
                return Err(err(format!(
                    "`{kw}` must be a string, got {}",
                    v.get_type()
                )));
            }
        }
        let matching_manifest_parts: Option<Vec<ManifestPart>> = final_symbol
            .source_uri()
            .and_then(|path| ctx.resolution().symbol_parts.get(path))
            .map(|parts| {
                parts
                    .iter()
                    .filter(|p| {
                        p.symbol_name
                            .as_deref()
                            .is_none_or(|n| final_symbol.name() == Some(n))
                    })
                    .cloned()
                    .collect()
            });
        let (final_part, alternatives, bom_mpn) = resolve_component_sourcing(
            part_from_kwarg.as_ref(),
            mpn.and_then(|v| v.unpack_str().and_then(non_empty_string)),
            manufacturer.and_then(|v| v.unpack_str().and_then(non_empty_string)),
            &properties_map,
            &final_symbol,
            matching_manifest_parts.as_deref(),
        );
        append_alternatives_property(&mut properties_map, alternatives, eval.heap())?;

        let component_datasheet = datasheet
            .or_else(|| properties_map.get("datasheet").copied())
            .and_then(Value::unpack_str)
            .and_then(pcb_eda::usable_kicad_field_value)
            .map(|ds| normalize_path_to_package_uri(ds, Some(ctx)));
        let symbol_datasheet = resolve_symbol_datasheet(&final_symbol, ctx)?;
        let final_datasheet = resolve_component_datasheet(
            final_part.as_ref(),
            component_datasheet.as_deref(),
            symbol_datasheet.as_deref(),
        );

        let final_ctype = r#type
            .and_then(|v| v.unpack_str().and_then(non_empty_string))
            .or_else(|| first_property_string(&properties_map, &["type", "Type"]));
        let sym_desc = final_symbol
            .properties()
            .get("Description")
            .and_then(|v| non_empty_string(v));
        let val_desc = first_property_string(&properties_map, &[crate::attrs::VALUE]);
        let fallback_desc = if final_ctype.is_some() {
            val_desc.or(sym_desc)
        } else {
            sym_desc.or(val_desc)
        };
        let final_description = description
            .and_then(|v| v.unpack_str().and_then(non_empty_string))
            .or_else(|| first_property_string(&properties_map, &["description", "Description"]))
            .or(fallback_desc);

        let final_dnp = module_has_dnp
            || consolidate_bool_property(
                dnp,
                &properties_map,
                &["do_not_populate", "Do_not_populate", "DNP", "dnp"],
            )
            .unwrap_or(false);
        let final_skip_bom = consolidate_bool_property(
            skip_bom,
            &properties_map,
            &["Exclude_from_bom", "exclude_from_bom"],
        )
        .unwrap_or_else(|| {
            !final_symbol.in_bom() || footprint_flag(&footprint, ctx, |f| f.excluded_from_bom)
        });
        let final_skip_pos = consolidate_bool_property(
            skip_pos,
            &properties_map,
            &["Exclude_from_pos_files", "exclude_from_pos_files"],
        )
        .unwrap_or_else(|| {
            !final_symbol.in_pos_files()
                || footprint_flag(&footprint, ctx, |f| f.excluded_from_pos_files)
        });
        let final_prefix = prefix
            .or_else(|| final_symbol.properties().get("Reference").cloned())
            .unwrap_or_else(|| "U".to_owned());

        for (k, _) in LEGACY_COMPONENT_PROPERTY_KEYS {
            properties_map.shift_remove(*k);
        }
        for k in LEGACY_COMPONENT_SOURCING_PROPERTY_KEYS {
            properties_map.shift_remove(*k);
        }

        let final_spice_model = match spice_model {
            Some(_) => spice_model,
            None => resolve_symbol_spice_model(&final_symbol, &connections, ctx, eval.heap())?,
        };

        let (declaration_path, declaration_span) = diagnostic_location(eval);
        let component_val = eval
            .heap()
            .alloc(ComponentValue {
                name: name.clone(),
                ctype: final_ctype,
                footprint,
                prefix: final_prefix,
                connections,
                data: RefCell::new(ComponentData {
                    part: final_part,
                    bom_mpn,
                    spice_model: final_spice_model,
                    dnp: final_dnp,
                    skip_bom: final_skip_bom,
                    skip_pos: final_skip_pos,
                    datasheet: final_datasheet,
                    component_datasheet,
                    symbol_datasheet,
                    properties: properties_map,
                }),
                source_path: eval.source_path().unwrap_or_default(),
                declaration_path,
                declaration_span,
                symbol: eval.heap().alloc(final_symbol).to_value(),
                description: final_description,
            })
            .to_value();

        if let Some(context) = eval.context_value() {
            let call_site = eval.call_stack_top_location();
            context.add_child(Some(name.as_str()), component_val, call_site.as_ref());
        }
        Ok(NoneType)
    }

    fn get_attr(this: Self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        this.with_fields(|name, prefix, ctype, connections, data| match attr {
            "name" => Some(heap.alloc(name).to_value()),
            "prefix" => Some(heap.alloc(prefix).to_value()),
            "mpn" => Some(
                data.part
                    .as_ref()
                    .map_or_else(Value::new_none, |p| heap.alloc(p.mpn()).to_value()),
            ),
            "manufacturer" => Some(
                data.part
                    .as_ref()
                    .map_or_else(Value::new_none, |p| heap.alloc(p.manufacturer()).to_value()),
            ),
            "part" => Some(
                data.part
                    .as_ref()
                    .map_or_else(Value::new_none, |p| heap.alloc(p.clone()).to_value()),
            ),
            "datasheet" => Some(
                data.datasheet
                    .as_deref()
                    .map_or_else(Value::new_none, |ds| heap.alloc(ds).to_value()),
            ),
            "spice_model" => Some(data.spice_model.unwrap_or_else(Value::new_none)),
            "dnp" => Some(heap.alloc(data.dnp).to_value()),
            "skip_bom" => Some(heap.alloc(data.skip_bom).to_value()),
            "skip_pos" => Some(heap.alloc(data.skip_pos).to_value()),
            "type" => Some(ctype.map_or_else(Value::new_none, |t| heap.alloc(t).to_value())),
            "properties" => Some(
                heap.alloc(AllocDict(
                    data.properties
                        .iter()
                        .filter(|(k, _)| {
                            !matches!(k.as_str(), "footprint" | "symbol_path" | "symbol_name")
                                && !k.starts_with("__")
                        })
                        .map(|(k, v)| (heap.alloc(k.as_str()).to_value(), *v))
                        .collect::<Vec<_>>(),
                ))
                .to_value(),
            ),
            "pins" => Some(
                heap.alloc(AllocDict(
                    connections
                        .iter()
                        .map(|(p, n)| (heap.alloc(p.as_str()).to_value(), *n))
                        .collect::<Vec<_>>(),
                ))
                .to_value(),
            ),
            _ => data.properties.get(attr).map(|&v| {
                if matches!(
                    attr,
                    "capacitance" | "Capacitance" | "resistance" | "Resistance"
                ) && let Some(s) = v.unpack_str()
                    && let Ok(pv) = s.parse::<PhysicalValue>()
                {
                    return heap.alloc(pv).to_value();
                }
                v
            }),
        })
    }

    fn set_attr(this: Self, attr: &str, value: Value<'v>) -> starlark::Result<()> {
        let ComponentView::Mutable(comp) = this else {
            return Err(starlark::Error::new_other(
                ValueError::CannotMutateImmutableValue,
            ));
        };
        let mut data = comp.data.borrow_mut();
        match attr {
            "mpn" | "manufacturer" => {
                let existing = data.part.as_ref().ok_or_else(|| {
                    err(format!(
                        "cannot set `{attr}` without a `part`; use `c.part = Part(mpn=..., manufacturer=...)` instead"
                    ))
                })?;
                let s = value
                    .unpack_str()
                    .ok_or_else(|| err(format!("`{attr}` must be a string")))?;
                let (mpn, mfr) = if attr == "mpn" {
                    (s, existing.manufacturer())
                } else {
                    (existing.mpn(), s)
                };
                data.part = Some(PartValue::new(
                    mpn.to_owned(),
                    mfr.to_owned(),
                    existing.qualifications().to_vec(),
                    existing.datasheet().map(ToOwned::to_owned),
                ));
            }
            "part" => {
                data.part = if value.is_none() {
                    None
                } else {
                    Some(
                        value
                            .downcast_ref::<PartValue>()
                            .ok_or_else(|| {
                                err(format!(
                                    "`part` must be a Part value, got {}",
                                    value.get_type()
                                ))
                            })?
                            .clone(),
                    )
                };
                data.datasheet = resolve_component_datasheet(
                    data.part.as_ref(),
                    data.component_datasheet.as_deref(),
                    data.symbol_datasheet.as_deref(),
                );
            }
            "datasheet" => {
                data.component_datasheet = if value.is_none() {
                    None
                } else {
                    Some(
                        value
                            .unpack_str()
                            .ok_or_else(|| err("`datasheet` must be a string"))?
                            .to_owned(),
                    )
                };
                data.datasheet = resolve_component_datasheet(
                    data.part.as_ref(),
                    data.component_datasheet.as_deref(),
                    data.symbol_datasheet.as_deref(),
                );
            }
            "spice_model" => {
                data.spice_model = if value.is_none() {
                    None
                } else {
                    validate_spice_model_value(value)?;
                    Some(value)
                };
            }
            "dnp" => data.dnp = value.unpack_bool().unwrap_or(false),
            "skip_bom" => data.skip_bom = value.unpack_bool().unwrap_or(false),
            "skip_pos" => data.skip_pos = value.unpack_bool().unwrap_or(false),
            _ => {
                data.properties.insert(attr.to_string(), value);
            }
        }
        Ok(())
    }

    fn has_attr(this: Self, attr: &str, _heap: Heap<'v>) -> bool {
        COMPONENT_FIXED_ATTRS.contains(&attr)
            || this.with_fields(|_, _, _, _, data| data.properties.contains_key(attr))
    }

    fn dir_attr(this: Self) -> Vec<String> {
        let mut attrs: Vec<String> = COMPONENT_FIXED_ATTRS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        this.with_fields(|_, _, _, _, data| {
            attrs.extend(
                data.properties
                    .keys()
                    .filter(|k| !k.starts_with("__"))
                    .cloned(),
            );
        });
        attrs
    }
}

#[starlark_value(alloc = complex)]
impl<'v> StarlarkValue<'v> for ComponentValue<'v> {
    type Type = ComponentView<'v>;
}

#[starlark_value(alloc = frozen)]
impl<'v> StarlarkValue<'v> for FrozenComponentValue<'v> {
    type Type = ComponentView<'v>;
}

pub fn component_globals(builder: &mut GlobalsBuilder) {
    builder.type_symbol::<ComponentView>();
    builder.type_symbol::<SymbolValue>();
}

#[cfg(test)]
mod tests {
    use starlark::{
        collections::SmallMap,
        values::{Heap, Value},
    };

    use crate::config::ManifestPart;

    use super::{
        PartValue, SymbolValue, infer_footprint_stem_from_property, resolve_component_sourcing,
    };

    fn test_symbol(mpn: Option<&str>, manufacturer: Option<&str>) -> SymbolValue {
        let mut properties = SmallMap::new();
        if let Some(v) = mpn {
            properties.insert("Manufacturer_Part_Number".to_string(), v.to_string());
        }
        if let Some(v) = manufacturer {
            properties.insert("Manufacturer_Name".to_string(), v.to_string());
        }
        SymbolValue::with_properties(properties)
    }

    fn make_string_properties<'v>(
        heap: Heap<'v>,
        entries: &[(&str, &str)],
    ) -> SmallMap<String, Value<'v>> {
        let mut props = SmallMap::new();
        for (k, v) in entries {
            props.insert((*k).to_string(), heap.alloc(*v).to_value());
        }
        props
    }

    #[test]
    fn infer_footprint_stem_accepts_bare_stem() {
        assert_eq!(
            infer_footprint_stem_from_property("ABC123"),
            Some("ABC123".to_owned())
        );
    }

    #[test]
    fn infer_footprint_stem_accepts_repeated_legacy_form() {
        assert_eq!(
            infer_footprint_stem_from_property("ABC123:ABC123"),
            Some("ABC123".to_owned())
        );
    }

    #[test]
    fn infer_footprint_stem_rejects_mismatched_libpart() {
        assert_eq!(infer_footprint_stem_from_property("Lib:Part"), None);
    }

    #[test]
    fn infer_footprint_stem_rejects_paths() {
        assert_eq!(
            infer_footprint_stem_from_property("Connector.pretty/USB_C"),
            None
        );
        assert_eq!(
            infer_footprint_stem_from_property("C:\\foo\\bar\\USB_C"),
            None
        );
    }

    #[test]
    fn resolve_component_sourcing_prefers_part_when_present() {
        let symbol = test_symbol(Some("SYM-MPN"), Some("SYM-MFR"));
        let part = PartValue::new(
            "PART-MPN".to_string(),
            "PART-MFR".to_string(),
            vec!["Q1".to_string()],
            None,
        );

        let resolved = Heap::temp(|heap| {
            let properties =
                make_string_properties(heap, &[("mpn", "PROP-MPN"), ("manufacturer", "PROP-MFR")]);
            resolve_component_sourcing(
                Some(&part),
                Some("KW-MPN".to_string()),
                Some("KW-MFR".to_string()),
                &properties,
                &symbol,
                None,
            )
        });

        let (part, alternatives, _) = resolved;
        let part = part.expect("expected Some(PartValue)");
        assert_eq!(part.mpn(), "PART-MPN");
        assert_eq!(part.manufacturer(), "PART-MFR");
        assert_eq!(part.qualifications(), &["Q1"]);
        assert!(alternatives.is_empty());
    }

    #[test]
    fn resolve_component_sourcing_appends_manifest_parts_when_part_present() {
        let symbol = test_symbol(None, None);
        let part = PartValue::new(
            "PART-MPN".to_string(),
            "PART-MFR".to_string(),
            vec!["Q1".to_string()],
            None,
        );
        let manifest_parts = vec![
            ManifestPart {
                mpn: "MANIFEST-PRIMARY".to_string(),
                symbol: "Part.kicad_sym".to_string(),
                symbol_name: None,
                manufacturer: "ManifestCorp".to_string(),
                qualifications: vec!["Q2".to_string()],
                datasheet: None,
            },
            ManifestPart {
                mpn: "MANIFEST-ALT".to_string(),
                symbol: "Part.kicad_sym".to_string(),
                symbol_name: None,
                manufacturer: "AltCorp".to_string(),
                qualifications: vec!["Q3".to_string()],
                datasheet: None,
            },
        ];

        let resolved = Heap::temp(|heap| {
            let properties = make_string_properties(heap, &[]);
            resolve_component_sourcing(
                Some(&part),
                None,
                None,
                &properties,
                &symbol,
                Some(&manifest_parts),
            )
        });

        let (part, alternatives, _) = resolved;
        let part = part.expect("expected Some(PartValue)");
        assert_eq!(part.mpn(), "PART-MPN");
        assert_eq!(part.manufacturer(), "PART-MFR");
        assert_eq!(part.qualifications(), &["Q1"]);
        assert_eq!(
            alternatives,
            vec![
                PartValue::new(
                    "MANIFEST-PRIMARY".to_string(),
                    "ManifestCorp".to_string(),
                    vec!["Q2".to_string()],
                    None,
                ),
                PartValue::new(
                    "MANIFEST-ALT".to_string(),
                    "AltCorp".to_string(),
                    vec!["Q3".to_string()],
                    None,
                ),
            ]
        );
    }

    #[test]
    fn resolve_component_sourcing_prefers_explicit_without_part() {
        let symbol = test_symbol(Some("SYM-MPN"), Some("SYM-MFR"));

        let resolved = Heap::temp(|heap| {
            let properties =
                make_string_properties(heap, &[("mpn", "PROP-MPN"), ("manufacturer", "PROP-MFR")]);
            resolve_component_sourcing(
                None,
                Some("KW-MPN".to_string()),
                Some("KW-MFR".to_string()),
                &properties,
                &symbol,
                None,
            )
        });

        let (part, alternatives, _) = resolved;
        let part = part.expect("expected Some(PartValue)");
        assert_eq!(part.mpn(), "KW-MPN");
        assert_eq!(part.manufacturer(), "KW-MFR");
        assert!(alternatives.is_empty());
    }

    #[test]
    fn resolve_component_sourcing_prefers_properties_then_symbol_without_part() {
        let symbol = test_symbol(Some("SYM-MPN"), Some("SYM-MFR"));

        let (resolved_from_props, resolved_from_symbol) = Heap::temp(|heap| {
            let properties =
                make_string_properties(heap, &[("mpn", "PROP-MPN"), ("manufacturer", "PROP-MFR")]);
            let resolved_from_props =
                resolve_component_sourcing(None, None, None, &properties, &symbol, None);

            let empty_props = make_string_properties(heap, &[]);
            let resolved_from_symbol =
                resolve_component_sourcing(None, None, None, &empty_props, &symbol, None);
            (resolved_from_props, resolved_from_symbol)
        });
        let (part, alternatives, _) = resolved_from_props;
        let part = part.expect("expected Some(PartValue)");
        assert_eq!(part.mpn(), "PROP-MPN");
        assert_eq!(part.manufacturer(), "PROP-MFR");
        assert!(alternatives.is_empty());

        let (part, alternatives, _) = resolved_from_symbol;
        let part = part.expect("expected Some(PartValue)");
        assert_eq!(part.mpn(), "SYM-MPN");
        assert_eq!(part.manufacturer(), "SYM-MFR");
        assert!(alternatives.is_empty());
    }

    #[test]
    fn resolve_component_sourcing_falls_back_to_manifest_parts() {
        let symbol = test_symbol(None, None);
        let manifest_parts = vec![
            ManifestPart {
                mpn: "MANIFEST-PRIMARY".to_string(),
                symbol: "Part.kicad_sym".to_string(),
                symbol_name: None,
                manufacturer: "ManifestCorp".to_string(),
                qualifications: vec!["Q1".to_string()],
                datasheet: None,
            },
            ManifestPart {
                mpn: "MANIFEST-ALT".to_string(),
                symbol: "Part.kicad_sym".to_string(),
                symbol_name: None,
                manufacturer: "AltCorp".to_string(),
                qualifications: vec!["Q2".to_string()],
                datasheet: None,
            },
        ];

        let resolved = Heap::temp(|heap| {
            let empty_props = make_string_properties(heap, &[]);
            resolve_component_sourcing(
                None,
                None,
                None,
                &empty_props,
                &symbol,
                Some(&manifest_parts),
            )
        });

        let (part, alternatives, _) = resolved;
        let part = part.expect("expected Some(PartValue)");
        assert_eq!(part.mpn(), "MANIFEST-PRIMARY");
        assert_eq!(part.manufacturer(), "ManifestCorp");
        assert_eq!(part.qualifications(), &["Q1"]);
        assert_eq!(
            alternatives,
            vec![PartValue::new(
                "MANIFEST-ALT".to_string(),
                "AltCorp".to_string(),
                vec!["Q2".to_string()],
                None,
            )]
        );
    }
}
