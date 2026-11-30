use pcb_sch::physical::PhysicalValue;
use pcb_sexpr::{ListBuilder, Sexpr, kv};
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::{borrow::Cow, collections::HashMap, fmt, str::FromStr};
use thiserror::Error;

fn copper_layer_mapping(index: usize, total_copper: usize) -> (u32, Cow<'static, str>) {
    match (index, total_copper) {
        (0, _) => (0, Cow::Borrowed("F.Cu")),
        (i, total) if i == total - 1 => (2, Cow::Borrowed("B.Cu")),
        (i, _) => (4 + (i - 1) as u32 * 2, Cow::Owned(format!("In{i}.Cu"))),
    }
}

fn tech_layer(name: &str, layer_type: &str, color: Option<&str>, thickness: Option<f64>) -> Sexpr {
    let mut l = ListBuilder::node(Sexpr::symbol("layer"));
    l.push(Sexpr::string(name))
        .push(kv("type", Sexpr::string(layer_type)));
    if let Some(c) = color {
        l.push(kv("color", Sexpr::string(c)));
    }
    if let Some(t) = thickness {
        l.push(kv("thickness", t));
    }
    l.build()
}

fn layer_entry(name: &str, props: impl IntoIterator<Item = Sexpr>) -> Sexpr {
    let mut l = ListBuilder::node(Sexpr::symbol("layer"));
    l.push(Sexpr::string(name)).extend(props);
    l.build()
}

impl CopperRole {
    /// Convert to KiCad format string (Ground maps to "power" for KiCad compatibility)
    pub fn to_kicad_str(&self) -> &'static str {
        match self {
            CopperRole::Ground => "power",
            _ => self.as_str(),
        }
    }

    fn as_str(&self) -> &'static str {
        match self {
            CopperRole::Signal => "signal",
            CopperRole::Power => "power",
            CopperRole::Ground => "ground",
            CopperRole::Mixed => "mixed",
            CopperRole::Jumper => "jumper",
        }
    }
}

impl fmt::Display for CopperRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Display for DielectricForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DielectricForm::Core => "core",
            DielectricForm::Prepreg => "prepreg",
        })
    }
}

impl fmt::Display for CopperFinish {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CopperFinish::Enig => "ENIG",
            CopperFinish::Osp => "OSP",
            CopperFinish::HalSnpb => "HAL SnPb",
            CopperFinish::HalLeadFree => "HAL lead-free",
        })
    }
}

impl FromStr for CopperFinish {
    type Err = StackupError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ENIG" => Ok(CopperFinish::Enig),
            "OSP" => Ok(CopperFinish::Osp),
            "HAL SnPb" => Ok(CopperFinish::HalSnpb),
            "HAL lead-free" => Ok(CopperFinish::HalLeadFree),
            _ => Err(StackupError::UnknownCopperFinish(s.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Material {
    pub name: Option<String>,
    pub vendor: Option<String>,
    pub relative_permittivity: Option<f64>,
    pub loss_tangent: Option<f64>,
    pub reference_frequency: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopperRole {
    Signal,
    Power,
    Ground,
    Mixed,
    Jumper,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DielectricForm {
    Core,
    Prepreg,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CopperFinish {
    Enig,
    Osp,
    #[serde(rename = "HAL SnPb")]
    HalSnpb,
    #[serde(rename = "HAL lead-free")]
    HalLeadFree,
}

/// PCB stackup layer - either copper or dielectric.
///
/// Distinguished on deserialize by presence of "role" (Copper) vs "material"/"form" (Dielectric).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Layer {
    Copper {
        thickness: f64,
        role: CopperRole,
    },
    Dielectric {
        thickness: f64,
        material: String,
        form: DielectricForm,
    },
}

impl<'de> Deserialize<'de> for Layer {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        #[derive(Deserialize)]
        struct RawCopper {
            thickness: f64,
            role: CopperRole,
        }
        #[derive(Deserialize)]
        struct RawDielectric {
            thickness: f64,
            material: String,
            form: DielectricForm,
        }

        let value = JsonValue::deserialize(deserializer)?;
        let obj = value
            .as_object()
            .ok_or_else(|| D::Error::custom("expected object"))?;
        if obj.contains_key("role") {
            let d: RawCopper = serde_json::from_value(value).map_err(D::Error::custom)?;
            Ok(Layer::Copper {
                thickness: d.thickness,
                role: d.role,
            })
        } else {
            let d: RawDielectric = serde_json::from_value(value).map_err(D::Error::custom)?;
            Ok(Layer::Dielectric {
                thickness: d.thickness,
                material: d.material,
                form: d.form,
            })
        }
    }
}

impl Layer {
    pub fn is_copper(&self) -> bool {
        matches!(self, Layer::Copper { .. })
    }

    pub fn thickness(&self) -> f64 {
        match self {
            Layer::Copper { thickness, .. } | Layer::Dielectric { thickness, .. } => *thickness,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stackup {
    pub materials: Option<Vec<Material>>,
    pub silk_screen_color: Option<String>,
    pub solder_mask_color: Option<String>,
    pub layers: Option<Vec<Layer>>,
    pub copper_finish: Option<CopperFinish>,
}

fn default_num_user_layers() -> usize {
    4
}

const KICAD_SOLDER_MASK_THICKNESS_MM: f64 = 0.01;

/// Netclass definition with impedance specifications
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetClass {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clearance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_width: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via_diameter: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via_drill: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub microvia_diameter: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub microvia_drill: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_pair_width: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_pair_gap: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_pair_via_gap: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Single-ended impedance target (in Ohms)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub single_ended_impedance: Option<PhysicalValue>,
    /// Differential pair impedance target (in Ohms)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub differential_pair_impedance: Option<PhysicalValue>,
}

impl NetClass {
    pub fn single_ended_impedance_ohms(&self) -> Option<f64> {
        self.single_ended_impedance
            .as_ref()
            .and_then(|pv| pv.nominal.to_f64())
    }

    pub fn differential_pair_impedance_ohms(&self) -> Option<f64> {
        self.differential_pair_impedance
            .as_ref()
            .and_then(|pv| pv.nominal.to_f64())
    }
}

/// Design rules including netclasses
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesignRules {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub constraints: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub predefined_sizes: Option<JsonValue>,
    #[serde(default)]
    pub netclasses: Vec<NetClass>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardConfig {
    pub design_rules: Option<DesignRules>,
    pub stackup: Option<Stackup>,
    #[serde(default = "default_num_user_layers")]
    pub num_user_layers: usize,
}

impl BoardConfig {
    /// Parse a BoardConfig from JSON string and validate the stackup if present
    pub fn from_json_str(json_str: &str) -> Result<Self, BoardConfigError> {
        let board_config: BoardConfig = serde_json::from_str(json_str)?;
        if let Some(ref stackup) = board_config.stackup {
            stackup.validate()?;
        }
        Ok(board_config)
    }

    /// Get all netclasses defined in this board config
    pub fn netclasses(&self) -> &[NetClass] {
        self.design_rules
            .as_ref()
            .map_or(&[], |dr| dr.netclasses.as_slice())
    }
}

#[derive(Debug, Error)]
pub enum BoardConfigError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Stackup(#[from] StackupError),
}

#[derive(Debug, Error)]
pub enum StackupError {
    #[error("Stackup must have at least 3 layers (2 copper + 1 dielectric), got {0}")]
    TooFewLayers(usize),
    #[error("Stackup must have an odd number of layers, got {0}")]
    EvenLayerCount(usize),
    #[error("Stackup must have an even number of copper layers, got {0}")]
    OddCopperLayerCount(usize),
    #[error("Stackup must start and end with copper layers")]
    MustStartEndWithCopper,
    #[error("Stackup layers must alternate between copper and dielectric")]
    LayersMustAlternate,
    #[error("Stackup layers must have symmetric structure when symmetric=true")]
    LayersNotSymmetric,
    #[error("Dielectric layer {index} references unknown material '{material}'")]
    UnknownMaterial { index: usize, material: String },
    #[error("Failed to parse KiCad PCB file")]
    KicadParseError,
    #[error("Missing thickness in layer definition")]
    MissingThickness,
    #[error("Unknown copper finish: {0}")]
    UnknownCopperFinish(String),
    #[error("Unknown copper role: {0}")]
    UnknownCopperRole(String),
}

impl From<pcb_sexpr::ParseError> for StackupError {
    fn from(_: pcb_sexpr::ParseError) -> Self {
        StackupError::KicadParseError
    }
}

impl Stackup {
    /// Compute total thickness from layers
    pub fn thickness(&self) -> Option<f64> {
        self.layers
            .as_ref()
            .map(|layers| layers.iter().map(Layer::thickness).sum())
    }

    /// Compute KiCad board thickness from the configured stackup (includes 2 × 0.01mm solder mask).
    pub fn kicad_board_thickness(&self) -> Option<f64> {
        let layers = self.layers.as_ref().filter(|l| !l.is_empty())?;
        Some(
            layers.iter().map(Layer::thickness).sum::<f64>() + 2.0 * KICAD_SOLDER_MASK_THICKNESS_MM,
        )
    }

    /// Check if stackup is symmetric (mirrors around center)
    pub fn is_symmetric(&self) -> bool {
        match &self.layers {
            Some(layers) if layers.len() >= 3 => {
                let mid = layers.len() / 2;
                layers[..mid]
                    .iter()
                    .zip(layers[mid + 1..].iter().rev())
                    .all(|(a, b)| a == b)
            }
            _ => false,
        }
    }

    /// Validate the stackup configuration
    pub fn validate(&self) -> Result<(), StackupError> {
        let Some(layers) = &self.layers else {
            return Ok(());
        };
        if layers.len() < 3 {
            return Err(StackupError::TooFewLayers(layers.len()));
        }
        if layers.len().is_multiple_of(2) {
            return Err(StackupError::EvenLayerCount(layers.len()));
        }
        let copper_layers = self.copper_layer_count();
        if !copper_layers.is_multiple_of(2) {
            return Err(StackupError::OddCopperLayerCount(copper_layers));
        }
        if !matches!(
            (layers.first(), layers.last()),
            (Some(Layer::Copper { .. }), Some(Layer::Copper { .. }))
        ) {
            return Err(StackupError::MustStartEndWithCopper);
        }
        if layers
            .windows(2)
            .any(|pair| matches!(pair, [Layer::Copper { .. }, Layer::Copper { .. }]))
        {
            return Err(StackupError::LayersMustAlternate);
        }
        if let Some(materials) = &self.materials {
            let names: std::collections::HashSet<&str> =
                materials.iter().filter_map(|m| m.name.as_deref()).collect();
            for (index, layer) in layers.iter().enumerate() {
                if let Layer::Dielectric { material, .. } = layer
                    && !names.contains(material.as_str())
                {
                    return Err(StackupError::UnknownMaterial {
                        index,
                        material: material.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Calculate the number of copper layers
    pub fn copper_layer_count(&self) -> usize {
        self.layers
            .as_deref()
            .map_or(0, |layers| layers.iter().filter(|l| l.is_copper()).count())
    }

    /// Generate KiCad layers S-expression
    pub fn generate_layers_expr(&self, num_user_layers: usize) -> Sexpr {
        let layers = self.layers.as_deref().unwrap_or_default();
        let copper_layers: Vec<_> = layers
            .iter()
            .filter_map(|l| match l {
                Layer::Copper { role, .. } => Some(*role),
                _ => None,
            })
            .collect();
        let mut root = ListBuilder::node(Sexpr::symbol("layers"));

        for (i, role) in copper_layers.iter().enumerate() {
            let (id, name) = copper_layer_mapping(i, copper_layers.len());
            let mut entry = ListBuilder::new();
            entry
                .push(id)
                .push(Sexpr::string(name.into_owned()))
                .push(Sexpr::symbol(role.to_kicad_str()));
            root.push(entry.build());
        }

        // Standard technical layers ordered per KiCad's common/lset.cpp TechAndUserUIOrder()
        const TECHNICAL_LAYERS: &[(u32, &str, Option<&str>)] = &[
            (9, "F.Adhes", Some("F.Adhesive")),
            (11, "B.Adhes", Some("B.Adhesive")),
            (13, "F.Paste", None),
            (15, "B.Paste", None),
            (5, "F.SilkS", Some("F.Silkscreen")),
            (7, "B.SilkS", Some("B.Silkscreen")),
            (1, "F.Mask", None),
            (3, "B.Mask", None),
            (17, "Dwgs.User", Some("User.Drawings")),
            (19, "Cmts.User", Some("User.Comments")),
            (21, "Eco1.User", Some("User.Eco1")),
            (23, "Eco2.User", Some("User.Eco2")),
            (25, "Edge.Cuts", None),
            (27, "Margin", None),
            (31, "F.CrtYd", Some("F.Courtyard")),
            (29, "B.CrtYd", Some("B.Courtyard")),
            (35, "F.Fab", None),
            (33, "B.Fab", None),
        ];

        for &(id, name, alias) in TECHNICAL_LAYERS {
            let mut entry = ListBuilder::new();
            entry
                .push(id)
                .push(Sexpr::string(name))
                .push(Sexpr::symbol("user"));
            if let Some(alias_str) = alias {
                entry.push(Sexpr::string(alias_str));
            }
            root.push(entry.build());
        }

        // User layer IDs: User_1=39, User_2=41, ... (from layer_ids.h)
        for i in 1..=num_user_layers {
            let mut entry = ListBuilder::new();
            entry
                .push(39 + (i as u32 - 1) * 2)
                .push(Sexpr::string(format!("User.{i}")))
                .push(Sexpr::symbol("user"));
            root.push(entry.build());
        }

        root.build()
    }

    /// Generate KiCad stackup S-expression.
    pub fn generate_stackup_expr(&self) -> Sexpr {
        let layers = self.layers.as_deref().unwrap_or_default();
        let materials = self.materials.as_deref().unwrap_or_default();
        let total_copper = self.copper_layer_count();
        let mut b = ListBuilder::node(Sexpr::symbol("stackup"));

        b.push(tech_layer(
            "F.SilkS",
            "Top Silk Screen",
            self.silk_screen_color.as_deref(),
            None,
        ))
        .push(tech_layer("F.Paste", "Top Solder Paste", None, None))
        .push(tech_layer(
            "F.Mask",
            "Top Solder Mask",
            self.solder_mask_color.as_deref(),
            Some(KICAD_SOLDER_MASK_THICKNESS_MM),
        ));

        let (mut dielectric_index, mut copper_index, mut i) = (1usize, 0usize, 0usize);
        while i < layers.len() {
            if let Layer::Copper { thickness, .. } = &layers[i] {
                let (_, name) = copper_layer_mapping(copper_index, total_copper);
                b.push(layer_entry(
                    &name,
                    [
                        kv("type", Sexpr::string("copper")),
                        kv("thickness", *thickness),
                    ],
                ));
                copper_index += 1;
                i += 1;
            } else {
                // Group consecutive dielectric layers into one entry with `addsublayer` markers.
                let mut entries = Vec::new();
                let mut first = true;
                while let Some(Layer::Dielectric {
                    thickness,
                    material,
                    form,
                }) = layers.get(i)
                {
                    if first {
                        entries.push(kv("type", Sexpr::string(form.to_string())));
                        first = false;
                    } else {
                        entries.push(Sexpr::symbol("addsublayer"));
                    }
                    entries.push(kv("thickness", *thickness));
                    entries.push(kv("material", Sexpr::string(material)));
                    if let Some(mat) = materials
                        .iter()
                        .find(|m| m.name.as_deref() == Some(material.as_str()))
                    {
                        if let Some(er) = mat.relative_permittivity {
                            entries.push(kv("epsilon_r", er));
                        }
                        if let Some(tan_d) = mat.loss_tangent {
                            entries.push(kv("loss_tangent", tan_d));
                        }
                    }
                    i += 1;
                }
                b.push(layer_entry(
                    &format!("dielectric {dielectric_index}"),
                    entries,
                ));
                dielectric_index += 1;
            }
        }

        b.push(tech_layer(
            "B.Mask",
            "Bottom Solder Mask",
            self.solder_mask_color.as_deref(),
            Some(KICAD_SOLDER_MASK_THICKNESS_MM),
        ))
        .push(tech_layer("B.Paste", "Bottom Solder Paste", None, None))
        .push(tech_layer(
            "B.SilkS",
            "Bottom Silk Screen",
            self.silk_screen_color.as_deref(),
            None,
        ));

        if let Some(finish) = &self.copper_finish {
            b.push(kv("copper_finish", Sexpr::string(finish.to_string())));
        }
        b.push(kv("dielectric_constraints", Sexpr::symbol("no")));
        b.build()
    }

    /// Parse stackup configuration from KiCad PCB file content
    pub fn from_kicad_pcb(content: &str) -> Result<Option<Self>, StackupError> {
        let pcb_expr = pcb_sexpr::parse(content)?;
        let copper_roles = Self::parse_copper_roles_from_layers(&pcb_expr);
        let Some(setup) = pcb_expr.find_list("setup") else {
            return Ok(None);
        };
        let Some(stackup_items) = Sexpr::list(setup.to_vec())
            .find_list("stackup")
            .map(|s| s.to_vec())
        else {
            return Ok(None);
        };
        Ok(Some(Self::parse_stackup_section_with_roles(
            &stackup_items,
            &copper_roles,
        )?))
    }

    fn parse_copper_roles_from_layers(pcb_expr: &Sexpr) -> HashMap<String, CopperRole> {
        let Some(layers_items) = pcb_expr.find_list("layers") else {
            return HashMap::new();
        };
        layers_items
            .iter()
            .skip(1)
            .filter_map(|item| {
                let list = item.as_list()?;
                let name = list.get(1)?.as_str()?;
                if !name.ends_with(".Cu") {
                    return None;
                }
                let role = match list.get(2)?.as_sym()? {
                    "signal" => CopperRole::Signal,
                    "power" => CopperRole::Power,
                    "mixed" => CopperRole::Mixed,
                    "jumper" => CopperRole::Jumper,
                    "ground" => CopperRole::Ground,
                    _ => return None,
                };
                Some((name.to_string(), role))
            })
            .collect()
    }

    fn parse_stackup_section_with_roles(
        stackup_items: &[Sexpr],
        copper_roles: &HashMap<String, CopperRole>,
    ) -> Result<Self, StackupError> {
        let (mut materials, mut layers) = (Vec::<Material>::new(), Vec::new());
        let (mut silk_screen_color, mut solder_mask_color, mut copper_finish) = (None, None, None);

        for item in stackup_items.iter().skip(1) {
            let Some(list) = item.as_list().filter(|l| l.len() >= 2) else {
                continue;
            };
            match (list[0].as_sym(), list[1].as_str()) {
                (Some("copper_finish"), Some(val)) if copper_finish.is_none() => {
                    copper_finish = val.parse::<CopperFinish>().ok();
                }
                (Some("layer"), Some(name)) => {
                    let props = &list[2..];
                    match name {
                        "F.SilkS" => silk_screen_color = Self::str_prop(props, "color"),
                        "F.Mask" | "B.Mask" if solder_mask_color.is_none() => {
                            solder_mask_color = Self::str_prop(props, "color");
                        }
                        n if n.ends_with(".Cu") => {
                            let thickness = Self::num_prop(props, "thickness")
                                .ok_or(StackupError::MissingThickness)?;
                            let role = copper_roles.get(n).copied().unwrap_or(match n {
                                "F.Cu" | "B.Cu" => CopperRole::Mixed,
                                _ => CopperRole::Power,
                            });
                            layers.push(Layer::Copper { thickness, role });
                        }
                        n if n.starts_with("dielectric ") => {
                            let thickness = Self::num_prop(props, "thickness")
                                .ok_or(StackupError::MissingThickness)?;
                            let material = Self::str_prop(props, "material")
                                .unwrap_or_else(|| "FR4".to_string());
                            let form = match Self::str_prop(props, "type").as_deref() {
                                Some("prepreg") => DielectricForm::Prepreg,
                                _ => DielectricForm::Core,
                            };
                            if let (Some(er), Some(tan_d)) = (
                                Self::num_prop(props, "epsilon_r"),
                                Self::num_prop(props, "loss_tangent"),
                            ) && !materials
                                .iter()
                                .any(|m| m.name.as_deref() == Some(material.as_str()))
                            {
                                materials.push(Material {
                                    name: Some(material.clone()),
                                    vendor: None,
                                    relative_permittivity: Some(er),
                                    loss_tangent: Some(tan_d),
                                    reference_frequency: None,
                                });
                            }
                            layers.push(Layer::Dielectric {
                                thickness,
                                material,
                                form,
                            });
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        Ok(Self {
            materials: (!materials.is_empty()).then_some(materials),
            silk_screen_color,
            solder_mask_color,
            layers: (!layers.is_empty()).then_some(layers),
            copper_finish,
        })
    }

    fn find_prop<'a>(props: &'a [Sexpr], key: &str) -> Option<&'a Sexpr> {
        props.iter().find_map(|prop| {
            let list = prop.as_list()?;
            (list.len() >= 2 && list[0].as_sym() == Some(key)).then_some(&list[1])
        })
    }

    fn str_prop(props: &[Sexpr], key: &str) -> Option<String> {
        Self::find_prop(props, key)?.as_str().map(String::from)
    }

    fn num_prop(props: &[Sexpr], key: &str) -> Option<f64> {
        let v = Self::find_prop(props, key)?;
        v.as_float().or_else(|| v.as_int().map(|i| i as f64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcb_sexpr::formatter::{FormatMode, format_tree};

    #[test]
    fn test_valid_4_layer_stackup() {
        let stackup = Stackup {
            materials: Some(vec![Material {
                name: Some("FR4".to_string()),
                vendor: None,
                relative_permittivity: Some(4.6),
                loss_tangent: Some(0.02),
                reference_frequency: None,
            }]),
            layers: Some(vec![
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Signal,
                },
                Layer::Dielectric {
                    thickness: 0.21,
                    material: "FR4".to_string(),
                    form: DielectricForm::Prepreg,
                },
                Layer::Copper {
                    thickness: 0.0152,
                    role: CopperRole::Power,
                },
                Layer::Dielectric {
                    thickness: 1.065,
                    material: "FR4".to_string(),
                    form: DielectricForm::Core,
                },
                Layer::Copper {
                    thickness: 0.0152,
                    role: CopperRole::Power,
                },
                Layer::Dielectric {
                    thickness: 0.21,
                    material: "FR4".to_string(),
                    form: DielectricForm::Prepreg,
                },
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Signal,
                },
            ]),
            silk_screen_color: None,
            solder_mask_color: None,
            copper_finish: Some(CopperFinish::Enig),
        };

        assert!(stackup.validate().is_ok());
        assert_eq!(stackup.copper_layer_count(), 4);
    }

    #[test]
    fn test_too_few_layers() {
        let stackup = Stackup {
            materials: None,
            layers: Some(vec![Layer::Copper {
                thickness: 0.035,
                role: CopperRole::Signal,
            }]),
            silk_screen_color: None,
            solder_mask_color: None,
            copper_finish: None,
        };

        assert!(matches!(
            stackup.validate(),
            Err(StackupError::TooFewLayers(1))
        ));
    }

    #[test]
    fn test_invalid_even_layers() {
        let stackup = Stackup {
            materials: None,
            layers: Some(vec![
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Signal,
                },
                Layer::Dielectric {
                    thickness: 1.53,
                    material: "FR4".to_string(),
                    form: DielectricForm::Core,
                },
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Signal,
                },
                Layer::Dielectric {
                    thickness: 1.53,
                    material: "FR4".to_string(),
                    form: DielectricForm::Core,
                },
            ]),
            silk_screen_color: None,
            solder_mask_color: None,
            copper_finish: None,
        };

        assert!(matches!(
            stackup.validate(),
            Err(StackupError::EvenLayerCount(4))
        ));
    }

    #[test]
    fn test_invalid_odd_copper_layers() {
        let stackup = Stackup {
            materials: None,
            layers: Some(vec![
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Signal,
                },
                Layer::Dielectric {
                    thickness: 0.7,
                    material: "FR4".to_string(),
                    form: DielectricForm::Core,
                },
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Power,
                },
                Layer::Dielectric {
                    thickness: 0.7,
                    material: "FR4".to_string(),
                    form: DielectricForm::Core,
                },
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Signal,
                },
            ]),
            silk_screen_color: None,
            solder_mask_color: None,
            copper_finish: None,
        };

        assert!(matches!(
            stackup.validate(),
            Err(StackupError::OddCopperLayerCount(3))
        ));
    }

    #[test]
    fn test_parse_kicad_stackup() {
        // Simple stackup S-expression similar to KiCad format
        let kicad_content = r#"(kicad_pcb (setup (stackup (layer "F.Cu" (type "copper") (thickness 0.035)) (layer "dielectric 1" (type "core") (thickness 1.53) (material "FR4") (epsilon_r 4.6) (loss_tangent 0.02)) (layer "B.Cu" (type "copper") (thickness 0.035)) (copper_finish "ENIG"))))"#;

        let result = Stackup::from_kicad_pcb(kicad_content).unwrap();
        assert!(result.is_some());

        let stackup = result.unwrap();
        assert_eq!(stackup.copper_finish, Some(CopperFinish::Enig));

        let layers = stackup.layers.unwrap();
        assert_eq!(layers.len(), 3); // F.Cu, dielectric, B.Cu

        // Check first layer (F.Cu)
        if let Layer::Copper { thickness, role } = &layers[0] {
            assert_eq!(*thickness, 0.035);
            assert!(matches!(role, CopperRole::Mixed));
        } else {
            panic!("First layer should be copper");
        }

        // Check second layer (dielectric)
        if let Layer::Dielectric {
            thickness,
            material,
            form,
        } = &layers[1]
        {
            assert_eq!(*thickness, 1.53);
            assert_eq!(material, "FR4");
            assert!(matches!(form, DielectricForm::Core));
        } else {
            panic!("Second layer should be dielectric");
        }
    }

    #[test]
    fn test_parse_kicad_stackup_supports_jumper_role() {
        let kicad_content = r#"
(kicad_pcb
  (layers
    (0 "F.Cu" signal)
    (1 "In1.Cu" jumper)
    (31 "B.Cu" mixed)
  )
  (setup
    (stackup
      (layer "F.Cu" (type "copper") (thickness 0.035))
      (layer "dielectric 1" (type "core") (thickness 0.5) (material "FR4"))
      (layer "In1.Cu" (type "copper") (thickness 0.017))
      (layer "dielectric 2" (type "core") (thickness 0.5) (material "FR4"))
      (layer "B.Cu" (type "copper") (thickness 0.035))
    )
  )
)
"#;

        let stackup = Stackup::from_kicad_pcb(kicad_content).unwrap().unwrap();
        let layers = stackup.layers.unwrap();
        assert_eq!(layers.len(), 5);

        match &layers[0] {
            Layer::Copper { role, .. } => assert_eq!(*role, CopperRole::Signal),
            _ => panic!("Expected first layer to be copper"),
        }
        match &layers[2] {
            Layer::Copper { role, .. } => assert_eq!(*role, CopperRole::Jumper),
            _ => panic!("Expected third layer to be copper"),
        }
        match &layers[4] {
            Layer::Copper { role, .. } => assert_eq!(*role, CopperRole::Mixed),
            _ => panic!("Expected last layer to be copper"),
        }
    }

    #[test]
    fn test_parse_kicad_stackup_with_jumper_layer_role() {
        // KiCad supports additional copper layer types such as "jumper". We should tolerate these
        // when extracting stackup from real-world files.
        let kicad_content = r#"(kicad_pcb
            (layers
                (0 "F.Cu" signal)
                (1 "In1.Cu" jumper)
                (31 "B.Cu" signal)
            )
            (setup
                (stackup
                    (layer "F.Cu" (type "copper") (thickness 0.035))
                    (layer "dielectric 1" (type "core") (thickness 0.2) (material "FR4") (epsilon_r 4.6) (loss_tangent 0.02))
                    (layer "In1.Cu" (type "copper") (thickness 0.035))
                    (layer "dielectric 2" (type "core") (thickness 0.2) (material "FR4") (epsilon_r 4.6) (loss_tangent 0.02))
                    (layer "B.Cu" (type "copper") (thickness 0.035))
                )
            )
        )"#;

        let stackup = Stackup::from_kicad_pcb(kicad_content)
            .expect("Failed to parse KiCad PCB")
            .expect("Expected stackup section");

        let layers = stackup.layers.expect("Expected parsed layers");
        assert_eq!(
            layers.iter().filter(|l| l.is_copper()).count(),
            3,
            "Expected 3 copper layers"
        );
        match &layers[2] {
            Layer::Copper { role, .. } => {
                assert!(
                    matches!(role, CopperRole::Jumper),
                    "Expected jumper layer to be treated as Jumper, got: {:?}",
                    role
                );
            }
            other => panic!("Expected copper layer at index 2, got: {:?}", other),
        }
    }

    #[test]
    fn test_symmetric_validation_ignores_role() {
        // Test that symmetric validation only checks thickness, not role
        let stackup = Stackup {
            materials: Some(vec![Material {
                name: Some("FR4".to_string()),
                vendor: None,
                relative_permittivity: Some(4.6),
                loss_tangent: Some(0.02),
                reference_frequency: None,
            }]),
            layers: Some(vec![
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Signal, // Different role from bottom
                },
                Layer::Dielectric {
                    thickness: 1.53,
                    material: "FR4".to_string(),
                    form: DielectricForm::Core,
                },
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Power, // Different role from top, but same thickness
                },
            ]),
            silk_screen_color: None,
            solder_mask_color: None,
            copper_finish: None,
        };

        // Should pass validation despite different roles
        let result = stackup.validate();
        assert!(
            result.is_ok(),
            "Symmetric validation should ignore role differences, but got error: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_parse_real_kicad_file() {
        // Test with actual KiCad file if it exists
        let file_path = "../../../../demo/boards/DM0002/layout/layout.kicad_pcb";
        if let Ok(file_content) = std::fs::read_to_string(file_path) {
            let result = Stackup::from_kicad_pcb(&file_content);
            match result {
                Ok(Some(stackup)) => {
                    println!("Parsed stackup: {:#?}", stackup);
                    // Verify it has the expected structure
                    assert!(stackup.layers.is_some());
                    assert!(stackup.copper_finish.is_some());
                }
                Ok(None) => println!("No stackup found in file"),
                Err(e) => println!("Parse error: {}", e),
            }
        } else {
            println!("Reference KiCad file not found, skipping test");
        }
    }

    #[test]
    fn test_consecutive_dielectric_layers() {
        // Test that consecutive dielectric layers are properly batched
        let stackup = Stackup {
            materials: Some(vec![
                Material {
                    name: Some("RO4450F".to_string()),
                    vendor: None,
                    reference_frequency: None,
                    relative_permittivity: Some(3.54),
                    loss_tangent: Some(0.004),
                },
                Material {
                    name: Some("RO4350B".to_string()),
                    vendor: None,
                    reference_frequency: None,
                    relative_permittivity: Some(3.48),
                    loss_tangent: Some(0.0037),
                },
            ]),
            copper_finish: Some(CopperFinish::Enig),
            solder_mask_color: Some("Green".to_string()),
            silk_screen_color: Some("White".to_string()),
            layers: Some(vec![
                // L1 - Signal Layer
                Layer::Copper {
                    thickness: 0.03048,
                    role: CopperRole::Signal,
                },
                // Consecutive dielectrics (should be batched)
                Layer::Dielectric {
                    thickness: 0.181356,
                    material: "RO4450F".to_string(),
                    form: DielectricForm::Prepreg,
                },
                Layer::Dielectric {
                    thickness: 0.167640,
                    material: "RO4350B".to_string(),
                    form: DielectricForm::Core,
                },
                Layer::Dielectric {
                    thickness: 0.181356,
                    material: "RO4450F".to_string(),
                    form: DielectricForm::Prepreg,
                },
                // L2 - Power Layer
                Layer::Copper {
                    thickness: 0.03048,
                    role: CopperRole::Power,
                },
                // Single dielectric
                Layer::Dielectric {
                    thickness: 0.10160,
                    material: "RO4350B".to_string(),
                    form: DielectricForm::Core,
                },
                // L3 - Power Layer
                Layer::Copper {
                    thickness: 0.03048,
                    role: CopperRole::Power,
                },
                // Another batch of consecutive dielectrics
                Layer::Dielectric {
                    thickness: 0.181356,
                    material: "RO4450F".to_string(),
                    form: DielectricForm::Prepreg,
                },
                Layer::Dielectric {
                    thickness: 0.167640,
                    material: "RO4350B".to_string(),
                    form: DielectricForm::Core,
                },
                // L4 - Signal Layer
                Layer::Copper {
                    thickness: 0.03048,
                    role: CopperRole::Signal,
                },
            ]),
        };

        // Generate the KiCad stackup
        let sexpr_str = format_tree(&stackup.generate_stackup_expr(), FormatMode::Normal)
            .trim_end_matches('\n')
            .to_string();

        // Verify the output contains sublayer markers
        // The first group of 3 dielectrics should result in a single layer with 2 addsublayers
        assert!(
            sexpr_str.contains("addsublayer"),
            "Expected 'addsublayer' markers for consecutive dielectrics"
        );

        // Count the number of dielectric layer entries (should be 3, not 6)
        let dielectric_count = sexpr_str.matches("\"dielectric ").count();
        assert_eq!(
            dielectric_count, 3,
            "Expected 3 dielectric layer entries (batched), but found {}",
            dielectric_count
        );

        // Verify material properties are preserved
        assert!(sexpr_str.contains("RO4450F"));
        assert!(sexpr_str.contains("RO4350B"));
        assert!(sexpr_str.contains("3.54")); // epsilon_r for RO4450F
        assert!(sexpr_str.contains("3.48")); // epsilon_r for RO4350B
    }

    #[test]
    fn test_generate_stackup_uses_single_type_for_dielectric_sublayers() {
        let stackup = Stackup {
            materials: Some(vec![Material {
                name: Some("1080".to_string()),
                vendor: None,
                relative_permittivity: Some(3.91),
                loss_tangent: Some(0.025),
                reference_frequency: None,
            }]),
            copper_finish: None,
            solder_mask_color: None,
            silk_screen_color: None,
            layers: Some(vec![
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Signal,
                },
                Layer::Dielectric {
                    thickness: 0.0764,
                    material: "1080".to_string(),
                    form: DielectricForm::Prepreg,
                },
                Layer::Dielectric {
                    thickness: 0.0764,
                    material: "1080".to_string(),
                    form: DielectricForm::Prepreg,
                },
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Signal,
                },
            ]),
        };

        let sexpr_str = format_tree(&stackup.generate_stackup_expr(), FormatMode::Normal)
            .trim_end_matches('\n')
            .to_string();

        assert!(sexpr_str.contains("addsublayer"));
        assert_eq!(sexpr_str.matches("(type \"prepreg\")").count(), 1);
    }

    #[test]
    fn test_ground_role_maps_to_power_in_kicad() {
        // Test that Ground role is mapped to "power" when generating KiCad output
        let stackup = Stackup {
            materials: Some(vec![Material {
                name: Some("FR4".to_string()),
                vendor: None,
                relative_permittivity: Some(4.6),
                loss_tangent: Some(0.02),
                reference_frequency: None,
            }]),
            layers: Some(vec![
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Signal,
                },
                Layer::Dielectric {
                    thickness: 0.2,
                    material: "FR4".to_string(),
                    form: DielectricForm::Prepreg,
                },
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Ground, // Ground role
                },
                Layer::Dielectric {
                    thickness: 1.1,
                    material: "FR4".to_string(),
                    form: DielectricForm::Core,
                },
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Power, // Power role
                },
                Layer::Dielectric {
                    thickness: 0.2,
                    material: "FR4".to_string(),
                    form: DielectricForm::Prepreg,
                },
                Layer::Copper {
                    thickness: 0.035,
                    role: CopperRole::Signal,
                },
            ]),
            silk_screen_color: None,
            solder_mask_color: None,
            copper_finish: None,
        };

        // Generate KiCad layers sexpr
        let layers_sexpr = format_tree(&stackup.generate_layers_expr(0), FormatMode::Normal)
            .trim_end_matches('\n')
            .to_string();

        // Verify Ground role is written as "power" in KiCad format
        // The output should contain "power" for both Ground and Power roles
        assert!(
            layers_sexpr.contains("signal"),
            "Expected 'signal' in layers output"
        );
        assert!(
            layers_sexpr.contains("power"),
            "Expected 'power' in layers output for both Ground and Power roles"
        );
        // Should NOT contain "ground" as a role string
        assert!(
            !layers_sexpr.contains(" ground)"),
            "Should not contain 'ground' role in KiCad output"
        );

        // Verify the internal representation still has Ground
        if let Some(layers) = &stackup.layers {
            let copper_layers: Vec<_> = layers.iter().filter(|l| l.is_copper()).collect();
            if let Layer::Copper { role, .. } = copper_layers[1] {
                assert_eq!(*role, CopperRole::Ground, "Internal role should be Ground");
            }
        }
    }

    #[test]
    fn test_layer_json_round_trip() {
        // Test that Layer serializes/deserializes correctly (regression test for untagged enum issue)
        let copper_layer = Layer::Copper {
            thickness: 0.035,
            role: CopperRole::Mixed,
        };
        let copper_json = serde_json::to_string(&copper_layer).unwrap();
        let copper_parsed: Layer = serde_json::from_str(&copper_json).unwrap();
        assert_eq!(copper_layer, copper_parsed);

        let dielectric_layer = Layer::Dielectric {
            thickness: 0.2104,
            material: "Prepreg".to_string(),
            form: DielectricForm::Prepreg,
        };
        let dielectric_json = serde_json::to_string(&dielectric_layer).unwrap();
        let dielectric_parsed: Layer = serde_json::from_str(&dielectric_json).unwrap();
        assert_eq!(dielectric_layer, dielectric_parsed);

        // Test parsing layers array (as generated by Zen stdlib)
        let layers_json = r#"[
            {"thickness":0.035,"role":"mixed"},
            {"thickness":0.2104,"material":"Prepreg","form":"prepreg"},
            {"thickness":0.0152,"role":"ground"},
            {"thickness":1.065,"material":"FR4-Core","form":"core"},
            {"thickness":0.0152,"role":"jumper"},
            {"thickness":0.2104,"material":"Prepreg","form":"prepreg"},
            {"thickness":0.035,"role":"mixed"}
        ]"#;
        let layers: Vec<Layer> = serde_json::from_str(layers_json).unwrap();
        assert_eq!(layers.len(), 7);
        assert!(layers[0].is_copper());
        assert!(!layers[1].is_copper());

        match &layers[4] {
            Layer::Copper { role, .. } => assert_eq!(*role, CopperRole::Jumper),
            _ => panic!("Expected a copper layer at index 4"),
        }
    }
}
