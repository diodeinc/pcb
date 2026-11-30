use ariadne::{ColorGenerator, Label, Report, ReportKind, sources};
use pcb_ui::prelude::*;
use pcb_zen_core::diagnostics::{compact_diagnostic, diagnostic_headline, diagnostic_location};
use starlark::errors::EvalSeverity;
use std::collections::HashMap;
use std::io::Write;
use std::ops::Range;

use crate::{Diagnostic, Diagnostics};

/// Render all diagnostics to a string for snapshot testing.
pub fn render_diagnostics_to_string(diagnostics: &Diagnostics) -> String {
    let mut output = Vec::new();
    for diag in &diagnostics.diagnostics {
        render_diagnostic_to_writer(diag, &mut output, false);
        writeln!(output).ok();
    }
    String::from_utf8(output).unwrap_or_default()
}

pub struct RenderPass;

impl pcb_zen_core::DiagnosticsPass for RenderPass {
    fn apply(&self, diagnostics: &mut Diagnostics) {
        let (mut suppressed_errors, mut suppressed_warnings) = (0usize, 0usize);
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
            render_diagnostic_to_writer(diag, &mut std::io::stderr(), true);
            eprintln!();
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
            eprintln!("{} {}", "Suppressed".dimmed(), parts.join(", "));
        }
    }
}

fn first_line(message: &str) -> &str {
    message.lines().next().unwrap_or(message)
}

fn render_diagnostic_to_writer<W: Write>(diagnostic: &Diagnostic, writer: &mut W, color: bool) {
    let mut messages = Vec::new();
    let mut cur = Some(diagnostic);
    while let Some(d) = cur {
        messages.push(d);
        cur = d.child.as_deref();
    }

    let mut sources_map = HashMap::new();
    for msg in &messages {
        if msg.span.is_some() {
            sources_map
                .entry(msg.path.clone())
                .or_insert_with(|| std::fs::read_to_string(&msg.path).unwrap_or_default());
        }
    }

    let deepest = *messages.last().unwrap_or(&diagnostic);
    let primary_span = sources_map
        .get(&deepest.path)
        .and_then(|src| compute_span(src, deepest));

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
        if let Some(src) = sources_map.get(&msg.path)
            && let Some(span) = compute_span(src, msg)
        {
            report = report.with_label(
                Label::new((msg.path.clone(), span))
                    .with_message(first_line(&msg.body))
                    .with_color(yellow)
                    .with_order((idx + 2) as i32),
            );
        }
    }

    let _ = report.finish().write(
        sources(sources_map.into_iter().collect::<Vec<_>>()),
        &mut *writer,
    );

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

/// Convert a ResolvedSpan (line/column) to a character range for Ariadne.
fn compute_span(source: &str, msg: &Diagnostic) -> Option<Range<usize>> {
    let span = msg.span.as_ref()?;
    let mut char_offset = 0;
    let mut lines = source.lines().enumerate();
    for (line_idx, line) in &mut lines {
        if line_idx == span.begin.line {
            let start = char_offset + span.begin.column;
            let end = if line_idx == span.end.line {
                char_offset + span.end.column
            } else {
                let mut end_offset = char_offset + line.chars().count() + 1;
                for (idx, l) in lines {
                    if idx == span.end.line {
                        return Some(start..end_offset + span.end.column);
                    }
                    end_offset += l.chars().count() + 1;
                }
                return None;
            };
            return (start < end && end <= source.chars().count()).then_some(start..end);
        }
        char_offset += line.chars().count() + 1;
    }
    None
}
