use anyhow::{Context, Result};
use ipc2581::types::LayerFunction;
use pcb_ir::dialects::ipc::ArtworkScope;
use pcb_ir::dialects::ipc::{Design, LayerId};
use pcb_ir::dialects::nc;

use crate::accessors::castellations::EdgeHoles;
use crate::manufacturing::ManufacturingFile;
use crate::xnc::{XncAttribute, XncBuilder, write_xnc};

pub(crate) fn build_xnc_drill_files_from_design(
    imported: &Design,
    view: ArtworkScope,
) -> Result<Vec<ManufacturingFile>> {
    let nc = nc_from_design(imported, view)?;
    let edges = crate::accessors::castellations::EdgeHoles::of(imported, view)?;
    xnc_files_from_nc(imported, &nc, &imported.copper_stack(), &edges)
}

/// Every hole and slot of the design's drill and rout layers.
pub(crate) fn nc_from_design(imported: &Design, view: ArtworkScope) -> Result<nc::Document> {
    let mut nc = nc::Document::new();

    for (layer_index, layer) in imported.layer_definitions.iter().enumerate() {
        if !matches!(
            layer.layer_function,
            LayerFunction::Drill | LayerFunction::Rout
        ) {
            continue;
        }
        let layer_name = imported.resolve(layer.name);
        let doc = imported
            .materialize_layer(LayerId(layer_index as u32), view)
            .with_context(|| {
                format!("failed to extract IPC-2581 drill/rout layer '{layer_name}'")
            })?;
        pcb_ir::dialects::ipc::lower_to_nc(&doc, &mut nc).map_err(anyhow::Error::msg)?;
    }
    Ok(nc)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct XncGroupKey {
    plating: nc::Plating,
    span: XncSpanKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum XncSpanKey {
    ThroughBoard,
    FromTo { from: usize, to: usize },
}

fn xnc_files_from_nc(
    imported: &Design,
    nc: &nc::Document,
    copper_layers: &[ipc2581::Symbol],
    edges: &EdgeHoles,
) -> Result<Vec<ManufacturingFile>> {
    let mut groups = std::collections::BTreeMap::<XncGroupKey, XncBuilder>::new();
    for object in &nc.objects {
        let key = XncGroupKey {
            plating: object.plating,
            span: xnc_span_key(copper_layers, &object.span),
        };
        let file_function = xnc_file_function(&key, copper_layers);
        // A plated hole a board's edge cuts through is a castellation.
        let castellated = match object.geometry {
            nc::Geometry::Drill { at, diameter } => {
                object.plating == nc::Plating::Plated
                    && object.function == nc::Function::Component
                    && edges.cuts(at, diameter)
            }
            nc::Geometry::Slot { .. } => false,
        };
        let tool_attributes = xnc_tool_attributes(object, key.span, castellated);
        let builder = groups
            .entry(key)
            .or_insert_with(|| XncBuilder::new(vec![file_function]));
        let object_attributes = xnc_object_attributes(imported, object);
        match &object.geometry {
            nc::Geometry::Drill { at, diameter } => {
                builder.add_drill(*diameter, *at, tool_attributes, object_attributes)?;
            }
            nc::Geometry::Slot {
                start,
                end,
                diameter,
            } => {
                builder.add_slot(*diameter, *start, *end, tool_attributes, object_attributes)?;
            }
        }
    }

    groups
        .into_iter()
        .filter_map(|(key, builder)| {
            let document = builder.finish();
            (!document.is_empty()).then_some((key, document))
        })
        .map(|(key, document)| {
            Ok(ManufacturingFile {
                filename: xnc_filename(&key),
                contents: write_xnc(&document)?,
            })
        })
        .collect()
}

fn xnc_file_function(key: &XncGroupKey, copper_layers: &[ipc2581::Symbol]) -> XncAttribute {
    let (plating, suffix) = match key.plating {
        nc::Plating::Plated => ("Plated", xnc_span_suffix(copper_layers, key.span)),
        nc::Plating::NonPlated => ("NonPlated", "NPTH".to_string()),
    };
    let (from, to) = key.span.layer_numbers(copper_layers.len().max(1));
    XncAttribute::file(
        "FileFunction",
        [
            plating.to_string(),
            from.to_string(),
            to.to_string(),
            suffix,
        ],
    )
}

fn xnc_tool_attributes(
    object: &nc::Object,
    span: XncSpanKey,
    castellated: bool,
) -> Vec<XncAttribute> {
    let plating = match (object.plating, span) {
        (nc::Plating::Plated, XncSpanKey::ThroughBoard) => ["Plated", "PTH"],
        // KiCad uses Buried for both blind and buried tools; FileFunction
        // carries the exact span and distinguishes Blind from Buried.
        (nc::Plating::Plated, XncSpanKey::FromTo { .. }) => ["Plated", "Buried"],
        (nc::Plating::NonPlated, _) => ["NonPlated", "NPTH"],
    };
    let function: &[&str] = match object.function {
        _ if castellated => &["CastellatedDrill"],
        nc::Function::Via => &["ViaDrill"],
        nc::Function::Component => &["ComponentDrill"],
        nc::Function::Breakout => &["MechanicalDrill", "Breakout"],
    };
    vec![XncAttribute::tool(
        "AperFunction",
        plating.iter().chain(function).copied(),
    )]
}

fn xnc_object_attributes(imported: &Design, object: &nc::Object) -> Vec<XncAttribute> {
    let mut attributes = Vec::new();
    if let Some(net) = object.net {
        attributes.push(XncAttribute::object("N", [imported.resolve(net)]));
    }
    if let Some(component) = object.component {
        attributes.push(XncAttribute::object("C", [imported.resolve(component)]));
        if let Some(pin) = object.pin {
            attributes.push(XncAttribute::object(
                "P",
                [imported.resolve(component), imported.resolve(pin)],
            ));
        }
    }
    attributes
}

pub(crate) fn xnc_span_key(copper_layers: &[ipc2581::Symbol], span: &nc::DrillSpan) -> XncSpanKey {
    match span {
        nc::DrillSpan::FromTo { from, to } => {
            let Some(from) = from.and_then(|layer| copper_layer_index(copper_layers, layer)) else {
                return XncSpanKey::ThroughBoard;
            };
            let Some(to) = to.and_then(|layer| copper_layer_index(copper_layers, layer)) else {
                return XncSpanKey::ThroughBoard;
            };
            let (from, to) = (from.min(to), from.max(to));
            if from == 1 && to == copper_layers.len().max(1) {
                XncSpanKey::ThroughBoard
            } else {
                XncSpanKey::FromTo { from, to }
            }
        }
        nc::DrillSpan::ThroughBoard => XncSpanKey::ThroughBoard,
    }
}

fn xnc_span_suffix(copper_layers: &[ipc2581::Symbol], span: XncSpanKey) -> String {
    match span {
        XncSpanKey::ThroughBoard => "PTH".to_string(),
        XncSpanKey::FromTo { from, to } if from == to => "PTH".to_string(),
        XncSpanKey::FromTo { from, to } => {
            let last = copper_layers.len().max(1);
            if from == 1 || to == 1 || from == last || to == last {
                "Blind".to_string()
            } else {
                "Buried".to_string()
            }
        }
    }
}

impl XncSpanKey {
    pub(crate) fn layer_numbers(self, total_copper_layers: usize) -> (usize, usize) {
        match self {
            XncSpanKey::ThroughBoard => (1, total_copper_layers),
            XncSpanKey::FromTo { from, to } => (from, to),
        }
    }
}

fn copper_layer_index(copper_layers: &[ipc2581::Symbol], layer: ipc2581::Symbol) -> Option<usize> {
    copper_layers
        .iter()
        .position(|candidate| *candidate == layer)
        .map(|index| index + 1)
}

fn xnc_filename(key: &XncGroupKey) -> String {
    let base = match key.plating {
        nc::Plating::Plated => "PTH",
        nc::Plating::NonPlated => "NPTH",
    };
    if matches!(key.span, XncSpanKey::ThroughBoard) {
        return format!("{base}.drl");
    }
    let (from, to) = key.span.layer_numbers(1);
    format!("{base}_L{from}_L{to}.drl")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Layers are numbered down the stack: the file declares both outer
    /// layers before the inner ones, as KiCad's exporter does.
    #[test]
    fn drill_tools_follow_normalized_layer_spans() {
        for (from, to, filename, file_function, tool_function) in [
            ("TOP", "BOTTOM", "PTH.drl", "Plated,1,4,PTH", "PTH"),
            (
                "TOP",
                "INNER1",
                "PTH_L1_L2.drl",
                "Plated,1,2,Blind",
                "Buried",
            ),
            (
                "INNER1",
                "INNER2",
                "PTH_L2_L3.drl",
                "Plated,2,3,Buried",
                "Buried",
            ),
            (
                "BOTTOM",
                "INNER2",
                "PTH_L3_L4.drl",
                "Plated,3,4,Blind",
                "Buried",
            ),
        ] {
            let ipc = ipc2581::Ipc2581::parse(&format!(
                r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
                  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/></Content>
                  <Ecad><CadHeader units="MILLIMETER"/><CadData>
                    <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
                    <Layer name="BOTTOM" layerFunction="SIGNAL" side="BOTTOM" polarity="POSITIVE"/>
                    <Layer name="INNER1" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
                    <Layer name="INNER2" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
                    <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE">
                      <Span fromLayer="{from}" toLayer="{to}"/>
                    </Layer>
                    <Step name="board" type="BOARD"><LayerFeature layerRef="DRILL"><Set>
                      <Hole name="V1" diameter="0.25" platingStatus="VIA" plusTol="0" minusTol="0" x="3" y="-7"/>
                    </Set></LayerFeature></Step>
                  </CadData></Ecad>
                </IPC-2581>"#,
            ))
            .unwrap();
            let imported =
                pcb_ir::import::ipc2581::import_design(&ipc, Default::default()).unwrap();
            let files = build_xnc_drill_files_from_design(&imported, ArtworkScope::Board).unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].filename, filename);
            let contents = &files[0].contents;
            assert!(contents.contains(&format!("; #@! TF.FileFunction,{file_function}\n")));
            assert!(contents.contains(&format!(
                "; #@! TA.AperFunction,Plated,{tool_function},ViaDrill\nT01C0.25\n"
            )));
            assert!(contents.contains("X3.0Y-7.0\n"));
        }
    }

    /// A plated hole the outline cuts through is a castellation; the same
    /// size inside the board is a component hole.
    #[test]
    fn plated_holes_on_the_outline_are_castellated() {
        let ipc = ipc2581::Ipc2581::parse(
            r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
              <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/></Content>
              <Ecad><CadHeader units="MILLIMETER"/><CadData>
                <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
                <Layer name="BOTTOM" layerFunction="SIGNAL" side="BOTTOM" polarity="POSITIVE"/>
                <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"/>
                <Step name="board" type="BOARD">
                  <Profile><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="20" y="0"/>
                    <PolyStepSegment x="20" y="15"/><PolyStepSegment x="0" y="15"/>
                    <PolyStepSegment x="0" y="0"/></Polygon></Profile>
                  <LayerFeature layerRef="DRILL">
                    <Set><Hole name="C1" diameter="0.6" platingStatus="PLATED" plusTol="0" minusTol="0" x="5" y="0"/></Set>
                    <Set><Hole name="C2" diameter="0.6" platingStatus="PLATED" plusTol="0" minusTol="0" x="20" y="7"/></Set>
                    <Set><Hole name="P1" diameter="0.6" platingStatus="PLATED" plusTol="0" minusTol="0" x="10" y="7"/></Set>
                  </LayerFeature>
                </Step>
              </CadData></Ecad>
            </IPC-2581>"#,
        )
        .unwrap();
        let imported = pcb_ir::import::ipc2581::import_design(&ipc, Default::default()).unwrap();
        let files = build_xnc_drill_files_from_design(&imported, ArtworkScope::Board).unwrap();
        let contents = &files[0].contents;
        // The holes each tool drills, by the function its header gives it.
        let holes = |function: &str| {
            let header = format!("PTH,{function}\n");
            let at = contents.find(&header).expect(function) + header.len();
            let tool = contents[at..].split('C').next().unwrap();
            let body = contents.split("\n%\n").nth(1).unwrap();
            let start = body.find(&format!("{tool}\n")).unwrap();
            let lines = body[start..].lines().skip(1);
            let lines = lines.filter(|line| !line.starts_with('G'));
            lines
                .take_while(|line| line.starts_with('X'))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            holes("CastellatedDrill"),
            ["X5.0Y0", "X20.0Y7.0"],
            "{contents}"
        );
        assert_eq!(holes("ComponentDrill"), ["X10.0Y7.0"], "{contents}");
    }
}
