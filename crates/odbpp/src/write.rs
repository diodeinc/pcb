//! Writing ODB++ product models in millimetres: features files built record
//! by record, and the matrix, step and misc files around them.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};
use pcb_ir::geom::{Point, Polarity};

use crate::{Report, Severity};

/// A closed surface polygon: its vertices, the last joining back to the
/// first.
pub type Polygon = Vec<Point>;

/// Twice the signed area; positive runs counterclockwise.
fn signed_area(polygon: &[Point]) -> f64 {
    let closing = polygon.last().into_iter().chain(polygon);
    closing
        .zip(polygon)
        .map(|(a, b)| a.x * b.y - b.x * a.y)
        .sum()
}

/// A features file: its symbol table and its records, in paint order.
#[derive(Debug, Clone, Default)]
pub struct Features {
    symbols: Vec<String>,
    index: HashMap<String, usize>,
    records: String,
    count: usize,
}

impl Features {
    fn symbol(&mut self, name: &str) -> usize {
        if let Some(&index) = self.index.get(name) {
            return index;
        }
        self.symbols.push(name.to_string());
        self.index.insert(name.to_string(), self.symbols.len() - 1);
        self.symbols.len() - 1
    }

    /// A standard symbol stamped at `at`.
    pub fn pad(&mut self, at: Point, symbol: &str, polarity: Polarity) {
        let symbol = self.symbol(symbol);
        let p = polarity_code(polarity);
        let _ = writeln!(self.records, "P {} {} {symbol} {p} 0 0", mm(at.x), mm(at.y));
        self.count += 1;
    }

    /// A straight draw with a round or square standard symbol.
    pub fn line(&mut self, start: Point, end: Point, symbol: &str, polarity: Polarity) {
        let symbol = self.symbol(symbol);
        let p = polarity_code(polarity);
        let _ = writeln!(
            self.records,
            "L {} {} {} {} {symbol} {p} 0",
            mm(start.x),
            mm(start.y),
            mm(end.x),
            mm(end.y)
        );
        self.count += 1;
    }

    /// A circular arc draw.
    pub fn arc(
        &mut self,
        start: Point,
        end: Point,
        center: Point,
        clockwise: bool,
        symbol: &str,
        polarity: Polarity,
    ) {
        let symbol = self.symbol(symbol);
        let p = polarity_code(polarity);
        let _ = writeln!(
            self.records,
            "A {} {} {} {} {} {} {symbol} {p} 0 {}",
            mm(start.x),
            mm(start.y),
            mm(end.x),
            mm(end.y),
            mm(center.x),
            mm(center.y),
            yes(clockwise)
        );
        self.count += 1;
    }

    /// A surface of islands and holes, given in containment order: each
    /// hole after the island that holds it. Orientation is fixed here:
    /// islands run clockwise and holes counterclockwise.
    pub fn surface(&mut self, polygons: &[(Polygon, bool)], polarity: Polarity) {
        let _ = writeln!(self.records, "S {} 0", polarity_code(polarity));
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
        self.count += 1;
    }

    /// The file's text.
    pub fn text(&self) -> String {
        let mut out = format!("UNITS=MM\nF {}\n#\n#Feature symbol names\n#\n", self.count);
        for (index, name) in self.symbols.iter().enumerate() {
            let _ = writeln!(out, "${index} {name}");
        }
        out.push_str("#\n#Layer features\n#\n");
        out.push_str(&self.records);
        out
    }
}

/// What a matrix layer images, as its `TYPE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerType {
    Signal,
    SolderMask,
    SolderPaste,
    SilkScreen,
    Drill,
}

impl LayerType {
    fn name(self) -> &'static str {
        match self {
            Self::Signal => "SIGNAL",
            Self::SolderMask => "SOLDER_MASK",
            Self::SolderPaste => "SOLDER_PASTE",
            Self::SilkScreen => "SILK_SCREEN",
            Self::Drill => "DRILL",
        }
    }
}

/// One drill tool, for a drill layer's `tools` file.
#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub plated: bool,
    pub via: bool,
    /// Finished hole diameter in millimetres.
    pub diameter: f64,
}

/// A matrix layer and its features in the one step.
#[derive(Debug, Clone)]
pub struct Layer {
    pub name: String,
    pub kind: LayerType,
    /// The copper layers a drill layer runs between, top first.
    pub span: Option<(String, String)>,
    pub features: Features,
    pub tools: Vec<Tool>,
}

/// A product model with one step, in matrix row order top to bottom.
#[derive(Debug, Clone)]
pub struct Model {
    pub name: String,
    pub step: String,
    /// The step's profile: one island, with any holes.
    pub profile: Vec<(Polygon, bool)>,
    pub layers: Vec<Layer>,
    /// The application that wrote the model, for `misc/info`.
    pub source: String,
    /// When it was written, `yyyymmdd.hhmmss`.
    pub date: String,
}

impl Model {
    /// Every file of the model, by path below its root directory.
    fn files(&self) -> Vec<(String, Vec<u8>)> {
        let step = legal_name(&self.step);
        let mut files = vec![
            ("matrix/matrix".to_string(), self.matrix()),
            (
                "misc/info".to_string(),
                format!(
                    "UNITS=MM\nPRODUCT_MODEL_NAME={0}\nJOB_NAME={0}\nODB_VERSION_MAJOR=8\nODB_VERSION_MINOR=1\nODB_SOURCE={1}\nCREATION_DATE={2}\nSAVE_DATE={2}\nSAVE_APP={1}\n",
                    legal_name(&self.name),
                    self.source,
                    self.date
                ),
            ),
            // Text is drawn as strokes, so the font needs no characters.
            (
                "fonts/standard".to_string(),
                "XSIZE 0.302\nYSIZE 0.302\nOFFSET 0\n".to_string(),
            ),
            (
                format!("steps/{step}/stephdr"),
                "UNITS=MM\nX_DATUM=0\nY_DATUM=0\nX_ORIGIN=0\nY_ORIGIN=0\n".to_string(),
            ),
        ];
        let mut profile = Features::default();
        profile.surface(&self.profile, Polarity::Dark);
        files.push((format!("steps/{step}/profile"), profile.text()));
        for layer in &self.layers {
            let dir = format!("steps/{step}/layers/{}", legal_name(&layer.name));
            files.push((format!("{dir}/features"), layer.features.text()));
            if layer.kind == LayerType::Drill {
                files.push((format!("{dir}/tools"), tools_text(&layer.tools)));
            }
        }
        files
            .into_iter()
            .map(|(path, text)| (path, text.into_bytes()))
            .collect()
    }

    fn matrix(&self) -> String {
        let mut out = format!(
            "STEP {{\nCOL=1\nNAME={}\n}}\n",
            legal_name(&self.step).to_ascii_uppercase()
        );
        for (row, layer) in self.layers.iter().enumerate() {
            let _ = write!(
                out,
                "LAYER {{\nROW={}\nCONTEXT=BOARD\nTYPE={}\nNAME={}\nPOLARITY=POSITIVE\n",
                row + 1,
                layer.kind.name(),
                legal_name(&layer.name).to_ascii_uppercase()
            );
            if let Some((start, end)) = &layer.span {
                let _ = write!(
                    out,
                    "START_NAME={}\nEND_NAME={}\n",
                    legal_name(start).to_ascii_uppercase(),
                    legal_name(end).to_ascii_uppercase()
                );
            }
            out.push_str("}\n");
        }
        out
    }

    /// Write the model to `path`: a gzip tar archive under a root directory
    /// named after the model when the path ends in `.tgz`, as other writers
    /// deliver ODB++, and a directory otherwise. Writes nothing when the
    /// validator finds errors in the files, and returns its report.
    pub fn write(&self, path: &Path) -> Result<Report> {
        let root = legal_name(&self.name);
        let files: Vec<(String, Vec<u8>)> = self
            .files()
            .into_iter()
            .map(|(name, data)| (format!("{root}/{name}"), data))
            .collect();
        let report = crate::validate(&crate::Job::from_files(&root, files.clone())[0]);
        let errors: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| format!("{} {}: {}", d.code, d.path, d.message))
            .collect();
        if !errors.is_empty() {
            bail!(
                "refusing to write an invalid ODB++ product model ({} errors):\n{}",
                errors.len(),
                errors.join("\n")
            );
        }
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("tgz"))
        {
            let file = std::fs::File::create(path)
                .with_context(|| format!("failed to create {}", path.display()))?;
            let gzip = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut tar = tar::Builder::new(gzip);
            for (name, data) in &files {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, name, data.as_slice())?;
            }
            tar.into_inner()?.finish()?.flush()?;
        } else {
            for (name, data) in &files {
                let target = path.join(&name[root.len() + 1..]);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&target, data)
                    .with_context(|| format!("failed to write {}", target.display()))?;
            }
        }
        Ok(report)
    }
}

fn tools_text(tools: &[Tool]) -> String {
    let mut out = "UNITS=MM\nTHICKNESS=0\nUSER_PARAMS=\n".to_string();
    for (num, tool) in tools.iter().enumerate() {
        let kind = match (tool.plated, tool.via) {
            (_, true) => "VIA",
            (true, false) => "PLATED",
            (false, false) => "NON_PLATED",
        };
        // Tool sizes are in microns whatever the file's units.
        let size = um(tool.diameter);
        let _ = write!(
            out,
            "TOOLS {{\nNUM={}\nTYPE={kind}\nTYPE2=STANDARD\nMIN_TOL=0\nMAX_TOL=0\nBIT=\nFINISH_SIZE={size}\nDRILL_SIZE={size}\n}}\n",
            num + 1
        );
    }
    out
}

/// A legal entity name: lower case, with anything outside `a-z 0-9 - _ . +`
/// replaced by `_`.
pub fn legal_name(name: &str) -> String {
    let mut out: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '-' | '_' | '.' | '+' => c,
            _ => '_',
        })
        .collect();
    while out.starts_with(['.', '-', '+']) {
        out.remove(0);
    }
    while out.ends_with('.') {
        out.pop();
    }
    out.truncate(64);
    if out.is_empty() {
        "unnamed".into()
    } else {
        out
    }
}

fn polarity_code(polarity: Polarity) -> char {
    match polarity {
        Polarity::Dark => 'P',
        Polarity::Clear => 'N',
    }
}

fn yes(value: bool) -> char {
    if value { 'Y' } else { 'N' }
}

/// Millimetres to the nanometre, without trailing zeros.
pub(crate) fn mm(value: f64) -> String {
    trim(format!("{:.6}", value))
}

/// Millimetres as microns to the nanometre, the unit of symbol sizes in
/// millimetre files.
pub fn um(value: f64) -> String {
    trim(format!("{:.3}", value * 1000.0))
}

fn trim(mut text: String) -> String {
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if text == "-0" { "0".into() } else { text }
}
