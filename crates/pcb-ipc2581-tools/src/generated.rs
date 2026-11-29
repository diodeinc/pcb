//! Serialization of generated IPC-2581 layer features, shared by the
//! board-array and fab-panel panelizers.

use crate::copper_balance::{BalanceVoidSet, BalanceVoidTemplate};
use anyhow::{Result, bail};
use ipc2581::XmlWriter;
use ipc2581::types::{
    Units,
    ecad::{FeatureUserPrimitive, Polarity, SetFeature},
    primitives::{UserPrimitive, UserShapeType},
};
use ipc2581::write;
use pcb_ir::import::ipc2581::{
    ARRAY_SEPARATION_ATTRIBUTE_NAME, ARRAY_SEPARATION_MOUSE_BITE_VALUE,
    COPPER_BALANCE_ATTRIBUTE_NAME, COPPER_BALANCE_LATTICE_ATTRIBUTE_NAME,
    COPPER_BALANCE_LATTICE_ORIGIN_X_ATTRIBUTE_NAME, COPPER_BALANCE_LATTICE_ORIGIN_Y_ATTRIBUTE_NAME,
    COPPER_BALANCE_LATTICE_PITCH_ATTRIBUTE_NAME, COPPER_BALANCE_LATTICE_VALUE,
    COPPER_BALANCE_VOID_CORNER_RADIUS_ATTRIBUTE_NAME, COPPER_BALANCE_VOID_RADIUS_ATTRIBUTE_NAME,
    CopperBalanceKind,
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
    /// The set's `geometry` name, saying what it is.
    pub geometry: Option<String>,
    /// Further `NonstandardAttribute`s on the set: name, type and value.
    pub attributes: Vec<(&'static str, &'static str, String)>,
    /// Semantic role of this generated copper-balance set.
    pub copper_balance: Option<CopperBalanceKind>,
    /// Declares the set's holes mouse bites, which perforate breakaway tabs.
    pub mouse_bites: bool,
    pub spec_refs: Vec<String>,
    pub features: Vec<SetFeature>,
    /// One exact rounded-hex radius class on its declared lattice.
    pub void_set: Option<BalanceVoidSet>,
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
    if layer_feature.features.is_empty() && layer_feature.void_set.is_none() {
        return Ok(());
    }

    writer.start_element(
        "LayerFeature",
        &[("layerRef", layer_feature.layer_name.as_str())],
    );
    let polarity = ("polarity", layer_feature.polarity.as_str());
    match &layer_feature.geometry {
        Some(geometry) => writer.start_element("Set", &[("geometry", geometry.as_str()), polarity]),
        None => writer.start_element("Set", &[polarity]),
    }
    for (name, attribute_type, value) in &layer_feature.attributes {
        write_nonstandard_attribute(writer, name, attribute_type, value);
    }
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
    if let Some(void_set) = &layer_feature.void_set {
        write_nonstandard_attribute(
            writer,
            COPPER_BALANCE_LATTICE_ATTRIBUTE_NAME,
            "STRING",
            COPPER_BALANCE_LATTICE_VALUE,
        );
        for (name, value) in [
            (
                COPPER_BALANCE_LATTICE_ORIGIN_X_ATTRIBUTE_NAME,
                void_set.lattice.origin.x,
            ),
            (
                COPPER_BALANCE_LATTICE_ORIGIN_Y_ATTRIBUTE_NAME,
                void_set.lattice.origin.y,
            ),
            (
                COPPER_BALANCE_LATTICE_PITCH_ATTRIBUTE_NAME,
                void_set.lattice.pitch_mm,
            ),
            (
                COPPER_BALANCE_VOID_RADIUS_ATTRIBUTE_NAME,
                void_set.radius_mm,
            ),
            (
                COPPER_BALANCE_VOID_CORNER_RADIUS_ATTRIBUTE_NAME,
                void_set.corner_radius_mm,
            ),
        ] {
            write_double_attribute(writer, name, value);
        }
    }
    for spec_ref in &layer_feature.spec_refs {
        write::spec_ref(writer, spec_ref);
    }
    write_set_features(writer, units, &layer_feature.features, names)?;
    if let Some(void_set) = &layer_feature.void_set {
        writer.start_element("Features", &[]);
        // Keep even a one-site radius class as an explicit placement group;
        // the identity Xform is the IPC marker that distinguishes shared
        // local geometry from a translated singleton primitive.
        writer.empty_element("Xform", &[("rotation", "0")]);
        for site in &void_set.sites {
            let center = void_set.lattice.center(*site);
            write::location(writer, "Location", center.x, center.y, units);
        }
        writer.empty_element("UserPrimitiveRef", &[("id", void_set.template.as_str())]);
        writer.end_element("Features");
    }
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

/// Splice shared void templates into the document's `DictionaryUser`,
/// creating the dictionary in schema position when absent.
pub(crate) fn user_dictionary_edit(
    doc: &ipc2581::edit::Doc<'_>,
    units: Units,
    templates: &[BalanceVoidTemplate],
) -> Result<Option<ipc2581::edit::Edit>> {
    if templates.is_empty() {
        return Ok(None);
    }
    let root = doc.root()?;
    let content = doc
        .child(root, "Content")
        .ok_or_else(|| anyhow::anyhow!("IPC-2581 document has no Content section"))?;
    if let Some(dictionary) = doc.child(content, "DictionaryUser") {
        // An existing dictionary's declared units govern its entries; the
        // parser defaults an absent attribute to millimeters.
        let dictionary_units = match doc.attr(dictionary, "units") {
            Some("INCH") => Units::Inch,
            Some("MICRON") => Units::Micron,
            Some("MILS") => Units::Mils,
            _ => Units::Millimeter,
        };
        let mut writer = XmlWriter::new();
        write_user_dictionary_entries(&mut writer, dictionary_units, templates);
        return Ok(Some(doc.append_inside(dictionary, writer.into_string())));
    }
    let mut writer = XmlWriter::new();
    write_user_dictionary_entries(&mut writer, units, templates);
    let entries = writer.into_string();
    let mut container = XmlWriter::new();
    container.start_element("DictionaryUser", &[("units", units_attr(units))]);
    container.raw(&entries);
    container.end_element("DictionaryUser");
    let xml = container.into_string();
    Ok(Some(
        match doc
            .children(content)
            .into_iter()
            .find(|child| doc.name(*child) == "DictionaryFirmware")
        {
            Some(firmware) => doc.insert_before(firmware, xml),
            None => doc.append_inside(content, xml),
        },
    ))
}

pub(crate) fn units_attr(units: Units) -> &'static str {
    match units {
        Units::Millimeter => "MILLIMETER",
        Units::Inch => "INCH",
        Units::Micron => "MICRON",
        Units::Mils => "MILS",
    }
}

/// Serialize shared void templates as `DictionaryUser` entries.
fn write_user_dictionary_entries(
    writer: &mut XmlWriter,
    units: Units,
    templates: &[BalanceVoidTemplate],
) {
    for template in templates {
        writer.start_element("EntryUser", &[("id", template.id.as_str())]);
        writer.start_element("UserSpecial", &[]);
        write::contour(writer, units, &template.contour);
        writer.end_element("UserSpecial");
        writer.end_element("EntryUser");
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
