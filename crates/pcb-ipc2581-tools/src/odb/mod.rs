//! ODB++ export for bare-board fabrication: the stackup and artwork layers the
//! Gerber export images, the drill layers, board-level build metadata, and
//! feature attributes, imaged by the board step or panel hierarchy within each
//! step's profile.

mod layers;
mod nets;
mod panel;

use std::ops::Range;

use anyhow::Result;
use ipc2581::types::{LayerFunction, Side as IpcSide, WhereMeasured};
use odbpp::write::{Features, Layer, Metadata, MetadataNode, Model, Step, StepMetadata, UserAttr};
use pcb_ir::dialects::ipc::{ArtworkScope, Design, LayoutStepKind};
use pcb_ir::geom::Resolution;

use crate::manufacturing::{BoardBuild, board_build};

/// What an ODB++ export covers.
#[derive(Debug, Clone)]
pub struct OdbExportOptions {
    /// The canonical board, or the file's root step hierarchy as steps placed
    /// by `STEP-REPEAT`.
    pub scope: ArtworkScope,
    /// Include assembly, fabrication drawing, glue, courtyard, and document layers.
    pub include_auxiliary_layers: bool,
}

impl Default for OdbExportOptions {
    fn default() -> Self {
        Self {
            scope: ArtworkScope::ArrayFlattened,
            include_auxiliary_layers: false,
        }
    }
}

/// One matrix row as the board step images it: the layer, its features, and
/// the records of each net among them.
pub(crate) struct Row {
    pub layer: Layer,
    pub features: Features,
    pub nets: Vec<(String, Range<usize>)>,
}

/// The design as an ODB++ product model named `name`.
pub fn build_odb_model(
    imported: &Design,
    name: &str,
    options: &OdbExportOptions,
    resolution: Resolution,
) -> Result<Model> {
    let single_board = options.scope == ArtworkScope::Board
        || (imported.geometry.layout.repeats.is_empty()
            && pcb_ir::dialects::ipc::root_step(&imported.geometry)
                .is_some_and(|(_, step)| step.kind == LayoutStepKind::Board));
    if !single_board {
        return panel::build_panel_model(imported, name, resolution);
    }
    let build = board_build(imported, ArtworkScope::Board);
    let (rows, drills) = layers::board_rows(
        imported,
        &build,
        options.include_auxiliary_layers,
        resolution,
    )?;
    let (eda, netlist) = nets::board_connectivity(imported, &rows)?;
    let (layers, features): (Vec<_>, Vec<_>) = rows
        .into_iter()
        .map(|row| (row.layer, row.features))
        .unzip();

    let (model_attrs, step_attrs) = thickness_attrs(&build);
    let metadata = board_metadata(imported, &build, &drills);
    let mut user_attrs = Vec::new();
    if drills.has_castellated {
        user_attrs.push(UserAttr {
            name: "castellated".into(),
            entity: "FEATURE",
            prompt: "Castellated Hole".into(),
        });
    }

    let step = Step {
        name: "pcb".to_string(),
        profile: layers::board_profile(imported, resolution)?,
        features,
        attrs: step_attrs,
        eda: Some(eda),
        netlist: Some(netlist),
        ..Step::default()
    };
    Ok(Model {
        name: name.to_string(),
        layers,
        steps: vec![step],
        attrs: model_attrs,
        metadata,
        user_attrs,
        source: format!("pcb {}", env!("CARGO_PKG_VERSION")),
        date: chrono::Local::now().format("%Y%m%d.%H%M%S").to_string(),
    })
}

type AttrList = Vec<(String, String)>;

/// `.board_thickness`, `.thickness_over_cu`, and `.thickness_over_sm` in
/// microns (`UNITS=MIL_MICRON` under `UNITS=MM`).
fn thickness_attrs(build: &BoardBuild) -> (AttrList, AttrList) {
    let mut model = Vec::new();
    let mut step = Vec::new();
    if let Some(mm) = build
        .overall_thickness
        .filter(|&t| t.is_finite() && t > 0.0)
    {
        let um = layers::decimal(mm * 1000.0, 3);
        model.push((".board_thickness".into(), um.clone()));
        step.push((".board_thickness".into(), um.clone()));
        match build.where_measured {
            Some(WhereMeasured::Metal) => step.push((".thickness_over_cu".into(), um)),
            Some(WhereMeasured::Mask) => step.push((".thickness_over_sm".into(), um)),
            _ => {}
        }
    }
    (model, step)
}

fn board_metadata(
    imported: &Design,
    build: &BoardBuild,
    drills: &layers::DrillSummary,
) -> Metadata {
    let node = |name, display, value: String, units| MetadataNode {
        name,
        display,
        value,
        units,
    };
    let mut header = Vec::new();
    if build.copper_count > 0 {
        header.push(node(
            "layer_count",
            "Layer Count",
            build.copper_count.to_string(),
            None,
        ));
    }

    let mut requirements = Vec::new();
    if let Some(mm) = build
        .overall_thickness
        .filter(|&t| t.is_finite() && t > 0.0)
    {
        requirements.push(node(
            "board_thickness",
            "Board Thickness",
            layers::decimal(mm, 6),
            Some("MM"),
        ));
        if let Some(kind) = match build.where_measured {
            Some(WhereMeasured::Metal) => Some("over plated copper"),
            Some(WhereMeasured::Mask) => Some("over mask on plated copper"),
            Some(WhereMeasured::Laminate) => Some("over laminate"),
            _ => None,
        } {
            requirements.push(node(
                "board_thickness_type",
                "Board Thickness Type",
                kind.into(),
                None,
            ));
        }
        if let Some(tol) = build
            .thickness_tol_plus_mm
            .filter(|&v| v.is_finite() && v > 0.0)
        {
            requirements.push(node(
                "board_thickness_tol_plus",
                "Board Thickness Tol Plus",
                layers::decimal(tol, 6),
                Some("MM"),
            ));
        }
        if let Some(tol) = build
            .thickness_tol_minus_mm
            .filter(|&v| v.is_finite() && v > 0.0)
        {
            requirements.push(node(
                "board_thickness_tol_minus",
                "Board Thickness Tol Minus",
                layers::decimal(tol, 6),
                Some("MM"),
            ));
        }
    }

    let has_side = |pred: fn(LayerFunction) -> bool, target: IpcSide| {
        imported.layer_definitions.iter().any(|l| {
            pred(l.layer_function) && matches!(l.side, Some(s) if s == target || s == IpcSide::Both)
        })
    };
    let sides = |top: bool, bottom: bool, none: &'static str| match (top, bottom) {
        (true, true) => "Both",
        (true, false) => "Top",
        (false, true) => "Bottom",
        (false, false) => none,
    };
    let mask_top = has_side(|f| f == LayerFunction::Soldermask, IpcSide::Top);
    let mask_bot = has_side(|f| f == LayerFunction::Soldermask, IpcSide::Bottom);
    requirements.push(node(
        "soldermask_sides",
        "Soldermask Sides",
        sides(mask_top, mask_bot, "None").into(),
        None,
    ));
    let legend_top = has_side(
        |f| matches!(f, LayerFunction::Silkscreen | LayerFunction::Legend),
        IpcSide::Top,
    );
    let legend_bot = has_side(
        |f| matches!(f, LayerFunction::Silkscreen | LayerFunction::Legend),
        IpcSide::Bottom,
    );
    requirements.push(node(
        "legend_sides",
        "Legend Sides",
        sides(legend_top, legend_bot, "none").into(),
        None,
    ));

    if let Some(stackup) = &build.stackup {
        let color_for = |pred: fn(LayerFunction) -> bool, side: IpcSide| -> Option<String> {
            let mut found = stackup
                .iter()
                .filter(|m| {
                    pred(m.function) && matches!(m.side, Some(s) if s == side || s == IpcSide::Both)
                })
                .filter_map(|m| m.color.as_deref())
                .map(odb_color_name)
                .collect::<std::collections::BTreeSet<_>>();
            (found.len() == 1).then(|| found.pop_first().unwrap())
        };
        if let Some(c) = color_for(|f| f == LayerFunction::Soldermask, IpcSide::Top) {
            requirements.push(node(
                "top_soldermask_color",
                "Top Soldermask Color",
                c,
                None,
            ));
        }
        if let Some(c) = color_for(|f| f == LayerFunction::Soldermask, IpcSide::Bottom) {
            requirements.push(node(
                "bottom_soldermask_color",
                "Bottom Soldermask Color",
                c,
                None,
            ));
        }
        if let Some(c) = color_for(
            |f| matches!(f, LayerFunction::Silkscreen | LayerFunction::Legend),
            IpcSide::Top,
        ) {
            requirements.push(node("top_legend_color", "Top Legend Color", c, None));
        }
        if let Some(c) = color_for(
            |f| matches!(f, LayerFunction::Silkscreen | LayerFunction::Legend),
            IpcSide::Bottom,
        ) {
            requirements.push(node("bottom_legend_color", "Bottom Legend Color", c, None));
        }
    }

    if drills.has_plated_slots {
        requirements.push(node("plated_slots", "Plated Slots", "yes".into(), None));
    }

    let mut step = StepMetadata {
        step: "pcb".into(),
        ..StepMetadata::default()
    };
    if let Some((x, y)) = build.board_size {
        step.header.push(node(
            "part_x_size",
            "Part X Size",
            layers::decimal(x, 6),
            Some("MM"),
        ));
        step.header.push(node(
            "part_y_size",
            "Part Y Size",
            layers::decimal(y, 6),
            Some("MM"),
        ));
    }
    if let Some(finish) = build.finish {
        let odb_finish = match finish {
            "Immersion silver" => "Immersion Silver",
            "Immersion tin" => "White Tin",
            other => other,
        };
        step.manufacturing.push(node(
            "surface_finish_pads",
            "Surface Finish Pads",
            odb_finish.into(),
            None,
        ));
    }
    if drills.has_pressfit {
        step.assembly.push(node(
            "pressfit_technology",
            "Pressfit Technology",
            "yes".into(),
            None,
        ));
    }

    Metadata {
        header,
        requirements,
        steps: vec![step],
    }
}

fn odb_color_name(color: &str) -> String {
    match color {
        "Green" | "White" | "Yellow" | "Black" | "Blue" | "Red" => color.to_ascii_lowercase(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc2581::Ipc2581;
    use odbpp::write::{Dielectric, LayerType};

    fn parse_and_build(xml: &str, name: &str, options: &OdbExportOptions) -> Model {
        let resolution = Resolution::default();
        let imported =
            pcb_ir::import::ipc2581::import_design(&Ipc2581::parse(xml).unwrap(), resolution)
                .unwrap();
        build_odb_model(&imported, name, options, resolution).unwrap()
    }

    fn usb_micro_b() -> Model {
        // Git may check the fixture out with CRLF on Windows.
        let xml = include_str!("../commands/dfm/fixtures/usb_micro_b.xml").replace("\r\n", "\n");
        parse_and_build(&xml, "usb_micro_b", &OdbExportOptions::default())
    }

    #[test]
    fn board_exports_a_valid_model_stacked_top_to_bottom() {
        let model = usb_micro_b();
        let dir = tempfile::tempdir().unwrap();
        let report = model.write(dir.path()).unwrap();
        assert_eq!(report.errors(), 0);
        assert_eq!(report.warnings(), 0, "{:?}", report.diagnostics);

        let rows: Vec<_> = model
            .layers
            .iter()
            .map(|l| (l.name.as_str(), l.kind))
            .collect();
        assert_eq!(
            rows,
            [
                ("F.Silkscreen", LayerType::SilkScreen),
                ("F.Paste", LayerType::SolderPaste),
                ("F.Mask", LayerType::SolderMask),
                ("F.Cu", LayerType::Signal),
                ("DIELECTRIC_1", LayerType::Dielectric(Dielectric::Core)),
                ("B.Cu", LayerType::Signal),
                ("B.Mask", LayerType::SolderMask),
                ("B.Paste", LayerType::SolderPaste),
                ("B.Silkscreen", LayerType::SilkScreen),
                ("drill_pth", LayerType::Drill),
            ]
        );
        let drill = model.layers.last().unwrap();
        assert_eq!(drill.span, Some(("F.Cu".into(), "B.Cu".into())));
        // Dielectric matrix fields and layer attrlists reflect the IPC-2581 stackup.
        let matrix = std::fs::read_to_string(dir.path().join("matrix/matrix")).unwrap();
        assert!(matrix.contains("TYPE=DIELECTRIC\nNAME=DIELECTRIC_1\nPOLARITY=POSITIVE\nDIELECTRIC_TYPE=CORE\nDIELECTRIC_NAME=FR4\n"));
        let diel_attrs =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/dielectric_1/attrlist"))
                .unwrap();
        assert!(diel_attrs.contains(".layer_dielectric=1.51\n"));
        assert!(diel_attrs.contains(".dielectric_constant=4.5\n"));
        let fcu_attrs =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/f.cu/attrlist")).unwrap();
        assert!(fcu_attrs.contains(".copper_weight=35\n"));

        // Board thickness and fabrication metadata flow into attrlists and metadata.xml.
        let model_attrs = std::fs::read_to_string(dir.path().join("misc/attrlist")).unwrap();
        assert!(model_attrs.contains(".board_thickness=1600\n"));
        let step_attrs = std::fs::read_to_string(dir.path().join("steps/pcb/attrlist")).unwrap();
        assert!(step_attrs.contains(".board_thickness=1600\n"));
        let metadata = std::fs::read_to_string(dir.path().join("misc/metadata.xml")).unwrap();
        assert!(metadata.contains(r#"name="layer_count" display="Layer Count" value="2""#));
        assert!(metadata.contains(
            r#"name="board_thickness" display="Board Thickness" value="1.6" units="MM""#
        ));
        assert!(metadata.contains(r#"name="plated_slots" display="Plated Slots" value="yes""#));
        // Fixture states "Color : Not specified" — never guess a color.
        assert!(!metadata.contains("top_soldermask_color"));
        assert!(!metadata.contains("top_legend_color"));
        let fmask_attrs =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/f.mask/attrlist")).unwrap();
        assert!(fmask_attrs.contains(".layer_dielectric=0.01\n"));
        assert!(fmask_attrs.contains(".dielectric_constant=3.3\n"));

        // SMD pads on F.Cu carry .smd and .pad_usage=0 (toeprint).
        let fcu_features =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/f.cu/features")).unwrap();
        assert!(fcu_features.contains(".smd\n"), "{fcu_features}");
        assert!(fcu_features.contains(".pad_usage\n"), "{fcu_features}");

        // The four shield slots, the board's only holes, are drawn as lines
        // typed as plated.
        let features =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/drill_pth/features"))
                .unwrap();
        let slots = features.lines().filter(|l| l.starts_with("L "));
        assert_eq!(slots.filter(|l| l.ends_with(";0=0")).count(), 4);

        // Names that legalize alike stay distinct layers.
        let mut merged = model.clone();
        merged.layers[0].name = "f.paste".into();
        let dir = tempfile::tempdir().unwrap();
        merged.write(dir.path()).unwrap();
        assert!(dir.path().join("steps/pcb/layers/f.paste_2").is_dir());
    }

    #[test]
    fn stackup_layer_types_feature_attrs_drill_types_and_auxiliary_layers() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="B" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="USERDEF" level="1"/>
    <StepRef name="PCB"/>
    <LayerRef name="F.Mask"/>
    <LayerRef name="F.Cu"/>
    <LayerRef name="PREG_1"/>
    <LayerRef name="In1.Cu"/>
    <LayerRef name="CORE_1"/>
    <LayerRef name="In2.Cu"/>
    <LayerRef name="PREG_2"/>
    <LayerRef name="B.Cu"/>
    <LayerRef name="B.Mask"/>
    <LayerRef name="FINISH"/>
    <LayerRef name="DRILL_THRU"/>
    <LayerRef name="DRILL_UVIA"/>
    <LayerRef name="DRILL_BOT_BLIND"/>
    <LayerRef name="FAB_DWG"/>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="C1"><Circle diameter="1.0"/></EntryStandard>
      <EntryStandard id="C05"><Circle diameter="0.5"/></EntryStandard>
    </DictionaryStandard>
    <DictionaryLineDesc units="MILLIMETER">
      <EntryLineDesc id="L02"><LineDesc lineEnd="ROUND" lineWidth="0.2"/></EntryLineDesc>
    </DictionaryLineDesc>
  </Content>
  <Ecad name="Test">
    <CadHeader units="MILLIMETER">
      <Spec name="SPEC_FINISH"><SurfaceFinish type="ENIG-G"/></Spec>
      <Spec name="SPEC_MASK"><General type="MATERIAL"><ColorTerm name="Blue"/></General></Spec>
      <Spec name="SPEC_PREG"><General type="MATERIAL"><Property text="2116"/></General></Spec>
      <Spec name="SPEC_CORE">
        <General type="MATERIAL"><Property text="FR4-TG170"/></General>
        <Dielectric type="DIELECTRIC_CONSTANT"><Property value="4.2"/></Dielectric>
        <Dielectric type="LOSS_TANGENT"><Property value="0.018"/></Dielectric>
      </Spec>
      <Spec name="SPEC_LASER"><Tool type="LASER"/></Spec>
    </CadHeader>
    <CadData>
      <Layer name="F.Mask" layerFunction="SOLDERMASK" side="TOP" polarity="POSITIVE"/>
      <Layer name="F.Cu" layerFunction="CONDUCTOR" side="TOP" polarity="POSITIVE"/>
      <Layer name="PREG_1" layerFunction="DIELPREG" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="In1.Cu" layerFunction="PLANE" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="CORE_1" layerFunction="DIELCORE" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="In2.Cu" layerFunction="MIXED" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="PREG_2" layerFunction="DIELPREG" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="B.Cu" layerFunction="CONDUCTOR" side="BOTTOM" polarity="POSITIVE"/>
      <Layer name="B.Mask" layerFunction="SOLDERMASK" side="BOTTOM" polarity="POSITIVE"/>
      <Layer name="FINISH" layerFunction="COATINGCOND" side="BOTH" polarity="POSITIVE"/>
      <Layer name="DRILL_THRU" layerFunction="DRILL" side="ALL" polarity="POSITIVE">
        <Span fromLayer="F.Cu" toLayer="B.Cu"/>
      </Layer>
      <Layer name="DRILL_UVIA" layerFunction="DRILL" side="ALL" polarity="POSITIVE">
        <Span fromLayer="F.Cu" toLayer="In1.Cu"/>
      </Layer>
      <Layer name="DRILL_BOT_BLIND" layerFunction="DRILL" side="ALL" polarity="POSITIVE">
        <Span fromLayer="In2.Cu" toLayer="B.Cu"/>
      </Layer>
      <Layer name="FAB_DWG" layerFunction="DOCUMENT" side="TOP" polarity="POSITIVE"/>
      <Stackup name="STACK" overallThickness="1.6" tolPlus="0.16" tolMinus="0.16" whereMeasured="METAL">
        <StackupGroup name="MAIN" thickness="1.6" tolPlus="0.16" tolMinus="0.16">
          <StackupLayer layerOrGroupRef="FINISH" thickness="0.0" tolPlus="0.0" tolMinus="0.0" sequence="1">
            <SpecRef id="SPEC_FINISH"/>
          </StackupLayer>
          <StackupLayer layerOrGroupRef="F.Mask" thickness="0.015" tolPlus="0.0" tolMinus="0.0" sequence="2">
            <SpecRef id="SPEC_MASK"/>
          </StackupLayer>
          <StackupLayer layerOrGroupRef="F.Cu" thickness="0.035" tolPlus="0.0" tolMinus="0.0" sequence="3"/>
          <StackupLayer layerOrGroupRef="PREG_1" thickness="0.1" tolPlus="0.0" tolMinus="0.0" sequence="4">
            <SpecRef id="SPEC_PREG"/>
          </StackupLayer>
          <StackupLayer layerOrGroupRef="In1.Cu" thickness="0.0175" tolPlus="0.0" tolMinus="0.0" sequence="5"/>
          <StackupLayer layerOrGroupRef="CORE_1" thickness="1.2" tolPlus="0.0" tolMinus="0.0" sequence="6">
            <SpecRef id="SPEC_CORE"/>
          </StackupLayer>
          <StackupLayer layerOrGroupRef="In2.Cu" thickness="0.0175" tolPlus="0.0" tolMinus="0.0" sequence="7"/>
          <StackupLayer layerOrGroupRef="PREG_2" thickness="0.1" tolPlus="0.0" tolMinus="0.0" sequence="8">
            <SpecRef id="SPEC_PREG"/>
          </StackupLayer>
          <StackupLayer layerOrGroupRef="B.Cu" thickness="0.035" tolPlus="0.0" tolMinus="0.0" sequence="9"/>
          <StackupLayer layerOrGroupRef="B.Mask" thickness="0.015" tolPlus="0.0" tolMinus="0.0" sequence="10">
            <SpecRef id="SPEC_MASK"/>
          </StackupLayer>
        </StackupGroup>
      </Stackup>
      <Step name="PCB">
        <Datum x="0" y="0"/>
        <Profile>
          <Polygon>
            <PolyBegin x="0" y="0"/>
            <PolyStepSegment x="20" y="0"/>
            <PolyStepSegment x="20" y="20"/>
            <PolyStepSegment x="0" y="20"/>
            <PolyStepSegment x="0" y="0"/>
          </Polygon>
        </Profile>
        <Package name="PF_CONN" type="THMT" pinOne="1">
          <Pin number="1" type="THRU" mountType="PRESSFIT">
            <Location x="0" y="0"/>
            <StandardPrimitiveRef id="C1"/>
          </Pin>
        </Package>
        <Component refDes="J1" packageRef="PF_CONN" part="CONN" layerRef="F.Cu" mountType="PRESSFIT">
          <Location x="10" y="10"/>
        </Component>
        <PadStackDef name="VIA_PS">
          <PadstackHoleDef name="VH" diameter="0.1" platingStatus="VIA" plusTol="0.02" minusTol="0.02" x="0" y="0"/>
          <PadstackPadDef layerRef="F.Cu" padUse="REGULAR">
            <Location x="0" y="0"/>
            <StandardPrimitiveRef id="C05"/>
          </PadstackPadDef>
        </PadStackDef>
        <LayerFeature layerRef="F.Mask"/>
        <LayerFeature layerRef="F.Cu">
          <Set padUsage="TERMINATION">
            <Pad padstackDefRef="SMD"><Location x="5" y="5"/><StandardPrimitiveRef id="C1"/></Pad>
          </Set>
          <Set>
            <Pad padstackDefRef="VIA_PS"><Location x="7" y="5"/><StandardPrimitiveRef id="C05"/></Pad>
          </Set>
          <Set>
            <GlobalFiducial><Location x="2" y="2"/><StandardPrimitiveRef id="C1"/></GlobalFiducial>
            <LocalFiducial><Location x="4" y="2"/><StandardPrimitiveRef id="C1"/></LocalFiducial>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="In1.Cu"/>
        <LayerFeature layerRef="In2.Cu"/>
        <LayerFeature layerRef="B.Cu"/>
        <LayerFeature layerRef="B.Mask"/>
        <LayerFeature layerRef="DRILL_THRU">
          <Set>
            <Hole name="H_PF" type="CIRCLE" diameter="1.0" platingStatus="PLATED" plusTol="0.05" minusTol="0.05" x="10" y="10"/>
            <Hole name="H_CAST" type="CIRCLE" diameter="1.0" platingStatus="PLATED" plusTol="0.05" minusTol="0.05" x="0" y="10"/>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="DRILL_UVIA">
          <Set>
            <SpecRef id="SPEC_LASER"/>
            <Hole name="H_LASER" type="CIRCLE" diameter="0.1" platingStatus="VIA" plusTol="0.02" minusTol="0.02" x="7" y="5"/>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="DRILL_BOT_BLIND">
          <Set>
            <Hole name="H_BOT" type="CIRCLE" diameter="0.2" platingStatus="VIA" plusTol="0.05" minusTol="0.05" x="15" y="5"/>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="FAB_DWG">
          <Set>
            <Features>
              <Line startX="1" startY="1" endX="19" endY="1"><LineDescRef id="L02"/></Line>
            </Features>
          </Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#;

        // Default export omits auxiliary document layers.
        let base = parse_and_build(xml, "stack4", &OdbExportOptions::default());
        assert!(!base.layers.iter().any(|l| l.name == "FAB_DWG"));

        // Auxiliary export includes FAB_DWG as DOCUMENT.
        let model = parse_and_build(
            xml,
            "stack4",
            &OdbExportOptions {
                include_auxiliary_layers: true,
                ..OdbExportOptions::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let report = model.write(dir.path()).unwrap();
        assert_eq!(report.errors(), 0, "{:?}", report.diagnostics);
        assert_eq!(report.warnings(), 0, "{:?}", report.diagnostics);

        let rows: Vec<_> = model
            .layers
            .iter()
            .map(|l| (l.name.as_str(), l.kind))
            .collect();
        assert_eq!(
            rows,
            [
                ("F.Mask", LayerType::SolderMask),
                ("F.Cu", LayerType::Signal),
                ("PREG_1", LayerType::Dielectric(Dielectric::Prepreg)),
                ("In1.Cu", LayerType::PowerGround),
                ("CORE_1", LayerType::Dielectric(Dielectric::Core)),
                ("In2.Cu", LayerType::Mixed),
                ("PREG_2", LayerType::Dielectric(Dielectric::Prepreg)),
                ("B.Cu", LayerType::Signal),
                ("B.Mask", LayerType::SolderMask),
                ("drill_pth", LayerType::Drill),
                ("drill_pth_l1_l2", LayerType::Drill),
                ("drill_pth_l3_l4", LayerType::Drill),
                ("FAB_DWG", LayerType::Document),
            ]
        );

        let matrix = std::fs::read_to_string(dir.path().join("matrix/matrix")).unwrap();
        assert!(matrix.contains("TYPE=POWER_GROUND\nNAME=IN1.CU\n"));
        assert!(matrix.contains("TYPE=MIXED\nNAME=IN2.CU\n"));
        assert!(matrix.contains("DIELECTRIC_TYPE=PREPREG\nDIELECTRIC_NAME=2116\n"));
        assert!(matrix.contains("DIELECTRIC_TYPE=CORE\nDIELECTRIC_NAME=FR4-TG170\n"));
        assert!(matrix.contains("CONTEXT=MISC\nTYPE=DOCUMENT\nNAME=FAB_DWG\n"));

        let core_attrs =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/core_1/attrlist")).unwrap();
        assert!(core_attrs.contains(".layer_dielectric=1.2\n"));
        assert!(core_attrs.contains(".dielectric_constant=4.2\n"));
        assert!(core_attrs.contains(".loss_tangent=0.018\n"));

        let step_attrs = std::fs::read_to_string(dir.path().join("steps/pcb/attrlist")).unwrap();
        assert!(step_attrs.contains(".board_thickness=1600\n"));
        assert!(step_attrs.contains(".thickness_over_cu=1600\n"));

        let metadata = std::fs::read_to_string(dir.path().join("misc/metadata.xml")).unwrap();
        assert!(metadata.contains(r#"name="layer_count" display="Layer Count" value="4""#));
        assert!(metadata.contains(r#"name="board_thickness_type" display="Board Thickness Type" value="over plated copper""#));
        assert!(metadata.contains(r#"name="board_thickness_tol_plus" display="Board Thickness Tol Plus" value="0.16" units="MM""#));
        assert!(metadata.contains(
            r#"name="top_soldermask_color" display="Top Soldermask Color" value="blue""#
        ));
        assert!(
            metadata.contains(
                r#"name="surface_finish_pads" display="Surface Finish Pads" value="ENIG""#
            )
        );
        assert!(
            metadata.contains(
                r#"name="pressfit_technology" display="Pressfit Technology" value="yes""#
            )
        );
        assert!(!metadata.contains("top_legend_color"));

        // Feature attributes on F.Cu: .smd, .pad_usage for toeprint (0), via (1),
        // g_fiducial (2), l_fiducial (3).
        let fcu =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/f.cu/features")).unwrap();
        assert!(fcu.contains(".smd\n"), "{fcu}");
        assert!(fcu.contains(".pad_usage\n"), "{fcu}");
        let pad_usage_idx = fcu
            .lines()
            .find_map(|l| {
                l.strip_prefix('@')?
                    .split_once(' ')
                    .filter(|(_, n)| *n == ".pad_usage")
                    .map(|(i, _)| i)
            })
            .unwrap();
        assert!(fcu.contains(&format!("{pad_usage_idx}=0")), "{fcu}");
        assert!(fcu.contains(&format!("{pad_usage_idx}=1")), "{fcu}");
        assert!(fcu.contains(&format!("{pad_usage_idx}=2")), "{fcu}");
        assert!(fcu.contains(&format!("{pad_usage_idx}=3")), "{fcu}");

        // Press-fit tool and castellated hole on through-drill layer.
        let thru_tools =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/drill_pth/tools")).unwrap();
        assert!(thru_tools.contains("TYPE2=PRESS_FIT\n"), "{thru_tools}");
        let thru_features =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/drill_pth/features"))
                .unwrap();
        assert!(thru_features.contains(".plated_type\n"), "{thru_features}");
        assert!(thru_features.contains("castellated\n"), "{thru_features}");
        let userattr = std::fs::read_to_string(dir.path().join("misc/userattr")).unwrap();
        assert!(userattr.contains("NAME=castellated\n"), "{userattr}");

        // Laser microvia tool on L1-L2 blind drill layer.
        let uvia_tools =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/drill_pth_l1_l2/tools"))
                .unwrap();
        assert!(uvia_tools.contains("TYPE2=LASER\n"), "{uvia_tools}");
        let uvia_features =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/drill_pth_l1_l2/features"))
                .unwrap();
        assert!(uvia_features.contains(".via_type\n"), "{uvia_features}");

        // Bottom-up blind drill layer records bottom2top direction.
        let bot_blind_attrs =
            std::fs::read_to_string(dir.path().join("steps/pcb/layers/drill_pth_l3_l4/attrlist"))
                .unwrap();
        assert!(
            bot_blind_attrs.contains(".drill_layer_direction=bottom2top\n"),
            "{bot_blind_attrs}"
        );
    }

    #[test]
    fn a_model_the_validator_rejects_is_not_written() {
        let mut model = usb_micro_b();
        model.steps[0].profile.clear();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.tgz");
        let error = model.write(&out).unwrap_err().to_string();
        assert!(
            error.starts_with("refusing to write an invalid ODB++ product model"),
            "{error}"
        );
        assert!(!out.exists());
    }

    /// Independently derive nets and electrical endpoints directly from the
    /// raw `ipc2581::Ipc2581` AST (without touching `pcb-ir` or `odb/nets.rs`)
    /// and assert 1-to-1 agreement with the exported ODB++ files.
    fn assert_connectivity_matches_ipc2581(xml: &str, name: &str) {
        use std::collections::{BTreeMap, BTreeSet, HashMap};

        use ipc2581::types::{
            LayerFunction, PlatingStatus, Polarity, SetFeature, SlotShape, Units,
        };
        use odbpp::write::legal_net_name;

        let ipc = Ipc2581::parse(xml).unwrap();
        let resolution = Resolution::default();
        let imported = pcb_ir::import::ipc2581::import_design(&ipc, resolution).unwrap();
        let model =
            build_odb_model(&imported, name, &OdbExportOptions::default(), resolution).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let report = model.write(dir.path()).unwrap();
        assert_eq!(report.errors(), 0, "{name}: {report:?}");
        assert_eq!(report.warnings(), 0, "{name}: {report:?}");

        // --- 1. Independently extract nets & endpoints from raw IPC-2581 ---
        let cad = ipc.ecad().unwrap();
        let scale = match cad.cad_header.units {
            Units::Millimeter => 1.0,
            Units::Inch => 25.4,
            Units::Micron => 0.001,
            Units::Mils => 0.0254,
        };
        let step = &cad.cad_data.steps[0];
        let layer_meta: HashMap<_, _> = cad
            .cad_data
            .layers
            .iter()
            .map(|l| (l.name, (l.layer_function, l.side, l.span)))
            .collect();
        let is_copper = |f: LayerFunction| {
            matches!(
                f,
                LayerFunction::Conductor
                    | LayerFunction::CondFilm
                    | LayerFunction::CondFoil
                    | LayerFunction::Plane
                    | LayerFunction::Mixed
                    | LayerFunction::Signal
            )
        };
        let copper_order: Vec<_> = cad
            .cad_data
            .stackups
            .first()
            .into_iter()
            .flat_map(|s| &s.layers)
            .map(|sl| sl.layer_ref)
            .filter(|sym| layer_meta.get(sym).is_some_and(|(f, _, _)| is_copper(*f)))
            .collect();
        let top_cu = copper_order.first().copied();
        let bot_cu = (copper_order.len() > 1).then(|| *copper_order.last().unwrap());
        let via_padstacks: HashMap<_, bool> = step
            .padstack_defs
            .iter()
            .map(|ps| {
                let is_via = ps
                    .hole_def
                    .as_ref()
                    .is_some_and(|h| h.plating_status == PlatingStatus::Via);
                (ps.name, is_via)
            })
            .collect();

        #[derive(Debug)]
        struct IpcEp {
            net: String,
            x: f64,
            y: f64,
            side: char,
            is_via: bool,
        }
        let mut raw_nets = BTreeSet::<String>::new();
        let mut ipc_holes: Vec<(IpcEp, bool)> = Vec::new();
        let mut ipc_pads: Vec<IpcEp> = Vec::new();

        for lf in &step.layer_features {
            let Some(&(func, _, span)) = layer_meta.get(&lf.layer_ref) else {
                continue;
            };
            let is_cu = is_copper(func);
            let is_drill = matches!(func, LayerFunction::Drill | LayerFunction::Rout);
            if !is_cu && !is_drill {
                continue;
            }
            for set in &lf.sets {
                if set.polarity == Some(Polarity::Negative) {
                    continue;
                }
                let raw_net = set.net.map(|s| ipc.resolve(s).to_string());
                let legal = raw_net
                    .as_deref()
                    .map(legal_net_name)
                    .unwrap_or_else(|| "$NONE$".to_string());
                let items = set.features.slice(&lf.features);
                if is_drill {
                    let side = match span {
                        Some(sp) if copper_order.len() > 1 => {
                            let t = sp.from_layer == top_cu || sp.to_layer == top_cu;
                            let b = sp.from_layer == bot_cu || sp.to_layer == bot_cu;
                            match (t, b) {
                                (true, true) => Some('B'),
                                (true, false) => Some('T'),
                                (false, true) => Some('D'),
                                (false, false) => None,
                            }
                        }
                        _ => Some('B'),
                    };
                    for item in items {
                        match item {
                            SetFeature::Hole(h)
                                if matches!(
                                    h.plating_status,
                                    PlatingStatus::Plated | PlatingStatus::Via
                                ) =>
                            {
                                if let Some(n) = &raw_net {
                                    raw_nets.insert(n.clone());
                                }
                                let is_via = h.plating_status == PlatingStatus::Via;
                                if let Some(side) = side {
                                    ipc_holes.push((
                                        IpcEp {
                                            net: legal.clone(),
                                            x: h.x * scale,
                                            y: h.y * scale,
                                            side,
                                            is_via,
                                        },
                                        is_via,
                                    ));
                                }
                            }
                            SetFeature::Slot(sl)
                                if matches!(
                                    sl.plating_status,
                                    PlatingStatus::Plated | PlatingStatus::Via
                                ) =>
                            {
                                if let Some(n) = &raw_net {
                                    raw_nets.insert(n.clone());
                                }
                                let (cx, cy) = match &sl.shape {
                                    SlotShape::Outline(poly) => {
                                        let mut xs = vec![poly.begin().x * scale];
                                        let mut ys = vec![poly.begin().y * scale];
                                        for st in poly.steps() {
                                            let p = match st {
                                                ipc2581::types::PolyStep::Segment(s) => s.point,
                                                ipc2581::types::PolyStep::Curve(c) => c.point,
                                            };
                                            xs.push(p.x * scale);
                                            ys.push(p.y * scale);
                                        }
                                        let cx = 0.5
                                            * (xs.iter().copied().fold(f64::INFINITY, f64::min)
                                                + xs.iter()
                                                    .copied()
                                                    .fold(f64::NEG_INFINITY, f64::max));
                                        let cy = 0.5
                                            * (ys.iter().copied().fold(f64::INFINITY, f64::min)
                                                + ys.iter()
                                                    .copied()
                                                    .fold(f64::NEG_INFINITY, f64::max));
                                        (cx, cy)
                                    }
                                    SlotShape::Primitive(_) => (sl.x * scale, sl.y * scale),
                                };
                                if let Some(side) = side {
                                    ipc_holes.push((
                                        IpcEp {
                                            net: legal.clone(),
                                            x: cx,
                                            y: cy,
                                            side,
                                            is_via: false,
                                        },
                                        false,
                                    ));
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    let side = if Some(lf.layer_ref) == top_cu {
                        'T'
                    } else if Some(lf.layer_ref) == bot_cu {
                        'D'
                    } else {
                        'I'
                    };
                    if !items.is_empty()
                        && let Some(n) = &raw_net
                    {
                        raw_nets.insert(n.clone());
                    }
                    for item in items {
                        match item {
                            SetFeature::Pad(p) => {
                                let is_via = p
                                    .padstack_def_ref
                                    .and_then(|r| via_padstacks.get(&r).copied())
                                    .unwrap_or(false);
                                if is_via {
                                    continue;
                                }
                                if let (Some(x), Some(y)) = (p.x, p.y) {
                                    ipc_pads.push(IpcEp {
                                        net: legal.clone(),
                                        x: x * scale,
                                        y: y * scale,
                                        side,
                                        is_via: false,
                                    });
                                }
                            }
                            SetFeature::Fiducial(f) => {
                                ipc_pads.push(IpcEp {
                                    net: legal.clone(),
                                    x: f.location.x * scale,
                                    y: f.location.y * scale,
                                    side,
                                    is_via: false,
                                });
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        let mut expected_eps: Vec<IpcEp> = ipc_holes
            .iter()
            .map(|(e, _)| IpcEp {
                net: e.net.clone(),
                x: e.x,
                y: e.y,
                side: e.side,
                is_via: e.is_via,
            })
            .collect();
        for pad in ipc_pads {
            let covered = ipc_holes
                .iter()
                .any(|(h, is_via)| !*is_via && (h.x - pad.x).hypot(h.y - pad.y) <= 0.05);
            if !covered {
                expected_eps.push(pad);
            }
        }

        // --- 2. Parse written ODB++ cadnet/netlist & eda/data ---
        let nl_text =
            std::fs::read_to_string(dir.path().join("steps/pcb/netlists/cadnet/netlist")).unwrap();
        let eda_text = std::fs::read_to_string(dir.path().join("steps/pcb/eda/data")).unwrap();

        let mut nl_nets = BTreeMap::<usize, String>::new();
        let mut nl_points = Vec::<(String, f64, f64, char, bool)>::new();
        for line in nl_text.lines() {
            let line = line.trim();
            if line.is_empty()
                || line.starts_with('#')
                || line.starts_with("UNITS=")
                || line.starts_with("H ")
            {
                continue;
            }
            if let Some(rest) = line.strip_prefix('$') {
                let mut parts = rest.split_whitespace();
                let serial: usize = parts.next().unwrap().parse().unwrap();
                let net = parts.next().unwrap().to_string();
                nl_nets.insert(serial, net);
            } else {
                let parts: Vec<_> = line.split_whitespace().collect();
                let serial: usize = parts[0].parse().unwrap();
                let x: f64 = parts[2].parse().unwrap();
                let y: f64 = parts[3].parse().unwrap();
                let side = parts[4].chars().next().unwrap();
                let is_via = parts[5..].contains(&"v");
                nl_points.push((nl_nets[&serial].clone(), x, y, side, is_via));
            }
        }

        let eda_named: BTreeSet<String> = eda_text
            .lines()
            .filter_map(|l| l.strip_prefix("NET "))
            .map(str::to_string)
            .filter(|n| n != "$NONE$")
            .collect();
        let nl_named: BTreeSet<String> = nl_nets
            .values()
            .filter(|n| n.as_str() != "$NONE$")
            .cloned()
            .collect();
        let ipc_named: BTreeSet<String> = raw_nets
            .iter()
            .map(|n| legal_net_name(n))
            .filter(|n| n != "$NONE$")
            .collect();

        assert_eq!(eda_named, ipc_named, "{name}: eda/data net set mismatch");
        assert_eq!(
            nl_named, ipc_named,
            "{name}: cadnet/netlist net set mismatch"
        );

        let mut matched = vec![false; nl_points.len()];
        for ep in &expected_eps {
            let idx = nl_points
                .iter()
                .enumerate()
                .filter(|(i, _)| !matched[*i])
                .filter(|(_, (n, _, _, s, v))| *n == ep.net && *s == ep.side && *v == ep.is_via)
                .min_by(|(_, (_, x1, y1, _, _)), (_, (_, x2, y2, _, _))| {
                    let d1 = (x1 - ep.x).hypot(y1 - ep.y);
                    let d2 = (x2 - ep.x).hypot(y2 - ep.y);
                    d1.total_cmp(&d2)
                })
                .filter(|(_, (_, x, y, _, _))| (x - ep.x).hypot(y - ep.y) <= 0.05)
                .map(|(i, _)| i);
            let idx = idx.unwrap_or_else(|| {
                panic!("{name}: IPC endpoint {ep:?} missing from ODB++ netlist")
            });
            matched[idx] = true;
        }
        assert!(
            matched.iter().all(|&m| m),
            "{name}: extra ODB++ netlist points not in IPC-2581"
        );
    }

    #[test]
    fn connectivity_matches_ipc2581_on_fixtures() {
        let usb = include_str!("../commands/dfm/fixtures/usb_micro_b.xml").replace("\r\n", "\n");
        assert_connectivity_matches_ipc2581(&usb, "usb_micro_b");
        let antenna = include_str!("../commands/dfm/fixtures/antenna.xml").replace("\r\n", "\n");
        assert_connectivity_matches_ipc2581(&antenna, "antenna");
    }

    #[test]
    fn connectivity_handles_vias_inner_pads_npth_and_name_collisions() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="B" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="USERDEF" level="1"/>
    <StepRef name="PCB"/>
    <LayerRef name="F.Cu"/>
    <LayerRef name="In1.Cu"/>
    <LayerRef name="In2.Cu"/>
    <LayerRef name="B.Cu"/>
    <LayerRef name="F.Mask"/>
    <LayerRef name="DRILL_THRU"/>
    <LayerRef name="DRILL_BLIND"/>
    <LayerRef name="DRILL_BURIED"/>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="PAD1"><Circle diameter="1.0"/></EntryStandard>
      <EntryStandard id="VIA1"><Circle diameter="0.6"/></EntryStandard>
      <EntryStandard id="MSK1"><Circle diameter="1.1"/></EntryStandard>
    </DictionaryStandard>
    <DictionaryLineDesc units="MILLIMETER">
      <EntryLineDesc id="L1"><LineDesc lineEnd="ROUND" lineWidth="0.2"/></EntryLineDesc>
    </DictionaryLineDesc>
  </Content>
  <Ecad name="test">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="F.Cu" layerFunction="CONDUCTOR" side="TOP" polarity="POSITIVE"/>
      <Layer name="In1.Cu" layerFunction="CONDUCTOR" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="In2.Cu" layerFunction="CONDUCTOR" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="B.Cu" layerFunction="CONDUCTOR" side="BOTTOM" polarity="POSITIVE"/>
      <Layer name="F.Mask" layerFunction="SOLDERMASK" side="TOP" polarity="POSITIVE"/>
      <Layer name="DRILL_THRU" layerFunction="DRILL" side="ALL" polarity="POSITIVE">
        <Span fromLayer="F.Cu" toLayer="B.Cu"/>
      </Layer>
      <Layer name="DRILL_BLIND" layerFunction="DRILL" side="INTERNAL" polarity="POSITIVE">
        <Span fromLayer="F.Cu" toLayer="In1.Cu"/>
      </Layer>
      <Layer name="DRILL_BURIED" layerFunction="DRILL" side="INTERNAL" polarity="POSITIVE">
        <Span fromLayer="In1.Cu" toLayer="In2.Cu"/>
      </Layer>
      <Stackup name="S1" overallThickness="1.6" tolPlus="0.1" tolMinus="0.1">
        <StackupGroup name="G1" thickness="1.6" tolPlus="0.1" tolMinus="0.1">
          <StackupLayer layerOrGroupRef="F.Cu" thickness="0.035" tolPlus="0" tolMinus="0"/>
          <StackupLayer layerOrGroupRef="In1.Cu" thickness="0.035" tolPlus="0" tolMinus="0"/>
          <StackupLayer layerOrGroupRef="In2.Cu" thickness="0.035" tolPlus="0" tolMinus="0"/>
          <StackupLayer layerOrGroupRef="B.Cu" thickness="0.035" tolPlus="0" tolMinus="0"/>
        </StackupGroup>
      </Stackup>
      <Step name="PCB">
        <Datum x="0" y="0"/>
        <PadStackDef name="VIA_PS">
          <PadstackHoleDef name="VH" diameter="0.3" platingStatus="VIA" plusTol="0" minusTol="0" x="0" y="0"/>
        </PadStackDef>
        <Profile>
          <Polygon>
            <PolyBegin x="0" y="0"/>
            <PolyStepSegment x="20" y="0"/>
            <PolyStepSegment x="20" y="20"/>
            <PolyStepSegment x="0" y="20"/>
            <PolyStepSegment x="0" y="0"/>
          </Polygon>
        </Profile>
        <LayerFeature layerRef="F.Mask">
          <Set>
            <Pad><Location x="5" y="5"/><StandardPrimitiveRef id="MSK1"/></Pad>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="F.Cu">
          <Set net="A B" padUsage="TOEPRINT">
            <Pad><Location x="5" y="5"/><StandardPrimitiveRef id="PAD1"/></Pad>
          </Set>
          <Set net="A B">
            <Pad padstackDefRef="VIA_PS"><Location x="10" y="5"/><StandardPrimitiveRef id="VIA1"/></Pad>
            <Pad padstackDefRef="VIA_PS"><Location x="14" y="5"/><StandardPrimitiveRef id="VIA1"/></Pad>
          </Set>
          <Set net="A B" geometryUsage="NONE">
            <Features>
              <Line startX="5" startY="5" endX="10" endY="5"><LineDescRef id="L1"/></Line>
              <Line startX="10" startY="5" endX="14" endY="5"><LineDescRef id="L1"/></Line>
            </Features>
          </Set>
          <Set net="A_B" padUsage="TOEPRINT">
            <Pad><Location x="5" y="10"/><StandardPrimitiveRef id="PAD1"/></Pad>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="In1.Cu">
          <Set net="A B">
            <Pad padstackDefRef="VIA_PS"><Location x="10" y="5"/><StandardPrimitiveRef id="VIA1"/></Pad>
            <Pad padstackDefRef="VIA_PS"><Location x="14" y="5"/><StandardPrimitiveRef id="VIA1"/></Pad>
            <Pad padstackDefRef="VIA_PS"><Location x="14" y="10"/><StandardPrimitiveRef id="VIA1"/></Pad>
          </Set>
          <Set net="A_B" padUsage="TOEPRINT">
            <Pad><Location x="8" y="10"/><StandardPrimitiveRef id="PAD1"/></Pad>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="In2.Cu">
          <Set net="A B">
            <Pad padstackDefRef="VIA_PS"><Location x="10" y="5"/><StandardPrimitiveRef id="VIA1"/></Pad>
            <Pad padstackDefRef="VIA_PS"><Location x="14" y="10"/><StandardPrimitiveRef id="VIA1"/></Pad>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="B.Cu">
          <Set net="A B">
            <Pad padstackDefRef="VIA_PS"><Location x="10" y="5"/><StandardPrimitiveRef id="VIA1"/></Pad>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="DRILL_THRU">
          <Set net="A B" padUsage="VIA">
            <Hole name="V1" diameter="0.3" platingStatus="VIA" plusTol="0" minusTol="0" x="10" y="5"/>
          </Set>
          <Set net="A_B">
            <Hole name="P1" diameter="0.8" platingStatus="PLATED" plusTol="0" minusTol="0" x="5" y="15"/>
          </Set>
          <Set>
            <Hole name="M1" diameter="3.0" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="18" y="18"/>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="DRILL_BLIND">
          <Set net="A B" padUsage="VIA">
            <Hole name="V2" diameter="0.2" platingStatus="VIA" plusTol="0" minusTol="0" x="14" y="5"/>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="DRILL_BURIED">
          <Set net="A B" padUsage="VIA">
            <Hole name="V3" diameter="0.2" platingStatus="VIA" plusTol="0" minusTol="0" x="14" y="10"/>
          </Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#;

        let ipc = Ipc2581::parse(xml).unwrap();
        let resolution = Resolution::default();
        let imported = pcb_ir::import::ipc2581::import_design(&ipc, resolution).unwrap();
        let model = build_odb_model(
            &imported,
            "synthetic",
            &OdbExportOptions::default(),
            resolution,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let report = model.write(dir.path()).unwrap();
        assert_eq!(report.errors(), 0, "{report:?}");
        assert_eq!(report.warnings(), 0, "{report:?}");

        let nl =
            std::fs::read_to_string(dir.path().join("steps/pcb/netlists/cadnet/netlist")).unwrap();
        let eda = std::fs::read_to_string(dir.path().join("steps/pcb/eda/data")).unwrap();
        let matrix = std::fs::read_to_string(dir.path().join("matrix/matrix")).unwrap();

        // "A B" and "A_B" legalize to distinct names identically in both files.
        assert!(nl.contains("$0 A_B\n") && nl.contains("$1 A_B_2\n"), "{nl}");
        assert!(
            eda.contains("NET A_B\n") && eda.contains("NET A_B_2\n"),
            "{eda}"
        );

        // Through via at (10,5): side B, mid point (`m`) because 2 traces meet it, via flag (`v`).
        assert!(nl.contains("0 0.15 10 5 B m c staggered 0 0 0 v\n"), "{nl}");
        // Blind via at (14,5): side T, via flag (`v`).
        assert!(nl.contains("0 0.1 14 5 T e c staggered 0 0 0 v\n"), "{nl}");
        // Buried via at (14,10) is excluded from cadnet/netlist, but present in eda/data.
        assert!(!nl.contains("14 10 "), "{nl}");
        assert_eq!(eda.lines().filter(|&l| l == "SNT VIA").count(), 3, "{eda}");

        // Exposed top SMD pad at (5,5): radius=0 with size, exposure `s` (top open, bottom covered).
        assert!(nl.contains("0 0 5 5 T 1 1 e s\n"), "{nl}");
        // Inner pad at (8,10): side I with ld=<uid> matching matrix ID=.
        assert!(nl.contains("1 0 8 10 I 1 1 e c ld="), "{nl}");
        assert!(matrix.contains("ID="), "{matrix}");
        // Plated hole at (5,15) inherited net "A_B" -> serial 1 ("A_B_2").
        assert!(nl.contains("1 0.4 5 15 B e c staggered 0 0 0\n"), "{nl}");
        // NPTH mounting hole at (18,18) is excluded from cadnet/netlist.
        assert!(!nl.contains("18 18 "), "{nl}");
    }
}
