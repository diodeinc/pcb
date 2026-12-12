//! Compare both serialized fabrication formats to the same hand-placed targets.
use odbpp::to_artwork::{Matrix, layer_artwork, step_profile};
use pcb_ipc2581_tools::manufacturing::{ManufacturingExportOptions, build_manufacturing_package};
use pcb_ipc2581_tools::odb::{OdbExportOptions, build_odb_model};
use pcb_ir::dialects::{artwork, ipc::ArtworkScope};
use pcb_ir::geom::{BBox, ContourSet, FillRule, Point, Resolution};
use pcb_ir::import::ipc2581::import_design;
use std::collections::BTreeMap;

const IPC: &str = r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="panel"/>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="land"><RectCenter width="2" height="1"/></EntryStandard>
      <EntryStandard id="clear"><RectCenter width="0.5" height="0.5"/></EntryStandard>
    </DictionaryStandard>
  </Content><Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="F.Cu" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
    <Layer name="In1.Cu" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
    <Layer name="In2.Cu" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
    <Layer name="B.Cu" layerFunction="SIGNAL" side="BOTTOM" polarity="POSITIVE"/>
    <Layer name="through" layerFunction="DRILL" side="ALL"><Span fromLayer="F.Cu" toLayer="B.Cu"/></Layer>
    <Layer name="blind" layerFunction="DRILL" side="ALL"><Span fromLayer="F.Cu" toLayer="In1.Cu"/></Layer>
    <Step name="board" type="BOARD"><Datum x="1" y="2"/>
      <Profile><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="14" y="0"/>
        <PolyStepSegment x="14" y="10"/><PolyStepSegment x="0" y="10"/><PolyStepSegment x="0" y="0"/>
      </Polygon></Profile>
      <LayerFeature layerRef="F.Cu">
        <Set net="PWR"><Pad><Location x="3" y="4"/><StandardPrimitiveRef id="land"/></Pad></Set>
        <Set net="SIG"><Pad><Location x="9" y="7"/><StandardPrimitiveRef id="land"/></Pad></Set>
        <Set polarity="NEGATIVE"><Features><Location x="3.5" y="4"/><StandardPrimitiveRef id="clear"/></Features></Set>
      </LayerFeature>
      <LayerFeature layerRef="B.Cu">
        <Set net="PWR"><Pad><Location x="3" y="4"/><StandardPrimitiveRef id="land"/></Pad></Set>
      </LayerFeature>
      <LayerFeature layerRef="In1.Cu">
        <Set net="SIG"><Pad><Location x="9" y="7"/><StandardPrimitiveRef id="land"/></Pad></Set>
      </LayerFeature>
      <LayerFeature layerRef="through">
        <Set net="PWR"><Hole name="H" diameter="0.4" platingStatus="PLATED" plusTol="0" minusTol="0" x="3" y="4"/></Set>
        <Set><Hole name="M" diameter="0.8" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="12" y="2"/></Set>
      </LayerFeature>
      <LayerFeature layerRef="blind">
        <Set net="SIG" padUsage="VIA"><Hole name="V" diameter="0.2" platingStatus="VIA" plusTol="0" minusTol="0" x="9" y="7"/></Set>
      </LayerFeature>
    </Step>
    <Step name="panel" type="PALLET">
      <Profile><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="45" y="0"/>
        <PolyStepSegment x="45" y="26"/><PolyStepSegment x="0" y="26"/><PolyStepSegment x="0" y="0"/>
      </Polygon></Profile>
      <StepRepeat stepRef="board" x="20" y="10" nx="2" ny="1" dx="20" dy="0" angle="90"/>
    </Step>
  </CadData></Ecad></IPC-2581>"#;

fn assert_image(label: &str, actual: &ContourSet, expected: &ContourSet) {
    let missing = expected.difference(actual).unwrap().area();
    let extra = actual.difference(expected).unwrap().area();
    assert!(
        missing + extra < 1e-6,
        "{label}: missing {missing}, extra {extra} mm²"
    );
}

#[test]
fn panel_copper_must_clear_the_painted_board_not_just_its_bounds() {
    let resolution = Resolution::default();
    let build = |source: &str, y: f64| {
        let xml = source.replace("</DictionaryStandard>", r#"<EntryStandard id="mark"><RectCenter width="0.2" height="0.2"/></EntryStandard></DictionaryStandard>"#)
            .replace("<StepRepeat", &format!(r#"<LayerFeature layerRef="F.Cu"><Set><Pad><Location x="38" y="{y}"/><StandardPrimitiveRef id="mark"/></Pad></Set></LayerFeature><StepRepeat"#));
        let ipc = ipc2581::Ipc2581::parse(&xml).unwrap();
        let design = import_design(&ipc, resolution).unwrap();
        build_odb_model(&design, "test", &OdbExportOptions::default(), resolution)
    };
    // The second rotated clearance spans y=12.25..12.75. Moving the
    // unnamed mark down 0.2 mm puts its lower edge on PWR copper.
    build(IPC, 12.5).unwrap();
    let error = build(IPC, 12.3)
        .expect_err("panel mark on copper")
        .to_string();
    assert!(
        error.contains("net PWR") && error.contains("net <unnamed>"),
        "{error}"
    );
    // Route away just the overlapping strip, then move the mark so part of
    // the contact survives below the opening.
    let routed = IPC.replace(
        "</Polygon></Profile>\n      <StepRepeat",
        r#"</Polygon>
      <Cutout><PolyBegin x="37.8" y="12.15"/><PolyStepSegment x="38.2" y="12.15"/>
        <PolyStepSegment x="38.2" y="12.35"/><PolyStepSegment x="37.8" y="12.35"/>
        <PolyStepSegment x="37.8" y="12.15"/></Cutout></Profile>
      <StepRepeat"#,
    );
    build(&routed, 12.3).unwrap();
    let error = build(&routed, 12.2)
        .expect_err("partial routing")
        .to_string();
    assert!(error.contains("cross-instance copper contact"), "{error}");
}

#[test]
fn fabrication_conformance() {
    let resolution = Resolution::default();
    let ipc = ipc2581::Ipc2581::parse(IPC).unwrap();
    let design = import_design(&ipc, resolution).unwrap();
    for scope in [ArtworkScope::Board, ArtworkScope::ArrayFlattened] {
        let model = build_odb_model(
            &design,
            "test",
            &OdbExportOptions {
                scope,
                ..Default::default()
            },
            resolution,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.tgz");
        model.write(&path).unwrap();
        let jobs = odbpp::Job::load(&path).unwrap();
        let job = &jobs[0];
        let matrix = Matrix::read(job).unwrap();
        let root = matrix.root_step(job).unwrap();
        let package = build_manufacturing_package(
            &design,
            &ManufacturingExportOptions {
                view: scope,
                include_auxiliary_layers: false,
                relief_debug_dir: None,
            },
            resolution,
        )
        .unwrap();
        let files: BTreeMap<_, _> = package
            .files
            .into_iter()
            .map(|f| (f.filename, f.contents))
            .collect();

        let (profile, w, h) = if scope == ArtworkScope::Board {
            ("Edge_Cuts.gm1", 14., 10.)
        } else {
            ("Board_Array_Profile.gm1", 45., 26.)
        };
        let corners = [
            Point::ZERO,
            Point::new(w, 0.),
            Point::new(w, h),
            Point::new(0., h),
        ];
        let stock = ContourSet::from_contours(
            &step_profile(job, &root).unwrap(),
            FillRule::EvenOdd,
            resolution,
        )
        .unwrap();
        assert_image(
            profile,
            &stock,
            &ContourSet::rectangle(BBox::new(corners[0], corners[2]), resolution),
        );
        // The Gerber profile is a 50 µm round stroke along the stock edge.
        let gerber = gerberx2::GerberX2::parse(&files[profile]).unwrap();
        let edges = gerberx2::geometry::extract_document(&gerber, resolution.accuracy).unwrap();
        assert_eq!(edges.objects.len(), 4);
        for i in 0..4 {
            let edge = BBox::spanning(corners[i], corners[(i + 1) % 4]).expand(0.025);
            assert!(
                edges
                    .objects
                    .iter()
                    .any(|o| o.bbox.min.distance_to(edge.min) < 1e-6
                        && o.bbox.max.distance_to(edge.max) < 1e-6),
                "{profile}: missing {edge:?}"
            );
        }

        // Each repeat subtracts (1,2), rotates 90° CCW, then adds (20,10)
        // or (40,10). The off-center clear moves from right to above PWR.
        let (board, pwr, sig, mounting, clear, half) = if scope == ArtworkScope::Board {
            (
                "pcb",
                vec![(3., 4.)],
                vec![(9., 7.)],
                vec![(12., 2.)],
                vec![(3.5, 4.)],
                Point::new(1., 0.5),
            )
        } else {
            assert!(job.file("steps/panel/netlists/cadnet/netlist").is_none());
            (
                "board",
                vec![(18., 12.), (38., 12.)],
                vec![(15., 18.), (35., 18.)],
                vec![(20., 21.), (40., 21.)],
                vec![(18., 12.5), (38., 12.5)],
                Point::new(0.5, 1.),
            )
        };
        let rectangles = |points: &[(f64, f64)], half: Point| {
            ContourSet::union_all(
                resolution,
                points.iter().map(|&(x, y)| {
                    let p = Point::new(x, y);
                    ContourSet::rectangle(BBox::new(p - half, p + half), resolution)
                }),
            )
            .unwrap()
        };
        let bottom = rectangles(&pwr, half);
        let inner = rectangles(&sig, half);
        let top_pwr = bottom
            .difference(&rectangles(&clear, Point::new(0.25, 0.25)))
            .unwrap();
        let top = top_pwr.union(&inner).unwrap();
        for (layer, filename, expected) in [
            ("f.cu", "F_Cu.gtl", &top),
            ("in1.cu", "In1_Cu.g1", &inner),
            ("b.cu", "B_Cu.gbl", &bottom),
        ] {
            let odb = layer_artwork(job, &root, layer).unwrap();
            assert_image(
                layer,
                &artwork::compose_layer_image(&odb, resolution).unwrap(),
                expected,
            );
            let gerber = gerberx2::GerberX2::parse(&files[filename]).unwrap();
            let doc = gerberx2::geometry::extract_document(&gerber, resolution.accuracy).unwrap();
            let doc = gerberx2::from_artwork::annotate_for_export(&gerber, doc);
            assert_eq!(
                doc.layers[0].meta.file_polarity.as_deref(),
                Some("Positive")
            );
            assert_image(
                filename,
                &artwork::compose_layer_image(&doc, resolution).unwrap(),
                expected,
            );
            let (owners, _) =
                artwork::compose_owner_regions(&doc, |meta| meta.net.clone(), resolution).unwrap();
            let nets: BTreeMap<_, _> = owners[0]
                .iter()
                .map(|(name, image)| (name.as_str(), image))
                .collect();
            if layer == "f.cu" {
                assert_eq!(nets.len(), 2);
                assert_image("PWR", nets["PWR"], &top_pwr);
                assert_image("SIG", nets["SIG"], &inner);
            } else {
                let net = if layer == "b.cu" { "PWR" } else { "SIG" };
                assert_eq!(nets.len(), 1);
                assert_image(net, nets[net], expected);
            }
        }

        // ODB++ retains electrical endpoints in board-local coordinates,
        // not one shared net across both instances. Resolve the net serials.
        let read = |path: &str| std::str::from_utf8(&job.file(path).unwrap().data).unwrap();
        let cadnet = read(&format!("steps/{board}/netlists/cadnet/netlist"));
        for (name, endpoint) in [("PWR", "0.2 3 4 B"), ("SIG", "0.1 9 7 T")] {
            let serial = cadnet
                .lines()
                .filter_map(|line| line.strip_prefix('$')?.split_once(' '))
                .find(|(_, net)| *net == name)
                .unwrap()
                .0;
            assert!(
                cadnet
                    .lines()
                    .any(|line| line.starts_with(&format!("{serial} {endpoint} "))),
                "{cadnet}"
            );
        }

        assert_eq!(
            matrix
                .layers
                .iter()
                .filter(|row| row.kind == "drill")
                .count(),
            3
        );
        assert_eq!(
            files.keys().filter(|name| name.ends_with(".drl")).count(),
            3
        );
        for (layer, end, kind, filename, function, net, diameter, points) in [
            (
                "drill_pth",
                "b.cu",
                "PLATED",
                "PTH.drl",
                "Plated,1,4,PTH",
                Some("PWR"),
                0.4,
                &pwr,
            ),
            (
                "drill_pth_l1_l2",
                "in1.cu",
                "VIA",
                "PTH_L1_L2.drl",
                "Plated,1,2,Blind",
                Some("SIG"),
                0.2,
                &sig,
            ),
            (
                "drill_npth",
                "b.cu",
                "NON_PLATED",
                "NPTH.drl",
                "NonPlated,1,4,NPTH",
                None,
                0.8,
                &mounting,
            ),
        ] {
            let row = matrix.layers.iter().find(|row| row.name == layer).unwrap();
            assert_eq!(row.span, Some(("f.cu".into(), end.into())));
            let tools = read(&format!("steps/{board}/layers/{layer}/tools"));
            assert!(
                tools.lines().any(|line| line == format!("TYPE={kind}")),
                "{tools}"
            );
            let doc = artwork::expand_instances(&layer_artwork(job, &root, layer).unwrap());
            assert_eq!(doc.objects.len(), points.len(), "{layer}");

            // One tool and at most one net per file: check the emitted records
            // directly without building a second Excellon interpreter.
            let nc = &files[filename];
            assert!(nc.lines().any(|line| line == "METRIC"), "{nc}");
            assert!(nc.lines().any(|line| line == "G90"), "{nc}");
            assert!(
                nc.contains(&format!("; #@! TF.FileFunction,{function}\n")),
                "{nc}"
            );
            let tool = nc.lines().find(|line| line.starts_with('T')).unwrap();
            let (id, size) = tool.split_once('C').unwrap();
            assert_eq!(size.parse::<f64>().unwrap(), diameter);
            assert!(nc.lines().any(|line| line == id), "{nc}");
            let nets = nc
                .lines()
                .filter_map(|line| line.strip_prefix("; #@! TO.N,"));
            assert!(nets.eq(net), "{nc}");
            let hits: Vec<_> = nc.lines().filter(|l| l.starts_with('X')).collect();
            assert_eq!(hits.len(), points.len(), "{nc}");
            for &(x, y) in points {
                assert!(hits.contains(&format!("X{x:.1}Y{y:.1}").as_str()), "{nc}");
                assert!(
                    doc.objects
                        .iter()
                        .any(|o| o.bbox.center().distance_to(Point::new(x, y)) < 1e-6
                            && (o.bbox.width() - diameter).abs() < 1e-6
                            && (o.bbox.height() - diameter).abs() < 1e-6),
                    "{layer} missing {x},{y}"
                );
            }
        }
    }
}
