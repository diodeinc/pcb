//! Linked-schematic analysis surfaced as suppressible build diagnostics.

use std::path::Path;

use pcb_kicad_sch::analysis::{
    PreparedInspection, inspect_schematic, inspect_schematic_with_prepared,
};
use pcb_sch::Schematic;
use pcb_zen_core::Diagnostic;
use starlark::errors::EvalSeverity;

use super::{KicadProject, schematic_project_path};

/// Analyze the design's linked KiCad project, if any, and report every
/// discrepancy as a `sch.*` warning attributed to the source file.
pub fn linked_schematic_diagnostics(
    schematic: &Schematic,
    source_path: &Path,
    preloaded: Option<anyhow::Result<(KicadProject, PreparedInspection)>>,
    leak_on_exit: bool,
) -> Vec<Diagnostic> {
    let run = || -> anyhow::Result<Option<_>> {
        let (project, inspection) = match preloaded {
            Some(loaded) => {
                let (project, prepared) = loaded?;
                let inspection =
                    inspect_schematic_with_prepared(&project.document, schematic, prepared)?;
                (project, inspection)
            }
            None => match schematic_project_path(schematic)? {
                Some(path) => {
                    let project = KicadProject::load(&path)?;
                    let inspection = inspect_schematic(&project.document, schematic)?;
                    (project, inspection)
                }
                None => return Ok(None),
            },
        };
        let issues: Vec<_> = inspection
            .analysis
            .issues()
            .iter()
            .map(|issue| {
                warning(
                    source_path,
                    &format!("sch.{}", issue.kind()),
                    format!("Linked KiCad schematic: {}", issue.summary()),
                )
            })
            .collect();
        if leak_on_exit {
            std::mem::forget((project, inspection));
        }
        Ok(Some(issues))
    };
    match run() {
        Ok(Some(issues)) => issues,
        Ok(None) => Vec::new(),
        Err(error) => vec![warning(
            source_path,
            "sch.project",
            format!("Failed to analyze linked KiCad schematic project: {error:#}"),
        )],
    }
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
