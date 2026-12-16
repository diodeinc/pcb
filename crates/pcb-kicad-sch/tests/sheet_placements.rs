use crate::common;

use std::collections::BTreeSet;

use common::kicad_builder::KicadBuilder;
use pcb_kicad_sch::{
    Label, LabelKind, LabelShape, NoConnect, Point, SchDocument, SchItem, SchPage, Sheet,
    analysis::{SchematicIssue, SchematicIssueKey, inspect_schematic},
    parse_kicad_sch_page, patch_page_source, plan_connectivity_repair,
    reconcile::{plan_reconciliation, plan_repairs},
    restore_sheet_placements, sync_sheet_placements, verify_connectivity_repair,
};
use serde_json::json;

fn sheets(document: &SchDocument) -> impl Iterator<Item = &Sheet> {
    document
        .pages
        .iter()
        .flat_map(|page| page.items.iter())
        .filter_map(|item| match item {
            SchItem::Sheet(sheet) => Some(sheet.as_ref()),
            _ => None,
        })
}

#[test]
fn deleted_source_sheet_restores_as_unplaced_and_reconciles_without_losing_child() {
    let netlist = common::compile_fixture("hierarchy", "root.zen");
    let baseline = plan_reconciliation(None, &netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    let root_index = baseline
        .pages
        .iter()
        .position(|page| {
            page.file_name.as_deref() == Some("root.kicad_sch")
                && page.items.iter().any(|i| matches!(i, SchItem::Sheet(_)))
        })
        .expect("fixture root has a child sheet");
    let original_sheet = baseline.pages[root_index]
        .items
        .iter()
        .find_map(|item| match item {
            SchItem::Sheet(sheet) => Some((**sheet).clone()),
            _ => None,
        })
        .unwrap();
    let mut project = json!({"unrelated":{"keep":true}, "diode":{"other":"value"}});
    assert!(sync_sheet_placements(&mut project, &baseline).unwrap());
    assert_eq!(project["unrelated"]["keep"], true);
    assert_eq!(project["diode"]["other"], "value");

    let source = SchDocument {
        pages: vec![baseline.pages[root_index].clone()],
        root_page_ids: vec![baseline.pages[root_index].id.clone()],
        ..Default::default()
    }
    .pages[0]
        .to_kicad_sch();
    let mut source_without_sheet = baseline.pages[root_index].clone();
    source_without_sheet
        .items
        .retain(|item| !matches!(item, SchItem::Sheet(sheet) if sheet.id == original_sheet.id));
    let patched = patch_page_source(&source, &source_without_sheet)
        .unwrap()
        .expect("sheet deletion changes source");
    let mut reopened_root = parse_kicad_sch_page(Some("root.kicad_sch"), &patched).unwrap();
    assert!(
        !reopened_root
            .items
            .iter()
            .any(|item| matches!(item, SchItem::Sheet(sheet) if sheet.id == original_sheet.id))
    );
    restore_sheet_placements(&mut reopened_root, &project).unwrap();
    let restored = reopened_root
        .items
        .iter()
        .find_map(|item| match item {
            SchItem::Sheet(sheet) if sheet.id == original_sheet.id => Some(sheet.as_ref()),
            _ => None,
        })
        .expect("metadata restores relationship");
    assert_eq!(restored.id, original_sheet.id);
    assert_eq!(restored.pins, original_sheet.pins);
    assert_eq!(restored.at, original_sheet.at);
    assert_eq!(restored.size, original_sheet.size);
    assert!(!restored.placed);

    let mut reopened = baseline.clone();
    reopened.pages[root_index] = reopened_root;
    assert_eq!(
        reopened.pages.len(),
        baseline.pages.len(),
        "child page is retained"
    );
    let inspection = inspect_schematic(&reopened, &netlist).unwrap();
    assert!(
        inspection
            .issues
            .iter()
            .any(|i| matches!(i.issue, SchematicIssue::MissingSheet { .. }))
    );
    assert!(
        !inspection
            .issues
            .iter()
            .any(|i| matches!(i.issue, SchematicIssue::MissingSymbol { .. })),
        "child symbols remain present: {:#?}",
        inspection.issues
    );

    let repaired = plan_reconciliation(Some(&reopened), &netlist, "root.kicad_sch")
        .unwrap()
        .apply(Some(&reopened))
        .unwrap();
    let repaired_sheet = sheets(&repaired)
        .find(|sheet| sheet.id == original_sheet.id)
        .unwrap();
    assert!(repaired_sheet.placed);
    assert_eq!(repaired_sheet.pins, original_sheet.pins);
    assert_eq!(repaired_sheet.at, original_sheet.at);
    assert_eq!(repaired_sheet.size, original_sheet.size);
    assert_eq!(
        repaired
            .pages
            .iter()
            .find(|p| p.id != baseline.pages[root_index].id),
        baseline
            .pages
            .iter()
            .find(|p| p.id != baseline.pages[root_index].id),
        "existing child content is preserved"
    );
    let second = plan_reconciliation(Some(&repaired), &netlist, "root.kicad_sch")
        .unwrap()
        .apply(Some(&repaired))
        .unwrap();
    assert_eq!(second, repaired, "second reconciliation is a no-op");
}

#[test]
fn restore_is_scoped_to_exact_parent_and_exact_sheet_uuid() {
    let mut builder = KicadBuilder::new();
    builder
        .sheet("shared.kicad_sch", &[])
        .sheet("shared.kicad_sch", &[])
        .add_root_page("other", "other.kicad_sch");
    let original = builder.build();
    let ids = sheets(&original).map(|s| s.id.clone()).collect::<Vec<_>>();
    let mut metadata = json!({});
    sync_sheet_placements(&mut metadata, &original).unwrap();
    let mut root = original.pages[0].clone();
    root.items
        .retain(|item| !matches!(item, SchItem::Sheet(sheet) if sheet.id == ids[0]));
    restore_sheet_placements(&mut root, &metadata).unwrap();
    assert!(
        root.items.iter().any(
            |item| matches!(item, SchItem::Sheet(sheet) if sheet.id == ids[0] && !sheet.placed)
        ),
        "missing UUID must restore even when another instance of the same child file exists"
    );
    assert_eq!(
        root.items
            .iter()
            .filter(|i| matches!(i, SchItem::Sheet(_)))
            .count(),
        2
    );

    let mut other = original.pages[1].clone();
    restore_sheet_placements(&mut other, &metadata).unwrap();
    assert!(
        !other
            .items
            .iter()
            .any(|item| matches!(item, SchItem::Sheet(_))),
        "relationship must not ghost into another parent"
    );
}

#[test]
fn sync_records_deliberate_relationship_removal() {
    let mut builder = KicadBuilder::new();
    builder.sheet("child.kicad_sch", &[]);
    let mut document = builder.build();
    let mut project = json!({"diode":{"other":17}, "outside":"preserved"});
    sync_sheet_placements(&mut project, &document).unwrap();
    document.pages[0]
        .items
        .retain(|item| !matches!(item, SchItem::Sheet(_)));
    assert!(sync_sheet_placements(&mut project, &document).unwrap());
    restore_sheet_placements(&mut document.pages[0], &project).unwrap();
    assert!(
        !document.pages[0]
            .items
            .iter()
            .any(|item| matches!(item, SchItem::Sheet(_))),
        "dissolved relationship must not resurrect"
    );
    assert_eq!(project["diode"]["other"], 17);
    assert_eq!(project["outside"], "preserved");
}

#[test]
fn invalid_metadata_and_escaping_paths_are_rejected() {
    let mut page = KicadBuilder::new().build().pages.remove(0);
    let malformed = json!({"diode":{"schematic_sheets":{"not":"an array"}}});
    assert!(
        restore_sheet_placements(&mut page, &malformed)
            .unwrap_err()
            .to_string()
            .contains("must be an array")
    );

    let mut builder = KicadBuilder::new();
    builder.sheet("../outside.kicad_sch", &[]);
    let mut project = json!({});
    sync_sheet_placements(&mut project, &builder.build()).unwrap();
    assert!(
        restore_sheet_placements(&mut page, &project)
            .unwrap_err()
            .to_string()
            .contains("escapes project directory")
    );
}

#[test]
fn legacy_parent_filenames_migrate_to_stable_ids() {
    let mut builder = KicadBuilder::new();
    builder.sheet("child.kicad_sch", &[]);
    let mut document = builder.build();
    let mut metadata = json!({});
    sync_sheet_placements(&mut metadata, &document).unwrap();
    metadata["diode"]["schematic_sheets"][0]
        .as_object_mut()
        .unwrap()
        .remove("parent_id");
    document.pages[0].items.clear();
    restore_sheet_placements(&mut document.pages[0], &metadata).unwrap();
    assert_eq!(sheets(&document).count(), 1);
    sync_sheet_placements(&mut metadata, &document).unwrap();
    assert_eq!(
        metadata["diode"]["schematic_sheets"][0]["parent_id"],
        document.pages[0].id
    );
    let mut unrelated = document.pages[0].clone();
    unrelated.id = "replacement-page-at-same-path".into();
    unrelated.items.clear();
    restore_sheet_placements(&mut unrelated, &metadata).unwrap();
    assert!(
        unrelated.items.is_empty(),
        "UUID takes precedence over a reused filename"
    );
}

#[test]
fn generated_sheet_pins_follow_the_module_interface() {
    let netlist = common::compile_fixture("hierarchy", "root.zen");
    let mut document = plan_reconciliation(None, &netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    // Emulate a module whose OUTPUT port was renamed to STALE in an earlier
    // version: the generated sheet has a STALE pin and child label instead.
    let sheet_id = pcb_kicad_sch::deterministic_uuid("zener:module-sheet:FILTER_A");
    let child_file = sheets(&document)
        .find(|sheet| sheet.id == sheet_id)
        .unwrap()
        .file_name()
        .to_string();
    for page in &mut document.pages {
        for item in &mut page.items {
            match item {
                SchItem::Sheet(sheet) if sheet.id == sheet_id => {
                    let pin = sheet.pins.iter_mut().find(|p| p.name == "OUTPUT").unwrap();
                    pin.name = "STALE".to_string();
                    pin.id =
                        pcb_kicad_sch::deterministic_uuid("zener:module-sheet-pin:FILTER_A:STALE");
                }
                SchItem::Label(label)
                    if label.id
                        == pcb_kicad_sch::deterministic_uuid(
                            "zener:module-parent-driver:FILTER_A:OUTPUT:MID",
                        ) =>
                {
                    label.id = pcb_kicad_sch::deterministic_uuid(
                        "zener:module-parent-driver:FILTER_A:STALE:MID",
                    );
                }
                SchItem::Label(label)
                    if page.file_name.as_deref() == Some(child_file.as_str())
                        && label.text == "OUTPUT" =>
                {
                    label.text = "STALE".to_string();
                }
                _ => {}
            }
        }
    }

    let repaired = plan_reconciliation(Some(&document), &netlist, "")
        .unwrap()
        .apply(Some(&document))
        .unwrap();
    let pins = sheets(&repaired)
        .find(|sheet| sheet.id == sheet_id)
        .unwrap()
        .pins
        .iter()
        .map(|pin| pin.name.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(pins, ["INPUT", "OUTPUT"].into());
    // The removed pin's parent label is not left stacked on a new pin.
    let parent = repaired
        .pages
        .iter()
        .find(|page| {
            page.items
                .iter()
                .any(|item| matches!(item, SchItem::Sheet(sheet) if sheet.id == sheet_id))
        })
        .unwrap();
    for pin in &sheets(&repaired)
        .find(|sheet| sheet.id == sheet_id)
        .unwrap()
        .pins
    {
        let labels = parent
            .items
            .iter()
            .filter(|item| matches!(item, SchItem::Label(label) if label.at == pin.at))
            .count();
        let no_connects = parent
            .items
            .iter()
            .filter(|item| matches!(item, SchItem::NoConnect(marker) if marker.at == pin.at))
            .count();
        if pin.name == "INPUT" {
            assert_eq!((labels, no_connects), (0, 1), "{}", pin.name);
        } else {
            assert_eq!((labels, no_connects), (1, 0), "{}", pin.name);
        }
    }
    assert!(
        !repaired
            .pages
            .iter()
            .flat_map(|page| &page.items)
            .any(|item| matches!(item, SchItem::Label(label) if label.text == "STALE"))
    );
    assert!(
        inspect_schematic(&repaired, &netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
}

#[test]
fn nets_bridged_by_sheet_pins_get_no_global_labels() {
    let netlist = common::compile_fixture("hierarchy", "root_with_parts.zen");
    let document = plan_reconciliation(None, &netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    let globals = document
        .pages
        .iter()
        .flat_map(|page| &page.items)
        .filter_map(|item| match item {
            SchItem::Label(label)
                if matches!(label.kind, pcb_kicad_sch::LabelKind::Global { .. }) =>
            {
                Some(label.text.as_str())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(globals.is_empty(), "{globals:?}");
    assert!(
        inspect_schematic(&document, &netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
}

#[test]
fn ports_already_joined_by_global_labels_get_no_sheet_pin() {
    let netlist = common::compile_fixture("hierarchy", "root.zen");
    let mut document = plan_reconciliation(None, &netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    // Join FILTER_A's OUTPUT (net MID) by global labels instead of its sheet
    // pin, as older pcb versions did: an equivalent organization to keep.
    let sheet_id = pcb_kicad_sch::deterministic_uuid("zener:module-sheet:FILTER_A");
    let child_file = sheets(&document)
        .find(|sheet| sheet.id == sheet_id)
        .unwrap()
        .file_name()
        .to_string();
    let mut pin_at = None;
    for page in &mut document.pages {
        for item in &mut page.items {
            if let SchItem::Sheet(sheet) = item
                && sheet.id == sheet_id
            {
                let index = sheet.pins.iter().position(|p| p.name == "OUTPUT").unwrap();
                pin_at = Some(sheet.pins.remove(index).at);
            }
        }
    }
    let global = pcb_kicad_sch::LabelKind::Global {
        shape: pcb_kicad_sch::LabelShape::Bidirectional,
    };
    for page in &mut document.pages {
        let is_child = page.file_name.as_deref() == Some(child_file.as_str());
        for item in &mut page.items {
            if let SchItem::Label(label) = item {
                if is_child && label.text == "OUTPUT" {
                    label.text = "MID".to_string();
                    label.kind = global;
                } else if !is_child
                    && pin_at.is_some_and(|at| {
                        (at.x - label.at.x).abs() < 1e-6 && (at.y - label.at.y).abs() < 1e-6
                    })
                {
                    label.kind = global;
                }
            }
        }
    }
    for page in &mut document.pages {
        if page.file_name.as_deref() == Some("root.kicad_sch") {
            for item in &mut page.items {
                if let SchItem::Label(label) = item
                    && label.text == "MID"
                {
                    label.kind = global;
                }
            }
        }
    }
    assert!(
        inspect_schematic(&document, &netlist)
            .unwrap()
            .analysis
            .is_equivalent(),
        "the global-label organization must start out equivalent"
    );

    let plan = plan_reconciliation(Some(&document), &netlist, "").unwrap();
    let repaired = plan.apply(Some(&document)).unwrap();
    let pins = sheets(&repaired)
        .find(|sheet| sheet.id == sheet_id)
        .unwrap()
        .pins
        .iter()
        .map(|pin| pin.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(pins, ["INPUT"]);
}

#[test]
fn a_port_added_on_a_connected_net_gets_its_own_child_label() {
    let netlist = common::compile_fixture("hierarchy", "root_with_alias.zen");
    let mut document = plan_reconciliation(None, &netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    // Emulate a schematic drawn before IN_MONITOR joined the module: the net
    // still crosses the sheet through IN, so it stays connected.
    let sheet_id = pcb_kicad_sch::deterministic_uuid("zener:module-sheet:MONITOR");
    let child_file = sheets(&document)
        .find(|sheet| sheet.id == sheet_id)
        .unwrap()
        .file_name()
        .to_string();
    let child_labels = |document: &SchDocument| {
        document
            .pages
            .iter()
            .filter(|page| page.file_name.as_deref() == Some(child_file.as_str()))
            .flat_map(|page| &page.items)
            .filter_map(|item| match item {
                SchItem::Label(label)
                    if matches!(label.kind, pcb_kicad_sch::LabelKind::Hierarchical { .. }) =>
                {
                    Some(label.text.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(child_labels(&document).contains(&"IN_MONITOR".to_string()));
    for page in &mut document.pages {
        let is_child = page.file_name.as_deref() == Some(child_file.as_str());
        page.items.retain(|item| {
            !(is_child && matches!(item, SchItem::Label(label) if label.text == "IN_MONITOR"))
        });
        for item in &mut page.items {
            if let SchItem::Sheet(sheet) = item
                && sheet.id == sheet_id
            {
                sheet.pins.retain(|pin| pin.name != "IN_MONITOR");
            }
        }
    }

    let repaired = plan_reconciliation(Some(&document), &netlist, "")
        .unwrap()
        .apply(Some(&document))
        .unwrap();
    assert!(
        sheets(&repaired)
            .find(|sheet| sheet.id == sheet_id)
            .unwrap()
            .pins
            .iter()
            .any(|pin| pin.name == "IN_MONITOR")
    );
    let labels = child_labels(&repaired);
    assert!(labels.contains(&"IN_MONITOR".to_string()), "{labels:?}");
    assert!(
        inspect_schematic(&repaired, &netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
}

#[test]
fn interface_ports_on_an_alias_bus_sheet_pin_get_no_scalar_pins() {
    let netlist = common::compile_fixture("hierarchy", "root_with_bus.zen");
    let mut document = plan_reconciliation(None, &netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    // Redraw CHILD's UART interface (ports UART.TX, UART.RX on nets UART_TX,
    // UART_RX) as one {UART} bus sheet pin, as designers draw interfaces.
    let sheet_id = pcb_kicad_sch::deterministic_uuid("zener:module-sheet:CHILD");
    let child_file = sheets(&document)
        .find(|sheet| sheet.id == sheet_id)
        .unwrap()
        .file_name()
        .to_string();
    document.bus_aliases.insert(
        "UART".to_string(),
        vec!["UART_RX".to_string(), "UART_TX".to_string()],
    );
    for page in &mut document.pages {
        let is_child = page.file_name.as_deref() == Some(child_file.as_str());
        let mut removed_pins = Vec::new();
        for item in &mut page.items {
            match item {
                SchItem::Sheet(sheet) if sheet.id == sheet_id => {
                    let at = sheet.at.unwrap();
                    removed_pins = sheet.pins.iter().map(|pin| pin.at).collect();
                    let mut pin = sheet.pins[0].clone();
                    pin.name = "{UART}".to_string();
                    pin.id = pcb_kicad_sch::deterministic_uuid("test:uart-bus-pin");
                    pin.at = pcb_kicad_sch::Point::new(at.x, at.y + 5.08);
                    sheet.pins = vec![pin];
                }
                SchItem::Label(label) if is_child => {
                    label.kind = pcb_kicad_sch::LabelKind::Local;
                    label.text = label.text.replace('.', "_");
                }
                _ => {}
            }
        }
        page.items.retain(
            |item| !matches!(item, SchItem::Label(label) if removed_pins.contains(&label.at)),
        );
        if is_child {
            let mut bus = pcb_kicad_sch::Label::new(
                pcb_kicad_sch::deterministic_uuid("test:uart-bus-label"),
                "{UART}",
                pcb_kicad_sch::Point::new(50.8, 50.8),
            );
            bus.kind = pcb_kicad_sch::LabelKind::Hierarchical {
                shape: pcb_kicad_sch::LabelShape::Bidirectional,
            };
            page.items.push(SchItem::Label(bus));
        }
    }
    assert!(
        inspect_schematic(&document, &netlist)
            .unwrap()
            .analysis
            .is_equivalent(),
        "the bus organization must start out equivalent"
    );

    let repaired = plan_reconciliation(Some(&document), &netlist, "")
        .unwrap()
        .apply(Some(&document))
        .unwrap();
    let pins = sheets(&repaired)
        .find(|sheet| sheet.id == sheet_id)
        .unwrap()
        .pins
        .iter()
        .map(|pin| pin.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(pins, ["{UART}"]);
    assert!(
        inspect_schematic(&repaired, &netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
}

fn root_page(doc: &SchDocument) -> &SchPage {
    doc.pages
        .iter()
        .find(|page| page.file_name.as_deref() == Some("root.kicad_sch"))
        .expect("fixture has root.kicad_sch")
}

fn sheet_pin_attachments<'a>(
    doc: &'a SchDocument,
    sheet_id: &str,
    pin_name: &str,
) -> (Point, Vec<&'a Label>, usize) {
    let pin_at = sheets(doc)
        .find(|sheet| sheet.id == sheet_id)
        .expect("sheet exists")
        .pins
        .iter()
        .find(|pin| pin.name == pin_name)
        .unwrap_or_else(|| panic!("sheet pin '{pin_name}' exists"))
        .at;
    let root = root_page(doc);
    let labels = root
        .items
        .iter()
        .filter_map(|item| match item {
            SchItem::Label(label) if label.at == pin_at => Some(label),
            _ => None,
        })
        .collect();
    let no_connects = root
        .items
        .iter()
        .filter(|item| matches!(item, SchItem::NoConnect(nc) if nc.at == pin_at))
        .count();
    (pin_at, labels, no_connects)
}

#[test]
fn internal_only_sheet_pins_get_no_connect_markers_instead_of_dangling_labels() {
    let internal_netlist = common::compile_fixture("hierarchy", "root_with_internal_net.zen");
    let sheet_id = pcb_kicad_sch::deterministic_uuid("zener:module-sheet:CHILD");

    let fresh = plan_reconciliation(None, &internal_netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    let (_, internal_labels, internal_ncs) = sheet_pin_attachments(&fresh, &sheet_id, "INTERNAL");
    assert!(internal_labels.is_empty());
    assert_eq!(internal_ncs, 1);

    let (_, ext_labels, ext_ncs) = sheet_pin_attachments(&fresh, &sheet_id, "EXTERNAL");
    assert_eq!(ext_labels.len(), 1);
    assert_eq!(ext_labels[0].kind, LabelKind::Local);
    assert_eq!(ext_labels[0].text, "EXT_SIG");
    assert_eq!(ext_ncs, 0);

    assert!(
        inspect_schematic(&fresh, &internal_netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
    assert!(
        plan_reconciliation(Some(&fresh), &internal_netlist, "")
            .unwrap()
            .is_empty(),
        "second apply must be a no-op"
    );

    // When INTERNAL is also connected on the root page, both pins get local drivers.
    let connected_netlist =
        common::compile_fixture("hierarchy", "root_with_internal_net_connected.zen");
    let connected = plan_reconciliation(None, &connected_netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    for (pin_name, expected_net) in [("INTERNAL", "CHILD_INT"), ("EXTERNAL", "EXT_SIG")] {
        let (_, labels, ncs) = sheet_pin_attachments(&connected, &sheet_id, pin_name);
        assert_eq!(labels.len(), 1, "{pin_name}");
        assert_eq!(labels[0].kind, LabelKind::Local, "{pin_name}");
        assert_eq!(labels[0].text, expected_net, "{pin_name}");
        assert_eq!(ncs, 0, "{pin_name}");
    }
}

#[test]
fn adding_missing_internal_only_sheet_pin_places_no_connect() {
    let internal_netlist = common::compile_fixture("hierarchy", "root_with_internal_net.zen");
    let sheet_id = pcb_kicad_sch::deterministic_uuid("zener:module-sheet:CHILD");
    let fresh = plan_reconciliation(None, &internal_netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    let (internal_at, _, _) = sheet_pin_attachments(&fresh, &sheet_id, "INTERNAL");

    let mut missing_pin = fresh.clone();
    let root = missing_pin
        .pages
        .iter_mut()
        .find(|page| page.file_name.as_deref() == Some("root.kicad_sch"))
        .unwrap();
    for item in &mut root.items {
        if let SchItem::Sheet(sheet) = item
            && sheet.id == sheet_id
        {
            sheet.pins.retain(|pin| pin.name != "INTERNAL");
        }
    }
    root.items
        .retain(|item| !matches!(item, SchItem::NoConnect(nc) if nc.at == internal_at));

    let added = plan_reconciliation(Some(&missing_pin), &internal_netlist, "")
        .unwrap()
        .apply(Some(&missing_pin))
        .unwrap();
    let (_, labels, ncs) = sheet_pin_attachments(&added, &sheet_id, "INTERNAL");
    assert!(labels.is_empty());
    assert_eq!(ncs, 1);
    assert!(
        inspect_schematic(&added, &internal_netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
}

#[test]
fn reconnecting_internal_only_sheet_pin_clears_no_connect_and_bridges_locally() {
    let internal_netlist = common::compile_fixture("hierarchy", "root_with_internal_net.zen");
    let connected_netlist =
        common::compile_fixture("hierarchy", "root_with_internal_net_connected.zen");
    let sheet_id = pcb_kicad_sch::deterministic_uuid("zener:module-sheet:CHILD");

    let fresh = plan_reconciliation(None, &internal_netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    let reconnected = plan_reconciliation(Some(&fresh), &connected_netlist, "")
        .unwrap()
        .apply(Some(&fresh))
        .unwrap();

    let (_, labels, ncs) = sheet_pin_attachments(&reconnected, &sheet_id, "INTERNAL");
    assert_eq!(ncs, 0, "reconnected sheet pin must drop stale no_connect");
    assert_eq!(labels.len(), 1);
    assert_eq!(labels[0].kind, LabelKind::Local);
    assert_eq!(labels[0].text, "CHILD_INT");
    assert!(
        !reconnected.pages.iter().any(|page| {
            page.items.iter().any(|item| {
                matches!(
                    item,
                    SchItem::Label(label) if matches!(label.kind, LabelKind::Global { .. })
                )
            })
        }),
        "reconnection should bridge through the sheet pin rather than global labels"
    );
    assert!(
        inspect_schematic(&reconnected, &connected_netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
    assert!(
        plan_reconciliation(Some(&reconnected), &connected_netlist, "")
            .unwrap()
            .is_empty(),
        "second apply after reconnection must be a no-op"
    );

    // Reconnection also works when the user renamed the sheet pin and child
    // hierarchical label while keeping the generated pin UUID and no_connect.
    let mut renamed = fresh.clone();
    for page in &mut renamed.pages {
        for item in &mut page.items {
            match item {
                SchItem::Sheet(sheet) if sheet.id == sheet_id => {
                    sheet
                        .pins
                        .iter_mut()
                        .find(|pin| pin.name == "INTERNAL")
                        .unwrap()
                        .name = "MY_INTERNAL".to_string();
                }
                SchItem::Label(label)
                    if matches!(label.kind, LabelKind::Hierarchical { .. })
                        && label.text == "INTERNAL" =>
                {
                    label.text = "MY_INTERNAL".to_string();
                }
                _ => {}
            }
        }
    }
    let renamed_reconnected = plan_reconciliation(Some(&renamed), &connected_netlist, "")
        .unwrap()
        .apply(Some(&renamed))
        .unwrap();
    let (_, renamed_labels, renamed_ncs) =
        sheet_pin_attachments(&renamed_reconnected, &sheet_id, "MY_INTERNAL");
    assert_eq!(renamed_ncs, 0);
    assert_eq!(renamed_labels.len(), 1);
    assert_eq!(renamed_labels[0].kind, LabelKind::Local);
    assert_eq!(renamed_labels[0].text, "CHILD_INT");
    assert!(
        inspect_schematic(&renamed_reconnected, &connected_netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
}

#[test]
fn equivalent_global_wiring_preserves_intentional_sheet_pin_no_connect() {
    let connected_netlist =
        common::compile_fixture("hierarchy", "root_with_internal_net_connected.zen");
    let sheet_id = pcb_kicad_sch::deterministic_uuid("zener:module-sheet:CHILD");

    let mut document = plan_reconciliation(None, &connected_netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    let (pin_at, _, _) = sheet_pin_attachments(&document, &sheet_id, "INTERNAL");

    // Replace the sheet-pin local label with an intentional no_connect marker
    // and bridge child <-> root with global labels instead.
    let root = document
        .pages
        .iter_mut()
        .find(|page| page.file_name.as_deref() == Some("root.kicad_sch"))
        .unwrap();
    root.items
        .retain(|item| !matches!(item, SchItem::Label(label) if label.at == pin_at));
    root.items.push(SchItem::NoConnect(NoConnect {
        id: "user-intentional-sheet-pin-nc".to_string(),
        at: pin_at,
        unsupported: Vec::new(),
    }));
    for item in &mut root.items {
        if let SchItem::Label(label) = item
            && label.text == "CHILD_INT"
        {
            label.kind = LabelKind::Global {
                shape: LabelShape::Bidirectional,
            };
        }
    }
    let child = document
        .pages
        .iter_mut()
        .find(|page| page.file_name.as_deref() == Some("CHILD.kicad_sch"))
        .unwrap();
    let child_anchor = child
        .items
        .iter()
        .find_map(|item| match item {
            SchItem::Label(label)
                if matches!(label.kind, LabelKind::Hierarchical { .. })
                    && label.text == "INTERNAL" =>
            {
                Some(label.at)
            }
            _ => None,
        })
        .unwrap();
    let mut global = Label::new("user-child-global-internal", "CHILD_INT", child_anchor);
    global.kind = LabelKind::Global {
        shape: LabelShape::Bidirectional,
    };
    child.items.push(SchItem::Label(global));

    assert!(
        inspect_schematic(&document, &connected_netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
    assert!(
        plan_reconciliation(Some(&document), &connected_netlist, "")
            .unwrap()
            .is_empty(),
        "an already equivalent schematic must not be modified"
    );
}

#[test]
fn scoped_missing_port_repair_preserves_unselected_component_pin_no_connect() {
    let netlist = common::compile_fixture("hierarchy", "internal_net_child.zen");
    let mut document = plan_reconciliation(None, &netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();

    // Remove the root hierarchical label for INTERNAL (creating MissingPort)
    // and attach an UnexpectedNoConnect to the same component pin.
    let root = &mut document.pages[0];
    let pin_at = root
        .items
        .iter()
        .find_map(|item| match item {
            SchItem::Label(label)
                if matches!(label.kind, LabelKind::Hierarchical { .. })
                    && label.text == "INTERNAL" =>
            {
                Some(label.at)
            }
            _ => None,
        })
        .unwrap();
    root.items.retain(|item| {
        !matches!(
            item,
            SchItem::Label(label)
                if matches!(label.kind, LabelKind::Hierarchical { .. })
                    && label.text == "INTERNAL"
        )
    });
    let marker_id = "unselected-component-pin-nc".to_string();
    root.items.push(SchItem::NoConnect(NoConnect {
        id: marker_id.clone(),
        at: pin_at,
        unsupported: Vec::new(),
    }));

    let inspection = inspect_schematic(&document, &netlist).unwrap();
    let missing_port_key = inspection
        .issues
        .iter()
        .find(|issue| matches!(issue.issue, SchematicIssue::MissingPort { .. }))
        .expect("MissingPort is reported")
        .key
        .clone();
    assert!(
        inspection.issues.iter().any(|issue| {
            matches!(
                &issue.key,
                SchematicIssueKey::UnexpectedNoConnect { id, .. } if id == &marker_id
            )
        }),
        "UnexpectedNoConnect should also be present"
    );

    let selected = BTreeSet::from([missing_port_key]);
    let intent = plan_connectivity_repair(
        &document,
        &netlist,
        &inspection,
        &selected,
        &BTreeSet::new(),
    )
    .unwrap();
    let repaired = plan_repairs(&document, &netlist, &inspection, selected)
        .unwrap()
        .apply(Some(&document))
        .unwrap();
    verify_connectivity_repair(&document, &inspection, &netlist, &intent, &repaired)
        .expect("scoped MissingPort repair must stay within intent");
    assert!(
        repaired.pages[0]
            .items
            .iter()
            .any(|item| matches!(item, SchItem::NoConnect(nc) if nc.id == marker_id)),
        "unselected component-pin no_connect marker must be preserved"
    );
}

#[test]
fn deleting_a_module_prunes_its_orphaned_sheet_pin_no_connect() {
    let mut netlist = common::compile_fixture("hierarchy", "root_with_internal_net.zen");
    let sheet_id = pcb_kicad_sch::deterministic_uuid("zener:module-sheet:CHILD");
    let fresh = plan_reconciliation(None, &netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    let (internal_at, _, internal_ncs) = sheet_pin_attachments(&fresh, &sheet_id, "INTERNAL");
    assert_eq!(internal_ncs, 1);

    let removed = netlist
        .instances
        .keys()
        .filter(|reference| reference.instance_path.first().map(String::as_str) == Some("CHILD"))
        .cloned()
        .collect::<Vec<_>>();
    netlist
        .instances
        .retain(|reference, _| !removed.contains(reference));
    for instance in netlist.instances.values_mut() {
        instance
            .children
            .retain(|_, reference| !removed.contains(reference));
    }
    for net in netlist.nets.values_mut() {
        net.ports.retain(|reference| !removed.contains(reference));
    }

    let pruned = plan_reconciliation(Some(&fresh), &netlist, "")
        .unwrap()
        .apply(Some(&fresh))
        .unwrap();
    assert!(sheets(&pruned).next().is_none());
    assert!(
        !root_page(&pruned)
            .items
            .iter()
            .any(|item| matches!(item, SchItem::NoConnect(nc) if nc.at == internal_at)),
        "deleting a module must prune orphaned sheet-pin no_connect markers"
    );
    assert!(
        inspect_schematic(&pruned, &netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
}

#[test]
fn removing_an_obsolete_sheet_pin_also_removes_its_dangling_no_connect() {
    let netlist = common::compile_fixture("hierarchy", "root_with_internal_net.zen");
    let mut document = plan_reconciliation(None, &netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    let sheet_id = pcb_kicad_sch::deterministic_uuid("zener:module-sheet:CHILD");
    let mut stale_at = None;
    for page in &mut document.pages {
        for item in &mut page.items {
            if let SchItem::Sheet(sheet) = item
                && sheet.id == sheet_id
            {
                let pin = sheet
                    .pins
                    .iter_mut()
                    .find(|pin| pin.name == "INTERNAL")
                    .unwrap();
                stale_at = Some(pin.at);
                pin.name = "STALE".to_string();
                pin.id = pcb_kicad_sch::deterministic_uuid("zener:module-sheet-pin:CHILD:STALE");
            }
        }
    }
    let stale_at = stale_at.unwrap();

    let repaired = plan_reconciliation(Some(&document), &netlist, "")
        .unwrap()
        .apply(Some(&document))
        .unwrap();
    let root = repaired
        .pages
        .iter()
        .find(|page| page.file_name.as_deref() == Some("root.kicad_sch"))
        .unwrap();
    assert!(
        !root
            .items
            .iter()
            .any(|item| matches!(item, SchItem::NoConnect(nc) if nc.at == stale_at)),
        "no_connect left behind by a removed sheet pin must be pruned"
    );
    let internal_at = sheets(&repaired)
        .find(|sheet| sheet.id == sheet_id)
        .unwrap()
        .pins
        .iter()
        .find(|pin| pin.name == "INTERNAL")
        .unwrap()
        .at;
    assert!(
        root.items
            .iter()
            .any(|item| matches!(item, SchItem::NoConnect(nc) if nc.at == internal_at))
    );
    assert!(
        inspect_schematic(&repaired, &netlist)
            .unwrap()
            .analysis
            .is_equivalent()
    );
}

#[test]
#[ignore = "requires KiCad 10 CLI"]
fn internal_only_sheet_pins_pass_kicad_10_erc_without_dangling_labels() {
    let internal_netlist = common::compile_fixture("hierarchy", "root_with_internal_net.zen");
    let connected_netlist =
        common::compile_fixture("hierarchy", "root_with_internal_net_connected.zen");
    let fresh = plan_reconciliation(None, &internal_netlist, "root.kicad_sch")
        .unwrap()
        .apply(None)
        .unwrap();
    let reconnected = plan_reconciliation(Some(&fresh), &connected_netlist, "")
        .unwrap()
        .apply(Some(&fresh))
        .unwrap();

    for (label, doc) in [("fresh", &fresh), ("reconnected", &reconnected)] {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("root.kicad_pro"), "{}\n").unwrap();
        for page in &doc.pages {
            let path = directory.path().join(page.file_name.as_deref().unwrap());
            std::fs::write(path, page.to_kicad_sch()).unwrap();
        }
        let report = directory.path().join("erc.json");
        let output = std::process::Command::new("kicad-cli")
            .args(["sch", "erc", "--severity-all", "--format", "json", "-o"])
            .arg(&report)
            .arg(directory.path().join("root.kicad_sch"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
        let forbidden: Vec<_> = json["sheets"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|sheet| sheet["violations"].as_array().unwrap())
            .filter(|violation| {
                matches!(
                    violation["type"].as_str(),
                    Some(
                        "label_dangling"
                            | "pin_not_connected"
                            | "no_connect_connected"
                            | "no_connect_dangling"
                            | "hier_label_mismatch"
                            | "unconnected_wire_endpoint"
                    )
                )
            })
            .collect();
        assert!(
            forbidden.is_empty(),
            "{label}: unexpected ERC violations: {forbidden:#?}"
        );
    }
}
