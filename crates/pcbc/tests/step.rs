use std::path::Path;
use std::process::Command;

use base64::Engine;
use serde_json::Value;

const HEAD: &str = r#"(kicad_pcb (version 20241229) (generator "pcbnew")
  (general (thickness 1.6))
  (layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user) (37 "F.SilkS" user))
"#;

fn rect_outline(x0: f64, y0: f64, x1: f64, y1: f64) -> String {
    format!(
        r#"(gr_line (start {x0} {y0}) (end {x1} {y0}) (layer "Edge.Cuts"))
(gr_line (start {x1} {y0}) (end {x1} {y1}) (layer "Edge.Cuts"))
(gr_line (start {x1} {y1}) (end {x0} {y1}) (layer "Edge.Cuts"))
(gr_line (start {x0} {y1}) (end {x0} {y0}) (layer "Edge.Cuts"))
"#
    )
}

/// Encode bytes the way KiCad embeds files: zstd, then base64.
fn embed(name: &str, data: &[u8]) -> String {
    let compressed = zstd::bulk::compress(data, 3).unwrap();
    let text = base64::engine::general_purpose::STANDARD.encode(compressed);
    format!(r#"(embedded_files (file (name "{name}") (type model) (data |{text}|)))"#)
}

fn export(board: &Path, output: &Path, flags: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_pcbc"))
        .args(["step", "export"])
        .arg(board)
        .arg("-o")
        .arg(output)
        .args(flags)
        .output()
        .unwrap()
}

fn export_ok(board: &Path, output: &Path, flags: &[&str]) -> String {
    let result = export(board, output, flags);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8_lossy(&result.stderr).into_owned()
}

fn donor_step(dir: &Path) -> Vec<u8> {
    let donor_board = dir.join("donor.kicad_pcb");
    std::fs::write(
        &donor_board,
        format!("{HEAD}{})", rect_outline(0.0, 0.0, 2.0, 2.0)),
    )
    .unwrap();
    let donor = dir.join("donor.step");
    export_ok(&donor_board, &donor, &[]);
    std::fs::read(&donor).unwrap()
}

#[test]
fn rectify_does_not_patch_from_an_incomplete_mesh() {
    let dir = tempfile::tempdir().unwrap();
    let step = String::from_utf8(donor_step(dir.path())).unwrap();
    // Give one face a surface incompatible with its boundary. The remaining
    // faces still produce a mesh and would otherwise yield a plausible pose.
    let (before, rest) = step.split_once("PLANE(").unwrap();
    let (placement, after) = rest.split_once(')').unwrap();
    let partial = format!("{before}SPHERICAL_SURFACE({placement},2.0){after}");
    std::fs::write(dir.path().join("partial.step"), partial).unwrap();
    let path = dir.path().join("part.kicad_mod");
    let original = r#"(footprint "Test" (layer "F.Cu") (attr smd)
  (pad "1" smd rect (at -1 0) (size 1 1) (layers "F.Cu" "F.Mask"))
  (pad "2" smd rect (at 1 0) (size 1 1) (layers "F.Cu" "F.Mask"))
  (model "partial.step" (offset (xyz 0 0 99)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
)"#;
    std::fs::write(&path, original).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_pcbc"))
        .args(["rectify", "patch"])
        .arg(&path)
        .output()
        .unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("incomplete STEP mesh"), "{stderr}");
}

#[test]
fn rectify_batch_names_every_footprint_it_cannot_evaluate() {
    let dir = tempfile::tempdir().unwrap();
    let malformed = dir.path().join("malformed.kicad_mod");
    std::fs::write(&malformed, "not a footprint").unwrap();
    let bad_step = dir.path().join("bad_step.kicad_mod");
    std::fs::write(dir.path().join("bad.step"), "ISO-10303-21;\nHEADER").unwrap();
    std::fs::write(
        &bad_step,
        r#"(footprint "Test" (layer "F.Cu") (attr smd)
  (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu"))
  (model "bad.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
)"#,
    )
    .unwrap();
    let check = |args: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_pcbc"))
            .args(["rectify", "check"])
            .args(args)
            .arg(dir.path())
            .output()
            .unwrap();
        assert!(!result.status.success());
        String::from_utf8(result.stdout).unwrap()
    };

    let records: Vec<Value> = check(&["--jsonl"])
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|record: &Value| record["verdict"] == "error")
        .collect();
    assert_eq!(records.len(), 2, "{records:?}");
    assert!(
        records[0]["error"]
            .as_str()
            .unwrap()
            .contains("STEP parse error"),
        "{records:?}"
    );

    // `--top` limits examples of flagged footprints, never errors.
    let text = check(&["--top", "1"]);
    for (record, path) in records.iter().zip([&bad_step, &malformed]) {
        assert_eq!(record["path"], path.to_str().unwrap());
        let reason = record["error"].as_str().unwrap();
        assert!(
            text.contains(&format!("{}  {reason}", path.display())),
            "{text}"
        );
    }
}

/// A board with an outline, silkscreen text, one footprint whose model is
/// embedded (itself an export of a 2x2 mm board) and one DNP footprint
/// whose model is not on disk.
fn write_board(dir: &Path) -> std::path::PathBuf {
    let donor = donor_step(dir);

    let board = dir.join("board.kicad_pcb");
    std::fs::write(
        &board,
        format!(
            r#"{HEAD}
(footprint "Lib:A" (layer "F.Cu") (at 10 10) (property "Reference" "U1")
  (model "kicad-embed://cube.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0))))
(footprint "Lib:B" (layer "F.Cu") (at 20 10) (property "Reference" "J1") (attr dnp)
  (model "${{KICAD10_3DMODEL_DIR}}/Nowhere.3dshapes/missing.step"))
(gr_text "${{PCB_VERSION}}" (at 15 5) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
{}{})"#,
            rect_outline(0.0, 0.0, 30.0, 20.0),
            embed("cube.step", &donor)
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("board.kicad_pro"),
        r#"{"text_variables": {"PCB_VERSION": "1.2.3"}}"#,
    )
    .unwrap();
    board
}

#[test]
fn step_export_places_embedded_models_and_names_the_assembly_after_the_board() {
    let directory = tempfile::tempdir().unwrap();
    let board = write_board(directory.path());
    let output = directory.path().join("out.step");
    let stderr = export_ok(&board, &output, &[]);
    assert!(
        stderr.contains(
            "warning: could not find 3D model: ${KICAD10_3DMODEL_DIR}/Nowhere.3dshapes/missing.step"
        ),
        "{stderr}"
    );

    let step = std::fs::read_to_string(&output).unwrap();
    assert!(step.starts_with("ISO-10303-21;"));
    assert!(step.ends_with("END-ISO-10303-21;\n"));
    assert!(step.contains("PRODUCT('board',"), "{step}");
    assert!(step.contains("PRODUCT('board_PCB',"), "{step}");
    // U1's model and the board body: the donor's own board solid is copied once.
    assert_eq!(step.matches("MANIFOLD_SOLID_BREP").count(), 2);
    assert!(
        step.contains("NEXT_ASSEMBLY_USAGE_OCCURRENCE('1','U1'"),
        "{step}"
    );
    assert!(
        step.contains("NEXT_ASSEMBLY_USAGE_OCCURRENCE('2','PCB'"),
        "{step}"
    );
}

#[test]
fn step_export_honours_kicad_cli_flags() {
    let directory = tempfile::tempdir().unwrap();
    let board = write_board(directory.path());
    let output = directory.path().join("out.step");
    let stderr = export_ok(&board, &output, &["--no-dnp", "--drill-origin"]);
    assert!(!stderr.contains("could not find 3D model"), "{stderr}");

    let step = std::fs::read_to_string(&output).unwrap();
    assert!(step.contains("PRODUCT('board_PCB',"));
    assert!(step.contains("PRODUCT('board_silkscreen',"), "{step}");
    assert!(
        step.contains("NEXT_ASSEMBLY_USAGE_OCCURRENCE('1','U1'"),
        "{step}"
    );

    let body_only = directory.path().join("body.step");
    export_ok(
        &board,
        &body_only,
        &["--no-components", "--no-silkscreen", "--no-soldermask"],
    );
    let step = std::fs::read_to_string(&body_only).unwrap();
    assert_eq!(step.matches("NEXT_ASSEMBLY_USAGE_OCCURRENCE").count(), 1);
}

#[test]
fn step_export_rejects_a_board_without_an_outline_and_leaves_no_file() {
    let directory = tempfile::tempdir().unwrap();
    let board = directory.path().join("empty.kicad_pcb");
    std::fs::write(&board, format!("{HEAD})")).unwrap();
    let output = directory.path().join("empty.step");
    let result = export(&board, &output, &[]);
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("no Edge.Cuts outline"), "{stderr}");
    assert!(!output.exists());
}

#[test]
fn step_export_refuses_the_board_as_output_and_keeps_the_previous_output() {
    let directory = tempfile::tempdir().unwrap();
    let board = write_board(directory.path());
    let before = std::fs::read(&board).unwrap();
    let result = export(&board, &board, &[]);
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("is the board itself"),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(std::fs::read(&board).unwrap(), before);

    // A failed export leaves the previous output alone and no partial file.
    let output = directory.path().join("out.step");
    export_ok(&board, &output, &[]);
    let good = std::fs::read(&output).unwrap();
    let empty = directory.path().join("empty.kicad_pcb");
    std::fs::write(&empty, format!("{HEAD})")).unwrap();
    let files = || {
        let mut names: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = files();
    assert!(!export(&empty, &output, &[]).status.success());
    assert_eq!(std::fs::read(&output).unwrap(), good);
    assert_eq!(files(), before);
}

fn gltf_export(
    board: &Path,
    output: &Path,
    flags: &[&str],
    cache_env: Option<&str>,
) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pcbc"));
    cmd.args(["gltf", "export"])
        .arg(board)
        .arg("-o")
        .arg(output)
        .args(flags);
    match cache_env {
        Some(v) => cmd.env("PCB_GLTF_MODEL_CACHE_DIR", v),
        None => cmd.env_remove("PCB_GLTF_MODEL_CACHE_DIR"),
    };
    cmd.output().unwrap()
}

fn gltf_ok(board: &Path, output: &Path, flags: &[&str], cache_env: Option<&str>) -> Vec<u8> {
    let result = gltf_export(board, output, flags, cache_env);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    std::fs::read(output).unwrap()
}

fn count_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| {
            let p = e.path();
            if p.is_dir() {
                count_files(&p)
            } else {
                usize::from(p.is_file())
            }
        })
        .sum()
}

#[test]
fn gltf_export_honours_model_cache_flags_and_env() {
    let dir = tempfile::tempdir().unwrap();
    let board = write_board(dir.path());
    let out = dir.path().join("out.glb");

    let unused_env = dir.path().join("unused-env");
    let expected = gltf_ok(&board, &out, &["--no-model-cache"], unused_env.to_str());
    assert_eq!(count_files(&unused_env), 0);

    let cli_cache = dir.path().join("cli-cache");
    let cli_flag = ["--model-cache-dir", cli_cache.to_str().unwrap()];
    assert_eq!(gltf_ok(&board, &out, &cli_flag, None), expected);
    assert_eq!(gltf_ok(&board, &out, &cli_flag, None), expected);
    assert_eq!(count_files(&cli_cache), 1);

    let env_cache = dir.path().join("env-cache");
    assert_eq!(gltf_ok(&board, &out, &[], env_cache.to_str()), expected);
    assert_eq!(count_files(&env_cache), 1);
    assert_eq!(gltf_ok(&board, &out, &[], Some("")), expected);

    assert!(
        !gltf_export(
            &board,
            &out,
            &[
                "--model-cache-dir",
                cli_cache.to_str().unwrap(),
                "--no-model-cache"
            ],
            None,
        )
        .status
        .success()
    );
    assert!(
        !gltf_export(&board, &out, &["--model-cache-dir", ""], None)
            .status
            .success()
    );
}

fn glb_json(bytes: &[u8]) -> Value {
    assert_eq!(&bytes[0..4], b"glTF", "output is not a GLB");
    let json_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    serde_json::from_slice(&bytes[20..20 + json_len]).unwrap()
}

fn write_failed_model_board(dir: &Path, pad: &str) -> std::path::PathBuf {
    let board = dir.join("board.kicad_pcb");
    std::fs::write(
        &board,
        format!(
            r#"{HEAD}
(footprint "Lib:A" (layer "F.Cu") (at 5 5) (property "Reference" "U1")
  {pad}
  (model "kicad-embed://bad.step"))
{}{})"#,
            rect_outline(0.0, 0.0, 10.0, 10.0),
            embed("bad.step", b"not a valid step file")
        ),
    )
    .unwrap();
    board
}

#[test]
fn failed_embedded_model_is_best_effort_only_for_visual_exports() {
    let dir = tempfile::tempdir().unwrap();
    let board = write_failed_model_board(
        dir.path(),
        r#"(pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask"))"#,
    );
    for proxy in [false, true] {
        let out = dir.path().join(format!("proxy-{proxy}.glb"));
        let cov = out.with_extension("json");
        let mut flags = vec!["--coverage", cov.to_str().unwrap()];
        if proxy {
            flags.push("--proxy-missing-models");
        }
        let result = gltf_export(&board, &out, &flags, None);
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{stderr}");
        assert!(
            stderr.contains("warning: could not load model") && stderr.contains("bad.step"),
            "{stderr}"
        );
        let coverage: Value = serde_json::from_slice(&std::fs::read(cov).unwrap()).unwrap();
        assert_eq!(coverage["complete"], false);
        assert_eq!(coverage["models"][0]["status"], "failed");
        let doc = glb_json(&std::fs::read(out).unwrap());
        let pcb = &doc["nodes"][0]["extras"]["pcb"];
        assert_eq!(pcb["complete"], false);
        assert_eq!(pcb["footprints"][0]["models"][0]["status"], "failed");
        assert_eq!(pcb["footprints"][0]["proxy"], proxy);
        let meshes = doc["meshes"].as_array().unwrap();
        assert!(!meshes.is_empty());
        assert_eq!(meshes.iter().any(|m| m["name"] == "proxy"), proxy);
    }

    let strict = dir.path().join("strict.glb");
    let result = gltf_export(
        &board,
        &strict,
        &["--require-complete", "--proxy-missing-models"],
        None,
    );
    assert!(!result.status.success());
    assert!(strict.exists());

    let step = dir.path().join("board.step");
    assert!(!export(&board, &step, &[]).status.success());
    assert!(step.exists());
}

#[test]
fn gltf_export_fails_when_a_failed_model_leaves_nothing_to_draw() {
    let dir = tempfile::tempdir().unwrap();
    let board = write_failed_model_board(dir.path(), "");
    let out = dir.path().join("empty.glb");
    let result = gltf_export(&board, &out, &["--no-board-body", "--no-soldermask"], None);
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("nothing selected for export"), "{stderr}");
    assert!(!out.exists());
}

#[test]
fn gltf_export_accepts_standalone_kicad_mod_and_legacy_module() {
    let dir = tempfile::tempdir().unwrap();
    let fp = dir.path().join("part.kicad_mod");
    std::fs::write(
        &fp,
        format!(
            r#"(footprint "Lib:Part_SMD"
  (version 20260206)
  (layer "F.Cu")
  (property "Reference" "REF**" (at 0 -2) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
  (attr smd)
  (pad "1" smd rect (at -1 0) (size 0.8 1.2) (layers "F.Cu" "F.Mask" "F.Paste"))
  (pad "2" smd rect (at 1 0) (size 0.8 1.2) (layers "F.Cu" "F.Mask" "F.Paste"))
  {}
  (model "kicad-embed://part.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
)"#,
            embed("part.step", &donor_step(dir.path()))
        ),
    )
    .unwrap();

    // Default output path is `<stem>.glb` beside the `.kicad_mod`, with no body.
    let cov = dir.path().join("coverage.json");
    let first = Command::new(env!("CARGO_BIN_EXE_pcbc"))
        .args(["gltf", "export"])
        .arg(&fp)
        .args(["--coverage", cov.to_str().unwrap(), "--require-complete"])
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(!String::from_utf8_lossy(&first.stderr).contains("warning:"));
    let doc = glb_json(&std::fs::read(dir.path().join("part.glb")).unwrap());
    assert_eq!(doc["nodes"][0]["extras"]["pcb"]["complete"], true);
    assert_eq!(
        doc["nodes"][0]["extras"]["pcb"]["board"]["syntheticOutline"],
        false
    );
    let cov_json: Value = serde_json::from_slice(&std::fs::read(&cov).unwrap()).unwrap();
    assert_eq!(cov_json["complete"], true);
    assert_eq!(cov_json["models"][0]["status"], "rendered");

    // Legacy `(module ...)` with an unembedded model honours `--proxy-missing-models`
    // and fails `--require-complete` while still writing the GLB.
    let legacy = dir.path().join("legacy.kicad_mod");
    std::fs::write(
        &legacy,
        r#"(module Lib:Legacy_THT (layer F.Cu)
  (fp_text reference "J1" (at 0 -2) (layer F.SilkS) (effects (font (size 1 1) (thickness 0.15))))
  (pad 1 thru_hole circle (at -1.27 0) (size 1.7 1.7) (drill 1.0) (layers *.Cu *.Mask))
  (pad 2 thru_hole circle (at 1.27 0) (size 1.7 1.7) (drill 1.0) (layers *.Cu *.Mask))
  (model "${KISYS3DMOD}/Header.step" (at (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
)"#,
    )
    .unwrap();
    let legacy_out = dir.path().join("legacy.glb");
    let legacy_doc = glb_json(&gltf_ok(
        &legacy,
        &legacy_out,
        &["--proxy-missing-models"],
        None,
    ));
    let pcb = &legacy_doc["nodes"][0]["extras"]["pcb"];
    assert_eq!(pcb["complete"], false);
    assert_eq!(pcb["footprints"][0]["mount"], "through_hole");
    assert_eq!(pcb["footprints"][0]["proxy"], true);

    let req_out = dir.path().join("legacy_req.glb");
    assert!(
        !gltf_export(&legacy, &req_out, &["--require-complete"], None)
            .status
            .success()
    );
    assert!(req_out.exists());
}
