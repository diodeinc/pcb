//! Features files built record by record, with their symbol and attribute
//! tables.

use std::collections::HashMap;
use std::fmt::Write as _;

use pcb_ir::geom::{Point, Polarity, Segment};

use super::{Mm, um};

/// A closed surface polygon: its vertices, the last joining back to the
/// first.
pub type Polygon = Vec<Point>;

/// An attribute assignment on a feature, by system attribute name such as
/// `.smd` or `.pad_usage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr {
    pub name: &'static str,
    value: AttrValue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttrValue {
    Set,
    Option(usize),
    Number(i64),
    Text(&'static str),
}

impl Attr {
    pub fn set(name: &'static str) -> Self {
        Self {
            name,
            value: AttrValue::Set,
        }
    }

    pub fn option(name: &'static str, index: usize) -> Self {
        Self {
            name,
            value: AttrValue::Option(index),
        }
    }

    /// A float or integer attribute, such as a length in microns.
    pub fn number(name: &'static str, value: i64) -> Self {
        Self {
            name,
            value: AttrValue::Number(value),
        }
    }

    pub fn text(name: &'static str, text: &'static str) -> Self {
        Self {
            name,
            value: AttrValue::Text(text),
        }
    }
}

/// One drill tool of a layer's `tools` file: its size in microns, and its
/// minus and plus tolerance in mm.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Tool {
    pub drill: Drill,
    pub type2: DrillType2,
    pub size: String,
    pub tolerance: (f64, f64),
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
    kinds: Vec<FeatureKind>,
    /// The drill tools of the holes written, in first use.
    pub(super) tools: Vec<Tool>,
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
        let id = self.names.len();
        self.names.push(name.to_string());
        self.index.insert(name.to_string(), id);
        id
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
        self.kinds.is_empty()
    }

    /// The number of records so far, and so the index of the next.
    pub fn len(&self) -> usize {
        self.kinds.len()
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
                let _ = match attr.value {
                    AttrValue::Set => write!(self.records, "{sep}{name}"),
                    AttrValue::Option(v) => write!(self.records, "{sep}{name}={v}"),
                    AttrValue::Number(v) => write!(self.records, "{sep}{name}={v}"),
                    AttrValue::Text(text) => {
                        let text = self.attr_texts.get(text);
                        write!(self.records, "{sep}{name}={text}")
                    }
                };
            }
        }
        self.records.push('\n');
        self.kinds.push(kind);
        self.kinds.len() - 1
    }

    /// A standard symbol stamped at `at`.
    pub fn pad(&mut self, at: Point, symbol: &str, polarity: Polarity, attrs: &[Attr]) -> usize {
        let symbol = self.symbols.get(symbol);
        let p = polarity_code(polarity);
        let _ = write!(self.records, "P {} {} {symbol} {p} 0 0", Mm(at.x), Mm(at.y));
        self.finish(attrs, FeatureKind::Pad { at, polarity })
    }

    /// A drilled hole of finished diameter `diameter`, or a slot when `end`
    /// differs from `start`, typed with `.drill`, its secondary tool type
    /// (`TYPE2` and matching `.plated_type`/`.via_type`), and `attrs`. The
    /// tool takes the minus and plus tolerance of the finished size in mm.
    /// A feature names its tool only by type and size, so holes sharing both
    /// share one tool, with the tightest tolerance on each side.
    pub fn hole(
        &mut self,
        start: Point,
        end: Point,
        diameter: f64,
        (drill, type2, (minus, plus)): (Drill, DrillType2, (f64, f64)),
        attrs: &[Attr],
    ) -> usize {
        let size = um(diameter);
        let symbol = format!("r{size}");
        match (self.tools.iter_mut()).find(|t| (t.drill, t.type2, &t.size) == (drill, type2, &size))
        {
            Some(tool) => {
                tool.tolerance = (tool.tolerance.0.min(minus), tool.tolerance.1.min(plus));
            }
            None => self.tools.push(Tool {
                drill,
                type2,
                size,
                tolerance: (minus, plus),
            }),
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
            Mm(start.x),
            Mm(start.y),
            Mm(end.x),
            Mm(end.y)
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
            Mm(start.x),
            Mm(start.y),
            Mm(end.x),
            Mm(end.y),
            Mm(center.x),
            Mm(center.y),
            if clockwise { 'Y' } else { 'N' }
        );
        self.finish(attrs, FeatureKind::Arc { polarity })
    }

    /// A line or circular arc drawn with `symbol`.
    pub fn segment(&mut self, seg: Segment, sym: &str, pol: Polarity, attrs: &[Attr]) {
        match seg {
            Segment::Line { start, end } => self.line(start, end, sym, pol, attrs),
            Segment::Arc(a) => self.arc(a.start, a.end, a.center, a.clockwise, sym, pol, attrs),
            Segment::Ellipse(_) => unreachable!("flattened curves are lines and circular arcs"),
        };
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
        let (mut min, mut max) = (
            Point::new(f64::INFINITY, f64::INFINITY),
            Point::new(f64::NEG_INFINITY, f64::NEG_INFINITY),
        );
        for p in polygons.iter().filter(|(_, h)| !*h).flat_map(|(p, _)| p) {
            min = Point::new(min.x.min(p.x), min.y.min(p.y));
            max = Point::new(max.x.max(p.x), max.y.max(p.y));
        }
        let center = if min.x.is_finite() {
            Point::new((min.x + max.x) / 2.0, (min.y + max.y) / 2.0)
        } else {
            Point::default()
        };
        let index = self.finish(attrs, FeatureKind::Surface { center, polarity });
        for (polygon, hole) in polygons {
            let Some(&start) = polygon.first() else {
                continue;
            };
            let kind = if *hole { 'H' } else { 'I' };
            let _ = writeln!(self.records, "OB {} {} {kind}", Mm(start.x), Mm(start.y));
            let mut emit = |p: &Point| {
                let _ = writeln!(self.records, "OS {} {}", Mm(p.x), Mm(p.y));
            };
            if (signed_area(polygon) > 0.0) == *hole {
                polygon[1..].iter().for_each(&mut emit);
            } else {
                polygon[1..].iter().rev().for_each(&mut emit);
            }
            let _ = writeln!(self.records, "OS {} {}\nOE", Mm(start.x), Mm(start.y));
        }
        self.records.push_str("SE\n");
        index
    }

    /// The file's text.
    pub fn text(&self) -> String {
        let mut out = String::with_capacity(self.records.len() + 256);
        let _ = write!(out, "UNITS=MM\nF {}\n", self.kinds.len());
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

fn polarity_code(polarity: Polarity) -> char {
    if polarity == Polarity::Dark { 'P' } else { 'N' }
}
