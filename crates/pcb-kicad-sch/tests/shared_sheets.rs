//! One schematic file placed for several instances of a linked module.

use crate::common;

use std::collections::BTreeSet;

use pcb_kicad_sch::{
    SchDocument, SchItem, SchPage, SymbolSlotKey,
    analysis::{SchematicIssueKey, inspect_schematic},
    reconcile::{plan_reconciliation, plan_repairs, plan_repairs_on_page},
};

const CHANNELS: [&str; 4] = ["CH_A", "CH_B", "CH_C", "CH_D"];

fn reconcile(document: Option<&SchDocument>, netlist: &pcb_sch::Schematic) -> SchDocument {
    plan_reconciliation(document, netlist, "Channels.kicad_sch")
        .unwrap()
        .apply(document)
        .unwrap()
}

fn page<'a>(document: &'a SchDocument, file_name: &str) -> &'a SchPage {
    document
        .pages
        .iter()
        .find(|page| page.file_name.as_deref() == Some(file_name))
        .unwrap_or_else(|| panic!("no page {file_name}"))
}

fn managed(page: &SchPage) -> impl Iterator<Item = &pcb_kicad_sch::Symbol> {
    page.items.iter().filter_map(|item| match item {
        SchItem::Symbol(symbol) if symbol.field_value("Path").is_some() => Some(symbol),
        _ => None,
    })
}

fn sheets(document: &SchDocument) -> Vec<(String, Option<String>)> {
    page(document, "Channels.kicad_sch")
        .items
        .iter()
        .filter_map(|item| match item {
            SchItem::Sheet(sheet) => Some((
                sheet.file_name().to_string(),
                sheet.module_path().map(str::to_string),
            )),
            _ => None,
        })
        .collect()
}

fn shared_fixture() -> (pcb_sch::Schematic, SchDocument) {
    let netlist = common::compile_fixture("hierarchy", "channels.zen");
    let generated = reconcile(None, &netlist);
    (netlist, common::share_channels(&generated))
}

fn references(page: &SchPage, relative: &str) -> Vec<String> {
    managed(page)
        .find(|symbol| symbol.field_value("Path") == Some(relative))
        .unwrap()
        .instances
        .iter()
        .map(|entry| entry.reference.clone().unwrap())
        .collect()
}

#[test]
fn a_shared_page_matches_every_module_instance() {
    let (netlist, shared) = shared_fixture();

    let inspection = inspect_schematic(&shared, &netlist).unwrap();

    assert!(
        inspection.analysis.is_equivalent(),
        "{:?}",
        inspection.analysis.issues()
    );
    assert_eq!(inspection.analysis.components.len(), 8);
}

#[test]
fn apply_keeps_an_equivalent_shared_page_unchanged() {
    let (netlist, shared) = shared_fixture();

    let plan = plan_reconciliation(Some(&shared), &netlist, "Channels.kicad_sch").unwrap();

    assert!(plan.is_empty(), "{:#?}", plan.edits());
}

#[test]
fn diverged_instances_move_to_their_own_page_and_return_when_they_match() {
    let (netlist, shared) = shared_fixture();
    // CH_C and CH_D change R1: an even split, which the unchanged pair wins.
    let diverged_netlist = common::compile_fixture("hierarchy", "channels_diverged.zen");

    let diverged = reconcile(Some(&shared), &diverged_netlist);

    assert_eq!(
        sheets(&diverged),
        [
            ("CH_A.kicad_sch", "CH_A"),
            ("CH_A.kicad_sch", "CH_B"),
            ("CH_A_CH_C.kicad_sch", "CH_C"),
            ("CH_A_CH_C.kicad_sch", "CH_D"),
        ]
        .map(|(file, path)| (file.to_string(), Some(path.to_string())))
    );
    let shared_page = page(&diverged, "CH_A.kicad_sch");
    let split_page = page(&diverged, "CH_A_CH_C.kicad_sch");
    // The shared page keeps its identity; each page lists only its own instances.
    assert_eq!(shared_page.id, page(&shared, "CH_A.kicad_sch").id);
    // The unchanged pair keeps the shared page and their own references.
    let mut split_references = references(shared_page, "R1.R");
    assert_eq!(split_references.len(), 2);
    split_references.extend(references(split_page, "R1.R"));
    split_references.sort();
    let mut shared_references = references(page(&shared, "CH_A.kicad_sch"), "R1.R");
    shared_references.sort();
    assert_eq!(split_references, shared_references);
    assert_eq!(
        managed(split_page)
            .find(|symbol| symbol.field_value("Path") == Some("R1.R"))
            .unwrap()
            .field_value("Value"),
        Some("2k")
    );
    assert!(
        inspect_schematic(&diverged, &diverged_netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
    assert!(
        plan_reconciliation(Some(&diverged), &diverged_netlist, "Channels.kicad_sch")
            .unwrap()
            .is_empty()
    );

    let restored = reconcile(Some(&diverged), &netlist);

    assert_eq!(restored, shared);
}

#[test]
fn a_component_added_to_the_module_is_drawn_once_on_the_shared_page() {
    let (_, shared) = shared_fixture();
    let filtered_netlist = common::compile_fixture("hierarchy", "channels_filtered.zen");

    let filtered = reconcile(Some(&shared), &filtered_netlist);

    assert_eq!(
        sheets(&filtered),
        CHANNELS.map(|module| ("CH_A.kicad_sch".to_string(), Some(module.to_string())))
    );
    assert_eq!(filtered.pages.len(), shared.pages.len());
    let capacitor = managed(page(&filtered, "CH_A.kicad_sch"))
        .find(|symbol| symbol.field_value("Path") == Some("C1.C"))
        .expect("the new capacitor is on the shared page");
    assert_eq!(
        capacitor.id,
        SymbolSlotKey::new("C1.C", 1).unwrap().symbol_id()
    );
    assert_eq!(
        references(page(&filtered, "CH_A.kicad_sch"), "C1.C").len(),
        CHANNELS.len()
    );
    assert!(
        inspect_schematic(&filtered, &filtered_netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
}

#[test]
fn repairing_a_break_on_the_shared_page_repairs_every_instance_in_place() {
    let (netlist, mut shared) = shared_fixture();
    let shared_page = shared
        .pages
        .iter_mut()
        .find(|page| page.file_name.as_deref() == Some("CH_A.kicad_sch"))
        .unwrap();
    let label = shared_page
        .items
        .iter()
        .position(|item| matches!(item, SchItem::Label(label) if label.text == "MID"))
        .unwrap();
    shared_page.items.remove(label);

    let inspection = inspect_schematic(&shared, &netlist).unwrap();
    let selected = inspection
        .issues
        .iter()
        .map(|issue| issue.key.clone())
        .collect::<BTreeSet<_>>();
    // One break on the shared page disconnects each instance's own net.
    assert_eq!(
        selected,
        CHANNELS
            .map(|module| SchematicIssueKey::DisconnectedNet(format!("{module}.MID")))
            .into()
    );

    let repaired = plan_repairs(&shared, &netlist, &inspection, selected)
        .unwrap()
        .apply(Some(&shared))
        .unwrap();

    assert_eq!(repaired.pages.len(), shared.pages.len());
    assert_eq!(
        sheets(&repaired),
        CHANNELS.map(|module| ("CH_A.kicad_sch".to_string(), Some(module.to_string())))
    );
    assert!(
        inspect_schematic(&repaired, &netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
}

fn shared_page_mut(document: &mut SchDocument) -> &mut SchPage {
    document
        .pages
        .iter_mut()
        .find(|page| page.file_name.as_deref() == Some("CH_A.kicad_sch"))
        .unwrap()
}

#[test]
fn a_symbol_placed_on_a_shared_page_goes_to_its_own_instance() {
    let (netlist, mut shared) = shared_fixture();
    let shared_page = shared_page_mut(&mut shared);
    let page_id = shared_page.id.clone();
    shared_page.items.retain(
        |item| !matches!(item, SchItem::Symbol(symbol) if symbol.field_value("Path") == Some("R2.R")),
    );
    let inspection = inspect_schematic(&shared, &netlist).unwrap();
    let missing = SchematicIssueKey::MissingSymbol(SymbolSlotKey::new("CH_B.R2.R", 1).unwrap());

    let repaired = plan_repairs_on_page(
        &shared,
        &netlist,
        &inspection,
        BTreeSet::from([missing]),
        &page_id,
    )
    .unwrap()
    .apply(Some(&shared))
    .unwrap();

    // Only CH_B has its R2 now, so CH_B alone leaves the shared page.
    assert_eq!(
        sheets(&repaired),
        [
            ("CH_A.kicad_sch", "CH_A"),
            ("CH_A_CH_B.kicad_sch", "CH_B"),
            ("CH_A.kicad_sch", "CH_C"),
            ("CH_A.kicad_sch", "CH_D"),
        ]
        .map(|(file, path)| (file.to_string(), Some(path.to_string())))
    );
    let paths = |page: &SchPage| {
        managed(page)
            .map(|symbol| symbol.field_value("Path").unwrap().to_string())
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(
        paths(page(&repaired, "CH_A_CH_B.kicad_sch")),
        BTreeSet::from(["R1.R".to_string(), "R2.R".to_string()])
    );
    assert_eq!(
        paths(page(&repaired, "CH_A.kicad_sch")),
        BTreeSet::from(["R1.R".to_string()])
    );
}

#[test]
fn a_mismatched_symbol_uuid_on_a_shared_page_repairs_by_selection() {
    let (netlist, mut shared) = shared_fixture();
    for item in &mut shared_page_mut(&mut shared).items {
        if let SchItem::Symbol(symbol) = item
            && symbol.field_value("Path") == Some("R1.R")
        {
            symbol.id = "11111111-2222-3333-4444-555555555555".to_string();
        }
    }
    let inspection = inspect_schematic(&shared, &netlist).unwrap();
    let selected = inspection
        .issues
        .iter()
        .map(|issue| issue.key.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(selected.len(), CHANNELS.len());
    assert!(
        selected
            .iter()
            .all(|key| matches!(key, SchematicIssueKey::MismatchedSymbolId { .. }))
    );

    let repaired = plan_repairs(&shared, &netlist, &inspection, selected)
        .unwrap()
        .apply(Some(&shared))
        .unwrap();

    let expected = shared_fixture().1;
    assert_eq!(repaired, expected);
}
