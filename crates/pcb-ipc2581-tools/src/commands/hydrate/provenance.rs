//! Provenance section of [`super::hydrate`].

use anyhow::{Context as _, Result, ensure};
use ipc2581::edit::{Doc, Edit};
use serde::Deserialize;

use crate::accessors::{
    BomHeaderInfo, ConfigurationSpec, EnterpriseInfo, HistoryInfo, PersonDetails, PersonInfo,
    RoleInfo,
};

use super::{Attrs, ENTERPRISE, HEADER_KINDS, HydrateContext, PERSON, ROLE, children_named};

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

pub(crate) fn provenance_edits(
    doc: &Doc<'_>,
    ctx: &mut HydrateContext,
    input: &ProvenanceInput,
    edits: &mut Vec<Edit>,
) -> Result<()> {
    let entries = header_entries(input)?;
    let mut owners: Vec<&str> = Vec::new();
    for p in &input.parties {
        for (a, t, v) in [
            (
                "roleFunction",
                "roleFunctionType",
                Some(&p.role.role_function),
            ),
            (
                "codeType",
                "enterpriseCodeType",
                p.enterprise.code_type.as_ref(),
            ),
            ("country", "isoCodeType", p.enterprise.country.as_ref()),
        ] {
            if let Some(v) = v {
                ensure!(
                    ipc2581::schema_enumeration(t).contains(&v.as_str()),
                    "{a} {v:?} is not an IPC-2581C {t}"
                );
            }
        }
        if p.role.role_function == "OWNER" && !owners.contains(&p.role.id.as_str()) {
            owners.push(&p.role.id);
        }
    }
    ensure!(
        owners.len() <= 1,
        "More than one OWNER role: {}",
        owners.join(", ")
    );

    let root = doc.root()?;
    let content = doc
        .child(root, "Content")
        .context("IPC-2581 has no Content")?;
    ctx.header
        .header_node
        .context("IPC-2581 has no LogisticHeader")?;

    for (kind, attrs) in entries {
        ctx.header.upsert(kind, attrs);
    }
    if let Some(&o) = owners.first()
        && doc.attr(content, "roleRef") != Some(o)
    {
        edits.push(doc.set_attr(content, "roleRef", o));
    }
    if let Some(bom) = &input.bom {
        let mut any = false;
        for h in children_named(doc, root, "Bom").filter_map(|b| doc.child(b, "BomHeader")) {
            any = true;
            for (k, v) in [("assembly", &bom.assembly), ("revision", &bom.revision)] {
                if doc.attr(h, k) != Some(v.as_str()) {
                    edits.push(doc.set_attr(h, k, v));
                }
            }
        }
        ensure!(any, "IPC-2581 has no BomHeader to record the assembly in");
    }

    ctx.history_author = Some(input.changed_by.clone());
    if let Some(v) = &input.history.lifecycle_phase {
        ctx.history_attrs.push(("lifecyclePhase", v.clone()));
    }
    if let Some(v) = &input.history.external_configuration_entry_point {
        ctx.history_attrs
            .push(("externalConfigurationEntryPoint", v.clone()));
    }
    for spec in input.spec.iter().chain(&input.additional_specs) {
        ctx.upsert_spec(doc, spec, edits)?;
    }
    Ok(())
}

/// Remove unreferenced KiCad placeholders after all sections (including BOM)
/// have recorded their enterprise references, then verify `changedBy` survives.
pub(crate) fn finalize_placeholders(
    doc: &Doc<'_>,
    ctx: &mut HydrateContext,
    input: &ProvenanceInput,
    edits: &mut Vec<Edit>,
) -> Result<bool> {
    let root = doc.root()?;
    let mut removed = false;
    let p = &input.parties;

    // Delete in dependency order: Person -> Enterprise -> Role.
    let person_used = doc
        .child(root, "HistoryRecord")
        .into_iter()
        .chain(ctx.cad_header)
        .flat_map(|n| children_named(doc, n, "ChangeRec"))
        .any(|cr| {
            doc.attr(cr, "personRef") == Some("UNKNOWN")
                || children_named(doc, cr, "Approval")
                    .any(|a| doc.attr(a, "personRef") == Some("UNKNOWN"))
        });
    if p.iter().any(|x| !x.persons.is_empty())
        && !p
            .iter()
            .any(|x| x.persons.iter().any(|d| d.name == "UNKNOWN"))
        && !person_used
    {
        removed |= ctx.header.drop_placeholder(doc, PERSON, edits);
    }

    let ent_used = ctx.post_bom_ent_refs.contains("UNKNOWN")
        || ctx.header.has_person_attr("enterpriseRef", "UNKNOWN")
        || (!ctx.avl_replaced
            && doc
                .child(root, "Avl")
                .into_iter()
                .flat_map(|a| children_named(doc, a, "AvlItem"))
                .flat_map(|i| children_named(doc, i, "AvlVmpn"))
                .flat_map(|v| children_named(doc, v, "AvlVendor"))
                .any(|v| doc.attr(v, "enterpriseRef") == Some("UNKNOWN")))
        || children_named(doc, root, "Bom")
            .flat_map(|b| children_named(doc, b, "BomItem"))
            .filter_map(|i| doc.child(i, "Characteristics"))
            .any(|c| {
                let replaced = ctx.replaced_offer_chars.contains(&doc.span(c).start);
                children_named(doc, c, "Textual").any(|t| {
                    !(replaced
                        && doc.attr(t, "definitionSource") == Some("urn:diode:ipc2581:offer:v1")
                        && doc.attr(t, "textualCharacteristicName")
                            == Some("SelectedSupplierEnterpriseRef"))
                        && doc
                            .attr(t, "textualCharacteristicName")
                            .is_some_and(|n| n.ends_with("EnterpriseRef"))
                        && doc.attr(t, "textualCharacteristicValue") == Some("UNKNOWN")
                })
            });
    if !p.is_empty() && !p.iter().any(|x| x.enterprise.id == "UNKNOWN") && !ent_used {
        removed |= ctx.header.drop_placeholder(doc, ENTERPRISE, edits);
    }

    let role_used = ctx.header.has_person_attr("roleRef", "Owner")
        || (!p.iter().any(|x| x.role.role_function == "OWNER")
            && doc
                .child(root, "Content")
                .and_then(|c| doc.attr(c, "roleRef"))
                == Some("Owner"));
    if !p.is_empty() && !p.iter().any(|x| x.role.id == "Owner") && !role_used {
        removed |= ctx.header.drop_placeholder(doc, ROLE, edits);
    }

    ensure!(
        ctx.header.has_person_attr("name", &input.changed_by),
        "changedBy names no Person: {}",
        input.changed_by
    );
    Ok(removed)
}

fn header_entries(input: &ProvenanceInput) -> Result<Vec<(usize, Attrs)>> {
    let mut entries: Vec<(usize, Attrs)> = Vec::new();
    let mut add = |kind: usize, val: serde_json::Value| {
        let attrs: Attrs = val
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.into())))
            .collect();
        let (tag, key, _) = HEADER_KINDS[kind];
        let id = attrs.get(key).map_or("", String::as_str);
        if let Some((_, o)) = entries
            .iter()
            .find(|(k, o)| *k == kind && o.get(key).map(String::as_str) == Some(id))
        {
            ensure!(*o == attrs, "{tag} {id} is given twice, differently");
        } else {
            entries.push((kind, attrs));
        }
        Ok(())
    };
    for p in &input.parties {
        add(ROLE, serde_json::to_value(&p.role)?)?;
        add(ENTERPRISE, serde_json::to_value(&p.enterprise)?)?;
        for details in &p.persons {
            add(
                PERSON,
                serde_json::to_value(&PersonInfo {
                    details: details.clone(),
                    enterprise_ref: p.enterprise.id.clone(),
                    role_ref: p.role.id.clone(),
                })?,
            )?;
        }
    }
    Ok(entries)
}
