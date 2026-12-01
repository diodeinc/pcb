use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result, bail};
use pcb_sch::{
    ATTR_SYMBOL_FORMAT_VERSION, AttributeValue, Instance, InstanceKind, InstanceRef, Schematic,
};

use crate::{Symbol, SymbolDefinition, SymbolSlotKey, canonical_component_path, symbol};

pub(crate) const SYMBOL_VALUE_ATTR: &str = "__symbol_value";
pub(crate) const SYMBOL_PATH_ATTR: &str = "symbol_path";
const KICAD_10_SYMBOL_LIB_VERSION: i32 = 20251024;

pub(crate) fn validate_symbol_library_versions(netlist: &Schematic) -> Result<()> {
    for (instance_ref, instance) in &netlist.instances {
        if instance.kind != InstanceKind::Component {
            continue;
        }
        let component_path = canonical_component_path(&instance_ref.instance_path)
            .context("component instance has no canonical path")?;
        validate_symbol_library_version(
            &format!("component '{component_path}'"),
            &instance.attributes,
        )?;
    }
    for net in netlist.nets.values() {
        validate_symbol_library_version(&format!("net '{}'", net.name), &net.properties)?;
    }
    Ok(())
}

pub(crate) fn validate_symbol_library_version(
    owner: &str,
    attributes: &HashMap<String, AttributeValue>,
) -> Result<()> {
    let has_symbol_value = string_attribute(owner, attributes, SYMBOL_VALUE_ATTR)?.is_some();
    let has_symbol_path = string_attribute(owner, attributes, SYMBOL_PATH_ATTR)?.is_some();
    if !has_symbol_value && !has_symbol_path {
        return Ok(());
    }
    let version = match attributes.get(ATTR_SYMBOL_FORMAT_VERSION) {
        Some(AttributeValue::Number(version))
            if version.fract() == 0.0
                && *version >= i32::MIN as f64
                && *version <= i32::MAX as f64 =>
        {
            *version as i32
        }
        Some(_) => bail!("{owner} has an invalid KiCad symbol-library format version"),
        None => bail!(
            "{owner} does not declare its KiCad symbol-library format version; pcb apply supports only KiCad 10+ symbols"
        ),
    };
    if version < KICAD_10_SYMBOL_LIB_VERSION {
        bail!(
            "{owner} uses KiCad symbol-library format version {version}; pcb apply supports KiCad 10+ symbols (format version {KICAD_10_SYMBOL_LIB_VERSION} or newer)"
        );
    }
    Ok(())
}

type ComponentRawSlots = Vec<(String, Option<usize>)>;

fn parse_unique_raws<T: Send>(
    netlist: &Schematic,
    parse: impl Fn(&str) -> Result<T> + Sync,
) -> Result<(ComponentRawSlots, Vec<T>)> {
    use rayon::prelude::*;

    let mut items = Vec::new();
    let mut unique = HashMap::<&str, usize>::new();
    let mut raws = Vec::new();
    for (instance_ref, instance) in &netlist.instances {
        if instance.kind != InstanceKind::Component {
            continue;
        }
        let path = canonical_component_path(&instance_ref.instance_path)
            .context("component instance has no canonical path")?;
        let idx = raw_symbol_definition(netlist, "component", &instance.attributes)?.map(|raw| {
            *unique.entry(raw).or_insert_with(|| {
                let idx = raws.len();
                raws.push(raw);
                idx
            })
        });
        items.push((path, idx));
    }
    let parsed = if raws.len() > 1 {
        raws.par_iter()
            .map(|&r| parse(r))
            .collect::<Result<Vec<_>>>()?
    } else {
        raws.iter().map(|&r| parse(r)).collect::<Result<Vec<_>>>()?
    };
    Ok((items, parsed))
}

fn parse_symbol_and_units(raw: &str) -> Result<(SymbolDefinition, Vec<u32>)> {
    let def = SymbolDefinition::from_kicad_symbol_sexpr(raw)
        .context("failed to parse component symbol definition")?;
    let units = symbol::ParsedSymbolDefinition::parse(&def)?
        .unit_indices()
        .to_vec();
    Ok((def, units))
}

fn scan_unit_indices(raw: &str) -> Option<Vec<u32>> {
    let trimmed = raw.trim_start();
    if !trimmed.starts_with('(')
        || pcb_sexpr::scan::head(trimmed, 0) != "symbol"
        || pcb_sexpr::scan::malformed(trimmed).is_some()
    {
        return None;
    }
    let mut units = BTreeSet::new();
    for child in pcb_sexpr::scan::children(trimmed) {
        if pcb_sexpr::scan::head(trimmed, child.start) != "symbol" {
            continue;
        }
        let rest = trimmed[child.start + 1 + "symbol".len()..child.end - 1].trim_start();
        let name = if let Some(q) = rest.strip_prefix('"') {
            let end = q.find('"')?;
            if q[..end].contains('\\') {
                return None;
            }
            &q[..end]
        } else {
            let end = rest
                .find(|c: char| c.is_ascii_whitespace() || matches!(c, '(' | ')'))
                .unwrap_or(rest.len());
            &rest[..end]
        };
        let (unit, _) = symbol::section_unit_style(name).ok()?;
        if unit > 0 {
            units.insert(unit);
        }
    }
    Some(if units.is_empty() {
        vec![1]
    } else {
        units.into_iter().collect()
    })
}

pub(crate) fn component_slot_keys(netlist: &Schematic) -> Result<Vec<SymbolSlotKey>> {
    let (items, parsed) = parse_unique_raws(netlist, |raw| match scan_unit_indices(raw) {
        Some(units) => Ok(units),
        None => Ok(parse_symbol_and_units(raw)?.1),
    })?;
    let mut slots = Vec::with_capacity(items.len());
    for (path, idx) in items {
        for &unit in idx.map_or(&[1][..], |i| &parsed[i]) {
            slots.push(
                SymbolSlotKey::new(path.clone(), unit)
                    .context("component symbol slot has an empty path")?,
            );
        }
    }
    slots.sort();
    Ok(slots)
}

pub(crate) fn component_symbols(
    netlist: &Schematic,
) -> Result<Vec<(SymbolSlotKey, Option<SymbolDefinition>)>> {
    let (items, parsed) = parse_unique_raws(netlist, parse_symbol_and_units)?;
    let mut slots = Vec::with_capacity(items.len());
    for (path, idx) in items {
        let (def, units) = idx.map_or((None, &[1][..]), |i| (Some(&parsed[i].0), &parsed[i].1));
        for &unit in units {
            let slot = SymbolSlotKey::new(path.clone(), unit)
                .context("component symbol slot has an empty path")?;
            slots.push((slot, def.cloned()));
        }
    }
    slots.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(slots)
}

pub(crate) fn component_instances(netlist: &Schematic) -> Result<BTreeMap<String, &Instance>> {
    let mut result = BTreeMap::new();
    for (instance_ref, instance) in &netlist.instances {
        if instance.kind != InstanceKind::Component {
            continue;
        }
        let path = canonical_component_path(&instance_ref.instance_path)
            .context("component instance has no canonical path")?;
        if result.insert(path.clone(), instance).is_some() {
            bail!("netlist contains duplicate component path '{path}'");
        }
    }
    Ok(result)
}

pub(crate) fn sync_netlist_derived_symbol_properties(
    symbol: &mut Symbol,
    instance: &Instance,
) -> bool {
    // Excluding placement output does not remove the component from the board.
    let target = (
        instance.dnp(),
        !instance.skip_bom(),
        true,
        !instance.skip_pos(),
    );
    let current = (
        symbol.dnp,
        symbol.in_bom,
        symbol.on_board,
        symbol.in_pos_files,
    );
    (
        symbol.dnp,
        symbol.in_bom,
        symbol.on_board,
        symbol.in_pos_files,
    ) = target;
    current != target
}

pub(crate) fn port_pad_numbers(netlist: &Schematic, port: &InstanceRef) -> BTreeSet<String> {
    let Some(instance) = netlist.instances.get(port) else {
        return BTreeSet::new();
    };
    let Some(AttributeValue::Array(values)) = instance.attributes.get("pads") else {
        return BTreeSet::new();
    };
    values
        .iter()
        .filter_map(|value| match value {
            AttributeValue::String(value) | AttributeValue::Port(value) => Some(value.clone()),
            AttributeValue::Number(value) => Some(value.to_string()),
            _ => None,
        })
        .collect()
}

pub(crate) fn symbol_definition(
    netlist: &Schematic,
    owner: &str,
    attributes: &HashMap<String, AttributeValue>,
) -> Result<Option<SymbolDefinition>> {
    raw_symbol_definition(netlist, owner, attributes)?
        .map(|raw| {
            SymbolDefinition::from_kicad_symbol_sexpr(raw)
                .with_context(|| format!("failed to parse {owner} symbol definition"))
        })
        .transpose()
}

fn raw_symbol_definition<'a>(
    netlist: &'a Schematic,
    owner: &str,
    attributes: &'a HashMap<String, AttributeValue>,
) -> Result<Option<&'a str>> {
    let raw = if let Some(raw) = string_attribute(owner, attributes, SYMBOL_VALUE_ATTR)? {
        Some(raw)
    } else if let Some(path) = string_attribute(owner, attributes, SYMBOL_PATH_ATTR)? {
        Some(
            netlist
                .symbols
                .get(path)
                .with_context(|| format!("symbol_path {path} is absent from netlist symbols"))?
                .as_str(),
        )
    } else {
        None
    };
    Ok(raw)
}

pub(crate) fn attribute_string<'a>(instance: &'a Instance, key: &str) -> Result<Option<&'a str>> {
    string_attribute("component", &instance.attributes, key)
}

fn string_attribute<'a>(
    owner: &str,
    attributes: &'a HashMap<String, AttributeValue>,
    key: &str,
) -> Result<Option<&'a str>> {
    match attributes.get(key) {
        None => Ok(None),
        Some(AttributeValue::String(value)) => Ok(Some(value)),
        Some(_) => bail!("{owner} attribute {key} must be a string"),
    }
}
