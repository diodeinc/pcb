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

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Read as _;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use ipc2581::edit::{Doc, Edit, Node};
use ipc2581::write::fmt_num;
use pcb_step::{Board, FootprintModel, ModelFile, ModelFormat, ModelResolver, Side};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::utils::history::{prefixed, tag_prefix};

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
    let mut components = BTreeMap::<_, Vec<_>>::new();

    for child in doc.children(board_step) {
        if is_model_attr(doc, child) {
            existing_step_attrs.push(child);
        } else if doc.name(child) != "NonstandardAttribute" {
            step_anchor.get_or_insert(child);
            if doc.name(child) == "Component"
                && let Some(ref_des) = doc.attr(child, "refDes").filter(|s| !s.is_empty())
            {
                components.entry(ref_des).or_default().push(child);
            }
        }
    }

    let mut warnings = Vec::new();
    let components = component_models(doc, components, board, &mut warnings);
    let files: BTreeSet<_> = components
        .iter()
        .flat_map(|(_, models)| models.iter().map(|m| &m.file))
        .collect();
    let resolved: Vec<_> = files
        .into_par_iter()
        .map(|file| (file, load_and_encode_model(board, resolver, file)))
        .collect();

    let mut file_to_sha = HashMap::with_capacity(resolved.len());
    let mut models_by_sha: BTreeMap<String, EncodedModel> = BTreeMap::new();

    for (file, outcome) in resolved {
        match outcome {
            Ok(encoded) => {
                file_to_sha.insert(file, encoded.sha256.clone());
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

    let mut matched_components = 0usize;

    for (comp_node, placements) in &components {
        let comp_node = *comp_node;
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
        for (index, (p, sha256)) in placements
            .iter()
            .filter_map(|p| Some((p, file_to_sha.get(&p.file)?)))
            .enumerate()
        {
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
        }
        matched_components += usize::from(!desired.is_empty());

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

/// KiCad replaces `:` with `_` in XML names and adds `_<number>` on
/// conflict. Which footprint got which suffix is the exporter's decision:
/// use its actual Location rather than recreating its identifier allocator.
fn component_models(
    doc: &Doc<'_>,
    components: BTreeMap<&str, Vec<Node>>,
    board: &Board<'_>,
    warnings: &mut Vec<String>,
) -> Vec<(Node, Vec<FootprintModel>)> {
    let mut by_name = HashMap::<String, Vec<_>>::new();
    for (index, (reference, at, side)) in board.footprint_placements().enumerate() {
        if reference.is_empty() {
            continue;
        }
        if reference.contains(':') {
            by_name
                .entry(reference.replace(':', "_"))
                .or_default()
                .push((index, at, side));
        }
        by_name
            .entry(reference.into_owned())
            .or_default()
            .push((index, at, side));
    }
    let ecad = doc.root().ok().and_then(|root| doc.child(root, "Ecad"));
    let units = ecad
        .and_then(|ecad| doc.child(ecad, "CadHeader"))
        .and_then(|header| doc.attr(header, "units"))
        .and_then(|s| ipc2581::types::Units::from_ipc(s).ok());
    let sides: HashMap<_, _> = ecad
        .and_then(|e| doc.child(e, "CadData"))
        .into_iter()
        .flat_map(|data| doc.children(data))
        .filter(|&node| doc.name(node) == "Layer")
        .filter_map(|layer| {
            let side = match doc.attr(layer, "side")? {
                "TOP" => Side::Front,
                "BOTTOM" => Side::Back,
                _ => return None,
            };
            Some((doc.attr(layer, "name")?, side))
        })
        .collect();
    let mut result = Vec::new();
    for (name, nodes) in components {
        let exact = by_name.get(name).map(Vec::as_slice).unwrap_or_default();
        let suffixed = name
            .rsplit_once('_')
            .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|(base, _)| by_name.get(base))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let matched = match_footprints(doc, &nodes, exact, suffixed, units, &sides);
        for (node, index) in nodes.into_iter().zip(matched) {
            if index.is_none() && !(exact.is_empty() && suffixed.is_empty()) {
                warnings.push(format!(
                    "{name}: no unique footprint at exported location; skipped 3D models"
                ));
            }
            let models = index
                .into_iter()
                .flat_map(|i| board.footprint_models(i))
                .filter(|model| {
                    if model.hidden {
                        return false;
                    }
                    if model.scale.iter().all(|v| v.is_finite() && *v > 0.0) {
                        return true;
                    }
                    warnings.push(format!(
                        "{name}: skipped 3D model {} with non-positive scale {:?}",
                        model.file.path, model.scale
                    ));
                    false
                })
                .collect();
            result.push((node, models));
        }
    }
    result
}

/// Match one group of identically named IPC components. Only an equal-sized
/// group of unsuffixed references has the legacy declaration-order fallback.
fn match_footprints(
    doc: &Doc<'_>,
    nodes: &[Node],
    exact: &[(usize, [f64; 2], Side)],
    suffixed: &[(usize, [f64; 2], Side)],
    units: Option<ipc2581::types::Units>,
    sides: &HashMap<&str, Side>,
) -> Vec<Option<usize>> {
    let ordered_fallback = suffixed.is_empty() && exact.len() == nodes.len();
    if ordered_fallback && exact.len() == 1 {
        return vec![Some(exact[0].0)];
    }
    let mut matched = vec![None; nodes.len()];
    let mut claimed = HashSet::new();
    let mut candidates = Vec::new();
    for (i, &node) in nodes.iter().enumerate() {
        let loc = doc.child(node, "Location");
        let coord = |axis| {
            Some(ipc2581::units::to_mm(
                doc.attr(loc?, axis)?.parse().ok()?,
                units?,
            ))
        };
        if let Some((x, y)) = coord("x").zip(coord("y")) {
            let mut hits = Vec::new();
            let mut best = f64::INFINITY;
            for &(id, [fx, fy], face) in exact.iter().chain(suffixed) {
                let delta = (x - fx).abs().max((y - fy).abs());
                // Allow export rounding but prefer the actual coordinate over
                // a neighbour that happens to be inside the same tolerance.
                if delta > 1e-4 {
                    continue;
                }
                if delta < best - EPSILON {
                    hits.clear();
                    best = delta;
                }
                if (delta - best).abs() <= EPSILON {
                    hits.push((id, face));
                }
            }
            if hits.len() > 1
                && let Some(side) = doc
                    .attr(node, "layerRef")
                    .and_then(|layer| sides.get(layer))
            {
                hits.retain(|(_, face)| face == side);
            }
            if !hits.is_empty() {
                candidates.push((i, hits, best));
            }
        }
    }
    // First reserve unambiguous positions. For co-located legacy occurrences,
    // prefer board order *at that position* before considering unplaced nodes.
    candidates
        .sort_by(|(_, a, da), (_, b, db)| a.len().cmp(&b.len()).then_with(|| da.total_cmp(db)));
    for (i, hits, _) in candidates {
        let mut free = hits
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| !claimed.contains(id));
        if let Some(id) = free.next()
            && (ordered_fallback || free.next().is_none())
        {
            matched[i] = Some(id);
            claimed.insert(id);
        }
    }
    if ordered_fallback {
        let mut rest = exact
            .iter()
            .map(|(id, ..)| *id)
            .filter(|id| !claimed.contains(id));
        for slot in matched.iter_mut().filter(|slot| slot.is_none()) {
            *slot = rest.next();
        }
    }
    matched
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
        let tag = prefixed(tag_prefix(doc.source(parent)), "NonstandardAttribute");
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
    file: &ModelFile,
) -> std::result::Result<EncodedModel, String> {
    let path = &file.path;
    let (loaded, existing_zstd) = board
        .load_model_with_zstd(resolver, file)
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
    fn co_located_duplicates_keep_the_model_from_their_own_side_and_scope() {
        let [a, b] = [SAMPLE_STEP_A, SAMPLE_STEP_B].map(encode_kicad_embedded);
        let board = format!(
            r#"(kicad_pcb
            (footprint "P" (layer "F.Cu") (at 30 40) (property "Reference" "J1")
                (model "kicad-embed://part.step")
                (embedded_files (file (name "part.step") (type model) (data |{a}|))
                                (file (name "front.step") (type model) (data |{a}|))))
            (footprint "P" (layer "B.Cu") (at 30 40) (property "Reference" "J1")
                (model "kicad-embed://part.step") (model "kicad-embed://front.step"))
            (embedded_files (file (name "part.step") (type model) (data |{b}|))))"#
        );
        let xml = SAMPLE_IPC
            .replace(
                r#"refDes="R1" packageRef="R0402" layerRef="F.Cu""#,
                r#"refDes="J1" packageRef="R0402" layerRef="underside""#,
            )
            .replace("B.Cu", "underside")
            .replace(r#"refDes="U1""#, r#"refDes="J1_1""#)
            .replace(r#"x="10" y="-20""#, r#"x="30" y="-40""#);
        let result = embed_models(&xml, board.as_bytes(), &ModelResolver::default()).unwrap();
        let extracted = extract_embedded_models(&result.xml).unwrap();
        for (name, bytes) in [("J1", SAMPLE_STEP_B), ("J1_1", SAMPLE_STEP_A)] {
            let [model] = extracted.components[name].as_slice() else {
                panic!("expected one model on {name}")
            };
            assert_eq!(model.sha256, sha(bytes));
        }
    }

    #[test]
    fn rewritten_refdes_selects_the_footprint_at_the_exported_location() {
        // Source order is the reverse of IPC order; both references normalize
        // to TP_1, and the footprint whose name won has no model at all.
        let board = format!(
            r#"(kicad_pcb
            (footprint "P" (at 30 40) (property "Reference" "TP:1") (model "kicad-embed://part.step"))
            (footprint "P" (at 10 20) (property "Reference" "TP_1"))
            (embedded_files (file (name "part.step") (type model) (data |{}|))))"#,
            encode_kicad_embedded(SAMPLE_STEP_A)
        );
        let xml = SAMPLE_IPC.replace("R1", "TP_1").replace("U1", "TP_1_1");
        let result = embed_models(&xml, board.as_bytes(), &ModelResolver::default()).unwrap();
        let extracted = extract_embedded_models(&result.xml).unwrap();
        assert!(!extracted.components.contains_key("TP_1"));
        assert_eq!(extracted.components["TP_1_1"][0].sha256, sha(SAMPLE_STEP_A));
    }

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

        // Reverse IPC and footprint order. The second Component identifies
        // A by Location even when the first Component lacks a usable location.
        for first in [r#"x="20" y="-10""#, r#"x="90" y="-90""#] {
            let xml = dup_ipc
                .replace(r#"x="10" y="-20""#, first)
                .replace(r#"x="30" y="-40""#, r#"x="10" y="-10""#);
            let out = embed_models(&xml, dup_pcb.as_bytes(), &ModelResolver::default()).unwrap();
            let got = extract_embedded_models(&out.xml).unwrap();
            let refs = &got.components["J1"];
            assert_eq!(refs[0].sha256, sha(SAMPLE_STEP_B));
            assert_eq!(refs[0].offset_mm, [0.0, 0.0, 1.0]);
            assert_eq!(refs[1].sha256, sha(SAMPLE_STEP_A));
        }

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
