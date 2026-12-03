//! Population section of [`super::hydrate`]: computes the RefDes delta against
//! target `dnp` and `populate` sets directly on the parsed `Doc`.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail};
use ipc2581::edit::{Doc, Edit, Node};
use serde::Deserialize;

use super::HydrateContext;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PopulationInput {
    #[serde(default)]
    pub dnp: Vec<String>,
    #[serde(default)]
    pub populate: Vec<String>,
}

pub(crate) fn population_edits(
    doc: &Doc<'_>,
    ctx: &mut HydrateContext<'_>,
    input: &PopulationInput,
    edits: &mut Vec<Edit>,
) -> Result<()> {
    let references: Vec<(Node, &str)> = doc
        .children(doc.root()?)
        .into_iter()
        .filter(|&c| doc.name(c) == "Bom")
        .flat_map(|b| doc.children(b))
        .filter(|&c| doc.name(c) == "BomItem")
        .flat_map(|i| doc.children(i))
        .filter(|&c| doc.name(c) == "RefDes")
        .filter_map(|r| {
            doc.attr(r, "name")
                .filter(|n| !n.is_empty())
                .map(|n| (r, n))
        })
        .collect();
    let known: HashSet<&str> = references.iter().map(|&(_, n)| n).collect();
    let wanted = requested_population(&input.dnp, &input.populate, &known)?;

    let (mut changed_dnp, mut changed_pop) = (HashSet::new(), HashSet::new());
    for &(node, name) in &references {
        let Some(&target) = wanted.get(name) else {
            continue;
        };
        let current = doc
            .attr(node, "populate")
            .map(|v| match v.trim() {
                "true" | "1" => Ok(true),
                "false" | "0" => Ok(false),
                _ => bail!("Invalid RefDes populate value {v:?}"),
            })
            .transpose()?;
        if current != Some(target) {
            edits.push(doc.set_attr(node, "populate", if target { "true" } else { "false" }));
            if target {
                changed_pop.insert(name);
            } else {
                changed_dnp.insert(name);
            }
        }
    }
    if !changed_dnp.is_empty() || !changed_pop.is_empty() {
        ctx.notes.push(format!(
            "Population changed ({} DNP, {} populated)",
            changed_dnp.len(),
            changed_pop.len()
        ));
    }
    Ok(())
}

pub(crate) fn requested_population<'a>(
    dnp: &'a [String],
    populate: &'a [String],
    known: &HashSet<&str>,
) -> Result<HashMap<&'a str, bool>> {
    let mut wanted = HashMap::new();
    for (names, value) in [(dnp, false), (populate, true)] {
        for name in names {
            if wanted.insert(name.as_str(), value) == Some(!value) {
                bail!("Designator {name} is listed as both DNP and populated");
            }
        }
    }
    let mut unknown: Vec<&str> = wanted
        .keys()
        .copied()
        .filter(|n| !known.contains(n))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable_by(|a, b| natord::compare(a, b));
        bail!("Designators not in the BOM: {}", unknown.join(", "));
    }
    Ok(wanted)
}
