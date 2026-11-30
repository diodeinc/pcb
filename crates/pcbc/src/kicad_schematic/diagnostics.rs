//! Linked-schematic analysis surfaced as suppressible build diagnostics.

use std::path::Path;

use pcb_kicad_sch::analysis::inspect_schematic;
use pcb_sch::Schematic;
use pcb_zen_core::Diagnostic;
use starlark::errors::EvalSeverity;

use super::{KicadProject, schematic_project_path};

/// Analyze the design's linked KiCad project, if any, and report every
/// discrepancy as a `sch.*` warning attributed to the source file.
pub fn linked_schematic_diagnostics(
    schematic: &Schematic,
    source_path: &Path,
    preloaded: Option<anyhow::Result<KicadProject>>,
) -> Vec<Diagnostic> {
    let run = || -> anyhow::Result<Option<_>> {
        let project = match preloaded {
            Some(loaded) => loaded?,
            None => match schematic_project_path(schematic)? {
                Some(path) => KicadProject::load(&path)?,
                None => return Ok(None),
            },
        };
        Ok(Some(
            inspect_schematic(&project.document, schematic)?.analysis,
        ))
    };
    let analysis = match run() {
        Ok(Some(analysis)) => analysis,
        Ok(None) => return Vec::new(),
        Err(error) => {
            return vec![warning(
                source_path,
                "sch.project",
                format!("Failed to analyze linked KiCad schematic project: {error:#}"),
            )];
        }
    };
    analysis
        .issues()
        .iter()
        .map(|issue| {
            warning(
                source_path,
                &format!("sch.{}", issue.kind()),
                format!("Linked KiCad schematic: {}", issue.summary()),
            )
        })
        .collect()
}

fn warning(source_path: &Path, kind: &str, message: String) -> Diagnostic {
    Diagnostic::categorized(
        &source_path.to_string_lossy(),
        &message,
        kind,
        EvalSeverity::Warning,
    )
}

/// Whether any unsuppressed `sch.*` diagnostic is present.
pub fn has_unsuppressed_schematic_diagnostics(diagnostics: &pcb_zen_core::Diagnostics) -> bool {
    diagnostics.has_unsuppressed_kind("sch")
}
