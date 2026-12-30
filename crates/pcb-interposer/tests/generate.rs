//! End-to-end: a board-array style panel in, a parseable interposer out.

use pcb_interposer::{Bed, CellUse, Footprints, Layers, Options};
use pcb_sexpr::SexprKind;

/// A miniature "panel": A7-sized rounded-rect profile, two NPTH tooling
/// holes (one exactly on an A7-tile corner spot, which must dedupe) and
/// one mouse-bite perforation (which must be left out), one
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
          <Set polarity="POSITIVE">
            <NonstandardAttribute name="diode.array_separation" type="STRING" value="mouse_bite"/>
            <Hole name="t2" type="CIRCLE" diameter="0.381" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="30.0" y="40.0"/>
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

fn import(xml: &str) -> (ipc2581::Ipc2581, pcb_ir::dialects::ipc::Design) {
    let ipc = ipc2581::Ipc2581::parse(xml).expect("panel fixture parses");
    let design = pcb_ir::import::ipc2581::import_design(&ipc, pcb_ir::geom::Resolution::default())
        .expect("panel fixture imports");
    (ipc, design)
}

#[test]
fn generates_a_parseable_interposer() {
    let (ipc, design) = import(PANEL);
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
    let contacts = pcb_interposer::contacts::extract_contacts(
        &ipc,
        &design,
        panel.height,
        Footprints::IctOnly,
    )
    .expect("contacts");
    let plan = pcb_interposer::plan::plan(
        contacts,
        &lands,
        &[],
        None,
        Bed::S13,
        pcb_interposer::CellUse::Split,
        pcb_interposer::Share::None,
    )
    .expect("plan");
    let text = pcb_interposer::emit::board(
        &panel,
        &lands,
        Bed::S13,
        Some(&plan),
        &[],
        Layers::Two,
        None,
    );
    let root = pcb_sexpr::parse(&text).expect("board parses");
    let SexprKind::List(items) = &root.kind else {
        panic!("root is a list");
    };
    // The bed's pogos land on bare bottom copper: ENIG, on two layers too.
    assert!(text.contains("(copper_finish \"ENIG\")"));
    // The assembly BOM line names the exact pogo part.
    assert!(text.contains("(property \"Value\" \"806-22-001-30-012191\""));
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
    // The four corner mate-detect pairs come pre-shorted, and each
    // board's one VTarget contact ties its bank's second land in.
    assert_eq!(count("segment"), 6);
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
        pcb_interposer::emit::board(
            &panel,
            &lands,
            Bed::S13,
            Some(&plan),
            &[],
            Layers::Two,
            None
        )
    );

    // Without a plan the board stays bare: no pogos, no planned nets.
    let bare = pcb_interposer::emit::board(&panel, &lands, Bed::S13, None, &[], Layers::Two, None);
    assert!(!bare.contains("Pogo_Pad"));
    assert!(!bare.contains("B0.TP_DP.TP"));
}

#[test]
fn four_layers_add_inner_gnd_planes() {
    let (_, design) = import(PANEL);
    let panel = pcb_interposer::panel::extract(&design).expect("panel extracts");
    let lands = pcb_interposer::pattern::oriented_s13(panel.width, panel.height);
    let four = pcb_interposer::emit::board(&panel, &lands, Bed::S13, None, &[], Layers::Four, None);
    pcb_sexpr::parse(&four).expect("board parses");
    // One GND pour per copper layer, on the default 4-layer stackup.
    for layer in ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"] {
        assert!(four.contains(&format!("(net \"GND\")\n\t\t(layer \"{layer}\")")));
    }
    assert!(four.contains("(thickness 1.6062)"));
}

#[test]
fn four_signal_layers_route_on_in2() {
    let (_, design) = import(PANEL);
    let panel = pcb_interposer::panel::extract(&design).expect("panel extracts");
    let lands = pcb_interposer::pattern::oriented_s13(panel.width, panel.height);
    let four = pcb_interposer::emit::board(
        &panel,
        &lands,
        Bed::S13,
        None,
        &[],
        Layers::FourSignal,
        None,
    );
    pcb_sexpr::parse(&four).expect("board parses");
    // GND under the top face; In2 a pour-free signal layer.
    for layer in ["F.Cu", "In1.Cu", "B.Cu"] {
        assert!(four.contains(&format!("(net \"GND\")\n\t\t(layer \"{layer}\")")));
    }
    assert!(!four.contains("(net \"GND\")\n\t\t(layer \"In2.Cu\")"));
    assert!(four.contains("\"In1.Cu\" power"));
    assert!(four.contains("\"In2.Cu\" signal"));
    assert_eq!("4-signal".parse::<Layers>(), Ok(Layers::FourSignal));
}

#[test]
fn plans_the_fixture_map() {
    let (ipc, design) = import(PANEL);
    let panel = pcb_interposer::panel::extract(&design).expect("panel extracts");
    let lands = pcb_interposer::pattern::oriented_s13(panel.width, panel.height);
    let contacts = pcb_interposer::contacts::extract_contacts(
        &ipc,
        &design,
        panel.height,
        Footprints::IctOnly,
    )
    .expect("contacts");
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

    let plan = pcb_interposer::plan::plan(
        contacts,
        &lands,
        &[],
        None,
        Bed::S13,
        pcb_interposer::CellUse::Split,
        pcb_interposer::Share::None,
    )
    .expect("plan");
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

    // Net classes bind by exact net name: VTarget wide, the USB pair USB.
    let project: serde_json::Value = serde_json::from_str(&pcb_interposer::emit::project(
        Bed::S13,
        Some(&plan),
        Layers::Two,
    ))
    .expect("project is json");
    let class_of = |net: &str| {
        project["net_settings"]["netclass_patterns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["pattern"] == net)
            .map(|entry| entry["netclass"].as_str().unwrap().to_string())
    };
    assert_eq!(class_of("B0.TP_DP.TP").as_deref(), Some("USB"));
    assert_eq!(class_of("B1.TP_VT.TP").as_deref(), Some("Power"));
    assert_eq!(class_of("B0.TP_SWDIO.TP"), None);

    // The JSON document is deterministic.
    let json = pcb_interposer::plan::to_json(&plan, &panel, &lands, None, None);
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
    let err = pcb_interposer::panel::extract(&import(&custom).1).unwrap_err();
    assert!(err.to_string().contains("unsupported panel size"), "{err}");
}

#[test]
fn arc_midpoints_stay_on_the_radius() {
    let (_, design) = import(PANEL);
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

#[test]
fn switchyard_rev1_carries_its_alignment() {
    let panel = pcb_interposer::panel::Panel {
        width: 105.0,
        height: 74.0,
        outline: Vec::new(),
        holes: Vec::new(),
        fids_top: Vec::new(),
        fids_bottom: Vec::new(),
        mouse_bites: Vec::new(),
        envelope: None,
        shrouded: None,
        face_down: false,
    };
    let bed = Bed::SwitchyardRev1;
    let panel = bed.fit(panel);
    // Cut to the bench interposer zone, with its own three fiducials.
    assert_eq!(panel.outline.len(), 4);
    assert_eq!(panel.fids_top.len(), 3);
    let lands = bed.lands(panel.width, panel.height).expect("rev-1 lands");
    let straps = bed.id_straps(&lands, Some(433)).expect("straps");
    let text = pcb_interposer::emit::board(&panel, &lands, bed, None, &straps, Layers::Two, None);
    // ID 433 (digits 1 2 3 0 1, check 1) straps ID1, ID5 and ID6 to ID7,
    // ID2 to ID8 and ID4 to GND, and leaves ID3 open.
    // Each strapped land, a stub from it to its net's lane, and the lane:
    // ID7 just above the ID row (y 67), ID8 just below it, both locked.
    assert_eq!(text.matches("(net \"ID7\")").count(), 4 + 4 + 1);
    assert_eq!(text.matches("(net \"ID8\")").count(), 2 + 2 + 1);
    assert!(text.contains("(start 16 65.625)\n\t\t(end 80.5 65.625)"));
    assert!(text.contains("(start 26.5 68.375)\n\t\t(end 83.5 68.375)"));
    assert_eq!(text.matches("(locked yes)").count(), 2 + 4 + 1 + 2 + 1);
    pcb_sexpr::parse(&text).expect("board parses");
    // DW1 and the five M3 clearances are round, DW2 a slot along x; each
    // keeps copper outside its Ø6 keep-out.
    assert_eq!(text.matches("Interposer:Alignment_").count(), 7);
    assert_eq!(text.matches("(drill 3.4)").count(), 5);
    assert!(text.contains("(drill 3.05)"));
    assert!(text.contains("(drill oval 4 3.05)"));
    assert!(text.contains("(drill 3.4)"));
    assert!(text.contains("(clearance 1.475)"));
    assert!(text.contains("(clearance 1.3)"));
    assert_eq!(text.matches("Interposer:Mate_Pad_D2mm").count(), 128);
    assert!(text.contains("(start 0 0)\n\t\t(end 105 0)"));

    // VTarget and the signal lanes may carry 60 V: their classes keep the
    // coated 0.13 mm, and the custom rules 0.6 mm at bare pads.
    let project: serde_json::Value =
        serde_json::from_str(&pcb_interposer::emit::project(bed, None, Layers::Two))
            .expect("project is json");
    let classes = project["net_settings"]["classes"].as_array().unwrap();
    for name in ["HV", "Power"] {
        let class = classes.iter().find(|c| c["name"] == name).unwrap();
        assert_eq!(class["clearance"], 0.13, "{name}");
    }
    let usb = classes.iter().find(|c| c["name"] == "USB").unwrap();
    assert_eq!(usb["clearance"], 0.1);
    let rules = pcb_interposer::emit::rules(bed, Layers::Two).expect("rev-1 has high voltage");
    assert_eq!(rules.matches("(min 0.6mm)").count(), 2);
    assert!(rules.contains("B.hasNetclass('HV') || B.hasNetclass('Power')"));
    assert!(pcb_interposer::emit::rules(Bed::S13, Layers::Two).is_none());

    // Over two inner GND planes every class keeps the exposed 0.6 mm, so
    // no custom rules; the bench zone's edge at y 74 still leaves room for
    // the strap lanes at that clearance.
    assert_eq!(Layers::Four.uniform_clearance(bed), Some(0.6));
    assert_eq!(Layers::Four.uniform_clearance(Bed::S13), None);
    assert_eq!(Layers::FourSignal.uniform_clearance(bed), None);
    let project: serde_json::Value =
        serde_json::from_str(&pcb_interposer::emit::project(bed, None, Layers::Four))
            .expect("project is json");
    for class in project["net_settings"]["classes"].as_array().unwrap() {
        assert_eq!(class["clearance"], 0.6, "{}", class["name"]);
    }
    assert!(pcb_interposer::emit::rules(bed, Layers::Four).is_none());
    let four = pcb_interposer::emit::board(&panel, &lands, bed, None, &straps, Layers::Four, None);
    pcb_sexpr::parse(&four).expect("board parses");
    assert_eq!(four.matches("(net \"ID7\")").count(), 4 + 4 + 1);
    assert_eq!(four.matches("(locked yes)").count(), 2 + 4 + 1 + 2 + 1);
}

/// A single board export: a 150 × 30 mm board probed on its top face,
/// its test points spread wider (130 mm) than the Switchyard bed (95 mm),
/// and more digital lines than one cell's lanes.
fn single_board() -> String {
    let roles = [
        ("vtarget", 10.0, 5.0),
        ("vusb", 25.0, 25.0),
        ("gnd", 40.0, 5.0),
        ("swclk", 60.0, 15.0),
        ("swdio", 64.0, 15.0),
        ("nrst", 68.0, 15.0),
        ("ls", 80.0, 5.0),
        ("ls", 100.0, 25.0),
        ("ls", 120.0, 5.0),
        ("ls", 140.0, 20.0),
    ];
    let mut bom = String::new();
    let mut components = String::new();
    for (i, (ict, x, y)) in roles.iter().enumerate() {
        let n = i + 1;
        // TP10 keeps its role on a plain pad footprint: still probed.
        let package = if n == 10 {
            "TestPoint_Pad_D1.0mm"
        } else {
            "TestPoint_ICT"
        };
        bom += &format!(
            r#"    <BomItem OEMDesignNumberRef="TP{n}" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="TP{n}" packageRef="{package}" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL">
        <Textual textualCharacteristicName="Ict" textualCharacteristicValue="{ict}"/>
        <Textual textualCharacteristicName="Path" textualCharacteristicValue="TP{n}.TP"/>
      </Characteristics>
    </BomItem>
"#
        );
        components += &format!(
            r#"        <Component refDes="TP{n}" layerRef="TOP" part="TP{n}" mountType="SMT">
          <Location x="{x}" y="{y}"/>
        </Component>
"#
        );
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="FABRICATION"/>
    <StepRef name="board"/>
    <DictionaryStandard units="MILLIMETER"/>
  </Content>
  <Bom name="BOM_board">
    <BomHeader assembly="board" revision="1.0">
      <StepRef name="board"/>
    </BomHeader>
{bom}  </Bom>
  <Ecad name="ecad">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="TOP" layerFunction="CONDUCTOR" side="TOP" polarity="POSITIVE"/>
      <Layer name="BOTTOM" layerFunction="CONDUCTOR" side="BOTTOM" polarity="POSITIVE"/>
      <Step name="board">
        <Datum x="0.0" y="0.0"/>
        <Profile>
          <Polygon>
            <PolyBegin x="0.0" y="0.0"/>
            <PolyStepSegment x="150.0" y="0.0"/>
            <PolyStepSegment x="150.0" y="30.0"/>
            <PolyStepSegment x="0.0" y="30.0"/>
            <PolyStepSegment x="0.0" y="0.0"/>
          </Polygon>
        </Profile>
{components}      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#
    )
}

#[test]
fn single_board_overhangs_the_bed_in_a_nest() {
    let bed = Bed::SwitchyardRev1;
    let (ipc, design) = import(&single_board());
    let placed = pcb_interposer::single::place(&ipc, &design, bed, Footprints::Any)
        .expect("the board places");
    // TP10 sits on a plain pad footprint: probed only when asked.
    let strict =
        pcb_interposer::single::place(&ipc, &design, bed, Footprints::IctOnly).expect("places");
    assert!(strict.contacts.iter().all(|c| c.refdes != "TP10"));
    assert!(placed.contacts.iter().any(|c| c.refdes == "TP10"));
    // Probed on top, so laid face down; its 130 mm of contacts run along
    // the pogo rows (x), the only way past the bed's 64 mm across them.
    assert!(placed.placement.mirrored);
    assert_eq!(placed.placement.quarter_turns % 2, 0);
    let [ex0, ey0, ex1, ey1] = placed.panel.envelope.expect("an envelope");
    assert!(ex0 < 0.0 && ex1 > 105.0, "{ex0} {ex1}");
    assert_eq!((ey0, ey1), (0.0, 74.0));
    // The interposer reaches just past the outermost pogos; the shroud
    // carries the rest of the board and its nest.
    let edge = pcb_interposer::single::POGO_EDGE_MM;
    let (lo, hi) = placed
        .contacts
        .iter()
        .fold((f64::MAX, f64::MIN), |(lo, hi), c| {
            (lo.min(c.xy[0]), hi.max(c.xy[0]))
        });
    assert!((ex0 - (lo - edge).min(0.0)).abs() < 1e-9, "{ex0} {lo}");
    assert!((ex1 - (hi + edge).max(105.0)).abs() < 1e-9, "{ex1} {hi}");
    let reach = pcb_interposer::shroud::nest_reach();
    let [bx0, _, bx1, _] = placed.board;
    let [sx0, _, sx1, _] =
        pcb_interposer::shroud::footprint(&placed.panel, bed, Some(placed.board));
    assert!(sx0 <= bx0 - reach + 1e-9 && sx1 >= bx1 + reach - 1e-9);
    let r = pcb_interposer::pogo::COURTYARD_RADIUS_MM;
    for contact in &placed.contacts {
        let [x, y] = contact.xy;
        assert!(y - r >= ey0 - 1e-9 && y + r <= ey1 + 1e-9, "{contact:?}");
        assert!(x >= bx0 && x <= bx1, "{contact:?}");
        for feature in bed.alignment() {
            let gap = (x - feature.at[0]).hypot(y - feature.at[1]);
            assert!(gap >= feature.keepout_dia / 2.0 + r - 1e-9, "{contact:?}");
        }
    }
    // Face down mirrors the pattern: TP1 (x 10) and TP10 (x 140) swap
    // ends unless the board also turned half way.
    let x_of = |refdes: &str| {
        placed
            .contacts
            .iter()
            .find(|c| c.refdes == refdes)
            .map(|c| c.xy[0])
            .unwrap()
    };
    let flipped = placed.placement.quarter_turns == 0;
    assert_eq!(x_of("TP1") > x_of("TP10"), flipped);

    let path = std::env::temp_dir().join(format!("single-board-{}.xml", std::process::id()));
    std::fs::write(&path, single_board()).unwrap();
    let mode = pcb_interposer::Mode::SingleBoard;
    let map = pcb_interposer::fixture_map(
        &path,
        &Options {
            mode,
            footprints: Footprints::Any,
            layers: Layers::Four,
            bed,
            cell_use: CellUse::Split,
            ..Options::default()
        },
    )
    .expect("fixture map");
    let map: serde_json::Value = serde_json::from_str(&map).unwrap();
    // Seven digital lines need two cells' S lanes.
    assert_eq!(map["cells"][0].as_array().unwrap().len(), 2);
    assert_eq!(map["dropped"].as_array().unwrap().len(), 0);
    assert_eq!(map["placement"]["mirrored"], true);
    let files = pcb_interposer::fixture(
        &path,
        &Options {
            mode,
            footprints: Footprints::Any,
            layers: Layers::Four,
            bed,
            cell_use: CellUse::Split,
            ..Options::default()
        },
    )
    .expect("fixture");
    // A single board sits in a nest, between five sunk screw heads and
    // over two blind dowel sockets.
    assert!(files.shroud.contains("// Nest:"));
    assert_eq!(files.shroud.matches("M3 clearance").count(), 5);
    assert!(files.shroud.contains("// DW1 round"));
    assert!(files.shroud.contains("// DW2 slot, 4.55 x 3.65 along X"));
    assert!(files.bom.contains("M3 × 0.5 × 25 mm"));
    let relief: serde_json::Value = serde_json::from_str(&files.relief).unwrap();
    assert_eq!(relief["reliefs_required"], 0);
    let (pcb, _, _) = pcb_interposer::generate(
        &path,
        &Options {
            mode,
            footprints: Footprints::Any,
            layers: Layers::Four,
            bed,
            cell_use: CellUse::Split,
            interposer_id: Some(433),
            ..Options::default()
        },
    )
    .expect("interposer");
    std::fs::remove_file(&path).ok();
    pcb_sexpr::parse(&pcb).expect("interposer parses");
}

#[test]
fn panel_probed_on_both_faces_fails() {
    let top = PANEL.replace(
        r#"<Component refDes="TP3" layerRef="BOTTOM""#,
        r#"<Component refDes="TP3" layerRef="TOP""#,
    );
    let (ipc, design) = import(&top);
    let err = pcb_interposer::contacts::extract_contacts(&ipc, &design, 105.0, Footprints::IctOnly)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("top: TP3") && err.contains("both faces"),
        "{err}"
    );
}

/// A panel with its test points on top lies face down on the fixture,
/// turned over left to right: its pogos, locating pins and part pockets
/// are those of the same panel probed from below, mirrored in x.
#[test]
fn panel_probed_on_top_lies_face_down() {
    let options = Options {
        mode: pcb_interposer::Mode::Panel,
        footprints: Footprints::IctOnly,
        layers: Layers::Four,
        bed: Bed::SwitchyardRev1,
        cell_use: CellUse::Split,
        ..Options::default()
    };
    let path = std::env::temp_dir().join(format!("top-panel-{}.xml", std::process::id()));
    let pogos = |xml: &str| -> (String, Vec<(i64, i64)>) {
        std::fs::write(&path, xml).unwrap();
        let map: serde_json::Value =
            serde_json::from_str(&pcb_interposer::fixture_map(&path, &options).expect("map"))
                .unwrap();
        let mut at: Vec<(i64, i64)> = map["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|binding| {
                let um = |v: &serde_json::Value| (v.as_f64().unwrap() * 1000.0).round() as i64;
                (um(&binding["x"]), um(&binding["y"]))
            })
            .collect();
        at.sort();
        (map["probed_face"].as_str().unwrap().to_string(), at)
    };
    let bottom = bench_panel(2.1);
    let top = bottom.replace(r#"layerRef="BOTTOM""#, r#"layerRef="TOP""#);
    let (face, below) = pogos(&bottom);
    assert_eq!(face, "bottom");
    let (face, above) = pogos(&top);
    assert_eq!(face, "top");
    let mut turned: Vec<(i64, i64)> = below.iter().map(|&(x, y)| (105_000 - x, y)).collect();
    turned.sort();
    assert_eq!(above, turned);
    assert_eq!(above.len(), 10);

    let files = pcb_interposer::fixture(&path, &options).expect("fixture");
    std::fs::remove_file(&path).ok();
    // The rail holes at (17.5, 2.5) and (87.5, 71.5) turn over to
    // (87.5, 2.5) and (17.5, 71.5).
    assert!(files.shroud.contains("DUT locating pins"), "{}", files.bom);
    for pin in ["87.500, 2.500", "17.500, 71.500"] {
        assert!(
            files.shroud.contains(&format!(
                "translate([{pin}, -1]) cylinder(h = thickness + 2, d = 2.40);"
            )),
            "{pin}"
        );
    }
    // A pocket for each board's R1, which is on the probed face.
    assert_eq!(files.shroud.matches("polygon([").count(), 2);
}

/// A landscape A7 panel on Switchyard's bench: two 30 × 20 mm boards with
/// five test points each on the bottom face, one resistor whose outline
/// reaches into DW1's keep-out, and the board-array generator's tooling:
/// Ø2.1 corner holes 3 mm in, and Ø`rail` rail holes 2.5 mm from the edge.
fn bench_panel(rail: f64) -> String {
    let roles = ["vtarget", "gnd", "ls", "ls", "vusb"];
    let mut bom = String::new();
    let mut components = String::new();
    for (k, role) in roles.iter().enumerate() {
        let n = k + 1;
        bom.push_str(&format!(
            r#"    <BomItem OEMDesignNumberRef="TP{n}" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="TP{n}" packageRef="TestPoint_ICT" populate="true" layerRef="BOTTOM"/>
      <Characteristics category="ELECTRICAL">
        <Textual textualCharacteristicName="Ict" textualCharacteristicValue="{role}"/>
      </Characteristics>
    </BomItem>
"#
        ));
        components.push_str(&format!(
            r#"        <Component refDes="TP{n}" packageRef="TestPoint_ICT" layerRef="BOTTOM" part="TP{n}" mountType="SMT">
          <Location x="{}" y="15.0"/>
        </Component>
"#,
            4.0 + 4.0 * k as f64
        ));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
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
{bom}  </Bom>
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
        <Package name="R_0402" type="OTHER">
          <Outline>
            <Polygon>
              <PolyBegin x="-1.0" y="-0.5"/>
              <PolyStepSegment x="1.0" y="-0.5"/>
              <PolyStepSegment x="1.0" y="0.5"/>
              <PolyStepSegment x="-1.0" y="0.5"/>
              <PolyStepSegment x="-1.0" y="-0.5"/>
            </Polygon>
            <LineDesc lineEnd="ROUND" lineWidth="0.05"/>
          </Outline>
        </Package>
        <Profile>
          <Polygon>
            <PolyBegin x="0.0" y="0.0"/>
            <PolyStepSegment x="30.0" y="0.0"/>
            <PolyStepSegment x="30.0" y="20.0"/>
            <PolyStepSegment x="0.0" y="20.0"/>
            <PolyStepSegment x="0.0" y="0.0"/>
          </Polygon>
        </Profile>
{components}        <Component refDes="R1" packageRef="R_0402" layerRef="BOTTOM" part="R1" mountType="SMT">
          <Location x="13.0" y="4.0"/>
        </Component>
      </Step>
      <Step name="board_cell">
        <Datum x="0.0" y="0.0"/>
        <StepRepeat stepRef="layout" x="0.0" y="0.0" nx="1" ny="1" dx="0" dy="0" angle="0.00" mirror="false"/>
      </Step>
      <Step name="array">
        <Datum x="0.0" y="0.0"/>
        <StepRepeat stepRef="board_cell" x="15.0" y="40.0" nx="2" ny="1" dx="45.0" dy="0" angle="0.00" mirror="false"/>
        <Profile>
          <Polygon>
            <PolyBegin x="0.0" y="0.0"/>
            <PolyStepSegment x="105.0" y="0.0"/>
            <PolyStepSegment x="105.0" y="74.0"/>
            <PolyStepSegment x="0.0" y="74.0"/>
            <PolyStepSegment x="0.0" y="0.0"/>
          </Polygon>
        </Profile>
        <LayerFeature layerRef="Board_Array_Drill">
          <Set polarity="POSITIVE">
            <Hole name="c0" type="CIRCLE" diameter="2.1" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="3.0" y="3.0"/>
            <Hole name="c1" type="CIRCLE" diameter="2.1" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="102.0" y="3.0"/>
            <Hole name="c2" type="CIRCLE" diameter="2.1" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="102.0" y="71.0"/>
            <Hole name="c3" type="CIRCLE" diameter="2.1" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="3.0" y="71.0"/>
            <Hole name="r0" type="CIRCLE" diameter="{rail}" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="17.5" y="2.5"/>
            <Hole name="r1" type="CIRCLE" diameter="{rail}" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="87.5" y="71.5"/>
          </Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#
    )
}

#[test]
fn bench_panel_locates_on_its_own_tooling() {
    let bed = Bed::SwitchyardRev1;
    let mode = pcb_interposer::Mode::Panel;
    let path = std::env::temp_dir().join(format!("bench-panel-{}.xml", std::process::id()));

    // The board-array generator's own tooling cannot take Ø2 m6 pins: the
    // rail holes are Ø2.0, the corner holes sit on MH1–MH4.
    std::fs::write(&path, bench_panel(2.0)).unwrap();
    let files = pcb_interposer::fixture(
        &path,
        &Options {
            mode,
            footprints: Footprints::IctOnly,
            layers: Layers::Four,
            bed,
            cell_use: CellUse::Split,
            ..Options::default()
        },
    )
    .expect("fixture");
    assert!(
        files.bom.contains("no pair of the panel's tooling holes"),
        "{}",
        files.bom
    );
    assert!(files.bom.contains("too small for a Ø2 m6 pin"));
    assert!(files.bom.contains("from MH3"));
    assert!(!files.shroud.contains("DUT locating pins"));
    // R1 on the first board reaches into DW1's keep-out.
    assert!(
        files.bom.contains("DUT part B0.R1 reaches within"),
        "{}",
        files.bom
    );
    assert_eq!(files.shroud.matches("polygon([").count(), 2);

    // Ø2.1 rail holes take them, 70 mm apart; the pins reach down into
    // drilled reliefs in the interposer and stop short of its underside.
    std::fs::write(&path, bench_panel(2.1)).unwrap();
    let files = pcb_interposer::fixture(
        &path,
        &Options {
            mode,
            footprints: Footprints::IctOnly,
            layers: Layers::Four,
            bed,
            cell_use: CellUse::Split,
            ..Options::default()
        },
    )
    .expect("fixture");
    // The shroud's y is 74 − Switchyard y, which is the panel's own y.
    assert!(files.shroud.contains("DUT locating pins"), "{}", files.bom);
    assert!(
        files
            .shroud
            .contains("translate([17.500, 2.500, -1]) cylinder(h = thickness + 2, d = 2.40);")
    );
    assert!(
        files
            .shroud
            .contains("translate([87.500, 71.500, -1]) cylinder(h = thickness + 2, d = 2.40);")
    );
    assert!(
        files
            .bom
            .contains("(17.500, 71.500) in the panel's Ø2.10 tooling hole")
    );
    assert!(files.bom.contains("Ø2 m6 × 10 mm"));
    let relief: serde_json::Value = serde_json::from_str(&files.relief).unwrap();
    assert_eq!(relief["features"].as_array().unwrap().len(), 2);
    assert_eq!(relief["reliefs_required"], 0);
    assert_eq!(relief["features"][0]["protrusion_mm"], -0.3);
    let (pcb, _, _) = pcb_interposer::generate(
        &path,
        &Options {
            mode,
            footprints: Footprints::IctOnly,
            layers: Layers::Four,
            bed,
            cell_use: CellUse::Split,
            interposer_id: Some(433),
            ..Options::default()
        },
    )
    .expect("interposer");
    std::fs::remove_file(&path).ok();
    pcb_sexpr::parse(&pcb).expect("interposer parses");
    assert_eq!(pcb.matches("(drill 2.2)").count(), 2);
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
    let (ipc, design) = import(&turned);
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
    // The interposer registers on tooling holes; perforations are not
    // drilled, only kept clear of.
    assert!(!hole([44.0, 50.0], 0.5), "{:?}", panel.holes);
    assert!(
        panel.mouse_bites.iter().any(|&at| near(at, [44.0, 50.0])),
        "{:?}",
        panel.mouse_bites
    );
    // The bottom fiducial at (11, 3.85), Y up, in the packing.
    assert!(near(panel.fids_bottom[0], [63.0, 3.85]));

    // TP1 sits at (5, 5) in a board the cell places at (2, 3), in cells the
    // packing places at (10, 10) and (10, 50).
    let contacts = pcb_interposer::contacts::extract_contacts(
        &ipc,
        &design,
        panel.height,
        Footprints::IctOnly,
    )
    .expect("contacts");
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

/// An A5 panel as the board-array generator lays it, portrait: three
/// columns and seven rows of a 20 × 20 mm board with six test points on
/// its bottom face, the debug port among them.
const MODULE_PANEL: &str = include_str!("assets/module-panel.xml");

fn module_options() -> Options {
    Options {
        footprints: Footprints::IctOnly,
        layers: Layers::FourSignal,
        bed: Bed::SwitchyardRev1,
        interposer_id: Some(433),
        ..Options::default()
    }
}

/// A panel lying face down turns its own tooling over with it, but the
/// S13 fixture plate's registration holes stay at the tile's corners,
/// where the bed's lands are.
#[test]
fn a_face_down_panel_keeps_the_tile_registration() {
    let (_, design) = import(MODULE_PANEL);
    let panel = pcb_interposer::panel::extract_facing(&design, true).expect("panel extracts");
    assert_eq!((panel.width, panel.height), (148.0, 210.0));
    assert!(panel.face_down);
    let hole = |at: [f64; 2]| {
        panel
            .holes
            .iter()
            .any(|&(hole, _)| (hole[0] - at[0]).abs() < 1e-6 && (hole[1] - at[1]).abs() < 1e-6)
    };
    // The panel's own corner holes, (3, 207) and (145, 3) face up, turn
    // over left to right.
    assert!(
        hole([145.0, 207.0]) && hole([3.0, 3.0]),
        "{:?}",
        panel.holes
    );
    // The folded A7 tile, 74 x 105 mm at the origin corner: one corner
    // is the panel's own turned hole, the other three are added.
    for corner in [[3.0, 3.0], [71.0, 3.0], [71.0, 102.0], [3.0, 102.0]] {
        assert!(hole(corner), "{corner:?} of {:?}", panel.holes);
    }
    assert_eq!(panel.holes.len(), 5, "{:?}", panel.holes);
    for land in pcb_interposer::pattern::oriented_s13(panel.width, panel.height) {
        assert!(land.xy[0] < 74.0 && land.xy[1] < 105.0, "{land:?}");
    }
}

#[test]
fn larger_panel_lies_over_the_bed() {
    let path = std::env::temp_dir().join(format!("module-panel-{}.xml", std::process::id()));
    std::fs::write(&path, MODULE_PANEL).unwrap();
    let options = Options {
        front_strip: 12.0,
        ..module_options()
    };
    let map = pcb_interposer::fixture_map(&path, &options).expect("fixture map");
    let (pcb, _, _) = pcb_interposer::generate(&path, &options).expect("interposer");
    let regions = pcb_interposer::regions(&path, &options).expect("regions");
    std::fs::remove_file(&path).ok();

    // The sheet turns to lie along the bed and ends at the zone's far
    // edge or a little short of it, where its pogos stand clear of the
    // bed's lands; the interposer covers both, and the strip in front.
    let [x0, y0, x1, y1] = regions.dut;
    assert_eq!([x1 - x0, y1 - y0], [210.0, 148.0]);
    assert!((60.0..=74.0).contains(&y1), "{y1}");
    assert_eq!(regions.board, [x0, y0 - 12.0, x1, 74.0]);
    // The strip takes added parts: none goes under the DUT.
    assert_eq!(regions.under_dut, 0.0);
    assert!(x0 <= 0.0 && x1 >= 105.0);

    // Without sharing, eight cells test eight of the 21 boards, and every
    // pogo is clear of the bed's dowels and screws.
    let map: serde_json::Value = serde_json::from_str(&map).unwrap();
    assert_eq!(map["boards_total"], 21);
    assert_eq!(map["boards_tested"].as_array().unwrap().len(), 8);
    // The map gives the DUT's own sheet, and how it lies over the bed.
    let sheet = [&map["panel"]["width"], &map["panel"]["height"]].map(|v| v.as_f64().unwrap());
    assert_eq!(sheet[0].max(sheet[1]), 210.0);
    assert_eq!(sheet[0].min(sheet[1]), 148.0);
    assert!(map["lay"]["quarter_turns"].is_u64(), "{}", map["lay"]);
    for binding in map["bindings"].as_array().unwrap() {
        let at = [
            binding["x"].as_f64().unwrap(),
            binding["y"].as_f64().unwrap(),
        ];
        for feature in Bed::SwitchyardRev1.alignment() {
            let gap = (at[0] - feature.at[0]).hypot(at[1] - feature.at[1]);
            assert!(
                gap >= feature.keepout_dia / 2.0 + 1.5,
                "{binding} at {}",
                feature.name
            );
        }
    }
    let board = pcb_sexpr::parse(&pcb).expect("board parses");
    assert!(board.as_list().is_some());
    assert!(
        pcb.contains(&format!("(start {x0} {})", y0 - 12.0)),
        "outline"
    );
}

/// Which parts somebody placed, and which the shroud leaves no room for. A
/// part is on the board when a pad reaches onto it, though its middle is
/// past the edge; the shroud overhangs that edge, so one still beside the
/// board can be below it and is not under it.
// Placement runs in KiCad, which the Windows CI worker does not have.
#[cfg(not(target_os = "windows"))]
#[test]
fn the_shroud_leaves_an_added_part_only_the_front_strip() {
    use pcb_interposer::place::{self, Tracks};
    let dir = tempfile::tempdir().unwrap();
    let panel = dir.path().join("panel.xml");
    let one = MODULE_PANEL
        .replace(r#"nx="3" ny="7""#, r#"nx="1" ny="1""#)
        .replace("\"148.0\"", "\"105.0\"")
        .replace("\"210.0\"", "\"148.0\"");
    std::fs::write(&panel, one).unwrap();
    let part = |name: &str, x: f64, y: f64| {
        let pad = |number: u32, x: f64| {
            format!(r#"(pad "{number}" smd rect (at {x} 0) (size 0.9 0.8) (layers "F.Cu"))"#)
        };
        format!(
            "\n\t(footprint \"Resistor_SMD:R_0402_1005Metric\"\n\t\t(layer \"F.Cu\")\n\t\t(at {x} {y})\
             \n\t\t(property \"Reference\" \"{name}\" (at 0 0) (layer \"F.Fab\"))\
             \n\t\t(property \"Path\" \"{name}.R\" (at 0 0) (layer \"F.Fab\"))\
             \n\t\t(fp_rect (start -0.95 -0.45) (end 0.95 0.45) (stroke (width 0.1) (type solid)) \
             (fill no) (layer \"F.CrtYd\"))\n\t\t{}\n\t\t{}\n\t)",
            pad(1, -0.5),
            pad(2, 0.5)
        )
    };
    let board = dir.path().join("board.kicad_pcb");
    let text = format!(
        "(kicad_pcb (version 20241229) (generator \"test\") (layers (0 \"F.Cu\" signal) \
         (2 \"B.Cu\" signal) (31 \"F.CrtYd\" user) (35 \"F.Fab\" user)){}{}{}\n)",
        part("R1", 5.0, -20.0),
        part("R2", 5.0, 74.1),
        part("R3", 5.0, 74.9),
    );
    std::fs::write(&board, &text).unwrap();

    let regions = |front_strip: f64| {
        let options = Options {
            front_strip,
            ..module_options()
        };
        let mut regions = pcb_interposer::regions(&panel, &options).expect("regions");
        // A slice of the board: the search for a place tries every spot.
        for (rect, [x0, x1]) in [
            (&mut regions.board, [0.0, 10.0]),
            (regions.shroud.as_mut().unwrap(), [-1.0, 11.0]),
        ] {
            assert!(rect[0] <= x0 && rect[2] >= x1 - 1.0);
            (rect[0], rect[2]) = (x0, x1);
        }
        regions
    };
    let refused = |front_strip: f64| {
        let error = place::place(&board, regions(front_strip), Tracks::Rerouted).unwrap_err();
        assert_eq!(std::fs::read_to_string(&board).unwrap(), text);
        let error = error.to_string();
        assert!(
            error.contains("no room on the interposer for R3: "),
            "{error}"
        );
        assert!(error.contains("upper shroud covers"), "{error}");
        error
    };

    let under = place::under(&board, regions(0.0)).unwrap();
    assert_eq!(
        under,
        [
            "R1 (x 4.0 to 6.0, y -20.5 to -19.5 mm)",
            "R2 (x 4.0 to 6.0, y 73.6 to 74.6 mm)",
        ]
    );
    let error = refused(0.0);
    assert!(error.contains("write a new project for one"), "{error}");
    // A strip too narrow for the part is there to be widened.
    let error = refused(1.0);
    assert!(error.contains("a wider --front-strip"), "{error}");
    assert!(!error.contains("write a new project for one"), "{error}");
}

#[test]
fn boards_share_buses_picked_by_reset() {
    let path = std::env::temp_dir().join(format!("module-mux-{}.xml", std::process::id()));
    std::fs::write(&path, MODULE_PANEL).unwrap();
    let options = Options {
        share: pcb_interposer::Share::Bed,
        ..module_options()
    };
    let map = pcb_interposer::fixture_map(&path, &options).expect("fixture map");
    std::fs::remove_file(&path).ok();
    let map: serde_json::Value = serde_json::from_str(&map).unwrap();

    // Seven buses of three, one for each column of the turned sheet, and
    // a reset line for each row.
    assert_eq!(map["boards_tested"].as_array().unwrap().len(), 21);
    let buses = map["buses"].as_array().unwrap();
    assert_eq!(buses.len(), 7);
    let mut cells = std::collections::BTreeSet::new();
    for bus in buses {
        assert_eq!(bus["boards"].as_array().unwrap().len(), 3);
        cells.insert(bus["cell"].as_u64().unwrap());
    }
    assert_eq!(cells.len(), 7);
    let resets = map["resets"].as_array().unwrap();
    assert_eq!(resets.len(), 3);
    for reset in resets {
        assert_eq!(reset["boards"].as_array().unwrap().len(), 7);
        // On the one cell no bus took.
        assert!(!cells.contains(&reset["land"]["block"].as_u64().unwrap()));
        // One board of every bus.
        for bus in buses {
            let shared = bus["boards"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|board| reset["boards"].as_array().unwrap().contains(board))
                .count();
            assert_eq!(shared, 1);
        }
    }

    // A net is one land: a bus's SWCLK on its cell's S0, across its three
    // boards.
    let mut nets: std::collections::BTreeMap<&str, Vec<&serde_json::Value>> = Default::default();
    for binding in map["bindings"].as_array().unwrap() {
        nets.entry(binding["net"].as_str().unwrap())
            .or_default()
            .push(binding);
    }
    // Four bus nets a cell, three resets and ground.
    assert_eq!(nets.len(), 7 * 4 + 3 + 1);
    for bus in buses {
        let cell = bus["cell"].as_u64().unwrap();
        let swclk = &nets[format!("BUS{cell}.TP4").as_str()];
        assert_eq!(swclk.len(), 3);
        for binding in swclk {
            assert_eq!(binding["land"]["block"], cell);
            assert_eq!(binding["land"]["index"], swclk[0]["land"]["index"]);
        }
    }
    assert_eq!(nets["RST0"].len(), 7);
    assert!(map["dropped"].as_array().unwrap().is_empty());
}

#[test]
fn writes_a_zener_project() {
    let path = std::env::temp_dir().join(format!("module-project-{}.xml", std::process::id()));
    std::fs::write(&path, MODULE_PANEL).unwrap();
    let options = Options {
        share: pcb_interposer::Share::Bed,
        ..module_options()
    };
    let files = pcb_interposer::project(&path, &options, "fixture").expect("project");
    let map = pcb_interposer::fixture_map(
        &path,
        &Options {
            project: true,
            ..options
        },
    )
    .expect("fixture map");
    std::fs::remove_file(&path).ok();
    let file = |name: &str| {
        &files
            .iter()
            .find(|(path, _)| path == name)
            .unwrap_or_else(|| panic!("no {name}"))
            .1
    };
    let source = file("fixture.zen");
    let board = file("layout/fixture.kicad_pcb");
    file("layout/fixture.kicad_pro");
    file("pcb.toml");
    for module in ["Pogo", "Land", "Hole"] {
        file(&format!("src/{module}.zen"));
    }
    file("src/footprints/806-22-001-30-0xx191.kicad_mod");
    file("src/footprints/Mate_Pad_D2mm.kicad_mod");
    file("src/footprints/Alignment_DW2.kicad_mod");

    // One pin a probed test point, one land a bed position, and the
    // board's holes and fiducials: each a component of the source and a
    // footprint of the board under that component's path.
    assert_eq!(source.matches("\nPogo(name=").count(), 21 * 6);
    assert_eq!(source.matches("\nLand(name=").count(), 128);
    // The bed's seven dowels and screws, and two reliefs for the panel's
    // locating pins.
    assert_eq!(source.matches("\nHole(name=").count(), 9);
    assert_eq!(source.matches("\nFiducial(name=").count(), 3);
    assert_eq!(
        board.matches("(property \"Path\" ").count(),
        21 * 6 + 128 + 9 + 3
    );
    for path in [
        "B0_TP4.J",
        "DUT0_S0.TP",
        "SENSE_ID6.TP",
        "DW1.H",
        "FID3.FID",
    ] {
        assert!(
            board.contains(&format!("(property \"Path\" \"{path}\"")),
            "{path}"
        );
        let kiid = pcb_sch::kicad_identity::footprint_kiid_path(path);
        assert!(board.contains(&format!("(path \"{kiid}\")")), "{path}");
    }
    pcb_sexpr::parse(board).expect("board parses");

    // Nets are identifiers, the same in the source, the board and the
    // fixture map.
    let map: serde_json::Value = serde_json::from_str(&map).unwrap();
    for binding in map["bindings"].as_array().unwrap() {
        let net = binding["net"].as_str().unwrap();
        assert!(
            net.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "{net}"
        );
        assert!(board.contains(&format!("(net \"{net}\")")), "{net}");
        if net != "GND" {
            assert!(source.contains(&format!("{net} = Net(\"{net}\")")), "{net}");
        }
    }
    assert!(source.contains("Land(name=\"DUT0_VT_A\", role=\"vtarget\", P1="));
    assert!(source.contains("role=\"analog\", P1=NotConnected())"));
    assert!(source.contains(pcb_interposer::zen::HAND_MARKER));
    assert!(source.contains("    layout_path=\"layout\",\n    layers=4,"));
}

#[test]
fn probe_buses_leave_the_debug_port_to_a_connector() {
    let path = std::env::temp_dir().join(format!("module-probe-{}.xml", std::process::id()));
    std::fs::write(&path, MODULE_PANEL).unwrap();
    let options = Options {
        share: pcb_interposer::Share::Probe(None),
        supply_from_logic: true,
        front_strip: 12.0,
        project: true,
        ..module_options()
    };
    let map = pcb_interposer::fixture_map(&path, &options).expect("fixture map");
    let files = pcb_interposer::project(&path, &options, "fixture").expect("project");
    std::fs::remove_file(&path).ok();
    let map: serde_json::Value = serde_json::from_str(&map).unwrap();
    let source = &files
        .iter()
        .find(|(path, _)| path == "fixture.zen")
        .unwrap()
        .1;

    // Three buses of seven along the turned sheet, on no cell.
    assert_eq!(map["boards_tested"].as_array().unwrap().len(), 21);
    let buses = map["buses"].as_array().unwrap();
    assert_eq!(buses.len(), 3);
    for (n, bus) in buses.iter().enumerate() {
        assert_eq!(bus["boards"].as_array().unwrap().len(), 7);
        assert!(bus["cell"].is_null());
        assert_eq!(
            bus["probe_nets"],
            serde_json::json!([format!("BUS{n}_TP4"), format!("BUS{n}_TP5")])
        );
        // Nets of the source for a connector, and on no land.
        for net in bus["probe_nets"].as_array().unwrap() {
            let net = net.as_str().unwrap();
            assert!(source.contains(&format!("{net} = Net(\"{net}\")")), "{net}");
            assert!(!source.contains(&format!("P1={net})")), "{net}");
        }
    }
    // A reset line a board, and seven cells' logic supplies feeding three
    // boards each: the target supply's lands stay open.
    assert_eq!(map["resets"].as_array().unwrap().len(), 21);
    let supplies = map["supplies"].as_array().unwrap();
    assert_eq!(supplies.len(), 7);
    for supply in supplies {
        assert_eq!(supply["boards"].as_array().unwrap().len(), 3);
        let cell = supply["cell"].as_u64().unwrap();
        assert!(source.contains(&format!(
            "Land(name=\"DUT{cell}_VL\", role=\"vusb\", P1=PWR{cell}_TP1)"
        )));
    }
    assert_eq!(
        source
            .matches("role=\"vtarget\", P1=NotConnected())")
            .count(),
        16
    );
    for binding in map["bindings"].as_array().unwrap() {
        let probed = matches!(binding["refdes"].as_str().unwrap(), "TP4" | "TP5");
        assert_eq!(
            binding["land"].is_null(),
            probed || binding["net"] == "GND",
            "{binding}"
        );
    }
    assert!(map["dropped"].as_array().unwrap().is_empty());
}

/// `xml` with its one `from` replaced by `to`.
fn with(xml: &str, from: &str, to: &str) -> String {
    assert_eq!(xml.matches(from).count(), 1, "{from}");
    xml.replace(from, to)
}

/// [`bench_panel`] with holes its locating pins fit and R1 clear of the
/// bed's dowels: a panel Switchyard's bench finds no fault with. Its
/// boards' test points are TP1–TP5, 4 mm apart along y = 19 on the
/// sheet, from x = 19 on board 0 and x = 64 on board 1.
fn clean_bench_panel() -> String {
    with(
        &bench_panel(2.1),
        r#"<Location x="13.0" y="4.0"/>"#,
        r#"<Location x="25.0" y="4.0"/>"#,
    )
}

fn check_bench(xml: &str, footprints: Footprints) -> pcb_interposer::check::Report {
    check_bench_id(xml, footprints, None)
}

/// The same, for a fixture strapped as interposer `id`.
fn check_bench_id(
    xml: &str,
    footprints: Footprints,
    interposer_id: Option<u16>,
) -> pcb_interposer::check::Report {
    static RUN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let run = RUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("check-{}-{run}.xml", std::process::id()));
    std::fs::write(&path, xml).unwrap();
    let report = pcb_interposer::check(
        &path,
        &Options {
            footprints,
            layers: Layers::Four,
            bed: Bed::SwitchyardRev1,
            interposer_id,
            ..Options::default()
        },
    );
    std::fs::remove_file(&path).ok();
    report
}

/// A report's findings as (code, test points, board).
fn found(report: &pcb_interposer::check::Report) -> Vec<(&str, Vec<&str>, Option<u32>)> {
    report
        .findings
        .iter()
        .map(|finding| {
            (
                finding.code.as_str(),
                finding.refdes.iter().map(String::as_str).collect(),
                finding.board,
            )
        })
        .collect()
}

#[test]
fn check_passes_a_panel_that_breaks_nothing() {
    let report = check_bench(&clean_bench_panel(), Footprints::IctOnly);
    assert!(report.passed(), "{:?}", report.findings);
    let tested = report.tested.expect("a plan");
    assert_eq!(tested.probed_face, "bottom");
    assert_eq!((tested.boards_total, tested.boards), (2, vec![0, 1]));
    assert_eq!(tested.contacts, 10);
}

/// Each constraint a panel can break is a finding of its own code, on
/// the test points and the board that break it.
#[test]
fn check_names_each_constraint_a_panel_breaks() {
    let clean = clean_bench_panel();
    // The panel with TP`n` of each board at (x, y) in the board's frame.
    let tp = |n: u32, x: f64, y: f64| {
        let at = |place: String| {
            format!(
                "<Component refDes=\"TP{n}\" packageRef=\"TestPoint_ICT\" layerRef=\"BOTTOM\" \
                 part=\"TP{n}\" mountType=\"SMT\">\n          <Location {place}/>"
            )
        };
        with(
            &clean,
            &at(format!("x=\"{}\" y=\"15.0\"", 4 * n)),
            &at(format!("x=\"{x}\" y=\"{y}\"")),
        )
    };

    // TP2 2.5 mm from TP1: under the 3.0 mm pitch. At 3.0 mm it is not.
    let report = check_bench(&tp(2, 6.5, 15.0), Footprints::IctOnly);
    assert_eq!(found(&report), [("ict.pitch", vec!["TP1", "TP2"], None)]);
    assert_eq!(report.tested.expect("a plan").contacts, 10);
    assert!(check_bench(&tp(2, 7.0, 15.0), Footprints::IctOnly).passed());
    // TP2 on a layer that names no face may be beside TP1 all the same.
    let unsided = with(
        &with(
            &tp(2, 6.5, 15.0),
            r#"<Component refDes="TP2" packageRef="TestPoint_ICT" layerRef="BOTTOM""#,
            r#"<Component refDes="TP2" packageRef="TestPoint_ICT" layerRef="TOP""#,
        ),
        r#"<Layer name="TOP" layerFunction="CONDUCTOR" side="TOP" polarity="POSITIVE"/>"#,
        r#"<Layer name="TOP" layerFunction="CONDUCTOR" polarity="POSITIVE"/>"#,
    );
    let report = check_bench(&unsided, Footprints::IctOnly);
    assert_eq!(found(&report), [("ict.pitch", vec!["TP1", "TP2"], None)]);
    assert_eq!(report.tested.expect("a plan").contacts, 10);

    // A role on another footprint: left out, or probed when asked to be.
    let pad = with(
        &clean,
        r#"<RefDes name="TP4" packageRef="TestPoint_ICT""#,
        r#"<RefDes name="TP4" packageRef="TestPoint_Pad_D1.0mm""#,
    );
    let report = check_bench(&pad, Footprints::IctOnly);
    assert_eq!(found(&report), [("ict.footprint", vec!["TP4"], None)]);
    assert!(report.findings[0].message.contains("not probed"));
    assert_eq!(report.tested.expect("a plan").contacts, 8);
    let report = check_bench(&pad, Footprints::Any);
    assert_eq!(found(&report), [("ict.footprint", vec!["TP4"], None)]);
    assert!(report.findings[0].message.contains("probing it anyway"));
    assert_eq!(report.tested.expect("a plan").contacts, 10);

    // A role no bed knows, which the TestPoint module still allows.
    let report = check_bench(&with(&clean, "\"vusb\"", "\"swd\""), Footprints::IctOnly);
    assert_eq!(found(&report), [("ict.role", vec!["TP5"], None)]);
    assert_eq!(report.tested.expect("a plan").contacts, 8);
    // It gets no pogo, so 2.5 mm from TP4 it crowds none.
    let report = check_bench(
        &with(&tp(5, 18.5, 15.0), "\"vusb\"", "\"swd\""),
        Footprints::IctOnly,
    );
    assert_eq!(found(&report), [("ict.role", vec!["TP5"], None)]);

    // The boards edge to edge, each 30 mm wide, with TP1 1.2 mm from one
    // side and TP5 1.2 mm from the other: 27.6 mm apart on a board, and
    // 2.4 mm across the join from the next board's.
    let joined = with(
        &with(&tp(1, 1.2, 15.0), r#"dx="45.0""#, r#"dx="30.0""#),
        "part=\"TP5\" mountType=\"SMT\">\n          <Location x=\"20\" y=\"15.0\"/>",
        "part=\"TP5\" mountType=\"SMT\">\n          <Location x=\"28.8\" y=\"15.0\"/>",
    );
    let report = check_bench(&joined, Footprints::IctOnly);
    assert_eq!(found(&report), [("ict.pitch", vec!["TP5", "TP1"], None)]);
    let message = &report.findings[0].message;
    assert!(message.contains("board 0 TP5"), "{message}");
    assert!(message.contains("board 1 TP1"), "{message}");
    assert!(message.contains("2.40 mm apart"), "{message}");
    assert_eq!(report.tested.expect("a plan").contacts, 10);

    // Every point marked, none on the ICT footprint: nothing is probed,
    // and not for want of marking.
    let pads = clean.replace(
        r#"packageRef="TestPoint_ICT" populate"#,
        r#"packageRef="TestPoint_Pad_D1.0mm" populate"#,
    );
    let report = check_bench(&pads, Footprints::IctOnly);
    let codes: Vec<&str> = found(&report).iter().map(|found| found.0).collect();
    assert_eq!(
        codes,
        [["ict.footprint"; 5].as_slice(), &["ict.untested"]].concat()
    );
    let message = &report.findings[5].message;
    assert!(
        message.contains("every one marked is left out"),
        "{message}"
    );
    assert!(!message.contains("mark test points"), "{message}");

    // An interposer number the bed's straps cannot spell: a build stops
    // at it, so the check says so. A good one, or none yet, is no finding.
    let report = check_bench_id(&clean, Footprints::IctOnly, Some(0));
    assert_eq!(found(&report), [("unbuildable", vec![], None)]);
    assert!(check_bench_id(&clean, Footprints::IctOnly, Some(433)).passed());

    // Test points on both faces: no fixture, and the one finding says why.
    let report = check_bench(
        &with(
            &clean,
            r#"<Component refDes="TP2" packageRef="TestPoint_ICT" layerRef="BOTTOM""#,
            r#"<Component refDes="TP2" packageRef="TestPoint_ICT" layerRef="TOP""#,
        ),
        Footprints::IctOnly,
    );
    assert_eq!(
        found(&report),
        [("ict.faces", vec!["TP2", "TP1", "TP3", "TP4", "TP5"], None)]
    );
    assert!(report.tested.is_none());

    // Board 0's TP3 4.0 mm from the MH7 screw at (52.5, 31.25), whose Ø6
    // keep-out and the pogo's courtyard need 4.5 mm: no fixture. Board
    // 1's, 45 mm on, is clear of every screw and dowel.
    let report = check_bench(&tp(3, 41.5, 2.75), Footprints::IctOnly);
    assert_eq!(found(&report), [("ict.bed_keepout", vec!["TP3"], Some(0))]);
    assert!(report.findings[0].message.contains("MH7 screw hole"));
    assert!(report.tested.is_none());

    // Board 0's TP3 2.5 mm from the interposer's fiducial at (28.5, 7.0),
    // whose mask opening and the pogo's courtyard need 3.0 mm: that board
    // goes untested, and the other, 3.9 mm from the next fiducial, is
    // tested alone.
    let report = check_bench(&tp(3, 13.5, 24.5), Footprints::IctOnly);
    assert_eq!(
        found(&report)[..2],
        [
            ("ict.obstructed", vec!["TP3"], Some(0)),
            ("ict.untested", vec![], None)
        ]
    );
    assert_eq!(report.tested.expect("a plan").boards, [1]);

    // The fixture's own trouble: holes too small for the locating pins,
    // and a DUT part over a dowel.
    let report = check_bench(&bench_panel(2.0), Footprints::IctOnly);
    let fixture: Vec<&str> = report
        .findings
        .iter()
        .filter(|finding| finding.code.as_str() == "fixture")
        .map(|finding| finding.message.as_str())
        .collect();
    assert_eq!(fixture.len(), report.findings.len());
    assert!(
        fixture
            .iter()
            .any(|m| m.contains("no pair of the panel's tooling holes"))
    );
    assert!(
        fixture
            .iter()
            .any(|m| m.contains("DUT part B0.R1 reaches within"))
    );
}

/// A demoted finding is still reported, as a warning, and no longer
/// fails the check; findings of other codes fail it as before.
#[test]
fn check_demotes_only_the_codes_it_is_told_to() {
    use pcb_interposer::check::{Code, Severity};
    // Board 0's TP3 on the interposer's fiducial, as above: that pogo is
    // obstructed, and so its board goes untested.
    let moved = with(
        &clean_bench_panel(),
        "part=\"TP3\" mountType=\"SMT\">\n          <Location x=\"12\" y=\"15.0\"/>",
        "part=\"TP3\" mountType=\"SMT\">\n          <Location x=\"13.5\" y=\"24.5\"/>",
    );
    let severities = |codes: &[Code]| {
        let mut report = check_bench(&moved, Footprints::IctOnly);
        report.demote(codes);
        let severities: Vec<(&str, Severity)> = report
            .findings
            .iter()
            .map(|finding| (finding.code.as_str(), finding.severity))
            .collect();
        (report.passed(), severities, report.to_text())
    };
    let (error, warning) = (Severity::Error, Severity::Warning);

    let (passed, found, _) = severities(&[]);
    assert!(!passed);
    assert_eq!(found, [("ict.obstructed", error), ("ict.untested", error)]);

    let (passed, found, text) = severities(&[Code::Untested]);
    assert!(!passed);
    assert_eq!(
        found,
        [("ict.obstructed", error), ("ict.untested", warning)]
    );
    assert!(text.contains("\nwarning: ict.untested: "), "{text}");
    assert!(text.ends_with("1 error, 1 warning\n"), "{text}");

    let (passed, found, text) = severities(&[Code::Untested, Code::Obstructed]);
    assert!(passed);
    assert_eq!(
        found,
        [("ict.obstructed", warning), ("ict.untested", warning)]
    );
    assert!(text.ends_with("0 errors, 2 warnings\n"), "{text}");

    // Every code has a name the command line takes, and only those.
    for code in Code::ALL {
        assert_eq!(code.as_str().parse(), Ok(code));
    }
    assert!("ict.everything".parse::<Code>().is_err());
}
