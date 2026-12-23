//! Workspace discovery and package metadata types.

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::FileProvider;
use crate::config::{
    PcbToml, WorkspaceConfig, find_workspace_root, pcb_version_from_cargo, pcb_version_is_older,
};

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

pub(crate) const LOCAL_WORKSPACE_ROOT_URL: &str = "workspace";
pub const WORKSPACE_DISCOVERY_MAX_DEPTH: usize = 8;
pub const WORKSPACE_DISCOVERY_EXCLUDE_DIRS: &[&str] =
    &[".git", ".pcb", "fork", "node_modules", "target", "vendor"];

pub fn package_url_covers(prefix: &str, url: &str) -> bool {
    url == prefix
        || url
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn build_workspace_base_url(repository: Option<&str>, path: Option<&str>) -> Option<String> {
    match (repository, path) {
        (Some(repo), Some(path)) => Some(format!("{repo}/{path}")),
        (Some(repo), None) => Some(repo.to_string()),
        _ => None,
    }
}

/// A discovered package in the workspace.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspacePackage {
    /// Relative to the workspace root; absolute in `WorkspaceInfo::outside_packages`.
    pub rel_path: PathBuf,
    #[serde(default, skip_serializing_if = "is_default")]
    pub config: PcbToml,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default)]
    pub preferred: bool,
    #[serde(default, skip_serializing_if = "is_default")]
    pub dirty: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entrypoints: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub symbol_files: Vec<SymbolFileInfo>,
}

impl WorkspacePackage {
    pub fn dir(&self, workspace_root: &Path) -> PathBuf {
        workspace_root.join(&self.rel_path)
    }

    pub fn dependencies(&self) -> impl Iterator<Item = &String> {
        self.config.dependencies.direct.keys()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolFileInfo {
    pub path: PathBuf,
    pub symbols: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardInfo {
    pub name: String,
    pub zen_path: String,
    pub description: String,
}

impl BoardInfo {
    pub fn absolute_zen_path(&self, workspace_root: &Path) -> PathBuf {
        workspace_root.join(&self.zen_path)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
#[error("{error}")]
pub struct DiscoveryError {
    pub path: PathBuf,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub root: PathBuf,
    #[serde(skip)]
    pub cache_dir: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<PcbToml>,
    /// Packages this workspace owns: commands build, edit and publish these.
    pub packages: BTreeMap<String, WorkspacePackage>,
    /// Packages that a `[patch]` path points at outside the workspace. Loads resolve to them,
    /// but they belong to another checkout, so they are only read.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outside_packages: BTreeMap<String, WorkspacePackage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<DiscoveryError>,
}

impl WorkspaceInfo {
    fn ws_section(&self) -> Option<&WorkspaceConfig> {
        self.config.as_ref()?.workspace.as_ref()
    }

    pub fn workspace_cache_dir(&self) -> PathBuf {
        self.root.join(".pcb/cache")
    }

    pub fn workspace_stdlib_dir(&self) -> PathBuf {
        crate::workspace_stdlib_root(&self.root)
    }

    pub fn workspace_config(&self) -> WorkspaceConfig {
        self.ws_section().cloned().unwrap_or_default()
    }

    pub fn manifests(&self) -> impl Iterator<Item = &PcbToml> {
        self.config
            .iter()
            .chain(self.all_packages().map(|(_, pkg)| &pkg.config))
    }

    pub fn repository(&self) -> Option<&str> {
        self.ws_section()?.repository.as_deref()
    }

    pub fn path(&self) -> Option<&str> {
        self.ws_section()?.path.as_deref()
    }

    pub fn pcb_version(&self) -> Option<&str> {
        self.ws_section()?.pcb_version.as_deref()
    }

    pub fn workspace_base_url(&self) -> Option<String> {
        build_workspace_base_url(self.repository(), self.path())
    }

    pub fn package_url_for_url(&self, url: &str) -> Option<&str> {
        self.all_packages()
            .map(|(package_url, _)| package_url)
            .filter(|package_url| package_url_covers(package_url, url))
            .max_by_key(|package_url| package_url.len())
            .map(String::as_str)
    }

    /// Fail if `url` is the workspace's own URL for a directory that `[patch]` renames.
    pub fn ensure_url_not_patched(&self, url: &str) -> anyhow::Result<()> {
        let (Some(base), Some(config)) = (self.workspace_base_url(), &self.config) else {
            return Ok(());
        };
        let owner_len = self.package_url_for_url(url).map_or(0, str::len);
        for patched in config.patch.keys() {
            let Some(pkg) = self.packages.get(patched) else {
                continue;
            };
            let own = format!("{base}/{}", rel_path_string(&pkg.rel_path));
            anyhow::ensure!(
                owner_len >= own.len() || !package_url_covers(&own, url),
                "'{url}' is in a directory that [patch] uses as '{patched}'; load it by that URL or by a relative path"
            );
        }
        Ok(())
    }

    pub fn package_url_for_path(
        &self,
        file_provider: &dyn FileProvider,
        path: &Path,
    ) -> Option<&str> {
        let canonical_root = file_provider
            .canonicalize(&self.root)
            .unwrap_or_else(|_| self.root.clone());
        let canonical_path = file_provider
            .canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf());
        let rel = canonical_path.strip_prefix(&canonical_root).ok()?;
        self.packages
            .iter()
            .filter(|(_, pkg)| rel.starts_with(&pkg.rel_path))
            .max_by_key(|(_, pkg)| pkg.rel_path.as_os_str().len())
            .map(|(url, _)| url.as_str())
    }

    /// Every package that loads resolve to locally, inside the workspace or not.
    pub fn all_packages(&self) -> impl Iterator<Item = (&String, &WorkspacePackage)> {
        self.packages.iter().chain(&self.outside_packages)
    }

    /// Look up a package among `all_packages`.
    pub fn package(&self, url: &str) -> Option<&WorkspacePackage> {
        self.packages
            .get(url)
            .or_else(|| self.outside_packages.get(url))
    }

    pub fn package_count(&self) -> usize {
        self.packages.len()
    }

    pub fn boards(&self) -> BTreeMap<String, BoardInfo> {
        self.packages
            .values()
            .filter_map(|pkg| {
                let b = pkg.config.board.as_ref()?;
                let zen = b.path.as_ref()?;
                Some((
                    b.name.clone(),
                    BoardInfo {
                        name: b.name.clone(),
                        zen_path: pkg.rel_path.join(zen).to_string_lossy().into_owned(),
                        description: b.description.clone(),
                    },
                ))
            })
            .collect()
    }
}

fn find_single_zen_file<F: FileProvider>(file_provider: &F, dir: &Path) -> Option<String> {
    let mut zens = file_provider
        .list_directory_entries(dir)
        .ok()?
        .into_iter()
        .filter(|e| !e.is_dir && e.path.extension().is_some_and(|ext| ext == "zen"));
    let first = zens.next()?;
    if zens.next().is_some() {
        return None;
    }
    first
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
}

fn rel_path_string(path: &Path) -> String {
    path.iter()
        .map(|c| c.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn build_glob_set(patterns: &[String]) -> Result<GlobSet, globset::Error> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(Glob::new(pattern)?);
        if let Some(exact) = pattern
            .strip_suffix("/*")
            .or_else(|| pattern.strip_suffix("/**"))
        {
            builder.add(Glob::new(exact)?);
        }
    }
    builder.build()
}

/// Run `f` with parallel iterators on a small reader thread pool (avoids kernel contention).
pub fn with_readers<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    match rayon::ThreadPoolBuilder::new().num_threads(4).build() {
        Ok(readers) => readers.install(f),
        Err(_) => f(),
    }
}

fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync + Send) -> Vec<R> {
    if items.len() >= 128 {
        use rayon::prelude::*;
        return items.par_iter().map(f).collect();
    }
    items.iter().map(f).collect()
}

fn discover_package_dirs<F: FileProvider>(
    file_provider: &F,
    root: &Path,
    exclude_set: &GlobSet,
    errors: &mut Vec<DiscoveryError>,
) -> Vec<(PathBuf, PathBuf)> {
    let mut result = Vec::new();
    let mut level = vec![root.to_path_buf()];
    let has_excludes = !exclude_set.is_empty();

    for depth in 0..=WORKSPACE_DISCOVERY_MAX_DEPTH {
        if level.is_empty() {
            break;
        }
        let listings = par_map(&level, |dir| file_provider.list_directory_entries(dir));
        let mut next_level = Vec::new();

        for (dir, listing) in level.into_iter().zip(listings) {
            let entries = match listing {
                Ok(entries) => entries,
                Err(e) => {
                    if dir != root {
                        errors.push(DiscoveryError {
                            path: dir,
                            error: e.to_string(),
                        });
                    }
                    continue;
                }
            };

            if depth > 0
                && entries
                    .iter()
                    .any(|e| !e.is_dir && e.path.file_name().is_some_and(|n| n == "pcb.toml"))
                && let Ok(rel_path) = dir.strip_prefix(root)
            {
                result.push((dir.clone(), rel_path.to_path_buf()));
            }

            if depth == WORKSPACE_DISCOVERY_MAX_DEPTH {
                continue;
            }
            next_level.extend(
                entries
                    .into_iter()
                    .filter(|e| {
                        e.is_dir
                            && !e.is_symlink
                            && !e
                                .path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| WORKSPACE_DISCOVERY_EXCLUDE_DIRS.contains(&n))
                            && (!has_excludes
                                || e.path
                                    .strip_prefix(root)
                                    .is_ok_and(|rel| !exclude_set.is_match(rel_path_string(rel))))
                    })
                    .map(|e| e.path),
            );
        }
        level = next_level;
    }

    result
}

/// Get workspace information using FileProvider (cross-platform; no git enrichment).
pub fn get_workspace_info<F: FileProvider>(
    file_provider: &F,
    start_path: &Path,
) -> anyhow::Result<WorkspaceInfo> {
    let workspace_root = find_workspace_root(file_provider, start_path)?;
    let pcb_toml_path = workspace_root.join("pcb.toml");
    let has_root_toml = file_provider.exists(&pcb_toml_path);

    let (config, config_source) = if has_root_toml {
        (
            Some(PcbToml::from_file(file_provider, &pcb_toml_path)?),
            pcb_toml_path.as_path(),
        )
    } else if start_path.extension().is_some_and(|ext| ext == "zen") {
        let zen_content = file_provider.read_file(start_path)?;
        (
            PcbToml::from_zen_content(&zen_content).transpose()?,
            start_path,
        )
    } else {
        (None, pcb_toml_path.as_path())
    };

    if let Some(required) = config
        .as_ref()
        .and_then(|c| c.workspace.as_ref())
        .and_then(|w| w.pcb_version.as_deref())
    {
        let current = pcb_version_from_cargo();
        if pcb_version_is_older(&current, required) == Some(true) {
            anyhow::bail!(
                "Workspace requires pcb-version = \"{required}\" but the current pcb is {current}\n  \
                 Upgrade pcb before building or updating this workspace.\n  \
                 Manifest: {}",
                config_source.display()
            );
        }
    }

    let workspace_config = config
        .as_ref()
        .and_then(|c| c.workspace.clone())
        .unwrap_or_default();
    let base_url = build_workspace_base_url(
        workspace_config.repository.as_deref(),
        workspace_config.path.as_deref(),
    );

    let mut packages = BTreeMap::new();
    let mut errors = Vec::new();

    if has_root_toml && config.as_ref().is_some_and(PcbToml::is_workspace) {
        let exclude_set = build_glob_set(&workspace_config.exclude)?;
        let dirs = discover_package_dirs(file_provider, &workspace_root, &exclude_set, &mut errors);
        let manifests = par_map(&dirs, |(dir, _)| {
            PcbToml::from_file(file_provider, &dir.join("pcb.toml"))
        });

        for ((dir, rel_path), manifest) in dirs.into_iter().zip(manifests) {
            let pkg_toml_path = dir.join("pcb.toml");
            let pkg_config = match manifest {
                Ok(cfg) if cfg.is_workspace() => {
                    errors.push(DiscoveryError {
                        path: pkg_toml_path,
                        error: "workspace package cannot have a [workspace] section".to_string(),
                    });
                    continue;
                }
                Ok(cfg) => cfg,
                Err(e) => {
                    errors.push(DiscoveryError {
                        path: pkg_toml_path,
                        error: e.to_string(),
                    });
                    continue;
                }
            };

            let rel_str = rel_path_string(&rel_path);
            let url = base_url
                .as_ref()
                .map_or_else(|| rel_str.clone(), |base| format!("{base}/{rel_str}"));
            packages.insert(
                url,
                WorkspacePackage {
                    rel_path,
                    config: pkg_config,
                    preferred: workspace_config.preferred.contains(&rel_str),
                    ..Default::default()
                },
            );
        }
    }

    if let Some(root_config) = config
        .as_ref()
        .filter(|cfg| {
            packages.is_empty()
                || cfg.board.is_some()
                || !cfg.dependencies.is_empty()
                || !cfg.parts.is_empty()
        })
        .cloned()
    {
        let url = base_url.unwrap_or_else(|| LOCAL_WORKSPACE_ROOT_URL.to_string());
        packages.insert(
            url,
            WorkspacePackage {
                config: root_config,
                ..Default::default()
            },
        );
    }

    for pkg in packages.values_mut() {
        if let Some(board) = &mut pkg.config.board
            && board.path.is_none()
        {
            board.path = find_single_zen_file(file_provider, &workspace_root.join(&pkg.rel_path));
        }
    }

    Ok(WorkspaceInfo {
        root: workspace_root,
        cache_dir: file_provider.cache_dir(),
        config,
        packages,
        outside_packages: BTreeMap::new(),
        errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InMemoryFileProvider;
    use crate::config::{parse_pcb_version, pcb_version_from_cargo};
    use std::collections::HashMap;
    use std::path::Path;

    #[test]
    fn test_package_level_workspace_section_is_discovery_error() {
        let files = HashMap::from([
            (
                "/repo/pcb.toml".to_string(),
                r#"
[workspace]
pcb-version = "0.4"
"#
                .to_string(),
            ),
            (
                "/repo/boards/demo/pcb.toml".to_string(),
                r#"
[workspace]
pcb-version = "0.4"
"#
                .to_string(),
            ),
        ]);
        let provider = InMemoryFileProvider::new(files);

        let info = get_workspace_info(&provider, Path::new("/repo")).unwrap();
        assert_eq!(info.errors.len(), 1);
        assert!(
            info.errors[0]
                .error
                .contains("workspace package cannot have a [workspace] section")
        );
    }

    #[test]
    fn test_package_discovery_ignores_dot_pcb_directories() {
        let files = HashMap::from([
            (
                "/repo/pcb.toml".to_string(),
                r#"
[workspace]
pcb-version = "0.4"
"#
                .to_string(),
            ),
            (
                "/repo/boards/demo/pcb.toml".to_string(),
                "[dependencies]\n".to_string(),
            ),
            (
                "/repo/boards/demo/.pcb/edit/github.com/example/dep/pcb.toml".to_string(),
                r#"
[workspace]
pcb-version = "0.4"
"#
                .to_string(),
            ),
        ]);
        let provider = InMemoryFileProvider::new(files);

        let info = get_workspace_info(&provider, Path::new("/repo")).unwrap();
        assert_eq!(info.packages.len(), 1);
        assert!(info.errors.is_empty());
        assert!(info.packages.contains_key("boards/demo"));
    }

    #[test]
    fn test_workspace_exclude_prunes_discovery() {
        let files = HashMap::from([
            (
                "/repo/pcb.toml".to_string(),
                r#"
[workspace]
pcb-version = "0.4"
exclude = ["modules/ignored/**"]
"#
                .to_string(),
            ),
            (
                "/repo/modules/keep/pcb.toml".to_string(),
                "[dependencies]\n".to_string(),
            ),
            (
                "/repo/modules/ignored/pcb.toml".to_string(),
                "[dependencies]\n".to_string(),
            ),
            (
                "/repo/modules/ignored/nested/pcb.toml".to_string(),
                "[workspace]\npcb-version = \"0.4\"\n".to_string(),
            ),
        ]);
        let provider = InMemoryFileProvider::new(files);

        let info = get_workspace_info(&provider, Path::new("/repo")).unwrap();
        assert!(info.errors.is_empty());
        assert!(info.packages.contains_key("modules/keep"));
        assert!(!info.packages.contains_key("modules/ignored"));
        assert!(!info.packages.contains_key("modules/ignored/nested"));
    }

    #[test]
    fn test_workspace_discovery_max_depth_is_eight() {
        let files = HashMap::from([
            (
                "/repo/pcb.toml".to_string(),
                "[workspace]\npcb-version = \"0.4\"\n".to_string(),
            ),
            (
                "/repo/a/b/c/d/e/f/g/h/pcb.toml".to_string(),
                "[dependencies]\n".to_string(),
            ),
            (
                "/repo/a/b/c/d/e/f/g/h/i/pcb.toml".to_string(),
                "[dependencies]\n".to_string(),
            ),
        ]);
        let provider = InMemoryFileProvider::new(files);

        let info = get_workspace_info(&provider, Path::new("/repo")).unwrap();
        assert!(info.errors.is_empty());
        assert!(info.packages.contains_key("a/b/c/d/e/f/g/h"));
        assert!(!info.packages.contains_key("a/b/c/d/e/f/g/h/i"));
    }

    #[test]
    fn test_package_url_for_path_uses_most_specific_package() {
        let files = HashMap::from([
            (
                "/repo/pcb.toml".to_string(),
                "[workspace]\npcb-version = \"0.4\"\n".to_string(),
            ),
            (
                "/repo/modules/parent/pcb.toml".to_string(),
                "[dependencies]\n".to_string(),
            ),
            (
                "/repo/modules/parent/child/pcb.toml".to_string(),
                "[dependencies]\n".to_string(),
            ),
            (
                "/repo/modules/parent/child/board.zen".to_string(),
                "".to_string(),
            ),
        ]);
        let provider = InMemoryFileProvider::new(files);

        let info = get_workspace_info(&provider, Path::new("/repo")).unwrap();

        assert_eq!(
            info.package_url_for_path(&provider, Path::new("/repo/modules/parent/child/board.zen")),
            Some("modules/parent/child")
        );
        assert_eq!(
            info.package_url_for_path(&provider, Path::new("/repo/modules/parent/local.zen")),
            Some("modules/parent")
        );
        assert_eq!(
            info.package_url_for_path(&provider, Path::new("/repo/modules/parental/board.zen")),
            None
        );
    }

    #[test]
    fn test_workspace_preferred_marks_matching_packages() {
        let files = HashMap::from([
            (
                "/repo/pcb.toml".to_string(),
                r#"
[workspace]
pcb-version = "0.4"
preferred = ["components/preferred-part"]
"#
                .to_string(),
            ),
            (
                "/repo/components/preferred-part/pcb.toml".to_string(),
                r#"
[dependencies]
"github.com/diodeinc/stdlib" = "0.5.11"
"#
                .to_string(),
            ),
            (
                "/repo/modules/regular-module/pcb.toml".to_string(),
                r#"
[dependencies]
"github.com/diodeinc/stdlib" = "0.5.11"
"#
                .to_string(),
            ),
        ]);
        let provider = InMemoryFileProvider::new(files);

        let info = get_workspace_info(&provider, Path::new("/repo")).unwrap();
        assert!(
            info.packages["components/preferred-part"].preferred,
            "preferred package should be annotated"
        );
        assert!(
            !info.packages["modules/regular-module"].preferred,
            "non-preferred package should not be annotated"
        );
    }

    #[test]
    fn test_workspace_rejects_newer_required_pcb_version() {
        let (major, minor) = parse_pcb_version(&pcb_version_from_cargo()).unwrap();
        let required = format!("{}.{}", major, minor + 1);
        let files = HashMap::from([(
            "/repo/pcb.toml".to_string(),
            format!(
                r#"
[workspace]
pcb-version = "{}"
"#,
                required
            ),
        )]);
        let provider = InMemoryFileProvider::new(files);

        let err = get_workspace_info(&provider, Path::new("/repo"))
            .expect_err("expected workspace requiring a newer pcb minor version to fail");
        assert!(err.to_string().contains(&required));
    }
}
