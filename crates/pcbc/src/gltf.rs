//! `pcb gltf`: glTF export of a KiCad board through `pcb-gltf`. Takes the
//! arguments of `pcb step export`, as `kicad-cli pcb export glb` takes those
//! of `kicad-cli pcb export step`, but always exports outer copper, as
//! KiCad's VRML export does.

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use pcb_gltf::ModelCache;
use pcb_step::cli::{CopperArgs, ExportArgs, VisualArgs};

#[derive(Args)]
pub struct GltfArgs {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Export a board to a GLB file: body, drills, copper, models, silkscreen and solder mask
    Export {
        #[command(flatten)]
        args: ExportArgs,
        #[command(flatten)]
        visual: VisualArgs,
        /// Directory for caching tessellated STEP models (defaults to
        /// PCB_GLTF_MODEL_CACHE_DIR or the user cache directory)
        #[arg(
            long,
            value_name = "DIR",
            value_hint = clap::ValueHint::DirPath,
            conflicts_with = "no_model_cache"
        )]
        model_cache_dir: Option<PathBuf>,
        /// Do not read or write the on-disk tessellated STEP model cache
        #[arg(long)]
        no_model_cache: bool,
    },
}

pub fn execute(args: GltfArgs) -> Result<()> {
    let Commands::Export {
        args,
        visual,
        model_cache_dir,
        no_model_cache,
    } = args.command;
    let cache = if no_model_cache {
        ModelCache::Disabled
    } else if let Some(dir) = model_cache_dir {
        if dir.as_os_str().is_empty() {
            bail!("--model-cache-dir cannot be empty");
        }
        ModelCache::Dir(dir)
    } else {
        ModelCache::from_env()
    };
    args.run(
        "glb",
        CopperArgs::OUTER,
        Some(&visual),
        |board, options, sink, report| {
            pcb_gltf::export_with_cache(board, options, &cache, sink, report)
        },
    )
}
