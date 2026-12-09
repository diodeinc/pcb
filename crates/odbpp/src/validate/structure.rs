//! The product model tree: misc/info, fonts, matrix, steps and their
//! headers, attribute lists, drill tools and user symbols.

use std::collections::{HashMap, HashSet};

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
}

impl Layer {
    pub fn is_board(&self) -> bool {
        self.context == "BOARD" && !matches!(self.kind.as_str(), "DRILL" | "ROUT")
    }
}

pub(crate) fn check(cx: &mut Cx) {
    check_info(cx);
    if cx.job.file("fonts/standard").is_none() {
        cx.error(
            "missing-file",
            "fonts/standard",
            None,
            "the standard font file is mandatory".into(),
        );
    }
    if let Some(file) = cx.job.file("misc/attrlist") {
        attrlist(cx, &file.path.clone(), "product model");
    }
    let Some((steps, layers)) = check_matrix(cx) else {
        return;
    };
    for step in &steps {
        check_step(cx, step, &steps, &layers);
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
    let text = cx.text(file).into_owned();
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
        Some(field) => {
            let (line, value) = (field.line, field.value.clone());
            cx.name(path, Some(line), "product model", &value);
        }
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
}

fn is_timestamp(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 15
        && b[8] == b'.'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 8 || c.is_ascii_digit())
}

fn syntax(cx: &mut Cx, path: &str, parsed: &Structured) {
    for (line, problem) in &parsed.problems {
        cx.error("syntax", path, Some(*line), problem.clone());
    }
}

fn field<'a>(array: &'a Array, key: &str) -> Option<&'a str> {
    array
        .get(key)
        .map(|f| f.value.as_str())
        .filter(|v| !v.is_empty())
}

fn check_matrix(cx: &mut Cx) -> Option<(Vec<String>, Vec<Layer>)> {
    let path = "matrix/matrix";
    let file = cx.job.file(path)?;
    let text = cx.text(file).into_owned();
    let matrix = text::structured(&text);
    syntax(cx, path, &matrix);

    let mut steps = Vec::new();
    let mut columns = HashSet::new();
    for array in matrix.arrays("STEP") {
        match field(array, "COL").and_then(text::index) {
            Some(col) if col >= 1 && columns.insert(col) => {}
            _ => cx.error(
                "matrix-step",
                path,
                Some(array.line),
                "STEP COL must be a unique positive number".into(),
            ),
        }
        if let Some(id) = array.get("ID").filter(|f| !f.value.is_empty()) {
            let (line, value) = (id.line, id.value.clone());
            cx.id(path, line, &value);
        }
        let Some(name) = field(array, "NAME") else {
            cx.error(
                "matrix-step",
                path,
                Some(array.line),
                "STEP has no NAME".into(),
            );
            continue;
        };
        cx.name(path, Some(array.line), "step", name);
        let name = name.to_ascii_lowercase();
        if steps.contains(&name) {
            let message = format!("step `{name}` is listed twice");
            cx.error("matrix-step", path, Some(array.line), message);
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

    let mut layers: Vec<(Layer, usize, Option<&Array>)> = Vec::new();
    let mut rows = HashSet::new();
    let mut ids = HashSet::new();
    for array in matrix.arrays("LAYER") {
        let line = Some(array.line);
        match field(array, "ROW").and_then(text::index) {
            Some(row) if row >= 1 && rows.insert(row) => {}
            _ => cx.error(
                "matrix-layer",
                path,
                line,
                "LAYER ROW must be a unique positive number".into(),
            ),
        }
        if let Some(id) = field(array, "ID") {
            ids.insert(id.to_string());
            cx.id(path, array.line, id);
        }
        let context = field(array, "CONTEXT").unwrap_or("").to_string();
        if !matches!(context.as_str(), "BOARD" | "MISC") {
            let message = format!("CONTEXT must be BOARD or MISC, not `{context}`");
            cx.error("matrix-context", path, line, message);
        }
        let kind = field(array, "TYPE").unwrap_or("").to_string();
        if !LAYER_TYPES.contains(&kind.as_str()) {
            let message = format!("`{kind}` is not a layer TYPE");
            cx.error("matrix-type", path, line, message);
        }
        let polarity = field(array, "POLARITY").unwrap_or("");
        match polarity {
            "POSITIVE" => {}
            "NEGATIVE" if matches!(kind.as_str(), "SOLDER_MASK" | "MASK") => {
                let message = format!("{kind} layers must have POSITIVE polarity");
                cx.error("matrix-polarity", path, line, message);
            }
            "NEGATIVE"
                if matches!(
                    kind.as_str(),
                    "COMPONENT" | "SILK_SCREEN" | "DRILL" | "ROUT" | "DOCUMENT"
                ) =>
            {
                let message = format!("{kind} layers should always have POSITIVE polarity");
                cx.warn("matrix-polarity", path, line, message);
            }
            "NEGATIVE" => {}
            other => {
                let message = format!("POLARITY must be POSITIVE or NEGATIVE, not `{other}`");
                cx.error("matrix-polarity", path, line, message);
            }
        }
        if let Some(sub) = field(array, "ADD_TYPE") {
            match SUBTYPES.iter().find(|(name, _)| *name == sub) {
                None => {
                    let message = format!("`{sub}` is not a layer subtype");
                    cx.warn("matrix-add-type", path, line, message);
                }
                Some((_, base)) if *base != kind => {
                    let message = format!("subtype {sub} belongs to {base} layers, not {kind}");
                    cx.warn("matrix-add-type", path, line, message);
                }
                Some(_) => {}
            }
        }
        if let Some(value) = field(array, "DIELECTRIC_TYPE")
            && !matches!(value, "NONE" | "PREPREG" | "CORE")
        {
            let message = format!("DIELECTRIC_TYPE must be NONE, PREPREG or CORE, not `{value}`");
            cx.error("matrix-dielectric", path, line, message);
        }
        if let Some(value) = field(array, "FORM")
            && !matches!(value, "RIGID" | "FLEX")
        {
            let message = format!("FORM must be RIGID or FLEX, not `{value}`");
            cx.error("matrix-form", path, line, message);
        }
        let Some(name) = field(array, "NAME") else {
            cx.error("matrix-layer", path, line, "LAYER has no NAME".into());
            continue;
        };
        cx.name(path, line, "layer", name);
        let name = name.to_ascii_lowercase();
        if layers.iter().any(|(l, _, _)| l.name == name) {
            let message = format!("layer `{name}` is listed twice");
            cx.error("matrix-layer", path, line, message);
            continue;
        }
        if kind == "COMPONENT" && !matches!(name.as_str(), "comp_+_top" | "comp_+_bot") {
            let message =
                format!("COMPONENT layers must be named comp_+_top or comp_+_bot, not `{name}`");
            cx.error("matrix-component-name", path, line, message);
        }
        let row = field(array, "ROW").and_then(text::index).unwrap_or(0);
        layers.push((
            Layer {
                name,
                kind,
                context,
            },
            row,
            Some(array),
        ));
    }
    layers.sort_by_key(|(_, row, _)| *row);

    let board_rows: HashMap<String, usize> = layers
        .iter()
        .filter(|(l, _, _)| l.is_board())
        .map(|(l, row, _)| (l.name.clone(), *row))
        .collect();
    for (layer, _, array) in &layers {
        let array = array.expect("every layer comes from an array");
        let line = Some(array.line);
        for key in ["REF", "CU_TOP", "CU_BOTTOM"] {
            if let Some(value) = field(array, key)
                && !ids.contains(value)
            {
                let message = format!("{key}={value} is not the ID of any matrix layer");
                cx.error("matrix-ref", path, line, message);
            }
        }
        if !matches!(layer.kind.as_str(), "DRILL" | "ROUT") {
            continue;
        }
        let mut span = [None, None];
        for (slot, key) in ["START_NAME", "END_NAME"].iter().enumerate() {
            if let Some(value) = field(array, key) {
                match board_rows.get(&value.to_ascii_lowercase()) {
                    Some(row) => span[slot] = Some(*row),
                    None => {
                        let message = format!("{key}={value} is not a board layer");
                        cx.error("matrix-span", path, line, message);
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
                line,
                "START_NAME is below END_NAME; spans run top to bottom, with direction in .drill_layer_direction".into(),
            );
        }
    }
    Some((steps, layers.into_iter().map(|(l, _, _)| l).collect()))
}

fn check_step(cx: &mut Cx, step: &str, steps: &[String], layers: &[super::structure::Layer]) {
    let base = format!("steps/{step}");
    check_stephdr(cx, &base, step, steps);
    if let Some(file) = cx.job.file(&format!("{base}/attrlist")) {
        attrlist(cx, &file.path.clone(), "step");
    }
    match cx.job.file(&format!("{base}/profile")) {
        Some(file) => {
            let path = file.path.clone();
            let text = cx.text(file).into_owned();
            features::check(cx, &path, &text, Mode::StepProfile);
        }
        None => cx.warn(
            "profile-missing",
            &format!("{base}/profile"),
            None,
            "the step has no profile, which many operations need".into(),
        ),
    }

    let mut counts = HashMap::new();
    let mut components = HashMap::new();
    for layer in layers {
        let dir = format!("{base}/layers/{}", layer.name);
        if let Some(file) = cx.job.file(&format!("{dir}/attrlist")) {
            attrlist(cx, &file.path.clone(), "layer");
        }
        match cx.job.file(&format!("{dir}/features")) {
            Some(file) => {
                let path = file.path.clone();
                let text = cx.text(file).into_owned();
                counts.insert(
                    layer.name.clone(),
                    features::check(cx, &path, &text, Mode::Layer),
                );
            }
            None if layer.kind == "COMPONENT" => {}
            None if layer.kind == "DIELECTRIC" => cx.warn(
                "missing-file",
                &format!("{dir}/features"),
                None,
                "matrix layers should have a features file in every step".into(),
            ),
            None => cx.error(
                "missing-file",
                &format!("{dir}/features"),
                None,
                "every matrix layer must have a features file in every step".into(),
            ),
        }
        if let Some(file) = cx.job.file(&format!("{dir}/profile")) {
            let path = file.path.clone();
            let text = cx.text(file).into_owned();
            features::check(cx, &path, &text, Mode::LayerProfile);
        }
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
                        let path = file.path.clone();
                        let text = cx.text(file).into_owned();
                        components.insert(side, eda::read_components(cx, &path, &text));
                    }
                    None => cx.error(
                        "missing-file",
                        &format!("{dir}/components"),
                        None,
                        "each component layer has a components file, even with no components"
                            .into(),
                    ),
                }
            }
            _ => {}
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
    eda::check_step(cx, &base, layers, &counts, &components);
}

fn check_stephdr(cx: &mut Cx, base: &str, step: &str, steps: &[String]) {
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
    let path = file.path.clone();
    let text = cx.text(file).into_owned();
    cx.units(&path, &text);
    let header = text::structured(&text);
    syntax(cx, &path, &header);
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
            let (line, value) = (f.line, f.value.clone());
            cx.number(&path, line, key, &value);
        }
    }
    if let Some(f) = header.get("ID").filter(|f| !f.value.is_empty()) {
        let (line, value) = (f.line, f.value.clone());
        cx.id(&path, line, &value);
    }
    for array in header.arrays("STEP-REPEAT") {
        let line = array.line;
        match field(array, "NAME").map(str::to_ascii_lowercase) {
            Some(name) if name == step => cx.error(
                "step-repeat",
                &path,
                Some(line),
                "a step cannot repeat itself".into(),
            ),
            Some(name) if !steps.contains(&name) => {
                let message = format!("`{name}` is not a matrix step");
                cx.error("step-repeat", &path, Some(line), message);
            }
            Some(_) => {}
            None => cx.error(
                "step-repeat",
                &path,
                Some(line),
                "STEP-REPEAT has no NAME".into(),
            ),
        }
        for key in ["X", "Y", "DX", "DY"] {
            match field(array, key) {
                Some(value) => {
                    cx.number(&path, line, key, value);
                }
                None => {
                    let message = format!("STEP-REPEAT has no {key}");
                    cx.error("step-repeat", &path, Some(line), message);
                }
            }
        }
        for key in ["NX", "NY"] {
            if !field(array, key)
                .and_then(text::index)
                .is_some_and(|n| n >= 1)
            {
                let message = format!("{key} must be a positive whole number");
                cx.error("step-repeat", &path, Some(line), message);
            }
        }
        match field(array, "ANGLE") {
            Some(angle) => cx.angle(&path, line, "ANGLE", angle),
            None => cx.error(
                "step-repeat",
                &path,
                Some(line),
                "STEP-REPEAT has no ANGLE".into(),
            ),
        }
        for key in ["FLIP", "MIRROR"] {
            if let Some(value) = field(array, key)
                && !matches!(value, "YES" | "NO")
            {
                let message = format!("{key} must be YES or NO, not `{value}`");
                cx.error("step-repeat", &path, Some(line), message);
            }
        }
    }
    let repeats: Vec<String> = header
        .arrays("STEP-REPEAT")
        .filter_map(|a| field(a, "NAME").map(str::to_ascii_lowercase))
        .collect();
    if repeat_cycle(cx, step, &repeats) {
        cx.error(
            "step-repeat",
            &path,
            None,
            "step and repeat nesting is circular".into(),
        );
    }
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
fn attrlist(cx: &mut Cx, path: &str, entity: &str) {
    let file = cx.job.file(path).expect("caller found the file");
    let text = cx.text(file).into_owned();
    cx.units(path, &text);
    let list = text::structured(&text);
    syntax(cx, path, &list);
    for field in &list.fields {
        if field.key == "UNITS" {
            continue;
        }
        if !field.key.starts_with('.') {
            cx.name(path, Some(field.line), "user attribute", &field.key);
            continue;
        }
        let Some(kind) = cx.system_attribute(path, field.line, &field.key) else {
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
                .strip_prefix('-')
                .map_or(text::index(value), text::index)
                .is_none(),
            Kind::Float => text::number(value).is_none(),
            Kind::Text | Kind::Option => false,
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
    let path = file.path.clone();
    let text = cx.text(file).into_owned();
    let units = cx.units(&path, &text);
    let tools = text::structured(&text);
    syntax(cx, &path, &tools);
    let mut numbers = HashSet::new();
    let mut implausible = Vec::new();
    for array in tools.arrays("TOOLS") {
        let line = Some(array.line);
        match field(array, "NUM").and_then(text::index) {
            Some(num) if numbers.insert(num) => {}
            _ => cx.error(
                "tools-num",
                &path,
                line,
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
                cx.error("tools-type", &path, line, message);
                &[]
            }
        };
        if let Some(kind2) = field(array, "TYPE2")
            && !legal2.is_empty()
            && !legal2.contains(&kind2)
        {
            let message = format!(
                "TYPE2 for {kind} tools must be {}, not `{kind2}`",
                legal2.join(" or ")
            );
            cx.error("tools-type2", &path, line, message);
        }
        for key in ["MIN_TOL", "MAX_TOL", "FINISH_SIZE", "DRILL_SIZE"] {
            let Some(value) = field(array, key) else {
                if key == "FINISH_SIZE" {
                    cx.warn(
                        "tools-size",
                        &path,
                        line,
                        "FINISH_SIZE is missing; write -1 when it is unknown".into(),
                    );
                }
                continue;
            };
            let Some(size) = cx.number(&path, array.line, key, value) else {
                continue;
            };
            // Tool sizes are in microns or mils. The smallest drills are
            // about 50 µm (2 mil), so smaller positive values were written
            // in mm or inches.
            let floor = match units {
                Units::Mm => 25.0,
                Units::Inch => 1.0,
            };
            if matches!(key, "FINISH_SIZE" | "DRILL_SIZE") && size > 0.0 && size < floor {
                implausible.push((array.line, key, size));
            }
        }
    }
    if let Some(&(line, key, size)) = implausible.first() {
        let (expected, wrong) = match units {
            Units::Mm => ("microns", "mm"),
            Units::Inch => ("mils", "inches"),
        };
        cx.warn(
            "tools-size-units",
            &path,
            Some(line),
            format!(
                "{key}={size} and {} more sizes look like {wrong}; tool sizes are in {expected}",
                implausible.len() - 1
            ),
        );
    }
}

fn check_symbols(cx: &mut Cx) {
    for name in cx.job.subdirs("symbols") {
        let path = format!("symbols/{name}/features");
        cx.name(&path, None, "symbol", &name);
        if let Some(file) = cx.job.file(&path) {
            let path = file.path.clone();
            let text = cx.text(file).into_owned();
            features::check(cx, &path, &text, Mode::Symbol);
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
    let highest = cx.ids.keys().max().copied();
    if let (Some(declared), Some(highest)) = (text::index(&max_uid.value), highest)
        && (declared as u64) < highest
    {
        let message = format!("MAX_UID is {declared}, but ID {highest} is used");
        cx.warn("max-uid", "misc/info", Some(max_uid.line), message);
    }
}
