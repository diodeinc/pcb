use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

use crate::cache_index::CacheIndex;
use anyhow::{Context, Result};
use pcb_zen_core::config::{DependencySpec, PcbToml};
use pcb_zen_core::{initial_package_version, is_stdlib_module_path, parse_relaxed_version};
use semver::Version;

use super::ResolvedDepId;
use super::manifest::ManifestLoader;
use super::materialize::materialize_selected;
use super::scan::{ScannedDirectDeps, WorkspacePackageIndex, scan_package_direct_deps};
use super::versions::SpecVersionResolver;

#[derive(Debug, Clone)]
pub struct PackageResolution {
    pub direct: BTreeMap<String, DependencySpec>,
    pub direct_remote_ids: BTreeSet<ResolvedDepId>,
    pub resolved_remote: BTreeMap<ResolvedDepId, Version>,
    /// Sibling workspace packages reached only through other siblings, at external pins.
    pub indirect_workspace: BTreeMap<ResolvedDepId, Version>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum DepGraphNode {
    Package(String),
    Remote {
        dep_id: ResolvedDepId,
        version: Version,
    },
}

impl DepGraphNode {
    pub fn display(&self) -> String {
        match self {
            Self::Package(url) => url.clone(),
            Self::Remote { dep_id, version } => format!("{}@{version}", dep_id.path),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DepGraph {
    root: DepGraphNode,
    edges: BTreeMap<DepGraphNode, BTreeSet<DepGraphNode>>,
}

impl DepGraph {
    fn new(root_package_url: &str) -> Self {
        Self {
            root: DepGraphNode::Package(root_package_url.to_string()),
            edges: BTreeMap::new(),
        }
    }

    fn add_edge(&mut self, from: DepGraphNode, to: DepGraphNode) {
        self.edges.entry(from).or_default().insert(to);
    }

    fn all_nodes(&self) -> impl Iterator<Item = &DepGraphNode> {
        self.edges.keys().chain(self.edges.values().flatten())
    }

    pub fn formatted_edges(&self) -> Vec<(String, String)> {
        self.edges
            .iter()
            .flat_map(|(from, children)| children.iter().map(|to| (from.display(), to.display())))
            .collect()
    }

    pub fn shortest_path_to(&self, target: &DepGraphNode) -> Option<Vec<DepGraphNode>> {
        let mut queue = VecDeque::from([self.root.clone()]);
        let mut parents = BTreeMap::from([(self.root.clone(), None)]);

        while let Some(node) = queue.pop_front() {
            if &node == target {
                let mut path = Vec::new();
                let mut current = Some(node);
                while let Some(n) = current {
                    current = parents.get(&n).cloned().flatten();
                    path.push(n);
                }
                path.reverse();
                return Some(path);
            }
            for child in self.edges.get(&node).into_iter().flatten() {
                if !parents.contains_key(child) {
                    parents.insert(child.clone(), Some(node.clone()));
                    queue.push_back(child.clone());
                }
            }
        }
        None
    }

    pub fn contains_package(&self, package_url: &str) -> bool {
        self.all_nodes()
            .any(|n| matches!(n, DepGraphNode::Package(url) if url == package_url))
    }

    pub fn find_remote_exact(&self, path: &str, version: &Version) -> Option<DepGraphNode> {
        self.remote_nodes().into_iter().find(|n| {
            matches!(n, DepGraphNode::Remote { dep_id, version: v } if dep_id.path == path && v == version)
        })
    }

    pub fn find_remote_by_path(&self, path: &str) -> Vec<DepGraphNode> {
        self.remote_nodes()
            .into_iter()
            .filter(|n| matches!(n, DepGraphNode::Remote { dep_id, .. } if dep_id.path == path))
            .collect()
    }

    fn remote_nodes(&self) -> Vec<DepGraphNode> {
        self.all_nodes()
            .filter(|n| matches!(n, DepGraphNode::Remote { .. }))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

#[derive(Debug, Clone)]
enum PackageResolutionState {
    InProgress,
    Resolved(PackageResolution),
}

pub struct PackageResolver {
    workspace: crate::WorkspaceInfo,
    cache_index: CacheIndex,
    manifest_loader: ManifestLoader,
    spec_resolver: SpecVersionResolver,
    package_index: WorkspacePackageIndex,
    package_states: BTreeMap<String, PackageResolutionState>,
}

impl PackageResolver {
    pub fn new(workspace: crate::WorkspaceInfo) -> Result<Self> {
        let package_index = WorkspacePackageIndex::new(&workspace);
        Ok(Self {
            cache_index: CacheIndex::open()?,
            manifest_loader: ManifestLoader::new(false),
            workspace,
            spec_resolver: SpecVersionResolver::default(),
            package_index,
            package_states: BTreeMap::new(),
        })
    }

    pub fn resolve_package(&mut self, package_url: &str) -> Result<PackageResolution> {
        match self.package_states.get(package_url) {
            Some(PackageResolutionState::InProgress) => {
                anyhow::bail!("Detected workspace dependency cycle while resolving {package_url}");
            }
            Some(PackageResolutionState::Resolved(existing)) => return Ok(existing.clone()),
            None => {}
        }

        self.package_states
            .insert(package_url.to_string(), PackageResolutionState::InProgress);
        match self.build_package_resolution(package_url, None) {
            Ok(resolution) => {
                self.package_states.insert(
                    package_url.to_string(),
                    PackageResolutionState::Resolved(resolution.clone()),
                );
                Ok(resolution)
            }
            Err(err) => {
                self.package_states.remove(package_url);
                Err(err)
            }
        }
    }

    pub fn resolve_package_with_direct_overrides(
        &mut self,
        package_url: &str,
        direct_overrides: Option<&BTreeMap<String, DependencySpec>>,
    ) -> Result<PackageResolution> {
        if direct_overrides.is_none_or(BTreeMap::is_empty) {
            return self.resolve_package(package_url);
        }
        self.build_package_resolution(package_url, direct_overrides)
    }

    pub fn materialize_selected<'a>(
        &self,
        selected_remote: impl IntoIterator<Item = (&'a ResolvedDepId, &'a Version)>,
    ) -> Result<BTreeSet<(String, String)>> {
        materialize_selected(&self.workspace, selected_remote, false)
    }

    pub fn build_package_graph(&mut self, package_url: &str) -> Result<DepGraph> {
        let root_resolution = self.resolve_package(package_url)?;
        let mut graph = DepGraph::new(package_url);
        let (mut seen_packages, mut seen_remote) = (BTreeSet::new(), BTreeSet::new());
        self.populate_package_graph(
            package_url,
            &root_resolution.resolved_remote,
            &mut graph,
            &mut seen_packages,
            &mut seen_remote,
        )?;
        Ok(graph)
    }

    fn build_package_resolution(
        &mut self,
        package_url: &str,
        direct_overrides: Option<&BTreeMap<String, DependencySpec>>,
    ) -> Result<PackageResolution> {
        let (current_config, mut scanned) = self.scan_package(package_url)?;
        if let Some(overrides) = direct_overrides {
            scanned
                .remote
                .extend(overrides.iter().map(|(k, v)| (k.clone(), v.clone())));
        }

        let (imported_workspace_floors, workspace_floors) =
            self.import_workspace_closure(&scanned)?;
        self.run_remote_mvs(
            &scanned,
            &current_config.dependencies.direct,
            &imported_workspace_floors,
            workspace_floors,
        )
        .with_context(|| format!("while resolving remote dependency closure for {package_url}"))
    }

    fn scan_package(&self, package_url: &str) -> Result<(PcbToml, ScannedDirectDeps)> {
        let (package_dir, config) = self.package_manifest_source(package_url)?;
        let scanned = scan_package_direct_deps(
            &self.workspace,
            &self.package_index,
            package_url,
            &package_dir,
            &config,
            &self.cache_index,
        )
        .with_context(|| format!("while scanning package {package_url}"))?;
        Ok((config, scanned))
    }

    /// The remote packages that `dep_id` needs at `version`.
    ///
    /// A path-patched package builds from its local copy, so what that source imports is added,
    /// directly or through workspace packages. The released requirements stay, because the local
    /// manifest can still list one of them after its source drops it. This scans instead of
    /// calling `resolve_package`, because the local copy may import a package that led here.
    fn remote_requirements(
        &mut self,
        dep_id: &ResolvedDepId,
        version: &Version,
    ) -> Result<Vec<(ResolvedDepId, Version)>> {
        let loaded = self
            .manifest_loader
            .load(&self.workspace, &dep_id.path, version)
            .with_context(|| format!("Failed to load {}@{version}", dep_id.path))?;
        let mut direct: Vec<_> = loaded.direct.into_iter().collect();

        let path_patched = self.workspace.packages.contains_key(&dep_id.path)
            && self
                .workspace
                .config
                .as_ref()
                .and_then(|config| config.patch.get(&dep_id.path))
                .is_some_and(|patch| patch.path.is_some());
        let mut local = if path_patched {
            vec![dep_id.path.clone()]
        } else {
            Vec::new()
        };
        let mut seen = BTreeSet::new();
        while let Some(url) = local.pop() {
            if seen.insert(url.clone()) {
                let (_, scanned) = self.scan_package(&url)?;
                direct.extend(scanned.remote);
                local.extend(scanned.workspace);
            }
        }

        let mut requirements = Vec::new();
        for (path, spec) in direct {
            if is_stdlib_module_path(&path) {
                continue;
            }
            let version = self
                .spec_resolver
                .resolve_spec(&path, &spec)
                .with_context(|| format!("Failed to resolve transitive dependency {path}"))?;
            requirements.push((ResolvedDepId::for_version(path, &version), version));
        }
        requirements.extend(loaded.indirect);
        Ok(requirements)
    }

    fn populate_package_graph(
        &mut self,
        package_url: &str,
        selected_remote: &BTreeMap<ResolvedDepId, Version>,
        graph: &mut DepGraph,
        seen_packages: &mut BTreeSet<String>,
        seen_remote: &mut BTreeSet<(ResolvedDepId, Version)>,
    ) -> Result<()> {
        if !seen_packages.insert(package_url.to_string()) {
            return Ok(());
        }
        let resolution = self.resolve_package(package_url)?;
        let from = DepGraphNode::Package(package_url.to_string());

        for dep_path in resolution.direct.keys() {
            if let Some(workspace_dep) = self.workspace_package_dep(dep_path).map(str::to_string) {
                graph.add_edge(from.clone(), DepGraphNode::Package(workspace_dep.clone()));
                self.populate_package_graph(
                    &workspace_dep,
                    selected_remote,
                    graph,
                    seen_packages,
                    seen_remote,
                )?;
            }
        }
        for dep_id in &resolution.direct_remote_ids {
            self.add_remote_graph_edge(
                from.clone(),
                dep_id.clone(),
                selected_remote,
                graph,
                seen_remote,
            )?;
        }
        Ok(())
    }

    fn populate_remote_graph(
        &mut self,
        dep_id: &ResolvedDepId,
        version: &Version,
        selected_remote: &BTreeMap<ResolvedDepId, Version>,
        graph: &mut DepGraph,
        seen_remote: &mut BTreeSet<(ResolvedDepId, Version)>,
    ) -> Result<()> {
        if !seen_remote.insert((dep_id.clone(), version.clone())) {
            return Ok(());
        }
        let from = DepGraphNode::Remote {
            dep_id: dep_id.clone(),
            version: version.clone(),
        };
        for (child_dep_id, _) in self.remote_requirements(dep_id, version)? {
            self.add_remote_graph_edge(
                from.clone(),
                child_dep_id,
                selected_remote,
                graph,
                seen_remote,
            )?;
        }
        Ok(())
    }

    fn add_remote_graph_edge(
        &mut self,
        from: DepGraphNode,
        child_dep_id: ResolvedDepId,
        selected_remote: &BTreeMap<ResolvedDepId, Version>,
        graph: &mut DepGraph,
        seen_remote: &mut BTreeSet<(ResolvedDepId, Version)>,
    ) -> Result<()> {
        let selected_version = selected_remote.get(&child_dep_id).with_context(|| {
            format!(
                "Resolved closure is missing graph node {}",
                child_dep_id.path
            )
        })?;
        graph.add_edge(
            from,
            DepGraphNode::Remote {
                dep_id: child_dep_id.clone(),
                version: selected_version.clone(),
            },
        );
        self.populate_remote_graph(
            &child_dep_id,
            selected_version,
            selected_remote,
            graph,
            seen_remote,
        )
    }

    fn workspace_package_dep<'a>(&'a self, dep_path: &'a str) -> Option<&'a str> {
        (self.workspace.packages.contains_key(dep_path)
            || self.workspace.workspace_base_url().as_deref() == Some(dep_path))
        .then_some(dep_path)
    }

    fn import_workspace_closure(
        &mut self,
        scanned: &ScannedDirectDeps,
    ) -> Result<(
        BTreeMap<ResolvedDepId, Version>,
        BTreeMap<ResolvedDepId, Version>,
    )> {
        let (mut remote_floors, mut workspace_floors) = (BTreeMap::new(), BTreeMap::new());
        for workspace_dep in &scanned.workspace {
            let child = self.resolve_package(workspace_dep)?;
            for (dep_id, version) in child.resolved_remote {
                merge_floor_version(&mut remote_floors, dep_id, version);
            }
            let child_siblings = child.direct.iter().filter_map(|(path, spec)| {
                self.workspace_package_dep(path)?;
                let version = pinned_version(spec)?;
                Some((ResolvedDepId::for_version(path.clone(), &version), version))
            });
            for (dep_id, version) in child_siblings.chain(child.indirect_workspace) {
                merge_floor_version(&mut workspace_floors, dep_id, version);
            }
        }
        Ok((remote_floors, workspace_floors))
    }

    fn package_manifest_source(&self, package_url: &str) -> Result<(PathBuf, PcbToml)> {
        if let Some(pkg) = self.workspace.packages.get(package_url) {
            return Ok((pkg.dir(&self.workspace.root), pkg.config.clone()));
        }
        let root_url = self
            .workspace
            .workspace_base_url()
            .unwrap_or_else(|| "workspace".to_string());
        if package_url == root_url
            && let Some(config) = self.workspace.config.clone()
        {
            return Ok((self.workspace.root.clone(), config));
        }
        anyhow::bail!("Unknown package target {package_url}")
    }

    fn run_remote_mvs(
        &mut self,
        scanned: &ScannedDirectDeps,
        existing_direct: &BTreeMap<String, DependencySpec>,
        imported_workspace_floors: &BTreeMap<ResolvedDepId, Version>,
        mut workspace_floors: BTreeMap<ResolvedDepId, Version>,
    ) -> Result<PackageResolution> {
        let mut selected = BTreeMap::new();
        let mut queue = VecDeque::new();
        let mut direct_remote_ids = BTreeSet::new();

        for (module_path, spec) in &scanned.remote {
            let version = self
                .spec_resolver
                .resolve_spec(module_path, spec)
                .with_context(|| format!("Failed to resolve direct dependency {module_path}"))?;
            let dep_id = ResolvedDepId::for_version(module_path.clone(), &version);
            enqueue_floor_version(&mut selected, dep_id.clone(), version, &mut queue);
            direct_remote_ids.insert(dep_id);
        }
        for (dep_id, version) in imported_workspace_floors {
            enqueue_floor_version(&mut selected, dep_id.clone(), version.clone(), &mut queue);
        }

        while !queue.is_empty() {
            let level: Vec<_> = queue.drain(..).collect();
            materialize_selected(
                &self.workspace,
                level.iter().filter_map(|id| Some((id, selected.get(id)?))),
                false,
            )?;

            for dep_id in level {
                let Some(version) = selected.get(&dep_id).cloned() else {
                    continue;
                };
                for (child_id, child_version) in self.remote_requirements(&dep_id, &version)? {
                    enqueue_floor_version(&mut selected, child_id, child_version, &mut queue);
                }
            }
        }

        let direct = fold_direct_dependencies(
            &self.workspace,
            scanned,
            existing_direct,
            &selected,
            &direct_remote_ids,
            &workspace_floors,
        )?;
        for path in &scanned.workspace {
            if let Some(version) = direct.get(path).and_then(pinned_version) {
                workspace_floors.remove(&ResolvedDepId::for_version(path.clone(), &version));
            }
        }
        Ok(PackageResolution {
            direct,
            direct_remote_ids,
            resolved_remote: selected,
            indirect_workspace: workspace_floors,
        })
    }
}

fn fold_direct_dependencies(
    workspace: &crate::WorkspaceInfo,
    scanned: &ScannedDirectDeps,
    existing_direct: &BTreeMap<String, DependencySpec>,
    resolved_remote: &BTreeMap<ResolvedDepId, Version>,
    direct_remote_ids: &BTreeSet<ResolvedDepId>,
    workspace_floors: &BTreeMap<ResolvedDepId, Version>,
) -> Result<BTreeMap<String, DependencySpec>> {
    let mut direct = BTreeMap::new();
    for dep_id in direct_remote_ids {
        let version = resolved_remote.get(dep_id).with_context(|| {
            format!(
                "Resolved closure is missing direct dependency {}",
                dep_id.path
            )
        })?;
        direct.insert(
            dep_id.path.clone(),
            DependencySpec::Version(version.to_string()),
        );
    }
    for module_path in &scanned.workspace {
        let pkg = workspace.packages.get(module_path).with_context(|| {
            format!("Workspace dependency {module_path} is not a workspace package")
        })?;
        let mut version = pkg
            .version
            .as_deref()
            .and_then(parse_relaxed_version)
            .unwrap_or_else(initial_package_version);
        if let Some(pinned) = existing_direct.get(module_path).and_then(pinned_version) {
            version = version.max(pinned);
        }
        if let Some(floor) =
            workspace_floors.get(&ResolvedDepId::for_version(module_path.clone(), &version))
        {
            version = version.max(floor.clone());
        }
        direct.insert(
            module_path.clone(),
            DependencySpec::Version(version.to_string()),
        );
    }
    Ok(direct)
}

fn pinned_version(spec: &DependencySpec) -> Option<Version> {
    match spec {
        DependencySpec::Version(raw) => parse_relaxed_version(raw),
        DependencySpec::Detailed(d) => d.version.as_deref().and_then(parse_relaxed_version),
    }
}

fn merge_floor_version(
    selected: &mut BTreeMap<ResolvedDepId, Version>,
    dep_id: ResolvedDepId,
    version: Version,
) -> bool {
    if is_stdlib_module_path(&dep_id.path) {
        return false;
    }
    let should_update = selected.get(&dep_id).is_none_or(|cur| version > *cur);
    if should_update {
        selected.insert(dep_id, version);
    }
    should_update
}

fn enqueue_floor_version(
    selected: &mut BTreeMap<ResolvedDepId, Version>,
    dep_id: ResolvedDepId,
    version: Version,
    queue: &mut VecDeque<ResolvedDepId>,
) {
    if merge_floor_version(selected, dep_id.clone(), version) {
        queue.push_back(dep_id);
    }
}
