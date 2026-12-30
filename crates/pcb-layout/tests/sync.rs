use anyhow::Result;
use pcb_layout::sync::{PlanOptions, sync};
use pcb_sch::Schematic;
use pcb_zen_core::Diagnostics;
use std::collections::{BTreeMap, BTreeSet};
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

/// Fixtures with footprints at every pose, groups, and the routing, zones and
/// graphics of module layouts all come out in the form KiCad saves, so opening
/// and saving a synced board in KiCad leaves no diff.
#[test]
fn sync_writes_what_kicad_saves() -> Result<()> {
    let saved = assert_fs::TempDir::new()?;
    let mut boards = Vec::new();
    let mut args = Vec::new();
    for (name, board) in FIXTURES {
        let temp = fixture(name)?;
        let pcb = layout(temp.path(), board)?.pcb_file;
        boards.push((name, fs::read_to_string(&pcb)?));
        let copy = saved.path().join(name).with_extension("kicad_pcb");
        fs::copy(pcb, &copy)?;
        args.push(copy.to_string_lossy().into_owned());
    }
    // The load and save behind `kicad-cli pcb upgrade --force`, which would
    // start KiCad once for every board.
    let script = "import sys, pcbnew\n\
                  io = pcbnew.PCB_IO_MGR\n\
                  for path in sys.argv[1:]:\n    \
                      board = io.Load(io.KICAD_SEXP, path)\n    \
                      io.Save(io.KICAD_SEXP, path + '.saved', board)\n";
    let script = pcb_kicad::PythonScriptBuilder::new(script);
    script.args(args.clone()).run()?;
    for ((name, synced), copy) in boards.iter().zip(args) {
        let saved = fs::read_to_string(copy + ".saved")?;
        assert_same_board(synced, &saved, name);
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

/// What a sync leaves of the netlist before it is nothing: a part that gets a
/// part number and loses it again is the part it was, with the field someone
/// added in KiCad. On a board from before sync marked the netlist's fields,
/// one it cannot tell from a person's stays, until a netlist that has it
/// marks it.
#[test]
fn sync_leaves_no_field_of_an_earlier_netlist() -> Result<()> {
    let temp = fixture("simple")?;
    let pcb = layout(temp.path(), "MyBoard")?.pcb_file;
    let dir = pcb.parent().unwrap();
    let source = fs::read_to_string(temp.path().join("MyBoard.zen"))?;
    let with_resistor = |part: &str| {
        let resistor = format!(
            r#"Module("@stdlib/generics/Resistor.zen")(name="R17", package="0402", P1=Net("A"), P2=Net("B"), {part})"#
        );
        schematic_of(temp.path(), &format!("{source}\n{resistor}\n"))
    };
    let generic = with_resistor(r#"value="3kohm""#)?;
    let exact = with_resistor(
        r#"value="562ohm", power="130mW", mpn="TNPW0402562RBEED", manufacturer="Vishay""#,
    )?;
    let has = |board: &str, field: &str| board.contains(&format!("(property \"{field}\""));

    let (_, board) = plan(&generic, &fs::read_to_string(&pcb)?, dir)?;
    let path = r#"(property "Path" "R17.R""#;
    let note = r#"(property "Bench Note" "keep" (at 0 0 0) (layer "F.SilkS") (hide yes)
        (uuid "11111111-2222-3333-4444-555555555555")
        (effects (font (size 1.27 1.27) (thickness 0.15))))"#;
    assert!(board.contains(path));
    fs::write(&pcb, board.replacen(path, &format!("{note} {path}"), 1))?;
    let board = saved_by_kicad(&pcb)?;
    assert_eq!(plan(&generic, &board, dir)?.0, "");

    let (_, chosen) = plan(&exact, &board, dir)?;
    assert!(has(&chosen, "Power") && chosen.contains("TNPW0402562RBEED"));
    fs::write(&pcb, &chosen)?;
    assert_same_board(&chosen, &saved_by_kicad(&pcb)?, "with a part number");
    for sync_footprints in [false, true] {
        let options = PlanOptions { sync_footprints };
        let again = sync(&generic, &chosen, dir, options)?.text;
        assert_same_board(&again, &board, "generic again");
    }

    // Every field with another UUID, as syncs before the marks left them.
    let mut nth = 0;
    let id = regex::Regex::new(r#"(?m)^(\t\t\(property (?:.*\n){1,4}?\t\t\t\(uuid ")[^"]+"#)?;
    let unmarked = id.replace_all(&chosen, |found: &regex::Captures<'_>| {
        nth += 1;
        format!("{}00000000-0000-4000-8000-{nth:012}", &found[1])
    });
    assert!(
        plan(&generic, &unmarked, dir)?
            .1
            .contains("TNPW0402562RBEED")
    );
    let (oplog, marked) = plan(&exact, &unmarked, dir)?;
    assert!(
        oplog.lines().all(|op| op.starts_with("FP_MARK ")),
        "{oplog}"
    );
    assert_eq!(oplog.lines().count(), footprints(&board).len(), "{oplog}");
    assert_eq!(plan(&exact, &marked, dir)?.0, "");
    let (_, again) = plan(&generic, &marked, dir)?;
    assert!(!again.contains("TNPW0402562RBEED") && !has(&again, "Power"));
    assert!(has(&again, "Bench Note"));
    Ok(())
}

/// A field the library also has is the library's again when the netlist drops
/// it, as on a board that never had the netlist's.
#[test]
fn a_dropped_field_of_the_library_has_the_librarys_value() -> Result<()> {
    let temp = fixture("simple")?;
    let library = temp.path().join("eda/BMI270.kicad_mod");
    let text = fs::read_to_string(&library)?;
    let field = r#"(property "Rating" "library" (at 1 2 0) (layer "F.Fab") (hide yes)
        (effects (font (size 1 1) (thickness 0.15)))))"#;
    fs::write(
        &library,
        format!("{}{field}", &text[..text.rfind(')').unwrap()]),
    )?;
    let pcb = layout(temp.path(), "MyBoard")?.pcb_file;
    let dir = pcb.parent().unwrap();
    let without = schematic(temp.path(), "MyBoard")?;
    let board = fs::read_to_string(&pcb)?;
    assert!(board.contains(r#"(property "Rating" "library""#));

    let module = temp.path().join("BMI270.zen");
    let source = fs::read_to_string(&module)?;
    let set = "name=\"IC\",\n    properties={\"Rating\": \"netlist\"},";
    fs::write(&module, source.replacen("name=\"IC\",", set, 1))?;
    let with = schematic(temp.path(), "MyBoard")?;
    let (_, set) = plan(&with, &board, dir)?;
    assert!(set.contains(r#"(property "Rating" "netlist""#));
    for sync_footprints in [false, true] {
        let options = PlanOptions { sync_footprints };
        let again = sync(&without, &set, dir, options)?.text;
        assert_same_board(&again, &board, "the library's again");
    }
    Ok(())
}

/// Someone renames a field of the netlist's in KiCad, which keeps its UUID.
/// The renamed field is theirs, and the netlist's comes back beside it with a
/// UUID of its own.
#[test]
fn a_renamed_field_does_not_share_its_uuid() -> Result<()> {
    let temp = fixture("simple")?;
    let pcb = layout(temp.path(), "MyBoard")?.pcb_file;
    let dir = pcb.parent().unwrap();
    let schematic = schematic(temp.path(), "MyBoard")?;
    let board = fs::read_to_string(&pcb)?;
    let mpn = r#"(property "Mpn" "BMI270""#;
    let theirs = r#"(property "Assembly Note" "BMI270""#;
    let renamed = board.replacen(mpn, theirs, 1);
    assert_ne!(renamed, board);
    let id = regex::Regex::new(r#"\(uuid "([^"]+)"\)"#)?;
    for sync_footprints in [false, true] {
        let options = PlanOptions { sync_footprints };
        let after = sync(&schematic, &renamed, dir, options)?.text;
        assert!(after.contains(mpn) && after.contains(theirs));
        let ids: Vec<&str> = id
            .captures_iter(&after)
            .map(|id| id.get(1).unwrap().as_str())
            .collect();
        assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), ids.len());
        assert_eq!(sync(&schematic, &after, dir, options)?.oplog(), "");
    }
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

/// The two nets of a module change places. The routing between its pads goes
/// with them, as it does when KiCad loads the board, and to where KiCad
/// saves the tracks of each net. The other module's routing stays as it is.
#[test]
fn copper_follows_the_net_of_the_pads_it_joins() -> Result<()> {
    let temp = fixture("tracks")?;
    let pcb = layout(temp.path(), "Board")?.pcb_file;
    let dir = pcb.parent().unwrap();
    let board = fs::read_to_string(&pcb)?;
    let source = fs::read_to_string(temp.path().join("Board.zen"))?;
    let swapped = source.replace("\"M1\", P1=P1, P2=P2", "\"M1\", P1=P2, P2=P1");
    assert_ne!(swapped, source);
    let swapped = schematic_of(temp.path(), &swapped)?;

    let (oplog, synced) = plan(&swapped, &board, dir)?;
    let pads = oplog
        .lines()
        .filter(|op| op.starts_with("PAD_NET path=M1."));
    assert_eq!((pads.count(), oplog.lines().count()), (4, 4), "{oplog}");
    // The net of each track and via, by its UUID.
    let nets = |board: &str| -> BTreeMap<String, String> {
        let said = regex::Regex::new(r#"(?s)\(net "([^"]*)"\).*\(uuid "([^"]+)"\)"#).unwrap();
        let tracks = tracks(board);
        let found = tracks.iter().filter_map(|track| said.captures(track));
        found
            .map(|found| (found[2].to_string(), found[1].to_string()))
            .collect()
    };
    let (before, after) = (nets(&board), nets(&synced));
    let other = |net: &str| ["BOARD_ONE", "BOARD_TWO"][usize::from(net == "BOARD_ONE")];
    let moved = before.iter().filter(|(uuid, net)| after[*uuid] != **net);
    assert!(moved.clone().all(|(uuid, net)| after[uuid] == other(net)));
    assert_eq!(moved.count(), before.len() / 2);

    fs::write(&pcb, &synced)?;
    assert_same_board(&synced, &saved_by_kicad(&pcb)?, "swapped");
    assert_eq!(plan(&swapped, &synced, dir)?.0, "");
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

/// The UUIDs that more than one item of `board` has.
fn repeated_uuids(board: &str) -> Vec<String> {
    let uuid = regex::Regex::new(r#"\(uuid "([^"]+)"\)"#).unwrap();
    let mut seen = BTreeSet::new();
    let uuids = uuid.captures_iter(board).map(|found| found[1].to_string());
    uuids.filter(|uuid| !seen.insert(uuid.clone())).collect()
}

/// The schematic of the board source `source`, evaluated next to the fixture's own.
fn schematic_of(dir: &Path, source: &str) -> Result<Schematic> {
    fs::write(dir.join("Edited.zen"), source)?;
    schematic(dir, "Edited")
}

/// The source of the complex fixture's board without its module M2.
fn without_m2(dir: &Path) -> Result<String> {
    let source = fs::read_to_string(dir.join("Board.zen"))?;
    let kept = source.lines().filter(|line| !line.contains("\"M2\""));
    Ok(kept.map(|line| format!("{line}\n")).collect())
}

/// A new item's UUID is a hash of its name, and the board can hold what was
/// made under that name before: the routing of a module that left the
/// netlist stays, and a footprint renamed with `moved()` keeps its UUID.
#[test]
fn nothing_added_takes_a_uuid_the_board_has() -> Result<()> {
    let temp = fixture("complex")?;
    let pcb = layout(temp.path(), "Board")?.pcb_file;
    let dir = pcb.parent().unwrap();
    let full = schematic(temp.path(), "Board")?;
    let less = schematic_of(temp.path(), &without_m2(temp.path())?)?;
    let (_, left) = plan(&less, &fs::read_to_string(&pcb)?, dir)?;
    let (ops, back) = plan(&full, &left, dir)?;
    assert!(ops.contains("LAYOUT_COPY path=M2"), "{ops}");
    assert_eq!(repeated_uuids(&back), Vec::<String>::new());
    assert_eq!(plan(&full, &back, dir)?.0, "");

    let temp = fixture("moved")?;
    layout(temp.path(), "Board")?;
    let pcb = layout(temp.path(), "Board_renamed")?.pcb_file;
    let resistor = |name: &str| {
        format!("Resistor(name=\"{name}\", P1=vcc, P2=gnd, package=\"0603\", value=\"10k\")\n")
    };
    let source = format!(
        "Resistor = Module(\"@stdlib/generics/Resistor.zen\")\n\
         vcc = Power(\"VCC\")\ngnd = Ground(\"GND\")\n{}{}\
         Layout(name=\"Board\", path=\"build/\")\n",
        resistor("NewModule"),
        resistor("OldModule")
    );
    let both = schematic_of(temp.path(), &source)?;
    let (ops, board) = plan(&both, &fs::read_to_string(&pcb)?, pcb.parent().unwrap())?;
    assert!(ops.starts_with("FP_ADD path=OldModule.R"), "{ops}");
    assert_eq!(repeated_uuids(&board), Vec::<String>::new());
    Ok(())
}

/// A designer enters a module's group in KiCad and groups one of its
/// footprints there. The footprint is still inside the module's group, so
/// sync leaves it in the designer's. A board that lists the footprint in
/// both groups, which KiCad reads as one of them, gets it in the module's,
/// and the designer's group, left with nothing, goes as it does in KiCad.
#[test]
fn a_group_the_designer_makes_inside_a_module_group_stays() -> Result<()> {
    let temp = fixture("complex")?;
    let pcb = layout(temp.path(), "Board")?.pcb_file;
    let board = fs::read_to_string(&pcb)?;
    let schematic = schematic(temp.path(), "Board")?;
    let mut placed = footprints(&board).into_values();
    let r1 = placed.find(|p| p.path == "M1.S1.R1.R").unwrap().uuid;
    let r1 = format!("\"{r1}\"");
    let mine = "\"9c1b2f0e-0000-4000-8000-000000000001\"";
    let (head, groups) = board.split_at(board.find("\t(group ").unwrap());
    let made = format!("\t(group \"\"\n\t\t(uuid {mine})\n\t\t(members {r1})\n\t)\n");

    let inside = format!("{head}{made}{}", groups.replace(&r1, mine));
    let (ops, _) = plan(&schematic, &inside, pcb.parent().unwrap())?;
    assert_eq!(ops, "");

    let in_both = format!("{head}{made}{groups}");
    let (ops, text) = plan(&schematic, &in_both, pcb.parent().unwrap())?;
    assert_eq!(ops, "GR_REMOVE path=\n");
    let listed = items(&text, &["group"]);
    let listed: Vec<&String> = listed.iter().filter(|group| group.contains(&r1)).collect();
    assert!(
        matches!(listed[..], [group] if group.contains("\"M1.S1\"")),
        "{listed:?}"
    );
    Ok(())
}

/// A designer duplicates a footprint in KiCad, and later its component
/// leaves the netlist: both footprints go in one sync.
#[test]
fn every_footprint_of_a_component_that_left_goes() -> Result<()> {
    let temp = fixture("complex")?;
    let pcb = layout(temp.path(), "Board")?.pcb_file;
    let board = fs::read_to_string(&pcb)?;
    let dir = pcb.parent().unwrap();
    let footprint = items(&board, &["footprint"]);
    let footprint = footprint.iter().find(|f| f.contains("\"M2.S2.R2.R\""));
    let footprint = footprint.expect("the footprint of M2.S2.R2");
    let uuid = regex::Regex::new(r#"\(uuid "[0-9a-f]{8}"#).unwrap();
    let copy = uuid.replace_all(footprint, "(uuid \"ffffffff");
    let copied = board.replace(footprint, &format!("{footprint}\n\t{copy}"));
    assert_eq!(repeated_uuids(&copied), Vec::<String>::new());

    let less = schematic_of(temp.path(), &without_m2(temp.path())?)?;
    let (ops, text) = plan(&less, &copied, dir)?;
    assert_eq!(ops.matches("FP_REMOVE path=M2.").count(), 5, "{ops}");
    assert_eq!(plan(&less, &text, dir)?.0, "");
    Ok(())
}

/// A module with one child is not a group, so the group of a module inside
/// such a wrapper has no group for its parent. It is a member of the nearest
/// group around it, as the footprints of the wrapper are.
#[test]
fn a_group_is_inside_the_nearest_group_around_it() -> Result<()> {
    let temp = fixture("complex")?;
    let io = "P1 = io(Net)\nP2 = io(Net)\n";
    let wrapper = "Submodule = Module(\"Submodule.zen\")\nSubmodule(name=\"S\", P1=P1, P2=P2)\n";
    fs::write(temp.path().join("Wrapper.zen"), format!("{io}{wrapper}"))?;
    let outer = "Wrapper = Module(\"Wrapper.zen\")\nWrapper(name=\"W1\", P1=P1, P2=P2)\n\
                 Wrapper(name=\"W2\", P1=P1, P2=P2)\n";
    fs::write(temp.path().join("Outer.zen"), format!("{io}{outer}"))?;
    let source = "Outer = Module(\"Outer.zen\")\nOuter(name=\"M\", P1=Net(\"A\"), P2=Net(\"B\"))\n\
                  Layout(name=\"Nested\", path=\"build/nested\")\n";
    fs::write(temp.path().join("Nested.zen"), source)?;
    let board = fs::read_to_string(layout(temp.path(), "Nested")?.pcb_file)?;

    let groups = items(&board, &["group"]);
    let group = |name: &str| {
        let named = format!("(group \"{name}\"");
        let found = groups.iter().find(|group| group.starts_with(&named));
        found.unwrap_or_else(|| panic!("no group {name} among {groups:?}"))
    };
    assert!(
        !groups
            .iter()
            .any(|group| group.starts_with("(group \"M.W1\""))
    );
    let uuid = regex::Regex::new(r#"\(uuid "([^"]+)"\)"#).unwrap();
    for inner in ["M.W1.S", "M.W2.S"] {
        let inner = &uuid.captures(group(inner)).unwrap()[1];
        assert!(group("M").contains(inner), "{}", group("M"));
    }
    Ok(())
}

/// A board can hold two groups named as one module: an older sync made a
/// second one, or the designer copied the group. The module keeps the one
/// that holds the most, which takes what the other holds: here a group the
/// designer made around one of the module's footprints.
#[test]
fn groups_named_as_one_module_become_one() -> Result<()> {
    let temp = fixture("complex")?;
    let pcb = layout(temp.path(), "Board")?.pcb_file;
    let board = fs::read_to_string(&pcb)?;
    let dir = pcb.parent().unwrap();
    let schematic = schematic(temp.path(), "Board")?;
    let mut placed = footprints(&board).into_values();
    let r1 = placed.find(|p| p.path == "M1.S1.R1.R").unwrap().uuid;
    let r1 = format!("\"{r1}\"");
    let mine = "\"9c1b2f0e-0000-4000-8000-000000000001\"";
    let twin = "\"9c1b2f0e-0000-4000-8000-000000000002\"";
    // The other group also lists something the board no longer has.
    let gone = "\"9c1b2f0e-0000-4000-8000-000000000003\"";
    let (head, groups) = board.split_at(board.find("\t(group ").unwrap());
    let made = format!(
        "\t(group \"\"\n\t\t(uuid {mine})\n\t\t(members {r1})\n\t)\n\
         \t(group \"M1.S1\"\n\t\t(uuid {twin})\n\t\t(members {mine} {gone})\n\t)\n"
    );
    let groups = groups.replace(&format!("{r1} "), "");
    let split = format!("{head}{made}{}", groups.replace(&format!(" {r1}"), ""));

    let (ops, text) = plan(&schematic, &split, dir)?;
    assert_eq!(
        ops,
        "GR_REMOVE path=M1.S1\nGR_MEMBERS path=M1.S1 add=1 remove=0\n"
    );
    let listed = items(&text, &["group"]);
    let holds = |uuid: &str| -> Vec<&str> {
        let holding = listed.iter().filter(|group| group.contains(uuid));
        holding.map(|group| group.lines().next().unwrap()).collect()
    };
    assert_eq!(holds(&r1), ["(group \"\""]);
    assert_eq!(holds(mine), ["(group \"\"", "(group \"M1.S1\""]);
    assert!(!text.contains(twin) && !text.contains(gone));
    assert_eq!(plan(&schematic, &text, dir)?.0, "");
    Ok(())
}

/// The group of a module the view puts in no group is the board's. In a
/// group the designer made inside a module's group it would be inside that
/// module, and as here, where the outer group is another of its own name
/// that sync folds into it, inside itself: it leaves the designer's group,
/// which is left with nothing and goes.
#[test]
fn a_module_group_does_not_end_inside_itself() -> Result<()> {
    let temp = fixture("complex")?;
    let pcb = layout(temp.path(), "Board")?.pcb_file;
    let board = fs::read_to_string(&pcb)?;
    let dir = pcb.parent().unwrap();
    let schematic = schematic(temp.path(), "Board")?;
    let groups = items(&board, &["group"]);
    let m1 = groups
        .iter()
        .find(|group| group.starts_with("(group \"M1\""));
    let uuid = regex::Regex::new(r#"\(uuid ("[^"]+")\)"#).unwrap();
    let m1 = &uuid.captures(m1.unwrap()).unwrap()[1];
    let mine = "\"9c1b2f0e-0000-4000-8000-000000000001\"";
    let twin = "\"9c1b2f0e-0000-4000-8000-000000000002\"";
    let (head, rest) = board.split_at(board.find("\t(group ").unwrap());
    let made = format!(
        "\t(group \"\"\n\t\t(uuid {mine})\n\t\t(members {m1})\n\t)\n\
         \t(group \"M1\"\n\t\t(uuid {twin})\n\t\t(members {mine})\n\t)\n"
    );

    let (ops, text) = plan(&schematic, &format!("{head}{made}{rest}"), dir)?;
    assert_eq!(ops, "GR_REMOVE path=M1\nGR_REMOVE path=\n");
    let groups = items(&text, &["group"]);
    let holding = groups.iter().filter(|group| group.contains(m1));
    assert_eq!(holding.count(), 1, "only the group itself names its UUID");
    assert_eq!(plan(&schematic, &text, dir)?.0, "");
    Ok(())
}

/// KiCad saves a board without the shapes it has twice, and still lists
/// them in their groups. A group lists only what the board has, and a group
/// that lists nothing else goes, as both do when KiCad loads the board.
#[test]
fn a_group_lists_only_what_the_board_has() -> Result<()> {
    let temp = fixture("complex")?;
    let pcb = layout(temp.path(), "Board")?.pcb_file;
    let board = fs::read_to_string(&pcb)?;
    let dir = pcb.parent().unwrap();
    let schematic = schematic(temp.path(), "Board")?;
    let gone = "\"9c1b2f0e-0000-4000-8000-000000000001\"";
    let (head, groups) = board.split_at(board.find("\t(group ").unwrap());
    let made = format!(
        "\t(group \"\"\n\t\t(uuid \"9c1b2f0e-0000-4000-8000-000000000002\")\n\t\t(members {gone})\n\t)\n"
    );
    let listed = groups.replacen("(members ", &format!("(members {gone} "), 1);

    let (ops, text) = plan(&schematic, &format!("{head}{made}{listed}"), dir)?;
    assert_eq!(ops.lines().count(), 2, "{ops}");
    assert!(
        ops.starts_with("GR_REMOVE path=\nGR_MEMBERS path="),
        "{ops}"
    );
    assert!(ops.ends_with(" add=0 remove=1\n"), "{ops}");
    assert_eq!(text, board);
    Ok(())
}
