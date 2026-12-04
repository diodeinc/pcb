//! BOM selections section of [`super::hydrate`]: updates AVL, supplier/part
//! identity/Digi-Key `<Textual>` namespaces, and `<SpecRef>` links directly on
//! the parsed `Doc`.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Context as _, Result, bail, ensure};
use ipc2581::XmlWriter;
use ipc2581::edit::{Doc, Edit, Node};
use ipc2581::types::{Avl, AvlHeader, AvlItem, AvlMpn, AvlVendor, AvlVmpn, MoistureSensitivity};
use serde::Deserialize;
use uuid::Uuid;

use crate::utils::history::{prefixed, tag_prefix};

use super::{HydrateContext, children_named, replace_textual_namespaces};

pub(crate) use crate::accessors::DIGIKEY_DEFINITION_SOURCE;
pub(crate) const MANUFACTURER_ENTERPRISE_PREFIX: &str = "diode-mfr-";
const OFFER: &str = "urn:diode:ipc2581:offer:v1";
const SUPPLIER_REF: &str = "SelectedSupplierEnterpriseRef";
// The Dec 3 nightly stored floor-life ownership on the BOM instead of the AVL part.
pub(crate) const DIGIKEY_AVL_DEFINITION_SOURCE: &str = "urn:diode:ipc2581:digikey-avl:v1";
pub(crate) const DIGIKEY_FLOOR_LIFE_PREFIX: &str = "urn:diode:ipc2581:digikey-floor-life:v1:";
const PART_ID: &str = "urn:diode:ipc2581:part-identity:v1";

const BOM_NAMESPACES: &[(&str, Option<&[&str]>)] = &[
    (OFFER, Some(&[SUPPLIER_REF, "SelectedSupplierPartNumber"])),
    (
        PART_ID,
        Some(&["ExternalPartIdentifier", "ManufacturerPartNumberAlias"]),
    ),
    (DIGIKEY_DEFINITION_SOURCE, None),
    (
        DIGIKEY_AVL_DEFINITION_SOURCE,
        Some(&["AvlMoistureSensitivity"]),
    ),
];

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DigiKeyAttributes {
    pub characteristics: Vec<(String, String)>,
    pub moisture_sensitivity: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BomSelection {
    pub path: String,
    pub refdes: Option<String>,
    pub manufacturer_id: Uuid,
    pub manufacturer: String,
    pub mpn: String,
    pub internal_part_number: Option<String>,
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

fn validate_selections(selections: &[BomSelection]) -> Result<()> {
    let check = |name: &str, v: Option<&str>| {
        if let Some(v) = v {
            ensure!(!v.is_empty(), "Selection {name} must not be empty");
            ensure!(
                v.trim() == v,
                "Selection {name} must not have leading or trailing whitespace"
            );
        }
        Ok(())
    };
    let (mut paths, mut mfr_names) = (HashSet::new(), HashMap::new());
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
        for (k, v) in [
            ("path", Some(s.path.as_str())),
            ("refdes", s.refdes.as_deref()),
            ("manufacturer", Some(s.manufacturer.as_str())),
            ("mpn", Some(s.mpn.as_str())),
            ("internalPartNumber", s.internal_part_number.as_deref()),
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
            check(k, v)?;
        }
        let mut aliases = HashSet::new();
        for (i, a) in s.mpn_aliases.iter().enumerate() {
            check(&format!("mpnAliases[{i}]"), Some(a))?;
            ensure!(
                !a.eq_ignore_ascii_case(&s.mpn),
                "Selection mpnAliases[{i}] must not duplicate the canonical mpn"
            );
            ensure!(
                aliases.insert(a.to_ascii_lowercase()),
                "Selection mpnAliases must be unique case-insensitively"
            );
        }
        ensure!(
            paths.insert(s.path.as_str()),
            "Duplicate selection path: {}",
            s.path
        );
        if let Some(prev) = mfr_names.insert(s.manufacturer_id, s.manufacturer.as_str()) {
            ensure!(
                prev == s.manufacturer,
                "Manufacturer ID {} has conflicting names: {prev:?} and {:?}",
                s.manufacturer_id,
                s.manufacturer
            );
        }
    }
    Ok(())
}

pub(crate) fn bom_edits(
    doc: &Doc<'_>,
    ctx: &mut HydrateContext,
    selections: &[BomSelection],
    edits: &mut Vec<Edit>,
) -> Result<usize> {
    validate_selections(selections)?;
    if selections.is_empty() {
        return Ok(0);
    }
    ensure!(
        ctx.header.header_node.is_some(),
        "IPC-2581 has no LogisticHeader for new enterprises"
    );
    let resolved = resolve_selections(doc, selections)?;
    let fallbacks = resolved.iter().filter(|r| r.4).count();
    if fallbacks > 0 {
        ctx.warnings.push(format!(
            "resolved {fallbacks} BOM selection{} by RefDes because Path was unavailable",
            if fallbacks == 1 { "" } else { "s" }
        ));
    }

    let (mut avl, mut i, original_avl) = match doc.parse_avl()? {
        Some((avl, i)) => (avl.clone(), i, Some(avl)),
        None => {
            let mut i = ipc2581::Interner::new();
            let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
            let source = i.intern("pcb");
            let avl = Avl {
                name: i.intern("BOM_Selections"),
                header: Some(AvlHeader {
                    title: i.intern("BOM Selections"),
                    source,
                    author: source,
                    datetime: i.intern(&now),
                    version: 1,
                    comment: None,
                    mod_ref: None,
                }),
                items: Vec::new(),
            };
            (avl, i, None)
        }
    };

    for (s, spec_refs, oem, item, _) in &resolved {
        let mfr_id = ctx
            .header
            .manufacturer_enterprise_id(s.manufacturer_id, &s.manufacturer)?;
        let supplier = s
            .distributor
            .as_deref()
            .zip(s.distributor_part_id.as_deref())
            .map(|(dist, sku)| (ctx.header.supplier_enterprise_id(dist), sku));
        let chars = doc
            .child(*item, "Characteristics")
            .with_context(|| format!("BOM item {oem} has no Characteristics section"))?;
        let prev_fl = children_named(doc, chars, "Textual")
            .find(|&t| {
                doc.attr(t, "definitionSource") == Some(DIGIKEY_AVL_DEFINITION_SOURCE)
                    && doc.attr(t, "textualCharacteristicName") == Some("AvlMoistureSensitivity")
            })
            .and_then(|t| doc.attr(t, "textualCharacteristicValue")?.split_once(':'));
        apply_avl(&mut avl, &mut i, &mfr_id, s, oem, prev_fl)?;

        if let Some(ipn) = s.internal_part_number.as_deref()
            && doc.attr(*item, "internalPartNumber") != Some(ipn)
        {
            edits.push(doc.set_attr(*item, "internalPartNumber", ipn));
        }

        let spec_ref_tag = prefixed(tag_prefix(doc.source(*item)), "SpecRef");
        let mut w = XmlWriter::new();
        for &id in spec_refs {
            let (p, n) = id.split_once(':').unwrap_or((id, id));
            ensure!(
                !p.is_empty() && !n.is_empty() && !n.contains(':'),
                "Invalid SpecRef id: {id:?}"
            );
            ensure!(ctx.has_spec(doc, id), "Unknown CadHeader spec: {id}");
            if !children_named(doc, *item, "SpecRef").any(|c| doc.attr(c, "id") == Some(id)) {
                w.empty_element(&spec_ref_tag, &[("id", id)]);
            }
        }
        let xml = w.into_string();
        if !xml.is_empty() {
            edits.push(doc.append_inside(*item, xml));
        }

        let mut desired: Vec<(&str, &str, &str)> = Vec::new();
        if let Some((ent, sku)) = &supplier {
            desired.extend([
                (OFFER, SUPPLIER_REF, ent.as_str()),
                (OFFER, "SelectedSupplierPartNumber", *sku),
            ]);
            ctx.post_bom_ent_refs.insert(ent.clone());
        }
        ctx.replaced_offer_chars.insert(doc.span(chars).start);
        if let Some(id) = &s.external_part_identifier {
            desired.push((PART_ID, "ExternalPartIdentifier", id));
        }
        desired.extend(
            s.mpn_aliases
                .iter()
                .map(|a| (PART_ID, "ManufacturerPartNumberAlias", a.as_str())),
        );
        if let Some(dk) = &s.digi_key {
            desired.extend(
                dk.characteristics
                    .iter()
                    .map(|(k, v)| (DIGIKEY_DEFINITION_SOURCE, k.as_str(), v.as_str())),
            );
        }
        replace_textual_namespaces(doc, chars, BOM_NAMESPACES, &desired, edits);
    }

    ctx.avl_replaced = true;
    ctx.post_bom_ent_refs.extend(
        avl.items
            .iter()
            .flat_map(|it| &it.vmpn_list)
            .flat_map(|v| &v.vendors)
            .map(|v| i.resolve(v.enterprise_ref).to_string()),
    );
    if original_avl.as_ref() != Some(&avl) {
        let root = doc.root()?;
        let avl_node = doc.child(root, "Avl");
        let prefix = tag_prefix(doc.source(avl_node.unwrap_or(root)));
        let xmlns = avl_node.map(|n| doc.xmlns_decls(n)).unwrap_or_default();
        let xmlns_refs: Vec<_> = xmlns.iter().map(|(k, v)| (*k, v.as_ref())).collect();
        let xml = avl.to_xml_with_prefix(&i, prefix, &xmlns_refs);
        edits.push(match avl_node {
            Some(node) => doc.replace(node, xml),
            None => doc.append_inside(root, xml),
        });
    }
    Ok(resolved.len())
}

type Resolved<'a, 'd> = (&'a BomSelection, BTreeSet<&'a str>, &'d str, Node, bool);

fn resolve_selections<'a, 'd>(
    doc: &'d Doc<'_>,
    selections: &'a [BomSelection],
) -> Result<Vec<Resolved<'a, 'd>>> {
    let root = doc.root()?;
    let boms: Vec<_> = children_named(doc, root, "Bom").collect();
    let bom = doc
        .child(root, "Content")
        .into_iter()
        .flat_map(|c| children_named(doc, c, "BomRef"))
        .filter_map(|c| doc.attr(c, "name"))
        .find_map(|n| {
            boms.iter()
                .copied()
                .find(|&b| doc.attr(b, "name") == Some(n))
        })
        .or_else(|| boms.first().copied())
        .context("No BOM section")?;

    let (mut oem_counts, mut infos) = (HashMap::<&str, usize>::new(), Vec::new());
    let (mut by_path, mut by_refdes) = (HashMap::new(), HashMap::new());
    let mark = |map: &mut HashMap<&'d str, Option<usize>>, k: &'d str, idx: usize| {
        map.entry(k)
            .and_modify(|v| {
                if *v != Some(idx) {
                    *v = None;
                }
            })
            .or_insert(Some(idx));
    };
    for &b in &boms {
        for item in children_named(doc, b, "BomItem") {
            let Some(oem) = doc.attr(item, "OEMDesignNumberRef") else {
                continue;
            };
            *oem_counts.entry(oem).or_default() += 1;
            if b != bom {
                continue;
            }
            let idx = infos.len();
            for r in children_named(doc, item, "RefDes").filter_map(|r| doc.attr(r, "name")) {
                mark(&mut by_refdes, r, idx);
            }
            for t in children_named(doc, item, "Characteristics")
                .flat_map(|c| children_named(doc, c, "Textual"))
            {
                if doc.attr(t, "textualCharacteristicName") == Some("Path")
                    && let Some(p) = doc.attr(t, "textualCharacteristicValue")
                {
                    mark(&mut by_path, p, idx);
                }
            }
            infos.push((item, oem));
        }
    }

    let mut by_oem = HashMap::<&str, usize>::new();
    let mut out: Vec<Resolved<'a, 'd>> = Vec::new();
    for s in selections {
        let (idx, fallback) = match by_path.get(s.path.as_str()) {
            Some(&Some(i)) => (i, false),
            Some(None) => bail!("Selection path is ambiguous: {}", s.path),
            None => match s.refdes.as_deref().map(|r| (r, by_refdes.get(r))) {
                Some((_, Some(&Some(i)))) => (i, true),
                Some((r, Some(None))) => bail!("Selection fallback RefDes is ambiguous: {r}"),
                Some((r, None)) => bail!(
                    "Selection path not found and fallback RefDes not found: {} ({r})",
                    s.path
                ),
                None => bail!("Selection path not found: {}", s.path),
            },
        };
        let (item, oem) = infos[idx];
        ensure!(
            oem_counts[oem] == 1,
            "BomItem OEMDesignNumberRef={oem} is duplicated"
        );
        let spec_refs: BTreeSet<&'a str> = s.spec_refs.iter().map(String::as_str).collect();
        if let Some(&i) = by_oem.get(oem) {
            let norm = |x: &BomSelection| BomSelection {
                path: String::new(),
                refdes: None,
                spec_refs: Vec::new(),
                ..x.clone()
            };
            ensure!(
                norm(out[i].0) == norm(s),
                "Selections for paths {} and {} resolve to OEM {oem} but have differing metadata",
                out[i].0.path,
                s.path
            );
            out[i].4 |= fallback;
            out[i].1.extend(spec_refs);
        } else {
            by_oem.insert(oem, out.len());
            out.push((s, spec_refs, oem, item, fallback));
        }
    }
    Ok(out)
}

fn apply_avl(
    avl: &mut Avl,
    i: &mut ipc2581::Interner,
    mfr_id: &str,
    s: &BomSelection,
    oem: &str,
    prev_fl: Option<(&str, &str)>,
) -> Result<()> {
    let idx = avl
        .items
        .iter()
        .position(|it| i.resolve(it.oem_design_number) == oem)
        .unwrap_or_else(|| {
            avl.items.push(AvlItem {
                oem_design_number: i.intern(oem),
                vmpn_list: Vec::new(),
                spec_refs: Vec::new(),
            });
            avl.items.len() - 1
        });
    let item = &mut avl.items[idx];

    for vmpn in &mut item.vmpn_list {
        let mut legacy = vmpn.chosen.filter(|&c| c).and(prev_fl);
        for m in &mut vmpn.mpns {
            let cur = m.moisture_sensitivity.map(MoistureSensitivity::as_str);
            if legacy
                .take_if(|(_, n)| i.resolve(m.name) == *n)
                .is_some_and(|(v, _)| cur == Some(v))
            {
                m.moisture_sensitivity = None;
            }
            if let Some(prev) = m
                .other
                .and_then(|o| i.resolve(o).strip_prefix(DIGIKEY_FLOOR_LIFE_PREFIX))
            {
                if cur == Some(prev) {
                    m.moisture_sensitivity = None;
                }
                m.other = None;
            }
        }
        vmpn.chosen = None;
    }

    let pos = item
        .vmpn_list
        .iter()
        .position(|v| {
            v.mpns.iter().any(|m| i.resolve(m.name) == s.mpn)
                && v.vendors
                    .iter()
                    .any(|v| i.resolve(v.enterprise_ref) == mfr_id)
        })
        .unwrap_or_else(|| {
            item.vmpn_list.push(AvlVmpn {
                evpl_vendor: None,
                evpl_mpn: None,
                qualified: Some(true),
                chosen: Some(true),
                mpns: vec![AvlMpn {
                    name: i.intern(&s.mpn),
                    rank: None,
                    cost: None,
                    moisture_sensitivity: None,
                    availability: None,
                    other: None,
                }],
                vendors: vec![AvlVendor {
                    enterprise_ref: i.intern(mfr_id),
                }],
            });
            item.vmpn_list.len() - 1
        });
    let selected = &mut item.vmpn_list[pos];
    selected.qualified = Some(true);
    selected.chosen = Some(true);
    selected.evpl_vendor = s.external_part_library.as_deref().map(|v| i.intern(v));
    selected.evpl_mpn = s.external_part_library_mpn.as_deref().map(|v| i.intern(v));

    if let Some(msl) = s
        .digi_key
        .as_ref()
        .and_then(|dk| dk.moisture_sensitivity.as_deref())
    {
        let fl = MoistureSensitivity::from_ipc(msl)?;
        if let Some(m) = selected
            .mpns
            .iter_mut()
            .find(|m| i.resolve(m.name) == s.mpn)
            && m.moisture_sensitivity.is_none()
            && m.other.is_none()
        {
            m.moisture_sensitivity = Some(fl);
            m.other = Some(i.intern(&format!("{DIGIKEY_FLOOR_LIFE_PREFIX}{}", fl.as_str())));
        }
    }
    Ok(())
}
