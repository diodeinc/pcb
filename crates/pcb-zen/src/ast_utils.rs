//! AST utilities for traversing Starlark expressions and .zen file manipulation.

use ignore::DirEntry;
use starlark_syntax::syntax::ast::{AstExpr, ExprP};

pub fn skip_vendor(entry: &DirEntry) -> bool {
    !(entry.file_type().is_some_and(|ft| ft.is_dir()) && entry.file_name() == "vendor")
}

/// Recursively visit all string literals and f-string templates in an expression tree.
pub fn visit_string_literals<F: FnMut(&str, &AstExpr)>(expr: &AstExpr, f: &mut F) {
    match &expr.node {
        ExprP::Literal(lit) => {
            let s = lit.to_string();
            if s.len() > 2 && (s.starts_with('"') || s.starts_with('\'')) {
                f(&s[1..s.len() - 1], expr);
            }
        }
        ExprP::FString(fstring) => f(&fstring.format.node, expr),
        _ => {}
    }
    expr.visit_expr(|e| visit_string_literals(e, f));
}

pub type SourceEdit = (usize, usize, usize, usize, String);

/// Apply edits to source lines in reverse order to preserve offsets.
pub fn apply_edits(lines: &mut Vec<String>, mut edits: Vec<SourceEdit>) {
    edits.sort_by_key(|e| (e.0, e.1, e.2, e.3));
    for (start_line, start_col, end_line, end_col, replacement) in edits.into_iter().rev() {
        if start_line >= lines.len() || end_line >= lines.len() {
            continue;
        }
        if start_line == end_line {
            let line = &mut lines[start_line];
            if start_col <= end_col && end_col <= line.len() {
                line.replace_range(start_col..end_col, &replacement);
            }
        } else {
            let prefix = &lines[start_line][..start_col.min(lines[start_line].len())];
            let suffix = &lines[end_line][end_col.min(lines[end_line].len())..];
            let merged = format!("{prefix}{replacement}{suffix}");
            lines.splice(start_line..=end_line, std::iter::once(merged));
        }
    }
}
