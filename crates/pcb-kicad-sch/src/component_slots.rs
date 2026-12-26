use crate::collections::{BTreeMap, BTreeSet};
use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use pcb_sch::{
    ATTR_SYMBOL_FORMAT_VERSION, AttributeValue, Instance, InstanceKind, InstanceRef, Schematic,
};

use crate::{
    Symbol, SymbolDefinition, SymbolSlotKey, canonical_component_path,
    kicad::KICAD_10_SYMBOL_LIB_VERSION, symbol,
};

pub(crate) const SYMBOL_VALUE_ATTR: &str = "__symbol_value";
pub(crate) const SYMBOL_PATH_ATTR: &str = "symbol_path";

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
    if symbol_format_version(owner, attributes)?.is_none() {
        bail!("{owner} does not declare its KiCad symbol-library format version");
    }
    Ok(())
}

fn symbol_format_version(
    owner: &str,
    attributes: &HashMap<String, AttributeValue>,
) -> Result<Option<i32>> {
    match attributes.get(ATTR_SYMBOL_FORMAT_VERSION) {
        Some(AttributeValue::Number(version))
            if version.fract() == 0.0
                && *version >= i32::MIN as f64
                && *version <= i32::MAX as f64 =>
        {
            Ok(Some(*version as i32))
        }
        Some(_) => bail!("{owner} has an invalid KiCad symbol-library format version"),
        None => Ok(None),
    }
}

/// A symbol definition as its library writes it, and the library's format version.
type RawSymbol<'a> = (&'a str, i32);
type ComponentRawSlots = Vec<(String, Option<usize>)>;

fn parse_unique_raws<T: Send>(
    netlist: &Schematic,
    convert: impl Fn(SymbolDefinition) -> Result<T> + Sync,
) -> Result<(ComponentRawSlots, Vec<T>)> {
    use crate::rayon::prelude::*;

    let mut items = Vec::new();
    let mut unique = HashMap::<RawSymbol, usize>::new();
    let mut raws = Vec::new();
    // In path order, so that an error names the same component on every run.
    for (path, instance) in component_instances(netlist)? {
        let idx = raw_symbol_definition(netlist, "component", &instance.attributes)?.map(|raw| {
            *unique.entry(raw).or_insert_with(|| {
                let idx = raws.len();
                raws.push((path.clone(), &instance.attributes, raw));
                idx
            })
        });
        items.push((path, idx));
    }
    let parse = |(path, attributes, raw): &(String, &HashMap<_, _>, RawSymbol)| {
        let owner = format!("component '{path}'");
        convert(parse_definition(&owner, attributes, *raw)?)
    };
    let parsed: Vec<Result<T>> = if raws.len() > 1 {
        (&raws).into_par_iter().map(parse).collect()
    } else {
        raws.iter().map(parse).collect()
    };
    Ok((items, parsed.into_iter().collect::<Result<_>>()?))
}

fn parse_definition(
    owner: &str,
    attributes: &HashMap<String, AttributeValue>,
    (raw, version): RawSymbol,
) -> Result<SymbolDefinition> {
    let file = string_attribute(owner, attributes, SYMBOL_PATH_ATTR)?.unwrap_or("the netlist");
    SymbolDefinition::from_symbol_library(raw, version)
        .with_context(|| format!("failed to read the symbol of {owner} from {file}"))
}

fn symbol_and_units(def: SymbolDefinition) -> Result<(SymbolDefinition, Vec<u32>)> {
    let units = symbol::ParsedSymbolDefinition::parse(&def)?
        .unit_indices()
        .to_vec();
    Ok((def, units))
}

pub(crate) fn component_slot_keys(netlist: &Schematic) -> Result<Vec<SymbolSlotKey>> {
    let (items, parsed) = parse_unique_raws(netlist, |def| Ok(symbol_and_units(def)?.1))?;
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
    let (items, parsed) = parse_unique_raws(netlist, symbol_and_units)?;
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
        .map(|raw| parse_definition(owner, attributes, raw))
        .transpose()
}

fn raw_symbol_definition<'a>(
    netlist: &'a Schematic,
    owner: &str,
    attributes: &'a HashMap<String, AttributeValue>,
) -> Result<Option<RawSymbol<'a>>> {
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
    let version = symbol_format_version(owner, attributes)?.unwrap_or(KICAD_10_SYMBOL_LIB_VERSION);
    Ok(raw.map(|raw| (raw, version)))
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
