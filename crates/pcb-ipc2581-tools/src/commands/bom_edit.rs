//! Apply manufacturer, MPN, and supplier selections to IPC-2581 BOM entries.
//! Thin wrapper around [`super::hydrate`].

use std::path::Path;

use anyhow::{Context as _, Result};

use super::hydrate::{HydrateManifest, bom, execute_manifest};

pub fn execute_selections(file: &Path, selections_file: &Path, output: &Path) -> Result<()> {
    let selections = bom::parse_selections(
        &std::fs::read_to_string(selections_file).context("Read selections file")?,
    )?;
    let mut manifest = HydrateManifest::empty();
    if !selections.is_empty() {
        manifest.bom = Some(selections);
    }
    let result = execute_manifest(file, &manifest, output)?;
    if let Some(note) = result.notes.first() {
        eprintln!("{note} in {:?}", output);
    } else {
        eprintln!("Updated 0 BOM selections in {:?}", output);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use uuid::Uuid;

    use super::*;
    use crate::commands::hydrate::avl_section_edit;
    use crate::commands::hydrate::bom::{
        BomSelection as Selection, DIGIKEY_AVL_DEFINITION_SOURCE, DIGIKEY_DEFINITION_SOURCE,
        DIGIKEY_FLOOR_LIFE_PREFIX, EXTERNAL_PART_IDENTIFIER, MANUFACTURER_PART_NUMBER_ALIAS,
        OFFER_DEFINITION_SOURCE, PART_IDENTITY_DEFINITION_SOURCE, parse_selections,
        resolve_selections as resolve_selections_doc,
    };

    fn unique_node_by_attr(
        doc: &ipc2581::edit::Doc,
        element: &str,
        attribute: &str,
        value: &str,
    ) -> Result<ipc2581::edit::Node> {
        let mut matches = doc
            .find_all(element)
            .into_iter()
            .filter(|&node| doc.attr(node, attribute) == Some(value));
        let node = matches
            .next()
            .ok_or_else(|| anyhow::anyhow!("{element} {attribute}={value} not found"))?;
        if matches.next().is_some() {
            anyhow::bail!("{element} {attribute}={value} is duplicated");
        }
        Ok(node)
    }

    fn parse_selection_test_ipc(extra_item: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="ASSEMBLY"/>
  </Content>
  <Bom name="TestBOM">
    <BomHeader assembly="Test Design" revision="1.0"/>
    <BomItem OEMDesignNumberRef="PATH_PART" quantity="1" category="ELECTRICAL">
      <RefDes name="R1" packageRef="R0402" populate="true" layerRef="F.Cu"/>
      <Characteristics category="ELECTRICAL">
        <Textual definitionSource="pcb" textualCharacteristicName="Path" textualCharacteristicValue="Power.R1"/>
        <Textual definitionSource="pcb" textualCharacteristicName="Path" textualCharacteristicValue="Alternate.R1"/>
      </Characteristics>
    </BomItem>
    <BomItem OEMDesignNumberRef="GROUPED_PART" quantity="2" category="ELECTRICAL">
      <RefDes name="C1" packageRef="C0201" populate="true" layerRef="F.Cu"/>
      <RefDes name="C2" packageRef="C0201" populate="true" layerRef="B.Cu"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    {extra_item}
  </Bom>
</IPC-2581>"#
        )
    }

    fn resolve_selections<'a>(
        xml: &str,
        selections: &'a [Selection],
    ) -> Result<Vec<bom::ResolvedSelection<'a>>> {
        let doc = ipc2581::edit::Doc::parse(xml)?;
        resolve_selections_doc(&doc, selections)
    }

    fn selection(path: &str, refdes: Option<&str>) -> Selection {
        Selection {
            path: path.to_string(),
            refdes: refdes.map(str::to_string),
            manufacturer_id: Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap(),
            manufacturer: "Example Manufacturer".to_string(),
            mpn: "EXAMPLE-MPN".to_string(),
            distributor: Some("Example Distributor".to_string()),
            distributor_part_id: Some("EXAMPLE-SKU".to_string()),
            external_part_library: None,
            external_part_library_mpn: None,
            external_part_identifier: None,
            mpn_aliases: Vec::new(),
            digi_key: None,
            spec_refs: Vec::new(),
        }
    }

    fn patch_avl(original: &str, new_avl: &str) -> String {
        let doc = ipc2581::edit::Doc::parse(original).unwrap();
        let edit = avl_section_edit(&doc, None, new_avl.to_string()).unwrap();
        doc.apply(vec![edit]).unwrap()
    }

    fn schema_valid_hydration_ipc() -> &'static str {
        r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="ASSEMBLY"/>
    <BomRef name="bom"/>
    <AvlRef name="avl"/>
  </Content>
  <LogisticHeader>
    <Role id="owner" roleFunction="OWNER"/>
    <Enterprise id="owner-enterprise" name="Owner" code="OWNER"/>
    <Enterprise id="LEGACY_MFR" name="New &amp; &lt;Manufacturer&gt;" code="LEGACY"/>
    <Enterprise id="diode-mfr-550e8400-e29b-41d4-a716-446655440000" name="Old Manufacturer Name" code="KEEP" address1="Preserve this address" phone="555-0100"/>
    <Enterprise id="VENDOR_7" name="Digi-Key &amp; Partners" code="SUPPLIER" email="orders@example.com"/>
    <Person name="designer" enterpriseRef="owner-enterprise" roleRef="owner"/>
  </LogisticHeader>
  <HistoryRecord number="1" origination="2026-08-25T00:00:00Z" software="test" lastChange="2026-08-25T00:00:00Z">
    <FileRevision fileRevisionId="1" comment="fixture">
      <SoftwarePackage name="test" vendor="test" revision="1">
        <Certification certificationStatus="SELFTEST"/>
      </SoftwarePackage>
    </FileRevision>
  </HistoryRecord>
  <Bom name="bom">
    <BomHeader assembly="test" revision="1"/>
    <BomItem OEMDesignNumberRef="EXISTING_PART" quantity="1" category="ELECTRICAL">
      <Characteristics category="ELECTRICAL">
        <Textual definitionSource="pcb" textualCharacteristicName="Path" textualCharacteristicValue="Power.R1"/>
        <Textual definitionSource="urn:diode:ipc2581:digikey-avl:v1" textualCharacteristicName="AvlMoistureSensitivity" textualCharacteristicValue="48_HOURS:MPN&lt;&amp;&quot;"/>
        <Textual definitionSource="other" textualCharacteristicName="SelectedSupplierPartNumber" textualCharacteristicValue="preserve-me"/>
        <Textual definitionSource="urn:diode:ipc2581:offer:v1" textualCharacteristicName="SelectedSupplierEnterpriseRef" textualCharacteristicValue="OLD_VENDOR"/>
        <Textual definitionSource="urn:diode:ipc2581:offer:v1" textualCharacteristicName="SelectedSupplierEnterpriseRef" textualCharacteristicValue="DUPLICATE_VENDOR"/>
        <Textual definitionSource="urn:diode:ipc2581:offer:v1" textualCharacteristicName="SelectedSupplierPartNumber" textualCharacteristicValue="OLD-SKU"/>
        <Textual definitionSource="urn:diode:ipc2581:offer:v1" textualCharacteristicName="SelectedSupplierPartNumber" textualCharacteristicValue="DUPLICATE-SKU"/>
        <Textual definitionSource="urn:diode:ipc2581:part-identity:v1" textualCharacteristicName="ExternalPartIdentifier" textualCharacteristicValue="old:identifier"/>
        <Textual definitionSource="urn:diode:ipc2581:part-identity:v1" textualCharacteristicName="ExternalPartIdentifier" textualCharacteristicValue="duplicate:identifier"/>
        <Textual definitionSource="urn:diode:ipc2581:part-identity:v1" textualCharacteristicName="ManufacturerPartNumberAlias" textualCharacteristicValue="OLD-ALIAS"/>
        <Textual definitionSource="urn:diode:ipc2581:part-identity:v1" textualCharacteristicName="FutureIdentityField" textualCharacteristicValue="preserve-identity-extension"/>
      </Characteristics>
    </BomItem>
    <BomItem OEMDesignNumberRef="NEW_PART" quantity="1" category="ELECTRICAL">
      <Characteristics category="ELECTRICAL">
        <Textual definitionSource="pcb" textualCharacteristicName="Path" textualCharacteristicValue="Power.C1"/>
      </Characteristics>
    </BomItem>
  </Bom>
  <Ecad name="assembly">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Step name="board">
        <Datum x="0" y="0"/>
      </Step>
    </CadData>
  </Ecad>
  <Avl name="avl">
    <AvlHeader title="Test" source="test" author="test" datetime="2026-08-25T00:00:00Z" version="1"/>
    <AvlItem OEMDesignNumber="EXISTING_PART">
      <AvlVmpn evplVendor="Legacy Library" evplMpn="LEGACY-EXTERNAL-MPN" qualified="true">
        <AvlMpn name="LEGACY-MPN" rank="7" moistureSensitivity="72_HOURS" other="preserve-me"/>
        <AvlVendor enterpriseRef="LEGACY_MFR"/>
      </AvlVmpn>
      <AvlVmpn evplVendor="Old Library" evplMpn="OLD-EXTERNAL-MPN" qualified="true" chosen="true">
        <AvlMpn name="MPN&lt;&amp;&quot;" moistureSensitivity="48_HOURS"/>
        <AvlVendor enterpriseRef="diode-mfr-550e8400-e29b-41d4-a716-446655440000"/>
      </AvlVmpn>
    </AvlItem>
  </Avl>
</IPC-2581>"#
    }

    fn assert_hydrated_output(xml: &str) {
        ipc2581::Ipc2581::validate(xml).unwrap();
        let doc = ipc2581::edit::Doc::parse(xml).unwrap();

        let existing_manufacturer = unique_node_by_attr(
            &doc,
            "Enterprise",
            "id",
            "diode-mfr-550e8400-e29b-41d4-a716-446655440000",
        )
        .unwrap();
        assert_eq!(
            doc.attr(existing_manufacturer, "name"),
            Some("New & <Manufacturer>")
        );
        assert_eq!(doc.attr(existing_manufacturer, "code"), Some("KEEP"));
        assert_eq!(
            doc.attr(existing_manufacturer, "address1"),
            Some("Preserve this address")
        );
        assert_eq!(doc.attr(existing_manufacturer, "phone"), Some("555-0100"));
        for id in ["diode-mfr-aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee", "VENDOR_8"] {
            let enterprise = unique_node_by_attr(&doc, "Enterprise", "id", id).unwrap();
            assert_eq!(doc.attr(enterprise, "code"), Some("NONE"));
        }

        for id in [
            "diode-mfr-550e8400-e29b-41d4-a716-446655440000",
            "diode-mfr-aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
            "VENDOR_7",
            "VENDOR_8",
        ] {
            assert_eq!(xml.matches(&format!("id=\"{id}\"")).count(), 1);
        }
        let diode_textuals = doc
            .find_all("Textual")
            .into_iter()
            .filter(|&node| doc.attr(node, "definitionSource") == Some(OFFER_DEFINITION_SOURCE))
            .collect::<Vec<_>>();
        assert_eq!(diode_textuals.len(), 4);
        for value in ["VENDOR_7", "SKU<&\"", "VENDOR_8", "NEW-SKU"] {
            assert_eq!(
                diode_textuals
                    .iter()
                    .filter(|&&node| doc.attr(node, "textualCharacteristicValue") == Some(value))
                    .count(),
                1
            );
        }
        assert!(xml.contains("definitionSource=\"other\""));
        assert!(xml.contains("LEGACY-MPN"));
        assert!(xml.contains("rank=\"7\""));
        assert!(xml.contains("other=\"preserve-me\""));
        assert!(xml.contains("evplVendor=\"Legacy Library\""));
        assert!(xml.contains("evplMpn=\"LEGACY-EXTERNAL-MPN\""));
        assert!(xml.contains("enterpriseRef=\"diode-mfr-550e8400-e29b-41d4-a716-446655440000\""));

        let selected_vmpn = doc
            .find_all("AvlVmpn")
            .into_iter()
            .find(|&vmpn| {
                doc.child(vmpn, "AvlMpn")
                    .is_some_and(|mpn| doc.attr(mpn, "name") == Some("MPN<&\""))
            })
            .unwrap();
        assert_eq!(doc.attr(selected_vmpn, "evplVendor"), Some("Cofactr & Co"));
        assert_eq!(doc.attr(selected_vmpn, "evplMpn"), Some("COFACTR-MPN<&\""));
        assert_eq!(doc.attr(selected_vmpn, "chosen"), Some("true"));
        assert_eq!(
            doc.attr(
                doc.child(selected_vmpn, "AvlMpn").unwrap(),
                "moistureSensitivity"
            ),
            Some("168_HOURS")
        );
        let digikey_textuals: Vec<_> = doc
            .find_all("Textual")
            .into_iter()
            .filter(|&node| doc.attr(node, "definitionSource") == Some(DIGIKEY_DEFINITION_SOURCE))
            .map(|node| {
                (
                    doc.attr(node, "textualCharacteristicName").unwrap(),
                    doc.attr(node, "textualCharacteristicValue").unwrap(),
                )
            })
            .collect();
        assert_eq!(digikey_textuals, [("SelectedPackaging", "Tape & Reel")]);
        let existing_avl_item =
            unique_node_by_attr(&doc, "AvlItem", "OEMDesignNumber", "EXISTING_PART").unwrap();
        assert_eq!(
            doc.children(existing_avl_item)
                .into_iter()
                .filter(|&node| {
                    doc.name(node) == "AvlVmpn" && doc.attr(node, "chosen") == Some("true")
                })
                .count(),
            1
        );
        assert!(doc.find_all("AvlMpn").into_iter().all(|node| {
            !matches!(
                doc.attr(node, "name"),
                Some("MPN-ALIAS<&\"" | "Second-Alias")
            )
        }));

        let identity_textuals = doc
            .find_all("Textual")
            .into_iter()
            .filter(|&node| {
                doc.attr(node, "definitionSource") == Some(PART_IDENTITY_DEFINITION_SOURCE)
            })
            .collect::<Vec<_>>();
        for (name, value) in [
            (EXTERNAL_PART_IDENTIFIER, "cofactr:CPID<&\""),
            (MANUFACTURER_PART_NUMBER_ALIAS, "MPN-ALIAS<&\""),
            (MANUFACTURER_PART_NUMBER_ALIAS, "Second-Alias"),
            ("FutureIdentityField", "preserve-identity-extension"),
        ] {
            assert_eq!(
                identity_textuals
                    .iter()
                    .filter(|&&node| {
                        doc.attr(node, "textualCharacteristicName") == Some(name)
                            && doc.attr(node, "textualCharacteristicValue") == Some(value)
                    })
                    .count(),
                1
            );
        }
        assert_eq!(identity_textuals.len(), 4);
    }

    #[test]
    fn test_patch_or_add_avl_when_missing() {
        let original = r#"<?xml version="1.0"?>
<IPC-2581>
  <Content/>
</IPC-2581>"#;

        let new_avl = "  <Avl name=\"Test\">\n  </Avl>\n";

        let result = patch_avl(original, new_avl);

        assert!(result.contains("<Avl name=\"Test\">"));
        assert!(result.contains("</Avl>"));
        assert!(result.contains("</IPC-2581>"));
    }

    #[test]
    fn selection_path_remains_authoritative() {
        let ipc = parse_selection_test_ipc("");
        let selections = [selection("Power.R1", Some("C1"))];

        let resolved = resolve_selections(&ipc, &selections).unwrap();

        assert_eq!(resolved[0].oem_design_number, "PATH_PART");
        assert!(!resolved[0].used_refdes_fallback);
    }

    #[test]
    fn selection_falls_back_to_refdes_for_grouped_bom_item() {
        let ipc = parse_selection_test_ipc("");
        let selections = [selection("kicad::C2", Some("C2"))];

        let resolved = resolve_selections(&ipc, &selections).unwrap();

        assert_eq!(resolved[0].oem_design_number, "GROUPED_PART");
        assert!(resolved[0].used_refdes_fallback);
    }

    #[test]
    fn selection_rejects_ambiguous_refdes_fallback() {
        let ipc = parse_selection_test_ipc(
            r#"<BomItem OEMDesignNumberRef="OTHER_PART" quantity="1" category="ELECTRICAL">
      <RefDes name="C2" packageRef="C0201" populate="true" layerRef="F.Cu"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>"#,
        );
        let selections = [selection("kicad::C2", Some("C2"))];

        let error = resolve_selections(&ipc, &selections).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Selection fallback RefDes is ambiguous: C2"
        );
    }

    #[test]
    fn selection_schema_validates_identity_metadata() {
        let selections = parse_selections(
            r#"[{"path":"Power.R1","manufacturerId":"550E8400E29B41D4A716446655440000","manufacturer":"Example","mpn":"MPN","externalPartLibrary":"Cofactr","externalPartLibraryMpn":"LIBRARY-MPN","externalPartIdentifier":"cofactr:123","mpnAliases":["MPN-ALIAS","Second-Alias"]}]"#,
        )
        .unwrap();

        assert_eq!(
            selections[0].manufacturer_id.to_string(),
            "550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(selections[0].mpn_aliases, ["MPN-ALIAS", "Second-Alias"]);

        for invalid in [
            r#"[{"path":"Power.R1","manufacturerId":"not-a-uuid","manufacturer":"Example","mpn":"MPN"}]"#,
            r#"[{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Example","mpn":"MPN","distributor":"Digi-Key"}]"#,
            r#"[{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Example","mpn":"MPN","externalPartLibrary":"Cofactr"}]"#,
            r#"[{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Example","mpn":"MPN","externalPartLibraryMpn":"LIBRARY-MPN"}]"#,
            r#"[{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Example","mpn":"MPN","externalPartIdentifier":"cofactr:123"}]"#,
            r#"[{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Example","mpn":"MPN","externalPartLibrary":"","externalPartLibraryMpn":"LIBRARY-MPN"}]"#,
            r#"[{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Example","mpn":"MPN","externalPartLibrary":" Cofactr","externalPartLibraryMpn":"LIBRARY-MPN"}]"#,
            r#"[{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Example","mpn":"MPN","mpnAliases":[""]}]"#,
            r#"[{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Example","mpn":"MPN","mpnAliases":[" ALIAS"]}]"#,
            r#"[{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Example","mpn":"MPN","mpnAliases":["ALIAS","alias"]}]"#,
            r#"[{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Example","mpn":"MPN","mpnAliases":["mpn"]}]"#,
            r#"[{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Example","mpn":"MPN","unknownIdentity":"value"}]"#,
        ] {
            assert!(parse_selections(invalid).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn selections_deduplicate_or_reject_after_resolving_to_one_oem_item() {
        let ipc = parse_selection_test_ipc("");
        let mut selections = [
            selection("Power.R1", Some("R1")),
            selection("Alternate.R1", Some("R1")),
        ];
        selections[0].spec_refs.push("LOT:A".into());
        selections[1]
            .spec_refs
            .extend(["LOT:A".into(), "LOT:B".into()]);

        let resolved = resolve_selections(&ipc, &selections).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].oem_design_number, "PATH_PART");

        assert_eq!(resolved[0].spec_refs, BTreeSet::from(["LOT:A", "LOT:B"]));
        selections[1].mpn = "DIFFERENT-MPN".to_string();
        assert!(resolve_selections(&ipc, &selections).is_err());
        selections[1].mpn = selections[0].mpn.clone();
        selections[1].external_part_identifier = Some("different:identity".to_string());
        assert!(resolve_selections(&ipc, &selections).is_err());
    }

    #[test]
    fn hydration_preserves_provenance_and_is_idempotent_and_schema_valid() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("input.xml");
        let selections = temp.path().join("selections.json");
        let first_output = temp.path().join("first.xml");
        let second_output = temp.path().join("second.xml");
        let cleared_output = temp.path().join("cleared.xml");

        let input_xml = super::super::provenance_edit::set_provenance(schema_valid_hydration_ipc(),
            &serde_json::from_value(serde_json::json!({"changedBy":"designer", "additionalSpecs":[{"name":"LOT:A", "properties":{"supplier":"A&B"}},{"name":"LOT:ACME:123", "properties":{"supplier":"ACME"}}]})).unwrap()).unwrap();
        ipc2581::Ipc2581::validate(&input_xml).unwrap();
        std::fs::write(&input, input_xml).unwrap();
        std::fs::write(&selections, r#"[{"path":"Power.C1","manufacturerId":"AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE","manufacturer":"ACME","mpn":"123","specRefs":["LOT:ACME:123"]}]"#).unwrap();
        let err = execute_selections(&input, &selections, &first_output).unwrap_err();
        assert!(
            format!("{err:#}").contains(r#"Invalid SpecRef id: "LOT:ACME:123""#),
            "{err:#}"
        );
        assert!(!first_output.exists());
        std::fs::write(
            &selections,
            r#"[
  {"path":"Power.R1","manufacturerId":"550E8400E29B41D4A716446655440000","manufacturer":"New & <Manufacturer>","mpn":"MPN<&\"","distributor":"Digi-Key & Partners","distributorPartId":"SKU<&\"","externalPartLibrary":"Cofactr & Co","externalPartLibraryMpn":"COFACTR-MPN<&\"","externalPartIdentifier":"cofactr:CPID<&\"","mpnAliases":["MPN-ALIAS<&\"","Second-Alias"],"digiKey":{"characteristics":[["SelectedPackaging","Tape & Reel"]],"moistureSensitivity":"168_HOURS"}},
  {"path":"Power.C1","manufacturerId":"AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE","manufacturer":"New Manufacturer","mpn":"NEW-MPN","distributor":"New Distributor","distributorPartId":"NEW-SKU","specRefs":["LOT:A"]}
]"#,
        )
        .unwrap();

        execute_selections(&input, &selections, &first_output).unwrap();
        let first_xml = std::fs::read_to_string(&first_output).unwrap();
        assert_hydrated_output(&first_xml);
        assert!(!first_xml.contains(DIGIKEY_AVL_DEFINITION_SOURCE));
        assert!(first_xml.contains("New &amp; &lt;Manufacturer&gt;"));
        assert!(first_xml.contains("MPN&lt;&amp;&quot;"));
        assert!(first_xml.contains("SKU&lt;&amp;&quot;"));

        execute_selections(&first_output, &selections, &second_output).unwrap();
        let second_xml = std::fs::read_to_string(&second_output).unwrap();
        assert_hydrated_output(&second_xml);
        assert_eq!(second_xml.matches(r#"<Spec name="LOT:A""#).count(), 1);
        let doc = ipc2581::edit::Doc::parse(&second_xml).unwrap();
        let item = unique_node_by_attr(&doc, "BomItem", "OEMDesignNumberRef", "NEW_PART").unwrap();
        assert_eq!(
            doc.children(item)
                .into_iter()
                .filter(|&node| doc.name(node) == "SpecRef")
                .map(|node| doc.attr(node, "id"))
                .collect::<Vec<_>>(),
            [Some("LOT:A")]
        );

        std::fs::write(
            &selections,
            r#"[{"path":"Power.R1","manufacturerId":"550E8400E29B41D4A716446655440000","manufacturer":"New & <Manufacturer>","mpn":"MPN<&\"","distributor":"Digi-Key & Partners","distributorPartId":"SKU<&\""}]"#,
        )
        .unwrap();
        execute_selections(&second_output, &selections, &cleared_output).unwrap();
        let cleared_xml = std::fs::read_to_string(&cleared_output).unwrap();
        ipc2581::Ipc2581::validate(&cleared_xml).unwrap();
        let cleared_doc = ipc2581::edit::Doc::parse(&cleared_xml).unwrap();
        let selected_vmpn = cleared_doc
            .find_all("AvlVmpn")
            .into_iter()
            .find(|&vmpn| {
                cleared_doc
                    .child(vmpn, "AvlMpn")
                    .is_some_and(|mpn| cleared_doc.attr(mpn, "name") == Some("MPN<&\""))
            })
            .unwrap();
        assert_eq!(cleared_doc.attr(selected_vmpn, "evplVendor"), None);
        assert_eq!(cleared_doc.attr(selected_vmpn, "evplMpn"), None);
        assert_eq!(
            cleared_doc.attr(
                cleared_doc.child(selected_vmpn, "AvlMpn").unwrap(),
                "moistureSensitivity"
            ),
            None
        );
        let authored_mpn =
            unique_node_by_attr(&cleared_doc, "AvlMpn", "name", "LEGACY-MPN").unwrap();
        assert_eq!(
            cleared_doc.attr(authored_mpn, "moistureSensitivity"),
            Some("72_HOURS")
        );
        assert!(cleared_doc.find_all("Textual").into_iter().all(|node| {
            cleared_doc.attr(node, "definitionSource") != Some(DIGIKEY_DEFINITION_SOURCE)
        }));
        assert!(!cleared_xml.contains(DIGIKEY_FLOOR_LIFE_PREFIX));
        let identity_textuals = cleared_doc
            .find_all("Textual")
            .into_iter()
            .filter(|&node| {
                cleared_doc.attr(node, "definitionSource") == Some(PART_IDENTITY_DEFINITION_SOURCE)
            })
            .collect::<Vec<_>>();
        assert_eq!(identity_textuals.len(), 1);
        assert_eq!(
            cleared_doc.attr(identity_textuals[0], "textualCharacteristicName"),
            Some("FutureIdentityField")
        );

        // A different floor life on the same MPN is not the value pcb wrote.
        let amended = second_xml.replace(
            "moistureSensitivity=\"168_HOURS\"",
            "moistureSensitivity=\"24_HOURS\"",
        );
        std::fs::write(&input, amended).unwrap();
        execute_selections(&input, &selections, &cleared_output).unwrap();
        let cleared_xml = std::fs::read_to_string(&cleared_output).unwrap();
        let cleared_doc = ipc2581::edit::Doc::parse(&cleared_xml).unwrap();
        let selected_mpn = unique_node_by_attr(&cleared_doc, "AvlMpn", "name", "MPN<&\"").unwrap();
        assert_eq!(
            cleared_doc.attr(selected_mpn, "moistureSensitivity"),
            Some("24_HOURS")
        );

        // The nightly wrote floor life to the first matching MPN only.
        let legacy = schema_valid_hydration_ipc().replace(
            "<AvlMpn name=\"MPN&lt;&amp;&quot;\" moistureSensitivity=\"48_HOURS\"/>",
            concat!(
                "<AvlMpn name=\"MPN&lt;&amp;&quot;\" rank=\"1\" moistureSensitivity=\"48_HOURS\"/>",
                "<AvlMpn name=\"MPN&lt;&amp;&quot;\" rank=\"2\" moistureSensitivity=\"48_HOURS\"/>"
            ),
        );
        std::fs::write(&input, legacy).unwrap();
        execute_selections(&input, &selections, &cleared_output).unwrap();
        let output = std::fs::read_to_string(&cleared_output).unwrap();
        let doc = ipc2581::edit::Doc::parse(&output).unwrap();
        let migrated = unique_node_by_attr(&doc, "AvlMpn", "rank", "1").unwrap();
        let authored = unique_node_by_attr(&doc, "AvlMpn", "rank", "2").unwrap();
        assert_eq!(doc.attr(migrated, "moistureSensitivity"), None);
        assert_eq!(doc.attr(authored, "moistureSensitivity"), Some("48_HOURS"));
        assert!(!output.contains(DIGIKEY_AVL_DEFINITION_SOURCE));

        // If the source already uses `other`, leave it alone even if floor life is absent.
        let authored = schema_valid_hydration_ipc().replace(
            "<AvlMpn name=\"MPN&lt;&amp;&quot;\" moistureSensitivity=\"48_HOURS\"/>",
            "<AvlMpn name=\"MPN&lt;&amp;&quot;\" other=\"inspection note\"/>",
        );
        std::fs::write(&input, authored).unwrap();
        std::fs::write(
            &selections,
            r#"[{"path":"Power.R1","manufacturerId":"550E8400E29B41D4A716446655440000","manufacturer":"New & <Manufacturer>","mpn":"MPN<&\"","digiKey":{"characteristics":[["MoistureSensitivityLevel","3 (168 Hours)"]],"moistureSensitivity":"168_HOURS"}}]"#,
        )
        .unwrap();
        execute_selections(&input, &selections, &cleared_output).unwrap();
        let output = std::fs::read_to_string(&cleared_output).unwrap();
        let doc = ipc2581::edit::Doc::parse(&output).unwrap();
        let selected_mpn = unique_node_by_attr(&doc, "AvlMpn", "name", "MPN<&\"").unwrap();
        assert_eq!(doc.attr(selected_mpn, "other"), Some("inspection note"));
        assert_eq!(doc.attr(selected_mpn, "moistureSensitivity"), None);
        assert!(output.contains("textualCharacteristicValue=\"3 (168 Hours)\""));
    }
}
