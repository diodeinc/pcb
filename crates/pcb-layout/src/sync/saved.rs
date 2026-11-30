//! A library footprint file as KiCad 10 saves it, whatever wrote the file.
//!
//! [`as_saved`] does what `kicad-cli fp upgrade` of KiCad 10 does to a
//! `.kicad_mod` file: it reads what KiCad's parser reads, in every format
//! back to the `(module ...)` of KiCad 5, and writes what KiCad's writer
//! writes. Each rule here is one of KiCad's `PCB_IO_KICAD_SEXPR_PARSER` or
//! `PCB_IO_KICAD_SEXPR`, and the whole is checked against KiCad through
//! [`instantiate`](super::footprint::instantiate): placed on a board, the
//! file it returns and the file KiCad saves are the same footprint.
//!
//! One thing KiCad does is not done: it draws the outline of a text in a
//! font again, which only KiCad can.

use anyhow::{Context, Result, bail};
use pcb_sexpr::formatter::quote_string;
use pcb_sexpr::kicad::decode_embedded_payload;
use pcb_sexpr::kicad::footprint::embedded_file_checksum;
use pcb_sexpr::{Arena, Node};
use std::collections::BTreeSet;

use super::board::{FORMAT_VERSION, child, child_numbers, child_text, number, tag};
use super::footprint::{ATTR_ORDER, FIXED_LAYERS, angle_text, layer_id, mm, nm, rotate};

/// A footprint file as KiCad 10 saves it once it has loaded it.
pub fn as_saved(text: &str) -> Result<String> {
    let arena = Arena::new();
    let root = arena.parse(text).map_err(|e| anyhow::anyhow!("{e}"))?;
    let items = root.as_list().context("footprint is not a list")?;
    if !matches!(tag(root), Some("footprint" | "module")) {
        bail!("not a KiCad footprint: expected (footprint ...)");
    }
    let version = child(items, "version").and_then(|version| version.as_list()?.get(1)?.as_int());
    let version = version.unwrap_or(0);
    if version > FORMAT_VERSION {
        bail!("it is in KiCad format {version}, which is newer than KiCad 10's {FORMAT_VERSION}");
    }
    File { src: text, version }.footprint(items)
}

/// The formats after which KiCad reads a file differently.
mod since {
    /// A footprint without attributes is no longer a through-hole one.
    pub const ATTRIBUTES: i64 = 20200826;
    /// An overbar is `~{...}`, where it was `~...~`.
    pub const OVERBARS: i64 = 20210606;
    /// An arc is its start, middle and end, where it was its centre, start
    /// and angle.
    pub const ARCS: i64 = 20210926;
    /// A custom pad around a circle has its thermal spokes at 45 degrees.
    pub const ROUND_SPOKES: i64 = 20211015;
    /// A net tie says which of its pads it ties, where its tags said that
    /// it was one.
    pub const NET_TIES: i64 = 20220816;
    /// A field is shown unless it says otherwise, and a symbol's fields
    /// are the footprint's own.
    pub const FIELDS: i64 = 20230620;
    /// A margin of zero is zero, where it meant the board's margin.
    pub const ZERO_MARGINS: i64 = 20240202;
}

/// The children of a footprint in the order KiCad 10 writes them. `fp_`
/// stands for everything drawn, and `ki_fp_filters` for the property of
/// that name.
const ORDER: &[&str] = &[
    "layer",
    "descr",
    "tags",
    "property",
    "component_classes",
    "ki_fp_filters",
    "units",
    "solder_mask_margin",
    "solder_paste_margin",
    "solder_paste_margin_ratio",
    "clearance",
    "zone_connect",
    "attr",
    "stackup",
    "private_layers",
    "net_tie_pad_groups",
    "duplicate_pad_numbers_are_jumpers",
    "jumper_pad_groups",
    "fp_",
    "point",
    "pad",
    "zone",
    "group",
    "variant",
    "embedded_fonts",
    "embedded_files",
    "model",
];

/// The children of a pad in the order KiCad 10 writes them.
const PAD_ORDER: &[&str] = &[
    "at",
    "size",
    "rect_delta",
    "drill",
    "backdrill",
    "tertiary_drill",
    "front_post_machining",
    "back_post_machining",
    "property",
    "layers",
    "remove_unused_layers",
    "keep_end_layers",
    "zone_layer_connections",
    "roundrect_rratio",
    "chamfer_ratio",
    "chamfer",
    "net",
    "pinfunction",
    "pintype",
    "die_length",
    "die_delay",
    "solder_mask_margin",
    "solder_paste_margin",
    "solder_paste_margin_ratio",
    "clearance",
    "zone_connect",
    "thermal_bridge_width",
    "thermal_bridge_angle",
    "thermal_gap",
    "options",
    "primitives",
    "teardrops",
    "tenting",
    "uuid",
    "padstack",
];

/// The children of a zone in the order KiCad 10 writes them.
const ZONE_ORDER: &[&str] = &[
    "net",
    "locked",
    "layer",
    "layers",
    "uuid",
    "name",
    "hatch",
    "priority",
    "attr",
    "connect_pads",
    "min_thickness",
    "keepout",
    "placement",
    "fill",
    "property",
    "polygon",
    "filled_polygon",
];

/// The settings of how a zone is filled in the order KiCad 10 writes them.
const FILL_ORDER: &[&str] = &[
    "mode",
    "thermal_gap",
    "thermal_bridge_width",
    "smoothing",
    "radius",
    "island_removal_mode",
    "island_area_min",
    "hatch_thickness",
    "hatch_gap",
    "hatch_orientation",
    "hatch_smoothing_level",
    "hatch_smoothing_value",
    "hatch_border_algorithm",
    "hatch_min_hole_area",
];

/// The tags whose numbers are lengths, which KiCad keeps in nanometres.
const LENGTHS: &[&str] = &[
    "at",
    "xy",
    "start",
    "end",
    "mid",
    "center",
    "size",
    "width",
    "drill",
    "offset",
    "rect_delta",
    "radius",
    "thickness",
    "clearance",
    "min_thickness",
    "thermal_gap",
    "thermal_bridge_width",
    "solder_mask_margin",
    "solder_paste_margin",
    "die_length",
];

/// The tags whose arguments are text, which KiCad quotes: all of them, or
/// the first.
const ALL_QUOTED: &[&str] = &[
    "layer",
    "layers",
    "members",
    "private_layers",
    "net_tie_pad_groups",
];
const FIRST_QUOTED: &[&str] = &[
    "uuid",
    "name",
    "descr",
    "tags",
    "face",
    "checksum",
    "pinfunction",
    "pintype",
];

/// The four fields every footprint has.
const MANDATORY: &[&str] = &["Reference", "Value", "Datasheet", "Description"];

/// A number as KiCad writes it: without trailing zeros or an exponent, and
/// a `length` to the nanometre, where no zero is negative.
fn number_text(raw: &str, value: f64, length: bool) -> String {
    let decimals = raw.find('.').map_or(0, |point| raw.len() - point - 1);
    if raw.contains(['e', 'E']) || (length && (decimals > 6 || value == 0.0)) {
        return if length {
            mm(nm(value))
        } else {
            double_text(value)
        };
    }
    if decimals == 0 {
        return raw.to_string();
    }
    match raw.trim_end_matches('0').trim_end_matches('.') {
        "" | "-" => "0".to_string(),
        trimmed => trimmed.to_string(),
    }
}

/// A number that is not a length as KiCad writes one it has calculated: to
/// ten digits.
pub(super) fn double_text(value: f64) -> String {
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.to_string();
    }
    let trim = |text: String| text.trim_end_matches('0').trim_end_matches('.').to_string();
    if value.abs() <= 0.0001 {
        return trim(format!("{value:.16}"));
    }
    let exponent = format!("{value:.9e}");
    let exponent: i32 = exponent
        .split_once('e')
        .and_then(|(_, e)| e.parse().ok())
        .unwrap_or(0);
    trim(format!("{value:.*}", (9 - exponent).max(0) as usize))
}

/// Whether `(name)` or `(name yes)` says yes, as `(name no)` does not.
fn yes(list: &[Node<'_>]) -> bool {
    list.get(1).and_then(Node::as_sym) != Some("no")
}

/// `parts` in the order of their tags in `order`, each `(tag, text)`.
fn ordered(mut parts: Vec<(&str, String)>, order: &[&str]) -> Vec<String> {
    parts.sort_by_key(|(tag, _)| order.iter().position(|name| name == tag));
    parts.into_iter().map(|(_, text)| text).collect()
}

/// A text of a footprint: a field, or a text drawn on a layer.
#[derive(Default)]
struct Text {
    value: String,
    at: Option<String>,
    unlocked: bool,
    layer: Option<String>,
    /// What the text says of whether it is hidden.
    hide: Option<bool>,
    uuid: Option<String>,
    effects: Option<String>,
    render_cache: Option<String>,
}

impl Text {
    /// The text after `head`, on `layer` unless it says where it is.
    fn written(&self, head: &str, layer: &str, hidden: bool) -> String {
        let layer = format!("(layer \"{layer}\")");
        let parts = [
            Some(format!("({head} {}", self.value)),
            Some(self.at.clone().unwrap_or("(at 0 0 0)".to_string())),
            self.unlocked.then(|| "(unlocked yes)".to_string()),
            Some(self.layer.clone().unwrap_or(layer)),
            hidden.then(|| "(hide yes)".to_string()),
            self.uuid.clone(),
            Some(
                self.effects
                    .clone()
                    .unwrap_or("(effects (font (size 1.27 1.27)))".to_string()),
            ),
            self.render_cache.clone(),
        ];
        let parts: Vec<String> = parts.into_iter().flatten().collect();
        format!("{})", parts.join(" "))
    }
}

/// A footprint file in the format `version`.
struct File<'s> {
    src: &'s str,
    version: i64,
}

impl File<'_> {
    fn raw(&self, node: &Node<'_>) -> &str {
        &self.src[node.span().start..node.span().end]
    }

    /// An argument that is text, quoted.
    fn quoted(&self, node: &Node<'_>) -> String {
        match node.as_str() {
            Some(_) => self.raw(node).to_string(),
            None => quote_string(self.raw(node)),
        }
    }

    /// The tag and the arguments of a list as KiCad writes them, when it
    /// writes the list as it reads it: numbers without trailing zeros, text
    /// quoted, and a `tstamp` as the `uuid` it is.
    fn parts(&self, list: &[Node<'_>]) -> Vec<String> {
        let kind = list.first().and_then(Node::as_sym).unwrap_or("");
        let part = |(index, part): (usize, &Node<'_>)| {
            let raw = self.raw(part);
            let text = index > 0 && part.as_list().is_none() && part.as_str().is_none();
            if part.as_list().is_some() {
                self.emit(part)
            } else if index == 0 && kind == "tstamp" {
                "uuid".to_string()
            } else if text
                && raw != "knockout"
                && (ALL_QUOTED.contains(&kind)
                    || (index == 1 && (FIRST_QUOTED.contains(&kind) || kind == "tstamp")))
            {
                quote_string(raw)
            } else if let Some(value) = number(part).filter(|_| text) {
                let length = LENGTHS.contains(&kind) && !(kind == "at" && index == 3);
                number_text(raw, value, length)
            } else {
                raw.to_string()
            }
        };
        list.iter().enumerate().map(part).collect()
    }

    /// A node as KiCad writes it, when it writes it as it reads it.
    fn emit(&self, node: &Node<'_>) -> String {
        match node.as_list() {
            // The payload is text that only looks like atoms.
            Some(_) if tag(node) == Some("data") => self.raw(node).to_string(),
            Some(list) => format!("({})", self.parts(list).join(" ")),
            None => self.raw(node).to_string(),
        }
    }

    /// The list `node` under another `name`.
    fn named(&self, name: &str, node: &Node<'_>) -> String {
        let mut parts = self.parts(node.as_list().unwrap_or_default());
        if let Some(tag) = parts.first_mut() {
            *tag = name.to_string();
        }
        format!("({})", parts.join(" "))
    }

    fn footprint(&self, items: &[Node<'_>]) -> Result<String> {
        let name = items.get(1).context("footprint has no name")?;
        let mut out: Vec<(&str, String)> = Vec::new();
        let mut fields: Vec<(String, Text, bool)> = Vec::new();
        let mut attr: Option<Vec<&str>> = None;
        let mut net_tie = false;
        let mut pads = Vec::new();
        let hidden_fields = self.version < since::FIELDS;
        let field = |fields: &mut Vec<(String, Text, bool)>, name: &str, new: Text, merge| {
            let hidden = new.hide.unwrap_or(merge && hidden_fields);
            match fields.iter_mut().find(|(existing, ..)| existing == name) {
                // A field said again keeps what it does not say again.
                Some((_, old, was_hidden)) if merge => {
                    old.value = new.value;
                    old.unlocked |= new.unlocked;
                    old.at = new.at.or(old.at.take());
                    old.layer = new.layer.or(old.layer.take());
                    old.uuid = new.uuid.or(old.uuid.take());
                    old.effects = new.effects.or(old.effects.take());
                    old.render_cache = new.render_cache.or(old.render_cache.take());
                    *was_hidden = hidden;
                }
                Some(old) => *old = (name.to_string(), new, hidden),
                None => fields.push((name.to_string(), new, hidden)),
            }
        };
        for item in &items[2..] {
            // `locked` and `placed` are of a footprint on a board.
            let Some(list) = item.as_list() else { continue };
            let kind = tag(item).unwrap_or("");
            let first = list.get(1);
            let zero = first.and_then(number) == Some(0.0);
            match kind {
                // What a footprint in a library does not have, or a board
                // gives it, and what KiCad no longer has.
                "version" | "generator" | "generator_version" | "locked" | "placed" | "uuid"
                | "tstamp" | "tedit" | "at" | "path" | "sheetname" | "sheetfile"
                | "autoplace_cost90" | "autoplace_cost180" | "thermal_width" | "thermal_gap" => {}
                "descr" | "tags" => {
                    let text = first.and_then(Node::atom_text).unwrap_or_default();
                    net_tie |= kind == "tags" && text.starts_with("net tie");
                    if !text.is_empty() {
                        out.push((kind, self.emit(item)));
                    }
                }
                "property" => {
                    let name = first
                        .and_then(Node::atom_text)
                        .context("property has no name")?;
                    let value = list.get(2).context("property has no value")?;
                    let rest = &list[3..];
                    match name.as_ref() {
                        "ki_fp_filters" => {
                            let filters =
                                format!("(property ki_fp_filters {})", self.quoted(value));
                            out.push(("ki_fp_filters", filters));
                        }
                        // A footprint does not say which footprint it is.
                        "Footprint" => {}
                        // What a symbol said of itself.
                        "ki_keywords" | "ki_locked" | "Sheetfile" | "Sheet file" | "Sheetname"
                        | "Sheet name"
                            if hidden_fields => {}
                        "ki_description" if hidden_fields => {
                            let text = Text {
                                value: self.quoted(value),
                                hide: Some(true),
                                ..Default::default()
                            };
                            field(&mut fields, "Description", text, true);
                        }
                        name => field(&mut fields, name, self.text(value, rest, false)?, true),
                    }
                }
                "fp_text" => {
                    let role = first.and_then(Node::as_sym).context("text has no kind")?;
                    let rest = &list[2..];
                    let rest = match rest.first().map(|part| self.raw(part)) {
                        Some("locked") => &rest[1..],
                        _ => rest,
                    };
                    let (value, rest) = rest.split_first().context("text has no value")?;
                    let text = self.text(value, rest, true)?;
                    let user = fields
                        .iter()
                        .filter(|(name, ..)| !MANDATORY.contains(&name.as_str()));
                    match role {
                        "reference" => field(&mut fields, "Reference", text, false),
                        "value" => field(&mut fields, "Value", text, false),
                        // A text that is not shown is a field without a name.
                        "user" if text.hide == Some(true) => {
                            let name = format!("Field{}", MANDATORY.len() + user.count());
                            field(&mut fields, &name, text, false);
                        }
                        "user" => out.push(("fp_", text.written("fp_text user", "F.SilkS", false))),
                        _ => bail!("KiCad does not read a text that is a {role}"),
                    }
                }
                "solder_mask_margin"
                | "solder_paste_margin"
                | "solder_paste_margin_ratio"
                | "solder_paste_ratio"
                | "clearance"
                    if zero && self.version < since::ZERO_MARGINS => {}
                "solder_paste_ratio" => {
                    let ratio = self.named("solder_paste_margin_ratio", item);
                    out.push(("solder_paste_margin_ratio", ratio));
                }
                "zone_connect" if first.and_then(Node::as_int) == Some(-1) => {}
                "attr" => {
                    let tokens =
                        list[1..]
                            .iter()
                            .filter_map(Node::as_sym)
                            .flat_map(|token| match token {
                                "virtual" => vec!["exclude_from_pos_files", "exclude_from_bom"],
                                token => vec![token],
                            });
                    attr.get_or_insert_default().extend(tokens);
                }
                "fp_line" | "fp_rect" | "fp_circle" | "fp_arc" | "fp_poly" | "fp_curve" => {
                    out.push(("fp_", self.shape(item, false)?));
                }
                "fp_text_box" if child(list, "knockout").is_none() => {
                    // Before the drawn text of a font, which comes last.
                    let cache = list
                        .iter()
                        .position(|part| tag(part) == Some("render_cache"));
                    let mut parts = self.parts(list);
                    parts.insert(cache.unwrap_or(parts.len()), "(knockout no)".to_string());
                    out.push(("fp_", format!("({})", parts.join(" "))));
                }
                "fp_text_box" | "table" | "image" | "barcode" | "dimension" => {
                    out.push(("fp_", self.emit(item)));
                }
                "pad" => {
                    let (number, text) = self.pad(list)?;
                    pads.push(number);
                    out.push((kind, text));
                }
                "zone" => out.push((kind, self.zone(list)?)),
                "group" => out.push((kind, self.group(list)?)),
                "model" => out.extend(self.model(list).map(|text| (kind, text))),
                "embedded_files" => {
                    let files: Result<Vec<String>> = list[1..]
                        .iter()
                        .map(|file| match tag(file) {
                            Some("file") => self.file(file),
                            _ => Ok(self.emit(file)),
                        })
                        .collect();
                    out.push((kind, format!("(embedded_files {})", files?.join(" "))));
                }
                _ if ORDER.contains(&kind) => out.push((kind, self.emit(item))),
                _ => bail!("KiCad 10 does not read a `{kind}` in a footprint"),
            }
        }

        // Every footprint has the four, of which it shows the first two.
        for (index, name) in MANDATORY.iter().enumerate() {
            if !fields.iter().any(|(existing, ..)| existing == name) {
                let empty = Text {
                    value: "\"\"".to_string(),
                    ..Default::default()
                };
                fields.insert(
                    index.min(fields.len()),
                    (name.to_string(), empty, index > 1),
                );
            }
        }
        for (name, text, hidden) in &fields {
            let layer = if name == "Reference" {
                "F.SilkS"
            } else {
                "F.Fab"
            };
            let head = format!("property {}", quote_string(name));
            out.push(("property", text.written(&head, layer, *hidden)));
        }
        // Without attributes, a footprint was a through-hole one.
        let mut attr = attr.unwrap_or_default();
        let kinds = ["allow_missing_courtyard", "allow_soldermask_bridges"];
        if self.version < since::ATTRIBUTES && attr.iter().all(|token| kinds.contains(token)) {
            attr.push("through_hole");
        }
        attr.sort_by_key(|token| ATTR_ORDER.iter().position(|o| o == token));
        attr.dedup();
        if !attr.is_empty() {
            out.push(("attr", format!("(attr {})", attr.join(" "))));
        }
        if self.version < since::NET_TIES && net_tie && !pads.is_empty() {
            let group = quote_string(&pads.join(", "));
            out.push((
                "net_tie_pad_groups",
                format!("(net_tie_pad_groups {group})"),
            ));
        }
        for setting in ["duplicate_pad_numbers_are_jumpers", "embedded_fonts"] {
            if !out.iter().any(|(kind, _)| *kind == setting) {
                out.push((setting, format!("({setting} no)")));
            }
        }
        Ok(format!(
            "(footprint {} (version {FORMAT_VERSION}) (generator \"pcbnew\") {})",
            self.quoted(name),
            ordered(out, ORDER).join(" ")
        ))
    }

    /// The text with the `value` that `parts` describe. One `drawn` on a
    /// layer names the reference and the value it shows as `%R` and `%V`
    /// in an old file.
    fn text(&self, value: &Node<'_>, parts: &[Node<'_>], drawn: bool) -> Result<Text> {
        let mut text = Text::default();
        for part in parts {
            let Some(list) = part.as_list() else {
                // `hide` after the layer; `locked` is of a text on a board.
                text.hide = text.hide.or((self.raw(part) == "hide").then_some(true));
                continue;
            };
            match tag(part).unwrap_or("") {
                "at" => {
                    let numbers: Vec<&Node<'_>> =
                        list[1..].iter().filter(|n| number(n).is_some()).collect();
                    let (x, y) = (numbers.first(), numbers.get(1));
                    let (x, y) = x.zip(y).context("text has no position")?;
                    let angle = numbers
                        .get(2)
                        .and_then(|angle| number(angle))
                        .unwrap_or(0.0);
                    let length = |node: &Node<'_>| {
                        number_text(self.raw(node), number(node).unwrap_or(0.0), true)
                    };
                    let angle = angle_text(angle.rem_euclid(360.0));
                    text.at = Some(format!("(at {} {} {angle})", length(x), length(y)));
                    text.unlocked |= list.iter().any(|flag| flag.as_sym() == Some("unlocked"));
                }
                "unlocked" => text.unlocked = yes(list),
                "layer" => text.layer = Some(self.emit(part)),
                "hide" => text.hide = Some(yes(list)),
                "uuid" | "tstamp" => text.uuid = Some(self.emit(part)),
                "effects" => {
                    let (effects, hide) = self.effects(list);
                    text.effects = Some(effects);
                    text.hide = hide.or(text.hide);
                }
                "render_cache" => text.render_cache = Some(self.emit(part)),
                "locked" => {}
                kind => bail!("KiCad 10 does not read a `{kind}` in a text"),
            }
        }
        let written = value.atom_text().context("text has no value")?;
        let mut shown = written.to_string();
        if drawn {
            shown = shown
                .replace("%V", "${VALUE}")
                .replace("%R", "${REFERENCE}");
        }
        if self.version < since::OVERBARS && text.effects.is_some() {
            shown = overbar(&shown);
        }
        text.value = match value.as_str() {
            Some(_) if shown == written => self.raw(value).to_string(),
            _ => quote_string(&shown),
        };
        Ok(text)
    }

    /// How a text is drawn, and whether that says it is hidden, as an old
    /// file can.
    fn effects(&self, list: &[Node<'_>]) -> (String, Option<bool>) {
        let mut font: Vec<(&str, String)> = Vec::new();
        let mut justify = Vec::new();
        let mut rest = Vec::new();
        let mut hide = None;
        for part in &list[1..] {
            let own = part.as_list().unwrap_or_default();
            match tag(part) {
                Some("font") => {
                    for setting in &own[1..] {
                        // `bold` and `italic` were said by a word alone.
                        let kind = tag(setting).unwrap_or(self.raw(setting));
                        let set = setting.as_list().is_none_or(yes);
                        match kind {
                            "bold" | "italic" if set => font.push((kind, format!("({kind} yes)"))),
                            "bold" | "italic" => {}
                            _ => font.push((kind, self.emit(setting))),
                        }
                    }
                }
                Some("justify") => justify.extend(own[1..].iter().filter_map(Node::as_sym)),
                Some("hide") => hide = Some(yes(own)),
                None if self.raw(part) == "hide" => hide = Some(true),
                _ => rest.push(self.emit(part)),
            }
        }
        // A text without a size has the size KiCad 5 gave one.
        if !font.iter().any(|(kind, _)| *kind == "size") {
            font.push(("size", "(size 1.524 1.524)".to_string()));
        }
        const FONT: &[&str] = &[
            "face",
            "size",
            "line_spacing",
            "thickness",
            "bold",
            "italic",
        ];
        const JUSTIFY: &[&str] = &["left", "right", "top", "bottom", "mirror"];
        let mut out = format!("(effects (font {})", ordered(font, FONT).join(" "));
        justify.sort_by_key(|side| JUSTIFY.iter().position(|j| j == side));
        if !justify.is_empty() {
            out.push_str(&format!(" (justify {})", justify.join(" ")));
        }
        for part in rest {
            out.push(' ');
            out.push_str(&part);
        }
        out.push(')');
        (out, hide)
    }

    /// A shape of a footprint, or one a custom pad is made of, which is a
    /// `primitive`.
    fn shape(&self, node: &Node<'_>, primitive: bool) -> Result<String> {
        let list = node.as_list().context("shape is not a list")?;
        let kind = tag(node).unwrap_or("");
        let form = kind.get(3..).unwrap_or("");
        if !matches!(form, "line" | "rect" | "circle" | "arc" | "poly" | "curve") {
            // The box of a pad's number and the template of its spokes.
            return Ok(self.emit(node));
        }
        const KNOWN: &[&str] = &[
            "start",
            "end",
            "mid",
            "center",
            "pts",
            "radius",
            "angle",
            "width",
            "stroke",
            "fill",
            "layer",
            "layers",
            "solder_mask_margin",
            "net",
            "uuid",
            "tstamp",
            "status",
            "locked",
        ];
        if let Some(other) = list[1..]
            .iter()
            .filter_map(tag)
            .find(|t| !KNOWN.contains(t))
        {
            bail!("KiCad 10 does not read a `{other}` in a `{kind}`");
        }
        let part = |name: &str| child(list, name).with_context(|| format!("{kind} has no {name}"));
        let point = |name: &str| -> Result<(i64, i64)> {
            let xy = child_numbers(list, name);
            let (x, y) = xy
                .first()
                .zip(xy.get(1))
                .with_context(|| format!("{kind} has no {name}"))?;
            Ok((nm(*x), nm(*y)))
        };

        let stroke = child(list, "stroke").and_then(|stroke| stroke.as_list());
        let stroke = stroke.unwrap_or_default();
        let width = if stroke.is_empty() { list } else { stroke };
        let mut width = child_numbers(width, "width")
            .first()
            .map_or(0, |width| nm(*width));
        let fill = child(list, "fill").and_then(|fill| fill.as_list()?.get(1)?.as_sym());
        let filled = match fill {
            Some(fill) => !matches!(fill, "none" | "no"),
            // A file from before shapes said whether they are filled: a
            // rectangle or a circle without a line is, and a polygon that
            // is not the edge of the board.
            None => {
                (width == 0 && matches!(form, "rect" | "circle"))
                    || (form == "poly" && child_text(list, "layer") != Some("Edge.Cuts"))
            }
        };
        // Only what is filled can do without a line.
        if width <= 0 && !filled {
            width = 100_000;
        }

        let mut out = vec![kind.to_string()];
        match form {
            "line" | "rect" => out.extend([self.emit(part("start")?), self.emit(part("end")?)]),
            "circle" => out.extend([self.emit(part("center")?), self.emit(part("end")?)]),
            "arc" if self.version < since::ARCS => {
                // What is called its start is its centre, and its end its start.
                let angle = child_numbers(list, "angle");
                let angle = angle
                    .first()
                    .with_context(|| format!("{kind} has no angle"))?;
                let [start, mid, end] = old_arc(point("start")?, point("end")?, *angle);
                let xy = |name: &str, (x, y): (i64, i64)| format!("({name} {} {})", mm(x), mm(y));
                out.extend([xy("start", start), xy("mid", mid), xy("end", end)]);
            }
            "arc" => {
                // KiCad keeps an arc turning one way, and tells the ends of
                // one that turns the other way apart by its middle.
                let (start, end) = match reversed(point("start")?, point("mid")?, point("end")?) {
                    true => ("end", "start"),
                    false => ("start", "end"),
                };
                out.push(self.named("start", part(start)?));
                out.push(self.emit(part("mid")?));
                out.push(self.named("end", part(end)?));
            }
            "poly" => out.push(self.pts(part("pts")?, false)),
            _ => out.push(self.emit(part("pts")?)),
        }
        let radius = child_numbers(list, "radius")
            .first()
            .is_some_and(|radius| *radius > 0.0);
        if form == "rect" && radius {
            out.push(self.emit(part("radius")?));
        }
        if primitive {
            out.push(format!("(width {})", mm(width)));
        } else {
            let rest = stroke
                .iter()
                .skip(1)
                .filter(|part| tag(part) != Some("width"));
            let mut rest: Vec<(&str, String)> = rest
                .map(|part| (tag(part).unwrap_or(""), self.emit(part)))
                .collect();
            if !rest.iter().any(|(kind, _)| *kind == "type") {
                rest.push(("type", "(type solid)".to_string()));
            }
            let rest = ordered(rest, &["type"]).join(" ");
            out.push(format!("(stroke (width {}) {rest})", mm(width)));
        }
        if matches!(form, "rect" | "circle" | "poly") {
            let hatched = fill.filter(|fill| fill.ends_with("hatch"));
            out.push(match hatched.filter(|_| !primitive) {
                Some(hatch) => format!("(fill {hatch})"),
                None if filled && hatched.is_none() => "(fill yes)".to_string(),
                None => "(fill no)".to_string(),
            });
        }
        if !primitive {
            let kept = [
                "layer",
                "layers",
                "solder_mask_margin",
                "net",
                "uuid",
                "tstamp",
            ];
            for name in kept {
                out.extend(child(list, name).map(|part| self.emit(part)));
            }
        }
        Ok(format!("({})", out.join(" ")))
    }

    /// The corners of an outline, without one that repeats the one before
    /// it and, of a `closed` outline, without a last one on the first.
    fn pts(&self, pts: &Node<'_>, closed: bool) -> String {
        let at = |corner: &Node<'_>| {
            let xy = corner.as_list().filter(|_| tag(corner) == Some("xy"))?;
            Some((nm(number(xy.get(1)?)?), nm(number(xy.get(2)?)?)))
        };
        let mut kept: Vec<&Node<'_>> = Vec::new();
        for corner in pts.as_list().unwrap_or_default().iter().skip(1) {
            let repeats =
                at(corner).is_some() && kept.last().and_then(|last| at(last)) == at(corner);
            if !repeats {
                kept.push(corner);
            }
        }
        if let [first, .., last] = kept[..]
            && closed
            && kept.len() > 2
            && at(first).is_some()
            && at(first) == at(last)
        {
            kept.pop();
        }
        let corners: Vec<String> = kept.into_iter().map(|corner| self.emit(corner)).collect();
        format!("(pts {})", corners.join(" "))
    }

    /// A pad, and its number.
    fn pad(&self, list: &[Node<'_>]) -> Result<(String, String)> {
        let word = |index: usize| list.get(index).and_then(Node::as_sym);
        let kind = word(2).context("pad has no type")?;
        let shape = word(3).context("pad has no shape")?;
        // `locked` is of a pad on a board.
        let parts: Vec<&Node<'_>> = list
            .iter()
            .skip(4)
            .filter(|p| p.as_list().is_some())
            .collect();
        let args = |name: &str| -> &[Node<'_>] {
            let part = parts.iter().find(|part| tag(part) == Some(name));
            part.and_then(|part| part.as_list()?.get(1..))
                .unwrap_or_default()
        };
        let value = |name: &str| args(name).first().and_then(number);
        let mut out: Vec<(&str, String)> = Vec::new();

        if args("size")
            .iter()
            .filter_map(number)
            .any(|side| side <= 0.0)
        {
            bail!("KiCad does not read a pad without a size");
        }
        let layers: Vec<&str> = args("layers").iter().filter_map(Node::as_atom).collect();
        // A pad with no copper, or a hole that is not plated, has no number.
        let numbered = layers.iter().any(|layer| layer.ends_with(".Cu")) && kind != "np_thru_hole";
        let number_of = list.get(1).and_then(Node::atom_text).filter(|_| numbered);
        let number_of = number_of.unwrap_or_default();

        for part in &parts {
            let name = tag(part).unwrap_or("");
            let zero = value(name) == Some(0.0);
            match name {
                "layers" => out.push((name, layers_text(&layers, false)?)),
                // These are written below, from all that the pad says.
                "drill"
                | "roundrect_rratio"
                | "chamfer_ratio"
                | "chamfer"
                | "remove_unused_layers"
                | "keep_end_layers"
                | "options"
                | "primitives"
                | "thermal_bridge_angle"
                | "locked" => {}
                "solder_mask_margin"
                | "solder_paste_margin"
                | "solder_paste_margin_ratio"
                | "clearance"
                    if zero && self.version < since::ZERO_MARGINS => {}
                "die_length" | "die_delay" if zero => {}
                "zone_connect" if value(name) == Some(-1.0) => {}
                "thermal_width" => {
                    out.push((
                        "thermal_bridge_width",
                        self.named("thermal_bridge_width", part),
                    ));
                }
                "tstamp" => out.push(("uuid", self.emit(part))),
                // A pad that is not turned does not say so.
                "at" if args(name).get(2).and_then(number) == Some(0.0) => {
                    let straight = self.parts(part.as_list().unwrap_or_default());
                    out.push((name, format!("({})", straight[..3].join(" "))));
                }
                _ if PAD_ORDER.contains(&name) => out.push((name, self.emit(part))),
                _ => bail!("KiCad 10 does not read a `{name}` in a pad"),
            }
        }

        // Only a hole has a drill, and a plated one always.
        let drill = args("drill");
        let sizes: Vec<i64> = drill.iter().filter_map(number).map(nm).collect();
        let (mut across, mut along) = if kind == "thru_hole" { (1, 1) } else { (0, 0) };
        if matches!(kind, "thru_hole" | "np_thru_hole") {
            (across, along) = match sizes[..] {
                [] => (across, along),
                [size] => (size, size),
                [across, along, ..] => (across, along),
            };
        }
        let offset = child(drill, "offset");
        let offset = offset.filter(|offset| {
            let by = offset.as_list().unwrap_or_default();
            by.iter().filter_map(number).any(|by| by != 0.0)
        });
        if across > 0 || along > 0 || offset.is_some() {
            let parts = [
                drill
                    .iter()
                    .any(|part| part.as_sym() == Some("oval"))
                    .then(|| "oval".to_string()),
                (across > 0).then(|| mm(across)),
                (along > 0 && along != across).then(|| mm(along)),
                offset.map(|offset| self.emit(offset)),
            ];
            let parts: Vec<String> = parts.into_iter().flatten().collect();
            out.push(("drill", format!("(drill {})", parts.join(" "))));
        }

        // A plated hole says which of its layers keep their copper: all,
        // none that nothing connects to, or of those only the two ends.
        // Each of the two settings decides it, and the last one read wins.
        if kind == "thru_hole" {
            let (mut remove, mut keep_ends) = (false, false);
            for part in &parts {
                let set = part.as_list().is_some_and(yes);
                match tag(part) {
                    Some("remove_unused_layers") => (remove, keep_ends) = (set, false),
                    Some("keep_end_layers") => (remove, keep_ends) = (true, set),
                    _ => {}
                }
            }
            let word = |set: bool| if set { "yes" } else { "no" };
            let name = "remove_unused_layers";
            out.push((name, format!("({name} {})", word(remove))));
            if remove {
                out.push((
                    "keep_end_layers",
                    format!("(keep_end_layers {})", word(keep_ends)),
                ));
            }
        }

        // A pad with a corner cut off is a rounded rectangle, whatever it
        // says it is.
        const CORNERS: &[&str] = &["top_left", "top_right", "bottom_left", "bottom_right"];
        let cut = |corner: &&&str| args("chamfer").iter().any(|c| c.as_sym() == Some(**corner));
        let corners: Vec<&str> = CORNERS.iter().filter(cut).copied().collect();
        let chamfered = value("chamfer_ratio").is_some_and(|by| by > 0.0) || !corners.is_empty();
        let shape = if chamfered { "roundrect" } else { shape };
        let said = |name: &'static str, default: &str| {
            let said = parts.iter().find(|part| tag(part) == Some(name));
            let text = said.map_or(format!("({name} {default})"), |part| self.emit(part));
            (name, text)
        };
        if shape == "roundrect" {
            out.push(said("roundrect_rratio", "0.25"));
        }
        if chamfered {
            out.push(said("chamfer_ratio", "0.2"));
            out.push(("chamfer", format!("(chamfer {})", corners.join(" "))));
        }

        // The spokes of a round pad are at 45 degrees unless it says so,
        // and those of another at 90.
        let options = args("options");
        let option = |name: &str, default: &'static str| {
            let said = child(options, name).and_then(|option| option.as_list()?.get(1)?.as_sym());
            said.unwrap_or(default)
        };
        let anchor = option("anchor", "circle");
        let around_circle = shape == "custom" && anchor == "circle";
        let usual = if shape == "circle" || around_circle {
            45.0
        } else {
            90.0
        };
        let spokes = match value("thermal_bridge_angle") {
            Some(angle) => angle,
            None if around_circle && self.version < since::ROUND_SPOKES => 90.0,
            None => usual,
        };
        if spokes != usual {
            let name = "thermal_bridge_angle";
            out.push((name, format!("({name} {})", angle_text(spokes))));
        }

        if shape == "custom" {
            let clearance = option("clearance", "outline");
            out.push((
                "options",
                format!("(options (clearance {clearance}) (anchor {anchor}))"),
            ));
            let shapes = args("primitives")
                .iter()
                .filter(|shape| shape.as_list().is_some());
            let shapes: Result<Vec<String>> = shapes.map(|shape| self.shape(shape, true)).collect();
            out.push(("primitives", format!("(primitives {})", shapes?.join(" "))));
        }
        let text = format!(
            "(pad {} {kind} {shape} {})",
            quote_string(&number_of),
            ordered(out, PAD_ORDER).join(" ")
        );
        Ok((number_of.to_string(), text))
    }

    /// A zone of a footprint. A file from before KiCad 10 says of every
    /// zone that it has no net, and can name its layers with wildcards,
    /// which KiCad 10 lists. KiCad 10 says of every zone how it removes
    /// islands, and of every keepout that it places nothing.
    fn zone(&self, list: &[Node<'_>]) -> Result<String> {
        let mut out: Vec<(&str, String)> = Vec::new();
        for part in list[1..].iter().filter(|part| part.as_list().is_some()) {
            let own = part.as_list().unwrap_or_default();
            let first = own.get(1);
            match tag(part).unwrap_or("") {
                "net_name" | "filled_areas_thickness" | "fill_segments" => {}
                "net" if first.and_then(Node::as_int) == Some(0) => {}
                "name" if first.and_then(Node::as_atom) == Some("") => {}
                "priority" if first.and_then(Node::as_int) == Some(0) => {}
                "tstamp" => out.push(("uuid", self.emit(part))),
                "layer" | "layers" => {
                    let names: Vec<&str> = own[1..].iter().filter_map(Node::as_atom).collect();
                    out.push(("layer", layers_text(&names, true)?));
                }
                "polygon" => {
                    let pts = child(own, "pts").context("zone outline has no corners")?;
                    out.push(("polygon", format!("(polygon {})", self.pts(pts, true))));
                }
                "keepout" => {
                    out.push(("keepout", self.emit(part)));
                    if child(list, "placement").is_none() {
                        let nothing = "(placement (enabled no) (sheetname \"\"))";
                        out.push(("placement", nothing.to_string()));
                    }
                }
                "fill" => {
                    let filled = own[1..].iter().any(|word| word.as_sym() == Some("yes"));
                    let settings = own[1..].iter().filter(|setting| {
                        let polygons = setting.as_list().and_then(|mode| mode.get(1)?.as_sym());
                        match tag(setting) {
                            // Only a hatched zone says how it is filled.
                            Some("mode") => polygons == Some("hatch"),
                            Some(kind) => FILL_ORDER.contains(&kind),
                            None => false,
                        }
                    });
                    let mut settings: Vec<(&str, String)> = settings
                        .map(|setting| (tag(setting).unwrap_or(""), self.emit(setting)))
                        .collect();
                    // What KiCad 10 says of every zone, and of every hatched one.
                    let hatched = settings.iter().any(|(kind, _)| *kind == "mode");
                    let usual = [
                        ("island_removal_mode", "0", true),
                        ("hatch_border_algorithm", "hatch_thickness", hatched),
                        ("hatch_min_hole_area", "0.15", hatched),
                    ];
                    for (name, value, said) in usual {
                        if said && !settings.iter().any(|(kind, _)| *kind == name) {
                            settings.push((name, format!("({name} {value})")));
                        }
                    }
                    let mut fill = vec!["fill".to_string()];
                    fill.extend(filled.then(|| "yes".to_string()));
                    fill.extend(ordered(settings, FILL_ORDER));
                    out.push(("fill", format!("({})", fill.join(" "))));
                }
                kind if ZONE_ORDER.contains(&kind) => out.push((kind, self.emit(part))),
                kind => bail!("KiCad 10 does not read a `{kind}` in a zone"),
            }
        }
        // One layer or several, the layers are in one place.
        let order: Vec<&str> = ZONE_ORDER
            .iter()
            .filter(|kind| **kind != "layers")
            .copied()
            .collect();
        Ok(format!("(zone {})", ordered(out, &order).join(" ")))
    }

    /// A group, which an old file names by an `id`.
    fn group(&self, list: &[Node<'_>]) -> Result<String> {
        let name = list.get(1).context("group has no name")?;
        let mut out = vec!["group".to_string(), self.quoted(name)];
        for part in list[2..].iter().filter(|part| part.as_list().is_some()) {
            let id = part.as_list().and_then(|id| id.get(1));
            out.push(match (tag(part), id) {
                (Some("id" | "tstamp"), Some(id)) => format!("(uuid {})", self.quoted(id)),
                _ => self.emit(part),
            });
        }
        Ok(format!("({})", out.join(" ")))
    }

    /// A 3D model, or `None` for one without a file. KiCad says of every
    /// model where it is, how large and how turned. A file from before
    /// KiCad 5 says where it is in inches.
    fn model(&self, list: &[Node<'_>]) -> Option<String> {
        let name = list
            .get(1)
            .filter(|name| name.atom_text().is_some_and(|n| !n.is_empty()))?;
        let xyz = |name: &str, scale: Option<f64>, default: &str| {
            let numbers = child(list, name).and_then(|part| child(part.as_list()?, "xyz"));
            let numbers = numbers.and_then(|xyz| xyz.as_list()).unwrap_or_default();
            let numbers = numbers.iter().skip(1).filter_map(|node| {
                let value = number(node)?;
                Some(match scale {
                    Some(scale) => double_text(value * scale),
                    None => number_text(self.raw(node), value, false),
                })
            });
            let numbers: Vec<String> = numbers.collect();
            match numbers.len() {
                3 => numbers.join(" "),
                _ => [default; 3].join(" "),
            }
        };
        let hidden = list[2..].iter().any(|part| match part.as_list() {
            Some(hide) => tag(part) == Some("hide") && yes(hide),
            None => self.raw(part) == "hide",
        });
        let opacity = child_numbers(list, "opacity")
            .first()
            .copied()
            .filter(|o| *o != 1.0);
        let offset = match child(list, "at") {
            Some(_) => xyz("at", Some(f64::from(25.4_f32)), "0"),
            None => xyz("offset", None, "0"),
        };
        let parts = [
            Some(format!("(model {}", self.quoted(name))),
            hidden.then(|| "(hide yes)".to_string()),
            opacity.map(|opacity| format!("(opacity {opacity:.4})")),
            Some(format!("(offset (xyz {offset}))")),
            Some(format!("(scale (xyz {}))", xyz("scale", None, "1"))),
            Some(format!("(rotate (xyz {})))", xyz("rotate", None, "0"))),
        ];
        Some(parts.into_iter().flatten().collect::<Vec<_>>().join(" "))
    }

    /// A file a footprint embeds, with the checksum KiCad 10 gives it: it
    /// takes its own for the longer one of an older KiCad, and writes an
    /// empty one for a file without one.
    fn file(&self, file: &Node<'_>) -> Result<String> {
        let list = file.as_list().unwrap_or_default();
        let stored = child_text(list, "checksum").unwrap_or("");
        let payload = child(list, "data").and_then(|data| self.raw(data).split('|').nth(1));
        let checksum = match payload.filter(|_| stored.len() == 64) {
            Some(payload) => {
                let file = decode_embedded_payload(payload.as_bytes())
                    .map_err(|e| anyhow::anyhow!("embedded file has {e}"))?;
                embedded_file_checksum(&file)
            }
            None => stored.to_string(),
        };
        let kept = list.iter().filter(|part| tag(part) != Some("checksum"));
        let mut parts: Vec<String> = kept.map(|part| self.emit(part)).collect();
        if payload.is_some() {
            parts.push(format!("(checksum {})", quote_string(&checksum)));
        }
        Ok(format!("({})", parts.join(" ")))
    }
}

/// A text with its overbars as KiCad 6 and later write them, `~{...}`,
/// where an older KiCad wrote `~...~`.
fn overbar(old: &str) -> String {
    if old == "~" {
        return old.to_string();
    }
    let chars: Vec<char> = old.chars().collect();
    let (mut new, mut over, mut index) = (String::new(), false, 0);
    while let Some(&c) = chars.get(index) {
        index += 1;
        match (c, chars.get(index), chars.get(index + 1)) {
            // Left as it is for the brace not to start an overbar.
            ('~', Some('~'), Some('{')) => new.push_str("~~{}"),
            // Two tildes are one.
            ('~', Some('~'), _) => {
                new.push('~');
                index += 1;
            }
            // The text is in the new notation already.
            ('~', Some('{'), _) => return old.to_string(),
            ('~', ..) => {
                new.push_str(if over { "}" } else { "~{" });
                over = !over;
            }
            _ => {
                // A space ended an overbar as well.
                if over && matches!(c, ' ' | '}' | ')') {
                    new.push('}');
                    over = false;
                }
                new.push(c);
            }
        }
    }
    if over {
        new.push('}');
    }
    new
}

/// The angle of the direction `(x, y)` in degrees, as KiCad has it.
pub(super) fn heading((x, y): (i64, i64)) -> f64 {
    match (x, y) {
        (0, 0) => 0.0,
        (x, 0) => {
            if x >= 0 {
                0.0
            } else {
                -180.0
            }
        }
        (0, y) => {
            if y >= 0 {
                90.0
            } else {
                -90.0
            }
        }
        (x, y) if x == y => {
            if x >= 0 {
                45.0
            } else {
                -135.0
            }
        }
        (x, y) if x == -y => {
            if x >= 0 {
                -45.0
            } else {
                135.0
            }
        }
        (x, y) => (y as f64).atan2(x as f64) / (std::f64::consts::PI / 180.0),
    }
}

/// `point` turned by `degrees` about `centre`.
fn turned(point: (i64, i64), centre: (i64, i64), degrees: f64) -> (i64, i64) {
    let (x, y) = rotate((point.0 - centre.0, point.1 - centre.1), degrees);
    (x + centre.0, y + centre.1)
}

/// The middle of the arc about `centre` from `start` to `end`, the way
/// KiCad turns from one to the other.
pub(super) fn middle(centre: (i64, i64), start: (i64, i64), end: (i64, i64)) -> (i64, i64) {
    let from = heading((start.0 - centre.0, start.1 - centre.1));
    let mut to = heading((end.0 - centre.0, end.1 - centre.1));
    if to == from {
        to = from + 360.0;
    }
    while to < from {
        to += 360.0;
    }
    turned(start, centre, -(to - from) / 2.0)
}

/// The start, middle and end of an arc that a file from before KiCad 6
/// gives by its `centre`, its `start` and the `angle` it turns by.
fn old_arc(centre: (i64, i64), start: (i64, i64), angle: f64) -> [(i64, i64); 3] {
    let mut by = angle;
    while by < -360.0 {
        by += 360.0;
    }
    while by >= 360.0 {
        by -= 360.0;
    }
    let end = turned(start, centre, -by);
    let (start, end) = if angle < 0.0 {
        (end, start)
    } else {
        (start, end)
    };
    [start, middle(centre, start, end), end]
}

/// Whether KiCad swaps the ends of the arc from `start` through `mid` to
/// `end` when it loads it, because the arc turns the other way.
fn reversed(start: (i64, i64), mid: (i64, i64), end: (i64, i64)) -> bool {
    let [(ax, ay), (bx, by), (cx, cy)] = [start, mid, end].map(|(x, y)| (x as f64, y as f64));
    let d = 2.0 * (ax * (by - cy) + bx * (cy - ay) + cx * (ay - by));
    if d == 0.0 {
        return false;
    }
    let (a2, b2, c2) = (ax * ax + ay * ay, bx * bx + by * by, cx * cx + cy * cy);
    let centre = (
        ((a2 * (by - cy) + b2 * (cy - ay) + c2 * (ay - by)) / d).round() as i64,
        ((a2 * (cx - bx) + b2 * (ax - cx) + c2 * (bx - ax)) / d).round() as i64,
    );
    let squared = |a: (i64, i64), b: (i64, i64)| {
        let (dx, dy) = ((a.0 - b.0) as f64, (a.1 - b.1) as f64);
        dx * dx + dy * dy
    };
    let turning = middle(centre, start, end);
    squared(turning, mid) > squared(turning, centre)
}

/// The pairs of layers KiCad names with one wildcard, in the order it
/// writes them.
const BOTH_SIDES: &[&str] = &["Adhes", "Paste", "SilkS", "Mask", "CrtYd", "Fab"];

/// The `(layers ...)` KiCad 10 saves for a pad of a library footprint on the
/// layers `names`, or the `(layer ...)` or `(layers ...)` it saves for a
/// `zone`. It names the layers in the order of their numbers after its
/// wildcards: all copper, and both sides of a kind. A zone with copper has
/// no wildcards, and a pad has none for copper on the two sides only, for
/// which KiCad 10 writes all copper.
fn layers_text(names: &[&str], zone: bool) -> Result<String> {
    let copper = || [0, 2].into_iter().chain((1..=30).map(|n| 2 * n + 2));
    let mut on = BTreeSet::new();
    for name in names {
        match name.split_once('.') {
            Some(("*", "Cu")) => on.extend(copper()),
            Some(("*In", "Cu")) => on.extend(copper().skip(2)),
            Some(("F&B", "Cu")) => on.extend([0, 2]),
            Some(("*", kind)) if BOTH_SIDES.contains(&kind) => {
                on.extend(["F", "B"].map(|side| layer_id(&format!("{side}.{kind}"))))
            }
            _ if layer_id(name) != u32::MAX => drop(on.insert(layer_id(name))),
            _ => bail!("the layer {name} is not one KiCad 10 has"),
        }
    }
    let one = zone && on.len() == 1;
    let mut written = Vec::new();
    let on_copper: Vec<u32> = copper().filter(|layer| on.contains(layer)).collect();
    if !(zone && !on_copper.is_empty()) && !one {
        if on_copper.len() == 32 || on_copper == [0, 2] {
            written.push("\"*.Cu\"".to_string());
            on.retain(|layer| !on_copper.contains(layer));
        }
        for kind in BOTH_SIDES {
            let sides = ["F", "B"].map(|side| layer_id(&format!("{side}.{kind}")));
            if sides.iter().all(|side| on.contains(side)) {
                written.push(format!("\"*.{kind}\""));
                on.retain(|layer| !sides.contains(layer));
            }
        }
    }
    written.extend(on.into_iter().map(|layer| quote_string(&layer_name(layer))));
    let tag = if one { "layer" } else { "layers" };
    Ok(format!("({tag} {})", written.join(" ")))
}

/// The name of the layer KiCad 10 numbers `id`.
fn layer_name(id: u32) -> String {
    match FIXED_LAYERS.iter().find(|(_, fixed)| *fixed == id) {
        Some((name, _)) => name.to_string(),
        None if id.is_multiple_of(2) => format!("In{}.Cu", (id - 2) / 2),
        None => format!("User.{}", (id - 37) / 2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::footprint::{LibFootprint, Pose, Spot, instantiate};
    use crate::sync::view::FootprintView;
    use pcb_sexpr::formatter::{FormatMode, prettify};

    /// Each pair is a file and what `kicad-cli fp upgrade` of KiCad 10
    /// saved for it. The files have what KiCad reads differently by format
    /// and what it corrects or completes when it loads a file. Both are the
    /// same footprint on a board, whose UUIDs alone follow the order of the
    /// file.
    #[test]
    fn a_footprint_is_placed_as_kicad_10_saves_it() {
        macro_rules! pair {
            ($name:literal) => {
                (
                    $name,
                    include_str!(concat!(
                        "../../tests/resources/footprints/",
                        $name,
                        ".kicad_mod"
                    )),
                    include_str!(concat!(
                        "../../tests/resources/footprints/",
                        $name,
                        ".saved_by_kicad_10.kicad_mod"
                    )),
                )
            };
        }
        let pairs = [
            pair!("from_kicad_5"),
            pair!("from_kicad_7"),
            pair!("from_kicad_7_defaults"),
            pair!("from_kicad_8"),
            pair!("from_kicad_9"),
            pair!("from_another_tool"),
        ];
        let view = FootprintView {
            fpid: "lib:X".to_string(),
            ..Default::default()
        };
        let placed = |file: &str| {
            let library = LibFootprint::parse(as_saved(file).unwrap()).unwrap();
            let poses = [(0.0, false), (90.0, false), (30.0, true)];
            let boards = poses.map(|(rotation, back)| {
                let pose = Pose {
                    x: nm(100.0),
                    y: nm(50.0),
                    rotation,
                    back,
                };
                let text = instantiate(
                    &library,
                    "X",
                    &view,
                    Spot {
                        uuid: "f",
                        pose,
                        locked: false,
                        board_layers: None,
                    },
                    None,
                )
                .unwrap();
                let lines = prettify(&text, FormatMode::Normal);
                let lines = lines.lines().filter(|line| !line.contains("(uuid "));
                lines.collect::<Vec<_>>().join("\n")
            });
            (boards, library.bbox, library.files)
        };
        for (name, written, saved) in pairs {
            assert!(!written.contains("(version 20260206)"), "{name}");
            let (ours, kicads) = (placed(written), placed(saved));
            for (ours, kicads) in ours.0.iter().zip(&kicads.0) {
                let differ = ours
                    .lines()
                    .zip(kicads.lines())
                    .find(|(ours, kicads)| ours != kicads);
                assert_eq!(differ, None, "{name}: the first lines that differ");
                assert_eq!(ours.lines().count(), kicads.lines().count(), "{name}");
            }
            assert_eq!((ours.1, ours.2), (kicads.1, kicads.2), "{name}");
        }
    }

    /// What KiCad saves is what it saves again.
    #[test]
    fn a_saved_footprint_is_saved_as_it_is() {
        let written = include_str!("../../tests/resources/footprints/from_kicad_5.kicad_mod");
        let saved = as_saved(written).unwrap();
        assert_eq!(as_saved(&saved).unwrap(), saved);
    }

    #[test]
    fn a_file_kicad_10_does_not_read_is_refused() {
        let refused = |body: &str| {
            let file = format!("(footprint \"X\" {body})");
            format!("{:#}", as_saved(&file).unwrap_err())
        };
        assert!(refused("(version 20991231)").contains("newer than KiCad 10"));
        assert!(refused("(warp 9)").contains("does not read a `warp` in a footprint"));
        let pad = "(pad \"1\" smd rect (at 0 0) (size 0 1) (layers \"F.Cu\"))";
        assert!(refused(pad).contains("a pad without a size"));
        assert!(as_saved("(kicad_pcb (version 20260206))").is_err());
    }

    #[test]
    fn calculated_numbers_have_ten_digits() {
        assert_eq!(double_text(0.01 * f64::from(25.4_f32)), "0.2539999962");
        assert_eq!(double_text(-0.000093), "-0.000093");
        assert_eq!(double_text(90.0), "90");
        assert_eq!(number_text("-9.3e-05", -9.3e-05, true), "-0.000093");
        assert_eq!(number_text("-0.000", -0.0, true), "0");
        assert_eq!(number_text("-0.000", -0.0, false), "-0");
        assert_eq!(number_text("1.70", 1.7, false), "1.7");
    }
}
