use std::path::Path;
use std::process::Command;

use base64::Engine;
use serde_json::Value;

fn embed(name: &str, data: &[u8]) -> String {
    let compressed = zstd::bulk::compress(data, 3).unwrap();
    let text = base64::engine::general_purpose::STANDARD.encode(compressed);
    format!(r#"(embedded_files (file (name "{name}") (type model) (data |{text}|)))"#)
}

fn glb_json(bytes: &[u8]) -> Value {
    assert_eq!(&bytes[0..4], b"glTF", "output is not a GLB");
    let json_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    serde_json::from_slice(&bytes[20..20 + json_len]).unwrap()
}

fn donor_step(dir: &Path) -> Vec<u8> {
    let donor_board = dir.join("donor.kicad_pcb");
    std::fs::write(
        &donor_board,
        r#"(kicad_pcb (version 20241229) (generator "pcbnew")
  (general (thickness 1.6))
  (layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
  (gr_line (start 0 0) (end 2 0) (layer "Edge.Cuts"))
  (gr_line (start 2 0) (end 2 2) (layer "Edge.Cuts"))
  (gr_line (start 2 2) (end 0 2) (layer "Edge.Cuts"))
  (gr_line (start 0 2) (end 0 0) (layer "Edge.Cuts")))"#,
    )
    .unwrap();
    let donor = dir.join("donor.step");
    let out = Command::new(env!("CARGO_BIN_EXE_pcbc"))
        .args(["step", "export"])
        .arg(&donor_board)
        .arg("-o")
        .arg(&donor)
        .args(["--no-silkscreen", "--no-soldermask"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(donor).unwrap()
}

fn export_gltf(input: &Path, flags: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_pcbc"))
        .args(["gltf", "export"])
        .arg(input)
        .args(flags)
        .output()
        .unwrap()
}

#[test]
fn gltf_export_accepts_standalone_kicad_mod_with_embedded_step() {
    let dir = tempfile::tempdir().unwrap();
    let step = donor_step(dir.path());
    let fp = dir.path().join("part.kicad_mod");
    std::fs::write(
        &fp,
        format!(
            r#"(footprint "Lib:Part_SMD"
  (version 20260206)
  (layer "F.Cu")
  (property "Reference" "REF**" (at 0 -2) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
  (property "Value" "Part_SMD" (at 0 2) (layer "F.Fab") (effects (font (size 1 1) (thickness 0.15))))
  (attr smd)
  (fp_line (start -1.5 -1) (end 1.5 -1) (stroke (width 0.15) (type solid)) (layer "F.SilkS"))
  (pad "1" smd rect (at -1 0) (size 0.8 1.2) (layers "F.Cu" "F.Mask" "F.Paste"))
  (pad "2" smd rect (at 1 0) (size 0.8 1.2) (layers "F.Cu" "F.Mask" "F.Paste"))
  {}
  (model "kicad-embed://part.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
)"#,
            embed("part.step", &step)
        ),
    )
    .unwrap();

    // Default output path is `<stem>.glb` beside the `.kicad_mod`, with no body.
    let cov = dir.path().join("coverage.json");
    let first = export_gltf(
        &fp,
        &["--coverage", cov.to_str().unwrap(), "--require-complete"],
    );
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_stderr = String::from_utf8_lossy(&first.stderr);
    assert!(!first_stderr.contains("warning:"), "{first_stderr}");

    let default_out = dir.path().join("part.glb");
    let glb_a = std::fs::read(&default_out).unwrap();
    let second_out = dir.path().join("part_second.glb");
    let second = export_gltf(&fp, &["-o", second_out.to_str().unwrap()]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(glb_a, std::fs::read(&second_out).unwrap());

    let doc = glb_json(&glb_a);
    let pcb = &doc["nodes"][0]["extras"]["pcb"];
    assert_eq!(pcb["schema"], "pcb-scene/1");
    assert_eq!(pcb["complete"], true);
    assert_eq!(pcb["board"]["syntheticOutline"], false);
    assert_eq!(pcb["footprints"][0]["reference"], "REF**");
    assert_eq!(pcb["footprints"][0]["models"][0]["status"], "rendered");
    let layers: Vec<&str> = doc["meshes"][0]["primitives"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["extras"]["layer"].as_str().unwrap())
        .collect();
    assert!(!layers.contains(&"body"), "{layers:?}");
    assert!(!layers.contains(&"soldermask"), "{layers:?}");
    assert!(layers.contains(&"pads"), "{layers:?}");
    assert!(layers.contains(&"paste"), "{layers:?}");
    assert!(layers.contains(&"silkscreen"), "{layers:?}");

    let cov_json: Value = serde_json::from_slice(&std::fs::read(&cov).unwrap()).unwrap();
    assert_eq!(cov_json["complete"], true);
    assert_eq!(cov_json["models"][0]["status"], "rendered");

    // Opting in to `--synthesize-outline` adds a board body and soldermask.
    let synth_out = dir.path().join("part_synth.glb");
    let synth = export_gltf(
        &fp,
        &["-o", synth_out.to_str().unwrap(), "--synthesize-outline"],
    );
    assert!(
        synth.status.success(),
        "{}",
        String::from_utf8_lossy(&synth.stderr)
    );
    let synth_doc = glb_json(&std::fs::read(&synth_out).unwrap());
    assert_eq!(
        synth_doc["nodes"][0]["extras"]["pcb"]["board"]["syntheticOutline"],
        true
    );
    let synth_layers: Vec<&str> = synth_doc["meshes"][0]["primitives"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["extras"]["layer"].as_str().unwrap())
        .collect();
    assert!(synth_layers.contains(&"body"), "{synth_layers:?}");
    assert!(synth_layers.contains(&"soldermask"), "{synth_layers:?}");
}

#[test]
fn gltf_export_handles_legacy_module_missing_models_and_proxies() {
    let dir = tempfile::tempdir().unwrap();
    let fp = dir.path().join("legacy.kicad_mod");
    std::fs::write(
        &fp,
        r#"(module Lib:Legacy_THT (layer F.Cu)
  (fp_text reference "J1" (at 0 -2) (layer F.SilkS) (effects (font (size 1 1) (thickness 0.15))))
  (pad 1 thru_hole circle (at -1.27 0) (size 1.7 1.7) (drill 1.0) (layers *.Cu *.Mask))
  (pad 2 thru_hole circle (at 1.27 0) (size 1.7 1.7) (drill 1.0) (layers *.Cu *.Mask))
  (model "${KISYS3DMOD}/Header.step" (at (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
)"#,
    )
    .unwrap();

    let out = dir.path().join("legacy.glb");
    let cov = dir.path().join("legacy.cov.json");
    let res = export_gltf(
        &fp,
        &[
            "-o",
            out.to_str().unwrap(),
            "--proxy-missing-models",
            "--coverage",
            cov.to_str().unwrap(),
        ],
    );
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let doc = glb_json(&std::fs::read(&out).unwrap());
    let pcb = &doc["nodes"][0]["extras"]["pcb"];
    assert_eq!(pcb["complete"], false);
    assert_eq!(pcb["footprints"][0]["mount"], "through_hole");
    assert_eq!(pcb["footprints"][0]["proxy"], true);
    assert_eq!(pcb["footprints"][0]["models"][0]["status"], "absent");
    assert!(
        doc["meshes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "proxy")
    );
    let cov_json: Value = serde_json::from_slice(&std::fs::read(&cov).unwrap()).unwrap();
    assert_eq!(cov_json["complete"], false);
    assert_eq!(cov_json["models"][0]["status"], "absent");

    // `--require-complete` writes the GLB and exits non-zero when models are absent.
    let req_out = dir.path().join("legacy_req.glb");
    let req = export_gltf(
        &fp,
        &["-o", req_out.to_str().unwrap(), "--require-complete"],
    );
    assert!(!req.status.success());
    assert!(req_out.exists());
}
