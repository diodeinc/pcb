use std::collections::HashMap;

use crate::accessors::{Alternative, CharacteristicsData, IpcAccessor};
use serde::{Deserialize, Serialize};

/// Export the populated IPC BOM using its selected AVL parts and supplier metadata.
/// Missing selections remain exportable; unrelated items without MPNs stay separate.
/// Components alone are not a substitute for BOM population and sourcing data.
pub fn emit_jlc_bom_csv(accessor: &IpcAccessor) -> String {
    let ipc = accessor.ipc();
    let mut groups: HashMap<_, Vec<String>> = HashMap::new();
    if let Some(bom) = ipc.bom() {
        for item in &bom.items {
            let chars = item
                .characteristics
                .as_ref()
                .map(|chars| accessor.extract_characteristics(chars))
                .unwrap_or_default();
            let avl = accessor.lookup_avl(item.oem_design_number_ref);
            let mpn = avl.primary_mpn.filter(|mpn| !mpn.trim().is_empty());
            let fallback = mpn
                .is_none()
                .then(|| ipc.resolve(item.oem_design_number_ref).to_string());
            let key = (mpn, avl.primary_manufacturer, fallback);
            let supplier = chars
                .properties
                .get("SelectedSupplierEnterpriseRef")
                .and_then(|id| {
                    ipc.logistic_header()?
                        .enterprises
                        .iter()
                        .find(|enterprise| ipc.resolve(enterprise.id) == id)
                })
                .and_then(|enterprise| ipc.resolve_enterprise(enterprise.id));
            let lcsc = supplier
                .filter(|name| name.trim().eq_ignore_ascii_case("lcsc"))
                .and_then(|_| chars.properties.get("SelectedSupplierPartNumber"))
                .map(|sku| sku.trim())
                .filter(|sku| !sku.is_empty())
                .map(|sku| format!("C{}", sku.strip_prefix(['C', 'c']).unwrap_or(sku)))
                .unwrap_or_default();

            for ref_des in item.reference_designators() {
                let designator = ipc.resolve(ref_des.name);
                if ref_des.populate == Some(false)
                    || designator.is_empty()
                    || (matches!(item.category, Some(ipc2581::types::BomCategory::Document))
                        && ref_des.populate != Some(true))
                {
                    continue;
                }
                let footprint = chars
                    .package
                    .clone()
                    .or_else(|| {
                        ref_des
                            .package_ref
                            .map(|package| ipc.resolve(package).to_string())
                    })
                    .unwrap_or_default();
                // Group only when both the selected part and all CSV fields agree.
                let fields = [
                    chars.value.clone().unwrap_or_default(),
                    footprint,
                    lcsc.clone(),
                ];
                groups
                    .entry((key.clone(), fields))
                    .or_default()
                    .push(designator.to_string());
            }
        }
    }
    let mut rows: Vec<_> = groups.into_iter().collect();
    for (_, designators) in &mut rows {
        designators.sort_by(|a, b| natord::compare(a, b));
    }
    rows.sort_by(|(_, a), (_, b)| natord::compare(&a[0], &b[0]));
    let mut csv = String::from("Comment,Designator,Footprint,JLCPCB Part #\n");
    for ((_, [value, footprint, lcsc]), designators) in rows {
        super::cpl::write_csv_row(
            &mut csv,
            &[&value, &designators.join(","), &footprint, &lcsc],
        );
    }
    csv
}

/// One populated or DNP component instance, resolved through the IPC BOM and AVL.
#[derive(Debug, Clone, Serialize)]
pub struct BomLine {
    pub designator: String,
    pub path: String,
    pub mpn: Option<String>,
    pub manufacturer: Option<String>,
    pub description: Option<String>,
    pub dnp: bool,
    /// Authored constraints are independent of the selected AVL part.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub design_entry: Option<serde_json::Value>,
    /// All extracted characteristics, including the original engineering-unit
    /// strings used by the CLI's typed generic-component adapter.
    pub characteristics: CharacteristicsData,
}

/// Resolve BOM instances without network requests or filesystem access.
/// DOCUMENT entries are excluded; DNP entries remain explicitly marked.
pub fn extract_bom_lines(accessor: &IpcAccessor) -> Vec<BomLine> {
    let ipc = accessor.ipc();
    let mut lines = Vec::new();
    if let Some(bom) = ipc.bom() {
        for item in &bom.items {
            if matches!(item.category, Some(ipc2581::types::BomCategory::Document)) {
                continue;
            }
            let mut characteristics = item
                .characteristics
                .as_ref()
                .map(|chars| accessor.extract_characteristics(chars))
                .unwrap_or_default();
            let mut avl = accessor.lookup_avl(item.oem_design_number_ref);
            avl.alternatives.append(&mut characteristics.alternatives);
            characteristics.alternatives = avl.alternatives;
            let mut designs = std::mem::take(&mut characteristics.design_entries);
            let description = item
                .description
                .map(|symbol| ipc.resolve(symbol).to_string())
                .or_else(|| characteristics.value.clone());
            for ref_des in item.reference_designators() {
                let designator = ipc.resolve(ref_des.name);
                if designator.is_empty() {
                    continue;
                }
                let mut characteristics = characteristics.clone();
                let design_entry = designs.remove(designator);
                let approved = design_entry
                    .as_ref()
                    .and_then(|entry| entry.get("alternatives"))
                    .and_then(|alts| Vec::<Alternative>::deserialize(alts).ok());
                for alt in approved.unwrap_or_default() {
                    let selected = avl.primary_mpn.as_ref() == Some(&alt.mpn)
                        && avl.primary_manufacturer.as_ref() == Some(&alt.manufacturer);
                    if !selected && !characteristics.alternatives.contains(&alt) {
                        characteristics.alternatives.push(alt);
                    }
                }
                lines.push(BomLine {
                    designator: designator.to_string(),
                    path: characteristics
                        .path
                        .clone()
                        .unwrap_or_else(|| format!("ipc::{designator}")),
                    mpn: avl.primary_mpn.clone(),
                    manufacturer: avl.primary_manufacturer.clone(),
                    description: description.clone(),
                    dnp: ref_des.populate == Some(false),
                    design_entry,
                    characteristics,
                });
            }
        }
    }
    if lines.is_empty()
        && let Some(step) = accessor.board_step()
    {
        for component in &step.components {
            let Some(ref_des) = component.ref_des else {
                continue;
            };
            let designator = ipc.resolve(ref_des);
            if designator.is_empty() {
                continue;
            }
            lines.push(BomLine {
                designator: designator.to_string(),
                path: format!("ipc::{designator}"),
                mpn: Some(ipc.resolve(component.part).to_string()).filter(|part| !part.is_empty()),
                manufacturer: None,
                description: None,
                dnp: false,
                design_entry: None,
                characteristics: CharacteristicsData {
                    package: component
                        .package_ref
                        .map(|package| ipc.resolve(package).to_string())
                        .filter(|package| !package.is_empty()),
                    ..Default::default()
                },
            });
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jlc_bom_groups_selected_parts_and_resolves_supplier_and_footprint() {
        let source = include_str!("testdata/jlc_bom.xml");
        for sku in ["123", "c123", "C123"] {
            let ipc = ipc2581::Ipc2581::parse(&source.replace("c123", sku)).unwrap();
            assert_eq!(
                emit_jlc_bom_csv(&IpcAccessor::new(&ipc)),
                concat!(
                    "Comment,Designator,Footprint,JLCPCB Part #\n",
                    "100nF,C1,0402,C16133\n",
                    ",C2,CAD-C0805,\n",
                    ",C3,,\n",
                    "\"10k, \"\"1%\"\"\",\"R2,R3,R10\",CAD-R0402,C123\n",
                    "22k,R4,0603,\n",
                    ",TP1,TestPoint,\n",
                )
            );
        }
    }

    #[test]
    fn jlc_bom_splits_conflicting_fields_for_the_same_selected_part() {
        for (from, to, expected_rows) in [
            (
                "c123",
                "c456",
                "\"10k, \"\"1%\"\"\",\"R2,R10\",CAD-R0402,C456\n\"10k, \"\"1%\"\"\",R3,CAD-R0402,C123\n",
            ),
            (
                "10k, &quot;1%&quot;",
                "47k",
                "47k,\"R2,R10\",CAD-R0402,C123\n\"10k, \"\"1%\"\"\",R3,CAD-R0402,C123\n",
            ),
            (
                "name=\"R2\" packageRef=\"CAD-R0402\"",
                "name=\"R2\" packageRef=\"CAD-R0603\"",
                "\"10k, \"\"1%\"\"\",R2,CAD-R0603,C123\n\"10k, \"\"1%\"\"\",\"R3,R10\",CAD-R0402,C123\n",
            ),
        ] {
            let source = include_str!("testdata/jlc_bom.xml").replacen(from, to, 1);
            let ipc = ipc2581::Ipc2581::parse(&source).unwrap();
            assert_eq!(
                emit_jlc_bom_csv(&IpcAccessor::new(&ipc)),
                format!(
                    "Comment,Designator,Footprint,JLCPCB Part #\n100nF,C1,0402,C16133\n,C2,CAD-C0805,\n,C3,,\n{expected_rows}22k,R4,0603,\n,TP1,TestPoint,\n"
                ),
                "changed {from} to {to}",
            );
        }
    }

    #[test]
    fn design_alternatives_stay_on_their_reference_without_changing_jlc() {
        let source = include_str!("testdata/portable_bom.xml");
        let before = ipc2581::Ipc2581::parse(source).unwrap();
        let xml = source.replace("</Characteristics>", r#"
            <Textual definitionSource="urn:diode:ipc2581:design-bom:v1" textualCharacteristicName="DesignEntry:R2"
                textualCharacteristicValue='{"alternatives":[
                    {"mpn":"PRIMARY","manufacturer":"Example Components"},
                    {"mpn":"ALTERNATIVE","manufacturer":"Example Components"},
                    {"mpn":"ALT","manufacturer":"A &amp; B"}]}'/>
            </Characteristics>"#);
        let after = ipc2581::Ipc2581::parse(&xml).unwrap();
        let accessor = IpcAccessor::new(&after);
        let lines = extract_bom_lines(&accessor);
        assert_eq!(lines[0].characteristics.alternatives.len(), 2);
        assert_eq!(lines[1].characteristics.alternatives.len(), 3);
        assert_eq!(
            lines[1].characteristics.alternatives[2].manufacturer,
            "A & B"
        );
        assert!(
            !lines[0]
                .characteristics
                .properties
                .contains_key("DesignEntry:R2")
        );
        assert_eq!(
            emit_jlc_bom_csv(&accessor),
            emit_jlc_bom_csv(&IpcAccessor::new(&before))
        );
    }

    #[test]
    fn portable_bom_resolves_avl_and_keeps_dnp_instances() {
        let ipc = ipc2581::Ipc2581::parse(include_str!("testdata/portable_bom.xml")).unwrap();
        let accessor = IpcAccessor::new(&ipc);
        let lines = extract_bom_lines(&accessor);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].designator, "R10");
        assert!(lines[0].dnp);
        assert!(!lines[1].dnp);
        assert_eq!(lines[1].path, "ipc::R2");
        assert_eq!(lines[1].mpn.as_deref(), Some("PRIMARY"));
        assert_eq!(lines[1].manufacturer.as_deref(), Some("Example Components"));
        assert_eq!(lines[1].characteristics.alternatives[0].mpn, "ALTERNATIVE");
        assert_eq!(lines[1].characteristics.alternatives[1].mpn, "TEXTUAL");
        assert_eq!(lines[1].characteristics.package.as_deref(), Some("0402"));
        assert_eq!(lines[1].characteristics.properties["Tolerance"], "1%");
        let serialized = serde_json::to_value(&lines).unwrap();
        assert_eq!(serialized[0]["dnp"], true);
        assert_eq!(serialized[0]["characteristics"]["resistance"], "1kohm");
        assert_eq!(serialized[0]["characteristics"]["voltage"], "50V");
        assert_eq!(
            serialized[0]["characteristics"]["component_type"],
            "resistor"
        );
        assert_eq!(
            serde_json::to_string(&lines).unwrap(),
            serde_json::to_string(&extract_bom_lines(&accessor)).unwrap(),
        );
    }
}
