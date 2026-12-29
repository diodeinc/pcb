//! End-to-end checks of the GLB writer, read back with `audit`.

mod audit;

use std::collections::HashMap;

use base64::Engine;
use pcb_step::scene::Scene;
use pcb_step::{Board, Coverage, ModelResolver, Options, OutlinePolicy, ProxyMode, Report, Status};
use serde_json::{Value, json};

const HEAD: &str = r#"(kicad_pcb (version 20241229) (generator "pcbnew")
  (general (thickness 1.6) (legacy_teardrops no))
  (layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
  (setup (aux_axis_origin 0 0) (grid_origin 0 0))
"#;

const OUTLINE: &str = r#"(gr_line (start 0 0) (end 30 0) (layer "Edge.Cuts"))
(gr_line (start 30 0) (end 30 20) (layer "Edge.Cuts"))
(gr_line (start 30 20) (end 0 20) (layer "Edge.Cuts"))
(gr_line (start 0 20) (end 0 0) (layer "Edge.Cuts"))
"#;

/// A 2 x 2 x 1.6 mm block.
fn block_step() -> Vec<u8> {
    let text = format!(
        "{HEAD}{}\n(gr_line (start 0 0) (end 2 0) (layer \"Edge.Cuts\"))\n(gr_line (start 2 0) (end 2 2) (layer \"Edge.Cuts\"))\n(gr_line (start 2 2) (end 0 2) (layer \"Edge.Cuts\"))\n(gr_line (start 0 2) (end 0 0) (layer \"Edge.Cuts\")))",
        ""
    );
    let board = Board::parse(text.as_bytes()).unwrap();
    let options = Options {
        components: false,
        silkscreen: false,
        soldermask: false,
        ..Options::default()
    };
    let mut out = Vec::new();
    pcb_step::export(&board, &options, &mut out, &mut Report::default()).unwrap();
    out
}

const WRL_BOX: &str = "#VRML V2.0 utf8\nShape {\n appearance Appearance { material Material { diffuseColor 1 0 0 } }\n geometry IndexedFaceSet { coord Coordinate { point [0 0 0, 1 0 0, 1 2 0, 0 2 0, 0 0 3, 1 0 3, 1 2 3, 0 2 3] }\n coordIndex [0 3 2 1 -1, 4 5 6 7 -1, 0 1 5 4 -1, 1 2 6 5 -1, 2 3 7 6 -1, 3 0 4 7 -1] } }\n";

fn embedded(name: &str, data: &[u8]) -> String {
    let z = zstd::bulk::compress(data, 3).unwrap();
    let b64 = base64::engine::general_purpose::STANDARD.encode(z);
    format!(
        "(embedded_files (file (name \"{name}\") (type model) (data |{b64}|) (checksum \"00\")))\n"
    )
}

fn footprint(reference: &str, at: &str, extra: &str, models: &str) -> String {
    format!(
        "(footprint \"Lib:{reference}\" (layer \"{layer}\") (at {at}) (property \"Reference\" \"{reference}\" (at 0 0) (layer \"F.SilkS\")) (attr smd) {extra}\n (pad \"1\" smd rect (at -1 0) (size 1 1) (layers \"F.Cu\" \"F.Mask\")) (pad \"2\" smd rect (at 1 0) (size 1 1) (layers \"F.Cu\" \"F.Mask\")) {models})\n",
        layer = if extra.contains("BACK") {
            "B.Cu"
        } else {
            "F.Cu"
        },
        extra = extra.replace("BACK", "")
    )
}

fn model(reference: &str, extra: &str) -> String {
    format!(
        "(model \"{reference}\" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)) {extra})"
    )
}

fn scaled(reference: &str, scale: &str, rotate: &str, offset: &str) -> String {
    format!(
        "(model \"{reference}\" (offset (xyz {offset})) (scale (xyz {scale})) (rotate (xyz {rotate})))"
    )
}

struct Run {
    report: Report,
    stats: Value,
    glb: Vec<u8>,
}

impl Run {
    fn coverage(&self) -> &Coverage {
        &self.report.coverage
    }

    fn status(&self, reference: &str) -> Vec<Status> {
        self.coverage()
            .models
            .iter()
            .filter(|m| m.reference == reference)
            .map(|m| m.status)
            .collect()
    }

    fn model_things(&self, reference: &str) -> Vec<&Value> {
        self.stats["things"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["kind"] == "model" && t["reference"] == reference)
            .collect()
    }

    /// Bounds in mm in the scene's frame.
    fn bounds(&self, reference: &str) -> ([f64; 3], [f64; 3]) {
        let (mut lo, mut hi) = ([f64::MAX; 3], [f64::MIN; 3]);
        for t in self.model_things(reference) {
            for p in t["primitives"].as_array().unwrap() {
                let v = |k: &str| -> [f64; 3] {
                    let a = &p[k];
                    [
                        a[0].as_f64().unwrap(),
                        a[1].as_f64().unwrap(),
                        a[2].as_f64().unwrap(),
                    ]
                };
                let (a, b) = (v("min"), v("max"));
                let (a, b) = ([a[0], -b[2], a[1]], [b[0], -a[2], b[1]]);
                for k in 0..3 {
                    lo[k] = lo[k].min(a[k] * 1e3);
                    hi[k] = hi[k].max(b[k] * 1e3);
                }
            }
        }
        (lo, hi)
    }

    fn extent(&self, reference: &str) -> [f64; 3] {
        let (lo, hi) = self.bounds(reference);
        [hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]]
    }
}

fn export(text: &str, options: &Options) -> Result<Run, anyhow::Error> {
    let board = Board::parse(text.as_bytes())?;
    let mut report = Report::default();
    let mut glb = Vec::new();
    pcb_gltf::export(&board, options, &mut glb, &mut report)?;
    let stats = audit::stats_of(&glb)?;
    assert_eq!(stats["defects"], Value::Array(vec![]), "structural defects");
    Ok(Run { report, stats, glb })
}

fn board(body: &str) -> String {
    format!("{HEAD}{OUTLINE}{body})")
}

fn copper() -> Options {
    Options {
        pads: true,
        tracks: true,
        zones: true,
        ..Options::default()
    }
}

fn visual() -> Options {
    Options {
        visual: true,
        ..copper()
    }
}

fn near(a: f64, b: f64, tolerance: f64) {
    assert!((a - b).abs() <= tolerance, "{a} vs {b}");
}

#[test]
fn authored_step_materials_survive_export_and_instancing() {
    let text = board(&format!(
        "{}{}{}",
        footprint("U1", "10 10", "", &model("kicad-embed://styles.step", "")),
        footprint(
            "U2",
            "20 10",
            "BACK",
            &model("kicad-embed://styles.step", "")
        ),
        embedded(
            "styles.step",
            include_bytes!("fixtures/authored-materials.step")
        ),
    ));
    let run = export(&text, &Options::default()).unwrap();
    assert_eq!(run.report.failed_models, 0, "{:?}", run.report.warnings);
    assert!(run.report.warnings.is_empty(), "{:?}", run.report.warnings);
    let json = &run.stats["json"];
    let mesh = json["meshes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "styles")
        .unwrap();
    let primitives = mesh["primitives"].as_array().unwrap();
    assert_eq!(primitives.len(), 6);
    let materials: Vec<_> = primitives
        .iter()
        .map(|p| &json["materials"][p["material"].as_u64().unwrap() as usize])
        .collect();
    // Each row names a distinct face material: linear RGB, alpha, roughness, specular strength.
    for (gray, alpha, roughness, strength) in [
        (0.2158605, 1.0, 0.5, None),
        (0.0539651, 0.35, 0.5, None),
        (0.2158605, 0.0, 0.5, None),
        (0.2158605, 1.0, 1.0, Some(0.0)),
        (0.2158605, 1.0, 0.5, Some(0.35)),
        (0.2158605, 1.0, 0.25, Some(0.35)),
    ] {
        let m = materials
            .iter()
            .find(|m| {
                let pbr = &m["pbrMetallicRoughness"];
                (pbr["baseColorFactor"][3].as_f64().unwrap() - alpha).abs() < 1e-6
                    && pbr["roughnessFactor"] == roughness
                    && m["extensions"].get("KHR_materials_specular").is_some() == strength.is_some()
            })
            .expect("missing authored face material");
        let pbr = &m["pbrMetallicRoughness"];
        for c in pbr["baseColorFactor"].as_array().unwrap().iter().take(3) {
            near(c.as_f64().unwrap(), gray, 1e-6);
        }
        assert_eq!(pbr["metallicFactor"], 0.0);
        assert_eq!(m["doubleSided"], true);
        if alpha < 1.0 {
            assert_eq!(m["alphaMode"], "BLEND");
        } else {
            assert!(m.get("alphaMode").is_none());
        }
        if let Some(strength) = strength {
            let specular = &m["extensions"]["KHR_materials_specular"];
            let color = &specular["specularColorFactor"];
            near(color[0].as_f64().unwrap(), 25.0, 1e-6);
            near(color[1].as_f64().unwrap(), 5.3510285, 1e-6);
            near(color[2].as_f64().unwrap(), 0.0, 1e-6);
            near(specular["specularFactor"].as_f64().unwrap(), strength, 1e-6);
        }
    }
    assert!(
        json["extensionsUsed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e == "KHR_materials_specular")
    );
    assert!(
        !json["extensionsRequired"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e == "KHR_materials_specular")
    );
    let node = json["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["name"] == "styles")
        .unwrap();
    assert_eq!(
        node["extras"]["references"],
        serde_json::json!(["U1", "U2"])
    );
    near(run.extent("U1")[0], 2.0, 0.01);
    assert_eq!(run.stats, export(&text, &Options::default()).unwrap().stats);
}

#[test]
fn non_uniform_scale_follows_rotation_and_the_bottom_side() {
    // Scale applies before the model's rotation, so the turn swaps x and y.
    let m = scaled("kicad-embed://b.step", "3 1 0.5", "0 0 90", "0 0 0");
    for (extra, name) in [("", "front"), ("BACK", "back")] {
        let text = board(&format!(
            "{}{}",
            footprint("U1", "10 10", extra, &m),
            embedded("b.step", &block_step())
        ));
        let run = export(&text, &Options::default()).unwrap();
        let e = run.extent("U1");
        near(e[0], 2.0, 0.01);
        near(e[1], 6.0, 0.01);
        near(e[2], 1.6 * 0.5, 0.01);
        let (lo, hi) = run.bounds("U1");
        if name == "back" {
            assert!(hi[2] < 0.0, "{lo:?} {hi:?}");
        } else {
            assert!(lo[2] > 1.5, "{lo:?}");
        }
    }
}

#[test]
fn wrl_models_are_drawn_in_tenths_of_an_inch() {
    let text = board(&format!(
        "{}{}",
        footprint("U1", "10 10", "", &model("kicad-embed://box.wrl", "")),
        embedded("box.wrl", WRL_BOX.as_bytes())
    ));
    let run = export(&text, &Options::default()).unwrap();
    assert_eq!(run.status("U1"), [Status::Rendered]);
    let e = run.extent("U1");
    near(e[0], 2.54, 0.01);
    near(e[1], 5.08, 0.01);
    near(e[2], 7.62, 0.01);
}

#[test]
fn the_default_resolver_reads_nothing_beside_the_board() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("secret.step"), block_step()).unwrap();
    let absolute = dir.path().join("secret.step");
    let text = board(&format!(
        "{}{}{}",
        footprint("U1", "10 10", "", &model(absolute.to_str().unwrap(), "")),
        footprint("U2", "20 10", "", &model("${KIPRJMOD}/secret.step", "")),
        footprint("U3", "25 10", "", &model("../secret.step", ""))
    ));
    let run = export(&text, &Options::default()).unwrap();
    for r in ["U1", "U2", "U3"] {
        assert!(run.model_things(r).is_empty());
        assert_eq!(run.status(r), [Status::Absent]);
    }
    assert_eq!(run.report.failed_models, 0);
}

#[test]
fn external_models_resolve_inside_allowed_roots_only() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(project.join("models")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(project.join("models/block.step"), block_step()).unwrap();
    std::fs::write(project.join("models/box.wrl"), WRL_BOX).unwrap();
    std::fs::write(outside.join("secret.step"), block_step()).unwrap();
    std::fs::write(project.join("models/notes.iges"), "x").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        outside.join("secret.step"),
        project.join("models/link.step"),
    )
    .unwrap();
    let text = board(&format!(
        "{}{}{}{}{}{}{}{}{}{}",
        footprint(
            "OK1",
            "5 10",
            "",
            &model("${KIPRJMOD}/models/block.step", "")
        ),
        footprint("OK2", "10 10", "", &model("models/box.wrl", "")),
        footprint("OK3", "15 10", "", &model("${MYLIB}/block.step", "")),
        footprint(
            "ESC",
            "20 10",
            "",
            &model("${KIPRJMOD}/../outside/secret.step", "")
        ),
        footprint(
            "SYM",
            "25 10",
            "",
            &model("${KIPRJMOD}/models/link.step", "")
        ),
        footprint("UNK", "5 15", "", &model("${NOPE}/block.step", "")),
        footprint(
            "GONE",
            "10 15",
            "",
            &model("${KIPRJMOD}/models/missing.step", "")
        ),
        footprint(
            "FMT",
            "15 15",
            "",
            &model("${KIPRJMOD}/models/notes.iges", "")
        ),
        footprint("EMB", "20 15", "", &model("kicad-embed://b.step", "")),
        embedded("b.step", &block_step())
    ));
    let resolver = ModelResolver::default()
        .define("KIPRJMOD", &project)
        .unwrap()
        .define("MYLIB", &project.join("models"))
        .unwrap();
    let run = export(
        &text,
        &Options {
            models: resolver,
            ..Options::default()
        },
    )
    .unwrap();
    let s = |r: &str| run.status(r)[0];
    for r in ["OK1", "OK2", "OK3", "EMB"] {
        assert_eq!(s(r), Status::Rendered, "{r}");
    }
    assert_eq!(s("ESC"), Status::Absent);
    #[cfg(unix)]
    assert_eq!(s("SYM"), Status::Absent);
    assert_eq!(s("UNK"), Status::Absent);
    assert_eq!(s("GONE"), Status::Absent);
    assert_eq!(s("FMT"), Status::Unsupported);
    assert!(run.model_things("ESC").is_empty() && run.model_things("SYM").is_empty());
    assert!(!run.coverage().is_complete());
    assert_eq!(run.report.failed_models, 0);
}

#[test]
fn coverage_names_what_became_of_every_model() {
    let text = board(&format!(
        "{}{}{}{}{}{}{}{}",
        footprint("OK", "5 5", "", &model("kicad-embed://b.step", "")),
        footprint(
            "HID",
            "10 5",
            "",
            &model("kicad-embed://b.step", "(hide yes)")
        ),
        footprint(
            "DNP",
            "15 5",
            "(attr dnp)",
            &model("kicad-embed://b.step", "")
        ),
        footprint("NOM", "20 5", "", ""),
        footprint("MISS", "5 10", "", &model("kicad-embed://missing.step", "")),
        footprint("BAD", "10 10", "", &model("kicad-embed://bad.step", "")),
        footprint(
            "NEG",
            "15 10",
            "",
            &scaled("kicad-embed://b.step", "-1 1 1", "0 0 0", "0 0 0")
        ),
        [
            embedded("b.step", &block_step()),
            embedded("bad.step", b"not a step file")
        ]
        .concat()
    ));
    let options = Options {
        include_dnp: false,
        ..Options::default()
    };
    let run = export(&text, &options).unwrap();
    let s = |r: &str| run.status(r);
    assert_eq!(s("OK"), [Status::Rendered]);
    assert_eq!(s("HID"), [Status::Hidden]);
    assert_eq!(s("DNP"), [Status::Filtered]);
    assert_eq!(s("NOM"), []);
    assert_eq!(s("MISS"), [Status::Absent]);
    assert_eq!(s("BAD"), [Status::Failed]);
    assert_eq!(s("NEG"), [Status::Unsupported]);
    let incomplete: Vec<&str> = run
        .coverage()
        .incomplete()
        .map(|m| m.reference.as_str())
        .collect();
    assert_eq!(incomplete, ["MISS", "BAD", "NEG"]);
}

#[test]
fn missing_models_get_proxies_and_footprint_only_draws_no_models() {
    let text = board(&format!(
        "{}{}{}",
        footprint("OK", "5 10", "", &model("kicad-embed://b.step", "")),
        footprint(
            "MISS",
            "15 10",
            "",
            &model("kicad-embed://missing.step", "")
        ),
        embedded("b.step", &block_step())
    ));
    let run = export(
        &text,
        &Options {
            proxies: ProxyMode::Missing,
            ..Options::default()
        },
    )
    .unwrap();
    let proxies: Vec<&Value> = run.stats["things"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["name"] == "proxy")
        .collect();
    assert_eq!(proxies.len(), 1);
    assert_eq!(proxies[0]["reference"], "MISS");
    // Over the pads, 1 mm high.
    let e = run.extent("MISS");
    near(e[0], 3.0, 0.01);
    near(e[1], 1.0, 0.01);
    near(e[2], 1.0, 0.01);

    let run = export(
        &text,
        &Options {
            proxies: ProxyMode::All,
            ..Options::default()
        },
    )
    .unwrap();
    assert!(run.model_things("OK").iter().all(|t| t["name"] == "proxy"));
    assert_eq!(run.model_things("MISS").len(), 1);
}

#[test]
fn a_missing_outline_is_an_error_unless_the_caller_asks_for_a_visual_body() {
    let text = format!(
        "{HEAD}{}{})",
        footprint("U1", "10 10", "", &model("kicad-embed://b.step", "")),
        embedded("b.step", &block_step())
    );
    let err = export(&text, &Options::default()).err().unwrap();
    assert!(err.to_string().contains("no Edge.Cuts"), "{err}");
    let options = Options {
        outline: OutlinePolicy::Synthesize,
        ..visual()
    };
    let run = export(&text, &options).unwrap();
    assert_eq!(run.stats["pcb"]["board"]["syntheticOutline"], true);
    let (x0, x1) = layer_extent_x(&run, "body");
    assert!(x0 < 9.0 && x1 > 11.0, "{x0} {x1}");
    let real = export(&board(&footprint("U1", "10 10", "", "")), &options).unwrap();
    assert_eq!(real.stats["pcb"]["board"]["syntheticOutline"], false);

    // A new board has neither an outline nor items to surround. A preview
    // represents that honestly as an empty scene, not a fabricated body.
    let empty = format!("{HEAD})");
    assert!(export(&empty, &Options::default()).is_err());
    let run = export(&empty, &options).unwrap();
    assert!(run.report.warnings.is_empty());
    assert_eq!(run.stats["things"], serde_json::json!([]));
    assert!(run.stats["json"].get("meshes").is_none());
    assert!(run.stats["json"].get("buffers").is_none());
    assert!(export("(kicad_pcb", &options).is_err());
}

#[test]
fn the_manifest_ties_every_instance_to_its_footprint() {
    let text = board(&format!(
        "{}{}{}{}",
        footprint(
            "A1",
            "5 10",
            "(property \"Value\" \"10k\")",
            &model("kicad-embed://b.step", "")
        ),
        footprint("A2", "10 10", "BACK", &model("kicad-embed://b.step", "")),
        footprint("W1", "15 10", "", &model("kicad-embed://box.wrl", "")),
        [
            embedded("b.step", &block_step()),
            embedded("box.wrl", WRL_BOX.as_bytes())
        ]
        .concat()
    ));
    let run = export(&text, &visual()).unwrap();
    let manifest = &run.stats["pcb"];
    assert_eq!(manifest["schema"], "pcb-scene/2");
    let footprints = manifest["footprints"].as_array().unwrap();
    assert_eq!(footprints.len(), 3);
    assert_eq!(footprints[1]["side"], "back");
    for fp in footprints {
        let model = &fp["models"][0];
        let (node, index) = (
            model["instance"]["node"].as_u64().unwrap() as usize,
            model["instance"]["index"].as_u64().unwrap() as usize,
        );
        let extras = &run.stats["json"]["nodes"][node]["extras"];
        assert_eq!(extras["references"][index], fp["reference"]);
    }
}

#[test]
fn a_huge_board_keeps_mask_and_copper_apart_in_depth() {
    // One 16-bit step over 1.2 m is wider than the 0.015 mm mask gap.
    let text = format!(
        "{HEAD}(gr_line (start 0 0) (end 1200 0) (layer \"Edge.Cuts\"))(gr_line (start 1200 0) (end 1200 20) (layer \"Edge.Cuts\"))(gr_line (start 1200 20) (end 0 20) (layer \"Edge.Cuts\"))(gr_line (start 0 20) (end 0 0) (layer \"Edge.Cuts\"))\n{})",
        footprint("U1", "10 10", "", "")
    );
    let run = export(&text, &visual()).unwrap();
    let z = layer_z(&run);
    assert!(
        z["soldermask:front"].0 - z["pads:front"].1 >= 0.0145,
        "{z:?}"
    );
}

#[test]
fn mask_exports_keep_chamfered_tips_and_rounded_arcs() {
    // The tip's four co-circular vertices are three authored straight
    // edges, not a polygonized arc (ENG-4114). The other end is a real
    // semicircle, including small arcs flattened to just three chords.
    // The small tip's false arc is within the refitter's sagitta limit.
    for (scale, radius, notch) in [
        (1.0, 2.0_f64, false),
        (0.025, 0.04, false),
        (0.025, 0.025, false),
        (0.025, 0.01, false),
        (1.0, 2.0, true),
        (0.025, 0.025, true),
    ] {
        let (x, flat, y) = (3.35 * scale, 1.6 * scale, 2.85 * scale);
        let end = 10.0 + radius;
        let half_width = radius * 0.2;
        // Cut across the arc on both sides to exercise source restoration
        // at new line/circle intersections, not just untouched outlines.
        let openings = if notch {
            ["F.Mask", "B.Mask"]
                .map(|layer| format!(r#"(gr_rect (start -{half_width} 9.9) (end {half_width} {end}) (stroke (width 0) (type default)) (fill yes) (layer "{layer}"))"#))
                .join("\n")
        } else {
            String::new()
        };
        let text = format!(
            r#"{HEAD}
(gr_poly (pts (xy -4 8) (xy -4 6) (xy -{x} {y}) (xy -{flat} 0)
  (xy {flat} 0) (xy {x} {y}) (xy 4 6) (xy 4 8) (xy {radius} 10)
  (arc (start {radius} 10) (mid 0 {end}) (end -{radius} 10)))
  (stroke (width 0) (type default)) (fill none) (layer "Edge.Cuts"))
{openings})"#
        );
        let options = Options {
            board_body: false,
            components: false,
            silkscreen: false,
            ..Options::default()
        };
        let run = export(&text, &options).unwrap();
        assert!(run.report.warnings.is_empty(), "{:?}", run.report.warnings);
        let masks: Vec<_> = run.stats["things"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|t| t["primitives"].as_array().unwrap())
            .filter(|p| p["extras"]["layer"] == "soldermask")
            .collect();
        assert_eq!(masks.len(), 2);
        let top = if notch {
            10.0 + (radius * radius - half_width * half_width).sqrt()
        } else {
            end
        };
        for side in ["front", "back"] {
            let mask = masks.iter().find(|p| p["extras"]["side"] == side).unwrap();
            // glTF's z is KiCad's y. Quantization is well below a micrometre
            // here; the false arc extends the full-size tip by about 0.407 mm.
            near(mask["min"][2].as_f64().unwrap() * 1e3, 0.0, 0.001);
            // The GLB tessellator allows 0.01 mm chord error on flat layers.
            near(mask["max"][2].as_f64().unwrap() * 1e3, top, 0.011);
        }

        let board = Board::parse(text.as_bytes()).unwrap();
        let mut step = Vec::new();
        let mut report = Report::default();
        pcb_step::export(&board, &options, &mut step, &mut report).unwrap();
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let step = String::from_utf8(step).unwrap();
        let radii: Vec<f64> = step
            .lines()
            .filter_map(|line| line.split_once(" = CIRCLE("))
            .map(|(_, args)| {
                args.rsplit(',')
                    .next()
                    .unwrap()
                    .trim_end_matches(");")
                    .parse()
                    .unwrap()
            })
            .collect();
        // Each mask keeps the real semicircle analytic, with no false tip arc.
        assert_eq!(radii.len(), if notch { 4 } else { 2 }, "{radii:?}");
        for emitted in radii {
            near(emitted, radius, 0.001);
        }
    }
}

#[test]
fn mask_openings_follow_board_islands_and_cutouts() {
    // A stroked rectangle opens a ring, leaving mask inside it. A second
    // opening overlaps a cutout. A separate board has an enclosed opening
    // and one across its edge: each board must take only its own cutters.
    let openings = ["F.Mask", "B.Mask"]
        .map(|layer| {
            format!(
                r#"
(gr_rect (start 5 5) (end 9 9) (stroke (width 1) (type default)) (fill none) (layer "{layer}"))
(gr_rect (start 15 6) (end 17 8) (stroke (width 0) (type default)) (fill yes) (layer "{layer}"))
(gr_rect (start 42 2) (end 44 5) (stroke (width 0) (type default)) (fill yes) (layer "{layer}"))
(gr_rect (start 49 8) (end 52 10) (stroke (width 0) (type default)) (fill yes) (layer "{layer}"))"#
            )
        })
        .join("\n");
    let text = board(&format!(
        r#"
(gr_rect (start 14 5) (end 16 9) (stroke (width 0) (type default)) (fill none) (layer "Edge.Cuts"))
(gr_rect (start 40 0) (end 50 12) (stroke (width 0) (type default)) (fill none) (layer "Edge.Cuts"))
{openings}"#
    ));
    let options = Options {
        components: false,
        silkscreen: false,
        ..Options::default()
    };
    let run = export(&text, &options).unwrap();
    assert!(run.report.warnings.is_empty(), "{:?}", run.report.warnings);
    // Outer opening = 4*4 + 16*0.5 + pi*0.5²; inner island = 3*3.
    // The board cutout is 8 mm²; the overlapping opening adds 2 mm².
    // The second board contributes 120 - 6 - 2 mm².
    let area = 600.0 - (24.0 + std::f64::consts::PI * 0.25 - 9.0) - 8.0 - 2.0 + 120.0 - 6.0 - 2.0;
    let masks: Vec<_> = run.stats["things"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|t| t["primitives"].as_array().unwrap())
        .filter(|p| p["extras"]["layer"] == "soldermask")
        .collect();
    assert_eq!(masks.len(), 2);
    for mask in masks {
        near(mask["area"].as_f64().unwrap() * 1e6, area, 0.05);
    }
}

fn layer_z(run: &Run) -> HashMap<String, (f64, f64)> {
    run.stats["things"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["kind"] == "board")
        .flat_map(|t| t["primitives"].as_array().unwrap())
        .map(|p| {
            let side = p["extras"]["side"].as_str().unwrap_or("");
            (
                format!("{}:{side}", p["extras"]["layer"].as_str().unwrap()),
                (
                    p["min"][1].as_f64().unwrap() * 1e3,
                    p["max"][1].as_f64().unwrap() * 1e3,
                ),
            )
        })
        .collect()
}

fn area_up(run: &Run, layer: &str, side: Option<&str>) -> f64 {
    run.stats["things"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["kind"] == "board")
        .flat_map(|t| t["primitives"].as_array().unwrap())
        .filter(|p| p["extras"]["layer"] == layer && p["extras"]["side"].as_str() == side)
        .map(|p| p["areaUp"].as_f64().unwrap() * 1e6)
        .sum()
}

#[test]
fn paste_apertures_follow_kicads_margin_rules() {
    // Areas measured in KiCad 10's VRML export.
    let pads = r#"(footprint "X:Y" (layer "F.Cu") (at 10 10) (property "Reference" "U1" (at 0 0) (layer "F.SilkS")) (attr smd)
  (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask" "F.Paste"))
  (pad "2" smd rect (at 3 0) (size 1 2) (layers "F.Cu" "F.Mask" "F.Paste") (solder_paste_margin_ratio -0.1))
  (pad "3" smd rect (at -3 0) (size 1 1) (layers "F.Cu" "F.Mask" "F.Paste") (solder_paste_margin 0.1))
  (pad "4" smd rect (at 0 3) (size 1 1) (layers "F.Cu" "F.Mask" "F.Paste") (solder_paste_margin -0.1) (solder_paste_margin_ratio 0.2))
  (pad "5" smd rect (at 0 -3) (size 1 1) (layers "F.Paste"))
  (pad "6" smd rect (at 5 5) (size 1 1) (layers "F.Cu" "F.Mask")))
"#;
    let run = export(&board(pads), &visual()).unwrap();
    near(area_up(&run, "paste", Some("front")), 6.143, 0.05);
    assert_eq!(area_up(&run, "paste", Some("back")), 0.0);
    let run = export(&board(pads), &copper()).unwrap();
    assert_eq!(area_up(&run, "paste", Some("front")), 0.0);
}

#[test]
fn dnp_pads_keep_their_copper_but_not_their_paste() {
    let pads = r#"(footprint "X:Y" (layer "F.Cu") (at 5 5) (attr smd dnp)
  (pad "1" smd rect (at 0 0) (size 2 2) (layers "F.Cu" "F.Mask" "F.Paste")))
(footprint "X:Y" (layer "F.Cu") (at 10 5) (attr smd)
  (pad "1" smd rect (at 0 0) (size 1 2) (layers "F.Cu" "F.Mask" "F.Paste")))"#;
    let run = export(&board(pads), &visual()).unwrap();
    near(area_up(&run, "pads", Some("front")), 6.0, 0.05);
    near(area_up(&run, "paste", Some("front")), 2.0, 0.05);
}

fn with(mut options: Options, f: impl FnOnce(&mut Options)) -> Options {
    f(&mut options);
    options
}

#[test]
fn vias_bore_through_the_body_and_mask_as_kicads_vrml_export_does() {
    let text = board(
        r#"(via (at 10 10) (size 0.8) (drill 0.4) (layers "F.Cu" "B.Cu") (net 0) (tenting (front yes) (back yes)))
(via (at 15 10) (size 0.8) (drill 0.4) (layers "F.Cu" "B.Cu") (net 0) (filling yes) (tenting (front yes) (back yes)))
"#,
    );
    let bore = std::f64::consts::PI * 0.04;
    let plain = export(&text, &copper()).unwrap();
    let cut = export(&text, &with(copper(), |o| o.cut_vias = true)).unwrap();
    let visual_cut = export(&text, &visual()).unwrap();
    let body = |r: &Run| area_up(r, "body", None);
    let mask = |r: &Run| area_up(r, "soldermask", Some("front"));
    // `cut_vias` leaves the filled via whole and the mask alone.
    near(body(&plain) - body(&cut), bore, 0.02);
    near(body(&plain) - body(&visual_cut), 2.0 * bore, 0.03);
    near(mask(&plain), mask(&cut), 1e-6);
    near(mask(&plain) - mask(&visual_cut), 2.0 * bore, 0.03);
}

#[test]
fn graphics_on_copper_layers_are_copper() {
    let text = board(
        r#"(gr_circle (center 15 10) (end 18 10) (stroke (width 0.1) (type default)) (fill yes) (layer "F.Cu"))
(gr_poly (pts (xy 2 2) (xy 6 2) (xy 6 6) (xy 2 6)) (stroke (width 0.1) (type default)) (fill yes) (layer "F.Cu"))
(gr_rect (start 20 5) (end 26 9) (stroke (width 0.5) (type default)) (fill no) (layer "B.Cu"))
"#,
    );
    let run = export(&text, &visual()).unwrap();
    let front = area_up(&run, "copper", Some("front"));
    near(front, 29.22 + 16.81, 0.6);
    let back: f64 = run.stats["things"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["kind"] == "board")
        .flat_map(|t| t["primitives"].as_array().unwrap())
        .filter(|p| p["extras"]["layer"] == "copper" && p["extras"]["side"] == "back")
        .map(|p| p["areaDown"].as_f64().unwrap() * 1e6)
        .sum();
    near(back, 6.5 * 4.5 - 5.5 * 3.5, 0.3);
}

#[test]
fn copper_is_cut_to_the_board_outline_as_in_kicads_vrml_export() {
    // A pad centred on the board edge, and a track overhanging it.
    let text = board(
        r#"(footprint "X:Y" (layer "F.Cu") (at 30 10) (property "Reference" "J1" (at 0 0) (layer "F.SilkS")) (attr smd)
  (pad "1" smd rect (at 0 0) (size 2 2) (layers "F.Cu" "F.Mask")))
(segment (start 25 5) (end 33 5) (width 1) (layer "F.Cu") (net 0))
"#,
    );
    let pads = |r: &Run| area_up(r, "pads", Some("front"));
    let tracks = |r: &Run| area_up(r, "copper", Some("front"));
    let plain = export(&text, &copper()).unwrap();
    let clipped = export(&text, &visual()).unwrap();
    near(pads(&plain), 4.0, 0.05);
    near(pads(&clipped), 2.0, 0.05);
    near(
        tracks(&plain) - tracks(&clipped),
        3.0 + std::f64::consts::PI * 0.125,
        0.05,
    );
    let (lo, hi) = layer_extent_x(&clipped, "pads");
    assert!(hi <= 30.0 + 0.01 && lo >= 29.0 - 0.01, "{lo} {hi}");
}

fn layer_extent_x(run: &Run, layer: &str) -> (f64, f64) {
    let prims = run.stats["things"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["kind"] == "board")
        .flat_map(|t| t["primitives"].as_array().unwrap())
        .filter(|p| p["extras"]["layer"] == layer);
    let (mut lo, mut hi) = (f64::MAX, f64::MIN);
    for p in prims {
        lo = lo.min(p["min"][0].as_f64().unwrap() * 1e3);
        hi = hi.max(p["max"][0].as_f64().unwrap() * 1e3);
    }
    (lo, hi)
}

#[test]
fn standalone_kicad_mod_with_embedded_step_exports_cleanly_and_deterministically() {
    let text = format!(
        r#"(footprint "Lib:SOIC_Test"
  (version 20260206)
  (generator "pcbnew")
  (layer "F.Cu")
  (property "Reference" "REF**" (at 0 -3) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
  (property "Value" "SOIC_Test" (at 0 3) (layer "F.Fab") (effects (font (size 1 1) (thickness 0.15))))
  (attr smd)
  (fp_line (start -2 -1.5) (end 2 -1.5) (stroke (width 0.15) (type solid)) (layer "F.SilkS"))
  (fp_rect (start -0.5 -0.5) (end 0.5 0.5) (stroke (width 0) (type solid)) (fill yes) (layer "F.Mask"))
  (pad "1" smd rect (at -1.5 0) (size 1 2) (layers "F.Cu" "F.Mask" "F.Paste"))
  (pad "2" smd rect (at 1.5 0) (size 1 2) (layers "F.Cu" "F.Mask" "F.Paste"))
  {}
  {}
  (model "kicad-embed://block.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
  (model "kicad-embed://box.wrl" (offset (xyz 4 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
)"#,
        embedded("block.step", &block_step()),
        embedded("box.wrl", WRL_BOX.as_bytes()),
    );
    let run = export(&text, &visual()).unwrap();
    assert_eq!(
        run.glb,
        export(&text, &visual()).unwrap().glb,
        "GLB output must be deterministic"
    );
    assert!(run.report.warnings.is_empty(), "{:?}", run.report.warnings);
    assert_eq!(run.report.failed_models, 0);
    assert!(run.coverage().is_complete());
    assert_eq!(run.status("REF**"), [Status::Rendered, Status::Rendered]);

    // No board body or floating soldermask sheet by default.
    let z = layer_z(&run);
    assert!(
        !z.contains_key("body:") && !z.contains_key("soldermask:front"),
        "{z:?}"
    );
    near(area_up(&run, "pads", Some("front")), 4.0, 0.05);
    near(area_up(&run, "paste", Some("front")), 4.0, 0.05);
    assert!(area_up(&run, "silkscreen", Some("front")) > 0.5);

    // Manifest links both model instances cleanly.
    let manifest = &run.stats["pcb"];
    assert_eq!(manifest["schema"], "pcb-scene/2");
    assert_eq!(manifest["complete"], true);
    assert_eq!(manifest["board"]["syntheticOutline"], false);
    let fp = &manifest["footprints"][0];
    assert_eq!(fp["reference"], "REF**");
    assert_eq!(fp["libId"], "Lib:SOIC_Test");
    assert_eq!(fp["value"], "SOIC_Test");
    assert_eq!(fp["mount"], "smd");
    assert_eq!(fp["at"], serde_json::json!([0.0, 0.0]));
    assert_eq!(fp["proxy"], false);
    for model in fp["models"].as_array().unwrap() {
        assert_eq!(model["status"], "rendered");
        let node = model["instance"]["node"].as_u64().unwrap() as usize;
        let index = model["instance"]["index"].as_u64().unwrap() as usize;
        assert_eq!(
            run.stats["json"]["nodes"][node]["extras"]["references"][index],
            "REF**"
        );
    }

    // `--synthesize-outline` adds a body and soldermask with pad + F.Mask openings.
    let synth_opts = Options {
        outline: OutlinePolicy::Synthesize,
        ..visual()
    };
    let synth = export(&text, &synth_opts).unwrap();
    assert_eq!(synth.stats["pcb"]["board"]["syntheticOutline"], true);
    let body_area = area_up(&synth, "body", None);
    let front_mask_area = area_up(&synth, "soldermask", Some("front"));
    near(body_area - front_mask_area, 5.0, 0.1);

    // A footprint carrying a closed Edge.Cuts cutout (such as a fan or socket
    // window) keeps all of its pads in both default and `--synthesize-outline`
    // exports rather than letting the cutout clip pads outside it.
    let with_cutout = r#"(footprint "Lib:Fan_Cutout"
  (layer "F.Cu")
  (property "Reference" "M1" (at 0 -8) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
  (fp_circle (center 0 0) (end 4 0) (stroke (width 0.1) (type solid)) (fill no) (layer "Edge.Cuts"))
  (pad "1" smd rect (at -6 0) (size 1 2) (layers "F.Cu" "F.Mask" "F.Paste"))
  (pad "2" smd rect (at 6 0) (size 1 2) (layers "F.Cu" "F.Mask" "F.Paste"))
)"#;
    let cutout_default = export(with_cutout, &visual()).unwrap();
    assert_eq!(
        cutout_default.stats["pcb"]["board"]["syntheticOutline"],
        false
    );
    near(area_up(&cutout_default, "pads", Some("front")), 4.0, 0.05);

    let cutout_synth = export(with_cutout, &synth_opts).unwrap();
    assert_eq!(cutout_synth.stats["pcb"]["board"]["syntheticOutline"], true);
    near(area_up(&cutout_synth, "pads", Some("front")), 4.0, 0.05);
    assert!(area_up(&cutout_synth, "silkscreen", Some("front")) > 0.2);
}

#[test]
fn standalone_kicad_mod_without_embedded_models_supports_pads_only_and_proxies() {
    let no_model = r#"(footprint "Lib:Bare_SMD"
  (layer "F.Cu")
  (property "Reference" "R1" (at 0 -2) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
  (attr smd)
  (fp_line (start -1 -1) (end 1 -1) (stroke (width 0.15) (type solid)) (layer "F.SilkS"))
  (pad "1" smd rect (at -1 0) (size 1 1) (layers "F.Cu" "F.Mask" "F.Paste"))
  (pad "2" smd rect (at 1 0) (size 1 1) (layers "F.Cu" "F.Mask" "F.Paste"))
)"#;
    let run = export(no_model, &visual()).unwrap();
    assert!(run.report.warnings.is_empty(), "{:?}", run.report.warnings);
    assert!(run.coverage().is_complete());
    assert_eq!(run.stats["pcb"]["footprints"][0]["proxy"], false);
    near(area_up(&run, "pads", Some("front")), 2.0, 0.05);
    assert!(area_up(&run, "silkscreen", Some("front")) > 0.2);

    // Footprint-only draws a 3x1x1 proxy box over the pads.
    let fp_only = export(
        no_model,
        &Options {
            proxies: ProxyMode::All,
            ..visual()
        },
    )
    .unwrap();
    assert_eq!(fp_only.stats["pcb"]["footprints"][0]["proxy"], true);
    let e = fp_only.extent("R1");
    near(e[0], 3.0, 0.01);
    near(e[1], 1.0, 0.01);
    near(e[2], 1.0, 0.01);

    // Unembedded model: absent coverage, optional missing-model proxy.
    let missing_model = r#"(footprint "Lib:Missing_Model"
  (layer "F.Cu")
  (property "Reference" "U1" (at 0 -2) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
  (attr smd)
  (pad "1" smd rect (at -1 0) (size 1 1) (layers "F.Cu" "F.Mask"))
  (pad "2" smd rect (at 1 0) (size 1 1) (layers "F.Cu" "F.Mask"))
  (model "${KICAD9_3DMODEL_DIR}/Missing.3dshapes/missing.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
)"#;
    let pads_only = export(missing_model, &visual()).unwrap();
    assert!(!pads_only.coverage().is_complete());
    assert_eq!(pads_only.status("U1"), [Status::Absent]);
    assert_eq!(pads_only.stats["pcb"]["footprints"][0]["proxy"], false);
    near(area_up(&pads_only, "pads", Some("front")), 2.0, 0.05);

    let with_proxy = export(
        missing_model,
        &Options {
            proxies: ProxyMode::Missing,
            ..visual()
        },
    )
    .unwrap();
    assert_eq!(with_proxy.status("U1"), [Status::Absent]);
    assert_eq!(with_proxy.stats["pcb"]["footprints"][0]["proxy"], true);
    let e = with_proxy.extent("U1");
    near(e[0], 3.0, 0.01);
    near(e[1], 1.0, 0.01);
    near(e[2], 1.0, 0.01);

    // A footprint with only fabrication graphics exports an empty preview scene.
    let fab_only = r#"(footprint "Lib:Fab_Only"
  (layer "F.Cu")
  (fp_rect (start -1 -1) (end 1 1) (stroke (width 0.1) (type solid)) (fill no) (layer "F.Fab"))
)"#;
    let empty = export(fab_only, &visual()).unwrap();
    assert!(
        empty.report.warnings.is_empty(),
        "{:?}",
        empty.report.warnings
    );
    assert_eq!(empty.stats["things"], serde_json::json!([]));
    assert_eq!(empty.stats["pcb"]["footprints"][0]["libId"], "Lib:Fab_Only");
}

#[test]
fn standalone_kicad_mod_through_hole_and_legacy_module_preserve_drills_and_offsets() {
    let legacy_mod = format!(
        r#"(module Lib:Legacy_Connector (layer F.Cu)
  (fp_text reference "J1" (at 0 -3) (layer F.SilkS) (effects (font (size 1 1) (thickness 0.15))))
  (fp_text value "Header_1x2" (at 0 3) (layer F.Fab) hide (effects (font (size 1 1) (thickness 0.15))))
  (fp_line (start -3 0) (end 3 0) (layer F.SilkS) (width 0.2))
  (fp_arc (start 0 0) (end 2 0) (angle 90) (layer F.SilkS) (width 0.15))
  (pad 1 thru_hole circle (at 0 0) (size 2 2) (drill 1) (layers *.Cu *.Mask))
  (pad 2 thru_hole oval (at 3 0) (size 2 3) (drill oval 1 2) (layers *.Cu *.Mask))
  (pad "" np_thru_hole circle (at -3 0) (size 1.2 1.2) (drill 1.2) (layers *.Cu *.Mask))
  (pad 3 smd rect (at 0 3) (size 1 1) (layers F.Cu F.Mask F.Paste))
  {}
  (model "kicad-embed://block.step" (at (xyz 0.1 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
  (model "hidden.step" hide)
)"#,
        embedded("block.step", &block_step()),
    );
    let run = export(&legacy_mod, &visual()).unwrap();
    assert!(run.report.warnings.is_empty(), "{:?}", run.report.warnings);
    assert_eq!(run.status("J1"), [Status::Rendered, Status::Hidden]);
    assert!(run.coverage().is_complete());
    assert_eq!(run.stats["pcb"]["footprints"][0]["mount"], "through_hole");
    assert_eq!(run.stats["pcb"]["footprints"][0]["value"], "Header_1x2");

    // Through-hole pads span F.Cu and B.Cu with drill openings subtracted.
    let z = layer_z(&run);
    assert!(
        z["pads:back"].0 < 0.0
            && z["pads:front"].1 > 1.5
            && z["pads:"].0 < 0.0
            && z["pads:"].1 > 1.5,
        "{z:?}"
    );
    let pi = std::f64::consts::PI;
    let expected_tht = (pi * (1.0 - 0.25) + pi * (0.25 - 0.475 * 0.475))
        + ((2.0 + pi) - (1.0 + pi * 0.25) + ((1.0 + pi * 0.25) - (1.0 + pi * 0.475 * 0.475)));
    let total_pads = area_up(&run, "pads", Some("front"))
        + area_up(&run, "pads", Some("back"))
        + area_up(&run, "pads", None);
    near(total_pads, expected_tht * 2.0 + 1.0, 0.25);

    // KiCad 5 `(at (xyz 0.1 0 0))` places the 2x2 block at x = 2.54..4.54 mm.
    let (lo, hi) = run.bounds("J1");
    near(lo[0], 2.54, 0.02);
    near(hi[0], 4.54, 0.02);

    // Synthesizing an outline cuts all three drills (round PTH, oval PTH, NPTH).
    let synth_opts = Options {
        outline: OutlinePolicy::Synthesize,
        ..visual()
    };
    let synth = export(&legacy_mod, &synth_opts).unwrap();
    let without_drills = export(
        r#"(module Lib:Legacy_Connector (layer F.Cu)
  (fp_text reference "J1" (at 0 -3) (layer F.SilkS) (effects (font (size 1 1) (thickness 0.15))))
  (fp_line (start -3 0) (end 3 0) (layer F.SilkS) (width 0.2))
  (fp_arc (start 0 0) (end 2 0) (angle 90) (layer F.SilkS) (width 0.15))
  (pad 1 smd circle (at 0 0) (size 2 2) (layers F.Cu F.Mask))
  (pad 2 smd oval (at 3 0) (size 2 3) (layers F.Cu F.Mask))
  (pad 4 smd circle (at -3 0) (size 1.2 1.2) (layers F.Cu F.Mask))
  (pad 3 smd rect (at 0 3) (size 1 1) (layers F.Cu F.Mask F.Paste))
)"#,
        &synth_opts,
    )
    .unwrap();
    let expected_drills = (pi * 0.5 * 0.5) + (1.0 + pi * 0.5 * 0.5) + (pi * 0.6 * 0.6);
    near(
        area_up(&without_drills, "body", None) - area_up(&synth, "body", None),
        expected_drills,
        0.1,
    );

    // Legacy zero-width lines default to 0.1 mm stroke; zero-width circles fill.
    let zw = export(
        r#"(module Lib:Legacy_ZeroWidth (layer F.Cu)
  (fp_line (start 0 0) (end 4 0) (layer F.SilkS) (width 0))
  (fp_circle (center 0 5) (end 1 5) (layer F.SilkS) (width 0))
)"#,
        &visual(),
    )
    .unwrap();
    near(
        area_up(&zw, "silkscreen", Some("front")),
        4.0 * 0.1 + pi * 0.05 * 0.05 + pi,
        0.05,
    );
}

#[test]
fn a_scene_draws_the_same_with_a_manifest_of_its_own() {
    let text = board(&format!(
        "{}{}",
        footprint("U1", "10 10", "", &model("kicad-embed://block.step", "")),
        embedded("block.step", &block_step()),
    ));
    let options = visual();
    let kicad = export(&text, &options).unwrap();

    let board = Board::parse(text.as_bytes()).unwrap();
    let mut report = Report::default();
    let mut scene = Scene::build(&board, &options, &mut report.warnings).unwrap();
    let mut glb = Vec::new();
    pcb_gltf::export_scene(
        &mut scene,
        &|file| board.load_model(&options.models, file),
        "scene",
        json!({
            "board": { "copperLayers": ["TOP", "BOTTOM"] },
            "footprints": [{ "reference": "U1", "models": [] }],
        }),
        &pcb_gltf::ModelCache::Disabled,
        &mut glb,
        &mut report,
    )
    .unwrap();
    let stats = audit::stats_of(&glb).unwrap();
    assert_eq!(stats["defects"], Value::Array(vec![]), "structural defects");
    let scene = Run { report, stats, glb };

    assert_eq!(scene.status("U1"), [Status::Rendered]);
    assert_eq!(scene.bounds("U1"), kicad.bounds("U1"));
    let document = |glb: &[u8]| -> (Value, Vec<u8>) {
        let end = 20 + u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        (
            serde_json::from_slice(&glb[20..end]).unwrap(),
            glb[end..].to_vec(),
        )
    };
    let ((from_scene, scene_bin), (from_board, board_bin)) =
        (document(&scene.glb), document(&kicad.glb));
    assert!(scene_bin == board_bin, "geometry differs");
    let copper = |document: &Value| -> Vec<Value> {
        (document["meshes"][0]["primitives"]
            .as_array()
            .unwrap()
            .iter())
        .filter(|primitive| primitive["extras"]["layer"] == "copper")
        .map(|primitive| primitive["extras"]["copperLayerName"].clone())
        .collect()
    };
    let drawn = copper(&from_board);
    let renamed: Vec<_> = (drawn.iter())
        .map(|name| json!(if name == "F.Cu" { "TOP" } else { "BOTTOM" }))
        .collect();
    assert_eq!(copper(&from_scene), renamed);
    let models =
        |document: &Value| document["nodes"][0]["extras"]["pcb"]["footprints"][0]["models"].clone();
    assert_eq!(
        models(&from_scene)[0]["instance"],
        json!({ "node": 2, "index": 0 })
    );
    assert_eq!(models(&from_scene), models(&from_board));
    assert_eq!(scene.stats["pcb"]["complete"], true);
}

fn export_raw(text: &str, options: &Options, cache: &pcb_gltf::ModelCache) -> (Vec<u8>, Report) {
    let board = Board::parse(text.as_bytes()).unwrap();
    let mut report = Report::default();
    let mut glb = Vec::new();
    pcb_gltf::export_with_cache(&board, options, cache, &mut glb, &mut report).unwrap();
    (glb, report)
}

fn cache_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(cache_files(&path));
        } else if path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    files
}

#[test]
fn step_model_cache_matches_uncached_recovers_and_handles_concurrency() {
    let text = board(&format!(
        "{}{}{}{}{}{}",
        footprint("U1", "10 10", "", &model("kicad-embed://styles.step", "")),
        footprint(
            "U2",
            "20 10",
            "BACK",
            &model("kicad-embed://block.step", "")
        ),
        footprint("U3", "25 10", "", &model("kicad-embed://bad.step", "")),
        embedded(
            "styles.step",
            include_bytes!("fixtures/authored-materials.step")
        ),
        embedded("block.step", &block_step()),
        embedded("bad.step", b"not a valid step file"),
    ));
    let options = visual();
    let (uncached, uncached_report) = export_raw(&text, &options, &pcb_gltf::ModelCache::Disabled);
    let dir = tempfile::tempdir().unwrap();
    let cache = pcb_gltf::ModelCache::Dir(dir.path().to_path_buf());

    // Concurrent cold writes all match uncached output.
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| export_raw(&text, &options, &cache)))
            .collect();
        for handle in handles {
            let (glb, report) = handle.join().unwrap();
            assert_eq!(glb, uncached);
            assert_eq!(report.warnings, uncached_report.warnings);
            assert_eq!(report.failed_models, 1);
        }
    });
    let files = cache_files(dir.path());
    assert_eq!(files.len(), 3);

    // Warm hit matches byte-for-byte.
    let (warm, warm_report) = export_raw(&text, &options, &cache);
    assert_eq!(warm, uncached);
    assert_eq!(warm_report.warnings, uncached_report.warnings);

    // Corrupt entries (garbage, truncated, bit-flipped) fall back and are repaired.
    std::fs::write(&files[0], b"corrupt").unwrap();
    let orig = std::fs::read(&files[1]).unwrap();
    std::fs::write(&files[1], &orig[..orig.len() / 2]).unwrap();
    let mut flipped = std::fs::read(&files[2]).unwrap();
    *flipped.last_mut().unwrap() ^= 1;
    std::fs::write(&files[2], &flipped).unwrap();

    let (repaired, repaired_report) = export_raw(&text, &options, &cache);
    assert_eq!(repaired, uncached);
    assert_eq!(repaired_report.warnings, uncached_report.warnings);
    assert_eq!(std::fs::read(&files[1]).unwrap(), orig);

    // Unwritable cache path degrades gracefully.
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, b"x").unwrap();
    assert_eq!(
        export_raw(&text, &options, &pcb_gltf::ModelCache::Dir(blocker)).0,
        uncached
    );
}

#[test]
fn step_model_cache_keys_by_simplify_error_and_preserves_board_names() {
    let step = include_bytes!("fixtures/authored-materials.step");
    let dir = tempfile::tempdir().unwrap();
    let cache = pcb_gltf::ModelCache::Dir(dir.path().to_path_buf());
    let options = Options::default();

    let make = |name: &str, bad: &str, m: &str| {
        board(&format!(
            "{}{}{}{}",
            footprint("U1", "10 10", "", m),
            footprint(
                "U2",
                "20 10",
                "",
                &model(&format!("kicad-embed://{bad}"), "")
            ),
            embedded(name, step),
            embedded(bad, b"invalid step"),
        ))
    };

    let board_a = make(
        "first.step",
        "bad_a.step",
        &model("kicad-embed://first.step", ""),
    );
    let board_b = make(
        "second.step",
        "bad_b.step",
        &model("kicad-embed://second.step", ""),
    );
    let board_scaled = board(&format!(
        "{}{}",
        footprint(
            "U1",
            "10 10",
            "",
            &scaled("kicad-embed://second.step", "3 1 0.5", "0 0 0", "0 0 0")
        ),
        embedded("second.step", step),
    ));

    let _ = export_raw(&board_a, &options, &cache);
    assert_eq!(cache_files(dir.path()).len(), 2);

    // Same STEP bytes under new names reuse both entries without leaking old names.
    let (uncached_b, report_b) = export_raw(&board_b, &options, &pcb_gltf::ModelCache::Disabled);
    let (warm_b, warm_report_b) = export_raw(&board_b, &options, &cache);
    assert_eq!(cache_files(dir.path()).len(), 2);
    assert_eq!(warm_b, uncached_b);
    assert_eq!(warm_report_b.warnings, report_b.warnings);
    assert!(
        warm_report_b
            .warnings
            .iter()
            .any(|w| w.contains("bad_b.step"))
    );

    // Different scale produces a distinct cache entry and matches uncached output.
    let (uncached_c, _) = export_raw(&board_scaled, &options, &pcb_gltf::ModelCache::Disabled);
    assert_eq!(export_raw(&board_scaled, &options, &cache).0, uncached_c);
    assert_eq!(export_raw(&board_scaled, &options, &cache).0, uncached_c);
    assert_eq!(cache_files(dir.path()).len(), 3);
}

fn board_prims(run: &Run) -> Vec<&Value> {
    run.stats["things"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["kind"] == "board")
        .flat_map(|t| t["primitives"].as_array().unwrap())
        .collect()
}

fn find_prim(run: &Run, pred: impl Fn(&Value) -> bool) -> Option<&Value> {
    board_prims(run).into_iter().find(|p| pred(p))
}

fn net_id(run: &Run, name: &str) -> String {
    let nets = run.stats["pcb"]["board"]["nets"].as_array().unwrap();
    let idx = nets
        .iter()
        .position(|v| v.as_str() == Some(name))
        .unwrap_or_else(|| panic!("missing net {name} in {nets:?}"));
    (idx + 1).to_string()
}

fn net_area_mm2(prim: &Value, id: &str) -> f64 {
    prim["netArea"]
        .get(id)
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        * 1e6
}

#[test]
fn inner_copper_is_exported_per_layer_when_requested() {
    let text = format!(
        r#"(kicad_pcb (version 20241229) (generator "pcbnew")
  (general (thickness 1.6) (legacy_teardrops no))
  (layers
    (0 "F.Cu" signal)
    (1 "In1.Cu" power)
    (2 "In2.Cu" mixed)
    (31 "B.Cu" signal)
    (44 "Edge.Cuts" user))
  (setup
    (stackup
      (layer "F.Cu" (type "copper") (thickness 0.035))
      (layer "dielectric 1" (type "prepreg") (thickness 0.2))
      (layer "In1.Cu" (type "copper") (thickness 0.0152))
      (layer "dielectric 2" (type "core") (thickness 1.065))
      (layer "In2.Cu" (type "copper") (thickness 0.0152))
      (layer "dielectric 3" (type "prepreg") (thickness 0.2))
      (layer "B.Cu" (type "copper") (thickness 0.035)))
    (aux_axis_origin 0 0)
    (grid_origin 0 0))
  (net 0 "")
  (net 1 "GND")
  (net 2 "SIG")
  {OUTLINE}
  (segment (start 2 4) (end 12 4) (width 1.0) (layer "F.Cu") (net 2))
  (segment (start 2 8) (end 16 8) (width 1.2) (layer "In1.Cu") (net 2))
  (segment (start 2 12) (end 10 12) (width 0.8) (layer "In2.Cu") (net 1))
  (segment (start 2 16) (end 18 16) (width 1.0) (layer "B.Cu") (net 1))
  (zone (net 1) (net_name "GND") (layer "In1.Cu")
    (polygon (pts (xy 20 2) (xy 28 2) (xy 28 10) (xy 20 10)))
    (filled_polygon (layer "In1.Cu") (pts (xy 20 2) (xy 28 2) (xy 28 10) (xy 20 10))))
  (via (at 6 10) (size 0.8) (drill 0.4) (layers "F.Cu" "B.Cu") (net 1))
  (via (at 10 10) (size 0.8) (drill 0.4) (layers "F.Cu" "In1.Cu") (net 2))
  (via (at 14 10) (size 0.8) (drill 0.4) (layers "In1.Cu" "In2.Cu") (net 1))
  (footprint "Lib:THT" (layer "F.Cu") (at 24 15) (property "Reference" "J1" (at 0 0) (layer "F.SilkS")) (attr through_hole)
    (pad "1" thru_hole circle (at 0 0) (size 2.0 2.0) (drill 1.0) (layers "*.Cu" "*.Mask") (net 1 "GND")))
  (footprint "Lib:SMD" (layer "B.Cu") (at 18 5) (property "Reference" "R1" (at 0 0) (layer "B.SilkS")) (attr smd)
    (pad "1" smd rect (at 0 0) (size 1.5 1.0) (layers "B.Cu" "B.Mask") (net 2 "SIG")))
)"#
    );

    // Without --include-inner-copper, only outer copper layers appear.
    let outer_only = export(&text, &visual()).unwrap();
    let outer_copper: Vec<&Value> = board_prims(&outer_only)
        .into_iter()
        .filter(|p| p["extras"]["layer"] == "copper")
        .collect();
    assert_eq!(outer_copper.len(), 2);
    assert_eq!(outer_copper[0]["extras"]["copperLayer"], 0);
    assert_eq!(outer_copper[0]["extras"]["copperLayerName"], "F.Cu");
    assert_eq!(outer_copper[0]["extras"]["side"], "front");
    assert!(outer_copper[0]["areaUp"].as_f64().unwrap() > 0.0);
    assert_eq!(outer_copper[0]["areaDown"].as_f64().unwrap(), 0.0);
    assert_eq!(outer_copper[1]["extras"]["copperLayer"], 3);
    assert_eq!(outer_copper[1]["extras"]["copperLayerName"], "B.Cu");
    assert_eq!(outer_copper[1]["extras"]["side"], "back");
    assert_eq!(outer_copper[1]["areaUp"].as_f64().unwrap(), 0.0);
    assert!(outer_copper[1]["areaDown"].as_f64().unwrap() > 0.0);
    assert!(find_prim(&outer_only, |p| p["extras"]["copperLayerName"] == "In1.Cu").is_none());
    assert!(find_prim(&outer_only, |p| p["extras"]["copperLayerName"] == "In2.Cu").is_none());

    // With --include-inner-copper, all four copper layers, inner pads, and inner via ends appear.
    let inner_opts = with(visual(), |o| o.inner_copper = true);
    let with_inner = export(&text, &inner_opts).unwrap();
    let manifest = &with_inner.stats["pcb"];
    let copper_z = manifest["board"]["copperZ"].as_array().unwrap();
    assert_eq!(copper_z.len(), 4);

    let copper_prims: Vec<&Value> = board_prims(&with_inner)
        .into_iter()
        .filter(|p| p["extras"]["layer"] == "copper")
        .collect();
    let names: Vec<&str> = copper_prims
        .iter()
        .map(|p| p["extras"]["copperLayerName"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]);

    for (idx, prim) in copper_prims.iter().enumerate() {
        assert_eq!(prim["extras"]["copperLayer"], idx as u64);
        let expected_side = match idx {
            0 => Value::from("front"),
            3 => Value::from("back"),
            _ => Value::Null,
        };
        assert_eq!(prim["extras"]["side"], expected_side);
        let z0 = copper_z[idx][0].as_f64().unwrap();
        let z1 = copper_z[idx][1].as_f64().unwrap();
        // glTF +Y is scene +Z (metres).
        let got_z0 = prim["min"][1].as_f64().unwrap() * 1e3;
        let got_z1 = prim["max"][1].as_f64().unwrap() * 1e3;
        match idx {
            0 => {
                // Only the top face above the board body is emitted.
                near(got_z0, z1, 1e-3);
                near(got_z1, z1, 1e-3);
                assert!(prim["areaUp"].as_f64().unwrap() > 0.0);
                assert_eq!(prim["areaDown"].as_f64().unwrap(), 0.0);
            }
            3 => {
                // Only the bottom face below the board body is emitted.
                near(got_z0, z0, 1e-3);
                near(got_z1, z0, 1e-3);
                assert_eq!(prim["areaUp"].as_f64().unwrap(), 0.0);
                assert!(prim["areaDown"].as_f64().unwrap() > 0.0);
            }
            _ => {
                // Inner copper is its top cap alone, seen from both sides.
                near(got_z0, z1, 1e-3);
                near(got_z1, z1, 1e-3);
                let up = prim["areaUp"].as_f64().unwrap() * 1e6;
                assert!(
                    up > 5.0,
                    "expected inner copper area on layer {idx}, got {up}"
                );
                assert_eq!(prim["areaDown"].as_f64().unwrap(), 0.0);
                assert_eq!(prim["doubleSided"], true);
            }
        }
    }

    // Through-hole pad produces per-layer pads on all 4 copper layers plus a barrel primitive.
    let pad_prims: Vec<&Value> = board_prims(&with_inner)
        .into_iter()
        .filter(|p| p["extras"]["layer"] == "pads")
        .collect();
    let pad_layers: Vec<Option<&str>> = pad_prims
        .iter()
        .map(|p| p["extras"]["copperLayerName"].as_str())
        .collect();
    assert_eq!(
        pad_layers,
        vec![
            Some("F.Cu"),
            Some("In1.Cu"),
            Some("In2.Cu"),
            Some("B.Cu"),
            None
        ]
    );
    let barrel = pad_prims.last().unwrap();
    assert_eq!(barrel["extras"]["barrel"], true);
    assert!(barrel["extras"]["side"].is_null());

    // Inner vias (blind bottom + buried both caps) increase via geometry over outer-only export.
    let via_area = |r: &Run| -> f64 {
        let p = find_prim(r, |p| p["extras"]["layer"] == "vias").unwrap();
        (p["areaUp"].as_f64().unwrap() + p["areaDown"].as_f64().unwrap()) * 1e6
    };
    assert!(via_area(&with_inner) > via_area(&outer_only) + 0.01);
    // Via barrels keep both caps: the through, blind and buried vias share
    // one drill, so their up and down caps cover the same area.
    let vias = find_prim(&with_inner, |p| p["extras"]["layer"] == "vias").unwrap();
    let (up, down) = (
        vias["areaUp"].as_f64().unwrap(),
        vias["areaDown"].as_f64().unwrap(),
    );
    near(up / down, 1.0, 1e-6);

    // Output is deterministic across repeated exports with inner copper enabled.
    let board = Board::parse(text.as_bytes()).unwrap();
    let (mut glb_a, mut glb_b) = (Vec::new(), Vec::new());
    pcb_gltf::export(&board, &inner_opts, &mut glb_a, &mut Report::default()).unwrap();
    pcb_gltf::export(&board, &inner_opts, &mut glb_b, &mut Report::default()).unwrap();
    assert_eq!(glb_a, glb_b);
}

#[test]
fn net_ids_round_trip_on_copper_pads_and_vias_and_are_omitted_elsewhere() {
    let text = format!(
        r#"(kicad_pcb (version 20241229) (generator "pcbnew")
  (general (thickness 1.6) (legacy_teardrops no))
  (layers
    (0 "F.Cu" signal)
    (1 "In1.Cu" power)
    (2 "B.Cu" signal)
    (44 "Edge.Cuts" user))
  (setup
    (stackup
      (layer "F.Cu" (type "copper") (thickness 0.035))
      (layer "dielectric 1" (type "prepreg") (thickness 0.7))
      (layer "In1.Cu" (type "copper") (thickness 0.018))
      (layer "dielectric 2" (type "core") (thickness 0.8))
      (layer "B.Cu" (type "copper") (thickness 0.035)))
    (aux_axis_origin 0 0)
    (grid_origin 0 0))
  (net 0 "")
  (net 1 "GND")
  (net 2 "VCC")
  (net 3 "SIG")
  {OUTLINE}
  (segment (start 2 3) (end 12 3) (width 1.0) (layer "F.Cu") (net 1))
  (segment (start 2 6) (end 8 6) (width 1.0) (layer "F.Cu") (net 3))
  (gr_poly (pts (xy 2 9) (xy 6 9) (xy 6 12) (xy 2 12)) (stroke (width 0.1) (type default)) (fill yes) (layer "F.Cu"))
  (segment (start 2 15) (end 10 15) (width 1.0) (layer "In1.Cu") (net 2))
  (zone (net 1) (net_name "GND") (layer "In1.Cu")
    (polygon (pts (xy 14 12) (xy 20 12) (xy 20 18) (xy 14 18)))
    (filled_polygon (layer "In1.Cu") (pts (xy 14 12) (xy 20 12) (xy 20 18) (xy 14 18))))
  (via (at 24 4) (size 1.0) (drill 0.5) (layers "F.Cu" "B.Cu") (net 2))
  (via (at 27 4) (size 1.0) (drill 0.5) (layers "F.Cu" "B.Cu") (net 0))
  (footprint "Lib:IC" (layer "F.Cu") (at 18 5) (property "Reference" "U1" (at 0 0) (layer "F.SilkS")) (attr smd)
    (pad "1" smd rect (at -2 0) (size 2 1) (layers "F.Cu" "F.Mask" "F.Paste") (net 2 "VCC"))
    (pad "2" smd rect (at 2 0) (size 3 1) (layers "F.Cu" "F.Mask" "F.Paste") (net 3 "SIG"))
    {model})
  (footprint "Lib:HDR" (layer "F.Cu") (at 25 14) (property "Reference" "J1" (at 0 0) (layer "F.SilkS")) (attr through_hole)
    (pad "1" thru_hole circle (at 0 0) (size 2.4 2.4) (drill 1.0) (layers "*.Cu" "*.Mask") (net 1 "GND")))
  {embed}
)"#,
        model = model("kicad-embed://box.step", ""),
        embed = embedded("box.step", &block_step()),
    );

    let run = export(&text, &with(visual(), |o| o.inner_copper = true)).unwrap();
    let (gnd, vcc, sig) = (
        net_id(&run, "GND"),
        net_id(&run, "VCC"),
        net_id(&run, "SIG"),
    );

    // Every copper/pad/via primitive carries UNSIGNED_SHORT _NET_ID; non-copper and models omit it.
    for thing in run.stats["things"].as_array().unwrap() {
        let is_board = thing["kind"] == "board";
        for prim in thing["primitives"].as_array().unwrap() {
            let is_copper = is_board
                && matches!(
                    prim["extras"]["layer"].as_str(),
                    Some("copper" | "pads" | "vias")
                );
            if is_copper {
                assert_eq!(prim["netIdComponentType"], 5123, "prim={prim}");
                assert!(prim["netArea"].is_object());
            } else {
                assert!(
                    prim["netIdComponentType"].is_null(),
                    "unexpected _NET_ID on non-copper primitive: {prim}"
                );
            }
        }
    }

    // F.Cu copper: GND track (10*1 + pi*0.25), SIG track (6*1 + pi*0.25), net-0 gr_poly (4*3 = 12),
    // and VCC via ring on F.Cu + net-0 via ring on F.Cu.
    let f_cu = find_prim(&run, |p| {
        p["extras"]["layer"] == "copper" && p["extras"]["copperLayerName"] == "F.Cu"
    })
    .unwrap();
    near(
        net_area_mm2(f_cu, &gnd),
        10.0 + std::f64::consts::PI * 0.25,
        0.2,
    );
    near(
        net_area_mm2(f_cu, &sig),
        6.0 + std::f64::consts::PI * 0.25,
        0.2,
    );
    // Net 0 includes the 4x3 gr_poly (plus stroke) and the net-0 via annular ring.
    assert!(net_area_mm2(f_cu, "0") > 12.0);
    // VCC via annular ring (r_out=0.5, r_in=0.25) is on F.Cu.
    near(
        net_area_mm2(f_cu, &vcc),
        std::f64::consts::PI * (0.25 - 0.0625),
        0.1,
    );

    // In1.Cu copper, one cap each: VCC track + VCC through-via annular ring
    // on In1.Cu + GND zone (6x6 = 36).
    let in1 = find_prim(&run, |p| {
        p["extras"]["layer"] == "copper" && p["extras"]["copperLayerName"] == "In1.Cu"
    })
    .unwrap();
    let vcc_via_ring = std::f64::consts::PI * (0.25 - 0.0625);
    near(
        net_area_mm2(in1, &vcc),
        8.0 + std::f64::consts::PI * 0.25 + vcc_via_ring,
        0.2,
    );
    near(net_area_mm2(in1, &gnd), 36.0, 0.25);
    assert_eq!(net_area_mm2(in1, &sig), 0.0);

    // F.Cu pads: VCC 2x1=2, SIG 3x1=3, GND THT annular ring pi*(1.2^2 - 0.5^2).
    let f_pads = find_prim(&run, |p| {
        p["extras"]["layer"] == "pads" && p["extras"]["copperLayerName"] == "F.Cu"
    })
    .unwrap();
    near(net_area_mm2(f_pads, &vcc), 2.0, 0.05);
    near(net_area_mm2(f_pads, &sig), 3.0, 0.05);
    near(
        net_area_mm2(f_pads, &gnd),
        std::f64::consts::PI * (1.44 - 0.25),
        0.1,
    );
    assert_eq!(net_area_mm2(f_pads, "0"), 0.0);

    // Pad barrel carries only the THT pad's GND net.
    let barrel = find_prim(&run, |p| {
        p["extras"]["layer"] == "pads" && p["extras"]["barrel"] == true
    })
    .unwrap();
    assert!(net_area_mm2(barrel, &gnd) > 0.05);
    assert_eq!(net_area_mm2(barrel, &vcc), 0.0);
    assert_eq!(net_area_mm2(barrel, &sig), 0.0);
    assert_eq!(net_area_mm2(barrel, "0"), 0.0);

    // Via barrels carry VCC and net 0 (and not SIG).
    let vias = find_prim(&run, |p| p["extras"]["layer"] == "vias").unwrap();
    assert!(net_area_mm2(vias, &vcc) > 0.01);
    assert!(net_area_mm2(vias, "0") > 0.01);
    assert_eq!(net_area_mm2(vias, &sig), 0.0);
}

#[test]
fn manifest_exposes_authored_stackup_footprint_metadata_and_scene_bounds() {
    let box_step = block_step();
    let text = format!(
        r##"(kicad_pcb (version 20241229) (generator "pcbnew")
  (general (thickness 1.6) (legacy_teardrops no))
  (layers
    (0 "F.Cu" signal)
    (1 "In1.Cu" power)
    (31 "B.Cu" mixed)
    (44 "Edge.Cuts" user))
  (setup
    (stackup
      (layer "F.SilkS" (type "Top Silk Screen") (color "White"))
      (layer "F.Paste" (type "Top Solder Paste"))
      (layer "F.Mask" (type "Top Solder Mask") (thickness 0.01) (color "Green") (epsilon_r 3.8) (loss_tangent 0.02))
      (layer "F.Cu" (type "copper") (thickness 0.035))
      (layer "dielectric 1"
        (type "prepreg") (thickness 0.1) (material "1080") (epsilon_r 3.9) (loss_tangent 0.025)
        addsublayer
        (type "core") (thickness 1.0) (material "FR4") (color "#334455") (epsilon_r 4.5) (loss_tangent 0.02))
      (layer "In1.Cu" (type "copper") (thickness 0.018))
      (layer "dielectric 2" (type "prepreg") (thickness 0.1) (addsublayer) (thickness 0.05))
      (layer "B.Cu" (type "copper") (thickness 0.035))
      (layer "B.Mask" (type "Bottom Solder Mask") (thickness 0.01) (color "Green"))
      (layer "B.Paste" (type "Bottom Solder Paste"))
      (layer "B.SilkS" (type "Bottom Silk Screen") (color "White"))
      (copper_finish "ENIG")
      (dielectric_constraints yes)
      (edge_connector bevelled)
      (castellated_pads yes)
      (edge_plating yes))
    (aux_axis_origin 5 3)
    (grid_origin 0 0))
  {OUTLINE}
  (footprint "Lib:Reg" (layer "F.Cu") (at 29 10 90)
    (uuid "u1-uuid")
    (descr "Voltage regulator")
    (path "/sheet/u1")
    (property "Reference" "U1" (at 0 0) (layer "F.SilkS"))
    (property "Value" "TPS62130" (at 0 0) (layer "F.SilkS"))
    (property "Path" "power.reg" (at 0 0) (layer "F.Fab"))
    (property "MPN" "TPS62130RGT" (at 0 0) (layer "F.Fab"))
    (property "Datasheet" "https://example.com/tps.pdf" (at 0 0) (layer "F.Fab"))
    (attr smd)
    (pad "1" smd rect (at -1 0 90) (size 1 2) (layers "F.Cu" "F.Mask"))
    (pad "2" smd rect (at 1 0 90) (size 1 2) (layers "F.Cu" "F.Mask"))
    (model "kicad-embed://box.step" (offset (xyz 0 0 0)) (scale (xyz 2 1 2)) (rotate (xyz 0 0 0))))
  (footprint "Lib:Dnp" (layer "F.Cu") (at 10 1)
    (uuid "dnp-uuid")
    (path "/sheet/r_dnp")
    (property "Reference" "R_DNP" (at 0 0) (layer "F.SilkS"))
    (property "Value" "0R" (at 0 0) (layer "F.SilkS"))
    (property "Description" "Tall DNP jumper" (at 0 0) (layer "F.Fab"))
    (attr smd dnp)
    (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Mask"))
    (model "kicad-embed://box.step" (offset (xyz 0 3 0)) (scale (xyz 1 2 5)) (rotate (xyz 0 0 0))))
  (footprint "Lib:Conn" (layer "B.Cu") (at 15 10)
    (uuid "j1-uuid")
    (property "Reference" "J1" (at 0 0) (layer "B.SilkS"))
    (property "Value" "HDR_1x1" (at 0 0) (layer "B.SilkS"))
    (attr through_hole)
    (pad "1" thru_hole circle (at 0 0) (size 2 2) (drill 1) (layers "*.Cu" "*.Mask"))
    (model "missing.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0))))
  (footprint "Lib:Hole" (layer "F.Cu") (at 5 5)
    (uuid "h1-uuid")
    (property "Reference" "H1" (at 0 0) (layer "F.SilkS"))
    (property "Value" "M3" (at 0 0) (layer "F.SilkS")))
  {embed}
)"##,
        embed = embedded("box.step", &box_step),
    );

    let opts = with(visual(), |o| o.proxies = ProxyMode::Missing);
    let run = export(&text, &opts).unwrap();
    let manifest = &run.stats["pcb"];
    assert_eq!(manifest["schema"], "pcb-scene/2");

    // 1. Authored stackup metadata, including both bare and list addsublayer forms.
    let stackup = &manifest["board"]["stackup"];
    assert_eq!(stackup["copperFinish"], "ENIG");
    assert_eq!(stackup["dielectricConstraints"], true);
    assert_eq!(stackup["edgeConnector"], "bevelled");
    assert_eq!(stackup["castellatedPads"], true);
    assert_eq!(stackup["edgePlating"], true);
    let layers = stackup["layers"].as_array().unwrap();
    assert_eq!(layers.len(), 13);

    assert_eq!(layers[0]["name"], "F.SilkS");
    assert_eq!(layers[0]["kind"], "Silkscreen");
    assert_eq!(layers[0]["side"], "Front");
    assert_eq!(layers[0]["color"], "White");

    assert_eq!(layers[2]["name"], "F.Mask");
    assert_eq!(layers[2]["kind"], "SolderMask");
    assert_eq!(layers[2]["side"], "Front");
    near(layers[2]["thickness"].as_f64().unwrap(), 0.01, 1e-9);
    near(layers[2]["epsilonR"].as_f64().unwrap(), 3.8, 1e-9);
    near(layers[2]["lossTangent"].as_f64().unwrap(), 0.02, 1e-9);

    assert_eq!(layers[3]["name"], "F.Cu");
    assert_eq!(layers[3]["kind"], "Copper");
    assert_eq!(layers[3]["side"], "Front");
    assert_eq!(layers[3]["copperRole"], "signal");
    assert!(layers[3]["dielectricForm"].is_null());

    // Bare `addsublayer` splits dielectric 1 into sublayerIndex 0 (prepreg) and 1 (core).
    assert_eq!(layers[4]["name"], "dielectric 1");
    assert_eq!(layers[4]["sublayerIndex"], 0);
    assert_eq!(layers[4]["kind"], "Dielectric");
    assert!(layers[4]["side"].is_null());
    assert_eq!(layers[4]["material"], "1080");
    assert_eq!(layers[4]["dielectricForm"], "prepreg");
    near(layers[4]["epsilonR"].as_f64().unwrap(), 3.9, 1e-9);

    assert_eq!(layers[5]["name"], "dielectric 1");
    assert_eq!(layers[5]["sublayerIndex"], 1);
    assert_eq!(layers[5]["kind"], "Dielectric");
    assert_eq!(layers[5]["material"], "FR4");
    assert_eq!(layers[5]["color"], "#334455");
    assert_eq!(layers[5]["dielectricForm"], "core");
    near(layers[5]["thickness"].as_f64().unwrap(), 1.0, 1e-9);

    assert_eq!(layers[6]["name"], "In1.Cu");
    assert_eq!(layers[6]["copperRole"], "power");

    // List `(addsublayer)` splits dielectric 2 into sublayerIndex 0 (0.1) and 1 (0.05).
    assert_eq!(layers[7]["name"], "dielectric 2");
    assert_eq!(layers[7]["sublayerIndex"], 0);
    near(layers[7]["thickness"].as_f64().unwrap(), 0.1, 1e-9);
    assert_eq!(layers[8]["name"], "dielectric 2");
    assert_eq!(layers[8]["sublayerIndex"], 1);
    near(layers[8]["thickness"].as_f64().unwrap(), 0.05, 1e-9);

    assert_eq!(layers[9]["name"], "B.Cu");
    assert_eq!(layers[9]["side"], "Back");
    assert_eq!(layers[9]["copperRole"], "mixed");

    // Boards without a (stackup ...) block emit stackup: null.
    let no_stackup = export(&board(""), &visual()).unwrap();
    assert!(no_stackup.stats["pcb"]["board"]["stackup"].is_null());

    // 2. Per-footprint metadata, properties, componentBounds, and footprintBounds.
    let fp = |reference: &str| -> &Value {
        manifest["footprints"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["reference"] == reference)
            .unwrap()
    };
    let copper_z = manifest["board"]["copperZ"].as_array().unwrap();
    let back_z0 = copper_z[2][0].as_f64().unwrap();
    let front_z0 = copper_z[0][0].as_f64().unwrap();
    let front_z1 = copper_z[0][1].as_f64().unwrap();

    let u1 = fp("U1");
    assert_eq!(u1["description"], "Voltage regulator");
    assert_eq!(u1["path"], "power.reg");
    assert_eq!(
        u1["properties"],
        serde_json::json!([
            ["Path", "power.reg"],
            ["MPN", "TPS62130RGT"],
            ["Datasheet", "https://example.com/tps.pdf"],
        ])
    );
    // U1 is at (29, -10) in scene mm, rotated +90 deg CCW:
    // pads at local (-1,0) and (1,0) of size 1x2 -> extent [-1.5..1.5, -1..1] -> rotated [-1..1, -1.5..1.5]
    let u1_fp = &u1["footprintBounds"];
    near(u1_fp["min"][0].as_f64().unwrap(), 28.0, 1e-6);
    near(u1_fp["max"][0].as_f64().unwrap(), 30.0, 1e-6);
    near(u1_fp["min"][1].as_f64().unwrap(), -11.5, 1e-6);
    near(u1_fp["max"][1].as_f64().unwrap(), -8.5, 1e-6);
    near(u1_fp["min"][2].as_f64().unwrap(), front_z0, 1e-6);
    near(u1_fp["max"][2].as_f64().unwrap(), front_z1, 1e-6);
    // U1's placed model overhangs X > 30; componentBounds matches audit's decoded scene-mm bounds.
    let u1_cb = &u1["componentBounds"];
    let (u1_lo, u1_hi) = run.bounds("U1");
    for axis in 0..3 {
        near(u1_cb["min"][axis].as_f64().unwrap(), u1_lo[axis], 0.02);
        near(u1_cb["max"][axis].as_f64().unwrap(), u1_hi[axis], 0.02);
    }
    assert!(u1_cb["max"][0].as_f64().unwrap() > 30.9);

    let r_dnp = fp("R_DNP");
    assert_eq!(r_dnp["description"], "Tall DNP jumper");
    assert_eq!(r_dnp["path"], "/sheet/r_dnp");
    assert_eq!(r_dnp["dnp"], true);
    // Tall DNP model has Z height 1.6 * 5 = 8 mm above front copper, and overhangs Y > 0.
    assert!(r_dnp["componentBounds"]["max"][2].as_f64().unwrap() > front_z1 + 7.5);
    assert!(r_dnp["componentBounds"]["max"][1].as_f64().unwrap() > 1.9);

    let j1 = fp("J1");
    assert_eq!(j1["side"], "back");
    assert_eq!(j1["proxy"], true);
    // THT footprintBounds span the full board thickness (back copper bottom to front copper top).
    near(
        j1["footprintBounds"]["min"][2].as_f64().unwrap(),
        back_z0,
        1e-6,
    );
    near(
        j1["footprintBounds"]["max"][2].as_f64().unwrap(),
        front_z1,
        1e-6,
    );
    // Back-side proxy sits below back copper.
    assert!(j1["componentBounds"]["min"][2].as_f64().unwrap() < back_z0);
    near(
        j1["componentBounds"]["max"][2].as_f64().unwrap(),
        back_z0,
        1e-6,
    );

    let h1 = fp("H1");
    assert!(h1["description"].is_null());
    assert!(h1["path"].is_null());
    assert_eq!(h1["properties"], serde_json::json!([]));
    assert!(h1["componentBounds"].is_null());
    assert!(h1["footprintBounds"].is_null());

    // 3. Board and scene bounds + Z ranges (with/without DNP, with/without components).
    let bb = &manifest["board"]["bounds"];
    near(bb["minX"].as_f64().unwrap(), 0.0, 1e-3);
    near(bb["maxX"].as_f64().unwrap(), 30.0, 1e-3);
    near(bb["minY"].as_f64().unwrap(), -20.0, 1e-3);
    near(bb["maxY"].as_f64().unwrap(), 0.0, 1e-3);

    let sb_no_comp = &manifest["sceneBoundsWithoutComponents"];
    near(sb_no_comp["maxX"].as_f64().unwrap(), 30.0, 0.05);
    near(sb_no_comp["maxY"].as_f64().unwrap(), 0.0, 0.05);

    let sb_no_dnp = &manifest["sceneBoundsWithoutDnp"];
    assert!(sb_no_dnp["maxX"].as_f64().unwrap() > 30.9);
    near(sb_no_dnp["maxY"].as_f64().unwrap(), 0.0, 0.05);

    let sb_all = &manifest["sceneBounds"];
    assert!(sb_all["maxX"].as_f64().unwrap() > 30.9);
    assert!(sb_all["maxY"].as_f64().unwrap() > 1.9);

    let z_no_comp = manifest["sceneZRangeWithoutComponents"]["maxZ"]
        .as_f64()
        .unwrap();
    let z_no_dnp = manifest["sceneZRangeWithoutDnp"]["maxZ"].as_f64().unwrap();
    let z_all = manifest["sceneZRange"]["maxZ"].as_f64().unwrap();
    assert!(z_no_comp < front_z1 + 0.1);
    // U1's block is 2x tall, z -0.045..1.555 in its own frame, plus the standoff.
    near(z_no_dnp, front_z1 + 1.555 * 2.0 + 0.05, 0.01);
    assert!(z_all > front_z1 + 7.5);

    // Filtering DNP or components collapses the corresponding scene bounds.
    let no_dnp = export(&text, &with(opts.clone(), |o| o.include_dnp = false)).unwrap();
    assert_eq!(
        no_dnp.stats["pcb"]["sceneBounds"],
        no_dnp.stats["pcb"]["sceneBoundsWithoutDnp"]
    );
    assert_eq!(
        no_dnp.stats["pcb"]["sceneZRange"],
        no_dnp.stats["pcb"]["sceneZRangeWithoutDnp"]
    );

    let no_comp = export(&text, &with(opts.clone(), |o| o.components = false)).unwrap();
    assert_eq!(
        no_comp.stats["pcb"]["sceneBounds"],
        no_comp.stats["pcb"]["sceneBoundsWithoutComponents"]
    );
    assert_eq!(
        no_comp.stats["pcb"]["sceneZRange"],
        no_comp.stats["pcb"]["sceneZRangeWithoutComponents"]
    );

    // Shifted origin shifts board.bounds, sceneBounds, componentBounds and footprintBounds together.
    let shifted = export(&text, &with(opts, |o| o.origin = pcb_step::Origin::Drill)).unwrap();
    let sm = &shifted.stats["pcb"];
    // aux_axis_origin is (5, 3) in KiCad coords -> scene shifts by (-5, +3).
    near(
        sm["board"]["bounds"]["minX"].as_f64().unwrap(),
        bb["minX"].as_f64().unwrap() - 5.0,
        1e-3,
    );
    near(
        sm["board"]["bounds"]["maxY"].as_f64().unwrap(),
        bb["maxY"].as_f64().unwrap() + 3.0,
        1e-3,
    );
    let shifted_u1 = sm["footprints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["reference"] == "U1")
        .unwrap();
    near(
        shifted_u1["footprintBounds"]["min"][0].as_f64().unwrap(),
        u1_fp["min"][0].as_f64().unwrap() - 5.0,
        1e-3,
    );
    near(
        shifted_u1["componentBounds"]["max"][0].as_f64().unwrap(),
        u1_cb["max"][0].as_f64().unwrap() - 5.0,
        1e-3,
    );
}

#[test]
fn copper_graphics_preserve_assigned_net_ids() {
    let text = format!(
        r#"(kicad_pcb (version 20241229) (generator "pcbnew")
  (general (thickness 1.6) (legacy_teardrops no))
  (layers
    (0 "F.Cu" signal)
    (2 "B.Cu" signal)
    (37 "F.SilkS" user)
    (44 "Edge.Cuts" user))
  (setup
    (stackup
      (layer "F.Cu" (type "copper") (thickness 0.035))
      (layer "dielectric 1" (type "core") (thickness 1.53))
      (layer "B.Cu" (type "copper") (thickness 0.035)))
    (aux_axis_origin 0 0)
    (grid_origin 0 0))
  (net 0 "")
  (net 1 "SIG_A")
  (net 2 "SIG_B")
  (net 3 "SIG_C")
  (net 4 "FP_NET")
  {OUTLINE}
  (gr_poly (pts (xy 2 2) (xy 6 2) (xy 6 5) (xy 2 5)) (stroke (width 0) (type default)) (fill yes) (layer "F.Cu") (net 1))
  (segment (start 3 3.5) (end 5 3.5) (width 0.5) (layer "F.Cu") (net 1))
  (gr_line (start 2 8) (end 8 8) (stroke (width 1.0) (type default)) (layer "F.Cu") (net 2))
  (gr_poly (pts (xy 2 11) (xy 5 11) (xy 5 13) (xy 2 13)) (stroke (width 0) (type default)) (fill yes) (layer "F.Cu") (net "SIG_C"))
  (gr_poly (pts (xy 2 15) (xy 4 15) (xy 4 17) (xy 2 17)) (stroke (width 0) (type default)) (fill yes) (layer "F.Cu"))
  (gr_line (start 10 2) (end 14 2) (stroke (width 0.2) (type default)) (layer "F.SilkS") (net 99 "SILK_ONLY"))
  (footprint "Lib:Antenna" (layer "F.Cu") (at 20 10 90)
    (property "Reference" "ANT1" (at 0 0) (layer "F.SilkS"))
    (fp_poly (pts (xy 0 0) (xy 3 0) (xy 3 3) (xy 0 3)) (stroke (width 0) (type default)) (fill yes) (layer "F.Cu") (net 4 "FP_NET")))
)"#
    );

    let run = export(&text, &visual()).unwrap();
    assert!(
        !run.stats["pcb"]["board"]["nets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("SILK_ONLY")),
        "non-copper graphic should not add net to board.nets"
    );
    let f_cu = find_prim(&run, |p| {
        p["extras"]["layer"] == "copper" && p["extras"]["copperLayerName"] == "F.Cu"
    })
    .expect("missing F.Cu copper primitive");

    // Outer F.Cu copper emits only the top face (bottom sits on the board body) plus 0.035 mm sidewalls.
    // SIG_A gr_poly (4x3 = 12 mm^2) completely contains the SIG_A segment: union stays 12 mm^2.
    near(net_area_mm2(f_cu, &net_id(&run, "SIG_A")), 12.0, 0.25);
    // SIG_B gr_line (length 6, width 1 -> stadium 6 + pi/4 ≈ 6.785 mm^2).
    near(
        net_area_mm2(f_cu, &net_id(&run, "SIG_B")),
        6.0 + std::f64::consts::FRAC_PI_4,
        0.25,
    );
    // SIG_C KiCad-10 string net gr_poly (3x2 = 6 mm^2).
    near(net_area_mm2(f_cu, &net_id(&run, "SIG_C")), 6.0, 0.25);
    // FP_NET footprint fp_poly (3x3 = 9 mm^2).
    near(net_area_mm2(f_cu, &net_id(&run, "FP_NET")), 9.0, 0.25);
    // Only the unassigned 2x2 = 4 mm^2 gr_poly carries _NET_ID = 0.
    near(net_area_mm2(f_cu, "0"), 4.0, 0.25);
}

#[test]
fn custom_and_trapezoid_pad_bounds_cover_full_copper() {
    let text = format!(
        r#"(kicad_pcb (version 20241229) (generator "pcbnew")
  (general (thickness 1.6) (legacy_teardrops no))
  (layers
    (0 "F.Cu" signal)
    (2 "B.Cu" signal)
    (44 "Edge.Cuts" user))
  (setup
    (stackup
      (layer "F.Cu" (type "copper") (thickness 0.035))
      (layer "dielectric 1" (type "core") (thickness 1.53))
      (layer "B.Cu" (type "copper") (thickness 0.035)))
    (aux_axis_origin 0 0)
    (grid_origin 0 0))
  {OUTLINE}
  (footprint "Lib:CustomArc" (layer "F.Cu") (at 15 10 90)
    (property "Reference" "U_CUSTOM" (at 0 0) (layer "F.SilkS"))
    (attr smd)
    (pad "1" smd custom (at 0 0 90) (size 0.2 0.2) (layers "F.Cu")
      (options (clearance outline) (anchor rect))
      (primitives
        (gr_rect (start -1 -1) (end 1 1) (width 0) (fill yes))
        (gr_poly (pts (xy -3 -1) (xy -1 -1) (xy -1 1) (xy -3 1)) (width 0) (fill yes))
        (gr_line (start 0 0) (end 4.330127 -2.5) (width 0.4))
        (gr_arc (start 4.330127 -2.5) (mid 2.5 4.330127) (end -2.5 4.330127) (width 0.4))))
    (model "missing.step"))
  (footprint "Lib:RotOffsetCustom" (layer "F.Cu") (at 6 15)
    (property "Reference" "U_ROT_PAD" (at 0 0) (layer "F.SilkS"))
    (attr smd)
    (pad "1" smd custom (at 0 0 90) (size 0.2 0.2) (offset 1.0 0.0) (layers "F.Cu")
      (options (clearance outline) (anchor circle))
      (primitives
        (gr_line (start 0 0) (end 2 0) (width 0.4)))))
  (footprint "Lib:Trapezoid" (layer "F.Cu") (at 24 15)
    (property "Reference" "U_TRAP" (at 0 0) (layer "F.SilkS"))
    (attr smd)
    (pad "1" smd trapezoid (at 0 0) (size 1.0 1.0) (rect_delta 0.0 2.0) (layers "F.Cu")))
)"#
    );

    let run = export(&text, &with(visual(), |o| o.proxies = ProxyMode::Missing)).unwrap();
    let fps = run.stats["pcb"]["footprints"].as_array().unwrap();
    let fp = |r: &str| fps.iter().find(|f| f["reference"] == r).unwrap();

    // U_CUSTOM: footprint at KiCad (15, 10) rotated 90° -> scene (15, -10) + 90° CCW.
    // Pad local extent: x in [-3.0, 5.2], y in [-2.7, 5.2] (including +x/+y arc cardinal extrema).
    // Scene extent: x in [12.3, 20.2], y in [-13.0, -4.8].
    let u_custom = fp("U_CUSTOM");
    let cb = &u_custom["footprintBounds"];
    near(cb["min"][0].as_f64().unwrap(), 12.3, 0.02);
    near(cb["max"][0].as_f64().unwrap(), 20.2, 0.02);
    near(cb["min"][1].as_f64().unwrap(), -13.0, 0.02);
    near(cb["max"][1].as_f64().unwrap(), -4.8, 0.02);
    // Proxy box derives from the same footprint extent.
    near(
        u_custom["componentBounds"]["min"][0].as_f64().unwrap(),
        12.3,
        0.02,
    );
    near(
        u_custom["componentBounds"]["max"][0].as_f64().unwrap(),
        20.2,
        0.02,
    );
    near(
        u_custom["componentBounds"]["min"][1].as_f64().unwrap(),
        -13.0,
        0.02,
    );
    near(
        u_custom["componentBounds"]["max"][1].as_f64().unwrap(),
        -4.8,
        0.02,
    );

    // U_ROT_PAD: footprint at (6, 15), pad rotated 90° with offset (1, 0) and line (0,0)-(2,0) width 0.4.
    // Board KiCad x in [5.8, 6.2], y in [11.8, 14.2] -> scene x in [5.8, 6.2], y in [-14.2, -11.8].
    let u_rot = fp("U_ROT_PAD");
    let rb = &u_rot["footprintBounds"];
    near(rb["min"][0].as_f64().unwrap(), 5.8, 0.02);
    near(rb["max"][0].as_f64().unwrap(), 6.2, 0.02);
    near(rb["min"][1].as_f64().unwrap(), -14.2, 0.02);
    near(rb["max"][1].as_f64().unwrap(), -11.8, 0.02);

    // U_TRAP: trapezoid at (24, 15) with size 1x1 and rect_delta (0, 2) -> width 3 in X, 1 in Y.
    // Scene x in [22.5, 25.5], y in [-15.5, -14.5].
    let u_trap = fp("U_TRAP");
    let tb = &u_trap["footprintBounds"];
    near(tb["min"][0].as_f64().unwrap(), 22.5, 0.02);
    near(tb["max"][0].as_f64().unwrap(), 25.5, 0.02);
    near(tb["min"][1].as_f64().unwrap(), -15.5, 0.02);
    near(tb["max"][1].as_f64().unwrap(), -14.5, 0.02);

    // Exported pads mesh bounds (glTF Y-up metres -> scene Z-up mm) must match the union of footprintBounds.
    let pads = find_prim(&run, |p| p["extras"]["layer"] == "pads").expect("missing pads primitive");
    let pmin = &pads["min"];
    let pmax = &pads["max"];
    near(pmin[0].as_f64().unwrap() * 1e3, 5.8, 0.05);
    near(pmax[0].as_f64().unwrap() * 1e3, 25.5, 0.05);
    near(-pmax[2].as_f64().unwrap() * 1e3, -15.5, 0.05);
    near(-pmin[2].as_f64().unwrap() * 1e3, -4.8, 0.05);
}
