use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use pcb_eda::kicad::symbol_check::{
    CheckedSymbol, FootprintPads, Severity, SymbolIssue, check_library, check_symbol_blocking,
    check_symbol_without_footprint, fix, unloadable_with,
};
use pcb_eda::kicad::symbol_library::KicadSymbolLibrary;
use starlark::{codemap::CodeMap, errors::EvalSeverity};
use tracing::instrument;

use crate::passes::source_suppresses;
use crate::{
    Diagnostic, DiagnosticReference, FileProvider, STDLIB_MODULE_PATH, resolution::ResolutionResult,
};

use super::component::FrozenComponentValue;
use super::footprint::{resolve_file_backed_footprint, resolved_span};
use super::module::{ModulePath, ModuleValue};
use super::symbol::{SymbolValue, loaded_symbol_library};

fn par_into_map<T: Send, R: Send>(items: Vec<T>, f: impl Fn(T) -> R + Sync + Send) -> Vec<R> {
    #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
    {
        use rayon::prelude::*;
        items.into_par_iter().map(f).collect()
    }
    #[cfg(not(all(feature = "native", not(target_arch = "wasm32"))))]
    items.into_iter().map(f).collect()
}

struct Library {
    library: Arc<KicadSymbolLibrary>,
    sources: Vec<(String, OnceLock<CodeMap>)>,
}

impl Library {
    fn load(path: &Path, symbol: &str, file_provider: &dyn FileProvider) -> Option<Self> {
        let (library, paths) = loaded_symbol_library(path, symbol, file_provider).ok()?;
        let sources = paths
            .iter()
            .map(|p| (p.to_string_lossy().into_owned(), OnceLock::new()))
            .collect();
        Some(Self { library, sources })
    }

    fn diagnostic(&self, issue: &SymbolIssue, owned: bool) -> Diagnostic {
        let (path, codemap_cell) = &self.sources[issue.source];
        let codemap = codemap_cell.get_or_init(|| {
            CodeMap::new(path.clone(), self.library.sources()[issue.source].clone())
        });
        let body = format!("[{}] {}\nhelp: {}", issue.kind, issue.message, issue.help);
        let severity = match issue.severity {
            Severity::Error if owned => EvalSeverity::Error,
            Severity::Error | Severity::Warning => EvalSeverity::Warning,
            Severity::Advice => EvalSeverity::Advice,
        };
        Diagnostic::categorized(path, &body, issue.kind, severity)
            .with_span(Some(resolved_span(codemap, issue.span)))
            .with_fix(if owned { issue.fix.clone() } else { Vec::new() })
    }
}

fn symbols<'a, 'v: 'a>(
    module_tree: &'a BTreeMap<ModulePath, &'v ModuleValue<'v>>,
    resolution: &'a ResolutionResult,
) -> impl Iterator<Item = (&'v FrozenComponentValue<'v>, PathBuf, &'v str, bool)> + 'a {
    let mut seen = HashSet::new();
    module_tree
        .values()
        .flat_map(|module| module.components())
        .filter_map(move |component| {
            let symbol = component.symbol().downcast_ref::<SymbolValue>()?;
            let (uri, name) = (symbol.source_uri()?, symbol.name()?);
            let package = uri
                .strip_prefix(pcb_sch::PACKAGE_URI_PREFIX)?
                .split('/')
                .next()?;
            if package == STDLIB_MODULE_PATH {
                return None;
            }
            let call = component
                .declaration_span()
                .map(|s| (s.begin.line, s.begin.column));
            let fresh = seen.insert((
                uri,
                name,
                component.footprint(),
                component.source_path(),
                call,
            ));
            let path = fresh.then(|| resolution.resolve_package_uri(uri).ok())??;
            Some((component, path, name, resolution.is_workspace_uri(uri)))
        })
}

pub(crate) fn fix_symbols<'v>(
    module_tree: &BTreeMap<ModulePath, &'v ModuleValue<'v>>,
    resolution: &ResolutionResult,
    file_provider: &dyn FileProvider,
    fixed: &mut BTreeMap<PathBuf, String>,
) {
    for (_, path, name, _) in symbols(module_tree, resolution).filter(|(.., ws)| *ws) {
        let Ok((library, paths)) = loaded_symbol_library(&path, name, file_provider) else {
            continue;
        };
        let sources = paths
            .iter()
            .zip(library.sources())
            .map(|(p, text)| fixed.get(p).unwrap_or(text).clone())
            .collect();
        for ((p, before), after) in paths.into_iter().zip(library.sources()).zip(fix(sources)) {
            if after != *before {
                fixed.insert(p, after);
            }
        }
    }
}

#[instrument(name = "check_symbols", skip_all)]
pub(crate) fn check_symbols<'v>(
    module_tree: &BTreeMap<ModulePath, &'v ModuleValue<'v>>,
    resolution: &ResolutionResult,
    file_provider: &dyn FileProvider,
    caches: Option<&super::eval::EvalCaches>,
) -> Vec<Diagnostic> {
    let entries: Vec<_> = symbols(module_tree, resolution).collect();
    if entries.is_empty() {
        return Vec::new();
    }

    let (mut ws_libs, mut vendor_libs) = (Vec::new(), Vec::new());
    let mut seen_libs = HashSet::new();
    let mut footprints = Vec::with_capacity(entries.len());
    let mut unique_footprints = Vec::new();
    let mut seen_footprints = HashSet::new();
    for (component, path, name, workspace) in &entries {
        if seen_libs.insert(path.as_path()) {
            if *workspace {
                ws_libs.push((path.clone(), *name, true));
            } else {
                vendor_libs.push((path.clone(), *name, false));
            }
        }
        let fp = workspace
            .then(|| {
                resolve_file_backed_footprint(
                    component.footprint(),
                    Path::new(component.source_path()),
                    resolution,
                )
            })
            .flatten();
        if let Some(ref fp_path) = fp
            && seen_footprints.insert(fp_path.clone())
        {
            unique_footprints.push(fp_path.clone());
        }
        footprints.push(fp);
    }

    let check_lib = |(path, name, workspace): (PathBuf, &str, bool)| {
        let Some(library) = Library::load(&path, name, file_provider) else {
            return (path, Vec::new(), None);
        };
        if workspace && library.library.symbol_names().len() == 1 {
            if let Some(fault) = check_library(&library.library) {
                return (path, vec![library.diagnostic(&fault, true)], None);
            }
            return (path, Vec::new(), Some(library));
        }
        let faults = unloadable_with(&library.library, |names| {
            #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
            if names.len() > 4 {
                use rayon::prelude::*;
                return names
                    .par_iter()
                    .flat_map_iter(|n| check_symbol_blocking(&library.library, n))
                    .collect();
            }
            names
                .iter()
                .flat_map(|n| check_symbol_blocking(&library.library, n))
                .collect()
        });
        let diags: Vec<_> = faults
            .iter()
            .map(|issue| library.diagnostic(issue, workspace))
            .collect();
        (path, diags, faults.is_empty().then_some(library))
    };
    let parse_fp = |fp_path: PathBuf| {
        if let Some(cached) = caches.and_then(|c| c.footprint_pads_cache.get(&fp_path)) {
            return (fp_path, cached);
        }
        let numbers = file_provider
            .read_file(&fp_path)
            .ok()
            .map(|text| pcb_sexpr::kicad::footprint::pad_numbers(&text));
        if let Some(c) = caches {
            c.footprint_pads_cache
                .insert(fp_path.clone(), numbers.clone());
        }
        (fp_path, numbers)
    };

    let entry_ws_keys: Vec<Option<(usize, &str, Option<&Path>)>> = {
        let mut ws_idx = HashMap::new();
        for (i, (p, ..)) in ws_libs.iter().enumerate() {
            ws_idx.insert(p.as_path(), i);
        }
        entries
            .iter()
            .zip(&footprints)
            .map(|((_, path, name, workspace), fp)| {
                (*workspace).then(|| (ws_idx[path.as_path()], *name, fp.as_deref()))
            })
            .collect()
    };

    enum SymStage {
        Cached(Vec<SymbolIssue>),
        Pending(CheckedSymbol),
    }

    let run_ws_syms = || {
        let ws_results = par_into_map(ws_libs, check_lib);
        let mut ws_diags = Vec::new();
        let mut ws_usable: Vec<(PathBuf, Option<Library>)> = Vec::with_capacity(ws_results.len());
        for (path, diags, usable) in ws_results {
            ws_diags.extend(diags);
            ws_usable.push((path, usable));
        }
        let mut unique_sym_checks = Vec::new();
        let mut sym_check_idx = HashMap::new();
        let entry_check_idx: Vec<_> = entry_ws_keys
            .iter()
            .map(|k| {
                let (lib_i, name, fp) = (*k)?;
                ws_usable[lib_i].1.as_ref()?;
                let key = (lib_i, name, fp);
                Some(*sym_check_idx.entry(key).or_insert_with(|| {
                    unique_sym_checks.push(key);
                    unique_sym_checks.len() - 1
                }))
            })
            .collect();
        let stages = par_into_map(unique_sym_checks.clone(), |(lib_i, name, fp)| {
            let (path, lib) = &ws_usable[lib_i];
            if let Some(c) = caches
                && let Some(hit) = c.symbol_check_cache.get(&(
                    path.clone(),
                    name.to_owned(),
                    fp.map(Path::to_path_buf),
                ))
            {
                return SymStage::Cached(hit);
            }
            SymStage::Pending(check_symbol_without_footprint(
                &lib.as_ref().unwrap().library,
                name,
            ))
        });
        (
            ws_diags,
            ws_usable,
            entry_check_idx,
            unique_sym_checks,
            stages,
        )
    };

    #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
    let (
        (vendor_results, fp_results),
        (mut diagnostics, ws_usable, entry_check_idx, unique_sym_checks, stages),
    ) = rayon::join(
        || {
            rayon::join(
                || par_into_map(vendor_libs, check_lib),
                || par_into_map(unique_footprints, parse_fp),
            )
        },
        run_ws_syms,
    );
    #[cfg(not(all(feature = "native", not(target_arch = "wasm32"))))]
    let (
        (vendor_results, fp_results),
        (mut diagnostics, ws_usable, entry_check_idx, unique_sym_checks, stages),
    ) = (
        (
            par_into_map(vendor_libs, check_lib),
            par_into_map(unique_footprints, parse_fp),
        ),
        run_ws_syms(),
    );

    let pads: HashMap<PathBuf, Option<BTreeSet<String>>> = fp_results.into_iter().collect();
    let sym_issues: Vec<Vec<SymbolIssue>> = unique_sym_checks
        .into_iter()
        .zip(stages)
        .map(|((lib_i, name, fp), stage)| match stage {
            SymStage::Cached(hit) => hit,
            SymStage::Pending(checked) => {
                let (path, lib) = &ws_usable[lib_i];
                let footprint_pads = fp.and_then(|footprint| {
                    Some(FootprintPads {
                        name: footprint.file_name()?.to_str()?,
                        numbers: pads.get(footprint)?.as_ref()?,
                    })
                });
                let issues = checked.finish(&lib.as_ref().unwrap().library, name, footprint_pads);
                if let Some(c) = caches {
                    c.symbol_check_cache.insert(
                        (path.clone(), name.to_owned(), fp.map(Path::to_path_buf)),
                        issues.clone(),
                    );
                }
                issues
            }
        })
        .collect();
    let libraries: HashMap<PathBuf, Option<Library>> = ws_usable.into_iter().collect();

    for (_, diags, _) in vendor_results {
        diagnostics.extend(diags);
    }

    let mut reported: HashMap<(String, usize, String), usize> = HashMap::new();
    let mut sources: HashMap<PathBuf, Option<String>> = HashMap::new();
    for ((component, path, _, _), check_idx) in entries.iter().zip(entry_check_idx) {
        let Some(issues) = check_idx.map(|i| &sym_issues[i]).filter(|v| !v.is_empty()) else {
            continue;
        };
        let library = libraries[path].as_ref().unwrap();
        let has_blocking = issues.iter().any(SymbolIssue::blocks_kicad);
        for issue in issues.iter().filter(|i| !has_blocking || i.blocks_kicad()) {
            let mut diagnostic = library.diagnostic(issue, true);
            if !has_blocking && let Some(span) = component.declaration_span() {
                let src_path = component.source_path();
                diagnostic.suppressed = sources
                    .entry(PathBuf::from(src_path))
                    .or_insert_with_key(|p| file_provider.read_file(p).ok())
                    .as_deref()
                    .is_some_and(|src| source_suppresses(&diagnostic, src, span.begin.line));
                diagnostic = diagnostic.with_related(DiagnosticReference {
                    path: src_path.to_string(),
                    span,
                    message: "Component using this symbol".to_string(),
                });
            }
            let file = library.sources[issue.source].0.clone();
            match reported.entry((file, issue.span.start, issue.message.clone())) {
                Entry::Vacant(e) => {
                    e.insert(diagnostics.len());
                    diagnostics.push(diagnostic);
                }
                Entry::Occupied(e) if !diagnostic.suppressed => diagnostics[*e.get()] = diagnostic,
                Entry::Occupied(_) => {}
            }
        }
    }
    diagnostics
}
