#![cfg(not(target_os = "windows"))]

use pcb_test_utils::sandbox::Sandbox;

const PANEL: &str = include_str!("../../pcb-interposer/tests/assets/module-panel.xml");

const ARGS: [&str; 12] = [
    "ipc2581",
    "interposer",
    "panel.xml",
    "--project",
    "fixture",
    "--bed",
    "switchyard-rev1",
    "--interposer-id",
    "433",
    "--mux-swd",
    "--layers",
    "4-signal",
];

/// A generated project is an ordinary Zener board: it builds, its layout
/// is the generated board with the library's footprints where the
/// generator put its own, and running the generator again changes nothing.
#[test]
fn interposer_project_builds_and_stays_in_sync() {
    let mut sandbox = Sandbox::new();
    sandbox.write("panel.xml", PANEL);
    let root = sandbox.default_cwd().to_path_buf();
    let read = |path: &str| std::fs::read_to_string(root.join(path)).unwrap();

    let output = sandbox
        .run("pcbc", ARGS)
        .stderr_to_stdout()
        .stdout_capture()
        .unchecked()
        .run()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(output.status.success(), "{text}");
    assert!(text.contains("21 boards share 7 cells"), "{text}");

    // The sync took every generated footprint for its component and put
    // the library's in its place: none added beside the board.
    let log = read("fixture/layout/layout.log");
    let count = |op: &str| log.lines().filter(|line| line.starts_with(op)).count();
    assert_eq!(count("FP_REPLACE"), 21 * 6 + 128 + 9 + 3, "{log}");
    assert_eq!(count("FP_ADD"), 0, "{log}");
    assert_eq!(count("FP_REMOVE"), 0, "{log}");
    let board = read("fixture/layout/fixture.kicad_pcb");
    assert_eq!(
        board.matches("\n\t(footprint ").count(),
        21 * 6 + 128 + 9 + 3
    );
    assert!(!board.contains("(footprint \"Interposer:"));

    let build = sandbox
        .run("pcbc", ["build", "fixture/fixture.zen"])
        .stderr_to_stdout()
        .stdout_capture()
        .unchecked()
        .run()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stdout)
    );

    // Again: the source is kept, and the layout already matches it.
    let source = read("fixture/fixture.zen");
    let output = sandbox
        .run("pcbc", ARGS)
        .stderr_to_stdout()
        .stdout_capture()
        .unchecked()
        .run()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(output.status.success(), "{text}");
    assert!(text.contains("Keeping"), "{text}");
    assert_eq!(read("fixture/fixture.zen"), source);
    assert_eq!(read("fixture/layout/fixture.kicad_pcb"), board);
}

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

/// A part added to the project keeps out from under the fixture's upper
/// shroud, which is solid but for the spring pins' holes: it goes on a
/// front strip, or nowhere when the shroud covers the whole board, and
/// one somebody put under the shroud stops routing until they say the
/// shroud is cut to clear it. A project's board is the one its layout
/// has: a strip asked for later is not on it, and a run that stops leaves
/// the routing it found. Every run names the parts under the shroud, and
/// one with no room on a strip says so, not that the board has none.
#[test]
fn interposer_keeps_added_parts_from_under_the_shroud() {
    const PART: &str = "\nResistor = Module(\"@stdlib/generics/Resistor.zen\")\n\
        Resistor(name=\"R1\", value=\"0ohm\", package=\"0402\", P1=BUS6_TP4, P2=BUS6_TP5)\n";
    const MARKER: &str = "# Parts added by hand go below this line.\n";

    let mut sandbox = Sandbox::new();
    sandbox.write("panel.xml", PANEL);
    let root = sandbox.default_cwd().to_path_buf();
    let mut run = |project: &str, extra: &[&str]| {
        let args = ARGS
            .iter()
            .map(|arg| if *arg == "fixture" { project } else { arg })
            .chain(extra.iter().copied());
        let output = sandbox
            .run("pcbc", args)
            .stderr_to_stdout()
            .stdout_capture()
            .unchecked()
            .run()
            .unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).to_string(),
        )
    };
    let add_part = |project: &str| {
        let path = root.join(project).join(format!("{project}.zen"));
        let source = std::fs::read_to_string(&path).unwrap();
        assert_eq!(source.matches(MARKER).count(), 1);
        std::fs::write(&path, source.replace(MARKER, &format!("{MARKER}{PART}"))).unwrap();
    };

    // No strip: the shroud covers the whole interposer, so there is no
    // place to find.
    let (ok, text) = run("covered", &[]);
    assert!(ok, "{text}");
    assert!(!text.contains("keeps the outline"), "{text}");
    add_part("covered");
    let (ok, text) = run("covered", &[]);
    assert!(!ok, "{text}");
    assert!(text.contains("no room on the interposer for R1"), "{text}");
    assert!(text.contains("upper shroud covers"), "{text}");
    assert!(text.contains("write a new project for one"), "{text}");

    // A strip asked for now is not on the board the project has: still
    // no room, and no part put where the strip would be.
    let strip = ["--front-strip", "12"];
    let (ok, text) = run("covered", &strip);
    assert!(!ok, "{text}");
    assert!(
        text.contains("keeps the outline it was written with"),
        "{text}"
    );
    assert!(text.contains("no room on the interposer for R1"), "{text}");

    let board_path = root.join("covered/layout/covered.kicad_pcb");
    let move_part = |at: &str| {
        let board = std::fs::read_to_string(&board_path).unwrap();
        let start = board.find("(property \"Reference\" \"R1\"").unwrap();
        let footprint = board[..start].rfind("\n\t(footprint ").unwrap();
        let from = footprint + board[footprint..].find("\n\t\t(at ").unwrap();
        let to = from + board[from..].find(')').unwrap();
        let moved = format!("{}\n\t\t(at {at}{}", &board[..from], &board[to..]);
        std::fs::write(&board_path, moved).unwrap();
    };

    // Still beside the board, where the shroud overhangs its edge, the
    // part is under nothing: routing fails for want of room, as before.
    move_part("0 74.9");
    let (ok, text) = run("covered", &["--route"]);
    assert!(!ok, "{text}");
    assert!(text.contains("no room on the interposer for R1"), "{text}");
    assert!(!text.contains("on the top face under"), "{text}");

    // Over the edge, its pads reaching onto the board though their
    // centres are past it, the part is one somebody placed: routing stops
    // for the shroud over it, and leaves it where it is.
    move_part("0 74.1");
    let (ok, text) = run("covered", &["--route"]);
    assert!(!ok, "{text}");
    assert!(
        text.contains("R1 (x -1.0 to 1.0, y 73.6 to 74.6 mm)"),
        "{text}"
    );
    assert!(!text.contains("no room on the interposer"), "{text}");
    assert!(
        std::fs::read_to_string(&board_path)
            .unwrap()
            .contains("\n\t\t(at 0 74.1)"),
        "{text}"
    );

    // Somebody places it under the shroud all the same, and draws a
    // track: routing stops, and the track is still there.
    const TRACK: &str = "00000000-0000-4000-8000-00000000beef";
    move_part("-32 -70");
    let board = std::fs::read_to_string(&board_path).unwrap();
    let last = board.trim_end().rfind("\n)").unwrap();
    let board = format!(
        "{}\n\t(segment\n\t\t(start -32 -60)\n\t\t(end -30 -60)\n\t\t(width 0.25)\n\t\t\
         (layer \"F.Cu\")\n\t\t(net \"BUS6_TP4\")\n\t\t(uuid \"{TRACK}\")\n\t){}",
        &board[..last],
        &board[last..]
    );
    std::fs::write(&board_path, board).unwrap();
    let (ok, text) = run("covered", &["--route"]);
    assert!(!ok, "{text}");
    assert!(
        text.contains("R1 (x -33.0 to -31.0, y -70.5 to -69.5 mm)"),
        "{text}"
    );
    assert!(text.contains("--allow-under-shroud"), "{text}");
    assert!(
        std::fs::read_to_string(&board_path)
            .unwrap()
            .contains(TRACK),
        "{text}"
    );

    // A run that routes nothing, with nothing left to place, names the
    // part under the shroud all the same.
    let (ok, text) = run("covered", &[]);
    assert!(ok, "{text}");
    assert!(
        text.contains("warning: R1 (x -33.0 to -31.0, y -70.5 to -69.5 mm) on the top face under"),
        "{text}"
    );

    // A strip too narrow for the part: the board has one, so the advice
    // is a wider strip, not a strip.
    let narrow = ["--front-strip", "1"];
    let (ok, text) = run("narrow", &narrow);
    assert!(ok, "{text}");
    add_part("narrow");
    let (ok, text) = run("narrow", &narrow);
    assert!(!ok, "{text}");
    assert!(text.contains("no room on the interposer for R1"), "{text}");
    assert!(text.contains("a wider --front-strip"), "{text}");
    assert!(!text.contains("write a new project for one"), "{text}");

    // A strip in front of the panel is clear of the shroud: the part goes
    // there. The sheet's front edge is at y = -79.5.
    let (ok, text) = run("strip", &strip);
    assert!(ok, "{text}");
    add_part("strip");
    let (ok, text) = run("strip", &strip);
    assert!(ok, "{text}");
    let placed = text
        .lines()
        .find_map(|line| line.strip_prefix("✓ Placed R1 at ("))
        .unwrap_or_else(|| panic!("{text}"));
    let y: f64 = placed
        .split([',', ')'])
        .nth(1)
        .and_then(|y| y.trim().parse().ok())
        .unwrap_or_else(|| panic!("{placed}"));
    assert!((-91.5..-79.5).contains(&y), "{placed}");
}

/// `--check` builds nothing: it lists what the panel's test points get
/// wrong for the fixture the other options ask for, and fails when there
/// is anything. The module panel's 21 boards need `--mux-swd` to share
/// the bed's eight cells; without it one press tests eight.
#[test]
fn interposer_check_lists_findings_and_builds_nothing() {
    let mut sandbox = Sandbox::new();
    sandbox.write("panel.xml", PANEL);
    let root = sandbox.default_cwd().to_path_buf();
    let mut check = |args: &[&str]| {
        let output = sandbox
            .run(
                "pcbc",
                [
                    "ipc2581",
                    "interposer",
                    "panel.xml",
                    "--bed",
                    "switchyard-rev1",
                ]
                .iter()
                .chain(args),
            )
            .stdout_capture()
            .stderr_null()
            .unchecked()
            .run()
            .unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).to_string(),
        )
    };

    let (passed, text) = check(&["--mux-swd", "--check"]);
    assert!(passed, "{text}");
    assert!(text.contains("21 of 21 boards tested"), "{text}");
    assert!(text.ends_with("no findings\n"), "{text}");

    // The report is all a check writes to stdout, whatever else the
    // options have the command say.
    let (passed, text) = check(&["--mux-swd", "--order", "DO-AB123", "--check", "json"]);
    assert!(passed, "{text}");
    let report: serde_json::Value = serde_json::from_str(&text).expect("a JSON report");
    assert_eq!(report["verdict"], "pass");

    let (passed, text) = check(&["--check", "json"]);
    assert!(!passed, "{text}");
    let report: serde_json::Value = serde_json::from_str(&text).expect("a JSON report");
    assert_eq!(report["verdict"], "fail");
    assert_eq!(
        report["tested"]["boards_tested"].as_array().unwrap().len(),
        8
    );
    let findings = report["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{text}");
    assert_eq!(findings[0]["code"], "ict.untested");
    assert_eq!(findings[0]["severity"], "error");

    // Told to, it passes what it found as a warning, and says so.
    let (passed, text) = check(&["--check", "json", "--check-warn", "ict.untested"]);
    assert!(passed, "{text}");
    let report: serde_json::Value = serde_json::from_str(&text).expect("a JSON report");
    assert_eq!(report["verdict"], "pass");
    assert_eq!(report["findings"][0]["code"], "ict.untested");
    assert_eq!(report["findings"][0]["severity"], "warning");
    // Another code's warning leaves this one an error.
    let (passed, text) = check(&["--check", "--check-warn", "ict.pitch"]);
    assert!(!passed, "{text}");
    assert!(text.starts_with("error: ict.untested: "), "{text}");

    // It is the check's alone: a build takes no telling.
    let (passed, _) = check(&["--check-warn", "ict.untested", "-o", "out.kicad_pcb"]);
    assert!(!passed);

    // No file but the panel is there afterwards.
    let files: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().unwrap().is_file())
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(files, ["panel.xml"]);
}
