//! Change a document's population. Thin wrapper around [`super::hydrate`].

use anyhow::Result;

use super::hydrate::{HYDRATE_SCHEMA_VERSION, HydrateManifest, PopulationInput, hydrate};

fn manifest(dnp: &[String], populate: &[String]) -> HydrateManifest {
    HydrateManifest {
        schema_version: HYDRATE_SCHEMA_VERSION,
        population: Some(PopulationInput {
            dnp: dnp.to_vec(),
            populate: populate.to_vec(),
            strict_unknown: true,
        }),
        ..Default::default()
    }
}

pub fn set_population(xml: &str, dnp: &[String], populate: &[String]) -> Result<Option<String>> {
    Ok(hydrate(xml, &manifest(dnp, populate))?.xml)
}

#[cfg(feature = "cli")]
pub fn execute(
    file: &std::path::Path,
    dnp: &[String],
    populate: &[String],
    output: &std::path::Path,
) -> Result<()> {
    super::hydrate::execute_manifest(file, &manifest(dnp, populate), output)
}
