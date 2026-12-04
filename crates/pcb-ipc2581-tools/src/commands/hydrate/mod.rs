//! Single-pass IPC-2581 hydration: applies provenance, population, BOM
//! selections, and optional embedded STEP models with one `Doc::parse`, one
//! `Doc::apply`, one `reformat_xml`, and one history entry.

#[cfg(feature = "cli")]
pub mod bom;
pub mod provenance;

use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(feature = "cli")]
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use ipc2581::XmlWriter;
use ipc2581::edit::{Doc, Edit, Node};
use serde::Deserialize;

use crate::accessors::{ConfigurationSpec, PropertyValue};
#[cfg(feature = "cli")]
use crate::utils::file::{ipc_text, is_zstd, save_ipc_file};
use crate::utils::history::{file_revision_edits, prefixed, revision_edits, tag_prefix};

#[cfg(feature = "cli")]
pub use bom::{BomSelection, DigiKeyAttributes};
pub use provenance::{Party, ProvenanceInput};

pub const HYDRATE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct PopulationInput {
    pub dnp: Vec<String>,
    pub populate: Vec<String>,
}

/// JSON manifest accepted by `pcb ipc hydrate --manifest`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HydrateManifest {
    pub schema_version: u32,
    pub provenance: Option<ProvenanceInput>,
    pub population: Option<PopulationInput>,
    #[cfg(feature = "cli")]
    pub bom: Option<Vec<BomSelection>>,
    #[cfg(feature = "cli")]
    pub models: Option<ModelsInput>,
}

#[cfg(feature = "cli")]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelsInput {
    pub board: PathBuf,
    #[serde(default)]
    pub project_models: bool,
    #[serde(default)]
    pub model_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub model_vars: BTreeMap<String, PathBuf>,
}

/// Outcome of [`hydrate`]. `xml` is `None` when nothing changed.
#[derive(Debug, Default)]
pub struct HydrateResult {
    pub xml: Option<String>,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Default)]
pub(crate) struct HydrateContext {
    pub header: LogisticHeaderState,
    pub cad_header: Option<Node>,
    added_specs: HashSet<String>,
    pub replaced_offer_chars: HashSet<usize>,
    pub post_bom_ent_refs: HashSet<String>,
    pub avl_replaced: bool,
    pub history_author: Option<String>,
    pub history_attrs: Vec<(&'static str, String)>,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
}

impl HydrateContext {
    pub(crate) fn upsert_spec(
        &mut self,
        doc: &Doc<'_>,
        spec: &ConfigurationSpec,
        edits: &mut Vec<Edit>,
    ) -> Result<()> {
        let header = self
            .cad_header
            .context("IPC-2581 has no CadHeader to record the provenance spec in")?;
        ensure!(
            self.added_specs.insert(spec.name.clone()),
            "Duplicate provenance spec: {}",
            spec.name
        );
        let existing = children_named(doc, header, "Spec")
            .find(|&c| doc.attr(c, "name") == Some(spec.name.as_str()));
        let p = tag_prefix(doc.source(header));
        let q = |local| prefixed(p, local);
        let mut w = XmlWriter::new();
        w.start_element(&q("Spec"), &[("name", spec.name.as_str())]);
        w.start_element(&q("General"), &[("type", "CONFIGURATION")]);
        for (k, v) in &spec.properties {
            match v {
                PropertyValue::Text(t) => {
                    w.empty_element(&q("Property"), &[("name", k.as_str()), ("text", t)]);
                }
                PropertyValue::Number(n) => {
                    let val = n.to_string();
                    w.empty_element(&q("Property"), &[("name", k.as_str()), ("value", &val)]);
                }
                PropertyValue::Quantity(qty) => {
                    ensure!(
                        ipc2581::schema_enumeration("propertyUnitType")
                            .contains(&qty.unit.as_str()),
                        "unit {:?} is not an IPC-2581C propertyUnitType",
                        qty.unit
                    );
                    let val = qty.value.to_string();
                    w.empty_element(
                        &q("Property"),
                        &[
                            ("name", k.as_str()),
                            ("value", &val),
                            ("unit", qty.unit.as_str()),
                        ],
                    );
                }
            }
        }
        w.end_element(&q("General"));
        w.end_element(&q("Spec"));
        let xml = w.into_string();
        match existing {
            Some(node) if xml_nodes_eq(doc, &[node], &xml) => {}
            Some(node) => edits.push(doc.replace(node, xml)),
            None => edits.push(match children_named(doc, header, "ChangeRec").next() {
                Some(c) => doc.insert_before(c, xml),
                None => doc.append_inside(header, xml),
            }),
        }
        Ok(())
    }

    #[cfg(feature = "cli")]
    pub(crate) fn has_spec(&self, doc: &Doc<'_>, name: &str) -> bool {
        self.added_specs.contains(name)
            || self.cad_header.is_some_and(|h| {
                children_named(doc, h, "Spec").any(|c| doc.attr(c, "name") == Some(name))
            })
    }
}

/// Hydrate `xml` according to `manifest` in one parse, apply, and reformat pass.
pub fn hydrate(xml: &str, manifest: &HydrateManifest) -> Result<HydrateResult> {
    hydrate_inner(xml, manifest, false)
}

pub(crate) fn hydrate_inner(
    xml: &str,
    manifest: &HydrateManifest,
    strict_population: bool,
) -> Result<HydrateResult> {
    ensure!(
        manifest.schema_version == HYDRATE_SCHEMA_VERSION,
        "Unsupported hydrate manifest schema_version {}; expected {HYDRATE_SCHEMA_VERSION}",
        manifest.schema_version
    );

    #[cfg(feature = "cli")]
    let (doc, embedded) = parse_doc_and_models(xml, manifest.models.as_ref())?;
    #[cfg(not(feature = "cli"))]
    let doc = Doc::parse(xml)?;

    let root = doc.ipc_root()?;
    let mut ctx = HydrateContext {
        header: LogisticHeaderState::from_doc(&doc, root),
        cad_header: doc
            .child(root, "Ecad")
            .and_then(|e| doc.child(e, "CadHeader")),
        ..Default::default()
    };
    let mut edits = Vec::new();
    let mut history_changed = false;
    if let Some(prov) = &manifest.provenance {
        let before = (edits.len(), ctx.header.revisions);
        provenance::provenance_edits(&doc, &mut ctx, prov, &mut edits)?;
        history_changed = !ctx.history_attrs.is_empty()
            && doc.child(root, "HistoryRecord").is_none_or(|r| {
                doc.source(r).ends_with("/>")
                    || ctx
                        .history_attrs
                        .iter()
                        .any(|(k, v)| doc.attr(r, k) != Some(v.as_str()))
            });
        if (edits.len(), ctx.header.revisions) != before || history_changed {
            ctx.notes.push("Provenance updated".into());
        }
    }
    if let Some(pop) = &manifest.population {
        population_edits(&doc, &mut ctx, pop, strict_population, &mut edits)?;
    }
    #[cfg(feature = "cli")]
    if let Some(selections) = &manifest.bom {
        let before = (edits.len(), ctx.header.revisions);
        let count = bom::bom_edits(&doc, &mut ctx, selections, &mut edits)?;
        if (edits.len(), ctx.header.revisions) != before {
            ctx.notes
                .push(format!("BOM selections updated ({count} items)"));
        }
    }
    if let Some(prov) = &manifest.provenance
        && provenance::finalize_placeholders(&doc, &mut ctx, prov, &mut edits)?
        && !ctx.notes.iter().any(|n| n == "Provenance updated")
    {
        ctx.notes.push("Provenance updated".into());
    }
    #[cfg(feature = "cli")]
    if let Some((model_edits, summary)) = embedded {
        ctx.warnings.extend(summary.warnings);
        if !model_edits.is_empty() {
            ctx.notes.push(format!(
                "STEP models embedded ({} models)",
                summary.unique_models
            ));
            edits.extend(model_edits);
        }
    }

    ctx.header.finish(&doc, &mut edits);
    let xml = if edits.is_empty() && !history_changed {
        ctx.notes.clear();
        None
    } else {
        let comment = if ctx.notes.is_empty() {
            "Hydrated".into()
        } else {
            ctx.notes.join("; ")
        };
        let h_attrs: Vec<_> = ctx
            .history_attrs
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        if ctx.history_author.is_none() && ctx.header.header_node.is_none() {
            edits.extend(file_revision_edits(&doc, &comment)?);
        } else {
            let attr_new = ctx.history_author.is_some();
            let person = match ctx.history_author.take() {
                Some(author) => author,
                None => ctx.header.ensure_person(&doc, &mut edits)?,
            };
            edits.extend(revision_edits(
                &doc,
                &comment,
                &person,
                attr_new,
                &h_attrs,
                Vec::new(),
            )?);
        }
        let spliced = doc.apply(edits)?;
        drop(doc);
        Some(crate::utils::format::reformat_xml(&spliced)?)
    };
    Ok(HydrateResult {
        xml,
        notes: ctx.notes,
        warnings: ctx.warnings,
    })
}

#[cfg(feature = "cli")]
type EmbeddedModels = (Vec<Edit>, crate::commands::embed_models::EmbedModelsResult);

#[cfg(feature = "cli")]
fn parse_doc_and_models<'a>(
    xml: &'a str,
    models: Option<&ModelsInput>,
) -> Result<(Doc<'a>, Option<EmbeddedModels>)> {
    let Some(m) = models else {
        return Ok((Doc::parse(xml)?, None));
    };
    let pcb = std::fs::read(&m.board)
        .with_context(|| format!("Failed to read KiCad board: {}", m.board.display()))?;
    let resolver = pcb_step::cli::ModelResolverArgs {
        model_dir: m.model_dirs.clone(),
        model_var: m.model_vars.clone().into_iter().collect(),
        project_models: m.project_models,
    }
    .build(&m.board)?;
    let (board, doc) = rayon::join(
        || pcb_step::Board::parse_with(&pcb, false, false),
        || Doc::parse(xml),
    );
    let board = board.context("Failed to parse KiCad board for 3D models")?;
    let doc = doc?;
    let (edits, _, summary) =
        crate::commands::embed_models::embed_models_edits(&doc, &board, &resolver)?;
    Ok((doc, Some((edits, summary))))
}

fn population_edits(
    doc: &Doc<'_>,
    ctx: &mut HydrateContext,
    input: &PopulationInput,
    strict_unknown: bool,
    edits: &mut Vec<Edit>,
) -> Result<()> {
    let refs: Vec<_> = children_named(doc, doc.root()?, "Bom")
        .flat_map(|b| children_named(doc, b, "BomItem"))
        .flat_map(|i| children_named(doc, i, "RefDes"))
        .filter_map(|r| Some((r, doc.attr(r, "name").filter(|n| !n.is_empty())?)))
        .collect();
    let known: HashSet<&str> = refs.iter().map(|&(_, n)| n).collect();
    let (wanted, unknown) = partition_population(&input.dnp, &input.populate, &known)?;
    if !unknown.is_empty() {
        ensure!(
            !strict_unknown,
            "Designators not in the BOM: {}",
            unknown.join(", ")
        );
        ctx.warnings.push(format!(
            "skipped {} population designator{} not in the BOM",
            unknown.len(),
            if unknown.len() == 1 { "" } else { "s" }
        ));
    }
    let (mut dnp, mut pop) = (HashSet::new(), HashSet::new());
    for &(node, name) in &refs {
        let Some(&target) = wanted.get(name) else {
            continue;
        };
        let current = match doc.attr(node, "populate").map(str::trim) {
            Some("true" | "1") => Some(true),
            Some("false" | "0") => Some(false),
            Some(v) => bail!("Invalid RefDes populate value {v:?}"),
            None => None,
        };
        if current != Some(target) {
            edits.push(doc.set_attr(node, "populate", if target { "true" } else { "false" }));
            if target { &mut pop } else { &mut dnp }.insert(name);
        }
    }
    if !dnp.is_empty() || !pop.is_empty() {
        ctx.notes.push(format!(
            "Population changed ({} DNP, {} populated)",
            dnp.len(),
            pop.len()
        ));
    }
    Ok(())
}

fn partition_population<'a>(
    dnp: &'a [String],
    populate: &'a [String],
    known: &HashSet<&str>,
) -> Result<(HashMap<&'a str, bool>, Vec<&'a str>)> {
    let mut wanted = HashMap::new();
    for (names, value) in [(dnp, false), (populate, true)] {
        for name in names {
            ensure!(
                wanted.insert(name.as_str(), value) != Some(!value),
                "Designator {name} is listed as both DNP and populated"
            );
        }
    }
    let mut unknown: Vec<&str> = wanted
        .keys()
        .copied()
        .filter(|n| !known.contains(n))
        .collect();
    unknown.sort_unstable_by(|a, b| natord::compare(a, b));
    Ok((wanted, unknown))
}

pub(crate) fn requested_population<'a>(
    dnp: &'a [String],
    populate: &'a [String],
    known: &HashSet<&str>,
) -> Result<HashMap<&'a str, bool>> {
    let (wanted, unknown) = partition_population(dnp, populate, known)?;
    ensure!(
        unknown.is_empty(),
        "Designators not in the BOM: {}",
        unknown.join(", ")
    );
    Ok(wanted)
}

pub(crate) fn children_named<'a>(
    doc: &'a Doc<'_>,
    parent: Node,
    name: &'a str,
) -> impl Iterator<Item = Node> + 'a {
    doc.children(parent)
        .into_iter()
        .filter(move |&c| doc.name(c) == name)
}

/// Structural equality between `existing` elements in `doc` and serialized XML
/// sibling elements `xml`. Ignores whitespace, quoting, prefixes, and attribute
/// order; requires exact local tag names, complete attribute sets, and children.
fn xml_nodes_eq(doc: &Doc<'_>, existing: &[Node], xml: &str) -> bool {
    fn eq(a: &Doc<'_>, na: Node, b: &Doc<'_>, nb: Node) -> bool {
        let (mut aa, mut ba): (Vec<_>, Vec<_>) = (a.attrs(na).collect(), b.attrs(nb).collect());
        aa.sort_unstable();
        ba.sort_unstable();
        let (ca, cb) = (a.children(na), b.children(nb));
        a.name(na) == b.name(nb)
            && aa == ba
            && ca.len() == cb.len()
            && ca.into_iter().zip(cb).all(|(x, y)| eq(a, x, b, y))
    }
    if existing.is_empty() && xml.is_empty() {
        return true;
    }
    let p = tag_prefix(xml);
    let wrapped = if p.is_empty() {
        format!("<_>{xml}</_>")
    } else {
        format!("<_ xmlns:{p}=\"urn:_\">{xml}</_>")
    };
    let Ok(cand) = Doc::parse(&wrapped) else {
        return false;
    };
    let Ok(root) = cand.root() else { return false };
    let cb = cand.children(root);
    existing.len() == cb.len() && existing.iter().zip(cb).all(|(&a, b)| eq(doc, a, &cand, b))
}

/// Replace `<Textual>` children in `characteristics` owned by `namespaces`
/// with `desired` `(definitionSource, name, value)` triples.
#[cfg(feature = "cli")]
pub(crate) fn replace_textual_namespaces(
    doc: &Doc<'_>,
    characteristics: Node,
    namespaces: &[(&str, Option<&[&str]>)],
    desired: &[(&str, &str, &str)],
    edits: &mut Vec<Edit>,
) {
    let owned: Vec<Node> = children_named(doc, characteristics, "Textual")
        .filter(|&c| {
            namespaces.iter().any(|&(src, names)| {
                doc.attr(c, "definitionSource") == Some(src)
                    && names.is_none_or(|ns| {
                        doc.attr(c, "textualCharacteristicName")
                            .is_some_and(|n| ns.contains(&n))
                    })
            })
        })
        .collect();
    let tag = prefixed(tag_prefix(doc.source(characteristics)), "Textual");
    let mut w = XmlWriter::new();
    for &(src, name, val) in desired {
        w.empty_element(
            &tag,
            &[
                ("definitionSource", src),
                ("textualCharacteristicName", name),
                ("textualCharacteristicValue", val),
            ],
        );
    }
    let xml = w.into_string();
    if xml_nodes_eq(doc, &owned, &xml) {
        return;
    }
    edits.extend(owned.into_iter().map(|n| doc.delete(n)));
    if !xml.is_empty() {
        edits.push(doc.append_inside(characteristics, xml));
    }
}

pub(crate) type Attrs = BTreeMap<String, String>;
pub(crate) const ROLE: usize = 0;
pub(crate) const ENTERPRISE: usize = 1;
pub(crate) const PERSON: usize = 2;
/// `(tag, key_attr, placeholder)` in IPC-2581C LogisticHeader order.
pub(crate) const HEADER_KINDS: [(&str, &str, &str); 3] = [
    ("Role", "id", "Owner"),
    ("Enterprise", "id", "UNKNOWN"),
    ("Person", "name", "UNKNOWN"),
];

fn attrs(pairs: &[(&str, &str)]) -> Attrs {
    pairs.iter().map(|&(k, v)| (k.into(), v.into())).collect()
}

fn entry_xml(doc: &Doc<'_>, prefix: &str, tag: &str, attrs: &Attrs, node: Option<Node>) -> String {
    let ns = node.map(|n| doc.xmlns_decls(n)).unwrap_or_default();
    let mut w = XmlWriter::new();
    w.empty_element_with(
        &prefixed(prefix, tag),
        ns.iter()
            .map(|(k, v)| (*k, v.as_ref()))
            .chain(attrs.iter().map(|(k, v)| (k.as_str(), v.as_str()))),
    );
    w.into_string()
}

#[derive(Default)]
pub(crate) struct LogisticHeaderState {
    pub(crate) header_node: Option<Node>,
    pub(crate) entries: [Vec<(Option<Node>, Attrs, bool)>; 3],
    revisions: usize,
}

impl LogisticHeaderState {
    fn from_doc(doc: &Doc<'_>, root: Node) -> Self {
        let mut s = Self {
            header_node: doc.child(root, "LogisticHeader"),
            ..Default::default()
        };
        for c in s.header_node.into_iter().flat_map(|h| doc.children(h)) {
            if let Some(k) = HEADER_KINDS.iter().position(|(t, _, _)| *t == doc.name(c)) {
                s.entries[k].push((
                    Some(c),
                    doc.attrs(c).map(|(k, v)| (k.into(), v.into())).collect(),
                    false,
                ));
            }
        }
        s
    }

    pub(crate) fn upsert(&mut self, kind: usize, mut attrs: Attrs) {
        let key = HEADER_KINDS[kind].1;
        if let Some((_, cur, dirty)) = self.entries[kind]
            .iter_mut()
            .find(|(_, a, _)| a.get(key) == attrs.get(key))
        {
            if let Some(pk) = cur.get("publicKey") {
                attrs
                    .entry("publicKey".into())
                    .or_insert_with(|| pk.clone());
            }
            if *cur != attrs {
                *cur = attrs;
                *dirty = true;
                self.revisions += 1;
            }
        } else {
            self.entries[kind].push((None, attrs, true));
            self.revisions += 1;
        }
    }

    pub(crate) fn has_person_attr(&self, key: &str, val: &str) -> bool {
        self.entries[PERSON]
            .iter()
            .any(|(_, a, _)| a.get(key).map(String::as_str) == Some(val))
    }

    pub(crate) fn drop_placeholder(
        &mut self,
        doc: &Doc<'_>,
        kind: usize,
        edits: &mut Vec<Edit>,
    ) -> bool {
        let (_, key, ph) = HEADER_KINDS[kind];
        if let Some(pos) = self.entries[kind]
            .iter()
            .position(|(n, a, _)| n.is_some() && a.get(key).map(String::as_str) == Some(ph))
            && let (Some(node), _, _) = self.entries[kind].remove(pos)
        {
            edits.push(doc.delete(node));
            return true;
        }
        false
    }

    #[cfg(feature = "cli")]
    pub(crate) fn supplier_enterprise_id(&mut self, name: &str) -> String {
        if let Some((_, a, _)) = self.entries[ENTERPRISE].iter().find(|(_, a, _)| {
            a.get("id").is_some_and(|id| {
                !id.starts_with(bom::MANUFACTURER_ENTERPRISE_PREFIX)
                    && (id.starts_with("VENDOR_")
                        || !matches!(name, "" | "Manufacturer" | "NONE" | "N/A"))
            }) && a.get("name").map(String::as_str) == Some(name)
        }) {
            return a["id"].clone();
        }
        let next = self.entries[ENTERPRISE]
            .iter()
            .filter_map(|(_, a, _)| a.get("id")?.strip_prefix("VENDOR_")?.parse::<usize>().ok())
            .max()
            .unwrap_or(0)
            + 1;
        let id = format!("VENDOR_{next}");
        self.upsert(
            ENTERPRISE,
            attrs(&[("id", &id), ("name", name), ("code", "NONE")]),
        );
        id
    }

    #[cfg(feature = "cli")]
    pub(crate) fn manufacturer_enterprise_id(
        &mut self,
        id: uuid::Uuid,
        name: &str,
    ) -> Result<String> {
        let ent_id = format!("{}{id}", bom::MANUFACTURER_ENTERPRISE_PREFIX);
        let mut m = self.entries[ENTERPRISE]
            .iter_mut()
            .filter(|(_, a, _)| a.get("id").map(String::as_str) == Some(ent_id.as_str()));
        if let Some((_, a, dirty)) = m.next() {
            ensure!(m.next().is_none(), "Enterprise id={ent_id} is duplicated");
            if a.insert("name".into(), name.into()).as_deref() != Some(name) {
                *dirty = true;
                self.revisions += 1;
            }
        } else {
            self.upsert(
                ENTERPRISE,
                attrs(&[("id", &ent_id), ("name", name), ("code", "NONE")]),
            );
        }
        Ok(ent_id)
    }

    fn ensure_person(&self, doc: &Doc<'_>, edits: &mut Vec<Edit>) -> Result<String> {
        let live = |k: usize| {
            self.entries[k].iter().find_map(|(_, a, _)| {
                a.get(HEADER_KINDS[k].1)
                    .filter(|v| !v.is_empty())
                    .map(String::as_str)
            })
        };
        if let Some(name) = live(PERSON) {
            return Ok(name.into());
        }
        let header = self.header_node.context("IPC-2581 has no LogisticHeader")?;
        let ent =
            live(ENTERPRISE).context("LogisticHeader has no Enterprise for history Person")?;
        let role = live(ROLE).context("LogisticHeader has no Role for history Person")?;
        let p_attrs = attrs(&[("name", "pcb"), ("enterpriseRef", ent), ("roleRef", role)]);
        edits.push(doc.append_inside(
            header,
            entry_xml(
                doc,
                tag_prefix(doc.source(header)),
                "Person",
                &p_attrs,
                None,
            ),
        ));
        Ok("pcb".into())
    }

    fn finish(&mut self, doc: &Doc<'_>, edits: &mut Vec<Edit>) {
        let Some(header) = self.header_node.filter(|_| self.revisions > 0) else {
            return;
        };
        let hp = tag_prefix(doc.source(header));
        for (kind, (tag, _, _)) in HEADER_KINDS.iter().enumerate() {
            let mut added = String::new();
            for (node, attrs, dirty) in &self.entries[kind] {
                match node {
                    Some(n) if *dirty => {
                        let xml = entry_xml(doc, tag_prefix(doc.source(*n)), tag, attrs, Some(*n));
                        if !xml_nodes_eq(doc, &[*n], &xml) {
                            edits.push(doc.replace(*n, xml));
                        }
                    }
                    Some(_) => {}
                    None => added.push_str(&entry_xml(doc, hp, tag, attrs, None)),
                }
            }
            if !added.is_empty() {
                edits.push(
                    if let Some(n) = self.entries[kind]
                        .iter()
                        .filter_map(|(n, _, _)| *n)
                        .next_back()
                    {
                        doc.insert_after(n, added)
                    } else if let Some(n) = self.entries[kind + 1..]
                        .iter()
                        .flatten()
                        .filter_map(|(n, _, _)| *n)
                        .next()
                    {
                        doc.insert_before(n, added)
                    } else {
                        doc.append_inside(header, added)
                    },
                );
            }
        }
    }
}

#[cfg(feature = "cli")]
pub fn execute(file: &Path, manifest_path: &Path, output: &Path) -> Result<()> {
    let bytes = if manifest_path.as_os_str() == "-" {
        std::io::read_to_string(std::io::stdin())
            .context("Failed to read hydrate manifest from stdin")?
            .into_bytes()
    } else {
        std::fs::read(manifest_path)
            .with_context(|| format!("Failed to read hydrate manifest: {manifest_path:?}"))?
    };
    let manifest: HydrateManifest = serde_json::from_slice(&bytes)
        .with_context(|| format!("Invalid hydrate manifest JSON: {manifest_path:?}"))?;
    execute_manifest(file, &manifest, output)
}

#[cfg(feature = "cli")]
pub(crate) fn execute_manifest(
    file: &Path,
    manifest: &HydrateManifest,
    output: &Path,
) -> Result<()> {
    execute_manifest_inner(file, manifest, output, false)
}

#[cfg(feature = "cli")]
pub(crate) fn execute_manifest_inner(
    file: &Path,
    manifest: &HydrateManifest,
    output: &Path,
    strict_population: bool,
) -> Result<()> {
    let bytes = std::fs::read(file).with_context(|| format!("Failed to read file: {file:?}"))?;
    let content = ipc_text(file, &bytes)?;
    let result = hydrate_inner(&content, manifest, strict_population)?;
    for w in &result.warnings {
        eprintln!("warning: {w}");
    }
    let out_xml = result.xml.as_deref();
    if output.as_os_str() == "-" {
        pcb_ui::write_stdout(|w| w.write_all(out_xml.unwrap_or(&content).as_bytes()))?;
    } else if out_xml.is_none() && is_zstd(&bytes) == output.extension().is_some_and(|e| e == "zst")
    {
        std::fs::write(output, &bytes)
            .with_context(|| format!("Failed to write file: {output:?}"))?;
    } else {
        save_ipc_file(output, out_xml.unwrap_or(&content))?;
    }
    if out_xml.is_some() {
        eprintln!("{} in {}", result.notes.join("; "), output.display());
    } else {
        eprintln!("No changes in {}", output.display());
    }
    Ok(())
}

#[cfg(all(test, feature = "cli"))]
mod tests {
    use super::*;
    use crate::commands::{bom_edit, embed_models, population_edit, provenance_edit};
    use base64::Engine as _;

    const SAMPLE_STEP: &[u8] = b"ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION(('test'),'2;1');\nENDSEC;\nDATA;\n#1 = CARTESIAN_POINT('',(0.,0.,0.));\nENDSEC;\nEND-ISO-10303-21;\n";

    const BOARD_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="board"/>
    <LayerRef name="F.Cu"/>
    <BomRef name="bom"/>
    <AvlRef name="avl"/>
  </Content>
  <LogisticHeader>
    <Role id="Owner" roleFunction="SENDER"/>
    <Enterprise id="UNKNOWN" code="NONE"/>
    <Enterprise id="diode-mfr-550e8400-e29b-41d4-a716-446655440000" name="Old Name" code="KEEP"/>
    <Person name="UNKNOWN" enterpriseRef="UNKNOWN" roleRef="Owner"/>
  </LogisticHeader>
  <HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="KiCad EDA" lastChange="2026-01-01T00:00:00Z">
    <FileRevision fileRevisionId="1" comment="Initial export" label="">
      <SoftwarePackage name="KiCad" revision="10.0.8" vendor="KiCad EDA">
        <Certification certificationStatus="SELFTEST"/>
      </SoftwarePackage>
    </FileRevision>
  </HistoryRecord>
  <Bom name="bom">
    <BomHeader assembly="board" revision="1"><StepRef name="board"/></BomHeader>
    <BomItem OEMDesignNumberRef="part-r" quantity="2" category="ELECTRICAL">
      <RefDes name="R1" packageRef="R0402" populate="true" layerRef="F.Cu"/>
      <RefDes name="R2" packageRef="R0402" populate="false" layerRef="F.Cu"/>
      <Characteristics category="ELECTRICAL">
        <Textual definitionSource="pcb" textualCharacteristicName="Path" textualCharacteristicValue="Power.R1"/>
      </Characteristics>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-u" quantity="1" category="ELECTRICAL">
      <RefDes name="U1" packageRef="QFN" populate="true" layerRef="F.Cu"/>
      <Characteristics category="ELECTRICAL">
        <Textual definitionSource="pcb" textualCharacteristicName="Path" textualCharacteristicValue="Power.U1"/>
      </Characteristics>
    </BomItem>
    <BomItem OEMDesignNumberRef="logo" quantity="1" category="DOCUMENT">
      <RefDes name="LOGO" packageRef="art" populate="false" layerRef="F.Cu"/>
      <Characteristics category="DOCUMENT"/>
    </BomItem>
  </Bom>
  <Ecad name="board">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="F.Cu" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Step name="board" type="BOARD">
        <Datum x="0" y="0"/>
        <Package name="R0402" type="OTHER" pinOneOrientation="LEFT">
          <Outline><Polygon><PolyBegin x="-0.5" y="-0.25"/><PolyStepSegment x="0.5" y="-0.25"/><PolyStepSegment x="0.5" y="0.25"/><PolyStepSegment x="-0.5" y="0.25"/><PolyStepSegment x="-0.5" y="-0.25"/></Polygon><LineDesc lineEnd="ROUND" lineWidth="0.1"/></Outline>
        </Package>
        <Package name="QFN" type="OTHER" pinOneOrientation="UPPER_LEFT">
          <Outline><Polygon><PolyBegin x="-2" y="-2"/><PolyStepSegment x="2" y="-2"/><PolyStepSegment x="2" y="2"/><PolyStepSegment x="-2" y="2"/><PolyStepSegment x="-2" y="-2"/></Polygon><LineDesc lineEnd="ROUND" lineWidth="0.1"/></Outline>
        </Package>
        <Component refDes="R1" packageRef="R0402" layerRef="F.Cu" mountType="SMT" part="part-r"><Location x="10" y="-20"/></Component>
        <Component refDes="U1" packageRef="QFN" layerRef="F.Cu" mountType="SMT" part="part-u"><Location x="30" y="-40"/></Component>
      </Step>
    </CadData>
  </Ecad>
  <Avl name="avl">
    <AvlHeader title="parts" source="pcb" author="pcb" datetime="2026-01-01T00:00:00Z" version="1"/>
    <AvlItem OEMDesignNumber="part-r">
      <AvlVmpn qualified="true" chosen="true">
        <AvlMpn name="OLD-MPN" rank="1"/>
        <AvlVendor enterpriseRef="diode-mfr-550e8400-e29b-41d4-a716-446655440000"/>
      </AvlVmpn>
    </AvlItem>
  </Avl>
</IPC-2581>
"#;

    fn sample_kicad_pcb() -> Vec<u8> {
        let encoded = base64::engine::general_purpose::STANDARD
            .encode(zstd::bulk::compress(SAMPLE_STEP, 3).unwrap());
        format!(
            r#"(kicad_pcb (version 20241229) (layers (0 "F.Cu" signal))
  (footprint "R_0402" (layer "F.Cu") (at 10 20) (property "Reference" "R1")
    (model "kicad-embed://r0402.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0))))
  (embedded_files
    (file (name "r0402.step") (type model) (data |{encoded}|))))"#
        )
        .into_bytes()
    }

    fn strip_history(xml: &str) -> String {
        let start = xml.find("<HistoryRecord").unwrap();
        let end = xml.find("</HistoryRecord>").unwrap() + "</HistoryRecord>".len();
        format!("{}{}", &xml[..start], &xml[end..])
    }

    #[test]
    fn full_hydrate_matches_chained_edits_validates_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let pcb_path = dir.path().join("board.kicad_pcb");
        std::fs::write(&pcb_path, sample_kicad_pcb()).unwrap();

        let mut prov_val: serde_json::Value =
            serde_json::from_str(include_str!("../testdata/provenance.json")).unwrap();
        prov_val["additionalSpecs"] =
            serde_json::json!([{"name": "LOT:A", "properties": {"supplier": "Digi-Key"}}]);
        let bom_val = serde_json::json!([
            {
                "path": "Power.R1",
                "manufacturerId": "550e8400-e29b-41d4-a716-446655440000",
                "manufacturer": "Yageo",
                "mpn": "RC0402FR-0710KL",
                "distributor": "Digi-Key",
                "distributorPartId": "311-10.0KLRCT-ND",
                "externalPartLibrary": "Cofactr",
                "externalPartLibraryMpn": "RC0402FR-0710KL",
                "externalPartIdentifier": "cofactr:123",
                "mpnAliases": ["RC0402-10K"],
                "digiKey": {
                    "characteristics": [["SelectedPackaging", "Tape & Reel"]],
                    "moistureSensitivity": "168_HOURS"
                },
                "specRefs": ["LOT:A"]
            },
            {
                "path": "Power.U1",
                "manufacturerId": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
                "manufacturer": "TI",
                "mpn": "TPS54331DR",
                "distributor": "Digi-Key",
                "distributorPartId": "296-24136-1-ND"
            }
        ]);

        let prov_input: ProvenanceInput = serde_json::from_value(prov_val.clone()).unwrap();
        let step1 = provenance_edit::set_provenance(BOARD_XML, &prov_input).unwrap();
        let step2 =
            population_edit::set_population(&step1, &["R1".into()], &["R2".into(), "U1".into()])
                .unwrap()
                .unwrap();
        let step2_path = dir.path().join("step2.xml");
        let sel_path = dir.path().join("sel.json");
        let step3_path = dir.path().join("step3.xml");
        std::fs::write(&step2_path, &step2).unwrap();
        std::fs::write(&sel_path, serde_json::to_vec(&bom_val).unwrap()).unwrap();
        bom_edit::execute_selections(&step2_path, &sel_path, &step3_path).unwrap();
        let step3 = std::fs::read_to_string(&step3_path).unwrap();
        let chained = crate::utils::format::reformat_xml(
            &embed_models::embed_models(&step3, &sample_kicad_pcb(), &Default::default())
                .unwrap()
                .xml,
        )
        .unwrap();

        let manifest_json = serde_json::json!({
            "schema_version": 1,
            "provenance": prov_val,
            "population": { "dnp": ["R1"], "populate": ["R2", "U1"] },
            "bom": bom_val,
            "models": { "board": pcb_path }
        });
        let manifest: HydrateManifest = serde_json::from_value(manifest_json.clone()).unwrap();
        let hydrated_xml = hydrate(BOARD_XML, &manifest)
            .unwrap()
            .xml
            .expect("first hydrate should change document");

        ipc2581::validate(&hydrated_xml).unwrap();
        assert_eq!(strip_history(&hydrated_xml), strip_history(&chained));

        let ipc = ipc2581::Ipc2581::parse(&hydrated_xml).unwrap();
        let history = ipc.history_record().unwrap();
        assert_eq!(history.number, 2);
        assert_eq!(history.change_recs.len(), 1);
        assert_eq!(ipc.resolve(history.change_recs[0].person_ref), "Diode");
        assert_eq!(
            history.lifecycle_phase.map(|s| ipc.resolve(s)),
            Some("PRODUCTION")
        );

        assert!(hydrate(&hydrated_xml, &manifest).unwrap().xml.is_none());

        let in_zst = dir.path().join("in.xml.zst");
        let out_zst = dir.path().join("out.xml.zst");
        let out2_zst = dir.path().join("out2.xml.zst");
        let manifest_path = dir.path().join("hydrate.json");
        crate::utils::file::save_ipc_file(&in_zst, BOARD_XML).unwrap();
        std::fs::write(&manifest_path, serde_json::to_vec(&manifest_json).unwrap()).unwrap();
        execute(&in_zst, &manifest_path, &out_zst).unwrap();
        assert_eq!(
            strip_history(&crate::utils::file::load_ipc_file(&out_zst).unwrap()),
            strip_history(&hydrated_xml)
        );
        execute(&out_zst, &manifest_path, &out2_zst).unwrap();
        assert_eq!(
            std::fs::read(&out_zst).unwrap(),
            std::fs::read(&out2_zst).unwrap()
        );
    }

    #[test]
    fn rejects_unknown_sections_fields_and_schema_versions() {
        for bad in [
            r#"{"provenance": null}"#,
            r#"{"schema_version": 1, "extra": {}}"#,
            r#"{"schema_version": 1, "population": {"dnp": [], "bogus": true}}"#,
            r#"{"schema_version": 1, "models": {"board": "a.kicad_pcb", "unknown": 1}}"#,
        ] {
            assert!(
                serde_json::from_str::<HydrateManifest>(bad).is_err(),
                "should reject {bad}"
            );
        }
        let wrong: HydrateManifest = serde_json::from_str(r#"{"schema_version": 2}"#).unwrap();
        assert!(
            hydrate(BOARD_XML, &wrong)
                .unwrap_err()
                .to_string()
                .contains("schema_version 2")
        );
    }

    fn hydrate_json(xml: &str, json: serde_json::Value) -> Result<HydrateResult> {
        let manifest: HydrateManifest = serde_json::from_value(json)?;
        hydrate(xml, &manifest)
    }

    #[test]
    fn rejects_non_ipc_documents_before_editing() {
        for xml in [
            r#"<IPC-2581 xmlns="urn:other"/>"#,
            r#"<OtherRoot xmlns="http://webstds.ipc.org/2581"/>"#,
        ] {
            assert!(hydrate_json(xml, serde_json::json!({"schema_version": 1})).is_err());
        }
    }

    #[test]
    fn population_preserves_unmentioned_and_prefixed_and_rejects_bad_inputs() {
        let xml = BOARD_XML
            .replace(
                r#"<RefDes name="U1" packageRef="QFN" populate="true" layerRef="F.Cu"/>"#,
                r#"<ipc:RefDes xmlns:ipc="http://webstds.ipc.org/2581" name="U1" packageRef="QFN" populate="1" layerRef="F.Cu"><Tuning value="trim"/></ipc:RefDes>"#,
            )
            .replace(
                r#"<RefDes name="R2" packageRef="R0402" populate="false" layerRef="F.Cu"/>"#,
                r#"<RefDes name="R2" packageRef="R0402" populate="false" layerRef="F.Cu"/><RefDes name="R3" packageRef="R0402" layerRef="F.Cu"/>"#,
            );

        // No-op returns None.
        assert!(
            hydrate_json(
                &xml,
                serde_json::json!({"schema_version": 1, "population": {"dnp": ["R2", "LOGO"], "populate": ["R1", "U1"]}})
            )
            .unwrap()
            .xml
            .is_none()
        );

        let edited = hydrate_json(
            &xml,
            serde_json::json!({"schema_version": 1, "population": {"dnp": ["U1"], "populate": ["R2"]}}),
        )
        .unwrap()
        .xml
        .unwrap();
        assert!(edited.contains(
            r#"<ipc:RefDes xmlns:ipc="http://webstds.ipc.org/2581" name="U1" packageRef="QFN" populate="false" layerRef="F.Cu">"#
        ));
        assert!(edited.contains("</ipc:RefDes>"));
        assert!(edited.contains(r#"<RefDes name="R3" packageRef="R0402" layerRef="F.Cu"/>"#));

        // Hydrate skips designators missing from the BOM and warns with the count.
        let skipped = hydrate_json(
            BOARD_XML,
            serde_json::json!({"schema_version": 1, "population": {"dnp": ["R10", "C2", "R10"]}}),
        )
        .unwrap();
        assert!(skipped.xml.is_none());
        assert_eq!(
            skipped.warnings,
            ["skipped 2 population designators not in the BOM"]
        );

        let mixed = hydrate_json(
            BOARD_XML,
            serde_json::json!({"schema_version": 1, "population": {"dnp": ["R1", "R10"]}}),
        )
        .unwrap();
        assert!(
            mixed
                .xml
                .unwrap()
                .contains(r#"name="R1" packageRef="R0402" populate="false""#)
        );
        assert_eq!(
            mixed.warnings,
            ["skipped 1 population designator not in the BOM"]
        );

        // `ipc edit population` keeps rejecting unknown designators.
        assert_eq!(
            population_edit::set_population(BOARD_XML, &["R10".into(), "C2".into()], &[])
                .unwrap_err()
                .to_string(),
            "Designators not in the BOM: C2, R10"
        );

        // Conflicting DNP + populate is still rejected, whether known or not.
        for bad in ["R1", "R10"] {
            assert_eq!(
                hydrate_json(
                    BOARD_XML,
                    serde_json::json!({"schema_version": 1, "population": {"dnp": [bad], "populate": [bad]}})
                )
                .unwrap_err()
                .to_string(),
                format!("Designator {bad} is listed as both DNP and populated")
            );
        }
    }

    #[test]
    fn provenance_round_trips_keeps_history_placeholders_and_public_keys() {
        let prov: serde_json::Value =
            serde_json::from_str(include_str!("../testdata/provenance.json")).unwrap();
        let edited = hydrate_json(
            BOARD_XML,
            serde_json::json!({"schema_version": 1, "provenance": prov}),
        )
        .unwrap()
        .xml
        .unwrap();
        ipc2581::validate(&edited).unwrap();
        let ipc = ipc2581::Ipc2581::parse(&edited).unwrap();
        let read = crate::accessors::IpcAccessor::new(&ipc).provenance();
        assert_eq!(read.content_role_ref, "diode-owner");
        assert_eq!(read.bom.as_ref().unwrap().assembly, "rover-main");
        assert_eq!(read.specs.len(), 1);
        assert!(read.specs[0].properties.contains_key("orderNumber"));
        assert!(!read.persons.iter().any(|p| p.details.name == "UNKNOWN"));

        // Removing a spec property replaces the spec whole.
        let mut updated_prov = prov.clone();
        updated_prov["spec"]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("orderNumber");
        let rerun = hydrate_json(
            &edited,
            serde_json::json!({"schema_version": 1, "provenance": updated_prov}),
        )
        .unwrap()
        .xml
        .unwrap();
        ipc2581::validate(&rerun).unwrap();
        let ipc2 = ipc2581::Ipc2581::parse(&rerun).unwrap();
        let read2 = crate::accessors::IpcAccessor::new(&ipc2).provenance();
        assert!(!read2.specs[0].properties.contains_key("orderNumber"));

        // Placeholders referenced by an earlier ChangeRec stay.
        let with_change = BOARD_XML.replace(
            "</FileRevision>",
            "</FileRevision><ChangeRec datetime=\"2026-01-02T00:00:00Z\" personRef=\"UNKNOWN\" application=\"pcb\" change=\"prior\"/>",
        );
        let kept = hydrate_json(
            &with_change,
            serde_json::json!({"schema_version": 1, "provenance": prov}),
        )
        .unwrap()
        .xml
        .unwrap();
        ipc2581::validate(&kept).unwrap();
        let ipc_kept = ipc2581::Ipc2581::parse(&kept).unwrap();
        let read_kept = crate::accessors::IpcAccessor::new(&ipc_kept).provenance();
        assert!(read_kept.roles.iter().any(|r| r.id == "Owner"));
        assert!(read_kept.enterprises.iter().any(|e| e.id == "UNKNOWN"));
        assert!(
            read_kept
                .persons
                .iter()
                .any(|p| p.details.name == "UNKNOWN")
        );

        // Upserts preserve publicKey and childless HistoryRecord attributes new ChangeRec.
        let start = BOARD_XML.find("<HistoryRecord").unwrap();
        let end = BOARD_XML.find("</HistoryRecord>").unwrap() + "</HistoryRecord>".len();
        let empty_hist = format!(
            r#"{}<HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="KiCad EDA" lastChange="2026-01-01T00:00:00Z"/>{}"#,
            &BOARD_XML[..start],
            &BOARD_XML[end..]
        )
        .replace(
            r#"<Person name="UNKNOWN" enterpriseRef="UNKNOWN" roleRef="Owner"/>"#,
            r#"<Person name="Diode" enterpriseRef="UNKNOWN" roleRef="Owner" publicKey="YWJj"/>"#,
        );
        let with_pk = hydrate_json(
            &empty_hist,
            serde_json::json!({"schema_version": 1, "provenance": prov}),
        )
        .unwrap()
        .xml
        .unwrap();
        ipc2581::validate(&with_pk).unwrap();
        assert!(with_pk.contains(r#"publicKey="YWJj""#));
        let ipc_pk = ipc2581::Ipc2581::parse(&with_pk).unwrap();
        assert_eq!(
            crate::accessors::IpcAccessor::new(&ipc_pk)
                .provenance()
                .changes[0]
                .person_ref,
            "Diode"
        );

        // Rejects invalid schema enum and unknown changedBy.
        let mut bad_role = prov.clone();
        bad_role["parties"][0]["role"]["roleFunction"] = serde_json::json!("FOUNDER");
        assert!(
            hydrate_json(
                BOARD_XML,
                serde_json::json!({"schema_version": 1, "provenance": bad_role})
            )
            .unwrap_err()
            .to_string()
            .contains("roleFunctionType")
        );
        let mut bad_author = prov;
        bad_author["changedBy"] = serde_json::json!("Nobody");
        assert_eq!(
            hydrate_json(
                BOARD_XML,
                serde_json::json!({"schema_version": 1, "provenance": bad_author})
            )
            .unwrap_err()
            .to_string(),
            "changedBy names no Person: Nobody"
        );
    }

    #[test]
    fn bom_resolution_validation_escaping_and_namespace_cleanup() {
        let base_xml = BOARD_XML
            .replace(
                r#"<Textual definitionSource="pcb" textualCharacteristicName="Path" textualCharacteristicValue="Power.R1"/>"#,
                concat!(
                    r#"<Textual definitionSource="pcb" textualCharacteristicName="Path" textualCharacteristicValue="Power.R1"/>"#,
                    r#"<Textual definitionSource="urn:diode:ipc2581:offer:v1" textualCharacteristicName="SelectedSupplierLeadTime" textualCharacteristicValue="2w"/>"#,
                    r#"<Textual definitionSource="urn:diode:ipc2581:part-identity:v1" textualCharacteristicName="FutureIdentityField" textualCharacteristicValue="keep-me"/>"#,
                    r#"<Textual definitionSource="urn:diode:ipc2581:digikey-avl:v1" textualCharacteristicName="AvlMoistureSensitivity" textualCharacteristicValue="48_HOURS:MPN&lt;&amp;&quot;"/>"#,
                ),
            )
            .replace(
                r#"<Textual definitionSource="pcb" textualCharacteristicName="Path" textualCharacteristicValue="Power.U1"/>"#,
                "",
            )
            .replace(
                r#"<AvlVmpn qualified="true" chosen="true">
        <AvlMpn name="OLD-MPN" rank="1"/>
        <AvlVendor enterpriseRef="diode-mfr-550e8400-e29b-41d4-a716-446655440000"/>
      </AvlVmpn>"#,
                concat!(
                    r#"<AvlVmpn qualified="true" chosen="true"><AvlMpn name="MPN&lt;&amp;&quot;" rank="1" moistureSensitivity="48_HOURS"/><AvlVendor enterpriseRef="diode-mfr-550e8400-e29b-41d4-a716-446655440000"/></AvlVmpn>"#,
                    r#"<AvlVmpn qualified="true" chosen="false"><AvlMpn name="MPN&lt;&amp;&quot;" rank="2" moistureSensitivity="48_HOURS"/><AvlVendor enterpriseRef="diode-mfr-550e8400-e29b-41d4-a716-446655440000"/></AvlVmpn>"#,
                    r#"<AvlVmpn qualified="true" chosen="false"><AvlMpn name="AUTHORED-MPN" rank="3" moistureSensitivity="72_HOURS"/><AvlVendor enterpriseRef="diode-mfr-550e8400-e29b-41d4-a716-446655440000"/></AvlVmpn>"#,
                ),
            );

        // Path is authoritative even when RefDes points elsewhere; missing Path falls back to RefDes with warning;
        // duplicate OEM selections dedupe and union SpecRefs.
        let res = hydrate_json(
            &base_xml,
            serde_json::json!({
                "schema_version": 1,
                "provenance": {
                    "changedBy": "UNKNOWN",
                    "additionalSpecs": [
                        {"name": "LOT:A", "properties": {"supplier": "A&B"}},
                        {"name": "LOT:B", "properties": {"supplier": "C"}}
                    ]
                },
                "bom": [
                    {
                        "path": "Power.R1",
                        "refdes": "U1",
                        "manufacturerId": "550e8400-e29b-41d4-a716-446655440000",
                        "manufacturer": "New & <Mfr>",
                        "mpn": "MPN<&\"",
                        "distributor": "Digi-Key & Co",
                        "distributorPartId": "SKU<&\"",
                        "externalPartLibrary": "Cofactr",
                        "externalPartLibraryMpn": "LIB-MPN",
                        "externalPartIdentifier": "cofactr:1",
                        "mpnAliases": ["ALIAS<&\""],
                        "digiKey": {
                            "characteristics": [["SelectedPackaging", "Tape & Reel"]],
                            "moistureSensitivity": "168_HOURS"
                        },
                        "specRefs": ["LOT:A"]
                    },
                    {
                        "path": "kicad::R2",
                        "refdes": "R2",
                        "manufacturerId": "550e8400-e29b-41d4-a716-446655440000",
                        "manufacturer": "New & <Mfr>",
                        "mpn": "MPN<&\"",
                        "distributor": "Digi-Key & Co",
                        "distributorPartId": "SKU<&\"",
                        "externalPartLibrary": "Cofactr",
                        "externalPartLibraryMpn": "LIB-MPN",
                        "externalPartIdentifier": "cofactr:1",
                        "mpnAliases": ["ALIAS<&\""],
                        "digiKey": {
                            "characteristics": [["SelectedPackaging", "Tape & Reel"]],
                            "moistureSensitivity": "168_HOURS"
                        },
                        "specRefs": ["LOT:B"]
                    }
                ]
            }),
        )
        .unwrap();
        assert_eq!(res.warnings.len(), 1);
        assert!(res.warnings[0].contains("RefDes"));
        let xml = res.xml.unwrap();
        ipc2581::validate(&xml).unwrap();
        assert!(xml.contains("New &amp; &lt;Mfr&gt;"));
        assert!(xml.contains("MPN&lt;&amp;&quot;"));
        assert!(xml.contains(r#"<SpecRef id="LOT:A"/>"#));
        assert!(xml.contains(r#"<SpecRef id="LOT:B"/>"#));
        assert!(xml.contains("FutureIdentityField"));
        assert!(xml.contains("SelectedSupplierLeadTime"));
        assert!(!xml.contains(bom::DIGIKEY_AVL_DEFINITION_SOURCE));

        // Legacy digikey-avl migration cleared rank="1" (and wrote 168_HOURS) while leaving duplicate rank="2" alone.
        let doc = Doc::parse(&xml).unwrap();
        let rank2 = doc
            .find_all("AvlMpn")
            .into_iter()
            .find(|&n| doc.attr(n, "rank") == Some("2"))
            .unwrap();
        assert_eq!(doc.attr(rank2, "moistureSensitivity"), Some("48_HOURS"));

        // Clearing optional metadata removes Diode-owned fields while preserving authored/unrelated fields.
        let cleared = hydrate_json(
            &xml,
            serde_json::json!({
                "schema_version": 1,
                "bom": [{
                    "path": "Power.R1",
                    "manufacturerId": "550e8400-e29b-41d4-a716-446655440000",
                    "manufacturer": "New & <Mfr>",
                    "mpn": "MPN<&\""
                }]
            }),
        )
        .unwrap()
        .xml
        .unwrap();
        ipc2581::validate(&cleared).unwrap();
        assert!(!cleared.contains(bom::DIGIKEY_DEFINITION_SOURCE));
        assert!(!cleared.contains(bom::DIGIKEY_FLOOR_LIFE_PREFIX));
        assert!(cleared.contains("FutureIdentityField"));
        assert!(cleared.contains("SelectedSupplierLeadTime"));
        assert!(cleared.contains(r#"name="AUTHORED-MPN" rank="3" moistureSensitivity="72_HOURS""#));

        // Legacy digikey-avl migration owns only the first matching MPN in the chosen option.
        let dup_mpn_xml = base_xml.replace(
            r#"<AvlMpn name="MPN&lt;&amp;&quot;" rank="1" moistureSensitivity="48_HOURS"/>"#,
            concat!(
                r#"<AvlMpn name="MPN&lt;&amp;&quot;" rank="1" moistureSensitivity="48_HOURS"/>"#,
                r#"<AvlMpn name="MPN&lt;&amp;&quot;" rank="4" moistureSensitivity="48_HOURS"/>"#,
            ),
        );
        let dup_cleared = hydrate_json(
            &dup_mpn_xml,
            serde_json::json!({
                "schema_version": 1,
                "bom": [{
                    "path": "Power.R1",
                    "manufacturerId": "550e8400-e29b-41d4-a716-446655440000",
                    "manufacturer": "New & <Mfr>",
                    "mpn": "MPN<&\""
                }]
            }),
        )
        .unwrap()
        .xml
        .unwrap();
        let dup_doc = Doc::parse(&dup_cleared).unwrap();
        let attr_for_rank = |r| {
            dup_doc
                .find_all("AvlMpn")
                .into_iter()
                .find(|&n| dup_doc.attr(n, "rank") == Some(r))
                .and_then(|n| dup_doc.attr(n, "moistureSensitivity"))
        };
        assert_eq!(attr_for_rank("1"), None);
        assert_eq!(attr_for_rank("4"), Some("48_HOURS"));

        // Existing `other` on AvlMpn is never overwritten by floor-life ownership.
        let with_other = base_xml.replace(
            r#"<AvlMpn name="MPN&lt;&amp;&quot;" rank="1" moistureSensitivity="48_HOURS"/>"#,
            r#"<AvlMpn name="MPN&lt;&amp;&quot;" rank="1" other="inspection note"/>"#,
        );
        let kept_other = hydrate_json(
            &with_other,
            serde_json::json!({
                "schema_version": 1,
                "bom": [{
                    "path": "Power.R1",
                    "manufacturerId": "550e8400-e29b-41d4-a716-446655440000",
                    "manufacturer": "New & <Mfr>",
                    "mpn": "MPN<&\"",
                    "digiKey": {"characteristics": [], "moistureSensitivity": "168_HOURS"}
                }]
            }),
        )
        .unwrap()
        .xml
        .unwrap();
        assert!(kept_other.contains(r#"other="inspection note""#));
        assert!(!kept_other.contains(r#"moistureSensitivity="168_HOURS""#));

        // Missing <Avl> is created when needed.
        let no_avl = BOARD_XML[..BOARD_XML.find("<Avl ").unwrap()].to_string() + "</IPC-2581>";
        let added_avl = hydrate_json(
            &no_avl,
            serde_json::json!({
                "schema_version": 1,
                "bom": [{
                    "path": "Power.R1",
                    "manufacturerId": "550e8400-e29b-41d4-a716-446655440000",
                    "manufacturer": "Yageo",
                    "mpn": "RC0402"
                }]
            }),
        )
        .unwrap()
        .xml
        .unwrap();
        assert!(added_avl.contains("<Avl name=\"BOM_Selections\">"));

        // Validation failures: ambiguous fallback RefDes, conflicting OEM metadata, bad SpecRef, bad fields.
        let ambig = BOARD_XML.replace(
            r#"<RefDes name="U1""#,
            r#"<RefDes name="R2" packageRef="R0402" populate="true" layerRef="F.Cu"/><RefDes name="U1""#,
        );
        assert!(
            hydrate_json(
                &ambig,
                serde_json::json!({
                    "schema_version": 1,
                    "bom": [{"path": "missing", "refdes": "R2", "manufacturerId": "550e8400-e29b-41d4-a716-446655440000", "manufacturer": "Y", "mpn": "M"}]
                })
            )
            .unwrap_err()
            .to_string()
            .contains("ambiguous")
        );
        for bad_bom in [
            serde_json::json!([{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Y","mpn":"M","distributor":"DK"}]),
            serde_json::json!([{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Y","mpn":"M","externalPartIdentifier":"id"}]),
            serde_json::json!([{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Y","mpn":"M","mpnAliases":["m"]}]),
            serde_json::json!([{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Y","mpn":"M","mpnAliases":["A","a"]}]),
            serde_json::json!([{"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Y","mpn":"M","specRefs":["LOT:ACME:123"]}]),
            serde_json::json!([
                {"path":"Power.R1","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Y","mpn":"M1"},
                {"path":"kicad::R2","refdes":"R2","manufacturerId":"550e8400-e29b-41d4-a716-446655440000","manufacturer":"Y","mpn":"M2"}
            ]),
        ] {
            assert!(
                hydrate_json(
                    BOARD_XML,
                    serde_json::json!({"schema_version": 1, "bom": bad_bom})
                )
                .is_err(),
                "should reject {bad_bom}"
            );
        }
    }

    #[test]
    fn prefixed_xml_multiline_spec_and_combined_placeholder_cleanup() {
        // 1. Empty manifest on prefixed LogisticHeader is a no-op (keeps prefixes).
        let prefixed_header = BOARD_XML
            .replace(
                r#"xmlns="http://webstds.ipc.org/2581""#,
                r#"xmlns="http://webstds.ipc.org/2581" xmlns:ipc="http://webstds.ipc.org/2581""#,
            )
            .replace("<LogisticHeader>", r#"<ipc:LogisticHeader xmlns="">"#)
            .replace("</LogisticHeader>", "</ipc:LogisticHeader>")
            .replace("<Role ", "<ipc:Role ")
            .replace("<Enterprise ", "<ipc:Enterprise ")
            .replace("<Person ", "<ipc:Person ");
        assert!(
            hydrate(
                &prefixed_header,
                &HydrateManifest {
                    schema_version: HYDRATE_SCHEMA_VERSION,
                    ..Default::default()
                }
            )
            .unwrap()
            .xml
            .is_none()
        );

        // 2. Models-only hydrate on fully prefixed IPC-2581 keeps <ipc:HistoryRecord> valid.
        let dir = tempfile::tempdir().unwrap();
        let pcb_path = dir.path().join("board.kicad_pcb");
        std::fs::write(&pcb_path, sample_kicad_pcb()).unwrap();
        let prefixed = BOARD_XML
            .replace(
                r#"xmlns="http://webstds.ipc.org/2581""#,
                r#"xmlns:ipc="http://webstds.ipc.org/2581""#,
            )
            .replace('<', "<ipc:")
            .replace("<ipc:/", "</ipc:")
            .replace("<ipc:?", "<?");
        let models_only = hydrate_json(
            &prefixed,
            serde_json::json!({"schema_version": 1, "models": {"board": pcb_path}}),
        )
        .unwrap()
        .xml
        .unwrap();
        ipc2581::validate(&models_only).unwrap();
        assert!(models_only.contains("<ipc:ChangeRec "));

        // 3. Spec with local xmlns prefix, multiline text, OR extra property attributes updates cleanly.
        let multiline_spec = BOARD_XML.replace(
            r#"<CadHeader units="MILLIMETER"/>"#,
            "<CadHeader units=\"MILLIMETER\"><ipc:Spec xmlns:ipc=\"http://webstds.ipc.org/2581\" name=\"LOT:A\"><ipc:General type=\"CONFIGURATION\"><ipc:Property name=\"supplier\" text=\"Digi-\n    Key\"/><ipc:Property name=\"width\" value=\"2\" unit=\"INCH\"/></ipc:General></ipc:Spec></CadHeader>",
        );
        let fixed_spec = hydrate_json(
            &multiline_spec,
            serde_json::json!({
                "schema_version": 1,
                "provenance": {
                    "changedBy": "UNKNOWN",
                    "additionalSpecs": [{"name": "LOT:A", "properties": {"supplier": "Digi-Key", "width": 2}}]
                }
            }),
        )
        .unwrap()
        .xml
        .expect("multiline/extra-attr spec must update");
        ipc2581::Ipc2581::parse_validated(&fixed_spec).unwrap();
        assert!(fixed_spec.contains(r#"<Property name="supplier" text="Digi-Key"/>"#));
        assert!(fixed_spec.contains(r#"<Property name="width" value="2"/>"#));
        assert!(!fixed_spec.contains(r#"unit="INCH""#));
        assert!(!fixed_spec.contains("<ipc:Spec"));

        // 3b. Updating an existing prefixed LogisticHeader entry preserves prefix and local xmlns
        // (including spaces around `=`), while untouched entries with `xmlns:` text in values stay intact.
        let local_ns_header = BOARD_XML
            .replace(
                r#"<Enterprise id="UNKNOWN" code="NONE"/>"#,
                r#"<Enterprise id="UNKNOWN" code="NONE" address1="Unit xmlns:a=bc"/>"#,
            )
            .replace(
                r#"<Enterprise id="diode-mfr-550e8400-e29b-41d4-a716-446655440000" name="Old Name" code="KEEP"/>"#,
                r#"<ipc:Enterprise xmlns:ipc = "http://webstds.ipc.org/2581" id="diode-mfr-550e8400-e29b-41d4-a716-446655440000" name="Old Name" code="KEEP"/>"#,
            );
        let edited_ns = hydrate_json(
            &local_ns_header,
            serde_json::json!({
                "schema_version": 1,
                "bom": [{"path": "Power.R1", "manufacturerId": "550e8400-e29b-41d4-a716-446655440000", "manufacturer": "Yageo", "mpn": "RC0402"}]
            }),
        )
        .unwrap()
        .xml
        .unwrap();
        ipc2581::validate(&edited_ns).unwrap();
        assert!(edited_ns.contains(r#"<ipc:Enterprise xmlns:ipc="http://webstds.ipc.org/2581""#));
        assert!(edited_ns.contains(r#"address1="Unit xmlns:a=bc""#));
        assert!(!edited_ns.contains(r#"xmlns:a=""#));

        // 3c. Fully prefixed document (no default xmlns) validates after BOM Textual/SpecRef/Avl edits.
        let prefixed_doc = BOARD_XML
            .replace(
                r#"xmlns="http://webstds.ipc.org/2581""#,
                r#"xmlns:ipc="http://webstds.ipc.org/2581""#,
            )
            .replace('<', "<ipc:")
            .replace("<ipc:/", "</ipc:")
            .replace("<ipc:?", "<?");
        let prefixed_manifest = serde_json::json!({
            "schema_version": 1,
            "provenance": {
                "changedBy": "UNKNOWN",
                "additionalSpecs": [{"name": "LOT:P", "properties": {"lot": "L1"}}]
            },
            "population": {"dnp": ["R1"]},
            "bom": [{
                "path": "Power.R1",
                "manufacturerId": "550e8400-e29b-41d4-a716-446655440000",
                "manufacturer": "Yageo",
                "mpn": "RC0402",
                "distributor": "Digi-Key",
                "distributorPartId": "311-10K",
                "digiKey": {"characteristics": [["RoHS", "ROHS3"]], "moistureSensitivity": "168_HOURS"},
                "specRefs": ["LOT:P"]
            }]
        });
        let prefixed_out = hydrate_json(&prefixed_doc, prefixed_manifest.clone())
            .unwrap()
            .xml
            .unwrap();
        ipc2581::validate(&prefixed_out).unwrap();
        assert!(prefixed_out.contains("<ipc:Avl "));
        assert!(prefixed_out.contains("<ipc:SpecRef id=\"LOT:P\"/>"));
        assert!(
            prefixed_out.contains("<ipc:Textual definitionSource=\"urn:diode:ipc2581:digikey:v1\"")
        );
        assert!(
            hydrate_json(&prefixed_out, prefixed_manifest)
                .unwrap()
                .xml
                .is_none()
        );

        // 3d. Placeholder distributor names ("NONE"/"Manufacturer") deduplicate and stay idempotent
        // even alongside a non-VENDOR provenance enterprise with the same placeholder name.
        let placeholder_dist = serde_json::json!({
            "schema_version": 1,
            "provenance": {
                "changedBy": "UNKNOWN",
                "parties": [{
                    "role": {"id": "ROLE_MFR", "roleFunction": "BUYER"},
                    "enterprise": {"id": "MFR", "name": "Manufacturer", "code": "MFR"}
                }]
            },
            "bom": [
                {"path": "Power.R1", "manufacturerId": "550e8400-e29b-41d4-a716-446655440000", "manufacturer": "Yageo", "mpn": "RC0402", "distributor": "Manufacturer", "distributorPartId": "S1"},
                {"path": "Power.U1", "manufacturerId": "550e8400-e29b-41d4-a716-446655440000", "manufacturer": "Yageo", "mpn": "CC0402", "distributor": "Manufacturer", "distributorPartId": "S2"}
            ]
        });
        let dist_once = hydrate_json(BOARD_XML, placeholder_dist.clone())
            .unwrap()
            .xml
            .unwrap();
        ipc2581::validate(&dist_once).unwrap();
        let dist_twice = hydrate_json(&dist_once, placeholder_dist).unwrap();
        assert!(dist_twice.xml.is_none());
        assert!(dist_twice.notes.is_empty());

        // 3e. Rewriting an existing <Avl> that declares its own local namespace prefix (including
        // XML character references) preserves and decodes the declaration without double-escaping.
        let (before_avl, avl_tail) = BOARD_XML.split_once("  <Avl name=\"avl\">").unwrap();
        let (_, after_avl) = avl_tail.split_once("</Avl>").unwrap();
        let local_avl_ns = format!(
            "{before_avl}  <a:Avl xmlns:a=\"http://webstds.ipc.org/258&#49;\" name=\"avl\"><a:AvlHeader title=\"parts\" source=\"pcb\" author=\"pcb\" datetime=\"2026-01-01T00:00:00Z\" version=\"1\"/><a:AvlItem OEMDesignNumber=\"part-r\"><a:AvlVmpn chosen=\"true\"><a:AvlMpn name=\"OLD-MPN\"/><a:AvlVendor enterpriseRef=\"diode-mfr-550e8400-e29b-41d4-a716-446655440000\"/></a:AvlVmpn></a:AvlItem></a:Avl>{after_avl}"
        );
        let edited_avl = hydrate_json(
            &local_avl_ns,
            serde_json::json!({
                "schema_version": 1,
                "bom": [{"path": "Power.R1", "manufacturerId": "550e8400-e29b-41d4-a716-446655440000", "manufacturer": "Yageo", "mpn": "RC0402"}]
            }),
        )
        .unwrap()
        .xml
        .unwrap();
        ipc2581::validate(&edited_avl).unwrap();
        assert!(edited_avl.contains(r#"<a:Avl xmlns:a="http://webstds.ipc.org/2581" name="avl">"#));

        // 4. Combined provenance + BOM removing last UNKNOWN supplier ref cleans UNKNOWN in one pass.
        let with_unknown_supplier = BOARD_XML.replace(
            r#"<Textual definitionSource="pcb" textualCharacteristicName="Path" textualCharacteristicValue="Power.R1"/>"#,
            concat!(
                r#"<Textual definitionSource="pcb" textualCharacteristicName="Path" textualCharacteristicValue="Power.R1"/>"#,
                r#"<Textual definitionSource="urn:diode:ipc2581:offer:v1" textualCharacteristicName="SelectedSupplierEnterpriseRef" textualCharacteristicValue="UNKNOWN"/>"#,
            ),
        );
        let prov: serde_json::Value =
            serde_json::from_str(include_str!("../testdata/provenance.json")).unwrap();
        let combined_manifest: HydrateManifest = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "provenance": prov,
            "bom": [{
                "path": "Power.R1",
                "manufacturerId": "550e8400-e29b-41d4-a716-446655440000",
                "manufacturer": "Yageo",
                "mpn": "RC0402",
                "distributor": "Digi-Key",
                "distributorPartId": "311-10K"
            }]
        }))
        .unwrap();
        let once = hydrate(&with_unknown_supplier, &combined_manifest)
            .unwrap()
            .xml
            .unwrap();
        ipc2581::validate(&once).unwrap();
        assert!(!once.contains(r#"id="UNKNOWN""#));
        assert!(hydrate(&once, &combined_manifest).unwrap().xml.is_none());
    }

    #[test]
    fn spec_property_unit_validates_round_trips_and_tracks_changes() {
        let with_qty = |qty: serde_json::Value| {
            serde_json::json!({
                "schema_version": 1,
                "provenance": {
                    "changedBy": "UNKNOWN",
                    "additionalSpecs": [{
                        "name": "LOT:A",
                        "properties": {
                            "supplier": "Digi-Key",
                            "diode.allocatedQuantity": qty
                        }
                    }]
                }
            })
        };

        let m_item = with_qty(serde_json::json!({"value": 20, "unit": "ITEM"}));
        let xml = hydrate_json(BOARD_XML, m_item.clone())
            .unwrap()
            .xml
            .unwrap();
        ipc2581::validate(&xml).unwrap();
        assert!(
            xml.contains(r#"<Property name="diode.allocatedQuantity" value="20" unit="ITEM"/>"#)
        );
        let ipc = ipc2581::Ipc2581::parse(&xml).unwrap();
        let prov = crate::accessors::IpcAccessor::new(&ipc).provenance();
        assert_eq!(
            prov.specs[0].properties["diode.allocatedQuantity"],
            PropertyValue::Quantity(crate::accessors::PropertyQuantity {
                value: 20.into(),
                unit: "ITEM".into(),
            })
        );

        // Re-hydrating with identical value and unit is a no-op.
        assert!(hydrate_json(&xml, m_item.clone()).unwrap().xml.is_none());

        // Changing unit, dropping unit, and re-adding unit each trigger an update.
        let xml_mm = hydrate_json(
            &xml,
            with_qty(serde_json::json!({"value": 20, "unit": "MM"})),
        )
        .unwrap()
        .xml
        .expect("unit change must update");
        ipc2581::validate(&xml_mm).unwrap();
        assert!(
            xml_mm.contains(r#"<Property name="diode.allocatedQuantity" value="20" unit="MM"/>"#)
        );

        let xml_bare = hydrate_json(&xml_mm, with_qty(serde_json::json!(20)))
            .unwrap()
            .xml
            .expect("dropping unit must update");
        ipc2581::validate(&xml_bare).unwrap();
        assert!(xml_bare.contains(r#"<Property name="diode.allocatedQuantity" value="20"/>"#));
        assert!(!xml_bare.contains(r#"unit="MM""#));

        let xml_readded = hydrate_json(&xml_bare, m_item)
            .unwrap()
            .xml
            .expect("adding unit must update");
        assert!(
            xml_readded
                .contains(r#"<Property name="diode.allocatedQuantity" value="20" unit="ITEM"/>"#)
        );

        // Invalid unit enum or malformed object is rejected.
        assert!(
            hydrate_json(
                BOARD_XML,
                with_qty(serde_json::json!({"value": 20, "unit": "PCS"}))
            )
            .unwrap_err()
            .to_string()
            .contains("propertyUnitType")
        );
        for bad in [
            serde_json::json!({"value": 20}),
            serde_json::json!({"value": "20", "unit": "ITEM"}),
            serde_json::json!({"value": 20, "unit": "ITEM", "extra": true}),
        ] {
            assert!(
                serde_json::from_value::<HydrateManifest>(with_qty(bad.clone())).is_err(),
                "should reject {bad}"
            );
        }
    }

    #[test]
    fn bom_internal_part_number_validates_updates_and_preserves_when_omitted() {
        let bom_manifest = |ipn: Option<&str>| {
            let mut sel = serde_json::json!({
                "path": "Power.R1",
                "manufacturerId": "550e8400-e29b-41d4-a716-446655440000",
                "manufacturer": "Yageo",
                "mpn": "RC0402FR-0710KL"
            });
            if let Some(ipn) = ipn {
                sel["internalPartNumber"] = serde_json::json!(ipn);
            }
            serde_json::json!({ "schema_version": 1, "bom": [sel] })
        };

        let xml1 = hydrate_json(BOARD_XML, bom_manifest(Some("part_abc&1")))
            .unwrap()
            .xml
            .unwrap();
        ipc2581::validate(&xml1).unwrap();
        let ipc1 = ipc2581::Ipc2581::parse(&xml1).unwrap();
        assert_eq!(
            ipc1.bom().unwrap().items[0]
                .internal_part_number
                .map(|s| ipc1.resolve(s)),
            Some("part_abc&1")
        );

        // Re-hydrating with the same internalPartNumber is a no-op.
        assert!(
            hydrate_json(&xml1, bom_manifest(Some("part_abc&1")))
                .unwrap()
                .xml
                .is_none()
        );

        // Changing internalPartNumber replaces the old attribute.
        let xml2 = hydrate_json(&xml1, bom_manifest(Some("part_def")))
            .unwrap()
            .xml
            .expect("changed internalPartNumber must update");
        ipc2581::validate(&xml2).unwrap();
        let ipc2 = ipc2581::Ipc2581::parse(&xml2).unwrap();
        assert_eq!(
            ipc2.bom().unwrap().items[0]
                .internal_part_number
                .map(|s| ipc2.resolve(s)),
            Some("part_def")
        );

        // Omitting internalPartNumber leaves an existing BomItem@internalPartNumber intact.
        assert!(
            hydrate_json(&xml2, bom_manifest(None))
                .unwrap()
                .xml
                .is_none()
        );

        // Empty/padded values and conflicting OEM selections are rejected.
        for bad in ["", " part_1 "] {
            assert!(hydrate_json(BOARD_XML, bom_manifest(Some(bad))).is_err());
        }
        assert!(
            hydrate_json(
                BOARD_XML,
                serde_json::json!({
                    "schema_version": 1,
                    "bom": [
                        {"path": "Power.R1", "manufacturerId": "550e8400-e29b-41d4-a716-446655440000", "manufacturer": "Y", "mpn": "M", "internalPartNumber": "part_1"},
                        {"path": "kicad::R2", "refdes": "R2", "manufacturerId": "550e8400-e29b-41d4-a716-446655440000", "manufacturer": "Y", "mpn": "M", "internalPartNumber": "part_2"}
                    ]
                })
            )
            .is_err()
        );
    }
}
