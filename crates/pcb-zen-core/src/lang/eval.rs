#![allow(clippy::arc_with_non_send_sync)]

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, RwLock, Weak},
};

use anyhow::anyhow;
use pcb_sch::physical::PhysicalValue;
use pcb_sexpr::{Span, edit::Edit};
use starlark::{
    PrintHandler,
    codemap::ResolvedSpan,
    collections::SmallMap,
    environment::{FrozenModule, Globals, GlobalsBuilder, LibraryExtension, Module},
    errors::{EvalMessage, EvalSeverity},
    eval::{Evaluator, FileLoader},
    syntax::{AstModule, Dialect},
    values::{FrozenHeapName, Heap, Value},
};
use starlark_syntax::syntax::{
    ast::{AstExpr, AstStmt, Expr, LoadArgP, Stmt, StmtP},
    module::AstModuleFields,
    top_level_stmts::top_level_stmts,
};

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use rayon::prelude::*;

use tracing::{info_span, instrument};

use crate::{
    Diagnostic, FileProvider, ResolveContext, WithDiagnostics,
    convert::ModuleConverter,
    lang::{
        assert::assert_globals,
        binding,
        builtin::builtin_globals,
        component::component_globals,
        context::{ContextValue, FrozenContextValue, PendingChildInfo},
        electrical_check::ElectricalCheck,
        r#enum::EnumValue,
        evaluator_ext::EvaluatorExt,
        file::file_globals,
        footprint::validate_footprints,
        interface::interface_globals,
        module::{LazyPositions, ModulePath, ModuleValue, module_globals},
        path::format_relative_path_as_package_uri,
        spice_model::{CachedSpiceModel, model_globals},
        style_lint::{ast_style_lints, is_ast_style_diagnostic},
        symbol::SymbolValue,
        symbol_check::{check_symbols, fix_symbols},
        test_bench::{TestBenchValue, test_bench_globals},
        type_info::{ParameterInfo, TypeInfo},
    },
    load_spec::LoadSpec,
    resolution::{PackageScopeKey, PackageUrlResolution, ResolutionResult, ResolvedPackageScope},
};

pub use super::evaluator_ext::EvalContextRef;

const PRELUDE: &[(&str, &[&str])] = &[
    ("@stdlib/io.zen", &["io", "input", "output"]),
    (
        "@stdlib/nets.zen",
        &["Net", "Power", "Ground", "NotConnected"],
    ),
    ("@stdlib/properties.zen", &["Project", "Layout", "Part"]),
    ("@stdlib/board.zen", &["Board"]),
];

const PRELUDE_FALLBACKS: &[Option<&str>] = &[
    None,
    Some("@stdlib/interfaces.zen"),
    None,
    Some("@stdlib/board_config.zen"),
];

fn canonical_or_self(path: &Path, fp: &dyn FileProvider) -> PathBuf {
    fp.canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn path_starts_with_canonical(path: &Path, prefix: &Path, fp: &dyn FileProvider) -> bool {
    canonical_or_self(path, fp).starts_with(canonical_or_self(prefix, fp))
}

fn explicit_prelude_load_diagnostics(
    ast: &AstModule,
    config: &EvalContextConfig,
) -> Vec<Diagnostic> {
    let Some(source_path) = config
        .source_path
        .as_deref()
        .filter(|_| !config.prelude().is_empty())
    else {
        return Vec::new();
    };

    let top_level = top_level_stmts(ast.statement());
    let has_candidate_load = top_level.iter().any(|stmt| {
        matches!(stmt.node, StmtP::Load(ref load) if load.args.iter().any(|arg| {
            PRELUDE.iter().any(|(_, syms)| syms.contains(&arg.their.node.as_str()))
        }))
    });
    if !has_candidate_load {
        return Vec::new();
    }

    let fp = config.file_provider.as_ref();
    let prelude_modules: Vec<_> = config
        .prelude()
        .iter()
        .enumerate()
        .flat_map(|(i, (m, syms))| {
            std::iter::once(*m)
                .chain(PRELUDE_FALLBACKS[i])
                .filter_map(|path| {
                    config
                        .resolve_path(path, source_path)
                        .ok()
                        .map(|p| (canonical_or_self(&p, fp), *syms))
                })
        })
        .collect();

    let fixable = config.resolution.is_workspace_file(source_path);
    let source = ast.codemap().source();
    let mut diagnostics = Vec::new();

    for stmt in top_level {
        let StmtP::Load(load) = &stmt.node else {
            continue;
        };
        if !load.args.iter().any(|arg| {
            PRELUDE
                .iter()
                .any(|(_, syms)| syms.contains(&arg.their.node.as_str()))
        }) {
            continue;
        }
        let Ok(load_path) = config.resolve_path(&load.module.node, source_path) else {
            continue;
        };
        let load_path = canonical_or_self(&load_path, fp);
        let Some((_, syms)) = prelude_modules.iter().find(|(p, _)| p == &load_path) else {
            continue;
        };

        let explicit: Vec<&str> = load
            .args
            .iter()
            .filter_map(|LoadArgP { their, .. }| {
                syms.contains(&their.node.as_str())
                    .then_some(their.node.as_str())
            })
            .collect();
        if explicit.is_empty() {
            continue;
        }

        let names = match explicit.as_slice() {
            [name] => format!("`{name}` is"),
            names => format!(
                "{} are",
                names
                    .iter()
                    .map(|n| format!("`{n}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        let redundant = |arg: &LoadArgP<_>| {
            syms.contains(&arg.their.node.as_str()) && arg.local.node.ident == arg.their.node
        };
        let off = |p: starlark::codemap::Pos| p.get() as usize;
        let spans = if load.args.iter().all(redundant) {
            vec![Span::new(off(stmt.span.begin()), off(stmt.span.end()))]
        } else {
            let before = std::iter::once(load.module.span.end())
                .chain(load.args.iter().map(|a| a.span().end()));
            load.args
                .iter()
                .zip(before)
                .filter(|(a, _)| redundant(a))
                .map(|(a, b)| Span::new(off(b), off(a.span().end())))
                .collect()
        };
        let fix = spans
            .into_iter()
            .filter(|s| fixable && !source[s.start..s.end].contains('#'))
            .map(Edit::delete)
            .collect();
        diagnostics.push(
            Diagnostic::categorized(
                &source_path.to_string_lossy(),
                &format!(
                    "{names} available from the @stdlib prelude; remove from this explicit `load()`"
                ),
                "stdlib.prelude_load",
                EvalSeverity::Warning,
            )
            .with_span(Some(ast.codemap().file_span(stmt.span).resolve_span()))
            .with_fix(fix),
        );
    }
    diagnostics
}

struct CollectingPrintHandler(RefCell<Vec<String>>);

impl PrintHandler for CollectingPrintHandler {
    fn println(&self, text: &str) -> starlark::Result<()> {
        eprintln!("{text}");
        self.0.borrow_mut().push(text.to_string());
        Ok(())
    }
}

fn serialize_parameter_value(value: Value<'_>) -> Option<serde_json::Value> {
    if let Some(ev) = value.downcast_ref::<EnumValue>() {
        return Some(serde_json::Value::String(ev.value().to_string()));
    }
    if let Some(&pv) = value.downcast_ref::<PhysicalValue>() {
        return Some(serde_json::Value::String(pv.to_string()));
    }
    value.to_json_value().ok()
}

#[derive(Clone)]
pub struct EvalOutput {
    pub ast: Arc<AstModule>,
    root_path: ModulePath,
    modules: BTreeMap<ModulePath, FrozenModule>,
    pub signature: Vec<ParameterInfo>,
    pub print_output: Vec<String>,
    resolution: Arc<ResolutionResult>,
    active_root_package: Option<String>,
}

#[derive(Clone)]
struct CachedModule {
    module: FrozenModule,
    warnings: Vec<Diagnostic>,
}

type LoadCacheKey = (Option<PackageScopeKey>, PathBuf);
pub(crate) type SymbolCacheKey = (PathBuf, Option<String>);
pub(crate) type SpiceCacheKey = (PathBuf, String);

pub(crate) struct ParsedSource {
    pub(crate) ast: Arc<AstModule>,
    pub(crate) positions: Arc<LazyPositions>,
    pub(crate) binding_diagnostics: Vec<Diagnostic>,
    pub(crate) style_lints: Vec<Diagnostic>,
    pub(crate) prelude_load_diagnostics: Option<Vec<Diagnostic>>,
    pub(crate) prelude_mask: u8,
    pub(crate) needs_static_typechecking: bool,
}

fn analyze_ast_usage(ast: &AstModule) -> (u8, bool) {
    let mut loaded: HashSet<&str> = HashSet::new();
    let mut has_defs = false;
    let mut mask: u8 = 0;

    fn visit_top<'a>(stmt: &'a AstStmt, loaded: &mut HashSet<&'a str>, has_defs: &mut bool) {
        match &**stmt {
            Stmt::Statements(stmts) => stmts.iter().for_each(|s| visit_top(s, loaded, has_defs)),
            Stmt::Load(load) => loaded.extend(load.args.iter().map(|a| a.local.ident.as_str())),
            Stmt::Def(_) => *has_defs = true,
            _ => {}
        }
    }
    fn visit_e<'a>(expr: &'a AstExpr, loaded: &HashSet<&'a str>, mask: &mut u8) {
        if let Expr::Identifier(ident) = &**expr {
            let name = ident.ident.as_str();
            if !loaded.contains(name) {
                for (i, &(_, syms)) in PRELUDE.iter().enumerate() {
                    if (*mask & (1 << i)) == 0 && syms.contains(&name) {
                        *mask |= 1 << i;
                    }
                }
            }
        }
        expr.visit_expr(|child| visit_e(child, loaded, mask));
    }

    let root = ast.statement();
    visit_top(root, &mut loaded, &mut has_defs);
    root.visit_expr(|e| visit_e(e, &loaded, &mut mask));
    (mask, has_defs)
}

pub(crate) struct CacheMap<K, V>(RwLock<HashMap<K, V>>);
impl<K, V> Default for CacheMap<K, V> {
    fn default() -> Self {
        Self(RwLock::new(HashMap::new()))
    }
}
impl<K: Eq + std::hash::Hash, V: Clone> CacheMap<K, V> {
    pub(crate) fn get(&self, key: &K) -> Option<V> {
        self.0.read().unwrap().get(key).cloned()
    }
    pub(crate) fn insert(&self, key: K, value: V) {
        self.0.write().unwrap().insert(key, value);
    }
}

pub(crate) struct SingleFlightCache<K, V>(RwLock<HashMap<K, Arc<OnceLock<V>>>>);
impl<K, V> Default for SingleFlightCache<K, V> {
    fn default() -> Self {
        Self(RwLock::new(HashMap::new()))
    }
}
impl<K: Eq + std::hash::Hash, V> SingleFlightCache<K, V> {
    pub(crate) fn slot(&self, key: K) -> Arc<OnceLock<V>> {
        if let Some(slot) = self.0.read().unwrap().get(&key) {
            return slot.clone();
        }
        self.0.write().unwrap().entry(key).or_default().clone()
    }

    pub(crate) fn get_cloned(&self, key: &K) -> Option<V>
    where
        V: Clone,
    {
        self.0.read().unwrap().get(key)?.get().cloned()
    }
}

impl EvalOutput {
    pub fn star_module(&self) -> &FrozenModule {
        &self.modules[&self.root_path]
    }
    pub fn sch_module(&self) -> &ModuleValue<'_> {
        &frozen_context(self.star_module()).module
    }
    pub fn resolution(&self) -> &ResolutionResult {
        &self.resolution
    }

    pub fn check_context(
        &self,
        file_provider: Arc<dyn FileProvider>,
        source_path: PathBuf,
    ) -> EvalContext {
        let mut config = EvalContextConfig::new(file_provider, self.resolution.clone());
        config.active_root_package = self.active_root_package.clone();
        EvalContext::from_caches_and_config(Arc::default(), config.set_source_path(source_path))
    }

    pub fn module_tree(&self) -> BTreeMap<ModulePath, &ModuleValue<'_>> {
        self.modules
            .iter()
            .map(|(p, m)| (p.clone(), &frozen_context(m).module))
            .collect()
    }

    pub fn module_tree_at<'v>(&self, heap: Heap<'v>) -> BTreeMap<ModulePath, &'v ModuleValue<'v>> {
        self.modules
            .iter()
            .map(|(p, m)| {
                let ctx = m
                    .extra_value_ref()
                    .expect("extra value should be set before freezing")
                    .add_to_heap(heap)
                    .downcast_ref::<FrozenContextValue>()
                    .expect("extra value should be a FrozenContextValue");
                (p.clone(), &ctx.module)
            })
            .collect()
    }

    pub fn validate_footprints(&self, fp: &dyn FileProvider) -> Vec<Diagnostic> {
        validate_footprints(&self.module_tree(), &self.resolution, fp)
    }
    pub fn check_symbols(&self, fp: &dyn FileProvider) -> Vec<Diagnostic> {
        check_symbols(&self.module_tree(), &self.resolution, fp, None)
    }
    pub fn check_symbols_with_caches(
        &self,
        fp: &dyn FileProvider,
        caches: &EvalCaches,
    ) -> Vec<Diagnostic> {
        check_symbols(&self.module_tree(), &self.resolution, fp, Some(caches))
    }
    pub fn fix_symbols(&self, fp: &dyn FileProvider, fixed: &mut BTreeMap<PathBuf, String>) {
        fix_symbols(&self.module_tree(), &self.resolution, fp, fixed)
    }

    pub fn component_count(&self) -> usize {
        self.modules
            .values()
            .map(|m| frozen_context(m).module.components().count())
            .sum()
    }

    pub fn to_schematic_with_diagnostics(&self) -> WithDiagnostics<pcb_sch::Schematic> {
        self.to_schematic_with_mode(crate::convert::SchematicBuildMode::Full)
    }

    pub fn to_schematic_with_mode(
        &self,
        mode: crate::convert::SchematicBuildMode,
    ) -> WithDiagnostics<pcb_sch::Schematic> {
        let mut result = ModuleConverter::new().build(&self.modules, mode);
        if let Some(ref mut schematic) = result.output {
            schematic.package_roots = self.resolution.package_roots();
            for inst in schematic
                .instances
                .values_mut()
                .filter(|i| i.kind == pcb_sch::InstanceKind::Module)
            {
                for key in [pcb_sch::ATTR_LAYOUT_PATH, pcb_sch::ATTR_SCHEMATIC_PATH] {
                    if let Some(raw) = inst
                        .attributes
                        .get(key)
                        .and_then(|v| v.string())
                        .map(str::to_owned)
                        && !raw.starts_with(pcb_sch::PACKAGE_URI_PREFIX)
                        && let Some(uri) = format_relative_path_as_package_uri(
                            &raw,
                            inst.type_ref.source_path.parent(),
                            &self.resolution,
                        )
                    {
                        inst.add_attribute(key.to_string(), pcb_sch::AttributeValue::String(uri));
                    }
                }
            }
        }
        result
    }

    pub fn to_schematic(&self) -> anyhow::Result<pcb_sch::Schematic> {
        let result = self.to_schematic_with_diagnostics();
        match result.output {
            Some(s) if !result.diagnostics.has_errors() => Ok(s),
            other => {
                let prefix = if other.is_some() {
                    "Schematic conversion had errors"
                } else {
                    "Schematic conversion failed"
                };
                let errors = result
                    .diagnostics
                    .diagnostics
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n");
                Err(anyhow!("{prefix}:\n{errors}"))
            }
        }
    }

    pub fn collect_testbenches(&self) -> Vec<&TestBenchValue<'_>> {
        self.module_tree()
            .into_values()
            .flat_map(|m| m.testbenches())
            .collect()
    }
    pub fn collect_testbenches_at<'v>(&self, heap: Heap<'v>) -> Vec<&'v TestBenchValue<'v>> {
        self.module_tree_at(heap)
            .into_values()
            .flat_map(|m| m.testbenches())
            .collect()
    }
    pub fn collect_electrical_checks(&self) -> Vec<(&ElectricalCheck<'_>, &ModuleValue<'_>)> {
        self.module_tree()
            .into_values()
            .flat_map(|m| m.electrical_checks().map(move |c| (c, m)))
            .collect()
    }
    pub fn collect_electrical_checks_at<'v>(
        &self,
        heap: Heap<'v>,
    ) -> Vec<(&'v ElectricalCheck<'v>, &'v ModuleValue<'v>)> {
        self.module_tree_at(heap)
            .into_values()
            .flat_map(|m| m.electrical_checks().map(move |c| (c, m)))
            .collect()
    }
}

pub(crate) fn frozen_context(module: &FrozenModule) -> &FrozenContextValue<'_> {
    module
        .extra_value_ref()
        .unwrap()
        .value()
        .downcast_ref::<FrozenContextValue>()
        .unwrap()
}

#[derive(Default)]
pub struct EvalCaches {
    pub(crate) source_cache: SingleFlightCache<PathBuf, Result<Arc<ParsedSource>, Box<Diagnostic>>>,
    load_cache: CacheMap<LoadCacheKey, CachedModule>,
    stdlib_load_cache: SingleFlightCache<PathBuf, Result<CachedModule, Option<Box<Diagnostic>>>>,
    direct_load_cache: CacheMap<(Option<String>, PathBuf, String), (PathBuf, CachedModule)>,
    resolve_cache: CacheMap<(Option<String>, PathBuf, String), PathBuf>,
    canonical_cache: CacheMap<PathBuf, PathBuf>,
    pub(crate) file_cache: CacheMap<(Option<String>, PathBuf, String), String>,
    pub(crate) direct_symbol_cache:
        CacheMap<(Option<String>, PathBuf, String, Option<String>), SymbolValue>,
    stdlib_roots: OnceLock<(PathBuf, PathBuf)>,
    prelude_modules: [OnceLock<FrozenModule>; 4],
    pub(crate) symbol_cache: SingleFlightCache<SymbolCacheKey, Result<SymbolValue, String>>,
    pub(crate) spice_cache: CacheMap<SpiceCacheKey, CachedSpiceModel>,
    pub(crate) footprint_pads_cache: CacheMap<PathBuf, Option<std::collections::BTreeSet<String>>>,
    pub(crate) symbol_check_cache: CacheMap<
        (PathBuf, String, Option<PathBuf>),
        Vec<pcb_eda::kicad::symbol_check::SymbolIssue>,
    >,
}

#[derive(Clone)]
pub struct EvalContextConfig {
    pub(crate) file_provider: Arc<dyn FileProvider>,
    pub(crate) resolution: Arc<ResolutionResult>,
    pub(crate) module_path: ModulePath,
    pub(crate) load_chain: HashSet<PathBuf>,
    pub(crate) source_path: Option<PathBuf>,
    pub(crate) active_root_package: Option<String>,
    pub(crate) contents: Option<String>,
    pub(crate) strict_io_config: bool,
    pub(crate) inject_prelude: bool,
}

impl EvalContextConfig {
    pub fn new(file_provider: Arc<dyn FileProvider>, resolution: Arc<ResolutionResult>) -> Self {
        Self {
            file_provider,
            resolution,
            module_path: ModulePath::root(),
            load_chain: HashSet::new(),
            source_path: None,
            active_root_package: None,
            contents: None,
            strict_io_config: false,
            inject_prelude: true,
        }
    }

    pub fn set_source_path(mut self, path: PathBuf) -> Self {
        self.inject_prelude = self.inject_prelude
            && !path_starts_with_canonical(
                &path,
                &self.resolution.workspace_info.workspace_stdlib_dir(),
                self.file_provider.as_ref(),
            );
        if self.active_root_package.is_none() {
            let canonical = canonical_or_self(&path, self.file_provider.as_ref());
            self.active_root_package = self
                .resolution
                .frozen_root_for_file(&canonical)
                .map(|(url, _)| url.to_string());
        }
        self.source_path = Some(path);
        self
    }

    pub fn set_source_contents<S: Into<String>>(mut self, contents: S) -> Self {
        self.contents = Some(contents.into());
        self
    }

    pub fn set_inject_prelude(mut self, inject: bool) -> Self {
        self.inject_prelude = inject;
        self
    }

    pub fn prelude(&self) -> &'static [(&'static str, &'static [&'static str])] {
        if self.inject_prelude { PRELUDE } else { &[] }
    }

    fn child_config(&self, module_path: ModulePath) -> Self {
        let mut load_chain = self.load_chain.clone();
        if let Some(ref source) = self.source_path {
            load_chain.insert(source.clone());
        }
        Self {
            file_provider: self.file_provider.clone(),
            resolution: self.resolution.clone(),
            module_path,
            load_chain,
            source_path: None,
            active_root_package: self.active_root_package.clone(),
            contents: None,
            strict_io_config: false,
            inject_prelude: self.inject_prelude,
        }
    }

    pub fn child_for_load(&self, child_module_path: ModulePath, target_path: PathBuf) -> Self {
        self.child_config(child_module_path)
            .set_source_path(target_path)
    }

    pub fn child_for_pending(&self, child_name: &str) -> Self {
        let mut child_path = self.module_path.clone();
        child_path.push(child_name);
        self.child_config(child_path)
    }

    pub(crate) fn file_provider(&self) -> &dyn FileProvider {
        &*self.file_provider
    }

    fn package_scope_for_file(&self, path: &Path) -> Option<ResolvedPackageScope<'_>> {
        self.resolution
            .package_scope_for_file(path, self.active_root_package.as_deref())
    }

    fn current_package_scope(&self, file: &Path) -> anyhow::Result<ResolvedPackageScope<'_>> {
        self.package_scope_for_file(file).ok_or_else(|| {
            anyhow!(
                "Internal error: current file not in any package: {}",
                file.display()
            )
        })
    }

    pub fn resolve_path(&self, path: &str, current_file: &Path) -> anyhow::Result<PathBuf> {
        let spec =
            LoadSpec::parse(path).ok_or_else(|| anyhow!("Invalid load path spec: {path}"))?;
        self.resolve_spec(&spec, current_file)
    }

    pub fn resolve_spec(&self, spec: &LoadSpec, current_file: &Path) -> anyhow::Result<PathBuf> {
        let current_file = self.file_provider.canonicalize(current_file)?;
        let mut ctx = ResolveContext::new(self.file_provider(), current_file, spec.clone());
        self.resolve(&mut ctx)
    }

    fn resolve_url(&self, context: &mut ResolveContext) -> anyhow::Result<PathBuf> {
        let scope = self.current_package_scope(&context.current_file)?;
        let mut full_url = if let LoadSpec::Stdlib { path } = context.latest_spec() {
            let root = self.resolution.workspace_info.workspace_stdlib_dir();
            return Ok(if path.as_os_str().is_empty() {
                root
            } else {
                root.join(path)
            });
        } else {
            context
                .latest_spec()
                .to_full_url()
                .expect("resolve_url called with non-URL spec")
        };

        let resolved = match crate::package_url::resolve_package_reference(&full_url, |c| {
            scope.resolve_package_url(c)
        }) {
            Some((matched, res)) => {
                full_url = matched.into_owned();
                Some(res)
            }
            None => None,
        };

        if let Some(target_pkg) = self
            .resolution
            .workspace_info
            .package_url_for_url(&full_url)
            && scope.package_url() != Some(target_pkg)
            && !matches!(resolved, Some(PackageUrlResolution::Dependency { .. }))
        {
            anyhow::bail!(
                "No declared dependency matches '{target_pkg}' required by '{full_url}'\n  Run `pcb sync` to update [dependencies] in pcb.toml"
            );
        }

        let (matched_dep, root_path) = match resolved {
            Some(PackageUrlResolution::OwnPackage) => anyhow::bail!(
                "{} uses package URL '{full_url}' that points into its own package '{}'; use a relative path instead",
                context.current_file.display(),
                scope.display()
            ),
            Some(PackageUrlResolution::Dependency { dep_url, root }) => (dep_url, root),
            None => anyhow::bail!(
                "No declared dependency matches '{full_url}'\n  Add a dependency to [dependencies] in pcb.toml that covers this path"
            ),
        };

        let rel = full_url
            .strip_prefix(matched_dep)
            .and_then(|s| s.strip_prefix('/'))
            .unwrap_or("");
        let full_path = if rel.is_empty() {
            root_path.to_path_buf()
        } else {
            root_path.join(rel)
        };
        if !self.file_provider.exists(&full_path) {
            anyhow::bail!(
                "File not found: {rel} (resolved to: {}, dep root: {})",
                full_path.display(),
                root_path.display()
            );
        }
        Ok(full_path)
    }

    fn resolve_relative(&self, context: &mut ResolveContext) -> anyhow::Result<PathBuf> {
        let LoadSpec::Path { path, .. } = context.latest_spec() else {
            unreachable!("resolve_relative called on non-Path spec");
        };
        let path = path.clone();
        let scope = self.current_package_scope(&context.current_file)?;
        let current_dir = context
            .current_file
            .parent()
            .ok_or_else(|| anyhow!("Current file has no parent directory"))?;

        let canonical_resolved = context
            .file_provider
            .canonicalize(&current_dir.join(&path))?;
        let canonical_root = context.file_provider.canonicalize(scope.root())?;

        let target_root = self
            .package_scope_for_file(&canonical_resolved)
            .map(|s| canonical_or_self(s.root(), context.file_provider));
        let mut crosses = target_root.as_deref() != Some(&canonical_root);
        if !crosses
            && let (Some(cur_url), Some(tgt_url)) = (
                self.resolution
                    .workspace_package_url_for_path(self.file_provider(), &context.current_file),
                self.resolution
                    .workspace_package_url_for_path(self.file_provider(), &canonical_resolved),
            )
        {
            crosses = cur_url != tgt_url;
        }

        if crosses {
            let current_url = self
                .resolution
                .package_url_for_file(
                    &context.current_file,
                    self.active_root_package.as_deref(),
                    self.file_provider(),
                )
                .ok_or_else(|| {
                    anyhow!(
                        "Cannot determine package URL for '{}'",
                        context.current_file.display()
                    )
                })?;
            let dir_url = current_url
                .rsplit_once('/')
                .map_or(current_url.as_str(), |(d, _)| d);
            let target_url = crate::normalize_url_path(&format!(
                "{dir_url}/{}",
                path.to_string_lossy().replace('\\', "/")
            ))?;
            context.push_spec(LoadSpec::Package {
                package: target_url,
                path: PathBuf::new(),
            })?;
            return self.resolve_url(context);
        }

        crate::validate_path_case_with_canonical(&path, &canonical_resolved)?;
        Ok(canonical_resolved)
    }

    pub(crate) fn resolve(&self, context: &mut ResolveContext) -> anyhow::Result<PathBuf> {
        if let LoadSpec::Package { package, path, .. } = context.latest_spec() {
            let expanded = self
                .current_package_scope(&context.current_file)?
                .expand_alias(package)
                .ok_or_else(|| anyhow!("Unknown alias '@{package}'"))?
                .to_string();
            let spec = LoadSpec::Package {
                package: expanded,
                path: path.clone(),
            };
            if &spec != context.latest_spec() {
                context.push_spec(spec)?;
            }
        }

        let resolved_path = match context.latest_spec().clone() {
            LoadSpec::PackageUri { uri } => self.resolution.resolve_package_uri(&uri)?,
            LoadSpec::Path { path, .. } if path.is_absolute() => {
                context.file_provider.canonicalize(&path)?
            }
            LoadSpec::Path { .. } => self.resolve_relative(context)?,
            _ => self.resolve_url(context)?,
        };

        let canonical = context.file_provider.canonicalize(&resolved_path)?;
        if !self
            .resolution
            .contains_path(context.file_provider, &canonical)
        {
            anyhow::bail!(
                "'{}' resolves outside the workspace and its dependencies",
                context.original_spec()
            );
        }

        if context.file_provider.exists(&resolved_path) {
            crate::validate_path_case_with_canonical(&resolved_path, &canonical)?;
            Ok(resolved_path)
        } else if context.original_spec().allow_not_exist() {
            Ok(resolved_path)
        } else {
            Err(anyhow!("File not found: {}", resolved_path.display()))
        }
    }
}

pub struct EvalContext {
    caches: Arc<EvalCaches>,
    config: EvalContextConfig,
    load_diagnostics: RefCell<Vec<Diagnostic>>,
    introspection_warnings: Arc<Mutex<Vec<Diagnostic>>>,
    parent: Option<(FrozenModule, usize)>,
    json_inputs: SmallMap<String, serde_json::Value>,
}

impl EvalContext {
    pub fn new(file_provider: Arc<dyn FileProvider>, mut resolution: ResolutionResult) -> Self {
        resolution.canonicalize_keys(&*file_provider);
        Self::from_caches_and_config(
            Arc::default(),
            EvalContextConfig::new(file_provider, Arc::new(resolution)),
        )
    }

    pub fn from_caches_and_config(caches: Arc<EvalCaches>, config: EvalContextConfig) -> Self {
        Self {
            caches,
            config,
            load_diagnostics: RefCell::new(Vec::new()),
            introspection_warnings: Arc::new(Mutex::new(Vec::new())),
            parent: None,
            json_inputs: SmallMap::new(),
        }
    }

    pub fn config(&self) -> &EvalContextConfig {
        &self.config
    }
    pub fn get_config(&self) -> &EvalContextConfig {
        &self.config
    }
    pub(crate) fn caches(&self) -> &EvalCaches {
        &self.caches
    }
    pub(crate) fn caches_weak(&self) -> Weak<EvalCaches> {
        Arc::downgrade(&self.caches)
    }
    pub(crate) fn introspection_warnings_weak(&self) -> Weak<Mutex<Vec<Diagnostic>>> {
        Arc::downgrade(&self.introspection_warnings)
    }
    pub fn source_path(&self) -> Option<&PathBuf> {
        self.config.source_path.as_ref()
    }
    pub fn get_source_path(&self) -> Option<&Path> {
        self.config.source_path.as_deref()
    }
    pub fn module_path(&self) -> &ModulePath {
        &self.config.module_path
    }
    pub fn strict_io_config(&self) -> bool {
        self.config.strict_io_config
    }
    pub fn file_provider(&self) -> &dyn FileProvider {
        self.config.file_provider()
    }
    pub fn resolution(&self) -> &ResolutionResult {
        &self.config.resolution
    }
    pub fn set_inject_prelude(mut self, inject: bool) -> Self {
        self.config.inject_prelude = inject;
        self
    }
    pub fn set_source_contents<S: Into<String>>(mut self, contents: S) -> Self {
        self.config.contents = Some(contents.into());
        self
    }
    pub fn set_source_path(mut self, path: PathBuf) -> Self {
        self.config = self.config.set_source_path(path);
        self
    }
    pub fn set_json_inputs(&mut self, json_inputs: SmallMap<String, serde_json::Value>) {
        self.json_inputs.extend(json_inputs);
    }

    pub(crate) fn resolve_path_cached(
        &self,
        path: &str,
        current_file: &Path,
    ) -> anyhow::Result<PathBuf> {
        let key = (
            self.config.active_root_package.clone(),
            current_file.to_path_buf(),
            path.to_string(),
        );
        if let Some(cached) = self.caches.resolve_cache.get(&key) {
            return Ok(cached);
        }
        let resolved = self.config.resolve_path(path, current_file)?;
        self.caches.resolve_cache.insert(key, resolved.clone());
        Ok(resolved)
    }

    pub fn build_globals() -> Globals {
        static GLOBALS: OnceLock<Globals> = OnceLock::new();
        GLOBALS
            .get_or_init(|| {
                GlobalsBuilder::extended_by(&[
                    LibraryExtension::RecordType,
                    LibraryExtension::Typing,
                    LibraryExtension::StructType,
                    LibraryExtension::Print,
                    LibraryExtension::Debug,
                    LibraryExtension::Partial,
                    LibraryExtension::Breakpoint,
                    LibraryExtension::SetType,
                    LibraryExtension::Json,
                ])
                .with(builtin_globals)
                .with(component_globals)
                .with(module_globals)
                .with(interface_globals)
                .with(assert_globals)
                .with(file_globals)
                .with(model_globals)
                .with(test_bench_globals)
                .build()
            })
            .clone()
    }

    pub(crate) fn canonical_path(&self, path: &Path) -> PathBuf {
        let key = path.to_path_buf();
        self.caches.canonical_cache.get(&key).unwrap_or_else(|| {
            let c = canonical_or_self(path, self.file_provider());
            self.caches.canonical_cache.insert(key, c.clone());
            c
        })
    }

    fn is_stdlib_canonical(&self, canonical: &Path) -> bool {
        let (ws_stdlib, root_stdlib) = self.caches.stdlib_roots.get_or_init(|| {
            let fp = self.file_provider();
            (
                canonical_or_self(
                    &self.config.resolution.workspace_info.workspace_stdlib_dir(),
                    fp,
                ),
                canonical_or_self(
                    &self.config.resolution.workspace_info.root.join("stdlib"),
                    fp,
                ),
            )
        });
        canonical.starts_with(ws_stdlib) || canonical.starts_with(root_stdlib)
    }

    fn load_cache_key(&self, path: &Path) -> (LoadCacheKey, bool) {
        let canonical = self.canonical_path(path);
        let is_stdlib = self.is_stdlib_canonical(&canonical);
        let scope = if is_stdlib {
            None
        } else {
            self.config.resolution.load_cache_scope_key_for_file(
                &canonical,
                self.config.active_root_package.as_deref(),
            )
        };
        ((scope, canonical), is_stdlib)
    }

    fn get_cached_module(&self, path: &Path) -> Option<CachedModule> {
        let (key, is_stdlib) = self.load_cache_key(path);
        if is_stdlib {
            self.caches.stdlib_load_cache.get_cloned(&key.1)?.ok()
        } else {
            self.caches.load_cache.get(&key)
        }
    }

    #[cfg(test)]
    fn cache_module(&self, path: PathBuf, module: CachedModule) {
        let (key, _) = self.load_cache_key(&path);
        self.caches.load_cache.insert(key, module);
    }

    pub(crate) fn eval_for_introspection(
        self,
        canonical_path: &Path,
    ) -> Option<(FrozenModule, Vec<Diagnostic>)> {
        if let Some(cached) = self.get_cached_module(canonical_path) {
            return Some((cached.module, cached.warnings));
        }
        let caches = self.caches.clone();
        let (key, is_stdlib) = self.load_cache_key(canonical_path);
        let run = || {
            let result = self.eval_body_with_prelude(true);
            if result.diagnostics.iter().any(Diagnostic::is_error) {
                return Err(None);
            }
            let Some(output) = result.output else {
                return Err(None);
            };
            let warnings: Vec<Diagnostic> = result
                .diagnostics
                .iter()
                .filter(|d| matches!(d.severity, EvalSeverity::Warning))
                .cloned()
                .collect();
            Ok(CachedModule {
                module: output.star_module().clone(),
                warnings,
            })
        };
        let cached = if is_stdlib {
            let slot = caches.stdlib_load_cache.slot(key.1);
            slot.get_or_init(run).clone().ok()?
        } else {
            let cached = run().ok()?;
            caches.load_cache.insert(key, cached.clone());
            cached
        };
        Some((cached.module, cached.warnings))
    }

    fn initialize_context_value<'v>(&self, module: &Module<'v>, positions: Arc<LazyPositions>) {
        let heap = module.heap();
        let ctx_val = heap
            .alloc(ContextValue::from_context_with_positions(self, positions))
            .to_value();
        module.set_extra_value(ctx_val);
        let ctx = ctx_val.downcast_ref::<ContextValue>().unwrap();

        {
            let mut mv = ctx.module_mut();
            for (name, json) in self.json_inputs.iter() {
                mv.add_input(name.clone(), heap.alloc(json).to_value());
            }
        }
        if let Some((parent, index)) = &self.parent {
            let parent_ctx = parent
                .extra_value_ref()
                .expect("parent extra value should be set")
                .add_to_heap(heap)
                .downcast_ref::<FrozenContextValue>()
                .expect("parent extra value should be a FrozenContextValue");
            let pending = &parent_ctx.pending_children[*index];
            {
                let mut mv = ctx.module_mut();
                for (name, value) in &pending.inputs {
                    mv.add_input(name.clone(), *value);
                }
                mv.set_parent_component_modifiers(pending.component_modifiers.clone());
                mv.call_site = Some((
                    pending.info.call_site_path.clone(),
                    pending.info.call_site_span,
                ));
            }
            if let Some(props) = &pending.properties {
                for (name, value) in props {
                    ctx.add_property(name.clone(), *value);
                }
            }
        }
    }

    fn apply_component_modifiers(eval: &mut Evaluator) -> starlark::Result<()> {
        let Some(module) = eval.module_value() else {
            return Ok(());
        };
        let children = module.children().clone();
        let own = module.component_modifiers().clone();
        let parent = module.parent_component_modifiers().clone();
        let all = module.collect_all_component_modifiers_as_values();
        drop(module);

        for child in &children {
            for modifier in own.iter().chain(&parent) {
                eval.eval_function(*modifier, &[*child], &[])?;
            }
        }
        if let Some(ctx) = eval.context_value() {
            for pending in ctx.pending_children_mut().iter_mut() {
                pending.component_modifiers = all.clone();
            }
        }
        Ok(())
    }

    fn parse_ast(&self, filename: &str, contents: String) -> starlark::Result<AstModule> {
        let _span = info_span!("parse").entered();
        let mut dialect = Dialect::Extended;
        dialect.enable_f_strings = true;
        AstModule::parse(filename, contents, &dialect)
    }

    fn parsed_source(&self) -> Result<Arc<ParsedSource>, Box<WithDiagnostics<EvalOutput>>> {
        let source_path = self
            .config
            .source_path
            .as_deref()
            .expect("source_path is set before eval");
        let canonical = self.canonical_path(source_path);
        let is_stdlib = self.is_stdlib_canonical(&canonical);
        let build = |contents: String| -> Result<Arc<ParsedSource>, Box<Diagnostic>> {
            let ast = Arc::new(
                self.parse_ast(
                    source_path.to_str().expect("path is not a string"),
                    contents.clone(),
                )
                .map_err(|err| {
                    Box::new(Diagnostic::from(EvalMessage::from_error(source_path, &err)))
                })?,
            );
            if is_stdlib {
                return Ok(Arc::new(ParsedSource {
                    positions: Arc::new(LazyPositions::from_source(&contents)),
                    binding_diagnostics: Vec::new(),
                    style_lints: Vec::new(),
                    prelude_load_diagnostics: Some(Vec::new()),
                    prelude_mask: 0,
                    needs_static_typechecking: false,
                    ast,
                }));
            }
            let (prelude_mask, has_defs) = analyze_ast_usage(&ast);
            Ok(Arc::new(ParsedSource {
                positions: Arc::new(LazyPositions::from_source(&contents)),
                binding_diagnostics: binding::check_bindings(&ast, source_path),
                style_lints: ast_style_lints(
                    &ast,
                    self.config.resolution.is_workspace_file(source_path),
                ),
                prelude_load_diagnostics: self
                    .config
                    .inject_prelude
                    .then(|| explicit_prelude_load_diagnostics(&ast, &self.config)),
                prelude_mask,
                needs_static_typechecking: has_defs,
                ast,
            }))
        };
        let res = if let Some(contents) = &self.config.contents {
            build(contents.clone())
        } else {
            let cache_key = if is_stdlib {
                canonical
            } else {
                source_path.to_path_buf()
            };
            self.caches
                .source_cache
                .slot(cache_key)
                .get_or_init(|| {
                    let contents = self.file_provider().read_file(source_path).map_err(|err| {
                        Box::new(Diagnostic::from(anyhow!("Failed to read file: {err}")))
                    })?;
                    build(contents)
                })
                .clone()
        };
        res.map_err(|diag| {
            Box::new(WithDiagnostics {
                output: None,
                diagnostics: vec![*diag].into(),
            })
        })
    }

    #[instrument(
        name = "eval",
        skip_all,
        fields(
            module = %self.config.module_path,
            file = self.config.source_path.as_ref().and_then(|p| p.file_name()?.to_str()).unwrap_or("")
        )
    )]
    pub fn eval(self) -> WithDiagnostics<EvalOutput> {
        self.eval_with_root_hook(|_| ()).0
    }

    /// Evaluate the root module, invoke `on_root` once the root body completes,
    /// then evaluate child modules in parallel.
    pub fn eval_with_root_hook<R>(
        self,
        on_root: impl FnOnce(&EvalOutput) -> R,
    ) -> (WithDiagnostics<EvalOutput>, Option<R>) {
        let config = self.config.clone();
        let caches = self.caches.clone();
        let mut result = self.eval_body();
        let mut hook_result = None;
        if let Some(output) = &mut result.output {
            hook_result = Some(on_root(output));
            let parent = output.star_module().clone();
            let pending: Vec<PendingChildInfo> = frozen_context(&parent)
                .pending_children
                .iter()
                .map(|p| p.info.clone())
                .collect();
            #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
            let iter = pending.into_par_iter();
            #[cfg(not(all(feature = "native", not(target_arch = "wasm32"))))]
            let iter = pending.into_iter();
            let children: Vec<_> = iter
                .enumerate()
                .map(|(index, p)| {
                    Self::from_caches_and_config(
                        caches.clone(),
                        config.child_for_pending(&p.final_name),
                    )
                    .process_pending_child(parent.clone(), p, index)
                })
                .collect();
            for child in children {
                result
                    .diagnostics
                    .diagnostics
                    .extend(child.diagnostics.diagnostics);
                if let Some(child) = child.output {
                    output.modules.extend(child.modules);
                }
            }
        }
        (result, hook_result)
    }

    fn eval_body(self) -> WithDiagnostics<EvalOutput> {
        self.eval_body_with_prelude(false)
    }

    fn eval_body_with_prelude(self, full_prelude: bool) -> WithDiagnostics<EvalOutput> {
        if self.config.source_path.is_none() {
            return anyhow!("source_path not set on Context before eval()").into();
        }
        let source = match self.parsed_source() {
            Ok(s) => s,
            Err(failure) => return *failure,
        };
        let source_path = self.config.source_path.as_ref().unwrap();

        {
            let mut diags = self.load_diagnostics.borrow_mut();
            diags.extend(source.binding_diagnostics.iter().cloned());
            if self.config.inject_prelude {
                match &source.prelude_load_diagnostics {
                    Some(d) => diags.extend(d.iter().cloned()),
                    None => {
                        diags.extend(explicit_prelude_load_diagnostics(&source.ast, &self.config))
                    }
                }
            }
        }

        Module::with_temp_heap(|module| {
            let prelude_mask = if full_prelude {
                u8::MAX
            } else {
                source.prelude_mask
            };
            if prelude_mask != 0 {
                self.inject_prelude(&module, prelude_mask);
            }
            self.initialize_context_value(&module, source.positions.clone());

            let print_handler = CollectingPrintHandler(RefCell::new(Vec::new()));
            let eval_result = {
                let mut eval_ctx_ref = EvalContextRef::new(&self);
                let mut eval = Evaluator::new(&module);
                eval.enable_static_typechecking(source.needs_static_typechecking);
                eval.set_loader(&self);
                eval.set_print_handler(&print_handler);
                eval.extra_mut = Some(&mut eval_ctx_ref);
                let globals = Self::build_globals();
                let _span = info_span!("starlark_eval").entered();
                eval.eval_module(AstModule::clone(&source.ast), &globals)
                    .and_then(|_| Self::apply_component_modifiers(&mut eval))
            };

            let print_output = print_handler.0.into_inner();
            let mut diagnostics = self.take_load_diagnostics();

            match eval_result {
                Ok(_) => {
                    let heap_name = FrozenHeapName::user(format!(
                        "{}:{}",
                        self.config.module_path,
                        source_path.display()
                    ));
                    let frozen_module = {
                        let _span = info_span!("freeze_module").entered();
                        module
                            .freeze_named(heap_name)
                            .expect("failed to freeze module")
                    };
                    let extra = frozen_context(&frozen_module);

                    if extra
                        .module
                        .introduced_nets()
                        .values()
                        .any(|n| n.kind != "NotConnected" && n.name.is_pending_inference())
                    {
                        diagnostics.push(anyhow!("Net is unnamed").into());
                        return WithDiagnostics {
                            output: None,
                            diagnostics: diagnostics.into(),
                        };
                    }

                    let signature = if self.parent.is_none() {
                        extra
                            .module
                            .signature()
                            .iter()
                            .map(|p| ParameterInfo {
                                name: p.name.clone(),
                                type_info: TypeInfo::from_value(p.type_value),
                                required: !p.optional,
                                default_value: p.default_value.and_then(serialize_parameter_value),
                                default_display: p.default_display(),
                                allowed_values: p.allowed_values.as_ref().map(|vs| {
                                    vs.iter()
                                        .copied()
                                        .filter_map(serialize_parameter_value)
                                        .collect()
                                }),
                                allowed_display: p.allowed_display(),
                                help: p.help.clone(),
                                direction: p.direction,
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };

                    if !self.json_inputs.is_empty() {
                        let mut unknown: Vec<_> = self
                            .json_inputs
                            .keys()
                            .filter(|n| !extra.module.signature().iter().any(|p| p.name == **n))
                            .cloned()
                            .collect();
                        unknown.sort();
                        if !unknown.is_empty() {
                            diagnostics.push(Diagnostic::new(
                                format!("Unknown root input(s): {}", unknown.join(", ")),
                                EvalSeverity::Error,
                                source_path,
                            ));
                        }
                    }

                    diagnostics.extend(extra.diagnostics().iter().cloned());
                    if !diagnostics.iter().any(Diagnostic::is_error) {
                        diagnostics.extend(source.style_lints.iter().cloned());
                    }

                    WithDiagnostics {
                        output: Some(EvalOutput {
                            ast: source.ast.clone(),
                            root_path: self.config.module_path.clone(),
                            modules: BTreeMap::from([(
                                self.config.module_path.clone(),
                                frozen_module,
                            )]),
                            signature,
                            print_output,
                            resolution: self.config.resolution.clone(),
                            active_root_package: self.config.active_root_package.clone(),
                        }),
                        diagnostics: diagnostics.into(),
                    }
                }
                Err(err) => {
                    diagnostics.push(err.into());
                    WithDiagnostics {
                        output: None,
                        diagnostics: diagnostics.into(),
                    }
                }
            }
        })
    }

    fn cached_parsed_source(&self, source_path: &PathBuf) -> Option<Arc<ParsedSource>> {
        self.caches
            .source_cache
            .get_cloned(source_path)
            .or_else(|| {
                self.caches
                    .source_cache
                    .get_cloned(&self.canonical_path(source_path))
            })
            .and_then(Result::ok)
    }

    pub fn get_codemap(&self) -> Option<starlark::codemap::CodeMap> {
        let source_path = self.config.source_path.as_ref()?;
        if let Some(cached) = self.cached_parsed_source(source_path) {
            return Some(cached.ast.codemap().clone());
        }
        let contents = self.config.contents.as_ref()?;
        Some(starlark::codemap::CodeMap::new(
            source_path.to_string_lossy().to_string(),
            contents.clone(),
        ))
    }

    pub fn resolve_load_span(&self, path: &str) -> Option<ResolvedSpan> {
        let source_path = self.config.source_path.as_ref()?;
        let ast = match self.cached_parsed_source(source_path) {
            Some(s) => s.ast.clone(),
            None => Arc::new(
                self.parse_ast(
                    &source_path.to_string_lossy(),
                    self.config.contents.as_ref()?.clone(),
                )
                .ok()?,
            ),
        };
        let span = ast
            .loads()
            .into_iter()
            .find(|l| l.module_id == path)?
            .span
            .span;
        Some(ast.codemap().file_span(span).resolve_span())
    }

    fn add_load_diagnostic(&self, diag: Diagnostic) {
        self.load_diagnostics.borrow_mut().push(diag);
    }

    fn take_load_diagnostics(&self) -> Vec<Diagnostic> {
        let mut diags = std::mem::take(&mut *self.load_diagnostics.borrow_mut());
        if let Ok(mut w) = self.introspection_warnings.lock() {
            diags.append(&mut *w);
        }
        diags
    }

    fn inject_prelude<'v>(&self, module: &Module<'v>, prelude_mask: u8) {
        let prelude = self.config.prelude();
        if prelude.is_empty() || prelude_mask == 0 {
            return;
        }
        let bind_symbols = |frozen: &FrozenModule, symbols: &[&str]| {
            let heap = module.heap();
            for &name in symbols {
                if let Ok(owned) = frozen.get(name) {
                    module.set(name, owned.add_to_heap(heap));
                }
            }
        };

        let mut missing = Vec::new();
        for (i, &(_, symbols)) in prelude.iter().enumerate() {
            if (prelude_mask & (1 << i)) == 0 {
                continue;
            }
            match self.caches.prelude_modules[i].get() {
                Some(frozen) => bind_symbols(frozen, symbols),
                None => missing.push(i),
            }
        }
        if missing.is_empty() {
            return;
        }

        let diags_before = self.load_diagnostics.borrow().len();
        let caches = &self.caches;
        let config = &self.config;
        #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
        let warm_stdlib = |path: &str| {
            let ctx = Self::from_caches_and_config(caches.clone(), config.clone());
            let _ = ctx.resolve_and_eval_module(path, None);
        };
        let load_one = |&i: &usize| {
            let (primary, symbols) = prelude[i];
            let module_path = match PRELUDE_FALLBACKS[i] {
                Some(fallback)
                    if config
                        .source_path
                        .as_deref()
                        .and_then(|s| config.resolve_path(primary, s).ok())
                        .is_none() =>
                {
                    fallback
                }
                _ => primary,
            };
            let ctx = Self::from_caches_and_config(caches.clone(), config.clone());
            let res = ctx.resolve_and_eval_module(module_path, None);
            (i, module_path, symbols, res, ctx.take_load_diagnostics())
        };
        #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
        let loaded: Vec<_> = if missing.len() > 1 {
            if missing.contains(&3) {
                let has_nets = missing.contains(&1);
                let has_io = missing.contains(&0);
                let has_props = missing.contains(&2);
                let (nets_res, (io_res, board_res)) = rayon::join(
                    || {
                        warm_stdlib("@stdlib/units.zen");
                        has_nets.then(|| load_one(&1))
                    },
                    || {
                        rayon::join(
                            || has_io.then(|| load_one(&0)),
                            || {
                                let mut out = Vec::with_capacity(2);
                                if has_props {
                                    out.push(load_one(&2));
                                } else {
                                    warm_stdlib("@stdlib/properties.zen");
                                }
                                out.push(load_one(&3));
                                out
                            },
                        )
                    },
                );
                let mut out = board_res;
                if let Some(r) = nets_res {
                    out.push(r);
                }
                if let Some(r) = io_res {
                    out.push(r);
                }
                out
            } else {
                missing.par_iter().map(load_one).collect()
            }
        } else {
            missing.iter().map(load_one).collect()
        };
        #[cfg(not(all(feature = "native", not(target_arch = "wasm32"))))]
        let loaded: Vec<_> = missing.iter().map(load_one).collect();

        for (i, module_path, symbols, res, extra_diags) in loaded {
            let had_extra = !extra_diags.is_empty();
            for diag in extra_diags {
                self.add_load_diagnostic(diag);
            }
            match res {
                Ok(frozen) => {
                    bind_symbols(&frozen, symbols);
                    if !had_extra && self.load_diagnostics.borrow().len() == diags_before {
                        let _ = self.caches.prelude_modules[i].set(frozen);
                    }
                }
                Err(err) => {
                    let mut diag = Diagnostic::new(
                        format!("Failed to load prelude module `{module_path}`"),
                        EvalSeverity::Error,
                        self.config
                            .source_path
                            .as_deref()
                            .unwrap_or_else(|| Path::new("")),
                    )
                    .with_source_error(Some(anyhow!(err.to_string())));
                    let child = Diagnostic::from(err);
                    if !child.body.is_empty() || !child.path.is_empty() {
                        diag = diag.with_child(Some(child.boxed()));
                    }
                    self.add_load_diagnostic(diag);
                }
            }
        }
    }

    #[instrument(name = "load", skip_all, fields(path = %path))]
    pub fn resolve_and_eval_module(
        &self,
        path: &str,
        span: Option<ResolvedSpan>,
    ) -> starlark::Result<FrozenModule> {
        let Some(current_file) = self.config.source_path.as_deref() else {
            return Err(starlark::Error::new_other(anyhow!(
                "Cannot resolve load path '{path}' without a current file context"
            )));
        };

        let direct_key = (
            self.config.active_root_package.clone(),
            current_file.to_path_buf(),
            path.to_string(),
        );
        if let Some((canonical_target, cached)) = self.caches.direct_load_cache.get(&direct_key)
            && !self.config.load_chain.contains(&canonical_target)
        {
            if !cached.warnings.is_empty() {
                self.add_cached_load_warnings(
                    path,
                    current_file,
                    span.or_else(|| self.resolve_load_span(path)),
                    &cached.warnings,
                );
            }
            return Ok(cached.module);
        }

        let canonical_path = self.resolve_path_cached(path, current_file)?;
        let (cache_key, is_stdlib) = self.load_cache_key(&canonical_path);
        if self.config.load_chain.iter().any(|p| {
            p == &canonical_path || (p.is_absolute() && self.canonical_path(p) == cache_key.1)
        }) {
            return Err(starlark::Error::new_other(anyhow!(
                "cyclic load detected while loading `{}`",
                canonical_path.display()
            )));
        }

        let load_span = |s: Option<ResolvedSpan>| s.or_else(|| self.resolve_load_span(path));
        let finish_loaded = |loaded: Result<CachedModule, Option<Box<Diagnostic>>>| match loaded {
            Ok(cached) => {
                if !cached.warnings.is_empty() {
                    self.add_cached_load_warnings(
                        path,
                        current_file,
                        load_span(span),
                        &cached.warnings,
                    );
                }
                Ok(cached.module)
            }
            Err(Some(first_error)) => Err(Diagnostic::new(
                format!("Error loading module `{path}`"),
                EvalSeverity::Error,
                current_file,
            )
            .with_span(load_span(span))
            .with_child(Some(first_error))
            .into()),
            Err(None) => Err(Diagnostic::new(
                format!("Failed to load module `{path}`"),
                EvalSeverity::Error,
                current_file,
            )
            .with_span(load_span(span))
            .into()),
        };

        if !is_stdlib && let Some(cached) = self.caches.load_cache.get(&cache_key) {
            self.caches
                .direct_load_cache
                .insert(direct_key, (cache_key.1.clone(), cached.clone()));
            return finish_loaded(Ok(cached));
        }

        if self.config.file_provider.is_directory(&canonical_path) {
            return Err(starlark::Error::new_other(anyhow!(
                "Directory load syntax is no longer supported"
            )));
        }

        let eval_uncached = || -> Result<CachedModule, Option<Box<Diagnostic>>> {
            let name = canonical_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let mut child_path = self.config.module_path.clone();
            child_path.push(name);
            let child_config = self
                .config
                .child_for_load(child_path, canonical_path.clone());
            let result = Self::from_caches_and_config(self.caches.clone(), child_config)
                .eval_body_with_prelude(true);
            let warnings: Vec<Diagnostic> = result
                .diagnostics
                .iter()
                .filter(|d| matches!(d.severity, EvalSeverity::Warning))
                .cloned()
                .collect();
            if let Some(first_error) = result.diagnostics.iter().find(|d| d.is_error()) {
                return Err(Some(Box::new(first_error.clone())));
            }
            match result.output {
                Some(output) => Ok(CachedModule {
                    module: output.star_module().clone(),
                    warnings,
                }),
                None => Err(None),
            }
        };

        let loaded = if is_stdlib {
            let slot = self.caches.stdlib_load_cache.slot(cache_key.1.clone());
            slot.get_or_init(eval_uncached).clone()
        } else {
            let loaded = eval_uncached();
            if let Ok(ref cached) = loaded {
                self.caches
                    .load_cache
                    .insert(cache_key.clone(), cached.clone());
            }
            loaded
        };
        if let Ok(ref cached) = loaded {
            self.caches
                .direct_load_cache
                .insert(direct_key, (cache_key.1, cached.clone()));
        }
        finish_loaded(loaded)
    }

    fn add_cached_load_warnings(
        &self,
        path: &str,
        source_path: &Path,
        span: Option<ResolvedSpan>,
        warnings: &[Diagnostic],
    ) {
        for diag in warnings {
            self.add_load_diagnostic(
                Diagnostic::new(format!("Warning from `{path}`"), diag.severity, source_path)
                    .with_span(span)
                    .with_child(Some(Box::new(diag.clone()))),
            );
        }
    }

    #[instrument(name = "instantiate", skip_all, fields(module = %pending.loader.name))]
    fn process_pending_child(
        mut self,
        parent: FrozenModule,
        pending: PendingChildInfo,
        index: usize,
    ) -> WithDiagnostics<EvalOutput> {
        self.config.strict_io_config = true;
        self = self.set_source_path(PathBuf::from(&pending.loader.source_path));
        self.parent = Some((parent, index));

        let child_result = self.eval();
        let mut result: Vec<Diagnostic> = child_result
            .diagnostics
            .iter()
            .map(|child_diag| {
                if is_ast_style_diagnostic(child_diag) {
                    return child_diag.clone();
                }
                let msg = match child_diag.severity {
                    EvalSeverity::Error => format!("Error instantiating `{}`", pending.loader.name),
                    EvalSeverity::Warning => format!("Warning from `{}`", pending.loader.name),
                    _ => format!("Issue in `{}`", pending.loader.name),
                };
                Diagnostic::new(msg, child_diag.severity, Path::new(&pending.call_site_path))
                    .with_span(Some(pending.call_site_span))
                    .with_call_stack(Some(pending.call_stack.clone()))
                    .with_child(Some(Box::new(child_diag.clone())))
            })
            .collect();

        let Some(output) = child_result.output else {
            return WithDiagnostics {
                output: None,
                diagnostics: result.into(),
            };
        };

        let sig = frozen_context(output.star_module()).module.signature();
        let unused: Vec<String> = pending
            .provided_names
            .into_iter()
            .filter(|n| !sig.iter().any(|p| p.name == *n))
            .collect();
        if !unused.is_empty() {
            result.push(
                Diagnostic::new(
                    format!(
                        "Unknown argument(s) provided to module {}: {}",
                        pending.loader.name,
                        unused.join(", ")
                    ),
                    EvalSeverity::Error,
                    Path::new(&pending.call_site_path),
                )
                .with_span(Some(pending.call_site_span))
                .with_call_stack(Some(pending.call_stack.clone())),
            );
        }

        WithDiagnostics {
            output: Some(output),
            diagnostics: result.into(),
        }
    }
}

impl FileLoader for EvalContext {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        self.resolve_and_eval_module(path, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(
        Debug,
        starlark::any::ProvidesStaticType,
        starlark::values::NoSerialize,
        allocative::Allocative,
    )]
    struct HeapWitness {
        #[allocative(skip)]
        _owner: Arc<()>,
    }

    impl std::fmt::Display for HeapWitness {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "heap witness")
        }
    }

    starlark::starlark_simple_value!(HeapWitness);

    #[starlark::values::starlark_value(type = "heap_witness")]
    impl<'v> starlark::values::StarlarkValue<'v> for HeapWitness {}

    #[test]
    fn evaluations_release_caches_and_frozen_heaps_on_success_and_failure() {
        use crate::resolution::{FrozenPackage, FrozenPackageIdentity, FrozenResolutionMap};

        for (source, success) in [
            ("load('library.zen', 'witness')\n", true),
            (
                "load('library.zen', 'witness')\nfail('root failed')\n",
                false,
            ),
            (
                "load('library.zen', 'witness')\nChild = Module('child.zen')\nChild()\n",
                false,
            ),
            (
                "load('library.zen', 'witness')\nChild = Module('child.zen')\nChild(name='child', data='parent ' + 'payload')\n",
                true,
            ),
        ] {
            let provider = Arc::new(crate::InMemoryFileProvider::new(HashMap::from([
                ("/root.zen".to_string(), source.to_string()),
                ("/library.zen".to_string(), String::new()),
                ("/child.zen".to_string(), "data = config(str)\n".to_string()),
            ])));
            let resolution = ResolutionResult::frozen(
                ResolutionResult::empty().workspace_info,
                BTreeMap::from([(
                    "test".to_string(),
                    FrozenResolutionMap {
                        selected_remote: BTreeMap::new(),
                        packages: BTreeMap::from([(
                            PathBuf::from("/"),
                            FrozenPackage {
                                identity: FrozenPackageIdentity::Workspace("test".to_string()),
                                deps: BTreeMap::new(),
                                parts: Vec::new(),
                            },
                        )]),
                    },
                )]),
                HashMap::new(),
            );
            let mut context = EvalContext::new(provider, resolution)
                .set_inject_prelude(false)
                .set_source_path(PathBuf::from("/root.zen"));
            context.config.active_root_package = Some("test".to_string());
            let caches = Arc::downgrade(&context.caches);
            let witness = Arc::new(());
            let heap_witness = Arc::downgrade(&witness);
            let library = Module::with_temp_heap(|module| {
                module.set(
                    "witness",
                    module
                        .heap()
                        .alloc(HeapWitness { _owner: witness })
                        .to_value(),
                );
                module.freeze().unwrap()
            });
            context.cache_module(
                PathBuf::from("/library.zen"),
                CachedModule {
                    module: library,
                    warnings: Vec::new(),
                },
            );
            let result = context.eval();
            assert!(caches.upgrade().is_none(), "evaluation retained its caches");
            assert_eq!(result.is_success(), success, "{:?}", result.diagnostics);
            if result.output.is_some() {
                assert!(
                    heap_witness.upgrade().is_some(),
                    "output lost its loaded heap"
                );
            }
            let child = result.output.as_ref().and_then(|output| {
                output
                    .modules
                    .get(&ModulePath::from("child".to_string()))
                    .cloned()
            });
            drop(result);
            if let Some(child) = child {
                assert!(
                    heap_witness.upgrade().is_some(),
                    "child lost its parent heap"
                );
                if success {
                    assert_eq!(
                        child
                            .get_option_ref("data")
                            .unwrap()
                            .unwrap()
                            .value()
                            .unpack_str(),
                        Some("parent payload")
                    );
                }
            }
            assert!(
                heap_witness.upgrade().is_none(),
                "evaluation leaked its loaded heap"
            );
        }
    }

    #[test]
    #[cfg(all(unix, feature = "native"))]
    fn set_source_path_handles_symlinked_stdlib() -> anyhow::Result<()> {
        use std::{fs, os::unix::fs::symlink};

        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let mut resolution = ResolutionResult::empty();
        resolution.workspace_info.root = root.clone();
        let stdlib_dir = resolution.workspace_info.workspace_stdlib_dir();
        fs::create_dir_all(&stdlib_dir)?;
        fs::write(stdlib_dir.join("interfaces.zen"), "")?;
        fs::write(root.join("board.zen"), "")?;
        let linked = root.join("linked");
        symlink(&root, &linked)?;
        let config = EvalContextConfig::new(
            Arc::new(crate::DefaultFileProvider::new()),
            Arc::new(resolution),
        );

        for path in [&root, &linked] {
            let stdlib_path = path.join(".pcb/stdlib/interfaces.zen");
            assert_eq!(
                stdlib_path.canonicalize()?,
                stdlib_dir.join("interfaces.zen")
            );
            assert!(!config.clone().set_source_path(stdlib_path).inject_prelude);
            let user_path = path.join("board.zen");
            assert!(
                config
                    .clone()
                    .set_source_path(user_path.clone())
                    .inject_prelude
            );
            assert!(
                !config
                    .clone()
                    .set_inject_prelude(false)
                    .set_source_path(user_path)
                    .inject_prelude
            );
        }
        Ok(())
    }

    #[test]
    #[cfg(all(unix, feature = "native"))]
    fn symlinked_stdlib_cyclic_load_reports_error_instead_of_hanging() -> anyhow::Result<()> {
        use std::{fs, os::unix::fs::symlink};

        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let real_stdlib = root.join("real_stdlib");
        fs::create_dir_all(&real_stdlib)?;
        fs::write(real_stdlib.join("a.zen"), "load(\"b.zen\", \"B\")\nA = 1\n")?;
        fs::write(real_stdlib.join("b.zen"), "load(\"a.zen\", \"A\")\nB = 2\n")?;
        fs::create_dir_all(root.join(".pcb"))?;
        symlink(&real_stdlib, root.join(".pcb/stdlib"))?;
        fs::write(root.join("board.zen"), "load(\"@stdlib/a.zen\", \"A\")\n")?;

        use crate::resolution::{FrozenPackage, FrozenPackageIdentity, FrozenResolutionMap};

        let mut ws = ResolutionResult::empty().workspace_info;
        ws.root = root.clone();
        let resolution = ResolutionResult::frozen(
            ws,
            BTreeMap::from([(
                "test".to_string(),
                FrozenResolutionMap {
                    selected_remote: BTreeMap::new(),
                    packages: BTreeMap::from([(
                        root.clone(),
                        FrozenPackage {
                            identity: FrozenPackageIdentity::Workspace("test".to_string()),
                            deps: BTreeMap::new(),
                            parts: Vec::new(),
                        },
                    )]),
                },
            )]),
            HashMap::new(),
        );
        let result = EvalContext::new(Arc::new(crate::DefaultFileProvider::new()), resolution)
            .set_inject_prelude(false)
            .set_source_path(root.join("board.zen"))
            .eval();

        assert!(
            result.diagnostics.has_errors(),
            "expected cyclic load error"
        );
        let combined = format!("{:?}", result.diagnostics);
        assert!(
            combined.contains("cyclic load detected"),
            "expected cyclic load diagnostic, got: {combined}"
        );
        Ok(())
    }
}
