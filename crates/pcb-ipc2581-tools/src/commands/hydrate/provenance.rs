//! Provenance section of [`super::hydrate`].

use std::collections::HashSet;

use anyhow::{Context as _, Result, bail};
use ipc2581::edit::{Doc, Edit, Node};
use serde::Deserialize;

use crate::accessors::{
    BomHeaderInfo, ConfigurationSpec, EnterpriseInfo, HistoryInfo, PersonDetails, RoleInfo,
};

use super::{Attrs, ENTERPRISE, HEADER_KINDS, HydrateContext, PERSON, ROLE};

/// Input of `ipc edit provenance` and the `provenance` hydrate section.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProvenanceInput {
    #[serde(default)]
    pub parties: Vec<Party>,
    pub bom: Option<BomHeaderInfo>,
    #[serde(default)]
    pub history: HistoryInfo,
    pub spec: Option<ConfigurationSpec>,
    #[serde(default)]
    pub additional_specs: Vec<ConfigurationSpec>,
    pub changed_by: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Party {
    pub role: RoleInfo,
    pub enterprise: EnterpriseInfo,
    #[serde(default)]
    pub persons: Vec<PersonDetails>,
}

pub(crate) struct PlaceholderCleanup<'a> {
    header: Node,
    entries: Vec<(usize, Attrs)>,
    content_role_replaced: bool,
    changed_by: &'a str,
}

pub(crate) fn provenance_edits<'a>(
    doc: &Doc<'_>,
    ctx: &mut HydrateContext<'_>,
    input: &'a ProvenanceInput,
    edits: &mut Vec<Edit>,
) -> Result<PlaceholderCleanup<'a>> {
    let entries = header_entries(input)?;
    for party in &input.parties {
        for (attr, simple_type, value) in [
            (
                "roleFunction",
                "roleFunctionType",
                Some(&party.role.role_function),
            ),
            (
                "codeType",
                "enterpriseCodeType",
                party.enterprise.code_type.as_ref(),
            ),
            ("country", "isoCodeType", party.enterprise.country.as_ref()),
        ] {
            if let Some(v) = value
                && !ipc2581::schema_enumeration(simple_type).contains(&v.as_str())
            {
                bail!("{attr} {v:?} is not an IPC-2581C {simple_type}");
            }
        }
    }

    let root = doc.root()?;
    let content = doc
        .child(root, "Content")
        .context("IPC-2581 has no Content")?;
    let header = doc
        .child(root, "LogisticHeader")
        .context("IPC-2581 has no LogisticHeader")?;

    let mut owners = Vec::new();
    for r in input.parties.iter().map(|p| &p.role) {
        if r.role_function == "OWNER" && !owners.contains(&r.id.as_str()) {
            owners.push(r.id.as_str());
        }
    }
    let owner = match owners[..] {
        [] => None,
        [owner] => Some(owner),
        _ => bail!("More than one OWNER role: {}", owners.join(", ")),
    };

    for (kind, attrs) in &entries {
        ctx.header.upsert(*kind, attrs.clone());
    }

    if let Some(owner) = owner
        && doc.attr(content, "roleRef") != Some(owner)
    {
        edits.push(doc.set_attr(content, "roleRef", owner));
    }

    if let Some(bom) = &input.bom {
        let headers: Vec<_> = doc
            .children(root)
            .into_iter()
            .filter(|&c| doc.name(c) == "Bom")
            .filter_map(|b| doc.child(b, "BomHeader"))
            .collect();
        if headers.is_empty() {
            bail!("IPC-2581 has no BomHeader to record the assembly in");
        }
        for h in headers {
            for (k, v) in [("assembly", &bom.assembly), ("revision", &bom.revision)] {
                if doc.attr(h, k) != Some(v.as_str()) {
                    edits.push(doc.set_attr(h, k, v));
                }
            }
        }
    }

    ctx.history_author = Some(input.changed_by.clone());
    for (k, v) in [
        ("lifecyclePhase", &input.history.lifecycle_phase),
        (
            "externalConfigurationEntryPoint",
            &input.history.external_configuration_entry_point,
        ),
    ] {
        if let Some(v) = v {
            ctx.history_attrs.push((k, v.clone()));
        }
    }

    for spec in input.spec.iter().chain(&input.additional_specs) {
        ctx.specs.upsert(doc, spec, edits)?;
    }
    Ok(PlaceholderCleanup {
        header,
        entries,
        content_role_replaced: owner.is_some(),
        changed_by: &input.changed_by,
    })
}

/// Remove unreferenced KiCad placeholders after all sections (including BOM)
/// have recorded their enterprise references, then verify `changedBy` survives.
pub(crate) fn finalize_placeholders(
    doc: &Doc<'_>,
    ctx: &mut HydrateContext<'_>,
    plan: PlaceholderCleanup<'_>,
) -> Result<bool> {
    let mut removed_any = false;
    for (kind, node) in unreferenced_placeholders(doc, ctx, &plan) {
        ctx.header.mark_deleted(kind, node);
        removed_any = true;
    }
    if !ctx.header.has_live_person(plan.changed_by) {
        bail!("changedBy names no Person: {}", plan.changed_by);
    }
    Ok(removed_any)
}

fn header_entries(input: &ProvenanceInput) -> Result<Vec<(usize, Attrs)>> {
    let mut entries: Vec<(usize, Attrs)> = Vec::new();
    let mut add = |kind: usize, pairs: &[(&str, Option<&String>)]| {
        let attrs: Attrs = pairs
            .iter()
            .filter_map(|&(k, v)| Some((k.into(), v?.clone())))
            .collect();
        match entries
            .iter()
            .find(|(k, o)| *k == kind && o[0].1 == attrs[0].1)
        {
            Some((_, o)) if *o == attrs => Ok(()),
            Some(_) => bail!(
                "{} {} is given twice, differently",
                HEADER_KINDS[kind].0,
                attrs[0].1
            ),
            None => {
                entries.push((kind, attrs));
                Ok(())
            }
        }
    };
    for party in &input.parties {
        let (r, e) = (&party.role, &party.enterprise);
        add(
            ROLE,
            &[
                ("id", Some(&r.id)),
                ("roleFunction", Some(&r.role_function)),
                ("description", r.description.as_ref()),
                ("authority", r.authority.as_ref()),
            ],
        )?;
        add(
            ENTERPRISE,
            &[
                ("id", Some(&e.id)),
                ("name", e.name.as_ref()),
                ("code", Some(&e.code)),
                ("codeType", e.code_type.as_ref()),
                ("address1", e.address1.as_ref()),
                ("address2", e.address2.as_ref()),
                ("city", e.city.as_ref()),
                ("stateProvince", e.state_province.as_ref()),
                ("country", e.country.as_ref()),
                ("postalCode", e.postal_code.as_ref()),
                ("phone", e.phone.as_ref()),
                ("fax", e.fax.as_ref()),
                ("email", e.email.as_ref()),
                ("url", e.url.as_ref()),
            ],
        )?;
        for p in &party.persons {
            add(
                PERSON,
                &[
                    ("name", Some(&p.name)),
                    ("enterpriseRef", Some(&e.id)),
                    ("title", p.title.as_ref()),
                    ("email", p.email.as_ref()),
                    ("phone", p.phone.as_ref()),
                    ("fax", p.fax.as_ref()),
                    ("mailstop", p.mailstop.as_ref()),
                    ("roleRef", Some(&r.id)),
                ],
            )?;
        }
    }
    Ok(entries)
}

fn is_upserted(doc: &Doc<'_>, node: Node, entries: &[(usize, Attrs)]) -> bool {
    HEADER_KINDS.iter().enumerate().any(|(k, &(tag, key, _))| {
        doc.name(node) == tag
            && doc
                .attr(node, key)
                .is_some_and(|id| entries.iter().any(|(ek, a)| *ek == k && a[0].1 == id))
    })
}

/// KiCad's placeholder entries that nothing else will reference once the edit
/// is applied. Walks only metadata sections, skipping `<CadData>`.
fn unreferenced_placeholders(
    doc: &Doc<'_>,
    ctx: &HydrateContext<'_>,
    plan: &PlaceholderCleanup<'_>,
) -> Vec<(usize, Node)> {
    let mut removed: Vec<(usize, Node)> = doc
        .children(plan.header)
        .into_iter()
        .filter_map(|node| {
            let kind = HEADER_KINDS
                .iter()
                .position(|(t, _, _)| *t == doc.name(node))?;
            let (_, key, placeholder) = HEADER_KINDS[kind];
            (doc.attr(node, key) == Some(placeholder)
                && plan.entries.iter().any(|(k, _)| *k == kind)
                && !is_upserted(doc, node, &plan.entries))
            .then_some((kind, node))
        })
        .collect();
    if removed.is_empty() {
        return removed;
    }

    #[cfg(feature = "cli")]
    let avl_live_refs = ctx.avl.live_enterprise_refs();
    #[cfg(not(feature = "cli"))]
    let avl_live_refs: Option<HashSet<String>> = None;

    let mut fixed_enterprise_refs: HashSet<String> = HashSet::new();
    #[cfg(feature = "cli")]
    fixed_enterprise_refs.extend(ctx.bom_supplier_refs.iter().cloned());
    if let Some(avl_refs) = &avl_live_refs {
        fixed_enterprise_refs.extend(avl_refs.iter().cloned());
    }

    let Ok(root) = doc.root() else { return removed };
    let mut stack: Vec<(Option<Node>, Node)> = doc
        .children(root)
        .into_iter()
        .filter_map(|c| {
            if doc.name(c) == "Ecad" {
                doc.child(c, "CadHeader").map(|h| (Some(c), h))
            } else if doc.name(c) == "Avl" && avl_live_refs.is_some() {
                None
            } else {
                Some((Some(root), c))
            }
        })
        .collect();
    let mut refs: Vec<(Node, usize, &str)> = Vec::new();
    while let Some((parent, node)) = stack.pop() {
        for child in doc.children(node) {
            stack.push((Some(node), child));
        }
        #[cfg(feature = "cli")]
        if doc.name(node) == "Textual"
            && parent.is_some_and(|p| ctx.replaced_offer_chars.contains(&doc.span(p).start))
            && doc.attr(node, "definitionSource") == Some(super::bom::OFFER_DEFINITION_SOURCE)
            && doc.attr(node, "textualCharacteristicName")
                == Some(super::bom::SUPPLIER_ENTERPRISE_REF)
        {
            continue;
        }
        let _ = parent;
        for &(from, target_kind, attr) in &[
            ("Person", ROLE, "roleRef"),
            ("Person", ENTERPRISE, "enterpriseRef"),
            ("Content", ROLE, "roleRef"),
            ("AvlVendor", ENTERPRISE, "enterpriseRef"),
            ("ChangeRec", PERSON, "personRef"),
            ("Approval", PERSON, "personRef"),
            ("Textual", ENTERPRISE, "textualCharacteristicValue"),
        ] {
            if doc.name(node) == from
                && !(from == "Content" && plan.content_role_replaced)
                && !(from == "Person" && is_upserted(doc, node, &plan.entries))
                && (from != "Textual"
                    || doc
                        .attr(node, "textualCharacteristicName")
                        .is_some_and(|n| n.ends_with("EnterpriseRef")))
                && let Some(val) = doc.attr(node, attr)
            {
                refs.push((node, target_kind, val));
            }
        }
    }

    loop {
        let next: Vec<_> = removed
            .iter()
            .copied()
            .filter(|&(kind, placeholder)| {
                let id = doc.attr(placeholder, HEADER_KINDS[kind].1);
                let pinned_by_post_bom =
                    kind == ENTERPRISE && id.is_some_and(|id| fixed_enterprise_refs.contains(id));
                !pinned_by_post_bom
                    && !refs.iter().any(|&(from, tk, val)| {
                        tk == kind && Some(val) == id && !removed.iter().any(|&(_, n)| n == from)
                    })
            })
            .collect();
        if next.len() == removed.len() {
            return removed;
        }
        removed = next;
    }
}
