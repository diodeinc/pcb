//! The product model tree: misc/info, fonts, matrix, steps and their
//! headers, attribute lists, drill tools and user symbols.

use std::collections::{HashMap, HashSet};

use rayon::prelude::*;

use super::eda::{self, Side};
use super::features::{self, Mode};
use super::{Cx, Units};
use crate::sysattr::Kind;
use crate::text::{self, Array, Structured};

const LAYER_TYPES: &[&str] = &[
    "SIGNAL",
    "POWER_GROUND",
    "DIELECTRIC",
    "MIXED",
    "SOLDER_MASK",
    "SOLDER_PASTE",
    "SILK_SCREEN",
    "DRILL",
    "ROUT",
    "DOCUMENT",
    "COMPONENT",
    "MASK",
    "CONDUCTIVE_PASTE",
];

/// Layer subtypes and the base type each belongs to ("Layer Subtypes").
const SUBTYPES: &[(&str, &str)] = &[
    ("PUNCH", "ROUT"),
    ("BACKDRILL", "DRILL"),
    ("DUAL_DIAMETER", "DRILL"),
    ("EMBEDDED_R", "MASK"),
    ("EMBEDDED_C", "MASK"),
    ("CARBON_MASK", "CONDUCTIVE_PASTE"),
    ("SILVER_MASK", "CONDUCTIVE_PASTE"),
    ("AREA", "DOCUMENT"),
    ("DRAWING", "DOCUMENT"),
    ("BEND_AREA", "MASK"),
    ("FLEX_AREA", "MASK"),
    ("RIGID_AREA", "MASK"),
    ("IMMERSION_MASK", "MASK"),
    ("OSP_MASK", "MASK"),
    ("PLATING_MASK", "MASK"),
    ("STIFFENER", "MASK"),
    ("FR4_STIFFENER", "MASK"),
    ("METAL_STIFFENER", "MASK"),
    ("POLYIMIDE_STIFFENER", "MASK"),
    ("FILM_SHIELDING", "MASK"),
    ("METAL_SHIELDING", "MASK"),
    ("PSA", "MASK"),
    ("MIXED_FLEX", "MIXED"),
    ("PG_FLEX", "POWER_GROUND"),
    ("SIGNAL_FLEX", "SIGNAL"),
    ("COVERCOAT", "SOLDER_MASK"),
    ("COVERLAY", "SOLDER_MASK"),
    ("LIQUID_PHOTO_IMAGEABLE", "SOLDER_MASK"),
    ("WIRE_BONDING", "MASK"),
];

/// One LAYER row of the matrix.
#[derive(Debug, Clone)]
pub(crate) struct Layer {
    /// Lower case, as on disk.
    pub name: String,
    pub kind: String,
    pub context: String,
    pub polarity: String,
}

impl Layer {
    pub fn is_board(&self) -> bool {
        self.context == "BOARD" && !matches!(self.kind.as_str(), "DRILL" | "ROUT")
    }
}

pub(crate) fn check(cx: &mut Cx) {
    check_info(cx);
    check_attr_defs(cx);
    if cx.job.file("fonts/standard").is_none() {
        cx.error(
            "missing-file",
            "fonts/standard",
            None,
            "the standard font file is mandatory".into(),
        );
    }
    if let Some(file) = cx.job.file("misc/attrlist") {
        attrlist(cx, file, "product model");
    }
    if let Some(file) = cx.job.file("misc/metadata.xml") {
        let text = cx.text(file);
        if !text.contains("<metadata") || !text.contains("</metadata>") {
            cx.error(
                "metadata-syntax",
                &file.path,
                None,
                "misc/metadata.xml must contain a <metadata> root element".into(),
            );
        }
    }
    let Some((steps, layers, matrix_layer_ids)) = check_matrix(cx) else {
        return;
    };
    for step in &steps {
        check_step(cx, step, &steps, &layers, &matrix_layer_ids);
    }
    check_symbols(cx);
    check_max_uid(cx);
}

fn check_info(cx: &mut Cx) {
    let path = "misc/info";
    let Some(file) = cx.job.file(path) else {
        cx.error("missing-file", path, None, "misc/info is mandatory".into());
        return;
    };
    let text = cx.text(file);
    let info = text::structured(&text);
    syntax(cx, path, &info);
    let major = info.get("ODB_VERSION_MAJOR");
    match major.map(|f| (f, text::index(&f.value))) {
        Some((_, Some(major))) => cx.v8 = major >= 8,
        Some((field, None)) => {
            let message = format!("ODB_VERSION_MAJOR `{}` is not a number", field.value);
            cx.error("info-version", path, Some(field.line), message);
        }
        None => cx.warn(
            "info-version",
            path,
            None,
            "ODB_VERSION_MAJOR is missing, so readers must guess the format version".into(),
        ),
    }
    if let Some(minor) = info.get("ODB_VERSION_MINOR")
        && text::index(&minor.value).is_none()
    {
        let message = format!("ODB_VERSION_MINOR `{}` is not a number", minor.value);
        cx.error("info-version", path, Some(minor.line), message);
    }
    match info.get("UNITS").map(|f| (f.line, f.value.as_str())) {
        Some((_, "MM")) => cx.default_units = Units::Mm,
        Some((_, "INCH")) => cx.default_units = Units::Inch,
        Some((line, other)) => {
            let message = format!("UNITS must be MM or INCH, not `{other}`");
            cx.error("units-invalid", path, Some(line), message);
        }
        None if cx.v8 => cx.error(
            "units-missing",
            path,
            None,
            "misc/info must set the model's default UNITS".into(),
        ),
        None => {}
    }
    match info.get("PRODUCT_MODEL_NAME") {
        Some(field) => cx.name(path, Some(field.line), "product model", &field.value),
        None => {
            let also = if info.get("JOB_NAME").is_some() {
                " (it has the older JOB_NAME)"
            } else {
                ""
            };
            cx.warn(
                "info-product-model-name",
                path,
                None,
                format!(
                    "PRODUCT_MODEL_NAME is missing{also}; some readers then have no model name"
                ),
            );
        }
    }
    for key in ["CREATION_DATE", "SAVE_DATE"] {
        if let Some(field) = info.get(key)
            && !is_timestamp(&field.value)
        {
            let message = format!("{key} `{}` is not yyyymmdd.hhmmss", field.value);
            cx.warn("info-date", path, Some(field.line), message);
        }
    }
    if let Some(max_uid) = info.get("MAX_UID").filter(|f| !f.value.is_empty())
        && text::index(&max_uid.value).is_none()
    {
        let message = format!("MAX_UID `{}` is not a non-negative integer", max_uid.value);
        cx.error("max-uid", path, Some(max_uid.line), message);
    }
}

fn is_timestamp(value: &str) -> bool {
    let b = value.as_bytes();
    if b.len() != 15
        || b[8] != b'.'
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| i == 8 || c.is_ascii_digit())
    {
        return false;
    }
    let pair = |i: usize| (b[i] - b'0') * 10 + (b[i + 1] - b'0');
    (1..=12).contains(&pair(4))
        && (1..=31).contains(&pair(6))
        && pair(9) <= 23
        && pair(11) <= 59
        && pair(13) <= 59
}

/// Read `misc/sysattr`, `misc/sysattr.*` and `misc/userattr` attribute
/// definitions so vendor-declared system attributes and user attributes are
/// recognized and type-checked.
fn check_attr_defs(cx: &mut Cx) {
    let files: Vec<&crate::job::JobFile> = cx
        .job
        .files()
        .filter(|f| {
            let lower = f.path.to_ascii_lowercase();
            lower == "misc/userattr"
                || lower == "misc/sysattr"
                || (lower.starts_with("misc/sysattr.") && !lower.ends_with(".sum"))
        })
        .collect();
    for file in files {
        let text = cx.text(file);
        let parsed = text::structured(&text);
        syntax(cx, &file.path, &parsed);
        let is_sys = file.path.to_ascii_lowercase().starts_with("misc/sysattr");
        for array in &parsed.arrays {
            let kind = match array.name.to_ascii_uppercase().as_str() {
                "BOOLEAN" => Kind::Boolean,
                "INTEGER" => Kind::Integer,
                "FLOAT" => Kind::Float,
                "TEXT" => Kind::Text,
                "OPTION" => Kind::Option,
                other => {
                    let message = format!("`{other}` is not a valid attribute type");
                    cx.error("attr-def", &file.path, Some(array.line), message);
                    continue;
                }
            };
            let Some(name) = field_entry(array, "NAME") else {
                cx.error(
                    "attr-def",
                    &file.path,
                    field_line(array, "NAME"),
                    "attribute definition has no NAME".into(),
                );
                continue;
            };
            if is_sys && !name.value.starts_with('.') {
                let message = format!("system attribute `{}` must start with `.`", name.value);
                cx.error("attr-def", &file.path, Some(name.line), message);
            } else if !is_sys {
                cx.name(&file.path, Some(name.line), "user attribute", &name.value);
            }
            cx.extra_attributes.insert(name.value.clone(), kind);
        }
    }
}

fn syntax(cx: &mut Cx, path: &str, parsed: &Structured) {
    for (line, problem) in &parsed.problems {
        cx.error("syntax", path, Some(*line), problem.clone());
    }
}

fn field_entry<'a>(array: &'a Array, key: &str) -> Option<&'a text::Field> {
    array.get(key).filter(|f| !f.value.is_empty())
}

fn field<'a>(array: &'a Array, key: &str) -> Option<&'a str> {
    field_entry(array, key).map(|f| f.value.as_str())
}

fn field_line(array: &Array, key: &str) -> Option<usize> {
    Some(array.get(key).map_or(array.line, |f| f.line))
}

fn check_matrix(cx: &mut Cx) -> Option<(Vec<String>, Vec<Layer>, HashSet<u32>)> {
    let path = "matrix/matrix";
    let Some(file) = cx.job.file(path) else {
        cx.error(
            "missing-file",
            path,
            None,
            "matrix/matrix is unreadable".into(),
        );
        return None;
    };
    let text = cx.text(file);
    let matrix = text::structured(&text);
    syntax(cx, path, &matrix);

    let mut steps = Vec::new();
    let mut columns = HashSet::new();
    for array in matrix.arrays("STEP") {
        let col_line = field_line(array, "COL");
        match field(array, "COL").and_then(text::index) {
            Some(col) if col >= 1 && columns.insert(col) => {}
            _ => cx.error(
                "matrix-step",
                path,
                col_line,
                "STEP COL must be a unique positive number".into(),
            ),
        }
        if let Some(id) = field_entry(array, "ID") {
            cx.id(path, id.line, &id.value);
        }
        let Some(name_field) = field_entry(array, "NAME") else {
            cx.error(
                "matrix-step",
                path,
                field_line(array, "NAME"),
                "STEP has no NAME".into(),
            );
            continue;
        };
        cx.name(path, Some(name_field.line), "step", &name_field.value);
        let name = name_field.value.to_ascii_lowercase();
        if steps.contains(&name) {
            let message = format!("step `{name}` is listed twice");
            cx.error("matrix-step", path, Some(name_field.line), message);
            continue;
        }
        steps.push(name);
    }
    if steps.is_empty() {
        cx.error("matrix-step", path, None, "the matrix has no STEP".into());
    }
    for on_disk in cx.job.subdirs("steps") {
        if !steps.contains(&on_disk) {
            let message = format!("steps/{on_disk} is not a matrix step, so readers ignore it");
            cx.warn("step-not-in-matrix", path, None, message);
        }
    }

    let mut layers: Vec<(Layer, usize, &Array)> = Vec::new();
    let mut rows = HashSet::new();
    let mut id_to_kind: HashMap<String, String> = HashMap::new();
    let mut layer_ids: HashSet<u32> = HashSet::new();
    for array in matrix.arrays("LAYER") {
        let row_line = field_line(array, "ROW");
        match field(array, "ROW").and_then(text::index) {
            Some(row) if row >= 1 && rows.insert(row) => {}
            _ => cx.error(
                "matrix-layer",
                path,
                row_line,
                "LAYER ROW must be a unique positive number".into(),
            ),
        }
        let context = field(array, "CONTEXT").unwrap_or("").to_string();
        if !matches!(context.as_str(), "BOARD" | "MISC") {
            let message = format!("CONTEXT must be BOARD or MISC, not `{context}`");
            cx.error(
                "matrix-context",
                path,
                field_line(array, "CONTEXT"),
                message,
            );
        }
        let kind = field(array, "TYPE").unwrap_or("").to_string();
        if !LAYER_TYPES.contains(&kind.as_str()) {
            let message = format!("`{kind}` is not a layer TYPE");
            cx.error("matrix-type", path, field_line(array, "TYPE"), message);
        }
        if let Some(id) = field_entry(array, "ID") {
            cx.id(path, id.line, &id.value);
            id_to_kind.insert(id.value.clone(), kind.clone());
            if let Some(uid) = text::index(&id.value).and_then(|v| u32::try_from(v).ok()) {
                layer_ids.insert(uid);
            }
        }
        let pol_line = field_line(array, "POLARITY");
        let polarity = field(array, "POLARITY").unwrap_or("");
        match polarity {
            "POSITIVE" => {}
            "NEGATIVE" if matches!(kind.as_str(), "SOLDER_MASK" | "MASK") => {
                let message = format!("{kind} layers must have POSITIVE polarity");
                cx.error("matrix-polarity", path, pol_line, message);
            }
            "NEGATIVE"
                if matches!(
                    kind.as_str(),
                    "COMPONENT" | "SILK_SCREEN" | "DRILL" | "ROUT" | "DOCUMENT"
                ) =>
            {
                let message = format!("{kind} layers should always have POSITIVE polarity");
                cx.warn("matrix-polarity", path, pol_line, message);
            }
            "NEGATIVE" => {}
            other => {
                let message = format!("POLARITY must be POSITIVE or NEGATIVE, not `{other}`");
                cx.error("matrix-polarity", path, pol_line, message);
            }
        }
        if let Some(sub) = field_entry(array, "ADD_TYPE") {
            match SUBTYPES.iter().find(|(name, _)| *name == sub.value) {
                None => {
                    let message = format!("`{}` is not a layer subtype", sub.value);
                    cx.warn("matrix-add-type", path, Some(sub.line), message);
                }
                Some((_, base)) if *base != kind => {
                    let message =
                        format!("subtype {} belongs to {base} layers, not {kind}", sub.value);
                    cx.warn("matrix-add-type", path, Some(sub.line), message);
                }
                Some(_) => {}
            }
        }
        if let Some(diel) = field_entry(array, "DIELECTRIC_TYPE") {
            if !matches!(diel.value.as_str(), "NONE" | "PREPREG" | "CORE") {
                let message = format!(
                    "DIELECTRIC_TYPE must be NONE, PREPREG or CORE, not `{}`",
                    diel.value
                );
                cx.error("matrix-dielectric", path, Some(diel.line), message);
            } else if diel.value != "NONE" && kind != "DIELECTRIC" {
                let message = format!(
                    "DIELECTRIC_TYPE={} applies only to DIELECTRIC layers, not {kind}",
                    diel.value
                );
                cx.warn("matrix-dielectric", path, Some(diel.line), message);
            }
        }
        if let Some(diel_name) = field_entry(array, "DIELECTRIC_NAME")
            && kind != "DIELECTRIC"
        {
            let message = format!("DIELECTRIC_NAME applies only to DIELECTRIC layers, not {kind}");
            cx.warn("matrix-dielectric", path, Some(diel_name.line), message);
        }
        if let Some(form) = field_entry(array, "FORM")
            && !matches!(form.value.as_str(), "RIGID" | "FLEX")
        {
            let message = format!("FORM must be RIGID or FLEX, not `{}`", form.value);
            cx.error("matrix-form", path, Some(form.line), message);
        }
        if let Some(color) = field_entry(array, "COLOR")
            && !text::index(&color.value).is_some_and(|v| v <= 999_999)
        {
            let message = format!(
                "COLOR `{}` must be 0 or RRGGBB (00-99 per channel)",
                color.value
            );
            cx.error("matrix-color", path, Some(color.line), message);
        }
        let Some(name_field) = field_entry(array, "NAME") else {
            cx.error(
                "matrix-layer",
                path,
                field_line(array, "NAME"),
                "LAYER has no NAME".into(),
            );
            continue;
        };
        cx.name(path, Some(name_field.line), "layer", &name_field.value);
        let name = name_field.value.to_ascii_lowercase();
        if layers.iter().any(|(l, _, _)| l.name == name) {
            let message = format!("layer `{name}` is listed twice");
            cx.error("matrix-layer", path, Some(name_field.line), message);
            continue;
        }
        if kind == "COMPONENT" && !matches!(name.as_str(), "comp_+_top" | "comp_+_bot") {
            let message =
                format!("COMPONENT layers must be named comp_+_top or comp_+_bot, not `{name}`");
            cx.error(
                "matrix-component-name",
                path,
                Some(name_field.line),
                message,
            );
        }
        if field(array, "ADD_TYPE") == Some("WIRE_BONDING")
            && !matches!(name.as_str(), "wire_bond_+_top" | "wire_bond_+_bot")
        {
            let message = format!(
                "WIRE_BONDING layers should be named wire_bond_+_top or wire_bond_+_bot, not `{name}`"
            );
            cx.warn("matrix-add-type", path, Some(name_field.line), message);
        }
        let row = field(array, "ROW").and_then(text::index).unwrap_or(0);
        layers.push((
            Layer {
                name,
                kind,
                context,
                polarity: polarity.to_string(),
            },
            row,
            array,
        ));
    }
    layers.sort_by_key(|(_, row, _)| *row);

    let board_rows: HashMap<String, usize> = layers
        .iter()
        .filter(|(l, _, _)| l.is_board())
        .map(|(l, row, _)| (l.name.clone(), *row))
        .collect();
    for (layer, _, array) in &layers {
        for key in ["REF", "CU_TOP", "CU_BOTTOM"] {
            let Some(ref_field) = field_entry(array, key) else {
                continue;
            };
            let source_ok = if key == "REF" {
                matches!(
                    layer.kind.as_str(),
                    "SOLDER_MASK" | "SOLDER_PASTE" | "SILK_SCREEN" | "MASK" | "CONDUCTIVE_PASTE"
                )
            } else {
                layer.kind == "DIELECTRIC"
            };
            if !source_ok {
                let message = format!("{key} is not legal on {} layers", layer.kind);
                cx.error("matrix-ref", path, Some(ref_field.line), message);
            }
            match id_to_kind.get(&ref_field.value) {
                None => {
                    let message = format!(
                        "{key}={} is not the ID of any matrix layer",
                        ref_field.value
                    );
                    cx.error("matrix-ref", path, Some(ref_field.line), message);
                }
                Some(target) if !matches!(target.as_str(), "SIGNAL" | "POWER_GROUND" | "MIXED") => {
                    let message = format!(
                        "{key}={} refers to a {target} layer; expected SIGNAL, POWER_GROUND or MIXED",
                        ref_field.value
                    );
                    cx.error("matrix-ref", path, Some(ref_field.line), message);
                }
                Some(_) => {}
            }
        }
        if !matches!(layer.kind.as_str(), "DRILL" | "ROUT") {
            continue;
        }
        let mut span = [None, None];
        for (slot, key) in ["START_NAME", "END_NAME"].iter().enumerate() {
            if let Some(span_field) = field_entry(array, key) {
                match board_rows.get(&span_field.value.to_ascii_lowercase()) {
                    Some(row) => span[slot] = Some(*row),
                    None => {
                        let message = format!("{key}={} is not a board layer", span_field.value);
                        cx.error("matrix-span", path, Some(span_field.line), message);
                    }
                }
            }
        }
        if let [Some(start), Some(end)] = span
            && start > end
        {
            cx.error(
                "matrix-span",
                path,
                field_line(array, "START_NAME"),
                "START_NAME is below END_NAME; spans run top to bottom, with direction in .drill_layer_direction".into(),
            );
        }
    }
    Some((
        steps,
        layers.into_iter().map(|(l, _, _)| l).collect(),
        layer_ids,
    ))
}

fn check_step(
    cx: &mut Cx,
    step: &str,
    steps: &[String],
    layers: &[Layer],
    matrix_layer_ids: &HashSet<u32>,
) {
    let base = format!("steps/{step}");
    check_stephdr(cx, &base, step, steps, layers);
    if let Some(file) = cx.job.file(&format!("{base}/attrlist")) {
        attrlist(cx, file, "step");
    }
    match cx.job.file(&format!("{base}/profile")) {
        Some(file) => {
            let text = cx.text(file);
            features::check(cx, &file.path, &text, Mode::StepProfile);
        }
        None => cx.warn(
            "profile-missing",
            &format!("{base}/profile"),
            None,
            "the step has no profile, which many operations need".into(),
        ),
    }
    if let Some(file) = cx.job.file(&format!("{base}/impedance.xml")) {
        let text = cx.text(file);
        if !text.contains("<Impedances") || !text.contains("</Impedances>") {
            cx.error(
                "impedance-syntax",
                &file.path,
                None,
                "impedance.xml must contain an <Impedances> root element".into(),
            );
        }
        for name in text.split("TraceLayerName=\"").skip(1) {
            let name = name.split('"').next().unwrap_or_default();
            if !layers.iter().any(|l| l.name.eq_ignore_ascii_case(name)) {
                cx.error(
                    "impedance-layer",
                    &file.path,
                    None,
                    format!("impedance descriptor names layer {name}, which is not in the matrix"),
                );
            }
        }
    }

    let mut counts = HashMap::new();
    let mut components = HashMap::new();
    let mut step_layer_ids = matrix_layer_ids.clone();
    let layer_bytes: usize = layers
        .iter()
        .filter_map(|l| cx.job.file(&format!("{base}/layers/{}/features", l.name)))
        .map(|f| f.data.len())
        .sum();
    let mut record = |(uid, layer_count, comp): LayerOutput| {
        if let Some(uid) = uid {
            step_layer_ids.insert(uid);
        }
        if let Some((name, summary)) = layer_count {
            counts.insert(name, summary);
        }
        if let Some((side, comp_layer)) = comp {
            components.insert(side, comp_layer);
        }
    };
    if layers.len() >= 2 && layer_bytes >= 128 * 1024 {
        let results: Vec<_> = pcb_ir::pool().install(|| {
            layers
                .par_iter()
                .map(|layer| {
                    let mut sub = cx.fork();
                    let out = check_layer(&mut sub, &base, layer);
                    (sub, out)
                })
                .collect()
        });
        for (sub, out) in results {
            cx.merge(sub);
            record(out);
        }
    } else {
        for layer in layers {
            record(check_layer(cx, &base, layer));
        }
    }
    for on_disk in cx.job.subdirs(&format!("{base}/layers")) {
        if !layers.iter().any(|l| l.name == on_disk) {
            let message = format!("layer directory `{on_disk}` is not a matrix layer");
            cx.warn(
                "layer-not-in-matrix",
                &format!("{base}/layers"),
                None,
                message,
            );
        }
    }
    eda::check_step(
        cx,
        &base,
        layers,
        &counts,
        &components,
        matrix_layer_ids,
        &step_layer_ids,
    );
}

type LayerOutput = (
    Option<u32>,
    Option<(String, usize)>,
    Option<(Side, eda::Components)>,
);

fn check_layer(cx: &mut Cx, base: &str, layer: &Layer) -> LayerOutput {
    let dir = format!("{base}/layers/{}", layer.name);
    if let Some(file) = cx.job.file(&format!("{dir}/attrlist")) {
        attrlist(cx, file, "layer");
    }
    let mut uid = None;
    let mut layer_count = None;
    match cx.job.file(&format!("{dir}/features")) {
        Some(file) => {
            let text = cx.text(file);
            uid = file_header_id(&text);
            layer_count = Some((
                layer.name.clone(),
                features::check(cx, &file.path, &text, Mode::Layer),
            ));
        }
        None if matches!(layer.kind.as_str(), "COMPONENT" | "DIELECTRIC") => {}
        None => cx.error(
            "missing-file",
            &format!("{dir}/features"),
            None,
            "every matrix layer must have a features file in every step".into(),
        ),
    }
    if let Some(file) = cx.job.file(&format!("{dir}/profile")) {
        let text = cx.text(file);
        features::check(cx, &file.path, &text, Mode::LayerProfile);
    }
    let mut comp = None;
    match layer.kind.as_str() {
        "DRILL" | "ROUT" => check_tools(cx, &dir, layer),
        "COMPONENT" => {
            let side = if layer.name == "comp_+_bot" {
                Side::Bottom
            } else {
                Side::Top
            };
            match cx.job.file(&format!("{dir}/components")) {
                Some(file) => {
                    let text = cx.text(file);
                    comp = Some((side, eda::read_components(cx, &file.path, &text)));
                }
                None => cx.error(
                    "missing-file",
                    &format!("{dir}/components"),
                    None,
                    "each component layer has a components file, even with no components".into(),
                ),
            }
        }
        _ => {}
    }
    (uid, layer_count, comp)
}

fn file_header_id(text: &str) -> Option<u32> {
    text::lines(text)
        .take(5)
        .find_map(|l| l.text.strip_prefix("ID="))
        .and_then(|v| text::index(v.trim()))
        .and_then(|v| u32::try_from(v).ok())
}

fn check_stephdr(cx: &mut Cx, base: &str, step: &str, steps: &[String], layers: &[Layer]) {
    let path = format!("{base}/stephdr");
    let Some(file) = cx.job.file(&path) else {
        cx.error(
            "missing-file",
            &path,
            None,
            "every matrix step must have a stephdr".into(),
        );
        return;
    };
    let path = &file.path;
    let text = cx.text(file);
    cx.units(path, &text);
    let header = text::structured(&text);
    syntax(cx, path, &header);
    for key in [
        "X_DATUM",
        "Y_DATUM",
        "X_ORIGIN",
        "Y_ORIGIN",
        "TOP_ACTIVE",
        "BOTTOM_ACTIVE",
        "RIGHT_ACTIVE",
        "LEFT_ACTIVE",
    ] {
        if let Some(f) = header.get(key).filter(|f| !f.value.is_empty()) {
            cx.number(path, f.line, key, &f.value);
        }
    }
    if let Some(f) = header.get("ID").filter(|f| !f.value.is_empty()) {
        cx.id(path, f.line, &f.value);
    }
    if let Some(f) = header
        .get("AFFECTING_BOM_CHANGED")
        .filter(|f| !f.value.is_empty())
        && !matches!(f.value.as_str(), "0" | "1")
    {
        let message = format!("AFFECTING_BOM_CHANGED must be 0 or 1, not `{}`", f.value);
        cx.error("stephdr-field", path, Some(f.line), message);
    }
    let mut repeats = Vec::new();
    for array in header.arrays("STEP-REPEAT") {
        let name_line = field_line(array, "NAME");
        match field(array, "NAME").map(str::to_ascii_lowercase) {
            Some(name) if name == step => cx.error(
                "step-repeat",
                path,
                name_line,
                "a step cannot repeat itself".into(),
            ),
            Some(name) if !steps.contains(&name) => {
                let message = format!("`{name}` is not a matrix step");
                cx.error("step-repeat", path, name_line, message);
            }
            Some(name) => repeats.push(name),
            None => cx.error(
                "step-repeat",
                path,
                name_line,
                "STEP-REPEAT has no NAME".into(),
            ),
        }
        for key in ["X", "Y", "DX", "DY"] {
            match field_entry(array, key) {
                Some(f) => {
                    cx.number(path, f.line, key, &f.value);
                }
                None => {
                    let message = format!("STEP-REPEAT has no {key}");
                    cx.error("step-repeat", path, field_line(array, key), message);
                }
            }
        }
        for key in ["NX", "NY"] {
            if !field(array, key)
                .and_then(text::index)
                .is_some_and(|n| n >= 1)
            {
                let message = format!("{key} must be a positive whole number");
                cx.error("step-repeat", path, field_line(array, key), message);
            }
        }
        match field_entry(array, "ANGLE") {
            Some(f) => cx.angle(path, f.line, "ANGLE", &f.value),
            None => cx.error(
                "step-repeat",
                path,
                field_line(array, "ANGLE"),
                "STEP-REPEAT has no ANGLE".into(),
            ),
        }
        for key in ["FLIP", "MIRROR"] {
            if let Some(f) = field_entry(array, key) {
                if !matches!(f.value.as_str(), "YES" | "NO") {
                    let message = format!("{key} must be YES or NO, not `{}`", f.value);
                    cx.error("step-repeat", path, Some(f.line), message);
                } else if key == "FLIP" && f.value == "YES" && !buildup_is_symmetrical(layers) {
                    cx.error(
                        "step-repeat-flip",
                        path,
                        Some(f.line),
                        "FLIP=YES requires a symmetrical layer buildup (types and polarities)"
                            .into(),
                    );
                }
            }
        }
    }
    if !repeats.is_empty() && repeat_cycle(cx, step, &repeats) {
        cx.error(
            "step-repeat",
            path,
            None,
            "step and repeat nesting is circular".into(),
        );
    }
}

fn buildup_is_symmetrical(layers: &[Layer]) -> bool {
    let board: Vec<&Layer> = layers.iter().filter(|l| l.is_board()).collect();
    let n = board.len();
    (0..n / 2).all(|i| {
        board[i].kind == board[n - 1 - i].kind && board[i].polarity == board[n - 1 - i].polarity
    })
}

/// Whether `step`'s nested steps lead back to it.
fn repeat_cycle(cx: &Cx, step: &str, children: &[String]) -> bool {
    let mut seen = HashSet::new();
    let mut pending: Vec<String> = children.to_vec();
    while let Some(next) = pending.pop() {
        if next == step {
            return true;
        }
        if !seen.insert(next.clone()) {
            continue;
        }
        if let Some(file) = cx.job.file(&format!("steps/{next}/stephdr")) {
            let header = text::structured(&String::from_utf8_lossy(&file.data));
            pending.extend(
                header
                    .arrays("STEP-REPEAT")
                    .filter_map(|a| field(a, "NAME").map(str::to_ascii_lowercase)),
            );
        }
    }
    false
}

/// An attrlist: `UNITS` and `name = value` lines.
fn attrlist(cx: &mut Cx, file: &crate::job::JobFile, entity: &str) {
    let path = &file.path;
    let text = cx.text(file);
    cx.units(path, &text);
    let list = text::structured(&text);
    syntax(cx, path, &list);
    for field in &list.fields {
        if field.key == "UNITS" {
            continue;
        }
        let kind = if field.key.starts_with('.') {
            cx.system_attribute(path, field.line, &field.key)
        } else {
            cx.name(path, Some(field.line), "user attribute", &field.key);
            cx.extra_attributes.get(&field.key).copied()
        };
        let Some(kind) = kind else {
            continue;
        };
        let value = field.value.trim_matches('"');
        if value.is_empty() {
            continue;
        }
        let bad = match kind {
            Kind::Boolean => !matches!(
                value.to_ascii_lowercase().as_str(),
                "yes" | "no" | "true" | "false"
            ),
            Kind::Integer => value
                .strip_prefix(['-', '+'])
                .map_or(text::index(value), text::index)
                .is_none(),
            Kind::Float => text::number(value).is_none(),
            Kind::Option => crate::sysattr::options(&field.key)
                .is_some_and(|opts| !opts.iter().any(|o| o.eq_ignore_ascii_case(value))),
            Kind::Text => false,
        };
        if bad {
            let message = format!(
                "{entity} attribute `{}` ({kind:?}) has value `{value}`",
                field.key
            );
            cx.error("attribute-value", path, Some(field.line), message);
        }
    }
}

fn check_tools(cx: &mut Cx, dir: &str, layer: &Layer) {
    let path = format!("{dir}/tools");
    let Some(file) = cx.job.file(&path) else {
        if layer.kind == "DRILL" {
            cx.warn(
                "tools-missing",
                &path,
                None,
                "drill layers carry their tool table in a tools file".into(),
            );
        }
        return;
    };
    let path = &file.path;
    let text = cx.text(file);
    let units = cx.units(path, &text);
    let tools = text::structured(&text);
    syntax(cx, path, &tools);
    if let Some(thickness) = tools.get("THICKNESS").filter(|f| !f.value.is_empty()) {
        cx.number(path, thickness.line, "THICKNESS", &thickness.value);
    }
    let mut numbers = HashSet::new();
    let mut implausible = Vec::new();
    for array in tools.arrays("TOOLS") {
        let num_line = field_line(array, "NUM");
        match field(array, "NUM").and_then(text::index) {
            Some(num) if numbers.insert(num) => {}
            _ => cx.error(
                "tools-num",
                path,
                num_line,
                "NUM must be a unique tool number".into(),
            ),
        }
        let kind = field(array, "TYPE").unwrap_or("");
        let legal2: &[&str] = match kind {
            "PLATED" => &["STANDARD", "PRESS_FIT"],
            "NON_PLATED" => &["STANDARD"],
            "VIA" => &["STANDARD", "PHOTO", "LASER"],
            other => {
                let message = format!("TYPE must be PLATED, NON_PLATED or VIA, not `{other}`");
                cx.error("tools-type", path, field_line(array, "TYPE"), message);
                &[]
            }
        };
        if let Some(kind2) = field_entry(array, "TYPE2")
            && !legal2.is_empty()
            && !legal2.contains(&kind2.value.as_str())
        {
            let message = format!(
                "TYPE2 for {kind} tools must be {}, not `{}`",
                legal2.join(" or "),
                kind2.value
            );
            cx.error("tools-type2", path, Some(kind2.line), message);
        }
        for key in ["MIN_TOL", "MAX_TOL", "FINISH_SIZE", "DRILL_SIZE"] {
            let Some(size_field) = field_entry(array, key) else {
                if key == "FINISH_SIZE" {
                    cx.warn(
                        "tools-size",
                        path,
                        field_line(array, key),
                        "FINISH_SIZE is missing; write -1 when it is unknown".into(),
                    );
                }
                continue;
            };
            let Some(size) = cx.number(path, size_field.line, key, &size_field.value) else {
                continue;
            };
            if matches!(key, "FINISH_SIZE" | "DRILL_SIZE") && size < 0.0 && size != -1.0 {
                cx.error(
                    "tools-size",
                    path,
                    Some(size_field.line),
                    format!("{key} must be non-negative or -1 (unknown), not {size}"),
                );
            }
            // Tool sizes are in microns or mils. The smallest drills are
            // about 50 µm (2 mil), so smaller positive values were written
            // in mm or inches.
            let floor = match units {
                Units::Mm => 25.0,
                Units::Inch => 1.0,
            };
            if matches!(key, "FINISH_SIZE" | "DRILL_SIZE") && size > 0.0 && size < floor {
                implausible.push((size_field.line, key, size));
            }
        }
    }
    if let Some(&(line, key, size)) = implausible.first() {
        let (expected, wrong) = match units {
            Units::Mm => ("microns", "mm"),
            Units::Inch => ("mils", "inches"),
        };
        let extra = implausible.len() - 1;
        let more = if extra > 0 {
            format!(" and {extra} more sizes look like {wrong}")
        } else {
            format!(" looks like {wrong}")
        };
        cx.warn(
            "tools-size-units",
            path,
            Some(line),
            format!("{key}={size}{more}; tool sizes are in {expected}"),
        );
    }
}

fn check_symbols(cx: &mut Cx) {
    for name in cx.job.subdirs("symbols") {
        let dir = format!("symbols/{name}");
        let path = format!("{dir}/features");
        cx.name(&path, None, "symbol", &name);
        if let Some(file) = cx.job.file(&format!("{dir}/attrlist")) {
            attrlist(cx, file, "symbol");
        }
        if let Some(file) = cx.job.file(&path) {
            let text = cx.text(file);
            features::check(cx, &file.path, &text, Mode::Symbol);
        }
    }
    let mut referenced: Vec<(String, (String, usize))> = cx.user_symbols.drain().collect();
    referenced.sort();
    for (name, (path, line)) in referenced {
        if cx.job.file(&format!("symbols/{name}/features")).is_none() {
            let message = format!(
                "user-defined symbol `{name}` has no symbols/{name}/features (or it is a malformed standard symbol)"
            );
            cx.error("symbol-missing", &path, Some(line), message);
        }
    }
}

fn check_max_uid(cx: &mut Cx) {
    let Some(file) = cx.job.file("misc/info") else {
        return;
    };
    let info = text::structured(&String::from_utf8_lossy(&file.data));
    let Some(max_uid) = info.get("MAX_UID") else {
        return;
    };
    if let (Some(declared), Some(highest)) = (text::index(&max_uid.value), cx.max_id)
        && (declared as u64) < u64::from(highest)
    {
        let message = format!("MAX_UID is {declared}, but ID {highest} is used");
        cx.warn("max-uid", "misc/info", Some(max_uid.line), message);
    }
}
