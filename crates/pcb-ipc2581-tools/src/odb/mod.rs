//! ODB++ export for bare-board fabrication: one unified pipeline for single
//! boards, board arrays, and fabrication panels.
//!
//! A model is a topologically ordered list of steps (children before parents,
//! root last): the single-board case is a one-step `"pcb"` model with no
//! `STEP-REPEAT` records, and panels add repeated steps. Matrix rows, stackup
//! metadata, layer/step attributes, and `misc/userattr` are planned once per
//! model; every step lowers its own artwork, drills, and profile. Board steps
//! carry `eda/data` and `netlists/cadnet/netlist`; panel steps omit them so CAM
//! tools step-and-repeat each child board's isolated electrical netlist.

mod layers;
mod nets;
mod stackup;

use std::collections::HashSet;

use anyhow::{Context, Result, bail};
use ipc2581::Symbol;
use odbpp::write::{Impedance, Model, Repeat, Step};
use pcb_ir::dialects::ipc::{ArtworkScope, Design, LayoutStepKind, StepDefinition, step_graph};
use pcb_ir::geom::{Point, Resolution};

use crate::manufacturing::board_build;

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

struct PlannedStep<'a> {
    pub def: &'a StepDefinition,
    pub id: u32,
    pub name: String,
    pub datum: Point,
    pub repeats: Vec<Repeat>,
    pub is_board: bool,
}

/// Import only the IPC-2581 layers needed for ODB++ export, retaining
/// auxiliary layers on steps with no `<Profile>` for fallback bounds.
pub fn import_design_for_odb(
    ipc: ipc2581::Ipc2581,
    include_auxiliary_layers: bool,
    resolution: Resolution,
) -> Result<Design> {
    use ipc2581::types::LayerFunction as F;
    pcb_ir::import::ipc2581::import_design_owned(ipc, resolution, |step, layer| {
        include_auxiliary_layers
            || step.profile.is_none()
            || layer.layer_function.is_fabrication()
            || layer.layer_function.is_coating()
            || crate::layers::is_copper(layer.layer_function)
            || matches!(
                layer.layer_function,
                F::Soldermask
                    | F::Solderpaste
                    | F::Pastemask
                    | F::Silkscreen
                    | F::Legend
                    | F::BoardOutline
                    | F::VCut
                    | F::Score
                    | F::HoleFill
            )
    })
}

/// The design as an ODB++ product model named `name`.
pub fn build_odb_model(
    imported: &Design,
    name: &str,
    options: &OdbExportOptions,
    resolution: Resolution,
) -> Result<Model> {
    let scope = match options.scope {
        ArtworkScope::Board => ArtworkScope::Board,
        ArtworkScope::ArrayFlattened | ArtworkScope::ArrayLocal | ArtworkScope::ArraySupport => {
            ArtworkScope::ArrayFlattened
        }
    };
    let plan = pcb_ir::dialects::ipc::FabricationPlan::new(imported, scope, resolution, false)?;
    let planned_steps = collect_steps(imported, plan.scope())?;
    let build = board_build(imported, plan.scope());
    let copper = imported.copper_stack();

    let profiles = layers::step_profiles(imported, &planned_steps, plan.panel(), resolution)?;
    let constraints = layers::impedance_constraints(imported, &copper);
    let (layers, step_rows, step_ncs, drills) = layers::lower_layers(
        &plan,
        &build,
        &copper,
        &planned_steps,
        options.include_auxiliary_layers,
        &constraints,
        profiles.last().context("missing root step profile")?,
    )?;
    let impedances: Vec<_> = constraints
        .iter()
        .zip(1..)
        .filter_map(|(&(layer, spec), id)| {
            let target = imported.specs.get(&spec)?.impedance?;
            Some(Impedance {
                id,
                layer: imported.resolve(layer).to_string(),
                ohms: target.ohms,
                tol_plus: target.tol_plus,
                tol_minus: target.tol_minus,
                tol_percent: target.tol_percent,
                trace_width: target.line_width,
                spacing: target.spacing,
            })
        })
        .collect();
    let (model_attrs, step_attrs) = stackup::thickness_attrs(&build);
    let metadata = stackup::board_metadata(imported, &build, &planned_steps, &drills);
    let user_attrs = stackup::user_attrs(&drills);

    let steps = planned_steps
        .into_iter()
        .zip(step_rows)
        .zip(step_ncs)
        .zip(profiles)
        .map(|(((step, rows), ncs), profile)| {
            let profile = layers::profile_polygons(profile)
                .with_context(|| format!("step `{}`", step.name))?;
            let (eda, netlist) = if step.is_board {
                let (e, n) = nets::step_connectivity(
                    imported, &step, &copper, &layers, &rows, &ncs, resolution,
                )?;
                (Some(e), Some(n))
            } else {
                (None, None)
            };
            Ok(Step {
                name: step.name,
                datum: step.datum,
                profile,
                features: rows.into_iter().map(|r| r.features).collect(),
                repeats: step.repeats,
                attrs: step_attrs.clone(),
                eda,
                netlist,
                impedances: impedances.clone(),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(Model {
        name: name.to_string(),
        layers,
        steps,
        attrs: model_attrs,
        metadata,
        user_attrs,
        source: format!("pcb {}", env!("CARGO_PKG_VERSION")),
        date: chrono::Local::now().format("%Y%m%d.%H%M%S").to_string(),
    })
}

/// Steps to include in topological order (children before parents, root last),
fn collect_steps(imported: &Design, scope: ArtworkScope) -> Result<Vec<PlannedStep<'_>>> {
    if scope == ArtworkScope::Board {
        let def = step_graph::root_step(imported, true)?;
        let id = step_id(imported, def)?;
        return Ok(vec![PlannedStep {
            def,
            id,
            name: "pcb".to_string(),
            datum: Point::ZERO,
            repeats: Vec::new(),
            is_board: true,
        }]);
    }

    let root = step_graph::root_step(imported, false)?;
    let mut raw = Vec::new();
    visit_step(
        imported,
        root,
        &mut HashSet::new(),
        &mut HashSet::new(),
        &mut raw,
    )?;

    let steps = raw
        .into_iter()
        .map(|(def, id)| {
            let repeats: Vec<Repeat> = def
                .step_repeats
                .iter()
                .filter(|r| r.nx > 0 && r.ny > 0)
                .map(|r| Repeat {
                    step: imported.resolve(r.step_ref).to_string(),
                    at: Point::new(r.x, r.y),
                    dx: r.dx,
                    dy: r.dy,
                    nx: r.nx as usize,
                    ny: r.ny as usize,
                    // IPC-2581 angles are CCW; ODB++ STEP-REPEAT angles are CW.
                    angle: (-r.angle).rem_euclid(360.0),
                    mirror: r.mirror,
                })
                .collect();
            let is_board = repeats.is_empty()
                && imported.geometry.layout.steps[id as usize].kind == LayoutStepKind::Board;
            PlannedStep {
                def,
                id,
                name: imported.resolve(def.name).to_string(),
                datum: def.datum.map_or(Point::ZERO, |d| Point::new(d.x, d.y)),
                repeats,
                is_board,
            }
        })
        .collect();
    Ok(steps)
}

fn step_id(imported: &Design, step: &StepDefinition) -> Result<u32> {
    imported.step_id(step.name).with_context(|| {
        format!(
            "source Step '{}' is missing from the canonical layout graph",
            imported.resolve(step.name)
        )
    })
}

fn visit_step<'a>(
    imported: &'a Design,
    step: &'a StepDefinition,
    visiting: &mut HashSet<Symbol>,
    visited: &mut HashSet<Symbol>,
    order: &mut Vec<(&'a StepDefinition, u32)>,
) -> Result<()> {
    if visited.contains(&step.name) {
        return Ok(());
    }
    if !visiting.insert(step.name) {
        bail!(
            "StepRepeat cycle references Step '{}'",
            imported.resolve(step.name)
        );
    }
    for repeat in step.step_repeats.iter().filter(|r| r.nx > 0 && r.ny > 0) {
        let child = imported
            .steps
            .iter()
            .find(|s| s.name == repeat.step_ref)
            .with_context(|| format!("unknown Step '{}'", imported.resolve(repeat.step_ref)))?;
        visit_step(imported, child, visiting, visited, order)?;
    }
    visiting.remove(&step.name);
    visited.insert(step.name);
    order.push((step, step_id(imported, step)?));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    use super::*;
    use crate::ipc2581::Ipc2581;
    use ipc2581::types::{LayerFunction, PlatingStatus, Polarity, SetFeature, SlotShape, Units};
    use odbpp::write::{Dielectric, LayerType, legal_net_name};

    fn parse_and_build(xml: &str, name: &str, options: &OdbExportOptions) -> Model {
        let resolution = Resolution::default();
        let imported = import_design_for_odb(
            Ipc2581::parse(xml).unwrap(),
            options.include_auxiliary_layers,
            resolution,
        )
        .unwrap();
        build_odb_model(&imported, name, options, resolution).unwrap()
    }

    fn usb_micro_b() -> Model {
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
        assert_eq!(
            model.layers.last().unwrap().span,
            Some(("F.Cu".into(), "B.Cu".into()))
        );

        let read = |p: &str| std::fs::read_to_string(dir.path().join(p)).unwrap();
        assert!(read("matrix/matrix").contains("TYPE=DIELECTRIC\nNAME=DIELECTRIC_1\nPOLARITY=POSITIVE\nDIELECTRIC_TYPE=CORE\nDIELECTRIC_NAME=FR4\n"));
        let diel = read("steps/pcb/layers/dielectric_1/attrlist");
        assert!(
            diel.contains(".layer_dielectric=1.51\n")
                && diel.contains(".dielectric_constant=4.5\n")
        );
        assert!(read("steps/pcb/layers/f.cu/attrlist").contains(".copper_weight=35\n"));
        let fmask = read("steps/pcb/layers/f.mask/attrlist");
        assert!(
            fmask.contains(".layer_dielectric=0.01\n")
                && fmask.contains(".dielectric_constant=3.3\n")
        );
        assert!(read("misc/attrlist").contains(".board_thickness=1600\n"));
        assert!(read("steps/pcb/attrlist").contains(".board_thickness=1600\n"));

        let metadata = read("misc/metadata.xml");
        assert!(metadata.contains(r#"name="layer_count" display="Layer Count" value="2""#));
        assert!(metadata.contains(
            r#"name="board_thickness" display="Board Thickness" value="1.6" units="MM""#
        ));
        assert!(metadata.contains(r#"name="plated_slots" display="Plated Slots" value="yes""#));
        assert!(!metadata.contains("top_soldermask_color"));
        assert!(!metadata.contains("top_legend_color"));

        let fcu = read("steps/pcb/layers/f.cu/features");
        assert!(fcu.contains(".smd\n") && fcu.contains(".pad_usage\n"));
        let slots = read("steps/pcb/layers/drill_pth/features")
            .lines()
            .filter(|l| l.starts_with("L ") && l.ends_with(";0=0"))
            .count();
        assert_eq!(slots, 4);

        // Legal name collisions stay distinct layers.
        let mut merged = model.clone();
        merged.layers[0].name = "f.paste".into();
        let dir2 = tempfile::tempdir().unwrap();
        merged.write(dir2.path()).unwrap();
        assert!(dir2.path().join("steps/pcb/layers/f.paste_2").is_dir());
    }

    #[test]
    fn stackup_attrs_drills_connectivity_and_auxiliary_layers() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="B" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="USERDEF" level="1"/>
    <StepRef name="PCB"/>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="C1"><Circle diameter="1.0"/></EntryStandard>
      <EntryStandard id="C05"><Circle diameter="0.5"/></EntryStandard>
      <EntryStandard id="MSK1"><Circle diameter="1.1"/></EntryStandard>
      <EntryStandard id="C01"><Circle diameter="0.1"/></EntryStandard>
      <EntryStandard id="C3"><Circle diameter="3.0"/></EntryStandard>
      <EntryStandard id="OV1"><Oval width="1.2" height="0.6"/></EntryStandard>
      <EntryStandard id="C04"><Circle diameter="0.4"/></EntryStandard>
      <EntryStandard id="EL1"><Ellipse width="1.0" height="0.8"/></EntryStandard>
      <EntryStandard id="SQ1"><RectCenter width="1.0" height="1.0"/></EntryStandard>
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
      <Spec name="IMP_50"><Impedance value="50" tolPlus="10" tolMinus="5" tolPercent="true"><SingleEnded structure="MICROSTRIP_NO_MASK"><LineWidth value="7" unit="MILS"/></SingleEnded></Impedance></Spec>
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
      <Layer name="DRILL_THRU" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="F.Cu" toLayer="B.Cu"/></Layer>
      <Layer name="DRILL_UVIA" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="F.Cu" toLayer="In1.Cu"/></Layer>
      <Layer name="DRILL_BURIED" layerFunction="DRILL" side="INTERNAL" polarity="POSITIVE"><Span fromLayer="In1.Cu" toLayer="In2.Cu"/></Layer>
      <Layer name="DRILL_BOT" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="In2.Cu" toLayer="B.Cu"/></Layer>
      <Layer name="FAB_DWG" layerFunction="DOCUMENT" side="TOP" polarity="POSITIVE"/>
      <Layer name="FILL" layerFunction="HOLEFILL" side="ALL" polarity="POSITIVE"><Span fromLayer="F.Cu" toLayer="B.Cu"/></Layer>
      <Layer name="PLUG_T" layerFunction="HOLEFILL" side="BOTH" polarity="POSITIVE"/>
      <Layer name="CAP_F" layerFunction="COATINGCOND" side="TOP" polarity="POSITIVE"><Span fromLayer="F.Cu" toLayer="F.Cu"/></Layer>
      <Layer name="FILL_UVIA" layerFunction="HOLEFILL" side="ALL" polarity="POSITIVE"><Span fromLayer="F.Cu" toLayer="In1.Cu"/></Layer>
      <Layer name="COVER_B" layerFunction="COATINGNONCOND" side="BOTTOM" polarity="POSITIVE"/>
      <Stackup name="STACK" overallThickness="1.6" tolPlus="0.16" tolMinus="0.16" whereMeasured="METAL">
        <StackupGroup name="MAIN" thickness="1.6" tolPlus="0.16" tolMinus="0.16">
          <StackupLayer layerOrGroupRef="FINISH" thickness="0" tolPlus="0" tolMinus="0" sequence="1"><SpecRef id="SPEC_FINISH"/></StackupLayer>
          <StackupLayer layerOrGroupRef="F.Mask" thickness="0.015" tolPlus="0" tolMinus="0" sequence="2"><SpecRef id="SPEC_MASK"/></StackupLayer>
          <StackupLayer layerOrGroupRef="F.Cu" thickness="0.035" tolPlus="0" tolMinus="0" sequence="3"/>
          <StackupLayer layerOrGroupRef="PREG_1" thickness="0.1" tolPlus="0" tolMinus="0" sequence="4"><SpecRef id="SPEC_PREG"/></StackupLayer>
          <StackupLayer layerOrGroupRef="In1.Cu" thickness="0.0175" tolPlus="0" tolMinus="0" sequence="5"/>
          <StackupLayer layerOrGroupRef="CORE_1" thickness="1.2" tolPlus="0" tolMinus="0" sequence="6"><SpecRef id="SPEC_CORE"/></StackupLayer>
          <StackupLayer layerOrGroupRef="In2.Cu" thickness="0.0175" tolPlus="0" tolMinus="0" sequence="7"/>
          <StackupLayer layerOrGroupRef="PREG_2" thickness="0.1" tolPlus="0" tolMinus="0" sequence="8"><SpecRef id="SPEC_PREG"/></StackupLayer>
          <StackupLayer layerOrGroupRef="B.Cu" thickness="0.035" tolPlus="0" tolMinus="0" sequence="9"/>
          <StackupLayer layerOrGroupRef="B.Mask" thickness="0.015" tolPlus="0" tolMinus="0" sequence="10"><SpecRef id="SPEC_MASK"/></StackupLayer>
        </StackupGroup>
      </Stackup>
      <Step name="PCB">
        <Datum x="0" y="0"/>
        <Profile><Polygon>
          <PolyBegin x="0" y="0"/><PolyStepSegment x="20" y="0"/><PolyStepSegment x="20" y="20"/><PolyStepSegment x="0" y="20"/><PolyStepSegment x="0" y="0"/>
        </Polygon></Profile>
        <Package name="PF_CONN" type="THMT" pinOne="1">
          <Pin number="1" type="THRU" mountType="PRESSFIT"><Location x="0" y="0"/><StandardPrimitiveRef id="C1"/></Pin>
        </Package>
        <Component refDes="J1" packageRef="PF_CONN" part="CONN" layerRef="F.Cu" mountType="PRESSFIT"><Location x="10" y="10"/></Component>
        <PadStackDef name="VIA_PS">
          <PadstackHoleDef name="VH" diameter="0.1" platingStatus="VIA" plusTol="0.02" minusTol="0.02" x="0" y="0"/>
          <PadstackPadDef layerRef="F.Cu" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="C05"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="SLOT_PS">
          <PadstackPadDef layerRef="F.Cu" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="OV1"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="NPTH_PS">
          <PadstackHoleDef name="NH" diameter="3.0" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="0" y="0"/>
          <PadstackPadDef layerRef="F.Cu" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="C3"/></PadstackPadDef>
        </PadStackDef>
        <LayerFeature layerRef="F.Mask">
          <Set><Pad><Location x="5" y="5"/><StandardPrimitiveRef id="MSK1"/></Pad></Set>
          <Set><Pad><Location x="8.25" y="13.5"/><StandardPrimitiveRef id="C04"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="F.Cu">
          <Set net="A B" padUsage="TERMINATION"><Pad padstackDefRef="SMD"><Location x="5" y="5"/><StandardPrimitiveRef id="C1"/></Pad></Set>
          <Set net="A B">
            <Pad padstackDefRef="VIA_PS"><Location x="12" y="5"/><StandardPrimitiveRef id="C05"/></Pad>
            <Pad padstackDefRef="VIA_PS"><Location x="7" y="5"/><StandardPrimitiveRef id="C05"/></Pad>
          </Set>
          <Set net="A B" geometryUsage="NONE"><SpecRef id="IMP_50"/><Features>
            <Line startX="5" startY="5" endX="12" endY="5"><LineDescRef id="L02"/></Line>
            <Line startX="12" startY="5" endX="7" endY="5"><LineDescRef id="L02"/></Line>
          </Features></Set>
          <Set net="A_B" padUsage="TOEPRINT"><Pad><Location x="5" y="15"/><StandardPrimitiveRef id="C1"/></Pad></Set>
          <Set net="A_B" padUsage="TOEPRINT"><Pad><Location x="5.5" y="5.5"/><StandardPrimitiveRef id="C01"/></Pad></Set>
          <Set><Pad padstackDefRef="NPTH_PS"><Location x="18" y="18"/><StandardPrimitiveRef id="C3"/></Pad></Set>
          <Set><Pad padstackDefRef="SLOT_PS"><Location x="3" y="12"/><StandardPrimitiveRef id="OV1"/></Pad></Set>
          <Set net="A_B"><Pad padstackDefRef="SLOT_PS"><Location x="3" y="15"/><StandardPrimitiveRef id="OV1"/></Pad></Set>
          <Set net="N_VOID"><Pad><Location x="10" y="17"/><Contour><Polygon>
            <PolyBegin x="0" y="0"/><PolyStepSegment x="0.5" y="0"/><PolyStepSegment x="0.5" y="0.5"/><PolyStepSegment x="0" y="0.5"/><PolyStepSegment x="0" y="0"/>
          </Polygon><Cutout>
            <PolyBegin x="0" y="0"/><PolyStepSegment x="0.5" y="0"/><PolyStepSegment x="0.5" y="0.5"/><PolyStepSegment x="0" y="0.5"/><PolyStepSegment x="0" y="0"/>
          </Cutout></Contour></Pad></Set>
          <Set net="N_R"><Pad><Location x="8" y="13"/><Contour><Polygon>
            <PolyBegin x="0" y="0"/><PolyStepSegment x="0.5" y="0"/><PolyStepSegment x="0.5" y="2"/><PolyStepSegment x="0" y="2"/><PolyStepSegment x="0" y="0"/>
          </Polygon></Contour></Pad></Set>
          <Set net="N_L"><Pad><Location x="12" y="12"/><Contour><Polygon>
            <PolyBegin x="0" y="0"/><PolyStepSegment x="2" y="0"/><PolyStepSegment x="2" y="0.5"/><PolyStepSegment x="0.5" y="0.5"/><PolyStepSegment x="0.5" y="2"/><PolyStepSegment x="0" y="2"/><PolyStepSegment x="0" y="0"/>
          </Polygon></Contour></Pad></Set>
          <Set net="N_EL"><Pad><Location x="12" y="15"/><StandardPrimitiveRef id="EL1"/></Pad></Set>
          <Set net="N_SQ"><Pad><Location x="16" y="2"/><StandardPrimitiveRef id="SQ1"/></Pad></Set>
          <Set net="N_BLIND"><Pad><Location x="16" y="15"/><StandardPrimitiveRef id="C1"/></Pad></Set>
          <Set><Features><Line startX="1" startY="18" endX="3" endY="18"><LineDescRef id="L02"/></Line></Features></Set>
          <Set net="A B" geometryUsage="TEARDROP"><Features><Polygon>
            <PolyBegin x="11.5" y="4.9"/><PolyStepSegment x="11.8" y="4.9"/><PolyStepSegment x="11.8" y="5.1"/><PolyStepSegment x="11.5" y="5.1"/><PolyStepSegment x="11.5" y="4.9"/>
          </Polygon></Features></Set>
          <Set>
            <GlobalFiducial><Location x="2" y="2"/><StandardPrimitiveRef id="C1"/></GlobalFiducial>
            <LocalFiducial><Location x="4" y="2"/><StandardPrimitiveRef id="C1"/></LocalFiducial>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="In1.Cu">
          <Set net="A B">
            <Pad padstackDefRef="VIA_PS"><Location x="12" y="5"/><StandardPrimitiveRef id="C05"/></Pad>
            <Pad padstackDefRef="VIA_PS"><Location x="7" y="5"/><StandardPrimitiveRef id="C05"/></Pad>
            <Pad padstackDefRef="VIA_PS"><Location x="14" y="10"/><StandardPrimitiveRef id="C05"/></Pad>
          </Set>
          <Set net="A_B" padUsage="TOEPRINT"><Pad><Location x="8" y="10"/><StandardPrimitiveRef id="C1"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="In2.Cu">
          <Set net="A B">
            <Pad padstackDefRef="VIA_PS"><Location x="12" y="5"/><StandardPrimitiveRef id="C05"/></Pad>
            <Pad padstackDefRef="VIA_PS"><Location x="14" y="10"/><StandardPrimitiveRef id="C05"/></Pad>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="B.Cu">
          <Set net="A B"><Pad padstackDefRef="VIA_PS"><Location x="12" y="5"/><StandardPrimitiveRef id="C05"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="B.Mask">
          <Set><Pad><Location x="5" y="5"/><StandardPrimitiveRef id="MSK1"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="DRILL_THRU">
          <Set net="A B" padUsage="VIA"><Hole name="V1" type="CIRCLE" diameter="0.3" platingStatus="VIA" plusTol="0" minusTol="0" x="12" y="5"/></Set>
          <Set net="A_B"><Hole name="H_PF" type="CIRCLE" diameter="1.0" platingStatus="PLATED" plusTol="0.05" minusTol="0.05" x="10" y="10"/></Set>
          <Set><Hole name="H_CAST" type="CIRCLE" diameter="1.0" platingStatus="PLATED" plusTol="0.05" minusTol="0.05" x="0" y="10"/></Set>
          <Set><Hole name="M1" type="CIRCLE" diameter="3.0" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="18" y="18"/></Set>
          <Set><Hole name="M4" type="CIRCLE" diameter="0.2" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="8.25" y="14"/></Set>
          <Set><Hole name="M3" type="CIRCLE" diameter="1.0" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="12" y="15"/></Set>
          <Set><Hole name="M2" type="CIRCLE" diameter="1.0" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="16" y="2"/></Set>
          <Set geometry="SLOT_PS"><SlotCavity name="S2" platingStatus="NONPLATED" plusTol="0" minusTol="0"><Location x="3" y="12"/><Oval width="1.0" height="0.4"/></SlotCavity></Set>
          <Set net="A_B" geometry="SLOT_PS"><SlotCavity name="S1" platingStatus="PLATED" plusTol="0" minusTol="0"><Location x="3" y="15"/><Oval width="1.0" height="0.4"/></SlotCavity></Set>
        </LayerFeature>
        <LayerFeature layerRef="DRILL_UVIA">
          <Set net="A B"><SpecRef id="SPEC_LASER"/><Hole name="H_LASER" type="CIRCLE" diameter="0.1" platingStatus="VIA" plusTol="0.02" minusTol="0.02" x="7" y="5"/></Set>
        </LayerFeature>
        <LayerFeature layerRef="DRILL_BURIED">
          <Set net="A B"><Hole name="V_BUR" type="CIRCLE" diameter="0.2" platingStatus="VIA" plusTol="0" minusTol="0" x="14" y="10"/></Set>
        </LayerFeature>
        <LayerFeature layerRef="DRILL_BOT">
          <Set><Hole name="H_BOT" type="CIRCLE" diameter="0.2" platingStatus="VIA_CAPPED" plusTol="0.05" minusTol="0.05" x="15" y="5"/></Set>
          <Set><Hole name="M_BOT" type="CIRCLE" diameter="1.0" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="16" y="15"/></Set>
        </LayerFeature>
        <LayerFeature layerRef="FAB_DWG">
          <Set><Features><Line startX="1" startY="1" endX="19" endY="1"><LineDescRef id="L02"/></Line></Features></Set>
        </LayerFeature>
        <LayerFeature layerRef="FILL">
          <Set><Pad><Location x="12" y="5"/><StandardPrimitiveRef id="C05"/></Pad></Set>
          <Set><Pad><Location x="15" y="5"/><StandardPrimitiveRef id="C05"/></Pad></Set>
          <Set><Pad><Location x="10" y="10"/><StandardPrimitiveRef id="C05"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="PLUG_T">
          <Set><Pad><Location x="7" y="5"/><StandardPrimitiveRef id="C05"/></Pad></Set>
          <Set><Pad><Location x="12" y="5"/><StandardPrimitiveRef id="C05"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="CAP_F">
          <Set><Pad><Location x="12" y="5"/><StandardPrimitiveRef id="C05"/></Pad></Set>
          <Set><Pad><Location x="15" y="5"/><StandardPrimitiveRef id="C05"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="FILL_UVIA">
          <Set><Pad><Location x="14" y="10"/><StandardPrimitiveRef id="C05"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="COVER_B">
          <Set><Pad><Location x="12" y="5"/><StandardPrimitiveRef id="C05"/></Pad></Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#;

        let base = parse_and_build(xml, "stack4", &OdbExportOptions::default());
        assert!(!base.layers.iter().any(|l| l.name == "FAB_DWG"));
        assert!(base.layers.iter().any(|l| l.name == "filling_F.Cu-B.Cu"));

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
                ("drill_pth_l2_l3", LayerType::Drill),
                ("drill_pth_l3_l4", LayerType::Drill),
                ("drill_npth", LayerType::Drill),
                ("drill_npth_l3_l4", LayerType::Drill),
                ("filling_F.Cu-B.Cu", LayerType::Document),
                ("plugging_front", LayerType::Document),
                ("plugging_back", LayerType::Document),
                ("capping_F.Cu-F.Cu", LayerType::Document),
                ("FAB_DWG", LayerType::Document),
            ]
        );

        let read = |p: &str| std::fs::read_to_string(dir.path().join(p)).unwrap();
        let matrix = read("matrix/matrix");
        assert!(matrix.contains("TYPE=POWER_GROUND\nNAME=IN1.CU\n"));
        assert!(matrix.contains("TYPE=MIXED\nNAME=IN2.CU\n"));
        assert!(matrix.contains("DIELECTRIC_TYPE=PREPREG\nDIELECTRIC_NAME=2116\n"));
        assert!(matrix.contains("DIELECTRIC_TYPE=CORE\nDIELECTRIC_NAME=FR4-TG170\n"));
        assert!(matrix.contains("CONTEXT=MISC\nTYPE=DOCUMENT\nNAME=FAB_DWG\n"));
        assert!(matrix.contains("ID="));

        // Filled and plugged vias get KiCad's documents of their holes and
        // their IPC-4761 type per side. A mark protects only the vias that
        // reach it: the L1-L2 fill over buried V_BUR, the back plug over L1-L2
        // H_LASER and the F.Cu cap over L3-L4 H_BOT protect nothing.
        let holes = |layer: &str| {
            read(&format!("steps/pcb/layers/{layer}/features"))
                .lines()
                .filter(|l| l.starts_with("P "))
                .map(|l| l.split(" ;").next().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            holes("filling_f.cu-b.cu"),
            ["P 12 5 0 P 0 0", "P 15 5 1 P 0 0"]
        );
        assert_eq!(holes("plugging_front"), ["P 12 5 0 P 0 0", "P 7 5 1 P 0 0"]);
        assert_eq!(holes("plugging_back"), ["P 12 5 0 P 0 0"]);
        // A cap on one copper layer caps the vias ending there, not H_BOT.
        assert_eq!(holes("capping_f.cu-f.cu"), ["P 12 5 0 P 0 0"]);
        // The (top, bottom) IPC-4761 types of the drill at `at`.
        let types = |layer: &str, at: &str| {
            let text = read(&format!("steps/pcb/layers/{layer}/features"));
            let table = |c: char| -> std::collections::HashMap<&str, &str> {
                (text.lines())
                    .filter_map(|l| l.strip_prefix(c)?.split_once(' '))
                    .collect()
            };
            let (names, texts) = (table('@'), table('&'));
            let line = text.lines().find(|l| l.starts_with(at)).unwrap();
            let mut out = ["", ""];
            for (i, v) in (line.split_once(';').map_or("", |(_, a)| a).split(','))
                .filter_map(|a| a.split_once('='))
            {
                match names[i] {
                    ".ipc_via_type_top" => out[0] = texts[v],
                    ".ipc_via_type_bottom" => out[1] = texts[v],
                    _ => {}
                }
            }
            out.map(str::to_string)
        };
        // V1 is filled, capped on F.Cu alone, and covered on the bottom.
        assert_eq!(types("drill_pth", "P 12 5 "), ["7", "6"]);
        // VIA_CAPPED H_BOT is capped at both ends.
        assert_eq!(types("drill_pth_l3_l4", "P 15 5 "), ["7", "7"]);
        assert_eq!(types("drill_pth_l1_l2", "P 7 5 "), ["3", ""]);
        assert_eq!(types("drill_pth_l2_l3", "P 14 10 "), ["", ""]);

        let core_attrs = read("steps/pcb/layers/core_1/attrlist");
        assert!(core_attrs.contains(".layer_dielectric=1.2\n"));
        assert!(core_attrs.contains(".dielectric_constant=4.2\n"));
        assert!(core_attrs.contains(".loss_tangent=0.018\n"));
        let step_attrs = read("steps/pcb/attrlist");
        assert!(
            step_attrs.contains(".board_thickness=1600\n")
                && step_attrs.contains(".thickness_over_cu=1600\n")
        );

        let metadata = read("misc/metadata.xml");
        for expected in [
            r#"name="layer_count" display="Layer Count" value="4""#,
            r#"name="board_thickness_type" display="Board Thickness Type" value="over plated copper""#,
            r#"name="board_thickness_tol_plus" display="Board Thickness Tol Plus" value="0.16" units="MM""#,
            r#"name="top_soldermask_color" display="Top Soldermask Color" value="blue""#,
            r#"name="surface_finish_pads" display="Surface Finish Pads" value="ENIG""#,
            r#"name="pressfit_technology" display="Pressfit Technology" value="yes""#,
            r#"name="plug_vias" display="Plug Vias" value="yes""#,
        ] {
            assert!(
                metadata.contains(expected),
                "missing {expected} in {metadata}"
            );
        }
        assert!(!metadata.contains("top_legend_color"));

        // Feature attrs (.smd, .pad_usage 0..3), pressfit, castellation, laser, bottom2top.
        let fcu = read("steps/pcb/layers/f.cu/features");
        // Only the traces of the impedance net's set are impedance lines.
        let imp = |line: &str| {
            fcu.lines()
                .any(|l| l.starts_with(line) && l.ends_with(";2,3=1"))
        };
        assert!(
            fcu.contains("@2 .imp_line\n@3 .imp_constraint_id\n"),
            "{fcu}"
        );
        assert!(imp("L 5 5 12 5 ") && imp("L 12 5 7 5 ") && !imp("L 1 18 3 18 "));
        assert_eq!(
            read("steps/pcb/impedance.xml"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Impedances Version="8.1" MaxImpIdValUsed="1">
  <Descriptor Id="1" TraceLayerName="f.cu">
    <RequiredImpedance ValOhms="50" PlusVal="10" MinusVal="5" ValPercent="true"/>
    <OriginalTraceWidth Val="0.1778" Units="MM"/>
  </Descriptor>
</Impedances>
"#
        );
        let pad_usage_idx = fcu
            .lines()
            .find_map(|l| {
                l.strip_prefix('@')?
                    .split_once(' ')
                    .filter(|(_, n)| *n == ".pad_usage")
                    .map(|(i, _)| i)
            })
            .unwrap();
        assert!(fcu.contains(".smd\n") && fcu.contains(".tear_drop\n"));
        // A slot drawn for a hole-less padstack plates its pad; a washer pad
        // rings a non-plated hole. Neither is SMD.
        let smd_idx = fcu
            .lines()
            .find_map(|l| l.strip_suffix(" .smd")?.strip_prefix('@'));
        let smd_idx = smd_idx.unwrap();
        for at in ["P 3 15 ", "P 18 18 "] {
            let line = fcu.lines().find(|l| l.starts_with(at)).unwrap();
            let attrs = line.split_once(';').unwrap().1;
            assert!(!attrs.split(',').any(|a| a == smd_idx), "{line}");
        }
        // Each slot of a shared hole-less padstack plates (or not) its own pad.
        let imported = pcb_ir::import::ipc2581::import_design(
            &Ipc2581::parse(xml).unwrap(),
            Resolution::default(),
        )
        .unwrap();
        let plating_at = |y: f64| {
            let pads = imported.geometry.features.iter();
            let mut pads = pads.filter(|f| f.kind == pcb_ir::dialects::ipc::FeatureKind::Padstack);
            pads.find(|f| f.center == pcb_ir::geom::Point::new(3.0, y))
                .unwrap()
                .intent
                .plating
        };
        assert_eq!(plating_at(15.0), pcb_ir::dialects::ipc::PlatingKind::Plated);
        assert_eq!(
            plating_at(12.0),
            pcb_ir::dialects::ipc::PlatingKind::NonPlated
        );
        for opt in 0..=3 {
            assert!(fcu.contains(&format!("{pad_usage_idx}={opt}")), "{fcu}");
        }
        assert!(read("steps/pcb/layers/drill_pth/tools").contains("TYPE2=PRESS_FIT\n"));
        let thru_feats = read("steps/pcb/layers/drill_pth/features");
        assert!(thru_feats.contains(".plated_type\n") && thru_feats.contains("castellated\n"));
        assert!(read("misc/userattr").contains("NAME=castellated\n"));
        assert!(read("steps/pcb/layers/drill_pth_l1_l2/tools").contains("TYPE2=LASER\n"));
        assert!(read("steps/pcb/layers/drill_pth_l1_l2/features").contains(".via_type\n"));
        assert!(
            read("steps/pcb/layers/drill_pth_l3_l4/attrlist")
                .contains(".drill_layer_direction=bottom2top\n")
        );

        // Connectivity: name collision ("A B" vs "A_B"), through/blind/buried vias, inner pad ld=, NPTH excluded.
        let nl = read("steps/pcb/netlists/cadnet/netlist");
        let eda = read("steps/pcb/eda/data");
        assert!(nl.contains("A_B\n") && nl.contains("A_B_2\n"), "{nl}");
        // Every F.Cu feature has a net, the unnetted line's being $NONE$.
        let fcu_row = eda.lines().find(|l| l.starts_with("LYR ")).unwrap();
        let fcu_row = fcu_row
            .split(' ')
            .skip(1)
            .position(|n| n == "f.cu")
            .unwrap();
        let assigned: HashSet<&str> = (eda.lines())
            .filter_map(|l| l.strip_prefix(&format!("FID C {fcu_row} ")))
            .collect();
        let fcu_count = fcu
            .lines()
            .filter(|l| ["P ", "L ", "A ", "S "].iter().any(|k| l.starts_with(k)))
            .count();
        assert_eq!(assigned.len(), fcu_count, "{eda}");
        assert!(
            eda.contains("NET A_B\n") && eda.contains("NET A_B_2\n"),
            "{eda}"
        );
        assert!(nl.contains("0.15 12 5 B m c staggered 0 0 0 v\n"), "{nl}");
        assert!(nl.contains("0.05 7 5 T e c staggered 0 0 0 v\n"), "{nl}");
        assert!(
            !nl.contains("14 10 "),
            "buried via must stay out of cadnet: {nl}"
        );
        assert_eq!(eda.lines().filter(|&l| l == "SNT VIA").count(), 4, "{eda}");
        // The bottom opening under this top-only pad exposes no copper.
        assert!(nl.contains("0 5 5 T 1 1 e s\n"), "{nl}");
        // Inside the round opening's bounding box, outside the opening.
        assert!(nl.contains("0 5.5 5.5 T 0.1 0.1 e c\n"), "{nl}");
        assert!(nl.contains("0 8 10 I 1 1 e c ld="), "{nl}");
        assert!(
            !nl.contains("18 18 "),
            "NPTH and its drilled-away pad stay out of cadnet: {nl}"
        );
        // A round drill leaves a square pad's corners, and a blind drill
        // leaves the pads on layers it does not reach.
        assert!(
            nl.contains(" 15.625 1.58629 T ") && nl.contains(" 16 15 T "),
            "{nl}"
        );
        assert!(!nl.contains(" 12 15 "), "a drill covers the ellipse: {nl}");
        // A pad anchored at its corner is probed on its copper: not at the
        // L's empty bounding-box center, not in the rectangle's hole, and in
        // its mask opening.
        let point_of = |net: &str| {
            let id =
                (nl.lines()).find_map(|l| l.strip_suffix(&format!(" {net}"))?.strip_prefix('$'));
            let line = nl
                .lines()
                .find(|l| l.split(' ').next() == id && !l.starts_with('$'));
            let f: Vec<&str> = line.unwrap().split(' ').collect();
            (
                f[2].parse::<f64>().unwrap(),
                f[3].parse::<f64>().unwrap(),
                line.unwrap(),
            )
        };
        let void = nl
            .lines()
            .find_map(|l| l.strip_suffix(" N_VOID")?.strip_prefix('$'));
        assert!(
            !nl.lines().any(|l| l.split(' ').next() == void),
            "a pad without copper: {nl}"
        );
        let (rx, ry, r_line) = point_of("N_R");
        assert!(
            (rx - 8.25).hypot(ry - 14.0) > 0.1 && r_line.ends_with(" e s"),
            "{r_line}"
        );
        let (lx, ly, l_point) = point_of("N_L");
        let (x, y) = (lx - 12.0, ly - 12.0);
        assert!(
            (0.0..=2.0).contains(&x) && (0.0..=2.0).contains(&y) && x.min(y) < 0.5,
            "{l_point}"
        );

        // A soldermask on both faces covers the bottom too.
        let both = xml.replace(
            r#"name="B.Mask" layerFunction="SOLDERMASK" side="BOTTOM""#,
            r#"name="B.Mask" layerFunction="SOLDERMASK" side="BOTH""#,
        );
        let both = parse_and_build(&both, "both", &OdbExportOptions::default());
        let dir = tempfile::tempdir().unwrap();
        both.write(dir.path()).unwrap();
        let nl =
            std::fs::read_to_string(dir.path().join("steps/pcb/netlists/cadnet/netlist")).unwrap();
        assert!(nl.contains("0 5 5 T 1 1 e s\n"), "{nl}");
        // ...and the matrix gives it a row on each face.
        let matrix = std::fs::read_to_string(dir.path().join("matrix/matrix")).unwrap();
        let row = |name: &str| matrix.find(&format!("NAME={name}\n")).unwrap();
        assert!(row("B.MASK") < row("F.CU") && row("B.CU") < row("B.MASK_2"));

        // A mask that omits its side stays one top row.
        let unsided = xml.replace(
            r#"name="F.Mask" layerFunction="SOLDERMASK" side="TOP""#,
            r#"name="F.Mask" layerFunction="SOLDERMASK""#,
        );
        let unsided = parse_and_build(&unsided, "unsided", &OdbExportOptions::default());
        let masks: Vec<_> = (unsided.layers.iter())
            .filter(|l| l.name == "F.Mask")
            .collect();
        assert_eq!(masks.len(), 1);

        // A declared net tie makes one test net; the CAD nets stay apart.
        let tied = xml.replace(
            r#"<LayerFeature layerRef="In1.Cu">"#,
            r#"<LayerFeature layerRef="F.Cu"><Set><NetShort>
              <NetRef name="A B"/><NetRef name="A_B"/>
              <Location x="5" y="5"/><LayerRef name="F.Cu"/>
            </NetShort></Set></LayerFeature>
        <LayerFeature layerRef="In1.Cu">"#,
        );
        let tied = parse_and_build(&tied, "tied", &OdbExportOptions::default());
        let dir = tempfile::tempdir().unwrap();
        tied.write(dir.path()).unwrap();
        let read = |p: &str| std::fs::read_to_string(dir.path().join(p)).unwrap();
        let nl = read("steps/pcb/netlists/cadnet/netlist");
        assert!(nl.contains("A_B\n") && !nl.contains("A_B_2\n"), "{nl}");
        let eda = read("steps/pcb/eda/data");
        assert!(eda.contains("NET A_B\n") && eda.contains("NET A_B_2\n"));

        // A backdrill from the bottom, short of In1.Cu, gets a row of its own
        // and leaves V1 probed from the top. A via whose drill reaches into a
        // pad's copper is via-in-pad even when its center is outside it.
        let drilled = xml
            .replace(
                r#"<Spec name="SPEC_LASER">"#,
                r#"<Spec name="BD"><Backdrill type="START_LAYER"><Property layerOrGroupRef="B.Cu"/></Backdrill><Backdrill type="MUST_NOT_CUT_LAYER"><Property layerOrGroupRef="In1.Cu"/></Backdrill><Backdrill type="MAX_STUB_LENGTH"><Property value="0.2" unit="MM"/></Backdrill></Spec>
      <Spec name="SPEC_LASER">"#,
            )
            .replace(
                r#"<Set net="A B" padUsage="VIA"><Hole name="V1""#,
                r#"<Set><Hole name="V_IN" type="CIRCLE" diameter="0.2" platingStatus="VIA" plusTol="0" minusTol="0" x="5.55" y="5"/></Set>
          <Set><Hole name="V_OUT" type="CIRCLE" diameter="0.2" platingStatus="VIA" plusTol="0" minusTol="0" x="5.65" y="5"/></Set>
          <Set net="A B" padUsage="VIA"><SpecRef id="BD"/><Hole name="V1""#,
            );
        let drilled = parse_and_build(&drilled, "drilled", &OdbExportOptions::default());
        let dir = tempfile::tempdir().unwrap();
        let report = drilled.write(dir.path()).unwrap();
        assert_eq!(
            report.errors() + report.warnings(),
            0,
            "{:?}",
            report.diagnostics
        );
        let read = |p: &str| std::fs::read_to_string(dir.path().join(p)).unwrap();
        assert!(read("matrix/matrix").contains(
            "TYPE=DRILL\nNAME=BACKDRILL_L4_L3\nPOLARITY=POSITIVE\nADD_TYPE=BACKDRILL\nSTART_NAME=IN2.CU\nEND_NAME=B.CU\n"
        ));
        assert_eq!(
            read("steps/pcb/layers/backdrill_l4_l3/attrlist"),
            "UNITS=MM\n.backdrill_penetrate_stop_layer=IN1.CU\n.drill_layer_direction=bottom2top\n"
        );
        let backdrill = read("steps/pcb/layers/backdrill_l4_l3/features");
        assert!(backdrill.contains("@1 .backdrill_max_stub_drill\n"));
        assert!(
            backdrill.contains("P 12 5 0 P 0 0 ;0=1,1=200\n"),
            "{backdrill}"
        );
        let nl = read("steps/pcb/netlists/cadnet/netlist");
        assert!(nl.contains("0.15 12 5 T m c staggered 0 0 0 v\n"), "{nl}");
        let thru = read("steps/pcb/layers/drill_pth/features");
        let vip = (thru.lines())
            .find_map(|l| l.strip_suffix(" .via_in_pad")?.strip_prefix('@'))
            .unwrap();
        let has_vip = |at: &str| {
            let line = thru.lines().find(|l| l.starts_with(at)).unwrap();
            line.split_once(';').unwrap().1.split(',').any(|a| a == vip)
        };
        assert!(has_vip("P 5.55 5 ") && !has_vip("P 5.65 5 ") && !has_vip("P 12 5 "));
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
    /// raw `ipc2581::Ipc2581` AST and assert 1-to-1 agreement with the
    /// exported ODB++ `eda/data` and `netlists/cadnet/netlist`.
    fn assert_connectivity_matches_ipc2581(xml: &str, name: &str) {
        let ipc = Ipc2581::parse(xml).unwrap();
        let resolution = Resolution::default();
        let imported = pcb_ir::import::ipc2581::import_design(&ipc, resolution).unwrap();
        let model =
            build_odb_model(&imported, name, &OdbExportOptions::default(), resolution).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let report = model.write(dir.path()).unwrap();
        assert_eq!(
            (report.errors(), report.warnings()),
            (0, 0),
            "{name}: {report:?}"
        );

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
            .map(|l| (l.name, (l.layer_function, l.span)))
            .collect();
        let is_cu = |f: LayerFunction| {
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
            .filter(|sym| layer_meta.get(sym).is_some_and(|(f, _)| is_cu(*f)))
            .collect();
        let top_cu = copper_order.first().copied();
        let bot_cu = (copper_order.len() > 1).then(|| *copper_order.last().unwrap());
        let via_padstacks: HashSet<_> = step
            .padstack_defs
            .iter()
            .filter(|ps| {
                ps.hole_def
                    .as_ref()
                    .is_some_and(|h| h.plating_status == PlatingStatus::Via)
            })
            .map(|ps| ps.name)
            .collect();

        #[derive(Debug)]
        struct Ep {
            net: String,
            x: f64,
            y: f64,
            side: char,
            is_via: bool,
        }
        let mut raw_nets = BTreeSet::<String>::new();
        let mut ipc_holes = Vec::<Ep>::new();
        let mut ipc_pads = Vec::<Ep>::new();

        for lf in &step.layer_features {
            let Some(&(func, span)) = layer_meta.get(&lf.layer_ref) else {
                continue;
            };
            let cu = is_cu(func);
            let drill = matches!(func, LayerFunction::Drill | LayerFunction::Rout);
            if !cu && !drill {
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
                    .unwrap_or_else(|| "$NONE$".into());
                let items = set.features.slice(&lf.features);
                if drill {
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
                        let (plating, xy) = match item {
                            SetFeature::Hole(h) => (h.plating_status, (h.x * scale, h.y * scale)),
                            SetFeature::Slot(sl) => {
                                let xy = match &sl.shape {
                                    SlotShape::Outline(poly) => {
                                        let pts = std::iter::once(poly.begin()).chain(
                                            poly.steps().map(|st| match st {
                                                ipc2581::types::PolyStep::Segment(s) => s.point,
                                                ipc2581::types::PolyStep::Curve(c) => c.point,
                                            }),
                                        );
                                        let (mut x0, mut x1, mut y0, mut y1) = (
                                            f64::INFINITY,
                                            f64::NEG_INFINITY,
                                            f64::INFINITY,
                                            f64::NEG_INFINITY,
                                        );
                                        for p in pts {
                                            x0 = x0.min(p.x * scale);
                                            x1 = x1.max(p.x * scale);
                                            y0 = y0.min(p.y * scale);
                                            y1 = y1.max(p.y * scale);
                                        }
                                        (0.5 * (x0 + x1), 0.5 * (y0 + y1))
                                    }
                                    SlotShape::Primitive(_) => (sl.x * scale, sl.y * scale),
                                };
                                (sl.plating_status, xy)
                            }
                            _ => continue,
                        };
                        if !matches!(plating, PlatingStatus::Plated | PlatingStatus::Via) {
                            continue;
                        }
                        if let Some(n) = &raw_net {
                            raw_nets.insert(n.clone());
                        }
                        if let Some(side) = side {
                            ipc_holes.push(Ep {
                                net: legal.clone(),
                                x: xy.0,
                                y: xy.1,
                                side,
                                is_via: matches!(item, SetFeature::Hole(_))
                                    && plating == PlatingStatus::Via,
                            });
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
                        let xy = match item {
                            SetFeature::Pad(p)
                                if !p
                                    .padstack_def_ref
                                    .is_some_and(|r| via_padstacks.contains(&r)) =>
                            {
                                p.x.zip(p.y).map(|(x, y)| (x * scale, y * scale))
                            }
                            SetFeature::Fiducial(f) => {
                                Some((f.location.x * scale, f.location.y * scale))
                            }
                            _ => None,
                        };
                        if let Some((x, y)) = xy {
                            ipc_pads.push(Ep {
                                net: legal.clone(),
                                x,
                                y,
                                side,
                                is_via: false,
                            });
                        }
                    }
                }
            }
        }

        let mut expected_eps = Vec::new();
        for h in &ipc_holes {
            expected_eps.push(Ep {
                net: h.net.clone(),
                ..*h
            });
        }
        for pad in ipc_pads {
            if !ipc_holes
                .iter()
                .any(|h| !h.is_via && (h.x - pad.x).hypot(h.y - pad.y) <= 0.05)
            {
                expected_eps.push(pad);
            }
        }

        let nl_text =
            std::fs::read_to_string(dir.path().join("steps/pcb/netlists/cadnet/netlist")).unwrap();
        let eda_text = std::fs::read_to_string(dir.path().join("steps/pcb/eda/data")).unwrap();

        let mut nl_nets = BTreeMap::<usize, String>::new();
        let mut nl_points = Vec::<(String, f64, f64, char, bool)>::new();
        for line in nl_text.lines().map(str::trim) {
            if line.is_empty()
                || line.starts_with('#')
                || line.starts_with("UNITS=")
                || line.starts_with("H ")
            {
                continue;
            }
            if let Some(rest) = line.strip_prefix('$') {
                let mut parts = rest.split_whitespace();
                nl_nets.insert(
                    parts.next().unwrap().parse().unwrap(),
                    parts.next().unwrap().to_string(),
                );
            } else {
                let p: Vec<_> = line.split_whitespace().collect();
                nl_points.push((
                    nl_nets[&p[0].parse().unwrap()].clone(),
                    p[2].parse().unwrap(),
                    p[3].parse().unwrap(),
                    p[4].chars().next().unwrap(),
                    p[5..].contains(&"v"),
                ));
            }
        }

        let eda_named: BTreeSet<_> = eda_text
            .lines()
            .filter_map(|l| l.strip_prefix("NET "))
            .filter(|&n| n != "$NONE$")
            .map(str::to_string)
            .collect();
        let nl_named: BTreeSet<_> = nl_nets
            .values()
            .filter(|n| n.as_str() != "$NONE$")
            .cloned()
            .collect();
        let ipc_named: BTreeSet<_> = raw_nets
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
                .filter(|(i, (n, _, _, s, v))| {
                    !matched[*i] && *n == ep.net && *s == ep.side && *v == ep.is_via
                })
                .min_by(|(_, (_, x1, y1, _, _)), (_, (_, x2, y2, _, _))| {
                    (x1 - ep.x)
                        .hypot(y1 - ep.y)
                        .total_cmp(&(x2 - ep.x).hypot(y2 - ep.y))
                })
                .filter(|(_, (_, x, y, _, _))| (x - ep.x).hypot(y - ep.y) <= 0.05)
                .map(|(i, _)| i)
                .unwrap_or_else(|| {
                    panic!("{name}: IPC endpoint {ep:?} missing from ODB++ netlist")
                });
            matched[idx] = true;
        }
        assert!(
            matched.iter().all(|&m| m),
            "{name}: extra ODB++ netlist points"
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
    fn multi_step_panel_preserves_hierarchy_stackup_nets_and_profiles() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="USERDEF" level="1"/>
    <StepRef name="fab_panel"/>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="r1"><Circle diameter="1.0"/></EntryStandard>
      <EntryStandard id="rect1"><RectCenter width="3.0" height="1.2"/></EntryStandard>
    </DictionaryStandard>
    <DictionaryLineDesc units="MILLIMETER">
      <EntryLineDesc id="l03"><LineDesc lineEnd="ROUND" lineWidth="0.3"/></EntryLineDesc>
    </DictionaryLineDesc>
  </Content>
  <Ecad name="panel_test">
    <CadHeader units="MILLIMETER">
      <Spec name="SPEC_CORE">
        <General type="MATERIAL"><Property text="FR4"/></General>
        <Dielectric type="DIELECTRIC_CONSTANT"><Property value="4.5"/></Dielectric>
      </Spec>
      <Spec name="SPEC_FINISH"><SurfaceFinish type="ENIG-G"/></Spec>
    </CadHeader>
    <CadData>
      <Layer name="F.Cu" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="CORE_1" layerFunction="DIELCORE" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="In1.Cu" layerFunction="PLANE" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="In2.Cu" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="B.Cu" layerFunction="SIGNAL" side="BOTTOM" polarity="POSITIVE"/>
      <Layer name="FINISH" layerFunction="COATINGCOND" side="BOTH" polarity="POSITIVE"/>
      <Layer name="Drill_Thru" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="F.Cu" toLayer="B.Cu"/></Layer>
      <Layer name="Drill_Blind" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="F.Cu" toLayer="In1.Cu"/></Layer>
      <Layer name="Drill_Buried" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="In1.Cu" toLayer="In2.Cu"/></Layer>
      <Layer name="Breakout_Drill" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="F.Cu" toLayer="B.Cu"/></Layer>
      <Layer name="V_Cut_Layer" layerFunction="V_CUT" side="NONE" polarity="POSITIVE"/>
      <Layer name="Score_Layer" layerFunction="SCORE" side="NONE" polarity="POSITIVE"/>
      <Stackup name="stack" overallThickness="1.6" tolPlus="0.16" tolMinus="0.16">
        <StackupGroup name="main" thickness="1.6" tolPlus="0.16" tolMinus="0.16">
          <StackupLayer layerOrGroupRef="FINISH" thickness="0" tolPlus="0" tolMinus="0" sequence="1"><SpecRef id="SPEC_FINISH"/></StackupLayer>
          <StackupLayer layerOrGroupRef="F.Cu" thickness="0.035" tolPlus="0" tolMinus="0" sequence="2"/>
          <StackupLayer layerOrGroupRef="CORE_1" thickness="1.0" tolPlus="0" tolMinus="0" sequence="3"><SpecRef id="SPEC_CORE"/></StackupLayer>
          <StackupLayer layerOrGroupRef="In1.Cu" thickness="0.035" tolPlus="0" tolMinus="0" sequence="4"/>
          <StackupLayer layerOrGroupRef="In2.Cu" thickness="0.035" tolPlus="0" tolMinus="0" sequence="5"/>
          <StackupLayer layerOrGroupRef="B.Cu" thickness="0.035" tolPlus="0" tolMinus="0" sequence="6"/>
        </StackupGroup>
      </Stackup>
      <Step name="unit_board">
        <Datum x="5.0" y="3.0"/>
        <Profile><Polygon>
          <PolyBegin x="2.0" y="1.0"/><PolyStepSegment x="16.0" y="1.0"/><PolyStepSegment x="16.0" y="11.0"/><PolyStepSegment x="2.0" y="11.0"/><PolyStepSegment x="2.0" y="1.0"/>
        </Polygon></Profile>
        <LayerFeature layerRef="F.Cu">
          <Set net="VCC" polarity="POSITIVE">
            <Pad padUsage="TOEPRINT"><Xform rotation="25" mirror="false"/><Location x="8.0" y="6.0"/><StandardPrimitiveRef id="rect1"/></Pad>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="Drill_Thru">
          <Set net="VCC">
            <Hole name="h1" diameter="1.0" platingStatus="PLATED" plusTol="0.05" minusTol="0.05" x="4.0" y="3.0"/>
            <SlotCavity name="s1" platingStatus="PLATED" plusTol="0.05" minusTol="0.05">
              <Location x="12.0" y="8.0"/><Xform rotation="20.0"/><Oval width="2.2" height="0.6"/>
            </SlotCavity>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="Drill_Blind"><Set net="VCC"><Hole name="bv1" diameter="0.4" platingStatus="VIA" plusTol="0.05" minusTol="0.05" x="6.5" y="7.5"/></Set></LayerFeature>
        <LayerFeature layerRef="Drill_Buried"><Set net="VCC"><Hole name="bur1" diameter="0.5" platingStatus="VIA" plusTol="0.05" minusTol="0.05" x="8.5" y="3.5"/></Set></LayerFeature>
      </Step>
      <Step name="sub_array">
        <Datum x="2.0" y="4.0"/>
        <Profile>
          <Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="95" y="0"/><PolyStepSegment x="95" y="55"/><PolyStepSegment x="0" y="55"/><PolyStepSegment x="0" y="0"/></Polygon>
          <Cutout><PolyBegin x="44" y="42"/><PolyStepSegment x="52" y="42"/><PolyStepSegment x="52" y="48"/><PolyStepSegment x="44" y="48"/><PolyStepSegment x="44" y="42"/></Cutout>
        </Profile>
        <StepRepeat stepRef="unit_board" x="12.0" y="10.0" nx="2" ny="2" dx="22.0" dy="18.0" angle="30.0" mirror="false"/>
        <StepRepeat stepRef="unit_board" x="68.0" y="24.0" nx="2" ny="1" dx="20.0" dy="0.0" angle="135.0" mirror="true"/>
        <LayerFeature layerRef="Breakout_Drill"><Set><Hole name="mb1" diameter="0.8" platingStatus="NONPLATED" plusTol="0.05" minusTol="0.05" x="45.0" y="5.0"/></Set></LayerFeature>
        <LayerFeature layerRef="V_Cut_Layer"><Set polarity="POSITIVE"><Features><Line startX="0" startY="26" endX="95" endY="26"><LineDescRef id="l03"/></Line></Features></Set></LayerFeature>
        <LayerFeature layerRef="Score_Layer"><Set polarity="POSITIVE"><Features><Line startX="56" startY="0" endX="56" endY="55"><LineDescRef id="l03"/></Line></Features></Set></LayerFeature>
      </Step>
      <Step name="fab_panel">
        <Profile>
          <Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="180" y="0"/><PolyStepSegment x="180" y="130"/><PolyStepSegment x="0" y="130"/><PolyStepSegment x="0" y="0"/></Polygon>
          <Cutout><PolyBegin x="5" y="5"/><PolyStepSegment x="12" y="5"/><PolyStepSegment x="12" y="12"/><PolyStepSegment x="5" y="12"/><PolyStepSegment x="5" y="5"/></Cutout>
        </Profile>
        <StepRepeat stepRef="sub_array" x="15.0" y="15.0" nx="1" ny="1" dx="0.0" dy="0.0" angle="0.0" mirror="false"/>
        <StepRepeat stepRef="sub_array" x="170.0" y="20.0" nx="1" ny="1" dx="0.0" dy="0.0" angle="90.0" mirror="true"/>
        <LayerFeature layerRef="F.Cu"><Set polarity="POSITIVE"><Pad padUsage="GLOBAL_FIDUCIAL"><Location x="175" y="125"/><StandardPrimitiveRef id="r1"/></Pad></Set></LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#;

        // Move two copies of the rotated VCC land into contact inside the
        // sub-array. Their common step and net name do not authorize a short.
        let shorted = xml.replace("dx=\"22.0\"", "dx=\"0.3\"");
        let resolution = Resolution::default();
        let design =
            import_design_for_odb(Ipc2581::parse(&shorted).unwrap(), false, resolution).unwrap();
        let error = build_odb_model(&design, "shorted", &OdbExportOptions::default(), resolution)
            .expect_err("contact across repeats")
            .to_string();
        assert!(
            error.contains("cross-instance copper contact on F.Cu"),
            "{error}"
        );
        assert_eq!(error.matches("net VCC").count(), 2, "{error}");

        let model = parse_and_build(xml, "panel_test", &OdbExportOptions::default());
        let dir = tempfile::tempdir().unwrap();
        let report = model.write(dir.path()).unwrap();
        assert_eq!(
            (report.errors(), report.warnings()),
            (0, 0),
            "{:?}",
            report.diagnostics
        );

        let step_names: Vec<&str> = model.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(step_names, ["unit_board", "sub_array", "fab_panel"]);

        let read = |p: &str| std::fs::read_to_string(dir.path().join(p)).unwrap();
        assert!(read("steps/unit_board/stephdr").contains("X_DATUM=5\nY_DATUM=3\n"));
        // The slot's ±0.05 mm reaches its tool in microns.
        assert!(
            read("steps/unit_board/layers/drill_pth/tools")
                .contains("MIN_TOL=50\nMAX_TOL=50\nBIT=\nFINISH_SIZE=600\n")
        );
        let sub_hdr = read("steps/sub_array/stephdr");
        assert!(sub_hdr.contains("X_DATUM=2\nY_DATUM=4\n"));
        assert!(sub_hdr.contains("NX=2\nNY=2\nANGLE=330\nFLIP=NO\nMIRROR=NO\n"));
        assert!(sub_hdr.contains("NX=2\nNY=1\nANGLE=225\nFLIP=NO\nMIRROR=YES\n"));
        assert!(read("steps/fab_panel/stephdr").contains("ANGLE=270\nFLIP=NO\nMIRROR=YES\n"));

        // Stackup, layer attrs, thickness attrs, and metadata apply to panels too.
        let matrix = read("matrix/matrix");
        assert!(matrix.contains("TYPE=DIELECTRIC\nNAME=CORE_1\nPOLARITY=POSITIVE\nDIELECTRIC_TYPE=CORE\nDIELECTRIC_NAME=FR4\n"));
        assert!(matrix.contains("TYPE=POWER_GROUND\nNAME=IN1.CU\n"));
        assert!(read("misc/attrlist").contains(".board_thickness=1600\n"));
        assert!(read("steps/fab_panel/attrlist").contains(".board_thickness=1600\n"));
        let metadata = read("misc/metadata.xml");
        assert!(metadata.contains(r#"name="layer_count" display="Layer Count" value="4""#));
        assert!(
            metadata.contains(
                r#"name="surface_finish_pads" display="Surface Finish Pads" value="ENIG""#
            )
        );
        assert!(metadata.contains(r#"name="plated_slots" display="Plated Slots" value="yes""#));

        // Board step carries eda/data + cadnet/netlist; panel steps omit them.
        assert!(read("steps/unit_board/eda/data").contains("NET VCC\n"));
        assert!(read("steps/unit_board/netlists/cadnet/netlist").contains("VCC\n"));
        assert!(!dir.path().join("steps/sub_array/eda/data").exists());
        assert!(!dir.path().join("steps/fab_panel/eda/data").exists());
        assert!(
            !dir.path()
                .join("steps/fab_panel/netlists/cadnet/netlist")
                .exists()
        );

        // Drill spans, V-cut/score rout layers, native assembly_panel_outlines, root profile hole.
        let find_layer = |name: &str| model.layers.iter().find(|l| l.name == name).unwrap();
        assert_eq!(
            find_layer("drill_pth").span,
            Some(("F.Cu".into(), "B.Cu".into()))
        );
        assert_eq!(
            find_layer("drill_pth_l1_l2").span,
            Some(("F.Cu".into(), "In1.Cu".into()))
        );
        assert_eq!(
            find_layer("drill_pth_l2_l3").span,
            Some(("In1.Cu".into(), "In2.Cu".into()))
        );
        assert_eq!(
            find_layer("drill_npth").span,
            Some(("F.Cu".into(), "B.Cu".into()))
        );
        for rout in ["V_Cut_Layer", "Score_Layer"] {
            assert_eq!(find_layer(rout).kind, LayerType::Rout);
            let feats = read(&format!(
                "steps/sub_array/layers/{}/features",
                rout.to_ascii_lowercase()
            ));
            assert!(
                feats.contains("@0 .vcut\n")
                    && feats
                        .lines()
                        .any(|l| l.starts_with("L ") && l.ends_with(";0"))
            );
        }
        assert!(
            read("steps/sub_array/layers/assembly_panel_outlines/features")
                .lines()
                .any(|l| l.starts_with("L "))
        );
        assert!(
            !read("steps/fab_panel/layers/assembly_panel_outlines/features")
                .lines()
                .any(|l| l.starts_with("L "))
        );
        let root_profile = read("steps/fab_panel/profile");
        assert!(
            root_profile
                .lines()
                .any(|l| l.starts_with("OB ") && l.ends_with(" I"))
        );
        assert!(
            root_profile
                .lines()
                .any(|l| l.starts_with("OB ") && l.ends_with(" H"))
        );

        // Board scope exports only the single canonical board step.
        let board_only = parse_and_build(
            xml,
            "board_only",
            &OdbExportOptions {
                scope: ArtworkScope::Board,
                include_auxiliary_layers: false,
            },
        );
        assert_eq!(board_only.steps.len(), 1);
        assert_eq!(board_only.steps[0].name, "pcb");
        assert!(board_only.steps[0].repeats.is_empty());
        assert!(board_only.layers.iter().all(|l| l.kind != LayerType::Rout));

        // A profile-less panel keeps auxiliary bounds in its fallback outline even when auxiliary layers are omitted.
        let no_profile = xml
            .replace(
                r#"<Layer name="Score_Layer" layerFunction="SCORE" side="NONE" polarity="POSITIVE"/>"#,
                r#"<Layer name="Score_Layer" layerFunction="SCORE" side="NONE" polarity="POSITIVE"/><Layer name="Fab_Dwg" layerFunction="DOCUMENT" side="TOP" polarity="POSITIVE"/>"#,
            )
            .replace(
                "        <Profile>\n          <Polygon><PolyBegin x=\"0\" y=\"0\"/><PolyStepSegment x=\"180\" y=\"0\"/><PolyStepSegment x=\"180\" y=\"130\"/><PolyStepSegment x=\"0\" y=\"130\"/><PolyStepSegment x=\"0\" y=\"0\"/></Polygon>\n          <Cutout><PolyBegin x=\"5\" y=\"5\"/><PolyStepSegment x=\"12\" y=\"5\"/><PolyStepSegment x=\"12\" y=\"12\"/><PolyStepSegment x=\"5\" y=\"12\"/><PolyStepSegment x=\"5\" y=\"5\"/></Cutout>\n        </Profile>\n",
                "        <LayerFeature layerRef=\"Fab_Dwg\"><Set polarity=\"POSITIVE\"><Features><Line startX=\"0\" startY=\"0\" endX=\"250\" endY=\"150\"><LineDescRef id=\"l03\"/></Line></Features></Set></LayerFeature>\n",
            );
        let default_no_prof = parse_and_build(&no_profile, "p", &OdbExportOptions::default());
        let aux_no_prof = parse_and_build(
            &no_profile,
            "p",
            &OdbExportOptions {
                include_auxiliary_layers: true,
                ..OdbExportOptions::default()
            },
        );
        assert_eq!(
            default_no_prof.steps.last().unwrap().profile,
            aux_no_prof.steps.last().unwrap().profile
        );
        assert!(default_no_prof.layers.iter().all(|l| l.name != "Fab_Dwg"));
        assert!(
            default_no_prof.steps.last().unwrap().profile[0]
                .0
                .iter()
                .any(|p| p.x > 249.0)
        );

        // A profile-less root still loses the material its children route out.
        let inside = no_profile.replace(r#"x="170.0" y="20.0""#, r#"x="100.0" y="20.0""#);
        let inside = parse_and_build(&inside, "p", &OdbExportOptions::default());
        let root = &inside.steps.last().unwrap().profile;
        assert_eq!(root.iter().filter(|(_, hole)| *hole).count(), 2);

        let export = |xml: &str, path: &str| {
            let model = parse_and_build(xml, "p", &OdbExportOptions::default());
            let dir = tempfile::tempdir().unwrap();
            model.write(dir.path()).unwrap();
            std::fs::read_to_string(dir.path().join(path)).unwrap()
        };
        let netlist = "steps/unit_board/netlists/cadnet/netlist";
        assert!(export(xml, netlist).contains(" 8 6 T "));
        // No netlist point on a pad a later clear erases, or in an unplated slot.
        let erased = xml
            .replace(
                r#"<EntryStandard id="r1">"#,
                r#"<EntryStandard id="r4"><Circle diameter="4.0"/></EntryStandard><EntryStandard id="r1">"#,
            )
            .replace(
                "</Set>\n        </LayerFeature>\n        <LayerFeature layerRef=\"Drill_Thru\">",
                "</Set><Set polarity=\"NEGATIVE\"><Pad><Location x=\"8\" y=\"6\"/><StandardPrimitiveRef id=\"r4\"/></Pad></Set>\n        </LayerFeature>\n        <LayerFeature layerRef=\"Drill_Thru\">",
            );
        assert!(!export(&erased, netlist).contains(" 8 6 T "));
        // A set's void erases only its own set's pads.
        let voided = erased
            .replace(
                r#"<EntryStandard id="r4"><Circle diameter="4.0"/>"#,
                r#"<EntryStandard id="r4"><Circle diameter="4.0"><FillDesc fillProperty="VOID"/></Circle>"#,
            )
            .replace(r#"<Set polarity="NEGATIVE">"#, "<Set>");
        assert!(export(&voided, netlist).contains(" 8 6 T "));
        let slot = xml.replace(
            r#"name="s1" platingStatus="PLATED""#,
            r#"name="s1" platingStatus="NONPLATED""#,
        );
        let slot = slot.replace(r#"x="12.0" y="8.0"/><Xform"#, r#"x="8.0" y="6.0"/><Xform"#);
        assert!(!export(&slot, netlist).contains(" 8 6 T "));
        // A lone unplated slot removes copper and never adds any.
        let lone = slot.replace(
            "            <SlotCavity",
            "          </Set><Set>\n            <SlotCavity",
        );
        let inner = export(&lone, "steps/unit_board/layers/in1.cu/features");
        assert!(!inner.contains("\nS "), "{inner}");
        // One mask layer on side ALL covers both faces.
        let all_mask = xml.replacen(
            r#"<Layer name="F.Cu""#,
            r#"<Layer name="Mask" layerFunction="SOLDERMASK" side="ALL" polarity="POSITIVE"/><Layer name="F.Cu""#,
            1,
        );
        // Same-size holes share a tool, with the tightest tolerance per side.
        let mixed = xml.replace(
            r#"x="4.0" y="3.0"/>"#,
            r#"x="4.0" y="3.0"/><Hole name="h2" diameter="1.0" platingStatus="PLATED" plusTol="0.1" minusTol="0.02" x="10.0" y="3.0"/>"#,
        );
        let tools = export(&mixed, "steps/unit_board/layers/drill_pth/tools");
        assert_eq!(tools.matches("FINISH_SIZE=1000\n").count(), 1, "{tools}");
        assert!(
            tools.contains("MIN_TOL=20\nMAX_TOL=50\nBIT=\nFINISH_SIZE=1000\n"),
            "{tools}"
        );
        let meta = export(&all_mask, "misc/metadata.xml");
        assert!(
            meta.contains(r#"name="soldermask_sides" display="Soldermask Sides" value="Both""#),
            "{meta}"
        );
    }
}
