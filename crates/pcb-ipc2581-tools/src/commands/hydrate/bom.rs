//! BOM selections section of [`super::hydrate`]: updates AVL, supplier/part
//! identity/Digi-Key `<Textual>` namespaces, and `<SpecRef>` links directly on
//! the parsed `Doc`.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Context as _, Result, bail, ensure};
use ipc2581::XmlWriter;
use ipc2581::edit::{Doc, Edit, Node};
use ipc2581::types::MoistureSensitivity;
use serde::Deserialize;
use uuid::Uuid;

use super::{HydrateContext, replace_textual_namespaces};

pub(crate) const MANUFACTURER_ENTERPRISE_PREFIX: &str = "diode-mfr-";
pub(crate) const OFFER_DEFINITION_SOURCE: &str = "urn:diode:ipc2581:offer:v1";
pub(crate) const SUPPLIER_ENTERPRISE_REF: &str = "SelectedSupplierEnterpriseRef";
pub(crate) const SUPPLIER_PART_NUMBER: &str = "SelectedSupplierPartNumber";
pub(crate) const PART_IDENTITY_DEFINITION_SOURCE: &str = "urn:diode:ipc2581:part-identity:v1";
pub(crate) const EXTERNAL_PART_IDENTIFIER: &str = "ExternalPartIdentifier";
pub(crate) const MANUFACTURER_PART_NUMBER_ALIAS: &str = "ManufacturerPartNumberAlias";
pub(crate) const DIGIKEY_DEFINITION_SOURCE: &str = "urn:diode:ipc2581:digikey:v1";
// The Dec 3 nightly stored floor-life ownership on the BOM instead of the AVL part.
pub(crate) const DIGIKEY_AVL_DEFINITION_SOURCE: &str = "urn:diode:ipc2581:digikey-avl:v1";
const AVL_MOISTURE_SENSITIVITY: &str = "AvlMoistureSensitivity";
pub(crate) const DIGIKEY_FLOOR_LIFE_PREFIX: &str = "urn:diode:ipc2581:digikey-floor-life:v1:";

const BOM_NAMESPACES: &[(&str, Option<&[&str]>)] = &[
    (OFFER_DEFINITION_SOURCE, None),
    (
        PART_IDENTITY_DEFINITION_SOURCE,
        Some(&[EXTERNAL_PART_IDENTIFIER, MANUFACTURER_PART_NUMBER_ALIAS]),
    ),
    (DIGIKEY_DEFINITION_SOURCE, None),
    (DIGIKEY_AVL_DEFINITION_SOURCE, None),
];

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DigiKeyAttributes {
    pub characteristics: Vec<(String, String)>,
    pub moisture_sensitivity: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BomSelection {
    pub path: String,
    pub refdes: Option<String>,
    pub manufacturer_id: Uuid,
    pub manufacturer: String,
    pub mpn: String,
    pub distributor: Option<String>,
    pub distributor_part_id: Option<String>,
    pub external_part_library: Option<String>,
    pub external_part_library_mpn: Option<String>,
    pub external_part_identifier: Option<String>,
    #[serde(default)]
    pub mpn_aliases: Vec<String>,
    pub digi_key: Option<DigiKeyAttributes>,
    #[serde(default)]
    pub spec_refs: Vec<String>,
}

impl BomSelection {
    fn metadata_key(&self) -> impl PartialEq + '_ {
        (
            self.manufacturer_id,
            &self.manufacturer,
            &self.mpn,
            &self.distributor,
            &self.distributor_part_id,
            &self.external_part_library,
            &self.external_part_library_mpn,
            &self.external_part_identifier,
            &self.mpn_aliases,
            &self.digi_key,
        )
    }
}

#[derive(Debug)]
pub(crate) struct ResolvedSelection<'a> {
    pub selection: &'a BomSelection,
    pub spec_refs: BTreeSet<&'a str>,
    pub oem_design_number: String,
    pub item: Node,
    pub used_refdes_fallback: bool,
    previous_digikey_floor_life: Option<(String, String)>,
}

pub(crate) fn parse_selections(content: &str) -> Result<Vec<BomSelection>> {
    let selections: Vec<BomSelection> =
        serde_json::from_str(content).context("Parse selections JSON")?;
    validate_selections(&selections)?;
    Ok(selections)
}

fn check_text(name: &str, value: &str) -> Result<()> {
    ensure!(!value.is_empty(), "Selection {name} must not be empty");
    ensure!(
        value.trim() == value,
        "Selection {name} must not have leading or trailing whitespace"
    );
    Ok(())
}

fn validate_selections(selections: &[BomSelection]) -> Result<()> {
    let mut paths = HashSet::new();
    for s in selections {
        ensure!(
            s.distributor.is_some() == s.distributor_part_id.is_some(),
            "Selection distributor and distributorPartId must be supplied together"
        );
        ensure!(
            s.external_part_library.is_some() == s.external_part_library_mpn.is_some(),
            "Selection externalPartLibrary and externalPartLibraryMpn must be supplied together"
        );
        ensure!(
            s.external_part_identifier.is_none() || s.external_part_library.is_some(),
            "Selection externalPartIdentifier requires externalPartLibrary"
        );
        for (name, val) in [
            ("path", Some(s.path.as_str())),
            ("refdes", s.refdes.as_deref()),
            ("manufacturer", Some(s.manufacturer.as_str())),
            ("mpn", Some(s.mpn.as_str())),
            ("distributor", s.distributor.as_deref()),
            ("distributorPartId", s.distributor_part_id.as_deref()),
            ("externalPartLibrary", s.external_part_library.as_deref()),
            (
                "externalPartLibraryMpn",
                s.external_part_library_mpn.as_deref(),
            ),
            (
                "externalPartIdentifier",
                s.external_part_identifier.as_deref(),
            ),
        ] {
            if let Some(v) = val {
                check_text(name, v)?;
            }
        }
        let mut aliases = HashSet::new();
        for (i, alias) in s.mpn_aliases.iter().enumerate() {
            check_text(&format!("mpnAliases[{i}]"), alias)?;
            ensure!(
                !alias.eq_ignore_ascii_case(&s.mpn),
                "Selection mpnAliases[{i}] must not duplicate the canonical mpn"
            );
            ensure!(
                aliases.insert(alias.to_ascii_lowercase()),
                "Selection mpnAliases must be unique case-insensitively"
            );
        }
        ensure!(
            paths.insert(s.path.as_str()),
            "Duplicate selection path: {}",
            s.path
        );
    }
    Ok(())
}

pub(crate) fn bom_edits(
    doc: &Doc<'_>,
    ctx: &mut HydrateContext<'_>,
    selections: &[BomSelection],
    edits: &mut Vec<Edit>,
) -> Result<usize> {
    validate_selections(selections)?;
    if selections.is_empty() {
        return Ok(0);
    }

    let resolved = resolve_selections(doc, selections)?;
    let fallbacks = resolved.iter().filter(|s| s.used_refdes_fallback).count();
    if fallbacks > 0 {
        ctx.warnings.push(format!(
            "resolved {fallbacks} BOM selection{} by RefDes because Path was unavailable",
            if fallbacks == 1 { "" } else { "s" }
        ));
    }

    let (avl, interner) = ctx.avl.get_or_load(doc)?;
    for res in &resolved {
        let s = res.selection;
        let mfr_id = ctx
            .header
            .get_or_create_manufacturer_id(s.manufacturer_id, &s.manufacturer)?;
        let supplier = match (s.distributor.as_deref(), s.distributor_part_id.as_deref()) {
            (Some(dist), Some(sku)) => Some((ctx.header.get_or_create_enterprise_id(dist)?, sku)),
            _ => None,
        };
        apply_avl_selection(avl, interner, &mfr_id, res)?;

        let item = res.item;
        let chars = doc.child(item, "Characteristics").with_context(|| {
            format!(
                "BOM item {} has no Characteristics section",
                res.oem_design_number
            )
        })?;

        if !res.spec_refs.is_empty() {
            let mut linked: HashSet<_> = doc
                .children(item)
                .into_iter()
                .filter(|&c| doc.name(c) == "SpecRef")
                .filter_map(|c| doc.attr(c, "id"))
                .collect();
            let mut w = XmlWriter::new();
            for &id in &res.spec_refs {
                let (prefix, name) = id.split_once(':').unwrap_or((id, id));
                ensure!(
                    !prefix.is_empty() && !name.is_empty() && !name.contains(':'),
                    "Invalid SpecRef id: {id:?}"
                );
                ensure!(ctx.specs.contains(id), "Unknown CadHeader spec: {id}");
                if linked.insert(id) {
                    w.empty_element("SpecRef", &[("id", id)]);
                }
            }
            let xml = w.into_string();
            if !xml.is_empty() {
                edits.push(doc.append_inside(item, xml));
            }
        }

        let mut desired: Vec<(&str, &str, &str)> = Vec::new();
        if let Some((ent, sku)) = &supplier {
            desired.push((OFFER_DEFINITION_SOURCE, SUPPLIER_ENTERPRISE_REF, ent));
            desired.push((OFFER_DEFINITION_SOURCE, SUPPLIER_PART_NUMBER, *sku));
        }
        if let Some(id) = &s.external_part_identifier {
            desired.push((
                PART_IDENTITY_DEFINITION_SOURCE,
                EXTERNAL_PART_IDENTIFIER,
                id,
            ));
        }
        for alias in &s.mpn_aliases {
            desired.push((
                PART_IDENTITY_DEFINITION_SOURCE,
                MANUFACTURER_PART_NUMBER_ALIAS,
                alias,
            ));
        }
        if let Some(dk) = &s.digi_key {
            desired.extend(
                dk.characteristics
                    .iter()
                    .map(|(k, v)| (DIGIKEY_DEFINITION_SOURCE, k.as_str(), v.as_str())),
            );
        }
        replace_textual_namespaces(doc, chars, BOM_NAMESPACES, &desired, edits);
    }

    Ok(resolved.len())
}

pub(crate) fn resolve_selections<'a>(
    doc: &Doc<'_>,
    selections: &'a [BomSelection],
) -> Result<Vec<ResolvedSelection<'a>>> {
    let root = doc.root()?;
    let boms: Vec<_> = doc
        .children(root)
        .into_iter()
        .filter(|&c| doc.name(c) == "Bom")
        .collect();
    let bom = doc
        .child(root, "Content")
        .into_iter()
        .flat_map(|c| doc.children(c))
        .filter(|&c| doc.name(c) == "BomRef")
        .filter_map(|c| doc.attr(c, "name"))
        .find_map(|name| {
            boms.iter()
                .copied()
                .find(|&b| doc.attr(b, "name") == Some(name))
        })
        .or_else(|| boms.first().copied())
        .context("No BOM section")?;

    let mut oem_counts: HashMap<&str, usize> = HashMap::new();
    for &b in &boms {
        for item in doc
            .children(b)
            .into_iter()
            .filter(|&c| doc.name(c) == "BomItem")
        {
            if let Some(oem) = doc.attr(item, "OEMDesignNumberRef") {
                *oem_counts.entry(oem).or_default() += 1;
            }
        }
    }

    let mut infos = Vec::new();
    let mut by_path: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut by_refdes: HashMap<&str, Vec<usize>> = HashMap::new();

    for item in doc
        .children(bom)
        .into_iter()
        .filter(|&c| doc.name(c) == "BomItem")
    {
        let Some(oem) = doc.attr(item, "OEMDesignNumberRef") else {
            continue;
        };
        let idx = infos.len();
        let (mut prev_fl, mut seen_paths, mut seen_refs) = (None, HashSet::new(), HashSet::new());
        for child in doc.children(item) {
            match doc.name(child) {
                "RefDes" => {
                    if let Some(n) = doc.attr(child, "name")
                        && seen_refs.insert(n)
                    {
                        by_refdes.entry(n).or_default().push(idx);
                    }
                }
                "Characteristics" => {
                    for t in doc
                        .children(child)
                        .into_iter()
                        .filter(|&c| doc.name(c) == "Textual")
                    {
                        let (src, name, val) = (
                            doc.attr(t, "definitionSource"),
                            doc.attr(t, "textualCharacteristicName"),
                            doc.attr(t, "textualCharacteristicValue"),
                        );
                        if name == Some("Path")
                            && let Some(v) = val
                            && seen_paths.insert(v)
                        {
                            by_path.entry(v).or_default().push(idx);
                        }
                        if prev_fl.is_none()
                            && src == Some(DIGIKEY_AVL_DEFINITION_SOURCE)
                            && name == Some(AVL_MOISTURE_SENSITIVITY)
                            && let Some((msl, mpn)) = val.and_then(|v| v.split_once(':'))
                        {
                            prev_fl = Some((msl.into(), mpn.into()));
                        }
                    }
                }
                _ => {}
            }
        }
        infos.push((item, oem, prev_fl));
    }

    let mut by_oem: HashMap<&str, usize> = HashMap::new();
    let mut out: Vec<ResolvedSelection<'a>> = Vec::new();
    for s in selections {
        let (idx, fallback) = match by_path
            .get(s.path.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[])
        {
            [idx] => (*idx, false),
            [] => {
                let r = s
                    .refdes
                    .as_deref()
                    .with_context(|| format!("Selection path not found: {}", s.path))?;
                match by_refdes.get(r).map(Vec::as_slice).unwrap_or(&[]) {
                    [idx] => (*idx, true),
                    [] => bail!(
                        "Selection path not found and fallback RefDes not found: {} ({r})",
                        s.path
                    ),
                    _ => bail!("Selection fallback RefDes is ambiguous: {r}"),
                }
            }
            _ => bail!("Selection path is ambiguous: {}", s.path),
        };
        let (item, oem, ref prev_fl) = infos[idx];
        ensure!(
            oem_counts.get(oem).copied().unwrap_or(0) == 1,
            "BomItem OEMDesignNumberRef={oem} is duplicated"
        );
        let spec_refs: BTreeSet<&'a str> = s.spec_refs.iter().map(String::as_str).collect();
        if let Some(&i) = by_oem.get(oem) {
            ensure!(
                out[i].selection.metadata_key() == s.metadata_key(),
                "Selections for paths {} and {} resolve to OEM {oem} but have differing metadata",
                out[i].selection.path,
                s.path
            );
            out[i].used_refdes_fallback |= fallback;
            out[i].spec_refs.extend(spec_refs);
        } else {
            by_oem.insert(oem, out.len());
            out.push(ResolvedSelection {
                selection: s,
                spec_refs,
                oem_design_number: oem.into(),
                item,
                used_refdes_fallback: fallback,
                previous_digikey_floor_life: prev_fl.clone(),
            });
        }
    }
    Ok(out)
}

fn apply_avl_selection(
    avl: &mut ipc2581::types::Avl,
    interner: &mut ipc2581::Interner,
    mfr_id: &str,
    resolved: &ResolvedSelection<'_>,
) -> Result<()> {
    let s = resolved.selection;
    let item = match avl
        .items
        .iter_mut()
        .find(|i| interner.resolve(i.oem_design_number) == resolved.oem_design_number)
    {
        Some(item) => item,
        None => {
            avl.items.push(ipc2581::types::AvlItem {
                oem_design_number: interner.intern(&resolved.oem_design_number),
                vmpn_list: Vec::new(),
                spec_refs: Vec::new(),
            });
            avl.items.last_mut().expect("appended")
        }
    };

    for vmpn in &mut item.vmpn_list {
        if vmpn.chosen == Some(true)
            && let Some((value, name)) = &resolved.previous_digikey_floor_life
            && let Some(mpn) = vmpn
                .mpns
                .iter_mut()
                .find(|m| interner.resolve(m.name) == name.as_str())
            && mpn.moisture_sensitivity.map(MoistureSensitivity::as_str) == Some(value.as_str())
        {
            mpn.moisture_sensitivity = None;
        }
        for mpn in &mut vmpn.mpns {
            if let Some(prev) = mpn
                .other
                .and_then(|o| interner.resolve(o).strip_prefix(DIGIKEY_FLOOR_LIFE_PREFIX))
            {
                if mpn.moisture_sensitivity.map(MoistureSensitivity::as_str) == Some(prev) {
                    mpn.moisture_sensitivity = None;
                }
                mpn.other = None;
            }
        }
        vmpn.chosen = None;
    }

    let pos = item.vmpn_list.iter().position(|v| {
        v.mpns.iter().any(|m| interner.resolve(m.name) == s.mpn)
            && v.vendors
                .iter()
                .any(|v| interner.resolve(v.enterprise_ref) == mfr_id)
    });
    let selected = match pos {
        Some(i) => &mut item.vmpn_list[i],
        None => {
            item.vmpn_list.push(ipc2581::types::AvlVmpn {
                evpl_vendor: None,
                evpl_mpn: None,
                qualified: Some(true),
                chosen: Some(true),
                mpns: vec![ipc2581::types::AvlMpn {
                    name: interner.intern(&s.mpn),
                    rank: None,
                    cost: None,
                    moisture_sensitivity: None,
                    availability: None,
                    other: None,
                }],
                vendors: vec![ipc2581::types::AvlVendor {
                    enterprise_ref: interner.intern(mfr_id),
                }],
            });
            item.vmpn_list.last_mut().expect("appended")
        }
    };

    selected.qualified = Some(true);
    selected.chosen = Some(true);
    selected.evpl_vendor = s
        .external_part_library
        .as_deref()
        .map(|v| interner.intern(v));
    selected.evpl_mpn = s
        .external_part_library_mpn
        .as_deref()
        .map(|v| interner.intern(v));

    if let Some(msl) = s
        .digi_key
        .as_ref()
        .and_then(|dk| dk.moisture_sensitivity.as_deref())
    {
        let floor_life = MoistureSensitivity::from_ipc(msl)?;
        if let Some(mpn) = selected
            .mpns
            .iter_mut()
            .find(|m| interner.resolve(m.name) == s.mpn)
            && mpn.moisture_sensitivity.is_none()
            && mpn.other.is_none()
        {
            mpn.moisture_sensitivity = Some(floor_life);
            mpn.other = Some(interner.intern(&format!(
                "{DIGIKEY_FLOOR_LIFE_PREFIX}{}",
                floor_life.as_str()
            )));
        }
    }
    Ok(())
}
