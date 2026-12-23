//! Package publishing
//!
//! Publishes dirty/unpublished packages by creating annotated git tags. Uses
//! topological sorting to publish packages in dependency order (dependencies before dependants).

use anyhow::{Context, Result, bail};
use clap::{Args, ValueEnum};
use colored::Colorize;
use inquire::{Confirm, Select};
use pcb_zen::workspace::{WorkspaceInfo, WorkspaceInfoExt, WorkspacePackage, get_workspace_info};
use pcb_zen::{git, tags};
use pcb_zen_core::config::{DependencySpec, PcbToml, find_workspace_root};
use pcb_zen_core::{DefaultFileProvider, Diagnostics, DiagnosticsPass, initial_package_version};
use petgraph::Direction;
use petgraph::graph::{DiGraph, NodeIndex};
use rayon::prelude::*;
use semver::Version;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fmt;
use std::path::Path;

use crate::file_walker::{collect_zen_files, require_zen_file};
use crate::pcb_mod::target::add_target_for_package;
use crate::pcb_mod::{ManifestEdit, plan_manifest_edits};
use crate::release;

/// Version bump type for publishing
#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
pub enum BumpType {
    /// Bug fixes only (x.y.Z)
    Patch,
    /// New features, backwards compatible (x.Y.0)
    Minor,
    /// Breaking changes (X.0.0)
    Major,
    /// Infer bumps from conventional commits and dependency waves
    Infer,
    /// Prompt interactively (used when --bump is passed without a value)
    #[value(hide = true)]
    Interactive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ReleaseBump {
    Patch,
    Minor,
    Major,
}

impl ReleaseBump {
    const SELECTABLE: [Self; 3] = [Self::Patch, Self::Minor, Self::Major];

    fn breaking_for(current: &Version) -> Self {
        if current.major == 0 {
            Self::Minor
        } else {
            Self::Major
        }
    }

    fn infer_from_commit(subject: &str, current: &Version) -> Self {
        let Some((header, _)) = subject.split_once(':') else {
            return Self::breaking_for(current);
        };

        let header = header.trim();
        if header.is_empty() {
            return Self::breaking_for(current);
        }

        let breaking = header.ends_with('!');
        let header = header.strip_suffix('!').unwrap_or(header);
        let commit_type = &header[..header.find('(').unwrap_or(header.len())];

        if commit_type.is_empty() || !commit_type.chars().all(|c| c.is_ascii_lowercase()) {
            return Self::breaking_for(current);
        }

        if breaking {
            return Self::breaking_for(current);
        }

        if current.major == 0 {
            return Self::Patch;
        }

        match commit_type {
            // In Zener packages, "fix" commonly means a hardware/design correction
            // that can affect downstream designs, so stable fixes still warrant a minor bump.
            "chore" => Self::Patch,
            "feat" | "layout" => Self::Minor,
            "fix" => Self::Minor,
            _ => Self::breaking_for(current),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Patch => "Patch",
            Self::Minor => "Minor",
            Self::Major => "Major",
        }
    }
}

impl BumpType {
    fn release(self) -> Option<ReleaseBump> {
        match self {
            Self::Patch => Some(ReleaseBump::Patch),
            Self::Minor => Some(ReleaseBump::Minor),
            Self::Major => Some(ReleaseBump::Major),
            Self::Infer | Self::Interactive => None,
        }
    }
}

const DEPENDENCY_BUMP_TITLE: &str = "chore: bump deps";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BumpStrategy {
    Infer,
    SameForAll,
    ChooseIndividually,
}

impl fmt::Display for BumpStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Infer => "Accept inferred versions",
            Self::SameForAll => "Same bump for all",
            Self::ChooseIndividually => "Choose individually",
        };
        f.write_str(label)
    }
}

#[derive(Args, Debug)]
#[command(about = "Publish packages or board releases")]
pub struct PublishArgs {
    /// Print, as JSON without publishing, a board's release preflight and version, or each
    /// package's next version and tag after building it (bumps are inferred unless --bump is given)
    #[arg(long, conflicts_with_all = ["force", "no_push"])]
    pub check: bool,

    /// Skip preflight checks (uncommitted changes, branch, remote)
    #[arg(long, short = 'f', hide = true)]
    pub force: bool,

    /// Assume yes for the final publish confirmation
    #[arg(long, short = 'y')]
    pub yes: bool,

    /// Skip building the workspace before publishing
    #[arg(long, hide = true)]
    pub no_build: bool,

    /// With --check, write each built .zen file's JSON netlist to <DIR>/<path>.json,
    /// where <path> is the .zen file's path relative to the workspace root. DIR must be empty
    /// or not exist
    #[arg(
        long,
        value_name = "DIR",
        requires = "check",
        conflicts_with = "no_build"
    )]
    pub netlist_dir: Option<std::path::PathBuf>,

    /// Create commits and tags locally but don't push to remote
    #[arg(long, hide = true)]
    pub no_push: bool,

    /// Suppress diagnostics by kind or severity
    #[arg(short = 'S', long = "suppress", value_name = "KIND")]
    pub suppress: Vec<String>,

    /// Version bump type. Use --bump for interactive prompt, --bump=patch/minor/major/infer for non-interactive.
    #[arg(long, value_enum, num_args(0..=1), require_equals(true), default_missing_value("interactive"))]
    pub bump: Option<BumpType>,

    /// Exclude specific manufacturing artifacts from the release (can be specified multiple times)
    #[arg(long, value_enum)]
    pub exclude: Vec<release::ArtifactType>,

    /// Skip embedding component 3D STEP models in the exported IPC-2581 file
    #[arg(long)]
    pub no_models: bool,

    /// Path to publish from (defaults to current directory).
    /// If a .zen file is provided, publishes a board release.
    /// Otherwise, publishes dirty packages in the workspace.
    pub path: Option<String>,
}

/// Info about a package that will be published
struct PublishCandidate {
    next_version: Version,
    tag_name: String,
}

/// Tracks local git state created during publishing.
///
/// Automatically rolls back (deletes tags, resets commits) on drop unless
/// [`disarm`](Self::disarm) is called after a successful publish.
struct PublishGuard {
    repo_root: std::path::PathBuf,
    initial_commit: String,
    tags: Vec<String>,
    has_commits: bool,
    armed: bool,
}

impl PublishGuard {
    fn new(repo_root: &Path, initial_commit: String) -> Self {
        Self {
            repo_root: repo_root.to_path_buf(),
            initial_commit,
            tags: Vec::new(),
            has_commits: false,
            armed: true,
        }
    }

    /// Prevent rollback on drop (call after successful push).
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PublishGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        println!("Rolling back...");
        if !self.tags.is_empty() {
            let _ = git::delete_tags(
                &self.repo_root,
                &self.tags.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            );
            println!("  Deleted {} local tag(s)", self.tags.len());
        }
        if self.has_commits {
            let _ = git::reset_hard(&self.repo_root, &self.initial_commit);
            println!("  Reset to initial commit");
        }
        println!("{}", "Publish cancelled".yellow());
    }
}

/// Expand the dirty set to include packages that depend on dirty packages.
/// If A is dirty and B depends on A, then B must also be published (its pcb.toml
/// will be bumped to the new version of A).
fn expand_dirty_set(
    workspace: &WorkspaceInfo,
    directly_dirty: &HashSet<String>,
) -> HashSet<String> {
    let mut dirty = directly_dirty.clone();
    let mut changed = true;

    // Build reverse dependency map: url -> packages that depend on it
    let mut reverse_deps: HashMap<String, Vec<String>> = HashMap::new();
    for (url, pkg) in &workspace.packages {
        for dep_url in pkg.dependencies() {
            reverse_deps
                .entry(dep_url.to_string())
                .or_default()
                .push(url.clone());
        }
    }

    // Fixed-point iteration: keep adding dependants until no changes
    while changed {
        changed = false;
        let current_dirty: Vec<_> = dirty.iter().cloned().collect();
        for url in current_dirty {
            if let Some(dependants) = reverse_deps.get(&url) {
                for dependant in dependants {
                    if dirty.insert(dependant.clone()) {
                        changed = true;
                    }
                }
            }
        }
    }

    dirty
}

/// Compute waves of packages to publish using Kahn's algorithm.
/// Returns waves in dependency order (dependencies first, dependants last).
fn compute_publish_waves(
    workspace: &WorkspaceInfo,
    dirty_urls: &HashSet<String>,
) -> Result<Vec<Vec<String>>> {
    // Build dependency map: url -> vec of dependency urls (only dirty ones)
    let deps: HashMap<String, Vec<String>> = dirty_urls
        .iter()
        .map(|url| {
            let dep_urls = workspace
                .packages
                .get(url)
                .map(|pkg| {
                    pkg.dependencies()
                        .filter(|d| dirty_urls.contains(*d))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            (url.clone(), dep_urls)
        })
        .collect();

    compute_waves_from_deps(&deps)
        .map_err(|cycle| anyhow::anyhow!(format_cycle_error(workspace, &cycle)))
}

/// Core algorithm: compute publish waves from a dependency map.
/// Each entry maps a package URL to its dependency URLs.
/// Uses Kahn's algorithm for topological sorting.
fn compute_waves_from_deps(
    deps: &HashMap<String, Vec<String>>,
) -> std::result::Result<Vec<Vec<String>>, Vec<String>> {
    if deps.is_empty() {
        return Ok(Vec::new());
    }

    // Build graph: edge A → B means "A depends on B" (B must be published before A)
    let mut graph = DiGraph::<String, ()>::new();
    let mut url_to_node: HashMap<String, NodeIndex> = HashMap::new();

    for url in deps.keys() {
        let node = graph.add_node(url.clone());
        url_to_node.insert(url.clone(), node);
    }

    for (url, dep_urls) in deps {
        let from_node = url_to_node[url];
        for dep_url in dep_urls {
            if let Some(&to_node) = url_to_node.get(dep_url) {
                graph.add_edge(from_node, to_node, ());
            }
        }
    }

    // Kahn's algorithm: repeatedly extract nodes with no remaining dependencies
    let mut waves = Vec::new();
    let mut remaining: HashSet<NodeIndex> = graph.node_indices().collect();

    while !remaining.is_empty() {
        let wave: Vec<NodeIndex> = remaining
            .iter()
            .copied()
            .filter(|&node| {
                graph
                    .neighbors_directed(node, Direction::Outgoing)
                    .all(|dep| !remaining.contains(&dep))
            })
            .collect();

        if wave.is_empty() {
            let remaining_urls: HashSet<String> =
                remaining.iter().map(|node| graph[*node].clone()).collect();
            let cycle = find_dependency_cycle(deps, &remaining_urls)
                .unwrap_or_else(|| sorted_urls(&remaining_urls));
            return Err(cycle);
        }

        waves.push(wave.iter().map(|&node| graph[node].clone()).collect());
        for node in wave {
            remaining.remove(&node);
        }
    }

    Ok(waves)
}

fn find_dependency_cycle(
    deps: &HashMap<String, Vec<String>>,
    nodes: &HashSet<String>,
) -> Option<Vec<String>> {
    fn dfs(
        node: &str,
        deps: &HashMap<String, Vec<String>>,
        nodes: &HashSet<String>,
        visiting: &mut HashMap<String, usize>,
        visited: &mut HashSet<String>,
        stack: &mut Vec<String>,
    ) -> Option<Vec<String>> {
        visiting.insert(node.to_string(), stack.len());
        stack.push(node.to_string());

        let mut next_nodes: Vec<String> = deps
            .get(node)
            .into_iter()
            .flatten()
            .filter(|dep| nodes.contains(*dep))
            .cloned()
            .collect();
        next_nodes.sort();

        for dep in next_nodes {
            if let Some(&start) = visiting.get(&dep) {
                let mut cycle = stack[start..].to_vec();
                cycle.push(dep);
                return Some(cycle);
            }

            if visited.contains(&dep) {
                continue;
            }

            if let Some(cycle) = dfs(&dep, deps, nodes, visiting, visited, stack) {
                return Some(cycle);
            }
        }

        stack.pop();
        visiting.remove(node);
        visited.insert(node.to_string());
        None
    }

    let mut visiting = HashMap::new();
    let mut visited = HashSet::new();
    let mut stack = Vec::new();

    for node in sorted_urls(nodes) {
        if visited.contains(&node) {
            continue;
        }
        if let Some(cycle) = dfs(&node, deps, nodes, &mut visiting, &mut visited, &mut stack) {
            return Some(cycle);
        }
    }

    None
}

fn sorted_urls(urls: &HashSet<String>) -> Vec<String> {
    let mut sorted: Vec<String> = urls.iter().cloned().collect();
    sorted.sort();
    sorted
}

fn format_cycle_error(workspace: &WorkspaceInfo, cycle: &[String]) -> String {
    let mut message =
        String::from("Circular package dependency detected while computing publish order:");

    for edge in cycle.windows(2) {
        let from = format_cycle_node(workspace, &edge[0]);
        let to = format_cycle_node(workspace, &edge[1]);
        message.push_str(&format!("\n  {from} depends on {to}"));
    }

    message.push_str("\n\nInspect the [dependencies] entries in the listed pcb.toml files.");
    message
}

fn format_cycle_node(workspace: &WorkspaceInfo, url: &str) -> String {
    workspace
        .packages
        .get(url)
        .map(|pkg| {
            if pkg.rel_path.as_os_str().is_empty() {
                ".".to_string()
            } else {
                pkg.rel_path.display().to_string()
            }
        })
        .unwrap_or_else(|| url.to_string())
}

pub fn execute(args: PublishArgs) -> Result<()> {
    // Determine if we're publishing a board or packages based on path
    let path = args
        .path
        .as_ref()
        .map(|p| Path::new(p).to_path_buf())
        .unwrap_or_else(|| env::current_dir().unwrap());

    if args.netlist_dir.is_some() && path.extension().is_some_and(|ext| ext == "zen") {
        bail!("--netlist-dir only applies to package publishing");
    }
    // Writing only into a fresh directory keeps stale netlists and pre-existing
    // symlinks out of the output.
    if let Some(dir) = &args.netlist_dir
        && dir.exists()
        && dir.read_dir()?.next().is_some()
    {
        bail!("--netlist-dir {} must be empty or not exist", dir.display());
    }

    if args.check && args.bump == Some(BumpType::Interactive) {
        bail!("--check needs an explicit --bump value");
    }

    // If path ends in .zen, route to board publish
    if path.extension().is_some_and(|ext| ext == "zen") {
        return publish_board(&path, &args);
    }

    // Otherwise, publish packages
    publish_packages(&path, &args)
}

/// Publish a board release from a .zen file.
///
/// Two modes:
/// - Local hash release (no --bump, non-interactive): just build the release archive
/// - Versioned release (--bump provided): preflight checks, fetch tags, build, upload, tag, push
fn publish_board(zen_path: &Path, args: &PublishArgs) -> Result<()> {
    require_zen_file(zen_path)?;
    let file_provider = DefaultFileProvider::new();
    let start_path = zen_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let workspace = get_workspace_info(&file_provider, start_path)?;

    if !workspace.errors.is_empty() {
        for error in &workspace.errors {
            eprintln!("{}", error.error);
        }
        bail!("Found {} invalid pcb.toml file(s)", workspace.errors.len());
    }

    let board_path = zen_path.canonicalize().context("Board file not found")?;
    let package_url = workspace
        .package_url_for_zen(&board_path)
        .ok_or_else(|| anyhow::anyhow!("File not found in workspace: {}", zen_path.display()))?;
    let package = &workspace.packages[&package_url];
    if package.config.board.is_none() {
        bail!(
            "Not a board package: {}\n\nTo publish a board, the package's pcb.toml must have a [board] section.",
            zen_path.display()
        );
    }

    let board_name = workspace
        .board_name_for_zen(&board_path)
        .unwrap_or_else(|| {
            board_path
                .file_stem()
                .expect("validated board path must have a file stem")
                .to_string_lossy()
                .to_string()
        });
    let package_relative_path = package.rel_path.clone();

    ensure_board_publish_has_no_workspace_overrides(&workspace)?;

    let mut options = release::BoardReleaseOptions {
        version: git::rev_parse_short_head(&workspace.root).unwrap_or_else(|| "unknown".into()),
        suppress: args.suppress.clone(),
        exclude: args.exclude.clone(),
        no_models: args.no_models,
        check_bom_offers: false,
    };

    // Local hash release: --check stops the build after preflight.
    let Some(bump) = args.bump else {
        if args.check {
            release::check_board_release(board_path, options)?;
        } else {
            release::build_board_release(board_path, board_name, options)?;
        }
        return Ok(());
    };

    let remote = if args.check || args.no_push {
        resolve_fetch_remote(&workspace.root)?
    } else {
        resolve_remote(&workspace.root, args.force)?
    };
    // A real publish prunes local tags to the remote's, so a check reads those directly.
    let all_tags = if args.check {
        git::list_remote_tags(&workspace.root, &remote)?
    } else {
        eprintln!("Syncing with {}...", remote.cyan());
        if args.no_push {
            git::fetch_tags_without_pruning(&workspace.root, &remote)?;
        } else {
            git::fetch_tags(&workspace.root, &remote)?;
            if !args.force {
                git::fetch_branch(&workspace.root, &remote, "main")?;
                preflight_checks(&workspace.root, &remote)?;
            }
        }
        git::list_all_tags(&workspace.root).unwrap_or_default()
    };

    let tag_prefix = tags::compute_tag_prefix(Some(&package_relative_path), workspace.path());
    let current = tags::find_latest_version(&all_tags, &tag_prefix);

    // Resolve bump type (interactive prompt if --bump was passed without a value)
    let bump = match bump {
        BumpType::Interactive => prompt_single_bump(&board_name, current.as_ref())?,
        BumpType::Infer => {
            bail!("--bump=infer is only supported when publishing packages.");
        }
        b => b
            .release()
            .expect("explicit board bump must be a release bump"),
    };

    let next_version = compute_next_version(current.as_ref(), bump);
    let tag_name = tags::build_tag_name(&tag_prefix, &next_version);

    // Build the release archive
    options.version = format!("v{next_version}");
    if args.check {
        release::check_board_release(board_path, options)?;
        return Ok(());
    }
    options.check_bom_offers = true;
    let zip_path = release::build_board_release(board_path, board_name.clone(), options)?;

    // Upload to API (must succeed before creating tag)
    if !args.no_push {
        let ws_name = release_workspace_name(&workspace)?;
        let ctx = pcb_diode_api::WorkspaceContext::from_workspace_root(&workspace.root);
        eprintln!("Uploading release to Diode...");
        let result = pcb_diode_api::upload_release(&zip_path, &ws_name, &ctx)?;
        if let Some(release_id) = result.release_id {
            eprintln!(
                "{} Release uploaded: {}",
                "✓".green(),
                format!(
                    "{}/{}/{}/releases/{}",
                    ctx.web_base_url(),
                    ws_name,
                    board_name,
                    release_id
                )
                .cyan()
            );
        } else {
            eprintln!("{} Release uploaded", "✓".green());
        }
    }

    // Create git tag
    git::create_tag(
        &workspace.root,
        &tag_name,
        &format!("Release {} version {}", board_name, next_version),
    )
    .context("Failed to create git tag")?;
    eprintln!("{} Created tag {}", "✓".green(), tag_name.bold());

    // Push tag to remote
    if !args.no_push {
        eprintln!("Pushing tag to {}...", remote.cyan());
        git::push_tag(&workspace.root, &tag_name, &remote).context("Failed to push tag")?;
        eprintln!("{} Pushed {}", "✓".green(), tag_name.bold());
    }

    Ok(())
}

pub(crate) fn release_workspace_name(workspace: &WorkspaceInfo) -> Result<String> {
    if let Some(name) = workspace.config.as_ref().and_then(|config| {
        config
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.name.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty())
    }) {
        return Ok(name.to_string());
    }

    if let Some(name) = workspace
        .repository()
        .and_then(workspace_name_from_repository)
    {
        return Ok(name);
    }

    bail!(
        "Unable to determine Diode workspace name. Set [workspace].name or [workspace].repository in pcb.toml."
    )
}

fn workspace_name_from_repository(repository: &str) -> Option<String> {
    let repository = git::parse_remote_url(repository).unwrap_or_else(|_| repository.trim().into());
    repository
        .split('/')
        .nth(1)
        .map(str::trim)
        .and_then(|segment| {
            let segment = segment.strip_suffix(".git").unwrap_or(segment);
            (!segment.is_empty()).then(|| segment.to_string())
        })
}

fn ensure_board_publish_has_no_workspace_overrides(workspace: &WorkspaceInfo) -> Result<()> {
    // A release archive mirrors the workspace tree, so it has no place for these, even in CI.
    if let Some((url, package)) = workspace.outside_packages.first_key_value() {
        bail!(
            "Cannot publish a board while [patch] points {url} outside the workspace, at {}.\n\
             Copy the package into the workspace or remove the patch.",
            package.rel_path.display()
        );
    }
    if env::var("CI").is_ok() {
        return Ok(());
    }

    let mut manifests = BTreeMap::new();
    if let Some(root_config) = workspace.config.as_ref() {
        manifests.insert(workspace.root.join("pcb.toml"), root_config);
    }
    for package in workspace.packages.values() {
        manifests
            .entry(workspace.root.join(&package.rel_path).join("pcb.toml"))
            .or_insert(&package.config);
    }

    let violations = manifests
        .into_iter()
        .flat_map(|(manifest_path, manifest)| {
            collect_unpublishable_manifest_entries(&manifest_path, manifest)
        })
        .collect::<Vec<_>>();

    if violations.is_empty() {
        return Ok(());
    }

    bail!(
        "Board publish is blocked outside CI when workspace manifests contain [patch] directives or branch/rev dependencies.\n\
         Remove those entries or publish in CI.\n\
         Found:\n{}",
        violations.join("\n")
    );
}

fn collect_unpublishable_manifest_entries(manifest_path: &Path, manifest: &PcbToml) -> Vec<String> {
    let mut violations = Vec::new();

    if !manifest.patch.is_empty() {
        let mut patched_urls: Vec<_> = manifest.patch.keys().cloned().collect();
        patched_urls.sort();
        violations.push(format!(
            "- {} [patch]: {}",
            manifest_path.display(),
            patched_urls.join(", ")
        ));
    }

    let mut git_dependencies = manifest
        .dependencies
        .direct
        .iter()
        .filter_map(|(url, spec)| match spec {
            DependencySpec::Detailed(detail) if detail.branch.is_some() || detail.rev.is_some() => {
                let qualifiers = detail
                    .branch
                    .iter()
                    .map(|branch| format!("branch={branch}"))
                    .chain(detail.rev.iter().map(|rev| format!("rev={rev}")))
                    .collect::<Vec<_>>();
                Some(format!("{url} ({})", qualifiers.join(", ")))
            }
            _ => None,
        })
        .collect::<Vec<_>>();

    if !git_dependencies.is_empty() {
        git_dependencies.sort();
        violations.push(format!(
            "- {} [dependencies]: {}",
            manifest_path.display(),
            git_dependencies.join(", ")
        ));
    }

    violations
}

/// Publish dirty packages in the workspace
fn publish_packages(start_path: &Path, args: &PublishArgs) -> Result<()> {
    if args.check {
        let (mut workspace, dirty_urls, manifest_changed) = load_dirty_packages(start_path)?;
        if !args.no_build {
            let scope = (!manifest_changed).then_some(&dirty_urls);
            build_workspace(
                &workspace,
                scope,
                &args.suppress,
                args.netlist_dir.as_deref(),
            )?;
        }
        let all_tags = git::list_all_tags_vec(&workspace.root);
        return print_publish_plan(&mut workspace, &dirty_urls, &all_tags, args.bump);
    }

    if !args.force && std::env::var("CI").is_err() {
        bail!(
            "Package publishing is only supported in CI.\nUse --force to publish manually (only if you know what you're doing)."
        );
    }

    let workspace_root = find_workspace_root(&DefaultFileProvider::new(), start_path)?;
    let remote = resolve_remote(&workspace_root, args.force)?;
    eprintln!("Syncing with {}...", remote.cyan());
    git::fetch_tags(&workspace_root, &remote)?;
    if !args.force {
        git::fetch_branch(&workspace_root, &remote, "main")?;
        preflight_checks(&workspace_root, &remote)?;
    }

    let (mut workspace, dirty_urls, manifest_changed) = load_dirty_packages(start_path)?;

    if !args.no_build {
        let scope = (!manifest_changed).then_some(&dirty_urls);
        build_workspace(&workspace, scope, &args.suppress, None)?;
    }

    if git::has_uncommitted_changes(&workspace.root)? {
        bail!(
            "Working directory has uncommitted changes.\n\
             Resolve or commit the changes before publishing."
        );
    }

    let waves = compute_publish_waves(&workspace, &dirty_urls)?;

    if waves.is_empty() {
        println!("{}", "No packages to publish".green());
        return Ok(());
    }

    // Collect all bump info and show summary upfront
    let bump_map = collect_all_bumps(&workspace, &waves, args.bump)?;

    // Show summary and confirm
    let all_tags_list = git::list_all_tags_vec(&workspace.root);
    print_publish_summary("Summary", &workspace, &bump_map, &all_tags_list);
    let plans = plan_publish_waves(&mut workspace, &bump_map, &waves, &all_tags_list)?;

    // Skip confirmation if --no-push (local testing mode) or --yes
    if !args.no_push && !args.yes {
        let num_tags = bump_map.len();
        let prompt = format!("Publish and push {} tag(s) to {}?", num_tags, remote);
        if !Confirm::new(&prompt)
            .with_default(true)
            .prompt()
            .unwrap_or(false)
        {
            println!("{}", "Publish cancelled".yellow());
            return Ok(());
        }
    }

    // Guard created after all early returns — only active during mutation phase
    let mut guard = PublishGuard::new(
        &workspace.root,
        git::rev_parse(&workspace.root, "HEAD")
            .ok_or_else(|| anyhow::anyhow!("Failed to get initial commit"))?,
    );

    publish_package_waves(&workspace, &plans, &mut guard)?;

    if guard.tags.is_empty() {
        guard.disarm();
        return Ok(());
    }

    // If --no-push, just print summary and exit
    if args.no_push {
        guard.disarm();
        println!();
        println!("{}", "Created locally (not pushed):".cyan().bold());
        if guard.has_commits {
            let title = git::run_output_opt(&workspace.root, &["log", "-1", "--format=%s", "HEAD"])
                .unwrap_or_default();
            let sha = git::rev_parse(&workspace.root, "HEAD").unwrap_or_default();
            println!(
                "  {} {} {}",
                "commit:".dimmed(),
                &sha[..8.min(sha.len())],
                title.dimmed()
            );
        }
        for tag in &guard.tags {
            println!("  {} {}", "tag:".dimmed(), tag);
        }
        println!();
        println!(
            "To push: {} && {}",
            format!("git push {}", remote).cyan(),
            format!("git push {} {}", remote, guard.tags.join(" ")).cyan()
        );
        return Ok(());
    }

    // Push to remote — guard auto-rolls back on failure
    println!();
    println!("Pushing to {}...", remote.cyan());
    if guard.has_commits {
        git::push_branch(&workspace.root, "main", &remote)?;
        // Commits are on remote now — don't reset them if tag push fails
        guard.has_commits = false;
        println!("  Pushed main branch");
    }
    git::push_tags(
        &workspace.root,
        &guard.tags.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        &remote,
    )?;
    for tag in &guard.tags {
        println!("  Pushed {}", tag.green());
    }

    guard.disarm();
    Ok(())
}

/// Loads the workspace with the dirty packages and their transitive dependants,
/// which must also publish because their pcb.toml pins get bumped, and whether
/// the workspace pcb.toml changed.
fn load_dirty_packages(start_path: &Path) -> Result<(WorkspaceInfo, HashSet<String>, bool)> {
    let mut workspace = get_workspace_info(&DefaultFileProvider::new(), start_path)?;
    let tags = git::list_peeled_tags(&workspace.root);
    let changed_paths = pcb_zen::workspace::enrich_git_metadata(&mut workspace, tags);

    // Fail on workspace discovery errors (invalid pcb.toml files)
    if !workspace.errors.is_empty() {
        for err in &workspace.errors {
            eprintln!("{}", err.error);
        }
        bail!("Found {} invalid pcb.toml file(s)", workspace.errors.len());
    }

    let directly_dirty: HashSet<String> = workspace
        .packages
        .iter()
        .filter(|(_, p)| p.dirty)
        .map(|(url, _)| url.clone())
        .collect();
    let dirty_urls = expand_dirty_set(&workspace, &directly_dirty);
    let manifest_changed = changed_paths
        .iter()
        .any(|path| path == Path::new("pcb.toml"));
    Ok((workspace, dirty_urls, manifest_changed))
}

fn print_publish_plan(
    workspace: &mut WorkspaceInfo,
    dirty_urls: &HashSet<String>,
    all_tags: &[String],
    bump: Option<BumpType>,
) -> Result<()> {
    let waves = compute_publish_waves(workspace, dirty_urls)?;
    let bumps = planned_bumps(workspace, &waves, bump, all_tags);
    let plans = plan_publish_waves(workspace, &bumps, &waves, all_tags)?;

    let mut packages = Vec::new();
    let mut wave_reports = Vec::new();
    for plan in &plans {
        let manifests: serde_json::Map<_, _> = plan
            .manifest_edits
            .iter()
            .map(|edit| {
                let path = edit
                    .path
                    .strip_prefix(&workspace.root)
                    .unwrap_or(&edit.path);
                (
                    path.to_string_lossy().into_owned(),
                    edit.rendered.clone().into(),
                )
            })
            .collect();
        for (url, c) in &plan.candidates {
            let pkg = &workspace.packages[url];
            let current = current_package_version(pkg, workspace.path(), all_tags);
            packages.push(serde_json::json!({
                "path": pkg.rel_path.to_string_lossy(),
                "current": current.map(|version| version.to_string()),
                "version": c.next_version.to_string(),
                "tag": c.tag_name,
                "message": format_tag_message(url, c),
            }));
        }
        let tags: Vec<_> = plan.candidates.values().map(|c| &c.tag_name).collect();
        wave_reports.push(serde_json::json!({ "manifests": manifests, "tags": tags }));
    }
    println!(
        "{}",
        serde_json::json!({ "packages": packages, "waves": wave_reports })
    );
    Ok(())
}

/// One publish wave: an optional dependency-bump commit, then the wave's tags.
struct WavePlan {
    manifest_edits: Vec<ManifestEdit>,
    candidates: BTreeMap<String, PublishCandidate>,
}

/// Plans every wave without writing to the working tree or Git.
fn plan_publish_waves(
    workspace: &mut WorkspaceInfo,
    bump_map: &BTreeMap<String, ReleaseBump>,
    waves: &[Vec<String>],
    all_tags: &[String],
) -> Result<Vec<WavePlan>> {
    let mut plans = Vec::new();
    for wave_urls in waves {
        // Let `pcb sync` freeze this wave's manifests against the latest
        // workspace versions, including the versions planned for previous waves.
        let targets: Vec<_> = wave_urls
            .iter()
            .map(|url| add_target_for_package(&workspace.root, url, &workspace.packages[url]))
            .collect();
        let manifest_edits = plan_manifest_edits(workspace, &targets)?;
        for target in &targets {
            if let Some(edit) = manifest_edits
                .iter()
                .find(|edit| edit.path == target.pcb_toml_path)
            {
                workspace
                    .packages
                    .get_mut(&target.package_url)
                    .unwrap()
                    .config = PcbToml::parse_with_path(&edit.rendered, &edit.path)?;
            }
        }

        // Each package is in one wave, so earlier waves' tags never change its next version.
        let candidates = build_candidates(workspace, bump_map, wave_urls, all_tags);
        for (url, c) in &candidates {
            workspace.packages.get_mut(url).unwrap().version = Some(c.next_version.to_string());
        }
        plans.push(WavePlan {
            manifest_edits,
            candidates,
        });
    }
    Ok(plans)
}

fn publish_package_waves(
    workspace: &WorkspaceInfo,
    plans: &[WavePlan],
    guard: &mut PublishGuard,
) -> Result<()> {
    for plan in plans {
        if !plan.manifest_edits.is_empty() {
            guard.has_commits = true;
            for edit in &plan.manifest_edits {
                edit.apply()?;
            }
            git::commit_with_trailers(&workspace.root, DEPENDENCY_BUMP_TITLE)?;
        }
        for (url, c) in &plan.candidates {
            git::create_tag(&workspace.root, &c.tag_name, &format_tag_message(url, c))?;
            guard.tags.push(c.tag_name.clone());
        }
    }
    Ok(())
}

fn build_candidates(
    workspace: &WorkspaceInfo,
    bump_map: &BTreeMap<String, ReleaseBump>,
    package_urls: &[String],
    all_tags: &[String],
) -> BTreeMap<String, PublishCandidate> {
    let ws_path = workspace.path();
    let url_set: HashSet<&String> = package_urls.iter().collect();

    workspace
        .packages
        .par_iter()
        .filter(|(url, _)| url_set.contains(url))
        .map(|(url, pkg)| {
            let bump = bump_map.get(url).copied().unwrap_or(ReleaseBump::Minor);
            let (_, next_version) = package_version_step(pkg, ws_path, all_tags, bump);
            let tag_name = compute_tag_name(pkg, &next_version, workspace);
            (
                url.clone(),
                PublishCandidate {
                    next_version,
                    tag_name,
                },
            )
        })
        .collect()
}

fn build_workspace(
    workspace: &WorkspaceInfo,
    scope: Option<&HashSet<String>>,
    suppress: &[String],
    netlist_dir: Option<&Path>,
) -> Result<()> {
    eprintln!();
    eprintln!("{}", "Building workspace...".cyan().bold());

    let all_zen_files = collect_zen_files(std::slice::from_ref(&workspace.root))?;
    if all_zen_files.is_empty() {
        return Ok(());
    }

    // Filter to workspace packages only (consistent with pcb build).
    let mut zen_files: Vec<_> = if workspace.packages.is_empty() {
        all_zen_files
    } else {
        all_zen_files
            .into_iter()
            .filter(|zen_path| {
                workspace
                    .packages
                    .values()
                    .any(|pkg| zen_path.starts_with(pkg.dir(&workspace.root)))
            })
            .collect()
    };

    // Resolve every package so a dependency on a deleted package still fails.
    let resolution =
        pcb_zen::resolve_workspace_dependencies(workspace.clone(), &workspace.root, false)?;

    if let Some(urls) = scope {
        let total = zen_files.len();
        zen_files.retain(|zen_path| {
            workspace
                .package_url_for_zen(zen_path)
                .is_some_and(|url| urls.contains(&url))
        });
        eprintln!(
            "{}",
            format!(
                "Building {} of {total} files in the packages being published",
                zen_files.len()
            )
            .dimmed()
        );
    }

    if zen_files.is_empty() {
        return Ok(());
    }

    let eval_state = crate::build::BuildEvalState::new(resolution);
    let mut blocking = Diagnostics::default();
    for zen_path in &zen_files {
        let file_name = zen_path.file_name().unwrap().to_string_lossy();
        let result = eval_state.build(
            zen_path,
            Default::default(),
            {
                let mut passes = release::release_build_passes(suppress);
                passes.push(Box::new(pcb_zen::diagnostics::RenderPass));
                passes
            },
            false,
            &mut false,
            &mut false,
        );
        blocking.diagnostics.extend(
            result
                .diagnostics
                .iter()
                .filter(|d| release::blocks_release(d))
                .cloned(),
        );
        if let Some(schematic) = result.schematic {
            crate::build::print_build_success(&file_name, &schematic);
            if let Some(dir) = netlist_dir {
                let rel = zen_path.strip_prefix(&workspace.root)?;
                let mut out = dir.join(rel).into_os_string();
                out.push(".json");
                let out = std::path::PathBuf::from(out);
                std::fs::create_dir_all(out.parent().unwrap())?;
                std::fs::write(&out, schematic.to_json()?)
                    .with_context(|| format!("Failed to write netlist {}", out.display()))?;
            }
        }
    }

    if !blocking.diagnostics.is_empty() {
        let count = blocking.diagnostics.len();
        eprintln!("\n{}", "Blocking publish:".red().bold());
        pcb_zen::diagnostics::RenderPass.apply(&mut blocking);
        bail!("Publish blocked by {count} diagnostic(s) above; sch.* warnings block like errors.");
    }
    Ok(())
}

fn resolve_remote(repo_root: &Path, force: bool) -> Result<String> {
    let branch = git::symbolic_ref_short_head(repo_root).ok_or_else(|| {
        anyhow::anyhow!("Not on a branch (detached HEAD state). Switch to main before publishing.")
    })?;
    if !force && branch != "main" {
        bail!("On branch '{branch}'. Publishing runs only from 'main'; switch to main first.");
    }
    git::get_branch_remote(repo_root, &branch).ok_or_else(|| {
        anyhow::anyhow!(
            "Branch '{}' is not tracking a remote.\nSet upstream with: git branch --set-upstream-to=<remote>/{}",
            branch, branch
        )
    })
}

fn resolve_fetch_remote(repo_root: &Path) -> Result<String> {
    if let Some(remote) = git::symbolic_ref_short_head(repo_root)
        .and_then(|branch| git::get_branch_remote(repo_root, &branch))
    {
        return Ok(remote);
    }

    let remotes = git::run_output(repo_root, &["remote"])?;
    let remotes: Vec<_> = remotes.lines().collect();
    if remotes.contains(&"origin") {
        return Ok("origin".to_string());
    }
    match remotes.as_slice() {
        [remote] => Ok((*remote).to_string()),
        [] => bail!("No Git remote is configured. Add a remote before publishing."),
        _ => bail!(
            "Unable to select a Git remote for publishing. Configure an 'origin' remote or set the current branch's upstream."
        ),
    }
}

/// Preflight checks run after fetching remote state.
fn preflight_checks(repo_root: &Path, remote: &str) -> Result<()> {
    if git::has_uncommitted_changes(repo_root)? {
        bail!(
            "Working directory has uncommitted changes.\nCommit or stash your changes before publishing."
        );
    }

    let local_sha = git::rev_parse(repo_root, "HEAD")
        .ok_or_else(|| anyhow::anyhow!("Failed to get HEAD commit"))?;
    let remote_ref = format!("{}/main", remote);
    let remote_sha = git::rev_parse(repo_root, &remote_ref)
        .ok_or_else(|| anyhow::anyhow!("Failed to resolve {}", remote_ref))?;

    if local_sha != remote_sha {
        let range = format!("HEAD...{remote_ref}");
        let counts = git::run_output(repo_root, &["rev-list", "--left-right", "--count", &range])?;
        let (ahead, behind) = counts.split_once('\t').unwrap_or(("?", "?"));
        bail!(
            "Local main is {ahead} commit(s) ahead of and {behind} behind {remote_ref}. \
             Pull or push before publishing."
        );
    }

    println!("{} on main @ {}", "✓".green(), &local_sha[..8]);
    Ok(())
}

fn compute_next_version(current: Option<&Version>, bump: ReleaseBump) -> Version {
    match current {
        None => initial_package_version(),
        Some(v) => match bump {
            ReleaseBump::Patch => Version::new(v.major, v.minor, v.patch + 1),
            ReleaseBump::Minor => Version::new(v.major, v.minor + 1, 0),
            ReleaseBump::Major => Version::new(v.major + 1, 0, 0),
        },
    }
}

fn compute_tag_name(
    pkg: &WorkspacePackage,
    version: &Version,
    workspace: &WorkspaceInfo,
) -> String {
    let prefix = tags::compute_tag_prefix(Some(&pkg.rel_path), workspace.path());
    tags::build_tag_name(&prefix, version)
}

fn format_tag_message(url: &str, c: &PublishCandidate) -> String {
    format!("{url} v{}", c.next_version)
}

fn infer_self_bump(
    workspace: &WorkspaceInfo,
    pkg: &WorkspacePackage,
    current: Option<&Version>,
    latest_tag: Option<&str>,
) -> Option<ReleaseBump> {
    let current = current?;
    let range = latest_tag.map(|tag| format!("{tag}..HEAD"));
    git::log_subjects(
        &workspace.root,
        range.as_deref(),
        Some(pkg.rel_path.as_path()),
    )
    .into_iter()
    .map(|subject| ReleaseBump::infer_from_commit(&subject, current))
    .max()
}

fn current_package_version(
    pkg: &WorkspacePackage,
    ws_path: Option<&str>,
    all_tags: &[String],
) -> Option<Version> {
    let tag_prefix = tags::compute_tag_prefix(Some(&pkg.rel_path), ws_path);
    tags::find_latest_version(all_tags, &tag_prefix)
}

/// The package's latest published version and the version `bump` takes it to.
fn package_version_step(
    pkg: &WorkspacePackage,
    ws_path: Option<&str>,
    all_tags: &[String],
    bump: ReleaseBump,
) -> (Option<Version>, Version) {
    let current = current_package_version(pkg, ws_path, all_tags);
    let next = compute_next_version(current.as_ref(), bump);
    (current, next)
}

/// Bumps that need no prompt: the explicit `--bump` level for every package,
/// otherwise the inferred bumps.
fn planned_bumps(
    workspace: &WorkspaceInfo,
    waves: &[Vec<String>],
    cli_bump: Option<BumpType>,
    all_tags: &[String],
) -> BTreeMap<String, ReleaseBump> {
    match cli_bump.and_then(BumpType::release) {
        Some(bump) => uniform_bump_map(waves, bump),
        None => infer_all_bumps(workspace, waves, all_tags),
    }
}

fn infer_all_bumps(
    workspace: &WorkspaceInfo,
    waves: &[Vec<String>],
    all_tags: &[String],
) -> BTreeMap<String, ReleaseBump> {
    let ws_path = workspace.path();
    let mut inferred = BTreeMap::new();

    for wave_urls in waves {
        for url in wave_urls {
            let Some(pkg) = workspace.packages.get(url) else {
                continue;
            };

            let current = current_package_version(pkg, ws_path, all_tags);

            if current.is_none() {
                inferred.insert(url.clone(), ReleaseBump::Minor);
                continue;
            }

            let tag_prefix = tags::compute_tag_prefix(Some(&pkg.rel_path), ws_path);
            let latest_tag = tags::find_latest_tag(all_tags, &tag_prefix);
            let self_bump =
                infer_self_bump(workspace, pkg, current.as_ref(), latest_tag.as_deref());
            let dep_floor = pkg
                .dependencies()
                .filter_map(|dep_url| inferred.get(dep_url).copied())
                .max();

            let inferred_bump = match (self_bump, dep_floor) {
                (Some(self_bump), Some(dep_floor)) => self_bump.max(dep_floor),
                (Some(self_bump), None) => self_bump,
                (None, Some(dep_floor)) => dep_floor,
                (None, None) => ReleaseBump::Patch,
            };

            inferred.insert(url.clone(), inferred_bump);
        }
    }

    inferred
}

fn uniform_bump_map(waves: &[Vec<String>], bump: ReleaseBump) -> BTreeMap<String, ReleaseBump> {
    waves
        .iter()
        .flat_map(|wave| wave.iter())
        .map(|url| (url.clone(), bump))
        .collect()
}

fn collect_publish_tree(
    workspace: &WorkspaceInfo,
    package_urls: &HashSet<String>,
) -> (String, Vec<String>, HashMap<String, Vec<String>>) {
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    let mut has_parent: HashSet<String> = HashSet::new();

    for url in package_urls {
        if let Some(pkg) = workspace.packages.get(url) {
            for dep_url in pkg.dependencies() {
                if package_urls.contains(dep_url) {
                    children
                        .entry(dep_url.to_string())
                        .or_default()
                        .push(url.clone());
                    has_parent.insert(url.clone());
                }
            }
        }
    }

    for deps in children.values_mut() {
        deps.sort();
    }

    let mut roots: Vec<_> = package_urls
        .iter()
        .filter(|url| !has_parent.contains(*url))
        .cloned()
        .collect();
    roots.sort();

    let workspace_url = package_urls
        .iter()
        .next()
        .and_then(|url| {
            workspace.packages.get(url).and_then(|pkg| {
                let rel = pkg.rel_path.to_string_lossy();
                url.strip_suffix(&*rel)
                    .map(|s| s.trim_end_matches('/').to_string())
            })
        })
        .unwrap_or_else(|| "workspace".to_string());

    (workspace_url, roots, children)
}

fn print_publish_tree(
    title: &str,
    workspace: &WorkspaceInfo,
    package_urls: &HashSet<String>,
    mut format_label: impl FnMut(&str, &WorkspacePackage) -> String,
) {
    let (workspace_url, roots, children) = collect_publish_tree(workspace, package_urls);

    println!("{}", format!("{title}:").cyan().bold());

    let _ = pcb_zen::tree::print_tree(workspace_url, roots, |url| {
        let label = if let Some(pkg) = workspace.packages.get(url) {
            format_label(url, pkg)
        } else {
            url.clone()
        };
        (label, children.get(url).cloned().unwrap_or_default())
    });
}

/// Collect all bump types upfront, displaying packages and prompting for choices.
fn collect_all_bumps(
    workspace: &WorkspaceInfo,
    waves: &[Vec<String>],
    cli_bump: Option<BumpType>,
) -> Result<BTreeMap<String, ReleaseBump>> {
    let all_tags = git::list_all_tags_vec(&workspace.root);
    let bumps = planned_bumps(workspace, waves, cli_bump, &all_tags);

    // Explicit levels and `--bump=infer` never prompt.
    if !matches!(cli_bump, None | Some(BumpType::Interactive)) {
        return Ok(bumps);
    }

    let has_published_packages = waves.iter().flat_map(|w| w.iter()).any(|url| {
        workspace
            .packages
            .get(url)
            .and_then(|pkg| pkg.version.as_ref())
            .is_some()
    });

    if !has_published_packages {
        return Ok(bumps);
    }

    collect_interactive_bumps(workspace, waves, &all_tags, bumps)
}

fn collect_interactive_bumps(
    workspace: &WorkspaceInfo,
    waves: &[Vec<String>],
    all_tags: &[String],
    inferred_bumps: BTreeMap<String, ReleaseBump>,
) -> Result<BTreeMap<String, ReleaseBump>> {
    let ws_path = workspace.path();
    println!();
    print_publish_summary("Packages to publish", workspace, &inferred_bumps, all_tags);
    println!();

    match prompt_bump_strategy(waves.iter().map(|wave| wave.len()).sum())? {
        BumpStrategy::Infer => Ok(inferred_bumps),
        BumpStrategy::SameForAll => Ok(uniform_bump_map(waves, prompt_bump_type()?)),
        BumpStrategy::ChooseIndividually => waves
            .iter()
            .flat_map(|wave| wave.iter())
            .filter_map(|url| workspace.packages.get(url).map(|pkg| (url, pkg)))
            .map(|(url, pkg)| {
                let current = current_package_version(pkg, ws_path, all_tags);
                let bump = match current.as_ref() {
                    Some(current) => {
                        prompt_single_bump(&pkg.rel_path.display().to_string(), Some(current))?
                    }
                    None => ReleaseBump::Minor,
                };
                Ok((url.clone(), bump))
            })
            .collect(),
    }
}

/// Print summary of what will be published.
fn print_publish_summary(
    title: &str,
    workspace: &WorkspaceInfo,
    bump_map: &BTreeMap<String, ReleaseBump>,
    all_tags: &[String],
) {
    let ws_path = workspace.path();
    let package_urls = bump_map.keys().cloned().collect::<HashSet<_>>();

    print_publish_tree(title, workspace, &package_urls, |url, pkg| {
        let bump = bump_map.get(url).copied().unwrap_or(ReleaseBump::Minor);
        let (current, next) = package_version_step(pkg, ws_path, all_tags, bump);
        let version_str = match current {
            Some(v) => format!("{} → {}", v, next),
            None => format!("→ {}", next),
        };
        format!("{} {}", pkg.rel_path.display(), version_str.green())
    });
}

fn prompt_bump_strategy(total_packages: usize) -> Result<BumpStrategy> {
    let mut options = vec![BumpStrategy::Infer];
    if total_packages != 1 {
        options.push(BumpStrategy::SameForAll);
    }
    options.push(BumpStrategy::ChooseIndividually);

    Select::new("How do you want to version these packages?", options)
        .prompt()
        .map_err(|e| anyhow::anyhow!("Prompt cancelled: {}", e))
}

fn prompt_bump_type() -> Result<ReleaseBump> {
    let options = [
        ("Patch (x.y.Z) - bug fixes", ReleaseBump::Patch),
        ("Minor (x.Y.0) - new features", ReleaseBump::Minor),
        ("Major (X.0.0) - breaking changes", ReleaseBump::Major),
    ];

    let labels: Vec<_> = options.iter().map(|(l, _)| *l).collect();
    let selected = Select::new("Select version bump:", labels)
        .prompt()
        .map_err(|e| anyhow::anyhow!("Prompt cancelled: {}", e))?;

    Ok(options
        .iter()
        .find(|(l, _)| *l == selected)
        .map(|(_, b)| *b)
        .unwrap_or(ReleaseBump::Minor))
}

fn single_bump_options(current: Option<&Version>) -> Vec<(String, ReleaseBump)> {
    ReleaseBump::SELECTABLE
        .into_iter()
        .map(|b| {
            (
                format!("{} → {}", b.label(), compute_next_version(current, b)),
                b,
            )
        })
        .collect()
}

fn prompt_single_bump(name: &str, current: Option<&Version>) -> Result<ReleaseBump> {
    let ver = current
        .map(|v| v.to_string())
        .unwrap_or_else(|| "unpublished".to_string());
    let options = single_bump_options(current);

    let labels: Vec<_> = options.iter().map(|(l, _)| l.as_str()).collect();
    let selected = Select::new(&format!("{} ({})", name, ver), labels)
        .prompt()
        .map_err(|e| anyhow::anyhow!("Prompt cancelled: {}", e))?;

    Ok(options
        .iter()
        .find(|(l, _)| l == selected)
        .map(|(_, b)| *b)
        .unwrap_or(ReleaseBump::Minor))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcb_test_utils::sandbox::Sandbox;
    use pcb_zen_core::config::WorkspaceConfig;
    use std::path::PathBuf;

    const TEST_WORKSPACE_PCB_TOML: &str = r#"
[workspace]
pcb-version = "0.4"
"#;

    const TEST_REPOSITORY_WORKSPACE_PCB_TOML: &str = r#"
[workspace]
pcb-version = "0.4"
repository = "github.com/example/workspace"
"#;

    const TEST_MODULE_ZEN: &str = r#"
P1 = io(Net)
"#;

    const APP_IMPORTING_DEP_ZEN: &str = r#"
Dep = Module("github.com/example/workspace/modules/Dep/Dep.zen")

P1 = io(Net)
"#;

    fn package_dep_manifest(dep_url: &str, version: &str) -> String {
        format!(
            r#"
[dependencies]
"{dep_url}" = "{version}"
"#
        )
    }

    fn setup_publish_workspace(sb: &mut Sandbox, packages: &[(&str, &str)]) {
        sb.cwd("src").write("pcb.toml", TEST_WORKSPACE_PCB_TOML);

        for (name, pcb_toml) in packages {
            sb.write(format!("modules/{name}/pcb.toml"), pcb_toml)
                .write(format!("modules/{name}/{name}.zen"), TEST_MODULE_ZEN);
        }

        sb.hash_globs(["**/diodeinc/stdlib/*.zen"])
            .init_git()
            .commit("chore: initial workspace");
    }

    fn tag_package(sb: &mut Sandbox, name: &str, version: &str) {
        sb.cwd("src")
            .cmd("git", ["tag", &format!("modules/{name}/v{version}")])
            .stdout_null()
            .stderr_null()
            .run()
            .expect("tag package");
    }

    fn load_workspace(sb: &Sandbox) -> WorkspaceInfo {
        get_workspace_info(&DefaultFileProvider::new(), &sb.root_path().join("src")).unwrap()
    }

    fn package_manifest(sb: &Sandbox, name: &str) -> String {
        std::fs::read_to_string(
            sb.root_path()
                .join("src")
                .join("modules")
                .join(name)
                .join("pcb.toml"),
        )
        .expect("read package manifest")
    }

    fn package_dep_version(sb: &Sandbox, package: &str, dep_url: &str) -> String {
        let manifest: PcbToml =
            toml::from_str(&package_manifest(sb, package)).expect("parse package manifest");
        match manifest.dependencies.direct.get(dep_url) {
            Some(DependencySpec::Version(version)) => version.clone(),
            other => panic!("expected version dependency for {dep_url}, got {other:?}"),
        }
    }

    fn dirty_urls(urls: &[&str]) -> HashSet<String> {
        urls.iter().map(|url| (*url).to_string()).collect()
    }

    fn workspace_with_config(
        root: &str,
        name: Option<&str>,
        repository: Option<&str>,
    ) -> WorkspaceInfo {
        WorkspaceInfo {
            root: PathBuf::from(root),
            cache_dir: PathBuf::new(),
            config: Some(PcbToml {
                workspace: Some(WorkspaceConfig {
                    name: name.map(str::to_string),
                    repository: repository.map(str::to_string),
                    ..WorkspaceConfig::default()
                }),
                ..PcbToml::default()
            }),
            packages: BTreeMap::new(),
            outside_packages: BTreeMap::new(),
            errors: Vec::new(),
        }
    }

    #[test]
    fn fetch_remote_uses_origin_for_untracked_branch() {
        let mut sb = Sandbox::new();
        setup_publish_workspace(&mut sb, &[]);
        sb.cwd("src")
            .cmd("git", ["switch", "-c", "feature"])
            .run()
            .expect("create untracked branch");

        assert_eq!(
            resolve_fetch_remote(&sb.root_path().join("src")).unwrap(),
            "origin"
        );
    }

    #[test]
    fn release_workspace_name_uses_workspace_name_override() {
        let workspace = workspace_with_config(
            "/tmp/IP0010",
            Some("custom"),
            Some("code.diode.computer/diode/b/IP0010"),
        );

        assert_eq!(release_workspace_name(&workspace).unwrap(), "custom");
    }

    #[test]
    fn release_workspace_name_uses_first_repository_path_segment() {
        let workspace =
            workspace_with_config("/tmp/IP0010", None, Some("anything.com/XYZ/boards/IP0010"));

        assert_eq!(release_workspace_name(&workspace).unwrap(), "XYZ");
    }

    #[test]
    fn release_workspace_name_handles_repository_url_forms() {
        assert_eq!(
            workspace_name_from_repository("https://anything.com/XYZ/boards/IP0010.git"),
            Some("XYZ".to_string())
        );
        assert_eq!(
            workspace_name_from_repository("git@anything.com:XYZ/boards/IP0010.git"),
            Some("XYZ".to_string())
        );
        assert_eq!(
            workspace_name_from_repository("anything.com/XYZ.git"),
            Some("XYZ".to_string())
        );
    }

    #[test]
    fn release_workspace_name_preserves_code_diode_owner_segment() {
        let workspace = workspace_with_config(
            "/tmp/IP0010",
            None,
            Some("code.diode.computer/diode/b/IP0010"),
        );

        assert_eq!(release_workspace_name(&workspace).unwrap(), "diode");
    }

    #[test]
    fn release_workspace_name_requires_name_or_repository() {
        let workspace = workspace_with_config("/tmp/IP0010", None, None);

        let err = release_workspace_name(&workspace).unwrap_err();
        assert!(
            err.to_string()
                .contains("Unable to determine Diode workspace name")
        );
    }

    /// Helper to create a dependency map from a list of (package, [dependencies])
    fn deps(entries: &[(&str, &[&str])]) -> HashMap<String, Vec<String>> {
        entries
            .iter()
            .map(|(pkg, deps)| {
                (
                    pkg.to_string(),
                    deps.iter().map(|d| d.to_string()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn test_infer_all_bumps_filters_commit_history_per_package() {
        let mut sb = Sandbox::new();
        setup_publish_workspace(&mut sb, &[("Foo", ""), ("Bar", "")]);
        tag_package(&mut sb, "Foo", "1.2.3");
        tag_package(&mut sb, "Bar", "1.2.3");

        sb.cwd("src")
            .write(
                "modules/Foo/Foo.zen",
                "P1 = io(\"P1\", Net)\nP2 = io(\"P2\", Net)\n",
            )
            .commit("feat(Foo): add second pin")
            .write("modules/Bar/Bar.zen", "P1 = io(\"P1\", Net)\n# cleanup\n")
            .commit("chore(Bar): tidy package");

        let workspace = load_workspace(&sb);
        let waves = compute_publish_waves(&workspace, &dirty_urls(&["modules/Foo", "modules/Bar"]))
            .unwrap();
        let all_tags = git::list_all_tags_vec(&workspace.root);
        let inferred = infer_all_bumps(&workspace, &waves, &all_tags);

        assert_eq!(inferred.get("modules/Foo"), Some(&ReleaseBump::Minor));
        assert_eq!(inferred.get("modules/Bar"), Some(&ReleaseBump::Patch));
    }

    #[test]
    fn test_infer_all_bumps_uses_dependency_floor_across_waves() {
        let mut sb = Sandbox::new();
        setup_publish_workspace(
            &mut sb,
            &[
                ("Dep", ""),
                (
                    "App",
                    r#"
[dependencies]
"modules/Dep" = "1.2.3"
"#,
                ),
            ],
        );
        tag_package(&mut sb, "Dep", "1.2.3");
        tag_package(&mut sb, "App", "1.2.3");

        sb.cwd("src")
            .write(
                "modules/Dep/Dep.zen",
                "P1 = io(\"P1\", Net)\nP2 = io(\"P2\", Net)\n",
            )
            .commit("feat(Dep): add optional pin")
            .write("modules/App/App.zen", "P1 = io(\"P1\", Net)\n# doc tweak\n")
            .commit("chore(App): update docs");

        let workspace = load_workspace(&sb);
        let waves = compute_publish_waves(&workspace, &dirty_urls(&["modules/Dep", "modules/App"]))
            .unwrap();
        let all_tags = git::list_all_tags_vec(&workspace.root);
        let inferred = infer_all_bumps(&workspace, &waves, &all_tags);

        assert_eq!(
            waves,
            vec![
                vec!["modules/Dep".to_string()],
                vec!["modules/App".to_string()]
            ]
        );
        assert_eq!(inferred.get("modules/Dep"), Some(&ReleaseBump::Minor));
        assert_eq!(inferred.get("modules/App"), Some(&ReleaseBump::Minor));
    }

    #[test]
    fn test_infer_all_bumps_treats_non_conventional_commits_conservatively() {
        let mut sb = Sandbox::new();
        setup_publish_workspace(&mut sb, &[("Legacy", ""), ("Stable", "")]);
        tag_package(&mut sb, "Legacy", "0.4.2");
        tag_package(&mut sb, "Stable", "1.4.2");

        sb.cwd("src")
            .write(
                "modules/Legacy/Legacy.zen",
                "P1 = io(\"P1\", Net)\n# compatibility break\n",
            )
            .commit("misc cleanup")
            .write(
                "modules/Stable/Stable.zen",
                "P1 = io(\"P1\", Net)\n# compatibility break\n",
            )
            .commit("some random message");

        let workspace = load_workspace(&sb);
        let waves = compute_publish_waves(
            &workspace,
            &dirty_urls(&["modules/Legacy", "modules/Stable"]),
        )
        .unwrap();
        let all_tags = git::list_all_tags_vec(&workspace.root);
        let inferred = infer_all_bumps(&workspace, &waves, &all_tags);

        assert_eq!(inferred.get("modules/Legacy"), Some(&ReleaseBump::Minor));
        assert_eq!(inferred.get("modules/Stable"), Some(&ReleaseBump::Major));
    }

    #[test]
    fn publish_waves_sync_and_rollback() {
        let mut sb = Sandbox::new();
        setup_publish_workspace(
            &mut sb,
            &[
                ("Dep", ""),
                (
                    "App",
                    &package_dep_manifest("github.com/example/workspace/modules/Dep", "1.2.3"),
                ),
            ],
        );
        sb.cwd("src")
            .write("pcb.toml", TEST_REPOSITORY_WORKSPACE_PCB_TOML)
            .write("modules/App/App.zen", APP_IMPORTING_DEP_ZEN)
            .commit("chore: wire app dependency");
        tag_package(&mut sb, "Dep", "1.2.3");
        tag_package(&mut sb, "App", "1.2.3");

        sb.cwd("src")
            .write("modules/Dep/Dep.zen", "P1 = io(Net)\nP2 = io(Net)\n")
            .commit("feat(Dep): add second pin");

        let mut workspace = load_workspace(&sb);
        let dirty_urls = expand_dirty_set(
            &workspace,
            &dirty_urls(&["github.com/example/workspace/modules/Dep"]),
        );
        let waves = compute_publish_waves(&workspace, &dirty_urls).unwrap();
        let bump_map = uniform_bump_map(&waves, ReleaseBump::Minor);
        let head_before_publish = git::rev_parse(&workspace.root, "HEAD").unwrap();
        let all_tags = git::list_all_tags_vec(&workspace.root);
        let plans = plan_publish_waves(&mut workspace, &bump_map, &waves, &all_tags).unwrap();

        {
            let mut guard = PublishGuard::new(&workspace.root, head_before_publish.clone());
            publish_package_waves(&workspace, &plans, &mut guard).unwrap();

            assert_eq!(guard.tags, vec!["modules/Dep/v1.3.0", "modules/App/v1.3.0"]);
            assert!(guard.has_commits);
            assert!(git::tag_exists(&workspace.root, "modules/Dep/v1.3.0"));
            assert!(git::tag_exists(&workspace.root, "modules/App/v1.3.0"));
            assert_eq!(
                package_dep_version(&sb, "App", "github.com/example/workspace/modules/Dep"),
                "1.3.0"
            );
            assert_eq!(
                git::run_output(&workspace.root, &["log", "-1", "--format=%s"]).unwrap(),
                DEPENDENCY_BUMP_TITLE
            );
        }

        assert_eq!(
            git::rev_parse(&workspace.root, "HEAD").unwrap(),
            head_before_publish
        );
        assert!(!git::tag_exists(&workspace.root, "modules/Dep/v1.3.0"));
        assert!(!git::tag_exists(&workspace.root, "modules/App/v1.3.0"));
        assert_eq!(
            package_dep_version(&sb, "App", "github.com/example/workspace/modules/Dep"),
            "1.2.3"
        );
    }

    /// Helper to normalize waves for comparison (sort within each wave)
    fn normalize(waves: &[Vec<String>]) -> Vec<Vec<String>> {
        waves
            .iter()
            .map(|wave| {
                let mut sorted = wave.clone();
                sorted.sort();
                sorted
            })
            .collect()
    }

    #[test]
    fn test_empty_deps() {
        let result = compute_waves_from_deps(&HashMap::new()).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_diamond_dependency() {
        // d depends on b and c, both b and c depend on a
        // Should publish: a, then b+c together, then d
        let result = compute_waves_from_deps(&deps(&[
            ("a", &[]),
            ("b", &["a"]),
            ("c", &["a"]),
            ("d", &["b", "c"]),
        ]))
        .unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(normalize(&result)[0], vec!["a"]);
        assert_eq!(normalize(&result)[1], vec!["b", "c"]);
        assert_eq!(normalize(&result)[2], vec!["d"]);
    }

    #[test]
    fn test_multiple_roots() {
        // Two independent chains: a->b and c->d
        let result = compute_waves_from_deps(&deps(&[
            ("a", &[]),
            ("b", &["a"]),
            ("c", &[]),
            ("d", &["c"]),
        ]))
        .unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(normalize(&result)[0], vec!["a", "c"]);
        assert_eq!(normalize(&result)[1], vec!["b", "d"]);
    }

    #[test]
    fn test_complex_graph() {
        // e depends on c and d
        // c depends on a and b
        // d depends on b
        // a, b are roots
        let result = compute_waves_from_deps(&deps(&[
            ("a", &[]),
            ("b", &[]),
            ("c", &["a", "b"]),
            ("d", &["b"]),
            ("e", &["c", "d"]),
        ]))
        .unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(normalize(&result)[0], vec!["a", "b"]);
        assert_eq!(normalize(&result)[1], vec!["c", "d"]);
        assert_eq!(normalize(&result)[2], vec!["e"]);
    }

    #[test]
    fn test_deps_to_non_dirty_packages_ignored() {
        // b depends on a, but only b is in the map (a is clean/already published)
        // b should be in wave 1 since its dependency on a doesn't count
        let result = compute_waves_from_deps(&deps(&[("b", &["a"])])).unwrap();
        assert_eq!(normalize(&result), vec![vec!["b"]]);
    }

    #[test]
    fn test_cycle_detection() {
        // a depends on b, b depends on a - cycle!
        let err = compute_waves_from_deps(&deps(&[("a", &["b"]), ("b", &["a"])]))
            .expect_err("expected cycle error");
        assert_eq!(err, vec!["a", "b", "a"]);
    }

    #[test]
    fn test_self_cycle_detection() {
        let err =
            compute_waves_from_deps(&deps(&[("a", &["a"])])).expect_err("expected self cycle");
        assert_eq!(err, vec!["a", "a"]);
    }

    #[test]
    fn test_single_bump_options_always_show_patch_minor_major() {
        let cases = [
            (
                Some(Version::new(0, 3, 5)),
                vec![
                    ("Patch → 0.3.6".to_string(), ReleaseBump::Patch),
                    ("Minor → 0.4.0".to_string(), ReleaseBump::Minor),
                    ("Major → 1.0.0".to_string(), ReleaseBump::Major),
                ],
            ),
            (
                None,
                vec![
                    ("Patch → 0.1.0".to_string(), ReleaseBump::Patch),
                    ("Minor → 0.1.0".to_string(), ReleaseBump::Minor),
                    ("Major → 0.1.0".to_string(), ReleaseBump::Major),
                ],
            ),
        ];

        for (current, expected) in cases {
            assert_eq!(single_bump_options(current.as_ref()), expected);
        }
    }
}
