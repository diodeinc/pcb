//! The view: everything the netlist owns on a board.
//!
//! [`get`] reads it from the schematic. Anything on the board that is not in
//! a [`View`] (placement, routing, zones, text presentation) belongs to the
//! designer and is never written by sync.

use anyhow::{Context, Result, bail};
use pcb_sch::{AttributeValue, InstanceKind, Schematic};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View {
    /// Footprints by component path, such as `Power.Regulator.C1`.
    pub footprints: BTreeMap<String, FootprintView>,
    /// Groups by module path.
    pub groups: BTreeMap<String, GroupView>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FootprintView {
    pub fpid: String,
    /// The `.kicad_mod` file a new footprint is created from.
    pub source: PathBuf,
    pub reference: String,
    pub value: String,
    pub flags: Flags,
    /// Fields in the order new ones are added to a footprint.
    pub fields: Vec<(String, String)>,
    /// The net of each pad number. A pad missing here has no net.
    pub pads: BTreeMap<String, PadNet>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flags {
    pub dnp: bool,
    pub exclude_from_bom: bool,
    pub exclude_from_pos: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PadNet {
    pub net: String,
    /// The pad is deliberately unconnected: KiCad's `no_connect` pin type.
    pub no_connect: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupView {
    /// Directory of the module's own layout, which seeds a new group's
    /// placement and routing.
    pub layout: Option<PathBuf>,
}

impl View {
    /// The deepest group that contains `path`.
    pub fn group_of(&self, path: &str) -> Option<&str> {
        std::iter::successors(parent(path), |p| parent(p))
            .find_map(|p| self.groups.get_key_value(p).map(|(k, _)| k.as_str()))
    }
}

pub(crate) fn parent(path: &str) -> Option<&str> {
    path.rsplit_once('.').map(|(parent, _)| parent)
}

/// Attributes that are not footprint fields.
const NOT_FIELDS: &[&str] = &[
    "footprint",
    "alternatives",
    "matcher",
    "value",
    "reference",
    "symbol_name",
    "symbol_path",
];

pub fn get(schematic: &Schematic, layout_dir: &Path) -> Result<View> {
    let mut view = View::default();
    let mut modules: BTreeMap<String, Option<PathBuf>> = BTreeMap::new();

    for (instance_ref, instance) in &schematic.instances {
        let path = instance_ref.instance_path.join(".");
        match instance.kind {
            InstanceKind::Module if !path.is_empty() => {
                let layout = instance
                    .string_attr(&["layout_path"])
                    .filter(|uri| !uri.is_empty());
                let layout = layout
                    .map(|uri| crate::resolve_path(&uri, &schematic.package_roots))
                    .transpose()
                    .with_context(|| format!("layout of module `{path}`"))?;
                modules.insert(path, layout);
            }
            InstanceKind::Component => {
                let (fpid, _) = schematic
                    .kicad_footprint(instance)
                    .with_context(|| format!("component `{path}`"))?;
                let footprint = instance.string_attr(&["footprint"]).unwrap_or_default();
                let source = crate::resolve_path(&footprint, &schematic.package_roots)
                    .with_context(|| format!("component `{path}`"))?;

                let mut datasheet = String::new();
                let mut description = String::new();
                let mut flags = Flags::default();
                let mut fields = Vec::new();
                let attributes: BTreeMap<_, _> = instance.attributes.iter().collect();
                for (name, value) in attributes {
                    let Some(value) = attribute_text(value) else {
                        continue;
                    };
                    let lower = name.to_lowercase();
                    match lower.as_str() {
                        "dnp" => flags.dnp = value.eq_ignore_ascii_case("true"),
                        "skip_bom" => flags.exclude_from_bom = value.eq_ignore_ascii_case("true"),
                        "skip_pos" => flags.exclude_from_pos = value.eq_ignore_ascii_case("true"),
                        "datasheet" => datasheet = value,
                        "description" => description = value,
                        _ if NOT_FIELDS.contains(&lower.as_str()) || name.starts_with('_') => {}
                        _ => fields.push((title_case(&name.replace('_', " ")), value)),
                    }
                }
                let mut all = vec![
                    ("Datasheet".to_string(), datasheet),
                    ("Description".to_string(), description),
                    ("Path".to_string(), path.clone()),
                ];
                for (name, value) in fields {
                    match all.iter_mut().find(|(existing, _)| *existing == name) {
                        Some(existing) => existing.1 = value,
                        None => all.push((name, value)),
                    }
                }
                for (_, value) in &mut all {
                    *value = layout_relative(value, schematic, layout_dir);
                }

                view.footprints.insert(
                    path,
                    FootprintView {
                        fpid,
                        source,
                        reference: instance
                            .reference_designator
                            .clone()
                            .unwrap_or_else(|| "U?".to_string()),
                        value: instance.kicad_value(),
                        flags,
                        fields: all,
                        pads: BTreeMap::new(),
                    },
                );
            }
            _ => {}
        }
    }

    // A module is a group when it has a layout of its own or more than one child.
    for (path, layout) in &modules {
        let children = view
            .footprints
            .keys()
            .chain(modules.keys())
            .filter(|child| parent(child) == Some(path))
            .count();
        if children > 1 || layout.is_some() {
            view.groups.insert(
                path.clone(),
                GroupView {
                    layout: layout.clone(),
                },
            );
        }
    }

    let nets: BTreeMap<_, _> = schematic.nets.iter().collect();
    for (net_name, net) in nets {
        // (component path, pin name) -> pads
        let mut logical: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
        for port_ref in &net.ports {
            let Some(component_ref) = schematic.component_ref_for_port(port_ref) else {
                continue;
            };
            let Some(AttributeValue::Array(pads)) = schematic
                .instances
                .get(port_ref)
                .and_then(|port| port.attributes.get("pads"))
            else {
                continue;
            };
            let pin = port_ref.instance_path.last().cloned().unwrap_or_default();
            logical
                .entry((component_ref.instance_path.join("."), pin))
                .or_default()
                .extend(pads.iter().filter_map(|pad| pad.string().map(String::from)));
        }

        // A net that is marked not connected and reaches one pin leaves each of
        // that pin's pads on a net of its own, as KiCad names unconnected pads.
        let no_connect = net.kind == "NotConnected" && logical.len() <= 1;
        for ((component, _), pads) in &logical {
            let Some(footprint) = view.footprints.get_mut(component) else {
                continue;
            };
            for pad in pads {
                let net = if no_connect && pads.len() > 1 {
                    format!("unconnected-({component}:{pad})")
                } else {
                    net_name.clone()
                };
                let assigned = PadNet { net, no_connect };
                if let Some(previous) = footprint.pads.insert(pad.clone(), assigned.clone())
                    && previous.net != assigned.net
                {
                    bail!(
                        "pad {component}:{pad} is on both net `{}` and net `{}`",
                        previous.net,
                        assigned.net
                    );
                }
            }
        }
    }

    Ok(view)
}

/// The text a footprint field shows for an attribute. A whole number has no
/// fraction part: `2`, not `2.0`, which is what synced boards hold.
fn attribute_text(value: &AttributeValue) -> Option<String> {
    Some(match value {
        AttributeValue::String(s) => s.clone(),
        AttributeValue::Boolean(b) => b.to_string(),
        AttributeValue::Number(n) => n.to_string(),
        AttributeValue::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                AttributeValue::String(s) => Some(s.clone()),
                AttributeValue::Number(n) => Some(n.to_string()),
                AttributeValue::Boolean(b) => Some(b.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(","),
        AttributeValue::Port(_) | AttributeValue::Json(_) => return None,
    })
}

/// A field name for an attribute name: each run of letters starts upper case
/// and continues lower case, which is the naming boards synced so far have.
fn title_case(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_word = false;
    for ch in text.chars() {
        if in_word {
            out.extend(ch.to_lowercase());
        } else {
            out.extend(ch.to_uppercase());
        }
        in_word = ch.is_alphabetic();
    }
    out
}

/// A `package://` URI as a path relative to the layout directory; other text unchanged.
fn layout_relative(value: &str, schematic: &Schematic, layout_dir: &Path) -> String {
    if !value.starts_with(pcb_sch::PACKAGE_URI_PREFIX) {
        return value.to_string();
    }
    schematic
        .resolve_package_uri(value)
        .ok()
        .and_then(|path| pathdiff::diff_paths(path, layout_dir))
        .map_or_else(
            || value.to_string(),
            |path| path.to_string_lossy().into_owned(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_number_attribute_has_no_fraction_part() {
        let text = |value| attribute_text(&value).unwrap();
        assert_eq!(text(AttributeValue::Number(2.0)), "2");
        assert_eq!(text(AttributeValue::Number(-40.0)), "-40");
        assert_eq!(text(AttributeValue::Number(0.5)), "0.5");
        let list = vec![AttributeValue::Number(3.0), AttributeValue::Boolean(true)];
        assert_eq!(text(AttributeValue::Array(list)), "3,true");
    }

    #[test]
    fn title_case_names_fields_as_existing_boards_do() {
        assert_eq!(title_case("mpn"), "Mpn");
        assert_eq!(title_case("manufacturer name"), "Manufacturer Name");
        assert_eq!(title_case("LCSC part"), "Lcsc Part");
        assert_eq!(title_case("foo2bar"), "Foo2Bar");
    }
}
