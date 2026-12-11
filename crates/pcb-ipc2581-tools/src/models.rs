//! The STEP models `pcb ipc embed-models` puts in an IPC-2581 file, read back
//! without the KiCad side of embedding.
//!
//! On the canonical board `<Step>`, one `NonstandardAttribute` per unique STEP
//! payload: `name="diode.model.<sha256>"`, `value="<base64(zstd(step_bytes))>"`.
//! On each `<Component>` in that `<Step>`, `diode.model.<i>.sha256` and the
//! model's KiCad footprint transform: `offset_mm`, `rotate_deg` and `scale`,
//! each `"x,y,z"` and omitted at its identity.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read as _;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use ipc2581::edit::{Doc, Node};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Largest decompressed model read back.
const MAX_MODEL_BYTES: u64 = 256 << 20;

/// Prefix shared by embedded model payload attributes on `<Step>` and model
/// placement reference attributes on `<Component>`.
pub const MODEL_ATTRIBUTE_PREFIX: &str = "diode.model.";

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

/// Extract embedded STEP models and per-component placement references from an
/// IPC-2581 document, verifying each model's SHA-256 digest.
pub fn extract_embedded_models(ipc_xml: &str) -> Result<ExtractedModels> {
    let doc = Doc::parse(ipc_xml).context("Failed to parse IPC-2581 XML")?;
    let board_step = find_board_step(&doc)?;
    extract_step(&doc, board_step)
}

/// [`extract_embedded_models`] from the `<Step>` named `step`, for a caller
/// that has already chosen the board.
pub fn extract_step_models(ipc_xml: &str, step: &str) -> Result<ExtractedModels> {
    let doc = Doc::parse(ipc_xml).context("Failed to parse IPC-2581 XML")?;
    let cad_data = doc
        .child(doc.root()?, "Ecad")
        .and_then(|ecad| doc.child(ecad, "CadData"))
        .context("IPC-2581 document has no CadData element")?;
    let board_step = doc
        .children(cad_data)
        .into_iter()
        .find(|&s| doc.name(s) == "Step" && doc.attr(s, "name") == Some(step))
        .with_context(|| format!("IPC-2581 document has no step '{step}'"))?;
    extract_step(&doc, board_step)
}

fn extract_step(doc: &Doc<'_>, board_step: Node) -> Result<ExtractedModels> {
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
                let placements = parse_component_model_refs(doc, child)?;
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
                .take(MAX_MODEL_BYTES + 1)
                .read_to_end(&mut step_bytes)
                .with_context(|| format!("Invalid zstd stream for embedded model {sha256}"))?;
            if step_bytes.len() as u64 > MAX_MODEL_BYTES {
                bail!(
                    "Embedded model {sha256} exceeds {} byte decompressed size limit",
                    MAX_MODEL_BYTES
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
    component_model_refs(
        doc.children(comp_node)
            .into_iter()
            .filter(|&child| doc.name(child) == "NonstandardAttribute")
            .filter_map(|child| Some((doc.attr(child, "name")?, doc.attr(child, "value")?))),
    )
}

/// The model placements a `<Component>`'s nonstandard attributes, given as
/// name and value, describe.
pub fn component_model_refs<'a>(
    attributes: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<Vec<ComponentModelRef>> {
    let mut by_index: BTreeMap<usize, ComponentModelRef> = BTreeMap::new();
    for (name, value) in attributes {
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
pub(crate) fn find_board_step(doc: &Doc<'_>) -> Result<Node> {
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
