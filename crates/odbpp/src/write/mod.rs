//! Writing ODB++ product models in millimetres: the matrix of layers, the
//! steps that image them, and the misc files around them.

mod eda;
mod features;
mod metadata;
mod netlist;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};
use pcb_ir::geom::{Point, Polarity};

pub use eda::{Eda, Fid, FidKind, Net, PlaneCutout, PlaneFill, Subnet, SubnetKind};
pub use features::{Attr, Drill, DrillType2, FeatureKind, Features, Polygon};
pub use metadata::{Impedance, Metadata, MetadataNode, StepMetadata, UserAttr};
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
    /// A drill layer of the `BACKDRILL` subtype, which removes plating.
    Backdrill,
    Rout,
    Document,
    Dielectric(Dielectric),
}

/// The material of a dielectric layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dielectric {
    None,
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
            Self::Drill | Self::Backdrill => "DRILL",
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
    /// The material name of a dielectric layer, written as `DIELECTRIC_NAME`.
    pub dielectric_name: Option<String>,
    /// The copper layers a drill or rout layer runs between, top first.
    pub span: Option<(String, String)>,
    /// The layer's `attrlist`, such as `.copper_weight`, as written values.
    pub attrs: Vec<(String, String)>,
}

/// A step: a board or panel, imaging every matrix layer within its profile.
#[derive(Debug, Clone, Default)]
pub struct Step {
    pub name: String,
    /// The step's datum point (`X_DATUM`, `Y_DATUM`), used for step and repeat.
    pub datum: Point,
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
    /// The step's `impedance.xml` descriptors.
    pub impedances: Vec<Impedance>,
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
    /// Product and step fabrication metadata, written as `misc/metadata.xml`.
    pub metadata: Metadata,
    /// User-defined attributes declared in `misc/userattr`.
    pub user_attrs: Vec<UserAttr>,
    /// The application that wrote the model, for `misc/info`.
    pub source: String,
    /// When it was written, `yyyymmdd.hhmmss`.
    pub date: String,
}

impl Model {
    /// Every file of the model, by path below its root directory.
    fn files(&self) -> Vec<(String, String)> {
        let names = unique_legal_names(self.layers.iter().map(|l| l.name.as_str()));
        let step_names = unique_legal_names(self.steps.iter().map(|s| s.name.as_str()));
        let step_name_of = |step: &str| {
            self.steps
                .iter()
                .position(|s| s.name == step)
                .map_or_else(|| legal_name(step), |col| step_names[col].clone())
        };
        let layer_ids: HashMap<usize, u32> = self
            .steps
            .iter()
            .filter_map(|s| s.netlist.as_ref())
            .flat_map(|nl| nl.nets.iter().flat_map(|n| &n.points))
            .filter_map(|p| match p.side {
                Side::Inner(row) => Some((row, row as u32 + 1)),
                _ => None,
            })
            .collect();
        let mut files = vec![
            (
                "matrix/matrix".into(),
                self.matrix(&names, &step_names, &layer_ids),
            ),
            (
                "misc/info".into(),
                format!(
                    "UNITS=MM\nPRODUCT_MODEL_NAME={0}\nJOB_NAME={0}\nODB_VERSION_MAJOR=8\nODB_VERSION_MINOR=1\nODB_SOURCE={1}\nCREATION_DATE={2}\nSAVE_DATE={2}\nSAVE_APP={1}\n",
                    legal_name(&self.name),
                    self.source,
                    self.date
                ),
            ),
            // Text is drawn as strokes, so the font needs no characters.
            (
                "fonts/standard".into(),
                "XSIZE 0.302\nYSIZE 0.302\nOFFSET 0\n".into(),
            ),
        ];
        if !self.attrs.is_empty() {
            files.push(("misc/attrlist".into(), attrlist(&self.attrs)));
        }
        if !self.metadata.is_empty() {
            files.push((
                "misc/metadata.xml".into(),
                self.metadata.to_xml(step_name_of),
            ));
        }
        if !self.user_attrs.is_empty() {
            files.push((
                "misc/userattr".into(),
                metadata::userattr_text(&self.user_attrs),
            ));
        }
        let empty = Features::default();
        for (step, step_name) in self.steps.iter().zip(&step_names) {
            let dir = format!("steps/{step_name}");
            files.push((format!("{dir}/stephdr"), stephdr(step, &step_name_of)));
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
                if matches!(layer.kind, LayerType::Drill | LayerType::Backdrill) {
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
            if !step.impedances.is_empty() {
                let layer_name = |layer: &str| {
                    self.layers
                        .iter()
                        .position(|l| l.name == layer)
                        .map_or_else(|| legal_name(layer), |row| names[row].clone())
                };
                files.push((
                    format!("{dir}/impedance.xml"),
                    metadata::impedance_xml(&step.impedances, layer_name),
                ));
            }
        }
        files
    }

    fn matrix(
        &self,
        names: &[String],
        step_names: &[String],
        layer_ids: &HashMap<usize, u32>,
    ) -> String {
        let name_of = |layer: &str| {
            self.layers
                .iter()
                .position(|l| l.name == layer)
                .map_or_else(|| legal_name(layer), |row| names[row].clone())
                .to_ascii_uppercase()
        };
        let mut out = String::new();
        for (col, step_name) in step_names.iter().enumerate() {
            let _ = write!(
                out,
                "STEP {{\nCOL={}\nNAME={}\n}}\n",
                col + 1,
                step_name.to_ascii_uppercase()
            );
        }
        for (row, (layer, name)) in self.layers.iter().zip(names).enumerate() {
            let context = if matches!(layer.kind, LayerType::Document) {
                "MISC"
            } else {
                "BOARD"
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
            if layer.kind == LayerType::Backdrill {
                out.push_str("ADD_TYPE=BACKDRILL\n");
            }
            if let LayerType::Dielectric(material) = layer.kind {
                match material {
                    Dielectric::None => {}
                    Dielectric::Core => out.push_str("DIELECTRIC_TYPE=CORE\n"),
                    Dielectric::Prepreg => out.push_str("DIELECTRIC_TYPE=PREPREG\n"),
                }
                if let Some(d) = layer.dielectric_name.as_deref().filter(|s| !s.is_empty()) {
                    let _ = writeln!(out, "DIELECTRIC_NAME={d}");
                }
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
        let files = self.files();
        let order: Vec<String> = files.iter().map(|(n, _)| n.clone()).collect();
        let job = crate::Job::from_files(
            &root,
            files
                .into_iter()
                .map(|(name, text)| (name, text.into_bytes())),
        )
        .pop()
        .unwrap();
        let is_tgz = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("tgz"));
        let (report, tgz) = if is_tgz {
            let (r, z) = pcb_ir::pool().install(|| {
                rayon::join(|| crate::validate(&job), || write_tgz(&root, &job, &order))
            });
            (r, Some(z?))
        } else {
            (crate::validate(&job), None)
        };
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
        if let Some(tgz) = tgz {
            std::fs::write(path, tgz)
                .with_context(|| format!("failed to write {}", path.display()))?;
        } else {
            // Files of an earlier export would survive and contradict this one.
            if std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some()) {
                bail!(
                    "{} is not empty; write the ODB++ product model to a new directory",
                    path.display()
                );
            }
            for entry in job.files() {
                let target = path.join(&entry.path);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&target, &entry.data)
                    .with_context(|| format!("failed to write {}", target.display()))?;
            }
        }
        Ok(report)
    }
}

fn write_tgz(root: &str, job: &crate::Job, order: &[String]) -> Result<Vec<u8>> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gzip);
    for path in order {
        let data = job.file(path).unwrap().data.as_slice();
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, format!("{root}/{path}"), data)?;
    }
    Ok(tar.into_inner()?.finish()?)
}

fn unique_legal_names<'a>(raw: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for item in raw {
        let base = legal_name(item);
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

fn stephdr(step: &Step, step_name_of: &dyn Fn(&str) -> String) -> String {
    let mut out = format!(
        "UNITS=MM\nX_DATUM={}\nY_DATUM={}\nX_ORIGIN=0\nY_ORIGIN=0\n",
        mm(step.datum.x),
        mm(step.datum.y)
    );
    for r in &step.repeats {
        let angle = r.angle.rem_euclid(360.0);
        let angle = if angle < 0.5e-6 || (360.0 - angle) < 0.5e-6 {
            0.0
        } else {
            angle
        };
        let _ = write!(
            out,
            "STEP-REPEAT {{\nNAME={}\nX={}\nY={}\nDX={}\nDY={}\nNX={}\nNY={}\nANGLE={}\nFLIP=NO\nMIRROR={}\n}}\n",
            step_name_of(&r.step).to_ascii_uppercase(),
            mm(r.at.x),
            mm(r.at.y),
            mm(r.dx),
            mm(r.dy),
            r.nx,
            r.ny,
            mm(angle),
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

fn tools_text(tools: &[features::Tool]) -> String {
    let mut out = "UNITS=MM\nTHICKNESS=0\nUSER_PARAMS=\n".to_string();
    for (num, tool) in tools.iter().enumerate() {
        let kind = match tool.drill {
            Drill::Plated => "PLATED",
            Drill::NonPlated => "NON_PLATED",
            Drill::Via => "VIA",
        };
        let kind2 = match tool.type2 {
            DrillType2::Standard => "STANDARD",
            DrillType2::PressFit => "PRESS_FIT",
            DrillType2::Laser => "LASER",
            DrillType2::Photo => "PHOTO",
        };
        // Sizes are in microns whatever the file's units. The source gives
        // only finished sizes, so the drill bit is left to the fabricator.
        let _ = write!(
            out,
            "TOOLS {{\nNUM={}\nTYPE={kind}\nTYPE2={kind2}\nMIN_TOL={}\nMAX_TOL={}\nBIT=\nFINISH_SIZE={}\n}}\n",
            num + 1,
            um(tool.tolerance.0),
            um(tool.tolerance.1),
            tool.size,
        );
    }
    out
}

/// A legal entity name: lower case, with anything outside `a-z 0-9 - _ . +`
/// replaced by `_`.
pub fn legal_name(name: &str) -> String {
    let clean: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if matches!(c, 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '+') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = clean
        .trim_start_matches(['.', '-', '+'])
        .trim_end_matches('.');
    let out = &trimmed[..trimmed.len().min(64)];
    if out.is_empty() { "unnamed" } else { out }.into()
}

/// A legal ODB++ net name: printable ASCII excluding space and `;`.
pub fn legal_net_name(name: &str) -> String {
    if name.is_empty() {
        return "unnamed".into();
    }
    name.chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != ';' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[derive(Clone, Copy)]
pub(crate) struct Mm(pub(crate) f64);

impl std::fmt::Display for Mm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scaled = (self.0 * 1_000_000.0).round_ties_even();
        if !scaled.is_finite() || scaled.abs() >= i64::MAX as f64 {
            return f.write_str(&trim(format!("{:.6}", self.0)));
        }
        let n = scaled as i64;
        let abs = n.unsigned_abs();
        if n < 0 {
            f.write_str("-")?;
        }
        write!(f, "{}", abs / 1_000_000)?;
        let mut frac = abs % 1_000_000;
        if frac > 0 {
            let (mut buf, mut end) = (*b".000000", 7);
            for i in (1..7).rev() {
                let d = (frac % 10) as u8;
                frac /= 10;
                if d == 0 && end == i + 1 {
                    end = i;
                }
                buf[i] = b'0' + d;
            }
            f.write_str(std::str::from_utf8(&buf[..end]).unwrap())?;
        }
        Ok(())
    }
}

/// Millimetres to the nanometre, without trailing zeros.
pub fn mm(value: f64) -> String {
    Mm(value).to_string()
}

/// Millimetres as microns to the nanometre, the unit of symbol sizes in
/// millimetre files.
pub fn um(value: f64) -> String {
    trim(format!("{:.3}", value * 1000.0))
}

fn trim(mut text: String) -> String {
    if text.contains('.') {
        text.truncate(text.trim_end_matches('0').trim_end_matches('.').len());
    }
    if text == "-0" { "0".into() } else { text }
}
