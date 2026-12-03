//! Record a production run's provenance in the file itself.
//! Thin wrapper around [`super::hydrate`], plus [`name_board`] for release-time
//! export. Read provenance back with [`crate::accessors::IpcAccessor::provenance`].

use anyhow::{Context as _, Result, bail};
use ipc2581::edit::Doc;

use super::hydrate::{HydrateManifest, hydrate};

pub use super::hydrate::{Party, ProvenanceInput};

/// `xml` with the provenance of `input` recorded.
pub fn set_provenance(xml: &str, input: &ProvenanceInput) -> Result<String> {
    let mut manifest = HydrateManifest::empty();
    manifest.provenance = Some(input.clone());
    Ok(hydrate(xml, &manifest)?
        .xml
        .unwrap_or_else(|| xml.to_string()))
}

/// `xml` with its board step named `name`, and `revision` in place of a BOM
/// revision left as an unexpanded variable. KiCad names the board step after
/// its file, which `pcb` always calls `layout`, and writes `${PCB_VERSION}`
/// as it stands.
pub fn name_board(xml: &str, name: &str, revision: &str) -> Result<String> {
    let doc = Doc::parse(xml)?;
    let root = doc.root()?;
    let content = doc
        .child(root, "Content")
        .context("IPC-2581 has no Content")?;
    let old = doc
        .child(content, "StepRef")
        .and_then(|step| doc.attr(step, "name"))
        .context("IPC-2581 Content names no step")?;
    let steps = doc.find_all("Step");
    if old != name
        && steps
            .iter()
            .any(|&step| doc.attr(step, "name") == Some(name))
    {
        bail!("IPC-2581 already has a step named {name}");
    }
    let mut edits = Vec::new();
    if old != name {
        let references = [
            ("Step", "name"),
            ("StepRef", "name"),
            ("StepRepeat", "stepRef"),
        ];
        for (element, attr) in references {
            for node in doc.find_all(element) {
                if doc.attr(node, attr) == Some(old) {
                    edits.push(doc.set_attr(node, attr, name));
                }
            }
        }
    }
    for header in doc.find_all("BomHeader") {
        if doc
            .attr(header, "revision")
            .is_some_and(|value| value.contains("${"))
        {
            edits.push(doc.set_attr(header, "revision", revision));
        }
    }
    let xml = doc.apply(edits)?;
    ipc2581::Ipc2581::parse(&xml).context("IPC-2581 with its board named did not parse")?;
    Ok(xml)
}

#[cfg(feature = "cli")]
pub fn execute(
    file: &std::path::Path,
    provenance: &std::path::Path,
    output: &std::path::Path,
) -> Result<()> {
    let json = std::fs::read(provenance)
        .with_context(|| format!("Failed to read provenance: {provenance:?}"))?;
    let input: ProvenanceInput = serde_json::from_slice(&json)
        .with_context(|| format!("Invalid provenance JSON: {provenance:?}"))?;
    let mut manifest = HydrateManifest::empty();
    manifest.provenance = Some(input);
    super::hydrate::execute_manifest(file, &manifest, output)?;
    eprintln!("Provenance recorded in {output:?}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accessors::{IpcAccessor, Provenance};

    /// A KiCad export after `ipc edit bom`: KiCad's placeholder party, a
    /// supplier enterprise a BOM characteristic names and a manufacturer
    /// enterprise the AVL names.
    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="board"/>
    <LayerRef name="TOP"/>
    <BomRef name="bom"/>
    <AvlRef name="avl"/>
  </Content>
  <LogisticHeader>
    <Role id="Owner" roleFunction="SENDER"/>
    <Enterprise id="UNKNOWN" code="NONE"/>
    <Enterprise id="Vendor_1" name="Digi-Key" code="NONE"/>
    <Enterprise id="diode-mfr-1" name="Yageo" code="NONE"/>
    <Person name="UNKNOWN" enterpriseRef="UNKNOWN" roleRef="Owner"/>
  </LogisticHeader>
  <HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="KiCad EDA" lastChange="2026-01-01T00:00:00Z">
    <FileRevision fileRevisionId="1" comment="Initial export">
      <SoftwarePackage name="KiCad" revision="10.0.4" vendor="KiCad EDA">
        <Certification certificationStatus="SELFTEST"/>
      </SoftwarePackage>
    </FileRevision>
  </HistoryRecord>
  <Bom name="bom">
    <BomHeader assembly="board" revision="1"><StepRef name="board"/></BomHeader>
    <BomItem OEMDesignNumberRef="r" quantity="1" category="ELECTRICAL">
      <RefDes name="R1" packageRef="R0402" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL">
        <Textual definitionSource="urn:diode:ipc2581:offer:v1" textualCharacteristicName="SelectedSupplierEnterpriseRef" textualCharacteristicValue="Vendor_1"/>
      </Characteristics>
    </BomItem>
  </Bom>
  <Ecad name="board">
    <CadHeader units="MILLIMETER">
      <Spec name="mask"><General type="MATERIAL"><Property text="LPI"/></General></Spec>
    </CadHeader>
    <CadData>
      <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Step name="board"><Datum x="0" y="0"/></Step>
    </CadData>
  </Ecad>
  <Avl name="avl">
    <AvlHeader title="parts" source="pcb" author="pcb" datetime="2026-01-01T00:00:00Z" version="1"/>
    <AvlItem OEMDesignNumber="r">
      <AvlVmpn qualified="true" chosen="true"><AvlMpn name="RC0402" rank="1"/><AvlVendor enterpriseRef="diode-mfr-1"/></AvlVmpn>
    </AvlItem>
  </Avl>
</IPC-2581>
"#;

    fn input() -> ProvenanceInput {
        serde_json::from_str(include_str!("testdata/provenance.json")).unwrap()
    }

    fn provenance(xml: &str) -> Provenance {
        IpcAccessor::new(&ipc2581::Ipc2581::parse(xml).unwrap()).provenance()
    }

    fn without_history(xml: &str) -> String {
        let start = xml.find("<HistoryRecord").unwrap();
        let end = xml.find("</HistoryRecord>").unwrap();
        format!("{}{}", &xml[..start], &xml[end..])
    }

    #[test]
    fn names_the_board_and_expands_its_revision() {
        let exported = XML.replace(r#"revision="1""#, r#"revision="${PCB_VERSION}""#);
        let named = name_board(&exported, "Mockingbird Feather", "v0.4.0").unwrap();
        ipc2581::validate(&named).unwrap();
        let ipc = ipc2581::Ipc2581::parse(&named).unwrap();
        let accessor = IpcAccessor::new(&ipc);
        let step = accessor.board_step().unwrap();
        assert_eq!(ipc.resolve(step.name), "Mockingbird Feather");
        // Content and the BOM header name the step by its new name.
        assert_eq!(
            named
                .matches(r#"StepRef name="Mockingbird Feather""#)
                .count(),
            2
        );
        assert!(
            !named.contains(r#"Step name="board""#) && !named.contains(r#"StepRef name="board""#)
        );
        assert!(named.contains(r#"assembly="board" revision="v0.4.0""#));

        // A stated revision is the designer's and stays.
        let named = name_board(XML, "Porter", "v1.0.5").unwrap();
        assert!(named.contains(r#"revision="1""#));
    }

    #[test]
    fn records_provenance_that_reads_back_and_validates() {
        ipc2581::validate(XML).unwrap();
        let edited = set_provenance(XML, &input()).unwrap();
        ipc2581::validate(&edited).unwrap();

        let read = provenance(&edited);
        let json = serde_json::to_value(&read).unwrap();
        assert_eq!(read.content_role_ref, "diode-owner");
        // The placeholders go; the enterprises the BOM and AVL name stay.
        let ids = |key: &str, id: &str| -> Vec<String> {
            json[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry[id].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(ids("roles", "id"), ["diode-owner", "diode-sender"]);
        assert_eq!(
            ids("enterprises", "id"),
            ["Vendor_1", "diode-mfr-1", "acme", "diode"]
        );
        assert_eq!(ids("persons", "name"), ["Ada Lovelace", "Diode"]);
        assert_eq!(json["enterprises"][2]["stateProvince"], "MA");
        assert_eq!(json["persons"][0]["roleRef"], "diode-owner");
        assert_eq!(json["persons"][0]["enterpriseRef"], "acme");
        assert_eq!(json["persons"][0]["title"], "Hardware Lead");
        assert_eq!(json["roles"][1]["authority"], "Diode");

        assert_eq!(
            json["bom"],
            serde_json::json!({"assembly": "rover-main", "revision": "1.4.0"})
        );
        assert_eq!(json["history"]["lifecyclePhase"], "PRODUCTION");
        assert_eq!(
            json["history"]["externalConfigurationEntryPoint"],
            "https://app.diode.computer/runs/run_42"
        );
        assert_eq!(json["changes"][0]["personRef"], "Diode");
        assert_eq!(json["changes"][0]["change"], "Provenance updated");
        // The material spec is not configuration.
        assert_eq!(
            json["specs"],
            serde_json::json!([{
                "name": "Diode_Provenance",
                "properties": {
                    "commitSha": "0123abcd",
                    "orderNumber": "ORD-1001",
                    "quantity": 25,
                    "releaseVersion": "1.4.0",
                    "runId": "run_42",
                },
            }])
        );
        assert!(edited.contains(r#"<Property name="quantity" value="25"/>"#));
        assert!(edited.contains(r#"<Property name="runId" text="run_42"/>"#));

        // Again: the same document but for history, and the spec replaced whole.
        assert_eq!(
            without_history(&set_provenance(&edited, &input()).unwrap()),
            without_history(&edited)
        );
        let mut rerun = input();
        rerun
            .spec
            .as_mut()
            .unwrap()
            .properties
            .remove("orderNumber");
        let rerun = set_provenance(&edited, &rerun).unwrap();
        ipc2581::validate(&rerun).unwrap();
        let rerun = provenance(&rerun);
        assert_eq!(rerun.specs.len(), 1);
        assert!(!rerun.specs[0].properties.contains_key("orderNumber"));
        assert_eq!(rerun.changes.len(), 2);
    }

    #[test]
    fn placeholders_earlier_history_names_stay() {
        // `ipc edit population` attributed its change to KiCad's Person.
        let xml = XML.replace(
            "    </FileRevision>\n",
            "    </FileRevision>\n    <ChangeRec datetime=\"2026-01-02T00:00:00Z\" personRef=\"UNKNOWN\" application=\"pcb\" change=\"Population changed\"/>\n",
        );
        let edited = set_provenance(&xml, &input()).unwrap();
        ipc2581::validate(&edited).unwrap();

        let read = provenance(&edited);
        assert_eq!(read.content_role_ref, "diode-owner");
        assert!(read.roles.iter().any(|role| role.id == "Owner"));
        assert!(read.enterprises.iter().any(|e| e.id == "UNKNOWN"));
        assert!(read.persons.iter().any(|p| p.details.name == "UNKNOWN"));
    }

    #[test]
    fn upserts_keep_public_keys_and_new_histories_keep_their_author() {
        // The input reassigns this Person, so the placeholders it named go.
        let person =
            r#"<Person name="Diode" enterpriseRef="UNKNOWN" roleRef="Owner" publicKey="YWJj"/>"#;
        let start = XML.find("<HistoryRecord").unwrap();
        let end = XML.find("</HistoryRecord>").unwrap() + "</HistoryRecord>".len();
        let xml = format!(
            r#"{}<HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="KiCad EDA" lastChange="2026-01-01T00:00:00Z"/>{}"#,
            &XML[..start],
            &XML[end..]
        )
        .replace(r#"<Person name="UNKNOWN" enterpriseRef="UNKNOWN" roleRef="Owner"/>"#, person);
        let edited = set_provenance(&xml, &input()).unwrap();
        ipc2581::validate(&edited).unwrap();

        assert!(edited.contains(r#"<Person name="Diode" enterpriseRef="diode" email="support@diode.computer" roleRef="diode-sender" publicKey="YWJj"/>"#));
        let read = provenance(&edited);
        assert!(!read.roles.iter().any(|role| role.id == "Owner"));
        assert!(!read.enterprises.iter().any(|e| e.id == "UNKNOWN"));
        assert_eq!(read.changes.len(), 1);
        assert_eq!(read.changes[0].person_ref, "Diode");
    }

    #[test]
    fn rejects_provenance_the_schema_or_document_cannot_hold() {
        let mut input = input();
        input.parties[0].role.role_function = "FOUNDER".into();
        let error = set_provenance(XML, &input).unwrap_err().to_string();
        assert_eq!(
            error,
            r#"roleFunction "FOUNDER" is not an IPC-2581C roleFunctionType"#
        );

        let mut input = self::input();
        input.changed_by = "Nobody".into();
        let error = set_provenance(XML, &input).unwrap_err().to_string();
        assert_eq!(error, "changedBy names no Person: Nobody");
    }
}
