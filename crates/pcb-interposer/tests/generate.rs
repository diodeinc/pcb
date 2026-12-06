//! End-to-end: a board-array style panel in, a parseable interposer out.

use pcb_interposer::Layers;
use pcb_sexpr::SexprKind;

/// A miniature "panel": A7-sized rounded-rect profile, two NPTH tooling
/// holes (one exactly on an A7-tile corner spot, which must dedupe), one
/// global fiducial per face, and a second top fiducial sitting on a tile
/// corner spot (which must yield to the tile hole).
const PANEL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="FABRICATION"/>
    <StepRef name="array"/>
    <DictionaryStandard units="MILLIMETER"/>
  </Content>
  <Bom name="BOM_board">
    <BomHeader assembly="board" revision="1.0">
      <StepRef name="array"/>
    </BomHeader>
    <BomItem OEMDesignNumberRef="TP_DP" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="TP1" packageRef="TestPoint_ICT" populate="true" layerRef="BOTTOM"/>
      <Characteristics category="ELECTRICAL">
        <Textual textualCharacteristicName="Ict" textualCharacteristicValue="usb_dp"/>
        <Textual textualCharacteristicName="Path" textualCharacteristicValue="TP_DP.TP"/>
      </Characteristics>
    </BomItem>
    <BomItem OEMDesignNumberRef="TP_DM" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="TP2" packageRef="TestPoint_ICT" populate="true" layerRef="BOTTOM"/>
      <Characteristics category="ELECTRICAL">
        <Textual textualCharacteristicName="Ict" textualCharacteristicValue="usb_dm"/>
        <Textual textualCharacteristicName="Path" textualCharacteristicValue="TP_DM.TP"/>
      </Characteristics>
    </BomItem>
    <BomItem OEMDesignNumberRef="TP_VT" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="TP3" packageRef="TestPoint_ICT" populate="true" layerRef="BOTTOM"/>
      <Characteristics category="ELECTRICAL">
        <Textual textualCharacteristicName="Ict" textualCharacteristicValue="vtarget"/>
        <Textual textualCharacteristicName="Path" textualCharacteristicValue="TP_VT.TP"/>
      </Characteristics>
    </BomItem>
    <BomItem OEMDesignNumberRef="TP_VU" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="TP4" packageRef="TestPoint_ICT" populate="true" layerRef="BOTTOM"/>
      <Characteristics category="ELECTRICAL">
        <Textual textualCharacteristicName="Ict" textualCharacteristicValue="vusb"/>
        <Textual textualCharacteristicName="Path" textualCharacteristicValue="TP_VU.TP"/>
      </Characteristics>
    </BomItem>
    <BomItem OEMDesignNumberRef="TP_G" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="TP5" packageRef="TestPoint_ICT" populate="true" layerRef="BOTTOM"/>
      <Characteristics category="ELECTRICAL">
        <Textual textualCharacteristicName="Ict" textualCharacteristicValue="gnd"/>
        <Textual textualCharacteristicName="Path" textualCharacteristicValue="TP_G.TP"/>
      </Characteristics>
    </BomItem>
    <BomItem OEMDesignNumberRef="TP_SWDIO" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="TP6" packageRef="TestPoint_ICT" populate="true" layerRef="BOTTOM"/>
      <Characteristics category="ELECTRICAL">
        <Textual textualCharacteristicName="Ict" textualCharacteristicValue="swdio"/>
        <Textual textualCharacteristicName="Path" textualCharacteristicValue="TP_SWDIO.TP"/>
      </Characteristics>
    </BomItem>
  </Bom>
  <Ecad name="ecad">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="TOP" layerFunction="CONDUCTOR" side="TOP" polarity="POSITIVE"/>
      <Layer name="BOTTOM" layerFunction="CONDUCTOR" side="BOTTOM" polarity="POSITIVE"/>
      <Layer name="Board_Array_Drill" layerFunction="DRILL" polarity="POSITIVE"/>
      <Stackup name="stackup" overallThickness="1.6" tolPlus="0.0" tolMinus="0.0">
        <StackupGroup name="group" thickness="1.6" tolPlus="0.0" tolMinus="0.0"/>
      </Stackup>
      <Step name="layout">
        <Datum x="0.0" y="0.0"/>
        <Component refDes="TP1" layerRef="BOTTOM" part="TP_DP" mountType="SMT">
          <Location x="5.0" y="5.0"/>
        </Component>
        <Component refDes="TP2" layerRef="BOTTOM" part="TP_DM" mountType="SMT">
          <Location x="7.0" y="5.0"/>
        </Component>
        <Component refDes="TP3" layerRef="BOTTOM" part="TP_VT" mountType="SMT">
          <Location x="9.0" y="5.0"/>
        </Component>
        <Component refDes="TP4" layerRef="BOTTOM" part="TP_VU" mountType="SMT">
          <Location x="11.0" y="5.0"/>
        </Component>
        <Component refDes="TP5" layerRef="BOTTOM" part="TP_G" mountType="SMT">
          <Location x="13.0" y="5.0"/>
        </Component>
        <Component refDes="TP6" layerRef="BOTTOM" part="TP_SWDIO" mountType="SMT">
          <Location x="15.0" y="5.0"/>
        </Component>
      </Step>
      <Step name="board_cell">
        <Datum x="0.0" y="0.0"/>
        <StepRepeat stepRef="layout" x="2.0" y="3.0" nx="1" ny="1" dx="0" dy="0" angle="0.00" mirror="false"/>
      </Step>
      <Step name="array">
        <Datum x="0.0" y="0.0"/>
        <StepRepeat stepRef="board_cell" x="10.0" y="10.0" nx="1" ny="2" dx="0" dy="40.0" angle="0.00" mirror="false"/>
        <Profile>
          <Polygon>
            <PolyBegin x="0.0" y="3.0"/>
            <PolyStepSegment x="0.0" y="102.0"/>
            <PolyStepCurve x="3.0" y="105.0" centerX="3.0" centerY="102.0" clockwise="true"/>
            <PolyStepSegment x="71.0" y="105.0"/>
            <PolyStepCurve x="74.0" y="102.0" centerX="71.0" centerY="102.0" clockwise="true"/>
            <PolyStepSegment x="74.0" y="3.0"/>
            <PolyStepCurve x="71.0" y="0.0" centerX="71.0" centerY="3.0" clockwise="true"/>
            <PolyStepSegment x="3.0" y="0.0"/>
            <PolyStepCurve x="0.0" y="3.0" centerX="3.0" centerY="3.0" clockwise="true"/>
          </Polygon>
        </Profile>
        <LayerFeature layerRef="Board_Array_Drill">
          <Set polarity="POSITIVE">
            <Hole name="t0" type="CIRCLE" diameter="2.1" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="3.0" y="102.0"/>
            <Hole name="t1" type="CIRCLE" diameter="2.0" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="20.0" y="2.5"/>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="TOP">
          <Set polarity="POSITIVE">
            <GlobalFiducial>
              <Location x="10.0" y="3.85"/>
              <Circle diameter="1"/>
            </GlobalFiducial>
            <GlobalFiducial>
              <Location x="71.5" y="3.5"/>
              <Circle diameter="1"/>
            </GlobalFiducial>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="BOTTOM">
          <Set polarity="POSITIVE">
            <GlobalFiducial>
              <Location x="11.0" y="3.85"/>
              <Circle diameter="1"/>
            </GlobalFiducial>
          </Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#;

fn import(xml: &str) -> pcb_ir::dialects::ipc::Design {
    let ipc = ipc2581::Ipc2581::parse(xml).expect("panel fixture parses");
    pcb_ir::import::ipc2581::import_design(&ipc, pcb_ir::geom::Resolution::default())
        .expect("panel fixture imports")
}

#[test]
fn generates_a_parseable_interposer() {
    let design = import(PANEL);
    let panel = pcb_interposer::panel::extract(&design).expect("panel extracts");

    assert_eq!((panel.width, panel.height), (74.0, 105.0));
    // The hole at (3, 102) Y-up is (3, 3) Y-down — an exact A7-tile corner
    // spot, so only three tile holes are added on top of the panel's two.
    assert_eq!(panel.holes.len(), 5);
    // The fiducial near the (71, 102) tile corner hole is dropped; the
    // tile is the fixture contract.
    assert_eq!(panel.fids_top.len(), 1);
    assert_eq!(panel.fids_bottom.len(), 1);
    assert_eq!(panel.outline.len(), 8);

    let lands = pcb_interposer::pattern::oriented_s13(panel.width, panel.height);
    let contacts =
        pcb_interposer::contacts::extract_contacts(&design, panel.height).expect("contacts");
    let plan = pcb_interposer::plan::plan(contacts, &lands, &[]).expect("plan");
    let text = pcb_interposer::emit::board(&panel, &lands, Some(&plan), Layers::Two);
    let root = pcb_sexpr::parse(&text).expect("board parses");
    let SexprKind::List(items) = &root.kind else {
        panic!("root is a list");
    };
    let count = |name: &str| {
        items
            .iter()
            .filter(|item| {
                matches!(&item.kind, SexprKind::List(children)
                    if children.first().and_then(|c| c.as_atom()) == Some(name))
            })
            .count()
    };
    // 5 holes + 2 fids + 156 lands + 12 pogos (2 boards × 6 contacts).
    assert_eq!(count("footprint"), 175);
    assert_eq!(count("zone"), 2);
    // Stitch vias are the route step's job; the emitted board has none.
    assert_eq!(count("via"), 0);
    // The four corner mate-detect pairs come pre-shorted.
    assert_eq!(count("segment"), 4);
    assert_eq!(
        text.matches("\"DETECT_").count(),
        12,
        "two pads + their shorting track, x4"
    );
    assert_eq!(count("gr_arc"), 4);
    assert_eq!(count("gr_line"), 4);
    // Nets are named where they are used; the file carries no net table.
    assert_eq!(count("net"), 0);
    // GND: 60 lands, 2 gnd pogos, and the two zones.
    assert_eq!(text.matches("(net \"GND\")").count(), 64);
    // Every planned net appears on both faces: its pogo pad and its land.
    for board in [0, 1] {
        let net = format!("\"B{board}.TP_DP.TP\"");
        assert_eq!(text.matches(net.as_str()).count(), 2, "pogo + land");
    }
    assert_eq!(text.matches("Interposer:806-22-001-30-0xx191").count(), 12);

    // Deterministic output.
    assert_eq!(
        text,
        pcb_interposer::emit::board(&panel, &lands, Some(&plan), Layers::Two)
    );

    // Without a plan the board stays bare: no pogos, no planned nets.
    let bare = pcb_interposer::emit::board(&panel, &lands, None, Layers::Two);
    assert!(!bare.contains("Pogo_Pad"));
    assert!(!bare.contains("B0.TP_DP.TP"));
}

#[test]
fn four_layers_add_inner_gnd_planes() {
    let design = import(PANEL);
    let panel = pcb_interposer::panel::extract(&design).expect("panel extracts");
    let lands = pcb_interposer::pattern::oriented_s13(panel.width, panel.height);
    let four = pcb_interposer::emit::board(&panel, &lands, None, Layers::Four);
    pcb_sexpr::parse(&four).expect("board parses");
    // One GND pour per copper layer, on the default 4-layer stackup.
    for layer in ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"] {
        assert!(four.contains(&format!("(net \"GND\")\n\t\t(layer \"{layer}\")")));
    }
    assert!(four.contains("(thickness 1.6062)"));
}

#[test]
fn plans_the_fixture_map() {
    let design = import(PANEL);
    let panel = pcb_interposer::panel::extract(&design).expect("panel extracts");
    let lands = pcb_interposer::pattern::oriented_s13(panel.width, panel.height);
    let contacts =
        pcb_interposer::contacts::extract_contacts(&design, panel.height).expect("contacts");
    // 2 board instances × 6 marked components.
    assert_eq!(contacts.len(), 12);
    // Board 1 sits one grid pitch below board 0 in the Y-down frame.
    let tp1 = |board: u32| {
        contacts
            .iter()
            .find(|c| c.board == board && c.refdes == "TP1")
            .unwrap()
    };
    assert_eq!(tp1(0).xy[0], tp1(1).xy[0]);
    assert!((tp1(0).xy[1] - tp1(1).xy[1] - 40.0).abs() < 1e-9);

    let plan = pcb_interposer::plan::plan(contacts, &lands, &[]).expect("plan");
    assert_eq!(plan.boards_total, 2);
    assert_eq!(plan.tested, vec![0, 1]);
    // 12 contacts bound: 10 to lands, 2 gnd to the pour.
    assert_eq!(plan.bindings.len(), 12);
    assert_eq!(plan.bindings.iter().filter(|b| b.land.is_none()).count(), 2);
    for binding in &plan.bindings {
        let contact = &plan.contacts[binding.contact];
        match binding.land {
            None => assert_eq!(binding.net, "GND"),
            Some(land) => {
                // Role-faithful: a contact lands on its own role's land
                // (low-speed collapses onto Ls).
                let land_role = lands[land].role;
                assert_eq!(land_role, contact.role);
                assert_eq!(
                    binding.net,
                    format!(
                        "B{}.{}.TP",
                        contact.board,
                        contact.path.trim_end_matches(".TP")
                    )
                );
            }
        }
    }
    // The USB pair of one board shares a kit block.
    let block_of = |refdes: &str| {
        let binding = plan
            .bindings
            .iter()
            .find(|b| {
                let c = &plan.contacts[b.contact];
                c.board == 0 && c.refdes == refdes
            })
            .unwrap();
        lands[binding.land.unwrap()].block
    };
    assert_eq!(block_of("TP1"), block_of("TP2"));

    // The JSON document is deterministic.
    let json = pcb_interposer::plan::to_json(&plan, &panel, &lands);
    let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
    assert_eq!(value["boards_total"], 2);
    assert_eq!(value["bindings"].as_array().unwrap().len(), 12);
}

#[test]
fn refuses_non_standard_panel_sizes() {
    let profile = PANEL.find("<Profile>").unwrap()..PANEL.find("</Profile>").unwrap();
    let mut custom = PANEL.to_owned();
    custom.replace_range(
        profile,
        r#"<Profile><Polygon>
            <PolyBegin x="0.0" y="0.0"/>
            <PolyStepSegment x="94.0" y="0.0"/>
            <PolyStepSegment x="94.0" y="82.0"/>
            <PolyStepSegment x="0.0" y="82.0"/>
            <PolyStepSegment x="0.0" y="0.0"/>
          </Polygon>"#,
    );
    let err = pcb_interposer::panel::extract(&import(&custom)).unwrap_err();
    assert!(err.to_string().contains("unsupported panel size"), "{err}");
}

#[test]
fn arc_midpoints_stay_on_the_radius() {
    let design = import(PANEL);
    let panel = pcb_interposer::panel::extract(&design).expect("panel extracts");
    for outline in &panel.outline {
        if let pcb_interposer::panel::Outline::Arc { start, mid, end } = outline {
            // All fixture arcs are 3 mm corner rounds; the mid point must
            // sit on the same circle as the endpoints.
            let chord = ((end[0] - start[0]).powi(2) + (end[1] - start[1]).powi(2)).sqrt();
            assert!((chord - 3.0 * std::f64::consts::SQRT_2).abs() < 1e-9);
            let to_mid = ((mid[0] - start[0]).powi(2) + (mid[1] - start[1]).powi(2)).sqrt();
            // Start-to-mid spans half the 90° sweep.
            assert!((to_mid - 2.0 * 3.0 * (std::f64::consts::PI / 8.0).sin()).abs() < 1e-9);
        }
    }
}

/// Board-array creation packs the array in a Step of its own and may turn
/// it on the sheet: here by a half turn about the sheet's centre, which
/// carries (x, y) to (74 - x, 105 - y) in either frame.
#[test]
fn follows_an_array_the_sheet_turns() {
    let profile = &PANEL[PANEL.find("<Profile>").unwrap()..PANEL.find("</Profile>").unwrap()];
    let turned = PANEL
        .replace(r#"<Step name="array">"#, r#"<Step name="array_packing">"#)
        // A breakaway tab's perforation, on the tooling holes' layer.
        .replace(
            r#"<LayerFeature layerRef="Board_Array_Drill">"#,
            r#"<LayerFeature layerRef="Board_Array_Drill">
          <Set polarity="POSITIVE">
            <NonstandardAttribute name="diode.array_separation" type="STRING" value="mouse_bite"/>
            <Hole name="b0" type="CIRCLE" diameter="0.5" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="30.0" y="50.0"/>
          </Set>"#,
        )
        .replace(
            "</CadData>",
            &format!(
                r#"<Step name="array">
        <Datum x="0.0" y="0.0"/>
        <StepRepeat stepRef="array_packing" x="74.0" y="105.0" nx="1" ny="1" dx="0" dy="0" angle="180.00" mirror="false"/>
        {profile}</Profile>
      </Step>
    </CadData>"#
            ),
        );
    let design = import(&turned);
    let panel = pcb_interposer::panel::extract(&design).expect("panel extracts");
    let near = |a: [f64; 2], b: [f64; 2]| (a[0] - b[0]).abs() < 1e-9 && (a[1] - b[1]).abs() < 1e-9;

    // The tooling holes at (3, 102) and (20, 2.5), Y up, in the packing.
    let hole = |at, diameter| {
        panel
            .holes
            .iter()
            .any(|&(hole, size)| near(hole, at) && size == diameter)
    };
    assert!(hole([71.0, 102.0], 2.1), "{:?}", panel.holes);
    assert!(hole([54.0, 2.5], 2.0), "{:?}", panel.holes);
    // The interposer registers on tooling holes; it is not perforated.
    assert!(!hole([44.0, 50.0], 0.5), "{:?}", panel.holes);
    // The bottom fiducial at (11, 3.85), Y up, in the packing.
    assert!(near(panel.fids_bottom[0], [63.0, 3.85]));

    // TP1 sits at (5, 5) in a board the cell places at (2, 3), in cells the
    // packing places at (10, 10) and (10, 50).
    let contacts =
        pcb_interposer::contacts::extract_contacts(&design, panel.height).expect("contacts");
    assert_eq!(contacts.len(), 12);
    let tp1 = |board: u32| {
        contacts
            .iter()
            .find(|c| c.board == board && c.refdes == "TP1")
            .unwrap()
            .xy
    };
    assert!(near(tp1(0), [57.0, 18.0]), "{:?}", tp1(0));
    assert!(near(tp1(1), [57.0, 58.0]), "{:?}", tp1(1));
}
