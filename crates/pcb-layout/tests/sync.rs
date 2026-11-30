use anyhow::Result;
use pcb_layout::sync::{PlanOptions, sync};
use pcb_sch::Schematic;
use pcb_zen_core::Diagnostics;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use crate::helpers::*;

/// Every layout fixture and the board file that drives it.
const FIXTURES: &[(&str, &str)] = &[
    ("simple", "MyBoard"),
    ("module_layout", "Main"),
    ("component_side_sync", "Board"),
    ("multi_pads", "MultiPads"),
    ("dnp", "MyBoard"),
    ("zones", "Board"),
    ("tracks", "Board"),
    ("graphics", "Board"),
    ("complex", "Board"),
    ("netclass_assignment", "netclass"),
    ("not_connected", "Board"),
    ("not_connected_single_pin_multi_pad", "Board"),
];

/// The board at `path` as KiCad 10 saves it after loading it.
fn saved_by_kicad(path: &Path) -> Result<String> {
    let temp = assert_fs::TempDir::new()?;
    let copy = temp.path().join("board.kicad_pcb");
    fs::copy(path, &copy)?;
    pcb_kicad::KiCadCliBuilder::new()
        .command("pcb")
        .subcommand("upgrade")
        .arg("--force")
        .arg(copy.to_string_lossy())
        .run()?;
    Ok(fs::read_to_string(copy)?)
}

/// Fails with the first line on which two board texts differ.
#[track_caller]
fn assert_same_board(ours: &str, kicad: &str, label: &str) {
    if ours != kicad {
        let line = ours.lines().zip(kicad.lines()).position(|(a, b)| a != b);
        let line = line.unwrap_or(ours.lines().count().min(kicad.lines().count()));
        let show = |text: &str| {
            let lines: Vec<&str> = text.lines().skip(line.saturating_sub(3)).take(9).collect();
            lines.join("\n")
        };
        panic!(
            "{label}: differs at line {}\n--- synced\n{}\n--- saved by KiCad\n{}",
            line + 1,
            show(ours),
            show(kicad)
        );
    }
}

/// The operations a sync of the board text `board` plans, and the text after it.
fn plan(schematic: &Schematic, board: &str, dir: &Path) -> Result<(String, String)> {
    let outcome = sync(schematic, board, dir, PlanOptions::default())?;
    Ok((outcome.oplog(), outcome.text))
}

/// KiCad loads every board sync writes and saves it back byte for byte, so
/// sync writes KiCad's own form of everything it writes: footprints at any
/// pose, groups, and the routing, zones and graphics of module layouts.
#[test]
fn kicad_saves_synced_boards_unchanged() -> Result<()> {
    for (name, board) in FIXTURES {
        let temp = fixture(name)?;
        let pcb = layout(temp.path(), board)?.pcb_file;
        assert_same_board(&fs::read_to_string(&pcb)?, &saved_by_kicad(&pcb)?, name);
    }
    Ok(())
}

/// Where KiCad saves a group depends on the layers of its members, and a via
/// is on every copper layer the board has. A new board gets its layers and
/// its groups in the same sync, so the groups go where the layers the board
/// ends up with put them: on four layers, a module with vias comes after a
/// module that only has parts on both sides.
#[test]
fn groups_of_a_new_board_go_where_its_layers_put_them() -> Result<()> {
    let temp = fixture("complex")?;
    let dir = temp.path();
    // `Flat` is `Module` with a layout that has no vias.
    let module = fs::read_to_string(dir.join("Module.zen"))?;
    fs::write(
        dir.join("Flat.zen"),
        module.replace(
            r#"Layout(name="Module", path="module")"#,
            r#"Layout(name="Flat", path="flat")"#,
        ),
    )?;
    fs::create_dir(dir.join("flat"))?;
    let vias = regex::Regex::new(r"(?m)^\t\(via\n(?:\t\t.*\n)+?\t\)\n").unwrap();
    let layout_text = fs::read_to_string(dir.join("module/layout.kicad_pcb"))?;
    assert!(vias.is_match(&layout_text));
    fs::write(
        dir.join("flat/layout.kicad_pcb"),
        vias.replace_all(&layout_text, "").as_ref(),
    )?;
    fs::copy(
        dir.join("module/layout.kicad_pro"),
        dir.join("flat/layout.kicad_pro"),
    )?;

    let instances: String = (1..=4)
        .map(|n| {
            format!(
                "Flat(name=\"F{n}\", P1=P{}, P2=P{})\n",
                n % 4 + 1,
                (n + 1) % 4 + 1
            )
        })
        .collect();
    let board = fs::read_to_string(dir.join("Board.zen"))?;
    let board = board.replace(
        r#"Layout(name="Board", path="build/layout")"#,
        &format!("Flat = Module(\"Flat.zen\")\n{instances}\nBoard(name=\"Board\", layout_path=\"build/layout\", layers=4)"),
    );
    assert!(board.contains("layers=4"));
    fs::write(dir.join("Board.zen"), board)?;

    let pcb = layout(dir, "Board")?.pcb_file;
    let text = fs::read_to_string(&pcb)?;
    assert!(text.contains("\"In2.Cu\"") && text.contains("(group \"F1\"") && text.contains("(via"));
    assert_same_board(&text, &saved_by_kicad(&pcb)?, "four layers");
    Ok(())
}

/// A footprint that is only text, such as the standard library's version
/// label, has no pads or shapes to measure. It is still placed beside the
/// others and not left at the corner of the sheet.
#[test]
fn a_footprint_of_text_alone_is_placed_with_the_others() -> Result<()> {
    let temp = fixture("simple")?;
    let dir = temp.path();
    let board = fs::read_to_string(dir.join("MyBoard.zen"))?;
    let version = "Version = Module(\"@stdlib/generics/Version.zen\")\nVersion(name=\"VER\")\n";
    fs::write(dir.join("MyBoard.zen"), format!("{board}\n{version}"))?;
    let text = fs::read_to_string(layout(dir, "MyBoard")?.pcb_file)?;
    let placed = footprints(&text);
    let label = placed.values().find(|part| part.path.starts_with("VER"));
    let label = label.expect("the version label is on the board").at;
    let others = placed.values().filter(|part| !part.path.starts_with("VER"));
    let nearest = others
        .map(|part| (part.at.0 - label.0).hypot(part.at.1 - label.1))
        .fold(f64::INFINITY, f64::min);
    assert!(
        nearest < 20.0,
        "the label at {label:?} is {nearest} mm from the nearest part"
    );
    Ok(())
}

/// The same input gives the same bytes, and a synced board has nothing left
/// to plan, so it is not written again.
#[test]
fn sync_is_deterministic_and_a_fixed_point() -> Result<()> {
    for (name, board) in FIXTURES {
        let (first, second) = (fixture(name)?, fixture(name)?);
        let pcb = layout(first.path(), board)?.pcb_file;
        let synced = fs::read_to_string(&pcb)?;
        let again = layout(second.path(), board)?.pcb_file;
        assert!(
            synced == fs::read_to_string(again)?,
            "{name}: deterministic"
        );

        let written = fs::metadata(&pcb)?.modified()?;
        let result = layout(first.path(), board)?;
        assert_eq!(
            fs::read_to_string(&result.log_file)?,
            "",
            "{name}: no operations"
        );
        assert!(synced == fs::read_to_string(&pcb)?, "{name}: fixed point");
        assert_eq!(fs::metadata(&pcb)?.modified()?, written, "{name}: no write");

        // Replacing every footprint with its library definition changes nothing either.
        let options = PlanOptions {
            sync_footprints: true,
        };
        let outcome = sync(
            &schematic(first.path(), board)?,
            &synced,
            pcb.parent().unwrap(),
            options,
        )?;
        assert_eq!(outcome.oplog(), "", "{name}: footprints match the library");
    }
    Ok(())
}

/// Drift in anything the netlist owns is planned as one operation and
/// repaired to the bytes the board had before.
#[test]
fn sync_repairs_drift() -> Result<()> {
    let temp = fixture("simple")?;
    let pcb = layout(temp.path(), "MyBoard")?.pcb_file;
    let schematic = schematic(temp.path(), "MyBoard")?;
    let synced = fs::read_to_string(&pcb)?;
    let group = regex::Regex::new(r#"(?s)\t\(group "BMI270".*?\n\t\)\n"#).unwrap();
    let group = group.find(&synced).expect("the module's group").as_str();
    let member = regex::Regex::new(r#"\(members "[0-9a-f-]{36}" "#).unwrap();
    let member = member.find(&synced).expect("a group member").as_str();

    let drifts = [
        (
            r#"(property "Reference" "C1""#,
            r#"(property "Reference" "C9""#,
            "FP_SET path=BMI270.C.C field=\"Reference\"",
        ),
        (
            r#"(property "Value" "BMI270""#,
            r#"(property "Value" "BMI999""#,
            "FP_SET path=BMI270.IC field=\"Value\"",
        ),
        (
            r#"(property "Mpn" "BMI270""#,
            r#"(property "Mpn" """#,
            "FP_SET path=BMI270.IC field=\"Mpn\"",
        ),
        (
            r#"(net "I2C_SCL")"#,
            r#"(net "I2C_SDA")"#,
            "PAD_NET path=BMI270.IC pad=",
        ),
        (
            "\t\t\t(net \"I2C_SCL\")\n",
            "",
            "PAD_NET path=BMI270.IC pad=",
        ),
        (
            r#"(net "I2C_SCL")"#,
            "(net \"I2C_SCL\")\n\t\t\t(pintype \"no_connect\")",
            "PAD_PINTYPE path=BMI270.IC pad=",
        ),
        ("(attr smd)", "(attr smd dnp)", "FP_FLAGS path="),
        (group, "", "GR_ADD path=BMI270"),
        (member, "(members ", "GR_MEMBERS path=BMI270"),
    ];
    for (from, to, expected) in drifts {
        assert!(synced.contains(from), "{from} is on the board");
        let drifted = synced.replacen(from, to, 1);
        let (oplog, repaired) = plan(&schematic, &drifted, pcb.parent().unwrap())?;
        assert!(
            oplog.lines().count() == 1 && oplog.starts_with(expected),
            "{from}: planned {oplog}"
        );
        assert!(synced == repaired, "{from}: repaired");
    }
    Ok(())
}

/// The errors `pcb layout --check` reports for the layout of `schematic`.
fn check_errors(schematic: &Schematic) -> Result<Vec<String>> {
    let mut diagnostics = Diagnostics::default();
    pcb_layout::check_layout_sync(schematic, &mut diagnostics)?;
    Ok(diagnostics
        .diagnostics
        .into_iter()
        .map(|d| d.body)
        .collect())
}

/// A layout is in sync when a sync leaves it alone. The netlists of a board
/// that lost a module's group still compare equal, so `--check` asks the
/// sync what it would change and reports that.
#[test]
fn check_reports_what_a_sync_would_change() -> Result<()> {
    let temp = fixture("simple")?;
    let pcb = layout(temp.path(), "MyBoard")?.pcb_file;
    let schematic = schematic(temp.path(), "MyBoard")?;
    assert_eq!(check_errors(&schematic)?, Vec::<String>::new());

    let synced = fs::read_to_string(&pcb)?;
    let group = regex::Regex::new(r#"(?s)\t\(group "BMI270".*?\n\t\)\n"#).unwrap();
    let drifted = group.replace(&synced, "").into_owned();
    fs::write(&pcb, &drifted)?;
    let reported = check_errors(&schematic)?;
    assert!(
        reported.len() == 1 && reported[0].contains("starting with `GR_ADD path=BMI270"),
        "{reported:?}"
    );
    assert_eq!(fs::read_to_string(&pcb)?, drifted, "a check writes nothing");
    Ok(())
}

/// A pad the netlist no longer connects loses its net, so `--check` passes
/// after a sync.
#[test]
fn sync_clears_the_net_of_a_pad_the_netlist_dropped() -> Result<()> {
    let temp = fixture("simple")?;
    let pcb = layout(temp.path(), "MyBoard")?.pcb_file;
    let schematic = schematic(temp.path(), "MyBoard")?;
    let synced = fs::read_to_string(&pcb)?;
    assert_eq!(check_errors(&schematic)?, Vec::<String>::new());

    // A pad that was on GND when the netlist still connected it.
    let pad = "\t\t(pad \"99\" smd rect\n\t\t\t(at 0 0)\n\t\t\t(size 0.1 0.1)\n\t\t\t(layers \"F.Cu\")\n\t\t\t(net \"GND\")\n\t\t\t(uuid \"11111111-2222-3333-4444-555555555555\")\n\t\t)\n";
    let fonts = "\t\t(embedded_fonts no)";
    fs::write(&pcb, synced.replacen(fonts, &format!("{pad}{fonts}"), 1))?;
    assert_eq!(check_errors(&schematic)?.len(), 1);

    let result = layout(temp.path(), "MyBoard")?;
    let log = fs::read_to_string(&result.log_file)?;
    assert!(log.starts_with("PAD_NET path="), "{log}");
    assert_eq!(check_errors(&schematic)?, Vec::<String>::new());
    let unconnected = pad.replace("\t\t\t(net \"GND\")\n", "");
    assert!(
        fs::read_to_string(&pcb)? == synced.replacen(fonts, &format!("{unconnected}{fonts}"), 1)
    );
    Ok(())
}

/// When the netlist drops one component and gains another, the board loses
/// one footprint and gains the other beside what is already placed.
#[test]
fn sync_follows_the_netlist() -> Result<()> {
    let temp = fixture("moved")?;
    let pcb = layout(temp.path(), "Board")?.pcb_file;
    let dir = pcb.parent().unwrap();
    // Without the `moved()` pass before it, a rename is a removal and an addition.
    let renamed = schematic(temp.path(), "Board_renamed")?;
    let (oplog, synced) = plan(&renamed, &fs::read_to_string(&pcb)?, dir)?;
    let lines: Vec<&str> = oplog.lines().collect();
    assert!(
        lines[0].starts_with("FP_REMOVE path=OldModule.R"),
        "{oplog}"
    );
    assert!(lines[1].starts_with("FP_ADD path=NewModule.R"), "{oplog}");
    assert_eq!(lines.len(), 2, "{oplog}");

    assert!(!synced.contains("OldModule") && synced.contains("NewModule.R"));
    fs::write(&pcb, &synced)?;
    assert_same_board(&synced, &saved_by_kicad(&pcb)?, "moved");
    assert_eq!(plan(&renamed, &synced, dir)?.0, "");
    Ok(())
}

/// A new instance of a module starts from the module's own layout: its
/// routing keeps its place relative to the module's footprints.
#[test]
fn a_module_layout_seeds_each_new_instance() -> Result<()> {
    let temp = fixture("tracks")?;
    let pcb = layout(temp.path(), "Board")?.pcb_file;
    let board = fs::read_to_string(&pcb)?;
    let fragment = fs::read_to_string(temp.path().join("module/layout.kicad_pcb"))?;
    let coordinates = regex::Regex::new(r"\((?:start|end|at) (-?[\d.]+) (-?[\d.]+)").unwrap();
    let nm = |mm: f64| (mm * 1e6).round() as i64;
    // Every point of the board's tracks and vias, as its offset from `origin`.
    let points = |board: &str, origin: (f64, f64)| -> BTreeSet<(i64, i64)> {
        let tracks = tracks(board);
        let points = tracks
            .iter()
            .flat_map(|track| coordinates.captures_iter(track));
        points
            .map(|point| {
                let (x, y): (f64, f64) = (point[1].parse().unwrap(), point[2].parse().unwrap());
                (nm(x) - nm(origin.0), nm(y) - nm(origin.1))
            })
            .collect()
    };
    let in_fragment = points(&fragment, footprint(&fragment, "R1")?.at);
    assert!(in_fragment.len() > 4, "the fragment is routed");

    let placed = footprints(&board);
    let instances: Vec<&Placed> = placed
        .values()
        .filter(|p| p.path.ends_with(".R1.R"))
        .collect();
    assert_eq!(instances.len(), 2);
    let expected: BTreeSet<(i64, i64)> = instances
        .iter()
        .flat_map(|instance| {
            let moved = |(x, y): &(i64, i64)| (x + nm(instance.at.0), y + nm(instance.at.1));
            in_fragment.iter().map(moved).collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(points(&board, (0.0, 0.0)), expected);
    assert_eq!(tracks(&board).len(), 2 * tracks(&fragment).len());
    Ok(())
}

/// A designer ungroups a module in KiCad, which leaves its footprints and
/// routing where they are, and deletes one of its footprints. Sync puts the
/// footprint back and makes the group again around what is there; it does
/// not lay the module's routing out a second time.
#[test]
fn a_group_made_again_does_not_copy_its_layout_again() -> Result<()> {
    let temp = fixture("complex")?;
    let pcb = layout(temp.path(), "Board")?.pcb_file;
    let board = fs::read_to_string(&pcb)?;
    let one = |kind: &str, has: &str| {
        let found = items(&board, &[kind]);
        let mut found = found.into_iter().filter(|item| item.contains(has));
        found.next().filter(|_| found.next().is_none())
    };
    let group = one("group", "(group \"M1\"").expect("the group of M1");
    let footprint = one("footprint", "\"M1.S1.R2.R\"").expect("the footprint of M1.S1.R2");
    let edited = board.replace(&group, "").replace(&footprint, "");

    let schematic = schematic(temp.path(), "Board")?;
    let (ops, text) = plan(&schematic, &edited, pcb.parent().unwrap())?;
    let kinds: Vec<&str> = ops.lines().filter_map(|op| op.split(' ').next()).collect();
    assert_eq!(kinds, ["FP_ADD", "GR_ADD"], "{ops}");
    assert_eq!(tracks(&text).len(), tracks(&board).len());
    let zones = |board: &str| items(board, &["zone"]).len();
    assert_eq!(zones(&text), zones(&board));
    assert!(footprint_at(&text, "M1.S1.R1.R") == footprint_at(&board, "M1.S1.R1.R"));
    Ok(())
}

/// Where the footprint of the component at `path` is.
fn footprint_at(board: &str, path: &str) -> Option<String> {
    let mut placed = footprints(board).into_values();
    placed.find(|p| p.path == path).map(|p| p.placement)
}

/// Each new instance of a module is placed as one block with the routing and
/// zones copied for it, so two instances keep clear of each other's copper.
#[test]
fn instances_of_a_module_layout_do_not_overlap() -> Result<()> {
    let temp = fixture("complex")?;
    let board = fs::read_to_string(layout(temp.path(), "Board")?.pcb_file)?;
    let coordinates = regex::Regex::new(r"\((?:start|end|at|xy) (-?[\d.]+) (-?[\d.]+)").unwrap();
    let placed = footprints(&board);
    // The bounding box of one instance: its footprints, and the routing and
    // zones on its nets.
    let extent = |module: &str, nets: [&str; 2]| {
        let copper = items(&board, &["segment", "arc", "via", "zone"]);
        let on_nets = |item: &&String| {
            nets.iter()
                .any(|net| item.contains(&format!("(net \"{net}\")")))
        };
        let routed = copper
            .iter()
            .filter(on_nets)
            .flat_map(|item| coordinates.captures_iter(item))
            .map(|point| (point[1].parse().unwrap(), point[2].parse().unwrap()));
        let parts = placed.values().filter(|part| part.path.starts_with(module));
        let points: Vec<(f64, f64)> = routed.chain(parts.map(|part| part.at)).collect();
        assert!(points.len() > 12, "the instance is placed and routed");
        let span = |pick: fn(&(f64, f64)) -> f64| {
            let values = points.iter().map(pick);
            let least = values.clone().fold(f64::INFINITY, f64::min);
            (least, values.fold(f64::NEG_INFINITY, f64::max))
        };
        (span(|p| p.0), span(|p| p.1))
    };
    let m1 = extent("M1.", ["BOARD_P1", "BOARD_P2"]);
    let m2 = extent("M2.", ["BOARD_P3", "BOARD_P4"]);
    // Blocks are packed two millimetres apart; copper has width, so less
    // than one between its centre lines is a short or a clearance error.
    let apart = |a: (f64, f64), b: (f64, f64)| a.1 + 1.0 < b.0 || b.1 + 1.0 < a.0;
    assert!(
        apart(m1.0, m2.0) || apart(m1.1, m2.1),
        "M1 {m1:?} overlaps M2 {m2:?}"
    );
    Ok(())
}
