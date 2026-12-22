//! Serialize a [`Document`] into `.kicad_pcb` s-expression text.
//!
//! Output follows KiCad's own file conventions — tab indentation, one node
//! per line, quoted strings, numbers trimmed to at most six decimals — so
//! generated boards diff cleanly against pcbnew re-saves.

use std::fmt::Write as _;

use super::{At, Document, Graphic, LayerKind, Mount, Pad, PadKind, PadShape, ZoneConnect};
use crate::geom::Point;

pub fn write(document: &Document) -> String {
    let est_cap = 2048
        + document.footprints.len() * 512
        + document
            .raw_footprints
            .iter()
            .map(String::len)
            .sum::<usize>()
        + document.segments.len() * 192
        + document.arcs.len() * 224
        + document.vias.len() * 176
        + document
            .zones
            .iter()
            .map(|z| 400 + z.polygon.len() * 28)
            .sum::<usize>()
        + document.graphics.len() * 192;
    let mut w = Writer::with_capacity(est_cap);
    w.open("kicad_pcb");
    w.begin_line("(version ");
    let _ = write!(w.out, "{}", document.version);
    w.end_line(")");
    w.quoted_line("generator", &document.generator);
    w.quoted_line("generator_version", &document.generator_version);
    w.open("general");
    w.num_line("thickness", document.thickness_mm);
    w.line("(legacy_teardrops no)");
    w.close();
    w.quoted_line("paper", &document.paper);

    w.open("layers");
    for layer in &document.layers {
        let kind = match layer.kind {
            LayerKind::Signal => "signal",
            LayerKind::Power => "power",
            LayerKind::Mixed => "mixed",
            LayerKind::Jumper => "jumper",
            LayerKind::User => "user",
        };
        w.indent();
        let _ = write!(w.out, "({} ", layer.ordinal);
        write_quoted(&mut w.out, &layer.canonical);
        w.out.push(' ');
        w.out.push_str(kind);
        if let Some(user_name) = &layer.user_name {
            w.out.push(' ');
            write_quoted(&mut w.out, user_name);
        }
        w.out.push_str(")\n");
    }
    w.close();

    w.open("setup");
    if let Some(stackup) = &document.setup.stackup {
        w.open("stackup");
        for layer in &stackup.layers {
            w.open_quoted("layer", &layer.name);
            w.quoted_line("type", &layer.kind);
            if let Some(color) = &layer.color {
                w.quoted_line("color", color);
            }
            if let Some(thickness) = layer.thickness {
                w.num_line("thickness", thickness);
            }
            if let Some(material) = &layer.material {
                w.quoted_line("material", material);
            }
            if let Some(epsilon_r) = layer.epsilon_r {
                w.num_line("epsilon_r", epsilon_r);
            }
            if let Some(loss_tangent) = layer.loss_tangent {
                w.num_line("loss_tangent", loss_tangent);
            }
            w.close();
        }
        if let Some(finish) = &stackup.copper_finish {
            w.quoted_line("copper_finish", finish);
        }
        w.line("(dielectric_constraints no)");
        w.close();
    }
    w.num_line(
        "pad_to_mask_clearance",
        document.setup.pad_to_mask_clearance,
    );
    w.sym_line(
        "allow_soldermask_bridges_in_footprints",
        yes_no(document.setup.allow_soldermask_bridges_in_footprints),
    );
    w.close();

    for footprint in &document.footprints {
        write_footprint(&mut w, footprint);
    }
    for raw in &document.raw_footprints {
        w.raw_block(raw);
    }
    for graphic in &document.graphics {
        write_graphic(&mut w, graphic);
    }
    for segment in &document.segments {
        w.open("segment");
        w.xy_line("start", segment.start);
        w.xy_line("end", segment.end);
        w.num_line("width", segment.width);
        if segment.locked {
            w.line("(locked yes)");
        }
        w.quoted_line("layer", &segment.layer);
        w.net_line(document, segment.net);
        w.quoted_line("uuid", &segment.uuid);
        w.close();
    }
    for arc in &document.arcs {
        w.open("arc");
        w.xy_line("start", arc.start);
        w.xy_line("mid", arc.mid);
        w.xy_line("end", arc.end);
        w.num_line("width", arc.width);
        w.quoted_line("layer", &arc.layer);
        w.net_line(document, arc.net);
        w.quoted_line("uuid", &arc.uuid);
        w.close();
    }
    for via in &document.vias {
        w.open("via");
        w.xy_line("at", via.at);
        w.num_line("size", via.size);
        w.num_line("drill", via.drill);
        w.begin_line("(layers ");
        write_quoted(&mut w.out, &via.layers.0);
        w.out.push(' ');
        write_quoted(&mut w.out, &via.layers.1);
        w.end_line(")");
        w.net_line(document, via.net);
        w.quoted_line("uuid", &via.uuid);
        w.close();
    }
    for zone in &document.zones {
        write_zone(&mut w, zone);
    }

    w.line("(embedded_fonts no)");
    w.close();
    w.finish()
}

fn write_footprint(w: &mut Writer, footprint: &super::Footprint) {
    w.open_quoted("footprint", &footprint.lib_id);
    w.quoted_line("layer", &footprint.layer);
    w.quoted_line("uuid", &footprint.uuid);
    w.at_line(footprint.at);
    for property in &footprint.properties {
        w.indent();
        w.out.push_str("(property ");
        write_quoted(&mut w.out, &property.key);
        w.out.push(' ');
        write_quoted(&mut w.out, &property.value);
        w.out.push('\n');
        w.depth += 1;
        // Properties always carry the angle, even when zero — pcbnew's shape.
        w.begin_line("(at ");
        w.push_num(property.at.x);
        w.out.push(' ');
        w.push_num(property.at.y);
        w.out.push(' ');
        w.push_num(property.at.rot);
        w.end_line(")");
        w.quoted_line("layer", &property.layer);
        if property.hide {
            w.line("(hide yes)");
        }
        w.quoted_line("uuid", &property.uuid);
        w.line("(effects (font (size 1 1) (thickness 0.15)))");
        w.close();
    }
    if let Some(path) = &footprint.sheet_path {
        w.quoted_line("path", path);
    }
    let attrs = &footprint.attrs;
    if attrs.mount.is_some() || attrs.exclude_from_pos_files || attrs.exclude_from_bom {
        w.begin_line("(attr");
        match attrs.mount {
            Some(Mount::Smd) => w.out.push_str(" smd"),
            Some(Mount::ThroughHole) => w.out.push_str(" through_hole"),
            None => {}
        }
        if attrs.exclude_from_pos_files {
            w.out.push_str(" exclude_from_pos_files");
        }
        if attrs.exclude_from_bom {
            w.out.push_str(" exclude_from_bom");
        }
        w.end_line(")");
    }
    for pad in &footprint.pads {
        write_pad(w, pad);
    }
    w.close();
}

fn write_pad(w: &mut Writer, pad: &Pad) {
    let kind = match pad.kind {
        PadKind::Smd => "smd",
        PadKind::ThruHole => "thru_hole",
        PadKind::NpThruHole => "np_thru_hole",
    };
    let shape = match pad.shape {
        PadShape::Circle => "circle",
        PadShape::Rect => "rect",
        PadShape::Oval => "oval",
        PadShape::RoundRect { .. } => "roundrect",
    };
    w.indent();
    w.out.push_str("(pad ");
    write_quoted(&mut w.out, &pad.number);
    w.out.push(' ');
    w.out.push_str(kind);
    w.out.push(' ');
    w.out.push_str(shape);
    w.out.push('\n');
    w.depth += 1;
    w.at_line(pad.at);
    w.begin_line("(size ");
    w.push_num(pad.size.0);
    w.out.push(' ');
    w.push_num(pad.size.1);
    w.end_line(")");
    if let Some(drill) = pad.drill {
        w.num_line("drill", drill);
    }
    if let PadShape::RoundRect { ratio } = pad.shape {
        w.num_line("roundrect_rratio", ratio);
    }
    w.begin_line("(layers");
    for layer in &pad.layers {
        w.out.push(' ');
        write_quoted(&mut w.out, layer);
    }
    w.end_line(")");
    // An unconnected pad is on the default net, which pcbnew leaves out.
    if let Some((_, name)) = pad.net.as_ref().filter(|(net, _)| *net > 0) {
        w.quoted_line("net", name);
    }
    if let Some(margin) = pad.solder_mask_margin {
        w.num_line("solder_mask_margin", margin);
    }
    if let Some(clearance) = pad.clearance {
        w.num_line("clearance", clearance);
    }
    w.quoted_line("uuid", &pad.uuid);
    w.close();
}

fn write_zone(w: &mut Writer, zone: &super::Zone) {
    w.open("zone");
    if zone.net > 0 {
        w.quoted_line("net", &zone.net_name);
    }
    if let [layer] = zone.layers.as_slice() {
        w.quoted_line("layer", layer);
    } else {
        w.begin_line("(layers");
        for layer in &zone.layers {
            w.out.push(' ');
            write_quoted(&mut w.out, layer);
        }
        w.end_line(")");
    }
    w.quoted_line("uuid", &zone.uuid);
    if let Some(name) = &zone.name {
        w.quoted_line("name", name);
    }
    if let Some(priority) = zone.priority {
        w.begin_line("(priority ");
        let _ = write!(w.out, "{priority}");
        w.end_line(")");
    }
    w.begin_line("(hatch edge ");
    w.push_num(zone.hatch_pitch);
    w.end_line(")");
    let mode = match zone.connect_pads {
        ZoneConnect::Thermal => None,
        ZoneConnect::Solid => Some("yes"),
        ZoneConnect::ThruHoleOnly => Some("thru_hole_only"),
        ZoneConnect::None => Some("no"),
    };
    match mode {
        Some(mode) => w.open_with("connect_pads", mode),
        None => w.open("connect_pads"),
    }
    w.num_line("clearance", zone.connect_clearance);
    w.close();
    w.num_line("min_thickness", zone.min_thickness);
    w.line("(filled_areas_thickness no)");
    w.open_with("fill", yes_no(zone.fill.enabled));
    w.num_line("thermal_gap", zone.fill.thermal_gap);
    w.num_line("thermal_bridge_width", zone.fill.thermal_bridge_width);
    w.close();
    w.open("polygon");
    w.open("pts");
    for point in &zone.polygon {
        w.xy_line("xy", *point);
    }
    w.close();
    w.close();
    w.close();
}

fn write_graphic(w: &mut Writer, graphic: &Graphic) {
    match graphic {
        Graphic::Line {
            start,
            end,
            stroke,
            layer,
            uuid,
        } => {
            w.open("gr_line");
            w.xy_line("start", *start);
            w.xy_line("end", *end);
            w.stroke_line(stroke.width);
            w.quoted_line("layer", layer);
            w.quoted_line("uuid", uuid);
            w.close();
        }
        Graphic::Rect {
            start,
            end,
            stroke,
            fill,
            layer,
            uuid,
        } => {
            w.open("gr_rect");
            w.xy_line("start", *start);
            w.xy_line("end", *end);
            w.stroke_line(stroke.width);
            w.sym_line("fill", yes_no(*fill));
            w.quoted_line("layer", layer);
            w.quoted_line("uuid", uuid);
            w.close();
        }
        Graphic::Circle {
            center,
            end,
            stroke,
            fill,
            layer,
            uuid,
        } => {
            w.open("gr_circle");
            w.xy_line("center", *center);
            w.xy_line("end", *end);
            w.stroke_line(stroke.width);
            w.sym_line("fill", yes_no(*fill));
            w.quoted_line("layer", layer);
            w.quoted_line("uuid", uuid);
            w.close();
        }
        Graphic::Arc {
            start,
            mid,
            end,
            stroke,
            layer,
            uuid,
        } => {
            w.open("gr_arc");
            w.xy_line("start", *start);
            w.xy_line("mid", *mid);
            w.xy_line("end", *end);
            w.stroke_line(stroke.width);
            w.quoted_line("layer", layer);
            w.quoted_line("uuid", uuid);
            w.close();
        }
        Graphic::Poly {
            pts,
            stroke,
            fill,
            layer,
            uuid,
        } => {
            w.open("gr_poly");
            w.open("pts");
            for point in pts {
                w.xy_line("xy", *point);
            }
            w.close();
            w.stroke_line(stroke.width);
            w.sym_line("fill", yes_no(*fill));
            w.quoted_line("layer", layer);
            w.quoted_line("uuid", uuid);
            w.close();
        }
        Graphic::Text {
            text,
            at: position,
            layer,
            size,
            thickness,
            uuid,
        } => {
            w.open_quoted("gr_text", text);
            w.at_line(*position);
            w.quoted_line("layer", layer);
            w.quoted_line("uuid", uuid);
            w.begin_line("(effects (font (size ");
            w.push_num(size.1);
            w.out.push(' ');
            w.push_num(size.0);
            w.out.push_str(") (thickness ");
            w.push_num(*thickness);
            w.end_line(")))");
            w.close();
        }
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

/// Quote a string as a KiCad s-expression atom, escaping as pcbnew does.
pub fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    write_quoted(&mut out, value);
    out
}

fn write_quoted(out: &mut String, value: &str) {
    out.push('"');
    let mut start = 0;
    for (i, &b) in value.as_bytes().iter().enumerate() {
        let escaped = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            _ => continue,
        };
        out.push_str(&value[start..i]);
        out.push_str(escaped);
        start = i + 1;
    }
    out.push_str(&value[start..]);
    out.push('"');
}

/// Tab-indented node writer matching pcbnew's output shape.
struct Writer {
    out: String,
    depth: usize,
}

impl Writer {
    fn with_capacity(cap: usize) -> Self {
        Self {
            out: String::with_capacity(cap),
            depth: 0,
        }
    }

    fn open(&mut self, name: &str) {
        self.indent();
        self.out.push('(');
        self.out.push_str(name);
        self.out.push('\n');
        self.depth += 1;
    }

    fn open_with(&mut self, name: &str, args: &str) {
        self.indent();
        self.out.push('(');
        self.out.push_str(name);
        self.out.push(' ');
        self.out.push_str(args);
        self.out.push('\n');
        self.depth += 1;
    }

    fn open_quoted(&mut self, name: &str, arg: &str) {
        self.indent();
        self.out.push('(');
        self.out.push_str(name);
        self.out.push(' ');
        write_quoted(&mut self.out, arg);
        self.out.push('\n');
        self.depth += 1;
    }

    fn line(&mut self, content: &str) {
        self.indent();
        self.out.push_str(content);
        self.out.push('\n');
    }

    #[inline]
    fn begin_line(&mut self, prefix: &str) {
        self.indent();
        self.out.push_str(prefix);
    }

    #[inline]
    fn end_line(&mut self, suffix: &str) {
        self.out.push_str(suffix);
        self.out.push('\n');
    }

    fn sym_line(&mut self, tag: &str, value: &str) {
        self.indent();
        self.out.push('(');
        self.out.push_str(tag);
        self.out.push(' ');
        self.out.push_str(value);
        self.out.push_str(")\n");
    }

    fn quoted_line(&mut self, tag: &str, value: &str) {
        self.indent();
        self.out.push('(');
        self.out.push_str(tag);
        self.out.push(' ');
        write_quoted(&mut self.out, value);
        self.out.push_str(")\n");
    }

    fn num_line(&mut self, tag: &str, value: f64) {
        self.indent();
        self.out.push('(');
        self.out.push_str(tag);
        self.out.push(' ');
        self.push_num(value);
        self.out.push_str(")\n");
    }

    fn xy_line(&mut self, tag: &str, point: Point) {
        self.indent();
        self.out.push('(');
        self.out.push_str(tag);
        self.out.push(' ');
        self.push_num(point.x);
        self.out.push(' ');
        self.push_num(point.y);
        self.out.push_str(")\n");
    }

    fn at_line(&mut self, at: At) {
        self.indent();
        self.out.push_str("(at ");
        self.push_num(at.x);
        self.out.push(' ');
        self.push_num(at.y);
        if at.rot != 0.0 {
            self.out.push(' ');
            self.push_num(at.rot);
        }
        self.out.push_str(")\n");
    }

    fn stroke_line(&mut self, width: f64) {
        self.indent();
        self.out.push_str("(stroke (width ");
        self.push_num(width);
        self.out.push_str(") (type solid))\n");
    }

    /// A track's net by name. Net numbers are pcbnew's own bookkeeping and no
    /// longer part of the file; an unconnected track names the empty net.
    fn net_line(&mut self, document: &Document, net: u32) {
        let name = document.nets.get(net as usize).map_or("", String::as_str);
        self.quoted_line("net", name);
    }

    /// Format a number the way KiCad does: at most six decimals, trailing
    /// zeros trimmed, and zero never negative however it was reached.
    fn push_num(&mut self, value: f64) {
        let start = self.out.len();
        let _ = write!(self.out, "{value:.6}");
        let bytes = self.out.as_bytes();
        let mut end = bytes.len();
        while end > start && bytes[end - 1] == b'0' {
            end -= 1;
        }
        if end > start && bytes[end - 1] == b'.' {
            end -= 1;
        }
        self.out.truncate(end);
        if matches!(&self.out[start..], "" | "-" | "-0") {
            self.out.truncate(start);
            self.out.push('0');
        }
    }

    /// Splice an already-serialized block, re-indented to this depth.
    fn raw_block(&mut self, block: &str) {
        for line in block.lines() {
            if line.trim().is_empty() {
                continue;
            }
            self.indent();
            self.out.push_str(line);
            self.out.push('\n');
        }
    }

    fn close(&mut self) {
        self.depth -= 1;
        self.indent();
        self.out.push_str(")\n");
    }

    #[inline]
    fn indent(&mut self) {
        const TABS: &str = "\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t";
        let mut rem = self.depth;
        while rem > TABS.len() {
            self.out.push_str(TABS);
            rem -= TABS.len();
        }
        self.out.push_str(&TABS[..rem]);
    }

    fn finish(self) -> String {
        debug_assert_eq!(self.depth, 0);
        self.out
    }
}
