//! Linked-schematic analysis surfaced as suppressible build diagnostics.

use std::{fs, io, path::Path};

use pcb_kicad_sch::analysis::inspect_schematic;
use pcb_sch::Schematic;
use pcb_zen_core::Diagnostic;
use starlark::errors::EvalSeverity;

use super::{KicadProject, schematic_project_path};

/// Analyze the design's linked KiCad project, if any, and report every
/// discrepancy as a `sch.*` warning attributed to the source file. A project
/// that `pcb apply` has not generated yet is only advice.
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
            if let Ok(Some(directory)) = schematic_project_path(schematic)
                && is_not_generated(&directory)
            {
                return vec![Diagnostic::categorized(
                    &source_path.to_string_lossy(),
                    &format!(
                        "No KiCad schematic project in {} yet; run `pcb apply schematic` to generate it",
                        directory.display()
                    ),
                    "sch.project",
                    EvalSeverity::Advice,
                )];
            }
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

/// Whether `directory` is missing or holds no KiCad project, schematic or board.
/// A schematic or board without its project file is a broken project instead.
fn is_not_generated(directory: &Path) -> bool {
    match fs::read_dir(directory) {
        Ok(mut entries) => entries.all(|entry| {
            entry.is_ok_and(|entry| {
                !matches!(
                    entry.path().extension().and_then(|ext| ext.to_str()),
                    Some("kicad_pro" | "kicad_sch" | "kicad_pcb")
                )
            })
        }),
        Err(error) => error.kind() == io::ErrorKind::NotFound,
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
