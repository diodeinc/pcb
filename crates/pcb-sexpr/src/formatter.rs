//! Formatting helpers for S-expressions.
//!
//! This module contains:
//! - A KiCad-style text prettifier (`prettify`) that mirrors KiCad's `Prettify()`
//! - A tree entrypoint (`format_tree`) that always formats via `prettify`

use std::fmt::Write as _;

use crate::{Sexpr, SexprKind};

/// KiCad-compatible formatting modes from `KICAD_FORMAT::FORMAT_MODE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FormatMode {
    /// Standard KiCad formatting.
    #[default]
    Normal,
    /// Keep selected text-property lists on a single line.
    CompactTextProperties,
    /// Keep `(lib ...)` rows on a single line.
    LibraryTable,
}

/// Pretty-print raw S-expression text using KiCad's `Prettify()` logic.
///
/// This intentionally mirrors KiCad's character-stream formatter behavior:
/// it normalizes whitespace, uses tab indentation, and applies KiCad's
/// XY/short-form/library-table special cases.
pub fn prettify(source: &str, mode: FormatMode) -> String {
    const XY_SPECIAL_CASE_COLUMN_LIMIT: usize = 99;
    const CONSECUTIVE_TOKEN_WRAP_THRESHOLD: usize = 72;

    let text_special_case = mode == FormatMode::CompactTextProperties;
    let lib_special_case = mode == FormatMode::LibraryTable;

    let bytes = source.as_bytes();
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 8 + 1);

    let mut list_depth = 0usize;
    let mut lib_depth = 0usize;
    let mut last_non_whitespace = 0u8;
    let mut in_quote = false;
    let mut in_multi_line_list = false;
    let mut in_xy = false;
    let mut in_short_form = false;
    let mut in_lib_row = false;
    let mut short_form_depth = 0usize;
    let mut column = 0usize;
    let mut backslash_count = 0usize;

    let mut i = 0;
    while i < bytes.len() {
        if in_quote {
            match memchr::memchr2(b'"', b'\\', &bytes[i..]) {
                Some(offset) => {
                    if offset > 0 {
                        out.push_str(&source[i..i + offset]);
                        column += offset;
                        backslash_count = 0;
                        i += offset;
                    }
                    if bytes[i] == b'\\' {
                        let start = i;
                        while i < bytes.len() && bytes[i] == b'\\' {
                            i += 1;
                        }
                        let run = i - start;
                        out.push_str(&source[start..i]);
                        column += run;
                        backslash_count += run;
                        last_non_whitespace = b'\\';
                    } else {
                        if (backslash_count & 1) == 0 {
                            in_quote = false;
                        }
                        backslash_count = 0;
                        out.push('"');
                        column += 1;
                        last_non_whitespace = b'"';
                        i += 1;
                    }
                }
                None => {
                    out.push_str(&source[i..]);
                    break;
                }
            }
            continue;
        }

        match bytes[i] {
            b' ' | b'\t' | b'\n' | b'\r' => {
                i += 1;
                while i < bytes.len() && is_whitespace(bytes[i]) {
                    i += 1;
                }
                backslash_count = 0;
                let next = bytes.get(i).copied().unwrap_or(0);
                if list_depth > 0 && last_non_whitespace != b'(' && next != b')' && next != b'(' {
                    if in_xy || column < CONSECUTIVE_TOKEN_WRAP_THRESHOLD {
                        out.push(' ');
                        column += 1;
                    } else if in_short_form || in_lib_row {
                        out.push(' ');
                    } else {
                        push_newline_indent(&mut out, list_depth);
                        column = list_depth;
                        in_multi_line_list = true;
                    }
                }
            }
            b'(' => {
                let current_is_xy = is_xy(bytes, i);
                let current_is_short_form = text_special_case && is_short_form(bytes, i);
                let current_is_lib = lib_special_case && is_lib(bytes, i);

                if out.is_empty() {
                    out.push('(');
                    column += 1;
                } else if (in_xy && current_is_xy && column < XY_SPECIAL_CASE_COLUMN_LIMIT)
                    || in_short_form
                    || in_lib_row
                {
                    out.push_str(" (");
                    column += 2;
                } else {
                    push_newline_indent(&mut out, list_depth);
                    out.push('(');
                    column = list_depth + 1;
                }

                in_xy = current_is_xy;

                if current_is_short_form {
                    in_short_form = true;
                    short_form_depth = list_depth;
                } else if current_is_lib {
                    in_lib_row = true;
                    lib_depth = list_depth;
                }

                list_depth += 1;
                last_non_whitespace = b'(';
                backslash_count = 0;
                i += 1;
            }
            b')' => {
                list_depth = list_depth.saturating_sub(1);

                if in_short_form {
                    out.push(')');
                    column += 1;
                } else if in_lib_row && list_depth == lib_depth {
                    out.push(')');
                    in_lib_row = false;
                } else if last_non_whitespace == b')' || in_multi_line_list {
                    push_newline_indent(&mut out, list_depth);
                    out.push(')');
                    column = list_depth + 1;
                    in_multi_line_list = false;
                } else {
                    out.push(')');
                    column += 1;
                }

                if short_form_depth == list_depth {
                    in_short_form = false;
                    short_form_depth = 0;
                }

                last_non_whitespace = b')';
                backslash_count = 0;
                i += 1;
            }
            b'"' => {
                if (backslash_count & 1) == 0 {
                    in_quote = true;
                }
                backslash_count = 0;
                out.push('"');
                column += 1;
                last_non_whitespace = b'"';
                i += 1;
            }
            b'\\' => {
                let start = i;
                while i < bytes.len() && bytes[i] == b'\\' {
                    i += 1;
                }
                let run = i - start;
                out.push_str(&source[start..i]);
                column += run;
                backslash_count += run;
                last_non_whitespace = b'\\';
            }
            _ => {
                let start = i;
                i += 1;
                while i < bytes.len() && !is_special(bytes[i]) {
                    i += 1;
                }
                out.push_str(&source[start..i]);
                column += i - start;
                last_non_whitespace = bytes[i - 1];
                backslash_count = 0;
            }
        }
    }

    // POSIX newline at EOF.
    out.push('\n');

    out
}

/// Format an S-expression tree through the KiCad-style prettifier.
///
/// The returned string includes a trailing newline.
pub fn format_tree(sexpr: &Sexpr, mode: FormatMode) -> String {
    prettify(&serialize_compact(sexpr), mode)
}

/// Format a synthetic float the way KiCad writes every double (`{:.10g}` in
/// `FormatInternalUnits`, `FormatDouble2Str` and `FormatAngle`): ten
/// significant digits, trailing zeros stripped. This erases arithmetic noise
/// such as `153.67000000000002`, so a KiCad save of the file is a no-op.
/// Unlike `%g` it never falls back to exponent notation. At most ten decimals
/// are kept: KiCad formats whole internal units (1 nm at the finest), so noise
/// near zero, such as `cos(90°)`, is written as `0` as a KiCad save would.
pub(crate) fn format_float(f: f64) -> String {
    let mut out = String::with_capacity(24);
    write_float(f, &mut out);
    out
}

fn write_float(f: f64, out: &mut String) {
    if f == 0.0 {
        out.push('0');
        return;
    }
    let start = out.len();
    let decimals = (9 - f.abs().log10().floor() as i32).clamp(0, 10) as usize;
    let _ = write!(out, "{f:.decimals$}");
    if decimals > 0 {
        let bytes = out.as_bytes();
        let mut end = bytes.len();
        while end > start && bytes[end - 1] == b'0' {
            end -= 1;
        }
        if end > start && bytes[end - 1] == b'.' {
            end -= 1;
        }
        out.truncate(end);
    }
    if &out[start..] == "-0" || out.len() == start {
        out.truncate(start);
        out.push('0');
    }
}

fn serialize_compact(sexpr: &Sexpr) -> String {
    let mut out = String::new();
    write_compact(sexpr, &mut out);
    out
}

fn write_compact(sexpr: &Sexpr, out: &mut String) {
    match &sexpr.kind {
        SexprKind::Symbol(s) => out.push_str(s),
        SexprKind::String(s) => {
            out.push('"');
            write_escaped(s, out);
            out.push('"');
        }
        SexprKind::Int(n) => {
            if let Some(raw) = &sexpr.raw_atom {
                out.push_str(raw);
            } else {
                let _ = write!(out, "{n}");
            }
        }
        SexprKind::F64(f) => {
            if let Some(raw) = &sexpr.raw_atom {
                out.push_str(raw);
            } else {
                write_float(*f, out);
            }
        }
        SexprKind::List(items) => {
            out.push('(');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(' ');
                }
                write_compact(item, out);
            }
            out.push(')');
        }
    }
}

/// Quote a string value, escaping special characters.
pub fn quote_string(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    write_escaped(value, &mut quoted);
    quoted.push('"');
    quoted
}

fn write_escaped(s: &str, out: &mut String) {
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let escaped = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            _ => continue,
        };
        out.push_str(&s[start..i]);
        out.push_str(escaped);
        start = i + 1;
    }
    out.push_str(&s[start..]);
}

#[inline]
fn is_whitespace(ch: u8) -> bool {
    matches!(ch, b' ' | b'\t' | b'\n' | b'\r')
}

#[inline]
fn is_special(ch: u8) -> bool {
    const TABLE: [bool; 256] = {
        let mut t = [false; 256];
        t[b' ' as usize] = true;
        t[b'\t' as usize] = true;
        t[b'\n' as usize] = true;
        t[b'\r' as usize] = true;
        t[b'(' as usize] = true;
        t[b')' as usize] = true;
        t[b'"' as usize] = true;
        t[b'\\' as usize] = true;
        t
    };
    TABLE[ch as usize]
}

fn token_after_lparen(bytes: &[u8], pos: usize) -> &[u8] {
    let mut idx = pos.saturating_add(1);
    let start = idx;
    while idx < bytes.len() && bytes[idx].is_ascii_alphabetic() {
        idx += 1;
    }
    &bytes[start..idx]
}

#[inline]
fn is_xy(bytes: &[u8], pos: usize) -> bool {
    pos + 3 < bytes.len()
        && bytes[pos + 1] == b'x'
        && bytes[pos + 2] == b'y'
        && bytes[pos + 3] == b' '
}

fn is_short_form(bytes: &[u8], pos: usize) -> bool {
    let token = token_after_lparen(bytes, pos);
    const SHORT_FORM_TOKENS: &[&[u8]] = &[
        b"font",
        b"stroke",
        b"fill",
        b"teardrop",
        b"offset",
        b"rotate",
        b"scale",
    ];
    SHORT_FORM_TOKENS.contains(&token)
}

fn is_lib(bytes: &[u8], pos: usize) -> bool {
    token_after_lparen(bytes, pos) == b"lib"
}

#[inline]
fn push_newline_indent(out: &mut String, mut depth: usize) {
    const TABS: &str = "\n\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t";
    if depth < TABS.len() {
        out.push_str(&TABS[..depth + 1]);
        return;
    }
    out.push('\n');
    while depth > TABS.len() - 1 {
        out.push_str(&TABS[1..]);
        depth -= TABS.len() - 1;
    }
    out.push_str(&TABS[1..depth + 1]);
}

#[cfg(test)]
mod tests {
    use super::{FormatMode, format_float, format_tree, prettify};
    use crate::{Sexpr, parse};

    #[test]
    fn floats_match_kicad() {
        // Schematic values taken from a KiCad 10 rewrite of a pcb-generated
        // sheet, plus board footprint-transform noise and a dimensionless value.
        for (value, expected) in [
            (153.67000000000002, "153.67"),
            (97.78999999999999, "97.79"),
            (118.66879999999999, "118.6688"),
            (76.83500000000001, "76.835"),
            (1.016, "1.016"),
            (0.2032, "0.2032"),
            (100.33, "100.33"),
            (0.0, "0"),
            (-0.0, "0"),
            (1.0, "1"),
            (-6.35, "-6.35"),
            (-3.220010000000002, "-3.22001"),
            (0.0000004, "0.0000004"),
            (90f64.to_radians().cos() * 5.0, "0"),
            (-(90f64.to_radians().cos()) * 5.0, "0"),
        ] {
            assert_eq!(format_float(value), expected, "{value}");
        }
    }

    #[test]
    fn prettify_basic_board() {
        let input = "(kicad_pcb (version 20240101) (generator pcbnew) (general (thickness 1.6)))";
        let expected = "(kicad_pcb\n\t(version 20240101)\n\t(generator pcbnew)\n\t(general\n\t\t(thickness 1.6)\n\t)\n)\n";

        assert_eq!(prettify(input, FormatMode::Normal), expected);
    }

    #[test]
    fn prettify_xy_stays_on_line_until_threshold() {
        let input = "(pts (xy 1 2) (xy 3 4) (xy 5 6) (xy 7 8))";
        let expected = "(pts\n\t(xy 1 2) (xy 3 4) (xy 5 6) (xy 7 8)\n)\n";

        assert_eq!(prettify(input, FormatMode::Normal), expected);
    }

    #[test]
    fn prettify_compact_text_properties_short_form_tokens() {
        let input =
            "(effects (font (size 1 1) (thickness 0.15)) (stroke (width 0.12) (type solid)))";
        let expected = "(effects\n\t(font (size 1 1) (thickness 0.15))\n\t(stroke (width 0.12) (type solid))\n)\n";

        assert_eq!(prettify(input, FormatMode::CompactTextProperties), expected);
    }

    #[test]
    fn prettify_library_table_rows() {
        let input = "(fp_lib_table (lib (name A) (type KiCad) (uri /x)) (lib (name B) (type KiCad) (uri /y)))";
        let expected = "(fp_lib_table\n\t(lib (name A) (type KiCad) (uri /x))\n\t(lib (name B) (type KiCad) (uri /y))\n)\n";

        assert_eq!(prettify(input, FormatMode::LibraryTable), expected);
    }

    #[test]
    fn prettify_ignores_parens_inside_quoted_strings() {
        let input = "(root (field \"a (b) \\\"c\\\"\") (x 1))";
        let expected = "(root\n\t(field \"a (b) \\\"c\\\"\")\n\t(x 1)\n)\n";

        assert_eq!(prettify(input, FormatMode::Normal), expected);
    }

    #[test]
    fn format_tree_uses_prettify_pipeline() {
        let sexpr = Sexpr::list(vec![
            Sexpr::symbol("kicad_pcb"),
            Sexpr::list(vec![Sexpr::symbol("version"), Sexpr::int(20240101)]),
            Sexpr::list(vec![Sexpr::symbol("generator"), Sexpr::symbol("pcbnew")]),
        ]);

        let expected = "(kicad_pcb\n\t(version 20240101)\n\t(generator pcbnew)\n)\n";
        assert_eq!(format_tree(&sexpr, FormatMode::Normal), expected);
    }

    #[test]
    fn format_tree_has_trailing_newline() {
        let sexpr = Sexpr::list(vec![Sexpr::symbol("at"), Sexpr::int(10), Sexpr::int(20)]);
        assert_eq!(format_tree(&sexpr, FormatMode::Normal), "(at 10 20)\n");
    }

    #[test]
    fn format_tree_preserves_parsed_numeric_lexemes() {
        let sexpr = parse(
            r#"(kicad_pcb
                (setup
                    (pcbplotparams
                        (dashed_line_dash_ratio 12.000000)
                        (dashed_line_gap_ratio 3.000000)
                        (hpglpendiameter 15.000000)
                    )
                )
            )"#,
        )
        .unwrap();

        let out = format_tree(&sexpr, FormatMode::Normal);
        assert!(out.contains("(dashed_line_dash_ratio 12.000000)"));
        assert!(out.contains("(dashed_line_gap_ratio 3.000000)"));
        assert!(out.contains("(hpglpendiameter 15.000000)"));
    }

    #[test]
    fn prettify_backslash_runs() {
        for (input, expected) in [
            (
                r#"(root (uri C:\ "x") (other 1))"#,
                "(root\n\t(uri C:\\ \"x\")\n\t(other 1)\n)\n",
            ),
            (r#"(root C:\("x"))"#, "(root C:\\\n\t(\"x\")\n)\n"),
            (r#"(root (uri C:\)"x")"#, "(root\n\t(uri C:\\)\"x\")\n"),
            (
                r#"(root foo\"bar (other 1))"#,
                "(root foo\\\"bar\n\t(other 1)\n)\n",
            ),
            (
                r#"(root "a\"(b)\\" (other 1))"#,
                "(root \"a\\\"(b)\\\\\"\n\t(other 1)\n)\n",
            ),
        ] {
            assert_eq!(prettify(input, FormatMode::Normal), expected, "{input}");
            assert_eq!(prettify(expected, FormatMode::Normal), expected, "{input}");
        }
    }
}
