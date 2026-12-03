//! Apply manufacturer, MPN, and supplier selections to IPC-2581 BOM entries.
//! Thin wrapper around [`super::hydrate`].

use std::path::Path;

use anyhow::{Context as _, Result};

use super::hydrate::{BomSelection, HydrateManifest, execute_manifest};

pub fn execute_selections(file: &Path, selections_file: &Path, output: &Path) -> Result<()> {
    let content = std::fs::read_to_string(selections_file).context("Read selections file")?;
    let selections: Vec<BomSelection> =
        serde_json::from_str(&content).context("Parse selections JSON")?;
    let mut manifest = HydrateManifest::empty();
    manifest.bom = Some(selections);
    let result = execute_manifest(file, &manifest, output)?;
    if let Some(note) = result.notes.first() {
        eprintln!("{note} in {:?}", output);
    } else {
        eprintln!("Updated 0 BOM selections in {:?}", output);
    }
    Ok(())
}
