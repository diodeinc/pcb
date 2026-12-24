//! Layout sync: make a KiCad board match a netlist by editing its text.
//!
//! The board file is the lens complement: sync reads it once, plans against
//! the netlist's view, and writes back only what the netlist owns.
//!
//! ```text
//! schematic --get--> View --+
//!                           +--plan--> [Op] --render--> board text
//! board text --extract--> Board --+
//! ```
//!
//! [`plan`] is pure and [`render`] only edits spans, so a board that is in
//! sync has an empty plan and its text is returned unchanged. Nothing here
//! needs KiCad to run, except `kicad-cli` to save in the KiCad 10 format a
//! board from an older KiCad, or a module layout that neither KiCad 9 nor
//! KiCad 10 wrote. Library footprints of any KiCad are read here.

mod board;
mod footprint;
mod fragment;
mod geometry;
mod hierplace;
mod nets;
mod plan;
mod render;
mod saved;
mod shape;
mod view;

use anyhow::{Context, Result};
use pcb_sch::Schematic;
use pcb_sexpr::Arena;
use std::path::Path;

pub use board::{FORMAT_VERSION, current, format_version, saved_by_kicad};
pub use plan::{Diagnostic, Op, PlanOptions};

use fragment::Fragments;

/// The board KiCad 10 saves for a new, empty project.
pub const EMPTY_BOARD: &str = include_str!("empty.kicad_pcb");

/// The project file KiCad 10 saves next to [`EMPTY_BOARD`], named `empty.kicad_pro`.
pub const EMPTY_PROJECT: &str = include_str!("empty.kicad_pro");

/// What a sync did.
#[derive(Debug)]
pub struct Outcome {
    pub ops: Vec<Op>,
    pub diagnostics: Vec<Diagnostic>,
    /// The board after the sync: the input itself when it was in sync.
    pub text: String,
}

impl Outcome {
    /// The operations, one per line.
    pub fn oplog(&self) -> String {
        self.ops.iter().map(|op| format!("{op}\n")).collect()
    }
}

/// Sync the board text `src` with `schematic`.
///
/// `layout_dir` is the directory of the board file; fields that hold
/// `package://` paths are written relative to it. Reads the library
/// footprints and module layouts the plan needs, and writes nothing.
pub fn sync(
    schematic: &Schematic,
    src: &str,
    layout_dir: &Path,
    options: PlanOptions,
) -> Result<Outcome> {
    let view = view::get(schematic, layout_dir)?;
    let arena = Arena::new();
    let root = arena
        .parse(src)
        .map_err(|e| anyhow::anyhow!("Failed to parse board: {e}"))?;
    let board = board::extract(root)?;

    let needs = plan::needs(&view, &board, options);
    let library = footprint::load(&needs.footprints)?;
    let sources = footprint::sources(&needs.sources)?;
    let mut fragments = Fragments::new();
    for dir in needs.fragments {
        let text = fragment::load(dir).with_context(|| format!("layout in {}", dir.display()))?;
        fragments.extend(text.map(|text| (dir.to_path_buf(), text)));
    }

    let plan = plan::plan(&view, src, &board, library, &sources, &fragments, options)?;
    let text = if plan.ops.is_empty() {
        src.to_string()
    } else {
        render::render(src, &board, &plan)?
    };
    Ok(Outcome {
        ops: plan.ops,
        diagnostics: plan.diagnostics,
        text,
    })
}
