//! Keep authored constraints separate from KiCad's display values and the
//! order's eventual AVL selection. Never export nets, models or source paths.
use anyhow::{Context, Result, ensure};
use pcb_ipc2581_tools::ipc2581::{XmlWriter, edit::Doc};
use pcb_sch::{AttributeValue, InstanceKind, Schematic, bom::Alternative};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};

pub(super) type DesignBom = HashMap<String, Entry>;

// The release reader accepts an authored MPN without a manufacturer, while
// an alternate needs both fields to identify a replacement.
#[derive(serde::Deserialize, Serialize)]
struct Primary {
    mpn: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    manufacturer: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Entry {
    #[serde(skip)]
    path: String,
    #[serde(skip)]
    dnp: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    part: Option<Primary>,
    alternatives: Vec<Alternative>,
    fields: BTreeMap<String, AttributeValue>,
}

// Keep the original units, casing and tolerances for the same parser that
// reads the release netlist. Only include inputs to @diode/bom/netlist.
const FIELDS: &[&str] = &[
    "description",
    "value",
    "package",
    "type",
    "resistance",
    "voltage",
    "power",
    "capacitance",
    "dielectric",
    "esr",
    "impedance",
    "frequency",
    "current",
    "dcr",
    "load_capacitance",
    "inductance",
    "color",
    "forward_voltage",
    "forward_current",
    "connector_type",
    "pitch",
    "rows",
    "pins",
    "orientation",
    "gender",
    "mount",
    "technology",
    "reverse_voltage",
    "direction",
    "reverse_standoff_voltage",
    "reverse_clamping_voltage",
    "peak_pulse_power",
    "zener_voltage",
];

pub(super) fn from_schematic(schematic: &Schematic) -> Result<DesignBom> {
    let mut entries = DesignBom::new();
    for (reference, instance) in &schematic.instances {
        if instance.kind != InstanceKind::Component || instance.skip_bom() {
            continue;
        }
        let name = instance
            .reference_designator
            .as_ref()
            .context("Missing BOM designator")?;
        let fields = instance
            .attributes
            .iter()
            .filter(|(key, value)| {
                matches!(value, AttributeValue::String(_) | AttributeValue::Number(_))
                    && FIELDS.contains(&key.to_ascii_lowercase().as_str())
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let entry = Entry {
            path: reference.instance_path.join("."),
            dnp: instance.dnp(),
            part: match instance.attributes.get("part") {
                Some(AttributeValue::Json(value)) => serde_json::from_value(value.clone()).ok(),
                _ => None,
            },
            alternatives: instance.alternatives_attr(),
            fields,
        };
        ensure!(
            entries.insert(name.clone(), entry).is_none(),
            "Duplicate BOM designator {name}"
        );
    }
    Ok(entries)
}

pub(super) fn embed(xml: &str, entries: &DesignBom) -> Result<String> {
    let doc = Doc::parse(xml)?;
    let mut edits = Vec::new();
    let mut seen = HashSet::new();
    let mut vendors = HashMap::new();
    let mut enterprises = XmlWriter::new();
    let avl: HashMap<_, _> = doc
        .find_all("AvlItem")
        .into_iter()
        .filter_map(|node| Some((doc.attr(node, "OEMDesignNumber")?, node)))
        .collect();
    for item in doc.find_all("BomItem") {
        let mut writer = XmlWriter::new();
        let mut alternatives = Vec::new();
        // KiCad can disambiguate the OEM identifier with a suffix (C1_1).
        let path = doc.child(item, "Characteristics").and_then(|chars| {
            doc.children(chars).into_iter().find_map(|t| {
                (doc.attr(t, "textualCharacteristicName") == Some("Path"))
                    .then(|| doc.attr(t, "textualCharacteristicValue"))
                    .flatten()
            })
        });
        for node in doc
            .children(item)
            .into_iter()
            .filter(|&n| doc.name(n) == "RefDes")
        {
            let name = doc.attr(node, "name").context("Missing IPC designator")?;
            ensure!(seen.insert(name), "Duplicate IPC designator {name}");
            let entry = entries.get(name);
            if let Some(line) = entry {
                ensure!(
                    path == Some(line.path.as_str()),
                    "IPC path mismatch for {name}"
                );
                let populate = if line.dnp { "false" } else { "true" };
                ensure!(
                    doc.attr(node, "populate") == Some(populate),
                    "IPC population mismatch for {name}"
                );
                alternatives.extend(&line.alternatives);
            }
            // KiCad maps both DNP and excluded parts to populate=false.
            // An explicit null marks an excluded or layout-only reference.
            writer.empty_element(
                "Textual",
                &[
                    ("definitionSource", "urn:diode:ipc2581:design-bom:v1"),
                    ("textualCharacteristicName", &format!("DesignEntry:{name}")),
                    (
                        "textualCharacteristicValue",
                        &serde_json::to_string(&entry)?,
                    ),
                ],
            );
        }
        let text = writer.into_string();
        if text.is_empty() {
            continue;
        }
        if let Some(chars) = doc.child(item, "Characteristics") {
            edits.push(doc.append_inside(chars, text));
        } else {
            let category = doc.attr(item, "category").context("Missing BOM category")?;
            edits.push(doc.append_inside(
                item,
                format!(r#"<Characteristics category="{category}">{text}</Characteristics>"#),
            ));
        }
        if alternatives.is_empty() {
            continue;
        }
        let oem = doc
            .attr(item, "OEMDesignNumberRef")
            .context("Missing IPC OEM number")?;
        let node = *avl
            .get(oem)
            .with_context(|| format!("Missing KiCad AVL item for {oem}"))?;
        let mut parts = XmlWriter::new();
        for alt in alternatives {
            let index = vendors.len();
            let id = vendors.entry(&alt.manufacturer).or_insert_with(|| {
                let id = format!("diode-alt-{index}");
                enterprises.empty_element(
                    "Enterprise",
                    &[("id", &id), ("name", &alt.manufacturer), ("code", "NONE")],
                );
                id
            });
            parts.start_element("AvlVmpn", &[("qualified", "true"), ("chosen", "false")]);
            parts.empty_element("AvlMpn", &[("name", &alt.mpn)]);
            parts.empty_element("AvlVendor", &[("enterpriseRef", id)]);
            parts.end_element("AvlVmpn");
        }
        edits.push(doc.append_inside(node, parts.into_string()));
    }
    for name in entries.keys() {
        ensure!(
            seen.contains(name.as_str()),
            "IPC missing BOM designator {name}"
        );
    }
    if !vendors.is_empty() {
        let person = doc
            .find_all("Person")
            .first()
            .copied()
            .context("Missing KiCad logistic contact")?;
        edits.push(doc.insert_before(person, enterprises.into_string()));
    }
    Ok(doc.apply(edits)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcb_ipc2581_tools::ipc2581;
    use pcb_sch::{Instance, InstanceRef, ModuleRef};
    use serde_json::json;

    #[test]
    fn exports_design_intent_and_standard_avl_without_source_data() {
        let module = ModuleRef::new("private.zen", "root");
        let mut schematic = Schematic::new();
        let mut resistor = Instance::component(module.clone());
        resistor.reference_designator = Some("R1".into());
        resistor
            .add_attribute("dnp", AttributeValue::Boolean(true))
            .add_attribute("type", AttributeValue::String("resistor".into()))
            .add_attribute("resistance", AttributeValue::String("1kΩ ±1%".into()))
            .add_attribute("__model_def", AttributeValue::String("private".into()))
            .add_attribute("part", AttributeValue::Json(json!({"mpn":"PRIMARY"})))
            .add_attribute(
                "alternatives",
                AttributeValue::Array(vec![AttributeValue::Json(
                    json!({"mpn":"ALT", "manufacturer":"A & B"}),
                )]),
            );
        schematic.add_instance(InstanceRef::new(module, vec!["R".into()]), resistor);
        let entries = from_schematic(&schematic).unwrap();
        let xml = r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
          <Content roleRef="owner"><FunctionMode mode="ASSEMBLY"/><BomRef name="bom"/></Content>
          <LogisticHeader><Role id="owner" roleFunction="SENDER"/><Enterprise id="a" name="A" code="NONE"/><Person name="owner" enterpriseRef="a" roleRef="owner"/></LogisticHeader>
          <HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="KiCad" lastChange="2026-01-01T00:00:00Z"><FileRevision fileRevisionId="1" comment="Release"><SoftwarePackage name="KiCad" revision="10" vendor="KiCad"><Certification certificationStatus="SELFTEST"/></SoftwarePackage></FileRevision></HistoryRecord>
          <Bom name="bom"><BomHeader assembly="board" revision="1"/>
            <BomItem OEMDesignNumberRef="R_1" category="ELECTRICAL" quantity="1"><RefDes name="R1" populate="false"/><Characteristics category="ELECTRICAL"><Textual definitionSource="KICAD" textualCharacteristicName="Path" textualCharacteristicValue="R"/></Characteristics></BomItem>
            <BomItem OEMDesignNumberRef="TP" category="DOCUMENT" quantity="1"><RefDes name="TP1" populate="false"/></BomItem>
          </Bom>
          <Ecad name="board"><CadHeader units="MILLIMETER"/><CadData><Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/><Step name="board"><Datum x="0" y="0"/></Step></CadData></Ecad>
          <Avl name="avl"><AvlHeader title="bom" source="pcb" author="pcb" datetime="2026-01-01T00:00:00Z" version="1"/><AvlItem OEMDesignNumber="R_1"><AvlVmpn><AvlMpn name="PRIMARY"/><AvlVendor enterpriseRef="a"/></AvlVmpn></AvlItem></Avl>
        </IPC-2581>"#;
        let output = embed(xml, &entries).unwrap();
        ipc2581::validate(&output).unwrap();
        let doc = Doc::parse(&output).unwrap();
        let (avl, pool) = doc.parse_avl().unwrap().unwrap();
        let parts = &avl.items[0].vmpn_list;
        assert_eq!(parts.len(), 2);
        assert_eq!(pool.resolve(parts[1].mpns[0].name), "ALT");
        assert!(!output.contains("private"));
        let entry = doc
            .find_all("Textual")
            .into_iter()
            .find(|&t| doc.attr(t, "textualCharacteristicName") == Some("DesignEntry:R1"))
            .unwrap();
        let data: serde_json::Value =
            serde_json::from_str(doc.attr(entry, "textualCharacteristicValue").unwrap()).unwrap();
        assert_eq!(data["part"], json!({"mpn":"PRIMARY"}));
        assert_eq!(
            data["alternatives"],
            json!([{"mpn":"ALT","manufacturer":"A & B"}])
        );
        assert!(output.contains("DesignEntry:TP1\" textualCharacteristicValue=\"null\""));
        assert!(output.contains("1kΩ ±1%"));
        assert!(embed(&xml.replace("R1", "R2"), &entries).is_err());
        assert!(embed(&xml.replace("false", "true"), &entries).is_err());
    }
}
