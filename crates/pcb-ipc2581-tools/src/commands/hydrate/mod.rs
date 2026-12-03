//! Single-pass IPC-2581 hydration: applies provenance, population, BOM
//! selections, and optional embedded STEP models with one `Doc::parse`, one
//! `Doc::apply`, one `reformat_xml`, and one history entry.
//!
//! Each section writes under its own namespace (`urn:diode:ipc2581:<section>:vN`
//! or `diode.<section>.*`) and replaces only its own namespace when it differs,
//! so running hydrate twice on its own output is a no-op.

#[cfg(feature = "cli")]
pub mod bom;
pub mod population;
pub mod provenance;

#[cfg(feature = "cli")]
use std::collections::BTreeMap;
use std::collections::{HashMap, HashSet};
#[cfg(feature = "cli")]
use std::io::Read as _;
#[cfg(feature = "cli")]
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use ipc2581::XmlWriter;
use ipc2581::edit::{Doc, Edit, Node};
use serde::Deserialize;

use crate::accessors::{ConfigurationSpec, PropertyValue};

pub use population::PopulationInput;
pub use provenance::{Party, ProvenanceInput};

#[cfg(feature = "cli")]
pub use bom::{BomSelection, DigiKeyAttributes};

pub const HYDRATE_SCHEMA_VERSION: u32 = 1;

/// JSON manifest accepted by `pcb ipc hydrate --manifest`.
#[derive(Debug, Clone, Deserialize)]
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

impl HydrateManifest {
    pub fn empty() -> Self {
        Self {
            schema_version: HYDRATE_SCHEMA_VERSION,
            provenance: None,
            population: None,
            #[cfg(feature = "cli")]
            bom: None,
            #[cfg(feature = "cli")]
            models: None,
        }
    }
}

/// Optional STEP model embedding input in a hydrate manifest.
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

pub(crate) struct HydrateContext<'a> {
    pub header: LogisticHeaderState,
    pub specs: SpecRegistry<'a>,
    #[cfg(feature = "cli")]
    pub avl: AvlState,
    #[cfg(feature = "cli")]
    pub replaced_offer_chars: HashSet<usize>,
    #[cfg(feature = "cli")]
    pub bom_supplier_refs: HashSet<String>,
    pub history_author: Option<String>,
    pub history_attrs: Vec<(&'static str, String)>,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
}

/// Hydrate `xml` according to `manifest` in one parse, apply, and reformat pass.
pub fn hydrate(xml: &str, manifest: &HydrateManifest) -> Result<HydrateResult> {
    if manifest.schema_version != HYDRATE_SCHEMA_VERSION {
        bail!(
            "Unsupported hydrate manifest schema_version {}; expected {HYDRATE_SCHEMA_VERSION}",
            manifest.schema_version
        );
    }

    #[cfg(feature = "cli")]
    let (doc, embedded) = parse_doc_and_models(xml, manifest.models.as_ref())?;
    #[cfg(not(feature = "cli"))]
    let doc = Doc::parse(xml)?;

    let mut ctx = HydrateContext {
        header: LogisticHeaderState::from_doc(&doc)?,
        specs: SpecRegistry::from_doc(&doc)?,
        #[cfg(feature = "cli")]
        avl: AvlState::from_doc(&doc)?,
        #[cfg(feature = "cli")]
        replaced_offer_chars: HashSet::new(),
        #[cfg(feature = "cli")]
        bom_supplier_refs: HashSet::new(),
        history_author: None,
        history_attrs: Vec::new(),
        notes: Vec::new(),
        warnings: Vec::new(),
    };
    let mut edits = Vec::new();

    let mut prov_changed = false;
    let placeholder_plan = if let Some(prov) = &manifest.provenance {
        let before = (edits.len(), ctx.header.dirty());
        let plan = provenance::provenance_edits(&doc, &mut ctx, prov, &mut edits)?;
        prov_changed = (edits.len(), ctx.header.dirty()) != before
            || ctx.specs.changed
            || history_attrs_differ(&doc, &ctx.history_attrs)?;
        if prov_changed {
            ctx.notes.push("Provenance updated".into());
        }
        Some(plan)
    } else {
        None
    };
    if let Some(pop) = &manifest.population {
        population::population_edits(&doc, &mut ctx, pop, &mut edits)?;
    }
    #[cfg(feature = "cli")]
    let bom_changed = if let Some(selections) = &manifest.bom {
        let before = (edits.len(), ctx.header.dirty());
        let count = bom::bom_edits(&doc, &mut ctx, selections, &mut edits)?;
        Some((count, (edits.len(), ctx.header.dirty()) != before))
    } else {
        None
    };
    if let Some(plan) = placeholder_plan
        && provenance::finalize_placeholders(&doc, &mut ctx, plan)?
        && !prov_changed
    {
        ctx.notes.push("Provenance updated".into());
    }
    #[cfg(feature = "cli")]
    if let Some((count, changed)) = bom_changed {
        let avl_changed = ctx.avl.finish(&doc, &mut edits)?;
        if changed || avl_changed {
            ctx.notes
                .push(format!("BOM selections updated ({count} items)"));
        }
    }
    #[cfg(feature = "cli")]
    if let Some((model_edits, _, summary)) = embedded {
        ctx.warnings.extend(summary.warnings);
        if !model_edits.is_empty() {
            ctx.notes.push(format!(
                "STEP models embedded ({} models)",
                summary.unique_models
            ));
            edits.extend(model_edits);
        }
    }

    ctx.specs.finish(&doc, &mut edits);
    if edits.is_empty() && !ctx.header.dirty() && !history_attrs_differ(&doc, &ctx.history_attrs)? {
        return Ok(HydrateResult {
            xml: None,
            notes: ctx.notes,
            warnings: ctx.warnings,
        });
    }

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
        edits.extend(crate::utils::history::file_revision_edits(&doc, &comment)?);
    } else {
        let attribute_new = ctx.history_author.is_some();
        let person = match ctx.history_author.take() {
            Some(author) => author,
            None => ctx.header.ensure_person()?,
        };
        ctx.header.finish(&doc, &mut edits);
        edits.extend(crate::utils::history::revision_edits_with(
            &doc,
            &comment,
            &person,
            attribute_new,
            &h_attrs,
        )?);
    }

    let (notes, warnings) = (ctx.notes, ctx.warnings);
    let spliced = doc.apply(edits)?;
    drop(doc);
    Ok(HydrateResult {
        xml: Some(crate::utils::format::reformat_xml(&spliced)?),
        notes,
        warnings,
    })
}

#[cfg(feature = "cli")]
type EmbeddedModels = (
    Vec<Edit>,
    bool,
    crate::commands::embed_models::EmbedModelsResult,
);

#[cfg(feature = "cli")]
fn parse_doc_and_models<'a>(
    xml: &'a str,
    models: Option<&ModelsInput>,
) -> Result<(Doc<'a>, Option<EmbeddedModels>)> {
    let Some(models) = models else {
        return Ok((Doc::parse(xml)?, None));
    };
    let kicad_pcb = std::fs::read(&models.board)
        .with_context(|| format!("Failed to read KiCad board: {}", models.board.display()))?;
    let mut resolver = pcb_step::ModelResolver::default();
    if models.project_models {
        let dir = std::path::absolute(&models.board)
            .ok()
            .and_then(|b| b.parent().map(Path::to_path_buf))
            .context("cannot find the board's directory")?;
        resolver = resolver.define("KIPRJMOD", &dir)?;
    }
    for dir in &models.model_dirs {
        resolver = resolver
            .allow_root(dir)
            .with_context(|| format!("cannot use model directory {}", dir.display()))?;
    }
    for (name, dir) in &models.model_vars {
        resolver = resolver
            .define(name, dir)
            .with_context(|| format!("cannot use model directory {}", dir.display()))?;
    }
    let (board, doc) = rayon::join(
        || pcb_step::Board::parse_with(&kicad_pcb, false, false),
        || Doc::parse(xml),
    );
    let (board, doc) = (
        board.context("Failed to parse KiCad board for 3D models")?,
        doc?,
    );
    let out = crate::commands::embed_models::embed_models_edits(&doc, &board, &resolver)?;
    Ok((doc, Some(out)))
}

fn history_attrs_differ(doc: &Doc<'_>, attrs: &[(&str, String)]) -> Result<bool> {
    if attrs.is_empty() {
        return Ok(false);
    }
    let Some(rec) = doc.child(doc.root()?, "HistoryRecord") else {
        return Ok(true);
    };
    Ok(doc.source(rec).ends_with("/>")
        || attrs
            .iter()
            .any(|(k, v)| doc.attr(rec, k) != Some(v.as_str())))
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
    let owned: Vec<Node> = doc
        .children(characteristics)
        .into_iter()
        .filter(|&c| {
            doc.name(c) == "Textual"
                && namespaces.iter().any(|&(src, names)| {
                    doc.attr(c, "definitionSource") == Some(src)
                        && names.is_none_or(|ns| {
                            doc.attr(c, "textualCharacteristicName")
                                .is_some_and(|n| ns.contains(&n))
                        })
                })
        })
        .collect();
    if owned.len() == desired.len()
        && owned.iter().zip(desired).all(|(&n, &(src, name, val))| {
            doc.attr(n, "definitionSource") == Some(src)
                && doc.attr(n, "textualCharacteristicName") == Some(name)
                && doc.attr(n, "textualCharacteristicValue") == Some(val)
        })
    {
        return;
    }
    edits.extend(owned.into_iter().map(|n| doc.delete(n)));
    if !desired.is_empty() {
        let mut w = XmlWriter::new();
        for &(src, name, val) in desired {
            w.empty_element(
                "Textual",
                &[
                    ("definitionSource", src),
                    ("textualCharacteristicName", name),
                    ("textualCharacteristicValue", val),
                ],
            );
        }
        edits.push(doc.append_inside(characteristics, w.into_string()));
    }
}

// ---------------------------------------------------------------------------
// Shared LogisticHeader / Enterprise registry
// ---------------------------------------------------------------------------

pub(crate) type Attrs = Vec<(String, String)>;
pub(crate) const ROLE: usize = 0;
pub(crate) const ENTERPRISE: usize = 1;
pub(crate) const PERSON: usize = 2;
/// `(tag, key_attr, placeholder)` in IPC-2581C LogisticHeader order.
pub(crate) const HEADER_KINDS: [(&str, &str, &str); 3] = [
    ("Role", "id", "Owner"),
    ("Enterprise", "id", "UNKNOWN"),
    ("Person", "name", "UNKNOWN"),
];

fn attr_of<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn entry_xml(prefix: &str, tag: &str, attrs: &[(String, String)]) -> String {
    let mut w = XmlWriter::new();
    w.empty_element_with(
        &crate::utils::history::prefixed(prefix, tag),
        attrs.iter().map(|(k, v)| (k.as_str(), v.as_str())),
    );
    w.into_string()
}

pub(crate) struct LogisticHeaderState {
    header_node: Option<Node>,
    entries: [Vec<(Option<Node>, Attrs, bool)>; 3],
    deletes: Vec<Node>,
    next_vendor_id: usize,
    #[cfg(feature = "cli")]
    mfr_names: HashMap<String, String>,
}

impl LogisticHeaderState {
    fn from_doc(doc: &Doc<'_>) -> Result<Self> {
        let header_node = doc.child(doc.root()?, "LogisticHeader");
        let mut entries: [Vec<(Option<Node>, Attrs, bool)>; 3] = Default::default();
        let mut max_vendor = 0usize;
        for child in header_node.into_iter().flat_map(|h| doc.children(h)) {
            let Some(kind) = HEADER_KINDS
                .iter()
                .position(|(t, _, _)| *t == doc.name(child))
            else {
                continue;
            };
            if kind == ENTERPRISE
                && let Some(n) = doc
                    .attr(child, "id")
                    .and_then(|s| s.strip_prefix("VENDOR_")?.parse().ok())
            {
                max_vendor = max_vendor.max(n);
            }
            entries[kind].push((
                Some(child),
                doc.attrs(child)
                    .map(|(k, v)| (k.into(), v.into()))
                    .collect(),
                false,
            ));
        }
        Ok(Self {
            header_node,
            entries,
            deletes: Vec::new(),
            next_vendor_id: max_vendor + 1,
            #[cfg(feature = "cli")]
            mfr_names: HashMap::new(),
        })
    }

    pub(crate) fn upsert(&mut self, kind: usize, mut attrs: Attrs) {
        let key = attrs[0].1.clone();
        if kind == ENTERPRISE
            && let Some(n) = key
                .strip_prefix("VENDOR_")
                .and_then(|s| s.parse::<usize>().ok())
        {
            self.next_vendor_id = self.next_vendor_id.max(n + 1);
        }
        let key_attr = HEADER_KINDS[kind].1;
        if let Some((_, existing, modified)) = self.entries[kind]
            .iter_mut()
            .find(|(_, a, _)| attr_of(a, key_attr) == Some(key.as_str()))
        {
            if let Some(pk) = attr_of(existing, "publicKey") {
                attrs.push(("publicKey".into(), pk.into()));
            }
            if *existing != attrs {
                *existing = attrs;
                *modified = true;
            }
        } else {
            self.entries[kind].push((None, attrs, true));
        }
    }

    pub(crate) fn mark_deleted(&mut self, kind: usize, node: Node) {
        if let Some(pos) = self.entries[kind]
            .iter()
            .position(|(n, _, _)| *n == Some(node))
        {
            self.entries[kind].remove(pos);
            self.deletes.push(node);
        }
    }

    pub(crate) fn has_live_person(&self, name: &str) -> bool {
        self.entries[PERSON]
            .iter()
            .any(|(_, a, _)| attr_of(a, "name") == Some(name))
    }

    #[cfg(feature = "cli")]
    fn push_enterprise(&mut self, id: String, name: &str) -> Result<String> {
        if self.header_node.is_none() {
            bail!("IPC-2581 has no LogisticHeader for new enterprises");
        }
        self.entries[ENTERPRISE].push((
            None,
            vec![
                ("id".into(), id.clone()),
                ("name".into(), name.into()),
                ("code".into(), "NONE".into()),
            ],
            true,
        ));
        Ok(id)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn get_or_create_enterprise_id(&mut self, name: &str) -> Result<String> {
        if let Some((_, a, _)) = self.entries[ENTERPRISE].iter().find(|(_, a, _)| {
            attr_of(a, "id").is_some_and(|id| !id.starts_with(bom::MANUFACTURER_ENTERPRISE_PREFIX))
                && attr_of(a, "name").is_some_and(|v| {
                    !v.is_empty() && !matches!(v, "Manufacturer" | "NONE" | "N/A") && v == name
                })
        }) {
            return Ok(attr_of(a, "id").unwrap_or("").into());
        }
        let id = format!("VENDOR_{}", self.next_vendor_id);
        self.next_vendor_id += 1;
        self.push_enterprise(id, name)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn get_or_create_manufacturer_id(
        &mut self,
        manufacturer_id: uuid::Uuid,
        manufacturer: &str,
    ) -> Result<String> {
        let id = format!("{}{manufacturer_id}", bom::MANUFACTURER_ENTERPRISE_PREFIX);
        if let Some(prev) = self.mfr_names.insert(id.clone(), manufacturer.into())
            && prev != manufacturer
        {
            bail!(
                "Manufacturer ID {manufacturer_id} has conflicting names: {prev:?} and {manufacturer:?}"
            );
        }
        let mut matches = self.entries[ENTERPRISE]
            .iter_mut()
            .filter(|(_, a, _)| attr_of(a, "id") == Some(id.as_str()));
        if let Some((_, a, modified)) = matches.next() {
            if matches.next().is_some() {
                bail!("Enterprise id={id} is duplicated");
            }
            if attr_of(a, "name") != Some(manufacturer) {
                a.retain(|(k, _)| k != "name");
                a.push(("name".into(), manufacturer.into()));
                *modified = true;
            }
            return Ok(id);
        }
        self.push_enterprise(id, manufacturer)
    }

    fn ensure_person(&mut self) -> Result<String> {
        let live = |k: usize| {
            self.entries[k]
                .iter()
                .find_map(|(_, a, _)| attr_of(a, HEADER_KINDS[k].1).filter(|v| !v.is_empty()))
                .map(str::to_string)
        };
        if let Some(name) = live(PERSON) {
            return Ok(name);
        }
        let role = live(ROLE).context("LogisticHeader has no Role for history Person")?;
        let ent =
            live(ENTERPRISE).context("LogisticHeader has no Enterprise for history Person")?;
        self.upsert(
            PERSON,
            vec![
                ("name".into(), "pcb".into()),
                ("enterpriseRef".into(), ent),
                ("roleRef".into(), role),
            ],
        );
        Ok("pcb".into())
    }

    fn dirty(&self) -> bool {
        !self.deletes.is_empty()
            || self
                .entries
                .iter()
                .any(|list| list.iter().any(|(_, _, modified)| *modified))
    }

    fn finish(self, doc: &Doc<'_>, edits: &mut Vec<Edit>) {
        let Some(header) = self.header_node else {
            return;
        };
        let header_prefix = crate::utils::history::tag_prefix(doc.source(header));
        edits.extend(self.deletes.into_iter().map(|n| doc.delete(n)));
        for kind in 0..3 {
            let mut new_xml = String::new();
            for (node, attrs, modified) in &self.entries[kind] {
                match node {
                    Some(n) if *modified => {
                        let p = crate::utils::history::tag_prefix(doc.source(*n));
                        edits.push(doc.replace(*n, entry_xml(p, HEADER_KINDS[kind].0, attrs)));
                    }
                    Some(_) => {}
                    None => {
                        new_xml.push_str(&entry_xml(header_prefix, HEADER_KINDS[kind].0, attrs))
                    }
                }
            }
            if !new_xml.is_empty() {
                let last_same = self.entries[kind]
                    .iter()
                    .filter_map(|(n, _, _)| *n)
                    .next_back();
                let next_later = ((kind + 1)..3)
                    .flat_map(|i| self.entries[i].iter().filter_map(|(n, _, _)| *n))
                    .next();
                edits.push(match (last_same, next_later) {
                    (Some(last), _) => doc.insert_after(last, new_xml),
                    (None, Some(next)) => doc.insert_before(next, new_xml),
                    (None, None) => doc.append_inside(header, new_xml),
                });
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Shared CadHeader Spec registry
// ---------------------------------------------------------------------------

pub(crate) struct SpecRegistry<'a> {
    cad_header: Option<Node>,
    existing: HashMap<&'a str, Node>,
    added: HashSet<String>,
    new_xml: String,
    pub changed: bool,
}

impl<'a> SpecRegistry<'a> {
    fn from_doc(doc: &'a Doc<'_>) -> Result<Self> {
        let cad_header = doc
            .child(doc.root()?, "Ecad")
            .and_then(|e| doc.child(e, "CadHeader"));
        let existing = cad_header
            .into_iter()
            .flat_map(|h| doc.children(h))
            .filter(|&c| doc.name(c) == "Spec")
            .filter_map(|c| Some((doc.attr(c, "name")?, c)))
            .collect();
        Ok(Self {
            cad_header,
            existing,
            added: HashSet::new(),
            new_xml: String::new(),
            changed: false,
        })
    }

    pub(crate) fn upsert(
        &mut self,
        doc: &Doc<'_>,
        spec: &ConfigurationSpec,
        edits: &mut Vec<Edit>,
    ) -> Result<()> {
        if self.cad_header.is_none() {
            bail!("IPC-2581 has no CadHeader to record the provenance spec in");
        }
        if !self.added.insert(spec.name.clone()) {
            bail!("Duplicate provenance spec: {}", spec.name);
        }
        if let Some(&node) = self.existing.get(spec.name.as_str())
            && spec_matches(doc, node, spec)
        {
            return Ok(());
        }
        let mut w = XmlWriter::new();
        w.start_element("Spec", &[("name", spec.name.as_str())]);
        w.start_element("General", &[("type", "CONFIGURATION")]);
        for (k, v) in &spec.properties {
            match v {
                PropertyValue::Text(t) => w.empty_element("Property", &[("name", k), ("text", t)]),
                PropertyValue::Number(n) => {
                    w.empty_element("Property", &[("name", k), ("value", &n.to_string())])
                }
            }
        }
        w.end_element("General");
        w.end_element("Spec");
        let xml = w.into_string();
        if let Some(&node) = self.existing.get(spec.name.as_str()) {
            edits.push(doc.replace(node, xml));
        } else {
            self.new_xml.push_str(&xml);
        }
        self.changed = true;
        Ok(())
    }

    #[cfg(feature = "cli")]
    pub(crate) fn contains(&self, name: &str) -> bool {
        self.existing.contains_key(name) || self.added.contains(name)
    }

    fn finish(self, doc: &Doc<'_>, edits: &mut Vec<Edit>) {
        if let Some(header) = self.cad_header
            && !self.new_xml.is_empty()
        {
            let change = doc
                .children(header)
                .into_iter()
                .find(|&c| doc.name(c) == "ChangeRec");
            edits.push(match change {
                Some(c) => doc.insert_before(c, self.new_xml),
                None => doc.append_inside(header, self.new_xml),
            });
        }
    }
}

fn spec_matches(doc: &Doc<'_>, node: Node, spec: &ConfigurationSpec) -> bool {
    let children = doc.children(node);
    let [general] = children.as_slice() else {
        return false;
    };
    if doc.name(*general) != "General" || doc.attr(*general, "type") != Some("CONFIGURATION") {
        return false;
    }
    let props = doc.children(*general);
    props.len() == spec.properties.len()
        && props.iter().zip(&spec.properties).all(|(&p, (k, v))| {
            doc.name(p) == "Property"
                && doc.attr(p, "name") == Some(k.as_str())
                && match v {
                    PropertyValue::Text(t) => {
                        doc.attr(p, "text") == Some(t.as_str()) && doc.attr(p, "value").is_none()
                    }
                    PropertyValue::Number(n) => {
                        doc.attr(p, "value") == Some(n.to_string().as_str())
                            && doc.attr(p, "text").is_none()
                    }
                }
        })
}

// ---------------------------------------------------------------------------
// Shared lazy AVL registry
// ---------------------------------------------------------------------------

#[cfg(feature = "cli")]
pub(crate) struct AvlState {
    node: Option<Node>,
    original: Option<ipc2581::types::Avl>,
    loaded: Option<(ipc2581::types::Avl, ipc2581::Interner)>,
}

#[cfg(feature = "cli")]
impl AvlState {
    fn from_doc(doc: &Doc<'_>) -> Result<Self> {
        Ok(Self {
            node: doc.child(doc.root()?, "Avl"),
            original: None,
            loaded: None,
        })
    }

    pub(crate) fn get_or_load(
        &mut self,
        doc: &Doc<'_>,
    ) -> Result<(&mut ipc2581::types::Avl, &mut ipc2581::Interner)> {
        if self.loaded.is_none() {
            self.loaded = Some(match doc.parse_avl()? {
                Some((avl, interner)) => {
                    self.original = Some(avl.clone());
                    (avl, interner)
                }
                None => {
                    let mut i = ipc2581::Interner::new();
                    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
                    let header = Some(ipc2581::types::AvlHeader {
                        title: i.intern("BOM Selections"),
                        source: i.intern("pcb"),
                        author: i.intern("pcb"),
                        datetime: i.intern(&now),
                        version: 1,
                        comment: None,
                        mod_ref: None,
                    });
                    (
                        ipc2581::types::Avl {
                            name: i.intern("BOM_Selections"),
                            header,
                            items: Vec::new(),
                        },
                        i,
                    )
                }
            });
        }
        let (avl, interner) = self.loaded.as_mut().expect("loaded above");
        Ok((avl, interner))
    }

    pub(crate) fn live_enterprise_refs(&self) -> Option<HashSet<String>> {
        let (avl, interner) = self.loaded.as_ref()?;
        Some(
            avl.items
                .iter()
                .flat_map(|item| &item.vmpn_list)
                .flat_map(|vmpn| &vmpn.vendors)
                .map(|v| interner.resolve(v.enterprise_ref).to_string())
                .collect(),
        )
    }

    fn finish(&mut self, doc: &Doc<'_>, edits: &mut Vec<Edit>) -> Result<bool> {
        let Some((avl, interner)) = self.loaded.take() else {
            return Ok(false);
        };
        if self.original.as_ref() == Some(&avl) {
            return Ok(false);
        }
        let xml = avl.to_xml(&interner);
        edits.push(match self.node {
            Some(node) => doc.replace(node, xml),
            None => doc.append_inside(doc.root()?, xml),
        });
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// CLI entrypoint and shared file I/O
// ---------------------------------------------------------------------------

#[cfg(feature = "cli")]
pub fn execute(file: &Path, manifest_path: &Path, output: &Path) -> Result<()> {
    let bytes = if manifest_path.as_os_str() == "-" {
        let mut buf = Vec::new();
        std::io::stdin()
            .read_to_end(&mut buf)
            .context("Failed to read hydrate manifest from stdin")?;
        buf
    } else {
        std::fs::read(manifest_path)
            .with_context(|| format!("Failed to read hydrate manifest: {manifest_path:?}"))?
    };
    let manifest: HydrateManifest = serde_json::from_slice(&bytes)
        .with_context(|| format!("Invalid hydrate manifest JSON: {manifest_path:?}"))?;
    let result = execute_manifest(file, &manifest, output)?;
    if result.xml.is_some() {
        eprintln!(
            "Hydrated {} ({})",
            output.display(),
            result.notes.join("; ")
        );
    } else {
        eprintln!("No hydration changes in {}", output.display());
    }
    Ok(())
}

#[cfg(feature = "cli")]
pub(crate) fn execute_manifest(
    file: &Path,
    manifest: &HydrateManifest,
    output: &Path,
) -> Result<HydrateResult> {
    let bytes = std::fs::read(file).with_context(|| format!("Failed to read file: {file:?}"))?;
    let content = crate::utils::file::ipc_text(file, &bytes)?;
    let result = hydrate(&content, manifest)?;
    for warning in &result.warnings {
        eprintln!("warning: {warning}");
    }
    if output.as_os_str() == "-" {
        let out = result.xml.as_deref().unwrap_or(&content);
        pcb_ui::write_stdout(|stdout| stdout.write_all(out.as_bytes()))?;
    } else if let Some(xml) = result.xml.as_deref() {
        crate::utils::file::save_ipc_file(output, xml)?;
    } else if matches!(
        bytes.as_slice(),
        [0x28, 0xb5, 0x2f, 0xfd, ..] | [0x50..=0x5f, 0x2a, 0x4d, 0x18, ..]
    ) == output.extension().is_some_and(|e| e == "zst")
    {
        std::fs::write(output, &bytes)
            .with_context(|| format!("Failed to write file: {output:?}"))?;
    } else {
        crate::utils::file::save_ipc_file(output, &content)?;
    }
    Ok(result)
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

        assert_eq!(
            hydrate_json(
                BOARD_XML,
                serde_json::json!({"schema_version": 1, "population": {"dnp": ["R10", "C2"]}})
            )
            .unwrap_err()
            .to_string(),
            "Designators not in the BOM: C2, R10"
        );
        assert_eq!(
            hydrate_json(
                BOARD_XML,
                serde_json::json!({"schema_version": 1, "population": {"dnp": ["R1"], "populate": ["R1"]}})
            )
            .unwrap_err()
            .to_string(),
            "Designator R1 is listed as both DNP and populated"
        );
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
            hydrate(&prefixed_header, &HydrateManifest::empty())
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

        // 3. Spec with multiline/indented attribute value is detected as changed.
        let multiline_spec = BOARD_XML.replace(
            r#"<CadHeader units="MILLIMETER"/>"#,
            "<CadHeader units=\"MILLIMETER\"><Spec name=\"LOT:A\"><General type=\"CONFIGURATION\"><Property name=\"supplier\" text=\"Digi-\n    Key\"/></General></Spec></CadHeader>",
        );
        let fixed_spec = hydrate_json(
            &multiline_spec,
            serde_json::json!({
                "schema_version": 1,
                "provenance": {
                    "changedBy": "UNKNOWN",
                    "additionalSpecs": [{"name": "LOT:A", "properties": {"supplier": "Digi-Key"}}]
                }
            }),
        )
        .unwrap()
        .xml
        .expect("multiline spec value must update");
        assert!(fixed_spec.contains(r#"<Property name="supplier" text="Digi-Key"/>"#));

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
}
