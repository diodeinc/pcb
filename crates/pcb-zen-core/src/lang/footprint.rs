use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
};

use pcb_eda::kicad::symbol_check::list;
use pcb_sexpr::kicad::footprint::{FootprintSummary, summarize};
use starlark::{
    codemap::{CodeMap, Pos, ResolvedSpan, Span as StarlarkSpan},
    errors::EvalSeverity,
};

use crate::{
    Diagnostic, Diagnostics, FileProvider, FileProviderError, resolution::ResolutionResult,
};

use super::eval::EvalCaches;
use super::module::ModulePath;
use super::module::ModuleValue;
use super::symbol::SymbolValue;

pub(crate) fn validate_footprints<'v>(
    module_tree: &BTreeMap<ModulePath, &'v ModuleValue<'v>>,
    resolution: &ResolutionResult,
    file_provider: &dyn FileProvider,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let mut validated = HashMap::new();

    for module in module_tree.values() {
        for component in module.components() {
            let Some(path) = resolve_file_backed_footprint(
                component.footprint(),
                std::path::Path::new(component.source_path()),
                resolution,
            ) else {
                continue;
            };
            let path = file_provider.canonicalize(&path).unwrap_or(path);
            let cached = validated
                .entry(path.clone())
                .or_insert_with(|| validate_footprint_file(&path, file_provider));
            diagnostics.extend(cached.iter().cloned().map(|diagnostic| {
                Diagnostic::categorized(
                    component.source_path(),
                    &format!(
                        "Component `{}` uses invalid footprint `{}`",
                        component.name(),
                        component.footprint()
                    ),
                    "footprint.component",
                    EvalSeverity::Error,
                )
                .with_span(component.declaration_span())
                .with_child(Some(diagnostic.boxed()))
            }));
        }
    }

    diagnostics
}

/// Compares the pin numbers of each workspace component, wherever they were
/// written, with the pads of its footprint.
pub(crate) fn check_pinouts<'v>(
    module_tree: &BTreeMap<ModulePath, &'v ModuleValue<'v>>,
    resolution: &ResolutionResult,
    file_provider: &dyn FileProvider,
    caches: &EvalCaches,
) -> Vec<Diagnostic> {
    // Instances of one `Component()` call repeat its findings.
    let mut diagnostics = Diagnostics::default();
    for component in module_tree.values().flat_map(|module| module.components()) {
        let declaration_path = component.declaration_path();
        if !resolution.is_workspace_file(std::path::Path::new(declaration_path)) {
            continue;
        }
        let Some(symbol) = component.symbol().downcast_ref::<SymbolValue>() else {
            continue;
        };
        let Some(path) = resolve_file_backed_footprint(
            component.footprint(),
            std::path::Path::new(component.source_path()),
            resolution,
        ) else {
            continue;
        };
        let Some(summary) = footprint_summary(&path, file_provider, Some(caches)) else {
            continue;
        };
        let (pins, pads) = (symbol.pad_to_signal(), &summary.pad_numbers);
        // A footprint without pads is a mechanical outline and a symbol without
        // pins a mechanical part: neither has a pinout to compare.
        if pins.is_empty() || pads.is_empty() {
            continue;
        }

        let name = component.name();
        let footprint = path.file_name().unwrap_or_default().to_string_lossy();
        let have = |count| if count == 1 { "has" } else { "have" };
        let quoted = |numbers: &[&String]| -> Vec<String> {
            numbers
                .iter()
                .map(|number| format!("\"{number}\""))
                .collect()
        };
        let mut report = |kind, severity, message, help| {
            let body = format!("[{kind}] {name}: {message}\nhelp: {help}");
            diagnostics.push_unique(
                Diagnostic::categorized(declaration_path, &body, kind, severity)
                    .with_span(component.declaration_span()),
            );
        };

        // A pad without a number never gets a net, so it matches no pin.
        let mut padless: Vec<_> = pins
            .keys()
            .filter(|pin| pin.is_empty() || !pads.contains(*pin))
            .collect();
        padless.sort();
        if !padless.is_empty() {
            let pins = list("pin", quoted(&padless).into_iter());
            report(
                "symbol.pin.no_pad",
                EvalSeverity::Error,
                format!("{pins} {} no pad in {footprint}", have(padless.len())),
                "give the pin the number of the pad it connects to, or add the pad to the footprint",
            );
        }
        let pinless: Vec<_> = pads
            .iter()
            .filter(|pad| !pad.is_empty() && !pins.contains_key(*pad))
            .collect();
        if !pinless.is_empty() {
            let pads = list("pad", quoted(&pinless).into_iter());
            report(
                "symbol.pad.no_pin",
                EvalSeverity::Warning,
                format!(
                    "{pads} of {footprint} {} no symbol pin",
                    have(pinless.len())
                ),
                "give mechanical and shield pads a pin, or leave the pad without a number",
            );
        }
    }
    diagnostics.diagnostics
}

pub(super) fn resolve_file_backed_footprint(
    footprint: &str,
    source_path: &std::path::Path,
    resolution: &ResolutionResult,
) -> Option<PathBuf> {
    if !footprint.ends_with(".kicad_mod") {
        return None;
    }
    if footprint.starts_with(pcb_sch::PACKAGE_URI_PREFIX) {
        return resolution.resolve_package_uri(footprint).ok();
    }

    let path = PathBuf::from(footprint);
    if path.is_absolute() {
        return Some(path);
    }
    source_path.parent().map(|parent| parent.join(path))
}

/// The summary of a footprint file, or `None` when it cannot be read. With
/// `caches`, each file is read once.
pub(super) fn footprint_summary(
    path: &std::path::Path,
    file_provider: &dyn FileProvider,
    caches: Option<&EvalCaches>,
) -> Option<Arc<FootprintSummary>> {
    let read = || {
        let text = file_provider.read_file(path).ok()?;
        Some(Arc::new(summarize(&text)))
    };
    match caches {
        Some(caches) => caches
            .footprint_cache
            .slot(path.to_path_buf())
            .get_or_init(read)
            .clone(),
        None => read(),
    }
}

fn validate_footprint_file(
    path: &std::path::Path,
    file_provider: &dyn FileProvider,
) -> Vec<Diagnostic> {
    let path_str = path.to_string_lossy().to_string();
    match file_provider.read_file(path) {
        Ok(source) => match pcb_sexpr::kicad::footprint::validate_footprint_source(&source) {
            Ok(()) => Vec::new(),
            Err(err) => {
                let codemap = CodeMap::new(path_str.clone(), source);
                err.issues
                    .into_iter()
                    .map(|issue| {
                        let span = issue.span.map(|span| resolved_span(&codemap, span));
                        Diagnostic::categorized(
                            &path_str,
                            &format!("Invalid KiCad footprint: {}", issue.message),
                            "footprint.invalid",
                            EvalSeverity::Error,
                        )
                        .with_span(span)
                    })
                    .collect()
            }
        },
        Err(FileProviderError::NotFound(_)) => Vec::new(),
        Err(err) => vec![Diagnostic::categorized(
            &path_str,
            &format!("Failed to read KiCad footprint for validation: {err}"),
            "footprint.read",
            EvalSeverity::Error,
        )],
    }
}

pub(super) fn resolved_span(codemap: &CodeMap, span: pcb_sexpr::Span) -> ResolvedSpan {
    let start = Pos::new(span.start as u32);
    let end = Pos::new(span.end as u32);
    codemap
        .file_span(StarlarkSpan::new(start, end))
        .resolve_span()
}
