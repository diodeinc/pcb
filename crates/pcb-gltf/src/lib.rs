//! KiCad PCB to glTF 2.0 binary (GLB) export: the assembly `pcb-step`
//! writes as STEP, as triangle meshes. The board comes from the same
//! [`Scene`]; each distinct STEP model is tessellated once with foxtrot,
//! or VRML model read, and placed by every footprint that uses it.
//!
//! The output frame is the STEP frame converted to glTF's: metres, y up.

mod board;
mod cache;
mod glb;
mod mesh;
mod models;
mod wrl;

use std::io::Write;

use anyhow::Result;
use pcb_step::scene::Scene;
use pcb_step::{Board, LoadModel, Options, Report};
use serde_json::Value;

pub use cache::ModelCache;

/// Write the GLB for `board` to `sink`, adding warnings and models that
/// could not be read to `report` as they are found.
pub fn export(
    board: &Board,
    options: &Options,
    sink: &mut dyn Write,
    report: &mut Report,
) -> Result<()> {
    export_with_cache(board, options, &ModelCache::from_env(), sink, report)
}

/// Like [`export`], with an explicit STEP model cache configuration.
pub fn export_with_cache(
    board: &Board,
    options: &Options,
    cache: &ModelCache,
    sink: &mut dyn Write,
    report: &mut Report,
) -> Result<()> {
    // The models need only the components, so they tessellate while the
    // layers are built, on a pool of their own: in one queue, whichever
    // is on the critical path would wait behind the other's work.
    let mut scene = Scene::components(board, options, &mut report.warnings);
    let mut layer_warnings = Vec::new();
    let board_pool = rayon::ThreadPoolBuilder::new().build()?;
    let (built, mut models) = rayon::join(
        || -> Result<_> {
            board_pool.install(|| {
                let built = Scene::layers(board, options, &mut layer_warnings)?;
                let meshes = board::mesh(&built.layers, options.inner_copper);
                Ok((built, meshes))
            })
        },
        || {
            let load = |file: &_| board.load_model(&options.models, file);
            models::tessellate(&load, &scene, cache)
        },
    );
    report.warnings.append(&mut layer_warnings);
    report.warnings.append(&mut models.report.warnings);
    report.failed_models += models.report.failed_models;
    let (built, meshes) = built?;
    scene.layers = built.layers;
    scene.synthetic_outline = built.synthetic_outline;
    scene.resolve(board, options, &models.outcomes);
    report.coverage = scene.coverage.clone();
    let source = glb::Source::Kicad { board, options };
    glb::write(&options.name, source, &scene, &meshes, &models, sink)
}

/// Write the GLB for a scene from any source to `sink`, as
/// [`pcb_step::export_scene`] writes its STEP. `manifest` is the scene's
/// `pcb-scene` manifest. The writer names copper after its
/// `board.copperLayers`, draws inner copper when the scene has it, and adds
/// the bounds and the `models` of its `footprints`, which the scene's
/// coverage indexes.
pub fn export_scene(
    scene: &mut Scene,
    load: &LoadModel,
    name: &str,
    manifest: Value,
    cache: &ModelCache,
    sink: &mut dyn Write,
    report: &mut Report,
) -> Result<()> {
    let mut models = models::tessellate(load, scene, cache);
    let meshes = board::mesh(&scene.layers, true);
    report.warnings.append(&mut models.report.warnings);
    report.failed_models += models.report.failed_models;
    scene.record(&models.outcomes);
    report.coverage = scene.coverage.clone();
    let source = glb::Source::Manifest(manifest);
    glb::write(name, source, scene, &meshes, &models, sink)
}
