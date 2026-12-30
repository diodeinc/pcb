use std::{
    collections::HashMap,
    fmt::Display,
    ops::{Deref, DerefMut},
    path::Path,
    sync::Arc,
};

use pcb_sexpr::edit::Edit;
use serde::ser::SerializeStruct;
use starlark::{
    codemap::ResolvedSpan,
    errors::{EvalMessage, EvalSeverity},
    eval::CallStack,
};

use crate::lang::error::{CategorizedDiagnostic, DiagnosticItem, SuppressedDiagnostics};

/// Compact rendering parts for diagnostics that may not have source spans.
#[derive(Debug, Clone)]
pub struct CompactDiagnostic {
    pub kind_short: Option<String>,
    pub first_line: String,
    pub extra_lines: Vec<String>,
}

/// Extract the short kind (last segment) from a diagnostic, if it has one.
pub fn diagnostic_kind_short(diagnostic: &Diagnostic) -> Option<String> {
    diagnostic
        .downcast_error_ref::<CategorizedDiagnostic>()
        .map(|c| c.kind.rsplit('.').next().unwrap_or(&c.kind).to_string())
}

/// Extract the full diagnostic kind, if it has one.
pub fn diagnostic_kind(diagnostic: &Diagnostic) -> Option<String> {
    diagnostic
        .innermost()
        .downcast_error_ref::<CategorizedDiagnostic>()
        .map(|c| c.kind.clone())
        .or_else(|| {
            diagnostic
                .downcast_error_ref::<SuppressedDiagnostics>()
                .and_then(|s| s.suppressed.first())
                .and_then(diagnostic_kind)
        })
}

/// Prepare a diagnostic for compact, spanless-friendly rendering.
pub fn compact_diagnostic(diagnostic: &Diagnostic) -> CompactDiagnostic {
    let mut lines = diagnostic.body.lines();
    CompactDiagnostic {
        kind_short: diagnostic_kind_short(diagnostic),
        first_line: lines.next().unwrap_or_default().to_string(),
        extra_lines: lines.map(str::to_string).collect(),
    }
}

/// Return `{prefix}{first_line}` for compact rendering.
pub fn diagnostic_headline(diagnostic: &Diagnostic) -> String {
    let parts = compact_diagnostic(diagnostic);
    match parts.kind_short {
        Some(kind_short) => format!("[{kind_short}] {}", parts.first_line),
        None => parts.first_line,
    }
}

/// Format a diagnostic's location as `path[:span]` when available.
pub fn diagnostic_location(diagnostic: &Diagnostic) -> Option<String> {
    (!diagnostic.path.is_empty()).then(|| format_location(&diagnostic.path, diagnostic.span))
}

pub(crate) fn format_location(path: &str, span: Option<ResolvedSpan>) -> String {
    match span {
        Some(span) => format!("{path}:{span}"),
        None => path.to_string(),
    }
}

/// Simplified severity enum for diagnostics counting/grouping
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Severity {
    Error,
    Warning,
    Advice,
    Disabled,
}

impl From<EvalSeverity> for Severity {
    fn from(s: EvalSeverity) -> Self {
        match s {
            EvalSeverity::Error => Severity::Error,
            EvalSeverity::Warning => Severity::Warning,
            EvalSeverity::Advice => Severity::Advice,
            EvalSeverity::Disabled => Severity::Disabled,
        }
    }
}

/// Wrapper error carrying a Diagnostic through the starlark error chain across load() boundaries.
#[derive(Debug, Clone)]
pub struct DiagnosticError(pub Diagnostic);

impl Display for DiagnosticError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for DiagnosticError {}

/// Wrapper error with DiagnosticError as its source so it can be discovered in the error chain.
#[derive(Debug)]
pub struct LoadError {
    pub message: String,
    pub diagnostic: DiagnosticError,
}

impl Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.diagnostic)
    }
}

#[derive(Debug, Clone)]
pub struct DiagnosticReference {
    pub path: String,
    pub span: ResolvedSpan,
    pub message: String,
}

impl serde::Serialize for DiagnosticReference {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("DiagnosticReference", 3)?;
        state.serialize_field("path", &self.path)?;
        state.serialize_field("span", &self.span.to_string())?;
        state.serialize_field("message", &self.message)?;
        state.end()
    }
}

#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub path: String,
    pub span: Option<ResolvedSpan>,
    pub severity: EvalSeverity,
    pub body: String,
    pub call_stack: Option<CallStack>,
    pub child: Option<Box<Diagnostic>>,
    pub source_error: Option<Arc<anyhow::Error>>,
    pub related: Vec<DiagnosticReference>,
    pub suppressed: bool,
    pub fix: Vec<Edit>,
}

impl From<starlark::Error> for Diagnostic {
    fn from(err: starlark::Error) -> Self {
        let mut current = err.kind().source();
        while let Some(src) = current {
            if let Some(diag_err) = src.downcast_ref::<DiagnosticError>() {
                return diag_err.0.clone();
            }
            current = src.source();
        }
        let path = err
            .span()
            .map(|s| s.file.filename().to_string())
            .unwrap_or_default();
        let span = err.span().map(|s| s.resolve_span());
        let call_stack = err.call_stack().clone();
        Diagnostic::new(
            err.kind().to_string(),
            EvalSeverity::Error,
            Path::new(&path),
        )
        .with_span(span)
        .with_call_stack(call_stack)
        .with_source_error(Some(err.into_anyhow()))
    }
}

impl From<EvalMessage> for Diagnostic {
    fn from(msg: EvalMessage) -> Self {
        Diagnostic::new(msg.description, msg.severity, Path::new(&msg.path)).with_span(msg.span)
    }
}

impl From<anyhow::Error> for Diagnostic {
    fn from(err: anyhow::Error) -> Self {
        Diagnostic::new(err.to_string(), EvalSeverity::Error, Path::new(""))
            .with_source_error(Some(err))
    }
}

impl serde::Serialize for Diagnostic {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("Diagnostic", 10)?;
        state.serialize_field("path", &self.path)?;
        state.serialize_field("span", &self.span.map(|s| s.to_string()))?;
        state.serialize_field("severity", &self.severity)?;
        state.serialize_field("body", &self.body)?;
        state.serialize_field(
            "call_stack",
            &self.call_stack.as_ref().map(ToString::to_string),
        )?;
        state.serialize_field("child", &self.child)?;
        state.serialize_field(
            "source_error",
            &self.source_error.as_ref().map(ToString::to_string),
        )?;
        state.serialize_field("related", &self.related)?;
        state.serialize_field("suppressed", &self.suppressed)?;
        state.serialize_field("fixable", &!self.fix.is_empty())?;
        state.end()
    }
}

impl Diagnostic {
    pub fn has_kind(&self, prefix: &str) -> bool {
        diagnostic_kind(self).is_some_and(|kind| {
            kind == prefix
                || kind
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('.'))
        })
    }

    pub fn new<S: Into<String>>(body: S, severity: EvalSeverity, path: &Path) -> Self {
        Self {
            path: path.to_string_lossy().into_owned(),
            span: None,
            severity,
            body: body.into(),
            call_stack: None,
            child: None,
            source_error: None,
            related: Vec::new(),
            suppressed: false,
            fix: Vec::new(),
        }
    }

    pub fn categorized(path: &str, message: &str, kind: &str, severity: EvalSeverity) -> Self {
        let categorized = CategorizedDiagnostic::new(message.to_string(), kind.to_string())
            .expect("Failed to create categorized diagnostic");
        Self::new(message, severity, Path::new(path))
            .with_source_error(Some(anyhow::Error::new(categorized)))
    }

    pub fn with_child<D: Into<Option<Box<Diagnostic>>>>(self, child: D) -> Self {
        Self {
            child: child.into(),
            ..self
        }
    }

    pub fn with_span<S: Into<Option<ResolvedSpan>>>(self, span: S) -> Self {
        Self {
            span: span.into(),
            ..self
        }
    }

    pub fn with_fix(mut self, fix: Vec<Edit>) -> Self {
        if !fix.is_empty() {
            self.body.push_str("; `pcb fix` does this");
        }
        Self { fix, ..self }
    }

    pub fn with_call_stack<S: Into<Option<CallStack>>>(self, call_stack: S) -> Self {
        Self {
            call_stack: call_stack.into(),
            ..self
        }
    }

    pub fn with_source_error<E: Into<anyhow::Error>>(self, source_error: Option<E>) -> Self {
        Self {
            source_error: source_error.map(|err| Arc::new(err.into())),
            ..self
        }
    }

    pub fn with_related(mut self, reference: DiagnosticReference) -> Self {
        self.related.push(reference);
        self
    }

    pub fn boxed(self) -> Box<Self> {
        Box::new(self)
    }

    pub fn is_error(&self) -> bool {
        matches!(self.severity, EvalSeverity::Error)
    }

    pub fn same_identity(&self, other: &Self) -> bool {
        let (a, b) = (self.innermost(), other.innermost());
        std::mem::discriminant(&a.severity) == std::mem::discriminant(&b.severity)
            && a.path == b.path
            && a.span == b.span
            && a.body == b.body
    }

    /// Deterministic ordering: Warning(0) < Error(1) < Advice(2) < Disabled(3).
    pub fn cmp_key(&self, other: &Self) -> std::cmp::Ordering {
        let rank = |d: &Diagnostic| match d.severity {
            EvalSeverity::Warning => 0u8,
            EvalSeverity::Error => 1,
            EvalSeverity::Advice => 2,
            EvalSeverity::Disabled => 3,
        };
        let pos = |d: &Diagnostic| d.span.as_ref().map(|s| (s.begin.line, s.begin.column));
        let (a, b) = (self.innermost(), other.innermost());
        rank(self)
            .cmp(&rank(other))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| pos(a).cmp(&pos(b)))
            .then_with(|| a.body.cmp(&b.body))
    }

    pub fn downcast_error_ref<E: std::error::Error + Send + Sync + 'static>(&self) -> Option<&E> {
        self.source_error.as_ref()?.downcast_ref::<E>()
    }

    pub fn suppressed_count(&self) -> Option<usize> {
        self.downcast_error_ref::<SuppressedDiagnostics>()
            .map(|s| s.suppressed.len())
    }

    pub fn innermost(&self) -> &Diagnostic {
        let mut current = self;
        while let Some(ref child) = current.child {
            current = child;
        }
        current
    }
}

impl Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut current = Some(self);
        while let Some(d) = current {
            if !std::ptr::eq(d, self) {
                writeln!(f)?;
            }
            write!(f, "{}: ", d.severity)?;
            if !d.path.is_empty() {
                write!(f, "{} ", format_location(&d.path, d.span))?;
            }
            write!(f, "{}", d.body)?;
            current = d.child.as_deref();
        }
        Ok(())
    }
}

impl std::error::Error for Diagnostic {}

impl From<Diagnostic> for starlark::Error {
    fn from(diag: Diagnostic) -> Self {
        let message = diag.body.clone();
        starlark::Error::new_other(anyhow::Error::new(LoadError {
            message,
            diagnostic: DiagnosticError(diag),
        }))
    }
}

#[derive(Debug, Clone)]
pub struct WithDiagnostics<T> {
    pub diagnostics: Diagnostics,
    pub output: Option<T>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Diagnostics {
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiagnosticFrame {
    pub location: String,
    pub message: String,
}

/// Flattened diagnostic representation with innermost error first and parent context in `stack`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DiagnosticReport {
    pub location: String,
    pub kind: Option<String>,
    pub severity: EvalSeverity,
    pub body: String,
    pub suppressed: bool,
    pub fixable: bool,
    pub occurrences: usize,
    pub stack: Vec<DiagnosticFrame>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<DiagnosticItem>,
}

impl DiagnosticReport {
    pub fn from_diagnostic(diagnostic: &Diagnostic) -> Self {
        let innermost = diagnostic.innermost();
        let mut stack = Vec::new();
        let mut current = diagnostic;
        while let Some(child) = &current.child {
            stack.push(DiagnosticFrame {
                location: format_location(&current.path, current.span),
                message: current.body.clone(),
            });
            current = child.as_ref();
        }
        let occurrences = diagnostic
            .downcast_error_ref::<SuppressedDiagnostics>()
            .map_or(1, |s| 1 + s.suppressed.len());

        DiagnosticReport {
            location: format_location(&innermost.path, innermost.span),
            kind: diagnostic_kind(diagnostic),
            severity: innermost.severity,
            body: innermost.body.clone(),
            suppressed: diagnostic.suppressed,
            fixable: !innermost.fix.is_empty(),
            occurrences,
            stack,
            items: innermost
                .downcast_error_ref::<CategorizedDiagnostic>()
                .map(|c| c.items.clone())
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiagnosticsReport {
    #[serde(flatten)]
    pub files: HashMap<String, Vec<DiagnosticReport>>,
}

impl DiagnosticsReport {
    pub fn from_diagnostics(diagnostics: &Diagnostics, source_file: &str) -> Self {
        Self {
            files: HashMap::from([(
                source_file.to_string(),
                diagnostics
                    .diagnostics
                    .iter()
                    .map(DiagnosticReport::from_diagnostic)
                    .collect(),
            )]),
        }
    }
}

impl Deref for Diagnostics {
    type Target = Vec<Diagnostic>;
    fn deref(&self) -> &Self::Target {
        &self.diagnostics
    }
}

impl DerefMut for Diagnostics {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.diagnostics
    }
}

impl IntoIterator for Diagnostics {
    type Item = Diagnostic;
    type IntoIter = std::vec::IntoIter<Self::Item>;
    fn into_iter(self) -> Self::IntoIter {
        self.diagnostics.into_iter()
    }
}

impl<T: Display> Display for WithDiagnostics<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(output) = &self.output {
            write!(f, "{output}")?;
        }
        for diagnostic in self.diagnostics.deref() {
            write!(f, "{diagnostic}")?;
        }
        Ok(())
    }
}

impl<T> Default for WithDiagnostics<T> {
    fn default() -> Self {
        Self {
            diagnostics: Diagnostics::default(),
            output: None,
        }
    }
}

impl<T> WithDiagnostics<T> {
    pub fn success(output: T) -> Self {
        Self {
            diagnostics: Diagnostics::default(),
            output: Some(output),
        }
    }

    pub fn push(&mut self, diag: Diagnostic) {
        self.diagnostics.push(diag);
    }

    pub fn extend<I: IntoIterator<Item = Diagnostic>>(&mut self, diagnostics: I) {
        self.diagnostics.extend(diagnostics);
    }

    pub fn is_success(&self) -> bool {
        self.output.is_some() && !self.diagnostics.has_errors()
    }

    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> WithDiagnostics<U> {
        WithDiagnostics {
            diagnostics: self.diagnostics,
            output: self.output.map(f),
        }
    }

    pub fn and_then<U>(mut self, f: impl FnOnce(T) -> WithDiagnostics<U>) -> WithDiagnostics<U> {
        match self.output.take() {
            Some(output) => {
                let mut next = f(output);
                next.diagnostics.extend(self.diagnostics);
                next
            }
            None => WithDiagnostics {
                diagnostics: self.diagnostics,
                output: None,
            },
        }
    }

    pub fn output_result(self) -> Result<T, Diagnostics> {
        self.into()
    }

    pub fn unpack(self) -> (Option<T>, Diagnostics) {
        (self.output, self.diagnostics)
    }

    pub fn is_empty(&self) -> bool {
        self.output.is_none() && self.diagnostics.is_empty()
    }
}

impl Diagnostics {
    pub fn push_unique(&mut self, diagnostic: Diagnostic) {
        if !self
            .diagnostics
            .iter()
            .any(|d| d.same_identity(&diagnostic))
        {
            self.diagnostics.push(diagnostic);
        }
    }

    pub fn errors(&self) -> Vec<Diagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| d.is_error())
            .cloned()
            .collect()
    }

    pub fn warnings(&self) -> Vec<Diagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| matches!(d.severity, EvalSeverity::Warning))
            .cloned()
            .collect()
    }

    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(Diagnostic::is_error)
    }

    pub fn has_unsuppressed_kind(&self, prefix: &str) -> bool {
        self.diagnostics
            .iter()
            .any(|d| !d.suppressed && d.has_kind(prefix))
    }

    pub fn error_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.is_error() && !d.suppressed)
            .count()
    }

    pub fn warning_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| matches!(d.severity, EvalSeverity::Warning) && !d.suppressed)
            .count()
    }

    pub fn counts(&self) -> HashMap<(String, Severity, bool), usize> {
        let mut counts = HashMap::new();
        for d in &self.diagnostics {
            let kind = d
                .downcast_error_ref::<CategorizedDiagnostic>()
                .map_or_else(|| "other".to_string(), |c| c.kind.clone());
            *counts
                .entry((kind, d.severity.into(), d.suppressed))
                .or_insert(0) += 1;
        }
        counts
    }

    pub fn apply_passes(&mut self, passes: &[Box<dyn DiagnosticsPass>]) {
        for pass in passes {
            pass.apply(self);
        }
    }
}

impl From<Vec<Diagnostic>> for Diagnostics {
    fn from(diagnostics: Vec<Diagnostic>) -> Self {
        Diagnostics { diagnostics }
    }
}

impl<T> From<WithDiagnostics<T>> for Result<T, Diagnostics> {
    fn from(mut eval: WithDiagnostics<T>) -> Self {
        if eval.is_success() {
            Ok(eval.output.take().unwrap())
        } else {
            Err(eval.diagnostics)
        }
    }
}

impl<T, D: Into<Diagnostic>> From<D> for WithDiagnostics<T> {
    fn from(diagnostic: D) -> Self {
        WithDiagnostics {
            diagnostics: vec![diagnostic.into()].into(),
            output: None,
        }
    }
}

/// Trait for diagnostic transformation passes.
pub trait DiagnosticsPass {
    fn apply(&self, diagnostics: &mut Diagnostics);
}

#[cfg(test)]
mod tests {
    use super::{Diagnostic, Diagnostics};
    use starlark::errors::EvalSeverity;
    use std::path::Path;

    #[test]
    fn same_identity_uses_innermost_wrapped_diagnostic() {
        let inner = Diagnostic::categorized(
            "child.zen",
            "Pin 'NC' on component 'U1' is marked no_connect but was explicitly connected",
            "pin.no_connect",
            EvalSeverity::Warning,
        );
        let wrapped = Diagnostic::new(
            "Warning from `child`",
            EvalSeverity::Warning,
            Path::new("board.zen"),
        )
        .with_child(Some(inner.clone().boxed()));

        assert!(wrapped.same_identity(&inner));
    }

    #[test]
    fn push_unique_deduplicates_wrapped_diagnostic() {
        let inner = Diagnostic::categorized(
            "child.zen",
            "Pin 'NC' on component 'U1' is marked no_connect but was explicitly connected",
            "pin.no_connect",
            EvalSeverity::Warning,
        );
        let wrapped = Diagnostic::new(
            "Warning from `child`",
            EvalSeverity::Warning,
            Path::new("board.zen"),
        )
        .with_child(Some(inner.clone().boxed()));

        let mut diagnostics = Diagnostics::default();
        diagnostics.push_unique(wrapped);
        diagnostics.push_unique(inner);

        assert_eq!(diagnostics.diagnostics.len(), 1);
    }
}
