#![cfg(not(target_os = "windows"))]

use std::{fs, path::Path};

use pcb_test_utils::sandbox::Sandbox;

const PANEL: &str = include_str!("../../pcb-interposer/tests/assets/module-panel.xml");

/// Design rules an earlier run wrote do not outlive a run that needs
/// none: KiCad would hold the new board to them.
#[test]
fn interposer_drops_stale_design_rules() {
    let mut sandbox = Sandbox::new();
    sandbox.write("panel.xml", PANEL);
    let root = sandbox.default_cwd().to_path_buf();
    let mut run = |layers: &str| {
        let output = sandbox
            .run(
                "pcbc",
                [
                    "ipc2581",
                    "interposer",
                    "panel.xml",
                    "-o",
                    "out.kicad_pcb",
                    "--bed",
                    "switchyard-rev1",
                    "--interposer-id",
                    "433",
                    "--mux-swd",
                    "--layers",
                    layers,
                ],
            )
            .stderr_to_stdout()
            .stdout_capture()
            .unchecked()
            .run()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    };
    run("4-signal");
    assert!(root.join("out.kicad_dru").exists());
    run("4");
    assert!(!root.join("out.kicad_dru").exists());
}

/// The module panel with `grid` in place of its 21 boards, on a sheet of
/// `size` mm: fewer pogos to find a place for and fewer footprints to sync.
fn panel(size: [u32; 2], grid: &str) -> String {
    let array = PANEL.find("<Step name=\"array\">").unwrap();
    let (boards, array) = PANEL.split_at(array);
    let swap = |text: &str, from: &str, to: &str| {
        assert!(text.contains(from), "{from}");
        text.replace(from, to)
    };
    let array = swap(array, r#"x="145.0" y="207.0""#, r#"x="87.5" y="71.5""#);
    let array = swap(&array, r#"x="3.0" y="3.0""#, r#"x="17.5" y="2.5""#);
    let array = swap(&array, "\"148.0\"", &format!("\"{}\"", size[0]));
    let array = swap(&array, "\"210.0\"", &format!("\"{}\"", size[1]));
    let module = r#"x="20.0" y="12.0" nx="3" ny="7" dx="44.0" dy="28.0""#;
    boards.to_string() + &swap(&array, module, grid)
}

/// Twelve boards on the bed's own sheet, which has eight cells.
fn twelve_boards() -> String {
    panel([105, 74], r#"x="7" y="8" nx="4" ny="3" dx="26" dy="21""#)
}

/// One board on an A6 sheet, which is laid over the bed's zone and may
/// have a front strip. The interposer is x 0 to 148, y -31 to 74 mm.
fn one_board() -> String {
    panel([105, 148], r#"x="20" y="12" nx="1" ny="1" dx="0" dy="0""#)
}

/// One run of `pcbc ipc2581 interposer panel.xml`: whether it succeeded,
/// its stdout and its stderr.
fn interposer(sandbox: &mut Sandbox, args: &str) -> (bool, String, String) {
    let args =
        format!("ipc2581 interposer panel.xml --bed switchyard-rev1 --layers 4-signal {args}");
    let output = sandbox
        .run("pcbc", args.split_whitespace())
        .stdout_capture()
        .stderr_capture()
        .unchecked()
        .run()
        .unwrap();
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    (
        output.status.success(),
        text(output.stdout),
        text(output.stderr),
    )
}

/// The generator writes its own footprints, and the first sync replaces
/// every one with its library's without moving, adding or dropping any. A
/// second run finds nothing left to do.
#[test]
fn a_generated_project_syncs_to_its_libraries_and_builds() {
    let mut sandbox = Sandbox::new();
    sandbox.write("panel.xml", twelve_boards());
    let project = sandbox.default_cwd().join("fixture");
    let args = "--interposer-id 433 --mux-swd --project fixture";

    let (ok, _, stderr) = interposer(&mut sandbox, args);
    assert!(ok, "{stderr}");
    assert!(stderr.contains("12 boards share 4 cells"), "{stderr}");
    assert!(!stderr.contains("keeps the outline"), "{stderr}");

    let footprints = 12 * 6 + 128 + 9 + 3;
    let log = fs::read_to_string(project.join("layout/layout.log")).unwrap();
    let ops = |op: &str| log.lines().filter(|line| line.starts_with(op)).count();
    assert_eq!(ops("FP_REPLACE "), footprints, "{log}");
    assert_eq!((ops("FP_ADD "), ops("FP_REMOVE ")), (0, 0), "{log}");
    let board = project.join("layout/fixture.kicad_pcb");
    let synced = fs::read_to_string(&board).unwrap();
    assert_eq!(synced.matches("\n\t(footprint \"").count(), footprints);
    assert!(!synced.to_lowercase().contains("(footprint \"interposer:"));

    let build = sandbox
        .run("pcbc", ["build", "fixture/fixture.zen"])
        .stderr_to_stdout()
        .stdout_capture()
        .unchecked()
        .run()
        .unwrap();
    let said = String::from_utf8_lossy(&build.stdout);
    assert!(build.status.success(), "{said}");

    let source = fs::read(project.join("fixture.zen")).unwrap();
    let (ok, stdout, stderr) = interposer(&mut sandbox, args);
    assert!(ok, "{stderr}");
    assert!(stdout.contains("Keeping "), "{stdout}");
    assert!(source == fs::read(project.join("fixture.zen")).unwrap());
    assert!(synced == fs::read_to_string(&board).unwrap());
}

/// The project a first run with `front_strip` would write, with a resistor
/// R1 added by hand between two of the board's nets, not yet synced.
fn project_with_a_part(sandbox: &mut Sandbox, front_strip: f64) {
    sandbox.write("panel.xml", one_board());
    let options = pcb_interposer::Options {
        layers: pcb_interposer::Layers::FourSignal,
        bed: pcb_interposer::Bed::SwitchyardRev1,
        interposer_id: Some(433),
        share: pcb_interposer::Share::Bed,
        front_strip,
        ..Default::default()
    };
    let panel = sandbox.default_cwd().join("panel.xml");
    for (path, text) in pcb_interposer::project(&panel, &options, "fixture").unwrap() {
        let marker = "# Parts added by hand go below this line.\n";
        assert_eq!(text.contains(marker), path == "fixture.zen", "{path}");
        let part = "Resistor = Module(\"@stdlib/generics/Resistor.zen\")\n\
             Resistor(name=\"R1\", value=\"0ohm\", package=\"0402\", P1=BUS7_TP4, P2=BUS7_TP5)\n";
        let text = text.replace(marker, &format!("{marker}{part}"));
        sandbox.write(Path::new("fixture").join(path), text);
    }
}

/// Where R1 is in the text of a board: the `x y` of its `(at x y)`.
fn r1(board: &str) -> &str {
    let (_, part) = board.split_once(":R_0402_1005Metric\"\n").unwrap();
    let (_, at) = part.split_once("\n\t\t(at ").unwrap();
    at.split_once(')').unwrap().0
}

/// A project keeps its outline and its parts stay where somebody put them.
/// Asking for a strip the board was not written with gives a part no room,
/// and a part under the shroud stops routing before anything is changed.
#[test]
fn a_part_without_a_strip_is_somebodys_to_place() {
    let mut sandbox = Sandbox::new();
    project_with_a_part(&mut sandbox, 0.0);
    let layout = sandbox.default_cwd().join("fixture/layout");
    let board = layout.join("fixture.kicad_pcb");
    let args = "--interposer-id 433 --mux-swd --project fixture";

    let (ok, stdout, stderr) = interposer(&mut sandbox, &format!("{args} --front-strip 12"));
    assert!(!ok && !stdout.contains("Placed"), "{stdout}");
    for said in [
        "keeps the outline it was written with",
        "no room on the interposer for R1:",
        "upper shroud covers",
        "write a new project for one",
    ] {
        assert!(stderr.contains(said), "{said}: {stderr}");
    }
    // R1 is where the sync put it, beside the board.
    let synced = fs::read_to_string(&board).unwrap();
    let mm: Vec<f64> = r1(&synced).split(' ').map(|v| v.parse().unwrap()).collect();
    let added = format!(
        "FP_ADD path=R1.R x={:.0} y={:.0} ",
        mm[0] * 1e6,
        mm[1] * 1e6
    );
    let log = fs::read_to_string(layout.join("layout.log")).unwrap();
    assert!(log.contains(&added), "{added}: {log}");

    let track = "\t(segment\n\t\t(start 20 20)\n\t\t(end 30 20)\n\t\t(width 0.25)\n\t\t(layer \"F.Cu\")\n\t\t\
         (net \"GND\")\n\t\t(uuid \"11111111-2222-4333-8444-555555555555\")\n\t)\n";
    let first = "\t(segment\n";
    assert!(synced.contains(first));
    let placed = synced
        .replacen(first, &format!("{track}{first}"), 1)
        .replacen(&format!("(at {})", r1(&synced)), "(at 10 -20)", 1);
    assert_eq!(r1(&placed), "10 -20");
    fs::write(&board, placed).unwrap();
    let unchanged = || {
        let now = fs::read_to_string(&board).unwrap();
        assert!(now.contains("11111111-2222-4333-8444-555555555555"));
        assert_eq!(r1(&now), "10 -20");
    };

    let under = "R1 (x 9.0 to 11.0, y -20.5 to -19.5 mm) on the top face under";
    let (ok, _, stderr) = interposer(&mut sandbox, &format!("{args} --route"));
    assert!(!ok && stderr.contains(under), "{stderr}");
    assert!(stderr.contains("--allow-under-shroud"), "{stderr}");
    assert!(!stderr.contains("keeps the outline"), "{stderr}");
    unchanged();

    let (ok, _, stderr) = interposer(&mut sandbox, args);
    assert!(ok, "{stderr}");
    assert!(stderr.contains(&format!("warning: {under}")), "{stderr}");
    unchanged();
}

/// A strip the project was written with takes an added part.
#[test]
fn a_front_strip_takes_an_added_part() {
    let mut sandbox = Sandbox::new();
    project_with_a_part(&mut sandbox, 12.0);
    let args = "--interposer-id 433 --mux-swd --project fixture --front-strip 12";
    let (ok, stdout, stderr) = interposer(&mut sandbox, args);
    assert!(ok, "{stderr}");
    assert!(!stderr.contains("warning:"), "{stderr}");
    let (_, at) = stdout.split_once("✓ Placed R1 at (").expect(&stdout);
    let (x, y) = at.split_once(')').unwrap().0.split_once(", ").unwrap();
    // In front of the sheet, which starts at y -31.
    let at: f64 = y.parse().unwrap();
    assert!((-43.0..=-31.0).contains(&at), "{at}");
    let board = sandbox
        .default_cwd()
        .join("fixture/layout/fixture.kicad_pcb");
    let board = fs::read_to_string(board).unwrap();
    let place = |at: &str| -> Vec<f64> { at.split(' ').map(|v| v.parse().unwrap()).collect() };
    assert_eq!(place(r1(&board))[..2], place(&format!("{x} {y}")));
}

/// `--check` reports and builds nothing: stdout is the report alone, the
/// exit status its verdict, and `--check-warn` lets through the finding it
/// names and no other.
#[test]
fn a_check_reports_what_goes_untested_and_writes_nothing() {
    let mut sandbox = Sandbox::new();
    sandbox.cwd("check").write("panel.xml", twelve_boards());

    let (ok, stdout, stderr) = interposer(&mut sandbox, "--interposer-id 433 --mux-swd --check");
    assert!(ok, "{stderr}");
    assert!(stdout.contains("12 of 12 boards tested"), "{stdout}");
    assert!(stdout.ends_with("no findings\n"), "{stdout}");

    // Without sharing, the bed's eight cells test eight boards.
    let json = |stdout: &str| -> serde_json::Value { serde_json::from_str(stdout).expect(stdout) };
    let untested = |report: &serde_json::Value, severity: &str| {
        let tested = report["tested"]["boards_tested"].as_array().unwrap();
        assert_eq!(tested.len(), 8, "{report}");
        let findings = report["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1, "{report}");
        assert_eq!(findings[0]["code"], "ict.untested");
        assert_eq!(findings[0]["severity"], severity);
    };
    let (ok, stdout, _) = interposer(&mut sandbox, "--interposer-id 433 --check json");
    let report = json(&stdout);
    assert!(!ok);
    assert_eq!(report["verdict"], "fail");
    untested(&report, "error");

    let warn = "--order DO-AB123 --check json --check-warn ict.untested";
    let (ok, stdout, stderr) = interposer(&mut sandbox, warn);
    let report = json(&stdout);
    assert!(ok, "{stderr}");
    assert_eq!(report["verdict"], "pass");
    untested(&report, "warning");

    let other = "--interposer-id 433 --check --check-warn ict.pitch";
    let (ok, stdout, _) = interposer(&mut sandbox, other);
    assert!(!ok);
    assert!(stdout.starts_with("error: ict.untested: "), "{stdout}");

    let build = "--interposer-id 433 --mux-swd -o out.kicad_pcb --check-warn ict.untested";
    let (ok, _, stderr) = interposer(&mut sandbox, build);
    assert!(!ok);
    assert!(stderr.contains("--check-warn is for --check"), "{stderr}");

    let files = fs::read_dir(sandbox.default_cwd()).unwrap();
    let files: Vec<_> = files.map(|file| file.unwrap().file_name()).collect();
    assert_eq!(files, ["panel.xml"]);
}
