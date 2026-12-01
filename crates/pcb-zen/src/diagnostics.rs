use ariadne::{Cache, ColorGenerator, Label, Report, ReportKind, Source};
use pcb_ui::prelude::*;
use pcb_zen_core::diagnostics::{compact_diagnostic, diagnostic_headline, diagnostic_location};
use starlark::errors::EvalSeverity;
use std::collections::HashMap;
use std::fmt;
use std::io::{BufWriter, Write};
use std::ops::Range;

use crate::{Diagnostic, Diagnostics};

struct CachedSource {
    source: Source<String>,
    line_starts: Vec<usize>,
    char_len: usize,
}

impl CachedSource {
    fn new(text: String) -> Self {
        let mut line_starts = vec![0];
        let mut char_len = 0;
        for ch in text.chars() {
            char_len += 1;
            if ch == '\n' {
                line_starts.push(char_len);
            }
        }
        Self {
            source: Source::from(text),
            line_starts,
            char_len,
        }
    }

    fn compute_span(&self, msg: &Diagnostic) -> Option<Range<usize>> {
        let span = msg.span.as_ref()?;
        let start = *self.line_starts.get(span.begin.line)? + span.begin.column;
        let end = *self.line_starts.get(span.end.line)? + span.end.column;
        (start < end && end <= self.char_len).then_some(start..end)
    }
}

#[derive(Default)]
struct RenderSourceCache {
    files: HashMap<String, CachedSource>,
}

impl RenderSourceCache {
    fn get_or_load(&mut self, path: &str) -> &CachedSource {
        if !self.files.contains_key(path) {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            self.files.insert(path.to_owned(), CachedSource::new(text));
        }
        &self.files[path]
    }
}

impl Cache<String> for RenderSourceCache {
    type Storage = String;

    fn fetch(&mut self, id: &String) -> Result<&Source<String>, impl fmt::Debug> {
        Ok::<_, ()>(&self.get_or_load(id).source)
    }

    fn display<'a>(&self, id: &'a String) -> Option<impl fmt::Display + 'a> {
        Some(id)
    }
}

/// Render all diagnostics to a string for snapshot testing.
pub fn render_diagnostics_to_string(diagnostics: &Diagnostics) -> String {
    let mut output = Vec::new();
    let mut cache = RenderSourceCache::default();
    for diag in &diagnostics.diagnostics {
        render_diagnostic_to_writer(diag, &mut cache, &mut output, false);
        writeln!(output).ok();
    }
    String::from_utf8(output).unwrap_or_default()
}

pub struct RenderPass;

impl pcb_zen_core::DiagnosticsPass for RenderPass {
    fn apply(&self, diagnostics: &mut Diagnostics) {
        let (mut suppressed_errors, mut suppressed_warnings) = (0usize, 0usize);
        let mut cache = RenderSourceCache::default();
        let stderr = anstream::stderr();
        let mut writer = BufWriter::new(stderr.lock());
        for diag in &diagnostics.diagnostics {
            if matches!(diag.severity, EvalSeverity::Advice) {
                continue;
            }
            if diag.suppressed {
                match diag.severity {
                    EvalSeverity::Error => suppressed_errors += 1,
                    EvalSeverity::Warning => suppressed_warnings += 1,
                    _ => {}
                }
                continue;
            }
            render_diagnostic_to_writer(diag, &mut cache, &mut writer, true);
            let _ = writeln!(writer);
        }

        let mut parts = Vec::new();
        for (n, singular, style) in [
            (suppressed_errors, "error", Style::Red),
            (suppressed_warnings, "warning", Style::Yellow),
        ] {
            if n > 0 {
                let s = if n == 1 { "" } else { "s" };
                parts.push(format!("{n} {singular}{s}").with_style(style).to_string());
            }
        }
        if !parts.is_empty() {
            let _ = writeln!(writer, "{} {}", "Suppressed".dimmed(), parts.join(", "));
        }
        let _ = writer.flush();
    }
}

fn first_line(message: &str) -> &str {
    message.lines().next().unwrap_or(message)
}

fn render_diagnostic_to_writer<W: Write>(
    diagnostic: &Diagnostic,
    cache: &mut RenderSourceCache,
    writer: &mut W,
    color: bool,
) {
    let mut messages = Vec::new();
    let mut cur = Some(diagnostic);
    while let Some(d) = cur {
        messages.push(d);
        cur = d.child.as_deref();
    }

    let deepest = *messages.last().unwrap_or(&diagnostic);
    let primary_span = deepest
        .span
        .as_ref()
        .and_then(|_| cache.get_or_load(&deepest.path).compute_span(deepest));

    let Some(primary_span) = primary_span else {
        let (sev_str, sev_style) = match diagnostic.severity {
            EvalSeverity::Error => ("Error", Style::Red),
            EvalSeverity::Warning => ("Warning", Style::Yellow),
            EvalSeverity::Advice | EvalSeverity::Disabled => ("Advice", Style::Blue),
        };
        let dim = |s: &str| {
            if color {
                s.dimmed().to_string()
            } else {
                s.to_string()
            }
        };
        let sev = if color {
            sev_str.with_style(sev_style).bold().to_string()
        } else {
            sev_str.to_string()
        };
        let parts = compact_diagnostic(deepest);
        writeln!(writer, "{sev}: {}", diagnostic_headline(deepest)).ok();
        for line in parts.extra_lines {
            writeln!(writer, "{}", dim(&line)).ok();
        }
        if let Some(loc) = diagnostic_location(deepest) {
            writeln!(writer, "  {}", dim(&format!("at {loc}"))).ok();
        }
        for msg in messages.iter().rev().skip(1) {
            let ctx = compact_diagnostic(msg);
            let loc = diagnostic_location(msg).unwrap_or_default();
            let line = if loc.is_empty() {
                format!("in {}", ctx.first_line)
            } else {
                format!("in {loc}: {}", ctx.first_line)
            };
            writeln!(writer, "  {}", dim(&line)).ok();
        }
        return;
    };

    let kind = match diagnostic.severity {
        EvalSeverity::Error => ReportKind::Error,
        EvalSeverity::Warning => ReportKind::Warning,
        EvalSeverity::Advice | EvalSeverity::Disabled => ReportKind::Advice,
    };
    let mut colors = ColorGenerator::new();
    let (red, yellow) = (colors.next(), colors.next());
    let compact = !matches!(deepest.severity, EvalSeverity::Error);

    let message = match diagnostic.suppressed_count() {
        Some(count) if color => format!(
            "{}\n{}",
            deepest.body,
            format!(
                "{} similar warning(s) were suppressed",
                format!("{count}").bold()
            )
            .blue()
        ),
        Some(count) => format!(
            "{}\n{count} similar warning(s) were suppressed",
            deepest.body
        ),
        None => deepest.body.clone(),
    };

    let mut report = Report::build(kind, (deepest.path.clone(), primary_span.clone()))
        .with_config(
            ariadne::Config::default()
                .with_compact(compact)
                .with_color(color),
        )
        .with_message(&message)
        .with_label(
            Label::new((deepest.path.clone(), primary_span))
                .with_message(first_line(&deepest.body))
                .with_color(red),
        );

    for (idx, msg) in messages.iter().enumerate().rev().skip(1) {
        if msg.span.is_some()
            && let Some(span) = cache.get_or_load(&msg.path).compute_span(msg)
        {
            report = report.with_label(
                Label::new((msg.path.clone(), span))
                    .with_message(first_line(&msg.body))
                    .with_color(yellow)
                    .with_order((idx + 2) as i32),
            );
        }
    }

    let _ = report.finish().write(&mut *cache, &mut *writer);

    if color && !compact && messages.iter().any(|m| m.call_stack.is_some()) {
        writeln!(writer, "\nStack trace (most recent call last):").ok();
        for (idx, d) in messages.iter().enumerate() {
            let is_last_diag = idx + 1 == messages.len();
            let loc = d.span.as_ref().map_or_else(
                || d.path.clone(),
                |sp| format!("{}:{}:{}", d.path, sp.begin.line + 1, sp.begin.column + 1),
            );
            writeln!(writer, "    {loc} ({})", d.body).ok();
            if let Some(fe) = &d.call_stack {
                for (f_idx, frame) in fe.frames.iter().enumerate() {
                    let is_last_frame = f_idx + 1 == fe.frames.len();
                    if !is_last_diag && is_last_frame {
                        continue;
                    }
                    let branch = if is_last_frame { "╰─ " } else { "├─ " };
                    writeln!(writer, "      {branch}{frame}").ok();
                }
            }
        }
    }
}
