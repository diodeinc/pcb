use anyhow::{Context, Result, ensure};
use pcb_ipc2581_tools::accessors::DESIGN_BOM_SOURCE;
use pcb_ipc2581_tools::ipc2581::{
    XmlWriter,
    edit::{Doc, Edit},
};
use pcb_sch::bom::UngroupedBomEntry;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Attach the same design lines used by `pcb quote`. KiCad's AVL can contain
/// layout selections even when the design intentionally leaves the MPN open.
pub(super) fn edits(
    doc: &Doc,
    lines: Option<&[UngroupedBomEntry]>,
    board: &Path,
) -> Result<Vec<Edit>> {
    let mut pending: HashMap<_, _> = lines
        .unwrap_or_default()
        .iter()
        .map(|l| (l.path.as_str(), l))
        .collect();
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
        let mut field = |key: &str, value: &str| {
            text.empty_element(
                "Textual",
                &[
                    ("definitionSource", DESIGN_BOM_SOURCE),
                    ("textualCharacteristicName", key),
                    ("textualCharacteristicValue", value),
                ],
            );
        };
        // Native RefDes and Value fields describe placement, not approved sourcing.
        if lines.is_none() {
            field("LayoutOnly", "true");
        }
        for node in doc
            .children(item)
            .into_iter()
            .filter(|&n| doc.name(n) == "RefDes")
        {
            let name = doc.attr(node, "name").context("Missing IPC designator")?;
            ensure!(seen.insert(name), "Duplicate IPC designator {name}");
            if lines.is_none() {
                continue;
            }
            // null excludes non-BOM footprints on a schematic-backed board.
            let line = path.and_then(|p| pending.remove(p));
            field(
                &format!("DesignEntry:{name}"),
                &serde_json::to_string(&line)?,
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
                "Reference mismatch at {}: layout {name}, schematic {}. Run `pcb layout '{}'` and review the changes before releasing.",
                line.path,
                line.designator,
                board.display().to_string().replace('\'', "'\\''")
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
    let board = Path::new("Test Board.zen");
    let output = source.apply(edits(&source, Some(&lines), board)?)?;
    let doc = Doc::parse(&output)?;
    let entries: Vec<serde_json::Value> = doc
        .find_all("Textual")
        .into_iter()
        .filter(|&node| doc.attr(node, "definitionSource") == Some(DESIGN_BOM_SOURCE))
        .map(|node| serde_json::from_str(doc.attr(node, "textualCharacteristicValue").unwrap()))
        .collect::<serde_json::Result<_>>()?;
    assert_eq!(entries, [line, serde_json::Value::Null]);
    assert!(doc.find_all("AvlMpn").is_empty());
    let stale = xml.replace("R1", "R2");
    let error = edits(&Doc::parse(&stale)?, Some(&lines), board)
        .unwrap_err()
        .to_string();
    assert!(error.contains("at R: layout R2_1, schematic R1"));
    assert!(error.contains("pcb layout 'Test Board.zen'"));
    let populated = xml.replace("false", "true");
    assert!(edits(&Doc::parse(&populated)?, Some(&lines), board).is_err());
    Ok(())
}

#[test]
fn layout_only_is_not_an_explicitly_empty_bom() -> Result<()> {
    let doc = Doc::parse(
        r#"<Bom><BomItem category="ELECTRICAL"><RefDes name="R1" populate="true"/></BomItem></Bom>"#,
    )?;
    let board = Path::new("board.zen");
    let layout = doc.apply(edits(&doc, None, board)?)?;
    assert!(layout.contains("LayoutOnly"));
    assert!(!layout.contains("DesignEntry"));
    let excluded = doc.apply(edits(&doc, Some(&[]), board)?)?;
    assert!(!excluded.contains("LayoutOnly"));
    assert!(excluded.contains(r#"textualCharacteristicValue="null""#));
    Ok(())
}
