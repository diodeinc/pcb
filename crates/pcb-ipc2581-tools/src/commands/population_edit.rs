//! Change a document's population: the named designators are populated or
//! not, and every other designator keeps the population it was authored with.
//! Thin wrapper around [`super::hydrate`].

use anyhow::Result;

use super::hydrate::{HydrateManifest, PopulationInput, hydrate};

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
