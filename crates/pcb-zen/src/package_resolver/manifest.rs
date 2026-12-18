use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use pcb_zen_core::config::{DependencySpec, ManifestPart};
use semver::Version;

use super::{ResolvedDepId, compatibility_lane, parse_lane_qualified_key};

#[derive(Debug, Clone, Default)]
pub(crate) struct ManifestRequirements {
    pub(crate) direct: BTreeMap<String, DependencySpec>,
    pub(crate) indirect: BTreeMap<ResolvedDepId, Version>,
    pub(crate) parts: Vec<ManifestPart>,
}

pub(crate) struct ManifestLoader {
    offline: bool,
    cache: BTreeMap<(String, String), ManifestRequirements>,
}

impl ManifestLoader {
    pub(crate) fn new(offline: bool) -> Self {
        Self {
            offline,
            cache: BTreeMap::new(),
        }
    }

    pub(crate) fn load(
        &mut self,
        workspace: &crate::WorkspaceInfo,
        module_path: &str,
        version: &Version,
    ) -> Result<ManifestRequirements> {
        let key = (module_path.to_string(), version.to_string());
        if let Some(loaded) = self.cache.get(&key) {
            return Ok(loaded.clone());
        }
        let vendor_toml = package_version_root(workspace.root.join("vendor"), module_path, version)
            .join("pcb.toml");
        pcb_zen_core::build_inputs::file(&vendor_toml);
        let toml_path = if vendor_toml.exists() {
            vendor_toml
        } else if self.offline {
            package_version_root(workspace.workspace_cache_dir(), module_path, version)
                .join("pcb.toml")
        } else {
            crate::resolve::ensure_package_manifest_in_cache(module_path, version)?
        };
        pcb_zen_core::build_inputs::file(&toml_path);
        let content = std::fs::read_to_string(&toml_path)
            .with_context(|| format!("Failed to read {}", toml_path.display()))?;
        let mut manifest = pcb_zen_core::config::PcbToml::parse(&content)
            .with_context(|| format!("Failed to parse {}", toml_path.display()))?;
        if pcb_zen_core::package_url::is_canonical_registry_reference(module_path) {
            manifest.canonicalize_package_references()?;
        }
        let has_indirect = toml::from_str::<toml::Value>(&content)?
            .get("dependencies")
            .and_then(|d| d.get("indirect"))
            .is_some();
        let indirect = if has_indirect {
            manifest
                .dependencies
                .indirect
                .into_iter()
                .map(|(raw_key, spec)| {
                    let dep_id = parse_lane_qualified_key(&raw_key)?;
                    let DependencySpec::Version(raw_ver) = spec else {
                        anyhow::bail!(
                            "Indirect dependency {} must be an exact version string",
                            dep_id.indirect_key()
                        );
                    };
                    let ver = pcb_zen_core::parse_relaxed_version(&raw_ver).with_context(|| {
                        format!(
                            "Indirect dependency {} has invalid version '{raw_ver}'",
                            dep_id.indirect_key()
                        )
                    })?;
                    let expected_lane = compatibility_lane(&ver);
                    anyhow::ensure!(
                        dep_id.lane == expected_lane,
                        "Indirect dependency {} resolved to lane {}, not {}",
                        dep_id.path,
                        expected_lane,
                        dep_id.lane
                    );
                    Ok((dep_id, ver))
                })
                .collect::<Result<_>>()?
        } else {
            BTreeMap::new()
        };
        let loaded = ManifestRequirements {
            direct: manifest.dependencies.direct,
            indirect,
            parts: manifest.parts,
        };
        self.cache.insert(key, loaded.clone());
        Ok(loaded)
    }
}

pub(crate) fn package_version_root(
    root: impl AsRef<Path>,
    module_path: &str,
    version: &Version,
) -> PathBuf {
    root.as_ref().join(module_path).join(version.to_string())
}
