//! Features files: layer graphics, step and layer profiles, and user symbol
//! definitions.

use std::collections::HashMap;

use super::{AttributeTable, Cx};
use crate::contour::{self, Edge, P, Polygon, Problem};
use crate::symbol::{self, SymbolName};
use crate::text::{self, Line};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Layer,
    Symbol,
    /// One surface, one island, any number of holes.
    StepProfile,
    /// Surfaces only.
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
    /// Symbol table: index to (name, line).
    symbols: HashMap<usize, String>,
    attributes: AttributeTable,
    count: usize,
    declared: Option<(usize, usize)>,
    surface: Option<Surface>,
    /// Islands and holes of each finished surface.
    surfaces: Vec<(usize, usize, usize)>,
    other_features: usize,
    nonsymmetric_lines: Option<(usize, usize)>,
}

impl Reader<'_> {
    fn line(&mut self, cx: &mut Cx, line: Line) {
        let t = line.text;
        let n = line.number;
        if self.surface.is_some() {
            self.surface_line(cx, line);
            return;
        }
        if super::is_units(t) {
            return;
        }
        if let Some(id) = t.strip_prefix("ID=") {
            cx.id(self.path, n, id.trim());
            return;
        }
        if let Some(count) = t.strip_prefix("F ") {
            self.declared = text::index(count.trim()).map(|c| (c, n));
            return;
        }
        if let Some(rest) = t.strip_prefix('$') {
            self.symbol_entry(cx, n, rest);
            return;
        }
        if self.attributes.read(cx, self.path, n, t) {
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
            "T" => self.text(cx, n, t),
            "B" => {}
            "S" => {
                if let Some(polarity) = record.fields.get(1) {
                    self.polarity(cx, n, polarity);
                } else {
                    cx.error(
                        "record-fields",
                        self.path,
                        Some(n),
                        "surface record has no polarity".into(),
                    );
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
        if let Some(units) = parts.next()
            && !matches!(units, "I" | "M")
        {
            let message = format!("symbol units must be I or M, not `{units}`");
            cx.error("symbol-table", self.path, Some(n), message);
        }
        let defined = cx.job.file(&format!("symbols/{name}/features")).is_some();
        match symbol::classify(name) {
            SymbolName::Standard { .. } => {}
            SymbolName::MalformedStandard { prefix, .. } if defined => {
                // The symbol exists, so the name is a user symbol that
                // borrows a reserved prefix.
                let message = format!(
                    "user-defined symbol `{name}` starts with the reserved standard prefix `{prefix}`"
                );
                cx.warn("symbol-reserved-prefix", self.path, Some(n), message);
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
            }
        }
        if self.symbols.insert(index, name.to_string()).is_some() {
            let message = format!("symbol index {index} is defined twice");
            cx.error("symbol-table", self.path, Some(n), message);
        }
    }

    fn symbol_ref(&mut self, cx: &mut Cx, n: usize, token: &str) -> Option<String> {
        let found = text::index(token)
            .and_then(|i| self.symbols.get(&i))
            .cloned();
        if found.is_none() {
            let message = format!("symbol index `{token}` is not in the `$` table");
            cx.error("symbol-index", self.path, Some(n), message);
        }
        found
    }

    fn polarity(&mut self, cx: &mut Cx, n: usize, token: &str) {
        if !matches!(token, "P" | "N") {
            let message = format!("polarity must be P or N, not `{token}`");
            cx.error("record-fields", self.path, Some(n), message);
        }
    }

    fn fields(&mut self, cx: &mut Cx, n: usize, fields: &[&str], want: usize, what: &str) -> bool {
        if fields.len() < want {
            let message = format!("{what} record needs {want} fields, has {}", fields.len());
            cx.error("record-fields", self.path, Some(n), message);
            return false;
        }
        true
    }

    fn numbers(&mut self, cx: &mut Cx, n: usize, tokens: &[&str]) -> Option<Vec<f64>> {
        let mut out = Vec::with_capacity(tokens.len());
        for token in tokens {
            out.push(cx.number(self.path, n, "coordinate", token)?);
        }
        Some(out)
    }

    fn line_record(&mut self, cx: &mut Cx, n: usize, f: &[&str]) {
        if !self.fields(cx, n, f, 8, "line") {
            return;
        }
        self.numbers(cx, n, &f[1..5]);
        if let Some(name) = self.symbol_ref(cx, n, f[5])
            && !symbol::is_symmetric(&name)
        {
            self.nonsymmetric_lines.get_or_insert((n, 0)).1 += 1;
        }
        self.polarity(cx, n, f[6]);
    }

    fn pad(&mut self, cx: &mut Cx, n: usize, f: &[&str]) {
        if !self.fields(cx, n, f, 6, "pad") {
            return;
        }
        self.numbers(cx, n, &f[1..3]);
        // `-1 <symbol> <resize>` replaces the plain symbol index.
        let mut at = 4;
        if f[3] == "-1" {
            if !self.fields(cx, n, f, 8, "resized pad") {
                return;
            }
            self.symbol_ref(cx, n, f[4]);
            cx.number(self.path, n, "resize factor", f[5]);
            at = 6;
        } else {
            self.symbol_ref(cx, n, f[3]);
        }
        let (Some(polarity), Some(_dcode), Some(orient)) =
            (f.get(at), f.get(at + 1), f.get(at + 2))
        else {
            cx.error(
                "record-fields",
                self.path,
                Some(n),
                "pad record is missing polarity, dcode or orientation".into(),
            );
            return;
        };
        self.polarity(cx, n, polarity);
        self.orientation(cx, n, orient, f.get(at + 3).copied());
    }

    fn orientation(&mut self, cx: &mut Cx, n: usize, orient: &str, angle: Option<&str>) {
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

    fn arc(&mut self, cx: &mut Cx, n: usize, f: &[&str]) {
        if !self.fields(cx, n, f, 11, "arc") {
            return;
        }
        let points = self.numbers(cx, n, &f[1..7]);
        if let Some(name) = self.symbol_ref(cx, n, f[7])
            && !symbol::is_round(&name)
        {
            let message = format!("arcs must be drawn with a round symbol, not `{name}`");
            cx.error("arc-symbol", self.path, Some(n), message);
        }
        self.polarity(cx, n, f[8]);
        if !matches!(f[10], "Y" | "N") {
            let message = format!("arc direction must be Y or N, not `{}`", f[10]);
            cx.error("record-fields", self.path, Some(n), message);
        }
        if let Some(p) = points {
            let r0 = (p[0] - p[4]).hypot(p[1] - p[5]);
            let r1 = (p[2] - p[4]).hypot(p[3] - p[5]);
            if (r0 - r1).abs() > (0.001 / self.mm).max(r0.max(r1) * 1e-3) {
                let message = format!(
                    "start and end are {r0} and {r1} from the center; they should be on one circle"
                );
                cx.warn("arc-inconsistent", self.path, Some(n), message);
            }
        }
    }

    fn text(&mut self, cx: &mut Cx, n: usize, line: &str) {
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
        if !self.fields(cx, n, &f, 9, "text") {
            return;
        }
        self.numbers(cx, n, &f[1..3]);
        let font = f[3];
        if cx.job.file(&format!("fonts/{font}")).is_none() {
            let message = format!("font `{font}` has no fonts/{font} file");
            cx.error("font-missing", self.path, Some(n), message);
        }
        self.polarity(cx, n, f[4]);
        let version = text::record(after).fields.first().copied();
        if !matches!(version, Some("0" | "1")) {
            cx.error(
                "record-fields",
                self.path,
                Some(n),
                "text record must end with version 0 or 1".into(),
            );
        }
    }

    fn surface_line(&mut self, cx: &mut Cx, line: Line) {
        let n = line.number;
        let f: Vec<&str> = line.text.split_whitespace().collect();
        let surface = self.surface.as_mut().expect("inside a surface");
        let path = self.path;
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
        let path = self.path;
        let Some(first) = surface.polygons.first() else {
            cx.error(
                "surface-empty",
                path,
                Some(surface.line),
                "a surface must have at least one polygon".into(),
            );
            return;
        };
        if first.hole {
            cx.error(
                "surface-order",
                path,
                Some(first.line),
                "a surface must start with an island; holes follow the island that holds them"
                    .into(),
            );
        }
        let mut island = (first, None);
        for polygon in &surface.polygons[1..] {
            if !polygon.hole {
                island = (polygon, None);
            } else if !island.0.hole
                && !crate::contour::hole_inside(
                    island
                        .1
                        .get_or_insert_with(|| crate::contour::ring(island.0, self.mm)),
                    polygon,
                    self.mm,
                )
            {
                cx.error(
                    "surface-hole-outside",
                    path,
                    Some(polygon.line),
                    format!("hole is not inside the island at line {}", island.0.line),
                );
            }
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
            Mode::LayerProfile if self.other_features > 0 => cx.error(
                "profile-shape",
                path,
                None,
                "a layer profile holds only surface islands and holes".into(),
            ),
            _ => {}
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
            let start = point(cx, path, n, f, 1);
            *open = Some(Polygon {
                line: n,
                start: start.unwrap_or(P { x: 0.0, y: 0.0 }),
                hole,
                edges: Vec::new(),
            });
        }
        Some("OS") => {
            let to = point(cx, path, n, f, 1);
            match (open.as_mut(), to) {
                (Some(polygon), Some(to)) => polygon.edges.push(Edge::Line { to }),
                (None, _) => outside(cx, path, n),
                _ => {}
            }
        }
        Some("OC") => {
            let to = point(cx, path, n, f, 1);
            let center = point(cx, path, n, f, 3);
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

fn point(cx: &mut Cx, path: &str, n: usize, f: &[&str], at: usize) -> Option<P> {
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
        x: cx.number(path, n, "coordinate", x)?,
        y: cx.number(path, n, "coordinate", y)?,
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
