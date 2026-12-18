use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use starlark::errors::EvalSeverity;

use crate::lang::error::CategorizedDiagnostic;
use crate::{Diagnostic, Diagnostics, DiagnosticsPass, SuppressedDiagnostics};

fn matches_kind(diag: &Diagnostic, pattern: &str) -> bool {
    diag.innermost()
        .downcast_error_ref::<CategorizedDiagnostic>()
        .is_some_and(|c| {
            c.kind == pattern
                || c.kind
                    .strip_prefix(pattern)
                    .is_some_and(|rest| rest.starts_with('.'))
        })
}

pub struct FilterHiddenPass;

impl DiagnosticsPass for FilterHiddenPass {
    fn apply(&self, diagnostics: &mut Diagnostics) {
        diagnostics
            .diagnostics
            .retain(|d| !d.body.contains("<hidden>"));
    }
}

pub struct LspFilterPass {
    _workspace_root: PathBuf,
}

impl LspFilterPass {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            _workspace_root: workspace_root,
        }
    }
}

impl DiagnosticsPass for LspFilterPass {
    fn apply(&self, _diagnostics: &mut Diagnostics) {}
}

/// Suppress diagnostics by kind or severity ("warnings", "errors", or hierarchical kind prefix).
pub struct SuppressPass {
    patterns: Vec<String>,
}

impl SuppressPass {
    pub fn new(patterns: Vec<String>) -> Self {
        Self { patterns }
    }
}

impl DiagnosticsPass for SuppressPass {
    fn apply(&self, diagnostics: &mut Diagnostics) {
        for diag in &mut diagnostics.diagnostics {
            diag.suppressed |= self.patterns.iter().any(|p| match p.as_str() {
                "warnings" => matches!(diag.severity, EvalSeverity::Warning),
                "errors" => matches!(diag.severity, EvalSeverity::Error),
                _ => matches_kind(diag, p),
            });
        }
    }
}

pub struct SortPass;

impl DiagnosticsPass for SortPass {
    fn apply(&self, diagnostics: &mut Diagnostics) {
        diagnostics.diagnostics.sort_by(Diagnostic::cmp_key);
    }
}

/// Aggregates identical non-error diagnostics into one representative entry.
pub struct AggregatePass;

impl DiagnosticsPass for AggregatePass {
    fn apply(&self, diagnostics: &mut Diagnostics) {
        let mut result: Vec<Diagnostic> = Vec::with_capacity(diagnostics.diagnostics.len());
        let mut seen: HashMap<_, usize> = HashMap::new();
        let mut extra: HashMap<usize, Vec<Diagnostic>> = HashMap::new();

        for diagnostic in std::mem::take(&mut diagnostics.diagnostics) {
            if !matches!(
                diagnostic.severity,
                EvalSeverity::Warning | EvalSeverity::Advice
            ) {
                result.push(diagnostic);
                continue;
            }
            let inner = diagnostic.innermost();
            let key = (
                std::mem::discriminant(&diagnostic.severity),
                std::mem::discriminant(&inner.severity),
                inner.path.clone(),
                inner.span,
                inner.body.clone(),
            );
            if let Some(&idx) = seen.get(&key) {
                extra.entry(idx).or_default().push(diagnostic);
            } else {
                seen.insert(key, result.len());
                result.push(diagnostic);
            }
        }
        for (idx, mut suppressed) in extra {
            if let Some(existing) = result[idx].downcast_error_ref::<SuppressedDiagnostics>() {
                let mut merged = existing.suppressed.clone();
                merged.append(&mut suppressed);
                suppressed = merged;
            }
            result[idx].source_error = Some(Arc::new(SuppressedDiagnostics { suppressed }.into()));
        }
        diagnostics.diagnostics = result;
    }
}

/// Suppress diagnostics via inline `# suppress: pattern` comments (end-of-line or standalone line above).
#[derive(Default)]
pub struct CommentSuppressPass {
    source_cache: RefCell<SourceCache>,
}

impl CommentSuppressPass {
    pub fn new() -> Self {
        Self::default()
    }
}

impl DiagnosticsPass for CommentSuppressPass {
    fn apply(&self, diagnostics: &mut Diagnostics) {
        let mut cache = self.source_cache.borrow_mut();
        for diag in &mut diagnostics.diagnostics {
            if !diag.suppressed && should_suppress_diagnostic(diag, &mut cache) {
                diag.suppressed = true;
            }
        }
    }
}

#[derive(Default)]
struct SourceCache {
    files: HashMap<String, (String, Vec<usize>)>,
}

impl SourceCache {
    fn get_lines(&mut self, path: &str, line: usize) -> (Option<&str>, Option<&str>) {
        let (content, starts) = self.files.entry(path.to_string()).or_insert_with(|| {
            crate::build_inputs::file(path.as_ref());
            let content = std::fs::read_to_string(path).unwrap_or_default();
            let mut starts = vec![0];
            for (i, b) in content.bytes().enumerate() {
                if b == b'\n' {
                    starts.push(i + 1);
                }
            }
            (content, starts)
        });
        let slice = |idx: usize| -> Option<&str> {
            let start = *starts.get(idx)?;
            if start >= content.len() && idx > 0 {
                return None;
            }
            let end = starts.get(idx + 1).copied().unwrap_or(content.len());
            Some(content[start..end].trim_end_matches(['\r', '\n']))
        };
        (slice(line), line.checked_sub(1).and_then(slice))
    }
}

fn should_suppress_diagnostic(diagnostic: &Diagnostic, cache: &mut SourceCache) -> bool {
    let mut current = Some(diagnostic);
    while let Some(diag) = current {
        if let Some(span) = &diag.span
            && check_span_for_suppression(diag, cache, &diag.path, span.begin.line)
        {
            return true;
        }
        if let Some(call_stack) = &diag.call_stack {
            for loc in call_stack.frames.iter().filter_map(|f| f.location.as_ref()) {
                if check_span_for_suppression(
                    diag,
                    cache,
                    loc.file.filename(),
                    loc.resolve_span().begin.line,
                ) {
                    return true;
                }
            }
        }
        current = diag.child.as_deref();
    }
    false
}

fn check_span_for_suppression(
    diag: &Diagnostic,
    cache: &mut SourceCache,
    path: &str,
    line: usize,
) -> bool {
    let (current, previous) = cache.get_lines(path, line);
    lines_suppress(diag, current, previous)
}

pub(crate) fn source_suppresses(diagnostic: &Diagnostic, source: &str, line: usize) -> bool {
    let mut lines = source.lines();
    let previous = line.checked_sub(1).and_then(|p| lines.nth(p));
    lines_suppress(diagnostic, lines.next(), previous)
}

fn lines_suppress(diag: &Diagnostic, line: Option<&str>, previous: Option<&str>) -> bool {
    let matches = |l: &str| {
        extract_suppress_patterns(l)
            .is_some_and(|patterns| patterns.iter().any(|p| matches_pattern(diag, p)))
    };
    line.is_some_and(matches)
        || previous.is_some_and(|p| p.trim_start().starts_with('#') && matches(p))
}

fn extract_suppress_patterns(line: &str) -> Option<Vec<&str>> {
    if !line.contains('#') {
        return None;
    }
    let lower = line.to_lowercase();
    let (idx, len) = lower
        .find("# suppress:")
        .map(|i| (i, "# suppress:".len()))
        .or_else(|| lower.find("#suppress:").map(|i| (i, "#suppress:".len())))?;
    let patterns: Vec<&str> = line[idx + len..]
        .split('#')
        .next()?
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    (!patterns.is_empty()).then_some(patterns)
}

fn matches_pattern(diagnostic: &Diagnostic, pattern: &str) -> bool {
    match pattern.to_lowercase().as_str() {
        "all" => true,
        "warnings" => matches!(diagnostic.severity, EvalSeverity::Warning),
        "errors" => matches!(diagnostic.severity, EvalSeverity::Error),
        _ => matches_kind(diagnostic, pattern),
    }
}

/// Promotes Advice diagnostics matching specified kind patterns to Warning.
pub struct PromotePass {
    patterns: Vec<String>,
}

impl PromotePass {
    pub fn new(patterns: Vec<String>) -> Self {
        Self { patterns }
    }
}

impl DiagnosticsPass for PromotePass {
    fn apply(&self, diagnostics: &mut Diagnostics) {
        for diag in &mut diagnostics.diagnostics {
            if matches!(diag.severity, EvalSeverity::Advice)
                && self.patterns.iter().any(|p| matches_kind(diag, p))
            {
                diag.severity = EvalSeverity::Warning;
            }
        }
    }
}

/// Promotes `style` Advice diagnostics to Warning (for LSP visibility).
pub struct StylePromotePass;

impl DiagnosticsPass for StylePromotePass {
    fn apply(&self, diagnostics: &mut Diagnostics) {
        for diag in &mut diagnostics.diagnostics {
            if matches!(diag.severity, EvalSeverity::Advice) && matches_kind(diag, "style") {
                diag.severity = EvalSeverity::Warning;
            }
        }
    }
}

pub struct JsonExportPass {
    output_path: PathBuf,
    source_file: String,
}

impl JsonExportPass {
    pub fn new(output_path: PathBuf, source_file: String) -> Self {
        Self {
            output_path,
            source_file,
        }
    }
}

impl DiagnosticsPass for JsonExportPass {
    fn apply(&self, diagnostics: &mut Diagnostics) {
        let report = crate::DiagnosticsReport::from_diagnostics(diagnostics, &self.source_file);
        match serde_json::to_string_pretty(&report) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&self.output_path, &json) {
                    eprintln!(
                        "Failed to write diagnostics to {}: {e}",
                        self.output_path.display()
                    );
                }
            }
            Err(e) => eprintln!("Failed to serialize diagnostics: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Diagnostic;
    use starlark::errors::EvalSeverity;
    use std::path::Path;

    #[test]
    fn test_suppress_pass_checks_innermost_diagnostic() {
        // Create an innermost diagnostic with a categorized kind
        let innermost =
            Diagnostic::new("Test warning", EvalSeverity::Warning, Path::new("test.zen"))
                .with_source_error(Some(
                    crate::lang::error::CategorizedDiagnostic::new(
                        "Test warning".to_string(),
                        "test.match".to_string(),
                    )
                    .unwrap(),
                ));

        // Wrap it in a parent diagnostic (simulating module boundaries)
        let parent = Diagnostic::new(
            "Warning from `Capacitor`",
            EvalSeverity::Warning,
            Path::new("test.zen"),
        )
        .with_child(innermost.boxed());

        let mut diagnostics = Diagnostics {
            diagnostics: vec![parent],
        };

        // Apply suppress pass with "test.match"
        let suppress_pass = SuppressPass::new(vec!["test.match".to_string()]);
        suppress_pass.apply(&mut diagnostics);

        // The diagnostic should be suppressed
        assert!(diagnostics.diagnostics[0].suppressed);
    }

    #[test]
    fn test_source_suppresses_checks_line_and_standalone_comment_above() {
        let source = "# suppress: symbol.pin.no_pad\nComponent(\n)  # suppress: other\n";
        let finding = Diagnostic::categorized(
            "part.kicad_sym",
            "pin \"S1\" has no pad",
            "symbol.pin.no_pad",
            EvalSeverity::Error,
        );

        assert!(source_suppresses(&finding, source, 0));
        assert!(source_suppresses(&finding, source, 1));
        assert!(!source_suppresses(&finding, source, 2));
        assert!(!source_suppresses(&finding, source, 9));
    }

    #[test]
    fn test_comment_suppress_pass_ignores_related_locations() {
        let dir = tempfile::tempdir().unwrap();
        let zen = dir.path().join("board.zen");
        std::fs::write(&zen, "x = 1  # suppress: binding.rebind\nx = 2\n").unwrap();
        let path = zen.to_string_lossy().to_string();
        let span = |line| starlark::codemap::ResolvedSpan {
            begin: starlark::codemap::ResolvedPos { line, column: 0 },
            end: starlark::codemap::ResolvedPos { line, column: 0 },
        };
        // The warning is about the rebinding; the earlier binding is only context.
        let warning = Diagnostic::categorized(
            &path,
            "Rebinding 'x' in the same scope",
            "binding.rebind",
            EvalSeverity::Warning,
        )
        .with_span(Some(span(1)))
        .with_related(crate::DiagnosticReference {
            path: path.clone(),
            span: span(0),
            message: "Previous binding is here".to_string(),
        });

        let mut diagnostics = Diagnostics {
            diagnostics: vec![warning],
        };
        CommentSuppressPass::new().apply(&mut diagnostics);

        assert!(!diagnostics.diagnostics[0].suppressed);
    }

    #[test]
    fn test_suppress_pass_hierarchical_matching() {
        // Create a diagnostic with "test.match" kind
        let diag = Diagnostic::new("Test warning", EvalSeverity::Warning, Path::new("test.zen"))
            .with_source_error(Some(
                crate::lang::error::CategorizedDiagnostic::new(
                    "Test warning".to_string(),
                    "test.match".to_string(),
                )
                .unwrap(),
            ));

        let mut diagnostics = Diagnostics {
            diagnostics: vec![diag],
        };

        // Apply suppress pass with parent kind "test" (should match "test.match")
        let suppress_pass = SuppressPass::new(vec!["test".to_string()]);
        suppress_pass.apply(&mut diagnostics);

        // The diagnostic should be suppressed via hierarchical matching
        assert!(diagnostics.diagnostics[0].suppressed);
    }

    #[test]
    fn test_aggregate_pass_deduplicates_identical_advice() {
        let diag = Diagnostic::new(
            "io() parameter 'pwr' should be UPPERCASE: 'PWR'",
            EvalSeverity::Advice,
            Path::new("child.zen"),
        );

        let mut diagnostics = Diagnostics {
            diagnostics: vec![diag.clone(), diag],
        };

        AggregatePass.apply(&mut diagnostics);

        assert_eq!(diagnostics.diagnostics.len(), 1);
        assert_eq!(diagnostics.diagnostics[0].suppressed_count(), Some(1));
    }

    #[test]
    fn test_aggregate_pass_deduplicates_multiple_categorized_warnings() {
        let diag = Diagnostic::categorized(
            "child.zen",
            "Pin 'NC' on component 'U1' is marked no_connect but was explicitly connected",
            "pin.no_connect",
            EvalSeverity::Warning,
        );

        let mut diagnostics = Diagnostics {
            diagnostics: vec![diag.clone(), diag.clone(), diag],
        };

        AggregatePass.apply(&mut diagnostics);

        assert_eq!(diagnostics.diagnostics.len(), 1);
        assert_eq!(diagnostics.diagnostics[0].suppressed_count(), Some(2));
        // The aggregate keeps its kind, so repeated warnings still match it.
        assert!(diagnostics.has_unsuppressed_kind("pin"));
        assert!(!diagnostics.has_unsuppressed_kind("pi"));
    }
}
