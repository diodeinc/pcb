//! High-voltage clearance in the Specctra DSN handed to FreeRouting.
//!
//! KiCad exports one clearance per net class, so a high-voltage class
//! carries the coated clearance its tracks and tented vias need, and the
//! exposed one its pads need — held by the board's custom rules — is lost.
//! FreeRouting resolves clearance by class pair, from a matrix the DSN can
//! spell out, and lets a placed pin name its own class. [`expose`] gives
//! every net class a clearance class for its tracks and vias and one for
//! its pads, and writes the matrix: the exposed clearance wherever a pad
//! meets high-voltage copper, or a high-voltage pad meets anything; the
//! larger class clearance elsewhere.

use std::path::Path;

use anyhow::{Context, Result};

use crate::bed::HvClearance;
use crate::emit::HV_CLASSES;

const SCRIPT: &str = include_str!("../scripts/dsn_expose.py");

/// Rewrite the DSN at `dsn_path` in place so FreeRouting keeps `hv`'s
/// exposed clearance at bare copper and its coated one elsewhere.
pub fn expose(dsn_path: &Path, hv: HvClearance) -> Result<()> {
    pcb_kicad::PythonScriptBuilder::new(SCRIPT)
        .arg(dsn_path.to_string_lossy())
        .arg(hv.exposed.to_string())
        .arg(HV_CLASSES.join(","))
        .run()
        .context("hold high-voltage clearance at exposed copper in the DSN")
}
