//! Embed component 3D STEP models from a KiCad `.kicad_pcb` directly into an
//! IPC-2581 XML file as schema-valid `NonstandardAttribute` elements.
//!
//! Encoding:
//! - On the canonical board `<Step>`, one `NonstandardAttribute` per unique
//!   STEP payload: `name="diode.model.<sha256>"`, `type="STRING"`,
//!   `value="<base64(zstd(step_bytes))>"`, where `<sha256>` is the lowercase
//!   64-char hex SHA-256 of the raw uncompressed STEP bytes.
//! - On each `<Component>` in that `<Step>`, 0-indexed attributes referencing
//!   its visible STEP model(s) and their KiCad footprint placement transforms:
//!   - `diode.model.<i>.sha256` (`STRING`)
//!   - `diode.model.<i>.offset_mm` (`STRING`, `"x,y,z"`, omitted when `0,0,0`)
//!   - `diode.model.<i>.rotate_deg` (`STRING`, `"x,y,z"`, omitted when `0,0,0`)
//!   - `diode.model.<i>.scale` (`STRING`, `"x,y,z"`, omitted when `1,1,1`)
//!
//! Both `<Step>` and `<Component>` place `NonstandardAttribute` first in their
//! child sequence per `IPC-2581C.xsd`. Edits are spliced in one pass via
//! [`ipc2581::edit::Doc`] without rebuilding a DOM.

use std::borrow::Cow;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::Path;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use ipc2581::edit::{Doc, Edit, Node};
use ipc2581::write::fmt_num;
use pcb_step::{Board, FootprintModel, ModelFormat, ModelResolver};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::utils::file as file_utils;

/// Prefix shared by embedded model payload attributes on `<Step>` and model
/// placement reference attributes on `<Component>`.
pub const MODEL_ATTRIBUTE_PREFIX: &str = "diode.model.";

const ZSTD_COMPRESSION_LEVEL: i32 = 3;
const EPSILON: f64 = 1e-9;

/// Outcome of embedding STEP models into an IPC-2581 document.
#[derive(Debug)]
pub struct EmbedModelsResult {
    pub xml: String,
    pub unique_models: usize,
    pub matched_components: usize,
    pub total_raw_bytes: usize,
    pub total_zstd_bytes: usize,
    pub warnings: Vec<String>,
}

/// One model placement reference read from a `<Component>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComponentModelRef {
    pub sha256: String,
    pub offset_mm: [f64; 3],
    pub rotate_deg: [f64; 3],
    pub scale: [f64; 3],
}

/// Embedded models and component references extracted from an IPC-2581 document.
#[derive(Debug, Default)]
pub struct ExtractedModels {
    /// Raw STEP bytes keyed by lowercase hex SHA-256.
    pub models: BTreeMap<String, Vec<u8>>,
    /// Model placements per component reference designator.
    pub components: BTreeMap<String, Vec<ComponentModelRef>>,
}

/// One extracted STEP file entry recorded in `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedModelEntry {
    pub file: String,
    pub bytes: usize,
}

/// Manifest written alongside unpacked `<sha256>.step` files by `pcb ipc extract-models`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractedManifest {
    pub models: BTreeMap<String, ExtractedModelEntry>,
    pub components: BTreeMap<String, Vec<ComponentModelRef>>,
}

struct EncodedModel {
    sha256: String,
    base64_zstd: String,
    raw_bytes: usize,
    zstd_bytes: usize,
}

/// Embed component STEP models from `kicad_pcb` into `ipc_xml` in a single
/// splice pass. Unresolved or non-STEP models produce warnings rather than
/// failing the export.
pub fn embed_models(
    ipc_xml: &str,
    kicad_pcb: &[u8],
    resolver: &ModelResolver,
) -> Result<EmbedModelsResult> {
    let (board, doc) = rayon::join(
        || Board::parse_with(kicad_pcb, false, false),
        || Doc::parse(ipc_xml),
    );
    let board = board.context("Failed to parse KiCad board for 3D models")?;
    let doc = doc.context("Failed to parse IPC-2581 XML")?;
    let (edits, deleted_existing, summary) = embed_models_edits(&doc, &board, resolver)?;

    let xml = if edits.is_empty() {
        ipc_xml.to_string()
    } else {
        let spliced = doc.apply(edits)?;
        if deleted_existing {
            crate::utils::format::reformat_xml(&spliced)?
        } else {
            spliced
        }
    };
    Ok(EmbedModelsResult { xml, ..summary })
}

/// Compute `diode.model.*` splice edits against an already-parsed [`Doc`] and
/// KiCad [`Board`]. Unchanged attribute sets emit no edits so re-embedding is a
/// no-op.
pub(crate) fn embed_models_edits(
    doc: &Doc<'_>,
    board: &Board<'_>,
    resolver: &ModelResolver,
) -> Result<(Vec<Edit>, bool, EmbedModelsResult)> {
    let ipc_xml = doc.full_source();
    let board_step = find_board_step(doc)?;

    let mut edits = Vec::new();
    let mut deleted_existing = false;
    let mut existing_step_attrs = Vec::new();
    let mut step_anchor = None;
    let mut components = Vec::new();
    let mut ipc_refdes = HashSet::new();

    for child in doc.children(board_step) {
        if is_model_attr(doc, child) {
            existing_step_attrs.push(child);
        } else if doc.name(child) != "NonstandardAttribute" {
            step_anchor.get_or_insert(child);
            if doc.name(child) == "Component"
                && let Some(ref_des) = doc.attr(child, "refDes").filter(|s| !s.is_empty())
            {
                components.push((child, ref_des));
                ipc_refdes.insert(ref_des);
            }
        }
    }

    // Group visible footprint models by (reference designator, footprint_index),
    // keeping only footprints that match a Component in the IPC-2581 board step.
    let mut warnings = Vec::new();
    let mut footprints_by_ref: HashMap<Cow<'_, str>, Vec<(usize, Vec<FootprintModel<'_>>)>> =
        HashMap::new();
    let mut unique_paths: BTreeSet<Cow<'_, str>> = BTreeSet::new();

    for model in board.footprint_models() {
        if model.hidden
            || model.reference.is_empty()
            || !ipc_refdes.contains(model.reference.as_ref())
        {
            continue;
        }
        if !model.scale.iter().all(|v| v.is_finite() && *v > 0.0) {
            warnings.push(format!(
                "{}: skipped 3D model {} with non-positive scale {:?}",
                model.reference, model.path, model.scale
            ));
            continue;
        }
        unique_paths.insert(model.path.clone());
        let entries = footprints_by_ref
            .entry(model.reference.clone())
            .or_default();
        if entries
            .last()
            .is_none_or(|(idx, _)| *idx != model.footprint_index)
        {
            entries.push((model.footprint_index, Vec::new()));
        }
        entries.last_mut().unwrap().1.push(model);
    }

    // Load, validate, hash, compress, and base64-encode every unique model in parallel.
    let unique_paths: Vec<Cow<'_, str>> = unique_paths.into_iter().collect();
    let resolved: Vec<(&str, std::result::Result<EncodedModel, String>)> = unique_paths
        .par_iter()
        .map(|path| (path.as_ref(), load_and_encode_model(board, resolver, path)))
        .collect();

    let mut path_to_sha: HashMap<&str, String> = HashMap::with_capacity(resolved.len());
    let mut models_by_sha: BTreeMap<String, EncodedModel> = BTreeMap::new();

    for (path, outcome) in resolved {
        match outcome {
            Ok(encoded) => {
                path_to_sha.insert(path, encoded.sha256.clone());
                match models_by_sha.entry(encoded.sha256.clone()) {
                    Entry::Vacant(slot) => {
                        slot.insert(encoded);
                    }
                    Entry::Occupied(mut slot) if encoded.zstd_bytes < slot.get().zstd_bytes => {
                        slot.insert(encoded);
                    }
                    _ => {}
                }
            }
            Err(warning) => warnings.push(warning),
        }
    }

    let step_desired: Vec<(String, String)> = models_by_sha
        .iter()
        .map(|(sha256, model)| {
            (
                format!("{MODEL_ATTRIBUTE_PREFIX}{sha256}"),
                model.base64_zstd.clone(),
            )
        })
        .collect();
    if replace_model_attrs(
        doc,
        ipc_xml,
        board_step,
        step_anchor,
        &existing_step_attrs,
        &step_desired,
        &mut edits,
    ) {
        deleted_existing = true;
    }

    let mut ref_occurrence: HashMap<&str, usize> = HashMap::new();
    let mut matched_components = 0usize;

    for (comp_node, ref_des) in components {
        let count = ref_occurrence.entry(ref_des).or_insert(0);
        let occ = *count;
        *count += 1;

        let mut existing_comp_attrs = Vec::new();
        let mut comp_anchor = None;
        for child in doc.children(comp_node) {
            if is_model_attr(doc, child) {
                existing_comp_attrs.push(child);
            } else if doc.name(child) != "NonstandardAttribute" {
                comp_anchor.get_or_insert(child);
            }
        }

        let mut desired = Vec::new();
        if let Some((_, placements)) = footprints_by_ref
            .get(ref_des)
            .and_then(|fps| fps.get(occ).or_else(|| fps.first()))
        {
            let mut index = 0usize;
            for p in placements {
                let Some(sha256) = path_to_sha.get(p.path.as_ref()) else {
                    continue;
                };
                desired.push((
                    format!("{MODEL_ATTRIBUTE_PREFIX}{index}.sha256"),
                    sha256.clone(),
                ));
                for (field, val, default) in [
                    ("offset_mm", p.offset_mm, [0.0; 3]),
                    ("rotate_deg", p.rotate_deg, [0.0; 3]),
                    ("scale", p.scale, [1.0; 3]),
                ] {
                    if val
                        .iter()
                        .zip(default)
                        .any(|(a, b)| (a - b).abs() > EPSILON)
                    {
                        desired.push((
                            format!("{MODEL_ATTRIBUTE_PREFIX}{index}.{field}"),
                            format!(
                                "{},{},{}",
                                fmt_num(val[0]),
                                fmt_num(val[1]),
                                fmt_num(val[2])
                            ),
                        ));
                    }
                }
                index += 1;
            }
            if index > 0 {
                matched_components += 1;
            }
        }

        if replace_model_attrs(
            doc,
            ipc_xml,
            comp_node,
            comp_anchor,
            &existing_comp_attrs,
            &desired,
            &mut edits,
        ) {
            deleted_existing = true;
        }
    }

    Ok((
        edits,
        deleted_existing,
        EmbedModelsResult {
            xml: String::new(),
            unique_models: models_by_sha.len(),
            matched_components,
            total_raw_bytes: models_by_sha.values().map(|m| m.raw_bytes).sum(),
            total_zstd_bytes: models_by_sha.values().map(|m| m.zstd_bytes).sum(),
            warnings,
        },
    ))
}

/// Replace `existing` `diode.model.*` attributes on `parent` with `desired`,
/// emitting nothing when they already match. Returns true when any existing
/// node was deleted.
fn replace_model_attrs(
    doc: &Doc<'_>,
    ipc_xml: &str,
    parent: Node,
    anchor: Option<Node>,
    existing: &[Node],
    desired: &[(String, String)],
    edits: &mut Vec<Edit>,
) -> bool {
    let unchanged = existing.len() == desired.len()
        && existing.iter().zip(desired).all(|(&node, (name, value))| {
            doc.attr(node, "name") == Some(name.as_str())
                && doc.attr(node, "type") == Some("STRING")
                && doc.attr(node, "value") == Some(value.as_str())
        });
    if unchanged {
        return false;
    }
    let mut deleted = false;
    for &node in existing {
        edits.push(doc.delete(node));
        deleted = true;
    }
    if !desired.is_empty() {
        let tag = attr_tag(doc, parent);
        let indent = anchor.and_then(|a| leading_indent(ipc_xml, doc.span(a).start));
        let mut attrs = String::new();
        for (name, value) in desired {
            push_attr(&mut attrs, &tag, name, value, indent);
        }
        edits.push(insert_first(doc, parent, anchor, attrs));
    }
    deleted
}

/// Extract embedded STEP models and per-component placement references from an
/// IPC-2581 document, verifying each model's SHA-256 digest.
pub fn extract_embedded_models(ipc_xml: &str) -> Result<ExtractedModels> {
    let doc = Doc::parse(ipc_xml).context("Failed to parse IPC-2581 XML")?;
    let board_step = find_board_step(&doc)?;

    let mut raw_models: Vec<(&str, &str)> = Vec::new();
    let mut components: BTreeMap<String, Vec<ComponentModelRef>> = BTreeMap::new();

    for child in doc.children(board_step) {
        match doc.name(child) {
            "NonstandardAttribute" => {
                if let (Some(name), Some(value)) =
                    (doc.attr(child, "name"), doc.attr(child, "value"))
                    && let Some(sha256) = name.strip_prefix(MODEL_ATTRIBUTE_PREFIX)
                    && is_sha256_hex(sha256)
                {
                    raw_models.push((sha256, value));
                }
            }
            "Component" => {
                let Some(ref_des) = doc.attr(child, "refDes").filter(|s| !s.is_empty()) else {
                    continue;
                };
                let placements = parse_component_model_refs(&doc, child)?;
                if !placements.is_empty() {
                    components
                        .entry(ref_des.to_string())
                        .or_default()
                        .extend(placements);
                }
            }
            _ => {}
        }
    }

    let decoded: Vec<(String, Vec<u8>)> = raw_models
        .par_iter()
        .map(|&(sha256, b64)| -> Result<(String, Vec<u8>)> {
            let zstd_bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .with_context(|| format!("Invalid base64 for embedded model {sha256}"))?;
            let mut decoder = zstd::stream::Decoder::new(zstd_bytes.as_slice())
                .with_context(|| format!("Invalid zstd stream for embedded model {sha256}"))?;
            let mut step_bytes = Vec::new();
            decoder
                .by_ref()
                .take(pcb_step::MAX_EXTERNAL_BYTES + 1)
                .read_to_end(&mut step_bytes)
                .with_context(|| format!("Invalid zstd stream for embedded model {sha256}"))?;
            if step_bytes.len() as u64 > pcb_step::MAX_EXTERNAL_BYTES {
                bail!(
                    "Embedded model {sha256} exceeds {} byte decompressed size limit",
                    pcb_step::MAX_EXTERNAL_BYTES
                );
            }
            let actual = hex::encode(Sha256::digest(&step_bytes));
            if actual != sha256 {
                bail!("Embedded model SHA-256 mismatch: expected {sha256}, got {actual}");
            }
            Ok((sha256.to_string(), step_bytes))
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(ExtractedModels {
        models: decoded.into_iter().collect(),
        components,
    })
}

fn parse_component_model_refs(doc: &Doc<'_>, comp_node: Node) -> Result<Vec<ComponentModelRef>> {
    let mut by_index: BTreeMap<usize, ComponentModelRef> = BTreeMap::new();
    for child in doc.children(comp_node) {
        if doc.name(child) != "NonstandardAttribute" {
            continue;
        }
        let (Some(name), Some(value)) = (doc.attr(child, "name"), doc.attr(child, "value")) else {
            continue;
        };
        let Some((idx_str, field)) = name
            .strip_prefix(MODEL_ATTRIBUTE_PREFIX)
            .and_then(|rest| rest.split_once('.'))
        else {
            continue;
        };
        let Ok(index) = idx_str.parse::<usize>() else {
            continue;
        };
        let entry = by_index.entry(index).or_insert_with(|| ComponentModelRef {
            sha256: String::new(),
            offset_mm: [0.0; 3],
            rotate_deg: [0.0; 3],
            scale: [1.0; 3],
        });
        match field {
            "sha256" => entry.sha256 = value.to_string(),
            "offset_mm" => entry.offset_mm = parse_vec3(value, name)?,
            "rotate_deg" => entry.rotate_deg = parse_vec3(value, name)?,
            "scale" => entry.scale = parse_vec3(value, name)?,
            _ => {}
        }
    }

    by_index
        .into_iter()
        .map(|(index, entry)| {
            if entry.sha256.is_empty() {
                bail!("Component model {index} is missing sha256 attribute");
            }
            Ok(entry)
        })
        .collect()
}

fn parse_vec3(value: &str, attr_name: &str) -> Result<[f64; 3]> {
    let vals: Vec<f64> = value
        .split(',')
        .map(|raw| {
            raw.trim()
                .parse::<f64>()
                .with_context(|| format!("Invalid number {raw:?} in {attr_name}"))
        })
        .collect::<Result<_>>()?;
    vals.try_into().map_err(|_| {
        anyhow::anyhow!("Expected 3 comma-separated numbers in {attr_name}, got {value:?}")
    })
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_model_attr(doc: &Doc<'_>, node: Node) -> bool {
    doc.name(node) == "NonstandardAttribute"
        && doc
            .attr(node, "name")
            .is_some_and(|name| name.starts_with(MODEL_ATTRIBUTE_PREFIX))
}

fn insert_first(doc: &Doc<'_>, parent: Node, anchor: Option<Node>, text: String) -> Edit {
    match anchor {
        Some(a) => doc.insert_before(a, text),
        None => doc.append_inside(parent, text),
    }
}

fn attr_tag(doc: &Doc<'_>, node: Node) -> Cow<'static, str> {
    let prefix = doc.source(node).strip_prefix('<').and_then(|raw| {
        let end = raw
            .bytes()
            .position(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/'))?;
        raw[..end].split_once(':').map(|(p, _)| p)
    });
    match prefix {
        Some(p) => Cow::Owned(format!("{p}:NonstandardAttribute")),
        None => Cow::Borrowed("NonstandardAttribute"),
    }
}

fn push_attr(out: &mut String, tag: &str, name: &str, value: &str, indent: Option<&str>) {
    let _ = write!(
        out,
        r#"<{tag} name="{name}" type="STRING" value="{value}"/>"#
    );
    if let Some(indent) = indent {
        out.push('\n');
        out.push_str(indent);
    }
}

fn load_and_encode_model(
    board: &Board<'_>,
    resolver: &ModelResolver,
    path: &str,
) -> std::result::Result<EncodedModel, String> {
    let (loaded, existing_zstd) = board
        .load_model_with_zstd(resolver, path)
        .map_err(|err| format!("skipped 3D model {path}: {err}"))?;
    encode_loaded_model(path, loaded, existing_zstd, pcb_step::MAX_EXTERNAL_BYTES)
}

fn encode_loaded_model(
    path: &str,
    loaded: pcb_step::LoadedModel,
    existing_zstd: Option<Vec<u8>>,
    max_bytes: u64,
) -> std::result::Result<EncodedModel, String> {
    if loaded.format != ModelFormat::Step {
        return Err(format!(
            "skipped non-STEP 3D model {path}: only .step/.stp models can be embedded"
        ));
    }
    if loaded.bytes.len() as u64 > max_bytes {
        return Err(format!(
            "skipped 3D model {path}: decoded size {} exceeds {max_bytes} byte limit",
            loaded.bytes.len()
        ));
    }
    let sha256 = hex::encode(Sha256::digest(&loaded.bytes));
    let zstd_bytes = match existing_zstd {
        Some(bytes) => bytes,
        None => zstd::bulk::compress(&loaded.bytes, ZSTD_COMPRESSION_LEVEL)
            .map_err(|err| format!("failed to compress 3D model {path}: {err}"))?,
    };
    Ok(EncodedModel {
        sha256,
        base64_zstd: base64::engine::general_purpose::STANDARD.encode(&zstd_bytes),
        raw_bytes: loaded.bytes.len(),
        zstd_bytes: zstd_bytes.len(),
    })
}

/// Matches `pcb_ir::import::ipc2581::layout::layout_step_kind`: only `PALLET`
/// steps and untyped steps with `StepRepeat` children act as panels.
fn is_panel_step(doc: &Doc<'_>, step: Node) -> bool {
    match doc.attr(step, "type") {
        Some("PALLET") => true,
        None => doc.child(step, "StepRepeat").is_some(),
        _ => false,
    }
}

/// Find the canonical board `<Step>` in `doc`: when `<Content><StepRef>`
/// resolves to a `<Step>`, expand `<StepRepeat>` only on panel steps (matching
/// `pcb_ir::import::ipc2581::layout`); otherwise rank all `<Step>` definitions
/// in `<CadData>`.
fn find_board_step(doc: &Doc<'_>) -> Result<Node> {
    let root = doc.root()?;
    let ecad = doc
        .child(root, "Ecad")
        .context("IPC-2581 document has no Ecad element")?;
    let cad_data = doc
        .child(ecad, "CadData")
        .context("IPC-2581 document has no CadData element")?;
    let all_steps: Vec<Node> = doc
        .children(cad_data)
        .into_iter()
        .filter(|&c| doc.name(c) == "Step")
        .collect();
    if all_steps.is_empty() {
        bail!("IPC-2581 document has no Step element");
    }

    let by_name: HashMap<&str, Node> = all_steps
        .iter()
        .filter_map(|&s| doc.attr(s, "name").map(|n| (n, s)))
        .collect();

    let mut reachable = Vec::new();
    if let Some(primary) = doc
        .child(root, "Content")
        .and_then(|c| doc.child(c, "StepRef"))
        .and_then(|r| doc.attr(r, "name"))
        .and_then(|name| by_name.get(name).copied())
    {
        let mut stack = vec![primary];
        let mut seen = HashSet::new();
        while let Some(step) = stack.pop() {
            if !seen.insert(doc.span(step).start) {
                continue;
            }
            reachable.push(step);
            if !is_panel_step(doc, step) {
                continue;
            }
            let repeats: Vec<Node> = doc
                .children(step)
                .into_iter()
                .filter(|&c| doc.name(c) == "StepRepeat")
                .filter_map(|c| doc.attr(c, "stepRef").and_then(|n| by_name.get(n).copied()))
                .collect();
            stack.extend(repeats.into_iter().rev());
        }
    }

    let candidates = if reachable.is_empty() {
        &all_steps
    } else {
        &reachable
    };
    candidates
        .iter()
        .copied()
        .enumerate()
        .min_by_key(|&(i, s)| {
            let is_board = doc.attr(s, "type") == Some("BOARD");
            let is_leaf = doc.child(s, "StepRepeat").is_none();
            let has_comp = doc.child(s, "Component").is_some();
            let rank = if is_board {
                (0u8, !has_comp, !is_leaf)
            } else {
                (1u8, !is_leaf, is_leaf && !has_comp)
            };
            (rank, i)
        })
        .map(|(_, s)| s)
        .context("IPC-2581 document has no Step element")
}

/// Horizontal indentation immediately preceding byte offset `at`, when `at` sits
/// on its own indented line.
fn leading_indent(source: &str, at: usize) -> Option<&str> {
    let indent = &source[source[..at].rfind('\n')? + 1..at];
    indent
        .bytes()
        .all(|b| b == b' ' || b == b'\t')
        .then_some(indent)
}

/// CLI entrypoint for `pcb ipc embed-models`.
pub fn execute(
    ipc_file: &Path,
    board_file: &Path,
    output: &Path,
    resolver: &ModelResolver,
) -> Result<()> {
    let ipc_xml = file_utils::load_ipc_file(ipc_file)?;
    let kicad_pcb = std::fs::read(board_file)
        .with_context(|| format!("Failed to read KiCad board: {}", board_file.display()))?;

    let result = embed_models(&ipc_xml, &kicad_pcb, resolver)?;
    for warning in &result.warnings {
        eprintln!("warning: {warning}");
    }

    let dest = if output.as_os_str() == "-" {
        pcb_ui::write_stdout(|stdout| stdout.write_all(result.xml.as_bytes()))?;
        "stdout".to_string()
    } else {
        file_utils::save_ipc_file(output, &result.xml)?;
        output.display().to_string()
    };
    eprintln!(
        "✓ Embedded {} STEP model(s) across {} component(s) in {dest} ({} -> {} bytes zstd)",
        result.unique_models,
        result.matched_components,
        result.total_raw_bytes,
        result.total_zstd_bytes,
    );
    Ok(())
}

/// CLI entrypoint for `pcb ipc extract-models`.
pub fn execute_extract(ipc_file: &Path, output_dir: &Path) -> Result<()> {
    let ipc_xml = file_utils::load_ipc_file(ipc_file)?;
    let extracted = extract_embedded_models(&ipc_xml)?;

    for (ref_des, refs) in &extracted.components {
        for r in refs {
            if !extracted.models.contains_key(&r.sha256) {
                eprintln!(
                    "warning: component {ref_des} references missing embedded model {}",
                    r.sha256
                );
            }
        }
    }

    std::fs::create_dir_all(output_dir).with_context(|| {
        format!(
            "Failed to create output directory: {}",
            output_dir.display()
        )
    })?;
    extracted
        .models
        .par_iter()
        .try_for_each(|(sha256, bytes)| {
            let path = output_dir.join(format!("{sha256}.step"));
            std::fs::write(&path, bytes)
                .with_context(|| format!("Failed to write STEP model: {}", path.display()))
        })?;

    let manifest = ExtractedManifest {
        models: extracted
            .models
            .iter()
            .map(|(sha256, bytes)| {
                (
                    sha256.clone(),
                    ExtractedModelEntry {
                        file: format!("{sha256}.step"),
                        bytes: bytes.len(),
                    },
                )
            })
            .collect(),
        components: extracted.components,
    };
    let manifest_path = output_dir.join("manifest.json");
    let mut json =
        serde_json::to_string_pretty(&manifest).context("Failed to serialize model manifest")?;
    json.push('\n');
    std::fs::write(&manifest_path, json).with_context(|| {
        format!(
            "Failed to write model manifest: {}",
            manifest_path.display()
        )
    })?;

    let total_bytes: usize = manifest.models.values().map(|m| m.bytes).sum();
    eprintln!(
        "✓ Extracted {} STEP model(s) ({} bytes) across {} component(s) to {}",
        manifest.models.len(),
        total_bytes,
        manifest.components.len(),
        output_dir.display(),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_STEP_A: &[u8] = b"ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION(('test A'),'2;1');\nENDSEC;\nDATA;\n#1 = CARTESIAN_POINT('',(0.,0.,0.));\nENDSEC;\nEND-ISO-10303-21;\n";
    const SAMPLE_STEP_B: &[u8] = b"ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION(('test B'),'2;1');\nENDSEC;\nDATA;\n#1 = CARTESIAN_POINT('',(1.,2.,3.));\nENDSEC;\nEND-ISO-10303-21;\n";

    fn sha(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn encode_kicad_embedded(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(zstd::bulk::compress(bytes, 3).unwrap())
    }

    fn sample_kicad_pcb() -> Vec<u8> {
        format!(
            r#"(kicad_pcb (version 20241229) (layers (0 "F.Cu" signal) (2 "B.Cu" signal))
  (footprint "R_0402" (layer "F.Cu") (at 10 20 90) (property "Reference" "R1")
    (model "kicad-embed://r0402.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0))))
  (footprint "U_MULTI" (layer "F.Cu") (at 30 40 0) (property "Reference" "U1")
    (model "kicad-embed://r0402.step" (offset (xyz 1.25 -0.5 0.1)) (scale (xyz 1 1 2)) (rotate (xyz -90 0 180)))
    (model "kicad-embed://shield.stp" (offset (xyz 0 0 0.5)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
    (model "kicad-embed://hidden.step" (hide yes) (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
    (model "${{UNSET_3DMODEL_DIR}}/missing.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0))))
  (embedded_files
    (file (name "r0402.step") (type model) (data |{}|))
    (file (name "shield.stp") (type model) (data |{}|))))"#,
            encode_kicad_embedded(SAMPLE_STEP_A),
            encode_kicad_embedded(SAMPLE_STEP_B),
        )
        .into_bytes()
    }

    const SAMPLE_IPC: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="board"/>
    <LayerRef name="F.Cu"/><LayerRef name="B.Cu"/><LayerRef name="F.Mask"/><LayerRef name="B.Mask"/>
    <BomRef name="bom"/>
  </Content>
  <LogisticHeader>
    <Role id="Owner" roleFunction="SENDER"/>
    <Enterprise id="UNKNOWN" code="NONE"/>
    <Person name="UNKNOWN" enterpriseRef="UNKNOWN" roleRef="Owner"/>
  </LogisticHeader>
  <HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="KiCad EDA" lastChange="2026-01-01T00:00:00Z">
    <FileRevision fileRevisionId="1" comment="Initial export">
      <SoftwarePackage name="KiCad" revision="10.0.8" vendor="KiCad EDA">
        <Certification certificationStatus="SELFTEST"/>
      </SoftwarePackage>
    </FileRevision>
  </HistoryRecord>
  <Bom name="bom">
    <BomHeader assembly="board" revision="1"><StepRef name="board"/></BomHeader>
    <BomItem OEMDesignNumberRef="part-r" quantity="1" category="ELECTRICAL">
      <RefDes name="R1" packageRef="R0402" populate="true" layerRef="F.Cu"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-u" quantity="1" category="ELECTRICAL">
      <RefDes name="U1" packageRef="QFN" populate="true" layerRef="F.Cu"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
  </Bom>
  <Ecad name="board">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="F.Cu" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="B.Cu" layerFunction="SIGNAL" side="BOTTOM" polarity="POSITIVE"/>
      <Layer name="F.Mask" layerFunction="SOLDERMASK" side="TOP" polarity="POSITIVE"/>
      <Layer name="B.Mask" layerFunction="SOLDERMASK" side="BOTTOM" polarity="POSITIVE"/>
      <Stackup name="PRIMARY" overallThickness="1.6" tolPlus="0.16" tolMinus="0.16" whereMeasured="METAL" stackupStatus="SPECIFIED">
        <StackupGroup name="GROUP_1" thickness="1.6" tolPlus="0.16" tolMinus="0.16">
          <StackupLayer layerOrGroupRef="F.Cu" thickness="0.035" tolPlus="0.005" tolMinus="0.005" sequence="1"/>
          <StackupLayer layerOrGroupRef="B.Cu" thickness="0.035" tolPlus="0.005" tolMinus="0.005" sequence="2"/>
        </StackupGroup>
      </Stackup>
      <Step name="board" type="BOARD">
        <NonstandardAttribute name="FOOTPRINT_COUNT" type="INTEGER" value="2"/>
        <Datum x="0" y="0"/>
        <Profile><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="50" y="0"/><PolyStepSegment x="50" y="50"/><PolyStepSegment x="0" y="50"/><PolyStepSegment x="0" y="0"/></Polygon></Profile>
        <Package name="R0402" type="OTHER" pinOneOrientation="LEFT">
          <Outline><Polygon><PolyBegin x="-0.5" y="-0.25"/><PolyStepSegment x="0.5" y="-0.25"/><PolyStepSegment x="0.5" y="0.25"/><PolyStepSegment x="-0.5" y="0.25"/><PolyStepSegment x="-0.5" y="-0.25"/></Polygon><LineDesc lineEnd="ROUND" lineWidth="0.1"/></Outline>
        </Package>
        <Package name="QFN" type="OTHER" pinOneOrientation="UPPER_LEFT">
          <Outline><Polygon><PolyBegin x="-2" y="-2"/><PolyStepSegment x="2" y="-2"/><PolyStepSegment x="2" y="2"/><PolyStepSegment x="-2" y="2"/><PolyStepSegment x="-2" y="-2"/></Polygon><LineDesc lineEnd="ROUND" lineWidth="0.1"/></Outline>
        </Package>
        <Component refDes="R1" packageRef="R0402" layerRef="F.Cu" mountType="SMT" part="part-r"><Xform rotation="90.0"/><Location x="10" y="-20"/></Component>
        <Component refDes="U1" packageRef="QFN" layerRef="F.Cu" mountType="SMT" part="part-u"><Location x="30" y="-40"/></Component>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>
"#;

    #[test]
    fn round_trips_models_validates_schema_and_is_idempotent() {
        ipc2581::validate(SAMPLE_IPC).unwrap();
        let pcb = sample_kicad_pcb();

        let result = embed_models(SAMPLE_IPC, &pcb, &ModelResolver::default()).unwrap();
        assert_eq!((result.unique_models, result.matched_components), (2, 2));
        assert_eq!(result.warnings.len(), 1);
        assert!(result.warnings[0].contains("UNSET_3DMODEL_DIR"));

        ipc2581::validate(&result.xml).unwrap();
        assert!(result.xml.contains(r#"name="FOOTPRINT_COUNT""#));
        assert!(
            !result
                .xml
                .contains(r#"diode.model.0.offset_mm" type="STRING" value="0,0,0""#)
        );

        let extracted = extract_embedded_models(&result.xml).unwrap();
        let (sha_a, sha_b) = (sha(SAMPLE_STEP_A), sha(SAMPLE_STEP_B));
        assert_eq!(extracted.models[&sha_a], SAMPLE_STEP_A);
        assert_eq!(extracted.models[&sha_b], SAMPLE_STEP_B);
        assert_eq!(
            extracted.components["R1"],
            vec![ComponentModelRef {
                sha256: sha_a.clone(),
                offset_mm: [0.0; 3],
                rotate_deg: [0.0; 3],
                scale: [1.0; 3],
            }]
        );
        assert_eq!(
            extracted.components["U1"],
            vec![
                ComponentModelRef {
                    sha256: sha_a,
                    offset_mm: [1.25, -0.5, 0.1],
                    rotate_deg: [-90.0, 0.0, 180.0],
                    scale: [1.0, 1.0, 2.0],
                },
                ComponentModelRef {
                    sha256: sha_b,
                    offset_mm: [0.0, 0.0, 0.5],
                    rotate_deg: [0.0; 3],
                    scale: [1.0; 3],
                },
            ]
        );

        let second = embed_models(&result.xml, &pcb, &ModelResolver::default()).unwrap();
        ipc2581::validate(&second.xml).unwrap();
        let extracted2 = extract_embedded_models(&second.xml).unwrap();
        assert_eq!(extracted2.models, extracted.models);
        assert_eq!(extracted2.components, extracted.components);
    }

    #[test]
    fn embedded_models_survive_board_array_and_edit_commands() {
        let embedded =
            embed_models(SAMPLE_IPC, &sample_kicad_pcb(), &ModelResolver::default()).unwrap();
        let expected = extract_embedded_models(&embedded.xml).unwrap();
        let assert_preserved = |xml: &str| {
            ipc2581::validate(xml).unwrap();
            let got = extract_embedded_models(xml).unwrap();
            assert_eq!(got.models, expected.models);
            assert_eq!(got.components, expected.components);
        };

        let pop = crate::commands::population_edit::set_population(
            &embedded.xml,
            &["R1".to_string()],
            &[],
        )
        .unwrap()
        .unwrap();
        assert_preserved(&pop);

        let prov_input: crate::commands::provenance_edit::ProvenanceInput =
            serde_json::from_str(include_str!("testdata/provenance.json")).unwrap();
        let prov = crate::commands::provenance_edit::set_provenance(&pop, &prov_input).unwrap();
        assert_preserved(&prov);

        let array = crate::commands::board_array::create_board_array(
            &prov,
            &crate::commands::board_array::BoardArrayCreateOptions {
                columns: 2,
                rows: 1,
                board_margin_mm: crate::commands::EdgeInsetsMm::all(5.0),
                edge_rail_mm: crate::commands::EdgeInsetsMm::all(5.0),
            },
            false,
            crate::commands::board_array::Separation::MouseBite,
            pcb_ir::geom::Resolution::default(),
        )
        .unwrap();
        assert_preserved(&array.xml);

        let (pruned, _) = crate::commands::unused_via_lands::remove_unused_via_lands(
            &array.xml,
            pcb_ir::geom::Resolution::default(),
        )
        .unwrap();
        assert_preserved(&pruned);

        let dir = tempfile::tempdir().unwrap();
        let (in_xml, sel_json, bom_out) = (
            dir.path().join("array.xml"),
            dir.path().join("sel.json"),
            dir.path().join("bom.xml"),
        );
        std::fs::write(&in_xml, &pruned).unwrap();
        std::fs::write(
            &sel_json,
            serde_json::json!([{
                "path": "part-r", "refdes": "R1",
                "manufacturerId": "00000000-0000-0000-0000-000000000001",
                "manufacturer": "Yageo", "mpn": "RC0402FR-0710KL"
            }])
            .to_string(),
        )
        .unwrap();
        crate::commands::bom_edit::execute_selections(&in_xml, &sel_json, &bom_out).unwrap();
        let bom_xml = std::fs::read_to_string(&bom_out).unwrap();
        assert_preserved(&bom_xml);

        let fab = crate::commands::fabrication::strip_non_manufacturing(&bom_xml).unwrap();
        assert!(!fab.contains("diode.model."));
    }

    #[test]
    fn compresses_external_step_respects_allow_list_and_warns_on_wrl() {
        let dir = tempfile::tempdir().unwrap();
        let (allowed, secret) = (dir.path().join("allowed"), dir.path().join("secret"));
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::write(allowed.join("ext.step"), SAMPLE_STEP_A).unwrap();
        std::fs::write(allowed.join("legacy.wrl"), b"#VRML V2.0 utf8\n").unwrap();
        std::fs::write(secret.join("escape.step"), SAMPLE_STEP_B).unwrap();

        let pcb = r#"(kicad_pcb (version 20241229) (layers (0 "F.Cu" signal))
  (footprint "R_0402" (layer "F.Cu") (at 10 20) (property "Reference" "R1")
    (model "${MODELS}/ext.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
    (model "${MODELS}/legacy.wrl" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
    (model "${MODELS}/../secret/escape.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))))"#;

        let resolver = ModelResolver::default().define("MODELS", &allowed).unwrap();
        let result = embed_models(SAMPLE_IPC, pcb.as_bytes(), &resolver).unwrap();
        assert_eq!((result.unique_models, result.matched_components), (1, 1));
        assert_eq!(result.warnings.len(), 2);
        assert!(result.warnings.iter().any(|w| w.contains("legacy.wrl")));
        assert!(result.warnings.iter().any(|w| w.contains("escape.step")));

        ipc2581::validate(&result.xml).unwrap();
        let extracted = extract_embedded_models(&result.xml).unwrap();
        let sha_a = sha(SAMPLE_STEP_A);
        assert_eq!(extracted.models[&sha_a], SAMPLE_STEP_A);
        assert_eq!(extracted.components["R1"][0].sha256, sha_a);
    }

    #[test]
    fn extract_models_writes_step_files_and_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let (pcb_path, ipc_in, ipc_out, out_dir) = (
            dir.path().join("board.kicad_pcb"),
            dir.path().join("in.xml"),
            dir.path().join("embedded.xml"),
            dir.path().join("unpacked"),
        );
        std::fs::write(&pcb_path, sample_kicad_pcb()).unwrap();
        std::fs::write(&ipc_in, SAMPLE_IPC).unwrap();

        execute(&ipc_in, &pcb_path, &ipc_out, &ModelResolver::default()).unwrap();
        execute_extract(&ipc_out, &out_dir).unwrap();

        let (sha_a, sha_b) = (sha(SAMPLE_STEP_A), sha(SAMPLE_STEP_B));
        assert_eq!(
            std::fs::read(out_dir.join(format!("{sha_a}.step"))).unwrap(),
            SAMPLE_STEP_A
        );
        assert_eq!(
            std::fs::read(out_dir.join(format!("{sha_b}.step"))).unwrap(),
            SAMPLE_STEP_B
        );

        let manifest: ExtractedManifest =
            serde_json::from_slice(&std::fs::read(out_dir.join("manifest.json")).unwrap()).unwrap();
        let expected =
            extract_embedded_models(&std::fs::read_to_string(&ipc_out).unwrap()).unwrap();
        assert_eq!(manifest.models[&sha_a].bytes, SAMPLE_STEP_A.len());
        assert_eq!(manifest.models[&sha_b].file, format!("{sha_b}.step"));
        assert_eq!(manifest.components, expected.components);
    }

    #[test]
    fn edge_cases_prefixes_step_selection_duplicate_refdes_and_size_cap() {
        let pcb = sample_kicad_pcb();

        // Prefixed XML (no default xmlns) stays XSD-valid.
        let prefixed = SAMPLE_IPC
            .replace(
                r#"xmlns="http://webstds.ipc.org/2581""#,
                r#"xmlns:ipc="http://webstds.ipc.org/2581""#,
            )
            .replace('<', "<ipc:")
            .replace("<ipc:/", "</ipc:")
            .replace("<ipc:?", "<?");
        let embedded = embed_models(&prefixed, &pcb, &ModelResolver::default()).unwrap();
        ipc2581::validate(&embedded.xml).unwrap();
        assert!(embedded.xml.contains("<ipc:NonstandardAttribute "));
        assert_eq!(
            extract_embedded_models(&embedded.xml).unwrap().models.len(),
            2
        );

        // Step selection: unused BOARD before PALLET, BOARD repeating BOARD, and missing StepRef with IC first.
        let cases = [
            SAMPLE_IPC
                .replace(r#"<StepRef name="board"/>"#, r#"<StepRef name="panel"/>"#)
                .replace(
                    r#"<Step name="board" type="BOARD">"#,
                    r#"<Step name="unused" type="BOARD"><Datum x="0" y="0"/><Component refDes="R1" packageRef="R0402" layerRef="F.Cu" mountType="SMT" part="part-r"><Location x="1" y="1"/></Component></Step>
      <Step name="panel" type="PALLET"><Datum x="0" y="0"/><StepRepeat stepRef="board" x="0" y="0" angle="0" mirror="false" nx="1" ny="1" dx="0" dy="0"/></Step>
      <Step name="board" type="BOARD">"#,
                ),
            SAMPLE_IPC.replace(
                r#"<Step name="board" type="BOARD">
        <NonstandardAttribute name="FOOTPRINT_COUNT" type="INTEGER" value="2"/>
        <Datum x="0" y="0"/>"#,
                r#"<Step name="aux" type="BOARD"><Datum x="0" y="0"/><Component refDes="J1" packageRef="R0402" layerRef="F.Cu" mountType="SMT" part="part-r"><Location x="5" y="-5"/></Component></Step>
      <Step name="board" type="BOARD">
        <NonstandardAttribute name="FOOTPRINT_COUNT" type="INTEGER" value="2"/>
        <Datum x="0" y="0"/>
        <StepRepeat stepRef="aux" x="0" y="0" angle="0" mirror="false" nx="1" ny="1" dx="0" dy="0"/>"#,
            ),
            SAMPLE_IPC
                .replace("    <StepRef name=\"board\"/>\n", "")
                .replace(
                    r#"<Step name="board" type="BOARD">"#,
                    r#"<Step name="die" type="IC"><Datum x="0" y="0"/></Step>
      <Step name="board" type="BOARD">"#,
                ),
        ];
        for xml in cases {
            let embedded = embed_models(&xml, &pcb, &ModelResolver::default()).unwrap();
            let doc = Doc::parse(&embedded.xml).unwrap();
            assert_eq!(
                doc.attr(find_board_step(&doc).unwrap(), "name"),
                Some("board")
            );
            let got = extract_embedded_models(&embedded.xml).unwrap();
            assert_eq!((got.models.len(), got.components.len()), (2, 2));
        }

        // Duplicate Component refDes preserves all placements during extraction.
        let dup_pcb = format!(
            r#"(kicad_pcb (version 20241229) (layers (0 "F.Cu" signal))
  (footprint "CONN_V" (layer "F.Cu") (at 10 10) (property "Reference" "J1")
    (model "kicad-embed://a.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0))))
  (footprint "CONN_RA" (layer "F.Cu") (at 20 10) (property "Reference" "J1")
    (model "kicad-embed://b.step" (offset (xyz 0 0 1)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0))))
  (embedded_files
    (file (name "a.step") (type model) (data |{}|))
    (file (name "b.step") (type model) (data |{}|))))"#,
            encode_kicad_embedded(SAMPLE_STEP_A),
            encode_kicad_embedded(SAMPLE_STEP_B),
        );
        let dup_ipc = SAMPLE_IPC
            .replace(r#"refDes="R1""#, r#"refDes="J1""#)
            .replace(r#"refDes="U1""#, r#"refDes="J1""#);
        let dup_out =
            embed_models(&dup_ipc, dup_pcb.as_bytes(), &ModelResolver::default()).unwrap();
        let dup = extract_embedded_models(&dup_out.xml).unwrap();
        assert_eq!(dup.components["J1"].len(), 2);
        assert_eq!(dup.components["J1"][0].sha256, sha(SAMPLE_STEP_A));
        assert_eq!(dup.components["J1"][1].sha256, sha(SAMPLE_STEP_B));
        assert_eq!(dup.components["J1"][1].offset_mm, [0.0, 0.0, 1.0]);

        // Decoded STEP payloads above the size cap are rejected before embedding.
        let loaded = || pcb_step::LoadedModel {
            bytes: SAMPLE_STEP_A.to_vec(),
            format: ModelFormat::Step,
        };
        assert!(encode_loaded_model("ok.step", loaded(), None, SAMPLE_STEP_A.len() as u64).is_ok());
        let err = encode_loaded_model(
            "huge.step",
            loaded(),
            None,
            (SAMPLE_STEP_A.len() - 1) as u64,
        )
        .err()
        .unwrap();
        assert!(
            err.contains("huge.step") && err.contains("exceeds"),
            "{err}"
        );
    }
}
