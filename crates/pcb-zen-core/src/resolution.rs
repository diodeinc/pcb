//! Shared dependency resolution logic (native and WASM).

use std::collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use semver::Version;

use crate::FileProvider;
use crate::config::{DependencyDetail, DependencySpec, ManifestPart, PcbToml};
use crate::workspace::{LOCAL_WORKSPACE_ROOT_URL, WorkspaceInfo, package_url_covers};
use crate::{STDLIB_MODULE_PATH, is_stdlib_module_path, parse_relaxed_version};

fn canonical_or(file_provider: &dyn FileProvider, path: &Path) -> PathBuf {
    file_provider
        .canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Stable identity for package-local evaluation state so eval caches only share
/// modules when package identity and resolved deps match.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PackageScopeKey {
    package_identity: String,
    deps: Vec<(String, PathBuf)>,
}

impl PackageScopeKey {
    fn frozen(package: &FrozenPackage) -> Self {
        Self {
            package_identity: package.identity.display(),
            deps: package
                .deps
                .iter()
                .map(|(dep, path)| (dep.clone(), path.clone()))
                .collect(),
        }
    }
}

/// Read-only view over a file's frozen package resolution scope.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResolvedPackageScope<'a> {
    root: &'a Path,
    package: &'a FrozenPackage,
}

impl<'a> ResolvedPackageScope<'a> {
    fn frozen(root: &'a Path, package: &'a FrozenPackage) -> Self {
        Self { root, package }
    }

    pub(crate) fn root(&self) -> &'a Path {
        self.root
    }

    pub(crate) fn package_url(&self) -> Option<&'a str> {
        self.package.identity.package_url()
    }

    pub(crate) fn display(&self) -> String {
        self.package.identity.display()
    }

    pub(crate) fn load_cache_key(&self) -> PackageScopeKey {
        PackageScopeKey::frozen(self.package)
    }

    pub(crate) fn expand_alias(&self, alias: &str) -> Option<&'a str> {
        self.package
            .deps
            .keys()
            .find(|url| url.rsplit('/').next() == Some(alias))
            .map(String::as_str)
    }

    pub(crate) fn resolve_package_url(&self, full_url: &str) -> Option<PackageUrlResolution<'a>> {
        let own_url = self
            .package_url()
            .filter(|url| package_url_covers(url, full_url));
        let dep = self
            .package
            .deps
            .iter()
            .filter(|(dep_url, _)| package_url_covers(dep_url, full_url))
            .max_by_key(|(dep_url, _)| dep_url.len());

        match (own_url, dep) {
            (_, Some((dep_url, root))) if own_url.is_none_or(|own| dep_url.len() > own.len()) => {
                Some(PackageUrlResolution::Dependency {
                    dep_url: dep_url.as_str(),
                    root: root.as_path(),
                })
            }
            (Some(_), _) => Some(PackageUrlResolution::OwnPackage),
            _ => None,
        }
    }
}

pub(crate) enum PackageUrlResolution<'a> {
    OwnPackage,
    Dependency { dep_url: &'a str, root: &'a Path },
}

/// Compute the semver family (`v0.<minor>` for 0.x, `v<major>` for 1.x+).
pub fn semver_family(v: &Version) -> String {
    format!("v{}", compatibility_lane(v))
}

/// Module line identifier for MVS grouping.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModuleLine {
    pub path: String,
    pub family: String,
}

impl ModuleLine {
    pub fn new(path: String, version: &Version) -> Self {
        Self {
            path,
            family: semver_family(version),
        }
    }
}

/// Trait for resolving dependency package paths.
pub trait PackagePathResolver {
    fn resolve_package(&self, module_path: &str, version: &str) -> Option<PathBuf>;
    fn selected_versions(&self) -> &HashMap<ModuleLine, Version>;

    fn resolve_selected_package(
        &self,
        module_path: &str,
        detail: &DependencyDetail,
    ) -> Option<PathBuf> {
        let version = select_version_for_detail(module_path, detail, self.selected_versions())?;
        self.resolve_package(module_path, &version)
    }
}

pub fn pseudo_matches_rev(version: &Version, rev: &str) -> bool {
    version
        .pre
        .as_str()
        .strip_prefix("0.")
        .and_then(|s| s.rsplit_once('-'))
        .is_some_and(|(_, commit)| commit.starts_with(rev) || rev.starts_with(commit))
}

pub fn select_version_for_detail(
    module_path: &str,
    detail: &DependencyDetail,
    selected: &HashMap<ModuleLine, Version>,
) -> Option<String> {
    if let Some(version) = &detail.version {
        return Some(version.clone());
    }
    let candidates: Vec<&Version> = selected
        .iter()
        .filter(|(line, _)| line.path == module_path)
        .map(|(_, v)| v)
        .collect();
    if let Some(rev) = detail.rev.as_deref()
        && let Some(version) = candidates.iter().find(|v| pseudo_matches_rev(v, rev))
    {
        return Some(version.to_string());
    }
    candidates.into_iter().max().map(ToString::to_string)
}

/// Build the package coordinate → absolute root directory mapping.
pub fn build_package_roots<'a>(
    workspace_info: &WorkspaceInfo,
    dependency_maps: impl IntoIterator<Item = &'a BTreeMap<String, PathBuf>>,
) -> BTreeMap<String, PathBuf> {
    let mut roots = BTreeMap::from([(
        STDLIB_MODULE_PATH.to_string(),
        workspace_info.workspace_stdlib_dir(),
    )]);

    let mut has_root_package = false;
    for (url, pkg) in workspace_info.all_packages() {
        has_root_package |= pkg.rel_path.as_os_str().is_empty();
        roots.insert(url.clone(), pkg.dir(&workspace_info.root));
    }
    if !has_root_package {
        roots.insert(
            LOCAL_WORKSPACE_ROOT_URL.to_string(),
            workspace_info.root.clone(),
        );
    }

    for deps in dependency_maps {
        for (module_path, dep_root) in deps {
            if let Some(version) = dep_root.file_name().and_then(|f| f.to_str())
                && dep_root
                    .parent()
                    .is_some_and(|p| p.ends_with(Path::new(module_path)))
            {
                roots
                    .entry(format!("{module_path}@{version}"))
                    .or_insert_with(|| dep_root.clone());
            }
        }
    }

    roots
}

fn resolve_package_deps<R: PackagePathResolver>(
    resolver: &R,
    workspace: &WorkspaceInfo,
    base_dir: &Path,
    config: &PcbToml,
) -> BTreeMap<String, PathBuf> {
    config
        .dependencies
        .direct
        .iter()
        .filter_map(|(url, spec)| {
            let path = if let DependencySpec::Detailed(d) = spec
                && let Some(path_str) = &d.path
            {
                Some(base_dir.join(path_str))
            } else if let Some(member) = workspace.package(url) {
                Some(member.dir(&workspace.root))
            } else {
                match spec {
                    DependencySpec::Version(v) => resolver.resolve_package(url, v),
                    DependencySpec::Detailed(d) => resolver.resolve_selected_package(url, d),
                }
            };
            path.map(|p| (url.clone(), p))
        })
        .collect()
}

/// Path resolver that only looks in the vendor directory (used by WASM).
pub struct VendoredPathResolver {
    vendor_dir: PathBuf,
    closure: HashMap<ModuleLine, Version>,
}

impl VendoredPathResolver {
    pub fn closure(&self) -> &HashMap<ModuleLine, Version> {
        &self.closure
    }

    pub fn from_selected_versions(
        vendor_dir: PathBuf,
        closure: HashMap<ModuleLine, Version>,
    ) -> Self {
        Self {
            vendor_dir,
            closure,
        }
    }
}

impl PackagePathResolver for VendoredPathResolver {
    fn resolve_package(&self, module_path: &str, version: &str) -> Option<PathBuf> {
        if let Ok(ver) = Version::parse(version)
            && let Some(selected) = self
                .closure
                .get(&ModuleLine::new(module_path.to_string(), &ver))
        {
            return Some(self.vendor_dir.join(module_path).join(selected.to_string()));
        }
        Some(self.vendor_dir.join(module_path).join(version))
    }

    fn selected_versions(&self) -> &HashMap<ModuleLine, Version> {
        &self.closure
    }
}

/// Build the per-package resolution map for workspace packages and all packages in the closure.
pub fn build_resolution_map<F: FileProvider, R: PackagePathResolver>(
    file_provider: &F,
    resolver: &R,
    workspace: &WorkspaceInfo,
    closure: &HashMap<ModuleLine, Version>,
) -> HashMap<PathBuf, BTreeMap<String, PathBuf>> {
    let mut results: HashMap<PathBuf, BTreeMap<String, PathBuf>> = workspace
        .all_packages()
        .map(|(_, pkg)| {
            let dir = pkg.dir(&workspace.root);
            let deps = resolve_package_deps(resolver, workspace, &dir, &pkg.config);
            (dir, deps)
        })
        .collect();

    results.entry(workspace.root.clone()).or_insert_with(|| {
        workspace
            .config
            .as_ref()
            .map(|c| resolve_package_deps(resolver, workspace, &workspace.root, c))
            .unwrap_or_default()
    });

    for (line, version) in closure {
        let Some(pkg_path) = resolver.resolve_package(&line.path, &version.to_string()) else {
            continue;
        };
        if results.contains_key(&pkg_path) {
            continue;
        }
        if let Ok(content) = file_provider.read_file(&pkg_path.join("pcb.toml"))
            && let Ok(config) = PcbToml::parse(&content)
        {
            results.insert(
                pkg_path.clone(),
                resolve_package_deps(resolver, workspace, &pkg_path, &config),
            );
        }
    }

    results
}

/// Frozen resolution maps keyed by root package URL.
pub type FrozenResolutionSet = BTreeMap<String, FrozenResolutionMap>;

/// Frozen package-local resolution table for one root package.
#[derive(Debug, Clone)]
pub struct FrozenResolutionMap {
    pub selected_remote: BTreeMap<FrozenDepId, Version>,
    pub packages: BTreeMap<PathBuf, FrozenPackage>,
}

impl FrozenResolutionMap {
    pub fn package_for_file(&self, file: &Path) -> Option<(&PathBuf, &FrozenPackage)> {
        file.ancestors()
            .find_map(|dir| self.packages.get_key_value(dir))
    }

    fn canonicalize_keys(&mut self, file_provider: &dyn FileProvider) {
        self.packages = self
            .packages
            .iter()
            .map(|(root, package)| {
                let deps = package
                    .deps
                    .iter()
                    .map(|(dep, path)| (dep.clone(), canonical_or(file_provider, path)))
                    .collect();
                (
                    canonical_or(file_provider, root),
                    FrozenPackage {
                        identity: package.identity.clone(),
                        deps,
                        parts: package.parts.clone(),
                    },
                )
            })
            .collect();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct FrozenDepId {
    pub path: String,
    pub lane: String,
}

impl FrozenDepId {
    pub fn new(path: impl Into<String>, lane: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            lane: lane.into(),
        }
    }

    pub fn for_version(path: impl Into<String>, version: &Version) -> Self {
        Self::new(path, compatibility_lane(version))
    }

    pub fn indirect_key(&self) -> String {
        format!("{}@{}", self.path, self.lane)
    }
}

pub fn compatibility_lane(version: &Version) -> String {
    if version.major == 0 {
        format!("0.{}", version.minor)
    } else {
        version.major.to_string()
    }
}

pub fn parse_lane_qualified_key(raw: &str) -> Result<FrozenDepId> {
    let Some((path, lane)) = raw
        .rsplit_once('@')
        .filter(|(p, l)| !p.is_empty() && !l.is_empty())
    else {
        bail!("Expected lane-qualified dependency key '<module>@<lane>', got '{raw}'");
    };
    Ok(FrozenDepId::new(path, lane))
}

pub fn selected_remote_from_hydrated_manifest(
    workspace: &WorkspaceInfo,
    package_url: &str,
) -> Result<BTreeMap<FrozenDepId, Version>> {
    let default_config;
    let config = if let Some(package) = workspace.package(package_url) {
        &package.config
    } else if workspace.packages.is_empty() && package_url == LOCAL_WORKSPACE_ROOT_URL {
        default_config = PcbToml::default();
        workspace.config.as_ref().unwrap_or(&default_config)
    } else {
        bail!("Unknown workspace package {package_url}");
    };

    let mut selected = BTreeMap::new();
    let ws_base = workspace.workspace_base_url();
    for (dep_url, spec) in &config.dependencies.direct {
        let is_remote = !is_stdlib_module_path(dep_url)
            && workspace.package_url_for_url(dep_url).is_none()
            && ws_base.as_deref() != Some(dep_url.as_str())
            && !matches!(spec, DependencySpec::Detailed(d) if d.path.is_some());
        if is_remote {
            let version = exact_manifest_version(dep_url, spec)?;
            selected.insert(FrozenDepId::for_version(dep_url.clone(), &version), version);
        }
    }

    for (raw_key, spec) in &config.dependencies.indirect {
        let dep_id = parse_lane_qualified_key(raw_key)?;
        let version = exact_manifest_version(raw_key, spec)?;
        let expected_lane = compatibility_lane(&version);
        if dep_id.lane != expected_lane {
            bail!(
                "Indirect dependency {raw_key} resolves to lane {expected_lane}, not {}",
                dep_id.lane
            );
        }
        // Sibling packages recorded for outside consumers resolve locally here.
        if workspace.package(&dep_id.path).is_some()
            || ws_base.as_deref() == Some(dep_id.path.as_str())
        {
            continue;
        }
        selected.insert(dep_id, version);
    }

    Ok(selected)
}

/// The exact version a hydrated manifest pins `dep_url` to.
pub fn exact_manifest_version(dep_url: &str, spec: &DependencySpec) -> Result<Version> {
    let raw = match spec {
        DependencySpec::Version(v) => v,
        DependencySpec::Detailed(d) => d.version.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "Dependency {dep_url} must specify an exact version; run `pcb sync` to update dependency versions"
            )
        })?,
    };
    parse_relaxed_version(raw)
        .ok_or_else(|| anyhow::anyhow!("Dependency {dep_url} has invalid version '{raw}'"))
}

#[derive(Debug, Clone)]
pub struct FrozenPackage {
    pub identity: FrozenPackageIdentity,
    pub deps: BTreeMap<String, PathBuf>,
    pub parts: Vec<ManifestPart>,
}

#[derive(Debug, Clone)]
pub enum FrozenPackageIdentity {
    Workspace(String),
    Remote {
        dep_id: FrozenDepId,
        version: Version,
    },
    Stdlib,
}

impl FrozenPackageIdentity {
    pub fn display(&self) -> String {
        match self {
            Self::Workspace(url) => url.clone(),
            Self::Remote { dep_id, version } => {
                format!("{}@{} = {version}", dep_id.path, dep_id.lane)
            }
            Self::Stdlib => STDLIB_MODULE_PATH.to_string(),
        }
    }

    pub fn package_url(&self) -> Option<&str> {
        Some(match self {
            Self::Workspace(url) => url,
            Self::Remote { dep_id, .. } => &dep_id.path,
            Self::Stdlib => STDLIB_MODULE_PATH,
        })
    }
}

/// Result of dependency resolution (data-only; constructed in `pcb-zen`).
#[derive(Debug, Clone)]
pub struct ResolutionResult {
    pub workspace_info: WorkspaceInfo,
    resolution: FrozenResolutionSet,
    /// `package://` `.kicad_sym` URI -> ordered list of declared manifest parts.
    pub symbol_parts: HashMap<String, Vec<ManifestPart>>,
    indexes: Arc<PackageIndexes>,
}

/// Precomputed lookup tables so package-ownership queries walk ancestors instead of scanning.
#[derive(Debug, Default)]
struct PackageIndexes {
    package_roots: BTreeMap<String, PathBuf>,
    workspace_package_roots: BTreeMap<String, PathBuf>,
    root_coords: HashMap<PathBuf, String>,
    file_roots: HashMap<PathBuf, String>,
    rel_dirs: HashMap<PathBuf, String>,
}

impl PackageIndexes {
    fn new(workspace_info: &WorkspaceInfo, resolution: &FrozenResolutionSet) -> Self {
        let dep_maps = resolution
            .values()
            .flat_map(|r| r.packages.values())
            .map(|p| &p.deps);
        let package_roots = build_package_roots(workspace_info, dep_maps);
        let workspace_package_roots: BTreeMap<String, PathBuf> = package_roots
            .iter()
            .map(|(coord, root)| (coord.clone(), workspace_cache_path(workspace_info, root)))
            .collect();

        // Later coordinate wins on duplicate root paths; also index canonical stdlib targets.
        let canonical_stdlib_roots = resolution
            .values()
            .flat_map(|map| &map.packages)
            .filter(|(_, pkg)| matches!(pkg.identity, FrozenPackageIdentity::Stdlib))
            .map(|(root, _)| (root.clone(), STDLIB_MODULE_PATH.to_string()));
        let root_coords = workspace_package_roots
            .iter()
            .map(|(coord, root)| (root.clone(), coord.clone()))
            .chain(canonical_stdlib_roots)
            .collect();

        let mut inferred_roots: HashMap<PathBuf, Option<(String, PackageScopeKey)>> =
            HashMap::new();
        let mut own_roots = HashMap::new();
        for (root_package, map) in resolution {
            for (root, package) in &map.packages {
                let scope = PackageScopeKey::frozen(package);
                match inferred_roots.entry(root.clone()) {
                    Entry::Vacant(e) => {
                        e.insert(Some((root_package.clone(), scope)));
                    }
                    Entry::Occupied(mut e)
                        if e.get().as_ref().is_some_and(|(_, c)| c != &scope) =>
                    {
                        e.insert(None);
                    }
                    Entry::Occupied(_) => {}
                }
                if matches!(&package.identity, FrozenPackageIdentity::Workspace(u) if u == root_package)
                {
                    own_roots.insert(root.clone(), root_package.clone());
                }
            }
        }
        let mut file_roots: HashMap<_, _> = inferred_roots
            .into_iter()
            .filter_map(|(root, cand)| cand.map(|(rp, _)| (root, rp)))
            .collect();
        file_roots.extend(own_roots);

        let rel_dirs = workspace_info
            .all_packages()
            .map(|(url, pkg)| (pkg.rel_path.clone(), url.clone()))
            .collect();

        Self {
            package_roots,
            workspace_package_roots,
            root_coords,
            file_roots,
            rel_dirs,
        }
    }
}

fn workspace_cache_path(workspace_info: &WorkspaceInfo, path: &Path) -> PathBuf {
    if workspace_info.cache_dir.as_os_str().is_empty() {
        return path.to_path_buf();
    }
    path.strip_prefix(&workspace_info.cache_dir)
        .map(|rel| workspace_info.workspace_cache_dir().join(rel))
        .unwrap_or_else(|_| path.to_path_buf())
}

impl ResolutionResult {
    pub fn frozen(
        workspace_info: WorkspaceInfo,
        resolution: FrozenResolutionSet,
        symbol_parts: HashMap<String, Vec<ManifestPart>>,
    ) -> Self {
        let indexes = Arc::new(PackageIndexes::new(&workspace_info, &resolution));
        Self {
            workspace_info,
            resolution,
            symbol_parts,
            indexes,
        }
    }

    pub fn empty() -> Self {
        Self::frozen(
            WorkspaceInfo {
                root: PathBuf::new(),
                cache_dir: PathBuf::new(),
                config: None,
                packages: BTreeMap::new(),
                outside_packages: BTreeMap::new(),
                errors: vec![],
            },
            FrozenResolutionSet::new(),
            HashMap::new(),
        )
    }

    pub(crate) fn package_scope_for_file<'a>(
        &'a self,
        file: &Path,
        active_root_package: Option<&str>,
    ) -> Option<ResolvedPackageScope<'a>> {
        let (root, package) = self
            .frozen_root(active_root_package?)?
            .package_for_file(file)?;
        Some(ResolvedPackageScope::frozen(root, package))
    }

    pub(crate) fn package_url_for_file(
        &self,
        file: &Path,
        active_root_package: Option<&str>,
        file_provider: &dyn FileProvider,
    ) -> Option<String> {
        let scope = self.package_scope_for_file(file, active_root_package)?;
        let package_url = scope.package_url()?;
        let canonical_root = canonical_or(file_provider, scope.root());
        let rel = file
            .strip_prefix(&canonical_root)
            .or_else(|_| file.strip_prefix(scope.root()))
            .unwrap_or(Path::new(""));
        Some(if rel.as_os_str().is_empty() {
            package_url.to_string()
        } else {
            format!("{package_url}/{}", rel.display())
        })
    }

    pub(crate) fn load_cache_scope_key_for_file(
        &self,
        file: &Path,
        active_root_package: Option<&str>,
    ) -> Option<PackageScopeKey> {
        self.package_scope_for_file(file, active_root_package)
            .map(|scope| scope.load_cache_key())
    }

    pub fn canonicalize_keys(&mut self, file_provider: &dyn FileProvider) {
        if !self.workspace_info.cache_dir.as_os_str().is_empty() {
            self.workspace_info.cache_dir =
                canonical_or(file_provider, &self.workspace_info.cache_dir);
        }
        for resolution in self.resolution.values_mut() {
            resolution.canonicalize_keys(file_provider);
        }
        self.indexes = Arc::new(PackageIndexes::new(&self.workspace_info, &self.resolution));
    }

    pub(crate) fn workspace_package_url_for_path(
        &self,
        file_provider: &dyn FileProvider,
        path: &Path,
    ) -> Option<&str> {
        let canonical_root = canonical_or(file_provider, &self.workspace_info.root);
        let canonical_path = canonical_or(file_provider, path);
        // `rel_path` is absolute for packages outside the workspace.
        canonical_path
            .strip_prefix(&canonical_root)
            .unwrap_or(&canonical_path)
            .ancestors()
            .find_map(|dir| self.indexes.rel_dirs.get(dir))
            .map(String::as_str)
    }

    /// URL of an existing file, taken from the workspace package that contains it.
    pub(crate) fn workspace_url_for_file(
        &self,
        file_provider: &dyn FileProvider,
        file: &Path,
    ) -> Option<String> {
        let url = self.workspace_package_url_for_path(file_provider, file)?;
        let dir = self
            .workspace_info
            .package(url)?
            .dir(&self.workspace_info.root);
        let rel = file.strip_prefix(canonical_or(file_provider, &dir)).ok()?;
        file_provider
            .exists(file)
            .then(|| format!("{url}/{}", rel.to_string_lossy().replace('\\', "/")))
    }

    pub fn package_roots(&self) -> BTreeMap<String, PathBuf> {
        self.indexes.workspace_package_roots.clone()
    }

    pub fn remote_package_versions(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut package_versions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for resolution in self.resolution.values() {
            for (dep_id, version) in &resolution.selected_remote {
                package_versions
                    .entry(dep_id.path.clone())
                    .or_default()
                    .insert(version.to_string());
            }
        }
        package_versions
    }

    pub fn frozen_root(&self, package_url: &str) -> Option<&FrozenResolutionMap> {
        self.resolution.get(package_url)
    }

    pub(crate) fn contains_path(&self, file_provider: &dyn FileProvider, path: &Path) -> bool {
        let root = &self.workspace_info.root;
        let in_workspace =
            !root.as_os_str().is_empty() && path.starts_with(canonical_or(file_provider, root));
        in_workspace
            || self
                .resolution
                .values()
                .any(|map| map.package_for_file(path).is_some())
    }

    pub fn frozen_root_for_file(&self, file: &Path) -> Option<(&str, &FrozenResolutionMap)> {
        file.ancestors().find_map(|dir| {
            let root_package = self.indexes.file_roots.get(dir)?;
            let resolution = self.resolution.get(root_package)?;
            let (root, _) = resolution.package_for_file(file)?;
            (root == dir).then_some((root_package.as_str(), resolution))
        })
    }

    pub fn resolve_package_uri(&self, uri: &str) -> anyhow::Result<PathBuf> {
        if let Some(reference) = uri.strip_prefix(pcb_sch::PACKAGE_URI_PREFIX) {
            let canonical = crate::package_url::canonicalize_package_reference(reference);
            if canonical != reference
                && let Ok(path) = pcb_sch::resolve_package_uri(
                    &format!("{}{canonical}", pcb_sch::PACKAGE_URI_PREFIX),
                    &self.indexes.package_roots,
                )
            {
                return Ok(path);
            }
        }
        pcb_sch::resolve_package_uri(uri, &self.indexes.package_roots)
    }

    pub fn is_workspace_uri(&self, uri: &str) -> bool {
        let Some(reference) = uri.strip_prefix(pcb_sch::PACKAGE_URI_PREFIX) else {
            return false;
        };
        let owner = [reference]
            .into_iter()
            .chain(
                reference
                    .rmatch_indices('/')
                    .map(|(end, _)| &reference[..end]),
            )
            .find(|coord| self.indexes.package_roots.contains_key(*coord));
        owner.is_some_and(|coord| {
            coord == LOCAL_WORKSPACE_ROOT_URL || self.workspace_info.packages.contains_key(coord)
        })
    }

    pub fn is_workspace_file(&self, file: &Path) -> bool {
        self.format_package_uri(file)
            .is_some_and(|uri| self.is_workspace_uri(&uri))
    }

    pub fn format_package_uri(&self, abs: &Path) -> Option<String> {
        let effective_abs = workspace_cache_path(&self.workspace_info, abs);
        let (root, coord) = effective_abs
            .ancestors()
            .find_map(|dir| self.indexes.root_coords.get(dir).map(|coord| (dir, coord)))?;
        pcb_sch::package_uri(coord, effective_abs.strip_prefix(root).ok()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InMemoryFileProvider;
    use crate::config::DependencyDetail;

    #[test]
    fn resolves_nested_package_url() {
        let nested_root = PathBuf::from("/workspace/boards/demo/modules/usb");
        let package = FrozenPackage {
            identity: FrozenPackageIdentity::Workspace("github.com/acme/repo/boards/demo".into()),
            deps: BTreeMap::from([(
                "github.com/acme/repo/boards/demo/modules/usb".into(),
                nested_root.clone(),
            )]),
            parts: Vec::new(),
        };
        let scope = ResolvedPackageScope::frozen(Path::new("/workspace/boards/demo"), &package);

        let resolved =
            scope.resolve_package_url("github.com/acme/repo/boards/demo/modules/usb/Usb.zen");

        match resolved {
            Some(PackageUrlResolution::Dependency { dep_url, root }) => {
                assert_eq!(dep_url, "github.com/acme/repo/boards/demo/modules/usb");
                assert_eq!(root, nested_root.as_path());
            }
            _ => panic!("expected nested dependency resolution"),
        }

        let resolved = scope.resolve_package_url("github.com/acme/repo/boards/demo/src/Main.zen");

        assert!(matches!(resolved, Some(PackageUrlResolution::OwnPackage)));
    }

    #[test]
    fn package_roots_reflect_frozen_dependency_roots() {
        let dep_root = PathBuf::from("/cache/github.com/acme/dep/1.2.3");
        let dep_coord = "github.com/acme/dep@1.2.3";
        let result = ResolutionResult::frozen(
            WorkspaceInfo {
                root: PathBuf::from("/workspace"),
                cache_dir: PathBuf::new(),
                config: None,
                packages: BTreeMap::new(),
                outside_packages: BTreeMap::new(),
                errors: vec![],
            },
            BTreeMap::from([(
                "github.com/acme/root".into(),
                FrozenResolutionMap {
                    selected_remote: BTreeMap::new(),
                    packages: BTreeMap::from([(
                        PathBuf::from("/workspace"),
                        FrozenPackage {
                            identity: FrozenPackageIdentity::Workspace(
                                "github.com/acme/root".into(),
                            ),
                            deps: BTreeMap::from([(
                                "github.com/acme/dep".into(),
                                dep_root.clone(),
                            )]),
                            parts: Vec::new(),
                        },
                    )]),
                },
            )]),
            HashMap::new(),
        );

        assert_eq!(result.package_roots().get(dep_coord), Some(&dep_root));
    }

    #[test]
    fn workspace_uri_excludes_dependencies_published_under_a_workspace_url() {
        let workspace_url = "github.com/acme/main";
        let package = crate::workspace::WorkspacePackage {
            rel_path: PathBuf::new(),
            config: Default::default(),
            version: None,
            published_at: None,
            preferred: false,
            dirty: false,
            entrypoints: Vec::new(),
            symbol_files: Vec::new(),
        };
        let result = ResolutionResult::frozen(
            WorkspaceInfo {
                root: PathBuf::from("/workspace"),
                cache_dir: PathBuf::new(),
                config: None,
                packages: BTreeMap::from([(workspace_url.to_string(), package)]),
                outside_packages: BTreeMap::new(),
                errors: vec![],
            },
            BTreeMap::from([(
                workspace_url.to_string(),
                FrozenResolutionMap {
                    selected_remote: BTreeMap::new(),
                    packages: BTreeMap::from([(
                        PathBuf::from("/workspace"),
                        FrozenPackage {
                            identity: FrozenPackageIdentity::Workspace(workspace_url.into()),
                            deps: BTreeMap::from([(
                                "github.com/acme/main/parts".into(),
                                PathBuf::from("/cache/github.com/acme/main/parts/1.0.0"),
                            )]),
                            parts: Vec::new(),
                        },
                    )]),
                },
            )]),
            HashMap::new(),
        );

        assert!(result.is_workspace_uri("package://github.com/acme/main/parts/Part.kicad_sym"));
        assert!(
            !result.is_workspace_uri("package://github.com/acme/main/parts@1.0.0/Part.kicad_sym")
        );
        assert!(!result.is_workspace_uri("package://stdlib/kicad-symbols/Device.kicad_sym"));
    }

    #[test]
    fn package_uri_prefers_migrated_registry_alias_with_legacy_fallback() {
        fn result_for(dep: String) -> (ResolutionResult, PathBuf) {
            let dep_root = PathBuf::from("/cache").join(&dep).join("1.2.3");
            let result = ResolutionResult::frozen(
                WorkspaceInfo {
                    root: PathBuf::from("/workspace"),
                    cache_dir: PathBuf::new(),
                    config: None,
                    packages: BTreeMap::new(),
                    outside_packages: BTreeMap::new(),
                    errors: vec![],
                },
                BTreeMap::from([(
                    "github.com/acme/root".into(),
                    FrozenResolutionMap {
                        selected_remote: BTreeMap::new(),
                        packages: BTreeMap::from([(
                            PathBuf::from("/workspace"),
                            FrozenPackage {
                                identity: FrozenPackageIdentity::Workspace(
                                    "github.com/acme/root".into(),
                                ),
                                deps: BTreeMap::from([(dep, dep_root.clone())]),
                                parts: Vec::new(),
                            },
                        )]),
                    },
                )]),
                HashMap::new(),
            );
            (result, dep_root)
        }

        let legacy_uri = format!(
            "package://{}/components/Foo@1.2.3/Foo.kicad_mod",
            crate::package_url::LEGACY_REGISTRY_REPOSITORY
        );

        let canonical_dep =
            crate::package_url::CANONICAL_REGISTRY_REPOSITORY.to_string() + "/components/Foo";
        let (result, dep_root) = result_for(canonical_dep);
        assert_eq!(
            result.resolve_package_uri(&legacy_uri).unwrap(),
            dep_root.join("Foo.kicad_mod")
        );

        let legacy_dep =
            crate::package_url::LEGACY_REGISTRY_REPOSITORY.to_string() + "/components/Foo";
        let (result, dep_root) = result_for(legacy_dep);
        assert_eq!(
            result.resolve_package_uri(&legacy_uri).unwrap(),
            dep_root.join("Foo.kicad_mod")
        );
    }

    #[test]
    fn frozen_root_for_file_uses_frozen_package_roots() {
        let result = ResolutionResult::frozen(
            WorkspaceInfo {
                root: PathBuf::from("/workspace"),
                cache_dir: PathBuf::new(),
                config: None,
                packages: BTreeMap::new(),
                outside_packages: BTreeMap::new(),
                errors: vec![],
            },
            BTreeMap::from([(
                LOCAL_WORKSPACE_ROOT_URL.to_string(),
                FrozenResolutionMap {
                    selected_remote: BTreeMap::new(),
                    packages: BTreeMap::from([(
                        PathBuf::from("/private/workspace"),
                        FrozenPackage {
                            identity: FrozenPackageIdentity::Workspace(
                                LOCAL_WORKSPACE_ROOT_URL.to_string(),
                            ),
                            deps: BTreeMap::new(),
                            parts: Vec::new(),
                        },
                    )]),
                },
            )]),
            HashMap::new(),
        );

        assert_eq!(
            result
                .frozen_root_for_file(Path::new("/private/workspace/Board.zen"))
                .map(|(package_url, _)| package_url),
            Some(LOCAL_WORKSPACE_ROOT_URL)
        );
    }

    #[test]
    fn frozen_scope_is_inferred_when_package_local() {
        let shared_root = PathBuf::from("/cache/github.com/acme/shared/1.0.0");
        let shared_package = FrozenPackage {
            identity: FrozenPackageIdentity::Remote {
                dep_id: FrozenDepId {
                    path: "github.com/acme/shared".into(),
                    lane: "v1".into(),
                },
                version: Version::parse("1.0.0").unwrap(),
            },
            deps: BTreeMap::from([(
                "github.com/acme/base".into(),
                PathBuf::from("/cache/github.com/acme/base/1.0.0"),
            )]),
            parts: Vec::new(),
        };
        let resolution = ResolutionResult::frozen(
            WorkspaceInfo {
                root: PathBuf::from("/workspace"),
                cache_dir: PathBuf::new(),
                config: None,
                packages: BTreeMap::new(),
                outside_packages: BTreeMap::new(),
                errors: vec![],
            },
            BTreeMap::from([
                (
                    "github.com/acme/root-a".into(),
                    FrozenResolutionMap {
                        selected_remote: BTreeMap::new(),
                        packages: BTreeMap::from([(shared_root.clone(), shared_package.clone())]),
                    },
                ),
                (
                    "github.com/acme/root-b".into(),
                    FrozenResolutionMap {
                        selected_remote: BTreeMap::new(),
                        packages: BTreeMap::from([(shared_root.clone(), shared_package.clone())]),
                    },
                ),
            ]),
            HashMap::new(),
        );
        let file = shared_root.join("lib.zen");

        assert_eq!(
            resolution.load_cache_scope_key_for_file(&file, Some("github.com/acme/root-a"),),
            resolution.load_cache_scope_key_for_file(&file, Some("github.com/acme/root-b"),)
        );
        let (inferred_root, _) = resolution
            .frozen_root_for_file(&file)
            .expect("equivalent package scopes should have a canonical root");
        assert_eq!(
            resolution.load_cache_scope_key_for_file(&file, Some(inferred_root)),
            resolution.load_cache_scope_key_for_file(&file, Some("github.com/acme/root-a"),)
        );
    }

    #[test]
    fn frozen_scope_cache_key_changes_with_package_deps() {
        let shared_root = PathBuf::from("/cache/github.com/acme/shared/1.0.0");
        let package_with_dep = |dep_root: &str| FrozenPackage {
            identity: FrozenPackageIdentity::Remote {
                dep_id: FrozenDepId {
                    path: "github.com/acme/shared".into(),
                    lane: "v1".into(),
                },
                version: Version::parse("1.0.0").unwrap(),
            },
            deps: BTreeMap::from([("github.com/acme/base".into(), PathBuf::from(dep_root))]),
            parts: Vec::new(),
        };
        let resolution = ResolutionResult::frozen(
            WorkspaceInfo {
                root: PathBuf::from("/workspace"),
                cache_dir: PathBuf::new(),
                config: None,
                packages: BTreeMap::new(),
                outside_packages: BTreeMap::new(),
                errors: vec![],
            },
            BTreeMap::from([
                (
                    "github.com/acme/root-a".into(),
                    FrozenResolutionMap {
                        selected_remote: BTreeMap::new(),
                        packages: BTreeMap::from([(
                            shared_root.clone(),
                            package_with_dep("/cache/github.com/acme/base/1.0.0"),
                        )]),
                    },
                ),
                (
                    "github.com/acme/root-b".into(),
                    FrozenResolutionMap {
                        selected_remote: BTreeMap::new(),
                        packages: BTreeMap::from([(
                            shared_root.clone(),
                            package_with_dep("/cache/github.com/acme/base/2.0.0"),
                        )]),
                    },
                ),
            ]),
            HashMap::new(),
        );
        let file = shared_root.join("lib.zen");

        assert_ne!(
            resolution.load_cache_scope_key_for_file(&file, Some("github.com/acme/root-a"),),
            resolution.load_cache_scope_key_for_file(&file, Some("github.com/acme/root-b"),)
        );
    }

    #[test]
    fn frozen_root_is_not_inferred_for_ambiguous_shared_package() {
        let shared_root = PathBuf::from("/cache/github.com/acme/shared/1.0.0");
        let package_with_dep = |dep_root: &str| FrozenPackage {
            identity: FrozenPackageIdentity::Remote {
                dep_id: FrozenDepId {
                    path: "github.com/acme/shared".into(),
                    lane: "v1".into(),
                },
                version: Version::parse("1.0.0").unwrap(),
            },
            deps: BTreeMap::from([("github.com/acme/base".into(), PathBuf::from(dep_root))]),
            parts: Vec::new(),
        };
        let resolution = ResolutionResult::frozen(
            WorkspaceInfo {
                root: PathBuf::from("/workspace"),
                cache_dir: PathBuf::new(),
                config: None,
                packages: BTreeMap::new(),
                outside_packages: BTreeMap::new(),
                errors: vec![],
            },
            BTreeMap::from([
                (
                    "github.com/acme/root-a".into(),
                    FrozenResolutionMap {
                        selected_remote: BTreeMap::new(),
                        packages: BTreeMap::from([(
                            shared_root.clone(),
                            package_with_dep("/cache/github.com/acme/base/1.0.0"),
                        )]),
                    },
                ),
                (
                    "github.com/acme/root-b".into(),
                    FrozenResolutionMap {
                        selected_remote: BTreeMap::new(),
                        packages: BTreeMap::from([(
                            shared_root.clone(),
                            package_with_dep("/cache/github.com/acme/base/2.0.0"),
                        )]),
                    },
                ),
            ]),
            HashMap::new(),
        );

        assert!(
            resolution
                .frozen_root_for_file(&shared_root.join("lib.zen"))
                .is_none()
        );
    }

    #[test]
    fn test_format_package_uri_cache_rewrite() {
        let workspace_root = PathBuf::from("/workspace");
        let global_cache = PathBuf::from("/Users/test/.pcb/cache");
        let workspace = WorkspaceInfo {
            root: workspace_root.clone(),
            cache_dir: global_cache.clone(),
            config: None,
            packages: BTreeMap::new(),
            outside_packages: BTreeMap::new(),
            errors: vec![],
        };

        let result =
            ResolutionResult::frozen(workspace, FrozenResolutionSet::new(), HashMap::new());

        let abs = workspace_root
            .join(".pcb")
            .join(STDLIB_MODULE_PATH)
            .join("test.kicad_mod");
        let uri = result.format_package_uri(&abs);
        assert_eq!(uri.as_deref(), Some("package://stdlib/test.kicad_mod"));
    }

    #[test]
    fn test_package_roots_include_workspace_fallback_for_standalone_files() {
        let workspace_root = PathBuf::from("/workspace");
        let result = ResolutionResult::frozen(
            WorkspaceInfo {
                root: workspace_root.clone(),
                cache_dir: PathBuf::new(),
                config: None,
                packages: BTreeMap::new(),
                outside_packages: BTreeMap::new(),
                errors: vec![],
            },
            FrozenResolutionSet::new(),
            HashMap::new(),
        );

        let abs = workspace_root.join("lib.kicad_sym");
        let uri = result.format_package_uri(&abs);
        assert_eq!(uri.as_deref(), Some("package://workspace/lib.kicad_sym"));
        assert_eq!(
            result.resolve_package_uri(uri.as_deref().unwrap()).unwrap(),
            abs
        );
    }

    #[test]
    fn test_rev_dep_uses_selected_path() {
        struct RecordingResolver {
            expected_version: String,
            resolved_path: PathBuf,
            closure: HashMap<ModuleLine, Version>,
        }

        impl PackagePathResolver for RecordingResolver {
            fn resolve_package(&self, module_path: &str, version: &str) -> Option<PathBuf> {
                (module_path == "code.diode.computer/diode/registry/modules/CastellatedHoles"
                    && version == self.expected_version)
                    .then_some(self.resolved_path.clone())
            }

            fn selected_versions(&self) -> &HashMap<ModuleLine, Version> {
                &self.closure
            }
        }

        let workspace_root = PathBuf::from("/workspace");
        let package_root = workspace_root.join("boards/IP0003");
        let dep_url = "code.diode.computer/diode/registry/modules/CastellatedHoles".to_string();
        let stable_version = Version::parse("0.3.1").unwrap();
        let pseudo_version =
            Version::parse("0.4.3-0.20260318022845-ef7e97a27f6e57783bfbeece051aa2d81a365ace")
                .unwrap();
        let resolved_path = PathBuf::from(format!("/cache/{}/{}", dep_url, pseudo_version));

        let workspace = WorkspaceInfo {
            root: workspace_root.clone(),
            cache_dir: PathBuf::new(),
            config: None,
            packages: BTreeMap::from([(
                "github.com/dioderobot/diode/boards/IP0003".to_string(),
                crate::workspace::WorkspacePackage {
                    rel_path: PathBuf::from("boards/IP0003"),
                    config: PcbToml {
                        dependencies: crate::config::DependencyTable {
                            direct: BTreeMap::from([(
                                dep_url.clone(),
                                DependencySpec::Detailed(DependencyDetail {
                                    version: None,
                                    branch: Some("diode/boards/IP0003".into()),
                                    rev: Some("ef7e97a27f6e57783bfbeece051aa2d81a365ace".into()),
                                    path: None,
                                }),
                            )]),
                            indirect: BTreeMap::new(),
                        },
                        ..PcbToml::default()
                    },
                    version: None,
                    published_at: None,
                    preferred: false,
                    dirty: false,
                    entrypoints: Vec::new(),
                    symbol_files: Vec::new(),
                },
            )]),
            outside_packages: BTreeMap::new(),
            errors: vec![],
        };
        let stable_line = ModuleLine::new(dep_url.clone(), &stable_version);
        let pseudo_line = ModuleLine::new(dep_url.clone(), &pseudo_version);
        let closure = HashMap::from([
            (stable_line, stable_version),
            (pseudo_line, pseudo_version.clone()),
        ]);
        let resolver = RecordingResolver {
            expected_version: pseudo_version.to_string(),
            resolved_path: resolved_path.clone(),
            closure: closure.clone(),
        };

        let results = build_resolution_map(
            &InMemoryFileProvider::new(HashMap::new()),
            &resolver,
            &workspace,
            &closure,
        );

        assert_eq!(
            results
                .get(&package_root)
                .and_then(|deps| deps.get(&dep_url))
                .cloned(),
            Some(resolved_path)
        );
    }

    #[test]
    fn test_rev_dep_ignores_non_pseudo_prerelease() {
        let dep = "code.diode.computer/diode/registry/modules/CastellatedHoles";
        let prerelease = Version::parse("1.0.0-alpha-1").unwrap();
        let pseudo =
            Version::parse("1.0.0-0.20260319233030-1cdbd386c7adffd8373fbedf7532122b55092108")
                .unwrap();
        let rev = "1cdbd386c7adffd8373fbedf7532122b55092108";
        let prerelease_line = ModuleLine::new(dep.to_string(), &prerelease);
        let pseudo_line = ModuleLine::new(dep.to_string(), &pseudo);
        let selected = HashMap::from([(prerelease_line, prerelease), (pseudo_line, pseudo)]);
        let detail = DependencyDetail {
            version: None,
            branch: Some("main".into()),
            rev: Some(rev.into()),
            path: None,
        };

        let version = select_version_for_detail(dep, &detail, &selected).unwrap();
        assert_eq!(
            version,
            "1.0.0-0.20260319233030-1cdbd386c7adffd8373fbedf7532122b55092108"
        );
    }
}
