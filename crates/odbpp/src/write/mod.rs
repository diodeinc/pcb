//! Writing ODB++ product models in millimetres: the matrix of layers, the
//! steps that image them, and the misc files around them.

mod eda;
mod features;
mod netlist;

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};
use pcb_ir::geom::{Point, Polarity};

pub use eda::{Eda, Fid, FidKind, Net, PlaneCutout, PlaneFill, Subnet, SubnetKind};
pub use features::{Attr, Drill, FeatureKind, Features, Polygon, Value};
pub use netlist::{EndPoint, Exposure, NetPoint, Netlist, NetlistNet, Side};

use crate::{Report, Severity};

/// What a matrix layer is, as its `TYPE` and, for dielectrics, the kind of
/// material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerType {
    Signal,
    PowerGround,
    Mixed,
    SolderMask,
    SolderPaste,
    SilkScreen,
    Drill,
    Rout,
    Document,
    Dielectric(Dielectric),
}

/// The material of a dielectric layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dielectric {
    Core,
    Prepreg,
}

impl LayerType {
    fn name(self) -> &'static str {
        match self {
            Self::Signal => "SIGNAL",
            Self::PowerGround => "POWER_GROUND",
            Self::Mixed => "MIXED",
            Self::SolderMask => "SOLDER_MASK",
            Self::SolderPaste => "SOLDER_PASTE",
            Self::SilkScreen => "SILK_SCREEN",
            Self::Drill => "DRILL",
            Self::Rout => "ROUT",
            Self::Document => "DOCUMENT",
            Self::Dielectric(_) => "DIELECTRIC",
        }
    }
}

/// A row of the matrix: one layer of the product, top to bottom.
#[derive(Debug, Clone)]
pub struct Layer {
    pub name: String,
    pub kind: LayerType,
    /// The copper layers a drill or rout layer runs between, top first.
    pub span: Option<(String, String)>,
    /// The layer's `attrlist`, such as `.copper_weight`, as written values.
    pub attrs: Vec<(String, String)>,
}

/// A step: a board or panel, imaging every matrix layer within its profile.
#[derive(Debug, Clone, Default)]
pub struct Step {
    pub name: String,
    /// The step's profile: islands, each followed by its holes.
    pub profile: Vec<(Polygon, bool)>,
    /// The step's own features on each matrix layer, by row; rows past the
    /// end are empty.
    pub features: Vec<Features>,
    /// Other steps placed in this one.
    pub repeats: Vec<Repeat>,
    /// The step's `attrlist`, as written values.
    pub attrs: Vec<(String, String)>,
    /// The step's `eda/data` connectivity, when present.
    pub eda: Option<Eda>,
    /// The step's `netlists/cadnet/netlist`, when present.
    pub netlist: Option<Netlist>,
}

/// A grid of another step placed in a step, as a `STEP-REPEAT` record.
#[derive(Debug, Clone, PartialEq)]
pub struct Repeat {
    pub step: String,
    /// Where the first instance's datum lands.
    pub at: Point,
    pub dx: f64,
    pub dy: f64,
    pub nx: usize,
    pub ny: usize,
    /// Clockwise degrees.
    pub angle: f64,
    pub mirror: bool,
}

/// A product model: the matrix rows and the steps that image them.
#[derive(Debug, Clone)]
pub struct Model {
    pub name: String,
    pub layers: Vec<Layer>,
    /// Steps placed by others first, then the steps that place them.
    pub steps: Vec<Step>,
    /// The product model's `misc/attrlist`, as written values.
    pub attrs: Vec<(String, String)>,
    /// The application that wrote the model, for `misc/info`.
    pub source: String,
    /// When it was written, `yyyymmdd.hhmmss`.
    pub date: String,
}

impl Model {
    /// Every file of the model, by path below its root directory.
    fn files(&self) -> Vec<(String, String)> {
        let names = self.layer_names();
        let mut inner_rows = BTreeSet::new();
        for step in &self.steps {
            if let Some(netlist) = &step.netlist {
                netlist.inner_rows(&mut inner_rows);
            }
        }
        let layer_ids: HashMap<usize, u32> = inner_rows
            .into_iter()
            .map(|row| (row, row as u32 + 1))
            .collect();
        let mut files = vec![
            ("matrix/matrix".to_string(), self.matrix(&names, &layer_ids)),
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
        ];
        if !self.attrs.is_empty() {
            files.push(("misc/attrlist".to_string(), attrlist(&self.attrs)));
        }
        let empty = Features::default();
        for step in &self.steps {
            let dir = format!("steps/{}", legal_name(&step.name));
            files.push((format!("{dir}/stephdr"), stephdr(step)));
            let mut profile = Features::default();
            profile.surface(&step.profile, Polarity::Dark, &[]);
            files.push((format!("{dir}/profile"), profile.text()));
            if !step.attrs.is_empty() {
                files.push((format!("{dir}/attrlist"), attrlist(&step.attrs)));
            }
            for (row, (layer, name)) in self.layers.iter().zip(&names).enumerate() {
                let layer_dir = format!("{dir}/layers/{name}");
                let features = step.features.get(row).unwrap_or(&empty);
                files.push((format!("{layer_dir}/features"), features.text()));
                if matches!(layer.kind, LayerType::Drill) {
                    files.push((format!("{layer_dir}/tools"), tools_text(&features.tools)));
                }
                if !layer.attrs.is_empty() {
                    files.push((format!("{layer_dir}/attrlist"), attrlist(&layer.attrs)));
                }
            }
            if let Some(eda) = &step.eda {
                files.push((format!("{dir}/eda/data"), eda.text(&names, &self.source)));
            }
            if let Some(netlist) = &step.netlist {
                files.push((
                    format!("{dir}/netlists/cadnet/netlist"),
                    netlist.text(&layer_ids),
                ));
            }
        }
        files
    }

    /// Each layer's entity name: legal, and unique where legalizing would
    /// merge two.
    fn layer_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for layer in &self.layers {
            let base = legal_name(&layer.name);
            let mut name = base.clone();
            for n in 2.. {
                if !names.contains(&name) {
                    break;
                }
                name = format!("{}_{n}", &base[..base.len().min(60)]);
            }
            names.push(name);
        }
        names
    }

    fn matrix(&self, names: &[String], layer_ids: &HashMap<usize, u32>) -> String {
        let name_of = |layer: &str| {
            let row = self.layers.iter().position(|l| l.name == layer);
            row.map_or_else(|| legal_name(layer), |row| names[row].clone())
                .to_ascii_uppercase()
        };
        let mut out = String::new();
        for (col, step) in self.steps.iter().enumerate() {
            let _ = write!(
                out,
                "STEP {{\nCOL={}\nNAME={}\n}}\n",
                col + 1,
                legal_name(&step.name).to_ascii_uppercase()
            );
        }
        for (row, (layer, name)) in self.layers.iter().zip(names).enumerate() {
            let context = match layer.kind {
                LayerType::Document => "MISC",
                _ => "BOARD",
            };
            let _ = write!(
                out,
                "LAYER {{\nROW={}\nCONTEXT={context}\nTYPE={}\nNAME={}\nPOLARITY=POSITIVE\n",
                row + 1,
                layer.kind.name(),
                name.to_ascii_uppercase()
            );
            if let Some(&uid) = layer_ids.get(&row) {
                let _ = writeln!(out, "ID={uid}");
            }
            if let LayerType::Dielectric(material) = layer.kind {
                let material = match material {
                    Dielectric::Core => "CORE",
                    Dielectric::Prepreg => "PREPREG",
                };
                let _ = writeln!(out, "DIELECTRIC_TYPE={material}");
            }
            if let Some((start, end)) = &layer.span {
                let _ = write!(
                    out,
                    "START_NAME={}\nEND_NAME={}\n",
                    name_of(start),
                    name_of(end)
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
            .map(|(name, text)| (format!("{root}/{name}"), text.into_bytes()))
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

fn stephdr(step: &Step) -> String {
    let mut out = "UNITS=MM\nX_DATUM=0\nY_DATUM=0\nX_ORIGIN=0\nY_ORIGIN=0\n".to_string();
    for r in &step.repeats {
        let _ = write!(
            out,
            "STEP-REPEAT {{\nNAME={}\nX={}\nY={}\nDX={}\nDY={}\nNX={}\nNY={}\nANGLE={}\nFLIP=NO\nMIRROR={}\n}}\n",
            legal_name(&r.step).to_ascii_uppercase(),
            mm(r.at.x),
            mm(r.at.y),
            mm(r.dx),
            mm(r.dy),
            r.nx,
            r.ny,
            mm(r.angle),
            if r.mirror { "YES" } else { "NO" }
        );
    }
    out
}

fn attrlist(attrs: &[(String, String)]) -> String {
    let mut out = "UNITS=MM\n".to_string();
    for (name, value) in attrs {
        let _ = writeln!(out, "{name}={value}");
    }
    out
}

fn tools_text(tools: &[(Drill, String)]) -> String {
    let mut out = "UNITS=MM\nTHICKNESS=0\nUSER_PARAMS=\n".to_string();
    for (num, (drill, size)) in tools.iter().enumerate() {
        let kind = match drill {
            Drill::Plated => "PLATED",
            Drill::NonPlated => "NON_PLATED",
            Drill::Via => "VIA",
        };
        // Sizes are in microns whatever the file's units. The source gives
        // only finished sizes, so the drill bit is left to the fabricator.
        let _ = write!(
            out,
            "TOOLS {{\nNUM={}\nTYPE={kind}\nTYPE2=STANDARD\nMIN_TOL=0\nMAX_TOL=0\nBIT=\nFINISH_SIZE={size}\n}}\n",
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

/// A legal ODB++ net name: printable ASCII excluding space and `;`.
pub fn legal_net_name(name: &str) -> String {
    let out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != ';' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        "unnamed".into()
    } else {
        out
    }
}

/// Millimetres to the nanometre, without trailing zeros.
pub(crate) fn mm(value: f64) -> String {
    trim(format!("{:.6}", value))
}

/// Millimetres as microns to the nanometre, the unit of symbol sizes in
/// millimetre files.
pub(crate) fn um(value: f64) -> String {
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
