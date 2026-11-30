use anyhow::{Context, Result as AnyhowResult};
use atomicwrites::{AtomicFile, OverwriteBehavior};
use log::{debug, info};
use pcb_sch::{ATTR_LAYOUT_PATH, AttributeValue, InstanceKind, Schematic};
use pcb_zen_core::diagnostics::Diagnostic;
use pcb_zen_core::lang::stackup::{BoardConfig, DesignRules, NetClass, Stackup, StackupError};
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use starlark::errors::EvalSeverity;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use thiserror::Error;

use include_dir::{Dir, include_dir};
use pcb_kicad::{PythonScriptBuilder, ensure_board_compatible_with_installed_kicad};
use pcb_sch::kicad_netlist::write_fp_lib_table;
use pcb_sexpr::board::{FootprintInfo, extract_keyed_footprints};

mod effective_netlist;
mod kicad_project_patch;
mod moved;
mod repair_nets;
use effective_netlist::{
    BoardFootprintPath, DiffSeverity, diff_effective_netlists, layout_effective_netlist,
    match_board_footprints, source_effective_netlist,
};
pub use moved::compute_moved_paths_patches;
pub use moved::compute_net_renames_patches;

pub const PCB_VERSION_PLACEHOLDER: &str = "v0.0.0";
pub const PCB_GIT_HASH_PLACEHOLDER: &str = "d10d3c0";

/// Extract DesignRules from a KiCad project file and its board file.
pub fn extract_kicad_design_rules(
    pro_path: &Path,
    pcb_text: &str,
) -> AnyhowResult<Option<DesignRules>> {
    let arena = pcb_sexpr::Arena::new();
    let board = arena.parse(pcb_text).context("Failed to parse KiCad PCB")?;
    kicad_project_patch::extract_design_rules(pro_path, board)
}

/// Embedded lens module directory (for Python imports)
static LENS_MODULE: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/scripts/lens");

/// Result of layout generation/update
#[derive(Debug)]
pub struct LayoutResult {
    pub source_file: PathBuf,
    pub layout_dir: PathBuf,
    pub pcb_file: PathBuf,
    pub netlist_file: PathBuf,
    pub snapshot_file: PathBuf,
    pub log_file: PathBuf,
    pub diagnostics_file: PathBuf,
    pub created: bool, // true if new, false if updated
}

/// Options controlling layout checking and generation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayoutOptions {
    /// Check the existing layout without modifying it.
    pub check: bool,
    /// Footprints keep their board copy until their FPID (version) changes; then the whole
    /// definition, including embedded models, comes from the library. This flag does that for
    /// every footprint. Placement and routing are always kept.
    pub sync_footprints: bool,
}

impl LayoutResult {
    /// Path to show in diagnostics/output.
    pub fn display_pcb_file(&self) -> &Path {
        self.pcb_file.as_path()
    }
}

/// Error types for layout operations
#[derive(Debug, Error)]
pub enum LayoutError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    PcbGeneration(#[from] anyhow::Error),

    #[error("Stackup patching error: {0}")]
    StackupPatchingError(String),

    #[error("Stackup error: {0}")]
    StackupError(#[from] StackupError),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Helper struct for layout file paths
#[derive(Debug)]
pub struct LayoutPaths {
    pub netlist: PathBuf,
    pub pcb: PathBuf,
    pub snapshot: PathBuf,
    pub log: PathBuf,
    pub json_netlist: PathBuf,
    pub diagnostics: PathBuf,
    pub temp_dir: TempDir,
}

/// A single diagnostic from layout sync (e.g., FPID mismatch)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutSyncDiagnostic {
    pub kind: String,
    pub severity: String,
    pub body: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub reference: Option<String>,
}

impl LayoutSyncDiagnostic {
    /// Convert to a pcb_zen_core Diagnostic
    pub fn to_diagnostic(&self, pcb_path: &str) -> Diagnostic {
        let severity = match self.severity.as_str() {
            "error" => EvalSeverity::Error,
            _ => EvalSeverity::Warning,
        };
        let body = match &self.reference {
            Some(ref_des) => format!("{}: {}", ref_des, self.body),
            None => self.body.clone(),
        };
        Diagnostic::categorized(pcb_path, &body, &self.kind, severity)
    }
}

/// Container for layout sync diagnostics from Python script
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutSyncDiagnostics {
    pub diagnostics: Vec<LayoutSyncDiagnostic>,
}

impl LayoutSyncDiagnostics {
    /// Parse diagnostics from a JSON file
    pub fn from_file(path: &Path) -> anyhow::Result<Self> {
        let contents = fs::read_to_string(path).context("Failed to read diagnostics file")?;
        serde_json::from_str(&contents).context("Failed to parse diagnostics JSON")
    }
}

/// Check for moved() paths that target content inside submodules with their own layouts.
/// Returns warnings for paths that can't be fully applied because submodule layouts are read-only.
/// Only warns about instance paths (components/modules), not net names.
fn check_submodule_moved_paths(schematic: &Schematic) -> Vec<String> {
    let mut warnings = Vec::new();

    if schematic.moved_paths.is_empty() {
        return warnings;
    }

    // Build a set of all instance paths for quick lookup
    let instance_paths: HashSet<String> = schematic
        .instances
        .keys()
        .map(|iref| iref.instance_path.join("."))
        .filter(|p| !p.is_empty())
        .collect();

    // Collect paths of modules that have their own layout_path attribute
    let mut module_layout_paths: Vec<String> = Vec::new();
    for (instance_ref, instance) in &schematic.instances {
        if instance.kind == InstanceKind::Module
            && instance.attributes.contains_key(ATTR_LAYOUT_PATH)
        {
            // Build the path string from instance_path (e.g., ["board", "module"] -> "board.module")
            let path = instance_ref
                .instance_path
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(".");
            if !path.is_empty() {
                module_layout_paths.push(path);
            }
        }
    }

    if module_layout_paths.is_empty() {
        return warnings;
    }

    // Check each moved_path to see if it renames something INSIDE a submodule
    for (old_path, new_path) in &schematic.moved_paths {
        // Only warn if the old_path corresponds to an actual instance path
        // (not just a net name that happens to look hierarchical)
        let is_instance_path = instance_paths.contains(old_path)
            || instance_paths
                .iter()
                .any(|ip| ip.starts_with(&format!("{}.", old_path)));

        if !is_instance_path {
            continue; // This is likely a net rename, skip
        }

        for module_path in &module_layout_paths {
            // Check if old_path starts with module_path and extends beyond it
            // e.g., old_path="board.module.R1" with module_path="board.module"
            if old_path.starts_with(module_path) {
                let suffix = &old_path[module_path.len()..];
                if suffix.starts_with('.') {
                    warnings.push(format!(
                        "moved(\"{}\", \"{}\") renames content inside submodule '{}' which has its own layout; \
                         submodule layouts are read-only and won't be patched",
                        old_path, new_path, module_path
                    ));
                }
            }
        }
    }

    warnings
}

fn write_file_atomically(path: &Path, content: &str) -> anyhow::Result<()> {
    AtomicFile::new(path, OverwriteBehavior::AllowOverwrite)
        .write(|f| {
            f.write_all(content.as_bytes())?;
            f.flush()
        })
        .with_context(|| format!("Failed to write file atomically: {}", path.display()))?;
    Ok(())
}

fn apply_source_preserving_patches_to_file(
    pcb_path: &Path,
    pcb_content: &str,
    patches: &pcb_sexpr::PatchSet,
) -> anyhow::Result<()> {
    AtomicFile::new(pcb_path, OverwriteBehavior::AllowOverwrite)
        .write(|f| {
            let mut writer = std::io::BufWriter::new(f);
            patches.write_to(pcb_content, &mut writer)?;
            writer.flush()
        })
        .with_context(|| format!("Failed to write file atomically: {}", pcb_path.display()))?;
    Ok(())
}

fn apply_canonical_patches_to_file(
    pcb_path: &Path,
    pcb_content: &str,
    patches: &pcb_sexpr::PatchSet,
) -> anyhow::Result<()> {
    let patched = patches.apply(pcb_content);
    let canonical =
        pcb_sexpr::formatter::prettify(&patched, pcb_sexpr::formatter::FormatMode::Normal);
    write_file_atomically(pcb_path, &canonical)
}

#[derive(Debug, Clone)]
struct EmbeddedFilePayload {
    name: String,
    file_type: String,
    checksum: String,
    /// The `(data ...)` payload with whitespace removed. KiCad 9 and 10 write different
    /// checksums for the same file, so payloads, not checksums, tell whether two files match.
    data: String,
    span: pcb_sexpr::Span,
}

#[derive(Debug, Clone)]
struct SourceEmbeddedModel {
    checksum: String,
    data: String,
    file_text: String,
    source_path: PathBuf,
}

fn find_node_named_list_index(items: &[pcb_sexpr::Node<'_>], name: &str) -> Option<usize> {
    items.iter().position(|item| {
        item.as_list()
            .and_then(|list| list.first())
            .and_then(pcb_sexpr::Node::as_sym)
            == Some(name)
    })
}

fn find_node_child_list<'a>(
    items: &'a [pcb_sexpr::Node<'a>],
    name: &str,
) -> Option<&'a [pcb_sexpr::Node<'a>]> {
    items[find_node_named_list_index(items, name)?].as_list()
}

fn footprint_property<'a>(items: &'a [pcb_sexpr::Node<'a>], key: &str) -> Option<&'a str> {
    items.iter().skip(1).find_map(|item| {
        let list = item.as_list()?;
        (list.first()?.as_sym() == Some("property") && list.get(1)?.as_str() == Some(key))
            .then(|| list.get(2)?.as_str())?
    })
}

fn child_atom<'a>(items: &'a [pcb_sexpr::Node<'a>], name: &str) -> Option<&'a str> {
    find_node_child_list(items, name)?.get(1)?.as_atom()
}

fn embedded_file_payloads(
    items: &[pcb_sexpr::Node<'_>],
) -> anyhow::Result<Vec<EmbeddedFilePayload>> {
    let Some(embedded_files) = find_node_child_list(items, "embedded_files") else {
        return Ok(Vec::new());
    };

    embedded_files
        .iter()
        .skip(1)
        .filter_map(|node| {
            let file = node.as_list()?;
            (file.first().and_then(pcb_sexpr::Node::as_sym) == Some("file")).then_some((node, file))
        })
        .filter(|(_, file)| find_node_child_list(file, "data").is_some_and(|data| data.len() > 1))
        .map(|(node, file)| {
            let name = child_atom(file, "name")
                .with_context(|| "Embedded file is missing its name")?
                .to_string();
            let file_type = child_atom(file, "type")
                .with_context(|| format!("Embedded file `{name}` is missing its type"))?
                .to_string();
            let checksum = child_atom(file, "checksum")
                .with_context(|| {
                    format!("Embedded file `{name}` with data is missing its checksum")
                })?
                .to_ascii_uppercase();
            // The parser splits the payload at whitespace, so joining its atoms removes it.
            let data = find_node_child_list(file, "data")
                .unwrap_or_default()
                .iter()
                .skip(1)
                .filter_map(pcb_sexpr::Node::atom_text)
                .collect();

            Ok(EmbeddedFilePayload {
                name,
                file_type,
                checksum,
                data,
                span: node.span(),
            })
        })
        .collect()
}

/// Whether two `(data ...)` payloads hold the same file. Equal text is the common case; otherwise
/// decode both, since the same file can be compressed into different payloads.
fn same_model_data(a: &str, b: &str) -> bool {
    let decode = |data: &str| {
        pcb_sexpr::kicad::decode_embedded_payload(data.trim_matches('|').as_bytes()).ok()
    };
    a == b || decode(a).is_some_and(|a| Some(a) == decode(b))
}

fn source_footprint_path(
    footprint: &str,
    package_roots: &BTreeMap<String, PathBuf>,
) -> anyhow::Result<PathBuf> {
    if footprint.starts_with(pcb_sch::PACKAGE_URI_PREFIX) {
        pcb_sch::resolve_package_uri(footprint, package_roots)
    } else {
        Ok(PathBuf::from(footprint))
    }
}

/// The embedded models a source footprint file carries, by filename.
fn read_source_models(source_path: &Path) -> anyhow::Result<BTreeMap<String, SourceEmbeddedModel>> {
    let source = fs::read_to_string(source_path)
        .with_context(|| format!("Failed to read source footprint {}", source_path.display()))?;
    pcb_sexpr::kicad::footprint::validate_footprint_source(&source)
        .with_context(|| format!("Invalid source footprint {}", source_path.display()))?;
    let arena = pcb_sexpr::Arena::new();
    let root = arena
        .parse(&source)
        .with_context(|| format!("Failed to parse source footprint {}", source_path.display()))?;
    let root_items = root
        .as_list()
        .with_context(|| format!("Source footprint {} is not a list", source_path.display()))?;

    let mut models = BTreeMap::new();
    for file in embedded_file_payloads(root_items)? {
        if file.file_type != "model" {
            continue;
        }
        let file_text = source
            .get(file.span.start..file.span.end)
            .with_context(|| {
                format!(
                    "Embedded model `{}` has an invalid source span in {}",
                    file.name,
                    source_path.display()
                )
            })?
            .to_string();
        models.insert(
            file.name,
            SourceEmbeddedModel {
                checksum: file.checksum,
                data: file.data,
                file_text,
                source_path: source_path.to_path_buf(),
            },
        );
    }
    Ok(models)
}

/// Checksums of the model stubs in a board footprint's own `(embedded_files ...)`, by filename.
/// KiCad keeps the payload at board level, so these stubs carry no data.
fn footprint_model_checksums(items: &[pcb_sexpr::Node<'_>]) -> BTreeMap<String, String> {
    let Some(embedded_files) = find_node_child_list(items, "embedded_files") else {
        return BTreeMap::new();
    };
    embedded_files
        .iter()
        .skip(1)
        .filter_map(pcb_sexpr::Node::as_list)
        .filter(|file| file.first().and_then(pcb_sexpr::Node::as_sym) == Some("file"))
        .filter(|file| child_atom(file, "type") == Some("model"))
        .filter_map(|file| {
            Some((
                child_atom(file, "name")?.to_string(),
                child_atom(file, "checksum")?.to_ascii_uppercase(),
            ))
        })
        .collect()
}

/// Make board-level model payloads match the footprints the sync will replace, before KiCad
/// loads the board.
///
/// KiCad stores embedded files once per board, keyed by filename, and keeps the existing entry,
/// so a replaced footprint would otherwise keep the old model. A payload change under a filename
/// that any footprint staying on the board also uses (including footprints the sync does not
/// manage) is refused, since it would leave that footprint half one version.
fn refresh_board_embedded_models(
    pcb_path: &Path,
    schematic: &Schematic,
    sync_footprints: bool,
    diagnostics_pcb_path: &str,
    diagnostics: &mut pcb_zen_core::Diagnostics,
) -> anyhow::Result<()> {
    let board_source = fs::read_to_string(pcb_path)
        .with_context(|| format!("Failed to read PCB file: {}", pcb_path.display()))?;
    let arena = pcb_sexpr::Arena::new();
    let board = arena
        .parse(&board_source)
        .with_context(|| format!("Failed to parse PCB file: {}", pcb_path.display()))?;
    let board_items = board
        .as_list()
        .with_context(|| format!("PCB file {} is not a list", pcb_path.display()))?;

    let components: BTreeMap<String, &pcb_sch::Instance> = schematic
        .instances
        .iter()
        .filter(|(_, instance)| instance.kind == InstanceKind::Component)
        .map(|(instance_ref, instance)| (instance_ref.instance_path.join("."), instance))
        .collect();
    let keyed = extract_keyed_footprints(board).map_err(anyhow::Error::msg)?;
    let mut board_footprints: BTreeMap<String, &FootprintInfo> = BTreeMap::new();
    // Footprints the sync owns: managed ones, and ones with a `Path` but the wrong KIID path,
    // which it deletes. Only the managed ones it keeps stay on the board.
    let mut synced = HashSet::new();
    for (fp, path) in match_board_footprints(&keyed, components.keys()) {
        match path {
            BoardFootprintPath::Managed(path) => {
                board_footprints.insert(path, fp);
            }
            BoardFootprintPath::Unmanaged { .. } => {}
            BoardFootprintPath::Unknown => continue,
        }
        synced.insert(fp.span.start);
    }

    let mut source_models: HashMap<PathBuf, BTreeMap<String, SourceEmbeddedModel>> = HashMap::new();
    // Models the replaced footprints bring, by filename, with the footprint that brings each.
    let mut refreshed: BTreeMap<String, (SourceEmbeddedModel, String)> = BTreeMap::new();
    // Managed footprints that keep their board copy, by span start.
    let mut kept: HashMap<usize, (String, PathBuf)> = HashMap::new();
    for (path, instance) in &components {
        let Some(AttributeValue::String(footprint)) = instance.attributes.get("footprint") else {
            continue;
        };
        let source_path = source_footprint_path(footprint, &schematic.package_roots)
            .with_context(|| format!("Failed to resolve footprint path `{footprint}`"))?;
        if !source_models.contains_key(&source_path) {
            let models = read_source_models(&source_path)?;
            source_models.insert(source_path.clone(), models);
        }
        let label = instance
            .reference_designator
            .clone()
            .unwrap_or_else(|| path.clone());
        let (fpid, _) = schematic.kicad_footprint(instance)?;
        match board_footprints.get(path) {
            Some(fp) if !sync_footprints && fp.fpid.as_deref() == Some(fpid.as_str()) => {
                kept.insert(fp.span.start, (label, source_path));
            }
            _ => {
                for (name, model) in &source_models[&source_path] {
                    if let Some((existing, _)) = refreshed.get(name)
                        && !same_model_data(&existing.data, &model.data)
                    {
                        anyhow::bail!(
                            "Cannot synchronize embedded model `{name}`: source footprints {} and {} contain different payloads ({} and {})",
                            existing.source_path.display(),
                            model.source_path.display(),
                            existing.checksum,
                            model.checksum
                        );
                    }
                    refreshed
                        .entry(name.clone())
                        .or_insert_with(|| (model.clone(), label.clone()));
                }
            }
        }
    }

    let board_payloads: BTreeMap<String, EmbeddedFilePayload> =
        embedded_file_payloads(board_items)?
            .into_iter()
            .map(|file| (file.name.clone(), file))
            .collect();

    for node in board_items {
        let Some(items) = node.as_list() else {
            continue;
        };
        if items.first().and_then(pcb_sexpr::Node::as_sym) != Some("footprint") {
            continue;
        }
        let span_start = node.span().start;
        let kept_source = kept.get(&span_start);
        if synced.contains(&span_start) && kept_source.is_none() {
            continue;
        }
        let label = match kept_source {
            Some((label, _)) => label.clone(),
            None => footprint_property(items, "Reference")
                .unwrap_or("an unmanaged footprint")
                .to_string(),
        };
        let stubs = footprint_model_checksums(items);
        for name in stubs.keys() {
            if let Some((model, replacer)) = refreshed.get(name)
                && board_payloads
                    .get(name)
                    .is_some_and(|board_file| !same_model_data(&board_file.data, &model.data))
            {
                anyhow::bail!(
                    "Embedded model conflict: {replacer} takes its new footprint definition from the library, which changes embedded model `{name}`, but {label} keeps its board copy and uses the same model file. KiCad stores one model per filename, so {label} would end up with the new model on its old footprint. Move both footprints to one footprint version, or use a different STEP filename in the new version."
                );
            }
        }
        let Some((_, source_path)) = kept_source else {
            continue;
        };
        if let Some((name, _)) = stubs.iter().find(|(name, checksum)| {
            source_models[source_path].get(*name).is_some_and(|model| {
                match board_payloads.get(*name) {
                    Some(board_file) => !same_model_data(&board_file.data, &model.data),
                    None => model.checksum != **checksum,
                }
            })
        }) {
            diagnostics.diagnostics.push(Diagnostic::categorized(
                diagnostics_pcb_path,
                &format!(
                    "{label} keeps its board copy; the library model `{name}` changed (use --sync-footprints to replace)"
                ),
                "layout.sync.stale_footprint",
                EvalSeverity::Warning,
            ));
        }
    }

    let mut patches = pcb_sexpr::PatchSet::new();
    for (name, board_file) in &board_payloads {
        let Some((model, _)) = refreshed.get(name) else {
            continue;
        };
        if !same_model_data(&board_file.data, &model.data) {
            info!(
                "Refreshing embedded model {name}: {} -> {}",
                board_file.checksum, model.checksum
            );
            patches.replace_raw(board_file.span, model.file_text.clone());
        }
    }

    if !patches.is_empty() {
        apply_source_preserving_patches_to_file(pcb_path, &board_source, &patches)?;
    }

    Ok(())
}

fn embed_board_fonts_patch(
    board: &pcb_sexpr::Node<'_>,
) -> anyhow::Result<Option<(pcb_sexpr::Span, String)>> {
    let items = board
        .as_list()
        .context("PCB root is not an S-expression list")?;
    let flag = "(embedded_fonts yes)";
    match find_node_named_list_index(items, "embedded_fonts") {
        Some(index) => {
            let node = &items[index];
            let value = node
                .as_list()
                .and_then(|list| list.get(1))
                .and_then(pcb_sexpr::Node::as_atom);
            if value == Some("yes") {
                return Ok(None);
            }
            Ok(Some((node.span(), flag.to_string())))
        }
        None => {
            let close = board.span().end - 1;
            Ok(Some((
                pcb_sexpr::Span::new(close, close),
                format!("\t{flag}\n"),
            )))
        }
    }
}

/// Turn on KiCad's font embedding. KiCad stores the outline fonts a
/// board's text uses in the board itself whenever it saves with this flag
/// set, and the sync saves through KiCad, so the fonts the designer sees
/// travel with the layout and a release draws them exactly.
fn embed_board_fonts(pcb_path: &Path) -> anyhow::Result<()> {
    let board_source = fs::read_to_string(pcb_path)
        .with_context(|| format!("Failed to read PCB file: {}", pcb_path.display()))?;
    let arena = pcb_sexpr::Arena::new();
    let board = arena
        .parse(&board_source)
        .with_context(|| format!("Failed to parse PCB file: {}", pcb_path.display()))?;
    let Some((span, text)) = embed_board_fonts_patch(board)
        .with_context(|| format!("PCB file {} is not a list", pcb_path.display()))?
    else {
        return Ok(());
    };
    let mut patches = pcb_sexpr::PatchSet::new();
    patches.replace_raw(span, text);
    info!("Enabling font embedding in {}", pcb_path.display());
    apply_source_preserving_patches_to_file(pcb_path, &board_source, &patches)
}

/// The faces the board's text names that no embedded font answers to,
/// by the names `pcb step export` resolves faces with. KiCad embeds a
/// substitute when a face is not installed where the sync runs, or
/// nothing when it finds none, and either way the text is not drawn in
/// the font the designer chose.
fn unembedded_faces_in_board(
    pcb_path: &Path,
    board_source: &str,
    board: &pcb_sexpr::Node<'_>,
) -> anyhow::Result<Vec<String>> {
    let embedded = pcb_step::embedded_font_names(board_source.as_bytes()).with_context(|| {
        format!(
            "Failed to read the fonts embedded in {}",
            pcb_path.display()
        )
    })?;
    let mut faces = BTreeSet::new();
    board.walk(|node, ctx| {
        let Some(list) = node.as_list() else {
            return;
        };
        if list.first().and_then(pcb_sexpr::Node::as_sym) == Some("face")
            && ctx.parent_tag() == Some("font")
        {
            faces.extend(
                list.get(1)
                    .and_then(pcb_sexpr::Node::as_atom)
                    .map(str::to_string),
            );
        }
    });
    Ok(faces
        .into_iter()
        .filter(|face| !face.starts_with("KiCad") && !embedded.contains(&face.to_lowercase()))
        .collect())
}

#[cfg(test)]
fn unembedded_faces(pcb_path: &Path) -> anyhow::Result<Vec<String>> {
    let board_source = fs::read_to_string(pcb_path)
        .with_context(|| format!("Failed to read PCB file: {}", pcb_path.display()))?;
    let arena = pcb_sexpr::Arena::new();
    let board = arena
        .parse(&board_source)
        .with_context(|| format!("Failed to parse PCB file: {}", pcb_path.display()))?;
    unembedded_faces_in_board(pcb_path, &board_source, board)
}

/// Apply moved() path renames to a PCB file, then restore paths truncated by older syncs
fn apply_moved_paths(
    pcb_path: &Path,
    schematic: &Schematic,
    diagnostics_pcb_path: &str,
    diagnostics: &mut pcb_zen_core::Diagnostics,
) -> anyhow::Result<()> {
    let truncated_paths = moved::truncated_paths(schematic);
    if schematic.moved_paths.is_empty() && truncated_paths.is_empty() {
        return Ok(());
    }

    let mut pcb_content = fs::read_to_string(pcb_path)
        .with_context(|| format!("Failed to read PCB file: {}", pcb_path.display()))?;
    let mut renames = Vec::new();

    let (mut patches, needs_truncation_pass) = {
        let arena = pcb_sexpr::Arena::new();
        let board = arena
            .parse(&pcb_content)
            .with_context(|| format!("Failed to parse PCB file: {}", pcb_path.display()))?;
        let moved_patches = if schematic.moved_paths.is_empty() {
            pcb_sexpr::PatchSet::default()
        } else {
            let (patches, moved_renames) =
                compute_moved_paths_patches(board, &schematic.moved_paths);
            renames.extend(moved_renames);
            patches
        };
        if moved_patches.is_empty() && !truncated_paths.is_empty() {
            let (patches, restored) =
                moved::compute_truncated_path_patches(board, &truncated_paths);
            renames.extend(restored);
            (patches, false)
        } else {
            let needs_second_pass = !moved_patches.is_empty() && !truncated_paths.is_empty();
            (moved_patches, needs_second_pass)
        }
    };

    if needs_truncation_pass {
        pcb_content = patches.apply(&pcb_content);
        let arena = pcb_sexpr::Arena::new();
        let board = arena
            .parse(&pcb_content)
            .with_context(|| format!("Failed to parse PCB file: {}", pcb_path.display()))?;
        let (trunc_patches, restored) =
            moved::compute_truncated_path_patches(board, &truncated_paths);
        renames.extend(restored);
        patches = trunc_patches;
    }

    if renames.is_empty() {
        return Ok(());
    }

    if !patches.is_empty() {
        apply_source_preserving_patches_to_file(pcb_path, &pcb_content, &patches)?;
    } else if needs_truncation_pass {
        write_file_atomically(pcb_path, &pcb_content)?;
    }

    for (old_path, new_path) in &renames {
        diagnostics.diagnostics.push(Diagnostic::categorized(
            diagnostics_pcb_path,
            &format!("moved \"{}\" → \"{}\"", old_path, new_path),
            "layout.moved",
            EvalSeverity::Advice,
        ));
    }
    Ok(())
}

/// Detect and apply implicit net renames.
///
/// This is Phase 1.5: after explicit moved() renames, before Python sync.
/// Detects nets that were renamed without explicit moved() directives and
/// patches the layout file to update the net names.
fn repair_net_names(
    pcb_path: &Path,
    schematic: &Schematic,
    diagnostics_pcb_path: &str,
    diagnostics: &mut pcb_zen_core::Diagnostics,
) -> anyhow::Result<()> {
    let pcb_content = fs::read_to_string(pcb_path)
        .with_context(|| format!("Failed to read PCB file: {}", pcb_path.display()))?;
    let arena = pcb_sexpr::Arena::new();
    let board = arena
        .parse(&pcb_content)
        .with_context(|| format!("Failed to parse PCB file: {}", pcb_path.display()))?;

    let result = repair_nets::detect_implicit_renames(schematic, board)
        .context("Failed to detect implicit net renames")?;

    if result.renames.is_empty() && result.orphaned_layout_nets.is_empty() {
        return Ok(());
    }

    // Report orphaned layout-only nets as warnings
    for orphaned_net in &result.orphaned_layout_nets {
        let msg = format!(
            "\"{}\" not in netlist and could not be auto-resolved",
            orphaned_net
        );
        diagnostics.diagnostics.push(Diagnostic::categorized(
            diagnostics_pcb_path,
            &msg,
            "layout.orphaned_net",
            EvalSeverity::Warning,
        ));
    }

    if !result.renames.is_empty() {
        let (patches, _) = moved::compute_net_renames_patches(board, &result.renames);
        apply_source_preserving_patches_to_file(pcb_path, &pcb_content, &patches)?;

        // Only report implicit renames after the patch successfully applies.
        for (old_net, new_net) in &result.renames {
            let msg = format!("implicit rename \"{}\" -> \"{}\"", old_net, new_net);

            diagnostics.diagnostics.push(Diagnostic::categorized(
                diagnostics_pcb_path,
                &msg,
                "layout.implicit_rename",
                EvalSeverity::Advice,
            ));
        }
    }

    Ok(())
}

/// Extract the embedded lens module to a directory.
///
/// Writes all .py files from the embedded lens module to a "lens" subdirectory
/// under the given path, making it importable via PYTHONPATH.
fn extract_lens_module(base_path: &Path) -> AnyhowResult<PathBuf> {
    let lens_dir = base_path.join("lens");
    fs::create_dir_all(&lens_dir)
        .with_context(|| format!("Failed to create lens directory: {}", lens_dir.display()))?;

    // Extract all files from the embedded directory
    extract_dir_recursive(&LENS_MODULE, &lens_dir)?;

    Ok(base_path.to_path_buf())
}

/// Recursively extract files from an include_dir Dir to a filesystem path
fn extract_dir_recursive(dir: &Dir, target: &Path) -> AnyhowResult<()> {
    // Extract files
    for file in dir.files() {
        let file_path = target.join(file.path().file_name().unwrap());
        fs::write(&file_path, file.contents())
            .with_context(|| format!("Failed to write file: {}", file_path.display()))?;
    }

    // Recursively extract subdirectories (but skip 'tests' and 'tla')
    for subdir in dir.dirs() {
        let subdir_name = subdir.path().file_name().unwrap().to_str().unwrap();
        if subdir_name == "tests" || subdir_name == "tla" || subdir_name == "__pycache__" {
            continue;
        }

        let subdir_path = target.join(subdir_name);
        fs::create_dir_all(&subdir_path)?;
        extract_dir_recursive(subdir, &subdir_path)?;
    }

    Ok(())
}

/// Run the Python layout sync script
fn run_sync_script(
    paths: &LayoutPaths,
    lens_python_path: &Path,
    sync_footprints: bool,
) -> anyhow::Result<()> {
    let script = include_str!("scripts/update_layout_file.py");
    let mut builder = PythonScriptBuilder::new(script)
        .python_path(lens_python_path.to_str().unwrap())
        .arg("-j")
        .arg(paths.json_netlist.to_str().unwrap())
        .arg("-o")
        .arg(paths.pcb.to_str().unwrap())
        .arg("-s")
        .arg(paths.snapshot.to_str().unwrap())
        .arg("--diagnostics")
        .arg(paths.diagnostics.to_str().unwrap());

    if sync_footprints {
        builder = builder.arg("--sync-footprints");
    }

    let log_file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&paths.log)?;

    builder.log_file(log_file).run()
}

/// Check the checked-in KiCad layout against the schematic using a semantic effective-netlist
/// comparison. This is intentionally read-only: it does not run the Python sync pipeline and
/// ignores byte-level KiCad serialization churn.
pub fn check_layout_sync(
    schematic: &Schematic,
    diagnostics: &mut pcb_zen_core::Diagnostics,
) -> Result<Option<LayoutResult>, LayoutError> {
    let Some(layout_dir) = utils::resolve_layout_dir(schematic)? else {
        return Ok(None);
    };
    let kicad_files = utils::require_kicad_files(&layout_dir)?;
    let pcb_file = kicad_files.kicad_pcb();
    if !pcb_file.exists() {
        return Err(anyhow::anyhow!("Layout file not found: {}", pcb_file.display()).into());
    }

    let source_path = schematic
        .root_ref
        .as_ref()
        .map(|r| r.module.source_path.clone())
        .unwrap_or_default();
    let paths = utils::get_layout_paths_for_pcb(&layout_dir, pcb_file.clone());
    let diagnostics_pcb_path = pcb_file.to_string_lossy().to_string();

    let board_content = fs::read_to_string(&pcb_file)
        .with_context(|| format!("Failed to read PCB file: {}", pcb_file.display()))?;
    let arena = pcb_sexpr::Arena::new();
    let board = arena
        .parse(&board_content)
        .with_context(|| format!("Failed to parse PCB file: {}", pcb_file.display()))?;
    let expected = source_effective_netlist(schematic)?;
    let (actual, extraction_diagnostics) = layout_effective_netlist(board, &expected)?;
    let mut semantic_diffs = extraction_diagnostics;
    semantic_diffs.extend(diff_effective_netlists(&expected, &actual));

    for diff in semantic_diffs {
        diagnostics.diagnostics.push(Diagnostic::categorized(
            &diagnostics_pcb_path,
            &diff.message,
            diff.kind,
            match diff.severity {
                DiffSeverity::Warning => EvalSeverity::Warning,
                DiffSeverity::Error => EvalSeverity::Error,
            },
        ));
    }

    Ok(Some(LayoutResult {
        source_file: source_path,
        layout_dir,
        pcb_file: pcb_file.clone(),
        netlist_file: paths.netlist,
        snapshot_file: paths.snapshot,
        log_file: paths.log,
        diagnostics_file: paths.diagnostics,
        created: false,
    }))
}

/// Process a schematic and generate/update its layout files
///
/// When `options.check` is false (normal mode):
/// 1. Extract the layout path from the schematic's root instance attributes
/// 2. Create the layout directory if it doesn't exist
/// 3. Generate/update the netlist file
/// 4. Write the footprint library table
/// 5. Create or update the KiCad PCB file
///
/// When `options.check` is true:
/// - Runs the pure semantic layout sync check without mutating layout files
pub fn process_layout(
    schematic: &Schematic,
    options: LayoutOptions,
    diagnostics: &mut pcb_zen_core::Diagnostics,
) -> Result<Option<LayoutResult>, LayoutError> {
    if options.check {
        return check_layout_sync(schematic, diagnostics);
    }

    // Resolve layout directory
    let resolved_layout_dir = match utils::resolve_layout_dir(schematic)? {
        Some(path) => path,
        None => return Ok(None),
    };

    generate_layout_in(
        schematic,
        &resolved_layout_dir,
        options.sync_footprints,
        diagnostics,
    )
    .map(Some)
}

/// Generate or update a layout in an explicit directory.
///
/// This supports callers that need layout synchronization against a disposable
/// working copy instead of the directory declared by the schematic.
pub fn generate_layout_in(
    schematic: &Schematic,
    layout_dir: &Path,
    sync_footprints: bool,
    diagnostics: &mut pcb_zen_core::Diagnostics,
) -> Result<LayoutResult, LayoutError> {
    let layout_dir = layout_dir.to_path_buf();

    let source_path = schematic
        .root_ref
        .as_ref()
        .map(|r| r.module.source_path.clone())
        .unwrap_or_default();

    let layout_name =
        utils::extract_layout_name(schematic).context("Project() did not set layout_name")?;
    let kicad_files = utils::resolve_kicad_files(&layout_dir, &layout_name)?;
    let paths = utils::get_layout_paths_for_pcb(&layout_dir, kicad_files.kicad_pcb());
    let diagnostics_pcb_path = paths.pcb.to_string_lossy().to_string();

    debug!(
        "Generating layout for {} in {}",
        source_path.display(),
        layout_dir.display()
    );

    fs::create_dir_all(&layout_dir).with_context(|| {
        format!(
            "Failed to create layout directory: {}",
            layout_dir.display()
        )
    })?;

    // Write netlist files
    let netlist_content = pcb_sch::kicad_netlist::to_kicad_netlist(schematic)?;
    fs::write(&paths.netlist, netlist_content)
        .with_context(|| format!("Failed to write netlist: {}", paths.netlist.display()))?;

    utils::write_footprint_library_table(&layout_dir, schematic)?;

    // Write JSON netlist for Python script
    let json_content =
        utils::layout_json_netlist(schematic).context("Failed to serialize layout JSON netlist")?;
    fs::write(&paths.json_netlist, json_content).with_context(|| {
        format!(
            "Failed to write JSON netlist: {}",
            paths.json_netlist.display()
        )
    })?;

    let board_config = utils::extract_board_config(schematic);

    let pcb_exists = paths.pcb.exists();
    debug!(
        "{} layout file: {}",
        if pcb_exists { "Updating" } else { "Creating" },
        paths.pcb.display()
    );

    ensure_board_compatible_with_installed_kicad(&paths.pcb)?;

    // Check for moved() paths that can't be applied to submodule layouts (always warn)
    for warning in check_submodule_moved_paths(schematic) {
        diagnostics.diagnostics.push(Diagnostic::categorized(
            &diagnostics_pcb_path,
            &warning,
            "layout.moved",
            EvalSeverity::Warning,
        ));
    }

    // Apply moved() path renames and detect implicit net renames before sync
    if pcb_exists {
        // With the flag on before the sync saves, this run embeds the fonts.
        embed_board_fonts(&paths.pcb)?;
        apply_moved_paths(&paths.pcb, schematic, &diagnostics_pcb_path, diagnostics)?;
        repair_net_names(&paths.pcb, schematic, &diagnostics_pcb_path, diagnostics)?;
        // After moved() renames, so footprints match their source paths.
        refresh_board_embedded_models(
            &paths.pcb,
            schematic,
            sync_footprints,
            &diagnostics_pcb_path,
            diagnostics,
        )?;
    }

    // Extract lens module to temp directory for Python imports
    let lens_python_path =
        extract_lens_module(paths.temp_dir.path()).context("Failed to extract lens module")?;

    // Run the Python sync script
    run_sync_script(&paths, &lens_python_path, sync_footprints)?;

    let netclass_assignments = board_config
        .as_ref()
        .map(|config| build_netclass_assignments(schematic, config.netclasses()))
        .unwrap_or_default();
    patch_project_file(
        &paths.pcb.with_extension("kicad_pro"),
        board_config.as_ref(),
        &netclass_assignments,
        &layout_name,
    )?;

    // Read and parse the synced board once for font diagnostics, font embedding, and PCB patching.
    let pcb_content = fs::read_to_string(&paths.pcb)
        .with_context(|| format!("Failed to read PCB file: {}", paths.pcb.display()))?;
    let arena = pcb_sexpr::Arena::new();
    let board = arena
        .parse(&pcb_content)
        .with_context(|| format!("Failed to parse PCB file: {}", paths.pcb.display()))?;
    for face in unembedded_faces_in_board(&paths.pcb, &pcb_content, board)? {
        diagnostics.diagnostics.push(Diagnostic::categorized(
            &diagnostics_pcb_path,
            &format!(
                "Font \"{face}\" is not installed here, so the layout does not embed it and its text is drawn in a substitute; install the font and sync again"
            ),
            "layout.fonts",
            EvalSeverity::Warning,
        ));
    }
    let mut patches = build_pcb_patchset(
        board,
        board_config.as_ref(),
        &layout_name,
        &component_internal_connectivity_by_path(schematic),
    )?;
    // A board the sync just created gets the flag now, so the designer's
    // first save in KiCad embeds the fonts.
    if let Some((span, text)) = embed_board_fonts_patch(board)? {
        info!("Enabling font embedding in {}", paths.pcb.display());
        patches.replace_raw(span, text);
    }
    info!("Updating PCB settings in {}", paths.pcb.display());
    apply_canonical_patches_to_file(&paths.pcb, &pcb_content, &patches).map_err(|e| {
        LayoutError::StackupPatchingError(format!(
            "Failed to write updated PCB file {}: {}",
            paths.pcb.display(),
            e
        ))
    })?;
    info!("Successfully updated PCB settings");

    // Add sync diagnostics from JSON file
    if paths.diagnostics.exists() {
        let sync_diagnostics = LayoutSyncDiagnostics::from_file(&paths.diagnostics)?;
        for sync_diag in sync_diagnostics.diagnostics {
            diagnostics
                .diagnostics
                .push(sync_diag.to_diagnostic(&diagnostics_pcb_path));
        }
    }

    Ok(LayoutResult {
        source_file: source_path,
        layout_dir,
        pcb_file: paths.pcb.clone(),
        netlist_file: paths.netlist,
        snapshot_file: paths.snapshot,
        log_file: paths.log,
        diagnostics_file: paths.diagnostics,
        created: !pcb_exists,
    })
}

/// Utility functions
pub mod utils {
    use super::*;
    use pcb_sch::InstanceKind;
    use std::collections::HashMap;

    /// Resolve layout directory from schematic.
    /// Returns `Ok(None)` if no `layout_path` attribute is set.
    pub fn resolve_layout_dir(schematic: &Schematic) -> anyhow::Result<Option<PathBuf>> {
        let uri = schematic
            .root_ref
            .as_ref()
            .and_then(|r| schematic.instances.get(r))
            .and_then(|inst| inst.attributes.get(ATTR_LAYOUT_PATH))
            .and_then(|v| v.string());
        match uri {
            None => Ok(None),
            Some(s) => schematic
                .resolve_package_uri(s)
                .map(Some)
                .with_context(|| format!("Failed to resolve layout_path '{s}'")),
        }
    }

    #[derive(Debug, Clone)]
    pub struct KiCadLayoutFiles {
        /// KiCad project file path (`.kicad_pro`).
        pub kicad_pro: PathBuf,
    }

    impl KiCadLayoutFiles {
        /// The files of a project named `name` in `dir`.
        pub fn named(dir: &Path, name: &str) -> anyhow::Result<Self> {
            if name.trim().is_empty()
                || name != name.trim()
                || name.contains(['/', '\\'])
                || matches!(name, "." | "..")
            {
                anyhow::bail!("KiCad project name must be a non-empty file basename, got '{name}'");
            }
            Ok(Self {
                kicad_pro: dir.join(format!("{name}.kicad_pro")),
            })
        }

        pub fn name(&self) -> &str {
            self.kicad_pro
                .file_stem()
                .and_then(|stem| stem.to_str())
                .expect("KiCad project files are named from UTF-8 names")
        }

        pub fn kicad_pcb(&self) -> PathBuf {
            self.kicad_pro.with_extension("kicad_pcb")
        }

        pub fn kicad_sch(&self) -> PathBuf {
            self.kicad_pro.with_extension("kicad_sch")
        }

        pub fn kicad_prl(&self) -> PathBuf {
            self.kicad_pro.with_extension("kicad_prl")
        }

        pub fn kicad_dru(&self) -> PathBuf {
            self.kicad_pro.with_extension("kicad_dru")
        }

        /// Rename the project and its same-stem files to `name`. KiCad pairs a
        /// board, design rules or root schematic only with the same-stem
        /// `.kicad_pro`, so this also realigns a root schematic that drifted
        /// from its project. A root below the project directory stays put,
        /// since moving it would break its sheets' relative paths.
        pub fn rename(&self, name: &str) -> anyhow::Result<Self> {
            let dir = self
                .kicad_pro
                .parent()
                .context("KiCad project file has no parent directory")?;
            let renamed = Self::named(dir, name)?;
            let source = fs::read_to_string(&self.kicad_pro)
                .with_context(|| format!("Failed to read {}", self.kicad_pro.display()))?;
            let original: serde_json::Value = serde_json::from_str(&source)
                .with_context(|| format!("Failed to parse {}", self.kicad_pro.display()))?;
            let old_root_file = original
                .pointer("/schematic/top_level_sheets/0/filename")
                .and_then(serde_json::Value::as_str)
                .map_or_else(|| format!("{}.kicad_sch", self.name()), str::to_string);
            // KiCad writes sheet paths with either separator.
            let root_file = if old_root_file.contains(['/', '\\']) {
                old_root_file.clone()
            } else {
                format!("{name}.kicad_sch")
            };

            let mut project = original.clone();
            for (list, key) in [
                ("/schematic/top_level_sheets", "filename"),
                ("/diode/schematic_sheets", "parent_file"),
            ] {
                project
                    .pointer_mut(list)
                    .and_then(serde_json::Value::as_array_mut)
                    .into_iter()
                    .flatten()
                    .filter_map(|sheet| sheet.get_mut(key))
                    .filter(|file| file.as_str() == Some(old_root_file.as_str()))
                    .for_each(|file| *file = root_file.clone().into());
            }

            let moves = [
                (dir.join(&old_root_file), dir.join(&root_file)),
                (self.kicad_pcb(), renamed.kicad_pcb()),
                (self.kicad_dru(), renamed.kicad_dru()),
                (self.kicad_prl(), renamed.kicad_prl()),
                (self.kicad_pro.clone(), renamed.kicad_pro.clone()),
            ]
            .into_iter()
            .filter(|(from, to)| from != to && from.exists())
            .collect::<Vec<_>>();
            if moves.is_empty() && project == original {
                return Ok(renamed);
            }
            // A case-only rename targets the source itself on case-insensitive
            // filesystems.
            for (from, to) in &moves {
                anyhow::ensure!(
                    !to.exists() || same_file::is_same_file(from, to)?,
                    "Cannot rename KiCad project {} to '{name}': {} already exists",
                    self.kicad_pro.display(),
                    to.display()
                );
            }

            let mut moved = 0;
            let result = (|| {
                if project != original {
                    let mut next = serde_json::to_string_pretty(&project)?;
                    next.push('\n');
                    fs::write(&self.kicad_pro, next)
                        .with_context(|| format!("Failed to write {}", self.kicad_pro.display()))?;
                }
                for (from, to) in &moves {
                    fs::rename(from, to).with_context(|| {
                        format!("Failed to rename {} to {}", from.display(), to.display())
                    })?;
                    moved += 1;
                }
                anyhow::Ok(())
            })();
            let Err(error) = result else {
                return Ok(renamed);
            };
            let rollback = moves[..moved]
                .iter()
                .rev()
                .try_for_each(|(from, to)| fs::rename(to, from))
                .and_then(|()| fs::write(&self.kicad_pro, &source));
            Err(match rollback {
                Ok(()) => error.context("restored the original KiCad project files"),
                Err(rollback) => {
                    error.context(format!("restoring the project also failed: {rollback}"))
                }
            })
        }
    }

    /// Discover KiCad files in a layout directory by finding a single `.kicad_pro` file.
    ///
    /// The `.kicad_pcb` path is derived from the project file name. This avoids
    /// false ambiguity from KiCad autosave files like `_autosave-layout.kicad_pcb`.
    pub fn discover_kicad_files(layout_dir: &Path) -> anyhow::Result<Option<KiCadLayoutFiles>> {
        if !layout_dir.exists() {
            return Ok(None);
        }
        if !layout_dir.is_dir() {
            anyhow::bail!("Path is not a directory: {}", layout_dir.display());
        }

        let mut pro_path: Option<PathBuf> = None;
        for entry in fs::read_dir(layout_dir)
            .with_context(|| format!("Failed to read {}", layout_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("kicad_pro") {
                continue;
            }
            anyhow::ensure!(
                fs::metadata(&path)
                    .with_context(|| format!("Failed to inspect {}", path.display()))?
                    .is_file(),
                "KiCad project is not a regular file: {}",
                path.display()
            );
            if pro_path.replace(path).is_some() {
                anyhow::bail!(
                    "Multiple .kicad_pro files found in {}",
                    layout_dir.display()
                );
            }
        }

        Ok(pro_path.map(|p| KiCadLayoutFiles { kicad_pro: p }))
    }

    /// Require a discoverable KiCad layout in `layout_dir`.
    pub fn require_kicad_files(layout_dir: &Path) -> anyhow::Result<KiCadLayoutFiles> {
        discover_kicad_files(layout_dir)?
            .ok_or_else(|| anyhow::anyhow!("No .kicad_pro file found in {}", layout_dir.display()))
    }

    /// The existing project in `layout_dir`, or a new one named `name`.
    pub fn resolve_kicad_files(layout_dir: &Path, name: &str) -> anyhow::Result<KiCadLayoutFiles> {
        match discover_kicad_files(layout_dir)? {
            Some(existing) => Ok(existing),
            None => KiCadLayoutFiles::named(layout_dir, name),
        }
    }

    /// Get all the file paths that would be generated for a layout, with explicit PCB path.
    pub fn get_layout_paths_for_pcb(layout_dir: &Path, pcb_path: PathBuf) -> LayoutPaths {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp directory for netlist");
        let json_netlist = temp_dir.path().join("netlist.json");
        let diagnostics = temp_dir.path().join("diagnostics.layout.json");
        LayoutPaths {
            netlist: layout_dir.join("default.net"),
            pcb: pcb_path,
            snapshot: layout_dir.join("snapshot.layout.json"),
            log: layout_dir.join("layout.log"),
            json_netlist,
            diagnostics,
            temp_dir,
        }
    }

    /// Extract and parse board config from schematic's root instance attributes
    pub fn extract_board_config(schematic: &Schematic) -> Option<BoardConfig> {
        let root = schematic.instances.get(schematic.root_ref.as_ref()?)?;

        // Find board_config.* property (prefer "default")
        let config_json = root
            .attributes
            .iter()
            .filter(|(k, _)| k.starts_with("board_config."))
            .find(|(k, _)| k == &"board_config.default")
            .or_else(|| {
                root.attributes
                    .iter()
                    .find(|(k, _)| k.starts_with("board_config."))
            })
            .and_then(|(_, v)| v.string())?;

        BoardConfig::from_json_str(config_json).ok()
    }

    pub fn extract_layout_name(schematic: &Schematic) -> Option<String> {
        schematic
            .instances
            .get(schematic.root_ref.as_ref()?)?
            .attributes
            .get("layout_name")
            .and_then(|v| v.string())
            .map(str::to_string)
    }

    /// Serialize the schematic to JSON for Python layout sync, enriching every instance
    /// with its `instance_path` and component instances with a derived `footprint_fpid`
    /// field while preserving the original authored `attributes.footprint` value.
    pub fn layout_json_netlist(schematic: &Schematic) -> anyhow::Result<String> {
        let mut json: serde_json::Value = serde_json::from_str(
            &schematic
                .to_json()
                .context("Failed to serialize schematic")?,
        )?;

        let instances = json
            .get_mut("instances")
            .and_then(serde_json::Value::as_object_mut)
            .context("Schematic JSON missing instances object")?;

        for (inst_ref, inst) in &schematic.instances {
            let instance = instances
                .get_mut(&inst_ref.to_string())
                .and_then(serde_json::Value::as_object_mut)
                .with_context(|| format!("Missing instance in JSON: {inst_ref}"))?;
            instance.insert(
                "instance_path".to_string(),
                serde_json::Value::String(inst_ref.instance_path.join(".")),
            );

            if inst.kind != InstanceKind::Component {
                continue;
            }
            instance.insert(
                "kicad_value".to_string(),
                serde_json::Value::String(inst.kicad_value()),
            );

            let (footprint_fpid, _) = schematic
                .kicad_footprint(inst)
                .with_context(|| format!("component {inst_ref}"))?;

            instance.insert(
                "footprint_fpid".to_string(),
                serde_json::Value::String(footprint_fpid),
            );
        }

        serde_json::to_string(&json).context("Failed to serialize enriched layout JSON")
    }

    /// Write the fp-lib-table for every footprint library the schematic uses.
    pub fn write_footprint_library_table(
        layout_dir: &Path,
        schematic: &Schematic,
    ) -> anyhow::Result<()> {
        let fp_libs = schematic
            .instances
            .values()
            .filter(|inst| inst.kind == InstanceKind::Component)
            .map(|inst| schematic.kicad_footprint(inst))
            .collect::<anyhow::Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(_, lib)| lib)
            .collect::<HashMap<_, _>>();

        // Canonicalize the layout directory to avoid symlink issues on macOS
        let canonical_layout_dir = layout_dir
            .canonicalize()
            .unwrap_or_else(|_| layout_dir.to_path_buf());
        write_fp_lib_table(&canonical_layout_dir, &fp_libs)
            .with_context(|| format!("Failed to write fp-lib-table for {}", layout_dir.display()))
    }
}

#[cfg(test)]
mod diff_tests {
    use super::*;
    use pcb_sch::{Instance, InstanceRef, ModuleRef, Schematic};
    use serde_json::Value;
    use std::path::PathBuf;

    #[test]
    fn layout_json_netlist_adds_derived_footprint_fpid() -> anyhow::Result<()> {
        let mut schematic = Schematic::new();
        schematic.package_roots.insert(
            "gitlab.com/example/libs/footprints@10.0.3".to_string(),
            PathBuf::from("/tmp/vendor/gitlab.com/example/libs/footprints/10.0.3"),
        );

        let module_ref = ModuleRef::new("/tmp/demo.zen", "<root>");
        let component_ref = InstanceRef::new(module_ref.clone(), vec!["R".into()]);

        let mut component = Instance::component(module_ref);
        component.reference_designator = Some("R1".to_string());
        component.attributes.insert(
            "footprint".into(),
            AttributeValue::String(
                "package://gitlab.com/example/libs/footprints@10.0.3/Resistor_SMD.pretty/R_0603_1608Metric.kicad_mod"
                    .to_string(),
            ),
        );
        component.internal_connectivity = pcb_sch::InternalConnectivity::new(
            true,
            [std::collections::BTreeSet::from([
                "1".to_string(),
                "3".to_string(),
            ])],
        );

        schematic.add_instance(component_ref.clone(), component);

        let json: Value = serde_json::from_str(&utils::layout_json_netlist(&schematic)?)?;
        let instance = &json["instances"][component_ref.to_string()];

        assert_eq!(
            instance["attributes"]["footprint"]["String"],
            "package://gitlab.com/example/libs/footprints@10.0.3/Resistor_SMD.pretty/R_0603_1608Metric.kicad_mod"
        );
        assert_eq!(
            instance["footprint_fpid"],
            "example_libs_footprints_Resistor_SMD@10.0.3:R_0603_1608Metric"
        );
        assert_eq!(
            instance["internal_connectivity"]["duplicate_numbers_are_jumpers"],
            true
        );
        assert_eq!(instance["internal_connectivity"]["groups"][0][0], "1");
        assert_eq!(instance["internal_connectivity"]["groups"][0][1], "3");

        Ok(())
    }
}

/// Build netclass assignments from net impedance properties
fn build_netclass_assignments(
    schematic: &Schematic,
    netclasses: &[NetClass],
) -> HashMap<String, String> {
    const TOLERANCE: f64 = 0.05; // +/-5%

    let mut assignments = HashMap::new();

    for (net_name, net) in &schematic.nets {
        let diff_impedance = net
            .properties
            .get("differential_impedance")
            .and_then(AttributeValue::physical)
            .and_then(|pv| {
                (pv.unit == pcb_sch::PhysicalUnit::Ohms.into())
                    .then(|| pv.nominal.to_f64())
                    .flatten()
            });

        let se_impedance = net
            .properties
            .get("impedance")
            .and_then(AttributeValue::physical)
            .and_then(|pv| {
                (pv.unit == pcb_sch::PhysicalUnit::Ohms.into())
                    .then(|| pv.nominal.to_f64())
                    .flatten()
            });

        if let Some(imp) = diff_impedance {
            if let Some((nc, _)) = netclasses
                .iter()
                .filter_map(|nc| {
                    let target = nc.differential_pair_impedance_ohms()?;
                    let error: f64 = ((imp - target) / target).abs();
                    (error <= TOLERANCE).then_some((nc, error))
                })
                .min_by(|(_, e1), (_, e2)| e1.partial_cmp(e2).unwrap())
            {
                assignments.insert(net_name.clone(), nc.name.clone());
            }
        } else if let Some(imp) = se_impedance
            && let Some((nc, _)) = netclasses
                .iter()
                .filter_map(|nc| {
                    let target = nc.single_ended_impedance_ohms()?;
                    let error: f64 = ((imp - target) / target).abs();
                    (error <= TOLERANCE).then_some((nc, error))
                })
                .min_by(|(_, e1), (_, e2)| e1.partial_cmp(e2).unwrap())
        {
            assignments.insert(net_name.clone(), nc.name.clone());
        }
    }

    assignments
}

fn patch_project_file(
    pro_path: &Path,
    board_config: Option<&BoardConfig>,
    assignments: &HashMap<String, String>,
    layout_name: &str,
) -> AnyhowResult<()> {
    info!("Updating project settings in {}", pro_path.display());
    kicad_project_patch::patch_kicad_pro(pro_path, board_config, assignments, layout_name)
}

#[cfg(test)]
fn patch_pcb_file(
    pcb_path: &Path,
    board_config: Option<&BoardConfig>,
    layout_name: &str,
    internal_connectivity_by_path: &BTreeMap<String, pcb_sch::InternalConnectivity>,
) -> Result<(), LayoutError> {
    let pcb_content = fs::read_to_string(pcb_path).map_err(|e| {
        LayoutError::StackupPatchingError(format!("Failed to read PCB file: {}", e))
    })?;

    let arena = pcb_sexpr::Arena::new();
    let board = arena.parse(&pcb_content).map_err(|e| {
        LayoutError::StackupPatchingError(format!("Failed to parse PCB file: {}", e))
    })?;

    let patches = build_pcb_patchset(
        board,
        board_config,
        layout_name,
        internal_connectivity_by_path,
    )?;
    info!("Updating PCB settings in {}", pcb_path.display());
    apply_canonical_patches_to_file(pcb_path, &pcb_content, &patches).map_err(|e| {
        LayoutError::StackupPatchingError(format!(
            "Failed to write updated PCB file {}: {}",
            pcb_path.display(),
            e
        ))
    })?;
    info!("Successfully updated PCB settings");

    Ok(())
}

fn build_pcb_patchset(
    board: &pcb_sexpr::Node<'_>,
    board_config: Option<&BoardConfig>,
    layout_name: &str,
    internal_connectivity_by_path: &BTreeMap<String, pcb_sch::InternalConnectivity>,
) -> Result<pcb_sexpr::PatchSet, LayoutError> {
    let mut patches = build_title_block_patchset(board)?;
    patches.extend(build_board_properties_patchset(board, layout_name)?);
    patches.extend(build_footprint_internal_connectivity_patchset(
        board,
        internal_connectivity_by_path,
    )?);

    if let Some(stackup) = board_config.and_then(|config| config.stackup.as_ref()) {
        let board_thickness_iu = stackup_thickness_iu(stackup);
        let user_layers = board_config.map_or(4, |config| config.num_user_layers);
        let layers = stackup.generate_layers_expr(user_layers);
        let stackup = stackup.generate_stackup_expr();
        patches.extend(build_stackup_patchset(
            board,
            &layers,
            &stackup,
            board_thickness_iu,
        )?);
    }

    if let Some(constraints) = board_config
        .and_then(|config| config.design_rules.as_ref())
        .and_then(|rules| rules.constraints.as_ref())
    {
        patches.extend(build_setup_rules_patchset(board, constraints)?);
    }

    Ok(patches)
}

fn build_setup_rules_patchset(
    board: &pcb_sexpr::Node<'_>,
    constraints: &serde_json::Value,
) -> Result<pcb_sexpr::PatchSet, LayoutError> {
    let setup = board.find_list("setup").ok_or_else(|| {
        LayoutError::StackupPatchingError("PCB file is missing (setup ...) section".to_string())
    })?;
    let mut patches = pcb_sexpr::PatchSet::new();
    // Missing rules go after the previous rule, else after the stackup, else first.
    let stackup = find_node_named_list_index(setup, "stackup").unwrap_or(0);
    let mut insert_at = setup[stackup].span().end;
    for (path, key, written_when_zero) in kicad_project_patch::SETUP_RULES {
        let span = find_node_named_list_index(setup, key)
            .map_or(pcb_sexpr::Span::new(insert_at, insert_at), |i| {
                setup[i].span()
            });
        insert_at = span.end;
        let Some(iu) = path
            .iter()
            .try_fold(constraints, |value, key| value.get(key))
            .and_then(serde_json::Value::as_f64)
            .and_then(PcbIu::from_mm)
        else {
            continue;
        };
        let text = if iu.0 != 0 || *written_when_zero {
            format!(" ({key} {})", iu.to_kicad_mm_text())
        } else {
            String::new()
        };
        patches.replace_raw(span, text);
    }
    Ok(patches)
}

fn component_internal_connectivity_by_path(
    schematic: &Schematic,
) -> BTreeMap<String, pcb_sch::InternalConnectivity> {
    schematic
        .instances
        .iter()
        .filter(|(_, instance)| instance.kind == InstanceKind::Component)
        .map(|(instance_ref, instance)| {
            (
                instance_ref.instance_path.join("."),
                instance.internal_connectivity.clone(),
            )
        })
        .collect()
}

fn build_footprint_internal_connectivity_patchset(
    board: &pcb_sexpr::Node<'_>,
    internal_connectivity_by_path: &BTreeMap<String, pcb_sch::InternalConnectivity>,
) -> Result<pcb_sexpr::PatchSet, LayoutError> {
    let root_items = board.as_list().ok_or_else(|| {
        LayoutError::StackupPatchingError("PCB root is not an S-expression list".to_string())
    })?;
    if root_items.first().and_then(pcb_sexpr::Node::as_sym) != Some("kicad_pcb") {
        return Err(LayoutError::StackupPatchingError(
            "PCB root must start with (kicad_pcb ...)".to_string(),
        ));
    }

    let mut patches = pcb_sexpr::PatchSet::new();
    for item in root_items.iter().skip(1) {
        let Some(footprint) = item.as_list() else {
            continue;
        };
        if footprint.first().and_then(pcb_sexpr::Node::as_sym) != Some("footprint") {
            continue;
        }

        // Managed footprints carry the schematic component path in their "Path"
        // property (written by the lens, which runs before this postprocess).
        let Some(connectivity) = footprint_property(footprint, "Path")
            .and_then(|path| internal_connectivity_by_path.get(path))
        else {
            continue;
        };

        // KiCad 10 writes the boolean on every footprint, so rewrite it in place
        // when present but only insert it when true.
        let duplicate_text = format!(
            "(duplicate_pad_numbers_are_jumpers {})",
            if connectivity.duplicate_numbers_are_jumpers {
                "yes"
            } else {
                "no"
            }
        );
        match direct_child_node(footprint, "duplicate_pad_numbers_are_jumpers") {
            Some(node) => patches.replace_raw(node.span(), duplicate_text),
            None if connectivity.duplicate_numbers_are_jumpers => {
                insert_footprint_child(&mut patches, footprint, &duplicate_text);
            }
            None => {}
        }

        // Groups are written only when non-empty, matching KiCad's board writer.
        let groups_text = (!connectivity.groups.is_empty())
            .then(|| format_jumper_pad_groups(&connectivity.groups));
        match (
            direct_child_node(footprint, "jumper_pad_groups"),
            groups_text,
        ) {
            (Some(node), Some(text)) => patches.replace_raw(node.span(), text),
            (Some(node), None) => patches.replace_raw(node.span(), String::new()),
            (None, Some(text)) => insert_footprint_child(&mut patches, footprint, &text),
            (None, None) => {}
        }
    }

    Ok(patches)
}

fn insert_footprint_child(
    patches: &mut pcb_sexpr::PatchSet,
    footprint: &[pcb_sexpr::Node<'_>],
    text: &str,
) {
    let at = footprint_internal_connectivity_insert_at(footprint);
    patches.replace_raw(pcb_sexpr::Span::new(at, at), format!("\n\t\t{text}"));
}

fn direct_child_node<'a>(
    parent: &'a [pcb_sexpr::Node<'a>],
    name: &str,
) -> Option<&'a pcb_sexpr::Node<'a>> {
    let rest = parent.get(1..)?;
    Some(&rest[find_node_named_list_index(rest, name)?])
}

fn footprint_internal_connectivity_insert_at(footprint: &[pcb_sexpr::Node<'_>]) -> usize {
    let mut insert_at = footprint
        .get(1)
        .map(|node| node.span().end)
        .or_else(|| footprint.first().map(|node| node.span().end))
        .unwrap_or_default();

    for item in footprint.iter().skip(2) {
        let tag = item
            .as_list()
            .and_then(|child| child.first())
            .and_then(pcb_sexpr::Node::as_sym);
        // KiCad's board writer emits the jumper nodes right after these, in this
        // order: attr, stackup, private_layers, net_tie_pad_groups.
        if matches!(
            tag,
            Some("property" | "attr" | "stackup" | "private_layers" | "net_tie_pad_groups")
        ) {
            insert_at = item.span().end;
        }
    }

    insert_at
}

fn format_jumper_pad_groups(groups: &[std::collections::BTreeSet<String>]) -> String {
    let mut group_items = vec![pcb_sexpr::Sexpr::symbol("jumper_pad_groups")];
    for group in groups {
        group_items.push(pcb_sexpr::Sexpr::list(
            group.iter().map(pcb_sexpr::Sexpr::string).collect(),
        ));
    }

    pcb_sexpr::Sexpr::list(group_items).to_string()
}

fn build_board_properties_patchset(
    board: &pcb_sexpr::Node<'_>,
    layout_name: &str,
) -> Result<pcb_sexpr::PatchSet, LayoutError> {
    let root_items = board.as_list().ok_or_else(|| {
        LayoutError::StackupPatchingError("PCB root is not an S-expression list".to_string())
    })?;
    if root_items.first().and_then(pcb_sexpr::Node::as_sym) != Some("kicad_pcb") {
        return Err(LayoutError::StackupPatchingError(
            "PCB root must start with (kicad_pcb ...)".to_string(),
        ));
    }

    // KiCad keeps board properties in a map and writes them sorted by name, so
    // each one goes where KiCad's next save would put it.
    let properties = root_items
        .iter()
        .filter_map(|item| {
            let items = item.as_list()?;
            (items.first()?.as_sym()? == "property").then_some(())?;
            Some((items.get(1)?.as_str()?, item))
        })
        .collect::<Vec<_>>();
    let after_header = root_items
        .iter()
        .rev()
        .find_map(|item| {
            let items = item.as_list()?;
            match items.first().and_then(pcb_sexpr::Node::as_sym) {
                Some("setup" | "layers" | "general") => Some(item.span().end),
                _ => None,
            }
        })
        .unwrap_or_else(|| board.span().end.saturating_sub(1));

    let mut patches = pcb_sexpr::PatchSet::new();
    let mut inserted = BTreeMap::<usize, String>::new();
    for (name, value) in [
        ("PCB_GIT_HASH", PCB_GIT_HASH_PLACEHOLDER),
        ("PCB_NAME", layout_name),
        ("PCB_VERSION", PCB_VERSION_PLACEHOLDER),
    ] {
        if let Some((_, item)) = properties.iter().find(|(existing, _)| *existing == name) {
            if let Some(value_node) = item.as_list().and_then(|items| items.get(2)) {
                patches.replace_string(value_node.span(), value);
            }
            continue;
        }

        let property = pcb_sexpr::Sexpr::list(vec![
            pcb_sexpr::Sexpr::symbol("property"),
            pcb_sexpr::Sexpr::string(name),
            pcb_sexpr::Sexpr::string(value),
        ]);
        let (at, text) = match properties.iter().find(|(existing, _)| *existing > name) {
            Some((_, next)) => (next.span().start, format!("{property}\n")),
            None => (
                properties
                    .last()
                    .map_or(after_header, |(_, last)| last.span().end),
                format!("\n{property}"),
            ),
        };
        inserted.entry(at).or_default().push_str(&text);
    }

    for (at, text) in inserted {
        patches.replace_raw(pcb_sexpr::Span::new(at, at), text);
    }

    Ok(patches)
}

fn build_title_block_patchset(
    board: &pcb_sexpr::Node<'_>,
) -> Result<pcb_sexpr::PatchSet, LayoutError> {
    let root_items = board.as_list().ok_or_else(|| {
        LayoutError::StackupPatchingError("PCB root is not an S-expression list".to_string())
    })?;
    if root_items.first().and_then(pcb_sexpr::Node::as_sym) != Some("kicad_pcb") {
        return Err(LayoutError::StackupPatchingError(
            "PCB root must start with (kicad_pcb ...)".to_string(),
        ));
    }

    let mut patches = pcb_sexpr::PatchSet::new();
    let title_expr = pcb_sexpr::Sexpr::list(vec![
        pcb_sexpr::Sexpr::symbol("title"),
        pcb_sexpr::Sexpr::string("${PCB_NAME}"),
    ]);
    let date_expr = pcb_sexpr::Sexpr::list(vec![
        pcb_sexpr::Sexpr::symbol("date"),
        pcb_sexpr::Sexpr::string("${CURRENT_DATE}"),
    ]);
    let rev_expr = pcb_sexpr::Sexpr::list(vec![
        pcb_sexpr::Sexpr::symbol("rev"),
        pcb_sexpr::Sexpr::string("${PCB_VERSION}"),
    ]);

    if let Some(title_block_idx) = find_node_named_list_index(root_items, "title_block") {
        let title_block_node = root_items.get(title_block_idx).ok_or_else(|| {
            LayoutError::StackupPatchingError("Invalid title_block span in PCB file".to_string())
        })?;
        let mut updated_title_block = title_block_node.to_sexpr();
        let title_block_items = updated_title_block.as_list_mut().ok_or_else(|| {
            LayoutError::StackupPatchingError("title_block section is not a list".to_string())
        })?;

        // KiCad writes title, date and rev first, in that order.
        let mut at = 1;
        for (name, expr) in [
            ("title", title_expr.clone()),
            ("date", date_expr.clone()),
            ("rev", rev_expr.clone()),
        ] {
            match pcb_sexpr::find_named_list_index(title_block_items, name) {
                Some(index) => {
                    title_block_items[index] = expr;
                    at = index + 1;
                }
                None => {
                    title_block_items.insert(at, expr);
                    at += 1;
                }
            }
        }

        patches.replace_raw(title_block_node.span(), updated_title_block.to_string());
    } else {
        let title_block = pcb_sexpr::Sexpr::list(vec![
            pcb_sexpr::Sexpr::symbol("title_block"),
            title_expr,
            date_expr,
            rev_expr,
        ]);
        let insert_pos = if let Some(layers_idx) = find_node_named_list_index(root_items, "layers")
        {
            root_items
                .get(layers_idx.saturating_sub(1))
                .map(|node| node.span().end)
                .unwrap_or(board.span().end.saturating_sub(1))
        } else {
            board.span().end.saturating_sub(1)
        };

        patches.replace_raw(
            pcb_sexpr::Span::new(insert_pos, insert_pos),
            title_block.to_string(),
        );
    }

    Ok(patches)
}

const PCB_IU_PER_MM: f64 = 1_000_000.0;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct PcbIu(i64);

impl PcbIu {
    fn from_mm(mm: f64) -> Option<Self> {
        let scaled = mm * PCB_IU_PER_MM;
        if !scaled.is_finite() || scaled < i64::MIN as f64 || scaled > i64::MAX as f64 {
            return None;
        }

        Some(Self(scaled.round() as i64))
    }

    fn to_kicad_mm_text(self) -> String {
        let sign = if self.0 < 0 { "-" } else { "" };
        let abs = self.0.unsigned_abs();
        let whole = abs / 1_000_000;
        let frac = abs % 1_000_000;

        if frac == 0 {
            return format!("{sign}{whole}");
        }

        let mut frac_text = format!("{frac:06}");
        while frac_text.ends_with('0') {
            frac_text.pop();
        }

        format!("{sign}{whole}.{frac_text}")
    }
}

fn build_stackup_patchset(
    board: &pcb_sexpr::Node<'_>,
    layers: &pcb_sexpr::Sexpr,
    stackup: &pcb_sexpr::Sexpr,
    board_thickness_iu: Option<PcbIu>,
) -> Result<pcb_sexpr::PatchSet, LayoutError> {
    let root_items = board.as_list().ok_or_else(|| {
        LayoutError::StackupPatchingError("PCB root is not an S-expression list".to_string())
    })?;
    if root_items.first().and_then(pcb_sexpr::Node::as_sym) != Some("kicad_pcb") {
        return Err(LayoutError::StackupPatchingError(
            "PCB root must start with (kicad_pcb ...)".to_string(),
        ));
    }

    let mut patches = pcb_sexpr::PatchSet::new();

    let layers_idx = find_node_named_list_index(root_items, "layers").ok_or_else(|| {
        LayoutError::StackupPatchingError("PCB file is missing (layers ...) section".to_string())
    })?;
    let layers_span = root_items
        .get(layers_idx)
        .ok_or_else(|| {
            LayoutError::StackupPatchingError("Invalid layers span in PCB file".to_string())
        })?
        .span();
    patches.replace_raw(layers_span, layers.to_string());
    patches.extend(
        pcb_sexpr::board::build_prune_items_not_in_layers_patchset(board, layers)
            .map_err(LayoutError::StackupPatchingError)?,
    );

    let setup_idx = find_node_named_list_index(root_items, "setup").ok_or_else(|| {
        LayoutError::StackupPatchingError("PCB file is missing (setup ...) section".to_string())
    })?;
    let setup_node = root_items.get(setup_idx).ok_or_else(|| {
        LayoutError::StackupPatchingError("Invalid setup span in PCB file".to_string())
    })?;
    let setup_items = setup_node.as_list().ok_or_else(|| {
        LayoutError::StackupPatchingError("setup section is not a list".to_string())
    })?;
    if let Some(stackup_idx) = find_node_named_list_index(setup_items, "stackup") {
        let stackup_span = setup_items
            .get(stackup_idx)
            .ok_or_else(|| {
                LayoutError::StackupPatchingError("Invalid stackup span in PCB file".to_string())
            })?
            .span();
        patches.replace_raw(stackup_span, stackup.to_string());
    } else {
        // KiCad writes the stackup first. Insert it so other patches can edit the section.
        let at = setup_items[0].span().end;
        patches.replace_raw(pcb_sexpr::Span::new(at, at), format!(" {stackup}"));
    }

    if let Some(board_thickness_iu) = board_thickness_iu {
        let general_idx = find_node_named_list_index(root_items, "general").ok_or_else(|| {
            LayoutError::StackupPatchingError(
                "PCB file is missing (general ...) section".to_string(),
            )
        })?;
        let general_node = root_items.get(general_idx).ok_or_else(|| {
            LayoutError::StackupPatchingError("Invalid general span in PCB file".to_string())
        })?;
        let general_items = general_node.as_list().ok_or_else(|| {
            LayoutError::StackupPatchingError("general section is not a list".to_string())
        })?;

        let thickness = pcb_sexpr::Sexpr::list(vec![
            pcb_sexpr::Sexpr::symbol("thickness"),
            pcb_sexpr::Sexpr::symbol(board_thickness_iu.to_kicad_mm_text()),
        ]);

        if let Some(thickness_idx) = find_node_named_list_index(general_items, "thickness") {
            let thickness_span = general_items
                .get(thickness_idx)
                .ok_or_else(|| {
                    LayoutError::StackupPatchingError(
                        "Invalid thickness span in PCB file".to_string(),
                    )
                })?
                .span();
            patches.replace_raw(thickness_span, thickness.to_string());
        } else {
            let mut new_general = general_node.to_sexpr();
            let general_items = new_general.as_list_mut().ok_or_else(|| {
                LayoutError::StackupPatchingError("general section is not a list".to_string())
            })?;
            general_items.insert(1, thickness);
            patches.replace_raw(general_node.span(), new_general.to_string());
        }
    }

    Ok(patches)
}

fn stackup_thickness_iu(stackup: &Stackup) -> Option<PcbIu> {
    stackup.kicad_board_thickness().and_then(PcbIu::from_mm)
}

#[cfg(test)]
mod tests {
    use super::{
        PCB_GIT_HASH_PLACEHOLDER, PCB_VERSION_PLACEHOLDER, PcbIu, build_board_properties_patchset,
        build_footprint_internal_connectivity_patchset, build_stackup_patchset,
        build_title_block_patchset, patch_pcb_file, stackup_thickness_iu,
    };
    use pcb_zen_core::lang::stackup::{BoardConfig, CopperRole, DielectricForm, Layer, Stackup};
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn renames_every_reference_even_when_only_the_case_changes() {
        let dir = tempfile::tempdir().unwrap();
        let project = r#"{"schematic":{"top_level_sheets":[
            {"filename":"layout.kicad_sch"},{"filename":"other.kicad_sch"},{"filename":"layout.kicad_sch"}
        ]}}"#;
        for (file, content) in [
            ("layout.kicad_pro", project),
            ("layout.kicad_pcb", "board"),
            ("layout.kicad_dru", "rules"),
            ("layout.kicad_sch", "root"),
        ] {
            std::fs::write(dir.path().join(file), content).unwrap();
        }
        let files = super::utils::discover_kicad_files(dir.path())
            .unwrap()
            .unwrap();

        files.rename("Layout").unwrap();

        let mut names = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            [
                "Layout.kicad_dru",
                "Layout.kicad_pcb",
                "Layout.kicad_pro",
                "Layout.kicad_sch"
            ]
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("Layout.kicad_pcb")).unwrap(),
            "board"
        );
        let project: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("Layout.kicad_pro")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            project["schematic"]["top_level_sheets"],
            serde_json::json!([
                {"filename": "Layout.kicad_sch"},
                {"filename": "other.kicad_sch"},
                {"filename": "Layout.kicad_sch"}
            ])
        );
    }

    #[test]
    fn rename_leaves_a_nested_root_schematic_in_place() {
        let dir = tempfile::tempdir().unwrap();
        // KiCad on Windows writes the sheet path with a backslash.
        let project = r#"{"schematic":{"top_level_sheets":[{"filename":"sch\\root.kicad_sch"}]}}"#;
        std::fs::write(dir.path().join("layout.kicad_pro"), project).unwrap();
        std::fs::write(dir.path().join("layout.kicad_pcb"), "board").unwrap();
        let files = super::utils::discover_kicad_files(dir.path())
            .unwrap()
            .unwrap();

        files.rename("Board").unwrap();

        let project = std::fs::read_to_string(dir.path().join("Board.kicad_pro")).unwrap();
        assert!(project.contains(r"sch\\root.kicad_sch"), "{project}");
    }

    #[test]
    fn stackup_thickness_iu_rounds_like_kicad() {
        let stackup = Stackup {
            materials: None,
            silk_screen_color: None,
            solder_mask_color: None,
            layers: Some(vec![
                Layer::Copper {
                    thickness: 0.0150004,
                    role: CopperRole::Signal,
                },
                Layer::Dielectric {
                    thickness: 1.5750005,
                    material: "FR4".to_string(),
                    form: DielectricForm::Core,
                },
                Layer::Copper {
                    thickness: 0.0150004,
                    role: CopperRole::Signal,
                },
            ]),
            copper_finish: None,
        };

        // Core is 15000.4 + 1575000.5 + 15000.4 -> 1_605_001 IU after per-layer rounding,
        // plus fixed 2 * 0.01 mm solder mask = 20_000 IU.
        assert_eq!(stackup_thickness_iu(&stackup), Some(PcbIu(1_625_001)));
    }

    #[test]
    fn format_pcb_internal_units_matches_kicad_style() {
        assert_eq!(PcbIu(1_606_200).to_kicad_mm_text(), "1.6062");
        assert_eq!(PcbIu(1_600_000).to_kicad_mm_text(), "1.6");
        assert_eq!(PcbIu(2_000_000).to_kicad_mm_text(), "2");
        assert_eq!(PcbIu(-1_234_568).to_kicad_mm_text(), "-1.234568");
    }

    #[test]
    fn build_board_properties_patchset_sets_release_placeholders() {
        let input = r#"(kicad_pcb
	(version 20240101)
	(general (thickness 1.6))
	(layers (0 "F.Cu" signal) (2 "B.Cu" signal))
	(setup)
)"#;

        let arena = pcb_sexpr::Arena::new();
        let board = arena.parse(input).unwrap();
        let patches = build_board_properties_patchset(board, "DemoBoard").unwrap();
        let out = patches.apply(input);

        assert!(out.contains(r#"(property "PCB_NAME" "DemoBoard")"#));
        assert!(out.contains(&format!(
            r#"(property "PCB_VERSION" "{PCB_VERSION_PLACEHOLDER}")"#
        )));
        assert!(out.contains(&format!(
            r#"(property "PCB_GIT_HASH" "{PCB_GIT_HASH_PLACEHOLDER}")"#
        )));
    }

    #[test]
    fn build_footprint_internal_connectivity_patchset_applies_jumper_metadata() {
        let input = r#"(kicad_pcb
	(footprint "Lib:JP"
		(layer "F.Cu")
		(property "Path" "J1")
		(path "/old")
		(attr smd)
		(duplicate_pad_numbers_are_jumpers no)
		(jumper_pad_groups
			("8" "9")
		)
		(pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu"))
	)
)"#;

        let arena = pcb_sexpr::Arena::new();
        let board = arena.parse(input).unwrap();
        let connectivity = BTreeMap::from([(
            "J1".to_string(),
            pcb_sch::InternalConnectivity::new(
                true,
                [BTreeSet::from(["1".to_string(), "3".to_string()])],
            ),
        )]);
        let patches = build_footprint_internal_connectivity_patchset(board, &connectivity).unwrap();
        let out = patches.apply(input);

        assert!(out.contains("(duplicate_pad_numbers_are_jumpers yes)"));
        assert!(out.contains("(jumper_pad_groups"));
        assert!(out.contains(r#"("1" "3")"#));
        assert!(!out.contains(r#"("8" "9")"#));
    }

    #[test]
    fn build_footprint_internal_connectivity_patchset_clears_stale_jumper_groups() {
        let input = r#"(kicad_pcb
	(footprint "Lib:JP"
		(layer "F.Cu")
		(property "Path" "J1")
		(path "/old")
		(duplicate_pad_numbers_are_jumpers yes)
		(jumper_pad_groups
			("1" "3")
		)
		(pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu"))
	)
)"#;

        let arena = pcb_sexpr::Arena::new();
        let board = arena.parse(input).unwrap();
        let connectivity =
            BTreeMap::from([("J1".to_string(), pcb_sch::InternalConnectivity::default())]);
        let patches = build_footprint_internal_connectivity_patchset(board, &connectivity).unwrap();
        let out = patches.apply(input);

        assert!(out.contains("(duplicate_pad_numbers_are_jumpers no)"));
        assert!(!out.contains("(jumper_pad_groups"));
    }

    #[test]
    fn build_footprint_internal_connectivity_patchset_leaves_default_empty_metadata_absent() {
        let input = r#"(kicad_pcb
	(footprint "Lib:JP"
		(layer "F.Cu")
		(property "Path" "J1")
		(path "/old")
		(pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu"))
	)
)"#;

        let arena = pcb_sexpr::Arena::new();
        let board = arena.parse(input).unwrap();
        let connectivity =
            BTreeMap::from([("J1".to_string(), pcb_sch::InternalConnectivity::default())]);
        let patches = build_footprint_internal_connectivity_patchset(board, &connectivity).unwrap();

        assert!(patches.is_empty());
    }

    #[test]
    fn build_stackup_patchset_preserves_unrelated_numeric_lexemes() {
        let input = r#"(kicad_pcb
	(version 20240101)
	(generator "pcbnew")
	(general
		(thickness 1.7062)
		(legacy_teardrops no)
	)
	(layers
		(0 "F.Cu" signal)
		(2 "B.Cu" signal)
	)
	(setup
		(stackup (old yes))
		(pcbplotparams
			(dashed_line_dash_ratio 12.000000)
			(dashed_line_gap_ratio 3.000000)
			(hpglpendiameter 15.000000)
		)
	)
)"#;

        let arena = pcb_sexpr::Arena::new();
        let board = arena.parse(input).unwrap();
        let layers = pcb_sexpr::parse(r#"(layers (0 "F.Cu" signal) (2 "B.Cu" signal))"#).unwrap();
        let stackup = pcb_sexpr::parse(
            r#"(stackup
                (layer "F.Mask" (type "Top Solder Mask") (thickness 0.01))
                (layer "F.Cu" (type "copper") (thickness 0.035))
                (layer "dielectric 1" (type "core") (thickness 1.5312) (material "FR4"))
                (layer "B.Cu" (type "copper") (thickness 0.02))
                (layer "B.Mask" (type "Bottom Solder Mask") (thickness 0.01))
            )"#,
        )
        .unwrap();

        let patches =
            build_stackup_patchset(board, &layers, &stackup, Some(PcbIu(1_606_200))).unwrap();
        let out = patches.apply(input);

        assert!(out.contains("(dashed_line_dash_ratio 12.000000)"));
        assert!(out.contains("(dashed_line_gap_ratio 3.000000)"));
        assert!(out.contains("(hpglpendiameter 15.000000)"));
        assert!(out.contains("(thickness 1.6062)"));
    }

    #[test]
    fn build_stackup_patchset_removes_items_on_removed_layers() {
        let input = r#"(kicad_pcb
	(version 20240101)
	(generator "pcbnew")
	(general (thickness 1.6))
	(layers
		(0 "F.Cu" signal)
		(1 "In1.Cu" signal)
		(31 "B.Cu" signal)
	)
	(setup (stackup (old yes)))
	(segment
		(start 0 0) (end 1 1) (width 0.2) (layer "In1.Cu") (net 1)
		(uuid "removed-inner-segment")
	)
	(segment
		(start 0 0) (end 1 1) (width 0.2) (layer "F.Cu") (net 1)
		(uuid "keep-front-segment")
	)
)"#;

        let arena = pcb_sexpr::Arena::new();
        let board = arena.parse(input).unwrap();
        let layers = pcb_sexpr::parse(
            r#"(layers
                (0 "F.Cu" signal)
                (2 "B.Cu" signal)
                (39 "User.1" user)
            )"#,
        )
        .unwrap();
        let stackup = pcb_sexpr::parse(r#"(stackup (layer "F.Cu") (layer "B.Cu"))"#).unwrap();

        let patches = build_stackup_patchset(board, &layers, &stackup, None).unwrap();
        let out = patches.apply(input);

        assert!(!out.contains(r#"(uuid "removed-inner-segment")"#));
        assert!(out.contains(r#"(uuid "keep-front-segment")"#));
    }

    #[test]
    fn patch_pcb_file_writes_canonical_document() {
        let input = r#"(kicad_pcb
	(version 20250101)
	(generator "pcbnew")
	(general
		(thickness 1.6)
	)
	(paper "A4")
	(title_block
		(title "Old")
		(date "2020-01-01")
		(rev "A")
	)
	(layers
		(0 "F.Cu" signal)
		(2 "B.Cu" signal)
	)
	(setup
		(stackup
			(old yes)
		)
	)
)
"#;
        let stackup = Stackup {
            materials: None,
            silk_screen_color: None,
            solder_mask_color: None,
            layers: Some(vec![
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Signal,
                },
                Layer::Dielectric {
                    thickness: 1.51,
                    material: "FR4".to_string(),
                    form: DielectricForm::Core,
                },
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Signal,
                },
            ]),
            copper_finish: None,
        };
        let board_config = BoardConfig {
            design_rules: None,
            stackup: Some(stackup),
            num_user_layers: 0,
        };
        let temp_dir = tempfile::tempdir().unwrap();
        let pcb_path = temp_dir.path().join("layout.kicad_pcb");
        std::fs::write(&pcb_path, input).unwrap();

        patch_pcb_file(
            &pcb_path,
            Some(&board_config),
            "DemoBoard",
            &BTreeMap::new(),
        )
        .unwrap();
        let first = std::fs::read_to_string(&pcb_path).unwrap();
        let canonical =
            pcb_sexpr::formatter::prettify(&first, pcb_sexpr::formatter::FormatMode::Normal);

        assert_eq!(first, canonical);
        assert!(first.contains("\t(title_block\n\t\t(title"));
        assert!(first.contains("\t(layers\n\t\t(0"));
        assert!(first.contains("\t\t(stackup\n\t\t\t(layer"));

        patch_pcb_file(
            &pcb_path,
            Some(&board_config),
            "DemoBoard",
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&pcb_path).unwrap(), first);
    }

    #[test]
    fn patch_pcb_file_writes_solder_mask_rules_to_setup() {
        let input = r#"(kicad_pcb
	(general (thickness 1.6))
	(layers (0 "F.Cu" signal) (2 "B.Cu" signal))
	(setup (pad_to_mask_clearance 0.05) (allow_soldermask_bridges_in_footprints no))
)"#;
        let temp_dir = tempfile::tempdir().unwrap();
        let pcb_path = temp_dir.path().join("layout.kicad_pcb");
        std::fs::write(&pcb_path, input).unwrap();
        // Returns the setup items after patching. The stackup is inserted too, so both
        // patches edit the setup section.
        let layout = |clearance: f64, minimum_width: f64| -> Vec<String> {
            let config: BoardConfig = serde_json::from_value(serde_json::json!({
                "design_rules": {"constraints": {"solder_mask": {
                    "clearance": clearance,
                    "minimum_width": minimum_width,
                }}},
                "stackup": {"layers": [
                    {"thickness": 0.035, "role": "signal"},
                    {"thickness": 1.51, "material": "FR4", "form": "core"},
                    {"thickness": 0.035, "role": "signal"},
                ]},
                "num_user_layers": 0,
            }))
            .unwrap();
            patch_pcb_file(&pcb_path, Some(&config), "Demo", &BTreeMap::new()).unwrap();
            let board = pcb_sexpr::parse(&std::fs::read_to_string(&pcb_path).unwrap()).unwrap();
            board.find_list("setup").unwrap()[1..]
                .iter()
                .map(|item| match item.as_list().unwrap()[0].as_sym() {
                    Some("stackup") => "(stackup ...)".to_string(),
                    _ => item.to_string(),
                })
                .collect()
        };

        let expected = [
            "(stackup ...)",
            "(pad_to_mask_clearance 0.035)",
            "(solder_mask_min_width 0.1)",
            "(allow_soldermask_bridges_in_footprints no)",
        ];
        assert_eq!(layout(0.035, 0.1), expected);
        assert_eq!(layout(0.035, 0.1), expected);
        // KiCad omits a zero minimum width but always writes the clearance.
        assert_eq!(
            layout(0.0, 0.0),
            [
                "(stackup ...)",
                "(pad_to_mask_clearance 0)",
                "(allow_soldermask_bridges_in_footprints no)",
            ]
        );
    }

    #[test]
    fn build_title_block_patchset_replaces_existing_title_block() {
        let input = r#"(kicad_pcb
	(version 20240101)
	(general (thickness 1.6))
	(paper "A4")
	(title_block
		(title "Old")
		(company "Acme Corp")
	)
	(layers (0 "F.Cu" signal) (2 "B.Cu" signal))
	(setup)
)"#;

        let arena = pcb_sexpr::Arena::new();
        let board = arena.parse(input).unwrap();
        let patches = build_title_block_patchset(board).unwrap();
        let out = patches.apply(input);

        // In the order KiCad writes them, so its next save leaves them alone.
        let title_block = pcb_sexpr::parse(&out).unwrap();
        let title_block = pcb_sexpr::find_child_list(title_block.as_list().unwrap(), "title_block")
            .unwrap()
            .iter()
            .skip(1)
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert_eq!(
            title_block,
            [
                r#"(title "${PCB_NAME}")"#,
                r#"(date "${CURRENT_DATE}")"#,
                r#"(rev "${PCB_VERSION}")"#,
                r#"(company "Acme Corp")"#,
            ]
        );
    }

    #[test]
    fn build_title_block_patchset_inserts_when_missing() {
        let input = r#"(kicad_pcb
	(version 20240101)
	(general (thickness 1.6))
	(paper "A4")
	(layers (0 "F.Cu" signal) (2 "B.Cu" signal))
	(setup)
)"#;

        let arena = pcb_sexpr::Arena::new();
        let board = arena.parse(input).unwrap();
        let patches = build_title_block_patchset(board).unwrap();
        let out = patches.apply(input);

        assert!(out.contains("(title_block"));
        assert!(out.contains(r#"(title "${PCB_NAME}")"#));
    }

    #[test]
    fn embed_board_fonts_sets_the_flag_once() {
        let dir = tempfile::tempdir().unwrap();
        let pcb = dir.path().join("layout.kicad_pcb");
        let head = "(kicad_pcb\n\t(version 20250101)\n\t(general\n\t\t(thickness 1.6)\n\t)\n";
        // Absent: inserted at the end of the board.
        std::fs::write(&pcb, format!("{head})\n")).unwrap();
        super::embed_board_fonts(&pcb).unwrap();
        let written = std::fs::read_to_string(&pcb).unwrap();
        assert_eq!(written, format!("{head}\t(embedded_fonts yes)\n)\n"));
        // Off: flipped in place, nothing else touched.
        std::fs::write(&pcb, format!("{head}\t(embedded_fonts no)\n)\n")).unwrap();
        super::embed_board_fonts(&pcb).unwrap();
        assert_eq!(
            std::fs::read_to_string(&pcb).unwrap(),
            format!("{head}\t(embedded_fonts yes)\n)\n")
        );
        // On: left alone, byte for byte.
        let on = format!("{head}\t(embedded_fonts yes)\n   )\n");
        std::fs::write(&pcb, &on).unwrap();
        super::embed_board_fonts(&pcb).unwrap();
        assert_eq!(std::fs::read_to_string(&pcb).unwrap(), on);
    }

    #[test]
    fn unembedded_faces_are_the_ones_no_embedded_font_answers_to() {
        let dir = tempfile::tempdir().unwrap();
        let pcb = dir.path().join("layout.kicad_pcb");
        // Nothing readable is embedded, so every face but KiCad's own is
        // reported once, footprint text included.
        std::fs::write(
            &pcb,
            r#"(kicad_pcb (version 20250101)
  (gr_text "a" (effects (font (face "Arial") (size 1 1))))
  (gr_text "b" (effects (font (face "Inter ExtraBold") (size 1 1))))
  (gr_text "d" (effects (font (face "KiCad Font") (size 1 1))))
  (footprint "X" (fp_text user "e" (effects (font (face "Arial") (size 1 1)))))
  (embedded_files (file (name "part.step") (type model) (data |AA==|)))
  (embedded_fonts yes)
)
"#,
        )
        .unwrap();
        assert_eq!(
            super::unembedded_faces(&pcb).unwrap(),
            vec!["Arial", "Inter ExtraBold"]
        );
    }
}
