//! Workspace introspection and package discovery.

use anyhow::Result;
use path_slash::PathExt;
use pcb_zen_core::config::PcbToml;
use pcb_zen_core::{DefaultFileProvider, FileProvider};
use semver::Version;
use std::collections::{HashMap, HashSet};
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
        for pkg in self.packages.values_mut() {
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
    let _span = info_span!("add_path_patched_forks").entered();
    add_path_patched_forks(file_provider, &mut info);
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

fn add_path_patched_forks<F: FileProvider>(file_provider: &F, info: &mut WorkspaceInfo) {
    let Some(root_cfg) = info.config.as_ref() else {
        return;
    };
    for (url, patch) in &root_cfg.patch {
        let Some(rel_path) = patch.path.as_ref() else {
            continue;
        };
        let abs = info.root.join(rel_path);
        let pcb_toml_path = abs.join("pcb.toml");
        if !abs.starts_with(&info.root)
            || !file_provider.exists(&pcb_toml_path)
            || info.packages.contains_key(url)
        {
            continue;
        }
        // One directory is one package, so a member already there takes the patched URL.
        let dir = file_provider.canonicalize(&abs).unwrap_or(abs);
        let member = info
            .packages
            .iter()
            .find(|(_, pkg)| pkg.dir(&info.root) == dir)
            .map(|(member_url, _)| member_url.clone());
        if let Some(other) = member.as_ref().filter(|m| root_cfg.patch.contains_key(*m)) {
            info.errors.push(DiscoveryError {
                path: info.root.join("pcb.toml"),
                error: format!("[patch] points both \"{other}\" and \"{url}\" at \"{rel_path}\""),
            });
            continue;
        }
        let package = match member.and_then(|m| info.packages.remove(&m)) {
            Some(package) => package,
            None => match PcbToml::from_file(file_provider, &pcb_toml_path) {
                Ok(config) => WorkspacePackage {
                    rel_path: dir
                        .strip_prefix(&info.root)
                        .unwrap_or(Path::new(rel_path))
                        .to_path_buf(),
                    config,
                    ..Default::default()
                },
                Err(error) => {
                    info.errors.push(DiscoveryError {
                        path: pcb_toml_path,
                        error: format!("{error:#}"),
                    });
                    continue;
                }
            },
        };
        let version = rel_path
            .starts_with("fork/")
            .then(|| {
                Path::new(rel_path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .and_then(|s| Version::parse(s).ok())
                    .map(|v| v.to_string())
            })
            .flatten();
        info.packages
            .insert(url.clone(), WorkspacePackage { version, ..package });
    }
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
