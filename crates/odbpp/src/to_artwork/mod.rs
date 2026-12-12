//! ODB++ layers as pcb-ir artwork, for rendering: the reverse of
//! [`crate::from_artwork`].
//!
//! A step draws its nested steps first, each placed by its `STEP-REPEAT`
//! grid, then its own features, so every step becomes a block and every
//! grid a grid instance of it. Standard symbols flash as apertures where one
//! images them exactly and otherwise, like user symbols, place a block.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use anyhow::{Context, Result, bail};
use pcb_ir::dialects::artwork::{
    Aperture, ApertureShape, Document, Geometry, GridRepeat, Layer, Object, compose_layer_image,
};
use pcb_ir::dialects::{LayerRole, Side};
use pcb_ir::geom::{
    Affine2, BBox, ContourBuf, ContourSet, FillRule, Mirror, Paint, PathCmd, Point, Polarity,
    Resolution, StrokeStyle,
};

use crate::Job;
use crate::text;

mod standard;

pub use standard::{StandardImage, standard_image};

/// One row of the matrix, in the order rows run top to bottom.
#[derive(Debug, Clone)]
pub struct MatrixLayer {
    /// Lowercase, as on disk.
    pub name: String,
    pub context: String,
    pub kind: String,
    pub negative: bool,
    /// The copper rows a drill spans, `START_NAME` and `END_NAME`.
    pub span: Option<(String, String)>,
}

/// The steps and rows of a product model's matrix.
#[derive(Debug, Clone)]
pub struct Matrix {
    /// Lowercase.
    pub steps: Vec<String>,
    pub layers: Vec<MatrixLayer>,
}

impl Matrix {
    pub fn read(job: &Job) -> Result<Self> {
        // A failed decompression otherwise looks like an optional, empty layer.
        if let Some(problem) = job.load_problems.iter().find(|p| p.fatal) {
            bail!("cannot read {}: {}", problem.path, problem.message);
        }
        let matrix = text::structured(&file_text(job, "matrix/matrix")?);
        let field = |array: &text::Array, key| array.get(key).map(|f| f.value.to_ascii_lowercase());
        let steps = matrix
            .arrays("STEP")
            .filter_map(|step| field(step, "NAME"))
            .collect();
        let mut layers: Vec<(usize, MatrixLayer)> = matrix
            .arrays("LAYER")
            .filter_map(|layer| {
                let row = field(layer, "ROW").and_then(|row| text::index(&row))?;
                let span = field(layer, "START_NAME").zip(field(layer, "END_NAME"));
                Some((
                    row,
                    MatrixLayer {
                        name: field(layer, "NAME")?,
                        context: field(layer, "CONTEXT").unwrap_or_default(),
                        kind: field(layer, "TYPE").unwrap_or_default(),
                        negative: field(layer, "POLARITY").as_deref() == Some("negative"),
                        span: span.filter(|(from, to)| !from.is_empty() && !to.is_empty()),
                    },
                ))
            })
            .collect();
        layers.sort_by_key(|(row, _)| *row);
        Ok(Self {
            steps,
            layers: layers.into_iter().map(|(_, layer)| layer).collect(),
        })
    }

    /// The step no other step places, which images the whole product.
    pub fn root_step(&self, job: &Job) -> Result<String> {
        let default_scale = model_scale(job);
        let placed: HashSet<String> = self
            .steps
            .iter()
            .flat_map(|step| step_header(job, step, default_scale).1)
            .map(|repeat| repeat.step)
            .collect();
        let roots: Vec<&str> = self
            .steps
            .iter()
            .filter(|s| !placed.contains(s.as_str()))
            .map(String::as_str)
            .collect();
        match roots.as_slice() {
            [root] => Ok((*root).to_owned()),
            [] => bail!("every step of the matrix is placed by another"),
            _ => bail!(
                "the matrix has several top-level steps ({}); choose one",
                roots.join(", ")
            ),
        }
    }

    /// Counterpart of `layer` when a nested step is placed with `FLIP=YES`, or
    /// `None` for an NC row whose mirrored span has no row (nothing to image).
    fn mirror_layer<'a>(&'a self, layer: &'a str) -> Result<Option<&'a str>> {
        let board: Vec<&MatrixLayer> = self
            .layers
            .iter()
            .filter(|l| l.context == "board" && !matches!(l.kind.as_str(), "drill" | "rout"))
            .collect();
        let mut mirrored = layer;
        for (a, b) in board.iter().zip(board.iter().rev()) {
            if a.kind != b.kind || a.negative != b.negative {
                bail!("FLIP=YES requires a symmetrical board layer buildup");
            }
            if a.name == layer {
                mirrored = &b.name;
            }
        }
        // NC rows describe spans, not positions in the physical buildup. Pair
        // rows by ordinal within their span so even duplicate spans are bijective.
        if let Some(row) = self.layers.iter().find(|r| {
            r.name == layer && r.context == "board" && matches!(r.kind.as_str(), "drill" | "rout")
        }) && let Some((from, to)) = &row.span
        {
            let opposite = |name: &str| {
                board
                    .iter()
                    .position(|r| r.name == name)
                    .map(|i| &board[board.len() - 1 - i].name)
                    .context("unknown drill span endpoint")
            };
            let rows = |a: &'a String, b: &'a String| {
                self.layers.iter().filter(move |r| {
                    r.context == row.context
                        && r.kind == row.kind
                        && r.span
                            .as_ref()
                            .is_some_and(|(s, e)| (s == a && e == b) || (s == b && e == a))
                })
            };
            let i = rows(from, to)
                .position(|r| r.name == layer)
                .expect("row belongs to its span");
            let Some(row) = rows(opposite(from)?, opposite(to)?).nth(i) else {
                return Ok(None);
            };
            mirrored = &row.name;
        }
        Ok(Some(mirrored))
    }
}

/// Cap on total expanded nested-step placements for one layer read.
const MAX_REPEAT_PLACEMENTS: u64 = 100_000;

/// One `STEP-REPEAT` grid of a nested step.
#[derive(Debug, Clone)]
struct Repeat {
    step: String,
    at: Point,
    dx: f64,
    dy: f64,
    nx: u32,
    ny: u32,
    /// Clockwise degrees.
    angle: f64,
    flip: bool,
    mirror: bool,
}

/// The step's datum and the grids of the steps it places.
fn step_header(job: &Job, step: &str, default_scale: f64) -> (Point, Vec<Repeat>) {
    let Some(file) = job.file(&format!("steps/{step}/stephdr")) else {
        return (Point::ZERO, Vec::new());
    };
    let header = text::structured(&String::from_utf8_lossy(&file.data));
    // Coordinates follow the header's UNITS, else the product model's.
    let scale = scale_for(header.get("UNITS").map(|f| f.value.as_str()), default_scale);
    let num =
        |value: Option<&text::Field>| value.and_then(|f| text::number(&f.value)).unwrap_or(0.0);
    let datum = Point::new(
        num(header.get("X_DATUM")) * scale,
        num(header.get("Y_DATUM")) * scale,
    );
    let repeats = header
        .arrays("STEP-REPEAT")
        .filter_map(|r| {
            Some(Repeat {
                step: r.get("NAME")?.value.to_ascii_lowercase(),
                at: Point::new(num(r.get("X")) * scale, num(r.get("Y")) * scale),
                dx: num(r.get("DX")) * scale,
                dy: num(r.get("DY")) * scale,
                nx: num(r.get("NX")) as u32,
                ny: num(r.get("NY")) as u32,
                angle: num(r.get("ANGLE")),
                flip: r
                    .get("FLIP")
                    .is_some_and(|f| f.value.eq_ignore_ascii_case("YES")),
                mirror: r
                    .get("MIRROR")
                    .is_some_and(|f| f.value.eq_ignore_ascii_case("YES")),
            })
        })
        .collect();
    (datum, repeats)
}

/// Millimetres per coordinate unit for the product model (`misc/info`).
fn model_scale(job: &Job) -> f64 {
    job.file("misc/info")
        .and_then(|file| {
            text::structured(&String::from_utf8_lossy(&file.data))
                .get("UNITS")
                .map(|f| f.value.eq_ignore_ascii_case("MM"))
        })
        .map_or(25.4, |mm| if mm { 1.0 } else { 25.4 })
}

/// Millimetres per coordinate unit of a file whose `UNITS` directive is
/// `units`: inches unless the file or the product model says millimetres.
fn scale_for(units: Option<&str>, default_scale: f64) -> f64 {
    match units {
        Some(u) if u.eq_ignore_ascii_case("MM") => 1.0,
        Some(_) => 25.4,
        None => default_scale,
    }
}

fn file_text<'a>(job: &'a Job, path: &str) -> Result<Cow<'a, str>> {
    let file = job
        .file(path)
        .with_context(|| format!("the product model has no {path}"))?;
    Ok(String::from_utf8_lossy(&file.data))
}

/// What a symbol draws when a pad or line uses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Image {
    Aperture(u32),
    Block(u32),
    Empty,
}

/// What a line or arc sweeps when drawn with a symbol.
#[derive(Debug, Clone, Copy)]
enum Sweep {
    None,
    /// Round symbol diameter: lines and arcs are round-ended strokes.
    Round(f64),
    /// Rectangle width and height: lines are the convex hull of both ends.
    Rect(f64, f64),
}

/// A features file's symbol: its image, and what a line sweeping it draws.
#[derive(Debug, Clone, Copy)]
struct Symbol {
    image: Image,
    sweep: Sweep,
}

/// A font file: its character cell and each character's lines, in font units.
#[derive(Debug)]
struct Font {
    xsize: f64,
    ysize: f64,
    offset: f64,
    /// Lower left of the widest character, which a text's place names.
    origin: Point,
    /// Each line: start, end, clear, square ends.
    chars: HashMap<char, Vec<(Point, Point, bool, bool)>>,
}

impl Font {
    fn parse(text: &str) -> Option<Font> {
        let mut font = Font {
            xsize: 0.0,
            ysize: 0.0,
            offset: 0.0,
            origin: Point::new(0.0, 0.0),
            chars: HashMap::new(),
        };
        let mut current = None;
        for line in text::lines(text) {
            let mut f = line.text.split_ascii_whitespace();
            match f.next()? {
                "XSIZE" => font.xsize = text::number(f.next()?)?,
                "YSIZE" => font.ysize = text::number(f.next()?)?,
                "OFFSET" => font.offset = text::number(f.next()?)?,
                "CHAR" => current = line.text[4..].trim().chars().next(),
                "ECHAR" => current = None,
                "LINE" => {
                    let mut v = [0.0; 4];
                    for x in &mut v {
                        *x = text::number(f.next()?)?;
                    }
                    let (clear, square) = (f.next() == Some("N"), f.next() == Some("S"));
                    font.chars.entry(current?).or_default().push((
                        Point::new(v[0], v[1]),
                        Point::new(v[2], v[3]),
                        clear,
                        square,
                    ));
                }
                _ => return None,
            }
        }
        let extent = |lines: &[(Point, Point, bool, bool)]| {
            let points = || lines.iter().flat_map(|l| [l.0, l.1]);
            let min = points().fold(Point::new(f64::MAX, f64::MAX), |m, p| {
                Point::new(m.x.min(p.x), m.y.min(p.y))
            });
            (points().map(|p| p.x).fold(f64::MIN, f64::max) - min.x, min)
        };
        // The widest character is "usually an M or a W", and many others tie
        // with them in width, so ties go to M, then W, then the lowest code.
        let rank = |c: char| (c != 'M', c != 'W', c);
        let (_, widest) = font
            .chars
            .iter()
            .map(|(&c, lines)| (c, extent(lines)))
            .max_by(|(c, a), (d, b)| a.0.total_cmp(&b.0).then(rank(*d).cmp(&rank(*c))))?;
        font.origin = widest.1;
        (font.xsize > 0.0 && font.ysize > 0.0).then_some(font)
    }
}

/// Reads matrix layers of one product model directly into an artwork document,
/// sharing the parsed model units and symbol definitions across layers.
pub struct LayerReader<'a> {
    job: &'a Job,
    matrix: &'a Matrix,
    default_scale: f64,
    /// `(block_id, datum, expanded_placements)` per `(step, effective_layer)`.
    steps: HashMap<(String, String, bool), (u32, Point, u64)>,
    symbols: HashMap<(String, u64), Symbol>,
    /// Active step and symbol recursion stacks, kept separate to refuse cycles
    /// without colliding across namespaces.
    reading_steps: Vec<String>,
    reading_symbols: Vec<String>,
    fonts: HashMap<String, Rc<Font>>,
    /// Each image as a region, for sweeps and resizes it has no aperture for.
    regions: HashMap<Image, ContourSet>,
    resized: HashMap<(Image, u64), Image>,
}

impl<'a> LayerReader<'a> {
    pub fn new(job: &'a Job, matrix: &'a Matrix) -> Self {
        Self {
            job,
            matrix,
            default_scale: model_scale(job),
            steps: HashMap::new(),
            symbols: HashMap::new(),
            reading_steps: Vec::new(),
            reading_symbols: Vec::new(),
            fonts: HashMap::new(),
            regions: HashMap::new(),
            resized: HashMap::new(),
        }
    }

    /// Read one matrix layer into `doc` and return its top-level objects.
    pub fn read_layer(
        &mut self,
        doc: &mut Document,
        step: &str,
        layer: &MatrixLayer,
    ) -> Result<Vec<Object>> {
        let step = step.to_ascii_lowercase();
        if !self.matrix.steps.contains(&step) {
            bail!("the matrix has no step `{step}`");
        }
        self.reading_steps.clear();
        self.reading_steps.push(step.clone());
        let res = self.step(doc, &step, layer, false);
        self.reading_steps.pop();
        let (step_objects, _, _) = res?;
        if !layer.negative {
            return Ok(step_objects);
        }
        let profile = match self.layer_profile(&step, &layer.name, true)? {
            Some(region) => region.to_contours(),
            None => step_profile(self.job, &step)?,
        };
        let clearances = positive_objects(doc, step_objects)?;
        let fill = Paint::Fill {
            rule: FillRule::EvenOdd,
        };
        let mut objects = Vec::with_capacity(clearances.len() + 1);
        let path = doc.push_path(fill, profile);
        objects.push(Object::new(Polarity::Dark, Geometry::Region { path }));
        for mut object in clearances {
            object.polarity = Polarity::Clear;
            objects.push(object);
        }
        Ok(objects)
    }

    /// Explicit rigid-flex limits also inherit cutouts from the step (8.1, p.182).
    fn layer_profile(&self, step: &str, layer: &str, negative: bool) -> Result<Option<ContourSet>> {
        let path = format!("steps/{step}/layers/{layer}/profile");
        let Some(file) = self.job.file(&path) else {
            return Ok(None);
        };
        let region = |contours: &[ContourBuf]| {
            ContourSet::from_contours(contours, FillRule::EvenOdd, composition_resolution())
        };
        let outline = profile_contours(&String::from_utf8_lossy(&file.data), self.default_scale)
            .context(path)?;
        let outline = region(&outline)?;
        if !negative && self.job.file(&format!("steps/{step}/profile")).is_none() {
            return Ok(Some(outline));
        }
        Ok(Some(
            region(&step_profile(self.job, step)?)?.intersection(&outline)?,
        ))
    }

    /// The objects `step` images on `layer` (its nested steps' grids, then its
    /// own features), its datum, and its expanded placement count. `flipped`
    /// is the parity of `FLIP=YES` placements above `step`: a flipped step
    /// images the mirror of `layer`, and two flips cancel.
    fn step(
        &mut self,
        doc: &mut Document,
        step: &str,
        layer: &MatrixLayer,
        flipped: bool,
    ) -> Result<(Vec<Object>, Point, u64)> {
        let (datum, repeats) = step_header(self.job, step, self.default_scale);
        let mut objects = Vec::new();
        let mut placements: u64 = 0;
        for repeat in repeats {
            if repeat.nx == 0 || repeat.ny == 0 {
                continue;
            }
            if repeat.step == step || self.reading_steps.contains(&repeat.step) {
                bail!("step `{}` places itself", repeat.step);
            }
            if !self.matrix.steps.contains(&repeat.step) {
                bail!("step `{step}` repeats unknown step `{}`", repeat.step);
            }
            let (block, child_datum, child_placements) =
                self.step_block(doc, &repeat.step, layer, flipped ^ repeat.flip)?;
            let count = u64::from(repeat.nx).saturating_mul(u64::from(repeat.ny));
            placements = placements.saturating_add(count.saturating_mul(1 + child_placements));
            if placements > MAX_REPEAT_PLACEMENTS {
                bail!(
                    "step `{step}` expands to more than {MAX_REPEAT_PLACEMENTS} nested step placements"
                );
            }
            let transform = placement(repeat.at, repeat.angle, repeat.mirror ^ repeat.flip)
                .concat(Affine2::translation(-child_datum));
            objects.push(Object::new(
                Polarity::Dark,
                Geometry::GridInstance {
                    block,
                    transform,
                    repeat: GridRepeat {
                        x_count: repeat.nx,
                        y_count: repeat.ny,
                        x_step: Point::new(repeat.dx, 0.0),
                        y_step: Point::new(0.0, repeat.dy),
                    },
                },
            ));
        }
        let own = if flipped {
            self.matrix.mirror_layer(&layer.name)?
        } else {
            Some(layer.name.as_str())
        };
        if let Some(own) = own {
            let path = format!("steps/{step}/layers/{own}/features");
            if let Some(file) = self.job.file(&path) {
                let text = String::from_utf8_lossy(&file.data);
                self.features(doc, &path, &text, &mut objects)?;
            }
            // Clip in local coordinates once, before caching and repeating the block.
            if !layer.negative
                && let Some(profile) = self.layer_profile(step, own, false)?
            {
                let clipped = compose_objects(doc, objects)?.intersection(&profile)?;
                objects = region_object(doc, &clipped, Polarity::Dark)
                    .into_iter()
                    .collect();
            }
        }
        Ok((objects, datum, placements))
    }

    fn step_block(
        &mut self,
        doc: &mut Document,
        step: &str,
        layer: &MatrixLayer,
        flipped: bool,
    ) -> Result<(u32, Point, u64)> {
        let key = (step.to_owned(), layer.name.clone(), flipped);
        if let Some(&entry) = self.steps.get(&key) {
            return Ok(entry);
        }
        self.reading_steps.push(step.to_owned());
        let res = self.step(doc, step, layer, flipped);
        self.reading_steps.pop();
        let (objects, datum, placements) = res?;
        let block = push_block(doc, objects);
        let entry = (block, datum, placements);
        self.steps.insert(key, entry);
        Ok(entry)
    }

    /// Append the objects of one features file into `objects`.
    fn features(
        &mut self,
        doc: &mut Document,
        path: &str,
        text: &str,
        objects: &mut Vec<Object>,
    ) -> Result<()> {
        let mut scale = self.default_scale;
        let mut surface: Option<(Polarity, u32, BBox)> = None;
        let mut poly = PolyBuf::default();
        let mut table: HashMap<usize, Symbol> = HashMap::new();
        let mut warnings: BTreeSet<Cow<'static, str>> = BTreeSet::new();
        let mut fields = [""; 12];

        for line in text::lines(text) {
            let t = line.text;
            let bad = || {
                anyhow::anyhow!(
                    "failed to read {path}: line {}: malformed record `{t}`",
                    line.number
                )
            };
            if let Some(value) = t.strip_prefix("UNITS=").or_else(|| t.strip_prefix("U ")) {
                scale = scale_for(Some(value.trim()), self.default_scale);
                continue;
            }
            if let Some((polarity, contour_start, bbox)) = surface.as_mut() {
                if poly.line(t, scale, &mut warnings, bad, |cmds| {
                    *bbox = bbox.union(doc.arena.push_contour_cmds(cmds));
                })? {
                    let fill = Paint::Fill {
                        rule: FillRule::EvenOdd,
                    };
                    let path = doc.arena.finish_path(*contour_start, *bbox, fill);
                    objects.push(Object::new(*polarity, Geometry::Region { path }));
                    surface = None;
                }
                continue;
            }
            if t.starts_with(['@', '&']) || t.starts_with("ID=") {
                continue;
            }
            let f = split_fields(t, &mut fields);
            let Some(&kind) = f.first() else { continue };
            let num = |i: usize| f.get(i).and_then(|v| text::number(v)).ok_or_else(bad);
            let point = |i: usize| Ok::<_, anyhow::Error>(Point::new(num(i)?, num(i + 1)?));
            let index = |i: usize| f.get(i).and_then(|v| text::index(v)).ok_or_else(bad);
            let polarity = |i: usize| match f.get(i).copied() {
                Some("P") => Ok(Polarity::Dark),
                Some("N") => Ok(Polarity::Clear),
                _ => Err(bad()),
            };
            if let Some(idx) = kind.strip_prefix('$') {
                let idx = text::index(idx).ok_or_else(bad)?;
                let name = f.get(1).copied().ok_or_else(bad)?;
                let unit = match f.get(2).copied() {
                    Some("M") => 0.001,
                    Some("I") => 0.0254,
                    _ if scale == 1.0 => 0.001,
                    _ => 0.0254,
                };
                match self.symbol(doc, name, unit) {
                    Ok(symbol) => {
                        table.insert(idx, symbol);
                    }
                    Err(error) => {
                        table.remove(&idx);
                        warnings.insert(Cow::Owned(format!("symbol `{name}`: {error:#}")));
                    }
                }
                continue;
            }
            match kind {
                "F" => (),
                "T" => objects.extend(self.text(doc, path, t, scale, &mut warnings, bad)?),
                "B" => {
                    warnings.insert(Cow::Borrowed(
                        "barcode records are not drawn: the specification does not define their bars",
                    ));
                }
                "P" => {
                    // A resize is in thousandths of the layer's unit: mils or microns.
                    let (sym_idx, rest, resize) = match f.get(3).copied() {
                        Some("-1") => (index(4)?, 6, num(5)? * 0.001 * scale),
                        _ => (index(3)?, 4, 0.0),
                    };
                    let (angle, mirror, _) = orientation(f, rest + 2).ok_or_else(bad)?;
                    let (at, pol) = (point(1)?, polarity(rest)?);
                    let Some(&symbol) = table.get(&sym_idx) else {
                        warnings
                            .insert(Cow::Owned(format!("a pad uses undefined symbol {sym_idx}")));
                        continue;
                    };
                    let image = match resize {
                        0.0 => symbol.image,
                        delta => self.resize(doc, symbol.image, delta)?,
                    };
                    objects.extend(place(image, placement(at * scale, angle, mirror), pol));
                }
                "L" | "A" => {
                    let is_arc = kind == "A";
                    let (start, end) = (point(1)? * scale, point(3)? * scale);
                    let (center, sym_idx, pol) = if is_arc {
                        (
                            Some((point(5)? * scale, f.get(10).copied() == Some("Y"))),
                            index(7)?,
                            polarity(8)?,
                        )
                    } else {
                        (None, index(5)?, polarity(6)?)
                    };
                    let Some(&symbol) = table.get(&sym_idx) else {
                        warnings.insert(Cow::Owned(format!(
                            "a line uses undefined symbol {sym_idx}"
                        )));
                        continue;
                    };
                    match draw_line(doc, symbol, start, end, center, pol) {
                        Some(object) => objects.push(object),
                        None if !is_arc => {
                            objects.extend(self.swept(doc, symbol.image, start, end, pol)?)
                        }
                        None => {
                            warnings.insert(Cow::Borrowed(
                                "an arc drawn with a symbol other than a round one is not drawn: \
                                 the specification allows only round symbols for arcs",
                            ));
                        }
                    }
                }
                "S" => {
                    surface = Some((polarity(1)?, doc.arena.contours.len() as u32, BBox::empty()))
                }
                _ => return Err(bad()),
            }
        }
        if surface.is_some() {
            bail!("failed to read {path}: a surface is not closed by SE");
        }
        for warning in warnings {
            doc.warn(format!("{path}: {warning}"));
        }
        Ok(())
    }

    /// A text record drawn with its font's lines in the text's own frame,
    /// placed like a pad. The place is the lower left of the font's widest
    /// character, or of the text's own lines for version 0; each character
    /// advances by the x size; the lines are the width factor times 12 mil
    /// wide. `$$JOB`, `$$STEP` and `$$LAYER` read the record's own; the date
    /// and time variables stay as written.
    fn text(
        &mut self,
        doc: &mut Document,
        path: &str,
        t: &str,
        scale: f64,
        warnings: &mut BTreeSet<Cow<'static, str>>,
        bad: impl Fn() -> anyhow::Error,
    ) -> Result<Option<Object>> {
        let (head, rest) = t.split_once('\'').ok_or_else(&bad)?;
        let (string, tail) = rest.rsplit_once('\'').ok_or_else(&bad)?;
        let version0 = tail.split([';', ' ', '\t']).find(|v| !v.is_empty()) == Some("0");
        let mut string = string.to_owned();
        let job = self.job_name();
        let mut vars = vec![("JOB", job.as_str())];
        // `steps/<step>/layers/<layer>/features`; a symbol's text has neither.
        if let ["steps", step, "layers", layer, ..] = path.split('/').collect::<Vec<_>>()[..] {
            vars.extend([("STEP", step), ("LAYER", layer)]);
        }
        for (name, value) in vars {
            string = string.replace(&format!("$${name}"), value);
        }
        let f: Vec<&str> = head.split_ascii_whitespace().collect();
        let num = |i: usize| f.get(i).and_then(|v| text::number(v)).ok_or_else(&bad);
        let polarity = match f.get(4).copied() {
            Some("P") => Polarity::Dark,
            Some("N") => Polarity::Clear,
            _ => return Err(bad()),
        };
        let (angle, mirror, i) = orientation(&f, 5).ok_or_else(&bad)?;
        let (at, xsize, ysize, width) = (
            Point::new(num(1)?, num(2)?) * scale,
            num(i)?,
            num(i + 1)?,
            num(i + 2)? * 0.3048,
        );
        let font = self.font(f.get(3).copied().ok_or_else(&bad)?, warnings);
        let pen = |doc: &mut Document, shape, sweep| Symbol {
            image: Image::Aperture(doc.push_aperture(Aperture::solid(shape))),
            sweep,
        };
        let round = pen(
            doc,
            ApertureShape::Circle { diameter: width },
            Sweep::Round(width),
        );
        let square = pen(
            doc,
            ApertureShape::Rectangle {
                width,
                height: width,
            },
            Sweep::Rect(width, width),
        );
        // The record's x size spans the font's cell and its offset.
        let (sx, sy) = (xsize / (font.xsize + font.offset), ysize / font.ysize);
        let mut lines = Vec::new();
        for (n, ch) in string.chars().enumerate() {
            let Some(glyph) = font.chars.get(&ch) else {
                if !ch.is_whitespace() {
                    warnings.insert(Cow::Owned(format!("character `{ch}` is not in the font")));
                }
                continue;
            };
            let x0 = n as f64 * xsize;
            let local = |p: Point| {
                Point::new(x0 + (p.x - font.origin.x) * sx, (p.y - font.origin.y) * sy) * scale
            };
            lines.extend(
                glyph
                    .iter()
                    .map(|&(a, b, clear, sq)| (local(a), local(b), clear, sq)),
            );
        }
        let shift = match version0 {
            true => lines
                .iter()
                .flat_map(|l| [l.0, l.1])
                .fold(Point::new(f64::MAX, f64::MAX), |m, p| {
                    Point::new(m.x.min(p.x), m.y.min(p.y))
                }),
            false => Point::new(0.0, 0.0),
        };
        let mut glyphs = Vec::new();
        for (a, b, clear, sq) in lines {
            let pol = if clear {
                Polarity::Clear
            } else {
                Polarity::Dark
            };
            let pen = if sq { square } else { round };
            glyphs.extend(draw_line(doc, pen, a - shift, b - shift, None, pol));
        }
        if glyphs.is_empty() {
            return Ok(None);
        }
        let glyphs = positive_objects(doc, glyphs)?;
        let block = push_block(doc, glyphs);
        Ok(place(
            Image::Block(block),
            placement(at, angle, mirror),
            polarity,
        ))
    }

    /// The product model's name from `misc/info`, or its older `JOB_NAME`.
    fn job_name(&self) -> String {
        let Ok(info) = file_text(self.job, "misc/info") else {
            return String::new();
        };
        let info = text::structured(&info);
        ["PRODUCT_MODEL_NAME", "JOB_NAME"]
            .iter()
            .find_map(|key| info.get(key))
            .map_or_else(String::new, |field| field.value.clone())
    }

    /// The font `fonts/<name>`, or the standard font when the job's file has
    /// no characters, as KiCad's and our writer's files do.
    fn font(&mut self, name: &str, warnings: &mut BTreeSet<Cow<'static, str>>) -> Rc<Font> {
        let name = name.to_ascii_lowercase();
        if let Some(font) = self.fonts.get(&name) {
            return font.clone();
        }
        let parsed = self
            .job
            .file(&format!("fonts/{name}"))
            .and_then(|file| Font::parse(&String::from_utf8_lossy(&file.data)));
        let font = Rc::new(parsed.unwrap_or_else(|| {
            if name != "standard" {
                warnings.insert(Cow::Owned(format!(
                    "font `{name}` has no characters; its texts use the standard font"
                )));
            }
            Font::parse(include_str!("standard_font")).expect("the standard font parses")
        }));
        self.fonts.insert(name, font.clone());
        font
    }

    /// `image` as a region, once per image.
    fn region(&mut self, doc: &mut Document, image: Image) -> Result<ContourSet> {
        if let Some(region) = self.regions.get(&image) {
            return Ok(region.clone());
        }
        let objects = place(image, Affine2::IDENTITY, Polarity::Dark);
        let region = compose_objects(doc, objects.into_iter().collect())?;
        self.regions.insert(image, region.clone());
        Ok(region)
    }

    /// `image` grown by `delta` mm in size, or shrunk when it is negative. An
    /// aperture's dimensions change by `delta`, keeping its corners; any other
    /// image grows by half of it on every side.
    fn resize(&mut self, doc: &mut Document, image: Image, delta: f64) -> Result<Image> {
        if let Some(&resized) = self.resized.get(&(image, delta.to_bits())) {
            return Ok(resized);
        }
        // An annulus resizes as a region, so its hole stays inside it.
        let mut aperture = match image {
            Image::Aperture(id) if doc.apertures[id as usize].hole_diameter == 0.0 => {
                Some(doc.apertures[id as usize].clone())
            }
            _ => None,
        };
        let sized = aperture.as_mut().and_then(|a| match &mut a.shape {
            ApertureShape::Circle { diameter } => {
                *diameter += delta;
                Some(*diameter > 0.0)
            }
            ApertureShape::Rectangle { width, height }
            | ApertureShape::Obround { width, height }
            | ApertureShape::RoundRect { width, height, .. } => {
                (*width, *height) = (*width + delta, *height + delta);
                Some(*width > 0.0 && *height > 0.0)
            }
            _ => None,
        });
        let resized = match (sized, aperture) {
            (Some(true), Some(aperture)) => Image::Aperture(doc.push_aperture(aperture)),
            (Some(false), _) => Image::Empty,
            _ => {
                let region = self.region(doc, image)?;
                let region = if delta > 0.0 {
                    region.disk_dilate(delta / 2.0)?
                } else {
                    region.disk_erode(-delta / 2.0)?
                };
                match region_object(doc, &region, Polarity::Dark) {
                    Some(object) => Image::Block(push_block(doc, vec![object])),
                    None => Image::Empty,
                }
            }
        };
        self.resized.insert((image, delta.to_bits()), resized);
        Ok(resized)
    }

    /// A line drawn with a symbol that is neither round nor square: the
    /// symbol dragged from `start` to `end` without turning, which is the
    /// symbol at both ends and every edge of it swept along the line.
    fn swept(
        &mut self,
        doc: &mut Document,
        image: Image,
        start: Point,
        end: Point,
        polarity: Polarity,
    ) -> Result<Option<Object>> {
        let region = self.region(doc, image)?;
        let resolution = composition_resolution();
        let mut parts = vec![region.translated(start)?, region.translated(end)?];
        for (a, b) in region.edges() {
            let quad = [a + start, b + start, b + end, a + end].map(|p| [p.x, p.y]);
            parts.push(ContourSet::from_rings(
                vec![quad.to_vec()],
                FillRule::NonZero,
                resolution,
            )?);
        }
        let swept = ContourSet::union_all(resolution, parts)?;
        Ok(region_object(doc, &swept, polarity))
    }

    /// What symbol `name` draws, sized in units of `unit` mm, once per name.
    fn symbol(&mut self, doc: &mut Document, name: &str, unit: f64) -> Result<Symbol> {
        let key = (name.to_owned(), unit.to_bits());
        if let Some(&symbol) = self.symbols.get(&key) {
            return Ok(symbol);
        }
        let symbol = match standard_image(name, unit) {
            Some(image) => {
                let image = image.map_err(anyhow::Error::msg)?;
                let sweep = sweep(&image);
                let image = match image {
                    StandardImage::Aperture(aperture) => {
                        Image::Aperture(doc.push_aperture(aperture))
                    }
                    StandardImage::Region(contours, rule) => {
                        let path = doc.push_path(Paint::Fill { rule }, contours);
                        Image::Block(push_block(
                            doc,
                            vec![Object::new(Polarity::Dark, Geometry::Region { path })],
                        ))
                    }
                    StandardImage::Empty => Image::Empty,
                };
                Symbol { image, sweep }
            }
            None => Symbol {
                image: self.user_symbol(doc, name)?,
                sweep: Sweep::None,
            },
        };
        self.symbols.insert(key, symbol);
        Ok(symbol)
    }

    /// A user symbol's features, from `symbols/<name>/features`. Symbols with
    /// clear features are composed once into filled contours with holes so a
    /// flash's polarity applies to the whole image rather than painting clear
    /// cutouts onto underlying artwork.
    fn user_symbol(&mut self, doc: &mut Document, name: &str) -> Result<Image> {
        let name = name.to_ascii_lowercase();
        if self.reading_symbols.contains(&name) {
            bail!("the symbol contains itself");
        }
        let path = format!("symbols/{name}/features");
        let text = file_text(self.job, &path)?;
        self.reading_symbols.push(name);
        let mut objects = Vec::new();
        let res = self.features(doc, &path, &text, &mut objects);
        self.reading_symbols.pop();
        res?;
        let objects = positive_objects(doc, objects)?;
        Ok(Image::Block(push_block(doc, objects)))
    }
}

/// Whether `objects` (or any block they reference) contain a clear object.
fn has_clear(doc: &Document, objects: &[Object]) -> bool {
    objects.iter().any(|o| {
        o.polarity == Polarity::Clear
            || matches!(
                o.geometry,
                Geometry::Instance { block, .. } | Geometry::GridInstance { block, .. }
                if has_clear(doc, &doc.blocks[block as usize].objects)
            )
    })
}

/// Resolve a container's clear features before using its image as a flash or cutout.
pub fn positive_objects(doc: &mut Document, objects: Vec<Object>) -> Result<Vec<Object>> {
    if !has_clear(doc, &objects) {
        return Ok(objects);
    }
    let image = compose_objects(doc, objects)?;
    Ok(region_object(doc, &image, Polarity::Dark)
        .into_iter()
        .collect())
}

/// The image `objects` paint, composed in a scratch layer of `doc`.
fn compose_objects(doc: &mut Document, objects: Vec<Object>) -> Result<ContourSet> {
    let saved_layers = std::mem::take(&mut doc.layers);
    let obj_start = doc.objects.len();
    let id = doc.push_layer(Layer::new("", LayerRole::Other, Side::None));
    for object in objects {
        doc.push_object(id, object);
    }
    let image = compose_layer_image(doc, composition_resolution());
    doc.objects.truncate(obj_start);
    doc.layers = saved_layers;
    Ok(image?)
}

/// `region` as one even-odd filled object, or nothing when it is empty.
fn region_object(doc: &mut Document, region: &ContourSet, polarity: Polarity) -> Option<Object> {
    let contours = region.to_contours();
    if contours.is_empty() {
        return None;
    }
    let fill = Paint::Fill {
        rule: FillRule::EvenOdd,
    };
    let path = doc.push_path(fill, contours);
    Some(Object::new(polarity, Geometry::Region { path }))
}

/// Keep intermediate polygons within 0.1 µm, leaving headroom for the
/// renderer even at the CLI's tightest (1 µm) output accuracy.
fn composition_resolution() -> Resolution {
    Resolution::new(0.0, pcb_ir::geom::GeometryAccuracy::new(0.0001).unwrap())
}

/// The artwork `layer` images in `step`, nested steps included, in
/// millimetres. A negative layer is drawn as the plane it clears, filling
/// the step's profile. Records it cannot draw are warnings in the
/// document's diagnostics.
pub fn layer_artwork(job: &Job, step: &str, layer: &str) -> Result<Document> {
    let layer_name = layer.to_ascii_lowercase();
    let matrix = Matrix::read(job)?;
    let row = matrix
        .layers
        .iter()
        .find(|l| l.name == layer_name)
        .with_context(|| format!("the matrix has no layer `{layer_name}`"))?;
    let mut doc = Document::new();
    let objects = LayerReader::new(job, &matrix).read_layer(&mut doc, step, row)?;
    let id = doc.push_layer(Layer::new(layer_name, LayerRole::Other, Side::None));
    for object in objects {
        doc.push_object(id, object);
    }
    pcb_ir::dialects::artwork::normalize_bounds(&mut doc);
    Ok(doc)
}

/// The outline of `step`'s profile, read even-odd: its islands and holes.
pub fn step_profile(job: &Job, step: &str) -> Result<Vec<ContourBuf>> {
    let path = format!("steps/{}/profile", step.to_ascii_lowercase());
    profile_contours(&file_text(job, &path)?, model_scale(job))
}

fn profile_contours(text: &str, default_scale: f64) -> Result<Vec<ContourBuf>> {
    let mut scale = default_scale;
    let mut contours = Vec::new();
    let mut in_surface = false;
    let mut poly = PolyBuf::default();
    let mut warnings = BTreeSet::new();
    for line in text::lines(text) {
        let t = line.text;
        let bad = || anyhow::anyhow!("line {}: malformed record `{t}`", line.number);
        if let Some(value) = t.strip_prefix("UNITS=").or_else(|| t.strip_prefix("U ")) {
            scale = scale_for(Some(value.trim()), default_scale);
            continue;
        }
        if in_surface {
            if poly.line(t, scale, &mut warnings, bad, |cmds| {
                contours.push(ContourBuf::new(cmds.to_vec()));
            })? {
                in_surface = false;
            }
            continue;
        }
        let pos = t.split_once(';').map_or(t, |(head, _)| head);
        let mut parts = pos.split_ascii_whitespace();
        if parts.next() == Some("S") {
            if !matches!(parts.next(), Some("P" | "N")) {
                return Err(bad());
            }
            in_surface = true;
        }
    }
    if in_surface {
        bail!("a surface is not closed by SE");
    }
    Ok(contours)
}

fn push_block(doc: &mut Document, objects: Vec<Object>) -> u32 {
    let id = doc.push_block();
    for object in objects {
        doc.push_block_object(id, object);
    }
    id
}

/// A line or arc swept by `symbol`: a stroke for a round symbol, the hull of a
/// rectangle's two ends for a rectangle, and a pad where the line has no
/// length.
fn draw_line(
    doc: &mut Document,
    symbol: Symbol,
    start: Point,
    end: Point,
    center: Option<(Point, bool)>,
    polarity: Polarity,
) -> Option<Object> {
    if start == end && center.is_none() {
        return place(symbol.image, Affine2::translation(start), polarity);
    }
    match symbol.sweep {
        Sweep::Round(width) => {
            let step = match center {
                Some((center, clockwise)) => PathCmd::arc_to(end, center, clockwise),
                None => PathCmd::line_to(end),
            };
            let paint = Paint::Stroke(StrokeStyle::round(width));
            let path = doc
                .arena
                .push_contour_path(paint, &[PathCmd::move_to(start), step]);
            Some(Object::new(polarity, Geometry::Stroke { path }))
        }
        Sweep::Rect(w, h) if center.is_none() => {
            let (cmds, len) = rect_sweep_cmds(start, end, w, h);
            let fill = Paint::Fill {
                rule: FillRule::NonZero,
            };
            let path = doc.arena.push_contour_path(fill, &cmds[..len]);
            Some(Object::new(polarity, Geometry::Region { path }))
        }
        _ => None,
    }
}

/// Counter-clockwise convex hull of an axis-aligned `w` × `h` rectangle swept
/// from `start` to `end` without rotation.
fn rect_sweep_cmds(start: Point, end: Point, w: f64, h: f64) -> ([PathCmd; 7], usize) {
    let (hw, hh) = (w / 2.0, h / 2.0);
    let (a, b) = if start.x < end.x || (start.x == end.x && start.y <= end.y) {
        (start, end)
    } else {
        (end, start)
    };
    let pts: &[(f64, f64)] = if a.x == b.x || a.y == b.y {
        &[
            (a.x - hw, a.y - hh),
            (b.x + hw, a.y - hh),
            (b.x + hw, b.y + hh),
            (a.x - hw, b.y + hh),
        ]
    } else if b.y > a.y {
        &[
            (a.x - hw, a.y - hh),
            (a.x + hw, a.y - hh),
            (b.x + hw, b.y - hh),
            (b.x + hw, b.y + hh),
            (b.x - hw, b.y + hh),
            (a.x - hw, a.y + hh),
        ]
    } else {
        &[
            (a.x - hw, a.y - hh),
            (b.x - hw, b.y - hh),
            (b.x + hw, b.y - hh),
            (b.x + hw, b.y + hh),
            (a.x + hw, a.y + hh),
            (a.x - hw, a.y + hh),
        ]
    };
    let mut cmds = [PathCmd::close(); 7];
    for (i, &(x, y)) in pts.iter().enumerate() {
        let pt = Point::new(x, y);
        cmds[i] = if i == 0 {
            PathCmd::move_to(pt)
        } else {
            PathCmd::line_to(pt)
        };
    }
    (cmds, pts.len() + 1)
}

fn sweep(image: &StandardImage) -> Sweep {
    let StandardImage::Aperture(aperture) = image else {
        return Sweep::None;
    };
    if aperture.hole_diameter > 0.0 {
        return Sweep::None;
    }
    match aperture.shape {
        ApertureShape::Circle { diameter } => Sweep::Round(diameter),
        ApertureShape::Rectangle { width, height } => Sweep::Rect(width, height),
        _ => Sweep::None,
    }
}

/// The placement of a pad or nested step at `at`: turned `angle` degrees
/// clockwise, then mirrored left to right, as ODB++ orders them.
fn placement(at: Point, angle: f64, mirror: bool) -> Affine2 {
    // Mirroring after a clockwise turn is mirroring before the same turn
    // counter-clockwise.
    match mirror {
        true => Affine2::placement(at, angle, Mirror::X, 1.0),
        false => Affine2::placement(at, -angle, Mirror::NONE, 1.0),
    }
}

fn place(image: Image, transform: Affine2, polarity: Polarity) -> Option<Object> {
    let geometry = match image {
        Image::Aperture(aperture) => Geometry::Flash {
            aperture,
            transform,
        },
        Image::Block(block) => Geometry::Instance { block, transform },
        Image::Empty => return None,
    };
    Some(Object::new(polarity, geometry))
}

/// The `orient_def` at `f[i]`: clockwise degrees, whether it mirrors, and
/// the index of the next field. A missing one is no turn.
fn orientation(f: &[&str], i: usize) -> Option<(f64, bool, usize)> {
    match f.get(i).copied() {
        Some("8") => Some((text::number(f.get(i + 1)?)?, false, i + 2)),
        Some("9") => Some((text::number(f.get(i + 1)?)?, true, i + 2)),
        Some(code) => {
            let code = text::index(code).filter(|c| *c < 8)?;
            Some(((code % 4) as f64 * 90.0, code >= 4, i + 1))
        }
        None => Some((0.0, false, i)),
    }
}

/// Positional fields of a non-quoted record line, stopping at `;` and omitting
/// inline `ID=` tokens.
fn split_fields<'a, 'b>(line: &'a str, buf: &'b mut [&'a str; 12]) -> &'b [&'a str] {
    let pos = line.split_once(';').map_or(line, |(head, _)| head);
    let mut n = 0;
    for tok in pos.split_ascii_whitespace() {
        if !tok.starts_with("ID=") && n < buf.len() {
            buf[n] = tok;
            n += 1;
        }
    }
    &buf[..n]
}

/// Reusable scratch buffer for streaming `OB`..`OE` polygons inside `S`..`SE`.
#[derive(Default)]
struct PolyBuf {
    cmds: Vec<PathCmd>,
    /// `None` outside a polygon; `Some(ok)` inside one.
    ok: Option<bool>,
}

impl PolyBuf {
    fn flush(
        &mut self,
        warnings: &mut BTreeSet<Cow<'static, str>>,
        mut on_contour: impl FnMut(&[PathCmd]),
    ) {
        if let Some(ok) = self.ok.take() {
            if ok && self.cmds.len() >= 2 {
                self.cmds.push(PathCmd::close());
                on_contour(&self.cmds);
            } else {
                warnings.insert(Cow::Borrowed("a malformed surface polygon is not drawn"));
            }
            self.cmds.clear();
        }
    }

    /// Consume one line inside `S`..`SE`; returns `true` on `SE`.
    fn line(
        &mut self,
        line: &str,
        scale: f64,
        warnings: &mut BTreeSet<Cow<'static, str>>,
        bad: impl Fn() -> anyhow::Error,
        on_contour: impl FnMut(&[PathCmd]),
    ) -> Result<bool> {
        let mut parts = line
            .split_once(';')
            .map_or(line, |(head, _)| head)
            .split_ascii_whitespace();
        let cmd = parts.next();
        let mut pt = || -> Option<Point> {
            Some(Point::new(
                text::number(parts.next()?)? * scale,
                text::number(parts.next()?)? * scale,
            ))
        };
        match cmd {
            Some("SE") if self.ok.is_none() => return Ok(true),
            Some("OB") if self.ok.is_none() => {
                let start = pt();
                if let Some(at) = start {
                    self.cmds.push(PathCmd::move_to(at));
                }
                self.ok = Some(start.is_some());
            }
            Some("OS") => {
                let ok = self.ok.as_mut().ok_or_else(bad)?;
                if *ok {
                    match pt() {
                        Some(at) => self.cmds.push(PathCmd::line_to(at)),
                        None => *ok = false,
                    }
                }
            }
            Some("OC") => {
                let ok = self.ok.as_mut().ok_or_else(bad)?;
                if *ok {
                    match (pt(), pt()) {
                        (Some(end), Some(center)) => {
                            let cw = parts.next() == Some("Y");
                            self.cmds.push(if end == center {
                                PathCmd::line_to(end)
                            } else {
                                PathCmd::arc_to(end, center, cw)
                            });
                        }
                        _ => *ok = false,
                    }
                }
            }
            Some("OE") if self.ok.is_some() => self.flush(warnings, on_contour),
            _ => return Err(bad()),
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcb_ir::dialects::artwork::{Aperture, Geometry, expand_instances};

    fn job(files: &[(&str, &str)]) -> Job {
        let matrix = "STEP {\nCOL=1\nNAME=PANEL\n}\nSTEP {\nCOL=2\nNAME=PCB\n}\n\
            LAYER {\nROW=1\nCONTEXT=BOARD\nTYPE=SIGNAL\nNAME=TOP\nPOLARITY=POSITIVE\n}\n";
        let base = [("matrix/matrix", matrix), ("misc/info", "UNITS=MM\n")];
        let files = base
            .iter()
            .chain(files)
            .map(|(path, text)| (format!("m/{path}"), text.as_bytes().to_vec()));
        Job::from_files("test", files).remove(0)
    }

    /// Every flash of the layer as (centre, image of the x axis), nested
    /// steps expanded.
    fn flashes(doc: &Document) -> Vec<(Point, Point)> {
        let flat = expand_instances(doc);
        let mut out = Vec::new();
        for object in &flat.objects {
            if let Geometry::Flash { transform, .. } = object.geometry {
                let at = transform.transform_point(Point::new(0.0, 0.0));
                out.push((at, transform.transform_vector(Point::new(1.0, 0.0))));
            }
        }
        out
    }

    fn near(a: Point, b: Point) -> bool {
        (a.x - b.x).abs() < 1e-9 && (a.y - b.y).abs() < 1e-9
    }

    #[test]
    fn pads_turn_clockwise_then_mirror() {
        // KiCad's `9 210` pad of a 2.5 x 1.1 oval has its long axis at 30
        // degrees in pcbnew: turned 210 clockwise, then mirrored.
        let features =
            "UNITS=MM\n$0 oval2500x1100\nP 0 0 0 P 0 9 210\nP 5 0 0 P 0 8 30\nP 9 0 0 P 0 1\n";
        let job = job(&[("steps/pcb/layers/top/features", features)]);
        let pads = flashes(&layer_artwork(&job, "pcb", "top").unwrap());
        let angle = |v: Point| v.y.atan2(v.x).to_degrees().rem_euclid(180.0);
        assert!((angle(pads[0].1) - 30.0).abs() < 1e-9, "{:?}", pads[0]);
        assert!((angle(pads[1].1) - 150.0).abs() < 1e-9, "{:?}", pads[1]);
        // Orientation 1 is 90 degrees clockwise.
        assert!(near(pads[2].1, Point::new(0.0, -1.0)), "{:?}", pads[2]);
    }

    #[test]
    fn nested_steps_place_their_datum_and_turn_clockwise() {
        let job = job(&[
            ("steps/pcb/stephdr", "UNITS=MM\nX_DATUM=1\nY_DATUM=0\n"),
            (
                "steps/pcb/layers/top/features",
                "UNITS=MM\n$0 r100\nP 2 0 0 P 0 0\n",
            ),
            (
                "steps/panel/stephdr",
                "UNITS=MM\nSTEP-REPEAT {\nNAME=PCB\nX=10\nY=0\nDX=5\nDY=0\nNX=2\nNY=1\nANGLE=90\nMIRROR=NO\n}\n",
            ),
            (
                "steps/panel/layers/top/features",
                "UNITS=INCH\n$0 r10\nP 1 1 0 P 0 0\n",
            ),
        ]);
        let doc = layer_artwork(&job, "panel", "top").unwrap();
        let pads: Vec<Point> = flashes(&doc).into_iter().map(|(at, _)| at).collect();
        // The pad lies 1 mm right of the child's datum; turned 90 degrees
        // clockwise that is 1 mm below where the datum lands.
        assert!(near(pads[0], Point::new(10.0, -1.0)), "{pads:?}");
        assert!(near(pads[1], Point::new(15.0, -1.0)), "{pads:?}");
        // The panel's own pad, in inches, draws after its nested steps.
        assert!(near(pads[2], Point::new(25.4, 25.4)), "{pads:?}");
        let Geometry::Flash { aperture, .. } = expand_instances(&doc).objects[2].geometry else {
            panic!("not a flash");
        };
        assert_eq!(doc.apertures[aperture as usize], Aperture::circle(0.254));
        assert_eq!(
            Matrix::read(&job).unwrap().root_step(&job).unwrap(),
            "panel"
        );
    }

    #[test]
    fn a_step_placing_itself_is_refused() {
        let job = job(&[(
            "steps/pcb/stephdr",
            "STEP-REPEAT {\nNAME=PCB\nX=0\nY=0\nDX=1\nDY=1\nNX=1\nNY=1\nANGLE=0\n}\n",
        )]);
        assert!(layer_artwork(&job, "pcb", "top").is_err());
    }

    fn custom_job(matrix: &str, files: &[(&str, &str)]) -> Job {
        let base = [("matrix/matrix", matrix), ("misc/info", "UNITS=MM\n")];
        let files = base
            .iter()
            .chain(files)
            .map(|(path, text)| (format!("m/{path}"), text.as_bytes().to_vec()));
        Job::from_files("test", files).remove(0)
    }

    #[test]
    fn flipped_repeat_reads_mirror_layer() {
        let matrix = "\
STEP {\nCOL=1\nNAME=PANEL\n}\nSTEP {\nCOL=2\nNAME=PCB\n}\n\
LAYER {\nROW=1\nCONTEXT=BOARD\nTYPE=SILK_SCREEN\nNAME=SILK_TOP\nPOLARITY=POSITIVE\n}\n\
LAYER {\nROW=2\nCONTEXT=BOARD\nTYPE=SIGNAL\nNAME=TOP\nPOLARITY=POSITIVE\n}\n\
LAYER {\nROW=3\nCONTEXT=BOARD\nTYPE=SIGNAL\nNAME=BOTTOM\nPOLARITY=POSITIVE\n}\n\
LAYER {\nROW=4\nCONTEXT=BOARD\nTYPE=SILK_SCREEN\nNAME=SILK_BOT\nPOLARITY=POSITIVE\n}\n\
LAYER {\nROW=5\nCONTEXT=BOARD\nTYPE=DRILL\nNAME=VIA\nSTART_NAME=TOP\nEND_NAME=BOTTOM\n}\n\
LAYER {\nROW=6\nCONTEXT=BOARD\nTYPE=DRILL\nNAME=MOUNT\nSTART_NAME=TOP\nEND_NAME=BOTTOM\n}\n\
LAYER {\nROW=7\nCONTEXT=BOARD\nTYPE=DRILL\nNAME=COUPON\nSTART_NAME=TOP\nEND_NAME=TOP\n}\n";
        let panel_hdr = "\
UNITS=MM\n\
STEP-REPEAT {\nNAME=PCB\nX=0\nY=0\nDX=0\nDY=0\nNX=1\nNY=1\nANGLE=0\nFLIP=NO\nMIRROR=NO\n}\n\
STEP-REPEAT {\nNAME=PCB\nX=10\nY=0\nDX=0\nDY=0\nNX=1\nNY=1\nANGLE=0\nFLIP=YES\nMIRROR=NO\n}\n\
STEP-REPEAT {\nNAME=PCB\nX=20\nY=0\nDX=0\nDY=0\nNX=1\nNY=1\nANGLE=60\nFLIP=YES\nMIRROR=YES\n}\n";
        let job = custom_job(
            matrix,
            &[
                ("steps/panel/stephdr", panel_hdr),
                ("steps/pcb/layers/via/features", "$0 r200\nP 3 0 0 P 0 0\n"),
                (
                    "steps/panel/layers/coupon/features",
                    "UNITS=MM\n$0 r300\nP 30 0 0 P 0 0\n",
                ),
                (
                    "steps/pcb/layers/mount/features",
                    "$0 r500\nP 4 0 0 P 0 0\n",
                ),
                (
                    "steps/pcb/layers/silk_top/features",
                    "UNITS=MM\n$0 r100\nP 1 0 0 P 0 0\n",
                ),
                (
                    "steps/pcb/layers/silk_bot/features",
                    "UNITS=MM\n$0 r100\nP 2 0 0 P 0 0\n",
                ),
            ],
        );
        let top_pads: Vec<Point> = flashes(&layer_artwork(&job, "panel", "silk_top").unwrap())
            .into_iter()
            .map(|(at, _)| at)
            .collect();
        // The flipped instance draws silk_bot reflected about its datum at X=10.
        assert_eq!(top_pads.len(), 3);
        assert!(near(top_pads[0], Point::new(1.0, 0.0)), "{top_pads:?}");
        assert!(near(top_pads[1], Point::new(8.0, 0.0)), "{top_pads:?}");
        // Applying both reflections keeps the rotation and the layer exchange.
        assert!(near(top_pads[2], Point::new(21.0, -3f64.sqrt())));

        let bot_pads: Vec<Point> = flashes(&layer_artwork(&job, "panel", "silk_bot").unwrap())
            .into_iter()
            .map(|(at, _)| at)
            .collect();
        // Looking at the bottom exchanges the two source layers.
        assert_eq!(bot_pads.len(), 3);
        assert!(near(bot_pads[0], Point::new(2.0, 0.0)), "{bot_pads:?}");
        assert!(near(bot_pads[1], Point::new(9.0, 0.0)), "{bot_pads:?}");
        for (layer, x) in [("via", 7.0), ("mount", 6.0)] {
            let pads = flashes(&layer_artwork(&job, "panel", layer).unwrap());
            assert!(near(pads[1].0, Point::new(x, 0.0)));
        }
        // A panel-only row whose mirrored span has no row images nothing from
        // the flipped instances and still draws the panel's own features.
        let coupon = flashes(&layer_artwork(&job, "panel", "coupon").unwrap());
        assert_eq!(coupon.len(), 1);
        assert!(near(coupon[0].0, Point::new(30.0, 0.0)));
    }

    #[test]
    fn two_flips_restore_a_row_without_a_mirror() {
        // COUPON spans TOP..TOP and has no BOTTOM..BOTTOM counterpart, so the
        // flipped carrier images nothing of its own, but the board it flips
        // back images COUPON again.
        let matrix = "\
STEP {\nCOL=1\nNAME=PANEL\n}\nSTEP {\nCOL=2\nNAME=CARRIER\n}\nSTEP {\nCOL=3\nNAME=PCB\n}\n\
LAYER {\nROW=1\nCONTEXT=BOARD\nTYPE=SIGNAL\nNAME=TOP\nPOLARITY=POSITIVE\n}\n\
LAYER {\nROW=2\nCONTEXT=BOARD\nTYPE=SIGNAL\nNAME=BOTTOM\nPOLARITY=POSITIVE\n}\n\
LAYER {\nROW=3\nCONTEXT=BOARD\nTYPE=DRILL\nNAME=COUPON\nSTART_NAME=TOP\nEND_NAME=TOP\n}\n";
        let repeat = |name| {
            format!(
                "UNITS=MM\nSTEP-REPEAT {{\nNAME={name}\nX=0\nY=0\nDX=0\nDY=0\nNX=1\nNY=1\nANGLE=0\nFLIP=YES\nMIRROR=NO\n}}\n"
            )
        };
        let (panel_hdr, carrier_hdr) = (repeat("CARRIER"), repeat("PCB"));
        let job = custom_job(
            matrix,
            &[
                ("steps/panel/stephdr", &panel_hdr),
                ("steps/carrier/stephdr", &carrier_hdr),
                (
                    "steps/pcb/layers/coupon/features",
                    "UNITS=MM\n$0 r300\nP 2 0 0 P 0 0\n",
                ),
            ],
        );
        let pads = flashes(&layer_artwork(&job, "panel", "coupon").unwrap());
        assert_eq!(pads.len(), 1);
        assert!(near(pads[0].0, Point::new(2.0, 0.0)), "{pads:?}");
    }

    #[test]
    fn user_symbol_with_clear_feature_keeps_transparent_hole() {
        // Annulus: outer diameter 4mm (P), inner diameter 2mm (N).
        let annulus = "UNITS=MM\n$0 r4000\n$1 r2000\nP 0 0 0 P 0 0\nP 0 0 1 N 0 0\n";
        // Trace across (-5,0)->(5,0) with positive flash at (0,0); negative flash in empty space at (10,0);
        // copper pad at (20,0) with negative flash at (20,0).
        let features = "\
UNITS=MM\n\
$0 r500\n\
$1 annulus\n\
$2 r6000\n\
L -5 0 5 0 0 P 0\n\
P 0 0 1 P 0 0\n\
P 10 0 1 N 0 0\n\
P 20 0 2 P 0 0\n\
P 20 0 1 N 0 0\n";
        let job = job(&[
            ("symbols/annulus/features", annulus),
            ("steps/pcb/layers/top/features", features),
        ]);
        let doc = layer_artwork(&job, "pcb", "top").unwrap();
        let img = compose_layer_image(&doc, Resolution::default()).unwrap();
        // Positive flash: ring painted, hole transparent so underlying trace survives at (0, 0).
        assert!(img.contains_point(Point::new(0.0, 0.0)));
        assert!(img.contains_point(Point::new(1.5, 0.0)));
        assert!(!img.contains_point(Point::new(0.0, 0.6)));
        // Negative flash over empty space: nothing painted at center or ring.
        assert!(!img.contains_point(Point::new(10.0, 0.0)));
        assert!(!img.contains_point(Point::new(11.5, 0.0)));
        // Negative flash over solid disk: ring cleared, center disk survives.
        assert!(img.contains_point(Point::new(20.0, 0.0)));
        assert!(!img.contains_point(Point::new(21.5, 0.0)));
        assert!(img.contains_point(Point::new(22.5, 0.0)));
    }

    #[test]
    fn pinched_copper_round_trips_as_separate_surfaces_on_one_net() {
        use crate::from_artwork::{Tag, lower_artwork_layer};

        let read = |text| {
            let model = job(&[("steps/pcb/layers/top/features", text)]);
            layer_artwork(&model, "pcb", "top").unwrap()
        };
        let doc = read(
            "UNITS=MM\nS P 0\nOB 0 0 I\nOS 0 4\nOS 4 4\nOS 4 0\nOS 0 0\nOE\nOB 0 2 H\nOS 2 1\nOS 2 3\nOS 0 2\nOE\nSE\n",
        );
        let out = lower_artwork_layer(&doc, Resolution::default().accuracy, |_| Tag {
            net: Some(7),
            attrs: vec![],
        })
        .unwrap();
        let count = out.features.len();
        assert!(count > 1);
        assert_eq!(out.nets, [(7, 0..count)]);
        let image =
            compose_layer_image(&read(&out.features.text()), Resolution::default()).unwrap();
        assert!((image.area() - 14.).abs() < 1e-6);
        assert!(!image.contains_point(Point::new(1., 2.)));
    }

    #[test]
    fn unreadable_member_cannot_render_as_empty_artwork() {
        let job = job(&[("steps/pcb/layers/top/features.Z", "broken")]);
        let error = layer_artwork(&job, "pcb", "top").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("steps/pcb/layers/top/features.Z")
        );
    }

    #[test]
    fn positive_layer_can_supply_its_own_outline() {
        let model = job(&[
            (
                "steps/pcb/layers/top/profile",
                "S P 0\nOB 0 0 I\nOS 0 2\nOS 3 2\nOS 3 0\nOS 0 0\nOE\nSE\n",
            ),
            (
                "steps/pcb/layers/top/features",
                "UNITS=MM\n$0 r10000\nP 0 0 0 P 0 0\n",
            ),
        ]);
        let doc = layer_artwork(&model, "pcb", "top").unwrap();
        let image = compose_layer_image(&doc, Resolution::default()).unwrap();
        assert!((image.area() - 6.).abs() < 1e-6);
    }

    #[test]
    fn positive_profile_clips_before_repetition_and_keeps_step_holes() {
        let job = job(&[
            (
                "steps/panel/stephdr",
                "STEP-REPEAT {\nNAME=PCB\nX=10\nNX=2\nNY=1\nDX=12\n}\n",
            ),
            (
                "steps/pcb/profile",
                "S P 0\nOB 0 0 I\nOS 0 10\nOS 10 10\nOS 10 0\nOS 0 0\nOE\nOB 2 2 H\nOS 3 2\nOS 3 3\nOS 2 3\nOS 2 2\nOE\nSE\n",
            ),
            (
                "steps/pcb/layers/top/profile",
                "S P 0\nOB 0 0 I\nOS 0 10\nOS 5 10\nOS 5 0\nOS 0 0\nOE\nSE\n",
            ),
            (
                "steps/pcb/layers/top/features",
                "UNITS=MM\n$0 rect10000x10000\nP 5 5 0 P 0 0\n",
            ),
        ]);
        for (step, x) in [("pcb", 0.), ("panel", 10.), ("panel", 22.)] {
            let doc = layer_artwork(&job, step, "top").unwrap();
            let image = compose_layer_image(&doc, Resolution::default()).unwrap();
            assert!(image.contains_point(Point::new(x + 4.9, 5.)));
            assert!(!image.contains_point(Point::new(x + 5.1, 5.)));
            assert!(!image.contains_point(Point::new(x + 2.5, 2.5)));
        }
    }

    #[test]
    fn negative_layer_clips_restored_features_to_profile() {
        let matrix = "\
STEP {\nCOL=1\nNAME=PCB\n}\n\
LAYER {\nROW=1\nCONTEXT=BOARD\nTYPE=POWER_GROUND\nNAME=GND\nPOLARITY=NEGATIVE\n}\n";
        // 10x10 square [0..10]x[0..10] with a 2x2 hole [4..6]x[4..6].
        let profile = "\
UNITS=MM\nS P 0\n\
OB 0 0 I\nOS 10 0\nOS 10 10\nOS 0 10\nOS 0 0\nOE\n\
OB 4 4 H\nOS 6 4\nOS 6 6\nOS 4 6\nOS 4 4\nOE\n\
SE\n";
        // Negative (N) pads on a negative layer invert to Dark (restored copper):
        // one straddling the outside edge at (10, 5) and one inside the hole at (5, 5).
        let features = "UNITS=MM\n$0 r4000\nP 10 5 0 N 0 0\nP 5 5 0 N 0 0\n";
        let job = custom_job(
            matrix,
            &[
                ("steps/pcb/profile", profile),
                (
                    "steps/pcb/layers/gnd/profile",
                    "S P 0\nOB 0 0 I\nOS 10 0\nOS 10 7\nOS 0 7\nOS 0 0\nOE\nSE\n",
                ),
                ("steps/pcb/layers/gnd/features", features),
            ],
        );
        let doc = layer_artwork(&job, "pcb", "gnd").unwrap();
        let img = compose_layer_image(&doc, Resolution::default()).unwrap();
        assert!(img.contains_point(Point::new(1.0, 1.0)));
        assert!(img.contains_point(Point::new(9.5, 5.0)));
        // Clipped outside the board edge and inside the profile hole.
        assert!(!img.contains_point(Point::new(10.5, 5.0)));
        assert!(!img.contains_point(Point::new(5.0, 5.0)));
        assert!(!img.contains_point(Point::new(5.0, 8.0)));
    }

    #[test]
    fn rejected_symbol_leaves_no_artwork_at_its_origin() {
        let job = job(&[
            (
                "symbols/bad/features",
                "$0 r300\nS P 0\nOB 1 0 I\nOC 0 1.5 0 0 N\nOS 0 0\nOS 1 0\nOE\nSE\nP 1 0 0 N 0 0\n",
            ),
            (
                "steps/pcb/layers/top/features",
                "$0 bad\n$1 r500\nP 20 20 0 P 0 0\nT\t0 0 standard P 0 1 1 1 'text' 0\nB\t0 0 UPC39 standard P 0 E 1 1 Y N N Y T 'code'\nP 4 2 1 P 0 0\n",
            ),
        ]);
        let doc = layer_artwork(&job, "pcb", "top").unwrap();
        assert_eq!(doc.layers.len(), 1);
        // The tab-separated text draws; the barcode is skipped with a warning.
        assert_eq!(doc.objects.len(), 2);
        assert!(flashes(&doc).iter().any(|f| f.0 == Point::new(4.0, 2.0)));
        assert!(
            doc.diagnostics
                .iter()
                .any(|d| d.message.contains("barcode records"))
        );
    }

    #[test]
    fn unknown_step_is_rejected_even_on_positive_layer() {
        let job = job(&[]);
        assert!(layer_artwork(&job, "missing", "top").is_err());
    }

    #[test]
    fn same_named_step_and_user_symbol_do_not_collide() {
        let panel_job = job(&[
            (
                "steps/panel/stephdr",
                "UNITS=MM\nSTEP-REPEAT {\nNAME=PCB\nX=0\nY=0\nDX=0\nDY=0\nNX=1\nNY=1\nANGLE=0\n}\n",
            ),
            (
                "symbols/pcb/features",
                "UNITS=MM\n$0 r1000\nP 0 0 0 P 0 0\n",
            ),
            (
                "steps/pcb/layers/top/features",
                "UNITS=MM\n$0 pcb\nP 3 4 0 P 0 0\n",
            ),
            (
                "symbols/loop/features",
                "UNITS=MM\n$0 loop\nP 0 0 0 P 0 0\n",
            ),
        ]);
        let doc = layer_artwork(&panel_job, "panel", "top").unwrap();
        let pads = flashes(&doc);
        assert_eq!(pads.len(), 1);
        assert!(near(pads[0].0, Point::new(3.0, 4.0)));
        assert!(doc.diagnostics.is_empty());

        // True symbol self-recursion is still rejected.
        let loop_job = job(&[
            (
                "symbols/loop/features",
                "UNITS=MM\n$0 loop\nP 0 0 0 P 0 0\n",
            ),
            (
                "steps/pcb/layers/top/features",
                "UNITS=MM\n$0 loop\nP 0 0 0 P 0 0\n",
            ),
        ]);
        let loop_doc = layer_artwork(&loop_job, "pcb", "top").unwrap();
        assert!(flashes(&loop_doc).is_empty());
        assert!(!loop_doc.diagnostics.is_empty());
    }

    #[test]
    fn sparse_symbol_index_does_not_allocate_by_max_index() {
        let job = job(&[(
            "steps/pcb/layers/top/features",
            "UNITS=MM\n$100000000 r500\nP 1 2 100000000 P 0 0\n",
        )]);
        let pads = flashes(&layer_artwork(&job, "pcb", "top").unwrap());
        assert_eq!(pads.len(), 1);
        assert!(near(pads[0].0, Point::new(1.0, 2.0)));
    }

    #[test]
    fn excessive_repeat_expansion_is_refused() {
        let matrix = "\
STEP {\nCOL=1\nNAME=A\n}\nSTEP {\nCOL=2\nNAME=B\n}\nSTEP {\nCOL=3\nNAME=C\n}\n\
LAYER {\nROW=1\nCONTEXT=BOARD\nTYPE=SIGNAL\nNAME=TOP\nPOLARITY=POSITIVE\n}\n";
        let huge_single = custom_job(
            matrix,
            &[(
                "steps/a/stephdr",
                "STEP-REPEAT {\nNAME=B\nX=0\nY=0\nDX=1\nDY=1\nNX=1000\nNY=1000\nANGLE=0\n}\n",
            )],
        );
        assert!(layer_artwork(&huge_single, "a", "top").is_err());

        let at_limit = custom_job(
            matrix,
            &[(
                "steps/a/stephdr",
                "STEP-REPEAT {\nNAME=B\nNX=1000\nNY=100\n}\n",
            )],
        );
        assert!(layer_artwork(&at_limit, "a", "top").is_ok());

        let nested = custom_job(
            matrix,
            &[
                (
                    "steps/a/stephdr",
                    "STEP-REPEAT {\nNAME=B\nX=0\nY=0\nDX=1\nDY=1\nNX=100\nNY=10\nANGLE=0\n}\n",
                ),
                (
                    "steps/b/stephdr",
                    "STEP-REPEAT {\nNAME=C\nX=0\nY=0\nDX=1\nDY=1\nNX=100\nNY=10\nANGLE=0\n}\n",
                ),
            ],
        );
        assert!(layer_artwork(&nested, "a", "top").is_err());
    }

    /// The layer's image, composed.
    fn image(features: &str) -> ContourSet {
        let job = job(&[("steps/pcb/layers/top/features", features)]);
        let doc = layer_artwork(&job, "pcb", "top").unwrap();
        compose_layer_image(&doc, Resolution::default()).unwrap()
    }

    fn assert_bbox(img: &ContourSet, min: (f64, f64), max: (f64, f64)) {
        let b = img.bbox();
        // Within the flattening of the round stroke ends.
        let near = |a: f64, b: f64| (a - b).abs() < 5e-3;
        assert!(
            near(b.min.x, min.0)
                && near(b.min.y, min.1)
                && near(b.max.x, max.0)
                && near(b.max.y, max.1),
            "{b:?}"
        );
    }

    #[test]
    fn texts_draw_the_standard_font_from_the_widest_characters_corner() {
        // `M` spans the standard font's -0.1..0.1 by -0.1..0.2 of a 0.302 cell;
        // 2 x 3 mm characters scale it by 2/0.302 and 3/0.302, and a width
        // factor of 1 strokes 12 mil (0.3048 mm) wide.
        let (w, h, r) = (0.2 * 2.0 / 0.302, 0.3 * 3.0 / 0.302, 0.1524);
        let text = |orient: &str| format!("UNITS=MM\nT 1 2 standard P {orient} 2 3 1 'MM' 1\n");
        assert_bbox(
            &image(&text("0")),
            (1.0 - r, 2.0 - r),
            (3.0 + w + r, 2.0 + h + r),
        );
        // Turned 90 degrees clockwise, then mirrored as pads are.
        assert_bbox(
            &image(&text("8 90")),
            (1.0 - r, -w - r),
            (1.0 + h + r, 2.0 + r),
        );
        assert_bbox(
            &image(&text("9 0")),
            (-1.0 - w - r, 2.0 - r),
            (1.0 + r, 2.0 + h + r),
        );
    }

    #[test]
    fn lines_with_other_symbols_sweep_the_symbol() {
        // A 2 x 1 mm oval dragged 10 mm diagonally covers the oval plus the
        // line's length times the oval's width across it: 1 + |n.x| = 1.7071.
        let img = image("UNITS=MM\n$0 oval2000x1000\nL 0 0 10 10 0 P 0\n");
        let oval = 1.0 + std::f64::consts::PI / 4.0;
        let expected = oval + 200f64.sqrt() * (1.0 + std::f64::consts::FRAC_1_SQRT_2);
        assert!((img.area() - expected).abs() < 1e-2, "{}", img.area());
    }

    #[test]
    fn resized_pads_change_the_symbol_size() {
        // Resizes are thousandths of the unit: 200 microns on a 1 mm square
        // makes a 1.2 mm square with its corners kept.
        let img = image("UNITS=MM\n$0 s1000\nP 0 0 -1 0 200 P 0 0\n");
        assert!((img.area() - 1.44).abs() < 1e-6, "{}", img.area());
        // Shapes without an aperture grow by half the resize on every side.
        let img = image("UNITS=MM\n$0 tri1000x1000\nP 0 0 -1 0 200 P 0 0\n");
        // Area, plus perimeter times 0.1 mm, plus a 0.1 mm disk.
        let grown = 0.5 + 0.1 * (1.0 + 2.0 * 1.25f64.sqrt()) + std::f64::consts::PI * 0.01;
        assert!((img.area() - grown).abs() < 1e-3, "{}", img.area());
    }

    #[test]
    fn version_0_texts_place_their_own_lines_lower_left() {
        // `1` starts 0.05 right of the widest character's corner.
        let (sx, r) = (2.0 / 0.302, 0.1524);
        let one = |version| format!("UNITS=MM\nT 0 0 standard P 0 2 3 1 '1' {version}\n");
        assert!((image(&one(0)).bbox().min.x + r).abs() < 5e-3);
        let min = image(&one(1)).bbox().min;
        assert!(
            (min.x - (0.05 * sx - r)).abs() < 5e-3 && (min.y + r).abs() < 5e-3,
            "{min:?}"
        );
    }

    #[test]
    fn text_variables_read_the_records_layer_and_model() {
        let text = |s: &str| image(&format!("UNITS=MM\nT 0 0 standard P 0 2 3 1 '{s}' 1\n"));
        assert!((text("L $$LAYER").area() - text("L top").area()).abs() < 1e-9);
        let named = |info: &str, s: &str| {
            let features = format!("UNITS=MM\nT 0 0 standard P 0 2 3 1 '{s}' 1\n");
            let job = job(&[
                ("misc/info", info),
                ("steps/pcb/layers/top/features", &features),
            ]);
            let doc = layer_artwork(&job, "pcb", "top").unwrap();
            compose_layer_image(&doc, Resolution::default())
                .unwrap()
                .area()
        };
        let info = "UNITS=MM\nPRODUCT_MODEL_NAME = board\n";
        assert!((named(info, "$$JOB") - named(info, "board")).abs() < 1e-9);
    }

    #[test]
    fn custom_fonts_scale_their_offset_and_anchor_the_widest_character() {
        // W is wider than M and starts at (-0.2, -0.3); a 3 mm x size spans
        // the 1 wide cell plus its 0.5 offset, so the font scales by 2.
        let font = "XSIZE 1\nYSIZE 1\nOFFSET 0.5\nCHAR M\nLINE 0 0 0.4 0 P R 0.012\nECHAR\n\
            CHAR W\nLINE -0.2 -0.3 0.4 -0.3 P R 0.012\nECHAR\n";
        let job = job(&[
            ("fonts/custom", font),
            (
                "steps/pcb/layers/top/features",
                "UNITS=MM\nT 0 0 custom P 0 3 1 1 'MM' 1\n",
            ),
        ]);
        let doc = layer_artwork(&job, "pcb", "top").unwrap();
        let img = compose_layer_image(&doc, Resolution::default()).unwrap();
        let r = 0.1524;
        assert_bbox(&img, (0.4 - r, 0.3 - r), (4.2 + r, 0.3 + r));
    }

    #[test]
    fn resized_annuli_keep_their_hole() {
        // A 1 mm ring with a 0.4 mm hole shrunk by 0.2 mm loses 0.1 mm on
        // each edge; shrunk by 0.5 mm it vanishes.
        let ring = |resize| {
            image(&format!(
                "UNITS=MM\n$0 donut_r1000x400\nP 0 0 -1 0 {resize} P 0 0\n"
            ))
        };
        let expected = std::f64::consts::PI * (0.4f64.powi(2) - 0.3f64.powi(2));
        assert!(
            (ring(-200).area() - expected).abs() < 1e-3,
            "{}",
            ring(-200).area()
        );
        assert!(ring(-500).is_empty());
    }
}
