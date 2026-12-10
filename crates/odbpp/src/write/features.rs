//! Features files built record by record, with their symbol and attribute
//! tables.

use std::collections::HashMap;
use std::fmt::Write as _;

use pcb_ir::geom::{Point, Polarity};

use super::{mm, um};

/// A closed surface polygon: its vertices, the last joining back to the
/// first.
pub type Polygon = Vec<Point>;

/// An attribute assignment on a feature, by system attribute name such as
/// `.smd` or `.pad_usage`.
#[derive(Debug, Clone, PartialEq)]
pub struct Attr {
    pub name: &'static str,
    pub value: Value,
}

/// An attribute's value, as its type in the attribute's definition writes it.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// A BOOLEAN attribute that is set.
    Set,
    /// An OPTION attribute, by the index of its option.
    Option(usize),
    Integer(i64),
    Float(f64),
    Text(String),
}

impl Attr {
    pub fn set(name: &'static str) -> Self {
        Self {
            name,
            value: Value::Set,
        }
    }

    pub fn option(name: &'static str, index: usize) -> Self {
        Self {
            name,
            value: Value::Option(index),
        }
    }

    pub fn text(name: &'static str, text: impl Into<String>) -> Self {
        Self {
            name,
            value: Value::Text(text.into()),
        }
    }
}

/// What a drilled hole is, as its `.drill` attribute and tool `TYPE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Drill {
    Plated,
    NonPlated,
    Via,
}

/// Secondary tool type (`TYPE2` in `tools`): `Standard` for all holes,
/// `PressFit` for plated holes, `Laser` or `Photo` for vias.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DrillType2 {
    #[default]
    Standard,
    PressFit,
    Laser,
    Photo,
}

/// What a recorded feature is, so EDA assembly can classify features written
/// into a layer's `features` file without re-parsing it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FeatureKind {
    Pad { at: Point, polarity: Polarity },
    Line { polarity: Polarity },
    Arc { polarity: Polarity },
    Surface { center: Point, polarity: Polarity },
    Hole { at: Point, drill: Drill },
}

/// A features file: its symbol and attribute tables and its records, in
/// paint order. Each record method returns the record's index, by which the
/// step's EDA data refers to it.
#[derive(Debug, Clone, Default)]
pub struct Features {
    symbols: Table,
    attr_names: Table,
    attr_texts: Table,
    records: String,
    count: usize,
    kinds: Vec<FeatureKind>,
    /// The drill tools of the holes written, in first use.
    pub(super) tools: Vec<(Drill, DrillType2, String)>,
}

/// Names indexed in first use.
#[derive(Debug, Clone, Default)]
struct Table {
    names: Vec<String>,
    index: HashMap<String, usize>,
}

impl Table {
    fn get(&mut self, name: &str) -> usize {
        if let Some(&index) = self.index.get(name) {
            return index;
        }
        self.names.push(name.to_string());
        self.index.insert(name.to_string(), self.names.len() - 1);
        self.names.len() - 1
    }

    fn write(&self, out: &mut String, title: &str, sigil: char) {
        if self.names.is_empty() {
            return;
        }
        let _ = writeln!(out, "#\n#{title}\n#");
        for (index, name) in self.names.iter().enumerate() {
            let _ = writeln!(out, "{sigil}{index} {name}");
        }
    }
}

impl Features {
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The number of records so far, and so the index of the next.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Each recorded feature's kind, indexed identically to `FID` feature
    /// numbers.
    pub fn kinds(&self) -> &[FeatureKind] {
        &self.kinds
    }

    /// End the record begun in `records` with its attributes, and count it.
    fn finish(&mut self, attrs: &[Attr], kind: FeatureKind) -> usize {
        if !attrs.is_empty() {
            self.records.push_str(" ;");
            for (i, attr) in attrs.iter().enumerate() {
                let name = self.attr_names.get(attr.name);
                let sep = if i == 0 { "" } else { "," };
                let _ = match &attr.value {
                    Value::Set => write!(self.records, "{sep}{name}"),
                    Value::Option(v) => write!(self.records, "{sep}{name}={v}"),
                    Value::Integer(v) => write!(self.records, "{sep}{name}={v}"),
                    Value::Float(v) => write!(self.records, "{sep}{name}={}", mm(*v)),
                    Value::Text(text) => {
                        let text = self.attr_texts.get(text);
                        write!(self.records, "{sep}{name}={text}")
                    }
                };
            }
        }
        self.records.push('\n');
        self.kinds.push(kind);
        self.count += 1;
        self.count - 1
    }

    /// A standard symbol stamped at `at`.
    pub fn pad(&mut self, at: Point, symbol: &str, polarity: Polarity, attrs: &[Attr]) -> usize {
        let symbol = self.symbols.get(symbol);
        let p = polarity_code(polarity);
        let _ = write!(self.records, "P {} {} {symbol} {p} 0 0", mm(at.x), mm(at.y));
        self.finish(attrs, FeatureKind::Pad { at, polarity })
    }

    /// A drilled hole of finished diameter `diameter`, or a slot when `end`
    /// differs from `start`, typed with the `.drill` attribute ahead of
    /// `attrs`.
    pub fn hole(
        &mut self,
        start: Point,
        end: Point,
        diameter: f64,
        drill: Drill,
        attrs: &[Attr],
    ) -> usize {
        self.hole_typed(start, end, diameter, drill, DrillType2::Standard, attrs)
    }

    /// Like [`Self::hole`], with a secondary drill tool type (`TYPE2`) and
    /// its matching `.plated_type` or `.via_type` feature attribute.
    pub fn hole_typed(
        &mut self,
        start: Point,
        end: Point,
        diameter: f64,
        drill: Drill,
        type2: DrillType2,
        attrs: &[Attr],
    ) -> usize {
        let size = um(diameter);
        let symbol = format!("r{size}");
        let tool = (drill, type2, size);
        if !self.tools.contains(&tool) {
            self.tools.push(tool);
        }
        // `.drill` options: plated, non_plated, via.
        // `.plated_type`: Standard, Press_fit. `.via_type`: Drilled, Laser, Photo.
        let mut all = Vec::with_capacity(attrs.len() + 2);
        all.push(Attr::option(".drill", drill as usize));
        match type2 {
            DrillType2::Standard => {}
            DrillType2::PressFit => all.push(Attr::option(".plated_type", 1)),
            DrillType2::Laser => all.push(Attr::option(".via_type", 1)),
            DrillType2::Photo => all.push(Attr::option(".via_type", 2)),
        }
        all.extend_from_slice(attrs);
        let index = if start == end {
            self.pad(start, &symbol, Polarity::Dark, &all)
        } else {
            self.line(start, end, &symbol, Polarity::Dark, &all)
        };
        self.kinds[index] = FeatureKind::Hole {
            at: Point::new((start.x + end.x) / 2.0, (start.y + end.y) / 2.0),
            drill,
        };
        index
    }

    /// A straight draw with a round or square standard symbol.
    pub fn line(
        &mut self,
        start: Point,
        end: Point,
        symbol: &str,
        polarity: Polarity,
        attrs: &[Attr],
    ) -> usize {
        let symbol = self.symbols.get(symbol);
        let p = polarity_code(polarity);
        let _ = write!(
            self.records,
            "L {} {} {} {} {symbol} {p} 0",
            mm(start.x),
            mm(start.y),
            mm(end.x),
            mm(end.y)
        );
        self.finish(attrs, FeatureKind::Line { polarity })
    }

    /// A circular arc draw.
    #[allow(clippy::too_many_arguments)]
    pub fn arc(
        &mut self,
        start: Point,
        end: Point,
        center: Point,
        clockwise: bool,
        symbol: &str,
        polarity: Polarity,
        attrs: &[Attr],
    ) -> usize {
        let symbol = self.symbols.get(symbol);
        let p = polarity_code(polarity);
        let _ = write!(
            self.records,
            "A {} {} {} {} {} {} {symbol} {p} 0 {}",
            mm(start.x),
            mm(start.y),
            mm(end.x),
            mm(end.y),
            mm(center.x),
            mm(center.y),
            if clockwise { 'Y' } else { 'N' }
        );
        self.finish(attrs, FeatureKind::Arc { polarity })
    }

    /// A surface of islands and holes, given in containment order: each
    /// hole after the island that holds it. Orientation is fixed here:
    /// islands run clockwise and holes counterclockwise.
    pub fn surface(
        &mut self,
        polygons: &[(Polygon, bool)],
        polarity: Polarity,
        attrs: &[Attr],
    ) -> usize {
        let _ = write!(self.records, "S {} 0", polarity_code(polarity));
        let center = surface_center(polygons);
        let index = self.finish(attrs, FeatureKind::Surface { center, polarity });
        for (polygon, hole) in polygons {
            let Some(start) = polygon.first() else {
                continue;
            };
            let kind = if *hole { 'H' } else { 'I' };
            let _ = writeln!(self.records, "OB {} {} {kind}", mm(start.x), mm(start.y));
            let rest = polygon[1..].iter().chain([start]);
            let rest: Vec<_> = if (signed_area(polygon) > 0.0) == *hole {
                rest.collect()
            } else {
                // The reverse outline from the same start.
                polygon[1..].iter().rev().chain([start]).collect()
            };
            for to in rest {
                let _ = writeln!(self.records, "OS {} {}", mm(to.x), mm(to.y));
            }
            self.records.push_str("OE\n");
        }
        self.records.push_str("SE\n");
        index
    }

    /// The file's text.
    pub fn text(&self) -> String {
        let mut out = format!("UNITS=MM\nF {}\n", self.count);
        self.symbols.write(&mut out, "Feature symbol names", '$');
        self.attr_names
            .write(&mut out, "Feature attribute names", '@');
        self.attr_texts
            .write(&mut out, "Feature attribute text strings", '&');
        out.push_str("#\n#Layer features\n#\n");
        out.push_str(&self.records);
        out
    }
}

/// Twice the signed area; positive runs counterclockwise.
fn signed_area(polygon: &[Point]) -> f64 {
    let closing = polygon.last().into_iter().chain(polygon);
    closing
        .zip(polygon)
        .map(|(a, b)| a.x * b.y - b.x * a.y)
        .sum()
}

fn surface_center(polygons: &[(Polygon, bool)]) -> Point {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (poly, hole) in polygons {
        if *hole {
            continue;
        }
        for p in poly {
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        }
    }
    if min_x.is_finite() {
        Point::new((min_x + max_x) / 2.0, (min_y + max_y) / 2.0)
    } else {
        Point::default()
    }
}

fn polarity_code(polarity: Polarity) -> char {
    match polarity {
        Polarity::Dark => 'P',
        Polarity::Clear => 'N',
    }
}
