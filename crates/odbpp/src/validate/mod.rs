//! Checks a product model against the ODB++Design 8.1 specification.
//!
//! Errors break a rule the specification states as required ("must", "only",
//! "illegal"). Warnings break a recommendation ("should"), or a convention
//! that known readers depend on.

mod eda;
mod features;
mod structure;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::job::{Job, JobFile};
use crate::sysattr::{self, Kind};
use crate::text;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub severity: Severity,
    /// Stable kebab-case identifier of the rule, such as
    /// `polygon-orientation`.
    pub code: &'static str,
    /// Root-relative path of the file, empty for the whole model.
    pub path: String,
    /// 1-based line, when the finding is on one.
    pub line: Option<usize>,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub source: String,
    pub diagnostics: Vec<Diagnostic>,
}

impl Report {
    pub fn errors(&self) -> usize {
        self.count(Severity::Error)
    }

    pub fn warnings(&self) -> usize {
        self.count(Severity::Warning)
    }

    fn count(&self, severity: Severity) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == severity)
            .count()
    }
}

/// Validate one product model.
pub fn validate(job: &Job) -> Report {
    let mut cx = Cx {
        job,
        diagnostics: Vec::new(),
        v8: true,
        default_units: Units::Inch,
        ids: HashMap::new(),
        id_paths: Vec::new(),
        max_id: None,
        user_symbols: HashMap::new(),
        extra_attributes: HashMap::new(),
        unknown_attributes: HashSet::new(),
    };
    for problem in &job.load_problems {
        if problem.fatal {
            cx.error(
                "unreadable-file",
                &problem.path,
                None,
                problem.message.clone(),
            );
        } else {
            cx.warn("file-storage", &problem.path, None, problem.message.clone());
        }
    }
    structure::check(&mut cx);
    let report = Report {
        source: job.source.clone(),
        diagnostics: cx.diagnostics,
    };
    let mut report = report;
    report
        .diagnostics
        .sort_by(|a, b| (&a.path, a.line, a.code).cmp(&(&b.path, b.line, b.code)));
    report
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Units {
    Mm,
    Inch,
}

impl Units {
    /// Millimeters per coordinate unit.
    pub fn mm(self) -> f64 {
        match self {
            Units::Mm => 1.0,
            Units::Inch => 25.4,
        }
    }
}

/// Shared validation state.
pub(crate) struct Cx<'a> {
    pub job: &'a Job,
    pub diagnostics: Vec<Diagnostic>,
    /// Whether the model declares version 8 or later, which requires `UNITS`
    /// in every file with measurements.
    pub v8: bool,
    pub default_units: Units,
    /// Every unique ID seen, mapping to `(path_index, line)`.
    pub ids: HashMap<u32, (u32, u32)>,
    pub id_paths: Vec<String>,
    pub max_id: Option<u32>,
    /// User-defined symbols referenced from features files, with the first
    /// reference.
    pub user_symbols: HashMap<String, (String, usize)>,
    /// Attributes declared in `misc/sysattr*` and `misc/userattr`.
    pub extra_attributes: HashMap<String, Kind>,
    /// System attribute names already reported as unknown.
    pub unknown_attributes: HashSet<String>,
}

impl<'a> Cx<'a> {
    pub fn error(&mut self, code: &'static str, path: &str, line: Option<usize>, message: String) {
        self.push(Severity::Error, code, path, line, message);
    }

    pub fn warn(&mut self, code: &'static str, path: &str, line: Option<usize>, message: String) {
        self.push(Severity::Warning, code, path, line, message);
    }

    fn push(
        &mut self,
        severity: Severity,
        code: &'static str,
        path: &str,
        line: Option<usize>,
        message: String,
    ) {
        self.diagnostics.push(Diagnostic {
            severity,
            code,
            path: path.to_string(),
            line,
            message,
        });
    }

    /// Fork an independent child context for parallel layer validation, to be
    /// merged back in deterministic order with [`Cx::merge`].
    pub fn fork(&self) -> Cx<'a> {
        Cx {
            job: self.job,
            diagnostics: Vec::new(),
            v8: self.v8,
            default_units: self.default_units,
            ids: HashMap::new(),
            id_paths: Vec::new(),
            max_id: None,
            user_symbols: HashMap::new(),
            extra_attributes: self.extra_attributes.clone(),
            unknown_attributes: self.unknown_attributes.clone(),
        }
    }

    /// Merge a forked child context back in order, preserving first-seen IDs,
    /// symbol references, and one-per-model unknown attribute warnings.
    pub fn merge(&mut self, mut other: Cx<'a>) {
        if let Some(m) = other.max_id {
            self.max_id = Some(self.max_id.map_or(m, |cur| cur.max(m)));
        }
        for (sym, first) in other.user_symbols {
            self.user_symbols.entry(sym).or_insert(first);
        }
        for d in other.diagnostics {
            if d.code == "attribute-unknown"
                && let Some((name, _)) = d.message.strip_prefix('`').and_then(|s| s.split_once('`'))
                && !self.unknown_attributes.insert(name.to_string())
            {
                continue;
            }
            self.diagnostics.push(d);
        }
        if other.ids.is_empty() {
            return;
        }
        let swapped = other.ids.len() > self.ids.len();
        if swapped {
            std::mem::swap(&mut self.ids, &mut other.ids);
            std::mem::swap(&mut self.id_paths, &mut other.id_paths);
        }
        let offset = self.id_paths.len() as u32;
        self.id_paths.extend(other.id_paths);
        for (id, (pidx, line)) in other.ids {
            let pidx = pidx + offset;
            if let Some(slot) = self.ids.get_mut(&id) {
                let (early, later) = if swapped {
                    ((pidx, line), *slot)
                } else {
                    (*slot, (pidx, line))
                };
                *slot = early;
                let msg = format!(
                    "ID {id} is already used at {}:{}",
                    self.id_paths[early.0 as usize], early.1
                );
                let path = self.id_paths[later.0 as usize].clone();
                self.error("duplicate-id", &path, Some(later.1 as usize), msg);
            } else {
                self.ids.insert(id, (pidx, line));
            }
        }
    }

    /// The file's text, reporting non-ASCII content and over-long lines.
    pub fn text<'f>(&mut self, file: &'f JobFile) -> Cow<'f, str> {
        if !file.data.is_ascii() {
            self.warn(
                "non-ascii",
                &file.path,
                None,
                "all ODB++ files are ASCII; this one has other bytes".into(),
            );
        }
        let text = String::from_utf8_lossy(&file.data);
        let mut long = text.lines().enumerate().filter(|(_, l)| l.len() > 1400);
        if let Some((index, _)) = long.next() {
            let more = long.count();
            self.warn(
                "line-too-long",
                &file.path,
                Some(index + 1),
                format!(
                    "line longer than the 1,400 characters readers keep{}",
                    if more > 0 {
                        format!(" ({more} more)")
                    } else {
                        String::new()
                    }
                ),
            );
        }
        text
    }

    /// The file's `UNITS` directive, required once in version 8 files.
    pub fn units(&mut self, path: &str, text: &str) -> Units {
        let mut legacy = None;
        let mut found: Vec<(usize, &str)> = text::lines(text)
            .filter_map(|l| {
                if let Some(value) = legacy_units(l.text) {
                    legacy.get_or_insert(l.number);
                    return Some((l.number, value));
                }
                l.text
                    .strip_prefix("UNITS")
                    .and_then(|rest| rest.trim_start().strip_prefix('='))
                    .map(|v| (l.number, v.trim()))
            })
            .collect();
        if let Some(line) = legacy
            && self.v8
        {
            self.error(
                "units-legacy",
                path,
                Some(line),
                "`U <units>` is the version 7 directive; version 8 files must use UNITS=".into(),
            );
        }
        if found.len() > 1 {
            self.error(
                "units-repeated",
                path,
                Some(found[1].0),
                "only one UNITS directive may appear in a file".into(),
            );
        }
        match found.drain(..).next() {
            Some((_, "MM")) => Units::Mm,
            Some((_, "INCH")) => Units::Inch,
            Some((line, other)) => {
                self.error(
                    "units-invalid",
                    path,
                    Some(line),
                    format!("UNITS must be MM or INCH, not `{other}`"),
                );
                self.default_units
            }
            None => {
                // Only files with measurements need UNITS; an empty layer
                // has none.
                let measured = text::lines(text)
                    .any(|l| !l.text.starts_with("ID=") && !l.text.starts_with("F "));
                if self.v8 && measured {
                    self.error(
                        "units-missing",
                        path,
                        None,
                        "version 8 files with measurements must have a UNITS directive".into(),
                    );
                }
                self.default_units
            }
        }
    }

    /// Record a unique ID, reporting reuse.
    pub fn id(&mut self, path: &str, line: usize, value: &str) {
        let Some(raw) = text::index(value).and_then(|v| u64::try_from(v).ok()) else {
            self.error(
                "id-invalid",
                path,
                Some(line),
                format!("ID `{value}` is not a number from 0 to 4294967295"),
            );
            return;
        };
        let Ok(id) = u32::try_from(raw) else {
            self.error(
                "id-invalid",
                path,
                Some(line),
                format!("ID {raw} is above 4294967295"),
            );
            return;
        };
        if let Some(&(first_path_idx, first_line)) = self.ids.get(&id) {
            let first_path = &self.id_paths[first_path_idx as usize];
            let message = format!("ID {id} is already used at {first_path}:{first_line}");
            self.error("duplicate-id", path, Some(line), message);
        } else {
            if self.id_paths.last().map(String::as_str) != Some(path) {
                self.id_paths.push(path.to_string());
            }
            let path_idx = (self.id_paths.len() - 1) as u32;
            self.ids.insert(id, (path_idx, line as u32));
            self.max_id = Some(self.max_id.map_or(id, |m| m.max(id)));
        }
    }

    /// A strict decimal field, reporting other notations.
    pub fn number(&mut self, path: &str, line: usize, what: &str, token: &str) -> Option<f64> {
        let value = text::number(token);
        if value.is_none() {
            self.error(
                "number-syntax",
                path,
                Some(line),
                format!("{what} `{token}` is not a plain decimal number"),
            );
        }
        value
    }

    /// An angle, which must be in [0, 360).
    pub fn angle(&mut self, path: &str, line: usize, what: &str, token: &str) {
        if let Some(angle) = self.number(path, line, what, token)
            && !(0.0..360.0).contains(&angle)
        {
            self.error(
                "angle-range",
                path,
                Some(line),
                format!("{what} {angle} is outside 0 to 360 degrees"),
            );
        }
    }

    /// Check that a system attribute name is in the specification (or declared
    /// in `misc/sysattr*`), reporting each unknown name once per model.
    pub fn system_attribute(&mut self, path: &str, line: usize, name: &str) -> Option<Kind> {
        let kind = sysattr::kind(name).or_else(|| self.extra_attributes.get(name).copied());
        if kind.is_none() && self.unknown_attributes.insert(name.to_string()) {
            self.warn(
                "attribute-unknown",
                path,
                Some(line),
                format!("`{name}` is not an ODB++ 8.1 system attribute"),
            );
        }
        kind
    }

    /// Check an entity name against the legal-name rules.
    pub fn name(&mut self, path: &str, line: Option<usize>, what: &str, name: &str) {
        if let Some(reason) = illegal_name(name) {
            self.error(
                "illegal-name",
                path,
                line,
                format!("{what} name `{name}` {reason}"),
            );
        }
    }
}

/// The value of a version 7 `U MM` / `U INCH` units record.
pub(crate) fn legacy_units(line: &str) -> Option<&str> {
    line.strip_prefix("U ")
        .map(str::trim)
        .filter(|v| !v.contains(char::is_whitespace))
}

/// Whether a line is a units directive of either version, which record
/// readers skip.
pub(crate) fn is_units(line: &str) -> bool {
    line.starts_with("UNITS") || legacy_units(line).is_some()
}

/// Why a name breaks the legal entity name rules. Matching is
/// case-insensitive: writers store names upper case in the matrix and lower
/// case on disk, as Valor itself does.
pub(crate) fn illegal_name(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if lower.is_empty() {
        return Some("is empty".into());
    }
    if lower.len() > 64 {
        return Some(format!(
            "is {} characters long; the limit is 64",
            lower.len()
        ));
    }
    if let Some(c) = lower
        .chars()
        .find(|c| !matches!(c, 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '+'))
    {
        return Some(format!(
            "contains `{c}`; only a-z, 0-9, `-`, `_`, `.` and `+` are legal"
        ));
    }
    if lower.starts_with(['.', '-', '+']) {
        return Some("starts with `.`, `-` or `+`".into());
    }
    if lower.ends_with('.') {
        return Some("ends with `.`".into());
    }
    None
}

/// An `@`/`&` attribute lookup table, built while reading a file.
#[derive(Default)]
pub(crate) struct AttributeTable {
    pub names: HashMap<usize, String>,
    pub strings: HashSet<usize>,
}

impl AttributeTable {
    /// Read an `@n name` or `&n text` line. Returns false for other lines.
    pub fn read(&mut self, cx: &mut Cx, path: &str, line: usize, text: &str) -> bool {
        // Older writers prefix net attribute tables with `#`, which `lines`
        // already drops.
        let (is_name, rest) = match text.as_bytes().first() {
            Some(b'@') => (true, &text[1..]),
            Some(b'&') => (false, &text[1..]),
            _ => return false,
        };
        let (index, value) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let Some(index) = text::index(index) else {
            cx.error(
                "attribute-table",
                path,
                Some(line),
                format!("`{text}` has no table index"),
            );
            return true;
        };
        if is_name {
            let name = value.trim().to_string();
            if name.starts_with('.') {
                cx.system_attribute(path, line, &name);
            } else {
                cx.name(path, Some(line), "user attribute", &name);
            }
            if self.names.insert(index, name).is_some() {
                cx.error(
                    "attribute-table",
                    path,
                    Some(line),
                    format!("duplicate `@{index}` attribute table entry"),
                );
            }
        } else if !self.strings.insert(index) {
            cx.error(
                "attribute-table",
                path,
                Some(line),
                format!("duplicate `&{index}` text table entry"),
            );
        }
        true
    }

    /// Check a record's attribute assignments against the table.
    pub fn check(&self, cx: &mut Cx, path: &str, line: usize, assignments: &[&str]) {
        for item in assignments {
            if item.trim().contains(char::is_whitespace) {
                cx.error(
                    "attribute-value",
                    path,
                    Some(line),
                    format!("`{item}`: attribute assignments must be separated by commas"),
                );
                continue;
            }
            let (index, value) = match item.split_once('=') {
                Some((index, value)) => (index, Some(value)),
                None => (*item, None),
            };
            let Some(name) = text::index(index).and_then(|i| self.names.get(&i)) else {
                cx.error(
                    "attribute-index",
                    path,
                    Some(line),
                    format!("attribute `{item}` refers to no `@` table entry"),
                );
                continue;
            };
            let Some(kind) =
                sysattr::kind(name).or_else(|| cx.extra_attributes.get(name.as_str()).copied())
            else {
                continue;
            };
            let bad = match (kind, value) {
                (Kind::Boolean, None) => None,
                // A BOOLEAN attribute is set by naming it; writers commonly
                // write an explicit value anyway, which readers accept.
                (Kind::Boolean, Some(_)) => None,
                (_, None) => Some("needs a value".to_string()),
                (Kind::Text, Some(v)) => match text::index(v) {
                    Some(i) if self.strings.contains(&i) => None,
                    _ => Some(format!("value `{v}` refers to no `&` table entry")),
                },
                (Kind::Option, Some(v)) => match text::index(v) {
                    None => Some(format!("value `{v}` is not an option index")),
                    Some(i) => sysattr::options(name)
                        .filter(|opts| i >= opts.len())
                        .map(|opts| format!("option index {i} is outside 0..{}", opts.len())),
                },
                (Kind::Integer, Some(v)) => v
                    .strip_prefix(['-', '+'])
                    .map_or(text::index(v), text::index)
                    .is_none()
                    .then(|| format!("value `{v}` is not an integer")),
                (Kind::Float, Some(v)) => text::number(v)
                    .is_none()
                    .then(|| format!("value `{v}` is not a number")),
            };
            if let Some(reason) = bad {
                cx.error(
                    "attribute-value",
                    path,
                    Some(line),
                    format!("`{name}` ({kind:?}) {reason}"),
                );
            }
        }
    }
}
