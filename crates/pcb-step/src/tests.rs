use std::f64::consts::PI;

use crate::board::Board;
use crate::donor::{Donor, push_real};
use crate::geom::{Vec2, Vec3};
use crate::holes::RoundHole;
use crate::outline::{Edge, Frame, Loop, board_solids, cut_holes, cut_round};
use crate::{Options, export};

fn real(v: f64) -> String {
    let mut out = Vec::new();
    push_real(&mut out, v);
    String::from_utf8(out).unwrap()
}

#[test]
fn reals_are_written_like_occt() {
    assert_eq!(real(0.0), "0.");
    assert_eq!(real(1.0), "1.");
    assert_eq!(real(-0.5), "-0.5");
    assert_eq!(real(150.16), "150.16");
    assert_eq!(real(0.807843143701), "0.807843143701");
    assert_eq!(real(0.0980392180264), "9.80392180264E-02");
    assert_eq!(real(1e-6), "1.E-06");
    assert_eq!(real(1234567890123.0), "1.23456789012E+12");
    assert_eq!(real(9.9999999999999), "10.");
    assert_eq!(real(0.123456789012345), "0.123456789012");
    assert_eq!(real(100.0), "100.");
}

const HEAD: &str = r#"(kicad_pcb (version 20241229) (generator "pcbnew")
  (general (thickness 1.6) (legacy_teardrops no))
  (layers (0 "F.Cu" signal) (4 "In1.Cu" signal) (6 "In2.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
  (setup (aux_axis_origin 10 20) (grid_origin 1 2)
    (stackup
      (layer "F.Mask" (type "Top Solder Mask") (color "Black") (thickness 0.01))
      (layer "F.Cu" (type "copper") (thickness 0.035))
      (layer "dielectric 1" (type "prepreg") (thickness 0.2104))
      (layer "In1.Cu" (type "copper") (thickness 0.0152))
      (layer "dielectric 2" (type "core") (thickness 1.065) (addsublayer) (thickness 0.1))
      (layer "In2.Cu" (type "copper") (thickness 0.0152))
      (layer "dielectric 3" (type "prepreg") (thickness 0.2104))
      (layer "B.Cu" (type "copper") (thickness 0.035))
      (layer "B.Mask" (type "Bottom Solder Mask") (color "Black") (thickness 0.01))))
"#;

fn rect_outline(x0: f64, y0: f64, x1: f64, y1: f64) -> String {
    format!(
        r#"(gr_line (start {x0} {y0}) (end {x1} {y0}) (layer "Edge.Cuts"))
(gr_line (start {x1} {y0}) (end {x1} {y1}) (stroke (width 0.05) (type default)) (layer "Edge.Cuts"))
(gr_line (start {x1} {y1}) (end {x0} {y1}) (layer "Edge.Cuts"))
(gr_line (start {x0} {y1}) (end {x0} {y0}) (layer "Edge.Cuts"))
"#
    )
}

fn parse(body: &str) -> String {
    format!("{HEAD}{body})")
}

#[test]
fn parses_board_semantics() {
    let text = parse(&format!(
        r#"{}
(footprint "Lib:Part" (layer "B.Cu") (at 10 20 90)
  (property "Reference" "R1" (at 0 0) (layer "F.SilkS"))
  (property "Description" "quoted \"stuff\" (with parens)")
  (attr smd dnp)
  (fp_line (start 0 0) (end 1 0) (layer "F.SilkS"))
  (pad "1" thru_hole circle (at 1 0) (size 1 1) (drill 0.6 (offset 5 5)) (layers "*.Cu"))
  (pad "2" thru_hole oval (at 0 2 30) (size 1 2) (drill oval 0.6 1.4) (layers "*.Cu"))
  (pad "3" smd rect (at 3 3) (size 1 1) (layers "F.Cu"))
  (pad "4" np_thru_hole circle (at 0 0) (size 0 0) (drill 0) (layers "*.Cu"))
  (model "kicad-embed://part.step" (offset (xyz 1 2 3)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 45)))
  (model "hidden.step" (hide yes) (offset (xyz 0 0 0)))
  (model "${{KIPRJMOD}}/ext.stp" (offset (xyz 0 0 0)) (scale (xyz 2 2 2)) (rotate (xyz 0 0 0)))
  (model (type extruded) (overall_height 1))
  (model "vrml.wrl"))
(via (at 5 5) (size 0.45) (drill 0.2) (layers "F.Cu" "B.Cu") (net 1))
(via blind (at 6 6) (size 0.45) (drill 0.2) (layers "In1.Cu" "F.Cu"))
(via (at 7 7) (size 0.45) (drill 0) (layers "F.Cu" "B.Cu"))
(embedded_files (file (name "part.step") (type model) (data |AAAA|) (checksum "x")))
"#,
        rect_outline(0.0, 0.0, 30.0, 20.0)
    ));
    let board = Board::parse(text.as_bytes()).unwrap();
    assert_eq!(board.thickness, 1.6);
    assert_eq!(board.copper_layers, ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]);
    assert_eq!(board.aux_origin, Vec2::new(10.0, 20.0));
    assert_eq!(board.edges.len(), 4);

    let fp = &board.footprints[0];
    assert_eq!(fp.reference, "R1");
    assert!(fp.back && fp.dnp && fp.mount == crate::board::Mount::Smd);
    assert_eq!(fp.rotation, 90.0);
    assert_eq!(fp.models, 0..4);
    assert_eq!(board.models[0].name, "kicad-embed://part.step");
    assert_eq!(board.models[0].rotate, Vec3::new(0.0, 0.0, 45.0));
    assert!(!board.models[0].hidden && board.models[1].hidden);
    assert_eq!(board.models[2].name, "${KIPRJMOD}/ext.stp");
    assert_eq!(board.models[2].scale, Vec3::splat(2.0));
    assert!(board.models[3].name.ends_with(".wrl"));

    // Pad 1 is at footprint-local (1, 0); the footprint is rotated 90
    // degrees counter-clockwise on screen, which in y-down coordinates
    // moves it to (10, 20 - 1). The drill offset does not move the hole.
    assert_eq!(board.holes.len(), 2);
    let round = board.holes[0];
    assert!((round.a - Vec2::new(10.0, 19.0)).length() < 1e-9);
    assert_eq!(round.a, round.b);
    assert_eq!(round.r, 0.3);
    // The pad's 30 degrees is absolute, so the slot runs 30 degrees from
    // the board's y axis whatever the footprint's rotation.
    let slot = board.holes[1];
    let axis = slot.b - slot.a;
    assert!((axis.length() - 0.8).abs() < 1e-9);
    assert!((axis.y.atan2(axis.x).to_degrees() - 60.0).abs() < 1e-9);
    assert_eq!(slot.r, 0.3);

    assert_eq!(board.vias.len(), 2);
    assert_eq!((board.vias[0].top, board.vias[0].bottom), (0, 3));
    assert_eq!((board.vias[1].top, board.vias[1].bottom), (0, 1));
    assert_eq!(board.embedded[0].name, "part.step");
    assert_eq!(board.embedded[0].data, b"AAAA");
}

#[test]
fn legacy_board_uses_declared_copper_names_for_modules_and_vias() {
    let source = "(kicad_pcb (version 20171130)
        (layers (0 Top signal) (1 Ground power) (31 Bottom signal) (37 F.SilkS user))
        (module P (layer Bottom) (at 3 4) (fp_text reference R1) (model part.step))
        (via (at 1 1) (size 1) (drill 0.5) (layers Top Bottom)))";
    let board = Board::parse(source.as_bytes()).unwrap();
    assert_eq!(board.copper_layers(), ["Top", "Ground", "Bottom"]);
    assert_eq!((board.vias[0].top, board.vias[0].bottom), (0, 2));
    assert!(board.footprints[0].back);
    assert_eq!(board.footprints[0].reference, "R1");
    assert_eq!(
        board.footprint_models(0).next().unwrap().file.path,
        "part.step"
    );
    let canonical = source.replace("(layers Top Bottom)", "(layers F.Cu B.Cu)");
    let alternate = Board::parse(canonical.as_bytes()).unwrap();
    assert_eq!((alternate.vias[0].top, alternate.vias[0].bottom), (0, 2));
    let bad = source.replace("(layers Top Bottom)", "(layers Top F.SilkS)");
    assert!(Board::parse(bad.as_bytes()).is_err());
}

#[test]
fn stackup_gives_kicad_body_extents() {
    let text = parse("");
    let board = Board::parse(text.as_bytes()).unwrap();
    let physical = board.physical(false);
    assert!((physical.core_top - 1.6162).abs() < 1e-9);
    assert_eq!(
        physical.copper_surface(),
        (-0.035, physical.core_top + 0.035)
    );
    assert_eq!(physical.copper_z.len(), 4);
    assert_eq!(physical.copper_z[3], (-0.035, 0.0));
    assert!((physical.copper_z[0].0 - 1.6162).abs() < 1e-9);
    // Black mask, darkened by 0.2, encoded to sRGB: what KiCad writes.
    let color = board.body_color().map(crate::board::linear_to_srgb);
    assert!((color[0] - 0.2044548).abs() < 1e-5);
}

/// With no copper exported the body is the board as made, outer copper and
/// mask included, and the tech faces and models move out to its faces; with
/// any copper it stays KiCad's dielectric core so the copper sits on it.
/// Front and back differ so a swapped side shows.
#[test]
fn body_spans_full_stackup_unless_copper_is_exported() {
    use crate::scene::{LayerKind, Scene, Shape};
    let text = format!(
        r#"(kicad_pcb (version 20241229) (generator "pcbnew")
  (general (thickness 1.6))
  (layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user) (37 "F.SilkS" user) (39 "F.Mask" user) (38 "B.Mask" user))
  (setup (stackup
    (layer "F.Mask" (type "Top Solder Mask") (thickness 0.02))
    (layer "F.Cu" (type "copper") (thickness 0.07))
    (layer "dielectric 1" (type "core") (thickness 1.0))
    (layer "B.Cu" (type "copper") (thickness 0.035))
    (layer "B.Mask" (type "Bottom Solder Mask") (thickness 0.01))))
{}
(gr_text "X" (at 5 5) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
(segment (start 2 2) (end 8 2) (width 0.5) (layer "F.Cu") (net 0))
(footprint "Lib:A" (layer "F.Cu") (at 10 10) (property "Reference" "U1")
  (pad "1" thru_hole circle (at 0 0) (size 1.6 1.6) (drill 0.8) (layers "*.Cu" "*.Mask"))
  (model "kicad-embed://cube.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0))))
(footprint "Lib:A" (layer "B.Cu") (at 20 10) (property "Reference" "U2")
  (model "kicad-embed://cube.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0))))
{})"#,
        rect_outline(0.0, 0.0, 30.0, 20.0),
        embed("cube.step", &donor_step())
    );
    let board = Board::parse(text.as_bytes()).unwrap();
    let near = |a: f64, b: f64| (a - b).abs() < 1e-9;
    let scene = |options: &Options| Scene::build(&board, options, &mut Vec::new()).unwrap();
    let body = |scene: &Scene| {
        let layer = scene
            .layers
            .iter()
            .find(|l| l.kind == LayerKind::Body)
            .unwrap();
        let Shape::Solids(prisms) = &layer.shape else {
            panic!()
        };
        (prisms[0].z0, prisms[0].z1)
    };
    let face_z = |scene: &Scene, kind: LayerKind| {
        let layer = scene.layers.iter().find(|l| l.kind == kind).unwrap();
        let Shape::Faces { z, .. } = layer.shape else {
            panic!()
        };
        z
    };
    let model_z = |scene: &Scene, reference: &str| {
        let c = scene
            .components
            .iter()
            .find(|c| c.reference == reference)
            .unwrap();
        c.transform.w_axis.z
    };

    // No copper: 0.01 + 0.035 + 1.0 + 0.07 + 0.02 = 1.135 mm, from the
    // bottom of B.Mask to the top of F.Mask.
    let full = scene(&Options::default());
    let (z0, z1) = body(&full);
    assert!(near(z0, -0.045) && near(z1, 1.09), "{z0} {z1}");
    assert!(near(z1 - z0, 1.135));
    assert!(near(
        face_z(&full, LayerKind::Soldermask { front: true }),
        1.09 + 0.015
    ));
    assert!(near(
        face_z(&full, LayerKind::Soldermask { front: false }),
        -0.045 - 0.015
    ));
    assert!(near(
        face_z(&full, LayerKind::Silkscreen { front: true }),
        1.09 + 0.04
    ));
    assert!(near(model_z(&full, "U1"), 1.09 + 0.05));
    assert!(near(model_z(&full, "U2"), -0.045 - 0.05));

    // Any copper: KiCad's core, with copper and models where KiCad puts them.
    let copper = scene(&Options {
        tracks: true,
        ..Options::default()
    });
    let (z0, z1) = body(&copper);
    assert!(near(z0, 0.0) && near(z1, 1.0), "{z0} {z1}");
    assert!(near(
        face_z(&copper, LayerKind::Soldermask { front: true }),
        1.07 + 0.015
    ));
    assert!(near(
        face_z(&copper, LayerKind::Soldermask { front: false }),
        -0.035 - 0.015
    ));
    assert!(near(model_z(&copper, "U1"), 1.07 + 0.05));
    assert!(near(model_z(&copper, "U2"), -0.035 - 0.05));
    let layer = copper
        .layers
        .iter()
        .find(|l| l.kind == LayerKind::Copper { layer: 0 })
        .unwrap();
    let Shape::Solids(prisms) = &layer.shape else {
        panic!()
    };
    assert!(near(prisms[0].z0, 1.0) && near(prisms[0].z1, 1.07));

    // Drills run through the whole body; machining depths stay measured
    // from the outer copper, 1.07 on top, and cut the mask above it too.
    let physical = board.physical(true);
    let bore = crate::holes::pad_hole(
        Vec2::ZERO,
        0.4,
        crate::board::Machining {
            front: Some(crate::board::Mouth::Counterbore { r: 0.8, depth: 0.5 }),
            ..Default::default()
        },
        &physical,
    )
    .unwrap();
    let expected = [(1.09, 0.8), (0.57, 0.8), (0.57, 0.4), (-0.045, 0.4)];
    assert_eq!(bore.profile.len(), expected.len(), "{:?}", bore.profile);
    for (got, want) in bore.profile.iter().zip(expected) {
        assert!(
            near(got.0, want.0) && near(got.1, want.1),
            "{:?}",
            bore.profile
        );
    }
    // A countersink keeps its own radius through the mask, where the mask
    // face's opening is, then narrows from the copper surface.
    let sink = crate::board::Mouth::Countersink {
        r: 0.8,
        depth: None,
        half_angle: 45f64.to_radians(),
    };
    for (machining, expected) in [
        (
            crate::board::Machining {
                front: Some(sink),
                ..Default::default()
            },
            [(1.09, 0.8), (1.07, 0.8), (0.67, 0.4), (-0.045, 0.4)],
        ),
        (
            crate::board::Machining {
                back: Some(sink),
                ..Default::default()
            },
            [(1.09, 0.4), (0.365, 0.4), (-0.035, 0.8), (-0.045, 0.8)],
        ),
    ] {
        let hole = crate::holes::pad_hole(Vec2::ZERO, 0.4, machining, &physical).unwrap();
        assert_eq!(hole.profile.len(), expected.len(), "{:?}", hole.profile);
        for (got, want) in hole.profile.iter().zip(expected) {
            assert!(
                near(got.0, want.0) && near(got.1, want.1),
                "{:?}",
                hole.profile
            );
        }
    }
    // One copper layer is one foil: the full body counts it once, and the
    // front surface stays the core's top, not the foil below it.
    let single = r#"(kicad_pcb (layers (0 "F.Cu" signal) (25 "Edge.Cuts" user))
  (setup (stackup
    (layer "F.Mask" (type "Top Solder Mask") (thickness 0.02))
    (layer "F.Cu" (type "copper") (thickness 0.07))
    (layer "dielectric 1" (type "core") (thickness 1.0))
    (layer "B.Mask" (type "Bottom Solder Mask") (thickness 0.01)))))"#;
    let single = Board::parse(single.as_bytes()).unwrap();
    let (bottom, top) = single.physical(false).copper_surface();
    assert!(near(bottom, -0.07) && near(top, 1.0), "{bottom} {top}");
    let (bottom, top) = single.physical(true).body();
    assert!(near(top - bottom, 1.1), "{bottom} {top}");
    let (step, _) = export_text(&text, &bare());
    assert_closed_shell_topology(&step);
}

#[test]
fn default_stackup_matches_kicad_construction() {
    let text =
        r#"(kicad_pcb (general (thickness 1.6)) (layers (0 "F.Cu" signal) (2 "B.Cu" signal)))"#;
    let board = Board::parse(text.as_bytes()).unwrap();
    let physical = board.physical(false);
    assert!((physical.core_top - 1.51).abs() < 1e-9);
    assert!((physical.copper_surface().1 - 1.545).abs() < 1e-9);
    // The full body is the board's stated thickness.
    let (bottom, top) = board.physical(true).body();
    assert!((bottom + 0.045).abs() < 1e-9 && (top - bottom - 1.6).abs() < 1e-9);
    // Too thin for the default copper and masks: the core falls back to
    // the stated thickness, and the full body must not add them again.
    let thin = text.replace("(thickness 1.6)", "(thickness 0.1)");
    let thin = Board::parse(thin.as_bytes()).unwrap();
    // With copper, faces and models clear the fallback core, not the foil
    // inside it.
    let (bottom, top) = thin.physical(false).surface();
    assert!(
        (bottom + 0.035).abs() < 1e-9 && (top - 0.1).abs() < 1e-9,
        "{bottom} {top}"
    );
    let physical = thin.physical(true);
    let (bottom, top) = physical.body();
    assert!((top - bottom - 0.1).abs() < 1e-9, "{bottom} {top}");
    // Machining is still measured from the front foil at 0.045, inside the
    // 0.055 body, not from the fallback core's top above it.
    let bore = crate::holes::pad_hole(
        Vec2::ZERO,
        0.2,
        crate::board::Machining {
            front: Some(crate::board::Mouth::Counterbore {
                r: 0.4,
                depth: 0.03,
            }),
            ..Default::default()
        },
        &physical,
    )
    .unwrap();
    let expected = [(0.055, 0.4), (0.015, 0.4), (0.015, 0.2), (-0.045, 0.2)];
    assert_eq!(bore.profile.len(), expected.len(), "{:?}", bore.profile);
    for (got, want) in bore.profile.iter().zip(expected) {
        assert!(
            (got.0 - want.0).abs() < 1e-9 && got.1 == want.1,
            "{:?}",
            bore.profile
        );
    }
    assert!((board.body_color()[1] - 0.2).abs() < 0.3);
}

fn solids_for(edges: &str) -> Vec<crate::outline::Solid> {
    let text = parse(edges);
    let board = Board::parse(text.as_bytes()).unwrap();
    board_solids(&board, Frame { origin: Vec2::ZERO }).unwrap()
}

#[test]
fn chains_outline_and_classifies_cutouts() {
    let edges = format!(
        "{}{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        r#"(gr_circle (center 5 5) (end 6 5) (layer "Edge.Cuts"))"#,
        rect_outline(40.0, 0.0, 50.0, 10.0),
    );
    let solids = solids_for(&edges);
    assert_eq!(solids.len(), 2);
    let big = solids.iter().find(|s| s.outer.area() > 500.0).unwrap();
    assert!((big.outer.area() - 600.0).abs() < 1e-9);
    assert_eq!(big.holes.len(), 1);
    assert!((big.holes[0].area() + PI).abs() < 0.02);
    assert_eq!(big.holes[0].edges.len(), 1);
    let small = solids.iter().find(|s| s.outer.area() < 500.0).unwrap();
    assert!((small.outer.area() - 100.0).abs() < 1e-9);
    assert!(small.holes.is_empty());
}

#[test]
fn arc_sliver_keeps_its_winding() {
    // A sliver between a 4° arc of a circle of radius 10 and two chords
    // just inside it, as a mask boolean leaves between a circle and a
    // polygon drawn almost on it. The arc runs west along the bottom of the
    // circle and the chords come back east above it, so the loop is
    // clockwise; the arc is shorter than one tessellation step, and the
    // triangle of its ends and the chord vertex winds the other way.
    let at = |deg: f64, r: f64| Vec2::from_angle(deg.to_radians()) * r;
    let (a, b, p) = (at(-88.0, 10.0), at(-92.0, 10.0), at(-91.0, 9.999));
    let edges = vec![
        Edge::Arc {
            a,
            b,
            c: Vec2::ZERO,
            ccw: false,
        },
        Edge::Line { a: b, b: p },
        Edge::Line { a: p, b: a },
    ];
    let t = 4f64.to_radians();
    let segment = 0.5 * 100.0 * (t - t.sin());
    let triangle = 0.5 * (b - a).perp_dot(p - a);
    let exact = triangle - segment;
    assert!(triangle > 0.0 && exact < 0.0);
    let area = Loop::new(edges.clone()).area();
    assert!((area - exact).abs() < 1e-12, "{area} vs {exact}");
    // Wound as an outer loop, it must come out counter-clockwise.
    let outer = crate::outline::orient(edges, true);
    assert!(
        outer
            .iter()
            .any(|e| matches!(e, Edge::Arc { ccw: true, .. })),
        "{outer:?}"
    );
}

#[test]
fn arcs_stay_analytic_with_the_right_sense() {
    // A 10x10 square with its top-right corner rounded by a 2 mm arc.
    let edges = r#"(gr_line (start 0 0) (end 8 0) (layer "Edge.Cuts"))
(gr_arc (start 8 0) (mid 9.414214 0.585786) (end 10 2) (layer "Edge.Cuts"))
(gr_line (start 10 2) (end 10 10) (layer "Edge.Cuts"))
(gr_line (start 10 10) (end 0 10) (layer "Edge.Cuts"))
(gr_line (start 0 10) (end 0 0) (layer "Edge.Cuts"))
"#;
    let solids = solids_for(edges);
    let outer = &solids[0].outer;
    assert_eq!(outer.edges.len(), 5);
    let arcs: Vec<_> = outer
        .edges
        .iter()
        .filter(|e| matches!(e, crate::outline::Edge::Arc { .. }))
        .collect();
    assert_eq!(arcs.len(), 1);
    let crate::outline::Edge::Arc { c, ccw, .. } = arcs[0] else {
        unreachable!()
    };
    // Board y is flipped, so the centre lands at (8, -2) and the convex
    // corner runs counter-clockwise like the rest of the outline.
    assert!((*c - Vec2::new(8.0, -2.0)).length() < 1e-4);
    assert!(*ccw);
    assert!((outer.area() - (100.0 - 4.0 + PI)).abs() < 0.02);
}

#[test]
fn open_outline_is_an_error() {
    let text = parse(
        r#"(gr_line (start 0 0) (end 10 0) (layer "Edge.Cuts")) (gr_line (start 10 0) (end 10 10) (layer "Edge.Cuts"))"#,
    );
    let board = Board::parse(text.as_bytes()).unwrap();
    assert!(matches!(
        board_solids(&board, Frame { origin: Vec2::ZERO }),
        Err(crate::Error::OpenOutline(_))
    ));
}

#[test]
fn drills_become_holes_notches_and_merges() {
    let solids = solids_for(&rect_outline(0.0, 0.0, 30.0, 20.0));
    let mut warnings = Vec::new();
    let circle = |x, y, r| Loop::stadium(Vec2::new(x, y), Vec2::new(x, y), r);
    let drills = vec![
        // Interior drill: a hole.
        circle(5.0, -5.0, 1.0),
        // A slot overlapping it: the two merge into one hole.
        Loop::stadium(Vec2::new(5.5, -5.0), Vec2::new(8.0, -5.0), 0.5),
        // A drill entirely inside that hole changes nothing.
        circle(5.0, -5.0, 0.2),
        // A drill straddling the left edge notches the outline instead.
        circle(0.0, -10.0, 1.0),
        // A drill tangent to the bottom edge from inside stays a hole.
        circle(15.0, -19.0, 1.0),
        // A drill outside every solid is ignored.
        circle(100.0, 100.0, 1.0),
    ];
    let mut solids = cut_holes(solids, drills, &mut warnings);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(solids.len(), 1);
    assert_eq!(solids[0].holes.len(), 2);
    assert!((solids[0].outer.area() - (600.0 - PI / 2.0)).abs() < 0.02);
    // The notch is one exact arc on the drill's circle.
    let arcs: Vec<&Edge> = solids[0]
        .outer
        .edges
        .iter()
        .filter(|e| matches!(e, Edge::Arc { .. }))
        .collect();
    assert_eq!(arcs.len(), 1);
    let Edge::Arc { a, b, c, .. } = *arcs[0] else {
        unreachable!()
    };
    assert!(c.distance(Vec2::new(0.0, -10.0)) < 1e-9);
    assert!((a.distance(c) - 1.0).abs() < 1e-9 && (b.distance(c) - 1.0).abs() < 1e-9);
    assert!(
        a.x.abs() < 1e-9 && b.x.abs() < 1e-9,
        "notch ends on the edge line"
    );
    let merged = solids[0]
        .holes
        .iter()
        .map(|h| h.area())
        .fold(0.0_f64, f64::min);
    assert!(
        -merged > PI && -merged < PI + PI * 0.25 + 2.5,
        "merged area {merged}"
    );
    assert!(solids[0].holes.iter().all(|h| h.area() < 0.0));

    let pocket = |r: f64, floor: f64| RoundHole {
        center: Vec2::new(20.0, -10.0),
        profile: vec![(1.5, r), (floor, r), (floor, 0.0)],
        fallback: None,
    };
    assert!(cut_round(&mut solids, pocket(0.2, 1.0), &mut warnings).is_none());
    assert_eq!(solids[0].round.len(), 1);
    assert!(cut_round(&mut solids, pocket(0.3, 0.5), &mut warnings).is_none());
    assert_eq!(solids[0].round.len(), 1);
    assert_eq!(warnings.len(), 1);
}

#[test]
fn rounded_rect_outline_keeps_its_corner_arcs() {
    let solids = solids_for(
        r#"(gr_rect (start 0 0) (end 12 2) (radius 1) (stroke (width 0.05) (type default)) (fill no) (layer "Edge.Cuts"))"#,
    );
    assert_eq!(solids.len(), 1);
    let outer = &solids[0].outer;
    assert_eq!(
        outer
            .edges
            .iter()
            .filter(|e| matches!(e, Edge::Arc { .. }))
            .count(),
        4
    );
    // Area of a 12 x 2 rectangle less the four corner cut-offs.
    assert!(
        (outer.area() - (24.0 - (4.0 - PI))).abs() < 0.02,
        "area {}",
        outer.area()
    );
    // A radius beyond half the short side is clamped: a stadium.
    let solids = solids_for(
        r#"(gr_rect (start 0 0) (end 12 2) (radius 5) (stroke (width 0.05) (type default)) (fill no) (layer "Edge.Cuts"))"#,
    );
    assert!((solids[0].outer.area() - (20.0 + PI)).abs() < 0.02);
}

#[test]
fn castellation_coincident_with_the_outline_is_absorbed() {
    // An outline with a semicircular notch, and a drill on the same circle.
    let outline = r#"
        (gr_line (start 0 0) (end 10 0) (layer "Edge.Cuts"))
        (gr_line (start 10 0) (end 10 10) (layer "Edge.Cuts"))
        (gr_line (start 10 10) (end 6 10) (layer "Edge.Cuts"))
        (gr_arc (start 6 10) (mid 5 9) (end 4 10) (layer "Edge.Cuts"))
        (gr_line (start 4 10) (end 0 10) (layer "Edge.Cuts"))
        (gr_line (start 0 10) (end 0 0) (layer "Edge.Cuts"))"#;
    let solids = solids_for(outline);
    let mut warnings = Vec::new();
    let drill = Loop::stadium(Vec2::new(5.0, -10.0), Vec2::new(5.0, -10.0), 1.0);
    let solids = cut_holes(solids, vec![drill], &mut warnings);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(solids.len(), 1);
    assert!(solids[0].holes.is_empty());
    assert!(
        (solids[0].outer.area() - (100.0 - PI / 2.0)).abs() < 0.02,
        "area {}",
        solids[0].outer.area()
    );
    let arcs = solids[0]
        .outer
        .edges
        .iter()
        .filter(|e| matches!(e, Edge::Arc { .. }))
        .count();
    assert_eq!(arcs, 1);
}

/// Options without the silkscreen and mask faces, for tests that count
/// the board's own faces.
fn bare() -> Options {
    Options {
        silkscreen: false,
        soldermask: false,
        ..Options::default()
    }
}

#[test]
fn an_empty_board_has_nothing_to_export_even_with_outline_synthesis() {
    let text = parse("");
    let board = Board::parse(text.as_bytes()).unwrap();
    let options = Options {
        outline: crate::OutlinePolicy::Synthesize,
        ..Options::default()
    };
    let mut out = Vec::new();
    let err = export(&board, &options, &mut out, &mut Default::default()).unwrap_err();
    assert!(matches!(err, crate::Error::NothingToExport), "{err}");
    assert!(out.is_empty());
}

fn export_text(board: &str, options: &Options) -> (String, crate::Report) {
    let board = Board::parse(board.as_bytes()).unwrap();
    let mut out = Vec::new();
    let mut report = crate::Report::default();
    export(&board, options, &mut out, &mut report).unwrap();
    (String::from_utf8(out).unwrap(), report)
}

fn count(text: &str, entity: &str) -> usize {
    text.matches(&format!(" = {entity}(")).count()
}

/// Inspect the emitted topology before a CAD kernel can heal it. Each
/// closed-shell edge must have two opposite uses, including periodic seams.
fn assert_closed_shell_topology(text: &str) {
    use std::collections::BTreeMap;

    let entities: BTreeMap<u32, &str> = text
        .lines()
        .filter_map(|line| {
            let (id, body) = line.strip_prefix('#')?.split_once(" = ")?;
            Some((id.parse().unwrap(), body.trim_end_matches(';')))
        })
        .collect();
    let refs = |body: &str| -> Vec<u32> {
        body.split('#')
            .skip(1)
            .map(|s| {
                let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
                s[..end].parse().unwrap()
            })
            .collect()
    };
    let forward = |body: &str| {
        assert!(body.ends_with(",.T.)") || body.ends_with(",.F.)"), "{body}");
        body.ends_with(",.T.)")
    };
    let mut shells = 0;
    for (&shell, body) in &entities {
        if !body.starts_with("CLOSED_SHELL(") {
            continue;
        }
        shells += 1;
        let mut uses: BTreeMap<u32, Vec<(u32, bool)>> = BTreeMap::new();
        for face in refs(body) {
            assert!(entities[&face].starts_with("ADVANCED_FACE("));
            let face_refs = refs(entities[&face]);
            for bound in &face_refs[..face_refs.len() - 1] {
                let bound_body = entities[bound];
                let loop_id = refs(bound_body)[0];
                let mut vertices = Vec::new();
                for oriented in refs(entities[&loop_id]) {
                    let edge = refs(entities[&oriented])[0];
                    let same = forward(entities[&oriented]);
                    let ends = refs(entities[&edge]);
                    vertices.push(if same {
                        (ends[0], ends[1])
                    } else {
                        (ends[1], ends[0])
                    });
                    // FACE_BOUND reverses topology; ADVANCED_FACE.same_sense
                    // only selects the surface normal and must not enter this.
                    uses.entry(edge)
                        .or_default()
                        .push((face, same == forward(bound_body)));
                }
                assert!(!vertices.is_empty());
                for i in 0..vertices.len() {
                    assert_eq!(
                        vertices[i].1,
                        vertices[(i + 1) % vertices.len()].0,
                        "disconnected EDGE_LOOP #{loop_id}"
                    );
                }
            }
        }
        assert!(!uses.is_empty());
        for (edge, pair) in uses {
            assert_eq!(pair.len(), 2, "shell #{shell}, edge #{edge}: {pair:?}");
            assert_ne!(
                pair[0].1, pair[1].1,
                "shell #{shell}, edge #{edge} has same-direction uses: {pair:?}"
            );
        }
    }
    assert!(shells > 0);
}

/// Every `EDGE_LOOP` is a path: each oriented edge, taken the way it is
/// used, ends at the vertex where the next one starts.
fn assert_edge_loops_connect(text: &str) {
    use std::collections::BTreeMap;

    let entities: BTreeMap<u32, &str> = text
        .lines()
        .filter_map(|line| {
            let (id, body) = line.strip_prefix('#')?.split_once(" = ")?;
            Some((id.parse().unwrap(), body.trim_end_matches(';')))
        })
        .collect();
    let refs = |body: &str| -> Vec<u32> {
        body.split('#')
            .skip(1)
            .map(|s| {
                let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
                s[..end].parse().unwrap()
            })
            .collect()
    };
    let mut loops = 0;
    for (&id, body) in &entities {
        if !body.starts_with("EDGE_LOOP(") {
            continue;
        }
        loops += 1;
        let ends: Vec<(u32, u32)> = refs(body)
            .into_iter()
            .map(|oriented| {
                let oriented = entities[&oriented];
                let edge = refs(entities[&refs(oriented)[0]]);
                if oriented.ends_with(",.T.)") {
                    (edge[0], edge[1])
                } else {
                    (edge[1], edge[0])
                }
            })
            .collect();
        for i in 0..ends.len() {
            assert_eq!(
                ends[i].1,
                ends[(i + 1) % ends.len()].0,
                "EDGE_LOOP #{id} breaks after its edge {i}"
            );
        }
    }
    assert!(loops > 0);
}

#[test]
fn board_body_is_one_closed_solid() {
    let edges = format!(
        "{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        r#"(footprint "Lib:Part" (layer "F.Cu") (at 10 10)
  (pad "1" thru_hole circle (at 0 0) (size 1 1) (drill 0.6) (layers "*.Cu"))
  (pad "2" thru_hole oval (at 5 0) (size 1 2) (drill oval 0.6 1.4) (layers "*.Cu")))
(via (at 20 10) (size 0.45) (drill 0.2) (layers "F.Cu" "B.Cu"))
"#
    );
    let (text, report) = export_text(&parse(&edges), &bare());
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_closed_shell_topology(&text);
    assert_eq!(count(&text, "MANIFOLD_SOLID_BREP"), 1);
    assert_eq!(count(&text, "CLOSED_SHELL"), 1);
    // Two caps, four outline walls, one cylinder for the round drill, and
    // two lines plus two cylinders for the slot. The via is not cut.
    assert_eq!(count(&text, "ADVANCED_FACE"), 2 + 4 + 1 + 4);
    assert_eq!(count(&text, "CYLINDRICAL_SURFACE"), 3);
    assert_eq!(count(&text, "FACE_BOUND"), 4);
    assert!(text.contains("COLOUR_RGB('',0.204454873"));
    assert!(text.contains("PRODUCT('board_PCB'"));

    let (text, _) = export_text(
        &parse(&edges),
        &Options {
            cut_vias: true,
            ..bare()
        },
    );
    assert_eq!(count(&text, "CYLINDRICAL_SURFACE"), 4);
    assert_closed_shell_topology(&text);
}

/// Encode bytes the way KiCad embeds files: zstd, then base64 wrapped
/// in bar text.
fn embed(name: &str, data: &[u8]) -> String {
    embed_as(name, "model", data)
}

fn embed_as(name: &str, kind: &str, data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let compressed = zstd::bulk::compress(data, 3).unwrap();
    let mut text = String::new();
    for chunk in compressed.chunks(3) {
        let mut n = 0u32;
        for (i, b) in chunk.iter().enumerate() {
            n |= (*b as u32) << (16 - 8 * i);
        }
        for i in 0..4 {
            if i <= chunk.len() {
                text.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                text.push('=');
            }
        }
        if text.len().is_multiple_of(77) {
            text.push('\n');
        }
    }
    format!(r#"(embedded_files (file (name "{name}") (type {kind}) (data |{text}|)))"#)
}

#[test]
fn embedded_payloads_decode_like_the_c_zstd_decoder() {
    use base64::Engine;
    use std::io::Write;
    // Several MiB of half-compressible bytes span many zstd blocks and a
    // window smaller than the file, like a large STEP model.
    let mut state = 1u32;
    let data: Vec<u8> = (0..5_000_000)
        .map(|i| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if i % 2 == 0 {
                b'A' + (i % 7) as u8
            } else {
                (state >> 24) as u8
            }
        })
        .collect();
    // A streaming encoder writes a content size only when told the input
    // size, and a checksum only when asked.
    let frame = |data: &[u8], sized: bool| {
        let mut encoder = zstd::Encoder::new(Vec::new(), 3).unwrap();
        encoder.include_checksum(true).unwrap();
        if sized {
            encoder
                .set_pledged_src_size(Some(data.len() as u64))
                .unwrap();
        }
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    };
    let decode = |compressed: &[u8]| {
        let text = base64::engine::general_purpose::STANDARD.encode(compressed);
        let wrapped = text.as_bytes().chunks(76).collect::<Vec<_>>().join(&b'\n');
        crate::decode_embedded(&wrapped)
    };
    let sized = frame(&data, true);
    let unsized_ = frame(&data, false);
    assert!(matches!(
        zstd::zstd_safe::get_frame_content_size(&unsized_),
        Ok(None)
    ));
    // Two frames with skippable frames between and after them decode as one
    // stream.
    let skippable = [0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3];
    let (head, tail) = data.split_at(data.len() / 3);
    let mut concatenated = frame(head, false);
    concatenated.extend_from_slice(&skippable);
    concatenated.extend(frame(tail, true));
    concatenated.extend_from_slice(&skippable);
    for compressed in [&sized, &unsized_, &concatenated] {
        assert!(decode(compressed).unwrap() == data);
    }
    // A wrong checksum or content size still decodes, but is corrupt.
    let mut bad_checksum = sized.clone();
    *bad_checksum.last_mut().unwrap() ^= 1;
    // The content size follows the descriptor, a window byte unless the
    // frame is a single segment, and a dictionary ID of 0, 1, 2 or 4 bytes.
    let descriptor = sized[4];
    let size_at =
        5 + usize::from(descriptor & 0x20 == 0) + [0, 1, 2, 4][usize::from(descriptor & 3)];
    let mut bad_size = sized.clone();
    bad_size[size_at] ^= 1;
    for (corrupt, error) in [
        (bad_checksum, "checksum mismatch"),
        (bad_size, "frame content size"),
    ] {
        assert!(matches!(decode(&corrupt), Err(crate::Error::Zstd(e)) if e.contains(error)));
    }
    // No data frame, or no zstd at all, is not an embedded file.
    for compressed in [&b""[..], &skippable, b"not zstd"] {
        assert!(matches!(decode(compressed), Err(crate::Error::Zstd(_))));
    }
    // Text is decoded in pieces of 2^18 characters, but padding is still
    // only valid at its end.
    let mut padded = base64::engine::general_purpose::STANDARD.encode(vec![0; (3 << 16) - 1]);
    assert!(padded.len() == 1 << 18 && padded.ends_with('='));
    padded.push_str("AAAA");
    assert!(matches!(
        crate::decode_embedded(padded.as_bytes()),
        Err(crate::Error::Base64)
    ));
}

/// A donor STEP file: our own export of a 2x2 board, which has product
/// structure and one solid.
fn donor_step() -> Vec<u8> {
    let (text, _) = export_text(
        &parse(&rect_outline(0.0, 0.0, 2.0, 2.0)),
        &Options {
            name: "donor".to_owned(),
            ..bare()
        },
    );
    text.into_bytes()
}

#[test]
fn components_are_copied_once_and_placed_per_footprint() {
    let donor = donor_step();
    let board = parse(&format!(
        r#"{}
(footprint "Lib:A" (layer "F.Cu") (at 10 10 90) (property "Reference" "U1")
  (model "kicad-embed://cube.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0))))
(footprint "Lib:A" (layer "B.Cu") (at 20 10) (property "Reference" "U2") (attr dnp)
  (model "kicad-embed://CUBE.STEP" (offset (xyz 0 0 1)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0))))
(footprint "Lib:B" (layer "F.Cu") (at 5 5) (property "Reference" "J1")
  (model "kicad-embed://cube.step" (offset (xyz 0 0 0)) (scale (xyz 2 2 2)) (rotate (xyz 0 0 0)))
  (model "missing.step"))
{}"#,
        rect_outline(0.0, 0.0, 30.0, 20.0),
        embed("cube.step", &donor)
    ));
    let (text, report) = export_text(&board, &bare());
    assert_eq!(report.warnings, ["could not find 3D model: missing.step"]);
    let missing: Vec<_> = report.coverage.incomplete().map(|m| &m.model).collect();
    assert_eq!(missing, ["missing.step"]);
    assert_eq!(report.failed_models, 0);
    // The file schema and rebuilt assembly protocol must both declare AP214.
    assert!(text.contains("FILE_SCHEMA(('AUTOMOTIVE_DESIGN { 1 0 10303 214 1 1 1 1 }'))"));
    assert_eq!(count(&text, "APPLICATION_PROTOCOL_DEFINITION"), 1);
    assert!(text.contains(
        "APPLICATION_PROTOCOL_DEFINITION('international standard','automotive_design',2000,"
    ));
    // One copy of the donor solid at scale 1, one at scale 2, the board.
    assert_eq!(count(&text, "MANIFOLD_SOLID_BREP"), 3);
    // Four board occurrences and one child inside each scaled donor.
    assert_eq!(count(&text, "NEXT_ASSEMBLY_USAGE_OCCURRENCE"), 6);
    assert!(text.contains("NEXT_ASSEMBLY_USAGE_OCCURRENCE('1','U1'"));
    assert!(text.contains("NEXT_ASSEMBLY_USAGE_OCCURRENCE('4','PCB'"));
    // The scaled copy has its coordinates doubled.
    assert!(text.contains("CARTESIAN_POINT('',(4.,-4.,"));

    // Front component: z = body top + standoff; rotated 90. With no
    // copper exported the body takes in the outer copper and mask.
    let (bottom, top) = Board::parse(board.as_bytes())
        .unwrap()
        .physical(true)
        .body();
    let z = top + 0.05;
    let expected = format!("CARTESIAN_POINT('',(10.0,-10.0,{}));", fmt9(z));
    assert!(text.contains(&expected), "{expected}");
    let u1_axis = text
        .lines()
        .find(|l| l.contains("AXIS2_PLACEMENT_3D('U1'"))
        .unwrap();
    let ids: Vec<&str> = u1_axis
        .split('#')
        .skip(2)
        .map(|s| s.trim_end_matches([',', ')', ';']))
        .collect();
    let x_axis = text
        .lines()
        .find(|l| l.starts_with(&format!("#{} = ", ids[2])))
        .unwrap();
    assert!(x_axis.contains("(0.0,1.0,0.0)"), "{x_axis}");
    // Back component: below the board, flipped.
    let z = bottom - 0.05 - 1.0;
    let expected = format!("CARTESIAN_POINT('',(20.0,-10.0,{}));", fmt9(z));
    assert!(text.contains(&expected), "{expected}");

    let (text, _) = export_text(
        &board,
        &Options {
            include_dnp: false,
            component_filter: vec!["U*".to_owned()],
            board_body: false,
            ..bare()
        },
    );
    assert_eq!(count(&text, "NEXT_ASSEMBLY_USAGE_OCCURRENCE"), 2);
    assert_eq!(count(&text, "MANIFOLD_SOLID_BREP"), 1);
}

#[test]
fn title_block_fields_are_text_variables() {
    let text = parse(r#"(title_block (title "Demo") (rev "${PCB_VERSION}") (comment 1 "one"))"#);
    let board = Board::parse(text.as_bytes()).unwrap();
    let owned = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    assert_eq!(
        board.title_block,
        owned(&[
            ("TITLE", "Demo"),
            ("REVISION", "${PCB_VERSION}"),
            ("COMMENT1", "one")
        ])
    );
    let variables = [board.title_block.clone(), owned(&[("PCB_VERSION", "1.2")])].concat();
    assert_eq!(
        crate::faces::expand("rev ${REVISION}", &variables),
        "rev 1.2"
    );
}

#[test]
fn crossing_outline_loops_are_an_error() {
    let edges = format!(
        "{}{}",
        rect_outline(0.0, 0.0, 10.0, 10.0),
        r#"(gr_line (start 9 1) (end 1 9) (layer "Edge.Cuts"))
(gr_line (start 1 9) (end -7 1) (layer "Edge.Cuts"))
(gr_line (start -7 1) (end 1 -7) (layer "Edge.Cuts"))
(gr_line (start 1 -7) (end 9 1) (layer "Edge.Cuts"))
"#
    );
    let text = parse(&edges);
    let board = Board::parse(text.as_bytes()).unwrap();
    let err = export(&board, &bare(), &mut Vec::new(), &mut Default::default()).unwrap_err();
    assert!(matches!(err, crate::Error::Outline(_)), "{err}");
}

fn fmt9(v: f64) -> String {
    let mut out = Vec::new();
    crate::step::push_float(&mut out, v);
    String::from_utf8(out).unwrap()
}

#[test]
fn donor_units_and_styles_are_converted() {
    let step = br#"ISO-10303-21;
HEADER;
FILE_SCHEMA(('AUTOMOTIVE_DESIGN'));
ENDSEC;
DATA;
#1 = CARTESIAN_POINT('a #99 quote''s',(1.,2.,3.));
#2 = DIRECTION('',(0.,0.,1.));
#3 = DIRECTION('',(1.,0.,0.));
#4 = AXIS2_PLACEMENT_3D('',#1,#2,#3);
#5 = CONICAL_SURFACE('',#4,2.,45.);
#6 = CIRCLE('',#4,0.5);
#7 = SURFACE_CURVE('',#6,(#8),.PCURVE_S1.);
#8 = PCURVE('',#5,#9);
#9 = DEFINITIONAL_REPRESENTATION('',(#10),#11);
#10 = LINE('',#1,#12);
#11 = ( GEOMETRIC_REPRESENTATION_CONTEXT(2) PARAMETRIC_REPRESENTATION_CONTEXT() REPRESENTATION_CONTEXT('','') );
#12 = VECTOR('',#3,1.);
#13 = VERTEX_POINT('',#1);
#14 = EDGE_CURVE('',#13,#13,#7,.T.);
#15 = GEOMETRIC_SET('',(#14,#5));
#16 = STYLED_ITEM('',(#17),#15);
#17 = PRESENTATION_STYLE_ASSIGNMENT((#18));
#18 = CURVE_STYLE('',#19,POSITIVE_LENGTH_MEASURE(0.1),#20);
#19 = DRAUGHTING_PRE_DEFINED_CURVE_FONT('continuous');
#20 = COLOUR_RGB('',1.,0.,0.);
#21 = STYLED_ITEM('',(#22),#15);
#22 = PRESENTATION_STYLE_ASSIGNMENT((#23));
#23 = SURFACE_STYLE_USAGE(.BOTH.,#24);
#24 = SURFACE_SIDE_STYLE('',(#25));
#25 = SURFACE_STYLE_FILL_AREA(#26);
#26 = FILL_AREA_STYLE('',(#27));
#27 = FILL_AREA_STYLE_COLOUR('',#20);
#30 = ( LENGTH_UNIT() NAMED_UNIT(*) SI_UNIT($,.METRE.) );
#31 = ( CONVERSION_BASED_UNIT('DEGREE',#32) NAMED_UNIT(*) PLANE_ANGLE_UNIT() );
#32 = PLANE_ANGLE_MEASURE_WITH_UNIT(PLANE_ANGLE_MEASURE(0.0174532925199),#33);
#33 = ( NAMED_UNIT(*) PLANE_ANGLE_UNIT() SI_UNIT($,.RADIAN.) );
ENDSEC;
END-ISO-10303-21;
"#;
    let donor = Donor::parse(step.to_vec()).unwrap();
    let analysis = donor.analyze().unwrap();
    assert!(!analysis.is_empty());
    let root = crate::step::Root::reserve(&mut crate::step::Writer::new(1));
    let emitted = analysis.emit(&donor, 100, &root, "model", 1.0).unwrap();
    let text = String::from_utf8(emitted.text.concat()).unwrap();
    // Metres become millimetres, degrees become radians.
    assert!(text.contains("CARTESIAN_POINT('a #99 quote''s',(1000.,2000.,3000.))"));
    assert!(
        text.contains("CONICAL_SURFACE('',#105,2000.,0.785398163397)"),
        "{}",
        text.lines()
            .find(|l| l.contains("CONICAL"))
            .unwrap_or("no cone")
    );
    assert!(text.contains("CIRCLE('',#105,500.)"));
    // The edge references the basis circle directly; pcurves are gone.
    assert_eq!(count(&text, "PCURVE"), 0);
    assert_eq!(count(&text, "SURFACE_CURVE"), 0);
    assert_eq!(count(&text, "DEFINITIONAL_REPRESENTATION"), 0);
    assert!(text.contains("EDGE_CURVE('',#108,#108,#107,.T.)"));
    // The surface style survives, the curve style does not, and a
    // presentation representation lists it, as readers that look for
    // colours there need.
    assert_eq!(count(&text, "STYLED_ITEM"), 1);
    assert_eq!(count(&text, "CURVE_STYLE"), 0);
    assert_eq!(count(&text, "SURFACE_STYLE_USAGE"), 1);
    let styled = text
        .lines()
        .find(|l| l.contains("= STYLED_ITEM("))
        .and_then(|l| l.split(' ').next())
        .unwrap();
    let presentation = text
        .lines()
        .find(|l| l.contains("MECHANICAL_DESIGN_GEOMETRIC_PRESENTATION_REPRESENTATION"))
        .unwrap();
    assert!(
        presentation.contains(&format!("({styled})")),
        "{presentation}"
    );
}

#[test]
fn glob_matches_reference_designators() {
    use crate::glob_match;
    assert!(glob_match("R*", "R12"));
    assert!(glob_match("R?", "R1"));
    assert!(!glob_match("R?", "R12"));
    assert!(glob_match("*", "anything"));
    assert!(!glob_match("C*", "R1"));
    assert!(glob_match("U1*2", "U1abc2"));
}

#[test]
fn donor_assemblies_follow_product_structure() {
    // A root product with two occurrences of one child product, whose
    // shape is a geometric set. The relationships are written child-first
    // and parent-first respectively, so only the occurrences can say
    // which side is the child. Some writers swap the two items of a
    // transformation, so only the representations' item lists can say which
    // side each placement is on.
    let step = r#"ISO-10303-21;
HEADER;
FILE_SCHEMA(('AUTOMOTIVE_DESIGN'));
ENDSEC;
DATA;
#1 = APPLICATION_CONTEXT('');
#2 = PRODUCT_CONTEXT('',#1,'mechanical');
#3 = PRODUCT_DEFINITION_CONTEXT('',#1,'design');
#10 = PRODUCT('root','root','',(#2));
#11 = PRODUCT_DEFINITION_FORMATION('','',#10);
#12 = PRODUCT_DEFINITION('','',#11,#3);
#13 = PRODUCT_DEFINITION_SHAPE('','',#12);
#14 = SHAPE_DEFINITION_REPRESENTATION(#13,#15);
#15 = SHAPE_REPRESENTATION('',(#16,#35,#45),#90);
#16 = AXIS2_PLACEMENT_3D('',#17,#18,#19);
#17 = CARTESIAN_POINT('',(0.,0.,0.));
#18 = DIRECTION('',(0.,0.,1.));
#19 = DIRECTION('',(1.,0.,0.));
#20 = PRODUCT('child','child','',(#2));
#21 = PRODUCT_DEFINITION_FORMATION('','',#20);
#22 = PRODUCT_DEFINITION('','',#21,#3);
#23 = PRODUCT_DEFINITION_SHAPE('','',#22);
#24 = SHAPE_DEFINITION_REPRESENTATION(#23,#25);
#25 = ADVANCED_BREP_SHAPE_REPRESENTATION('',(#37,#26),#90);
#26 = GEOMETRIC_CURVE_SET('',(#27));
#27 = VERTEX_POINT('',#17);
#30 = NEXT_ASSEMBLY_USAGE_OCCURRENCE('1','a','',#12,#22,$);
#31 = PRODUCT_DEFINITION_SHAPE('','',#30);
#32 = CONTEXT_DEPENDENT_SHAPE_REPRESENTATION(#33,#31);
#33 = ( REPRESENTATION_RELATIONSHIP('','',#25,#15) REPRESENTATION_RELATIONSHIP_WITH_TRANSFORMATION(#34) SHAPE_REPRESENTATION_RELATIONSHIP() );
#34 = ITEM_DEFINED_TRANSFORMATION('','',#37,#35);
#35 = AXIS2_PLACEMENT_3D('',#36,#18,#19);
#36 = CARTESIAN_POINT('',(10.,0.,0.));
#37 = AXIS2_PLACEMENT_3D('',#17,#18,#19);
#40 = NEXT_ASSEMBLY_USAGE_OCCURRENCE('2','b','',#12,#22,$);
#41 = PRODUCT_DEFINITION_SHAPE('','',#40);
#42 = CONTEXT_DEPENDENT_SHAPE_REPRESENTATION(#43,#41);
#43 = ( REPRESENTATION_RELATIONSHIP('','',#15,#25) REPRESENTATION_RELATIONSHIP_WITH_TRANSFORMATION(#44) SHAPE_REPRESENTATION_RELATIONSHIP() );
#44 = ITEM_DEFINED_TRANSFORMATION('','',#45,#37);
#45 = AXIS2_PLACEMENT_3D('',#46,#18,#19);
#46 = CARTESIAN_POINT('',(0.,20.,0.));
#90 = ( GEOMETRIC_REPRESENTATION_CONTEXT(3) GLOBAL_UNCERTAINTY_ASSIGNED_CONTEXT((#91)) GLOBAL_UNIT_ASSIGNED_CONTEXT((#92)) REPRESENTATION_CONTEXT('','') );
#91 = UNCERTAINTY_MEASURE_WITH_UNIT(LENGTH_MEASURE(1.E-04),#92,'distance_accuracy_value','');
#92 = ( LENGTH_UNIT() NAMED_UNIT(*) SI_UNIT(.MILLI.,.METRE.) );
ENDSEC;
END-ISO-10303-21;
"#;
    let swapped = step
        .replace("'',#37,#35)", "'',#35,#37)")
        .replace("'',#45,#37)", "'',#37,#45)");
    for step in [step.to_owned(), swapped] {
        let donor = Donor::parse(step.into_bytes()).unwrap();
        let analysis = donor.analyze().unwrap();
        let root = crate::step::Root::reserve(&mut crate::step::Writer::new(1));
        let emitted = analysis.emit(&donor, 100, &root, "model", 1.0).unwrap();
        let shape = emitted.part;
        let text = String::from_utf8(emitted.text.concat()).unwrap();
        // The child geometry is copied once and instanced twice, at the two
        // occurrence placements, under the root representation.
        assert_eq!(count(&text, "GEOMETRIC_CURVE_SET"), 1);
        assert_eq!(count(&text, "MAPPED_ITEM"), 0);
        assert_eq!(count(&text, "NEXT_ASSEMBLY_USAGE_OCCURRENCE"), 2);
        assert_eq!(count(&text, "CONTEXT_DEPENDENT_SHAPE_REPRESENTATION"), 2);
        assert!(text.contains("CARTESIAN_POINT('',(10.0,0.0,0.0))"));
        assert!(text.contains("CARTESIAN_POINT('',(0.0,20.0,0.0))"));
        // The donor's 100 µm accuracy is carried into its own context.
        assert!(text.contains("LENGTH_MEASURE(0.0001)"));
        let representation = text
            .lines()
            .find(|l| l.starts_with(&format!("#{} = SHAPE_REPRESENTATION", shape.representation)))
            .unwrap();
        assert_eq!(representation.matches('#').count(), 1 + 1 + 2 + 1);
    }
}

#[test]
fn donor_contexts_scale_independently() {
    // A millimetre root assembly placing an inch child: the child's
    // coordinates convert, the placement in the root does not.
    let step = br#"ISO-10303-21;
HEADER;
FILE_SCHEMA(('AUTOMOTIVE_DESIGN'));
ENDSEC;
DATA;
#1 = APPLICATION_CONTEXT('');
#2 = PRODUCT_CONTEXT('',#1,'mechanical');
#3 = PRODUCT_DEFINITION_CONTEXT('',#1,'design');
#10 = PRODUCT('root','root','',(#2));
#11 = PRODUCT_DEFINITION_FORMATION('','',#10);
#12 = PRODUCT_DEFINITION('','',#11,#3);
#13 = PRODUCT_DEFINITION_SHAPE('','',#12);
#14 = SHAPE_DEFINITION_REPRESENTATION(#13,#15);
#15 = SHAPE_REPRESENTATION('',(#16),#90);
#16 = AXIS2_PLACEMENT_3D('',#17,#18,#19);
#17 = CARTESIAN_POINT('',(0.,0.,0.));
#18 = DIRECTION('',(0.,0.,1.));
#19 = DIRECTION('',(1.,0.,0.));
#20 = PRODUCT('child','child','',(#2));
#21 = PRODUCT_DEFINITION_FORMATION('','',#20);
#22 = PRODUCT_DEFINITION('','',#21,#3);
#23 = PRODUCT_DEFINITION_SHAPE('','',#22);
#24 = SHAPE_DEFINITION_REPRESENTATION(#23,#25);
#25 = ADVANCED_BREP_SHAPE_REPRESENTATION('',(#50,#26),#95);
#26 = GEOMETRIC_CURVE_SET('',(#27));
#27 = VERTEX_POINT('',#28);
#28 = CARTESIAN_POINT('',(1.,2.,3.));
#30 = NEXT_ASSEMBLY_USAGE_OCCURRENCE('1','a','',#12,#22,$);
#31 = PRODUCT_DEFINITION_SHAPE('','',#30);
#32 = CONTEXT_DEPENDENT_SHAPE_REPRESENTATION(#33,#31);
#33 = ( REPRESENTATION_RELATIONSHIP('','',#25,#15) REPRESENTATION_RELATIONSHIP_WITH_TRANSFORMATION(#34) SHAPE_REPRESENTATION_RELATIONSHIP() );
#34 = ITEM_DEFINED_TRANSFORMATION('','',#50,#35);
#35 = AXIS2_PLACEMENT_3D('',#36,#18,#19);
#36 = CARTESIAN_POINT('',(10.,0.,0.));
#50 = AXIS2_PLACEMENT_3D('',#51,#18,#19);
#51 = CARTESIAN_POINT('',(0.,0.,0.));
#90 = ( GEOMETRIC_REPRESENTATION_CONTEXT(3) GLOBAL_UNCERTAINTY_ASSIGNED_CONTEXT((#91)) GLOBAL_UNIT_ASSIGNED_CONTEXT((#92)) REPRESENTATION_CONTEXT('','') );
#91 = UNCERTAINTY_MEASURE_WITH_UNIT(LENGTH_MEASURE(1.E-04),#92,'distance_accuracy_value','');
#92 = ( LENGTH_UNIT() NAMED_UNIT(*) SI_UNIT(.MILLI.,.METRE.) );
#95 = ( GEOMETRIC_REPRESENTATION_CONTEXT(3) GLOBAL_UNCERTAINTY_ASSIGNED_CONTEXT((#96)) GLOBAL_UNIT_ASSIGNED_CONTEXT((#97)) REPRESENTATION_CONTEXT('','') );
#96 = UNCERTAINTY_MEASURE_WITH_UNIT(LENGTH_MEASURE(1.E-05),#97,'distance_accuracy_value','');
#97 = ( CONVERSION_BASED_UNIT('INCH',#98) LENGTH_UNIT() NAMED_UNIT(#99) );
#98 = LENGTH_MEASURE_WITH_UNIT(LENGTH_MEASURE(25.4),#92);
#99 = DIMENSIONAL_EXPONENTS(1.,0.,0.,0.,0.,0.,0.);
ENDSEC;
END-ISO-10303-21;
"#;
    let donor = Donor::parse(step.to_vec()).unwrap();
    let analysis = donor.analyze().unwrap();
    let root = crate::step::Root::reserve(&mut crate::step::Writer::new(1));
    let emitted = analysis.emit(&donor, 100, &root, "model", 1.0).unwrap();
    let text = String::from_utf8(emitted.text.concat()).unwrap();
    assert!(
        text.contains("CARTESIAN_POINT('',(25.4,50.8,76.2))"),
        "{text}"
    );
    assert!(
        text.contains("CARTESIAN_POINT('',(10.0,0.0,0.0))"),
        "{text}"
    );
}

#[test]
fn machining_becomes_radius_profiles() {
    use crate::board::{Backdrill, Machining, Mouth, Via};
    use crate::holes::{pad_hole, via_hole};

    let text = parse("");
    let board = Board::parse(text.as_bytes()).unwrap();
    let physical = board.physical(false);
    let top = physical.core_top;
    let surface = physical.copper_surface().1;
    let c = Vec2::new(5.0, -5.0);
    let near = |a: f64, b: f64| (a - b).abs() < 1e-9;

    // Counterbore from the front: cylinder, shoulder, drill.
    let bore = pad_hole(
        c,
        1.0,
        Machining {
            front: Some(Mouth::Counterbore { r: 2.0, depth: 0.6 }),
            ..Machining::default()
        },
        &physical,
    )
    .unwrap();
    let floor = surface - 0.6;
    assert_eq!(bore.profile.len(), 4);
    assert!(near(bore.profile[0].0, top) && near(bore.profile[0].1, 2.0));
    assert!(near(bore.profile[1].0, floor) && near(bore.profile[1].1, 2.0));
    assert!(near(bore.profile[2].0, floor) && near(bore.profile[2].1, 1.0));
    assert_eq!(bore.profile[3], (0.0, 1.0));
    assert_eq!(bore.fallback, Some(1.0));

    // Countersink from the back with no depth runs to where the cone
    // meets the drill.
    let sink = pad_hole(
        c,
        1.0,
        Machining {
            back: Some(Mouth::Countersink {
                r: 2.0,
                depth: None,
                half_angle: 45f64.to_radians(),
            }),
            ..Machining::default()
        },
        &physical,
    )
    .unwrap();
    assert_eq!(sink.profile.len(), 3);
    assert_eq!(sink.profile[0], (top, 1.0));
    let back_copper = -physical.copper_surface().0;
    let z_meet = -back_copper + (2.0 - 1.0);
    assert!(near(sink.profile[1].0, z_meet) && near(sink.profile[1].1, 1.0));
    assert!(near(sink.profile[2].0, 0.0) && near(sink.profile[2].1, 2.0 - back_copper));

    // Machining that does not reach the body is ignored.
    let shallow = pad_hole(
        c,
        1.0,
        Machining {
            front: Some(Mouth::Counterbore {
                r: 2.0,
                depth: 0.01,
            }),
            ..Machining::default()
        },
        &physical,
    )
    .unwrap();
    assert!(shallow.is_plain());

    // A through via backdrilled from the back to In2.Cu.
    let mut warnings = Vec::new();
    let via = Via {
        at: c,
        drill: 0.4,
        top: 0,
        bottom: 3,
        filled: false,
        size: 0.8,
        net: 0,
        unconnected: crate::board::Unconnected::KeepAll,
        tented: [None; 2],
        machining: Machining {
            backdrills: [
                Some(Backdrill {
                    r: 0.35,
                    start: 3,
                    end: 2,
                }),
                None,
            ],
            ..Machining::default()
        },
    };
    let drilled = via_hole(c, &via, &physical, &mut warnings).unwrap();
    let ceiling = physical.copper_z[2].1;
    assert_eq!(drilled.profile.len(), 4);
    assert_eq!(drilled.profile[0], (top, 0.2));
    assert!(near(drilled.profile[1].0, ceiling) && near(drilled.profile[1].1, 0.2));
    assert!(near(drilled.profile[2].0, ceiling) && near(drilled.profile[2].1, 0.35));
    assert_eq!(drilled.profile[3], (0.0, 0.35));

    // Filled: only the backdrill pocket is cut.
    let filled = Via {
        filled: true,
        ..via
    };
    let pocket = via_hole(c, &filled, &physical, &mut warnings).unwrap();
    assert_eq!(pocket.profile.len(), 3);
    assert!(near(pocket.profile[0].0, ceiling) && pocket.profile[0].1 == 0.0);
    assert_eq!(pocket.fallback, None);
    let plain_filled = Via {
        machining: Machining::default(),
        ..filled
    };
    assert!(via_hole(c, &plain_filled, &physical, &mut warnings).is_none());

    // Blind from the top: drill then a floor disc.
    let blind = Via {
        bottom: 1,
        machining: Machining::default(),
        ..via
    };
    let hole = via_hole(c, &blind, &physical, &mut warnings).unwrap();
    let floor = physical.copper_z[1].0;
    assert_eq!(hole.profile, vec![(top, 0.2), (floor, 0.2), (floor, 0.0)]);
    assert!(warnings.is_empty());
}

#[test]
fn parses_via_fill_state_and_machining() {
    let body = format!(
        r#"{}
(via (at 5 5) (size 0.8) (drill 0.4) (layers "F.Cu" "B.Cu") (filling no) (backdrill (size 0.7) (layers "B.Cu" "In2.Cu")))
(via (at 6 5) (size 0.8) (drill 0.4) (layers "F.Cu" "B.Cu") (capping yes))
(via (at 7 5) (size 0.8) (drill 0.4) (layers "F.Cu" "B.Cu") (front_post_machining countersink (size 1) (angle 90)))
(via (at 8 5) (size 0.8) (drill 0.4) (layers "F.Cu" "B.Cu"))
"#,
        rect_outline(0.0, 0.0, 30.0, 20.0)
    );
    let text = parse(&body)
        .replace(
            "(setup (aux_axis_origin 10 20)",
            "(setup (filling yes) (aux_axis_origin 10 20)",
        )
        .replace("(version 20241229)", "(version 20260206)");
    let board = Board::parse(text.as_bytes()).unwrap();
    assert!(board.fill_vias);
    let vias = &board.vias;
    assert!(!vias[0].filled);
    assert_eq!(
        vias[0].machining.backdrills[0],
        Some(crate::board::Backdrill {
            r: 0.35,
            start: 3,
            end: 2
        })
    );
    assert!(vias[1].filled);
    assert!(matches!(
        vias[2].machining.front,
        Some(crate::board::Mouth::Countersink { r, depth: None, .. }) if r == 0.5
    ));
    assert!(vias[3].filled, "board default applies");

    // Pre-2025 files default to unfilled instead of inheriting.
    let legacy = text.replace("(version 20260206)", "(version 20241229)");
    let board = Board::parse(legacy.as_bytes()).unwrap();
    let filled: Vec<bool> = board.vias.iter().map(|v| v.filled).collect();
    assert_eq!(filled, [false, true, false, false]);
}

#[test]
fn machined_holes_are_emitted_as_analytic_faces() {
    let edges = format!(
        "{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        r#"(footprint "Lib:Part" (layer "F.Cu") (at 10 10)
  (pad "1" thru_hole circle (at 0 0) (size 3 3) (drill 2) (layers "*.Cu") (front_post_machining counterbore (size 4) (depth 0.6)))
  (pad "2" thru_hole circle (at 6 0) (size 3 3) (drill 2) (layers "*.Cu") (back_post_machining countersink (size 4) (angle 90))))
(via blind (at 20 10) (size 0.8) (drill 0.4) (layers "F.Cu" "In1.Cu"))
"#
    );
    let (text, report) = export_text(
        &parse(&edges),
        &Options {
            cut_vias: true,
            ..bare()
        },
    );
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_closed_shell_topology(&text);
    assert_eq!(count(&text, "MANIFOLD_SOLID_BREP"), 1);
    // Caps and four walls; counterbore: cylinder, shoulder, cylinder;
    // countersink: cylinder, cone, and a cylinder through the full body's
    // mask; blind via: cylinder, floor disc.
    assert_eq!(count(&text, "ADVANCED_FACE"), 2 + 4 + 3 + 3 + 2);
    assert_eq!(count(&text, "CONICAL_SURFACE"), 1);
    assert_eq!(count(&text, "CYLINDRICAL_SURFACE"), 5);
    // Three holes on the top cap, two on the bottom, the counterbore's
    // shoulder ring.
    assert_eq!(count(&text, "FACE_BOUND"), 3 + 2 + 1);
}

#[test]
fn hole_profiles_have_opposite_edge_uses_at_caps_shoulders_and_floors() {
    let profiles: &[&[(f64, f64)]] = &[
        &[(3., 1.), (0., 1.)],                     // through cylinder
        &[(3., 2.), (2., 1.), (0., 1.)],           // front countersink
        &[(3., 1.), (1., 1.), (0., 2.)],           // back countersink
        &[(3., 2.), (2., 2.), (2., 1.), (0., 1.)], // front counterbore
        &[(3., 1.), (1., 1.), (1., 2.), (0., 2.)], // back counterbore
        &[(3., 1.), (1., 1.), (1., 0.)],           // front blind pocket
        &[(2., 0.), (2., 1.), (0., 1.)],           // back blind pocket
    ];
    for profile in profiles {
        let mut solid = solids_for(&rect_outline(0., 0., 10., 10.)).remove(0);
        solid.round.push(RoundHole {
            center: Vec2::new(5., -5.),
            profile: profile.to_vec(),
            fallback: None,
        });
        let mut w = crate::step::Writer::new(1);
        w.solid("profile", &solid, 0., 3.);
        assert_closed_shell_topology(std::str::from_utf8(&w.buf).unwrap());
    }
}

#[test]
fn parses_copper_items() {
    let body = format!(
        r#"{}
(footprint "Lib:Part" (layer "F.Cu") (at 10 10 90) (property "Reference" "U1")
  (pad "1" smd roundrect (at 1 0) (size 1 2) (layers "F.Cu" "F.Mask") (roundrect_rratio 0.25) (net "GND"))
  (pad "2" thru_hole circle (at 0 0) (size 1.6 1.6) (drill 0.8) (layers "*.Cu" "*.Mask") (net "VCC") (remove_unused_layers yes) (keep_end_layers yes))
  (pad "3" smd custom (at 3 0) (size 1 1) (layers "F.Cu") (options (clearance outline) (anchor circle))
    (primitives (gr_poly (pts (xy 0 0) (xy 1 0) (xy 1 1)) (width 0) (fill yes)) (gr_line (start 0 0) (end -1 0) (width 0.2)))))
(segment (start 1 1) (end 5 1) (width 0.25) (layer "F.Cu") (net "GND"))
(arc (start 5 1) (mid 6 2) (end 7 1) (width 0.25) (layer "B.Cu") (net "GND"))
(via (at 5 5) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (net "VCC"))
(zone (net "GND") (layers "F.Cu") (filled_polygon (layer "F.Cu") (pts (xy 0 0) (xy 10 0) (xy 10 10) (xy 0 10)))
  (filled_polygon (layer "B.Cu") (island) (pts (xy 0 0) (xy 1 0) (xy 1 1))))
"#,
        rect_outline(0.0, 0.0, 30.0, 20.0)
    );
    let text = parse(&body);
    let board = Board::parse(text.as_bytes()).unwrap();
    assert_eq!(board.pads.len(), 3);
    let pad = &board.pads[0];
    assert!(
        matches!(pad.shape, crate::board::PadShape::RoundRect { round_ratio, .. } if round_ratio == 0.25)
    );
    assert_eq!(pad.layers, 1);
    // The footprint is rotated 90 degrees, so pad-local (1, 0) lands at
    // (10, 9) in y-down board coordinates.
    assert!((pad.at - Vec2::new(10.0, 9.0)).length() < 1e-9);
    let tht = &board.pads[1];
    assert_eq!(tht.layers, 0b1111);
    assert!(tht.has_hole && tht.unconnected == crate::board::Unconnected::KeepEnds);
    assert_eq!(tht.kind, crate::board::PadKind::ThroughHole);
    let custom = &board.pads[2];
    assert!(matches!(
        custom.shape,
        crate::board::PadShape::Custom {
            anchor_circle: true
        }
    ));
    assert_eq!(custom.primitives, 0..2);
    assert_eq!(board.primitive_points.len(), 3);

    assert_eq!(board.tracks.len(), 2);
    assert_eq!(board.tracks[0].layer, 0);
    assert_eq!(board.tracks[0].mid, board.tracks[0].a);
    assert_eq!(board.tracks[1].layer, 3);
    assert_ne!(board.tracks[1].mid, board.tracks[1].a);
    // Nets are interned by name: GND and VCC are distinct and nonzero.
    assert_ne!(board.tracks[0].net, 0);
    assert_eq!(board.tracks[0].net, board.fills[0].net);
    assert_eq!(board.vias[0].net, tht.net);
    assert_ne!(board.vias[0].net, board.tracks[0].net);
    assert_eq!(board.vias[0].size, 0.6);
    assert_eq!(board.fills.len(), 2);
    assert_eq!(board.fills[1].layer, 3);
    assert_eq!(board.fill_points.len(), 7);
}

#[test]
fn copper_is_unioned_per_layer_and_extruded() {
    let edges = format!(
        "{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        r#"(footprint "Lib:Part" (layer "F.Cu") (at 10 10) (property "Reference" "R1")
  (pad "1" smd rect (at -1 0) (size 1 1) (layers "F.Cu"))
  (pad "2" thru_hole circle (at 1 0) (size 1.6 1.6) (drill 0.8) (layers "*.Cu")))
(segment (start 4 4) (end 8 4) (width 0.5) (layer "F.Cu") (net "A"))
(segment (start 8 4) (end 8 8) (width 0.5) (layer "F.Cu") (net "A"))
(segment (start 20 4) (end 24 4) (width 0.5) (layer "F.Cu") (net "B"))
(via (at 15 15) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (net "A"))
(zone (net "A") (layers "B.Cu") (filled_polygon (layer "B.Cu") (pts (xy 2 2) (xy 12 2) (xy 12 12) (xy 2 12))))
"#
    );
    let (text, report) = export_text(
        &parse(&edges),
        &Options {
            pads: true,
            tracks: true,
            zones: true,
            ..Options::default()
        },
    );
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_closed_shell_topology(&text);
    assert!(text.contains("PRODUCT('board_copper'"));
    assert!(text.contains("PRODUCT('board_pad'"));
    assert!(text.contains("PRODUCT('board_via'"));
    // Pads: an SMD square on F.Cu, and a through-hole pad on F.Cu and
    // B.Cu plus its plating tube. Vias: one tube. Copper islands: the two
    // joined A segments, the B segment, the via ring on each layer, and
    // the B.Cu zone with the pad drill knocked out.
    assert_eq!(text.matches("MANIFOLD_SOLID_BREP('pad ").count(), 4);
    assert_eq!(text.matches("MANIFOLD_SOLID_BREP('via ").count(), 1);
    assert_eq!(text.matches("MANIFOLD_SOLID_BREP('copper ").count(), 5);
    // Copper sits on top of the body and below it at the copper thickness.
    let body_top = 1.6162;
    assert!(text.contains(&format!(
        "CARTESIAN_POINT('',(0.0,0.0,{}))",
        fmt9(body_top + 0.035)
    )));
    assert!(text.contains("CARTESIAN_POINT('',(0.0,0.0,-0.035))"));
}

#[test]
fn polygonized_arcs_are_refitted() {
    use crate::rings::refit_arcs;
    let n = 36;
    let circle: Vec<Vec2> = (0..n)
        .map(|i| {
            let a = std::f64::consts::TAU * i as f64 / n as f64;
            Vec2::new(5.0 + 2.0 * a.cos(), 3.0 + 2.0 * a.sin())
        })
        .collect();
    let edges = refit_arcs(&circle);
    assert_eq!(edges.len(), 1);
    assert!(matches!(
        edges[0],
        crate::outline::Edge::Arc { ccw: true, .. }
    ));

    // A rounded slot: two straight runs and two half circles.
    let mut slot = Vec::new();
    for i in 0..=18 {
        let a = -std::f64::consts::FRAC_PI_2 + PI * i as f64 / 18.0;
        slot.push(Vec2::new(4.0 + a.cos(), a.sin()));
    }
    for i in 0..=18 {
        let a = std::f64::consts::FRAC_PI_2 + PI * i as f64 / 18.0;
        slot.push(Vec2::new(a.cos(), a.sin()));
    }
    let edges = refit_arcs(&slot);
    let arcs = edges
        .iter()
        .filter(|e| matches!(e, crate::outline::Edge::Arc { .. }))
        .count();
    assert_eq!(arcs, 2, "{edges:?}");
    assert_eq!(edges.len(), 4, "{edges:?}");

    // A chamfered board top: its four corners lie on one circle, as any
    // isosceles trapezoid's do, but its sides are not a flattened arc.
    let chamfered: Vec<Vec2> = [
        (0.0, 0.0),
        (6.7, 0.0),
        (6.7, 8.0),
        (4.95, 10.85),
        (1.75, 10.85),
        (0.0, 8.0),
    ]
    .into_iter()
    .map(|(x, y)| Vec2::new(x, y))
    .collect();
    let edges = refit_arcs(&chamfered);
    assert_eq!(edges.len(), 6, "{edges:?}");
    assert!(
        edges
            .iter()
            .all(|e| matches!(e, crate::outline::Edge::Line { .. })),
        "{edges:?}"
    );
}

#[test]
fn ring_simplification_keeps_a_corner_at_the_ring_start() {
    // A frame side whose ring starts just past a corner: the first and
    // last vertices are each within tolerance of a line through the
    // other, but dropping both cuts a 0.058 × 50 mm sliver off the side.
    let ring: Vec<Vec2> = [
        (0.0, 0.0),
        (0.0, -50.0),
        (0.058, -50.6),
        (0.5, -51.0),
        (0.5, 1.0),
        (0.058, 0.6),
        (0.00036, 0.0076),
    ]
    .into_iter()
    .map(|(x, y)| Vec2::new(x, y))
    .collect();
    let area = crate::geom::signed_area(&ring);
    let ring = crate::rings::cleaned(ring).unwrap();
    // Within the 0.5 µm tolerance along the 51 mm side, not 1.45 mm².
    let lost = area - crate::geom::signed_area(&ring);
    assert!(lost.abs() < 0.0005 * 51.0, "lost {lost} mm² in {ring:?}");
}

#[test]
fn rounded_and_chamfered_pads_cut_inward() {
    let text = parse(&format!(
        "{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        r#"(footprint "Lib:Part" (layer "F.Cu") (at 10 10 30) (property "Reference" "U1")
  (pad "1" smd roundrect (at 0 0) (size 1 2) (layers "F.Cu") (roundrect_rratio 0.25))
  (pad "2" smd roundrect (at 3 0) (size 1 1) (layers "F.Cu") (roundrect_rratio 0) (chamfer_ratio 0.25) (chamfer top_left bottom_right))
  (pad "3" smd oval (at 6 0) (size 1 2) (layers "F.Cu")))
"#
    ));
    let board = Board::parse(text.as_bytes()).unwrap();
    let frame = Frame { origin: Vec2::ZERO };
    let mut warnings = Vec::new();
    let mut area = |pad| {
        let edges = crate::copper::pad_outline(&board, frame, pad, &mut warnings)
            .unwrap()
            .outer;
        Loop::new(edges).area().abs()
    };
    let areas = [
        area(&board.pads[0]),
        area(&board.pads[1]),
        area(&board.pads[2]),
    ];
    // Every corner cut removes area from the rectangle: (4 - pi) r^2 for
    // four round corners, c^2 / 2 per chamfer, and (4 - pi) r^2 for the
    // two half-circle ends of a stadium.
    let round = 2.0 - (4.0 - PI) * 0.25 * 0.25;
    let chamfered = 1.0 - 2.0 * 0.25 * 0.25 / 2.0;
    let oval = 2.0 - (4.0 - PI) * 0.5 * 0.5;
    let close = |actual: f64, expected: f64| (expected - actual).abs() < 1e-9;
    assert!(close(areas[0], round));
    assert!(close(areas[1], chamfered));
    assert!(close(areas[2], oval));
    assert!(warnings.is_empty());
}

#[test]
fn tracks_are_cut_away_under_pads() {
    let edges = format!(
        "{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        r#"(footprint "Lib:Part" (layer "F.Cu") (at 10 10) (property "Reference" "R1")
  (pad "1" smd rect (at 0 0) (size 2 2) (layers "F.Cu") (net "A")))
(segment (start 4 10) (end 16 10) (width 0.5) (layer "F.Cu") (net "A"))
"#
    );
    let options = Options {
        pads: true,
        tracks: true,
        ..Options::default()
    };
    let (text, report) = export_text(&parse(&edges), &options);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    // The pad is a solid of its own, so the track is split where it
    // passes under the pad instead of overlapping it.
    assert_eq!(text.matches("MANIFOLD_SOLID_BREP('pad ").count(), 1);
    assert_eq!(text.matches("MANIFOLD_SOLID_BREP('copper ").count(), 2);
    // Without pads the track is whole.
    let (text, _) = export_text(
        &parse(&edges),
        &Options {
            pads: false,
            ..options.clone()
        },
    );
    assert_eq!(text.matches("MANIFOLD_SOLID_BREP('copper ").count(), 1);

    // Pads of any net are cut out of a zone whose fill covers them: fills
    // go stale when pads are placed after the last refill.
    let edges = format!(
        "{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        r#"(footprint "Lib:Part" (layer "F.Cu") (at 10 10) (property "Reference" "TP1")
  (pad "1" smd circle (at 0 0) (size 1 1) (layers "F.Cu")))
(footprint "Lib:Part" (layer "F.Cu") (at 20 10) (property "Reference" "R1")
  (pad "1" smd circle (at 0 0) (size 1 1) (layers "F.Cu") (net "B"))
  (pad "2" smd circle (at 0 8) (size 1 1) (layers "F.Cu") (net "B")))
(zone (net "A") (layers "F.Cu") (filled_polygon (layer "F.Cu") (pts (xy 5 5) (xy 25 5) (xy 25 15) (xy 5 15))))
"#
    );
    let (text, report) = export_text(
        &parse(&edges),
        &Options {
            zones: true,
            ..options
        },
    );
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    // One island with two holes (the net-less pad and R1.1); R1.2 lies
    // outside the fill and cuts nothing. Each hole is a loop on the top
    // and on the bottom face.
    assert_eq!(text.matches("MANIFOLD_SOLID_BREP('copper ").count(), 1);
    assert_eq!(text.matches("MANIFOLD_SOLID_BREP('pad ").count(), 3);
    assert_eq!(text.matches("FACE_BOUND(").count(), 4);
}

#[test]
fn polygon_point_lists_may_hold_arcs() {
    let text = parse(&format!(
        "{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        r#"(footprint "Lib:Part" (layer "F.Cu") (at 10 10) (property "Reference" "U1")
  (pad "1" smd custom (at 0 0) (size 0.000001 0.000001) (layers "F.Cu") (options (clearance outline) (anchor circle))
    (primitives (gr_poly (pts (xy 0 0) (xy 1 0) (arc (start 1 0) (mid 1.5 0.5) (end 1 1)) (xy 0 1)) (width 0) (fill yes)))))
(zone (net "GND") (layers "B.Cu") (filled_polygon (layer "B.Cu") (pts (xy 0 0) (xy 1 0) (arc (start 1 0) (mid 1.5 0.5) (end 1 1)) (xy 0 1))))
"#
    ));
    let board = Board::parse(text.as_bytes()).unwrap();
    let frame = Frame { origin: Vec2::ZERO };
    let mut warnings = Vec::new();
    let edges = crate::copper::pad_outline(&board, frame, &board.pads[0], &mut warnings)
        .unwrap()
        .outer;
    let half_disk = PI * 0.5 * 0.5 / 2.0;
    let area = Loop::new(edges).area().abs();
    assert!((area - (1.0 + half_disk)).abs() < 0.005, "{area}");
    assert!(warnings.is_empty(), "{warnings:?}");
    let fill = &board.fill_points
        [board.fills[0].points.start as usize..board.fills[0].points.end as usize];
    assert!(fill.len() > 6);
    assert!((crate::geom::signed_area(fill).abs() - (1.0 + half_disk)).abs() < 0.005);
}

#[test]
fn custom_pad_keeps_enclosed_holes_and_curves() {
    // A stroked square, as a logo's outlined triangle is, and a curve
    // running out of it to x = 4.
    let text = parse(&format!(
        "{}{}",
        rect_outline(-10.0, -10.0, 10.0, 10.0),
        r#"(footprint "Lib:Logo" (layer "F.Cu") (at 0 0) (property "Reference" "G1")
  (pad "" smd custom (at 0 0) (size 0.1 0.1) (layers "F.Cu") (options (clearance outline) (anchor circle))
    (primitives
      (gr_line (start 0 0) (end 2 0) (width 0.2))
      (gr_line (start 2 0) (end 2 2) (width 0.2))
      (gr_line (start 2 2) (end 0 2) (width 0.2))
      (gr_line (start 0 2) (end 0 0) (width 0.2))
      (gr_curve (pts (xy 2 1) (xy 3 0) (xy 3 2) (xy 4 1)) (width 0.2)))))
"#
    ));
    let board = Board::parse(text.as_bytes()).unwrap();
    let frame = Frame { origin: Vec2::ZERO };
    let mut warnings = Vec::new();
    let outline = crate::copper::pad_outline(&board, frame, &board.pads[0], &mut warnings).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(outline.holes.len(), 1);
    // The square's inside, less half the stroke on each side.
    let hole = Loop::new(outline.holes[0].clone()).area().abs();
    assert!((hole - 1.8 * 1.8).abs() < 0.001, "{hole}");
    let right = outline
        .outer
        .iter()
        .map(|e| e.bbox().1.x)
        .fold(f64::NEG_INFINITY, f64::max);
    assert!((right - 4.1).abs() < 0.01, "{right}");
}

/// A custom pad outlining the square from (-2, -1) to (0, 1) about its
/// anchor with a 0.2 mm stroke, so the anchor lies on the outline.
fn outlined_pad(kind: &str, at: &str, extra: &str) -> String {
    format!(
        r#"(footprint "Lib:Frame" (layer "F.Cu") (at 0 0) (property "Reference" "G1")
  (pad "1" {kind} custom (at {at}) (size 0.1 0.1) {extra} (layers "*.Cu") (net "PAD") (options (clearance outline) (anchor rect))
    (primitives
      (gr_line (start -2 -1) (end 0 -1) (width 0.2))
      (gr_line (start 0 -1) (end 0 1) (width 0.2))
      (gr_line (start 0 1) (end -2 1) (width 0.2))
      (gr_line (start -2 1) (end -2 -1) (width 0.2)))))
"#
    )
}

#[test]
fn copper_inside_a_custom_pad_hole_is_kept() {
    use crate::ImageKind::Copper;
    // A zone fill of another net inside the pad's hole, touching no
    // copper of the pad: the pad's cutter must not take it.
    let text = parse(&format!(
        "{}{}(zone (net \"SIG\") (layers \"F.Cu\") (filled_polygon (layer \"F.Cu\") (pts (xy -0.5 -0.5) (xy 0.5 -0.5) (xy 0.5 0.5) (xy -0.5 0.5))))\n",
        rect_outline(-10.0, -10.0, 10.0, 10.0),
        outlined_pad("smd", "1 0", ""),
    ));
    let board = Board::parse(text.as_bytes()).unwrap();
    let image = crate::board_image(&board, &crate::ImageOptions::default()).unwrap();
    assert!(image.warnings.is_empty(), "{:?}", image.warnings);
    let area = image_region(&image, "F.Cu", Copper, "SIG").area();
    assert!((area - 1.0).abs() < 0.001, "{area}");
}

#[test]
fn a_drill_in_a_custom_pad_hole_is_not_a_second_hole() {
    use crate::scene::{LayerKind, Scene, Shape};
    // The drill sits in the middle of the pad's hole, the anchor on its
    // frame: each pad prism has the one square hole.
    let text = parse(&format!(
        "{}{}",
        rect_outline(-10.0, -10.0, 10.0, 10.0),
        outlined_pad("thru_hole", "0 0", "(drill 0.4 (offset 1 0))"),
    ));
    let board = Board::parse(text.as_bytes()).unwrap();
    let options = crate::Options {
        components: false,
        silkscreen: false,
        soldermask: false,
        pads: true,
        ..crate::Options::default()
    };
    let scene = Scene::build(&board, &options, &mut Vec::new()).unwrap();
    let frames: Vec<_> = scene
        .layers
        .iter()
        .filter(|l| matches!(l.kind, LayerKind::Pads { .. }))
        .flat_map(|l| match &l.shape {
            Shape::Solids(prisms) => prisms.iter().collect::<Vec<_>>(),
            Shape::Faces { .. } => Vec::new(),
        })
        .filter(|p| p.solid.outer.area().abs() > 4.0)
        .collect();
    assert_eq!(frames.len(), 2, "front and back copper");
    for frame in frames {
        let holes: Vec<f64> = frame.solid.holes.iter().map(|h| h.area().abs()).collect();
        assert_eq!(holes.len(), 1, "{holes:?}");
        assert!((holes[0] - 1.8 * 1.8).abs() < 0.001, "{holes:?}");
        assert!(frame.solid.round.is_empty());
    }
}

#[test]
fn stroke_font_matches_kicad_layout() {
    use crate::font::{TextStyle, strokes};
    let style = TextStyle {
        size: Vec2::new(1.0, 1.0),
        thickness: 0.15,
        bold: false,
        italic: false,
        halign: 0,
        valign: 0,
        mirror: false,
        angle: 0.0,
        face: None,
    };
    // H is three strokes: two stems and a bar joining them.
    let h = strokes("H", Vec2::ZERO, &style);
    assert_eq!(h.len(), 3);
    let bar = h.iter().find(|s| (s[0].y - s[1].y).abs() < 1e-9).unwrap();
    assert!((bar[0].x - bar[1].x).abs() > 0.3);
    // Mirroring reflects every point about the anchor's x.
    let mirrored = strokes(
        "H",
        Vec2::ZERO,
        &TextStyle {
            mirror: true,
            ..style.clone()
        },
    );
    for (a, b) in h.iter().flatten().zip(mirrored.iter().flatten()) {
        assert!((a.x + b.x).abs() < 1e-9 && (a.y - b.y).abs() < 1e-9);
    }
    // A quarter turn swaps the extents.
    let turned = strokes(
        "H",
        Vec2::ZERO,
        &TextStyle {
            angle: 90.0,
            ..style.clone()
        },
    );
    let extent = |s: &[Vec<Vec2>]| {
        let xs = s.iter().flatten().map(|p| p.x);
        let ys = s.iter().flatten().map(|p| p.y);
        (
            xs.clone().fold(f64::NEG_INFINITY, f64::max) - xs.fold(f64::INFINITY, f64::min),
            ys.clone().fold(f64::NEG_INFINITY, f64::max) - ys.fold(f64::INFINITY, f64::min),
        )
    };
    let (w, hgt) = extent(&h);
    let (tw, th) = extent(&turned);
    assert!((w - th).abs() < 1e-9 && (hgt - tw).abs() < 1e-9);
    // Pen width: the stated thickness, a fifth of the width when bold
    // with no thickness, an eighth otherwise, and never over a quarter
    // of the smaller size.
    assert!((style.pen_width() - 0.15).abs() < 1e-12);
    let auto = TextStyle {
        thickness: 0.0,
        ..style.clone()
    };
    assert!((auto.pen_width() - 0.125).abs() < 1e-12);
    assert!(
        (TextStyle {
            bold: true,
            ..auto.clone()
        }
        .pen_width()
            - 0.2)
            .abs()
            < 1e-12
    );
    assert!(
        (TextStyle {
            thickness: 0.5,
            ..style.clone()
        }
        .pen_width()
            - 0.25)
            .abs()
            < 1e-12
    );
    // Markup: an overbar adds one stroke, a superscript shrinks glyphs.
    assert_eq!(strokes("~{H}", Vec2::ZERO, &style).len(), 4);
    let (sw, _) = extent(&strokes("^{H}", Vec2::ZERO, &style));
    assert!(sw < w);
    assert_eq!(
        crate::faces::expand(
            "${PCB_VERSION} of ${X}",
            &[("PCB_VERSION".into(), "v1".into())]
        ),
        "v1 of ${X}"
    );
}

#[test]
fn parses_silk_mask_and_tenting() {
    let text = parse(&format!(
        "{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        r#"(footprint "Lib:Part" (layer "B.Cu") (at 10 10 90) (property "Reference" "R1" (at 0 -1.5 90) (layer "B.SilkS") (effects (font (size 1 0.8) (thickness 0.15)) (justify mirror)))
  (property "Value" "10k" (at 0 1.5 90) (layer "B.Fab") (hide yes) (effects (font (size 1 1))))
  (solder_mask_margin 0.1)
  (fp_text user "${REFERENCE}-${VALUE}" (at 0 0 90 unlocked) (layer "B.SilkS") (effects (font (size 0.5 0.5) (thickness 0.08) bold) (justify left top mirror)))
  (fp_text user "U" (at 0 2 unlocked) (layer "B.SilkS") (effects (font (size 0.5 0.5) (thickness 0.08)) (justify mirror)))
  (fp_line (start -1 -1) (end 1 -1) (stroke (width 0.12) (type solid)) (layer "B.SilkS"))
  (fp_circle (center 0 0) (end 1 0) (stroke (width 0.1) (type solid)) (fill yes) (layer "F.Mask"))
  (pad "1" smd rect (at -1 0 90) (size 1 1.5) (layers "B.Cu" "B.Mask") (solder_mask_margin 0.2))
  (pad "2" smd rect (at 1 0 90) (size 1 1.5) (layers "B.Cu" "B.Mask")))
(gr_text "Hi" (at 5 5 200) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
(gr_rect (start 3 3) (end 6 6) (stroke (width 0.2) (type solid)) (fill yes) (layer "F.SilkS"))
(via (at 5 5) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (tenting front))
(via (at 6 5) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (tenting (front no) (back yes)))
(via (at 7 5) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu"))
"#
    ));
    let board = Board::parse(text.as_bytes()).unwrap();
    assert!((board.mask_expansion - 0.0).abs() < 1e-12);
    assert_eq!(board.tent, [false, false]);
    // Texts: the visible reference, the user texts with variables
    // resolved, and the board text; the hidden value is skipped.
    assert_eq!(board.texts.len(), 4);
    let reference = &board.texts[0];
    assert_eq!(reference.text, "R1");
    assert_eq!(reference.layer, crate::board::Tech::BackSilk);
    assert!(reference.style.mirror);
    // Size is written height first.
    assert!(
        (reference.style.size.x - 0.8).abs() < 1e-12
            && (reference.style.size.y - 1.0).abs() < 1e-12
    );
    assert!((reference.style.angle - 90.0).abs() < 1e-12);
    let user = &board.texts[1];
    assert_eq!(user.text, "R1-10k");
    assert!(user.style.bold && user.style.halign == -1 && user.style.valign == -1);
    // `unlocked` may follow the coordinates with no angle.
    assert_eq!(board.texts[2].text, "U");
    assert!(board.texts[2].style.angle.abs() < 1e-12);
    // The board text at 200 degrees is not kept upright; footprint text is.
    assert!((board.texts[3].style.angle - 200.0).abs() < 1e-12);
    // Shapes: the back silk line, the front mask disc, the filled rect.
    assert_eq!(board.shapes.len(), 3);
    assert!(
        board
            .shapes
            .iter()
            .any(|s| s.layer == crate::board::Tech::FrontMask && s.filled)
    );
    // Pads open the back mask; the first with its own margin, the second
    // with the footprint's.
    assert_eq!(board.pads.len(), 2);
    assert!(board.pads.iter().all(|p| p.mask == [false, true]));
    assert_eq!(board.pads[0].mask_margin, Some(0.2));
    assert_eq!(board.pads[1].mask_margin, Some(0.1));
    assert_eq!(board.vias[0].tented, [Some(true), None]);
    assert_eq!(board.vias[1].tented, [Some(false), Some(true)]);
    assert_eq!(board.vias[2].tented, [None, None]);
}

#[test]
fn silkscreen_and_mask_are_flat_faces() {
    let edges = format!(
        "{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        r#"(footprint "Lib:Part" (layer "F.Cu") (at 10 10) (property "Reference" "R1" (at 0 -1.5) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
  (pad "1" smd rect (at -1 0) (size 1 1.5) (layers "F.Cu" "F.Mask"))
  (pad "2" smd rect (at 1 0) (size 1 1.5) (layers "F.Cu" "F.Mask")))
(gr_text "${PCB_VERSION}" (at 20 5) (layer "B.SilkS") (effects (font (size 1 1) (thickness 0.15)) (justify mirror)))
(via (at 20 15) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (tenting (front no) (back yes)))
"#
    );
    let options = Options {
        silkscreen: true,
        soldermask: true,
        components: false,
        text_variables: vec![("PCB_VERSION".into(), "v1".into())],
        ..Options::default()
    };
    let (text, report) = export_text(&parse(&edges), &options);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_edge_loops_connect(&text);
    // Two silkscreen and two mask products, each a set of flat faces.
    assert_eq!(text.matches("PRODUCT('board_silkscreen'").count(), 2);
    assert_eq!(text.matches("PRODUCT('board_soldermask'").count(), 2);
    assert!(text.contains("Top Silkscreen") && text.contains("Bottom Soldermask"));
    // One surface model per product, of one open shell per face.
    assert_eq!(count(&text, "SHELL_BASED_SURFACE_MODEL"), 4);
    assert!(count(&text, "OPEN_SHELL") > 4);
    assert_eq!(count(&text, "SURFACE_STYLE_TRANSPARENT"), 4);
    // With no copper the body is the full stackup; silk sits 0.04 mm and
    // mask 0.015 mm above its top face, and as far below its bottom.
    let (top, bottom) = (1.6162 + 0.035 + 0.01, -0.035 - 0.01);
    for z in [top + 0.04, top + 0.015, bottom - 0.04, bottom - 0.015] {
        assert!(
            text.contains(&format!("CARTESIAN_POINT('',(0.0,0.0,{}))", fmt9(z))),
            "{z}"
        );
    }
    // The front mask face has holes for both pads and the untented via
    // ring and drill; the back mask has none.
    let front_mask = text.find("PRODUCT('board_soldermask'").unwrap();
    let back_mask = text[front_mask + 1..]
        .find("PRODUCT('board_soldermask'")
        .unwrap()
        + front_mask
        + 1;
    let before = &text[..front_mask];
    let between = &text[front_mask..back_mask];
    assert!(
        before.matches("FACE_BOUND(").count() >= 4,
        "{}",
        before.matches("FACE_BOUND(").count()
    );
    assert_eq!(between.matches("FACE_BOUND(").count(), 0);
    // "v1" draws fewer strokes than "${PCB_VERSION}" would.
    let literal = export_text(
        &parse(&edges),
        &Options {
            text_variables: Vec::new(),
            ..options.clone()
        },
    )
    .0;
    assert!(count(&literal, "OPEN_SHELL") > count(&text, "OPEN_SHELL"));
}

#[test]
fn zone_fills_draw_on_the_silkscreen_and_open_the_mask() {
    use crate::scene::{LayerKind, Scene, Shape};
    let text = parse(&format!(
        "{}{}",
        rect_outline(0.0, 0.0, 40.0, 20.0),
        r#"(zone (layers "F.SilkS" "B.SilkS")
  (filled_polygon (layer "F.SilkS") (pts (xy 10 2) (xy 20 2) (xy 20 8) (xy 10 12)))
  (filled_polygon (layer "B.SilkS") (pts (xy 2 10) (xy 8 10) (xy 2 18))))
(zone (layer "F.Mask") (filled_polygon (layer "F.Mask") (pts (xy 24 4) (xy 30 4) (xy 30 16) (xy 24 10))))
(zone (net "GND") (layer "F.Cu") (filled_polygon (layer "F.Cu") (pts (xy 1 1) (xy 39 1) (xy 39 19) (xy 1 19))))
"#
    ));
    // Whether or not the export has copper.
    for copper in [false, true] {
        let board = Board::parse_with(text.as_bytes(), copper, true).unwrap();
        assert_eq!(board.fills.len(), usize::from(copper));
        let mut warnings = Vec::new();
        let scene = Scene::build(&board, &Options::default(), &mut warnings).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let area = |kind: LayerKind| -> f64 {
            let layers = scene.layers.iter().filter(|l| l.kind == kind);
            layers
                .flat_map(|l| match &l.shape {
                    Shape::Faces { faces, .. } => faces.iter(),
                    Shape::Solids(_) => panic!("{kind:?} is not flat"),
                })
                .map(|f| f.outer.area().abs() - f.holes.iter().map(|h| h.area().abs()).sum::<f64>())
                .sum()
        };
        for (kind, expected) in [
            (LayerKind::Silkscreen { front: true }, 80.0),
            (LayerKind::Silkscreen { front: false }, 24.0),
            (LayerKind::Soldermask { front: true }, 800.0 - 54.0),
            (LayerKind::Soldermask { front: false }, 800.0),
        ] {
            assert!(
                (area(kind) - expected).abs() < 1e-3,
                "{kind:?} {}",
                area(kind)
            );
        }
    }
}

#[test]
fn mask_along_an_outline_arc_stays_on_the_board() {
    use crate::scene::{LayerKind, Scene, Shape};
    // A notch arc in the top edge, its centre off the board, and a mask
    // opening stroked along the edge so its outer side lies on the
    // outline. The boolean folds back a little where the two meet; the
    // mask must still keep to the short arcs, not wrap round the notch's
    // circle off the board.
    let (r, half, width) = (5.0_f64, 3.0_f64, 1.0_f64);
    let depth = (r * r - half * half).sqrt();
    let offset = width / 2.0;
    let mask_r = r + offset;
    let mask_half = (mask_r * mask_r - (depth + offset).powi(2)).sqrt();
    let edges = format!(
        r#"(gr_line (start 0 0) (end {x0} 0) (layer "Edge.Cuts"))
(gr_arc (start {x0} 0) (mid 20 {sag}) (end {x1} 0) (layer "Edge.Cuts"))
(gr_line (start {x1} 0) (end 40 0) (layer "Edge.Cuts"))
(gr_line (start 40 0) (end 40 30) (layer "Edge.Cuts"))
(gr_line (start 40 30) (end 0 30) (layer "Edge.Cuts"))
(gr_line (start 0 30) (end 0 0) (layer "Edge.Cuts"))
(gr_line (start 2 {offset}) (end {m0} {offset}) (stroke (width {width}) (type solid)) (layer "F.Mask"))
(gr_arc (start {m0} {offset}) (mid 20 {mask_sag}) (end {m1} {offset}) (stroke (width {width}) (type solid)) (layer "F.Mask"))
(gr_line (start {m1} {offset}) (end 38 {offset}) (stroke (width {width}) (type solid)) (layer "F.Mask"))
"#,
        x0 = 20.0 - half,
        x1 = 20.0 + half,
        sag = r - depth,
        m0 = 20.0 - mask_half,
        m1 = 20.0 + mask_half,
        mask_sag = mask_r - depth,
    );
    let text = parse(&edges);
    let board = Board::parse(text.as_bytes()).unwrap();
    let options = Options {
        components: false,
        silkscreen: false,
        soldermask: true,
        ..Options::default()
    };
    let mut warnings = Vec::new();
    let scene = Scene::build(&board, &options, &mut warnings).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let points = |l: &Loop| l.polyline(0.001).into_iter().map(|v| v.point);
    let body: Vec<Vec2> = scene
        .layers
        .iter()
        .filter(|l| l.kind == LayerKind::Body)
        .flat_map(|l| match &l.shape {
            Shape::Solids(prisms) => prisms.iter().flat_map(|p| points(&p.solid.outer)).collect(),
            Shape::Faces { .. } => Vec::new(),
        })
        .collect();
    let lo = body
        .iter()
        .fold(Vec2::splat(f64::INFINITY), |m, p| m.min(*p));
    let hi = body
        .iter()
        .fold(Vec2::splat(f64::NEG_INFINITY), |m, p| m.max(*p));
    let mut mask = 0;
    for layer in &scene.layers {
        let (LayerKind::Soldermask { front: true }, Shape::Faces { faces, .. }) =
            (layer.kind, &layer.shape)
        else {
            continue;
        };
        for face in faces {
            for p in std::iter::once(&face.outer)
                .chain(&face.holes)
                .flat_map(points)
            {
                mask += 1;
                assert!(
                    p.x >= lo.x - 1e-6
                        && p.y >= lo.y - 1e-6
                        && p.x <= hi.x + 1e-6
                        && p.y <= hi.y + 1e-6,
                    "mask point {p:?} off the board {lo:?}..{hi:?}"
                );
            }
        }
    }
    assert!(mask > 0);
}

#[test]
fn dashed_strokes_follow_kicad_pattern() {
    use crate::board::LineStyle;
    use crate::faces::dashes;
    // KiCad's ISO 128-2 ratios: dashes of 11 widths, gaps of 4, dots of
    // a fifth, the line starting lit and the last dash clipped.
    let pattern = LineStyle::Dash.pattern(0.1, 12.0, 3.0);
    assert!((pattern[0] - 1.1).abs() < 1e-12 && (pattern[1] - 0.4).abs() < 1e-12);
    let dots = LineStyle::DashDotDot.pattern(0.1, 12.0, 3.0);
    assert_eq!(dots.len(), 6);
    assert!((dots[2] - 0.02).abs() < 1e-12);
    let near = |got: Vec<(f64, f64)>, want: &[(f64, f64)]| {
        assert_eq!(got.len(), want.len(), "{got:?}");
        for (g, w) in got.iter().zip(want) {
            assert!(
                (g.0 - w.0).abs() < 1e-9 && (g.1 - w.1).abs() < 1e-9,
                "{got:?}"
            );
        }
    };
    near(dashes(&pattern, 3.0), &[(0.0, 1.1), (1.5, 2.6)]);
    near(dashes(&pattern, 2.0), &[(0.0, 1.1), (1.5, 2.0)]);
    near(dashes(&[], 2.0), &[(0.0, 2.0)]);
    let text = parse(&format!(
        "{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        r#"(setup (pcbplotparams (dashed_line_dash_ratio 8) (dashed_line_gap_ratio 2)))
(gr_line (start 2 2) (end 12 2) (stroke (width 0.2) (type dash)) (layer "F.SilkS"))
(gr_line (start 2 4) (end 12 4) (stroke (width 0.2) (type solid)) (layer "F.SilkS"))
(gr_circle (center 20 10) (end 22 10) (stroke (width 0.2) (type dot)) (fill no) (layer "F.SilkS"))
(gr_circle (center 25 10) (end 25.1 10) (stroke (width 0.2) (type dash)) (fill no) (layer "F.SilkS"))
"#
    ));
    let board = Board::parse(text.as_bytes()).unwrap();
    assert!((board.dash_ratio - 8.0).abs() < 1e-12 && (board.gap_ratio - 2.0).abs() < 1e-12);
    assert_eq!(board.shapes[0].style, LineStyle::Dash);
    assert_eq!(board.shapes[1].style, LineStyle::Solid);
    assert_eq!(board.shapes[2].style, LineStyle::Dot);
    // A 10 mm line in 1.4 mm dashes and 0.6 mm gaps is five dashes; the
    // solid line is one face, the dotted circle twenty dots, and the
    // tiny dashed circle, shorter than a dash, one ring.
    let options = Options {
        silkscreen: true,
        soldermask: false,
        components: false,
        ..Options::default()
    };
    let (step, report) = export_text(&text, &options);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let (body, front) = silk_sections(&step);
    let faces = step[body..front].matches("ADVANCED_FACE(").count();
    assert_eq!(faces, 5 + 1 + 20 + 1);
}

#[test]
fn text_boxes_wrap_and_anchor_like_kicad() {
    use crate::board::{Knockout, ShapeKind};
    use crate::font::{TextStyle, line_extent};
    let style = TextStyle {
        size: Vec2::new(1.0, 1.0),
        thickness: 0.15,
        bold: false,
        italic: false,
        halign: -1,
        valign: -1,
        mirror: false,
        angle: 0.0,
        face: None,
    };
    // A word that would overflow the column starts a new line, and the
    // spaces before it go; trailing spaces go too, as KiCad drops them.
    let fits = line_extent("aa bb", style.size) + style.pen_width() + 1e-6;
    let wrap = |t: &str, c: f64, s: &TextStyle| crate::font::wrap(t, c, s, crate::font::measure);
    assert_eq!(wrap("aa bb cc", fits, &style), "aa bb\ncc");
    assert_eq!(wrap("aa  bb cc ", fits, &style), "aa\nbb cc");
    let wide = line_extent("aa  bb", style.size) + style.pen_width() + 1e-6;
    assert_eq!(wrap("aa  bb cc ", wide, &style), "aa  bb\ncc");
    assert_eq!(wrap("aa bb cc", 0.0, &style), "aa\nbb\ncc");
    // A markup run is one word, its trailing space counted with it.
    let marked = line_extent("aa ~{b c} ", style.size) + style.pen_width() + 1e-6;
    assert_eq!(wrap("aa ~{b c} dd", marked, &style), "aa ~{b c}\ndd");
    assert_eq!(wrap("aa ~{b c} dd", fits, &style), "aa\n~{b c}\ndd");
    assert_eq!(wrap("x\n\ny", 100.0, &style), "x\n\ny");
    // A trailing newline adds no line to a text.
    assert_eq!(
        crate::font::strokes("H\n", Vec2::ZERO, &style),
        crate::font::strokes("H", Vec2::ZERO, &style)
    );
    let text = parse(&format!(
        "{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        r#"(gr_text_box "ab cd" (start 2 2) (end 12 4) (margins 0.5 0.25 0.5 0.25) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15)) (justify left top)) (border yes) (stroke (width 0.2) (type solid)))
(gr_text_box "LT" (start 2 6) (end 12 8) (margins 0 0 0 0) (angle 90) (layer "B.SilkS") (effects (font (size 1 1) (thickness 0.15)) (justify top mirror)) (border no) (stroke (width 0.1) (type solid)))
(gr_text_box "LT" (start 2 12) (end 12 14) (margins 0.5 0.5 0.5 0.5) (layer "B.SilkS") (effects (font (size 1 1) (thickness 0.15)) (justify left top mirror)) (border no) (stroke (width 0.1) (type solid)) (knockout yes))
(footprint "Lib:Part" (layer "F.Cu") (at 20 10 90)
  (fp_text_box "ref" (start -3 -1) (end 3 1) (margins 0 0 0 0) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15)) (justify left top)) (border no) (stroke (width 0) (type solid))))
"#
    ));
    let board = Board::parse(text.as_bytes()).unwrap();
    assert_eq!(board.texts.len(), 4);
    // The text sits in the box grown by half its border, moved in by
    // the margins; the border is the box itself, stroked.
    let first = &board.texts[0];
    assert!(
        (first.at - Vec2::new(2.4, 2.15)).length() < 1e-9,
        "{:?}",
        first.at
    );
    assert!((first.column.unwrap() - 9.2).abs() < 1e-9);
    assert_eq!(first.knockout, Knockout::No);
    let border = &board.shapes[0];
    assert!((border.width - 0.2).abs() < 1e-12 && !border.filled);
    let ShapeKind::Poly { points, .. } = border.kind else {
        panic!("border is not a polygon");
    };
    let corners = &board.shape_points[points.0 as usize..points.1 as usize];
    assert_eq!(
        corners,
        &[
            Vec2::new(2.0, 2.0),
            Vec2::new(12.0, 2.0),
            Vec2::new(12.0, 4.0),
            Vec2::new(2.0, 4.0)
        ]
    );
    // At 90 degrees the text reads up the box: its top-left is the
    // box's bottom-left; the effects block centres what it leaves
    // unsaid, and mirroring anchors the text at the other end.
    let second = &board.texts[1];
    assert!(second.style.mirror && second.style.halign == 0 && second.style.valign == -1);
    assert!(
        (second.at - Vec2::new(1.95, 7.0)).length() < 1e-9,
        "{:?}",
        second.at
    );
    assert!((second.column.unwrap() - 2.1).abs() < 1e-9);
    assert_eq!(second.knockout, Knockout::No);
    assert!(matches!(board.texts[2].knockout, Knockout::Frame(_)));
    assert_eq!(board.shapes.len(), 1);
    // A footprint's text box turns with the footprint.
    let third = &board.texts[3];
    assert!((third.style.angle - 90.0).abs() < 1e-9);
    assert!(
        (third.at - Vec2::new(19.0, 13.0)).length() < 1e-9,
        "{:?}",
        third.at
    );
    let options = Options {
        silkscreen: true,
        soldermask: false,
        components: false,
        ..Options::default()
    };
    let (step, report) = export_text(&text, &options);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    // The back has the mirrored box's two glyphs and the knockout box
    // as one face with its two glyphs as holes.
    let (_, front) = silk_sections(&step);
    let back = step.rfind("PRODUCT('board_silkscreen'").unwrap();
    assert_eq!(step[front..back].matches("ADVANCED_FACE(").count(), 3);
    assert_eq!(step[front..back].matches("FACE_BOUND(").count(), 2);
}

#[test]
fn knockout_text_is_cut_from_its_hull() {
    let text = parse(&format!(
        "{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        r#"(gr_text "HI" (at 10 10 30) (layer "F.SilkS" knockout) (effects (font (size 2 2) (thickness 0.3))))
(gr_text "HI" (at 20 10 30) (layer "F.SilkS") (effects (font (size 2 2) (thickness 0.3))))
"#
    ));
    let board = Board::parse(text.as_bytes()).unwrap();
    assert_eq!(board.texts[0].knockout, crate::board::Knockout::Hull);
    assert_eq!(board.texts[1].knockout, crate::board::Knockout::No);
    let options = Options {
        silkscreen: true,
        soldermask: false,
        components: false,
        ..Options::default()
    };
    let (step, report) = export_text(&text, &options);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    // The plain text is two glyph faces; the knockout is one face with
    // the two glyphs as holes.
    let (body, front) = silk_sections(&step);
    assert_eq!(step[body..front].matches("ADVANCED_FACE(").count(), 3);
    assert_eq!(step[body..front].matches("FACE_BOUND(").count(), 2);
}

/// Where the front silkscreen's geometry lies in an export: after the
/// board body's product and before the silkscreen's own.
fn silk_sections(step: &str) -> (usize, usize) {
    let body = step.find("PRODUCT('board_PCB'").unwrap();
    let front = step.find("PRODUCT('board_silkscreen'").unwrap();
    (body, front)
}

#[test]
fn thick_arc_strokes_reach_past_their_centre() {
    use crate::copper::{resolution, stroke_contour};
    use pcb_ir::geom::{ContourSet, FillRule};
    // A dot drawn as two semicircles of radius 0.05 with a 0.1 pen, as
    // footprint polarity marks are, is a disc of radius 0.1.
    let (a, b) = (Vec2::new(0.0, -0.05), Vec2::new(0.0, 0.05));
    let halves = [
        stroke_contour(a, Vec2::new(0.05, 0.0), b, 0.1).unwrap(),
        stroke_contour(b, Vec2::new(-0.05, 0.0), a, 0.1).unwrap(),
    ];
    let disc = ContourSet::from_contours(&halves, FillRule::NonZero, resolution()).unwrap();
    let out = disc.to_contours();
    assert_eq!(out.len(), 1);
    let bbox = out[0].bbox;
    assert!((bbox.max.x - bbox.min.x - 0.2).abs() < 1e-3, "{bbox:?}");
    assert!((bbox.max.y - bbox.min.y - 0.2).abs() < 1e-3, "{bbox:?}");
    // One half alone reaches the outer arc on its side and only as far
    // as its end caps on the other.
    let half = ContourSet::from_contours(&halves[..1], FillRule::NonZero, resolution()).unwrap();
    let bbox = half.to_contours()[0].bbox;
    assert!(
        (bbox.max.x - 0.1).abs() < 1e-3 && (bbox.min.x + 0.05).abs() < 1e-3,
        "{bbox:?}"
    );
}

#[test]
fn stroked_arcs_cover_their_pen_sweep_whatever_the_arc() {
    use crate::copper::{resolution, stroke_contour};
    use pcb_ir::geom::{ContourSet, FillRule, Point};
    // Every point within the pen of the arc is inside the outline and
    // nothing else is, for thick and thin pens, minor and major arcs,
    // in both senses.
    let cases: [(f64, f64, f64, f64); 7] = [
        (1.0, 45.0, 315.0, 4.0),
        (1.0, 315.0, 45.0, 4.0),
        (1.0, 0.0, 90.0, 4.0),
        (1.0, 90.0, 0.0, 4.0),
        (1.0, 0.0, 180.0, 2.0),
        (1.0, 45.0, 315.0, 0.5),
        (1.0, 0.0, 60.0, 0.5),
    ];
    for (radius, from_deg, to_deg, width) in cases {
        let (from, to) = (from_deg.to_radians(), to_deg.to_radians());
        let sweep = (to - from).rem_euclid(std::f64::consts::TAU);
        let at = |t: f64| Vec2::from_angle(from + t) * radius;
        let (a, mid, b) = (at(0.0), at(sweep / 2.0), at(sweep));
        let contour = stroke_contour(a, mid, b, width).unwrap();
        let region =
            ContourSet::from_contours(&[contour], FillRule::NonZero, resolution()).unwrap();
        let r = width / 2.0;
        let mut wrong = Vec::new();
        for i in -30..=30 {
            for j in -30..=30 {
                let p = Vec2::new(i as f64 * 0.1, j as f64 * 0.1);
                let angle = (p.y.atan2(p.x) - from).rem_euclid(std::f64::consts::TAU);
                let nearest = if angle <= sweep {
                    (p.length() - radius).abs()
                } else {
                    p.distance(a).min(p.distance(b))
                };
                if (nearest - r).abs() < 0.02 {
                    continue;
                }
                let inside = region.contains_point(Point::new(p.x, p.y));
                if inside != (nearest < r) {
                    wrong.push(p);
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{radius} {from_deg}..{to_deg} w{width}: {wrong:?}"
        );
    }
}

#[test]
fn outline_fonts_shape_and_lay_out_like_kicad() {
    use crate::font::TextStyle;
    use crate::outline_font::Fonts;
    let style = TextStyle {
        size: Vec2::new(1.0, 1.0),
        thickness: 0.15,
        bold: false,
        italic: false,
        halign: -1,
        valign: -1,
        mirror: false,
        angle: 0.0,
        face: Some("Arial".into()),
    };
    let text = parse(&format!(
        "{}{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        embed_as(
            "Bold.ttf",
            "font",
            include_bytes!("../fonts/LiberationSans-Bold.ttf")
        ),
        r#"(gr_text "o" (at 5 5) (layer "F.SilkS") (effects (font (face "Arial") (size 1 1) (thickness 0.15))))
(gr_text "o" (at 15 5) (layer "F.SilkS" knockout) (effects (font (face "Arial Black") (size 1 1) (thickness 0.15))))
"#
    ));
    let board = Board::parse(text.as_bytes()).unwrap();
    assert_eq!(board.texts[0].style.face.as_deref(), Some("Arial"));
    let mut warnings = Vec::new();
    let fonts = Fonts::load(&board, &mut warnings);
    assert!(warnings.is_empty(), "{warnings:?}");
    // An 'o' is an outer ring and a hole; the em is 1.4 times the size,
    // so the x-height glyph stands about 0.75 mm tall on the baseline.
    let regular = fonts.resolve("Arial", false, false);
    let (rings, strokes) = regular.glyphs("o", Vec2::ZERO, &style);
    assert_eq!(rings.len(), 2);
    assert!(strokes.is_empty());
    let (lo, hi) = rings.iter().flatten().fold(
        (Vec2::splat(f64::INFINITY), Vec2::splat(f64::NEG_INFINITY)),
        |(lo, hi), p| (lo.min(*p), hi.max(*p)),
    );
    assert!((hi.y - lo.y - 0.76).abs() < 0.05, "{lo:?} {hi:?}");
    assert!(
        (hi.y - 1.0).abs() < 0.05,
        "baseline at the anchor plus size: {hi:?}"
    );
    // Advances shape with kerning: "AV" is narrower than "A" plus "V".
    let a = regular.advance("A", style.size, 0);
    let v = regular.advance("V", style.size, 0);
    assert!(regular.advance("AV", style.size, 0) < a + v - 0.01);
    // A face name that says black is bold, and the embedded bold font
    // answers to its family name; a synthetic italic leans right.
    let bold = fonts.resolve("Liberation Sans", true, false);
    let (bold_rings, _) = bold.glyphs("l", Vec2::ZERO, &style);
    let (thin_rings, _) = regular.glyphs("l", Vec2::ZERO, &style);
    let width = |rings: &[Vec<Vec2>]| {
        let xs = rings.iter().flatten().map(|p| p.x);
        xs.clone().fold(f64::NEG_INFINITY, f64::max) - xs.fold(f64::INFINITY, f64::min)
    };
    assert!(width(&bold_rings) > width(&thin_rings) * 1.2);
    let italic = fonts.resolve("Liberation Sans", false, true);
    let (lean, _) = italic.glyphs("l", Vec2::ZERO, &style);
    let top = lean
        .iter()
        .flatten()
        .min_by(|a, b| a.y.total_cmp(&b.y))
        .unwrap();
    let bottom = lean
        .iter()
        .flatten()
        .max_by(|a, b| a.y.total_cmp(&b.y))
        .unwrap();
    assert!(top.x > bottom.x + 0.1, "{top:?} {bottom:?}");
    // Wrapping measures with the outline font's advances, a superscript
    // at the outline font's own smaller size.
    let measure = |s: &str, size: Vec2, script: i8| regular.advance(s, size, script);
    let wide = measure("aa bb", style.size, 0) + style.pen_width() + 1e-6;
    assert_eq!(
        crate::font::wrap("aa bb cc", wide, &style, measure),
        "aa bb\ncc"
    );
    let space = measure(" ", style.size, 0);
    let exact = measure("A", style.size, 0)
        + measure("BC", style.size, 1)
        + 2.0 * space
        + measure("D", style.size, 0)
        + style.pen_width()
        + 1e-6;
    assert_eq!(
        crate::font::wrap("A^{BC} D", exact, &style, measure),
        "A^{BC} D"
    );
    assert_eq!(
        crate::font::wrap("A^{BC} D", exact - 0.01, &style, measure),
        "A^{BC}\nD"
    );
    // Exported, the plain 'o' is one face with a hole and the knockout
    // 'o' a hull with the ring cut out, so a face with a hole plus the
    // counter as its own face.
    let options = Options {
        silkscreen: true,
        soldermask: false,
        components: false,
        ..Options::default()
    };
    let (step, report) = export_text(&text, &options);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let (body, front) = silk_sections(&step);
    assert_eq!(step[body..front].matches("ADVANCED_FACE(").count(), 3);
    assert_eq!(step[body..front].matches("FACE_BOUND(").count(), 2);
}

#[test]
fn embedded_font_names_are_what_faces_resolve_against() {
    let text = parse(&format!(
        "{}{}",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        embed_as(
            "Bold.ttf",
            "font",
            include_bytes!("../fonts/LiberationSans-Bold.ttf")
        )
    ));
    let names = crate::embedded_font_names(text.as_bytes()).unwrap();
    assert!(names.contains(&"liberation sans".to_string()), "{names:?}");
    assert!(
        names.contains(&"liberation sans bold".to_string()),
        "{names:?}"
    );
    assert!(
        crate::embedded_font_names(parse("").as_bytes())
            .unwrap()
            .is_empty()
    );
}

/// The image's region of `kind` on the stackup layer named `layer`, for
/// `net` when it is copper.
fn image_region<'a>(
    image: &'a crate::BoardImage,
    layer: &str,
    kind: crate::ImageKind,
    net: &str,
) -> &'a pcb_ir::geom::ContourSet {
    let found: Vec<_> = image
        .layers
        .iter()
        .filter(|l| {
            image.stackup[l.layer].name == layer
                && l.kind == kind
                && image.nets[l.net as usize] == net
        })
        .collect();
    assert_eq!(found.len(), 1, "{kind:?} on {layer} net {net:?}");
    &found[0].region
}

#[test]
fn image_unions_overlapping_pads_whatever_their_winding() {
    use crate::ImageKind::{Copper, MaskOpening};
    // A 4.8 mm through-hole pad and a custom pad whose 3 mm square covers
    // one quadrant of it, as a mounting hole with a corner pad has. The
    // square is listed in each winding, so one of them runs against the
    // round pad: under a plain non-zero union the overlap cancels.
    let footprint = |at: &str, square: &str| {
        format!(
            r#"(footprint "Lib:MH" (layer "F.Cu") (at {at}) (property "Reference" "MH1")
  (pad "1" thru_hole circle (at 0 0) (size 4.8 4.8) (drill 2.9) (layers "*.Cu" "*.Mask") (net "GND"))
  (pad "1" smd custom (at 0 0) (size 0.000001 0.000001) (layers "F.Cu" "F.Mask") (net "GND")
    (options (clearance outline) (anchor circle))
    (primitives (gr_poly (pts {square}) (width 0) (fill yes)))))
"#
        )
    };
    let body = format!(
        "{}{}{}(segment (start 28 15) (end 32 15) (width 0.5) (layer \"F.Cu\") (net \"VCC\"))\n",
        rect_outline(0.0, 0.0, 30.0, 20.0),
        footprint("8 10", "(xy 0 0) (xy 3 0) (xy 3 3) (xy 0 3)"),
        footprint("20 10", "(xy 0 0) (xy 0 3) (xy 3 3) (xy 3 0)"),
    );
    let text = parse(&body);
    let board = Board::parse(text.as_bytes()).unwrap();
    let image = crate::board_image(&board, &crate::ImageOptions::default()).unwrap();
    assert!(image.warnings.is_empty(), "{:?}", image.warnings);

    let r = 2.4;
    let pads = PI * r * r * 0.75 + 9.0;
    let drill = PI * 1.45 * 1.45;
    // Each footprint's copper is its two pads less the drill: one outer
    // and the drill as its only hole.
    let copper = image_region(&image, "F.Cu", Copper, "GND");
    assert!(
        (copper.area() - 2.0 * (pads - drill)).abs() < 0.05,
        "{}",
        copper.area()
    );
    assert_eq!(copper.ring_count(), 4);
    let mask = image_region(&image, "F.Mask", MaskOpening, "");
    assert!((mask.area() - 2.0 * pads).abs() < 0.05, "{}", mask.area());
    assert_eq!(mask.ring_count(), 2);
    // Another net's copper is a region of its own, cut at the board edge.
    let vcc = image_region(&image, "F.Cu", Copper, "VCC");
    assert!((vcc.area() - (2.0 * 0.5 + PI * 0.25 * 0.25 / 2.0)).abs() < 0.01);
}

#[test]
fn image_cuts_copper_to_the_board_only_where_it_leaves_it() {
    use crate::ImageKind::Copper;
    // A 30 x 20 mm board with a 4 x 4 mm cutout. "A" fills over the
    // cutout, "B" runs off the right edge, "C" frames the cutout with a
    // 0.5 mm clearance, as a zone fill does, and "D" has an island off
    // the board.
    let fill = |net: &str, x0: f64, y0: f64, x1: f64, y1: f64| {
        format!(
            "(zone (net \"{net}\") (layers \"F.Cu\") (filled_polygon (layer \"F.Cu\") \
             (pts (xy {x0} {y0}) (xy {x1} {y0}) (xy {x1} {y1}) (xy {x0} {y1}))))\n"
        )
    };
    let body = [
        rect_outline(0.0, 0.0, 30.0, 20.0),
        rect_outline(10.0, 8.0, 14.0, 12.0),
        fill("A", 8.0, 6.0, 16.0, 14.0),
        fill("B", 26.0, 2.0, 34.0, 4.0),
        fill("C", 9.0, 7.0, 15.0, 7.5),
        fill("C", 9.0, 12.5, 15.0, 13.0),
        fill("C", 9.0, 7.0, 9.5, 13.0),
        fill("C", 14.5, 7.0, 15.0, 13.0),
        fill("D", 2.0, 16.0, 4.0, 18.0),
        fill("D", 32.0, 16.0, 34.0, 18.0),
    ]
    .concat();
    let text = parse(&body);
    let board = Board::parse(text.as_bytes()).unwrap();
    let image = crate::board_image(&board, &crate::ImageOptions::default()).unwrap();
    assert!(image.warnings.is_empty(), "{:?}", image.warnings);
    for (net, area) in [
        ("A", 64.0 - 16.0),
        ("B", 8.0),
        ("C", 36.0 - 25.0),
        ("D", 4.0),
    ] {
        let copper = image_region(&image, "F.Cu", Copper, net).area();
        assert!((copper - area).abs() < 1e-6, "{net}: {copper}");
    }
}

#[test]
fn image_takes_padstack_shapes_per_layer() {
    use crate::ImageKind::{Copper, MaskOpening};
    use pcb_ir::dialects::nc;
    let body = format!(
        r#"{}(footprint "Lib:MH" (layer "F.Cu") (at 10 10) (property "Reference" "MH1")
  (pad "1" thru_hole circle (at 0 0) (size 4.8 4.8) (drill 2.9) (layers "*.Cu" "*.Mask") (remove_unused_layers no) (net "GND")
    (padstack (mode front_inner_back)
      (layer "Inner" (shape circle) (size 3.31 3.31) (zone_connect -1))
      (layer "B.Cu" (shape circle) (size 4 4) (zone_connect -1)))))
"#,
        rect_outline(0.0, 0.0, 30.0, 20.0)
    );
    let text = parse(&body);
    let board = Board::parse(text.as_bytes()).unwrap();
    let options = crate::ImageOptions {
        inner_copper: true,
        ..Default::default()
    };
    let image = crate::board_image(&board, &options).unwrap();
    assert!(image.warnings.is_empty(), "{:?}", image.warnings);
    let names: Vec<&str> = image.stackup.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "B.SilkS", "B.Paste", "B.Mask", "B.Cu", "Body", "In2.Cu", "In1.Cu", "F.Cu", "F.Mask",
            "F.Paste", "F.SilkS"
        ]
    );
    assert!(image.stackup.windows(2).all(|w| w[0].z0 <= w[1].z0));

    let ring = |d: f64| PI * (d * d - 2.9 * 2.9) / 4.0;
    for (layer, diameter) in [
        ("F.Cu", 4.8),
        ("In1.Cu", 3.31),
        ("In2.Cu", 3.31),
        ("B.Cu", 4.0),
    ] {
        let copper = image_region(&image, layer, Copper, "GND");
        assert!(
            (copper.area() - ring(diameter)).abs() < 0.02,
            "{layer}: {}",
            copper.area()
        );
    }
    // Each side's mask opens over that side's shape.
    for (layer, diameter) in [("F.Mask", 4.8), ("B.Mask", 4.0)] {
        let mask = image_region(&image, layer, MaskOpening, "");
        assert!(
            (mask.area() - PI * diameter * diameter / 4.0).abs() < 0.02,
            "{layer}"
        );
    }
    // One drill, plated, through the board, at the pad in y-up millimetres.
    let [drill] = &image.drills.objects[..] else {
        panic!("{:?}", image.drills.objects);
    };
    assert_eq!(
        drill.geometry,
        nc::Geometry::Drill {
            at: pcb_ir::geom::Point { x: 10.0, y: -10.0 },
            diameter: 2.9
        }
    );
    assert_eq!(drill.plating, nc::Plating::Plated);
    assert_eq!(drill.span, nc::DrillSpan::ThroughBoard);
    let name = |s: Option<pcb_intern::Symbol>| s.map(|s| image.names.resolve(s));
    assert_eq!(name(drill.net), Some("GND"));
    assert_eq!(name(drill.component), Some("MH1"));
    assert_eq!(name(drill.pin), Some("1"));
}

/// The area of the image's regions of `kind` on the stackup layer named
/// `layer` for `net`; zero when there are none.
fn image_area(image: &crate::BoardImage, layer: &str, kind: crate::ImageKind, net: &str) -> f64 {
    image
        .layers
        .iter()
        .filter(|l| {
            image.stackup[l.layer].name == layer
                && l.kind == kind
                && image.nets[l.net as usize] == net
        })
        .map(|l| l.region.area())
        .sum()
}

#[test]
fn image_paste_takes_graphics_on_the_paste_layers() {
    use crate::ImageKind::Paste;
    // A 1 x 2 mm pad with paste, a 2 x 3 mm window drawn beside it, and
    // a triangle drawn on the back paste.
    let body = format!(
        r#"{}(footprint "Lib:QFN" (layer "F.Cu") (at 10 10) (property "Reference" "U1")
  (fp_rect (start 2 -1.5) (end 4 1.5) (stroke (width 0) (type solid)) (fill yes) (layer "F.Paste"))
  (pad "1" smd rect (at 0 0) (size 1 2) (layers "F.Cu" "F.Paste" "F.Mask")))
(gr_poly (pts (xy 5 15) (xy 9 15) (xy 5 18)) (stroke (width 0) (type solid)) (fill yes) (layer "B.Paste"))
"#,
        rect_outline(0.0, 0.0, 30.0, 20.0)
    );
    let text = parse(&body);
    let board = Board::parse(text.as_bytes()).unwrap();
    let image = crate::board_image(&board, &crate::ImageOptions::default()).unwrap();
    assert!(image.warnings.is_empty(), "{:?}", image.warnings);
    let front = image_area(&image, "F.Paste", Paste, "");
    assert!((front - 8.0).abs() < 1e-6, "{front}");
    let back = image_area(&image, "B.Paste", Paste, "");
    assert!((back - 6.0).abs() < 1e-6, "{back}");
}

#[test]
fn image_can_leave_out_all_paste_of_dnp_footprints() {
    use crate::ImageKind::Paste;
    // DNP U1 has a 1 x 1 mm pad, a 2 x 2 mm window and a text on the
    // paste; U2 after it is fitted and has a 1 x 3 mm window.
    let body = format!(
        r#"{}(footprint "Lib:A" (layer "F.Cu") (at 5 5) (property "Reference" "U1") (attr smd dnp)
  (fp_rect (start 2 -1) (end 4 1) (stroke (width 0) (type solid)) (fill yes) (layer "F.Paste"))
  (fp_text user "PASTE" (at 0 3) (layer "F.Paste") (effects (font (size 1 1) (thickness 0.15))))
  (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Paste" "F.Mask")))
(footprint "Lib:B" (layer "F.Cu") (at 20 10) (property "Reference" "U2")
  (fp_rect (start 0 0) (end 1 3) (stroke (width 0) (type solid)) (fill yes) (layer "F.Paste")))
"#,
        rect_outline(0.0, 0.0, 30.0, 20.0)
    );
    let text = parse(&body);
    let board = Board::parse(text.as_bytes()).unwrap();
    let front = |include_dnp_paste| {
        let options = crate::ImageOptions {
            include_dnp_paste,
            ..Default::default()
        };
        let image = crate::board_image(&board, &options).unwrap();
        assert!(image.warnings.is_empty(), "{:?}", image.warnings);
        image_area(&image, "F.Paste", Paste, "")
    };
    let all = front(true);
    assert!(all > 8.0 + 0.1, "{all}");
    let fitted = front(false);
    assert!((fitted - 3.0).abs() < 1e-6, "{fitted}");
}

#[test]
fn image_flashes_vias_as_kicad_does() {
    use crate::ImageKind::Copper;
    // Nothing connects to these vias but a track on In2.Cu ending at the
    // last one. Each is on a net named for its mode.
    let body = format!(
        r#"{}(via (at 5 5) (size 1 1) (drill 0.5) (layers "F.Cu" "B.Cu") (remove_unused_layers yes) (keep_end_layers no) (net "REMOVE_ALL"))
(via (at 10 5) (size 1 1) (drill 0.5) (layers "F.Cu" "B.Cu") (remove_unused_layers yes) (keep_end_layers yes) (net "KEEP_ENDS"))
(via (at 15 5) (size 1 1) (drill 0.5) (layers "F.Cu" "In1.Cu") (remove_unused_layers yes) (keep_end_layers yes) (net "BLIND"))
(via (at 25 15) (size 1 1) (drill 0.5) (layers "F.Cu" "B.Cu") (start_end_only yes) (net "ENDS_ONLY"))
(segment (start 25 15) (end 26 15) (width 0.1) (layer "In2.Cu") (net "ENDS_ONLY"))
"#,
        rect_outline(0.0, 0.0, 30.0, 20.0)
    );
    let text = parse(&body);
    let board = Board::parse(text.as_bytes()).unwrap();
    let options = crate::ImageOptions {
        inner_copper: true,
        ..Default::default()
    };
    let image = crate::board_image(&board, &options).unwrap();
    assert!(image.warnings.is_empty(), "{:?}", image.warnings);
    // Layers with a ring; the short track alone is far less copper.
    let ring = PI * (0.5f64.powi(2) - 0.25f64.powi(2));
    let flashed = |net: &str| -> Vec<&str> {
        ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]
            .into_iter()
            .filter(|layer| image_area(&image, layer, Copper, net) > ring * 0.9)
            .collect()
    };
    assert_eq!(flashed("REMOVE_ALL"), Vec::<&str>::new());
    assert_eq!(flashed("KEEP_ENDS"), ["F.Cu", "B.Cu"]);
    assert_eq!(flashed("BLIND"), ["F.Cu", "In1.Cu"]);
    assert_eq!(flashed("ENDS_ONLY"), ["F.Cu", "B.Cu"]);
}

#[test]
fn image_resolves_numbered_nets_by_their_declarations() {
    use crate::ImageKind::Copper;
    // A board before KiCad 10: items give net numbers, declared at the
    // top. The second pad's name disagrees with its number and the last
    // segment's number is never declared, so KiCad puts both on no net.
    // A net may be named `0`; only the number 0 is no net.
    let body = format!(
        r#"(net 0 "")
(net 1 "GND")
(net 2 "VCC")
(net 3 "0")
{}(footprint "Lib:R" (layer "F.Cu") (at 5 10) (property "Reference" "R1")
  (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu") (net 1 "GND"))
  (pad "2" smd rect (at 3 0) (size 1 1) (layers "F.Cu") (net 2 "GND")))
(segment (start 5 10) (end 5 15) (width 0.5) (layer "F.Cu") (net 1))
(via (at 5 15) (size 1 1) (drill 0.5) (layers "F.Cu" "B.Cu") (net 1))
(segment (start 20 2) (end 25 2) (width 0.5) (layer "F.Cu") (net 9))
(segment (start 20 18) (end 25 18) (width 0.5) (layer "F.Cu") (net 3))
(zone (net 2) (net_name "VCC") (layer "B.Cu")
  (filled_polygon (layer "B.Cu") (pts (xy 10 10) (xy 14 10) (xy 14 12) (xy 10 12))))
"#,
        rect_outline(0.0, 0.0, 30.0, 20.0)
    );
    let text = parse(&body);
    let board = Board::parse(text.as_bytes()).unwrap();
    let image = crate::board_image(&board, &crate::ImageOptions::default()).unwrap();
    assert!(image.warnings.is_empty(), "{:?}", image.warnings);
    let mut nets = image.nets.clone();
    nets.sort();
    assert_eq!(nets, ["", "0", "GND", "VCC"]);
    // The pad, the segment and the via are one net, so one region.
    let gnd = image_region(&image, "F.Cu", Copper, "GND");
    assert_eq!(gnd.ring_count(), 2, "the via's drill is the only hole");
    assert!((image_area(&image, "B.Cu", Copper, "VCC") - 8.0).abs() < 1e-6);
    let unconnected = image_area(&image, "F.Cu", Copper, "");
    assert!(
        (unconnected - (1.0 + 2.5 + PI * 0.0625)).abs() < 0.01,
        "{unconnected}"
    );
}

#[test]
fn image_keeps_a_kicad_10_net_named_0() {
    use crate::ImageKind::Copper;
    // KiCad 10 writes net names, always quoted, and declares no numbers:
    // `(net "0")` is the net named 0, for a pad as for a segment.
    let text = format!(
        r#"(kicad_pcb (version 20260206) (generator "pcbnew")
  (general (thickness 1.6))
  (layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
{}(footprint "Lib:R" (layer "F.Cu") (at 5 5) (property "Reference" "R1")
  (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu") (net "0")))
(segment (start 5 5) (end 10 5) (width 0.5) (layer "F.Cu") (net "0"))
(segment (start 5 15) (end 10 15) (width 0.5) (layer "F.Cu") (net "GND")))
"#,
        rect_outline(0.0, 0.0, 20.0, 20.0)
    );
    let board = Board::parse(text.as_bytes()).unwrap();
    let image = crate::board_image(&board, &crate::ImageOptions::default()).unwrap();
    let mut nets = image.nets.clone();
    nets.sort();
    assert_eq!(nets, ["", "0", "GND"]);
    // The pad and the segment touch, so they are one region.
    assert_eq!(image_region(&image, "F.Cu", Copper, "0").ring_count(), 1);
    assert_eq!(image_area(&image, "F.Cu", Copper, ""), 0.0);
}

#[test]
fn synthesized_outline_holds_zone_fills() {
    use crate::ImageKind::Copper;
    // No Edge.Cuts: a 6 x 6 mm fill and a short track beside it. The
    // board also declares F.Cu alone, and no nets, so `(net 0)` is no net.
    let text = r#"(kicad_pcb (version 20241229) (generator "pcbnew")
  (general (thickness 1.6))
  (layers (0 "F.Cu" signal))
  (segment (start 2 3) (end 3 3) (width 0.25) (layer "F.Cu") (net "SIG"))
  (segment (start 2 4) (end 3 4) (width 0.25) (layer "F.Cu") (net 0))
  (zone (net "GND") (layer "F.Cu")
    (filled_polygon (layer "F.Cu") (pts (xy 0 0) (xy 6 0) (xy 6 -6) (xy 0 -6)))))
"#;
    let board = Board::parse(text.as_bytes()).unwrap();
    let options = crate::ImageOptions {
        outline: crate::OutlinePolicy::Synthesize,
        ..Default::default()
    };
    let image = crate::board_image(&board, &options).unwrap();
    let fill = image_area(&image, "F.Cu", Copper, "GND");
    assert!((fill - 36.0).abs() < 1e-6, "{fill}");
    let mut nets = image.nets.clone();
    nets.sort();
    assert_eq!(nets, ["", "GND", "SIG"]);
    let copper: Vec<&str> = image
        .stackup
        .iter()
        .filter(|l| l.role == crate::LayerRole::Copper)
        .map(|l| l.name.as_str())
        .collect();
    assert_eq!(copper, ["B.Cu", "F.Cu"]);
}

#[test]
fn synthesized_outline_holds_drawn_text() {
    use crate::ImageKind::Silkscreen;
    // No Edge.Cuts: a short track, and a centred label far wider than
    // anything else on the board. Its silkscreen comes out whole, as it
    // does inside an outline that clears it.
    let items = r#"(segment (start 0 0) (end 1 0) (width 0.25) (layer "F.Cu") (net "SIG"))
(gr_text "A VERY LONG SILKSCREEN LABEL THAT EXTENDS FAR" (at 0 5) (layer "F.SilkS")
  (effects (font (size 1.5 1.5) (thickness 0.3))))
"#;
    let silk = |body: &str, outline| {
        let text = parse(body);
        let board = Board::parse(text.as_bytes()).unwrap();
        let options = crate::ImageOptions {
            outline,
            ..Default::default()
        };
        let image = crate::board_image(&board, &options).unwrap();
        let region = image_region(&image, "F.SilkS", Silkscreen, "");
        (region.bbox(), region.area())
    };
    let (bbox, area) = silk(items, crate::OutlinePolicy::Synthesize);
    let (whole_bbox, whole_area) = silk(
        &format!("{}{items}", rect_outline(-100.0, -100.0, 100.0, 100.0)),
        crate::OutlinePolicy::Strict,
    );
    assert!(whole_bbox.width() > 40.0, "{whole_bbox:?}");
    assert!((area - whole_area).abs() < 1e-6, "{area} != {whole_area}");
    assert!((bbox.min.x - whole_bbox.min.x).abs() < 1e-6, "{bbox:?}");
    assert!((bbox.max.x - whole_bbox.max.x).abs() < 1e-6, "{bbox:?}");
}

#[test]
fn drawn_curves_are_stroked_open() {
    use crate::ImageKind::Silkscreen;
    // A U-shaped curve whose ends lie 4 mm apart: no stroke joins them.
    let text = parse(&format!(
        r#"{}(gr_curve (pts (xy 0 0) (xy 0 -4) (xy 4 -4) (xy 4 0)) (stroke (width 0.2) (type solid)) (layer "F.SilkS"))
"#,
        rect_outline(-10.0, -10.0, 10.0, 10.0)
    ));
    let board = Board::parse(text.as_bytes()).unwrap();
    let image = crate::board_image(&board, &crate::ImageOptions::default()).unwrap();
    let area = image_region(&image, "F.SilkS", Silkscreen, "").area();
    let point = |t: f64| {
        let u = 1.0 - t;
        let (x, y) = (
            3.0 * u * t * t * 4.0 + t * t * t * 4.0,
            -(3.0 * u * u * t + 3.0 * u * t * t) * 4.0,
        );
        Vec2::new(x, y)
    };
    let length: f64 = (0..1000)
        .map(|i| point(i as f64 / 1000.0).distance(point((i + 1) as f64 / 1000.0)))
        .sum();
    let expected = length * 0.2 + PI * 0.1 * 0.1;
    assert!((area - expected).abs() < 0.02, "{area} != {expected}");
}

#[test]
fn footprint_files_parse_as_a_board_at_the_origin() {
    use crate::ImageKind::Copper;
    use pcb_ir::dialects::nc;
    // A `.kicad_mod` as KiCad 10 writes it, with an L-shaped custom pad,
    // a through-hole pad and an embedded model. Its `(at)` is ignored:
    // the footprint sits at the origin.
    let text = format!(
        r#"(footprint "Test_Footprint"
	(version 20260206)
	(generator "pcbnew")
	(generator_version "10.0")
	(layer "F.Cu")
	(at 10 5)
	(property "Reference" "REF**" (at 0 -2 0) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
	(attr through_hole)
	(pad "1" smd custom (at -3 0) (size 0.5 0.5) (layers "F.Cu" "F.Mask")
		(options (clearance outline) (anchor rect))
		(primitives (gr_poly (pts (xy -1 -1) (xy 1 -1) (xy 1 0) (xy 0 0) (xy 0 1) (xy -1 1)) (width 0) (fill yes))))
	(pad "2" thru_hole circle (at 2 0) (size 1.6 1.6) (drill 0.8) (layers "*.Cu" "*.Mask"))
	{}
	(model "kicad-embed://cube.step" (offset (xyz 0 0 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
)
"#,
        embed("cube.step", &donor_step())
    );
    let board = Board::parse(text.as_bytes()).unwrap();
    let options = crate::ImageOptions {
        outline: crate::OutlinePolicy::Synthesize,
        ..Default::default()
    };
    let image = crate::board_image(&board, &options).unwrap();
    // A footprint has no Edge.Cuts; the body is drawn around its items.
    let synthesized = ["board outline: board has no Edge.Cuts outline; \
        the board body is synthesized from the items on the board"];
    assert_eq!(image.warnings, synthesized);
    let copper: Vec<&str> = image
        .stackup
        .iter()
        .filter(|l| l.role == crate::LayerRole::Copper)
        .map(|l| l.name.as_str())
        .collect();
    assert_eq!(copper, ["B.Cu", "F.Cu"]);
    let body = image.stackup.iter().find(|l| l.name == "Body").unwrap();
    assert!((body.z1 - body.z0 - 1.6).abs() < 0.1, "{body:?}");

    // The L and the anchor's corner outside it; the ring on both sides.
    let ring = PI * (0.8 * 0.8 - 0.4 * 0.4);
    let front = image_area(&image, "F.Cu", Copper, "");
    assert!((front - (3.0625 + ring)).abs() < 0.01, "{front}");
    let back = image_area(&image, "B.Cu", Copper, "");
    assert!((back - ring).abs() < 0.01, "{back}");
    let [drill] = &image.drills.objects[..] else {
        panic!("{:?}", image.drills.objects);
    };
    assert_eq!(
        drill.geometry,
        nc::Geometry::Drill {
            at: pcb_ir::geom::Point { x: 2.0, y: 0.0 },
            diameter: 0.8
        }
    );

    // The embedded model is found and placed.
    let mut report = crate::Report::default();
    let options = Options {
        outline: crate::OutlinePolicy::Synthesize,
        ..bare()
    };
    export(&board, &options, &mut Vec::new(), &mut report).unwrap();
    assert_eq!(report.warnings, synthesized);
    let status: Vec<_> = report.coverage.models.iter().map(|m| m.status).collect();
    assert_eq!(status, [crate::Status::Rendered]);
}

/// The front silkscreen of a 30 x 20 board with `drawn` on it.
fn front_silk(drawn: &str) -> String {
    let board = format!("{}{drawn}", rect_outline(0.0, 0.0, 30.0, 20.0));
    let options = Options {
        soldermask: false,
        components: false,
        ..Options::default()
    };
    let (text, report) = export_text(&parse(&board), &options);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let (body, front) = silk_sections(&text);
    text[body..front].to_string()
}

fn silk_line(from: &str, to: &str) -> String {
    format!(
        r#"(gr_line (start {from}) (end {to}) (stroke (width 0.15) (type solid)) (layer "F.SilkS"))"#
    )
}

#[test]
fn silk_strokes_share_one_arc_at_a_joint() {
    // Each stroke flattens the round joint from its own end, so their
    // union follows it in uneven steps of a few microns. It is still
    // one arc about the joint: with the two end caps and four sides,
    // seven edges.
    let silk = front_silk(&format!(
        "{}{}",
        silk_line("10 10", "15 10"),
        silk_line("15 10", "17 14")
    ));
    assert_eq!(count(&silk, "LINE"), 4, "{silk}");
    assert_eq!(count(&silk, "CIRCLE"), 3, "{silk}");
    assert_eq!(silk.matches(",0.075);").count(), 3, "{silk}");
    for centre in ["10.0,-10.0", "15.0,-10.0", "17.0,-14.0"] {
        assert!(
            silk.contains(&format!("CARTESIAN_POINT('',({centre},")),
            "{centre}: {silk}"
        );
    }
}

#[test]
fn shallow_joints_are_mitered_within_kicads_maximum_error() {
    use crate::geom::KICAD_MAX_ERROR;
    use crate::rings::miter_joints;
    // A loop rounding one corner with an arc of a 0.075 mm pen's radius,
    // tangent to the lines either side, that bows `bow` short of the
    // lines' corner at (r / cos h, 0).
    let r = 0.075;
    let corner = |bow: f64| {
        let h = (r / (r + bow)).acos();
        let (a, b) = (
            Vec2::new(r * h.cos(), -r * h.sin()),
            Vec2::new(r * h.cos(), r * h.sin()),
        );
        let (into, out) = (Vec2::new(h.sin(), h.cos()), Vec2::new(-h.sin(), h.cos()));
        let (p0, p2) = (a - into, b + out);
        let edges = vec![
            Edge::Line { a: p0, b: a },
            Edge::Arc {
                a,
                b,
                c: Vec2::ZERO,
                ccw: true,
            },
            Edge::Line { a: b, b: p2 },
            Edge::Line { a: p2, b: p0 },
        ];
        (
            miter_joints(&Loop::new(edges.clone()), &[]).0.edges,
            edges,
            p0,
            p2,
        )
    };
    let (mitered, _, p0, p2) = corner(KICAD_MAX_ERROR - 1e-4);
    let x = Vec2::new(r + KICAD_MAX_ERROR - 1e-4, 0.0);
    let [
        Edge::Line { a, b },
        Edge::Line { a: c, b: d },
        Edge::Line { .. },
    ] = mitered[..]
    else {
        panic!("{mitered:?}");
    };
    assert!(
        a.distance(p0) < 1e-12 && d.distance(p2) < 1e-12,
        "{mitered:?}"
    );
    assert!(b.distance(x) < 1e-9 && c.distance(x) < 1e-9, "{mitered:?}");
    let (kept, edges, ..) = corner(KICAD_MAX_ERROR + 1e-4);
    assert_eq!(kept, edges);

    // Lines that cross short of the arc meet 4.9 um off its circle, but
    // the corner would cut 6.1 um off the incoming line: kept.
    let r = 0.06;
    let at = |deg: f64| Vec2::new(deg.to_radians().cos(), deg.to_radians().sin()) * r;
    let (a, b) = (at(-90.0), at(-110.0));
    let edges = vec![
        Edge::Line {
            a: a - Vec2::new(0.2, 0.25),
            b: a,
        },
        Edge::Arc {
            a,
            b,
            c: Vec2::ZERO,
            ccw: false,
        },
        Edge::Line {
            a: b,
            b: b + Vec2::new(-0.08, 0.04),
        },
        Edge::Line {
            a: b + Vec2::new(-0.08, 0.04),
            b: a - Vec2::new(0.2, 0.25),
        },
    ];
    assert_eq!(miter_joints(&Loop::new(edges.clone()), &[]).0.edges, edges);
}

#[test]
fn mitered_corners_keep_clear_of_the_rest_of_the_face() {
    use crate::rings::miter_joints;
    // An hourglass whose two notches face each other across the waist.
    // Each notch is rounded by an arc tangent to its sides that bows
    // 4.8 um short of the notch's corner, so alone it is mitered; with
    // the rounded tips `gap` apart, the corners pass each other when the
    // gap is under 9.6 um.
    let hourglass = |gap: f64| {
        let (r, d) = (0.075_f64, 0.075 + 0.0048);
        // The right notch: its corner at (s, 0), its sides at `half` either
        // side of +x, its arc about (s + d, 0) tangent to both.
        let half = (r / d).asin();
        let x = Vec2::new(gap / 2.0 - 0.0048, 0.0);
        let (up, down) = (Vec2::from_angle(half), Vec2::from_angle(-half));
        let t = d * half.cos();
        let (p, a, c, b, q) = (
            x + down,
            x + down * t,
            x + Vec2::new(d, 0.0),
            x + up * t,
            x + up,
        );
        // The left notch mirrors it, walked the other way.
        let m = |v: Vec2| Vec2::new(-v.x, v.y);
        let edges = vec![
            Edge::Line { a: p, b: a },
            Edge::Arc {
                a,
                b,
                c,
                ccw: false,
            },
            Edge::Line { a: b, b: q },
            Edge::Line { a: q, b: m(q) },
            Edge::Line { a: m(q), b: m(b) },
            Edge::Arc {
                a: m(b),
                b: m(a),
                c: m(c),
                ccw: false,
            },
            Edge::Line { a: m(a), b: m(p) },
            Edge::Line { a: m(p), b: p },
        ];
        let l = Loop::new(edges.clone());
        assert!(l.area() > 0.0);
        (miter_joints(&l, &[]).0.edges, edges)
    };
    let (mitered, _) = hourglass(0.02);
    assert!(
        mitered.iter().all(|e| matches!(e, Edge::Line { .. })),
        "{mitered:?}"
    );
    let (kept, edges) = hourglass(0.006);
    assert_eq!(kept, edges);
}

#[test]
fn edges_share_their_points_and_directions() {
    let one = front_silk(&silk_line("10 10", "15 10"));
    let two = front_silk(&format!(
        "{}{}",
        silk_line("10 10", "15 10"),
        silk_line("10 12", "15 12")
    ));
    assert_eq!(count(&two, "EDGE_CURVE"), 2 * count(&one, "EDGE_CURVE"));
    // A line starts at its first vertex's point, and the second stroke
    // runs the way the first does on the same plane: it adds its four
    // vertices and two cap centres, and no direction or plane.
    assert_eq!(
        count(&two, "CARTESIAN_POINT"),
        count(&one, "CARTESIAN_POINT") + 6
    );
    assert_eq!(count(&two, "PLANE"), count(&one, "PLANE"));
    assert_eq!(count(&two, "DIRECTION"), count(&one, "DIRECTION"));
    assert_eq!(count(&two, "VECTOR"), count(&one, "VECTOR"));
}

#[test]
fn a_grazing_hole_leaves_a_circle_its_arc() {
    // A via drill reaching 2.6 um into a silkscreen ring. The two
    // circles meet tens of microns from where their chords crossed, so
    // no vertex is on both; the ring's outside is still an arc of its
    // own circle, not of one fitted through the notch's ends.
    let silk = front_silk(
        r#"(gr_circle (center 10 10) (end 10.7 10) (stroke (width 0.12) (type solid)) (fill no) (layer "F.SilkS"))
(via (at 10.859 10) (size 0.4) (drill 0.2032) (layers "F.Cu" "B.Cu"))
"#,
    );
    assert_eq!(silk.matches(",0.76);").count(), 1, "{silk}");
    assert_eq!(silk.matches(",0.64);").count(), 1, "{silk}");
}

#[test]
fn a_cap_meets_the_edge_it_rounds_off_where_they_touch() {
    // An arc's pen sweep is two arcs about its centre, closed by a cap
    // at either end that touches both. Circles that touch cross nowhere
    // else, and each is an arc right up to that point: four edges.
    let silk = front_silk(
        r#"(gr_arc (start 13 10) (mid 12.12132 12.12132) (end 10 13) (stroke (width 0.15) (type solid)) (layer "F.SilkS"))
"#,
    );
    assert_eq!(count(&silk, "LINE"), 0, "{silk}");
    assert_eq!(count(&silk, "CIRCLE"), 4, "{silk}");
    assert_eq!(silk.matches(",0.075);").count(), 2, "{silk}");
}

#[test]
fn legacy_kicad_5_module_files_parse_into_a_standalone_board() {
    let text = format!(
        "\u{FEFF}(module LIB:Legacy_THT locked (layer F.Cu) (tedit 5A0B3C4D)
  (fp_text reference REF** (at 0 -2) (layer F.SilkS) (effects (font (size 1 1) (thickness 0.15))))
  (fp_text value Legacy_THT (at 0 2) (layer F.Fab) hide (effects (font (size 1 1) (thickness 0.15))))
  (fp_text user \"tag %R %V\" (at 0 3) (layer F.SilkS) (effects (font (size 1 1) (thickness 0.15))))
  (fp_text user \"hidden_a\" (at 0 4) (layer F.SilkS) hide (effects (font (size 1 1) (thickness 0.15))))
  (fp_text user \"hidden_b\" (at 0 5) (layer F.SilkS) (effects (font (size 1 1) (thickness 0.15)) hide))
  (fp_arc (start 0 0) (end 1.5 0) (angle 90) (layer F.SilkS) (width 0.12))
  (fp_poly (pts (xy 0 0) (xy 1 0) (xy 1 1)) (layer F.Mask) (width 0.1))
  (pad 1 smd rect (at -2 0) (size 0.8 0.9) (drill 0.3) (layers F.Cu F.Mask F.Paste))
  (pad 2 thru_hole circle locked (at 2 0) (size 1.6 1.6) (drill 0.8) (layers *.Cu *.Mask))
  (pad 3 smd custom (at 5 0) (size 0.5 0.5) (layers F.Cu)
    (options (clearance outline) (anchor circle))
    (primitives
      (gr_poly (pts (xy 0 0) (xy 1 0) (xy 1 1)) (width 0.1))
      (gr_circle (center 0 0) (end 0.4 0) (width 0))
      (gr_arc (start 0 0) (end 1 0) (angle 90) (width 0.1))))
  {}
  (model \"\" (offset (xyz 0 0 0)))
  (model \"kicad-embed://cube.step\" (at (xyz 0.1 0.2 0)) (scale (xyz 1 1 1)) (rotate (xyz 0 0 0)))
  (model \"other.step\" hide)
)
",
        embed("cube.step", &donor_step())
    );
    let board = Board::parse(text.as_bytes()).unwrap();
    assert!(board.is_standalone_footprint());
    assert_eq!(board.footprints.len(), 1);
    let fp = &board.footprints[0];
    assert_eq!(fp.reference, "REF**");
    assert_eq!(fp.value, "Legacy_THT");
    assert_eq!(fp.lib_id, "LIB:Legacy_THT");
    assert_eq!(fp.mount, crate::board::Mount::ThroughHole);

    // Bare `hide` hides both texts; `%R` and `%V` expand on visible text.
    let texts: Vec<&str> = board.texts.iter().map(|t| t.text.as_str()).collect();
    assert_eq!(texts, ["REF**", "tag REF** Legacy_THT"]);

    // Legacy `fp_arc` converts center/start/angle to 3-point start/mid/end,
    // and legacy `fp_poly` defaults to filled.
    assert!(board.shapes.iter().any(|s| match s.kind {
        crate::board::ShapeKind::Arc { a, mid, b } => {
            (a - Vec2::new(1.5, 0.0)).length() < 1e-6
                && (mid - Vec2::new(1.06066, 1.06066)).length() < 1e-4
                && (b - Vec2::new(0.0, 1.5)).length() < 1e-6
        }
        _ => false,
    }));
    assert!(
        board
            .shapes
            .iter()
            .any(|s| s.layer == crate::board::Tech::FrontMask && s.filled)
    );

    // Stray `(drill ...)` on an SMD pad is ignored; only the THT pad drills.
    assert_eq!(board.holes.len(), 1);
    assert_eq!(board.holes[0].pin, "2");

    // Empty model skipped; KiCad 5 `(at ...)` is converted from inches to mm;
    // bare `hide` marks the second model hidden.
    assert_eq!(board.models.len(), 2);
    assert!((board.models[0].offset.x - 2.54).abs() < 1e-9);
    assert!((board.models[0].offset.y - 5.08).abs() < 1e-9);
    assert!(!board.models[0].hidden);
    assert!(board.models[1].hidden);

    // Default Scene::build succeeds without Edge.Cuts and adds no board body.
    let mut warnings = Vec::new();
    let options = Options {
        pads: true,
        visual: true,
        ..Options::default()
    };
    let scene = crate::scene::Scene::build(&board, &options, &mut warnings).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(!scene.synthetic_outline);
    let kinds: Vec<_> = scene.layers.iter().map(|l| l.kind).collect();
    assert!(!kinds.contains(&crate::scene::LayerKind::Body), "{kinds:?}");
    assert!(
        !kinds.contains(&crate::scene::LayerKind::Soldermask { front: true }),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&crate::scene::LayerKind::Pads { layer: Some(0) }),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&crate::scene::LayerKind::Silkscreen { front: true }),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&crate::scene::LayerKind::Paste { front: true }),
        "{kinds:?}"
    );
    assert_eq!(scene.components.len(), 1);
}
