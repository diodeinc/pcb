//! Workspace introspection and package discovery.

use anyhow::{Context, Result};
use path_slash::PathExt;
use pcb_zen_core::config::{PatchSpec, PcbToml};
use pcb_zen_core::{DefaultFileProvider, FileProvider};
use semver::Version;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::thread;
use tracing::{info_span, instrument};

pub use pcb_zen_core::workspace::{
    BoardInfo, DiscoveryError, SymbolFileInfo, WorkspaceInfo, WorkspacePackage,
};

use crate::{git, tags};

struct PackageTagInfo {
    tag: git::Tag,
    version: Version,
}

#[derive(Debug, serde::Serialize)]
pub struct InventoryPackage {
    pub path: String,
    pub preferred: bool,
    pub release: Option<InventoryRelease>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InventoryRelease {
    pub version: String,
    pub commit: String,
}

/// Inventory physical checkout packages and their selected local releases.
pub fn package_inventory(start_path: &Path) -> Result<Vec<InventoryPackage>> {
    let provider = DefaultFileProvider::new();
    let workspace = pcb_zen_core::workspace::get_workspace_info(&provider, start_path)?;
    provider.list_directory_entries(&workspace.root)?;
    if let Some(error) = workspace.errors.first() {
        anyhow::bail!("{}: {}", error.path.display(), error.error);
    }
    anyhow::ensure!(
        provider.exists(&workspace.root.join("pcb.toml")),
        "Inventory requires a pcb.toml manifest"
    );
    anyhow::ensure!(
        git::run_local_output(&workspace.root, &["rev-parse", "--is-shallow-repository"])?.trim()
            == "false",
        "Inventory requires complete Git history; shallow repositories are not supported"
    );
    let prefix = git::run_local_output(&workspace.root, &["rev-parse", "--show-prefix"])?;
    let subpath = Path::new(prefix.trim_end().trim_end_matches('/'));
    let history = git::run_local_output(&workspace.root, &["rev-list", "HEAD"])?;
    let merged: HashSet<_> = history.lines().collect();
    let mut tags = git::try_list_peeled_tags(&workspace.root)?;
    tags.retain(|tag| merged.contains(tag.commit.as_str()));
    let latest = latest_package_tags(&workspace, &tags);

    let mut packages: Vec<_> = workspace
        .packages
        .iter()
        .map(|(url, package)| {
            let path = if package.rel_path.as_os_str().is_empty() {
                subpath.to_path_buf()
            } else {
                subpath.join(&package.rel_path)
            };
            InventoryPackage {
                path: path.to_slash_lossy().into_owned(),
                preferred: package.preferred,
                release: latest.get(url).map(|info| InventoryRelease {
                    version: info.version.to_string(),
                    commit: info.tag.commit.clone(),
                }),
            }
        })
        .collect();
    packages.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(packages)
}

pub trait WorkspaceInfoExt {
    fn reload(&mut self) -> Result<()>;
    fn board_name_for_zen(&self, zen_path: &Path) -> Option<String>;
    fn board_info_for_zen(&self, zen_path: &Path) -> Option<BoardInfo>;
    fn package_url_for_zen(&self, zen_path: &Path) -> Option<String>;
}

impl WorkspaceInfoExt for WorkspaceInfo {
    fn reload(&mut self) -> Result<()> {
        let provider = DefaultFileProvider::new();
        let root_toml = self.root.join("pcb.toml");
        if provider.exists(&root_toml) {
            self.config = Some(PcbToml::from_file(&provider, &root_toml)?);
        }
        for pkg in self
            .packages
            .values_mut()
            .chain(self.outside_packages.values_mut())
        {
            pkg.config = PcbToml::from_file(&provider, &pkg.dir(&self.root).join("pcb.toml"))?;
        }
        Ok(())
    }

    fn board_name_for_zen(&self, zen_path: &Path) -> Option<String> {
        self.board_info_for_zen(zen_path).map(|b| b.name)
    }

    fn board_info_for_zen(&self, zen_path: &Path) -> Option<BoardInfo> {
        let canon = zen_path.canonicalize().ok()?;
        self.boards()
            .into_values()
            .find(|b| b.absolute_zen_path(&self.root) == canon)
    }

    fn package_url_for_zen(&self, zen_path: &Path) -> Option<String> {
        self.package_url_for_path(&DefaultFileProvider::new(), zen_path)
            .map(str::to_string)
    }
}

fn latest_package_tags(
    workspace: &WorkspaceInfo,
    all_tags: &[git::Tag],
) -> HashMap<String, PackageTagInfo> {
    let workspace_path = workspace.path();
    let urls_by_tag_path: HashMap<_, _> = workspace
        .packages
        .iter()
        .map(|(url, pkg)| {
            let tag_path = match (workspace_path, pkg.rel_path.as_os_str().is_empty()) {
                (Some(path), true) => path.to_string(),
                (Some(path), false) => format!("{path}/{}", pkg.rel_path.to_slash_lossy()),
                (None, _) => pkg.rel_path.to_slash_lossy().into_owned(),
            };
            (tag_path, url.clone())
        })
        .collect();

    let mut latest: HashMap<String, PackageTagInfo> = HashMap::new();
    for tag in all_tags {
        let Some((tag_path, version)) = tags::parse_tag(&tag.name)
            .or_else(|| tags::parse_root_tag(&tag.name).map(|v| (String::new(), v)))
        else {
            continue;
        };
        let Some(url) = urls_by_tag_path.get(&tag_path) else {
            continue;
        };
        if latest.get(url).is_none_or(|e| version > e.version) {
            latest.insert(
                url.clone(),
                PackageTagInfo {
                    tag: tag.clone(),
                    version,
                },
            );
        }
    }
    latest
}

fn package_url_for_path(workspace: &WorkspaceInfo, path: &Path) -> Option<String> {
    workspace
        .packages
        .iter()
        .filter(|(_, pkg)| {
            !pkg.rel_path.as_os_str().is_empty()
                && (path == pkg.rel_path || path.starts_with(&pkg.rel_path))
        })
        .max_by_key(|(_, pkg)| pkg.rel_path.as_os_str().len())
        .or_else(|| {
            workspace
                .packages
                .iter()
                .find(|(_, pkg)| pkg.rel_path.as_os_str().is_empty())
        })
        .map(|(url, _)| url.clone())
}

#[instrument(name = "get_workspace_info", skip_all)]
pub fn get_workspace_info<F: FileProvider>(
    file_provider: &F,
    start_path: &Path,
) -> Result<WorkspaceInfo> {
    let mut info = {
        let _span = info_span!("discover_workspace_packages").entered();
        pcb_zen_core::workspace::get_workspace_info(file_provider, start_path)?
    };
    let _span = info_span!("apply_path_patches").entered();
    apply_path_patches(file_provider, &mut info);
    Ok(info)
}

#[instrument(name = "enrich_tag_versions", skip_all)]
pub fn enrich_tag_versions(info: &mut WorkspaceInfo) {
    apply_tag_versions(info, git::list_peeled_tags(&info.root));
}

fn apply_tag_versions(
    info: &mut WorkspaceInfo,
    mut tags: Vec<git::Tag>,
) -> (HashMap<String, PackageTagInfo>, Vec<String>) {
    let history = git::rev_list(&info.root, "HEAD");
    let merged: HashSet<&str> = history.iter().map(String::as_str).collect();
    tags.retain(|tag| merged.contains(tag.commit.as_str()));

    let latest_tags = latest_package_tags(info, &tags);
    for (url, pkg) in info.packages.iter_mut() {
        if let Some(tag_info) = latest_tags.get(url) {
            pkg.version = Some(tag_info.version.to_string());
        }
    }
    (latest_tags, history)
}

/// Populate package `version`, `published_at`, and `dirty` from `tags` and git status.
#[instrument(name = "enrich_git_metadata", skip_all)]
pub fn enrich_git_metadata(info: &mut WorkspaceInfo, tags: Vec<git::Tag>) -> Vec<PathBuf> {
    let root = info.root.clone();
    let (latest_tags, tag_metadata, changed_paths, dirty) = thread::scope(|scope| {
        let status_paths = scope.spawn(|| git::status_paths_in_repo(&root));
        let (latest_tags, history) = apply_tag_versions(info, tags);
        let tags: Vec<_> = latest_tags.values().map(|i| i.tag.clone()).collect();
        let tag_metadata = git::get_tag_metadata(&root, &tags);

        let published: HashSet<&str> = tags.iter().map(|t| t.commit.as_str()).collect();
        let changed_paths = history
            .iter()
            .find(|c| published.contains(c.as_str()))
            .map(|base| git::changed_paths_since_in_repo(&root, base))
            .unwrap_or_default();

        let workspace_subpath = git::get_repo_subpath(&root).ok().flatten();
        let changed_paths: Vec<PathBuf> = changed_paths
            .into_iter()
            .chain(status_paths.join().unwrap_or_default())
            .filter_map(|p| match &workspace_subpath {
                Some(prefix) => p.strip_prefix(prefix).ok().map(Path::to_path_buf),
                None => Some(p),
            })
            .collect();

        let dirty: HashSet<String> = info
            .packages
            .keys()
            .filter(|url| !latest_tags.contains_key(*url))
            .cloned()
            .chain(
                changed_paths
                    .iter()
                    .filter_map(|p| package_url_for_path(info, p)),
            )
            .collect();
        (latest_tags, tag_metadata, changed_paths, dirty)
    });

    for (url, pkg) in info.packages.iter_mut() {
        if let Some(tag_info) = latest_tags.get(url) {
            pkg.published_at = tag_metadata
                .get(&tag_info.tag.name)
                .map(|m| m.timestamp.clone());
        }
        pkg.dirty = dirty.contains(url);
    }
    changed_paths
}

fn apply_path_patches<F: FileProvider>(file_provider: &F, info: &mut WorkspaceInfo) {
    let patches = info
        .config
        .as_ref()
        .map(|config| config.patch.clone())
        .unwrap_or_default();
    for url in patches.keys() {
        if let Err(error) = apply_path_patch(file_provider, info, &patches, url) {
            info.errors
                .push(error.downcast().unwrap_or_else(|error| DiscoveryError {
                    path: info.root.join("pcb.toml"),
                    error: format!("{error:#}"),
                }));
        }
    }
}

/// Make `url` name the package in the directory that its `[patch]` path points at.
fn apply_path_patch<F: FileProvider>(
    file_provider: &F,
    info: &mut WorkspaceInfo,
    patches: &BTreeMap<String, PatchSpec>,
    url: &str,
) -> Result<()> {
    let not_applied = format!("[patch] for \"{url}\" cannot be applied");
    let path = patches[url]
        .path
        .as_ref()
        .with_context(|| format!("{not_applied}: only `path` patches are supported"))?;
    // Evaluation compares canonical paths, so `..` and symlinks must not survive here.
    let dir = file_provider
        .canonicalize(&info.root.join(path))
        .ok()
        .filter(|dir| file_provider.exists(&dir.join("pcb.toml")))
        .with_context(|| format!("{not_applied}: no pcb.toml found in \"{path}\""))?;
    if let Some(member) = info.packages.get(url) {
        let member_dir = member.dir(&info.root);
        anyhow::ensure!(
            member_dir == dir,
            "{not_applied}: it is already a workspace package at {}",
            member_dir.display()
        );
        return Ok(());
    }

    // One directory is one package, so a member already there takes the patched URL.
    let owner = info
        .all_packages()
        .find(|(_, pkg)| pkg.dir(&info.root) == dir)
        .map(|(owner, _)| owner.clone());
    if let Some(other) = owner.as_ref().filter(|owner| patches.contains_key(*owner)) {
        anyhow::bail!("[patch] points both \"{other}\" and \"{url}\" at \"{path}\"");
    }
    let mut package = match owner.and_then(|owner| info.packages.remove(&owner)) {
        Some(member) => member,
        None => {
            let manifest = dir.join("pcb.toml");
            let config =
                PcbToml::from_file(file_provider, &manifest).map_err(|error| DiscoveryError {
                    path: manifest,
                    error: format!("{error:#}"),
                })?;
            WorkspacePackage {
                config,
                ..Default::default()
            }
        }
    };
    let packages = match dir.strip_prefix(&info.root) {
        Ok(rel_path) => {
            package.rel_path = rel_path.to_path_buf();
            &mut info.packages
        }
        Err(_) => {
            package.rel_path = dir;
            &mut info.outside_packages
        }
    };
    package.version = package
        .rel_path
        .strip_prefix("fork")
        .ok()
        .and_then(|path| Version::parse(path.file_name()?.to_str()?).ok())
        .map(|version| version.to_string());
    packages.insert(url.to_string(), package);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_reads_nested_releases_with_non_utf8_annotations() -> Result<()> {
        let repo = tempfile::tempdir()?;
        let root = repo.path();
        for name in ["a", "b"] {
            let dir = root.join("parts").join(name);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join("pcb.toml"), "")?;
        }
        git::run_in(root, &["init", "--quiet"])?;
        git::run_in(root, &["config", "user.name", "Test"])?;
        git::run_in(root, &["config", "user.email", "test@example.com"])?;
        git::run_in(
            root,
            &[
                "-c",
                "commit.gpgSign=false",
                "commit",
                "--allow-empty",
                "-m",
                "release",
            ],
        )?;
        let commit = git::run_output(root, &["rev-parse", "HEAD"])?;
        // Exercise both tag-path branches with native filesystem separators.
        for (prefix, config) in [("", ""), ("registry/", "path = \"registry\"\n")] {
            std::fs::write(
                root.join("pcb.toml"),
                format!("[workspace]\nrepository = \"example.com/repo\"\n{config}"),
            )?;
            for name in ["a", "b"] {
                git::run_in(
                    root,
                    &[
                        "tag",
                        "-a",
                        &format!("{prefix}parts/{name}/v1.2.0"),
                        "-m",
                        "release",
                    ],
                )?;
            }
            let inventory = package_inventory(root)?;
            assert_eq!(inventory.len(), 2);
            for (package, name) in inventory.iter().zip(["a", "b"]) {
                assert_eq!(package.path, format!("parts/{name}"));
                let release = package
                    .release
                    .as_ref()
                    .expect("nested package is published");
                assert_eq!(release.version, "1.2.0");
                assert_eq!(release.commit, commit.trim());
            }
        }
        Ok(())
    }
}
