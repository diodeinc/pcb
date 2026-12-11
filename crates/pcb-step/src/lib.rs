//! KiCad PCB to STEP assembly export, matching what `kicad-cli pcb export
//! step` produces by default: one board solid with its drills, and every
//! footprint's STEP model placed as an assembly occurrence.
//!
//! The library is in-memory only. [`Board::parse`] borrows the board text
//! and [`export`] streams STEP to any writer. Models come from the board's
//! embedded files. [`export_scene`] writes a [`Scene`] built from another
//! source, such as an IPC-2581 file, with its models read by the caller.

mod board;
#[cfg(feature = "cli")]
pub mod cli;
mod copper;
mod coverage;
mod donor;
mod faces;
mod font;
mod geom;
mod holes;
mod image;
pub mod manifest;
mod models;
mod outline;
mod outline_font;
mod rings;
pub mod scene;
mod sexpr;
mod step;

use std::fmt;
use std::io::Write;

use rayon::prelude::*;

use crate::donor::Donor;
use crate::geom::{Transform, Vec2};
use crate::scene::{LayerKind, Scene, Shape};
use crate::step::{Part, Root, Writer};

pub use board::{Board, FootprintModel, stroke_label_size};
pub use coverage::{Coverage, ModelCoverage, Status};
pub use image::{
    BoardImage, ImageKind, ImageOptions, LayerImage, LayerRole, NetId, PhysicalLayer, Side,
    board_image,
};
pub use models::{LoadedModel, MAX_EXTERNAL_BYTES, ModelError, ModelFormat, ModelResolver};
pub use outline::OutlinePolicy;
pub use scene::ProxyMode;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Origin {
    Board,
    Drill,
    Grid,
    User { x: f64, y: f64 },
}

#[derive(Debug, Clone)]
pub struct Options {
    pub board_body: bool,
    pub components: bool,
    /// Cut via drills into the body as well as pad drills.
    pub cut_vias: bool,
    /// Draw the board as KiCad's VRML export does: surface vias bored
    /// through body and mask, copper trimmed to the outline, and paste.
    pub visual: bool,
    /// Copper: pad prisms and plating; tracks with via rings and barrels;
    /// zone fills. Outer layers only unless `inner_copper`.
    pub pads: bool,
    pub tracks: bool,
    pub zones: bool,
    pub inner_copper: bool,
    /// Silkscreen and solder mask as flat faces above the copper.
    pub silkscreen: bool,
    pub soldermask: bool,
    pub include_dnp: bool,
    pub include_unspecified: bool,
    /// Reference designator globs; empty means every footprint.
    pub component_filter: Vec<String>,
    pub origin: Origin,
    /// Product name of the assembly, normally the board file stem.
    pub name: String,
    /// Project text variables, substituted into `${NAME}` in silkscreen
    /// text as KiCad substitutes them.
    pub text_variables: Vec<(String, String)>,
    /// Where models that are not embedded may be read from.
    pub models: ModelResolver,
    pub outline: OutlinePolicy,
    pub proxies: ProxyMode,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            board_body: true,
            components: true,
            cut_vias: false,
            visual: false,
            pads: false,
            tracks: false,
            zones: false,
            inner_copper: false,
            silkscreen: true,
            soldermask: true,
            include_dnp: true,
            include_unspecified: true,
            component_filter: Vec::new(),
            origin: Origin::Board,
            name: "board".to_owned(),
            text_variables: Vec::new(),
            models: ModelResolver::default(),
            outline: OutlinePolicy::Strict,
            proxies: ProxyMode::Off,
        }
    }
}

#[derive(Debug, Default)]
pub struct Report {
    pub warnings: Vec<String>,
    /// Models that were found but could not be used.
    pub failed_models: usize,
    pub coverage: Coverage,
}

impl Report {
    pub fn model_error(&mut self, key: &str, err: &ModelError) {
        self.warnings.push(match err {
            ModelError::Absent(_) => format!("could not find 3D model: {key}"),
            ModelError::Unsupported(_) => format!("skipped 3D model {key}: {err}"),
            ModelError::Empty => format!("model has no solid geometry: {key}"),
            ModelError::Failed(_) => {
                self.failed_models += 1;
                format!("could not load model {key}: {err}")
            }
        });
    }
}

#[derive(Debug)]
pub enum Error {
    Utf8,
    Syntax(&'static str),
    Number(&'static str),
    Outline(&'static str),
    OpenOutline(Vec2),
    Step(&'static str),
    Io(std::io::Error),
    Base64,
    Zstd(String),
    NothingToExport,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Utf8 => write!(f, "input is not valid UTF-8"),
            Error::Syntax(what) => write!(f, "malformed board file: {what}"),
            Error::Number(what) => write!(f, "malformed number in {what}"),
            Error::Outline(what) => write!(f, "board outline: {what}"),
            Error::OpenOutline(p) => write!(
                f,
                "board outline has an unclosed path near ({:.3}, {:.3}) mm",
                p.x, -p.y
            ),
            Error::Step(what) => write!(f, "malformed STEP model: {what}"),
            Error::Io(err) => write!(f, "{err}"),
            Error::Base64 => write!(f, "embedded file is not valid base64"),
            Error::Zstd(err) => write!(f, "embedded file failed to decompress: {err}"),
            Error::NothingToExport => write!(f, "nothing selected for export"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Error::Io(err)
    }
}

/// A model path resolved in its footprint's scope. Use the whole key to
/// share work: two footprints can embed different files under the same path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModelFile {
    pub path: String,
    embedded: Option<usize>,
}

impl ModelFile {
    /// A model known by `path` alone, for a scene whose models are not a
    /// KiCad board's: its loader reads it by that path.
    pub fn new(path: String) -> Self {
        Self {
            path,
            embedded: None,
        }
    }
}

/// Reads one of a scene's model files.
pub type LoadModel<'a> = dyn Fn(&ModelFile) -> Result<LoadedModel, ModelError> + Sync + 'a;

impl Board<'_> {
    fn model_file(&self, fp: &board::Footprint, path: std::borrow::Cow<'_, str>) -> ModelFile {
        let name = path.strip_prefix("kicad-embed://").unwrap_or(&path);
        let embedded = self
            .embedded_named(name, fp.embedded.clone())
            .or_else(|| self.embedded_named(name, self.board_files.iter().copied()));
        ModelFile {
            path: path.into_owned(),
            embedded,
        }
    }

    /// Within one scope an exact name wins, then a case-insensitive match.
    fn embedded_named(&self, key: &str, files: impl Iterator<Item = usize>) -> Option<usize> {
        let mut fallback = None;
        for index in files {
            let file = &self.embedded[index];
            if file.name == key {
                return Some(index);
            }
            if file.name.eq_ignore_ascii_case(key) {
                fallback.get_or_insert(index);
            }
        }
        fallback
    }

    pub fn load_model(
        &self,
        resolver: &ModelResolver,
        file: &ModelFile,
    ) -> Result<LoadedModel, ModelError> {
        self.load_model_with_zstd(resolver, file)
            .map(|(loaded, _)| loaded)
    }

    /// Load a model like [`Board::load_model`], also returning its verified
    /// Zstandard stream when the board already embedded it as one.
    pub fn load_model_with_zstd(
        &self,
        resolver: &ModelResolver,
        file: &ModelFile,
    ) -> Result<(LoadedModel, Option<Vec<u8>>), ModelError> {
        let Some(index) = file.embedded else {
            if file.path.starts_with("kicad-embed://") {
                return Err(ModelError::Absent(
                    "not embedded in the footprint or board".to_owned(),
                ));
            }
            return resolver.load(&file.path).map(|loaded| (loaded, None));
        };
        let format = ModelFormat::of_path(&file.path).ok_or_else(models::unsupported_format)?;
        let zstd = base64_decode(self.embedded[index].data)
            .map_err(|e| ModelError::Failed(e.to_string()))?;
        let bytes = pcb_sexpr::kicad::embedded::decode_zstd_stream(&zstd)
            .map_err(|e| ModelError::Failed(Error::Zstd(e).to_string()))?;
        let reusable = zstd.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]).then_some(zstd);
        Ok((LoadedModel { bytes, format }, reusable))
    }
}

/// The names every font embedded in a board answers to, lowercased: the
/// family, full and typographic family names of each face. A text's
/// `(face ...)` is drawn from an embedded font when its lowercased name
/// is among them.
pub fn embedded_font_names(source: &[u8]) -> Result<Vec<String>, Error> {
    let board = Board::parse_with(source, false, false)?;
    let mut warnings = Vec::new();
    Ok(outline_font::Fonts::load(&board, &mut warnings).names())
}

/// Write the STEP assembly for `board` to `sink`, adding warnings and
/// models that could not be read to `report` as they are found.
pub fn export(
    board: &Board,
    options: &Options,
    sink: &mut dyn Write,
    report: &mut Report,
) -> Result<(), Error> {
    if scene::selects_nothing(options) {
        return Err(Error::NothingToExport);
    }
    let mut scene = Scene::components(board, options, &mut report.warnings);
    let load = |file: &ModelFile| board.load_model(&options.models, file);

    let (mut w, root) = start(&options.name);
    let mut placements: Vec<u32> = Vec::new();
    // The models need only the components, so they are copied while the
    // layers are built. The layers' warnings still come first.
    let before_models = report.warnings.len();
    let mut layer_warnings = Vec::new();
    let mut built = None;
    let outcomes = rayon::in_place_scope(|scope| {
        scope.spawn(|_| built = Some(Scene::layers(board, options, &mut layer_warnings)));
        export_components(&load, &scene, &root, &mut w, sink, report, &mut placements)
    });
    report
        .warnings
        .splice(before_models..before_models, layer_warnings);
    let built = built.expect("the scope runs what it spawned")?;
    let outcomes = outcomes?;
    scene.layers = built.layers;
    scene.synthetic_outline = built.synthetic_outline;
    scene.resolve(board, options, &outcomes);
    report.coverage = scene.coverage.clone();
    write_layers(&scene, &options.name, &root, &mut w, sink, &mut placements)?;
    finish(w, &root, &options.name, &placements, sink)
}

/// Write `scene` as a STEP assembly named `name` to `sink`, reading its
/// models with `load`: a scene built from something other than a KiCad
/// board. Records what became of each model in the scene's coverage and
/// in `report`.
pub fn export_scene(
    scene: &mut Scene,
    load: &LoadModel,
    name: &str,
    sink: &mut dyn Write,
    report: &mut Report,
) -> Result<(), Error> {
    let (mut w, root) = start(name);
    let mut placements = Vec::new();
    let outcomes = export_components(load, scene, &root, &mut w, sink, report, &mut placements)?;
    scene.record(&outcomes);
    report.coverage = scene.coverage.clone();
    write_layers(scene, name, &root, &mut w, sink, &mut placements)?;
    finish(w, &root, name, &placements, sink)
}

/// The file's header, with the root's ids reserved first.
fn start(name: &str) -> (Writer, Root) {
    let mut w = Writer::new(1);
    let root = Root::reserve(&mut w);
    w.text(
        "ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION(('KiCad electronic assembly'),'2;1');\n\
FILE_NAME('",
    );
    w.text(&name.replace('\'', "''"));
    w.text(
        ".step','',('pcb-step'),(''),'pcb-step','pcb-step','');\n\
FILE_SCHEMA(('AUTOMOTIVE_DESIGN { 1 0 10303 214 1 1 1 1 }'));\n\
ENDSEC;\nDATA;\n",
    );
    (w, root)
}

/// One part per layer group, placed in the assembly.
fn write_layers(
    scene: &Scene,
    name: &str,
    root: &Root,
    w: &mut Writer,
    sink: &mut dyn Write,
    placements: &mut Vec<u32>,
) -> Result<(), Error> {
    // Merge adjacent per-layer Copper/Pads slices back into one STEP part each.
    for group in scene.layers.chunk_by(|a, b| {
        matches!(a.kind, LayerKind::Copper { .. } | LayerKind::Pads { .. })
            && std::mem::discriminant(&a.kind) == std::mem::discriminant(&b.kind)
    }) {
        let layer = &group[0];
        let (suffix, occurrence) = match layer.kind {
            LayerKind::Body => ("PCB", "PCB"),
            LayerKind::Copper { .. } => ("copper", "copper"),
            LayerKind::Pads { .. } => ("pad", "pads"),
            LayerKind::Vias => ("via", "vias"),
            LayerKind::Silkscreen { front: true } => ("silkscreen", "Top Silkscreen"),
            LayerKind::Silkscreen { front: false } => ("silkscreen", "Bottom Silkscreen"),
            LayerKind::Soldermask { front: true } => ("soldermask", "Top Soldermask"),
            LayerKind::Soldermask { front: false } => ("soldermask", "Bottom Soldermask"),
            LayerKind::Paste { front: true } => ("paste", "Top Paste"),
            LayerKind::Paste { front: false } => ("paste", "Bottom Paste"),
        };
        // OCCT encodes KiCad's colours from linear to sRGB.
        let srgb = layer.color.map(board::linear_to_srgb);
        let placement = w.axis_placement(&Transform::IDENTITY);
        let mut items = vec![placement];
        let representation = match (&layer.shape, layer.kind) {
            (Shape::Solids(solids), LayerKind::Body) => {
                let mut styled = Vec::with_capacity(solids.len());
                for (index, prism) in solids.iter().enumerate() {
                    let name = if index == 0 {
                        "PCB".to_owned()
                    } else {
                        format!("PCB {}", index + 1)
                    };
                    let id = w.solid(&name, &prism.solid, prism.z0, prism.z1);
                    styled.push(w.styled_solid(id, srgb));
                    items.push(id);
                }
                let representation = w.id();
                w.brep_representation(representation, &items, root.geom_context);
                w.presentation_representation(&styled, root.geom_context);
                representation
            }
            (Shape::Solids(_), _) => {
                let solids: Vec<&scene::Prism> = group
                    .iter()
                    .flat_map(|l| match &l.shape {
                        Shape::Solids(solids) => solids.as_slice(),
                        Shape::Faces { .. } => &[],
                    })
                    .collect();
                let style = w.style_assignment(srgb);
                let weights: Vec<usize> = solids
                    .iter()
                    .map(|s| loop_edges(&s.solid.outer, &s.solid.holes))
                    .collect();
                let ids = write_batched(w, sink, &weights, |local, idx| {
                    let s = solids[idx];
                    local.solid(&format!("{suffix} {}", idx + 1), &s.solid, s.z0, s.z1)
                })?;
                items.extend(ids);
                let styled: Vec<u32> = items[1..]
                    .iter()
                    .map(|&id| w.styled_item(id, style))
                    .collect();
                let representation = w.id();
                w.brep_representation(representation, &items, root.geom_context);
                w.presentation_representation(&styled, root.geom_context);
                representation
            }
            (Shape::Faces { z, up, faces }, _) => {
                let style = w.style_assignment_with(srgb, layer.transparency);
                let weights: Vec<usize> = faces
                    .iter()
                    .map(|f| loop_edges(&f.outer, &f.holes))
                    .collect();
                let shells = write_batched(w, sink, &weights, |local, idx| {
                    let face = &faces[idx];
                    local.flat_face(&face.outer, &face.holes, *z, *up)
                })?;
                let model = w.surface_model(&shells);
                let styled = w.styled_item(model, style);
                items.push(model);
                let representation = w.id();
                w.shape_representation(representation, &items, root.geom_context);
                w.presentation_representation(&[styled], root.geom_context);
                representation
            }
        };
        let part = w.part(root, &format!("{name}_{suffix}"), representation, placement);
        let axis = w.occurrence(
            root,
            part,
            placements.len() + 1,
            occurrence,
            &Transform::IDENTITY,
        );
        placements.push(axis);
    }

    Ok(())
}

fn finish(
    mut w: Writer,
    root: &Root,
    name: &str,
    placements: &[u32],
    sink: &mut dyn Write,
) -> Result<(), Error> {
    if placements.is_empty() {
        return Err(Error::NothingToExport);
    }
    root.emit(&mut w, name, placements);
    w.text("ENDSEC;\nEND-ISO-10303-21;\n");
    sink.write_all(&w.buf)?;
    Ok(())
}

/// Write items in parallel batches with ids from 1, a wave of batches at
/// a time, each batch then moved up to its place in the file chunk by
/// chunk, so memory stays at one wave of text rather than the whole
/// product. `weights` are the items' edge counts, a proxy for their text
/// size; `emit` writes one item and returns its id. Returns the ids as
/// they stand in the file.
///
/// The items of a batch share one writer and so its directions and planes, which
/// makes the text depend on where the batches are cut: by weight alone,
/// never by the number of threads.
fn write_batched<W: Write + ?Sized>(
    w: &mut Writer,
    sink: &mut W,
    weights: &[usize],
    emit: impl Fn(&mut Writer, usize) -> u32 + Sync,
) -> Result<Vec<u32>, Error> {
    sink.write_all(&w.buf)?;
    w.buf.clear();
    let mut ids = Vec::with_capacity(weights.len());
    let threads = rayon::current_num_threads();
    for wave in batches_of(weights).chunks(threads) {
        let written: Vec<_> = wave
            .par_iter()
            .map(|range| {
                let mut local = Writer::new(1);
                local
                    .buf
                    .reserve(weights[range.clone()].iter().sum::<usize>() * 640);
                let ids: Vec<u32> = range.clone().map(|i| emit(&mut local, i)).collect();
                (local.buf, local.next_id - 1, ids)
            })
            .collect();
        for (buf, used, batch) in written {
            let offset = w.next_id - 1;
            w.next_id += used;
            let chunks = line_chunks(&buf, threads);
            let moved: Vec<Vec<u8>> = chunks
                .par_iter()
                .map(|chunk| {
                    let mut out = Vec::with_capacity(chunk.len() + chunk.len() / 16);
                    step::relocate_ids(chunk, offset, &mut out);
                    out
                })
                .collect();
            for chunk in &moved {
                sink.write_all(chunk)?;
            }
            ids.extend(batch.iter().map(|id| id + offset));
        }
    }
    Ok(ids)
}

/// Split items into contiguous batches of about `BATCH_EDGES` edges, a
/// megabyte or so of text each.
fn batches_of(weights: &[usize]) -> Vec<std::ops::Range<usize>> {
    const BATCH_EDGES: usize = 4096;
    let mut batches = Vec::new();
    let mut start = 0;
    let mut sum = 0;
    for (i, weight) in weights.iter().enumerate() {
        sum += weight;
        if sum >= BATCH_EDGES {
            batches.push(start..i + 1);
            start = i + 1;
            sum = 0;
        }
    }
    if start < weights.len() {
        batches.push(start..weights.len());
    }
    batches
}

/// `text` in up to `count` runs of whole lines, for relocating in parallel.
fn line_chunks(text: &[u8], count: usize) -> Vec<&[u8]> {
    let mut chunks = Vec::with_capacity(count);
    let target = text.len().div_ceil(count.max(1)).max(1);
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + target).min(text.len());
        if end < text.len() {
            end += memchr::memchr(b'\n', &text[end..]).map_or(text.len() - end, |i| i + 1);
        }
        chunks.push(&text[start..end]);
        start = end;
    }
    chunks
}

/// Edges of an outer loop and its holes, a proxy for their STEP text size.
fn loop_edges(outer: &outline::Loop, holes: &[outline::Loop]) -> usize {
    outer.edges.len() + holes.iter().map(|h| h.edges.len()).sum::<usize>()
}

struct Ready {
    hash: u64,
    donor: Donor,
    analysis: donor::Analysis,
}

/// Decode and analyze one model. Runs on a worker thread.
fn load_model(load: &LoadModel, model: &scene::Model) -> Result<Box<Ready>, ModelError> {
    if model.uniform_scale().is_none() {
        return Err(ModelError::Unsupported(format!(
            "non-uniform scale {} cannot be placed in a STEP assembly",
            model.scale
        )));
    }
    let loaded = load(&model.file)?;
    if loaded.format != ModelFormat::Step {
        return Err(ModelError::Unsupported(
            "VRML models cannot be written to STEP".to_owned(),
        ));
    }
    let hash = content_hash(&loaded.bytes);
    let donor = Donor::parse(loaded.bytes).map_err(|e| ModelError::Failed(e.to_string()))?;
    let analysis = donor
        .analyze()
        .map_err(|e| ModelError::Failed(e.to_string()))?;
    if analysis.is_empty() {
        return Err(ModelError::Empty);
    }
    Ok(Box::new(Ready {
        hash,
        donor,
        analysis,
    }))
}

/// Copy each distinct model into the file and place its occurrences.
#[allow(clippy::too_many_arguments)]
fn export_components(
    load: &LoadModel,
    scene: &Scene,
    root: &Root,
    w: &mut Writer,
    sink: &mut dyn Write,
    report: &mut Report,
    placements: &mut Vec<u32>,
) -> Result<Vec<Result<(), ModelError>>, Error> {
    let mut parts: Vec<Option<Part>> = vec![None; scene.models.len()];
    let mut outcomes = Vec::with_capacity(scene.models.len());
    // Models are copied in batches: each batch is decoded and analyzed on
    // worker threads, given id ranges in order, emitted on worker threads
    // into private buffers, and written out in order. Ids depend only on
    // model order, so the output is the same whatever the thread count.
    let batch = rayon::current_num_threads() * 4;
    // Distinct payloads by content, so one file embedded under two names
    // is still copied once.
    let mut parts_by_content: Vec<(u64, f64, Part)> = Vec::new();
    struct Job {
        index: usize,
        base: u32,
        hash: u64,
        scale: f64,
        donor: Donor,
        analysis: donor::Analysis,
    }
    for first in (0..scene.models.len()).step_by(batch) {
        let models = &scene.models[first..(first + batch).min(scene.models.len())];
        let loaded: Vec<_> = models
            .par_iter()
            .with_max_len(1)
            .map(|model| load_model(load, model))
            .collect();

        let mut jobs: Vec<Job> = Vec::new();
        for (offset, loaded) in loaded.into_iter().enumerate() {
            let index = first + offset;
            let model = &scene.models[index];
            outcomes.push(loaded.as_ref().map(|_| ()).map_err(Clone::clone));
            match loaded {
                Err(err) => report.model_error(&model.file.path, &err),
                Ok(ready) => {
                    let Ready {
                        hash,
                        donor,
                        analysis,
                    } = *ready;
                    let scale = model.uniform_scale().unwrap_or(1.0);
                    if let Some((_, _, part)) = parts_by_content
                        .iter()
                        .find(|(h, s, _)| *h == hash && *s == scale)
                    {
                        parts[index] = Some(*part);
                        continue;
                    }
                    // The same payload twice in one batch is resolved below.
                    let base = if jobs.iter().any(|j| j.hash == hash && j.scale == scale) {
                        0
                    } else {
                        let base = w.next_id;
                        w.next_id += analysis.id_budget();
                        base
                    };
                    jobs.push(Job {
                        index,
                        base,
                        hash,
                        scale,
                        donor,
                        analysis,
                    });
                }
            }
        }
        let emitted: Vec<_> = jobs
            .par_iter()
            .with_max_len(1)
            .map(|job| -> Result<_, Error> {
                if job.base == 0 {
                    return Ok(None);
                }
                let name = scene.models[job.index].name();
                job.analysis
                    .emit(&job.donor, job.base, root, name, job.scale)
                    .map(Some)
            })
            .collect();

        sink.write_all(&w.buf)?;
        w.buf.clear();
        for (job, result) in jobs.iter().zip(emitted) {
            let Some(emitted) = result? else {
                parts[job.index] = parts_by_content
                    .iter()
                    .find(|(h, s, _)| *h == job.hash && *s == job.scale)
                    .map(|(_, _, part)| *part);
                continue;
            };
            for text in &emitted.text {
                sink.write_all(text)?;
            }
            parts_by_content.push((job.hash, job.scale, emitted.part));
            parts[job.index] = Some(emitted.part);
        }
    }

    for component in &scene.components {
        let Some(part) = parts[component.model] else {
            continue;
        };
        let axis = w.occurrence(
            root,
            part,
            placements.len() + 1,
            &component.reference,
            &Transform(component.transform),
        );
        placements.push(axis);
    }
    Ok(outcomes)
}

/// Cheap content fingerprint for deduplicating identical model payloads.
pub fn content_hash(data: &[u8]) -> u64 {
    /// A payload longer than this is hashed in pieces in parallel, and
    /// the hashes of the pieces hashed in turn.
    const PIECE: usize = 1 << 20;
    if data.len() <= PIECE {
        return hash_bytes(data);
    }
    let pieces: Vec<u8> = data
        .par_chunks(PIECE)
        .flat_map_iter(|piece| hash_bytes(piece).to_le_bytes())
        .collect();
    hash_bytes(&pieces)
}

fn hash_bytes(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325 ^ data.len() as u64;
    let (chunks, rest) = data.as_chunks::<8>();
    for chunk in chunks {
        h = (h ^ u64::from_le_bytes(*chunk))
            .wrapping_mul(0x9e3779b97f4a7c15)
            .rotate_left(29);
    }
    for b in rest {
        h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
    }
    h
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// Decode KiCad's embedded payload: base64 text (whitespace allowed) of a
/// zstd stream of at least one frame. Like the C decoder, this reads every
/// frame, skips skippable frames, and checks each frame's content size and
/// checksum when present.
pub(crate) fn decode_embedded(text: &[u8]) -> Result<Vec<u8>, Error> {
    let compressed = base64_decode(text)?;
    pcb_sexpr::kicad::embedded::decode_zstd_stream(&compressed).map_err(Error::Zstd)
}

/// Characters per parallel piece of base64 text; a multiple of four, so
/// every piece but the last decodes on its own without padding.
const BASE64_CHUNK: usize = 1 << 18;

fn base64_decode(text: &[u8]) -> Result<Vec<u8>, Error> {
    use base64::Engine;
    use rayon::prelude::*;
    let compact: Vec<u8> = text
        .par_chunks(BASE64_CHUNK)
        .flat_map_iter(|chunk| chunk.iter().copied().filter(|b| !b.is_ascii_whitespace()))
        .collect();
    let pieces = compact.len().div_ceil(BASE64_CHUNK);
    let decoded = compact
        .par_chunks(BASE64_CHUNK)
        .enumerate()
        .map(|(index, chunk)| {
            // Padding ends the text, so it is an error anywhere earlier,
            // as it is when the text is decoded in one piece.
            if index + 1 < pieces && chunk.contains(&b'=') {
                return Err(Error::Base64);
            }
            base64::engine::general_purpose::STANDARD
                .decode(chunk)
                .map_err(|_| Error::Base64)
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(decoded.concat())
}

#[cfg(test)]
mod tests;
