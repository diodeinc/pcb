#![cfg(not(target_os = "windows"))]

use std::{ffi::OsStr, path::Path, process::Output};

use pcb_ipc2581_tools::commands::{
    EdgeInsetsMm,
    board_array::{BoardArrayCreateOptions, create_board_array},
    fab_panel::{self, FabPanelSpec},
};
use pcb_test_utils::sandbox::Sandbox;
use serde_json::Value;
use sha2::{Digest, Sha256};

fn run_pcbc<I>(sandbox: &mut Sandbox, args: I) -> Output
where
    I: IntoIterator,
    I::Item: AsRef<OsStr>,
{
    sandbox
        .run("pcbc", args)
        .stdout_capture()
        .stderr_capture()
        .unchecked()
        .run()
        .expect("pcbc command should execute")
}

/// Draw a board outline around everything `pcb layout` placed, which draws
/// none; DFM fails a layout without one.
fn add_outline(sandbox: &Sandbox, board: &str) {
    let path = sandbox.default_cwd().join(board);
    let layout = std::fs::read_to_string(&path).unwrap();
    let body = layout.trim_end().strip_suffix(')').unwrap();
    let outline = r#"(gr_rect (start -100 -100) (end 100 100) (stroke (width 0.1) (type default)) (fill no) (layer "Edge.Cuts"))"#;
    std::fs::write(path, format!("{body}\t{outline}\n)\n")).unwrap();
}

const PCB_TOML: &str = include_str!("../../pcb-layout/tests/resources/simple/pcb.toml");
const BOARD_ZEN: &str = include_str!("../../pcb-layout/tests/resources/simple/MyBoard.zen");
const MODULE_ZEN: &str = include_str!("../../pcb-layout/tests/resources/simple/BMI270.zen");
const FOOTPRINT: &str =
    include_str!("../../pcb-layout/tests/resources/simple/eda/BMI270.kicad_mod");
const SYMBOL: &str = include_str!("../../pcb-layout/tests/resources/simple/eda/BMI270.kicad_sym");

#[test]
fn dfm_resolves_zen_exports_temporary_ipc_and_checks_global_by_default() {
    let mut sandbox = Sandbox::new();
    sandbox
        .env("SOURCE_DATE_EPOCH", "1787702400")
        .write("pcb.toml", PCB_TOML)
        .write("MyBoard.zen", BOARD_ZEN)
        .write("BMI270.zen", MODULE_ZEN)
        .write("eda/BMI270.kicad_mod", FOOTPRINT)
        .write("eda/BMI270.kicad_sym", SYMBOL)
        .write("build/.gitkeep", "");

    let layout = run_pcbc(&mut sandbox, ["layout", "MyBoard.zen", "--no-open"]);
    assert!(layout.status.success());
    let output = run_pcbc(
        &mut sandbox,
        ["dfm", "MyBoard.zen", "--output", "report.dfm"],
    );
    let report = read_report(&sandbox, "report.dfm");
    let printed = summary(&output);
    for field in ["verdict", "pdk", "layout_target", "summary"] {
        assert_eq!(printed[field], report[field], "{field} differs from stdout");
    }

    assert_eq!(report["pdk"]["path"], "builtin:global");
    assert_eq!(report["layout_target"], "board");
    assert_eq!(report["layout"]["coordinate_frame"], "selected_board");
    let global_pdk = include_str!("../../pcb-ipc2581-tools/pdks/global.toml");
    assert_eq!(report["pdk"]["source"], global_pdk);
    assert_eq!(report["pdk"]["sha256"], sha256(global_pdk.as_bytes()));
    assert!(
        report["input"]["path"]
            .as_str()
            .is_some_and(|path| path.ends_with("ipc2581.xml"))
    );
    assert!(
        sandbox
            .default_cwd()
            .join("build/MyBoard.kicad_pcb")
            .exists()
    );
    assert!(!Path::new(report["input"]["path"].as_str().unwrap()).exists());
    assert!(!sandbox.default_cwd().join(".pcb/releases").exists());

    let file_output = run_pcbc(
        &mut sandbox,
        [
            "dfm",
            "MyBoard.zen",
            "--accuracy-um",
            "30",
            "--output",
            "accurate.dfm",
        ],
    );
    assert_eq!(file_output.status.code(), output.status.code());
    let file_report = read_report(&sandbox, "accurate.dfm");
    assert!(!Path::new(file_report["input"]["path"].as_str().unwrap()).exists());
    for field in [
        "pdk",
        "layout_target",
        "layout",
        "summary",
        "rules",
        "findings",
        "scene",
    ] {
        assert_eq!(file_report[field], report[field], "{field} differs");
    }
}

#[test]
fn dfm_with_workspace_root_layout_preserves_sources_and_writes_relative_report() {
    let mut sandbox = Sandbox::new();
    let board = BOARD_ZEN.replace("path=\"build/\"", "path=\".\"");
    sandbox
        .env("SOURCE_DATE_EPOCH", "1787702400")
        .write("pcb.toml", PCB_TOML)
        .write("MyBoard.zen", &board)
        .write("BMI270.zen", MODULE_ZEN)
        .write("eda/BMI270.kicad_mod", FOOTPRINT)
        .write("eda/BMI270.kicad_sym", SYMBOL);

    let layout = run_pcbc(&mut sandbox, ["layout", "MyBoard.zen", "--no-open"]);
    assert!(
        layout.status.success(),
        "{}",
        String::from_utf8_lossy(&layout.stderr)
    );
    add_outline(&sandbox, "MyBoard.kicad_pcb");
    let pcb_before = std::fs::read(sandbox.default_cwd().join("MyBoard.kicad_pcb")).unwrap();
    let source_before = std::fs::read(sandbox.default_cwd().join("MyBoard.zen")).unwrap();

    let output = run_pcbc(
        &mut sandbox,
        ["dfm", "MyBoard.zen", "--output", "relative-report.dfm"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(sandbox.default_cwd().join("MyBoard.kicad_pcb")).unwrap(),
        pcb_before
    );
    assert_eq!(
        std::fs::read(sandbox.default_cwd().join("MyBoard.zen")).unwrap(),
        source_before
    );
    assert_eq!(
        read_report(&sandbox, "relative-report.dfm")["verdict"],
        "pass"
    );
}

#[test]
fn dfm_checks_kicad_board_and_project_without_a_workspace() {
    let mut sandbox = Sandbox::new();
    sandbox
        .env("SOURCE_DATE_EPOCH", "1787702400")
        .write("pcb.toml", PCB_TOML)
        .write("MyBoard.zen", BOARD_ZEN)
        .write("BMI270.zen", MODULE_ZEN)
        .write("eda/BMI270.kicad_mod", FOOTPRINT)
        .write("eda/BMI270.kicad_sym", SYMBOL);

    let layout = run_pcbc(&mut sandbox, ["layout", "MyBoard.zen", "--no-open"]);
    assert!(layout.status.success());
    add_outline(&sandbox, "build/MyBoard.kicad_pcb");
    let layout_before = std::fs::read(sandbox.default_cwd().join("build/MyBoard.kicad_pcb"))
        .expect("layout command creates the board");
    let project_before =
        std::fs::read(sandbox.default_cwd().join("build/MyBoard.kicad_pro")).unwrap();
    let reference = run_pcbc(
        &mut sandbox,
        ["dfm", "MyBoard.zen", "--output", "board.dfm"],
    );
    assert!(reference.status.success());
    let reference = read_report(&sandbox, "board.dfm");

    let mut standalone = Sandbox::new();
    standalone
        .write("custom.kicad_pcb", &layout_before)
        .write("custom.kicad_pro", &project_before);
    for input in ["custom.kicad_pcb", "custom.kicad_pro"] {
        let output = run_pcbc(&mut standalone, ["dfm", input, "--output", "custom.dfm"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report = read_report(&standalone, "custom.dfm");
        assert_eq!(report["layout"]["selected_step"], "custom");
        for field in ["verdict", "summary", "rules", "findings"] {
            assert_eq!(report[field], reference[field], "{input}: {field}");
        }
        assert_eq!(
            std::fs::read(standalone.default_cwd().join("custom.kicad_pcb")).unwrap(),
            layout_before
        );
        assert_eq!(
            std::fs::read(standalone.default_cwd().join("custom.kicad_pro")).unwrap(),
            project_before
        );
    }
    std::fs::remove_file(standalone.default_cwd().join("custom.kicad_pcb")).unwrap();
    let output = run_pcbc(&mut standalone, ["dfm", "custom.kicad_pro"]);
    assert!(!output.status.success());
    let report = summary(&output);
    assert_eq!(report["verdict"], "incomplete");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("custom.kicad_pcb")
    );
}

#[test]
fn dfm_without_a_layout_reports_an_incomplete_run() {
    let mut sandbox = Sandbox::new();
    sandbox
        .env("SOURCE_DATE_EPOCH", "1787702400")
        .write("pcb.toml", PCB_TOML)
        .write("MyBoard.zen", BOARD_ZEN)
        .write("BMI270.zen", MODULE_ZEN)
        .write("eda/BMI270.kicad_mod", FOOTPRINT)
        .write("eda/BMI270.kicad_sym", SYMBOL);

    let output = run_pcbc(
        &mut sandbox,
        ["dfm", "MyBoard.zen", "--output", "missing.dfm"],
    );
    assert!(!output.status.success());
    let report = read_report(&sandbox, "missing.dfm");
    assert_eq!(report, summary(&output));
    assert_eq!(report["verdict"], "incomplete");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("pcb layout MyBoard.zen"),
        "unexpected error: {}",
        report["error"]["message"]
    );
    assert!(
        !sandbox
            .default_cwd()
            .join("build/MyBoard.kicad_pcb")
            .exists()
    );
}

const IPC_BOARD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="FABRICATION"/>
    <StepRef name="board"/>
    <LayerRef name="TOP"/>
    <LayerRef name="F.Mask"/>
    <LayerRef name="BOTTOM"/>
    <LayerRef name="B.Mask"/>
  </Content>
  <Ecad>
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="F.Mask" layerFunction="SOLDERMASK" side="TOP" polarity="POSITIVE"/>
      <Layer name="BOTTOM" layerFunction="SIGNAL" side="BOTTOM" polarity="POSITIVE"/>
      <Layer name="B.Mask" layerFunction="SOLDERMASK" side="BOTTOM" polarity="POSITIVE"/>
      <Stackup name="Primary" overallThickness="0.07" tolPlus="0" tolMinus="0" whereMeasured="METAL" stackupStatus="PROPOSED">
        <StackupGroup name="Primary_Group" thickness="0.07" tolPlus="0" tolMinus="0">
          <StackupLayer layerOrGroupRef="TOP" thickness="0.035" tolPlus="0" tolMinus="0" sequence="0"/>
          <StackupLayer layerOrGroupRef="BOTTOM" thickness="0.035" tolPlus="0" tolMinus="0" sequence="1"/>
        </StackupGroup>
      </Stackup>
      <Step name="board" type="BOARD">
        <Datum x="0" y="0"/>
        <Profile>
          <Polygon>
            <PolyBegin x="0" y="0"/>
            <PolyStepSegment x="30" y="0"/>
            <PolyStepSegment x="30" y="30"/>
            <PolyStepSegment x="0" y="30"/>
            <PolyStepSegment x="0" y="0"/>
          </Polygon>
        </Profile>
        <LayerFeature layerRef="TOP">
          <Set polarity="POSITIVE">
            <Features>
              <Line startX="1" startY="1" endX="29" endY="1">
                <LineDesc lineWidth="0.2" lineEnd="ROUND"/>
              </Line>
              <Line startX="8" startY="20" endX="22" endY="20">
                <LineDesc lineWidth="0.2" lineEnd="ROUND"/>
              </Line>
            </Features>
          </Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#;

const REPORT_PDK: &str = r#"schema_version = 2
default_profile = "test"

[pdk]
id = "report-fixture"
name = "Report fixture"
revision = "1"

[profiles.test]
name = "Test"

[profiles.test.support]
copper_layers = { minimum = 3, maximum = 4 }

[[rules.copper.board_edge_clearance]]
id = "copper.minimum_board_edge_clearance"
limit = { minimum = "1 mm" }
"#;

/// The report database as JSON: its `report` records and, for a complete
/// run, its rules, findings and scene.
fn read_report(sandbox: &Sandbox, path: &str) -> Value {
    let connection = rusqlite::Connection::open(sandbox.default_cwd().join(path)).unwrap();
    let json = |sql: &str| -> Value {
        let text: String = connection.query_row(sql, [], |row| row.get(0)).unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let mut report = json("SELECT json_group_object(key, json(value)) FROM report");
    if report.get("summary").is_some() {
        report["rules"] = json(
            "SELECT json_group_array(json_object('id', rule_id, 'status', status, \
             'skip_reason', skip_reason, 'checked', checked, 'finding_count', finding_count)) \
             FROM rules",
        );
        report["findings"] = json(
            "SELECT json_group_array(json_object('id', f.finding_id, 'rule_id', r.rule_id, \
             'frame', f.frame)) FROM findings f JOIN rules r ON r.id = f.rule",
        );
        report["scene"]["passes"] = json(
            "SELECT json_group_array(json_object('label', label, 'feature', feature, \
             'layer', layer, 'color', color)) FROM scene",
        );
    }
    report
}

/// The polylines of the scene shapes drawn on `layer`, in millimetres.
fn scene_lines(sandbox: &Sandbox, path: &str, layer: &str) -> Vec<Vec<[f64; 2]>> {
    let connection = rusqlite::Connection::open(sandbox.default_cwd().join(path)).unwrap();
    let mut query = connection
        .prepare(
            "SELECT s.paths FROM draws d JOIN scene p ON p.id = d.pass \
             JOIN shapes s ON s.id = d.shape WHERE p.layer = ? AND s.paths IS NOT NULL",
        )
        .unwrap();
    let blobs = query
        .query_map([layer], |row| row.get::<_, Vec<u8>>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>();
    blobs.iter().flat_map(|blob| decode(blob)).collect()
}

/// Zigzag varints: path count, point counts, then nanometre deltas.
fn decode(blob: &[u8]) -> Vec<Vec<[f64; 2]>> {
    let mut bytes = blob.iter();
    let mut next = || {
        let mut value = 0_u64;
        for shift in (0..).step_by(7) {
            let byte = *bytes.next().unwrap();
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                break;
            }
        }
        (value >> 1) as i64 ^ -((value & 1) as i64)
    };
    let lengths = (0..next()).map(|_| next()).collect::<Vec<_>>();
    let mut point = [0, 0];
    lengths
        .into_iter()
        .map(|length| {
            (0..length)
                .map(|_| {
                    point = [point[0] + next(), point[1] + next()];
                    point.map(|nanometres| nanometres as f64 / 1e6)
                })
                .collect()
        })
        .collect()
}

fn summary(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("stdout should hold only the DFM summary")
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[test]
fn ipc_dfm_defaults_to_global_and_accepts_explicit_standard() {
    let mut sandbox = Sandbox::new();
    sandbox.write("board.xml", IPC_BOARD);
    let default = run_pcbc(&mut sandbox, ["ipc", "dfm", "check", "board.xml"]);
    assert_eq!(summary(&default)["pdk"]["path"], "builtin:global");
    let us = run_pcbc(
        &mut sandbox,
        ["ipc", "dfm", "check", "board.xml", "--pdk", "standard"],
    );
    assert_eq!(summary(&us)["pdk"]["path"], "builtin:standard");
}

#[test]
fn ipc_dfm_report_is_reproducible_and_preserves_full_scene() {
    let mut sandbox = Sandbox::new();
    sandbox
        .env("SOURCE_DATE_EPOCH", "1787702400")
        .write("board.xml", IPC_BOARD)
        .write("pdk.toml", REPORT_PDK);

    let first = run_pcbc(
        &mut sandbox,
        [
            "ipc",
            "dfm",
            "check",
            "board.xml",
            "--pdk",
            "pdk.toml",
            "--output",
            "first.dfm",
        ],
    );
    assert!(!first.status.success());
    let printed = summary(&first);
    assert_eq!(printed["verdict"], "fail");
    assert!(printed["summary"]["findings"].as_u64().unwrap() >= 2);
    assert!(
        printed.get("findings").is_none(),
        "findings stay in the database"
    );

    let second = run_pcbc(
        &mut sandbox,
        [
            "ipc",
            "dfm",
            "check",
            "board.xml",
            "--pdk",
            "pdk.toml",
            "--accuracy-um",
            "30",
            "--output",
            "second.dfm",
        ],
    );
    assert!(!second.status.success());
    assert_eq!(second.stdout, first.stdout);
    assert_eq!(
        std::fs::read(sandbox.default_cwd().join("second.dfm")).unwrap(),
        std::fs::read(sandbox.default_cwd().join("first.dfm")).unwrap(),
        "DFM resolution is fixed, and the database is reproducible"
    );
    let exported = read_report(&sandbox, "first.dfm");
    assert_eq!(exported["summary"], printed["summary"]);
    let scene = &exported["scene"];
    // Both whole copper layers and one shared outline are exported, regardless
    // of which sites currently fail.
    assert_eq!(scene["passes"].as_array().unwrap().len(), 3);
    let top = scene_lines(&sandbox, "first.dfm", "TOP");
    assert!(
        top.contains(&vec![[1.0, 1.0], [29.0, 1.0]]),
        "the whole trace must remain visible: {top:?}"
    );
    assert!(
        top.contains(&vec![[8.0, 20.0], [22.0, 20.0]]),
        "passing geometry far outside the finding must remain visible"
    );
    let bounds = &scene["bounds"];
    let x = bounds["min"]["x"].as_f64().unwrap();
    let y = bounds["min"]["y"].as_f64().unwrap();
    let right = bounds["max"]["x"].as_f64().unwrap();
    let top = bounds["max"]["y"].as_f64().unwrap();
    assert!(x <= 0.0 && y <= 0.0 && right >= 30.0 && top >= 30.0);
}

#[test]
fn ipc_dfm_passing_report_still_includes_native_scene_and_pdk() {
    let pdk = REPORT_PDK
        .replace("minimum = 3", "minimum = 2")
        .replace("minimum = \"1 mm\"", "minimum = \"0.5 mm\"");
    let mut sandbox = Sandbox::new();
    sandbox
        .write("board.xml", IPC_BOARD)
        .write("pdk.toml", &pdk);
    let output = run_pcbc(
        &mut sandbox,
        [
            "ipc",
            "dfm",
            "check",
            "board.xml",
            "--pdk",
            "pdk.toml",
            "--output",
            "pass.dfm",
        ],
    );
    assert!(output.status.success());
    let report = read_report(&sandbox, "pass.dfm");
    assert_eq!(summary(&output)["verdict"], "pass");
    assert_eq!(report["verdict"], "pass");
    assert_eq!(report["summary"]["findings"], 0);
    assert!(report["findings"].as_array().unwrap().is_empty());
    assert_eq!(report["pdk"]["source"], pdk);
    assert_eq!(
        report["pdk"]["support"]["copper_layers"],
        serde_json::json!({ "exact": null, "minimum": 2, "maximum": 4 })
    );
    assert!(scene_lines(&sandbox, "pass.dfm", "TOP").contains(&vec![[1.0, 1.0], [29.0, 1.0]]));
}

#[test]
fn ipc_dfm_report_preserves_pdk_source_and_compressed_input_identity() {
    // The embedded PDK must retain comments and CRLFs, not be reserialized.
    let xml = format!("{}\r\n", IPC_BOARD.replace('\n', "\r\n"));
    let pdk = format!(
        "# Retain this source comment\r\n{}",
        REPORT_PDK.replace('\n', "\r\n")
    );
    let compressed = zstd::encode_all(xml.as_bytes(), 3).unwrap();
    let mut sandbox = Sandbox::new();
    sandbox
        .env("SOURCE_DATE_EPOCH", "1787702400")
        .write("board.xml", &xml)
        .write("board.xml.zst", &compressed)
        .write("pdk.toml", &pdk);
    for (input, input_bytes) in [
        ("board.xml", xml.as_bytes()),
        ("board.xml.zst", compressed.as_slice()),
    ] {
        let arguments = [
            "ipc",
            "dfm",
            "check",
            input,
            "--pdk",
            "pdk.toml",
            "--output",
            "report.dfm",
        ];
        let output = run_pcbc(&mut sandbox, arguments);
        assert!(!output.status.success());
        let report = read_report(&sandbox, "report.dfm");
        assert_eq!(report["input"], summary(&output)["input"]);
        assert_eq!(report["verdict"], "fail");
        assert_eq!(report["input"]["path"], input);
        assert_eq!(report["input"]["sha256"], sha256(input_bytes));
        assert_eq!(report["input"]["size_bytes"], input_bytes.len());
        assert_eq!(report["pdk"]["source"], pdk);
        assert_eq!(report["pdk"]["sha256"], sha256(pdk.as_bytes()));
        if input.ends_with(".zst") {
            assert_ne!(report["input"]["sha256"], sha256(xml.as_bytes()));
        }

        // Replacing an existing output reproduces the database byte for byte.
        let written = std::fs::read(sandbox.default_cwd().join("report.dfm")).unwrap();
        let repeated = run_pcbc(&mut sandbox, arguments);
        assert!(!repeated.status.success());
        assert_eq!(repeated.stdout, output.stdout);
        assert_eq!(
            std::fs::read(sandbox.default_cwd().join("report.dfm")).unwrap(),
            written
        );
    }
}

fn assert_incomplete(report: &Value, input: &str, pdk: &str, expected_error: &str) {
    assert_eq!(report["verdict"], "incomplete");
    assert_eq!(report["input"], serde_json::json!({ "path": input }));
    assert_eq!(report["pdk"], serde_json::json!({ "path": pdk }));
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains(expected_error)
    );
    for field in [
        "coordinate_system",
        "layout",
        "summary",
        "rules",
        "findings",
        "scene",
    ] {
        assert!(report.get(field).is_none(), "unexpected {field}");
    }
}

#[test]
fn ipc_dfm_replaces_stale_report_and_reports_all_incomplete_runs() {
    let mut sandbox = Sandbox::new();
    sandbox
        .env("SOURCE_DATE_EPOCH", "1787702400")
        .write("board.xml", IPC_BOARD)
        .write("broken.xml", "this is not IPC-2581")
        .write("pdk.toml", REPORT_PDK)
        .write(
            "bad-pdk.toml",
            REPORT_PDK.replace(
                "[[rules.copper.board_edge_clearance]]",
                "[[rules.copper.board_edge_clearence]]",
            ),
        );
    let complete = run_pcbc(
        &mut sandbox,
        [
            "ipc",
            "dfm",
            "check",
            "board.xml",
            "--pdk",
            "pdk.toml",
            "--output",
            "complete.dfm",
        ],
    );
    assert!(!complete.status.success());
    let complete_report = read_report(&sandbox, "complete.dfm");
    assert_eq!(complete_report["verdict"], "fail");
    assert!(complete_report["scene"]["bounds"].is_object());

    // Netless copper bridging two nets leaves copper clearance uncertified,
    // not the run: that rule is incomplete, the rest is reported.
    sandbox.write(
        "bridged.xml",
        IPC_BOARD.replace(
            "</LayerFeature>",
            r#"<Set net="N1"><Features><Line startX="5" startY="20" endX="8" endY="20"><LineDesc lineWidth="0.2" lineEnd="ROUND"/></Line></Features></Set>
          <Set net="N2"><Features><Line startX="22" startY="20" endX="25" endY="20"><LineDesc lineWidth="0.2" lineEnd="ROUND"/></Line></Features></Set>
        </LayerFeature>"#,
        ),
    );
    let unattributed = run_pcbc(
        &mut sandbox,
        ["ipc", "dfm", "check", "bridged.xml", "--pdk", "standard"],
    );
    assert!(!unattributed.status.success());
    let unattributed = summary(&unattributed);
    assert_eq!(unattributed["verdict"], "fail");
    let rules = unattributed["rules"].as_array().unwrap();
    let incomplete = rules
        .iter()
        .filter(|rule| rule["status"] == "incomplete" && rule["severity"] == "error")
        .collect::<Vec<_>>();
    assert_eq!(incomplete.len(), 1);
    assert!(
        incomplete[0]["skip_reason"]
            .as_str()
            .unwrap()
            .contains("without net attribution")
    );
    assert!(rules.iter().any(|rule| rule["status"] == "pass"));

    let complete_bytes = std::fs::read(sandbox.default_cwd().join("complete.dfm")).unwrap();
    for (input, pdk, expected_error) in [
        ("missing.xml", "pdk.toml", "failed to read IPC-2581"),
        ("broken.xml", "pdk.toml", "failed to parse IPC-2581"),
        ("board.xml", "missing-pdk.toml", "failed to read PDK"),
        ("board.xml", "bad-pdk.toml", "failed to parse PDK"),
    ] {
        sandbox.write("report.dfm", &complete_bytes);
        let output = run_pcbc(
            &mut sandbox,
            [
                "ipc",
                "dfm",
                "check",
                input,
                "--pdk",
                pdk,
                "--output",
                "report.dfm",
            ],
        );
        assert!(!output.status.success());
        let incomplete = summary(&output);
        assert_incomplete(&incomplete, input, pdk, expected_error);
        assert_eq!(read_report(&sandbox, "report.dfm"), incomplete);
    }
}

#[test]
fn dfm_requires_safe_output_before_reading_or_preparing_inputs() {
    let sources = [
        ("board.xml", IPC_BOARD),
        ("pdk.toml", REPORT_PDK),
        ("MyBoard.zen", "This must not be evaluated\n"),
        (
            "layout.kicad_pcb",
            "Existing layout must remain untouched\n",
        ),
        ("other.KICAD_PCB", "Upper-case board extension\n"),
    ];
    let mut sandbox = Sandbox::new();
    for (path, bytes) in sources {
        sandbox.write(path, bytes);
    }
    let mut ipc_destinations = vec!["board.xml", "./board.xml", "pdk.toml"];
    let mut zen_destinations = vec![
        "MyBoard.zen",
        "./MyBoard.zen",
        "pdk.toml",
        "layout.kicad_pcb",
        "other.KICAD_PCB",
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("pdk.toml", sandbox.default_cwd().join("pdk-alias.toml"))
            .unwrap();
        ipc_destinations.push("pdk-alias.toml");
        std::os::unix::fs::symlink(
            "layout.kicad_pcb",
            sandbox.default_cwd().join("layout-report.dfm"),
        )
        .unwrap();
        zen_destinations.push("layout-report.dfm");
    }
    for (mut arguments, destinations) in [
        (vec!["ipc", "dfm", "check", "board.xml"], ipc_destinations),
        (vec!["dfm", "MyBoard.zen", "--offline"], zen_destinations),
    ] {
        arguments.extend(["--pdk", "pdk.toml"]);
        for destination in destinations {
            let mut arguments = arguments.clone();
            arguments.extend(["--output", destination]);
            let output = run_pcbc(&mut sandbox, arguments);
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("DFM report output would overwrite"),
                "{stderr}"
            );
            for (source, bytes) in sources {
                assert_eq!(
                    std::fs::read(sandbox.default_cwd().join(source)).unwrap(),
                    bytes.as_bytes(),
                    "{source} changed when output was {destination}"
                );
            }
        }
    }
    assert!(!sandbox.default_cwd().join("build").exists());
}

#[test]
fn ipc_dfm_geometry_distinguishes_canonical_board_arrays_and_mixed_fab_scope() {
    let array_options = BoardArrayCreateOptions {
        columns: 2,
        rows: 2,
        board_margin_mm: EdgeInsetsMm::all(5.0),
        edge_rail_mm: EdgeInsetsMm::all(5.0),
    };
    let first = create_board_array(
        IPC_BOARD,
        &array_options,
        false,
        pcb_ipc2581_tools::commands::board_array::Separation::VScore,
        pcb_ipc2581_tools::commands::board_array::BoardSerial::Area,
        pcb_ir::geom::Resolution::default(),
    )
    .unwrap();
    let second = create_board_array(
        &IPC_BOARD.replace("name=\"board\"", "name=\"other\""),
        &array_options,
        false,
        pcb_ipc2581_tools::commands::board_array::Separation::VScore,
        pcb_ipc2581_tools::commands::board_array::BoardSerial::Area,
        pcb_ir::geom::Resolution::default(),
    )
    .unwrap();
    let mut sandbox = Sandbox::new();
    sandbox
        .write("first.xml", first.xml)
        .write("second.xml", second.xml)
        .write(
            "pdk.toml",
            format!(
                "{REPORT_PDK}\n[[rules.panelization.board_spacing]]\nid = \"panelization.minimum_board_array_spacing\"\nlimit = {{ minimum = \"7.62 mm\" }}\n"
            ),
        );
    let mut spec = FabPanelSpec::INCHES_12_X_18;
    spec.panel_gap_mm = 5.0;
    fab_panel::execute(
        &[
            sandbox.default_cwd().join("first.xml"),
            sandbox.default_cwd().join("second.xml"),
        ],
        &sandbox.default_cwd().join("fab.xml"),
        spec,
        false,
        pcb_ir::geom::Resolution::default(),
    )
    .unwrap();

    for (input, scope, kind, step, frame, instance_count, board_count) in [
        (
            "fab.xml",
            "board",
            "board",
            "fab_0_board",
            "selected_board",
            0,
            0,
        ),
        (
            "first.xml",
            "board-array",
            "board_array",
            "array",
            "root_layout",
            8,
            4,
        ),
        (
            "fab.xml",
            "board-array",
            "fab_panel",
            "fab_panel",
            "root_layout",
            18,
            8,
        ),
    ] {
        let path = format!("{input}-{scope}.dfm");
        let output = run_pcbc(
            &mut sandbox,
            [
                "ipc",
                "dfm",
                "check",
                input,
                "--pdk",
                "pdk.toml",
                "--layout-target",
                scope,
                "--output",
                &path,
            ],
        );
        assert!(!output.status.success());
        let report = read_report(&sandbox, &path);
        let layout = &report["layout"];
        assert_eq!(layout["kind"], kind);
        assert_eq!(layout["selected_step"], step);
        assert_eq!(layout["coordinate_frame"], frame);
        if scope == "board" {
            let scene = &report["scene"];
            assert!(scene["bounds"]["max"]["x"].as_f64().unwrap() < 40.0);
            assert!(scene["bounds"]["max"]["y"].as_f64().unwrap() < 40.0);
            assert!(
                scene["passes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|pass| { pass["feature"] != "array_outlines" })
            );
        }
        let instances = layout["instances"].as_array().unwrap();
        assert_eq!(instances.len(), instance_count);
        // Every Step is checked once: the selected Step first, as the checked
        // frame itself, then each Step it places, at all of its placements.
        let frames = report["frames"].as_array().unwrap();
        assert_eq!(frames[0]["step"], step);
        assert_eq!(
            frames[0]["placements"],
            serde_json::json!([{ "instance": null, "transform": [1.0, 0.0, 0.0, 1.0, 0.0, 0.0] }])
        );
        let mut steps = std::collections::BTreeSet::new();
        assert_eq!(
            frames
                .iter()
                // A Step's first frame holds all of its placements.
                .filter(|frame| steps.insert(frame["step"].as_str().unwrap()))
                .map(|frame| frame["placements"].as_array().unwrap().len())
                .sum::<usize>(),
            1 + instance_count
        );
        for finding in report["findings"].as_array().unwrap() {
            assert!(finding["frame"].as_u64().unwrap() < frames.len() as u64);
        }
        assert_eq!(
            instances
                .iter()
                .filter(|instance| instance["kind"] == "board")
                .count(),
            board_count
        );
        let spacing = report["rules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|rule| rule["id"] == "panelization.minimum_board_array_spacing")
            .unwrap();
        assert_eq!(
            spacing["status"],
            if kind == "fab_panel" {
                "fail"
            } else {
                "not_applicable"
            }
        );
    }
}

#[test]
fn zen_dfm_reports_preparation_errors_to_stdout_and_file() {
    let mut sandbox = Sandbox::new();
    sandbox.env("SOURCE_DATE_EPOCH", "1787702400");
    sandbox.write("report.dfm", "a stale report");
    let output = run_pcbc(
        &mut sandbox,
        [
            "dfm",
            "missing.zen",
            "--pdk",
            "standard",
            "--offline",
            "--output",
            "report.dfm",
        ],
    );
    assert!(!output.status.success());
    let incomplete = summary(&output);
    assert_incomplete(&incomplete, "missing.zen", "standard", "missing.zen");
    assert_eq!(incomplete["layout_target"], "board");
    assert_eq!(read_report(&sandbox, "report.dfm"), incomplete);
}
