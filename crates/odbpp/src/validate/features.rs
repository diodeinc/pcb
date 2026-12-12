//! Features files: layer graphics, step and layer profiles, and user symbol
//! definitions.

use std::collections::{HashMap, HashSet};

use super::{AttributeTable, Cx};
use crate::contour::{self, Edge, P, Polygon, Problem};
use crate::symbol::{self, SymbolName};
use crate::text::{self, Line};

const MAX_COORD_MM: f64 = 2540.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Layer,
    Symbol,
    /// One surface, one island, any number of holes.
    StepProfile,
    /// One surface with any number of islands and holes.
    LayerProfile,
}

/// Validate a features file and return its feature count, which `FID`
/// records index into.
pub(crate) fn check(cx: &mut Cx, path: &str, text: &str, mode: Mode) -> usize {
    let units = cx.units(path, text);
    let mut reader = Reader {
        path,
        mode,
        mm: units.mm(),
        symbols: HashMap::new(),
        attributes: AttributeTable::default(),
        count: 0,
        declared: None,
        surface: None,
        surfaces: Vec::new(),
        other_features: 0,
        nonsymmetric_lines: None,
        seen_units: false,
        seen_units_user: false,
        user_symbol_refs: Vec::new(),
    };
    for line in text::lines(text) {
        reader.line(cx, line);
    }
    if let Some(surface) = reader.surface.take() {
        cx.error(
            "surface-unclosed",
            path,
            Some(surface.line),
            "surface has no SE record".into(),
        );
    }
    reader.finish(cx);
    reader.count
}

struct Surface {
    line: usize,
    polygons: Vec<Polygon>,
    open: Option<Polygon>,
}

struct Reader<'p> {
    path: &'p str,
    mode: Mode,
    mm: f64,
    /// Symbol table: index to `(name, is_round, is_symmetric)`.
    symbols: HashMap<usize, (String, bool, bool)>,
    attributes: AttributeTable,
    count: usize,
    declared: Option<(usize, usize)>,
    surface: Option<Surface>,
    /// Islands and holes of each finished surface.
    surfaces: Vec<(usize, usize, usize)>,
    other_features: usize,
    nonsymmetric_lines: Option<(usize, usize)>,
    seen_units: bool,
    seen_units_user: bool,
    user_symbol_refs: Vec<String>,
}

impl Reader<'_> {
    fn line(&mut self, cx: &mut Cx, line: Line) {
        let t = line.text;
        let n = line.number;
        if self.surface.is_some() {
            self.surface_line(cx, line);
            return;
        }
        if t.starts_with("UNITS=") || super::legacy_units(t).is_some() {
            if self.seen_units {
                cx.error(
                    "units-order",
                    self.path,
                    Some(n),
                    "only one UNITS directive can appear in a file".into(),
                );
            } else if self.seen_units_user {
                cx.error(
                    "units-order",
                    self.path,
                    Some(n),
                    "UNITS must appear before the first line that uses units".into(),
                );
            }
            self.seen_units = true;
            return;
        }
        if let Some(id) = t.strip_prefix("ID=") {
            cx.id(self.path, n, id.trim());
            return;
        }
        if let Some(count) = t.strip_prefix("F ") {
            match text::index(count.trim()) {
                Some(c) => self.declared = Some((c, n)),
                None => cx.error(
                    "record-fields",
                    self.path,
                    Some(n),
                    format!(
                        "feature count `{}` must be a non-negative integer",
                        count.trim()
                    ),
                ),
            }
            return;
        }
        if let Some(rest) = t.strip_prefix('$') {
            self.seen_units_user = true;
            if self.count > 0 {
                cx.error(
                    "symbol-table",
                    self.path,
                    Some(n),
                    "symbol table entries must appear before feature records".into(),
                );
            }
            self.symbol_entry(cx, n, rest);
            return;
        }
        if matches!(t.as_bytes().first(), Some(b'@' | b'&')) {
            if self.count > 0 {
                cx.error(
                    "attribute-table",
                    self.path,
                    Some(n),
                    "attribute table entries must appear before feature records".into(),
                );
            }
            let idx_tok = t[1..]
                .split_once(char::is_whitespace)
                .map_or(&t[1..], |(i, _)| i);
            if let Some(idx) = text::index(idx_tok) {
                let dup = if t.starts_with('@') {
                    self.attributes.names.contains_key(&idx)
                } else {
                    self.attributes.strings.contains(&idx)
                };
                if dup {
                    let kind = if t.starts_with('@') {
                        "attribute name"
                    } else {
                        "attribute text"
                    };
                    cx.error(
                        "attribute-table",
                        self.path,
                        Some(n),
                        format!("{kind} index {idx} is defined twice"),
                    );
                }
            }
            self.attributes.read(cx, self.path, n, t);
            return;
        }
        self.seen_units_user = true;
        // Parse T and B via `text::quoted` before `text::record` so `;` or
        // `ID=` inside single-quoted text cannot split the record.
        let head = t.split_whitespace().next();
        if matches!(head, Some("T" | "B")) {
            if self.mode != Mode::Layer && self.mode != Mode::Symbol {
                self.other_features += 1;
            }
            if head == Some("T") {
                self.text(cx, n, t);
            } else {
                self.barcode(cx, n, t);
            }
            self.count += 1;
            return;
        }
        let record = text::record(t);
        let Some(&kind) = record.fields.first() else {
            return;
        };
        if self.mode != Mode::Layer && self.mode != Mode::Symbol && kind != "S" {
            self.other_features += 1;
        }
        match kind {
            "L" => self.line_record(cx, n, &record.fields),
            "P" => self.pad(cx, n, &record.fields),
            "A" => self.arc(cx, n, &record.fields),
            "S" => {
                if self.exact_fields(cx, n, &record.fields, 3, "surface") {
                    self.polarity(cx, n, record.fields[1]);
                    self.dcode(cx, n, record.fields[2]);
                } else if let Some(polarity) = record.fields.get(1) {
                    self.polarity(cx, n, polarity);
                }
                self.surface = Some(Surface {
                    line: n,
                    polygons: Vec::new(),
                    open: None,
                });
            }
            _ => {
                let message = format!("`{kind}` is not a features record");
                cx.error("record-unknown", self.path, Some(n), message);
                return;
            }
        }
        self.count += 1;
        if let Some(id) = record.id {
            cx.id(self.path, n, id);
        }
        self.attributes.check(cx, self.path, n, &record.attributes);
    }

    fn symbol_entry(&mut self, cx: &mut Cx, n: usize, rest: &str) {
        let mut parts = rest.split_whitespace();
        let (Some(index), Some(name)) = (parts.next().and_then(text::index), parts.next()) else {
            cx.error(
                "symbol-table",
                self.path,
                Some(n),
                format!("`${rest}` is not `$<index> <symbol>`"),
            );
            return;
        };
        if let Some(units) = parts.next() {
            if !matches!(units, "I" | "M") {
                let message = format!("symbol units must be I or M, not `{units}`");
                cx.error("symbol-table", self.path, Some(n), message);
            }
            if let Some(extra) = parts.next() {
                let message = format!("unexpected token `{extra}` in symbol table entry");
                cx.error("symbol-table", self.path, Some(n), message);
            }
        }
        let defined = cx.job.file(&format!("symbols/{name}/features")).is_some();
        let (mut is_round, mut is_symmetric) = (false, false);
        match symbol::classify(name) {
            SymbolName::Standard { prefix } => {
                is_round = prefix == "r";
                is_symmetric = matches!(prefix, "r" | "s");
                if prefix == "hole" {
                    cx.warn(
                        "symbol-hole",
                        self.path,
                        Some(n),
                        format!(
                            "standard symbol `{name}` is obsolete; use a round `r` symbol instead"
                        ),
                    );
                }
            }
            SymbolName::MalformedStandard { prefix, .. } if defined => {
                let message = format!(
                    "user-defined symbol `{name}` starts with the reserved standard prefix `{prefix}`"
                );
                cx.error("symbol-reserved-prefix", self.path, Some(n), message);
                if self.mode == Mode::Symbol {
                    self.user_symbol_refs.push(name.to_ascii_lowercase());
                }
            }
            SymbolName::MalformedStandard { prefix, reason } => {
                let message = format!("standard symbol `{name}` ({prefix}) {reason}");
                cx.error("symbol-malformed", self.path, Some(n), message);
            }
            SymbolName::User(name) => {
                cx.name(self.path, Some(n), "symbol", name);
                cx.user_symbols
                    .entry(name.to_ascii_lowercase())
                    .or_insert_with(|| (self.path.to_string(), n));
                if self.mode == Mode::Symbol {
                    self.user_symbol_refs.push(name.to_ascii_lowercase());
                }
            }
        }
        if self
            .symbols
            .insert(index, (name.to_string(), is_round, is_symmetric))
            .is_some()
        {
            let message = format!("symbol index {index} is defined twice");
            cx.error("symbol-table", self.path, Some(n), message);
        }
    }

    fn symbol_ref(&self, cx: &mut Cx, n: usize, token: &str) -> Option<(&str, bool, bool)> {
        let found = text::index(token)
            .and_then(|i| self.symbols.get(&i))
            .map(|(name, round, sym)| (name.as_str(), *round, *sym));
        if found.is_none() {
            let message = format!("symbol index `{token}` is not in the `$` table");
            cx.error("symbol-index", self.path, Some(n), message);
        }
        found
    }

    fn polarity(&self, cx: &mut Cx, n: usize, token: &str) {
        if !matches!(token, "P" | "N") {
            let message = format!("polarity must be P or N, not `{token}`");
            cx.error("record-fields", self.path, Some(n), message);
        }
    }

    fn dcode(&self, cx: &mut Cx, n: usize, token: &str) {
        if text::index(token).is_none() {
            let message = format!("dcode `{token}` must be a non-negative integer");
            cx.error("record-fields", self.path, Some(n), message);
        }
    }

    fn positive(&self, cx: &mut Cx, n: usize, what: &str, token: &str) {
        if let Some(v) = cx.number(self.path, n, what, token)
            && v <= 0.0
        {
            let message = format!("{what} must be greater than zero, not `{token}`");
            cx.error("record-fields", self.path, Some(n), message);
        }
    }

    fn exact_fields(
        &self,
        cx: &mut Cx,
        n: usize,
        fields: &[&str],
        want: usize,
        what: &str,
    ) -> bool {
        if fields.len() != want {
            let message = format!("{what} record needs {want} fields, has {}", fields.len());
            cx.error("record-fields", self.path, Some(n), message);
            return false;
        }
        true
    }

    fn line_record(&mut self, cx: &mut Cx, n: usize, f: &[&str]) {
        if !self.exact_fields(cx, n, f, 8, "line") {
            return;
        }
        for tok in &f[1..5] {
            coord(cx, self.path, n, self.mm, tok);
        }
        if let Some((_, _, is_sym)) = self.symbol_ref(cx, n, f[5])
            && !is_sym
        {
            self.nonsymmetric_lines.get_or_insert((n, 0)).1 += 1;
        }
        self.polarity(cx, n, f[6]);
        self.dcode(cx, n, f[7]);
    }

    fn pad(&self, cx: &mut Cx, n: usize, f: &[&str]) {
        if f.len() < 4 {
            self.exact_fields(cx, n, f, 7, "pad");
            return;
        }
        coord(cx, self.path, n, self.mm, f[1]);
        coord(cx, self.path, n, self.mm, f[2]);
        // `-1 <symbol> <resize>` replaces the plain symbol index.
        let at = if f[3] == "-1" {
            if f.len() < 9 {
                self.exact_fields(cx, n, f, 9, "resized pad");
                return;
            }
            self.symbol_ref(cx, n, f[4]);
            // A signed size change: negative shrinks the symbol.
            cx.number(self.path, n, "resize factor", f[5]);
            6
        } else {
            self.symbol_ref(cx, n, f[3]);
            4
        };
        let orient = f.get(at + 2).copied();
        let want = at + 3 + usize::from(matches!(orient, Some("8" | "9")));
        if !self.exact_fields(cx, n, f, want, "pad") {
            return;
        }
        self.polarity(cx, n, f[at]);
        self.dcode(cx, n, f[at + 1]);
        self.orientation(cx, n, f[at + 2], f.get(at + 3).copied());
    }

    fn orientation(&self, cx: &mut Cx, n: usize, orient: &str, angle: Option<&str>) {
        match orient {
            "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" => {}
            "8" | "9" => match angle {
                Some(angle) => cx.angle(self.path, n, "rotation", angle),
                None => cx.error(
                    "record-fields",
                    self.path,
                    Some(n),
                    format!("orientation {orient} needs a rotation angle"),
                ),
            },
            other => {
                let message = format!("orientation must be 0 to 9, not `{other}`");
                cx.error("record-fields", self.path, Some(n), message);
            }
        }
    }

    fn arc(&self, cx: &mut Cx, n: usize, f: &[&str]) {
        if !self.exact_fields(cx, n, f, 11, "arc") {
            return;
        }
        let coords = [
            coord(cx, self.path, n, self.mm, f[1]),
            coord(cx, self.path, n, self.mm, f[2]),
            coord(cx, self.path, n, self.mm, f[3]),
            coord(cx, self.path, n, self.mm, f[4]),
            coord(cx, self.path, n, self.mm, f[5]),
            coord(cx, self.path, n, self.mm, f[6]),
        ];
        if let Some((name, is_round, _)) = self.symbol_ref(cx, n, f[7])
            && !is_round
        {
            let message = format!("arcs must be drawn with a round symbol, not `{name}`");
            cx.error("arc-symbol", self.path, Some(n), message);
        }
        self.polarity(cx, n, f[8]);
        self.dcode(cx, n, f[9]);
        if !matches!(f[10], "Y" | "N") {
            let message = format!("arc direction must be Y or N, not `{}`", f[10]);
            cx.error("record-fields", self.path, Some(n), message);
        }
        if let [Some(xs), Some(ys), Some(xe), Some(ye), Some(xc), Some(yc)] = coords {
            let r0 = (xs - xc).hypot(ys - yc);
            let r1 = (xe - xc).hypot(ye - yc);
            if r0 <= 1e-9 && r1 <= 1e-9 {
                cx.error(
                    "arc-degenerate",
                    self.path,
                    Some(n),
                    "arc start, end, and center are all the same point".into(),
                );
            } else if (r0 - r1).abs() > (0.001 / self.mm).max(r0.max(r1) * 1e-3) {
                let message = format!(
                    "start and end are {r0} and {r1} from the center; they should be on one circle"
                );
                cx.warn("arc-inconsistent", self.path, Some(n), message);
            }
        }
    }

    fn font(&self, cx: &mut Cx, n: usize, font: &str) {
        if cx.job.file(&format!("fonts/{font}")).is_none() {
            let message = format!("font `{font}` has no fonts/{font} file");
            cx.error("font-missing", self.path, Some(n), message);
        }
    }

    fn check_tail<'a>(&self, cx: &mut Cx, n: usize, after: &'a str) -> Vec<&'a str> {
        let tail = text::record(after);
        if let Some(id) = tail.id {
            cx.id(self.path, n, id);
        }
        self.attributes.check(cx, self.path, n, &tail.attributes);
        tail.fields
    }

    fn text(&self, cx: &mut Cx, n: usize, line: &str) {
        let Some((before, _, after)) = text::quoted(line) else {
            cx.error(
                "record-fields",
                self.path,
                Some(n),
                "text record has no quoted string".into(),
            );
            return;
        };
        let f: Vec<&str> = before.split_whitespace().collect();
        let has_angle = matches!(f.get(5).copied(), Some("8" | "9"));
        let want = 9 + usize::from(has_angle);
        if self.exact_fields(cx, n, &f, want, "text") {
            coord(cx, self.path, n, self.mm, f[1]);
            coord(cx, self.path, n, self.mm, f[2]);
            self.font(cx, n, f[3]);
            self.polarity(cx, n, f[4]);
            let angle = has_angle.then(|| f[6]);
            self.orientation(cx, n, f[5], angle);
            let at = 6 + usize::from(has_angle);
            self.positive(cx, n, "character width", f[at]);
            self.positive(cx, n, "character height", f[at + 1]);
            self.positive(cx, n, "width factor", f[at + 2]);
        }
        let tail = self.check_tail(cx, n, after);
        if tail.len() != 1 || !matches!(tail[0], "0" | "1") {
            cx.error(
                "record-fields",
                self.path,
                Some(n),
                "text record must end with version 0 or 1".into(),
            );
        }
    }

    fn barcode(&self, cx: &mut Cx, n: usize, line: &str) {
        let Some((before, _, after)) = text::quoted(line) else {
            cx.error(
                "record-fields",
                self.path,
                Some(n),
                "barcode record has no quoted string".into(),
            );
            return;
        };
        let f: Vec<&str> = before.split_whitespace().collect();
        let has_angle = matches!(f.get(6).copied(), Some("8" | "9"));
        let want = 15 + usize::from(has_angle);
        if self.exact_fields(cx, n, &f, want, "barcode") {
            coord(cx, self.path, n, self.mm, f[1]);
            coord(cx, self.path, n, self.mm, f[2]);
            if f[3] != "UPC39" {
                cx.error(
                    "record-fields",
                    self.path,
                    Some(n),
                    format!("barcode type must be UPC39, not `{}`", f[3]),
                );
            }
            self.font(cx, n, f[4]);
            self.polarity(cx, n, f[5]);
            let angle = has_angle.then(|| f[7]);
            self.orientation(cx, n, f[6], angle);
            let at = 7 + usize::from(has_angle);
            if f[at] != "E" {
                cx.error(
                    "record-fields",
                    self.path,
                    Some(n),
                    format!("barcode constant field must be E, not `{}`", f[at]),
                );
            }
            self.positive(cx, n, "barcode element width", f[at + 1]);
            self.positive(cx, n, "barcode height", f[at + 2]);
            for (label, tok) in [
                ("fasc", f[at + 3]),
                ("cs", f[at + 4]),
                ("bg", f[at + 5]),
                ("astr", f[at + 6]),
            ] {
                if !matches!(tok, "Y" | "N") {
                    cx.error(
                        "record-fields",
                        self.path,
                        Some(n),
                        format!("barcode {label} flag must be Y or N, not `{tok}`"),
                    );
                }
            }
            if !matches!(f[at + 7], "T" | "B") {
                cx.error(
                    "record-fields",
                    self.path,
                    Some(n),
                    format!("barcode astr_pos must be T or B, not `{}`", f[at + 7]),
                );
            }
        }
        let tail = self.check_tail(cx, n, after);
        if !tail.is_empty() {
            cx.error(
                "record-fields",
                self.path,
                Some(n),
                format!(
                    "unexpected trailing fields after barcode text: `{}`",
                    tail.join(" ")
                ),
            );
        }
    }

    fn surface_line(&mut self, cx: &mut Cx, line: Line) {
        let n = line.number;
        let f: Vec<&str> = line.text.split_whitespace().collect();
        let path = self.path;
        let want = match f.first().copied() {
            Some("OB") => Some((4, "OB")),
            Some("OS") => Some((3, "OS")),
            Some("OC") => Some((6, "OC")),
            Some("OE") => Some((1, "OE")),
            Some("SE") => Some((1, "SE")),
            _ => None,
        };
        if let Some((want, what)) = want
            && f.len() > want
        {
            self.exact_fields(cx, n, &f, want, what);
        }
        let surface = self.surface.as_mut().expect("inside a surface");
        match f.first().copied() {
            Some("OB" | "OS" | "OC" | "OE") => {
                if let Some(polygon) = polygon_record(cx, path, n, &f, &mut surface.open, self.mm) {
                    surface.polygons.push(polygon);
                }
            }
            Some("SE") => {
                let surface = self.surface.take().expect("inside a surface");
                if surface.open.is_some() {
                    cx.error(
                        "polygon-not-closed",
                        path,
                        Some(n),
                        "SE ends the surface inside a polygon".into(),
                    );
                }
                self.end_surface(cx, surface);
            }
            _ => {
                let message = format!("`{}` is not allowed inside a surface", line.text);
                cx.error("record-unknown", path, Some(n), message);
            }
        }
    }

    fn end_surface(&mut self, cx: &mut Cx, surface: Surface) {
        if !polygon_set(
            cx,
            self.path,
            surface.line,
            &surface.polygons,
            self.mm,
            "surface",
        ) {
            return;
        }
        let islands = surface.polygons.iter().filter(|p| !p.hole).count();
        let holes = surface.polygons.len() - islands;
        self.surfaces.push((surface.line, islands, holes));
    }

    fn finish(&mut self, cx: &mut Cx) {
        let path = self.path;
        if let Some((declared, line)) = self.declared
            && declared != self.count
        {
            let message = format!("F says {declared} features, the file has {}", self.count);
            cx.warn("feature-count", path, Some(line), message);
        }
        if let Some((line, count)) = self.nonsymmetric_lines {
            let message = format!(
                "{count} lines are drawn with a symbol that is not round or square; readers handle these inconsistently"
            );
            cx.warn("line-symbol", path, Some(line), message);
        }
        match self.mode {
            Mode::StepProfile => {
                let shape_ok =
                    self.other_features == 0 && self.surfaces.len() == 1 && self.surfaces[0].1 == 1;
                if !shape_ok {
                    cx.error(
                        "profile-shape",
                        path,
                        None,
                        format!(
                            "a step profile is one surface with one island and any holes; this has {} surfaces, {} islands and {} other features",
                            self.surfaces.len(),
                            self.surfaces.iter().map(|s| s.1).sum::<usize>(),
                            self.other_features
                        ),
                    );
                }
            }
            Mode::LayerProfile if self.other_features > 0 || self.surfaces.len() != 1 => cx.error(
                "profile-shape",
                path,
                None,
                format!(
                    "a layer profile is one surface with any islands and holes; this has {} surfaces and {} other features",
                    self.surfaces.len(),
                    self.other_features
                ),
            ),
            Mode::Symbol if !self.user_symbol_refs.is_empty() => {
                check_symbol_cycle(cx, path, &self.user_symbol_refs);
            }
            _ => {}
        }
    }
}

fn coord(cx: &mut Cx, path: &str, n: usize, mm: f64, token: &str) -> Option<f64> {
    let v = cx.number(path, n, "coordinate", token)?;
    let limit = MAX_COORD_MM / mm;
    if v.abs() > limit + 1e-6 {
        cx.error(
            "coord-range",
            path,
            Some(n),
            format!("coordinate {v} exceeds ±{limit}"),
        );
    }
    Some(v)
}

/// Check the polygons of one surface or contour together: there is at least
/// one, the first is an island, and each hole lies inside an island before
/// it. Returns false when there are none.
pub(crate) fn polygon_set(
    cx: &mut Cx,
    path: &str,
    line: usize,
    polygons: &[Polygon],
    mm: f64,
    kind: &str,
) -> bool {
    let Some(first) = polygons.first() else {
        let message = format!("a {kind} must have at least one polygon");
        cx.error("surface-empty", path, Some(line), message);
        return false;
    };
    if first.hole {
        let message =
            format!("a {kind} must start with an island; holes follow the island that holds them");
        cx.error("surface-order", path, Some(first.line), message);
    } else if let Err((i, other)) = contour::check_nesting(polygons, mm) {
        let (code, message) = match other {
            None => (
                "surface-hole-outside",
                "hole is not inside an island".into(),
            ),
            Some(j) if polygons[i].hole != polygons[j].hole => (
                "surface-order",
                format!(
                    "containing polygon at line {} must come first",
                    polygons[j].line
                ),
            ),
            Some(j) => (
                "surface-overlap",
                format!(
                    "polygon touches or overlaps polygon at line {}",
                    polygons[j].line
                ),
            ),
        };
        cx.error(code, path, Some(polygons[i].line), message);
    }
    true
}

fn check_symbol_cycle(cx: &mut Cx, path: &str, direct_refs: &[String]) {
    let lower = path.to_ascii_lowercase();
    let Some(start) = lower
        .strip_prefix("symbols/")
        .and_then(|rest| rest.strip_suffix("/features"))
        .map(str::to_string)
    else {
        return;
    };
    let mut visited = HashSet::new();
    let mut stack: Vec<String> = direct_refs.to_vec();
    while let Some(sym) = stack.pop() {
        if sym == start {
            cx.error(
                "symbol-cycle",
                path,
                None,
                format!("user-defined symbol `{start}` references itself"),
            );
            return;
        }
        if !visited.insert(sym.clone()) {
            continue;
        }
        let Some(file) = cx.job.file(&format!("symbols/{sym}/features")) else {
            continue;
        };
        let text = cx.text(file).into_owned();
        for line in text::lines(&text) {
            if let Some(rest) = line.text.strip_prefix('$')
                && let Some(name) = rest.split_whitespace().nth(1)
            {
                let defined = cx.job.file(&format!("symbols/{name}/features")).is_some();
                if defined
                    && matches!(
                        symbol::classify(name),
                        SymbolName::User(_) | SymbolName::MalformedStandard { .. }
                    )
                {
                    stack.push(name.to_ascii_lowercase());
                }
            }
        }
    }
}

/// Apply one `OB`, `OS`, `OC` or `OE` record to the open polygon. At `OE`,
/// report the finished polygon's problems and return it.
pub(crate) fn polygon_record(
    cx: &mut Cx,
    path: &str,
    n: usize,
    f: &[&str],
    open: &mut Option<Polygon>,
    mm: f64,
) -> Option<Polygon> {
    match f.first().copied() {
        Some("OB") => {
            if open.is_some() {
                cx.error(
                    "polygon-not-closed",
                    path,
                    Some(n),
                    "OB starts a polygon before the previous one's OE".into(),
                );
            }
            let hole = match f.get(3).copied() {
                Some("H") => true,
                Some("I") => false,
                other => {
                    let message =
                        format!("polygon type must be I or H, not `{}`", other.unwrap_or(""));
                    cx.error("record-fields", path, Some(n), message);
                    false
                }
            };
            let start = point(cx, path, n, f, 1, mm);
            *open = Some(Polygon {
                line: n,
                start: start.unwrap_or(P { x: 0.0, y: 0.0 }),
                hole,
                edges: Vec::new(),
            });
        }
        Some("OS") => {
            let to = point(cx, path, n, f, 1, mm);
            match (open.as_mut(), to) {
                (Some(polygon), Some(to)) => polygon.edges.push(Edge::Line { to }),
                (None, _) => outside(cx, path, n),
                _ => {}
            }
        }
        Some("OC") => {
            let to = point(cx, path, n, f, 1, mm);
            let center = point(cx, path, n, f, 3, mm);
            let cw = match f.get(5).copied() {
                Some("Y" | "y") => true,
                Some("N" | "n") => false,
                _ => {
                    cx.error(
                        "record-fields",
                        path,
                        Some(n),
                        "OC direction must be Y or N".into(),
                    );
                    true
                }
            };
            match (open.as_mut(), to, center) {
                (Some(polygon), Some(to), Some(center)) => {
                    polygon.edges.push(Edge::Arc { to, center, cw });
                }
                (None, _, _) => outside(cx, path, n),
                _ => {}
            }
        }
        Some("OE") => match open.take() {
            Some(polygon) => {
                report_polygon(cx, path, &polygon, mm);
                return Some(polygon);
            }
            None => outside(cx, path, n),
        },
        _ => {}
    }
    None
}

fn outside(cx: &mut Cx, path: &str, n: usize) {
    cx.error(
        "record-unknown",
        path,
        Some(n),
        "polygon record outside OB ... OE".into(),
    );
}

fn point(cx: &mut Cx, path: &str, n: usize, f: &[&str], at: usize, mm: f64) -> Option<P> {
    let (Some(x), Some(y)) = (f.get(at), f.get(at + 1)) else {
        cx.error(
            "record-fields",
            path,
            Some(n),
            "polygon record is missing coordinates".into(),
        );
        return None;
    };
    Some(P {
        x: coord(cx, path, n, mm, x)?,
        y: coord(cx, path, n, mm, y)?,
    })
}

/// Report a polygon's legality problems at its `OB` line.
pub(crate) fn report_polygon(cx: &mut Cx, path: &str, polygon: &Polygon, mm: f64) {
    let line = Some(polygon.line);
    let what = if polygon.hole { "hole" } else { "island" };
    for problem in contour::check(polygon, mm) {
        match problem {
            Problem::NotClosed => cx.error(
                "polygon-not-closed",
                path,
                line,
                format!("{what} does not end at its first point"),
            ),
            Problem::TooFewEdges(count) => cx.error(
                "polygon-too-few-edges",
                path,
                line,
                format!("{what} has {count} edges; polygons need at least three"),
            ),
            Problem::ZeroLengthEdges(count) => cx.warn(
                "polygon-zero-length-edge",
                path,
                line,
                format!("{what} has {count} zero-length edges; edge lengths should be above zero"),
            ),
            Problem::InconsistentArc {
                start_radius,
                end_radius,
            } => cx.warn(
                "arc-inconsistent",
                path,
                line,
                format!(
                    "{what} has an arc whose ends are {start_radius} and {end_radius} from its center"
                ),
            ),
            Problem::Degenerate => cx.error(
                "polygon-degenerate",
                path,
                line,
                format!("{what} encloses no area"),
            ),
            Problem::WrongOrientation => cx.error(
                "polygon-orientation",
                path,
                line,
                if polygon.hole {
                    "hole runs clockwise; holes must run counterclockwise".into()
                } else {
                    "island runs counterclockwise; islands must run clockwise".into()
                },
            ),
            Problem::SelfIntersection(at) => cx.error(
                "polygon-self-intersection",
                path,
                line,
                format!("{what} touches or crosses itself near ({}, {})", at.x, at.y),
            ),
        }
    }
}
