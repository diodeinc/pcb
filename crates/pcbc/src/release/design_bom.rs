use anyhow::{Context, Result, ensure};
use pcb_ipc2581_tools::accessors::DESIGN_BOM_SOURCE;
use pcb_ipc2581_tools::ipc2581::{
    XmlWriter,
    edit::{Doc, Edit},
};
use pcb_sch::bom::UngroupedBomEntry;
use std::collections::{HashMap, HashSet};

/// Attach the same design lines used by `pcb quote`. KiCad's AVL can contain
/// layout selections even when the design intentionally leaves the MPN open.
pub(super) fn edits(doc: &Doc, lines: &[UngroupedBomEntry]) -> Result<Vec<Edit>> {
    let mut pending: HashMap<_, _> = lines.iter().map(|l| (l.path.as_str(), l)).collect();
    let mut edits = Vec::new();
    let mut seen = HashSet::new();
    for item in doc.find_all("BomItem") {
        let chars = doc.child(item, "Characteristics");
        let path = chars.and_then(|c| {
            let field = doc
                .children(c)
                .into_iter()
                .find(|&t| doc.attr(t, "textualCharacteristicName") == Some("Path"))?;
            doc.attr(field, "textualCharacteristicValue")
        });
        let mut text = XmlWriter::new();
        for node in doc
            .children(item)
            .into_iter()
            .filter(|&n| doc.name(n) == "RefDes")
        {
            let name = doc.attr(node, "name").context("Missing IPC designator")?;
            ensure!(seen.insert(name), "Duplicate IPC designator {name}");
            // null explicitly excludes layout-only references, unlike DNP.
            let line = path.and_then(|p| pending.remove(p));
            text.empty_element(
                "Textual",
                &[
                    ("definitionSource", DESIGN_BOM_SOURCE),
                    ("textualCharacteristicName", &format!("DesignEntry:{name}")),
                    ("textualCharacteristicValue", &serde_json::to_string(&line)?),
                ],
            );
            let Some(line) = line else { continue };
            // KiCad suffixes references that collide with the board step name.
            ensure!(
                name == line.designator
                    || name.rsplit_once('_').is_some_and(|(base, suffix)| {
                        base == line.designator
                            && !suffix.is_empty()
                            && suffix.bytes().all(|b| b.is_ascii_digit())
                    }),
                "IPC designator mismatch for {name}"
            );
            let populate = if line.entry.dnp { "false" } else { "true" };
            ensure!(
                doc.attr(node, "populate") == Some(populate),
                "IPC population mismatch for {name}"
            );
        }
        let text = text.into_string();
        if let Some(chars) = chars {
            edits.push(doc.append_inside(chars, text));
        } else if !text.is_empty() {
            let category = doc.attr(item, "category").context("Missing BOM category")?;
            edits.push(doc.append_inside(
                item,
                format!(r#"<Characteristics category="{category}">{text}</Characteristics>"#),
            ));
        }
    }
    ensure!(
        pending.is_empty(),
        "IPC missing BOM paths: {:?}",
        pending.keys()
    );
    Ok(edits)
}

#[test]
fn preserves_alternates_and_distinguishes_dnp_from_exclusions() -> Result<()> {
    let line = serde_json::json!({
        "path":"R", "designator":"R1", "dnp":true,
        "alternatives":[{"mpn":"ALT", "manufacturer":"A & B"}]
    });
    let xml = r#"<IPC-2581><LogisticHeader><Person/></LogisticHeader><Bom>
      <BomItem OEMDesignNumberRef="R_1"><RefDes name="R1_1" populate="false"/>
        <Characteristics><Textual textualCharacteristicName="Path" textualCharacteristicValue="R"/></Characteristics>
      </BomItem><BomItem category="DOCUMENT"><RefDes name="TP1" populate="false"/></BomItem>
      </Bom><Avl><AvlItem OEMDesignNumber="R_1"/></Avl></IPC-2581>"#;
    let lines = [serde_json::from_value(line.clone())?];
    let source = Doc::parse(xml)?;
    let output = source.apply(edits(&source, &lines)?)?;
    let doc = Doc::parse(&output)?;
    let entries: Vec<serde_json::Value> = doc
        .find_all("Textual")
        .into_iter()
        .filter(|&node| doc.attr(node, "definitionSource") == Some(DESIGN_BOM_SOURCE))
        .map(|node| serde_json::from_str(doc.attr(node, "textualCharacteristicValue").unwrap()))
        .collect::<serde_json::Result<_>>()?;
    assert_eq!(entries, [line, serde_json::Value::Null]);
    assert!(doc.find_all("AvlMpn").is_empty());
    for invalid in [xml.replace("R1", "R2"), xml.replace("false", "true")] {
        assert!(edits(&Doc::parse(&invalid)?, &lines).is_err());
    }
    Ok(())
}
