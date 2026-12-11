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
