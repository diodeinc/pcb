use crate::common;

use pcb_kicad_sch::collections::{BTreeMap, BTreeSet};
use std::process::Command;
use std::sync::Arc;

use common::kicad_builder::{KicadBuilder, TestPin};
use pcb_kicad_sch::{
    SchDocument, SchItem, Symbol, SymbolDefinition,
    analysis::{SchematicIssue, inspect_schematic},
    connectivity::ConnectivityGraph,
    patch_page_source,
    reconcile::{plan_reconciliation, plan_repairs},
};
use pcb_sch::{AttributeValue, Schematic};
use pcb_sexpr::{
    Sexpr,
    formatter::{FormatMode, format_tree},
};

#[test]
fn shared_symbol_ast_renames_independently_and_roundtrips() {
    let original = SymbolDefinition::from_kicad_symbol_sexpr(
        r#"(symbol "Test:Part" (symbol "Part_1_1" (pin passive line (at 0 0 0)
            (length 0) (name "P") (number "1"))))"#,
    )
    .unwrap();
    let original_text = format_tree(&original.sexpr, FormatMode::Normal);
    let renamed = original.renamed("Other:Alias").unwrap();
    assert_eq!(
        format_tree(&original.sexpr, FormatMode::Normal),
        original_text
    );
    assert_eq!(
        format_tree(&renamed.sexpr, FormatMode::Normal),
        original_text
            .replace("\"Test:Part\"", "\"Other:Alias\"")
            .replace("\"Part_1_1\"", "\"Alias_1_1\"")
    );
    let reopened: SymbolDefinition =
        serde_json::from_value(serde_json::to_value(&renamed).unwrap()).unwrap();
    assert_eq!(reopened, renamed);
}

#[test]
fn cache_alias_lookup_is_distinct_from_library_identity() {
    let mut builder = KicadBuilder::new();
    builder
        .define_symbol("Test:Part", &[TestPin::passive("1", (0.0, 0.0))])
        .define_symbol("Part_1", &[TestPin::passive("7", (5.0, 0.0))])
        .component("Test:Part", Some("BASE"), (0.0, 0.0))
        .local_label("BASE_NET", (0.0, 0.0))
        .component("Test:Part", Some("ALIAS"), (10.0, 0.0))
        .local_label("ALIAS_NET", (15.0, 0.0));
    let mut document = builder.build();
    managed_mut(&mut document, "ALIAS").lib_name = Some("Part_1".into());
    let mut reopened = SchDocument::from_kicad_sch(&document.pages[0].to_kicad_sch()).unwrap();
    let alias = managed(&reopened, "ALIAS");
    assert_eq!(alias.lib_id, "Test:Part");
    assert_eq!(alias.library_key(), "Part_1");
    let graph = ConnectivityGraph::from_kicad(&reopened).unwrap();
    for (name, number) in [("BASE_NET", "1"), ("ALIAS_NET", "7")] {
        let group = graph
            .groups
            .iter()
            .find(|g| g.names.contains(name))
            .unwrap();
        assert_eq!(group.terminals.len(), 1);
        assert!(group.terminals.iter().all(|terminal| matches!(terminal,
            pcb_kicad_sch::connectivity::Terminal::ComponentPin { pin_numbers, .. }
                if pin_numbers == &BTreeSet::from([number.to_owned()]))));
    }
    reopened.pages[0].library.definitions.remove("Part_1");
    assert!(
        ConnectivityGraph::from_kicad(&reopened)
            .unwrap_err()
            .to_string()
            .contains("no cached definition Part_1"),
        "must not fall back to the base definition"
    );
}

#[test]
fn save_apply_reopen_preserves_distinct_native_alias_presentation() {
    let (mut netlist, _, base_id, base) = fixture_baseline("simple.zen", "R1.R");
    netlist
        .instances
        .values_mut()
        .find(|i| i.reference_designator.as_deref() == Some("R2"))
        .unwrap()
        .attributes
        .insert(
            "value".into(),
            AttributeValue::String("explicit value".into()),
        );
    let document = reconcile(None, &netlist);
    let alias = with_circle(&base.renamed("Native_1").unwrap(), 3.81);

    for keep_base in [true, false] {
        let mut saved = document.clone();
        set_page_alias(&mut saved, &alias, &["R1.R"]);
        if !keep_base {
            managed_mut(&mut saved, "R2.R").lib_name = Some(alias.lib_id.clone());
            saved.pages[0].library.definitions.remove(&base_id);
        }
        let source = saved.pages[0].to_kicad_sch();
        let saved = SchDocument::from_kicad_sch(&source).unwrap();
        let plan = plan_reconciliation(Some(&saved), &netlist, "Alias.kicad_sch").unwrap();
        assert!(plan.inspection_after().analysis.is_equivalent());
        let applied = plan.apply(Some(&saved)).unwrap();
        assert_eq!(managed(&applied, "R1.R").lib_id, base_id);
        assert_eq!(
            managed(&applied, "R2.R").field_value("Value"),
            Some("explicit value")
        );
        assert_eq!(*defs(&applied).get("Native_1").unwrap(), alias);
        if keep_base {
            assert_eq!(defs(&applied)[&base_id], base);
        }
        let output = patch_page_source(&source, &applied.pages[0])
            .unwrap()
            .unwrap_or(source);
        assert_source_unchanged(&output, &netlist);
    }
}

#[test]
fn refreshing_one_shared_alias_does_not_change_the_other_instance() {
    for use_alias in [false, true] {
        let (mut netlist, mut saved, base_id, base) = fixture_baseline("simple.zen", "R1.R");
        let alias = if use_alias {
            with_circle(&base.renamed("Native_1").unwrap(), 3.81)
        } else {
            base.clone()
        };
        saved.pages[0].library.definitions.clear();
        saved.pages[0]
            .library
            .definitions
            .insert(alias.lib_id.clone(), alias.clone());
        for path in ["R1.R", "R2.R"] {
            managed_mut(&mut saved, path).lib_name = use_alias.then(|| alias.lib_id.clone());
        }

        // Same library identity, but an authoritative replacement changes a pin's name.
        // Equal physical numbers alone must not preserve the old electrical interface.
        let replacement = replace_first_pin_name(&base, managed(&saved, "R1.R"), "CHANGED");
        set_symbol_raw(&mut netlist, "R1", &replacement);

        let applied = reconcile(Some(&saved), &netlist);
        let (first, second) = (managed(&applied, "R1.R"), managed(&applied, "R2.R"));
        assert_eq!(first.lib_id, base_id);
        assert_ne!(first.library_key(), second.library_key());
        assert_eq!(*defs(&applied).get(second.library_key()).unwrap(), alias);
        assert!(
            defs(&applied)
                .get(first.library_key())
                .unwrap()
                .placed_pins(first)
                .unwrap()
                .iter()
                .any(|pin| pin.name == "CHANGED")
        );
        assert_reopen_unchanged(&applied, &netlist);
    }
}

#[test]
fn stale_alias_pin_or_unit_interfaces_are_refreshed() {
    let (netlist, document, base_id, base) = fixture_baseline("simple.zen", "R1.R");
    // Equivalent expanded numbers still need identical raw pin-instance keys.
    for replacement_number in [Some("99"), Some("[1]"), Some("[1-1]"), None] {
        let mut saved = document.clone();
        let mut alias = base.renamed("Native_1").unwrap();
        if let Some(number) = replacement_number {
            let raw = format_tree(&alias.sexpr, FormatMode::Normal);
            let changed = raw.replace("(number \"1\"", &format!("(number \"{number}\""));
            assert_ne!(raw, changed);
            alias = SymbolDefinition::from_kicad_symbol_sexpr(&changed).unwrap();
            managed_mut(&mut saved, "R1.R")
                .pins
                .iter_mut()
                .find(|pin| pin.number == "1")
                .unwrap()
                .number = number.into();
        } else {
            Arc::make_mut(&mut alias.sexpr).as_list_mut().unwrap().push(
                pcb_sexpr::parse(
                    r#"(symbol "Native_1_2_1" (pin passive line (at 0 0 0)
                    (length 0) (name "BAD") (number "99")))"#,
                )
                .unwrap(),
            );
        }
        set_page_alias(&mut saved, &alias, &["R1.R"]);
        let applied = reconcile(Some(&saved), &netlist);
        let symbol = managed(&applied, "R1.R");
        assert_eq!(symbol.lib_id, base_id);
        assert_eq!(
            symbol
                .pins
                .iter()
                .map(|p| &p.number)
                .collect::<BTreeSet<_>>(),
            defs(&applied)
                .get(symbol.library_key())
                .unwrap()
                .placed_pins(symbol)
                .unwrap()
                .iter()
                .map(|p| &p.number)
                .collect::<BTreeSet<_>>(),
            "pin instances must reference raw numbers in the retained definition"
        );
        assert_eq!(*defs(&applied).get(symbol.library_key()).unwrap(), base);
        assert!(!defs(&applied).contains_key("Native_1"));
        assert_reopen_unchanged(&applied, &netlist);
    }
}

#[test]
fn explicit_library_replacement_is_not_mistaken_for_a_cache_rename() {
    let (mut netlist, mut saved, base_id, base) = fixture_baseline("simple.zen", "R1.R");
    set_page_alias(
        &mut saved,
        &with_circle(&base.renamed("Native_1").unwrap(), 3.81),
        &["R1.R"],
    );
    set_symbol_def(&mut netlist, "R1", &base.renamed("Other:Resistor").unwrap());
    let applied = reconcile(Some(&saved), &netlist);
    assert_eq!(managed(&applied, "R1.R").lib_id, "Other:Resistor");
    assert_eq!(managed(&applied, "R2.R").lib_id, base_id);
    assert_reopen_unchanged(&applied, &netlist);
}

#[test]
fn kicad_normalized_lib_symbol_is_unchanged_without_creating_duplicate_alias() {
    let (netlist, base_id, generated) = renumber_fixture_with_default_pin_names();
    let saved_source = generated.pages[0]
        .to_kicad_sch()
        .replace("(generator \"diode\")", "(generator \"eeschema\")");
    assert!(!saved_source.contains("(offset 0.508)"));
    assert!(!saved_source.contains("(at 0 -19.54 0)"));

    let applied = assert_source_unchanged(&saved_source, &netlist);
    assert_eq!(resistor_def_ids(&applied, &base_id), vec![&base_id]);
    assert_eq!(
        lib_names(&applied, &["A.R", "B.R", "C.R"]),
        [None, None, None]
    );
}

#[test]
fn existing_redundant_duplicate_alias_collapses_back_to_base_definition() {
    let (netlist, mut saved, base_id, base) = renumber_baseline();
    set_page_alias(
        &mut saved,
        &base.renamed(&format!("{base_id}_1")).unwrap(),
        &["A.R", "B.R"],
    );

    let applied = reconcile(Some(&saved), &netlist);
    assert_eq!(resistor_def_ids(&applied, &base_id), vec![&base_id]);
    assert_eq!(defs(&applied)[&base_id], base);
    assert_eq!(
        lib_names(&applied, &["A.R", "B.R", "C.R"]),
        [None, None, None]
    );
    assert_reopen_unchanged(&applied, &netlist);
}

#[test]
fn updating_shared_lib_symbol_for_all_instances_updates_in_place_without_duplicate_alias() {
    let (mut netlist, saved, base_id, base) = renumber_baseline();
    let updated = with_circle(&base, 3.81);
    set_all_resistors(&mut netlist, &updated);

    let applied = reconcile(Some(&saved), &netlist);
    assert_eq!(resistor_def_ids(&applied, &base_id), vec![&base_id]);
    assert_eq!(defs(&applied)[&base_id], updated);
    assert_eq!(
        lib_names(&applied, &["A.R", "B.R", "C.R"]),
        [None, None, None]
    );
    assert_reopen_unchanged(&applied, &netlist);
}

#[test]
fn real_lib_symbol_difference_for_one_instance_allocates_distinct_alias() {
    let (mut netlist, saved, base_id, original) = renumber_baseline();
    let modified = with_circle(&original, 2.54);
    set_symbol_def(&mut netlist, "R1", &modified);

    let applied = reconcile(Some(&saved), &netlist);
    let alias_id = format!("{base_id}_1");
    assert_eq!(
        lib_names(&applied, &["A.R", "B.R", "C.R"]),
        [Some(alias_id.as_str()), None, None]
    );
    assert_eq!(defs(&applied)[&base_id], original);
    assert_eq!(
        defs(&applied)[&alias_id],
        modified.renamed(&alias_id).unwrap()
    );
    assert_reopen_unchanged(&applied, &netlist);
}

#[test]
fn alias_equal_to_old_base_keeps_drawing_when_authoritative_changes() {
    let (mut netlist, mut saved, base_id, old_base) = renumber_baseline();
    let alias_id = format!("{base_id}_1");
    let alias = old_base.renamed(&alias_id).unwrap();
    set_page_alias(&mut saved, &alias, &["A.R"]);

    let updated = with_circle(&old_base, 3.81);
    set_all_resistors(&mut netlist, &updated);

    let applied = reconcile(Some(&saved), &netlist);
    assert_eq!(
        lib_names(&applied, &["A.R", "B.R", "C.R"]),
        [Some(alias_id.as_str()), None, None]
    );
    assert_eq!(defs(&applied)[&base_id], updated);
    assert_eq!(defs(&applied)[&alias_id], alias);
    assert_reopen_unchanged(&applied, &netlist);
}

#[test]
fn shared_alias_without_base_is_idempotent_when_one_pin_interface_changes() {
    let (mut netlist, mut saved, base_id, base) = fixture_baseline("simple.zen", "R1.R");
    let alias = format!("{base_id}_2");
    saved.pages[0].library.definitions.remove(&base_id);
    set_page_alias(
        &mut saved,
        &base.renamed(&alias).unwrap(),
        &["R1.R", "R2.R"],
    );
    let changed_pins = replace_first_pin_name(&base, managed(&saved, "R2.R"), "CHANGED");
    set_symbol_raw(&mut netlist, "R2", &changed_pins);

    let applied = reconcile(Some(&saved), &netlist);
    assert_eq!(
        lib_names(&applied, &["R1.R", "R2.R"]),
        [Some(alias.as_str()), None]
    );
    assert_eq!(resistor_def_ids(&applied, &base_id), vec![&base_id, &alias]);
    assert_eq!(defs(&applied)[&alias], base.renamed(&alias).unwrap());
    assert_reopen_unchanged(&applied, &netlist);
}

#[test]
fn symbol_rebound_to_another_component_keeps_its_placement() {
    let (netlist, original, ..) = renumber_baseline();
    for (from, to) in [("B.R", "A.R"), ("A.R", "B.R")] {
        let mut saved = original.clone();
        saved.pages[0].items.retain(
            |item| !matches!(item, SchItem::Symbol(symbol) if symbol.field_value("Path") == Some(to)),
        );
        let symbol = managed_mut(&mut saved, from);
        symbol.fields.get_mut("Path").unwrap().value = to.into();
        let at = symbol.at;

        let applied = reconcile(Some(&saved), &netlist);
        assert_eq!(managed(&applied, to).at, at);
        assert_eq!(managed(&applied, from).id, managed(&original, from).id);
        assert_reopen_unchanged(&applied, &netlist);
    }
}

#[test]
fn partial_repair_preserves_unprojected_symbol_definitions() {
    let (mut netlist, mut saved, base_id, original) = renumber_baseline();
    let updated = with_circle(&original, 3.81);
    set_all_resistors(&mut netlist, &updated);

    // Add a duplicate for A.R using its own stale alias; repair only that duplicate issue.
    let stale_alias = original.renamed("StaleDup").unwrap();
    saved.pages[0]
        .library
        .definitions
        .insert(stale_alias.lib_id.clone(), stale_alias);
    let mut dup = managed(&saved, "A.R").clone();
    dup.id = "duplicate-a-r".into();
    dup.lib_name = Some("StaleDup".into());
    saved.pages[0].items.push(SchItem::Symbol(dup));

    let inspection = inspect_schematic(&saved, &netlist).unwrap();
    let dup_key = inspection
        .issues
        .iter()
        .find(|i| matches!(&i.issue, SchematicIssue::DuplicateSymbol { slot, .. } if slot.component_path() == "A.R"))
        .unwrap()
        .key
        .clone();
    let repaired = plan_repairs(&saved, &netlist, &inspection, BTreeSet::from([dup_key]))
        .unwrap()
        .apply(Some(&saved))
        .unwrap();

    let alias_id = format!("{base_id}_1");
    assert_eq!(
        lib_names(&repaired, &["A.R", "B.R", "C.R"]),
        [Some(alias_id.as_str()), None, None]
    );
    assert_eq!(
        defs(&repaired)[&alias_id],
        updated.renamed(&alias_id).unwrap()
    );
    assert_eq!(defs(&repaired)[&base_id], original);
    assert!(!defs(&repaired).contains_key("StaleDup"));
}

#[test]
#[ignore = "requires KiCad 10 CLI"]
fn kicad_resave_of_default_pin_names_and_keywords_stays_unchanged() {
    let (netlist, _, generated) = renumber_fixture_with_default_pin_names();
    let resaved = kicad_upgrade_page(&generated.pages[0].to_kicad_sch());
    assert_source_unchanged(&resaved, &netlist);
}

#[test]
#[ignore = "requires KiCad 10 CLI"]
fn alias_without_base_survives_kicad_resave() {
    let (netlist, mut saved, base_id, base) = renumber_baseline();
    saved.pages[0].library.definitions.remove(&base_id);
    set_page_alias(
        &mut saved,
        &base.renamed("Native_1").unwrap(),
        &["A.R", "B.R", "C.R"],
    );
    let resaved = kicad_upgrade_page(&saved.pages[0].to_kicad_sch());
    assert_source_unchanged(&resaved, &netlist);
}

#[test]
#[ignore = "requires KiCad 10 CLI"]
fn native_netlist_export_preserves_alias_pin_partitions_after_two_applies() {
    let (netlist, mut document, _, base) = fixture_baseline("simple.zen", "R1.R");
    set_page_alias(
        &mut document,
        &with_circle(&base.renamed("Native_1").unwrap(), 3.81),
        &["R1.R"],
    );

    let directory = tempfile::tempdir().unwrap();
    let (file, output) = (
        directory.path().join("Alias.kicad_sch"),
        directory.path().join("Alias.net"),
    );
    let expected: BTreeSet<BTreeSet<(String, String)>> = [
        vec![("R1", "1")],
        vec![("R1", "2"), ("R2", "1")],
        vec![("R2", "2")],
    ]
    .into_iter()
    .map(|pins| {
        pins.into_iter()
            .map(|(r, p)| (r.to_owned(), p.to_owned()))
            .collect()
    })
    .collect();

    let mut source = document.pages[0].to_kicad_sch();
    for apply in 0..3 {
        std::fs::write(&file, &source).unwrap();
        run_kicad_cli(
            &[
                "sch",
                "export",
                "netlist",
                "--format",
                "kicadsexpr",
                "--output",
            ],
            &[&output, &file],
        );
        let native = pcb_sexpr::parse(&std::fs::read_to_string(&output).unwrap()).unwrap();
        let partitions: BTreeSet<BTreeSet<_>> = native
            .find_list("nets")
            .unwrap()
            .iter()
            .filter_map(Sexpr::as_list)
            .filter(|items| items.first().and_then(Sexpr::as_sym) == Some("net"))
            .map(|net| {
                net.iter()
                    .filter_map(Sexpr::as_list)
                    .filter(|items| items.first().and_then(Sexpr::as_sym) == Some("node"))
                    .map(|node| {
                        (
                            pcb_sexpr::kicad::string_prop(node, "ref").unwrap(),
                            pcb_sexpr::kicad::string_prop(node, "pin").unwrap(),
                        )
                    })
                    .collect()
            })
            .collect();
        assert_eq!(partitions, expected, "native export after {apply} applies");
        let reopened = SchDocument::from_kicad_sch(&source).unwrap();
        let applied = reconcile(Some(&reopened), &netlist);
        let patch = patch_page_source(&source, &applied.pages[0]).unwrap();
        if apply > 0 {
            assert!(patch.is_none(), "second apply changes source bytes");
        }
        source = patch.unwrap_or(source);
    }
}

fn reconcile(existing: Option<&SchDocument>, netlist: &Schematic) -> SchDocument {
    plan_reconciliation(existing, netlist, "Alias.kicad_sch")
        .unwrap()
        .apply(existing)
        .unwrap()
}

fn assert_source_unchanged(source: &str, netlist: &Schematic) -> SchDocument {
    let reopened = SchDocument::from_kicad_sch(source).unwrap();
    let plan = plan_reconciliation(Some(&reopened), netlist, "Alias.kicad_sch").unwrap();
    assert!(plan.is_empty(), "{:#?}", plan.edits());
    let applied = plan.apply(Some(&reopened)).unwrap();
    assert!(
        patch_page_source(source, &applied.pages[0])
            .unwrap()
            .is_none(),
        "reconciling must be byte unchanged"
    );
    applied
}

fn assert_reopen_unchanged(document: &SchDocument, netlist: &Schematic) {
    assert_source_unchanged(&document.pages[0].to_kicad_sch(), netlist);
}

fn fixture_baseline(
    fixture: &str,
    path: &str,
) -> (Schematic, SchDocument, String, SymbolDefinition) {
    let netlist = common::compile_fixture("analysis", fixture);
    let saved = reconcile(None, &netlist);
    let base_id = managed(&saved, path).lib_id.clone();
    let base = defs(&saved)[&base_id].clone();
    (netlist, saved, base_id, base)
}

fn renumber_baseline() -> (Schematic, SchDocument, String, SymbolDefinition) {
    fixture_baseline("renumber_after.zen", "A.R")
}

fn defs(document: &SchDocument) -> &BTreeMap<String, SymbolDefinition> {
    &document.pages[0].library.definitions
}

fn lib_names<'a>(document: &'a SchDocument, paths: &[&str]) -> Vec<Option<&'a str>> {
    paths
        .iter()
        .map(|path| managed(document, path).lib_name.as_deref())
        .collect()
}

fn set_page_alias(document: &mut SchDocument, alias: &SymbolDefinition, paths: &[&str]) {
    document.pages[0]
        .library
        .definitions
        .insert(alias.lib_id.clone(), alias.clone());
    for path in paths {
        managed_mut(document, path).lib_name = Some(alias.lib_id.clone());
    }
}

fn managed<'a>(document: &'a SchDocument, path: &str) -> &'a Symbol {
    document.pages[0]
        .items
        .iter()
        .find_map(|item| match item {
            SchItem::Symbol(symbol) if symbol.field_value("Path") == Some(path) => Some(symbol),
            _ => None,
        })
        .unwrap()
}

fn managed_mut<'a>(document: &'a mut SchDocument, path: &str) -> &'a mut Symbol {
    document.pages[0]
        .items
        .iter_mut()
        .find_map(|item| match item {
            SchItem::Symbol(symbol) if symbol.field_value("Path") == Some(path) => Some(symbol),
            _ => None,
        })
        .unwrap()
}

fn replace_first_pin_name(def: &SymbolDefinition, symbol: &Symbol, new_name: &str) -> String {
    let raw = format_tree(&def.sexpr, FormatMode::Normal);
    let old_name = def.placed_pins(symbol).unwrap()[0].name.clone();
    let replacement = raw.replace(
        &format!("(name \"{old_name}\""),
        &format!("(name \"{new_name}\""),
    );
    assert_ne!(raw, replacement);
    replacement
}

fn with_circle(definition: &SymbolDefinition, radius: f64) -> SymbolDefinition {
    let mut updated = definition.clone();
    let section = Arc::make_mut(&mut updated.sexpr)
        .as_list_mut()
        .unwrap()
        .iter_mut()
        .filter_map(Sexpr::as_list_mut)
        .find(|items| items.first().and_then(Sexpr::as_sym) == Some("symbol"))
        .unwrap();
    section.push(
        pcb_sexpr::parse(&format!(
            "(circle (center 0 0) (radius {radius}) \
             (stroke (width 0.254) (type default)) (fill (type none)))"
        ))
        .unwrap(),
    );
    updated
}

fn set_symbol_raw(netlist: &mut Schematic, refdes: &str, raw: &str) {
    netlist
        .instances
        .values_mut()
        .find(|i| i.reference_designator.as_deref() == Some(refdes))
        .unwrap()
        .attributes
        .insert("__symbol_value".into(), AttributeValue::String(raw.into()));
}

fn set_symbol_def(netlist: &mut Schematic, refdes: &str, def: &SymbolDefinition) {
    set_symbol_raw(
        netlist,
        refdes,
        &format_tree(&def.sexpr, FormatMode::Normal),
    );
}

fn set_all_resistors(netlist: &mut Schematic, def: &SymbolDefinition) {
    let raw = format_tree(&def.sexpr, FormatMode::Normal);
    for instance in netlist.instances.values_mut() {
        if instance
            .reference_designator
            .as_deref()
            .is_some_and(|r| r.starts_with('R'))
        {
            instance
                .attributes
                .insert("__symbol_value".into(), AttributeValue::String(raw.clone()));
        }
    }
}

fn resistor_def_ids<'a>(document: &'a SchDocument, base_id: &str) -> Vec<&'a String> {
    defs(document)
        .keys()
        .filter(|id| id.starts_with(base_id))
        .collect()
}

fn run_kicad_cli(args: &[&str], paths: &[&std::path::Path]) {
    let mut cmd = Command::new("kicad-cli");
    cmd.args(args);
    for path in paths {
        cmd.arg(path);
    }
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn kicad_upgrade_page(source: &str) -> String {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("Resave.kicad_sch");
    std::fs::write(&file, source).unwrap();
    run_kicad_cli(&["sch", "upgrade", "--force"], &[&file]);
    std::fs::read_to_string(&file).unwrap()
}

fn renumber_fixture_with_default_pin_names() -> (Schematic, String, SchDocument) {
    let (mut netlist, _, base_id, base) = renumber_baseline();
    let mut sexpr = (*base.sexpr).clone();
    let (mut updated_pin_names, mut updated_keywords) = (false, false);
    for child in &mut sexpr.as_list_mut().unwrap()[2..] {
        let Some(list) = child.as_list_mut() else {
            continue;
        };
        match list.first().and_then(Sexpr::as_sym) {
            Some("pin_names") => {
                *child = pcb_sexpr::parse("(pin_names (offset 0.508))").unwrap();
                updated_pin_names = true;
            }
            Some("property") if list.get(1).and_then(Sexpr::as_atom) == Some("ki_keywords") => {
                for prop in &mut list[3..] {
                    if prop
                        .as_list()
                        .and_then(|at| at.first().and_then(Sexpr::as_sym))
                        == Some("at")
                    {
                        *prop = pcb_sexpr::parse("(at 0 -19.54 0)").unwrap();
                        updated_keywords = true;
                    }
                }
            }
            _ => {}
        }
    }
    assert!(updated_pin_names && updated_keywords);
    let def = SymbolDefinition {
        lib_id: base_id.clone(),
        sexpr: Arc::new(sexpr),
    };
    set_all_resistors(&mut netlist, &def);
    let generated = reconcile(None, &netlist);
    (netlist, base_id, generated)
}
