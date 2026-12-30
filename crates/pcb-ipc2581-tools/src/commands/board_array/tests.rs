use crate::copper_balance::balance_features;
use pcb_ir::geom::Resolution;

use super::balance::{extract_array_support_layers, generate_automatic_board_array_copper_balance};
use super::*;
use crate::accessors::IpcAccessor;
use crate::ipc2581::types::LayerFunction;
use crate::manufacturing::{
    ManufacturingExportOptions, ManufacturingPackage, build_manufacturing_package,
};
use pcb_ir::dialects::ipc::Design;
use pcb_ir::dialects::ipc::{
    ArtworkScope, BalancingRegionOptions, BoardArraySupportDocument, FeatureBucket, FeatureDomain,
    FeatureIntent, FeatureKind, FeatureOperation, FeatureRole, FeatureSpan, FiducialKind,
    LayoutStepKind, PlatingKind, board_array_balancing_region, collect_board_array_balancing_input,
};
use pcb_ir::geom::copper_balance::{
    DenseCopperBalanceMode, DenseCopperBalanceProfile, SpatialCopperBalanceLayerRequest,
    SpatialCopperBalanceRequest, generate_spatial_dense_copper_balance,
};
use pcb_ir::geom::{Affine2, BBox, ContourSet, FillRule, Point, attachment::transform_region};

fn design(ipc: &Ipc2581) -> Design {
    pcb_ir::import::ipc2581::import_design(ipc, Resolution::default()).unwrap()
}

fn manufacturing_package(
    ipc: &Ipc2581,
    view: ArtworkScope,
) -> anyhow::Result<ManufacturingPackage> {
    build_manufacturing_package(
        &design(ipc),
        &ManufacturingExportOptions {
            view,
            relief_debug_dir: None,
            include_auxiliary_layers: false,
        },
        Resolution::default(),
    )
}

/// A package file's contents, if the package has it.
fn gerber<'a>(package: &'a ManufacturingPackage, filename: &str) -> Option<&'a str> {
    let file = package.files.iter().find(|file| file.filename == filename);
    file.map(|file| file.contents.as_str())
}

/// The generated array's size from the origin and its board count.
fn assert_array(xml: &str, width_mm: f64, height_mm: f64, boards: usize) {
    let layout = geometry::extract_layout(&Ipc2581::parse(xml).unwrap()).unwrap();
    let (_, panel_step) = pcb_ir::dialects::ipc::root_panel_step(&layout).unwrap();
    assert_point_close(panel_step.bbox.min, Point::new(0.0, 0.0));
    assert_point_close(panel_step.bbox.max, Point::new(width_mm, height_mm));
    assert_eq!(pcb_ir::dialects::ipc::board_instance_count(&layout), boards);
}

fn options(
    columns: u32,
    rows: u32,
    board_margin_mm: BoardMarginMm,
    edge_rail_mm: BoardMarginMm,
) -> BoardArrayCreateOptions {
    BoardArrayCreateOptions {
        columns,
        rows,
        board_margin_mm,
        edge_rail_mm,
    }
}

/// Thirty-six boards 5 mm apart inside 5 mm rails.
fn six_by_six() -> BoardArrayCreateOptions {
    options(6, 6, board_margin(5.0, 5.0), BoardMarginMm::all(5.0))
}

/// Panelize without balancing copper, for the cases that are about the array
/// itself. Balancing costs the panel's whole area, so the cases that are about
/// it ask for it.
fn create_board_array_xml(xml: &str, options: &BoardArrayCreateOptions) -> Result<String> {
    Ok(create_board_array(
        xml,
        options,
        false,
        Separation::VScore,
        BoardSerial::Area,
        Resolution::default(),
    )?
    .xml)
}

fn create_auto_board_array_xml(xml: &str, sheet: Option<AutoSheetSize>) -> Result<String> {
    Ok(create_auto_board_array(
        xml,
        sheet,
        false,
        Separation::VScore,
        BoardSerial::Area,
        None,
        Resolution::default(),
    )?
    .xml)
}

fn manual_spec(
    ipc: &Ipc2581,
    options: &BoardArrayCreateOptions,
    separation: Separation,
) -> BoardArraySpec {
    build_board_array_spec(
        ipc,
        primary_board_layout(ipc, Resolution::default()).unwrap(),
        options,
        Panelization::Manual,
        separation,
        BoardSerial::Area,
        Resolution::default(),
    )
    .unwrap()
}

fn write_board_array_xml(xml: &str, spec: &BoardArraySpec) -> Result<String> {
    finished_board_array_xml(
        &ipc2581::edit::Doc::parse(xml)?,
        spec,
        Resolution::default(),
    )
}

/// What balancing collects from an unbalanced array, and its copper layers.
fn balancing_collection(
    ipc: &Ipc2581,
) -> (
    pcb_ir::dialects::ipc::balancing_region::BoardArrayBalancingCollection,
    Vec<pcb_ir::dialects::ipc::BoardArrayCopperLayer>,
) {
    let resolution = Resolution::default();
    let imported = design(ipc);
    let layout = geometry::extract_layout(ipc).unwrap();
    let score_lines = pcb_ir::dialects::ipc::board_array_vscore_lines(&imported).unwrap();
    let fabrication_profile = pcb_ir::dialects::ipc::board_array_fabrication_profile(
        &imported,
        &layout,
        &score_lines,
        resolution,
    )
    .unwrap();
    let support_layers = extract_array_support_layers(&imported).unwrap();
    let copper_layers = crate::layers::copper_layers(ipc.ecad().unwrap());
    let collection = collect_board_array_balancing_input(
        &layout,
        &fabrication_profile,
        &copper_layers,
        support_layers
            .iter()
            .map(|source| BoardArraySupportDocument::new(&source.document, source.policy)),
        resolution,
    )
    .unwrap();
    (collection, copper_layers)
}

#[test]
fn parses_board_margin_css_shorthand() {
    for (values, expected) in [
        (&[1.0][..], BoardMarginMm::all(1.0)),
        (&[1.0, 2.0], BoardMarginMm::new(1.0, 2.0, 1.0, 2.0)),
        (&[1.0, 2.0, 3.0], BoardMarginMm::new(1.0, 2.0, 3.0, 2.0)),
        (
            &[1.0, 2.0, 3.0, 4.0],
            BoardMarginMm::new(1.0, 2.0, 3.0, 4.0),
        ),
    ] {
        assert_eq!(BoardMarginMm::from_css_shorthand(values).unwrap(), expected);
    }
    assert!(BoardMarginMm::from_css_shorthand(&[]).is_err());
    assert!(BoardMarginMm::from_css_shorthand(&[1.0, 2.0, 3.0, 4.0, 5.0]).is_err());
}

#[test]
fn creates_rounded_panel_step_from_board_bbox() {
    let xml = create_board_array_xml(&board_fixture_mm(), &six_by_six()).unwrap();

    for expected in [
        r#"<StepRef name="array"/>"#,
        r#"<StepRef name="board_cell"/>"#,
        r#"<StepRef name="board"/>"#,
        r#"<LayerRef name="V-Score"/>"#,
        r#"<Layer name="V-Score" layerFunction="V_CUT" side="NONE" polarity="POSITIVE"/>"#,
        r#"<Step name="array" type="PALLET">"#,
        r#"<NonstandardAttribute name="diode.panelize.schema_version" type="INTEGER" value="1"/>"#,
        r#"<NonstandardAttribute name="diode.panelize.mode" type="STRING" value="manual"/>"#,
        r#"<NonstandardAttribute name="diode.panelize.columns" type="INTEGER" value="6"/>"#,
        r#"<NonstandardAttribute name="diode.panelize.rows" type="INTEGER" value="6"/>"#,
        r#"<NonstandardAttribute name="diode.panelize.board_margin_top_mm" type="DOUBLE" value="2.5"/>"#,
        r#"<NonstandardAttribute name="diode.panelize.edge_rail_left_mm" type="DOUBLE" value="5"/>"#,
        r#"<Step name="board_cell" type="PALLET">"#,
        r#"<StepRepeat stepRef="board_cell" x="5" y="5" nx="6" ny="6" dx="15" dy="15" angle="0.00" mirror="false"/>"#,
        r#"<StepRepeat stepRef="board" x="4.5" y="5.5" nx="1" ny="1" dx="0" dy="0" angle="0.00" mirror="false"/>"#,
        r#"<LayerFeature layerRef="V-Score">"#,
        r#"<Spec name="Board_Array_VCut">"#,
        r#"<SpecRef id="Board_Array_VCut"/>"#,
        r#"<PolyStepCurve x="3" y="100" centerX="3" centerY="97" clockwise="true"/>"#,
        r#"<Line startX="7.5" startY="0" endX="7.5" endY="100">"#,
        r#"<Line startX="0" startY="7.5" endX="100" endY="7.5">"#,
    ] {
        assert!(xml.contains(expected), "{expected}");
    }

    assert_array(&xml, 100.0, 100.0, 36);
    let ipc = Ipc2581::parse(&xml).unwrap();
    let layout = geometry::extract_layout(&ipc).unwrap();
    assert_eq!(pcb_ir::dialects::ipc::board_step_count(&layout), 1);

    let first_instance = layout
        .layout
        .instances
        .iter()
        .find(|instance| {
            layout.layout.steps[instance.child_step as usize].kind == LayoutStepKind::Board
        })
        .unwrap();
    assert_point_close(first_instance.bbox.min, Point::new(7.5, 7.5));
    assert_point_close(first_instance.bbox.max, Point::new(17.5, 17.5));

    let vcut = geometry::extract_layer_for_view(
        &ipc,
        "V-Score",
        ArtworkScope::ArrayFlattened,
        Resolution::default(),
    )
    .unwrap();
    assert!(vcut.features.len() > 24);
    assert!(
        vcut.features
            .iter()
            .all(|feature| feature.intent.domain == FeatureDomain::VCut)
    );
    assert_eq!(
        pcb_ir::dialects::ipc::board_array_vscore_lines(&design(&ipc))
            .unwrap()
            .len(),
        24
    );
}

#[test]
fn generated_board_array_has_a_certified_safe_balancing_region() {
    // Safe-region discovery runs on the completed but not-yet-balanced array;
    // otherwise the generated balance copper becomes its own obstacle.
    let xml =
        create_auto_board_array_xml(&board_fixture_with_mask_bbox_mm(13.0, 10.0), None).unwrap();
    let (collection, copper_layers) = balancing_collection(&Ipc2581::parse(&xml).unwrap());
    let input = collection.input_for_layer(copper_layers[0].name).unwrap();
    let result = board_array_balancing_region(&input, BalancingRegionOptions::default()).unwrap();

    assert!(collection.board_instance_count > 0);
    assert!(
        collection
            .support_layers
            .iter()
            .all(|layer| layer.unpainted_path_count == 0)
    );
    assert!(
        collection
            .support_layers
            .iter()
            .any(|layer| layer.excluded_documentation_path_count > 0),
        "V-cut callout geometry should be excluded from balancing obstacles"
    );
    assert!(!result.safe_region.is_empty());
    assert!(result.certificate.passes(1e-4));
}

/// A two-copper-layer board with copper only on TOP, on the smallest sheet:
/// balancing costs the panel's area, and nothing here asks how many boards fit.
fn two_layer_board_xml() -> String {
    board_fixture_with_top_line_mm().replace(r#"lineWidth="0.2""#, r#"lineWidth="4""#)
}

#[test]
fn board_array_balancing_solves_every_copper_layer() {
    let resolution = Resolution::default();

    let provisional_xml =
        create_auto_board_array_xml(&two_layer_board_xml(), Some(AutoSheetSize::A7)).unwrap();
    let provisional = Ipc2581::parse(&provisional_xml).unwrap();
    let balance =
        generate_automatic_board_array_copper_balance(&provisional, resolution.tolerance_mm, &[])
            .unwrap();

    assert!(balance.panel_area_mm2 > 0.0);
    assert_eq!(balance.layers.len(), 2);
    assert!(
        balance
            .layers
            .iter()
            .all(|layer| !layer.result.usable.is_empty())
    );
    let top = balance
        .layers
        .iter()
        .find(|layer| layer.layer_name == "TOP")
        .unwrap();
    let bottom = balance
        .layers
        .iter()
        .find(|layer| layer.layer_name == "BOTTOM")
        .unwrap();
    assert!(top.target_density > 0.0);
    assert_eq!(bottom.target_density, 0.0);
    assert!(!top.features.is_empty());
    assert!(bottom.features.is_empty());

    for layer in &balance.layers {
        assert_eq!(
            layer.result.usable.resolution.accuracy,
            pcb_ir::geom::GeometryAccuracy::micrometres(50)
        );
        assert!(
            layer
                .result
                .usable
                .intersection(&layer.existing_copper)
                .unwrap()
                .is_empty()
        );
        assert_eq!(layer.result.solution.target_density, layer.target_density);
        assert!(
            layer.result.solution.residual_error
                <= (layer.result.solution.initial_density - layer.target_density).abs() + 1e-9
        );
    }
}

/// The same panel through creation itself: the report's accounting and the
/// generated geometry in the emitted document.
#[test]
fn board_array_creation_reports_and_emits_the_balance() {
    let resolution = Resolution::default();

    let input = two_layer_board_xml();
    let creation = create_auto_board_array(
        &input,
        Some(AutoSheetSize::A7),
        true,
        Separation::VScore,
        BoardSerial::Area,
        None,
        resolution,
    )
    .unwrap();
    let copper_balance = creation.copper_balance.as_ref().unwrap();
    let coarser = create_auto_board_array(
        &input,
        Some(AutoSheetSize::A7),
        true,
        Separation::VScore,
        BoardSerial::Area,
        None,
        resolution.with_accuracy(pcb_ir::geom::GeometryAccuracy::micrometres(30)),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&coarser.copper_balance).unwrap(),
        serde_json::to_value(&creation.copper_balance).unwrap()
    );
    assert_eq!(copper_balance.layers.len(), 2);
    for report in &copper_balance.layers {
        // Fixed copper, fillable region, and permanently bare area partition
        // that layer's density domain exactly.
        assert!(
            (report.existing_copper_area_mm2
                + report.usable_area_mm2
                + report.fixed_empty_area_mm2
                - report.density_domain_area_mm2)
                .abs()
                <= 1e-6
        );
        // Unfillable panel material stays out of the denominator entirely.
        assert!(report.density_domain_area_mm2 <= copper_balance.panel_area_mm2 + 1e-6);
        assert!(
            report.residual_error <= (report.initial_density - report.target_density).abs() + 1e-9
        );
    }
    let xml = creation.xml;
    // Perforated balance planes lower to a single dark-only stroked web set.
    assert!(!xml.contains(r#"<Set polarity="NEGATIVE">"#));
    assert!(xml.contains(
        r#"<NonstandardAttribute name="diode.copper_balance" type="STRING" value="web"/>"#
    ));
    assert!(xml.contains("<Polyline>"));
}

#[test]
fn board_array_creation_accepts_no_source_copper_layers() {
    let resolution = Resolution::default();

    let input = board_fixture_mm().replace(
        r#"<Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>"#,
        r#"<Layer name="TOP" layerFunction="SOLDERMASK" side="TOP" polarity="POSITIVE"/>"#,
    );
    let creation = create_board_array(
        &input,
        &options(2, 2, board_margin(10.0, 10.0), BoardMarginMm::all(20.0)),
        true,
        Separation::VScore,
        BoardSerial::Area,
        resolution,
    )
    .unwrap();

    assert!(creation.copper_balance.unwrap().layers.is_empty());
}

#[test]
fn automatic_balancing_regions_scope_panel_fiducials_to_both_surface_copper_layers() {
    let resolution = Resolution::default();
    // The smallest sheet the board fits: fiducial scoping does not depend on
    // how much panel surrounds it.
    let xml = create_auto_board_array_xml(
        &board_fixture_with_mask_bbox_mm(60.0, 60.0),
        Some(AutoSheetSize::A6),
    )
    .unwrap();
    let provisional = Ipc2581::parse(&xml).unwrap();
    let (collection, copper_layers) = balancing_collection(&provisional);

    let support_area = |name: &str| {
        let layer = copper_layers
            .iter()
            .find(|layer| provisional.resolve(layer.name) == name)
            .unwrap();
        let input = collection.input_for_layer(layer.name).unwrap();
        input.support_features.area()
    };

    // The one board's serial area is declared on the top alone.
    let top = support_area("TOP") - 5.0 * 5.0;
    let bottom = support_area("BOTTOM");
    assert!(top > 0.0);
    assert!(
        (bottom - top).abs() <= resolution.accuracy.max_error_mm().powi(2),
        "two-sided fiducials and mask openings should provide equal surface-copper obstacle area: top {top:.6} mm², bottom {bottom:.6} mm²",
    );
}

#[test]
fn generated_board_array_xml_validates_with_existing_history_and_callouts() {
    // A dotted history number counts up in its last component.
    for (number, next) in [("1", "2"), ("1.0", "1.1")] {
        let input = schema_valid_board_fixture_mm().replace(
            r#"<HistoryRecord number="1""#,
            &format!(r#"<HistoryRecord number="{number}""#),
        );
        let xml = create_board_array_xml(&input, &six_by_six()).unwrap();

        assert!(xml.contains(&format!(r#"<HistoryRecord number="{next}""#)));
        assert!(xml.contains("Created board array"));
        assert_eq!(xml.matches("<FileRevision").count(), 1);
        assert_eq!(xml.matches("<ChangeRec").count(), 1);
        assert!(xml.matches("<Line ").count() > 1);
        assert_eq!(
            xml.matches("<Features>").count(),
            xml.matches("<Line ").count() + xml.matches("<Contour>").count()
        );
        crate::ipc2581::validate(&xml).expect("generated board array XML should validate");
    }
}

#[test]
fn board_arrays_carry_the_recorded_provenance() {
    let input = schema_valid_board_fixture_mm().replace(
        "  <Ecad",
        r#"  <Bom name="bom">
    <BomHeader assembly="board" revision="1"/>
    <BomItem OEMDesignNumberRef="r" quantity="1" category="ELECTRICAL">
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
  </Bom>
  <Ecad"#,
    );
    let provenance = serde_json::from_str(include_str!("../testdata/provenance.json")).unwrap();
    let board = crate::commands::provenance_edit::set_provenance(&input, &provenance).unwrap();
    let recorded = |xml: &str| {
        let mut provenance = IpcAccessor::new(&Ipc2581::parse(xml).unwrap()).provenance();
        provenance
            .changes
            .retain(|change| change.change == "Provenance updated");
        provenance
    };
    let expected = recorded(&board);
    assert_eq!(expected.specs[0].name, "Diode_Provenance");
    assert_eq!(expected.bom.as_ref().unwrap().assembly, "rover-main");

    for separation in [Separation::VScore, Separation::MouseBite] {
        let panel = create_board_array(
            &board,
            &options(2, 2, BoardMarginMm::all(5.0), BoardMarginMm::all(20.0)),
            false,
            separation,
            BoardSerial::Area,
            Resolution::default(),
        )
        .unwrap()
        .xml;
        assert!(panel.contains("Created board array"));
        assert_eq!(recorded(&panel), expected, "{separation:?}");
        crate::ipc2581::validate(&panel).unwrap();
    }
}

#[test]
fn auto_create_projects_board_to_the_smallest_or_the_requested_sheet() {
    let attribute = |name: &str, kind: &str, value: &str| {
        format!(
            r#"<NonstandardAttribute name="diode.panelize.{name}" type="{kind}" value="{value}"/>"#
        )
    };
    for (sheet, mode, name, (width, height), repeat, rails, boards) in [
        (
            None,
            "auto",
            "A7",
            (74.0, 105.0),
            r#"x="6.5" y="7" nx="4" ny="3""#,
            ("7", "6.5"),
            12,
        ),
        (
            Some(AutoSheetSize::A5),
            "auto_sheet",
            "A5",
            (148.0, 210.0),
            r#"x="5" y="5" nx="6" ny="10""#,
            ("5", "5"),
            60,
        ),
    ] {
        let xml = create_auto_board_array_xml(&board_fixture_with_mask_bbox_mm(13.0, 10.0), sheet)
            .unwrap();

        assert!(xml.contains(&format!(
            r#"<StepRepeat stepRef="board_cell" {repeat} dx="23" dy="20" angle="0.00" mirror="false"/>"#
        )));
        for (key, kind, value) in [
            ("mode", "STRING", mode),
            ("sheet", "STRING", name),
            ("sheet_width_mm", "DOUBLE", &width.to_string()),
            ("sheet_height_mm", "DOUBLE", &height.to_string()),
            ("edge_rail_left_mm", "DOUBLE", rails.0),
            ("edge_rail_top_mm", "DOUBLE", rails.1),
        ] {
            assert!(xml.contains(&attribute(key, kind, value)), "{key}");
        }

        assert_array(&xml, width, height, boards);
    }
}

/// Every automatic sheet's packing, and that standing a sheet up or laying it
/// down turns the finished array as a whole.
#[test]
fn auto_arrays_are_the_packed_array_turned_to_the_output_orientation() {
    let resolution = Resolution::default();
    // The trace and a courtyard that keeps tabs off one corner leave the
    // board no symmetry, so artwork and slots each match only the right turn.
    let courtyard = r#"
  <Layer name="F.Courtyard" layerFunction="COURTYARD" side="TOP" polarity="POSITIVE"/>"#;
    let xml = schema_valid(board_fixture(
        &format!("{SURFACE_LAYERS}{courtyard}"),
        r#"<LayerRef name="F.Courtyard"/>"#,
        &rectangle(-2.0, -3.0, 38.0, 27.0),
        &[
            line_feature("TOP", (3.0, 2.0), (21.0, 7.0), 0.6),
            rectangle_feature("F.Courtyard", -2.0, -3.0, 20.0, 14.0)
                .replace("<Polygon>", "<Contour><Polygon>")
                .replace("</Polygon>", "</Polygon></Contour>"),
        ]
        .concat(),
    ));
    let plans = plan::plan(&xml, None, resolution).unwrap().sheets;
    // Balancing costs the panel's area and mouse bites a placement, so only
    // a small turned sheet has them.
    let scored = &[(Separation::VScore, false)][..];
    let mut sheets = Vec::new();
    for (sheet, (columns, rows), (rail_x, rail_y), (width, height), turned, variants) in [
        (
            AutoSheetSize::A7,
            (1, 2),
            (12.0, 12.5),
            (74.0, 105.0),
            false,
            scored,
        ),
        (
            AutoSheetSize::A6,
            (2, 2),
            (24.0, 12.5),
            (105.0, 148.0),
            true,
            &[(Separation::VScore, false), (Separation::MouseBite, true)],
        ),
        (
            AutoSheetSize::A5,
            (4, 3),
            (5.0, 14.0),
            (148.0, 210.0),
            true,
            scored,
        ),
        (
            AutoSheetSize::A4,
            (4, 7),
            (5.0, 8.5),
            (297.0, 210.0),
            true,
            scored,
        ),
        (
            AutoSheetSize::A3,
            (8, 7),
            (10.0, 8.5),
            (420.0, 297.0),
            false,
            scored,
        ),
    ] {
        let packing = options(
            columns,
            rows,
            BoardMarginMm::all(5.0),
            edge_rail(rail_x, rail_y),
        );
        let grid = if turned {
            (rows, columns)
        } else {
            (columns, rows)
        };
        for &(separation, balance) in variants {
            let case = format!("{sheet:?} {separation:?}");
            let auto = create_auto_board_array(
                &xml,
                Some(sheet),
                balance,
                separation,
                BoardSerial::Area,
                None,
                resolution,
            )
            .unwrap()
            .xml;
            let manual = create_board_array(
                &xml,
                &packing,
                balance,
                separation,
                BoardSerial::Area,
                resolution,
            )
            .unwrap()
            .xml;
            crate::ipc2581::validate(&auto).unwrap();
            assert_array(&auto, width, height, (columns * rows) as usize);

            let (auto, manual) = (
                Ipc2581::parse(&auto).unwrap(),
                Ipc2581::parse(&manual).unwrap(),
            );
            let layout = IpcAccessor::new(&auto).board_layout_info().unwrap();
            let read = layout.board_array.unwrap().grid.unwrap();
            assert_eq!((read.columns, read.rows), grid, "{case}");
            if sheet == AutoSheetSize::A6 {
                let package = manufacturing_package(&auto, ArtworkScope::ArrayFlattened).unwrap();
                assert_eq!(
                    gerber(&package, "V_Cut.gbr").is_some(),
                    separation == Separation::VScore
                );
            }

            let (auto, manual) = (design(&auto), design(&manual));
            // A quarter turn counterclockwise, back into the sheet's corner.
            let turn = if turned {
                Affine2 {
                    m00: 0.0,
                    m01: -1.0,
                    m02: width,
                    m10: 1.0,
                    m11: 0.0,
                    m12: 0.0,
                }
            } else {
                Affine2::IDENTITY
            };
            let assert_turned = |what: &str, auto: &ContourSet, manual: &ContourSet| {
                let manual = transform_region(manual, turn).unwrap();
                let off = auto.difference(&manual).unwrap().area()
                    + manual.difference(auto).unwrap().area();
                assert!(off < 0.1, "{case} {what}: {off} mm2 differ");
            };
            assert_eq!(auto.layer_definitions.len(), manual.layer_definitions.len());
            for layer in &manual.layer_definitions {
                let name = manual.resolve(layer.name);
                let image = |design: &Design| {
                    let layer = design.layer_id(name).unwrap();
                    design
                        .composed_layer_image(layer, ArtworkScope::ArrayFlattened, resolution)
                        .unwrap()
                };
                assert_turned(name, &image(&auto), &image(&manual));
            }
            let material = |design: &Design| {
                let profile = design.array_fabrication_profile(resolution).unwrap();
                let region = |contours| {
                    ContourSet::from_contours(contours, FillRule::NonZero, resolution).unwrap()
                };
                region(&profile.array_outlines.concat())
                    .difference(&region(&profile.material_removal))
                    .unwrap()
            };
            assert_turned("profile", &material(&auto), &material(&manual));
        }
        sheets.push((sheet.name(), width, height, grid.0, grid.1));
    }
    assert_eq!(
        plans
            .iter()
            .map(|row| (
                row.sheet,
                row.width_mm,
                row.height_mm,
                row.columns,
                row.rows
            ))
            .collect::<Vec<_>>(),
        sheets
    );
}

#[test]
fn auto_create_derives_board_margin_from_courtyard_overhang() {
    // The margin grows by the overhang on each side, however large.
    for (courtyard, expected, repeats, boards) in [
        (
            board_fixture_with_courtyard_mm(-2.0, -1.0, 14.0, 12.0),
            BoardMarginMm::new(7.0, 6.0, 6.0, 7.0),
            [
                r#"stepRef="board_cell" x="11" y="6.5" nx="2" ny="4" dx="26" dy="23""#,
                r#"stepRef="board" x="7" y="6" nx="1" ny="1" dx="0" dy="0""#,
            ],
            8,
        ),
        (
            board_fixture_with_courtyard_mm(0.0, 0.0, 32.0, 10.0),
            BoardMarginMm::new(5.0, 24.0, 5.0, 5.0),
            [r#"stepRef="board_cell""#, r#"stepRef="board""#],
            6,
        ),
    ] {
        let ipc = Ipc2581::parse(&courtyard).unwrap();
        let board = primary_board_layout(&ipc, Resolution::default()).unwrap();
        let margin = auto_board_margin(&ipc, &board.design, board.bbox).unwrap();
        assert_eq!(margin, expected);

        let xml = create_auto_board_array_xml(&courtyard, None).unwrap();
        for repeat in repeats {
            assert!(xml.contains(&format!("<StepRepeat {repeat}")), "{repeat}");
        }
        let layout = geometry::extract_layout(&Ipc2581::parse(&xml).unwrap()).unwrap();
        assert_eq!(pcb_ir::dialects::ipc::board_instance_count(&layout), boards);
    }
}

#[test]
fn auto_create_allows_large_leftover_edge_rails() {
    let xml =
        create_auto_board_array_xml(&board_fixture_with_mask_bbox_mm(124.0, 110.0), None).unwrap();

    assert!(xml.contains(
        r#"<StepRepeat stepRef="board_cell" x="38" y="14" nx="1" ny="1" dx="134" dy="120" angle="0.00" mirror="false"/>"#
    ));

    assert_array(&xml, 148.0, 210.0, 1);
}

#[test]
fn auto_create_falls_back_to_minimum_single_board_panel_when_a3_does_not_fit() {
    let xml =
        create_auto_board_array_xml(&board_fixture_with_mask_bbox_mm(410.0, 10.0), None).unwrap();

    for expected in [
        r#"<StepRepeat stepRef="board_cell" x="5" y="5" nx="1" ny="1" dx="420" dy="20" angle="0.00" mirror="false"/>"#,
        r#"<StepRepeat stepRef="board" x="5" y="5" nx="1" ny="1" dx="0" dy="0" angle="0.00" mirror="false"/>"#,
        r#"<NonstandardAttribute name="diode.panelize.mode" type="STRING" value="auto_minimum_panel"/>"#,
    ] {
        assert!(xml.contains(expected), "{expected}");
    }

    assert_array(&xml, 430.0, 30.0, 1);
}

#[test]
fn auto_create_requested_sheet_still_errors_when_sheet_does_not_fit() {
    let error = create_auto_board_array_xml(
        &board_fixture_with_mask_bbox_mm(278.0, 278.0),
        Some(AutoSheetSize::A4),
    )
    .unwrap_err();

    assert!(error.to_string().contains("cannot fit in A4"));
}

#[test]
fn creates_board_array_with_asymmetric_edge_rails() {
    let xml = create_board_array_xml(
        &board_fixture_mm(),
        &options(
            6,
            6,
            board_margin(5.0, 5.0),
            BoardMarginMm::new(8.0, 6.0, 5.0, 7.0),
        ),
    )
    .unwrap();

    assert!(xml.contains(
        r#"<StepRepeat stepRef="board_cell" x="7" y="5" nx="6" ny="6" dx="15" dy="15" angle="0.00" mirror="false"/>"#
    ));

    assert_array(&xml, 103.0, 103.0, 36);
}

#[test]
fn created_board_array_vcuts_flow_to_svg_and_gerber() {
    let resolution = Resolution::default();

    let xml = create_board_array_xml(&board_fixture_mm(), &six_by_six()).unwrap();
    let ipc = Ipc2581::parse(&xml).unwrap();
    let accessor = IpcAccessor::new(&ipc);

    let svg =
        crate::board_array::render_board_array_overview_svg(&accessor, &design(&ipc), resolution)
            .unwrap()
            .unwrap();
    // Guides draw in their own layer at the score lines' own width.
    assert!(svg.contains("<g fill='#dc2626' stroke='#dc2626' opacity='1'>"));
    assert!(
        svg.matches("stroke-width='0.12' stroke-linecap='round'")
            .count()
            > 24
    );
    let viewbox = svg_viewbox(&svg);
    assert!(viewbox.0 + viewbox.2 > 100.0);
    // The overview draws world y up under one flip group, so the viewBox
    // starts at the negated top edge.
    assert!(-viewbox.1 > 100.0);
    assert_eq!(
        pcb_ir::dialects::ipc::board_array_vscore_lines(&design(&ipc))
            .unwrap()
            .len(),
        24
    );

    let package = manufacturing_package(&ipc, ArtworkScope::ArrayFlattened).unwrap();

    let vcut = gerber(&package, "V_Cut.gbr").unwrap();
    assert!(vcut.contains("%TF.FileFunction,Vcut*%"));
    assert!(vcut.contains("%TF.Part,Array*%"));
    assert!(vcut.contains("%TA.AperFunction,Other,Vcut*%"));
    assert!(!vcut.contains("G36*"));
    assert!(vcut.matches("D01*").count() > 24);

    let board_package = manufacturing_package(&ipc, ArtworkScope::Board).unwrap();
    assert!(gerber(&board_package, "V_Cut.gbr").is_none());
}

#[test]
fn vscore_rejects_reliefs_that_release_the_board() {
    let diamond = r#"<PolyBegin x="5" y="0"/>
        <PolyStepSegment x="10" y="5"/>
        <PolyStepSegment x="5" y="10"/>
        <PolyStepSegment x="0" y="5"/>
        <PolyStepSegment x="5" y="0"/>"#;
    let xml = board_fixture(TOP_LAYER, "", diamond, "");
    for balance in [false, true] {
        let err = create_board_array(
            &xml,
            &six_by_six(),
            balance,
            Separation::VScore,
            BoardSerial::Area,
            Resolution::default(),
        )
        .unwrap_err();
        use pcb_ir::dialects::ipc::relief::VScoreReliefError;
        assert!(
            matches!(
                err.downcast_ref::<VScoreReliefError>(),
                Some(VScoreReliefError::DisconnectedStock { pieces: 37 })
            ),
            "{err:#}"
        );
    }
}

#[test]
fn created_board_array_profile_gerber_derives_vscore_reliefs() {
    let resolution = Resolution::default();

    let rounded_corner = r#"<PolyBegin x="0" y="0"/>
        <PolyStepSegment x="10" y="0"/>
        <PolyStepSegment x="10" y="10"/>
        <PolyStepSegment x="4" y="10"/>
        <PolyStepCurve x="0" y="6" centerX="4" centerY="6" clockwise="false"/>
        <PolyStepSegment x="0" y="0"/>"#;
    let xml = create_board_array_xml(
        &board_fixture(TOP_LAYER, "", rounded_corner, ""),
        &six_by_six(),
    )
    .unwrap();

    assert!(!xml.contains("<SlotCavity"));

    let ipc = Ipc2581::parse(&xml).unwrap();
    let layout = geometry::extract_layout(&ipc).unwrap();
    let fabrication_profile = pcb_ir::dialects::ipc::board_array_fabrication_profile(
        &design(&ipc),
        &layout,
        &pcb_ir::dialects::ipc::board_array_vscore_lines(&design(&ipc)).unwrap(),
        resolution,
    )
    .unwrap();
    assert_eq!(
        fabrication_profile.purpose,
        pcb_ir::dialects::ipc::LayoutPurpose::Product
    );
    assert!(fabrication_profile.assembly_panel_outlines.is_empty());

    let package = manufacturing_package(&ipc, ArtworkScope::ArrayFlattened).unwrap();
    let vcut = gerber(&package, "V_Cut.gbr").unwrap();
    assert!(!vcut.contains("G36*"));
    assert!(gerber(&package, "Edge_Cuts.gm1").is_none());
    let profile = gerber(&package, "Board_Array_Profile.gm1").unwrap();
    assert!(profile.contains("%TF.FileFunction,Profile,NP*%"));
    assert!(profile.contains("%TF.Part,Array*%"));
    assert!(profile.contains("%TA.AperFunction,Profile*%"));
    assert!(profile.contains("%ADD10C,0.05*%"));
    assert!(!profile.contains("%ADD11C,1*%"));
    assert!(!profile.contains("G36*"));
    assert!(
        profile.matches("D01*").count()
            > pcb_ir::dialects::ipc::board_array_vscore_lines(&design(&ipc))
                .unwrap()
                .len(),
        "routed reliefs should emit closed contour strokes, not only the V-cut guide lines"
    );
    gerberx2::GerberX2::parse(profile).unwrap();
}

#[test]
fn board_array_creation_drops_source_board_outline_layer_features() {
    let layers = format!(
        r#"{SURFACE_LAYERS}
  <Layer name="Edge.Cuts" layerFunction="BOARD_OUTLINE" side="ALL" polarity="POSITIVE"/>"#
    );
    let features = line_feature("TOP", (1.0, 1.0), (5.0, 1.0), 0.2)
        + &line_feature("Edge.Cuts", (0.0, 0.0), (40.0, 0.0), 0.05);
    let input = board_fixture(
        &layers,
        r#"<LayerRef name="Edge.Cuts"/>"#,
        &rectangle(0.0, 0.0, 40.0, 40.0),
        &features,
    );
    let xml = create_board_array_xml(
        &input,
        &options(2, 2, board_margin(5.0, 5.0), BoardMarginMm::all(5.0)),
    )
    .unwrap();

    assert!(xml.contains(r#"<LayerFeature layerRef="TOP">"#));
    assert!(!xml.contains(r#"<LayerRef name="Edge.Cuts""#));
    assert!(!xml.contains(r#"<Layer name="Edge.Cuts""#));
    assert!(!xml.contains(r#"<LayerFeature layerRef="Edge.Cuts">"#));

    let ipc = Ipc2581::parse(&xml).unwrap();
    let package = manufacturing_package(&ipc, ArtworkScope::ArrayFlattened).unwrap();
    assert!(gerber(&package, "Edge_Cuts.gm1").is_none());
    assert!(gerber(&package, "Board_Array_Profile.gm1").is_some());
}

#[test]
fn board_array_creation_preserves_board_target_geometry() {
    let input = board_fixture_with_top_line_mm();
    let before_ipc = Ipc2581::parse(&input).unwrap();
    let before = geometry::extract_layer_for_view(
        &before_ipc,
        "TOP",
        ArtworkScope::Board,
        Resolution::default(),
    )
    .unwrap();

    let xml = create_board_array_xml(&input, &six_by_six()).unwrap();
    let after_ipc = Ipc2581::parse(&xml).unwrap();
    let after = geometry::extract_layer_for_view(
        &after_ipc,
        "TOP",
        ArtworkScope::Board,
        Resolution::default(),
    )
    .unwrap();

    assert_eq!(before.features.len(), after.features.len());
    assert_eq!(before.arena.paths.len(), after.arena.paths.len());
    assert_eq!(before.arena.contours.len(), after.arena.contours.len());
    assert_eq!(before.arena.cmds, after.arena.cmds);

    for (before_feature, after_feature) in before.features.iter().zip(&after.features) {
        assert_eq!(before_feature.kind, after_feature.kind);
        assert_eq!(before_feature.bucket, after_feature.bucket);
        assert_eq!(before_feature.polarity, after_feature.polarity);
        assert_intent_eq(
            &before_ipc,
            &after_ipc,
            &before_feature.intent,
            &after_feature.intent,
        );
        assert_eq!(before_feature.fiducial_kind, after_feature.fiducial_kind);
        assert_eq!(before_feature.bbox, after_feature.bbox);
        assert_eq!(before_feature.paths.count, after_feature.paths.count);
    }
}

#[test]
fn generated_array_geometry_writes_fiducials_and_nonplated_holes() {
    // Boards this small carry no tooling of the array's own.
    let input = board_fixture(SURFACE_LAYERS, "", &rectangle(-2.0, -3.0, 8.0, 7.0), "");
    let ipc = Ipc2581::parse(&input).unwrap();
    let mut spec = manual_spec(&ipc, &six_by_six(), Separation::VScore);

    spec.generated_geometry.add_layer_feature(
        GeneratedFeatureScope::Array,
        "TOP",
        round_fiducial_features(IpcFiducialKind::Global, [(12.5, 12.5)], 1.0),
    );
    spec.generated_geometry.add_layer_feature(
        GeneratedFeatureScope::Array,
        "F.Mask",
        round_fiducial_features(IpcFiducialKind::Global, [(12.5, 12.5)], 2.0),
    );
    spec.generated_geometry.layers.push(GeneratedLayer {
        name: "Array_Drill".to_string(),
        layer_function: LayerFunction::Drill,
        side: Side::All,
        span: None,
    });
    spec.generated_geometry.add_layer_feature(
        GeneratedFeatureScope::Array,
        "Array_Drill",
        round_nonplated_hole_features([(20.0, 20.0)], 2.0),
    );
    spec.content_layer_refs = content_layer_refs(
        &ipc,
        &spec.generated_geometry,
        &spec.board_outline_layer_names,
    );

    let xml = write_board_array_xml(&input, &spec).unwrap();

    for expected in [
        r#"<LayerRef name="F.Mask"/>"#,
        r#"<LayerRef name="Array_Drill"/>"#,
        r#"<Layer name="Array_Drill" layerFunction="DRILL" side="ALL" polarity="POSITIVE"/>"#,
    ] {
        assert!(xml.contains(expected), "{expected}");
    }
    assert_eq!(xml.matches("<GlobalFiducial>").count(), 2);
    for expected in [
        r#"<Circle diameter="1"/>"#,
        r#"<Circle diameter="2"/>"#,
        r#"diameter="2" platingStatus="NONPLATED""#,
        r#"x="20" y="20""#,
    ] {
        assert!(xml.contains(expected), "{expected}");
    }

    let parsed = Ipc2581::parse(&xml).unwrap();
    let top = geometry::extract_layer_for_view(
        &parsed,
        "TOP",
        ArtworkScope::ArrayFlattened,
        Resolution::default(),
    )
    .unwrap();
    assert!(top.features.iter().any(|feature| {
        feature.intent.role == FeatureRole::Fiducial
            && feature.fiducial_kind == FiducialKind::Global
    }));

    let drill = geometry::extract_layer_for_view(
        &parsed,
        "Array_Drill",
        ArtworkScope::ArrayFlattened,
        Resolution::default(),
    )
    .unwrap();
    assert_eq!(drill.features.len(), 1);
    assert_eq!(drill.features[0].kind, FeatureKind::Hole);
    assert_eq!(drill.features[0].bucket, FeatureBucket::Cutout);
    assert_eq!(drill.features[0].intent.domain, FeatureDomain::Drill);
    assert_eq!(drill.features[0].intent.role, FeatureRole::Hole);
    assert_eq!(drill.features[0].intent.operation, FeatureOperation::Drill);
    assert_eq!(drill.features[0].intent.plating, PlatingKind::NonPlated);

    let package = manufacturing_package(&parsed, ArtworkScope::ArrayFlattened).unwrap();
    let top = gerber(&package, "F_Cu.gtl").unwrap();
    let mask = gerber(&package, "F_Mask.gts").unwrap();
    let drill = gerber(&package, "NPTH.drl").unwrap();

    assert!(top.contains("%TA.AperFunction,FiducialPad,Global*%"));
    assert!(mask.contains("%TA.AperFunction,Material*%"));
    assert!(!mask.contains("%TA.AperFunction,FiducialPad"));
    assert!(drill.contains("; #@! TF.FileFunction,NonPlated"));
    assert!(drill.contains("; #@! TA.AperFunction,NonPlated,NPTH,ComponentDrill"));
    assert!(drill.contains("X20.0Y20.0"));
    assert!(!top.contains("%TA.AperFunction,Other,Drill*%"));
    assert!(!mask.contains("%TA.AperFunction,Other,Drill*%"));
}

#[test]
fn explicit_copper_balance_region_round_trips_as_panel_geometry() {
    let resolution = Resolution::default();

    let input = board_fixture_with_top_line_mm();
    let ipc = Ipc2581::parse(&input).unwrap();
    let mut spec = manual_spec(&ipc, &six_by_six(), Separation::VScore);
    let safe_region = ContourSet::rectangle(
        BBox::new(Point::new(0.0, 10.0), Point::new(5.0, 90.0)),
        resolution,
    );

    let existing = ContourSet::empty(Resolution::default());
    let layers = [SpatialCopperBalanceLayerRequest {
        safe_region: &safe_region,
        existing_copper: &existing,
        density_domain: &safe_region,
        target_density: 0.70,
        stack_weight_mm2: 0.0,
    }];
    let balance = generate_spatial_dense_copper_balance(
        DenseCopperBalanceProfile::V1,
        SpatialCopperBalanceRequest {
            panel_region: &safe_region,
            lattice_origin: Point::new(50.0, 50.0),
            layers: &layers,
        },
    )
    .unwrap()
    .layers
    .pop()
    .unwrap();
    let features = balance_features(&balance).unwrap();
    let polyline_count = features
        .web
        .iter()
        .filter(|feature| matches!(feature, SetFeature::Stroke(_)))
        .count();
    let features = features.into_layer_features("TOP");
    spec.generated_geometry.layer_features.extend(
        features
            .into_iter()
            .map(|feature| (GeneratedFeatureScope::Array, feature)),
    );
    assert!(matches!(
        balance.solution.mode,
        DenseCopperBalanceMode::Perforated { .. }
    ));
    assert!(polyline_count > 0);

    let xml = write_board_array_xml(&input, &spec).unwrap();
    assert!(!xml.contains(r#"<Set polarity="NEGATIVE">"#));
    assert!(xml.contains(
        r#"<NonstandardAttribute name="diode.copper_balance" type="STRING" value="web"/>"#
    ));
    assert!(xml.matches("<Polyline>").count() >= polyline_count);

    let parsed = Ipc2581::parse(&xml).unwrap();
    assert_eq!(xml.matches("<EntryUser").count(), 0);

    let mut top = geometry::extract_layer_for_view(
        &parsed,
        "TOP",
        ArtworkScope::ArrayFlattened,
        Resolution::default(),
    )
    .unwrap();
    pcb_ir::dialects::ipc::process::expand_feature_placement_groups(&mut top);
    let copper_balance = |feature: &pcb_ir::dialects::ipc::Feature| {
        top.feature_set(feature)
            .is_some_and(|set| set.copper_balance)
    };
    assert!(
        top.features
            .iter()
            .filter(|feature| feature.source_step_kind == LayoutStepKind::Panel
                && !feature.is_fiducial())
            .all(copper_balance)
    );
    // All balancing features are positive strokes and the filled rim; paint
    // them into one region.
    let round_trip = top
        .features
        .iter()
        .filter(|feature| {
            feature.source_step_kind == LayoutStepKind::Panel && copper_balance(feature)
        })
        .fold(ContourSet::empty(resolution), |image, feature| {
            assert_eq!(feature.polarity, pcb_ir::geom::Polarity::Dark);
            let paint = ContourSet::from_painted_paths(
                &top.arena,
                feature.paths.slice(&top.arena.paths),
                resolution,
            )
            .unwrap();
            image.union(&paint).unwrap()
        });

    assert!(!round_trip.is_empty());
    assert!(
        (round_trip.area() - balance.solution.generated_area_mm2).abs()
            <= balance.solution.generated_area_mm2 * 5e-4,
        "IPC area {}, source area {}",
        round_trip.area(),
        balance.solution.generated_area_mm2
    );

    let package = manufacturing_package(&parsed, ArtworkScope::ArrayFlattened).unwrap();
    let top_gerber = gerber(&package, "F_Cu.gtl").unwrap();
    // Perforated balancing emits standard round-aperture D01 draws and a
    // G36/G37 rim region: no macros, no aperture blocks, no clear polarity.
    assert!(top_gerber.contains("G36*"));
    assert!(top_gerber.contains("G37*"));
    assert!(top_gerber.contains("%SRX"));
    assert!(top_gerber.contains("%TA.AperFunction,CopperBalancing*%"));
    assert!(top_gerber.contains("D01*"));
    // Manufacturing Gerbers expand array hierarchy for broad CAM compatibility.
    assert!(!top_gerber.contains("%ABD"));
    assert!(!top_gerber.contains("%AM"));
    assert!(!top_gerber.contains("%LPC*%"));

    // The composed Gerber image must match the composed IPC image.
    let ipc_copper = {
        let imported =
            pcb_ir::import::ipc2581::import_design(&parsed, Resolution::default()).unwrap();
        imported.composed_layer_image(
            imported.layer_id("TOP").unwrap(),
            pcb_ir::dialects::ipc::ArtworkScope::ArrayFlattened,
            resolution,
        )
    }
    .unwrap();
    let parsed_gerber = gerberx2::GerberX2::parse(top_gerber).unwrap();
    let gerber_copper = pcb_ir::dialects::artwork::compose_layer_image(
        &gerberx2::geometry::extract_document(&parsed_gerber, resolution.accuracy).unwrap(),
        resolution,
    )
    .unwrap();
    assert!(
        (gerber_copper.area() - ipc_copper.area()).abs() <= ipc_copper.area() * 1e-3,
        "Gerber area {}, IPC area {}",
        gerber_copper.area(),
        ipc_copper.area()
    );
}

#[test]
fn board_array_creation_adds_default_tooling_at_single_column_min_width() {
    let input = board_fixture_with_mask_bbox_mm(28.0, 40.0);
    let xml = create_board_array_xml(
        &input,
        &options(1, 1, board_margin(5.0, 0.0), edge_rail(18.5, 15.0)),
    )
    .unwrap();

    let ipc = Ipc2581::parse(&xml).unwrap();
    let step = array_step(&ipc);
    let tooling_holes = holes_on_layer(&ipc, step, TOOLING_HOLE_LAYER_BASE_NAME);
    let corner_holes = holes_with_diameter(&tooling_holes, CORNER_TOOLING_HOLE_DIAMETER_MM);
    let rail_holes = holes_with_diameter(&tooling_holes, TOOLING_HOLE_DIAMETER_MM);

    assert_two_sided_fiducials(
        &ipc,
        step,
        IpcFiducialKind::Global,
        &[(29.0, 66.15), (41.0, 66.15), (33.0, 3.85), (37.0, 3.85)],
        &[(30.0, 66.15), (40.0, 66.15), (32.0, 3.85), (38.0, 3.85)],
    );
    assert_eq!(corner_holes.len(), 4);
    assert_eq!(rail_holes.len(), 4);
    assert!(
        tooling_holes
            .iter()
            .all(|hole| hole.plating_status == PlatingStatus::NonPlated)
    );
    assert_corner_holes(&corner_holes, 70.0, 70.0);
    assert_points_close(
        hole_points(&rail_holes),
        vec![(23.5, 67.5), (46.5, 67.5), (27.5, 2.5), (42.5, 2.5)],
    );

    let package = manufacturing_package(&ipc, ArtworkScope::ArrayFlattened).unwrap();
    assert_fiducial_gerbers(&package, "Global");
}

#[test]
fn board_array_creation_rejects_missing_bottom_soldermask_for_fiducials() {
    let input = board_fixture_with_mask_bbox_mm(40.0, 30.0).replace(
        r#"  <Layer name="B.Mask" layerFunction="SOLDERMASK" side="BOTTOM" polarity="POSITIVE"/>
"#,
        "",
    );
    let error = create_board_array_xml(
        &input,
        &options(1, 1, board_margin(5.0, 5.0), BoardMarginMm::all(20.0)),
    )
    .unwrap_err();

    assert!(
        format!("{error:#}")
            .contains("missing bottom solder-mask layer required for two-sided surface features"),
        "{error:#}"
    );
}

#[test]
fn board_array_creation_uses_declared_surface_layers_regardless_of_name() {
    let input = board_fixture_with_mask_bbox_mm(40.0, 30.0)
        .replace(r#"name="TOP""#, r#"name="front-signal""#)
        .replace(r#"name="F.Mask""#, r#"name="front-coating""#)
        .replace(r#"name="BOTTOM""#, r#"name="rear-signal""#)
        .replace(r#"name="B.Mask""#, r#"name="rear-coating""#);
    let xml = create_board_array_xml(
        &input,
        &options(1, 1, board_margin(5.0, 5.0), BoardMarginMm::all(20.0)),
    )
    .unwrap();

    let ipc = Ipc2581::parse(&xml).unwrap();
    let step = array_step(&ipc);
    for layer_name in [
        "front-signal",
        "front-coating",
        "rear-signal",
        "rear-coating",
    ] {
        assert_eq!(fiducials_on_layer(&ipc, step, layer_name).len(), 4);
    }
}

#[test]
fn board_array_creation_adds_default_tooling_at_multi_column_min_width() {
    let input = board_fixture_with_mask_bbox_mm(13.0, 40.0);
    let xml = create_board_array_xml(
        &input,
        &options(2, 1, board_margin(5.0, 0.0), edge_rail(18.0, 16.0)),
    )
    .unwrap();

    let ipc = Ipc2581::parse(&xml).unwrap();
    let step = array_step(&ipc);
    let top_fiducials = fiducials_on_layer(&ipc, step, "TOP");
    let mask_fiducials = fiducials_on_layer(&ipc, step, "F.Mask");
    let tooling_holes = holes_on_layer(&ipc, step, TOOLING_HOLE_LAYER_BASE_NAME);
    let corner_holes = holes_with_diameter(&tooling_holes, CORNER_TOOLING_HOLE_DIAMETER_MM);
    let rail_holes = holes_with_diameter(&tooling_holes, TOOLING_HOLE_DIAMETER_MM);

    assert_eq!(top_fiducials.len(), 4);
    assert_eq!(mask_fiducials.len(), 4);
    assert_eq!(corner_holes.len(), 4);
    assert_eq!(rail_holes.len(), 4);
    assert_corner_holes(&corner_holes, 72.0, 72.0);
    assert_points_close(
        fiducial_points(&top_fiducials),
        vec![(28.5, 68.15), (43.5, 68.15), (32.5, 3.85), (39.5, 3.85)],
    );
    assert_points_close(
        hole_points(&rail_holes),
        vec![(23.0, 69.5), (49.0, 69.5), (27.0, 2.5), (45.0, 2.5)],
    );
    // The array is scored along every board edge, through the rails. No
    // fiducial's mask opening may reach a score line, on either side.
    let score_x = [20.5, 33.5, 38.5, 51.5];
    for line in score_x {
        assert!(xml.contains(&format!(
            r#"<Line startX="{line}" startY="0" endX="{line}" endY="72">"#
        )));
    }
    for layer in ["TOP", "BOTTOM"] {
        for (x, _) in fiducial_points(&fiducials_on_layer(&ipc, step, layer)) {
            for line in score_x {
                assert!(
                    (x - line).abs() + 1e-9 >= FIDUCIAL_MASK_OPENING_DIAMETER_MM / 2.0,
                    "{layer} fiducial at x={x} reaches the score line at x={line}"
                );
            }
        }
    }
}

#[test]
fn rail_tooling_needs_room_between_the_score_lines_of_an_outer_board() {
    // 12 mm is the deepest fiducial inset: there it would sit on the score
    // line along the far edge of the outer board.
    let grid = |board_width_mm| ArrayGrid {
        columns: 2,
        rows: 1,
        board_width_mm,
        board_height_mm: 10.0,
        margin_x_mm: 20.5,
        margin_y_mm: 15.0,
        pitch_x_mm: board_width_mm + 5.0,
        pitch_y_mm: 10.0,
        array_width_mm: 2.0 * board_width_mm + 46.0,
        array_height_mm: 40.0,
    };
    assert_eq!(board_array_tooling_rails(&grid(12.0)), None);
    assert_eq!(board_array_tooling_rails(&grid(12.99)), None);
    assert_eq!(
        board_array_tooling_rails(&grid(13.0)),
        Some(RailPair::TopBottom)
    );
}

#[test]
fn board_array_creation_places_array_tooling_on_left_right_for_landscape_arrays() {
    let input = board_fixture_with_mask_bbox_mm(40.0, 28.0);
    let xml = create_board_array_xml(
        &input,
        &options(1, 1, board_margin(5.0, 0.0), edge_rail(15.0, 21.0)),
    )
    .unwrap();

    let ipc = Ipc2581::parse(&xml).unwrap();
    let step = array_step(&ipc);
    let top_fiducials = fiducials_on_layer(&ipc, step, "TOP");
    let tooling_holes = holes_on_layer(&ipc, step, TOOLING_HOLE_LAYER_BASE_NAME);
    let corner_holes = holes_with_diameter(&tooling_holes, CORNER_TOOLING_HOLE_DIAMETER_MM);
    let rail_holes = holes_with_diameter(&tooling_holes, TOOLING_HOLE_DIAMETER_MM);

    assert_eq!(top_fiducials.len(), 4);
    assert_eq!(corner_holes.len(), 4);
    assert_eq!(rail_holes.len(), 4);
    assert_corner_holes(&corner_holes, 75.0, 70.0);
    assert_points_close(
        fiducial_points(&top_fiducials),
        vec![(3.85, 41.0), (3.85, 29.0), (71.15, 37.0), (71.15, 33.0)],
    );
    assert_points_close(
        hole_points(&rail_holes),
        vec![(2.5, 46.5), (2.5, 23.5), (72.5, 42.5), (72.5, 27.5)],
    );
}

#[test]
fn board_array_tooling_falls_back_to_the_other_rail_pair() {
    let input = board_fixture_with_mask_bbox_mm(12.99, 40.0);
    let xml = create_board_array_xml(
        &input,
        &options(2, 1, board_margin(5.0, 0.0), edge_rail(18.5, 20.0)),
    )
    .unwrap();

    let ipc = Ipc2581::parse(&xml).unwrap();
    let step = array_step(&ipc);
    let top_fiducials = fiducials_on_layer(&ipc, step, "TOP");
    let tooling_holes = holes_on_layer(&ipc, step, TOOLING_HOLE_LAYER_BASE_NAME);
    let rail_holes = holes_with_diameter(&tooling_holes, TOOLING_HOLE_DIAMETER_MM);

    assert_points_close(
        fiducial_points(&top_fiducials),
        vec![(3.85, 52.0), (3.85, 28.0), (69.13, 48.0), (69.13, 32.0)],
    );
    assert_points_close(
        hole_points(&rail_holes),
        vec![(2.5, 57.5), (2.5, 22.5), (70.48, 53.5), (70.48, 26.5)],
    );
}

#[test]
fn auto_create_errors_when_rail_tooling_cannot_fit() {
    let input = board_fixture_with_mask_bbox_mm(10.0, 10.0);
    let error = create_auto_board_array_xml(&input, None).unwrap_err();
    assert!(
        format!("{error:#}").contains("cannot fit rail fiducials and tooling holes"),
        "{error:#}"
    );
}

#[test]
fn board_array_tooling_skips_when_no_rail_pair_fits() {
    let input = board_fixture_with_mask_bbox_mm(12.99, 27.99);
    let xml = create_board_array_xml(
        &input,
        &options(2, 1, board_margin(5.0, 0.0), edge_rail(18.5, 21.5)),
    )
    .unwrap();

    let ipc = Ipc2581::parse(&xml).unwrap();
    let step = array_step(&ipc);
    let fiducial_count = step
        .layer_features
        .iter()
        .flat_map(|layer_feature| layer_feature.fiducials())
        .count();
    let tooling_holes = holes_on_layer(&ipc, step, TOOLING_HOLE_LAYER_BASE_NAME);

    assert_eq!(fiducial_count, 0);
    assert!(
        tooling_holes
            .iter()
            .all(|hole| close(hole.diameter, CORNER_TOOLING_HOLE_DIAMETER_MM))
    );
    assert_corner_holes(&tooling_holes, 72.98, 70.99);
}

#[test]
fn board_array_creation_adds_board_cell_fiducials_on_top_bottom_margins() {
    let input = board_fixture_with_mask_bbox_mm(40.0, 30.0);
    let xml = create_board_array_xml(
        &input,
        &options(
            2,
            1,
            BoardMarginMm::new(5.0, 0.0, 5.0, 0.0),
            BoardMarginMm::all(15.0),
        ),
    )
    .unwrap();

    let ipc = Ipc2581::parse(&xml).unwrap();
    let cell = board_cell_step(&ipc);
    assert_two_sided_fiducials(
        &ipc,
        cell,
        IpcFiducialKind::Local,
        &[(3.0, 38.0), (37.0, 38.0), (7.0, 2.0), (33.0, 2.0)],
        &[(3.0, 38.0), (37.0, 38.0), (7.0, 2.0), (33.0, 2.0)],
    );

    let top = geometry::extract_layer_for_view(
        &ipc,
        "TOP",
        ArtworkScope::ArrayFlattened,
        Resolution::default(),
    )
    .unwrap();
    assert_eq!(
        top.features
            .iter()
            .filter(|feature| feature.fiducial_kind == FiducialKind::Local)
            .count(),
        8
    );

    let package = manufacturing_package(&ipc, ArtworkScope::ArrayFlattened).unwrap();
    assert_fiducial_gerbers(&package, "Local");
}

#[test]
fn board_cell_fiducials_follow_the_longer_board_side_with_room_for_them() {
    let none: &[(f64, f64)] = &[];
    for (board, (columns, rows), margin, rail, expected) in [
        // A tall board takes them in its left and right margins.
        (
            (30.0, 40.0),
            (1, 2),
            BoardMarginMm::new(0.0, 5.0, 0.0, 5.0),
            15.0,
            &[(2.0, 37.0), (2.0, 3.0), (38.0, 33.0), (38.0, 7.0)][..],
        ),
        // A single-board array carries them as well as its rail fiducials.
        (
            (40.0, 30.0),
            (1, 1),
            BoardMarginMm::all(5.0),
            15.0,
            &[(8.0, 38.0), (42.0, 38.0), (12.0, 2.0), (38.0, 2.0)],
        ),
        // A margin too narrow for them, then a board too short.
        (
            (40.0, 35.0),
            (2, 1),
            BoardMarginMm::new(4.99, 0.0, 4.99, 0.0),
            15.0,
            none,
        ),
        ((16.99, 16.99), (2, 1), BoardMarginMm::all(5.0), 30.0, none),
    ] {
        let xml = create_board_array_xml(
            &board_fixture_with_mask_bbox_mm(board.0, board.1),
            &options(columns, rows, margin, BoardMarginMm::all(rail)),
        )
        .unwrap();

        let ipc = Ipc2581::parse(&xml).unwrap();
        for layer in ["TOP", "F.Mask"] {
            let fiducials = fiducials_on_layer(&ipc, board_cell_step(&ipc), layer);
            assert_points_close(fiducial_points(&fiducials), expected.to_vec());
        }
        if (columns, rows) == (1, 1) {
            assert_eq!(fiducials_on_layer(&ipc, array_step(&ipc), "TOP").len(), 4);
        }
    }
}

#[test]
fn board_cell_repeat_places_the_board_by_its_datum() {
    let margin = BoardMarginMm::new(1.0, 2.0, 3.0, 4.0);
    for datum in [r#"x="0" y="0""#, r#"x="3" y="-1""#] {
        let input =
            board_fixture_mm().replace(r#"<Datum x="0" y="0"/>"#, &format!("<Datum {datum}/>"));
        let xml = create_board_array_xml(&input, &options(1, 1, margin, BoardMarginMm::all(30.0)))
            .unwrap();
        let layout = geometry::extract_layout(&Ipc2581::parse(&xml).unwrap()).unwrap();

        // The (-2, -3) board corner lands inside its rail and left/bottom margins.
        let board = layout
            .layout
            .instances
            .iter()
            .find(|instance| {
                layout.layout.steps[instance.child_step as usize].kind == LayoutStepKind::Board
            })
            .unwrap();
        assert_point_close(board.bbox.min, Point::new(34.0, 33.0));
        let read_back = pcb_ir::dialects::ipc::simple_board_array_layout(&layout)
            .and_then(|array| array.board_margin)
            .unwrap();
        assert_eq!(
            (
                read_back.top,
                read_back.right,
                read_back.bottom,
                read_back.left
            ),
            (1.0, 2.0, 3.0, 4.0),
            "Datum {datum}"
        );
    }

    // Mouse-bite tabs and holes are in the array Step, which the Datum must not move.
    let mouse_bite_array_step = |datum: &str| {
        let input = board_fixture_with_top_line_mm()
            .replace(r#"<Datum x="0" y="0"/>"#, &format!("<Datum {datum}/>"));
        let xml = create_board_array(
            &input,
            &options(2, 2, BoardMarginMm::all(5.0), BoardMarginMm::all(20.0)),
            false,
            Separation::MouseBite,
            BoardSerial::Area,
            Resolution::default(),
        )
        .unwrap()
        .xml;
        let start = xml.find(r#"<Step name="array""#).unwrap();
        let end = start + xml[start..].find("</Step>").unwrap();
        xml[start..end].to_string()
    };
    assert_eq!(
        mouse_bite_array_step(r#"x="0" y="0""#),
        mouse_bite_array_step(r#"x="3" y="-1""#)
    );
}

#[test]
fn writes_generated_board_array_values_in_cad_header_units() {
    let xml = create_board_array_xml(
        &board_fixture_with_mask_bbox_mm(1.0, 1.0).replace("MILLIMETER", "INCH"),
        &options(1, 1, board_margin(0.0, 0.0), BoardMarginMm::all(25.4)),
    )
    .unwrap();

    for expected in [
        r#"<PolyStepSegment x="0" y="2.88188976"/>"#,
        r#"<PolyStepCurve x="0.11811024" y="3" centerX="0.11811024" centerY="2.88188976" clockwise="true"/>"#,
        r#"<StepRepeat stepRef="board_cell" x="1" y="1" nx="1" ny="1" dx="1" dy="1" angle="0.00" mirror="false"/>"#,
        r#"<StepRepeat stepRef="board" x="0" y="0" nx="1" ny="1" dx="0" dy="0" angle="0.00" mirror="false"/>"#,
    ] {
        assert!(xml.contains(expected), "{expected}");
    }
}

#[test]
fn rejects_primary_panel_step() {
    let error = create_board_array_xml(
        &board_fixture_mm().replace(r#"type="BOARD""#, r#"type="PALLET""#),
        &options(1, 1, board_margin(0.0, 0.0), BoardMarginMm::all(5.0)),
    )
    .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("primary IPC-2581 step is already a board array")
    );
}

#[test]
fn rejects_options_outside_their_ranges() {
    let small = board_fixture_mm();
    let large = board_fixture_with_mask_bbox_mm(60.0, 60.0);
    let spaced = board_margin(5.0, 5.0);
    for (input, columns, rows, margin, rail, expected) in [
        (
            &small,
            11,
            1,
            board_margin(0.0, 0.0),
            5.0,
            "columns must be between 1 and 10; got 11",
        ),
        (
            &small,
            2,
            1,
            board_margin(4.99, 0.0),
            5.0,
            "horizontal board clearance must be 0 mm or at least 5 mm; got 4.99 mm",
        ),
        (
            &small,
            1,
            2,
            board_margin(0.0, 4.99),
            5.0,
            "vertical board clearance must be 0 mm or at least 5 mm; got 4.99 mm",
        ),
        (
            &small,
            1,
            1,
            board_margin(0.0, 0.0),
            0.0,
            "edge rail top must be between 5 and 30 mm; got 0 mm",
        ),
        (
            &small,
            3,
            2,
            spaced,
            5.0,
            "array width must be at least 70 mm; got 55 mm",
        ),
        (
            &small,
            4,
            2,
            spaced,
            5.0,
            "array height must be at least 70 mm; got 40 mm",
        ),
        (
            &large,
            7,
            1,
            spaced,
            5.0,
            "array width must be at most 420 mm; got 465 mm",
        ),
        (
            &large,
            1,
            7,
            spaced,
            5.0,
            "array height must be at most 420 mm; got 465 mm",
        ),
    ] {
        let options = options(columns, rows, margin, BoardMarginMm::all(rail));
        let error = create_board_array_xml(input, &options).unwrap_err();
        assert_eq!(error.to_string(), expected);
    }
}

fn board_margin(horizontal_gap_mm: f64, vertical_gap_mm: f64) -> BoardMarginMm {
    BoardMarginMm::new(
        vertical_gap_mm / 2.0,
        horizontal_gap_mm / 2.0,
        vertical_gap_mm / 2.0,
        horizontal_gap_mm / 2.0,
    )
}

fn edge_rail(horizontal_mm: f64, vertical_mm: f64) -> BoardMarginMm {
    BoardMarginMm::new(vertical_mm, horizontal_mm, vertical_mm, horizontal_mm)
}

fn svg_viewbox(svg: &str) -> (f64, f64, f64, f64) {
    let value = svg
        .split("viewBox='")
        .nth(1)
        .and_then(|rest| rest.split('\'').next())
        .expect("SVG should have a viewBox");
    let values = value
        .split_whitespace()
        .map(|part| part.parse::<f64>().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(values.len(), 4);
    (values[0], values[1], values[2], values[3])
}

fn assert_point_close(actual: Point, expected: Point) {
    assert!(
        (actual.x - expected.x).abs() < 1e-9 && (actual.y - expected.y).abs() < 1e-9,
        "expected {expected:?}, got {actual:?}"
    );
}

fn assert_intent_eq(
    before_ipc: &Ipc2581,
    after_ipc: &Ipc2581,
    before: &FeatureIntent,
    after: &FeatureIntent,
) {
    assert_eq!(before.domain, after.domain);
    assert_eq!(before.role, after.role);
    assert_eq!(before.operation, after.operation);
    assert_eq!(before.plating, after.plating);
    assert_eq!(before.side, after.side);
    assert_eq!(
        resolved_feature_span(before_ipc, before.span),
        resolved_feature_span(after_ipc, after.span)
    );
}

fn resolved_feature_span(ipc: &Ipc2581, span: FeatureSpan) -> String {
    match span {
        FeatureSpan::Unknown => "Unknown".to_string(),
        FeatureSpan::ThroughBoard => "ThroughBoard".to_string(),
        FeatureSpan::Layer(layer) => format!("Layer({})", ipc.resolve(layer)),
        FeatureSpan::FromTo { from, to } => format!(
            "FromTo({},{})",
            from.map(|layer| ipc.resolve(layer)).unwrap_or(""),
            to.map(|layer| ipc.resolve(layer)).unwrap_or("")
        ),
    }
}

fn close(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() < 1e-9
}

fn array_step(ipc: &Ipc2581) -> &ipc2581::types::ecad::Step {
    ipc.ecad()
        .unwrap()
        .cad_data
        .steps
        .iter()
        .find(|step| ipc.resolve(step.name) == "array")
        .unwrap()
}

fn board_cell_step(ipc: &Ipc2581) -> &ipc2581::types::ecad::Step {
    ipc.ecad()
        .unwrap()
        .cad_data
        .steps
        .iter()
        .find(|step| ipc.resolve(step.name) == "board_cell")
        .unwrap()
}

fn fiducials_on_layer<'a>(
    ipc: &'a Ipc2581,
    step: &'a ipc2581::types::ecad::Step,
    layer_name: &str,
) -> Vec<&'a Fiducial> {
    step.layer_features
        .iter()
        .filter(|layer_feature| ipc.resolve(layer_feature.layer_ref) == layer_name)
        .flat_map(|layer_feature| layer_feature.fiducials())
        .collect()
}

fn assert_two_sided_fiducials(
    ipc: &Ipc2581,
    step: &ipc2581::types::ecad::Step,
    kind: IpcFiducialKind,
    expected_top_points: &[(f64, f64)],
    expected_bottom_points: &[(f64, f64)],
) {
    for (layer_name, diameter_mm, expected_points) in [
        ("TOP", FIDUCIAL_COPPER_DIAMETER_MM, expected_top_points),
        (
            "F.Mask",
            FIDUCIAL_MASK_OPENING_DIAMETER_MM,
            expected_top_points,
        ),
        (
            "BOTTOM",
            FIDUCIAL_COPPER_DIAMETER_MM,
            expected_bottom_points,
        ),
        (
            "B.Mask",
            FIDUCIAL_MASK_OPENING_DIAMETER_MM,
            expected_bottom_points,
        ),
    ] {
        let fiducials = fiducials_on_layer(ipc, step, layer_name);
        assert_eq!(fiducials.len(), expected_points.len());
        assert!(fiducials.iter().all(|fiducial| fiducial.kind == kind));
        assert!(
            fiducials
                .iter()
                .all(|fiducial| close(fiducial_diameter(fiducial), diameter_mm))
        );
        assert_points_close(fiducial_points(&fiducials), expected_points.to_vec());
    }
}

fn assert_fiducial_gerbers(package: &ManufacturingPackage, kind: &str) {
    let attribute = format!("%TA.AperFunction,FiducialPad,{kind}*%");
    for filename in ["F_Cu.gtl", "B_Cu.gbl"] {
        assert!(
            gerber(package, filename).unwrap().contains(&attribute),
            "{filename} is missing {kind} fiducial metadata"
        );
    }
    for filename in ["F_Mask.gts", "B_Mask.gbs"] {
        let mask = gerber(package, filename).unwrap();
        assert!(mask.contains("%TA.AperFunction,Material*%"));
        assert!(!mask.contains("%TA.AperFunction,FiducialPad"));
    }
}

fn holes_on_layer<'a>(
    ipc: &'a Ipc2581,
    step: &'a ipc2581::types::ecad::Step,
    layer_name: &str,
) -> Vec<&'a Hole> {
    step.layer_features
        .iter()
        .filter(|layer_feature| ipc.resolve(layer_feature.layer_ref) == layer_name)
        .flat_map(|layer_feature| layer_feature.holes())
        .collect()
}

fn fiducial_diameter(fiducial: &Fiducial) -> f64 {
    match &fiducial.shape {
        FiducialShape::Primitive(StandardPrimitive::Circle(circle)) => circle.shape.diameter,
        _ => panic!("expected round fiducial"),
    }
}

fn fiducial_points(fiducials: &[&Fiducial]) -> Vec<(f64, f64)> {
    fiducials
        .iter()
        .map(|fiducial| (fiducial.location.x, fiducial.location.y))
        .collect()
}

fn hole_points(holes: &[&Hole]) -> Vec<(f64, f64)> {
    holes.iter().map(|hole| (hole.x, hole.y)).collect()
}

fn holes_with_diameter<'a>(holes: &[&'a Hole], diameter_mm: f64) -> Vec<&'a Hole> {
    holes
        .iter()
        .copied()
        .filter(|hole| close(hole.diameter, diameter_mm))
        .collect()
}

fn assert_corner_holes(holes: &[&Hole], array_width_mm: f64, array_height_mm: f64) {
    let inset = ARRAY_CORNER_TOOLING_HOLE_INSET_MM;
    assert_points_close(
        hole_points(holes),
        vec![
            (inset, inset),
            (array_width_mm - inset, inset),
            (array_width_mm - inset, array_height_mm - inset),
            (inset, array_height_mm - inset),
        ],
    );
}

fn assert_points_close(actual: Vec<(f64, f64)>, expected: Vec<(f64, f64)>) {
    let actual = sorted_points(actual);
    let expected = sorted_points(expected);
    assert_eq!(actual.len(), expected.len());
    for (actual, expected) in actual.iter().zip(&expected) {
        assert!(
            close(actual.0, expected.0) && close(actual.1, expected.1),
            "expected {expected:?}, got {actual:?}"
        );
    }
}

fn sorted_points(mut points: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    points.sort_by(|left, right| {
        left.1
            .total_cmp(&right.1)
            .then_with(|| left.0.total_cmp(&right.0))
    });
    points
}

const TOP_LAYER: &str =
    r#"  <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>"#;
const SURFACE_LAYERS: &str = r#"  <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
  <Layer name="F.Mask" layerFunction="SOLDERMASK" side="TOP" polarity="POSITIVE"/>
  <Layer name="BOTTOM" layerFunction="SIGNAL" side="BOTTOM" polarity="POSITIVE"/>
  <Layer name="B.Mask" layerFunction="SOLDERMASK" side="BOTTOM" polarity="POSITIVE"/>"#;

/// A millimeter board Step named "board" with `layers`, the steps of its
/// `profile` polygon and its `features`. Content references TOP and
/// `layer_ref`.
fn board_fixture(layers: &str, layer_ref: &str, profile: &str, features: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
<FunctionMode mode="FABRICATION"/>
<StepRef name="board"/>
<LayerRef name="TOP"/>
{layer_ref}
  </Content>
  <Ecad>
<CadHeader units="MILLIMETER"/>
<CadData>
{layers}
  <Step name="board" type="BOARD">
    <Datum x="0" y="0"/>
    <Profile>
      <Polygon>
{profile}
      </Polygon>
    </Profile>
{features}
  </Step>
</CadData>
  </Ecad>
</IPC-2581>"#
    )
}

fn rectangle(x0: f64, y0: f64, x1: f64, y1: f64) -> String {
    format!(
        r#"<PolyBegin x="{x0}" y="{y0}"/>
        <PolyStepSegment x="{x1}" y="{y0}"/>
        <PolyStepSegment x="{x1}" y="{y1}"/>
        <PolyStepSegment x="{x0}" y="{y1}"/>
        <PolyStepSegment x="{x0}" y="{y0}"/>"#
    )
}

fn line_feature(layer: &str, start: (f64, f64), end: (f64, f64), width: f64) -> String {
    format!(
        r#"<LayerFeature layerRef="{layer}">
      <Set polarity="POSITIVE">
        <Features>
          <Line startX="{}" startY="{}" endX="{}" endY="{}">
            <LineDesc lineWidth="{width}" lineEnd="ROUND"/>
          </Line>
        </Features>
      </Set>
    </LayerFeature>"#,
        start.0, start.1, end.0, end.1
    )
}

/// One copper layer under a board from (-2, -3) to (8, 7).
fn board_fixture_mm() -> String {
    board_fixture(TOP_LAYER, "", &rectangle(-2.0, -3.0, 8.0, 7.0), "")
}

fn schema_valid_board_fixture_mm() -> String {
    schema_valid(board_fixture_mm())
}

/// `board_fixture` with the header and history the schema requires.
fn schema_valid(xml: String) -> String {
    xml.replace(
        "  <Ecad>",
        r#"  <LogisticHeader>
    <Role id="Owner" roleFunction="SENDER"/>
    <Enterprise id="UNKNOWN" code="NONE"/>
    <Person name="UNKNOWN" enterpriseRef="UNKNOWN" roleRef="Owner"/>
  </LogisticHeader>
  <HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="KiCad EDA" lastChange="2026-01-01T00:00:00Z">
    <FileRevision fileRevisionId="1" comment="Initial export">
      <SoftwarePackage name="KiCad" revision="10.0.4" vendor="KiCad EDA">
        <Certification certificationStatus="SELFTEST"/>
      </SoftwarePackage>
    </FileRevision>
  </HistoryRecord>
  <Ecad name="board">"#,
    )
}

/// Both surfaces' copper and mask under a board from the origin.
fn board_fixture_with_mask_bbox_mm(width_mm: f64, height_mm: f64) -> String {
    let profile = rectangle(0.0, 0.0, width_mm, height_mm);
    board_fixture(SURFACE_LAYERS, "", &profile, "")
}

/// A 13 x 10 mm board under one courtyard rectangle.
fn board_fixture_with_courtyard_mm(x0: f64, y0: f64, x1: f64, y1: f64) -> String {
    let layers = format!(
        r#"{SURFACE_LAYERS}
  <Layer name="F.Courtyard" layerFunction="COURTYARD" side="TOP" polarity="POSITIVE"/>"#
    );
    let courtyard = format!(
        r#"<LayerFeature layerRef="F.Courtyard">
      <Set polarity="POSITIVE">
        <Features>
          <Polygon>
        {}
          </Polygon>
        </Features>
      </Set>
    </LayerFeature>"#,
        rectangle(x0, y0, x1, y1)
    );
    board_fixture(
        &layers,
        r#"<LayerRef name="F.Courtyard"/>"#,
        &rectangle(0.0, 0.0, 13.0, 10.0),
        &courtyard,
    )
}

/// A 13 x 10 mm board from (-2, -3) with one TOP trace.
fn board_fixture_with_top_line_mm() -> String {
    board_fixture(
        SURFACE_LAYERS,
        "",
        &rectangle(-2.0, -3.0, 11.0, 7.0),
        &line_feature("TOP", (0.0, 0.0), (5.0, 0.0), 0.2),
    )
}

fn step_block() -> (String, String) {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};

    // 2 x 2 mm block, local x=0..2, y=-2..0.
    let step = include_bytes!("../../../../pcb-gltf/tests/fixtures/authored-materials.step");
    let sha = hex::encode(Sha256::digest(step));
    let data =
        base64::engine::general_purpose::STANDARD.encode(zstd::encode_all(&step[..], 3).unwrap());
    (sha, data)
}

fn board_with_bodies(rects: &[(f64, f64, f64, f64)]) -> String {
    let (sha, data) = step_block();
    let mut components = String::new();
    for (i, &(x, y, right, top)) in rects.iter().enumerate() {
        let (sx, sy) = ((right - x) / 2.0, (top - y) / 2.0);
        components.push_str(&format!(
            r#"<Component refDes="J{i}" part="jack" layerRef="TOP" mountType="SMT">
          <NonstandardAttribute name="diode.model.0.sha256" type="STRING" value="{sha}"/>
          <NonstandardAttribute name="diode.model.0.scale" type="STRING" value="{sx},{sy},1"/>
          <Location x="{x}" y="{top}"/></Component>"#
        ));
    }
    board_fixture(
        SURFACE_LAYERS,
        "",
        &rectangle(0.0, 0.0, 13.0, 10.0),
        &components,
    )
    .replace(
        "<Datum",
        &format!(
            r#"<NonstandardAttribute name="diode.model.{sha}" type="STRING" value="{data}"/><Datum"#
        ),
    )
}

const RELIEF: placement::Preset = placement::Preset::new(true);

#[test]
fn relief_follows_the_mounting_face_independently_of_ipc_mirroring() {
    let xml = board_with_bodies(&[(5.0, 7.8, 7.0, 9.8)]);
    let cuts = |layer, mirror, rotation, location: &str, probe| {
        let xml = xml
            .replace("layerRef=\"TOP\"", &format!("layerRef=\"{layer}\""))
            .replace(
                r#"<Location x="5" y="9.8"/>"#,
                &format!(
                    r#"<Xform mirror="{mirror}" rotation="{rotation}"/><Location {location}/>"#
                ),
            );
        let ipc = Ipc2581::parse(&xml).unwrap();
        placement::place(&ipc, &RELIEF, None, Resolution::default())
            .unwrap()
            .slot
            .contains_point(probe)
    };
    let at = r#"x="5" y="9.8""#;
    let probe = Point::new(6.0, 11.7);
    assert!(!cuts("TOP", false, 0, at, probe));
    assert!(cuts("BOTTOM", false, 0, at, probe));
    // IPC mirror reflects X after rotation, so 180° + mirror flips Y.
    assert!(cuts("BOTTOM", true, 180, at, probe));
    assert!(cuts("TOP", true, 0, r#"x="7" y="9.8""#, probe));
    assert!(cuts(
        "BOTTOM",
        false,
        90,
        r#"x="0.2" y="4""#,
        Point::new(-1.7, 5.0)
    ));
}

#[test]
fn model_relief_uses_the_placed_body_without_repacking() {
    let (sha, data) = step_block();
    let xml = board_fixture_with_courtyard_mm(-3.0, 1.0, 2.0, 9.0)
        .replace("<Datum", &format!(r#"<NonstandardAttribute name="diode.model.{sha}" type="STRING" value="{data}"/><Datum"#))
        .replace("<LayerFeature", &format!(r#"<Component refDes="J1" part="jack" layerRef="BOTTOM" mountType="SMT">
          <NonstandardAttribute name="diode.model.0.sha256" type="STRING" value="{sha}"/>
          <NonstandardAttribute name="diode.model.0.scale" type="STRING" value="2,1,1"/>
          <NonstandardAttribute name="diode.model.0.offset_mm" type="STRING" value="1,0,0"/>
          <Xform mirror="true"/><Location x="1" y="6"/></Component><LayerFeature"#))
        .replace("<Set polarity", "<Set componentRef=\"J1\" polarity");
    let res = Resolution::default();
    let route = |xml: &str| {
        let ipc = Ipc2581::parse(xml).unwrap();
        let layout = primary_board_layout(&ipc, res).unwrap();
        let (options, _) =
            auto_board_array_options(&ipc, &layout.design, layout.bbox, None).unwrap();
        let placed = placement::place(&ipc, &RELIEF, Some(&options), res).unwrap();
        (options.board_margin_mm, placed.slot)
    };
    let (margin, slot) = route(&xml);
    // The 4.5 mm relief plus landing fits the automatic 8 mm left margin.
    // The shared rail is 8 + 5 - 4.5 - 1.4 mm wide.
    let report = placement::analyze(&xml, &RELIEF, res).unwrap();
    let width = report["placement"]["model"]["rail_width_mm"]
        .as_f64()
        .unwrap();
    assert!((width - 7.1).abs() < 0.01, "{width}");
    assert!(slot.contains_point(Point::new(-4.4, 5.0)));
    assert!(!slot.contains_point(Point::new(-4.6, 5.0)));
    assert!(!slot.contains_point(Point::new(-2.0, 2.0)));

    // The mirrored body starts 0.05 mm off the mounting face. Only the
    // nearer of these placements enters the half-millimetre clearance.
    for (z, cuts) in [(0.44, true), (0.46, false), (-8.0, false)] {
        let (same_margin, shifted) = route(&xml.replace("1,0,0\"/>", &format!("1,0,{z}\"/>")));
        assert_eq!(margin, same_margin);
        assert_eq!(shifted.contains_point(Point::new(-3.0, 5.0)), cuts);
    }
    // Both end faces lie outside the slab. The vertical walls still
    // enclose solid material all the way through the board.
    let spanning = xml
        .replace("2,1,1", "2,1,6")
        .replace("1,0,0\"/>", "1,0,-3\"/>");
    assert!(route(&spanning).1.contains_point(Point::new(-3.0, 5.0)));

    // Even a body ending inside the 1.4 mm slot needs its full clearance.
    let (_, shallow) = route(&xml.replace("2,1,1", "0.6,1,1"));
    assert!(shallow.contains_point(Point::new(-1.6, 5.0)));
    assert!(!shallow.contains_point(Point::new(-1.8, 5.0)));

    // A connector barrel can extend beyond a wholly interior courtyard.
    let interior = xml.replace(
        &rectangle(-3.0, 1.0, 2.0, 9.0),
        &rectangle(0.1, 1.0, 2.0, 9.0),
    );
    let (fixed, barrel) = route(&interior.replace("2,1,1", "1.5,1,1"));
    assert_eq!(fixed, BoardMarginMm::all(5.0));
    assert!(barrel.contains_point(Point::new(-3.4, 5.0)));
    assert!(!barrel.contains_point(Point::new(-3.6, 5.0)));
    assert!(
        create_auto_board_array(
            &interior,
            None,
            false,
            Separation::MouseBiteWithRelief,
            BoardSerial::Skip,
            None,
            res
        )
        .err()
        .unwrap()
        .to_string()
        .contains("margin left")
    );

    let dnp = xml.replace(
        "<Ecad",
        r#"<Bom name="assembly">
      <BomHeader revision="1" assembly="board"/>
      <BomItem OEMDesignNumberRef="jack" quantity="1" pinCount="2" category="ELECTRICAL">
        <RefDes name="J1" packageRef="jack" populate="false" layerRef="BOTTOM"/>
      </BomItem></Bom><Ecad"#,
    );
    let (dnp_margin, unpopulated) = route(&dnp);
    assert_eq!(margin, dnp_margin);
    assert!(!unpopulated.contains_point(Point::new(-2.0, 5.0)));

    let (missing_margin, missing) = route(&xml.replace(&data, "missing"));
    assert_eq!(margin, missing_margin);
    assert_eq!(missing.rings, unpopulated.rings);
}

fn assert_stackup_thickness(xml: &str, expected: f64) {
    let report = placement::analyze(xml, &RELIEF, Resolution::default()).unwrap();
    let placement = &report["placement"];
    assert_eq!(placement["thickness_source"], "stackup");
    let thickness = placement["model"]["thickness_mm"].as_f64().unwrap();
    assert!(
        (thickness - expected).abs() < 1e-6,
        "{thickness} != {expected}"
    );
}

fn assert_incomplete_stackup(xml: &str) {
    let err = placement::analyze(xml, &RELIEF, Resolution::default()).unwrap_err();
    assert!(err.to_string().contains("tab stiffness"), "{err}");
}

#[test]
fn single_sided_thickness_uses_foil_and_core_without_mask() {
    let layers = r#"<Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="MASK" layerFunction="SOLDERMASK" side="TOP" polarity="POSITIVE"/>
      <Layer name="CORE" layerFunction="DIELCORE" side="INTERNAL" polarity="POSITIVE"/>
      <Stackup name="single"><StackupGroup name="g">
        <StackupLayer layerOrGroupRef="MASK" thickness="0.02"/>
        <StackupLayer layerOrGroupRef="TOP" thickness="0.035"/>
        <StackupLayer layerOrGroupRef="CORE" thickness="1.565"/>
      </StackupGroup></Stackup>"#;
    let xml = board_fixture(layers, "", &rectangle(0.0, 0.0, 13.0, 10.0), "");
    let bottom = xml.replace("TOP", "BOTTOM").replace("1.565", "0.765");
    assert_stackup_thickness(&xml, 1.6);
    assert_stackup_thickness(&bottom, 0.8);
    assert_incomplete_stackup(&xml.replace(" thickness=\"0.035\"", ""));
    assert_incomplete_stackup(&xml.replace(" thickness=\"1.565\"", ""));
    assert_incomplete_stackup(&xml.replace(TOP_LAYER.trim(), SURFACE_LAYERS));
    let internal = xml.replace("<Stackup name=", r#"<Layer name="IN1" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/><Stackup name="#)
        .replace(r#"layerOrGroupRef="TOP""#, r#"layerOrGroupRef="IN1""#);
    assert_incomplete_stackup(&internal);
}

#[test]
fn thick_stackup_relief_uses_the_span_between_copper_surfaces() {
    // The tongue lies 2.57 to 2.95 mm below the top face, outside the
    // clearance band of a 1.6 mm board but inside a 3.2 mm board.
    let xml = board_with_bodies(&[(11.0, 3.0, 16.0, 7.0)])
        .replace(
            "2.5,2,1\"/>",
            r#"2.5,2,0.25"/>
          <NonstandardAttribute name="diode.model.0.offset_mm" type="STRING" value="0,0,-3"/>"#,
        )
        .replace(
            SURFACE_LAYERS,
            &format!(
                r#"{SURFACE_LAYERS}
  <Layer name="CORE" layerFunction="DIELCORE" side="INTERNAL" polarity="POSITIVE"/>
  <Layer name="PP" layerFunction="DIELPREG" side="INTERNAL" polarity="POSITIVE"/>
  <Stackup name="Primary">
    <StackupGroup name="g">
      <StackupLayer layerOrGroupRef="TOP" thickness="0.035" sequence="1"/>
      <StackupLayer layerOrGroupRef="CORE" thickness="3.13" sequence="2"/>
      <StackupLayer layerOrGroupRef="PP" thickness="0" sequence="3"/>
      <StackupLayer layerOrGroupRef="BOTTOM" thickness="0.035" sequence="4"/>
    </StackupGroup>
  </Stackup>"#
            ),
        );
    let cuts = |xml: &str| {
        let ipc = Ipc2581::parse(xml).unwrap();
        placement::place(&ipc, &RELIEF, None, Resolution::default())
            .unwrap()
            .slot
            .contains_point(Point::new(15.5, 5.0))
    };
    assert!(!cuts(&xml.replace("3.13", "1.53")));
    assert!(cuts(&xml));
    assert!(cuts(
        &xml.replace("<Stackup ", "<Stackup overallThickness=\"1.6\" ")
    ));
    assert_stackup_thickness(&xml, 3.2);

    // Explicit zero prepreg is measured. Missing prepreg, zero foil and
    // no dielectric separation cannot establish a usable span.
    assert_incomplete_stackup(&xml.replace(" thickness=\"0\"", ""));
    assert_incomplete_stackup(&xml.replacen("0.035", "0", 1));
    assert_incomplete_stackup(&xml.replace("3.13", "0"));

    // Flex uses its own bottom foil, not the first one declared, and has no total.
    let flex = xml
        .replace("3.13", "0.33")
        .replace(
            "<Stackup name=\"Primary\">",
            r#"<Layer name="FLEX_BOT" layerFunction="SIGNAL" side="BOTTOM" polarity="POSITIVE"/>
        <Stackup name="rigid" overallThickness="1.6"/><Stackup name="flex">"#,
        )
        .replace(
            r#"layerOrGroupRef="BOTTOM""#,
            r#"layerOrGroupRef="FLEX_BOT""#,
        );
    let interior = flex.replace("<Location x=\"11\"", "<Location x=\"4\"");
    assert_stackup_thickness(&interior, 0.4);
    // STEP can draw an unspecified foil, but it cannot certify its stiffness.
    assert_incomplete_stackup(&interior.replacen(" thickness=\"0.035\"", "", 1));
}

#[test]
fn multiple_stackups_never_select_relief_by_declaration_order() {
    let thin = r#"<Stackup name="flex" overallThickness="0.4"/>"#;
    let thick = r#"<Stackup name="rigid" overallThickness="3.2"/>"#;
    let analyze = |x, stackups: &str| {
        let xml = board_with_bodies(&[(x, 3.0, x + 4.0, 7.0)])
            .replace("<Location x=", r#"<NonstandardAttribute name="diode.model.0.offset_mm" type="STRING" value="0,0,-4.5"/><Location x="#)
            .replace(SURFACE_LAYERS, &format!("{SURFACE_LAYERS}{stackups}"));
        placement::analyze(&xml, &RELIEF, Resolution::default())
    };
    for stackups in [format!("{thin}{thick}"), format!("{thick}{thin}")] {
        // Only the rigid region reaches this tongue, 2.94 mm below the face.
        let error = analyze(12.0, &stackups).unwrap_err().to_string();
        assert!(error.contains("multiple stackups"), "{error}");
        let interior = analyze(4.0, &stackups).unwrap();
        assert_eq!(interior["placement"]["model"]["thickness_mm"], 0.4);
        assert_eq!(interior["placement"]["thickness_source"], "stackup");
    }
    let same = analyze(4.0, &format!("{thin}{}", thick.replace("3.2", "0.4"))).unwrap();
    assert_eq!(same["placement"]["model"]["thickness_mm"], 0.4);
    let missing = analyze(4.0, &format!(r#"{thin}<Stackup name="unknown"/>"#)).unwrap_err();
    assert!(missing.to_string().contains("tab stiffness"));
}

#[test]
fn courtyard_without_a_model_only_reserves_space() {
    let xml = board_fixture_with_courtyard_mm(7.0, -5.0, 27.0, 15.0);
    let ipc = Ipc2581::parse(&xml).unwrap();
    let layout = primary_board_layout(&ipc, Resolution::default()).unwrap();
    let (options, _) = auto_board_array_options(&ipc, &layout.design, layout.bbox, None).unwrap();
    assert_eq!(options.board_margin_mm.right, 19.0);
    let preset = &RELIEF;
    let placed = placement::place(&ipc, preset, Some(&options), Resolution::default()).unwrap();
    let nominal = placed.board.disk_dilate(preset.routing_gap_mm).unwrap();
    assert!(placed.slot.difference(&nominal).unwrap().is_empty());
}

#[test]
fn relieved_rail_analysis_uses_the_remaining_shared_width() {
    let analyze = |end| {
        placement::analyze(
            &board_with_bodies(&[(11.0, 3.0, end, 7.0)]),
            &RELIEF,
            Resolution::default(),
        )
    };
    let report = analyze(16.0).unwrap();
    let width = report["placement"]["model"]["rail_width_mm"]
        .as_f64()
        .unwrap();
    assert!((width - 5.1).abs() < 0.01, "{width}");
    assert!(
        analyze(17.0)
            .unwrap_err()
            .to_string()
            .contains("margin right")
    );
}

#[test]
fn relieved_tab_shoulder_keeps_the_component_clear() {
    let res = Resolution::default();
    let preset = &RELIEF;
    let ipc = Ipc2581::parse(&board_with_bodies(&[(11.0, 5.51, 14.0, 8.0)])).unwrap();
    let mut placed = placement::place(&ipc, preset, None, res).unwrap();
    // Force a first choice that clears the nominal footprint by 0.01 mm.
    placed.sites.candidates[0].site.point = Point::new(13.0, 4.0);
    placed.sites.candidates[0].site.outward_normal = Point::new(1.0, 0.0);
    placed.selection.chosen = vec![0];
    let cell = placed.board.bbox().expand(5.0);
    let stock = ContourSet::rectangle(cell.expand(5.0), res);
    let tabs = mouse_bite::generate(&placed, cell, &stock, &[Point::ZERO], preset, res).unwrap();
    assert!(
        tabs.cutouts
            .iter()
            .any(|cut| cut.contains_point(Point::new(13.04, 5.12)))
    );
}

#[test]
fn mouse_bite_relief_clears_only_the_frame_under_overhangs() {
    use pcb_ir::dialects::ipc::{ProfileSet, profile_occurrences_for};

    let resolution = Resolution::default();
    let options = options(2, 2, BoardMarginMm::all(8.0), BoardMarginMm::all(20.0));
    for (end, separation) in [
        (16.0, Separation::MouseBite),
        (16.0, Separation::MouseBiteWithRelief),
        (13.8, Separation::MouseBiteWithRelief),
    ] {
        let xml = board_with_bodies(&[(11.0, 3.0, end, 7.0)]);
        let panel = create_board_array(
            &xml,
            &options,
            false,
            separation,
            BoardSerial::Skip,
            resolution,
        )
        .unwrap();
        let imported = design(&Ipc2581::parse(&panel.xml).unwrap());
        let doc = &imported.geometry;
        let root = profile_occurrences_for(doc, ProfileSet::RootOnly)[0];
        let cuts = root
            .profile
            .cutouts
            .slice(&doc.profile_cutouts)
            .iter()
            .map(|cut| {
                ContourSet::from_contours(
                    &doc.transformed_path_contours(cut.path, root.transform),
                    FillRule::EvenOdd,
                    resolution,
                )
                .unwrap()
            });
        let void = ContourSet::union_all(resolution, cuts).unwrap();
        for x in [28.0, 57.0] {
            for y in [28.0, 54.0] {
                let cut = |u, v| void.contains_point(Point::new(x + u, y + v));
                assert!(!cut(12.99, 5.0)); // finished board
                assert!(cut(13.1, 5.0));
                assert_eq!(
                    cut(16.4, 5.0),
                    end == 16.0 && separation == Separation::MouseBiteWithRelief
                );
                assert!(!cut(16.6, 5.0));
                assert!(!cut(15.0, 1.0)); // adjacent frame
                assert!(!cut(14.5, 2.3)); // tab landing beside the pocket mouth
                if end < 14.4 {
                    assert!(!cut(14.5, 5.0)); // already clear in the 1.4 mm slot
                }
            }
        }
    }
}

#[test]
fn detached_pockets_only_bridge_thin_webs_to_the_outline() {
    let layout = options(1, 1, BoardMarginMm::all(10.0), BoardMarginMm::all(5.0));
    for (gap, keep) in [(0.2, false), (2.5, true)] {
        // The slot ends at 14.4 and the pocket starts 0.5 before the lip.
        let x = 14.4 + gap + 0.5;
        let xml = board_with_bodies(&[(x, 3.0, x + 1.2, 7.0)]);
        let ipc = Ipc2581::parse(&xml).unwrap();
        let placed = placement::place(&ipc, &RELIEF, Some(&layout), Resolution::default()).unwrap();
        assert!(placed.slot.contains_point(Point::new(x + 0.6, 5.0)));
        assert_eq!(
            placed
                .sites
                .frame
                .contains_point(Point::new(14.4 + gap / 2.0, 5.0)),
            keep
        );
    }
}

#[test]
fn adjacent_pockets_clear_thin_frame_fingers_but_keep_wide_ones() {
    for (gap, keep) in [(2.3, false), (3.7, true)] {
        // Each facing wall takes another cutter radius from the gap.
        let xml = board_with_bodies(&[(11.0, 1.0, 35.0, 3.0), (11.0, 3.0 + gap, 35.0, 9.0)]);
        let ipc = Ipc2581::parse(&xml).unwrap();
        let layout_options = options(1, 1, BoardMarginMm::all(25.0), BoardMarginMm::all(5.0));
        let layout =
            placement::place(&ipc, &RELIEF, Some(&layout_options), Resolution::default()).unwrap();
        // 35.4 is near the outer wall: even there the merged pocket
        // should run straight across instead of tracking the scallop.
        for x in [14.6, 25.0, 34.0, 35.4] {
            assert_eq!(
                layout
                    .sites
                    .frame
                    .contains_point(Point::new(x, 3.0 + gap / 2.0)),
                keep
            );
        }
        assert!(layout.sites.frame.contains_point(Point::new(36.0, 5.0)));
    }
}

#[test]
fn mouse_bite_relief_reaches_inside_a_notch_without_changing_the_board() {
    // The body lies inside the bounding box, across the base of a
    // 10 mm wide notch opening onto the top edge.
    let notched = |body| {
        board_with_bodies(&[body]).replace(
            &rectangle(0.0, 0.0, 13.0, 10.0),
            r#"<PolyBegin x="0" y="0"/>
        <PolyStepSegment x="20" y="0"/>
        <PolyStepSegment x="20" y="10"/>
        <PolyStepSegment x="15" y="10"/>
        <PolyStepSegment x="15" y="4"/>
        <PolyStepSegment x="5" y="4"/>
        <PolyStepSegment x="5" y="10"/>
        <PolyStepSegment x="0" y="10"/>
        <PolyStepSegment x="0" y="0"/>"#,
        )
    };
    let xml = notched((9.0, 3.0, 11.0, 8.0));
    let ipc = Ipc2581::parse(&xml).unwrap();
    let placement = placement::place(&ipc, &RELIEF, None, Resolution::default()).unwrap();
    assert!(placement.board.contains_point(Point::new(10.0, 3.9)));
    assert!(!placement.board.contains_point(Point::new(10.0, 4.1)));
    assert!(!placement.sites.frame.contains_point(Point::new(10.0, 8.0)));
    assert!(placement.sites.frame.contains_point(Point::new(10.0, 9.0)));

    // Only the clearance extends past the slot, leaving a 1.7 mm finger.
    let shallow = notched((4.0, 5.0, 6.3, 9.0)).replace("x=\"15\"", "x=\"9.9\"");
    let ipc = Ipc2581::parse(&shallow).unwrap();
    let placed = placement::place(&ipc, &RELIEF, None, Resolution::default()).unwrap();
    assert!(!placed.sites.frame.contains_point(Point::new(7.6, 7.5)));

    // A pocket leaves a thin peninsula against the opposite wall's slot.
    // The wall starts at 15 - 1.4; the pocket ends at end + 0.5.
    for (end, keep) in [(11.75, false), (10.5, true)] {
        let variant = notched((6.0, 3.0, end, 11.0));
        let ipc = Ipc2581::parse(&variant).unwrap();
        let placed = placement::place(&ipc, &RELIEF, None, Resolution::default()).unwrap();
        assert_eq!(
            placed.sites.frame.contains_point(Point::new(13.0, 7.5)),
            keep
        );
        assert!(placed.board.contains_point(Point::new(15.1, 7.5)));
    }
}

#[test]
fn mouse_bite_relief_checks_the_actual_fiducial_openings() {
    let options = options(2, 2, BoardMarginMm::all(5.0), BoardMarginMm::all(20.0));
    let panel = |x| {
        let xml = board_with_bodies(&[(x, 9.0, x + 2.0, 12.5)]).replace(
            &rectangle(0.0, 0.0, 13.0, 10.0),
            &rectangle(0.0, 0.0, 20.0, 10.0),
        );
        create_board_array(
            &xml,
            &options,
            false,
            Separation::MouseBiteWithRelief,
            BoardSerial::Skip,
            Resolution::default(),
        )
    };
    assert!(
        panel(2.0)
            .unwrap_err()
            .to_string()
            .contains("board-cell fiducial")
    );
    panel(9.0).unwrap();
}

#[test]
fn mouse_bite_relief_cannot_consume_the_next_cell() {
    let error = create_board_array(
        &board_with_bodies(&[(11.0, 3.0, 17.0, 7.0)]),
        &options(2, 2, BoardMarginMm::all(4.0), BoardMarginMm::all(20.0)),
        false,
        Separation::MouseBiteWithRelief,
        BoardSerial::Skip,
        Resolution::default(),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("increase board margin right"),
        "{error}"
    );
}

#[test]
fn a_deep_overhang_may_use_the_edge_rail_where_no_neighbor_is() {
    // Bodies 10 mm past a 40 x 10 mm board, twice its 5 mm margin.
    let board = |body| {
        board_with_bodies(&[body]).replace(
            &rectangle(0.0, 0.0, 13.0, 10.0),
            &rectangle(0.0, 0.0, 40.0, 10.0),
        )
    };
    let right = board((38.0, 3.0, 50.0, 7.0));
    let bottom = board((18.0, -10.0, 22.0, 2.0));
    let create = |xml: &str, columns, rows, rails| {
        create_board_array(
            xml,
            &options(columns, rows, BoardMarginMm::all(5.0), rails),
            false,
            Separation::MouseBiteWithRelief,
            BoardSerial::Skip,
            Resolution::default(),
        )
    };
    let wide = BoardMarginMm::all(25.0);
    create(&right, 1, 2, wide).unwrap();
    create(&bottom, 2, 1, wide).unwrap();

    // Another board is on that side, or the rail there is only as wide as
    // its tooling needs, however wide the others are.
    let narrow = BoardMarginMm { right: 5.0, ..wide };
    for (xml, columns, rows, rails, side) in [
        (&right, 2, 1, wide, "margin right"),
        (&bottom, 1, 2, wide, "margin bottom"),
        (&right, 1, 2, narrow, "margin right"),
    ] {
        let error = create(xml, columns, rows, rails).unwrap_err().to_string();
        assert!(error.contains(side), "{columns} x {rows}: {error}");
    }
}

/// The analysis has no array to look at, so it must take the margins and
/// rails from the one automatic sizing makes.
#[test]
fn tab_analysis_reads_the_rails_of_the_automatic_array() {
    // One 40 mm square board fits an A7, between 27.5 and 12 mm rails. The
    // body 7 mm past the right edge would not clear a neighbor 10 mm away.
    let xml = board_with_bodies(&[(38.0, 15.0, 47.0, 25.0)]).replace(
        &rectangle(0.0, 0.0, 13.0, 10.0),
        &rectangle(0.0, 0.0, 40.0, 40.0),
    );
    let report = placement::analyze(&xml, &RELIEF, Resolution::default()).unwrap();
    // The 12 mm rail and 5 mm margin less the 1.4 mm slot.
    let width = report["placement"]["model"]["rail_width_mm"].as_f64();
    assert!((width.unwrap() - 15.6).abs() < 0.01, "{width:?}");
}

#[test]
fn mouse_bite_array_routes_slots_bridged_by_perforated_tabs() {
    let resolution = Resolution::default();
    let creation = create_board_array(
        &board_fixture_with_top_line_mm(),
        &options(2, 2, BoardMarginMm::all(5.0), BoardMarginMm::all(20.0)),
        false,
        Separation::MouseBite,
        BoardSerial::Area,
        resolution,
    )
    .unwrap();
    let xml = creation.xml;
    assert!(!xml.contains("V-Score") && !xml.contains("V_Cut"));
    assert!(xml.contains(r#"name="diode.panelize.separation" type="STRING" value="mouse-bite""#));
    let tabs_per_board: usize = xml
        .split(r#"name="diode.panelize.tabs_per_board" type="INTEGER" value=""#)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .and_then(|value| value.parse().ok())
        .unwrap();
    assert!(tabs_per_board >= 1);
    // Every tab splits its board's slot once, so a board with k tabs leaves
    // k routed voids, and every tab carries five break holes.
    assert_eq!(xml.matches("<Cutout>").count(), 4 * tabs_per_board);
    let holes = xml.matches(r#"diameter="0.381""#).count();
    assert_eq!(holes, 4 * tabs_per_board * 5);
    let reparsed = Ipc2581::parse(&xml).unwrap();
    let array = reparsed
        .ecad()
        .unwrap()
        .cad_data
        .steps
        .iter()
        .find(|step| reparsed.resolve(step.name) == "array")
        .unwrap();
    assert_eq!(
        array.profile.as_ref().unwrap().cutouts.len(),
        4 * tabs_per_board
    );
    // The drill file tells the fabricator the break holes are not board holes.
    let package = manufacturing_package(&reparsed, ArtworkScope::ArrayFlattened).unwrap();
    let drill = gerber(&package, "NPTH.drl").unwrap();
    assert!(
        drill
            .contains("; #@! TA.AperFunction,NonPlated,NPTH,MechanicalDrill,Breakout\nT01C0.381\n")
    );
}

/// A `width` x `height` board whose courtyard leaves only the bottom edge
/// clear for tabs.
fn board_fixture_with_only_the_bottom_edge_clear_mm(width: f64, height: f64) -> String {
    let layers = format!(
        r#"{SURFACE_LAYERS}
  <Layer name="F.Courtyard" layerFunction="COURTYARD" side="TOP" polarity="POSITIVE"/>"#
    );
    let courtyard = format!(
        r#"<LayerFeature layerRef="F.Courtyard">
      <Set polarity="POSITIVE">
        <Features>
          <Polygon>
        {}
          </Polygon>
        </Features>
      </Set>
    </LayerFeature>"#,
        rectangle(0.0, 0.5, width, height)
    );
    board_fixture(
        &layers,
        r#"<LayerRef name="F.Courtyard"/>"#,
        &rectangle(0.0, 0.0, width, height),
        &courtyard,
    )
}

#[test]
fn a_board_its_tabs_cannot_hold_is_still_panelized_with_a_warning() {
    // Tabs may only sit on the bottom edge, 60 mm from the top: the best
    // tabs sag past the limit, and the panel says so instead of failing.
    let creation = create_board_array(
        &board_fixture_with_only_the_bottom_edge_clear_mm(13.0, 60.0),
        &options(2, 1, BoardMarginMm::all(5.0), BoardMarginMm::all(20.0)),
        false,
        Separation::MouseBite,
        BoardSerial::Area,
        Resolution::default(),
    )
    .unwrap();
    assert_eq!(creation.warnings.len(), 1, "{:?}", creation.warnings);
    assert!(
        creation.warnings[0].contains("may not hold the board")
            && creation.warnings[0].contains("deflects"),
        "{}",
        creation.warnings[0]
    );
    assert!(creation.xml.contains("<Cutout>"));
    // A tall board held from its bottom edge is fine on a short one.
    let creation = create_board_array(
        &board_fixture_with_only_the_bottom_edge_clear_mm(13.0, 20.0),
        &options(2, 1, BoardMarginMm::all(5.0), BoardMarginMm::all(20.0)),
        false,
        Separation::MouseBite,
        BoardSerial::Area,
        Resolution::default(),
    )
    .unwrap();
    assert!(creation.warnings.is_empty(), "{:?}", creation.warnings);
}

/// Placement knows the outline, not whether a tab's necks and fillets can be
/// built there, so a site that fails is left out and the rest solved again.
#[test]
fn tabs_that_cannot_be_built_in_a_notch_are_placed_elsewhere() {
    // A 15 x 30 mm board with a 7 mm notch down to y = 8.
    let xml = board_fixture_with_mask_bbox_mm(15.0, 30.0).replace(
        &rectangle(0.0, 0.0, 15.0, 30.0),
        r#"<PolyBegin x="0" y="0"/>
        <PolyStepSegment x="15" y="0"/>
        <PolyStepSegment x="15" y="30"/>
        <PolyStepSegment x="11" y="30"/>
        <PolyStepSegment x="11" y="8"/>
        <PolyStepSegment x="4" y="8"/>
        <PolyStepSegment x="4" y="30"/>
        <PolyStepSegment x="0" y="30"/>
        <PolyStepSegment x="0" y="0"/>"#,
    );
    let options = options(2, 1, BoardMarginMm::all(5.0), BoardMarginMm::all(20.0));
    let creation = create_board_array(
        &xml,
        &options,
        false,
        Separation::MouseBite,
        BoardSerial::Skip,
        Resolution::default(),
    )
    .unwrap();
    assert!(creation.warnings.is_empty(), "{:?}", creation.warnings);
    assert!(creation.xml.contains("<Cutout>"));

    // Every tab has holes within half its width of its site.
    let array = Ipc2581::parse(&creation.xml).unwrap();
    let holes = holes_on_layer(&array, array_step(&array), "Board_Array_Drill");
    let holes = hole_points(&holes_with_diameter(&holes, 0.381));
    let ipc = Ipc2581::parse(&xml).unwrap();
    let placed = placement::place(
        &ipc,
        &placement::PRESET,
        Some(&options),
        Resolution::default(),
    )
    .unwrap();
    let unbuilt = |&&site: &&usize| {
        let site = placed.sites.candidates[site].site.point;
        let near = |&(x, y): &(f64, f64)| (x - 25.0 - site.x).hypot(y - 25.0 - site.y) < 2.5;
        !holes.iter().any(near)
    };
    let first = &placed.selection.chosen;
    let dropped = first.iter().filter(unbuilt).collect::<Vec<_>>();
    assert_eq!((first.len(), dropped.len()), (2, 1), "{holes:?}");
    let site = placed.sites.candidates[*dropped[0]].site.point;
    assert!(site.x == 4.0 && site.y > 8.0, "{site:?}");
    // Another tab stands in for it, on both boards.
    assert_eq!(holes.len(), 2 * 2 * 5);
}

#[test]
fn a_board_with_no_tab_site_cannot_be_panelized() {
    let error = create_board_array(
        &board_fixture_with_courtyard_mm(0.0, 0.0, 13.0, 10.0),
        &options(2, 2, BoardMarginMm::all(5.0), BoardMarginMm::all(20.0)),
        false,
        Separation::MouseBite,
        BoardSerial::Area,
        Resolution::default(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("no tab site")
            && error.contains("an unassociated courtyard on F.Courtyard is in the way"),
        "{error}"
    );
}

#[test]
fn a_module_castellated_up_to_its_corners_is_held_at_the_corners() {
    // The interface footprint's courtyard covers each edge's lands and stops
    // 2.85 mm from the corners: too little straight edge for a tab beside a
    // corner, but enough for one straddling it.
    let strip = |x0: f64, y0: f64, x1: f64, y1: f64| {
        format!(
            r#"<Set componentRef="J1"><Features><Polygon>{}</Polygon></Features></Set>"#,
            rectangle(x0, y0, x1, y1)
        )
    };
    let courtyard = format!(
        r#"<Component refDes="J1" part="p" layerRef="TOP" mountType="THMT"><Location x="0" y="0"/></Component>
    <LayerFeature layerRef="F.Courtyard">{}{}{}{}</LayerFeature>"#,
        strip(2.85, -0.55, 17.15, 0.8),
        strip(2.85, 19.2, 17.15, 20.55),
        strip(-0.55, 2.85, 0.8, 17.15),
        strip(19.2, 2.85, 20.55, 17.15),
    );
    let module = board_fixture(
        &format!(
            r#"{SURFACE_LAYERS}
  <Layer name="F.Courtyard" layerFunction="COURTYARD" side="TOP" polarity="POSITIVE"/>"#
        ),
        r#"<LayerRef name="F.Courtyard"/>"#,
        &rectangle(0.0, 0.0, 20.0, 20.0),
        &courtyard,
    );
    let creation = create_board_array(
        &module,
        &options(2, 2, BoardMarginMm::all(5.0), BoardMarginMm::all(20.0)),
        false,
        Separation::MouseBite,
        BoardSerial::Area,
        Resolution::default(),
    )
    .unwrap();
    assert!(creation.warnings.is_empty(), "{:?}", creation.warnings);
    // Every tab straddles a corner: each of its five holes lies within a
    // tab's half width of one, clear of the courtyard.
    let ipc = Ipc2581::parse(&creation.xml).unwrap();
    let holes = array_step(&ipc)
        .layer_features
        .iter()
        .flat_map(|layer| layer.holes())
        .filter(|hole| close(hole.diameter, 0.381))
        .collect::<Vec<_>>();
    assert!(
        !holes.is_empty() && holes.len() % (4 * 5) == 0,
        "{}",
        holes.len()
    );
    // Boards repeat every 30 mm from (25, 25): 20 mm board, 5 mm margins.
    let to_corner = |v: f64| {
        let v = (v - 25.0).rem_euclid(30.0);
        v.min((v - 20.0).abs()).min(30.0 - v)
    };
    for hole in &holes {
        assert!(
            to_corner(hole.x) < 1.5 && to_corner(hole.y) < 1.5,
            "hole at ({}, {}) is not at a corner",
            hole.x,
            hole.y
        );
    }
}

#[test]
fn mouse_bite_margins_must_hold_the_routed_slot_and_tab_landing() {
    let create = |board_margin_mm| {
        create_board_array(
            &board_fixture_with_mask_bbox_mm(20.0, 26.0),
            &BoardArrayCreateOptions {
                columns: 2,
                rows: 1,
                board_margin_mm,
                edge_rail_mm: BoardMarginMm::all(20.0),
            },
            false,
            Separation::MouseBite,
            BoardSerial::Area,
            Resolution::default(),
        )
    };
    // Abutting boards are a V-score layout: a slot routed around one would be
    // cut out of its neighbour.
    let error = create(BoardMarginMm::all(0.0)).unwrap_err().to_string();
    assert!(
        error.contains("board margin top must be at least 2.4 mm for mouse-bite separation"),
        "{error}"
    );
    // One short side is enough: there the slot would run into the edge rail
    // and its tooling.
    let error = create(BoardMarginMm {
        left: 2.0,
        ..BoardMarginMm::all(5.0)
    })
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("board margin left must be at least 2.4 mm") && error.contains("got 2 mm"),
        "{error}"
    );
    // The scored-array clearance rule does not apply to routed arrays.
    create(BoardMarginMm::all(2.4)).unwrap();
}

#[test]
fn generated_drill_layer_spans_the_outer_copper_layers() {
    let xml = create_board_array_xml(
        &board_fixture_with_mask_bbox_mm(60.0, 60.0),
        &options(1, 1, BoardMarginMm::all(5.0), BoardMarginMm::all(5.0)),
    )
    .unwrap();
    assert!(xml.contains(r#"<Span fromLayer="TOP" toLayer="BOTTOM"/>"#));

    // The importer resolves tooling holes to that span, as it does for the
    // source's own drill layers, instead of assuming the whole stack.
    let ipc = Ipc2581::parse(&xml).unwrap();
    let imported = pcb_ir::import::ipc2581::import_design(&ipc, Resolution::default()).unwrap();
    let layer = imported.layer_id("Board_Array_Drill").unwrap();
    let doc = imported
        .materialize_layer(layer, ArtworkScope::ArrayFlattened)
        .unwrap();
    assert!(!doc.features.is_empty());
    for feature in &doc.features {
        assert_eq!(
            resolved_feature_span(&ipc, feature.intent.span),
            "FromTo(TOP,BOTTOM)"
        );
    }
}

#[test]
fn tabs_land_on_the_narrowest_rail_the_array_leaves() {
    let gap = BoardMarginMm::all(placement::PRESET.routing_gap_mm);
    let options = |columns, rows, margin, rail| BoardArrayCreateOptions {
        columns,
        rows,
        board_margin_mm: BoardMarginMm::all(margin),
        edge_rail_mm: BoardMarginMm::all(rail),
    };
    // One board: only the strip to the array edge, less its one slot.
    assert!(close(narrowest_rail_mm(&options(1, 1, 5.0, 5.0), gap), 8.6));
    // Between boards a slot is routed on both sides of the shared strip.
    assert!(close(narrowest_rail_mm(&options(2, 1, 5.0, 5.0), gap), 7.2));
    let pocket = BoardMarginMm { right: 3.5, ..gap };
    assert!(close(
        narrowest_rail_mm(&options(2, 1, 5.0, 5.0), pocket),
        5.1
    ));
    assert!(close(
        narrowest_rail_mm(&options(1, 2, 2.4, 20.0), gap),
        2.0
    ));
    // A short side counts even where nothing is repeated.
    let lopsided = BoardArrayCreateOptions {
        board_margin_mm: BoardMarginMm {
            left: 2.4,
            ..BoardMarginMm::all(10.0)
        },
        ..options(1, 1, 10.0, 5.0)
    };
    assert!(close(narrowest_rail_mm(&lopsided, gap), 6.0));
}

#[test]
fn every_board_of_a_mouse_bite_array_gets_the_same_tabs_and_voids() {
    let ipc = Ipc2581::parse(&board_fixture_with_mask_bbox_mm(25.0, 25.0)).unwrap();
    let options = options(3, 2, BoardMarginMm::all(5.0), BoardMarginMm::all(10.0));
    let spec = manual_spec(&ipc, &options, Separation::MouseBite);
    let points = |polygon: &Polygon| {
        polygon
            .points()
            .iter()
            .map(|p| (p.x, p.y))
            .collect::<Vec<_>>()
    };
    // One void per tab per board, board by board along each row: every
    // board's are the first board's moved by whole pitches.
    let SeparationPlan::MouseBite {
        tabs_per_board: per_board,
        ref cutouts,
        ..
    } = spec.separation
    else {
        panic!("expected mouse bites")
    };
    assert!(per_board >= 2, "{per_board}");
    assert_eq!(cutouts.len(), 6 * per_board);
    for (index, cutout) in cutouts.iter().enumerate() {
        let (board, void) = (index / per_board, index % per_board);
        let shift = (
            (board % 3) as f64 * spec.grid.pitch_x_mm,
            (board / 3) as f64 * spec.grid.pitch_y_mm,
        );
        let expected = points(&cutouts[void])
            .into_iter()
            .map(|(x, y)| (x + shift.0, y + shift.1))
            .collect::<Vec<_>>();
        assert_points_close(points(cutout), expected);
    }
}

/// A square module `size` mm wide with 0.6 mm castellations on 1 mm lands
/// at `lands`.
fn castellated_module(size: f64, lands: impl IntoIterator<Item = (f64, f64)>) -> String {
    let mut pads = String::new();
    let mut holes = String::new();
    for (x, y) in lands {
        pads +=
            &format!(r#"<Set><Pad padstackDefRef="edge"><Location x="{x}" y="{y}"/></Pad></Set>"#);
        holes += &format!(
            r#"<Set><Hole name="h" diameter="0.6" platingStatus="PLATED" plusTol="0" minusTol="0" x="{x}" y="{y}"/></Set>"#
        );
    }
    board_fixture(
        &format!(
            r#"{SURFACE_LAYERS}
  <Layer name="Drill" layerFunction="DRILL" side="ALL" polarity="POSITIVE"/>"#
        ),
        r#"<LayerRef name="Drill"/>"#,
        &rectangle(0.0, 0.0, size, size),
        &format!(
            r#"<PadStackDef name="edge"><PadstackHoleDef name="h" diameter="0.6" platingStatus="PLATED" plusTol="0" minusTol="0" x="0" y="0"/>
      <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><RectCenter width="1" height="1"/></PadstackPadDef></PadStackDef>
    <LayerFeature layerRef="TOP">{pads}</LayerFeature>
    <LayerFeature layerRef="Drill">{holes}</LayerFeature>"#
        ),
    )
}

#[test]
fn castellated_edges_are_never_scored_and_keep_tabs_a_millimetre_away() {
    // Castellated along every edge but for a 4 mm gap mid-edge: room for a
    // 3 mm tab, but not one 1 mm clear of the lands.
    let lands = (0..6)
        .flat_map(|k| [1.15 + 1.27 * f64::from(k), 18.85 - 1.27 * f64::from(k)])
        .flat_map(|t| [(t, 0.0), (t, 20.0), (0.0, t), (20.0, t)])
        .collect::<Vec<_>>();
    let separate = |separation| {
        create_board_array(
            &castellated_module(20.0, lands.clone()),
            &options(2, 2, BoardMarginMm::all(5.0), BoardMarginMm::all(20.0)),
            false,
            separation,
            BoardSerial::Area,
            Resolution::default(),
        )
        .unwrap_err()
        .to_string()
    };
    let error = separate(Separation::VScore);
    assert!(error.contains("castellated edges"), "{error}");
    let error = separate(Separation::MouseBite);
    assert!(error.contains("no tab site"), "{error}");
}

#[test]
fn corners_hold_a_board_its_straight_sites_cannot() {
    // A 60 mm module castellated from 4 to 56 mm along every edge, but for
    // a gap mid-bottom with room for straight tabs that cannot hold it
    // alone. The corners are clear.
    let row = (0..42).map(|k| 4.0 + 1.27 * f64::from(k));
    let lands = row
        .clone()
        .flat_map(|t| [(t, 60.0), (0.0, t), (60.0, t)])
        .chain(row.filter(|t| !(26.0..34.0).contains(t)).map(|t| (t, 0.0)));
    let creation = create_board_array(
        &castellated_module(60.0, lands),
        &options(2, 2, BoardMarginMm::all(5.0), BoardMarginMm::all(20.0)),
        false,
        Separation::MouseBite,
        BoardSerial::Area,
        Resolution::default(),
    )
    .unwrap();
    assert!(creation.warnings.is_empty(), "{:?}", creation.warnings);
}

const LEGEND_LAYERS: &str = r#"  <Layer name="F.Silk" layerFunction="SILKSCREEN" side="TOP" polarity="POSITIVE"/>
  <Layer name="B.Silk" layerFunction="SILKSCREEN" side="BOTTOM" polarity="POSITIVE"/>"#;

/// A board from the origin with copper, mask and legend on both sides and
/// one TOP trace.
fn board_fixture_with_legend_mm(width_mm: f64, height_mm: f64) -> String {
    board_fixture(
        &format!("{SURFACE_LAYERS}\n{LEGEND_LAYERS}"),
        "",
        &rectangle(0.0, 0.0, width_mm, height_mm),
        &line_feature("TOP", (1.0, 2.0), (width_mm - 1.0, height_mm - 2.0), 0.8),
    )
}

fn order_labels() -> ArrayLabels {
    ArrayLabels {
        part: Some("PCB-ETMK3".to_string()),
        order: Some("DO-RVX0Y".to_string()),
        run: Some("DN-4K2PQ".to_string()),
    }
}

/// An automatic mouse-bite array of `xml` on `sheet` with rail artwork, and
/// how many of its generated features are tooling, not artwork.
fn rail_art_spec(xml: &str, sheet: AutoSheetSize, labels: &ArrayLabels) -> (BoardArraySpec, usize) {
    let resolution = Resolution::default();
    let ipc = Ipc2581::parse(xml).unwrap();
    let root = primary_board_layout(&ipc, resolution).unwrap();
    let (options, panelization) =
        auto_board_array_options(&ipc, &root.design, root.bbox, Some(sheet)).unwrap();
    let mut spec = build_board_array_spec(
        &ipc,
        root,
        &options,
        panelization,
        Separation::MouseBite,
        BoardSerial::Area,
        resolution,
    )
    .unwrap();
    let tooling = spec.generated_geometry.layer_features.len();
    rail_art::add_rail_art(&mut spec, &ipc, xml, labels, resolution).unwrap();
    (spec, tooling)
}

/// The bounds of a generated line or contour, ink included.
fn drawn_bounds(feature: &SetFeature) -> Option<BBox> {
    use ipc2581::types::primitives::{UserPrimitive, UserShapeType};
    match feature {
        SetFeature::Stroke(Stroke {
            path: StrokePath::Line(line),
            line_desc: Some(LineDescGroup::Inline(pen)),
        }) => Some(
            BBox::spanning(
                Point::new(line.start.x, line.start.y),
                Point::new(line.end.x, line.end.y),
            )
            .expand(pen.line_width / 2.0),
        ),
        SetFeature::UserPrimitive(feature) => {
            let UserPrimitive::UserSpecial(special) = &feature.primitive;
            let UserShapeType::Contour(contour) = &special.shapes[0].shape else {
                return None;
            };
            Some(polygon_bounds(&contour.polygon))
        }
        _ => None,
    }
}

fn polygon_bounds(polygon: &Polygon) -> BBox {
    let mut bounds = BBox::empty();
    for point in polygon.points() {
        bounds.include_point(Point::new(point.x, point.y));
    }
    bounds
}

/// Rail artwork is drawn on whatever the frame has left: on every sheet, in
/// both packing orientations, with and without order labels, none of it
/// reaches the array edge, a routed slot, a hole or a fiducial's mask
/// opening. Only the serial blanks need copper beyond the outer 5 mm.
#[test]
fn rail_art_keeps_to_the_frame_and_clear_of_tooling() {
    use AutoSheetSize::{A4, A5, A6, A7};
    for (board, sheet, labels) in [
        ((40.0, 30.0), A7, order_labels()),
        ((40.0, 30.0), A6, order_labels()),
        ((40.0, 30.0), A5, ArrayLabels::default()),
        ((40.0, 30.0), A4, order_labels()),
        // The printed symbol would take the last side-rail spot on one face.
        ((22.0, 32.0), A7, order_labels()),
        // Seven rows leave less than a symbol between adjacent row labels.
        ((54.0, 3.5), A7, ArrayLabels::default()),
        ((13.0, 10.0), A7, order_labels()),
        ((13.0, 10.0), A6, ArrayLabels::default()),
        ((60.0, 18.0), A5, order_labels()),
    ] {
        let case = format!("{board:?} on {}", sheet.name());
        let xml = board_fixture_with_legend_mm(board.0, board.1);
        let (spec, tooling) = rail_art_spec(&xml, sheet, &labels);
        let (tooling, art) = spec.generated_geometry.layer_features.split_at(tooling);

        let grid = spec.grid;
        let cells = (0..grid.rows)
            .flat_map(|row| (0..grid.columns).map(move |column| (column, row)))
            .map(|(column, row)| {
                Point::new(
                    spec.edge_rail_mm.left + f64::from(column) * grid.pitch_x_mm,
                    spec.edge_rail_mm.bottom + f64::from(row) * grid.pitch_y_mm,
                )
            })
            .collect::<Vec<_>>();
        // Hole edges, and the mask openings of each side's fiducials.
        let mut holes = Vec::new();
        let mut openings = Vec::new();
        for (scope, layer_feature) in tooling {
            let origins = match scope {
                GeneratedFeatureScope::Array => vec![Point::new(0.0, 0.0)],
                GeneratedFeatureScope::BoardCell => cells.clone(),
            };
            for (feature, origin) in layer_feature
                .features
                .iter()
                .flat_map(|feature| origins.iter().map(move |origin| (feature, *origin)))
            {
                match feature {
                    SetFeature::Hole(hole) => holes.push((
                        Point::new(hole.x + origin.x, hole.y + origin.y),
                        hole.diameter / 2.0,
                    )),
                    SetFeature::Fiducial(fiducial)
                        if layer_feature.layer_name.ends_with("Mask") =>
                    {
                        openings.push((
                            layer_feature.layer_name.starts_with('F'),
                            Point::new(
                                fiducial.location.x + origin.x,
                                fiducial.location.y + origin.y,
                            ),
                        ))
                    }
                    _ => {}
                }
            }
        }
        assert!(!holes.is_empty() && openings.len() >= 8, "{case}");
        let slots = spec
            .separation
            .cutouts()
            .iter()
            .map(polygon_bounds)
            .collect::<Vec<_>>();

        let serial_areas = art
            .iter()
            .filter(|(_, layer)| layer.serial_marking.is_some())
            .flat_map(|(_, layer)| &layer.features)
            .filter_map(drawn_bounds)
            .collect::<Vec<_>>();
        let art = art
            .iter()
            .map(|(_, layer_feature)| (&layer_feature.layer_name, &layer_feature.features))
            .chain(
                spec.generated_geometry
                    .overlays
                    .iter()
                    .map(|(layer, features)| (layer, features)),
            )
            .flat_map(|(layer, features)| {
                features
                    .iter()
                    .map(move |feature| (layer.as_str(), feature))
            })
            .collect::<Vec<_>>();
        for silk in ["F.Silk", "B.Silk"] {
            let drawn = art.iter().filter(|(layer, _)| *layer == silk).count();
            assert!(drawn > 100, "{case}: {drawn} features on {silk}");
        }
        let (width, height) = (grid.array_width_mm, grid.array_height_mm);
        let sheet_inside =
            BBox::new(Point::new(0.8, 0.8), Point::new(width - 0.8, height - 0.8)).expand(1e-6);
        let inside_band = BBox::new(Point::new(5.0, 5.0), Point::new(width - 5.0, height - 5.0));
        let distance = |bounds: BBox, point: Point| bounds.distance_to(BBox::from_point(point));
        // Each side keeps room for a serial number the size of its Data
        // Matrix: solid copper with no ink and no mask opening on it.
        let matrix = |name: &str| {
            art.iter()
                .filter(|(layer, _)| *layer == name)
                .filter_map(|(_, feature)| drawn_bounds(feature))
                .find(|bounds| {
                    let (long, short) = (
                        bounds.width().max(bounds.height()),
                        bounds.width().min(bounds.height()),
                    );
                    (long - 11.4).abs() < 1e-3 && (short - 4.2).abs() < 1e-3
                })
                .unwrap_or_else(|| panic!("{case}: no Data Matrix on {name}"))
        };
        for (copper, silk, side) in [("TOP", "F.Silk", 'F'), ("BOTTOM", "B.Silk", 'B')] {
            let blank = matrix(copper);
            assert!(
                serial_areas.contains(&blank),
                "{case}: undeclared blank on {copper}"
            );
            for b in [blank, matrix(silk)] {
                let x = b.min.x.min(width - b.max.x);
                let y = b.min.y.min(height - b.max.y);
                let inset = x.min(y);
                assert!((inset - 2.85).abs() < 1e-6, "{case}: {b:?} inset {inset}");
                // Even the smaller local keepout leaves 0.95 mm beyond the mask.
                assert!(
                    openings
                        .iter()
                        .all(|&(_, center)| distance(b, center) >= 1.0 + 0.95 - 1e-6),
                    "{case}: {b:?} too close to a fiducial"
                );
            }
            // On a side rail of the array as emitted, clear of the clamped
            // top and bottom: an array packed turned is emitted a quarter
            // turn round, its packing bottom and top as its sides.
            let (low, high, extent) = if spec.packed_array_name.is_some() {
                (blank.min.y, blank.max.y, height)
            } else {
                (blank.min.x, blank.max.x, width)
            };
            assert!(
                (low.min(extent - high) - 2.85).abs() < 1e-6,
                "{case}: serial blank on {copper} at {blank:?} is not on a side rail"
            );
            for (layer, feature) in &art {
                // Legend and mask layers are named for their side. The
                // marking layers declare the blank and are not fabricated.
                let over = layer.starts_with(side)
                    && *layer != copper
                    && !layer.starts_with("Board_Array_Marking");
                assert!(
                    !over || !drawn_bounds(feature).unwrap().intersects(blank),
                    "{case}: {layer} artwork on the serial blank at {blank:?}"
                );
            }
        }
        for (layer, feature) in art {
            let bounds = drawn_bounds(feature).unwrap();
            let what = format!("{case}: {layer} artwork at {bounds:?}");
            assert!(
                sheet_inside.contains_point(bounds.min) && sheet_inside.contains_point(bounds.max),
                "{what} reaches the array edge"
            );
            assert!(
                slots.iter().all(|slot| !bounds.intersects(*slot)),
                "{what} crosses a routed slot"
            );
            assert!(
                holes
                    .iter()
                    .all(|&(center, radius)| distance(bounds, center) >= radius + 0.2),
                "{what} is on a hole"
            );
            let top = layer.starts_with('F') || layer == "TOP";
            assert!(
                openings
                    .iter()
                    .filter(|(top_side, _)| *top_side == top)
                    .all(|&(_, center)| distance(bounds, center) >= 1.0 + 0.15),
                "{what} is on a fiducial's mask opening"
            );
            if !layer.ends_with("Silk") && !serial_areas.contains(&bounds) {
                assert!(
                    !bounds.expand(-1e-6).intersects(inside_band),
                    "{what} leaves the outer 5 mm"
                );
            }
        }
    }
}

/// Artwork through creation itself: the labelled array validates, balances
/// around the artwork and carries legend ink on both sides; what cannot be
/// drawn or printed is refused, and a board without legend layers is
/// panelized without artwork.
#[test]
fn auto_mouse_bite_arrays_carry_rail_art_when_asked() {
    let resolution = Resolution::default();
    let input = board_fixture_with_legend_mm(13.0, 10.0);
    let create = |xml: &str, balance, separation, labels: Option<&ArrayLabels>| {
        create_auto_board_array(
            xml,
            Some(AutoSheetSize::A7),
            balance,
            separation,
            BoardSerial::Area,
            labels,
            resolution,
        )
    };
    let legend_features = |xml: &str| {
        // On whichever step holds the array's own features: the array, or
        // the packed array under one emitted turned.
        let ipc = Ipc2581::parse(xml).unwrap();
        let steps = &ipc.ecad().unwrap().cad_data.steps;
        steps
            .iter()
            .flat_map(|step| &step.layer_features)
            .filter(|layer_feature| ipc.resolve(layer_feature.layer_ref).ends_with("Silk"))
            .count()
    };

    let plain = create(&input, false, Separation::MouseBite, None).unwrap();
    assert_eq!(legend_features(&plain.xml), 0);
    let labels = order_labels();
    let labelled = create(&input, true, Separation::MouseBite, Some(&labels)).unwrap();
    assert_eq!(legend_features(&labelled.xml), 2);
    assert!(labelled.copper_balance.is_some());

    // Each side's serial blank is declared on a documentation layer of that
    // side, where marking tooling finds it by attribute: one rectangle the
    // size of the printed symbol, and one as long for the serial as text.
    let ipc = Ipc2581::parse(&labelled.xml).unwrap();
    for (name, side) in [
        ("Board_Array_Marking_Top", Side::Top),
        ("Board_Array_Marking_Bottom", Side::Bottom),
    ] {
        let layer = ipc
            .ecad()
            .unwrap()
            .cad_data
            .layers
            .iter()
            .find(|layer| ipc.resolve(layer.name) == name)
            .unwrap_or_else(|| panic!("no {name} layer"));
        assert_eq!(
            (layer.layer_function, layer.side),
            (LayerFunction::Document, Some(side))
        );
    }
    let attribute = |layer_feature: &ipc2581::types::LayerFeature,
                     set: &ipc2581::types::FeatureSet,
                     name: &str| {
        set.nonstandard_attributes
            .slice(&layer_feature.nonstandard_attributes)
            .iter()
            .find(|attribute| ipc.resolve(attribute.name) == name)
            .and_then(|attribute| attribute.value)
            .map(|value| ipc.resolve(value).to_string())
    };
    let (mut blanks, mut texts, mut boards) = (Vec::new(), Vec::new(), Vec::new());
    for layer_feature in ipc
        .ecad()
        .unwrap()
        .cad_data
        .steps
        .iter()
        .flat_map(|step| &step.layer_features)
    {
        for set in &layer_feature.sets {
            let layer = ipc.resolve(layer_feature.layer_ref).to_string();
            match attribute(layer_feature, set, "diode.marking_area").as_deref() {
                Some("serial_data_matrix") => {}
                Some("serial_text") => {
                    let [blank] = set.features.slice(&layer_feature.features) else {
                        panic!("a serial text set holds one feature");
                    };
                    let bounds = drawn_bounds(blank).unwrap();
                    let (long, short) = (
                        bounds.width().max(bounds.height()),
                        bounds.width().min(bounds.height()),
                    );
                    assert!((long - 11.4).abs() < 1e-3 && short > 1.5, "{bounds:?}");
                    texts.push(layer);
                    continue;
                }
                Some("board_serial_qr") => {
                    boards.push(layer);
                    continue;
                }
                _ => continue,
            }
            assert_eq!(
                attribute(layer_feature, set, "diode.marking_area_symbol").as_deref(),
                Some("ecc200_12x36")
            );
            assert_eq!(
                attribute(layer_feature, set, "diode.marking_area_module_mm").as_deref(),
                Some("0.3")
            );
            let [blank] = set.features.slice(&layer_feature.features) else {
                panic!("a serial blank set holds one feature");
            };
            let bounds = drawn_bounds(blank).unwrap();
            let (long, short) = (
                bounds.width().max(bounds.height()),
                bounds.width().min(bounds.height()),
            );
            assert!((long - 11.4).abs() < 1e-3 && (short - 4.2).abs() < 1e-3);
            blanks.push(layer);
        }
    }
    for found in [&mut blanks, &mut texts] {
        found.sort();
        assert_eq!(
            *found,
            ["Board_Array_Marking_Bottom", "Board_Array_Marking_Top"]
        );
    }
    // The boards' own serial area shares the top's layer with the array's.
    assert_eq!(boards, ["Board_Array_Marking_Top"]);
    let layers = &ipc.ecad().unwrap().cad_data.layers;
    let marking = |layer: &&ipc2581::types::Layer| ipc.resolve(layer.name).contains("Marking");
    assert_eq!(layers.iter().filter(marking).count(), 2);

    let error = create(&input, false, Separation::VScore, Some(&labels)).unwrap_err();
    assert!(error.to_string().contains("mouse-bite"), "{error}");
    let unprintable = ArrayLabels {
        order: Some("DO 1".to_string()),
        ..ArrayLabels::default()
    };
    let error = create(&input, false, Separation::MouseBite, Some(&unprintable)).unwrap_err();
    assert!(format!("{error:#}").contains("order label"), "{error:#}");

    let bare = board_fixture_with_top_line_mm();
    let bare = create(&bare, false, Separation::MouseBite, Some(&labels)).unwrap();
    assert!(!bare.xml.contains("Silk"));
}

/// Long labels on a small array still print every title field: the block
/// claims its rail before the printed symbol, which then fits elsewhere.
/// The five fields need about 81 mm of the 94 mm rail; without HASH the
/// block is 10 mm shorter.
#[test]
fn rail_art_keeps_every_title_field_with_long_labels() {
    let labels = ArrayLabels {
        part: Some("PCB-PRODUCTION-A".to_string()),
        order: Some("DO-PRODUCTION-42".to_string()),
        run: Some("RUN-PROD-0001".to_string()),
    };
    let xml = board_fixture_with_legend_mm(40.0, 30.0);
    let (spec, _) = rail_art_spec(&xml, AutoSheetSize::A7, &labels);
    for silk in ["F.Silk", "B.Silk"] {
        // The title block's frame is the longest rule on the side.
        let longest = spec
            .generated_geometry
            .overlays
            .iter()
            .filter(|(layer, _)| layer.starts_with(silk))
            .flat_map(|(_, features)| features)
            .filter_map(|feature| match feature {
                SetFeature::Stroke(Stroke {
                    path: StrokePath::Line(line),
                    line_desc: Some(LineDescGroup::Inline(pen)),
                }) if (pen.line_width - 0.15).abs() < 1e-6 => {
                    Some((line.end.x - line.start.x).hypot(line.end.y - line.start.y))
                }
                _ => None,
            })
            .fold(0.0, f64::max);
        assert!(longest > 78.0, "{silk} title block is {longest} mm long");
    }
}

#[test]
fn rail_art_comb_follows_each_outer_copper_weight() {
    for (inner, stack, finest) in [
        ("", "", 0.16),
        (
            r#"
  <Layer name="GND" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
  <Layer name="PWR" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>"#,
            r#"
      <StackupLayer layerOrGroupRef="GND" thickness="0.018" sequence="2"/>
      <StackupLayer layerOrGroupRef="PWR" thickness="0.018" sequence="3"/>"#,
            0.15,
        ),
    ] {
        let layers = format!(
            r#"{SURFACE_LAYERS}{inner}
{LEGEND_LAYERS}
  <Stackup name="Primary" overallThickness="1.6">
    <StackupGroup name="Primary_Group">
      <StackupLayer layerOrGroupRef="TOP" thickness="0.070" sequence="1"/>{stack}
      <StackupLayer layerOrGroupRef="BOTTOM" thickness="0.035" sequence="4"/>
    </StackupGroup>
  </Stackup>"#
        );
        let xml = board_fixture(&layers, "", &rectangle(0.0, 0.0, 40.0, 30.0), "");
        let (spec, tooling) = rail_art_spec(&xml, AutoSheetSize::A5, &order_labels());
        for (layer, count, minimum) in [("TOP", 15, finest), ("BOTTOM", 20, 0.13)] {
            // The registration ring is also 1.7 mm across, but square in bounds.
            let bars: Vec<_> = spec.generated_geometry.layer_features[tooling..]
                .iter()
                .filter(|(_, set)| set.layer_name == layer)
                .flat_map(|(_, set)| &set.features)
                .filter_map(drawn_bounds)
                .filter(|b| {
                    (b.width().max(b.height()) - 1.7).abs() < 1e-6
                        && b.width().min(b.height()) < 0.3
                })
                .collect();
            assert_eq!(bars.len(), count, "{layer}");
            let width = bars
                .iter()
                .map(|b| b.width().min(b.height()))
                .fold(f64::INFINITY, f64::min);
            let gap = bars
                .iter()
                .enumerate()
                .flat_map(|(i, b)| bars[..i].iter().map(move |other| b.distance_to(*other)))
                .fold(f64::INFINITY, f64::min);
            assert!((width - minimum).abs() < 1e-6, "{layer}: {width}");
            assert!((gap - minimum).abs() < 1e-6, "{layer}: {gap}");
        }
    }
}

/// The layer ladder numbers copper as it is stacked, not as it is declared:
/// with BOTTOM declared second and stacked fourth, the numerals still step
/// one cell at a time from TOP through GND and PWR to BOTTOM.
#[test]
fn rail_art_layer_ladder_follows_the_stackup() {
    let layers = format!(
        r#"{SURFACE_LAYERS}
  <Layer name="GND" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
  <Layer name="PWR" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
{LEGEND_LAYERS}
  <Stackup name="Primary" overallThickness="1.6">
    <StackupGroup name="Primary_Group">
      <StackupLayer layerOrGroupRef="TOP" thickness="0.035" sequence="1"/>
      <StackupLayer layerOrGroupRef="GND" thickness="0.035" sequence="2"/>
      <StackupLayer layerOrGroupRef="PWR" thickness="0.035" sequence="3"/>
      <StackupLayer layerOrGroupRef="BOTTOM" thickness="0.035" sequence="4"/>
    </StackupGroup>
  </Stackup>"#
    );
    let xml = board_fixture(&layers, "", &rectangle(0.0, 0.0, 40.0, 30.0), "");
    let (spec, _) = rail_art_spec(&xml, AutoSheetSize::A5, &order_labels());

    // The only copper drawn with a pen is the ladder's numerals.
    let numeral = |layer: &str| {
        let mut bounds = BBox::empty();
        for (_, layer_feature) in &spec.generated_geometry.layer_features {
            if layer_feature.layer_name != layer {
                continue;
            }
            for feature in &layer_feature.features {
                if matches!(feature, SetFeature::Stroke(_)) {
                    bounds = bounds.union(drawn_bounds(feature).unwrap());
                }
            }
        }
        assert!(!bounds.is_empty(), "no numeral on {layer}");
        bounds.center()
    };
    let centers = ["TOP", "GND", "PWR", "BOTTOM"].map(numeral);
    // One 1.7 mm cell along the rail each time; a numeral's ink may sit a
    // hair off the others across it.
    let first = centers[1] - centers[0];
    for pair in centers.windows(2) {
        let step = pair[1] - pair[0];
        assert!(
            (step.x.hypot(step.y) - 1.7).abs() < 0.05 && step.x * first.x + step.y * first.y > 0.0,
            "{centers:?}"
        );
    }
}

/// A 30 x 12 mm board from (-2, -3) with copper, mask, legend and courtyard
/// layers on both sides, drill and rout layers, a layer of cavities cut into
/// the top, and `features`.
fn serial_board_fixture(features: &str) -> String {
    let layers = format!(
        r#"{SURFACE_LAYERS}
{LEGEND_LAYERS}
  <Layer name="F.Courtyard" layerFunction="COURTYARD" side="TOP" polarity="POSITIVE"/>
  <Layer name="B.Courtyard" layerFunction="COURTYARD" side="BOTTOM" polarity="POSITIVE"/>
  <Layer name="Mask" layerFunction="SOLDERMASK" side="ALL" polarity="POSITIVE"/>
  <Layer name="Courtyard" layerFunction="COURTYARD" polarity="POSITIVE"/>
  <Layer name="Drill" layerFunction="DRILL" side="ALL" polarity="POSITIVE"/>
  <Layer name="Rout" layerFunction="ROUT" side="ALL" polarity="POSITIVE"/>
  <Layer name="Cavity" layerFunction="ROUT" side="ALL" polarity="POSITIVE"><Span fromLayer="TOP" toLayer="TOP"/></Layer>"#
    );
    board_fixture(&layers, "", &rectangle(-2.0, -3.0, 28.0, 9.0), features)
}

/// A filled rectangle on `layer`.
fn rectangle_feature(layer: &str, x0: f64, y0: f64, x1: f64, y1: f64) -> String {
    format!(
        r#"<LayerFeature layerRef="{layer}"><Set polarity="POSITIVE"><Features><Polygon>{}</Polygon></Features></Set></LayerFeature>"#,
        rectangle(x0, y0, x1, y1)
    )
}

/// The area an array of `xml` declares for each board's serial: the layer it
/// is on, its bounds in the board's frame and the module it is sized for.
fn board_serial_area(xml: &str) -> Option<(String, BBox, String)> {
    let array = create_board_array_xml(
        xml,
        &options(3, 6, BoardMarginMm::all(5.0), BoardMarginMm::all(5.0)),
    )
    .unwrap();
    let ipc = Ipc2581::parse(&array).unwrap();
    let cell = board_cell_step(&ipc);
    let mut areas = Vec::new();
    for step in &ipc.ecad().unwrap().cad_data.steps {
        for layer_feature in &step.layer_features {
            for set in &layer_feature.sets {
                let attribute = |name: &str| {
                    set.nonstandard_attributes
                        .slice(&layer_feature.nonstandard_attributes)
                        .iter()
                        .find(|attribute| ipc.resolve(attribute.name) == name)
                        .and_then(|attribute| attribute.value)
                        .map(|value| ipc.resolve(value).to_string())
                };
                if attribute("diode.marking_area").as_deref() != Some("board_serial_qr") {
                    continue;
                }
                // Declared on the cell, once for every board, in the cell's
                // frame: the board Step is the designer's.
                assert_eq!(step.name, cell.name);
                assert_eq!(
                    attribute("diode.marking_area_symbol").as_deref(),
                    Some("qr_21x21")
                );
                let [blank] = set.features.slice(&layer_feature.features) else {
                    panic!("a board serial set holds one feature");
                };
                let [board] = cell.step_repeats.as_slice() else {
                    panic!("a cell places one board");
                };
                let bounds = drawn_bounds(blank).unwrap();
                let to_board = Point::new(board.x, board.y);
                areas.push((
                    ipc.resolve(layer_feature.layer_ref).to_string(),
                    BBox::new(bounds.min - to_board, bounds.max - to_board),
                    attribute("diode.marking_area_module_mm").unwrap(),
                ));
            }
        }
    }
    assert!(areas.len() <= 1, "{areas:?}");
    areas.pop()
}

fn assert_bounds_close(actual: BBox, expected: (f64, f64, f64, f64)) {
    let (x0, y0, x1, y1) = expected;
    assert_point_close(actual.min, Point::new(x0, y0));
    assert_point_close(actual.max, Point::new(x1, y1));
}

/// Each board gets a 5 mm square for its own serial where its side is free
/// for the symbol and a margin of 1 mm around it, which holds its quiet zone
/// of four modules: in the middle of a bare top, beside whatever is in the
/// way, on the bottom when the top has no room, and nowhere when neither has
/// or when the array is asked to leave its boards unmarked.
#[test]
fn boards_get_a_serial_area_on_the_clearest_free_square_of_a_side() {
    let (top, bottom) = ("Board_Array_Marking_Top", "Board_Array_Marking_Bottom");
    let (layer, bounds, module) = board_serial_area(&serial_board_fixture("")).unwrap();
    // The symbol fills the square: 21 modules in 5 mm.
    assert_eq!((layer.as_str(), module.as_str()), (top, "0.238"));
    assert_bounds_close(bounds, (10.5, 0.5, 15.5, 5.5));

    // Each of these covers the top from x = 6 to 22: only the 8 mm on the
    // left has room for the square, 1 mm inside the edge and its quiet zone,
    // four modules of 5 / 21 mm, clear.
    let quiet = 4.0 * 5.0 / 21.0;
    let slot = r#"<LayerFeature layerRef="Rout"><Set><SlotCavity name="s" platingStatus="NONPLATED" plusTol="0" minusTol="0"><Location x="14" y="3"/><RectCenter width="16" height="12"/></SlotCavity></Set></LayerFeature>"#;
    // A part with no courtyard is where its package's outline says, moved
    // as the outline's own transform says.
    let part = format!(
        r#"<Package name="P" type="OTHER" pinOne="UNKNOWN" pinOneOrientation="OTHER">
      <Outline><Polygon><Xform xOffset="20"/>{}</Polygon><LineDesc lineWidth="0.05" lineEnd="ROUND"/></Outline>
    </Package>
    <Component refDes="U1" packageRef="P" part="P" layerRef="TOP" mountType="SMT">
      <Xform rotation="90"/><Location x="14" y="3"/>
    </Component>"#,
        rectangle(-26.0, -8.0, -14.0, 8.0)
    );
    let hole = r#"<LayerFeature layerRef="Drill"><Set><Hole name="h" diameter="16" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="14" y="3"/></Set></LayerFeature>"#;
    let in_the_way = [
        rectangle_feature("F.Courtyard", 6.0, -3.0, 22.0, 9.0),
        rectangle_feature("F.Silk", 6.0, -3.0, 22.0, 9.0),
        rectangle_feature("F.Mask", 6.0, -3.0, 22.0, 9.0),
        // A layer that names neither face is on both.
        rectangle_feature("Mask", 6.0, -3.0, 22.0, 9.0),
        rectangle_feature("Courtyard", 6.0, -3.0, 22.0, 9.0),
        hole.to_string(),
        slot.to_string(),
        // What a rout layer draws is cut out as its slots are.
        rectangle_feature("Rout", 6.0, -3.0, 22.0, 9.0),
        part,
    ];
    for feature in &in_the_way {
        let (layer, bounds, _) = board_serial_area(&serial_board_fixture(feature)).unwrap();
        assert_eq!(layer, top, "{feature}");
        assert!(
            close(bounds.width(), 5.0) && close(bounds.height(), 5.0),
            "{bounds:?}"
        );
        assert!(
            bounds.min.x >= -1.0 && bounds.min.y >= -2.0 && bounds.max.y <= 8.0,
            "{bounds:?} for {feature}"
        );
        if feature == hole {
            // Clear of the hole's edge, 8 mm from its centre.
            let nearest = Point::new(
                14.0_f64.clamp(bounds.min.x, bounds.max.x),
                3.0_f64.clamp(bounds.min.y, bounds.max.y),
            );
            assert!(
                (nearest.x - 14.0).hypot(nearest.y - 3.0) >= 8.0 + quiet,
                "{bounds:?}"
            );
        } else {
            assert!(bounds.max.x <= 6.0 - quiet, "{bounds:?} for {feature}");
        }
    }

    // What is on one side is not in the other's way.
    let covered_top = rectangle_feature("F.Courtyard", -2.0, -3.0, 28.0, 9.0);
    let (layer, bounds, _) = board_serial_area(&serial_board_fixture(&format!(
        "{covered_top}{}",
        rectangle_feature("B.Courtyard", 6.0, -3.0, 22.0, 9.0)
    )))
    .unwrap();
    assert_eq!(layer, bottom);
    assert!(
        bounds.min.x >= -1.0 && bounds.max.x <= 6.0 - quiet,
        "{bounds:?}"
    );

    // A via under the mask leaves it whole, on a side whose mask is known
    // by an opening somewhere.
    let via = format!(
        r#"<LayerFeature layerRef="Drill"><Set><Hole name="v" diameter="4" platingStatus="VIA" plusTol="0" minusTol="0" x="13" y="3"/></Set></LayerFeature>{}"#,
        rectangle_feature("F.Mask", 26.0, 7.0, 27.0, 8.0)
    );
    let (layer, bounds, _) = board_serial_area(&serial_board_fixture(&via)).unwrap();
    assert_eq!(layer, top);
    assert_bounds_close(bounds, (10.5, 0.5, 15.5, 5.5));

    // A stackup that lists no layers cannot tell what covers the via, so it
    // is in the way; the array is still made.
    let unlisted = serial_board_fixture(&via).replace(
        r#"  <Step name="board""#,
        r#"<Stackup name="S" overallThickness="1.6"/>
  <Step name="board""#,
    );
    let (layer, bounds, _) = board_serial_area(&unlisted).unwrap();
    assert_eq!(layer, top);
    assert!(
        bounds.max.x <= 11.0 - quiet || bounds.min.x >= 15.0 + quiet,
        "{bounds:?}"
    );

    // A cavity cut into the top leaves the bottom under it whole.
    let cavity = slot.replace(r#"layerRef="Rout""#, r#"layerRef="Cavity""#);
    let (layer, bounds, _) =
        board_serial_area(&serial_board_fixture(&format!("{covered_top}{cavity}"))).unwrap();
    assert_eq!(layer, bottom);
    assert_bounds_close(bounds, (10.5, 0.5, 15.5, 5.5));

    // A gap wide enough for the square alone, 1 mm inside the edge, is too
    // narrow for its quiet zone.
    let narrow = rectangle_feature("F.Silk", 4.5, -3.0, 28.0, 9.0);
    let (layer, _, _) = board_serial_area(&serial_board_fixture(&narrow)).unwrap();
    assert_eq!(layer, bottom);

    // The quiet zone is square: a pocket of the top with room for one place
    // holds it, and does not with a mask opening in the corner of its quiet
    // zone, farther from the square than the zone is wide.
    let pocket: String = [
        (-2.0, -3.0, 9.3, 9.0),
        (16.7, -3.0, 28.0, 9.0),
        (9.3, -3.0, 16.7, -0.7),
        (9.3, 6.7, 16.7, 9.0),
    ]
    .iter()
    .map(|&(x0, y0, x1, y1)| rectangle_feature("F.Silk", x0, y0, x1, y1))
    .collect();
    let (layer, bounds, _) = board_serial_area(&serial_board_fixture(&pocket)).unwrap();
    assert_eq!(layer, top);
    assert_bounds_close(bounds, (10.5, 0.5, 15.5, 5.5));
    let opening = rectangle_feature("F.Mask", 9.55, -0.45, 9.65, -0.35);
    let (layer, _, _) =
        board_serial_area(&serial_board_fixture(&format!("{pocket}{opening}"))).unwrap();
    assert_eq!(layer, bottom);

    let covered = format!(
        "{covered_top}{}",
        rectangle_feature("B.Silk", -2.0, -3.0, 28.0, 9.0)
    );
    assert!(board_serial_area(&serial_board_fixture(&covered)).is_none());
    let covered = rectangle_feature("Mask", -2.0, -3.0, 28.0, 9.0);
    assert!(board_serial_area(&serial_board_fixture(&covered)).is_none());

    // A courtyard the source left incomplete says nothing of where its part
    // ends, though the piece of it that was read is out of the way.
    let incomplete = format!(
        r#"<LayerFeature layerRef="F.Courtyard"><Set polarity="POSITIVE"><Features><Polygon>{}</Polygon></Features><Features><Location x="14" y="3"/><UserPrimitiveRef id="missing"/></Features></Set></LayerFeature>"#,
        rectangle(-1.0, -2.0, 0.0, -1.0)
    );
    assert!(board_serial_area(&serial_board_fixture(&incomplete)).is_none());

    // Asked to leave the boards unmarked, an array declares no area on a
    // board with room for one, and makes no layer for it.
    let unmarked = create_board_array(
        &serial_board_fixture(""),
        &options(3, 6, BoardMarginMm::all(5.0), BoardMarginMm::all(5.0)),
        false,
        Separation::VScore,
        BoardSerial::Skip,
        Resolution::default(),
    )
    .unwrap()
    .xml;
    assert!(!unmarked.contains("diode.marking_area") && !unmarked.contains("Board_Array_Marking"));
}

/// A design's QR part is where the serial goes when it leaves the board
/// bare for the mark and its quiet zone, whatever else is free; one with
/// legend ink in either, with its quiet zone past the board's edge, or
/// turned too far to hold the symbol, is not.
#[test]
fn a_qr_part_left_bare_is_the_board_serial_area() {
    let part_at = |x: f64, package: &str, rotation: f64, legend: &str| {
        serial_board_fixture(&format!(
            r#"<Package name="{package}" type="OTHER" pinOne="UNKNOWN" pinOneOrientation="OTHER">
      <Outline><Polygon>{}</Polygon><LineDesc lineWidth="0.05" lineEnd="ROUND"/></Outline>
    </Package>
    <Component refDes="QR1" packageRef="{package}" part="QR" layerRef="BOTTOM" mountType="SMT">
      <Xform rotation="{rotation}" mirror="true"/><Location x="{x}" y="3"/>
    </Component>
    {legend}"#,
            rectangle(-2.75, -2.75, 2.75, 2.75)
        ))
    };
    let part =
        |package: &str, rotation: f64, legend: &str| part_at(20.0, package, rotation, legend);
    let (top, bottom) = ("Board_Array_Marking_Top", "Board_Array_Marking_Bottom");
    let middle_of_the_top = (10.5, 0.5, 15.5, 5.5);

    let (layer, bounds, module) = board_serial_area(&part("QR_5mm_3", 90.0, "")).unwrap();
    assert_eq!((layer.as_str(), module.as_str()), (bottom, "0.238"));
    assert_bounds_close(bounds, (17.5, 0.5, 22.5, 5.5));

    // Legend ink past the quiet zone, 0.95 mm around the square, is not in
    // the way, and ink on the other side is not either.
    let beside = |x: f64, layer: &str| line_feature(layer, (x, 0.5), (x, 5.5), 0.12);
    for clear in [beside(16.4, "B.Silk"), beside(20.0, "F.Silk")] {
        let (layer, bounds, _) = board_serial_area(&part("QR_5mm_3", 90.0, &clear)).unwrap();
        assert_eq!(layer, bottom, "{clear}");
        assert_bounds_close(bounds, (17.5, 0.5, 22.5, 5.5));
    }

    // A larger part takes larger modules.
    let (layer, bounds, module) = board_serial_area(&part("QR_8mm", 0.0, "")).unwrap();
    assert_eq!((layer.as_str(), module.as_str()), (bottom, "0.38"));
    assert_bounds_close(bounds, (16.0, -1.0, 24.0, 7.0));

    let filled = rectangle_feature("B.Silk", 17.5, 0.5, 22.5, 5.5);
    for unusable in [
        part("QR_5mm_3", 90.0, &filled),
        part("QR_5mm_3", 90.0, &beside(16.7, "B.Silk")),
        part("QR_5mm_3", 45.0, ""),
        // On the board to x = 27.5, but its quiet zone passes the edge at 28.
        part_at(25.0, "QR_5mm_3", 90.0, ""),
    ] {
        let (layer, bounds, _) = board_serial_area(&unusable).unwrap();
        assert_eq!(layer, top);
        assert_bounds_close(bounds, middle_of_the_top);
    }
}
