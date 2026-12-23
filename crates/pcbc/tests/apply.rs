#![cfg(not(target_os = "windows"))]

use std::{fs, os::unix::fs::PermissionsExt};

use pcb_kicad_sch::SchItem;
use pcb_test_utils::sandbox::Sandbox;
use pcbc::kicad_schematic::KicadProject;

const BOARD_ZEN: &str = r#"
Project(name="ApplyTest", path="hardware", layout=False)

Resistor = Module("@stdlib/generics/Resistor.zen")

LEFT = Net("LEFT")
MID = Net("MID")
RIGHT = Net("RIGHT")

Resistor(name="R1", value="1kohms", package="0402", P1=LEFT, P2=MID)
Resistor(name="R2", value="2kohms", package="0402", P1=MID, P2=RIGHT)
"#;

#[test]
fn apply_schematic_creates_repairs_and_clears_build_diagnostics() {
    let mut sandbox = Sandbox::new().with_workspace();
    sandbox.write("board.zen", BOARD_ZEN);

    sandbox
        .run("pcbc", ["apply", "schematic", "--no-open", "board.zen"])
        .run()
        .expect("create schematic project");

    let project_dir = sandbox.root_path().join("hardware");
    let mut project = KicadProject::load(&project_dir).unwrap();
    assert!(project.project_file.is_file());
    assert_eq!(project.schematic_files.len(), 1);

    let page = &mut project.document.pages[0];
    let label_index = page
        .items
        .iter()
        .position(|item| matches!(item, SchItem::Label(label) if label.text == "MID"))
        .expect("generated MID label");
    page.items.remove(label_index);
    fs::write(
        &project.schematic_files[0],
        project.document.pages[0].to_kicad_sch(),
    )
    .unwrap();

    let broken = sandbox
        .run("pcbc", ["build", "--diagnostics", "-", "board.zen"])
        .stdout_capture()
        .stderr_capture()
        .run()
        .expect("build with schematic warning");
    let diagnostics = String::from_utf8(broken.stdout).unwrap();
    assert!(
        diagnostics.contains("sch.disconnected_net"),
        "{diagnostics}"
    );

    sandbox
        .run("pcbc", ["apply", "schematic", "--no-open", "board.zen"])
        .run()
        .expect("repair schematic project");
    let repaired = sandbox
        .run("pcbc", ["build", "--diagnostics", "-", "board.zen"])
        .stdout_capture()
        .stderr_capture()
        .run()
        .expect("build repaired schematic");
    let diagnostics = String::from_utf8(repaired.stdout).unwrap();
    assert!(!diagnostics.contains("\"kind\": \"sch."), "{diagnostics}");
}

#[test]
fn apply_schematic_opens_the_created_output_with_kicad() {
    let mut sandbox = Sandbox::new().with_workspace();
    sandbox.write("board.zen", BOARD_ZEN);
    let editor = sandbox.root_path().join("eeschema");
    fs::write(&editor, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).unwrap();
    sandbox.env("KICAD_EESCHEMA", editor.to_string_lossy());
    // No generic desktop opener is available. Applying must launch the KiCad
    // schematic editor directly rather than misreporting the output as absent.
    let empty_path = sandbox.root_path().to_string_lossy().into_owned();
    sandbox.env("PATH", empty_path);

    sandbox
        .run("pcbc", ["apply", "schematic", "board.zen"])
        .run()
        .expect("create and open schematic project");

    let output = sandbox.root_path().join("hardware/ApplyTest.kicad_sch");
    assert!(output.is_file());
    let reopened = sandbox
        .run("pcbc", ["apply", "schematic", "board.zen"])
        .stdout_capture()
        .run()
        .expect("reopen unchanged schematic project");
    assert!(
        String::from_utf8(reopened.stdout)
            .unwrap()
            .contains("schematic unchanged")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn commands_succeed_with_a_warning_when_kicad_cannot_open() {
    let mut sandbox = Sandbox::new().with_workspace();
    sandbox.write(
        "board.zen",
        BOARD_ZEN.replace("layout=False", "layout=True"),
    );
    let root = sandbox.root_path().to_owned();
    // Like KiCad without a display: it launches, then exits unsuccessfully.
    let no_display = root.join("no-display");
    fs::write(&no_display, "#!/bin/sh\nexit 255\n").unwrap();
    fs::set_permissions(&no_display, fs::Permissions::from_mode(0o755)).unwrap();
    // PATH has no desktop opener for the complete project either.
    sandbox
        .env("PATH", root.to_string_lossy())
        .env("DISPLAY", "")
        .env("WAYLAND_DISPLAY", "");

    for editor in [no_display, root.join("not-installed")] {
        sandbox
            .env("KICAD_EESCHEMA", editor.to_string_lossy())
            .env("KICAD_PCBNEW", editor.to_string_lossy());
        for (args, unopened) in [
            (&["apply"][..], "ApplyTest.kicad_pro"),
            (&["apply", "schematic"], "ApplyTest.kicad_sch"),
            (&["layout"], "ApplyTest.kicad_pcb"),
        ] {
            let output = sandbox
                .run("pcbc", args.iter().chain(&["-f", "json", "board.zen"]))
                .stdout_capture()
                .stderr_capture()
                .unchecked()
                .run()
                .unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(output.status.success(), "{args:?}: {stderr}");
            assert!(
                stderr.contains("KiCad did not open") && stderr.contains(unopened),
                "{args:?}: {stderr}"
            );
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap();
        }
    }
}

#[test]
fn complete_apply_reports_schematic_and_layout_artifacts_consistently() {
    let mut sandbox = Sandbox::new().with_workspace();
    sandbox.write(
        "board.zen",
        BOARD_ZEN.replace("layout=False", "layout=True"),
    );

    let output = sandbox
        .run("pcbc", ["apply", "--no-open", "board.zen"])
        .stdout_capture()
        .stderr_capture()
        .run()
        .expect("apply complete project");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("board.zen schematic created (")
            && stdout.contains("ApplyTest.kicad_sch")
            && stdout.contains("board.zen layout created (")
            && stdout.contains("ApplyTest.kicad_pcb"),
        "{stdout}"
    );

    let mut json_sandbox = Sandbox::new().with_workspace();
    json_sandbox.write(
        "board.zen",
        BOARD_ZEN.replace("layout=False", "layout=True"),
    );
    let output = json_sandbox
        .run("pcbc", ["apply", "--no-open", "-f", "json", "board.zen"])
        .stdout_capture()
        .stderr_capture()
        .run()
        .expect("apply complete project as JSON");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["sourceFile"], "board.zen");
    assert_eq!(json["layout"]["action"], "created");
    // KiCad finds the schematic for a board (and for DRC parity) by basename.
    let hardware = json_sandbox.root_path().join("hardware");
    let path = |value: &serde_json::Value| fs::canonicalize(value.as_str().unwrap()).unwrap();
    assert_eq!(
        [
            path(&json["schematic"]["projectFile"]),
            path(&json["schematic"]["rootSchematic"]),
            path(&json["layout"]["pcbFile"]),
        ],
        [
            "ApplyTest.kicad_pro",
            "ApplyTest.kicad_sch",
            "ApplyTest.kicad_pcb",
        ]
        .map(|name| fs::canonicalize(hardware.join(name)).unwrap())
    );
}
