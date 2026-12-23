use anyhow::{Context, Result};
use globset::{Glob, GlobSetBuilder};
use ignore::WalkBuilder;
use pcb_zen_core::config::ManifestPart;
use pcb_zen_core::resolution::{FrozenResolutionMap, ResolutionResult};
use semver::Version;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use tracing::instrument;

use crate::cache_index::{cache_base, ensure_source_repo};
use crate::git;
use crate::workspace::WorkspaceInfo;

const MANIFEST: &str = "pcb.toml";

pub struct VendorResult {
    pub package_count: usize,
    pub pruned_count: usize,
    pub vendor_dir: PathBuf,
}

pub struct VendorCopy {
    pub src: PathBuf,
    pub dst: PathBuf,
}

pub struct VendorPlan {
    pub vendor_dir: PathBuf,
    pub copies: Vec<VendorCopy>,
    pub prunes: Vec<PathBuf>,
}

impl VendorPlan {
    pub fn is_empty(&self) -> bool {
        self.copies.is_empty() && self.prunes.is_empty()
    }

    pub fn apply(&self) -> Result<VendorResult> {
        for copy in &self.copies {
            copy_package_files(&copy.src, &copy.dst)?;
        }
        for root in &self.prunes {
            log::debug!("Pruning stale vendor path: {}", root.display());
            fs::remove_dir_all(root)?;
            remove_empty_ancestors_until(&self.vendor_dir, root)?;
        }
        Ok(VendorResult {
            package_count: self.copies.len(),
            pruned_count: self.prunes.len(),
            vendor_dir: self.vendor_dir.clone(),
        })
    }
}

/// Vendor dependencies matching workspace.vendor and `additional_patterns`.
#[instrument(name = "vendor_deps", skip_all)]
pub fn vendor_deps(
    resolution: &ResolutionResult,
    additional_patterns: &[String],
    target_vendor_dir: Option<&Path>,
    prune: bool,
) -> Result<VendorResult> {
    let package_roots: BTreeSet<_> = resolution
        .remote_package_versions()
        .into_iter()
        .flat_map(|(path, versions)| versions.into_iter().map(move |v| (path.clone(), v)))
        .collect();
    vendor_package_roots(
        &resolution.workspace_info,
        &package_roots,
        additional_patterns,
        target_vendor_dir,
        prune,
    )
}

#[instrument(name = "vendor_package_roots", skip_all)]
pub fn vendor_package_roots(
    workspace_info: &WorkspaceInfo,
    package_roots: &BTreeSet<(String, String)>,
    additional_patterns: &[String],
    target_vendor_dir: Option<&Path>,
    prune: bool,
) -> Result<VendorResult> {
    plan_vendor_package_roots(
        workspace_info,
        package_roots,
        additional_patterns,
        target_vendor_dir,
        prune,
    )?
    .apply()
}

#[instrument(name = "plan_vendor_package_roots", skip_all)]
pub fn plan_vendor_package_roots(
    workspace_info: &WorkspaceInfo,
    package_roots: &BTreeSet<(String, String)>,
    additional_patterns: &[String],
    target_vendor_dir: Option<&Path>,
    prune: bool,
) -> Result<VendorPlan> {
    let vendor_dir = target_vendor_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_info.root.join("vendor"));

    let mut patterns: Vec<&str> = workspace_info
        .config
        .as_ref()
        .and_then(|c| c.workspace.as_ref())
        .map(|w| w.vendor.iter().map(String::as_str).collect())
        .unwrap_or_default();
    patterns.extend(additional_patterns.iter().map(String::as_str));

    if patterns.is_empty() {
        log::debug!("No vendor patterns configured, skipping vendoring");
        return Ok(VendorPlan {
            vendor_dir,
            copies: Vec::new(),
            prunes: Vec::new(),
        });
    }

    let mut builder = GlobSetBuilder::new();
    for pattern in &patterns {
        builder.add(Glob::new(pattern)?);
    }
    let glob_set = builder.build()?;

    let workspace_vendor = workspace_info.root.join("vendor");
    let mut desired_roots = HashSet::new();
    let mut copies = Vec::new();
    for (path, version) in package_roots {
        if !glob_set.is_match(path) {
            continue;
        }
        desired_roots.insert(PathBuf::from(path).join(version));
        let dst = vendor_dir.join(path).join(version);
        if dst.exists() {
            continue;
        }
        let src = [&workspace_vendor, &workspace_info.cache_dir]
            .into_iter()
            .map(|base| base.join(path).join(version))
            .find(|p| p.exists());
        if let Some(src) = src {
            copies.push(VendorCopy { src, dst });
        }
    }

    let prunes = if prune {
        collect_stale_vendor_roots(&vendor_dir, &desired_roots)?
    } else {
        Vec::new()
    };
    Ok(VendorPlan {
        vendor_dir,
        copies,
        prunes,
    })
}

fn copy_package_files(src: &Path, dst: &Path) -> Result<()> {
    let src_root = src.to_path_buf();
    let walker = WalkBuilder::new(src)
        .standard_filters(false)
        .hidden(true)
        .filter_entry(move |e| {
            e.path() == src_root
                || !e.file_type().is_some_and(|ft| ft.is_dir())
                || !e.path().join(MANIFEST).is_file()
        })
        .build();
    for entry in walker {
        let entry = entry?;
        if !entry.file_type().is_some_and(|ft| ft.is_file()) || entry.file_name() == "pcb.sum" {
            continue;
        }
        let dst_path = dst.join(entry.path().strip_prefix(src)?);
        fs::create_dir_all(dst_path.parent().unwrap())?;
        fs::copy(entry.path(), &dst_path)?;
    }
    Ok(())
}

fn remove_empty_ancestors_until(base: &Path, removed_root: &Path) -> Result<()> {
    let mut current = removed_root.parent();
    while let Some(dir) = current
        && dir.starts_with(base)
        && dir != base
    {
        if dir.read_dir()?.next().is_some() {
            break;
        }
        fs::remove_dir(dir)?;
        current = dir.parent();
    }
    Ok(())
}

/// Recursively copy a directory, skipping hidden, git-ignored and symlinked entries.
pub fn copy_dir_all(src: &Path, dst: &Path, excluded_roots: &HashSet<PathBuf>) -> Result<()> {
    let excluded = excluded_roots.clone();
    let walker = WalkBuilder::new(src)
        .filter_entry(move |e| !excluded.contains(e.path()))
        .build();
    for entry in walker {
        let entry = entry?;
        let dst_path = dst.join(entry.path().strip_prefix(src)?);
        match entry.file_type() {
            Some(ft) if ft.is_dir() => fs::create_dir_all(&dst_path)?,
            Some(ft) if ft.is_file() => {
                fs::copy(entry.path(), &dst_path)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn collect_stale_vendor_roots(
    vendor_dir: &Path,
    desired_roots: &HashSet<PathBuf>,
) -> Result<Vec<PathBuf>> {
    if !vendor_dir.exists() {
        return Ok(Vec::new());
    }
    let mut ancestors = HashSet::new();
    for root in desired_roots {
        let mut ancestor = PathBuf::new();
        for component in root.components() {
            ancestors.insert(ancestor.clone());
            ancestor.push(component);
        }
    }
    let mut stale_roots = Vec::new();
    collect_stale_dir(
        vendor_dir,
        Path::new(""),
        desired_roots,
        &ancestors,
        &mut stale_roots,
    )?;
    Ok(stale_roots)
}

fn collect_stale_dir(
    base: &Path,
    rel: &Path,
    desired_roots: &HashSet<PathBuf>,
    ancestors: &HashSet<PathBuf>,
    stale_roots: &mut Vec<PathBuf>,
) -> Result<()> {
    let mut entries = fs::read_dir(base.join(rel))?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let child_rel = rel.join(entry.file_name());
        if desired_roots.contains(&child_rel) {
            continue;
        } else if ancestors.contains(&child_rel) {
            collect_stale_dir(base, &child_rel, desired_roots, ancestors, stale_roots)?;
        } else {
            stale_roots.push(entry.path());
        }
    }
    Ok(())
}

pub fn ensure_package_manifest_in_cache(module_path: &str, version: &Version) -> Result<PathBuf> {
    ensure_packages_in_cache([(module_path, version)])?;
    Ok(package_cache_dir(module_path, version).join(MANIFEST))
}

/// Materialize package versions into the shared cache.
pub fn ensure_packages_in_cache<'a>(
    packages: impl IntoIterator<Item = (&'a str, &'a Version)>,
) -> Result<()> {
    let uncached: BTreeSet<_> = packages
        .into_iter()
        .filter(|(p, v)| !package_cache_dir(p, v).join(MANIFEST).exists())
        .collect();
    let mut treeishes_by_repo = BTreeMap::<String, Vec<String>>::new();
    for &(module_path, version) in &uncached {
        let (repo_url, subpath) = git::split_repo_and_subpath(module_path)?;
        let ref_spec = package_ref(&subpath, &version.to_string());
        treeishes_by_repo
            .entry(repo_url)
            .or_default()
            .push(format!("{ref_spec}:{subpath}"));
    }
    for (repo_url, treeishes) in &treeishes_by_repo {
        let source_dir = ensure_source_repo(repo_url)?;
        git::fetch_missing_blobs(&source_dir, treeishes)
            .with_context(|| format!("Failed to fetch package contents from {repo_url}"))?;
    }
    uncached.into_iter().try_for_each(|(module_path, version)| {
        archive_package_to_cache(module_path, version)
            .with_context(|| format!("Failed to materialize {module_path}@{version}"))
    })
}

fn package_cache_dir(module_path: &str, version: &Version) -> PathBuf {
    cache_base().join(module_path).join(version.to_string())
}

/// Build the symbol -> parts mapping from all manifests in scope.
pub fn build_frozen_symbol_parts(
    package_roots: &BTreeMap<String, PathBuf>,
    resolution: &FrozenResolutionMap,
) -> Result<HashMap<String, Vec<ManifestPart>>> {
    let mut result: HashMap<String, Vec<ManifestPart>> = HashMap::new();
    for (pkg_root, package) in &resolution.packages {
        for part in &package.parts {
            let abs_symbol = pkg_root.join(&part.symbol);
            if let Some(uri) = pcb_sch::format_package_uri(&abs_symbol, package_roots) {
                result.entry(uri).or_default().push(part.clone());
            } else {
                log::warn!(
                    "Could not resolve symbol path '{}' in {} to a package URI",
                    part.symbol,
                    pkg_root.display()
                );
            }
        }
    }
    Ok(result)
}

fn populate_cache(cache_dir: &Path, fetch: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    if cache_dir.join(MANIFEST).exists() {
        return Ok(());
    }
    let _lock = git::lock_dir(cache_dir)?;
    if cache_dir.join(MANIFEST).exists() {
        return Ok(());
    }
    let staging = tempfile::Builder::new()
        .prefix(".partial-")
        .tempdir_in(cache_dir.parent().context("cache dir has no parent")?)?;
    fetch(staging.path())?;
    let _ = fs::remove_dir_all(cache_dir);
    fs::rename(staging.path(), cache_dir)?;
    Ok(())
}

fn archive_package_to_cache(module_path: &str, version: &Version) -> Result<()> {
    let (repo_url, subpath) = git::split_repo_and_subpath(module_path)?;
    let ref_spec = package_ref(&subpath, &version.to_string());
    populate_cache(&package_cache_dir(module_path, version), |dest| {
        let source_dir = ensure_source_repo(&repo_url)?;
        git::ensure_rev_in_source_repo(&source_dir, &ref_spec)?;
        git::archive_to_dir(&source_dir, &format!("{ref_spec}:{subpath}"), dest)
    })
    .with_context(|| format!("Failed to fetch {module_path} via git archive"))
}

fn package_ref(subpath: &str, version_str: &str) -> String {
    if version_str.contains("-0.") {
        return version_str.rsplit('-').next().unwrap().to_string();
    }
    if subpath.is_empty() {
        format!("v{version_str}")
    } else {
        format!("{subpath}/v{version_str}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::WorkspacePackage;
    use pcb_zen_core::config::PcbToml;
    use pcb_zen_core::resolution::build_package_roots;
    use tempfile::TempDir;

    fn workspace_with_root_config(config: PcbToml) -> WorkspaceInfo {
        let mut packages = BTreeMap::new();
        packages.insert(
            "workspace".to_string(),
            WorkspacePackage {
                rel_path: PathBuf::new(),
                config: config.clone(),
                version: None,
                published_at: None,
                preferred: false,
                dirty: false,
                entrypoints: Vec::new(),
                symbol_files: Vec::new(),
            },
        );

        WorkspaceInfo {
            root: PathBuf::from("/workspace"),
            cache_dir: PathBuf::new(),
            config: Some(config),
            packages,
            outside_packages: BTreeMap::new(),
            errors: vec![],
        }
    }

    #[test]
    fn failed_cache_fetch_leaves_no_marker() -> Result<()> {
        let temp = TempDir::new()?;
        let dir = temp.path().join("pkg").join("1.0.0");
        let result = populate_cache(&dir, |dest| {
            fs::write(dest.join("pcb.toml"), "")?;
            anyhow::bail!("interrupted")
        });
        assert!(result.is_err());
        assert!(!dir.join("pcb.toml").exists());

        populate_cache(&dir, |dest| {
            fs::write(dest.join("pcb.toml"), "")?;
            fs::write(dest.join("main.zen"), "")?;
            Ok(())
        })?;
        assert!(dir.join("main.zen").exists());
        Ok(())
    }

    #[test]
    fn test_build_frozen_symbol_parts_allows_manifest_parts_without_symbol_name() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(
            root.join("Device.kicad_sym"),
            r#"(kicad_symbol_lib
  (symbol "Symbol1"
    (property "Reference" "U" (at 0 0 0))
    (property "Value" "Symbol1" (at 0 0 0))
  )
  (symbol "Symbol2"
    (property "Reference" "U" (at 0 0 0))
    (property "Value" "Symbol2" (at 0 0 0))
  )
)
"#,
        )
        .unwrap();

        let mut workspace = workspace_with_root_config(PcbToml::default());
        workspace.root = root.clone();
        let resolution = FrozenResolutionMap {
            selected_remote: BTreeMap::new(),
            packages: BTreeMap::from([(
                root.clone(),
                pcb_zen_core::resolution::FrozenPackage {
                    identity: pcb_zen_core::resolution::FrozenPackageIdentity::Workspace(
                        "workspace".to_string(),
                    ),
                    deps: BTreeMap::new(),
                    parts: vec![ManifestPart {
                        mpn: "GENERIC".to_string(),
                        symbol: "Device.kicad_sym".to_string(),
                        symbol_name: None,
                        manufacturer: "Acme".to_string(),
                        qualifications: Vec::new(),
                        datasheet: None,
                    }],
                },
            )]),
        };
        let package_roots = build_package_roots(&workspace, []);
        let symbol_parts = build_frozen_symbol_parts(&package_roots, &resolution)
            .expect("workspace manifest parts should not require symbol_name");
        let parts = symbol_parts
            .get("package://workspace/Device.kicad_sym")
            .expect("expected symbol parts entry");
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].symbol_name, None);
    }
}
