//! Change a document's population: the named designators are populated or
//! not, and every other designator keeps the population it was authored with.
//! Thin wrapper around [`super::hydrate`].

use anyhow::Result;

use super::hydrate::{HydrateManifest, PopulationInput, hydrate};

pub(crate) use super::hydrate::population::requested_population;

/// `xml` with `dnp` unpopulated and `populate` populated, or `None` when it
/// already is. Every other designator is left alone.
pub fn set_population(xml: &str, dnp: &[String], populate: &[String]) -> Result<Option<String>> {
    let manifest = HydrateManifest {
        population: Some(PopulationInput {
            dnp: dnp.to_vec(),
            populate: populate.to_vec(),
        }),
        ..HydrateManifest::empty()
    };
    Ok(hydrate(xml, &manifest)?.xml)
}

#[cfg(feature = "cli")]
pub fn execute(
    file: &std::path::Path,
    dnp: &[String],
    populate: &[String],
    output: &std::path::Path,
) -> Result<()> {
    let manifest = HydrateManifest {
        population: Some(PopulationInput {
            dnp: dnp.to_vec(),
            populate: populate.to_vec(),
        }),
        ..HydrateManifest::empty()
    };
    let res = super::hydrate::execute_manifest(file, &manifest, output)?;
    if res.xml.is_some() {
        eprintln!(
            "Population changed ({} DNP, {} populated) in {output:?}",
            dnp.len(),
            populate.len()
        );
    } else {
        eprintln!("Population unchanged in {output:?}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="board"/>
    <BomRef name="bom"/>
  </Content>
  <LogisticHeader>
    <Role id="Owner" roleFunction="SENDER"/>
    <Enterprise id="Diode" code="NONE"/>
    <Person name="pcb" enterpriseRef="Diode" roleRef="Owner"/>
  </LogisticHeader>
  <HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="KiCad" lastChange="2026-01-01T00:00:00Z">
    <FileRevision fileRevisionId="1" comment="" label="">
      <SoftwarePackage name="KiCad" revision="10.0.0" vendor="KiCad EDA"/>
    </FileRevision>
  </HistoryRecord>
  <Bom name="bom">
    <BomHeader assembly="board" revision="1"><StepRef name="board"/></BomHeader>
    <BomItem OEMDesignNumberRef="r" quantity="3" category="ELECTRICAL">
      <RefDes name="R1" packageRef="R0402" populate="true" layerRef="TOP"/>
      <RefDes name="R2" packageRef="R0402" populate="false" layerRef="TOP"/>
      <RefDes name="R3" packageRef="R0402" layerRef="TOP"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="u" quantity="1" category="ELECTRICAL">
      <RefDes name="U1" packageRef="QFN" populate="1" layerRef="TOP">
        <Tuning value="trim"/>
      </RefDes>
    </BomItem>
    <BomItem OEMDesignNumberRef="logo" quantity="1" category="DOCUMENT">
      <RefDes name="LOGO" packageRef="art" populate="false" layerRef="TOP"/>
    </BomItem>
  </Bom>
</IPC-2581>
"#;

    fn dnp(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn population(xml: &str) -> Vec<(String, Option<bool>)> {
        let ipc = ipc2581::Ipc2581::parse(xml).unwrap();
        ipc.bom()
            .unwrap()
            .items
            .iter()
            .flat_map(|item| item.reference_designators())
            .map(|reference| (ipc.resolve(reference.name).to_string(), reference.populate))
            .collect()
    }

    #[test]
    fn changes_named_designators_and_leaves_the_rest() {
        let edited = set_population(XML, &dnp(&["R1"]), &dnp(&["R2"]))
            .unwrap()
            .unwrap();

        assert_eq!(
            population(&edited),
            [
                ("R1".to_string(), Some(false)),
                ("R2".to_string(), Some(true)),
                ("R3".to_string(), None),
                ("U1".to_string(), Some(true)),
                ("LOGO".to_string(), Some(false)),
            ]
        );
        assert!(edited.contains(r#"<RefDes name="R3" packageRef="R0402" layerRef="TOP"/>"#));
        assert!(edited.contains(r#"change="Population changed (1 DNP, 1 populated)""#));
    }

    #[test]
    fn unchanged_population_is_left_alone() {
        assert_eq!(
            set_population(XML, &dnp(&["R2", "LOGO"]), &dnp(&["R1", "U1"])).unwrap(),
            None
        );
        assert_eq!(set_population(XML, &[], &[]).unwrap(), None);
    }

    #[test]
    fn prefixed_designators_keep_their_prefix() {
        let xml = XML
            .replace(
                r#"<RefDes name="U1""#,
                r#"<ipc:RefDes xmlns:ipc="http://webstds.ipc.org/2581" name="U1""#,
            )
            .replace("</RefDes>", "</ipc:RefDes>");
        let edited = set_population(&xml, &dnp(&["U1"]), &[]).unwrap().unwrap();

        assert!(edited.contains(
            r#"<ipc:RefDes xmlns:ipc="http://webstds.ipc.org/2581" name="U1" packageRef="QFN" populate="false" layerRef="TOP">"#
        ));
        assert!(edited.contains("</ipc:RefDes>"));
    }

    #[test]
    fn rejects_unknown_and_conflicting_designators() {
        let error = set_population(XML, &dnp(&["R10", "R1", "C2"]), &[]).unwrap_err();
        assert_eq!(error.to_string(), "Designators not in the BOM: C2, R10");

        let error = set_population(XML, &dnp(&["R1"]), &dnp(&["R1"])).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Designator R1 is listed as both DNP and populated"
        );
    }
}
