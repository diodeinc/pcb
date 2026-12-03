//! Apply manufacturer, MPN, and supplier selections to IPC-2581 BOM entries.
//! Thin wrapper around [`super::hydrate`].

use std::path::Path;

use anyhow::{Context as _, Result};

use super::hydrate::{HYDRATE_SCHEMA_VERSION, HydrateManifest, execute_manifest};

pub fn execute_selections(file: &Path, selections_file: &Path, output: &Path) -> Result<()> {
    let json = std::fs::read(selections_file).context("Read selections file")?;
    let manifest = HydrateManifest {
        schema_version: HYDRATE_SCHEMA_VERSION,
        bom: Some(serde_json::from_slice(&json).context("Parse selections JSON")?),
        ..Default::default()
    };
    execute_manifest(file, &manifest, output)
}
