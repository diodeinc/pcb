use anyhow::{Context, Result};
use clap::Args;
use log::debug;
use pcb_sch::Schematic;
use pcb_ui::prelude::*;
use pcb_zen::workspace::WorkspaceInfoExt;
use pcb_zen_core::config::find_workspace_root;
use pcb_zen_core::resolution::ResolutionResult;
use pcb_zen_core::{
    DefaultFileProvider, Diagnostics, DiagnosticsPass, EvalContext, EvalContextConfig, FileProvider,
};
use rayon::prelude::*;
use serde_json::Value as JsonValue;
use starlark::collections::SmallMap;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info_span, instrument};

use crate::config_input::{CONFIG_ARG_HELP, parse_config_overrides};
use crate::file_walker;

pub(crate) struct BuildEvalState {
    caches: Arc<pcb_zen_core::lang::eval::EvalCaches>,
    file_provider: Arc<DefaultFileProvider>,
    resolution: Arc<ResolutionResult>,
}

pub(crate) struct BuildResult {
    pub(crate) schematic: Option<Schematic>,
    pub(crate) diagnostics: Diagnostics,
    pub(crate) eval_output: Option<pcb_zen_core::EvalOutput>,
}

impl BuildEvalState {
    pub(crate) fn new(resolution: ResolutionResult) -> Self {
        Self {
            caches: Arc::default(),
            file_provider: Arc::new(DefaultFileProvider::new()),
            resolution: Arc::new(resolution),
        }
    }

    pub(crate) fn file_provider(&self) -> &dyn FileProvider {
        self.file_provider.as_ref()
    }

    pub(crate) fn eval(
        &self,
        zen_path: &Path,
        inputs: SmallMap<String, JsonValue>,
    ) -> pcb_zen_core::WithDiagnostics<pcb_zen_core::EvalOutput> {
        let source_path = self
            .file_provider
            .canonicalize(zen_path)
            .expect("failed to canonicalise input path");
        let mut ctx = EvalContext::from_caches_and_config(
            self.caches.clone(),
            EvalContextConfig::new(self.file_provider.clone(), self.resolution.clone()),
        )
        .set_source_path(source_path);
        ctx.set_json_inputs(inputs);
        ctx.eval()
    }

    fn eval_and_analyze(
        &self,
        zen_path: &Path,
        inputs: SmallMap<String, JsonValue>,
        full_schematic: bool,
    ) -> BuildResult {
        let source_path = self
            .file_provider
            .canonicalize(zen_path)
            .expect("failed to canonicalise input path");
        let mut ctx = EvalContext::from_caches_and_config(
            self.caches.clone(),
            EvalContextConfig::new(self.file_provider.clone(), self.resolution.clone()),
        )
        .set_source_path(source_path);
        ctx.set_json_inputs(inputs);
        let in_rayon = rayon::current_thread_index().is_some();
        let (eval_result, spawned_preload) = ctx.eval_with_root_hook(|root_output| {
            (!in_rayon)
                .then(|| resolve_root_schematic_project_path(root_output))
                .flatten()
                .map(|path| {
                    let provider = self.file_provider.clone();
                    std::thread::spawn(move || {
                        pcbc::kicad_schematic::KicadProject::load_with_provider(&path, &provider)
                    })
                })
        });
        let pending_linked = spawned_preload.flatten();
        let mut diagnostics = eval_result.diagnostics;

        let (eval_output, schematic) = if let Some(eval_output) = eval_result.output {
            // An unresolved (or malformed) link still needs sch.project diagnostics.
            let has_linked_schematic = eval_output
                .sch_module()
                .properties()
                .contains_key(pcb_sch::ATTR_SCHEMATIC_PATH);
            let mode = if full_schematic || has_linked_schematic {
                pcb_zen_core::convert::SchematicBuildMode::Full
            } else {
                pcb_zen_core::convert::SchematicBuildMode::Compact
            };
            let ((check_diags, symbol_diags), (sch_res, erc_diags)) = rayon::join(
                || {
                    rayon::join(
                        || {
                            let _span = info_span!("electrical_checks").entered();
                            starlark::environment::Module::with_temp_heap(|module| {
                                let checks =
                                    eval_output.collect_electrical_checks_at(module.heap());
                                let mut out = Vec::with_capacity(checks.len());
                                if !checks.is_empty() {
                                    let mut eval = starlark::eval::Evaluator::new(&module);
                                    for (check, def_mod) in checks {
                                        let mv = module.heap().alloc(def_mod.clone()).to_value();
                                        out.push(
                                            pcb_zen_core::lang::electrical_check::execute_electrical_check(
                                                &mut eval, check, mv,
                                            ),
                                        );
                                    }
                                }
                                out
                            })
                        },
                        || {
                            let files = self.file_provider.as_ref();
                            let mut out =
                                eval_output.check_symbols_with_caches(files, &self.caches);
                            out.extend(eval_output.check_pinouts(files, &self.caches));
                            out
                        },
                    )
                },
                || {
                    let res = {
                        let _span = info_span!("to_schematic").entered();
                        eval_output.to_schematic_with_mode(mode)
                    };
                    let erc = res
                        .output
                        .as_ref()
                        .map(|schematic| pcb_zen_core::run_schematic_erc(&eval_output, schematic));
                    (res, erc)
                },
            );

            let linked_diags = if has_linked_schematic && let Some(schematic) = &sch_res.output {
                let preloaded = pending_linked.and_then(|h| h.join().ok());
                let _span = info_span!("linked_schematic_diagnostics").entered();
                pcbc::kicad_schematic::linked_schematic_diagnostics(schematic, zen_path, preloaded)
            } else {
                Vec::new()
            };

            diagnostics.diagnostics.extend(check_diags);
            diagnostics.diagnostics.extend(symbol_diags);
            diagnostics
                .diagnostics
                .extend(sch_res.diagnostics.diagnostics);
            for diag in erc_diags.into_iter().flat_map(|e| e.diagnostics) {
                diagnostics.push_unique(diag);
            }
            diagnostics.diagnostics.extend(linked_diags);
            (Some(eval_output), sch_res.output)
        } else {
            (None, None)
        };

        BuildResult {
            schematic,
            diagnostics,
            eval_output,
        }
    }

    #[instrument(name = "build_file", skip_all, fields(file = %zen_path.file_name().unwrap().to_string_lossy()))]
    pub(crate) fn build(
        &self,
        zen_path: &Path,
        inputs: SmallMap<String, JsonValue>,
        passes: Vec<Box<dyn DiagnosticsPass>>,
        deny_warnings: bool,
        has_errors: &mut bool,
        has_warnings: &mut bool,
    ) -> BuildResult {
        let file_name = zen_path.file_name().unwrap().to_string_lossy();
        debug!("Compiling Zener file: {}", zen_path.display());
        let spinner = Spinner::builder(format!("{file_name}: Building")).start();

        let mut res = self.eval_and_analyze(zen_path, inputs, true);
        if res.diagnostics.diagnostics.is_empty() && res.schematic.is_none() {
            spinner.set_message(format!("{file_name}: No output generated"));
        }
        spinner.finish();
        if finalize_diagnostics(
            &file_name,
            &mut res.diagnostics,
            &passes,
            deny_warnings,
            has_errors,
            has_warnings,
        ) {
            res.schematic = None;
        }
        res
    }
}

fn diagnostics_status(diagnostics: &Diagnostics, deny_warnings: bool) -> (bool, bool) {
    let (mut warn, mut err) = (false, false);
    for d in diagnostics.diagnostics.iter().filter(|d| !d.suppressed) {
        warn |= d.severity == starlark::errors::EvalSeverity::Warning;
        err |= d.severity == starlark::errors::EvalSeverity::Error;
    }
    (warn, err || (deny_warnings && warn))
}

fn finalize_diagnostics(
    file_name: &str,
    diagnostics: &mut Diagnostics,
    passes: &[Box<dyn DiagnosticsPass>],
    deny_warnings: bool,
    has_errors: &mut bool,
    has_warnings: &mut bool,
) -> bool {
    {
        let _span = info_span!("diagnostics_passes").entered();
        diagnostics.apply_passes(passes);
    }
    let (warn, failed) = diagnostics_status(diagnostics, deny_warnings);
    *has_warnings |= warn;
    if failed {
        *has_errors = true;
        eprintln!(
            "{} {}: Build failed",
            pcb_ui::icons::error(),
            file_name.with_style(Style::Red).bold()
        );
    }
    failed
}

fn resolve_root_schematic_project_path(eval_output: &pcb_zen_core::EvalOutput) -> Option<PathBuf> {
    let root = eval_output.sch_module();
    let raw = root
        .properties()
        .get(pcb_sch::ATTR_SCHEMATIC_PATH)?
        .unpack_str()?;
    if raw.starts_with(pcb_sch::PACKAGE_URI_PREFIX) {
        eval_output.resolution().resolve_package_uri(raw).ok()
    } else {
        Some(pcb_zen_core::normalize_path(
            &Path::new(root.source_path()).parent()?.join(raw),
        ))
    }
}

pub fn create_diagnostics_passes(
    suppress: &[String],
    promote: &[String],
) -> Vec<Box<dyn DiagnosticsPass>> {
    let mut passes = create_diagnostics_processing_passes(suppress, promote);
    passes.push(Box::new(pcb_zen::diagnostics::RenderPass));
    passes
}

pub(crate) fn create_diagnostics_processing_passes(
    suppress: &[String],
    promote: &[String],
) -> Vec<Box<dyn DiagnosticsPass>> {
    let mut passes: Vec<Box<dyn DiagnosticsPass>> = vec![
        Box::new(pcb_zen_core::FilterHiddenPass),
        Box::new(pcb_zen_core::SuppressPass::new(suppress.to_vec())),
        Box::new(pcb_zen_core::CommentSuppressPass::new()),
    ];
    if !promote.is_empty() {
        passes.push(Box::new(pcb_zen_core::PromotePass::new(promote.to_vec())));
    }
    passes.push(Box::new(pcb_zen_core::AggregatePass));
    passes
}

#[derive(Args, Debug, Default, Clone)]
#[command(about = "Build PCB projects from .zen files")]
pub struct BuildArgs {
    /// .zen file(s) or directory to build. Defaults to current directory.
    ///
    /// When multiple paths are provided, each path must be a .zen file in the same workspace.
    #[arg(value_name = "PATH", value_hint = clap::ValueHint::AnyPath)]
    pub paths: Vec<PathBuf>,

    #[arg(long = "config", value_name = "KEY=VALUE", help = CONFIG_ARG_HELP)]
    pub config: Vec<String>,

    /// Print JSON netlist to stdout (undocumented)
    #[arg(long = "netlist", hide = true)]
    pub netlist: bool,

    /// Write build diagnostics as JSON to PATH, or '-' for stdout
    #[arg(long = "diagnostics", value_name = "PATH", value_hint = clap::ValueHint::AnyPath)]
    pub diagnostics: Option<PathBuf>,

    /// Write JSON dependencies for one .zen file to a new file at PATH.
    /// Lists absolute file paths (including missing inputs) and directories searched.
    #[arg(long, value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub dep_info: Option<PathBuf>,

    /// Disable network access (offline mode) - only use vendored dependencies
    #[arg(long = "offline")]
    pub offline: bool,

    /// Set lint level to deny (treat as error). Use 'warnings' for all warnings,
    /// or specific lint names like 'unstable-refs'
    #[arg(short = 'D', long = "deny", value_name = "LINT")]
    pub deny: Vec<String>,

    /// Suppress diagnostics by kind or severity. Use 'warnings' or 'errors' for all
    /// warnings/errors, or specific kinds like 'electrical.voltage_mismatch'.
    /// Supports hierarchical matching (e.g., 'electrical' matches 'electrical.voltage_mismatch')
    #[arg(short = 'S', long = "suppress", value_name = "KIND")]
    pub suppress: Vec<String>,

    /// Promote diagnostics from advice to warning. Use 'style' for all style hints,
    /// or specific kinds like 'style.naming.io'. Useful for enforcing conventions in CI.
    /// Supports hierarchical matching (e.g., 'style' matches 'style.naming.io')
    #[arg(short = 'W', long = "warn", value_name = "KIND")]
    pub warn: Vec<String>,
}

pub(crate) enum BuildInput {
    Discover {
        path: Option<PathBuf>,
    },
    ExplicitFiles {
        workspace_root: PathBuf,
        files: Vec<PathBuf>,
    },
}

impl BuildInput {
    pub(crate) fn resolve_path(&self) -> Option<&Path> {
        match self {
            Self::Discover { path } => path.as_deref(),
            Self::ExplicitFiles { workspace_root, .. } => Some(workspace_root.as_path()),
        }
    }

    pub(crate) fn collect_zen_files(
        &self,
        workspace_info: &pcb_zen::WorkspaceInfo,
    ) -> Result<Vec<PathBuf>> {
        match self {
            Self::Discover { path } => Ok(file_walker::collect_workspace_zen_files(
                path.as_deref(),
                workspace_info,
            )?),
            Self::ExplicitFiles { files, .. } => {
                for file in files {
                    anyhow::ensure!(
                        workspace_info.package_url_for_zen(file).is_some(),
                        "Build file is outside the resolved workspace packages: {}",
                        file.display()
                    );
                }
                Ok(files.clone())
            }
        }
    }
}

pub(crate) fn select_build_input(paths: &[PathBuf], has_config: bool) -> Result<BuildInput> {
    if has_config {
        anyhow::ensure!(
            paths.len() == 1 && !paths[0].is_dir(),
            "--config requires a single .zen file target"
        );
        file_walker::require_zen_file(&paths[0])?;
    }
    if paths.len() <= 1 {
        return Ok(BuildInput::Discover {
            path: paths.first().cloned(),
        });
    }

    let mut files: Vec<PathBuf> = paths
        .iter()
        .map(|p| {
            file_walker::require_zen_file(p)?;
            p.canonicalize()
                .with_context(|| format!("Failed to canonicalize {}", p.display()))
        })
        .collect::<Result<_>>()?;

    let file_provider = DefaultFileProvider::new();
    let find_root = |f: &Path| {
        find_workspace_root(&file_provider, f)
            .with_context(|| format!("Failed to find workspace for {}", f.display()))
    };
    let workspace_root = find_root(&files[0])?;
    anyhow::ensure!(
        workspace_root.join("pcb.toml").is_file(),
        "Multiple build paths require a workspace with pcb.toml"
    );
    for file in &files[1..] {
        let root = find_root(file)?;
        anyhow::ensure!(
            root == workspace_root,
            "All build paths must belong to the same workspace\n  {} is in {}\n  expected {}",
            file.display(),
            root.display(),
            workspace_root.display()
        );
    }

    files.sort();
    files.dedup();
    Ok(BuildInput::ExplicitFiles {
        workspace_root,
        files,
    })
}

fn print_component_count(file_name: &str, count: usize) {
    eprintln!(
        "{} {} ({count} components)",
        pcb_ui::icons::success(),
        file_name.with_style(Style::Green).bold()
    );
}

pub fn print_build_success(file_name: &str, schematic: &Schematic) {
    let count = schematic
        .instances
        .values()
        .filter(|i| i.kind == pcb_sch::InstanceKind::Component)
        .count();
    print_component_count(file_name, count);
}

enum TargetOutput {
    Netlist(Result<String>),
    Components(usize),
}

// Keep both the spelling used by the evaluator and the target of any symlink.
// A missing file can still have a symlinked parent.
fn absolute_inputs(paths: &mut BTreeSet<PathBuf>) -> Result<()> {
    for path in std::mem::take(paths) {
        let path = std::path::absolute(path)?;
        paths.insert(pcb_zen_core::normalize_path(&path));
        for prefix in path.ancestors() {
            if let Ok(target) = prefix.canonicalize() {
                paths.insert(pcb_zen_core::normalize_path(
                    &target.join(path.strip_prefix(prefix)?),
                ));
                break;
            }
        }
    }
    Ok(())
}

pub fn execute(args: BuildArgs) -> Result<()> {
    anyhow::ensure!(
        !(args.netlist && args.diagnostics.as_deref() == Some(Path::new("-"))),
        "--diagnostics - cannot be used with --netlist because both write JSON to stdout"
    );
    // Directory builds also depend on target discovery and ignore rules.
    if let Some(path) = &args.dep_info {
        anyhow::ensure!(
            matches!(args.paths.as_slice(), [target] if target.is_file()),
            "--dep-info requires a single .zen file target"
        );
        anyhow::ensure!(
            args.diagnostics.as_ref() != Some(path),
            "--dep-info and --diagnostics must use different paths"
        );
    }

    let _warmup = std::thread::spawn(|| {
        let _ = pcb_zen_core::EvalContext::build_globals();
    });
    let build_input = select_build_input(&args.paths, !args.config.is_empty())?;
    let config_inputs = parse_config_overrides(&args.config)?;
    let resolution = crate::resolve::resolve(build_input.resolve_path(), args.offline)?;
    let workspace_root = resolution.workspace_info.root.clone();
    let zen_files = build_input.collect_zen_files(&resolution.workspace_info)?;
    let mut eval_state = BuildEvalState::new(resolution);
    if args.dep_info.is_some() {
        Arc::make_mut(&mut eval_state.file_provider).track_inputs();
    }

    let deny_warnings = args.deny.iter().any(|d| d == "warnings");
    let (mut has_errors, mut has_warnings) = (false, false);
    let mut diagnostics_report = BTreeMap::new();
    let mut fixable = HashSet::new();
    let render: Vec<Box<dyn DiagnosticsPass>> = vec![Box::new(pcb_zen::diagnostics::RenderPass)];
    let single_file = zen_files.len() <= 1;

    let run_one = |p: &PathBuf| {
        let mut res = eval_state.eval_and_analyze(p, config_inputs.clone(), args.netlist);
        {
            let _span = info_span!("processing_passes").entered();
            let passes = create_diagnostics_processing_passes(&args.suppress, &args.warn);
            res.diagnostics.apply_passes(&passes);
        }
        if diagnostics_status(&res.diagnostics, deny_warnings).1 {
            res.schematic = None;
        }
        let sch = res.schematic.take().or_else(|| {
            args.netlist
                .then(|| {
                    res.eval_output
                        .as_ref()?
                        .to_schematic_with_diagnostics()
                        .output
                })
                .flatten()
        });
        let output = sch.as_ref().map(|s| {
            if args.netlist {
                TargetOutput::Netlist(s.to_json())
            } else {
                TargetOutput::Components(
                    s.instances
                        .values()
                        .filter(|i| i.kind == pcb_sch::InstanceKind::Component)
                        .count(),
                )
            }
        });
        let diagnostics = std::mem::take(&mut res.diagnostics);
        if single_file {
            std::mem::forget((res, sch));
        }
        (diagnostics, output)
    };

    let results: Vec<_> = if single_file {
        zen_files.iter().map(run_one).collect()
    } else {
        // Schedule shallowest files (top-level boards) first so long builds overlap with leaf files,
        // while preserving exact original ordering for output and diagnostics.
        let mut order: Vec<usize> = (0..zen_files.len()).collect();
        order.sort_by_key(|&i| zen_files[i].components().count());
        let mut indexed: Vec<_> = order
            .into_par_iter()
            .map(|i| (i, run_one(&zen_files[i])))
            .collect();
        indexed.sort_by_key(|(i, _)| *i);
        indexed.into_iter().map(|(_, r)| r).collect()
    };
    for (zen_path, (mut diagnostics, output)) in zen_files.iter().zip(results) {
        let file_name = zen_path.file_name().unwrap().to_string_lossy();
        finalize_diagnostics(
            &file_name,
            &mut diagnostics,
            &render,
            deny_warnings,
            &mut has_errors,
            &mut has_warnings,
        );
        fixable.extend(
            diagnostics
                .iter()
                .filter(|d| !d.suppressed)
                .map(|d| d.innermost())
                .filter(|d| !d.fix.is_empty())
                .map(|d| (d.path.clone(), d.span)),
        );
        if args.diagnostics.is_some() {
            let source_file = zen_path
                .strip_prefix(&workspace_root)
                .unwrap_or(zen_path)
                .display()
                .to_string();
            let entries: Vec<_> = diagnostics
                .iter()
                .map(|d| {
                    let mut report = pcb_zen_core::DiagnosticReport::from_diagnostic(d);
                    // Build gating uses the outer severity, not the nested cause's.
                    report.severity = d.severity;
                    report
                })
                .collect();
            diagnostics_report.insert(source_file, entries);
        }
        match output {
            Some(TargetOutput::Netlist(Ok(json))) => println!("{json}"),
            Some(TargetOutput::Netlist(Err(e))) => {
                eprintln!("Error serializing netlist to JSON: {e}");
                has_errors = true;
            }
            Some(TargetOutput::Components(count)) => print_component_count(&file_name, count),
            None => {}
        }
    }
    if let Some(path) = args.dep_info {
        let mut inputs = eval_state
            .file_provider
            .take_inputs()
            .expect("tracking enabled for --dep-info");
        inputs.files.extend(args.paths);
        let cache = eval_state.resolution.workspace_info.workspace_cache_dir();
        for root in eval_state.resolution.package_roots().values() {
            inputs.files.insert(root.join("pcb.toml"));
            // Resolution prefers a vendor copy even if it appears after this build.
            if let Ok(package) = root.strip_prefix(&cache) {
                let vendor = workspace_root.join("vendor").join(package);
                inputs.files.insert(vendor.join("pcb.toml"));
                inputs.files.insert(vendor);
            }
        }
        inputs
            .files
            .extend(["pcb.toml", "pcb.lock", "pcb.sum"].map(|name| workspace_root.join(name)));
        absolute_inputs(&mut inputs.files)?;
        absolute_inputs(&mut inputs.directories)?;
        std::fs::File::create_new(&path)
            .with_context(|| format!("Failed to create dep-info at {}", path.display()))?
            .write_all(&serde_json::to_vec(&inputs)?)?;
    }
    if single_file {
        std::mem::forget(eval_state);
    }

    if let Some(output_path) = &args.diagnostics {
        let json = serde_json::to_string_pretty(&diagnostics_report)
            .context("Failed to serialize diagnostics")?;
        if output_path == Path::new("-") {
            println!("{json}");
        } else {
            std::fs::write(output_path, json).with_context(|| {
                format!("Failed to write diagnostics to {}", output_path.display())
            })?;
        }
    }
    if !fixable.is_empty() {
        eprintln!("{} fixable with `pcb fix`", fixable.len());
    }
    anyhow::ensure!(!has_errors, "Build failed with errors");
    Ok(())
}
