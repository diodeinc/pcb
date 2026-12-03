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
    use crate::accessors::IpcAccessor;

    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="board"/>
    <LayerRef name="TOP"/>
    <BomRef name="bom"/>
  </Content>
  <LogisticHeader>
    <Role id="Owner" roleFunction="SENDER"/>
    <Enterprise id="UNKNOWN" code="NONE"/>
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
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
  </Bom>
  <Ecad name="board">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Step name="board"><Datum x="0" y="0"/></Step>
    </CadData>
  </Ecad>
</IPC-2581>
"#;

    #[test]
    fn names_the_board_and_expands_its_revision() {
        let exported = XML.replace(r#"revision="1""#, r#"revision="${PCB_VERSION}""#);
        let named = name_board(&exported, "Mockingbird Feather", "v0.4.0").unwrap();
        ipc2581::validate(&named).unwrap();
        let ipc = ipc2581::Ipc2581::parse(&named).unwrap();
        let step = IpcAccessor::new(&ipc).board_step().unwrap();
        assert_eq!(ipc.resolve(step.name), "Mockingbird Feather");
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
}
