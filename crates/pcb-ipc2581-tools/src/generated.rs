//! Serialization of generated IPC-2581 layer features, shared by the
//! board-array and fab-panel panelizers.

use anyhow::{Result, bail};
use ipc2581::XmlWriter;
use ipc2581::types::{
    Units,
    ecad::{FeatureUserPrimitive, Polarity, SetFeature},
    primitives::{UserPrimitive, UserShapeType},
};
use ipc2581::write;
use pcb_ir::dialects::ipc::{
    ARRAY_SEPARATION_ATTRIBUTE_NAME, ARRAY_SEPARATION_MOUSE_BITE_VALUE,
    COPPER_BALANCE_ATTRIBUTE_NAME, CopperBalanceKind, MARKING_AREA_ATTRIBUTE_NAME,
    MARKING_AREA_BOARD_SERIAL_QR_VALUE, MARKING_AREA_MODULE_ATTRIBUTE_NAME,
    MARKING_AREA_SERIAL_DATA_MATRIX_VALUE, MARKING_AREA_SERIAL_TEXT_VALUE,
    MARKING_AREA_SYMBOL_ATTRIBUTE_NAME,
};

/// Only board-array tooling generates named holes today; the prefix stays
/// stable so re-panelization produces identical names.
const GENERATED_HOLE_NAME_PREFIX: &str = "array_tooling_hole";

/// One generated `LayerFeature` element: a single `Set` of features on one
/// layer.
#[derive(Debug, Clone)]
pub(crate) struct GeneratedLayerFeature {
    pub layer_name: String,
    pub polarity: Polarity,
    /// Semantic role of this generated copper-balance set.
    pub copper_balance: Option<CopperBalanceKind>,
    /// Declares the set's holes mouse bites, which perforate breakaway tabs.
    pub mouse_bites: bool,
    /// Declares the set an area kept blank for a serial number marked on
    /// each panel later.
    pub serial_marking: Option<SerialMarking>,
    pub spec_refs: Vec<String>,
    pub features: Vec<SetFeature>,
}

/// What a serial marking area is kept blank for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SerialMarking {
    /// A Data Matrix of this size.
    DataMatrix {
        /// As `ecc200_12x36`: rows by columns, without the quiet zone.
        symbol: &'static str,
        module_mm: f64,
    },
    /// The serial number as human-readable text, sized by the area.
    Text,
    /// A QR code of this size, of the serial of the board the area is on.
    BoardQr {
        /// As `qr_21x21`: modules a side, without the quiet zone.
        symbol: &'static str,
        module_mm: f64,
    },
}

/// Sequential names for generated holes, unique within one Step.
#[derive(Debug, Default)]
pub(crate) struct GeneratedNameState {
    hole_index: usize,
}

impl GeneratedNameState {
    fn next_hole_name(&mut self) -> String {
        let name = format!("{GENERATED_HOLE_NAME_PREFIX}_{}", self.hole_index);
        self.hole_index += 1;
        name
    }
}

pub(crate) fn write_generated_layer_feature(
    writer: &mut XmlWriter,
    units: Units,
    layer_feature: &GeneratedLayerFeature,
    names: &mut GeneratedNameState,
) -> Result<()> {
    if layer_feature.features.is_empty() {
        return Ok(());
    }

    writer.start_element(
        "LayerFeature",
        &[("layerRef", layer_feature.layer_name.as_str())],
    );
    writer.start_element("Set", &[("polarity", layer_feature.polarity.as_str())]);
    if let Some(kind) = layer_feature.copper_balance {
        write_nonstandard_attribute(
            writer,
            COPPER_BALANCE_ATTRIBUTE_NAME,
            "STRING",
            kind.attribute_value(),
        );
    }
    if layer_feature.mouse_bites {
        write_nonstandard_attribute(
            writer,
            ARRAY_SEPARATION_ATTRIBUTE_NAME,
            "STRING",
            ARRAY_SEPARATION_MOUSE_BITE_VALUE,
        );
    }
    if let Some(marking) = layer_feature.serial_marking {
        let (area, symbol) = match marking {
            SerialMarking::DataMatrix { symbol, module_mm } => (
                MARKING_AREA_SERIAL_DATA_MATRIX_VALUE,
                Some((symbol, module_mm)),
            ),
            SerialMarking::Text => (MARKING_AREA_SERIAL_TEXT_VALUE, None),
            SerialMarking::BoardQr { symbol, module_mm } => (
                MARKING_AREA_BOARD_SERIAL_QR_VALUE,
                Some((symbol, module_mm)),
            ),
        };
        write_nonstandard_attribute(writer, MARKING_AREA_ATTRIBUTE_NAME, "STRING", area);
        if let Some((symbol, module_mm)) = symbol {
            write_nonstandard_attribute(
                writer,
                MARKING_AREA_SYMBOL_ATTRIBUTE_NAME,
                "STRING",
                symbol,
            );
            write_double_attribute(writer, MARKING_AREA_MODULE_ATTRIBUTE_NAME, module_mm);
        }
    }
    for spec_ref in &layer_feature.spec_refs {
        write::spec_ref(writer, spec_ref);
    }
    write_set_features(writer, units, &layer_feature.features, names)?;
    writer.end_element("Set");
    writer.end_element("LayerFeature");
    Ok(())
}

pub(crate) fn write_nonstandard_attribute(
    writer: &mut XmlWriter,
    name: &str,
    attribute_type: &str,
    value: &str,
) {
    writer.empty_element(
        "NonstandardAttribute",
        &[("name", name), ("type", attribute_type), ("value", value)],
    );
}

/// A millimeter value as a `DOUBLE` attribute.
pub(crate) fn write_double_attribute(writer: &mut XmlWriter, name: &str, value_mm: f64) {
    write_nonstandard_attribute(writer, name, "DOUBLE", &write::fmt_num(value_mm));
}

fn write_set_features(
    writer: &mut XmlWriter,
    units: Units,
    features: &[SetFeature],
    names: &mut GeneratedNameState,
) -> Result<()> {
    for feature in features {
        match feature {
            SetFeature::Stroke(stroke) => {
                writer.start_element("Features", &[]);
                write::stroke(writer, units, stroke)?;
                writer.end_element("Features");
            }
            SetFeature::UserPrimitive(feature) => {
                write_generated_user_primitive(writer, units, feature)?;
            }
            SetFeature::Fiducial(fiducial) => {
                write::fiducial(writer, units, fiducial)?;
            }
            SetFeature::Hole(hole) => {
                write::hole(writer, units, hole, &names.next_hole_name())?;
            }
            _ => bail!("generated layer feature has unsupported feature kind"),
        }
    }
    Ok(())
}

pub(crate) fn units_attr(units: Units) -> &'static str {
    match units {
        Units::Millimeter => "MILLIMETER",
        Units::Inch => "INCH",
        Units::Micron => "MICRON",
        Units::Mils => "MILS",
    }
}

fn write_generated_user_primitive(
    writer: &mut XmlWriter,
    units: Units,
    feature: &FeatureUserPrimitive,
) -> Result<()> {
    let UserPrimitive::UserSpecial(user_special) = &feature.primitive;
    let [shape] = user_special.shapes.as_slice() else {
        bail!("generated user primitive must contain exactly one shape");
    };
    let UserShapeType::Contour(contour) = &shape.shape else {
        bail!("generated user primitive must be a contour");
    };
    if shape.line_desc.is_some() || shape.line_desc_ref.is_some() || shape.fill_desc.is_some() {
        bail!("generated contour cannot carry explicit style descriptors");
    }

    writer.start_element("Features", &[]);
    if feature.x != 0.0 || feature.y != 0.0 {
        write::location(writer, "Location", feature.x, feature.y, units);
    }
    write::contour(writer, units, contour);
    writer.end_element("Features");
    Ok(())
}
