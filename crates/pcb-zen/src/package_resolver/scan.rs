use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::ast_utils::skip_vendor;
use crate::cache_index::CacheIndex;
use crate::import_scanner::extract_imports;
use anyhow::{Context, Result};
use ignore::WalkBuilder;
use pcb_zen_core::config::{DependencySpec, PcbToml};
use pcb_zen_core::workspace::package_url_covers;
use pcb_zen_core::{DefaultFileProvider, FileProvider};

#[derive(Debug, Default, Clone)]
pub(crate) struct ScannedDirectDeps {
    pub(crate) remote: BTreeMap<String, DependencySpec>,
    pub(crate) workspace: BTreeSet<String>,
}

pub(crate) fn scan_package_direct_deps(
    workspace_info: &crate::WorkspaceInfo,
    package_index: &WorkspacePackageIndex,
    package_url: &str,
    package_dir: &Path,
    current_config: &PcbToml,
    index: &CacheIndex,
) -> Result<ScannedDirectDeps> {
    let file_provider = DefaultFileProvider::new();
    let mut scanned = ScannedDirectDeps::default();
    let canonical_dir = package_dir
        .canonicalize()
        .unwrap_or_else(|_| package_dir.to_path_buf());

    for zen_path in package_index.zen_files(&canonical_dir) {
        let content = file_provider
            .read_file(&zen_path)
            .with_context(|| format!("Failed to read {}", zen_path.display()))?;
        let extracted = extract_imports(&content)
            .with_context(|| format!("Failed to parse {}", zen_path.display()))?;

        for url in extracted.urls {
            if let Some(ws_url) = workspace_info.package_url_for_url(&url) {
                anyhow::ensure!(
                    ws_url != package_url,
                    "{} uses package URL '{}' that points into its own package '{}'; use a relative path instead",
                    zen_path.display(),
                    url,
                    package_url
                );
                scanned.workspace.insert(ws_url.to_string());
                continue;
            }
            if let Some((module_path, spec)) = current_config
                .dependencies
                .direct
                .iter()
                .filter(|(p, _)| package_url_covers(p, &url))
                .max_by_key(|(p, _)| p.len())
            {
                scanned
                    .remote
                    .entry(module_path.clone())
                    .or_insert_with(|| spec.clone());
            } else {
                let candidate = index
                    .find_remote_package(&url)?
                    .with_context(|| format!("No remote package found covering '{url}'"))?;
                scanned
                    .remote
                    .entry(candidate.module_path)
                    .or_insert(DependencySpec::Version(candidate.version));
            }
        }

        for rel_path in extracted.relative_paths {
            let Ok(resolved) = zen_path
                .parent()
                .unwrap_or(package_dir)
                .join(&rel_path)
                .canonicalize()
            else {
                continue;
            };
            if let Some((owner_dir, ws_url)) = package_index.owner_for_path(&resolved)
                && owner_dir != canonical_dir
            {
                scanned.workspace.insert(ws_url.to_string());
            }
        }
    }
    Ok(scanned)
}

/// Maps each package directory to a package URL. A path-patched package that is
/// also a workspace member has two URLs for one directory and only one is kept
/// here, so compare directories, not URLs, to tell whether a package owns a file.
pub(crate) struct WorkspacePackageIndex {
    package_dirs: BTreeMap<PathBuf, String>,
}

impl WorkspacePackageIndex {
    pub(crate) fn new(workspace_info: &crate::WorkspaceInfo) -> Self {
        let package_dirs = workspace_info
            .packages
            .iter()
            .map(|(url, pkg)| {
                let dir = pkg.dir(&workspace_info.root);
                (dir.canonicalize().unwrap_or(dir), url.clone())
            })
            .collect();
        Self { package_dirs }
    }

    fn owner_for_path(&self, path: &Path) -> Option<(&Path, &str)> {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        self.package_dirs
            .range(..=path.clone())
            .rev()
            .find(|(dir, _)| path.starts_with(dir))
            .map(|(dir, url)| (dir.as_path(), url.as_str()))
    }

    fn zen_files(&self, package_dir: &Path) -> Vec<PathBuf> {
        let mut files: Vec<_> = WalkBuilder::new(package_dir)
            .hidden(true)
            .git_ignore(true)
            .git_exclude(true)
            .filter_entry(skip_vendor)
            .build()
            .filter_map(|e| e.ok().map(|e| e.into_path()))
            .filter(|p| {
                p.is_file()
                    && p.extension() == Some(std::ffi::OsStr::new("zen"))
                    && self
                        .owner_for_path(p)
                        .is_some_and(|(dir, _)| dir == package_dir)
            })
            .collect();
        files.sort();
        files
    }
}
