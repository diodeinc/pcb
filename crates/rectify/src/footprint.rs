//! Parse `.kicad_mod` footprints via `pcb-sexpr`.
//!
//! Only the subset of the sexpr that the pose solver needs is extracted:
//! pads (with SMD/THT classification and F.Cu filter), holes, silk/fab/
//! courtyard outline bounds, and the `(model ...)` block's path/rotate/offset
//! plus any embedded STEP bytes.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use pcb_sexpr::{Sexpr, SexprKind};

use crate::pose::EulerPose;
use crate::raster::{pad_to_polygon, point_inside_polygon};

/// Everything the pose solver needs from a `.kicad_mod` file.
#[derive(Debug)]
pub struct FootprintData {
    pub path: PathBuf,
    pub name: String,
    /// SMD pads with F.Cu copper and their pad numbers, in footprint-local
    /// coordinates.
    pub lands: Vec<(String, PadShape)>,
    /// Actual drilled board holes from through-hole pads. These use `(drill ...)`
    /// geometry, not copper pad size, and include mechanical / non-plated holes.
    pub physical_drills: Vec<PadShape>,
    /// Connected through-hole drill shapes. Mechanical / non-plated holes are
    /// excluded because they are not pins the model needs to fit through.
    pub connected_holes: Vec<PadShape>,
    /// Mechanical / non-connected drill shapes, such as alignment-peg holes.
    pub mechanical_drills: Vec<PadShape>,
    /// Bounds `[min_x, min_y, max_x, max_y]` of the outline on each layer.
    pub silk: Option<[f64; 4]>,
    pub fab: Option<[f64; 4]>,
    pub courtyard: Option<[f64; 4]>,
    /// The selected model block, if a usable one was found. `None` when all
    /// model blocks reference unusable formats (e.g. `.wrl` only) or the
    /// footprint has no `(model ...)` block at all.
    pub model: Option<ModelSpec>,
    pub smd_pad_count: usize,
    pub thru_hole_pad_count: usize,
}

impl FootprintData {
    pub fn footprint_kind(&self) -> FootprintKind {
        match (self.smd_pad_count > 0, self.thru_hole_pad_count > 0) {
            (true, true) => FootprintKind::Mixed,
            (true, false) => FootprintKind::SmdOnly,
            (false, true) => FootprintKind::ThtOnly,
            (false, false) => FootprintKind::Other,
        }
    }

    /// Returns a reference to the model spec, or an error describing why no
    /// usable model is available.
    pub fn require_model(&self) -> Result<&ModelSpec> {
        self.model.as_ref().ok_or_else(|| {
            anyhow!("footprint has no usable STEP model (only .wrl models found, or no (model ...) block)")
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FootprintKind {
    SmdOnly,
    ThtOnly,
    Mixed,
    Other,
}

impl FootprintKind {
    pub fn label(self) -> &'static str {
        match self {
            FootprintKind::SmdOnly => "smd_only",
            FootprintKind::ThtOnly => "tht_only",
            FootprintKind::Mixed => "mixed",
            FootprintKind::Other => "other",
        }
    }
}

/// A single pad shape in footprint-local coordinates. Rotation and translation
/// have already been baked in; consumers rasterize this directly.
#[derive(Debug, Clone)]
pub struct PadShape {
    pub kind: PadKind,
    pub at: [f64; 2],
    pub size: [f64; 2],
    pub angle_deg: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadKind {
    Rect,
    RoundRect,
    Trapezoid,
    Circle,
    Oval,
}

/// Extreme points of one graphic item on an outline layer.
struct Graphic {
    points: Vec<[f64; 2]>,
    is_circle: bool,
}

#[derive(Debug, Clone)]
pub struct ModelSpec {
    pub path: String,
    pub filename: String,
    pub rotate: EulerPose,
    pub offset: [f64; 3],
    /// Decompressed raw STEP bytes, if this footprint embeds its own model.
    pub embedded_step: Option<Vec<u8>>,
}

pub fn parse(path: &Path) -> Result<FootprintData> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    parse_content(&content, path)
}

pub fn parse_content(content: &str, path: &Path) -> Result<FootprintData> {
    let root = pcb_sexpr::parse(content).map_err(|e| anyhow!("sexpr parse: {e}"))?;
    let items = root
        .as_list()
        .ok_or_else(|| anyhow!("expected list at footprint root"))?;
    let tag = items.first().and_then(Sexpr::as_sym).unwrap_or("");
    if tag != "footprint" && tag != "module" {
        bail!("expected (footprint ...) or (module ...)");
    }
    let name = items
        .get(1)
        .and_then(|s| s.as_str().or_else(|| s.as_sym()))
        .unwrap_or_else(|| path.file_stem().and_then(|s| s.to_str()).unwrap_or(""))
        .to_string();

    let mut parsed_pads: Vec<ParsedPad> = Vec::new();
    let mut physical_drills: Vec<PadShape> = Vec::new();
    let mut connected_holes: Vec<PadShape> = Vec::new();
    let mut mechanical_drills: Vec<PadShape> = Vec::new();
    let mut has_f_cu = false;
    let mut smd_pad_count = 0;
    let mut thru_hole_pad_count = 0;

    let mut silk: Vec<Graphic> = Vec::new();
    let mut fab: Vec<Graphic> = Vec::new();
    let mut courtyard: Vec<Graphic> = Vec::new();

    let mut models: Vec<ModelSpec> = Vec::new();
    let mut embedded_files: Vec<(String, Vec<u8>)> = Vec::new();

    for item in items.iter().skip(2) {
        let Some(list) = item.as_list() else { continue };
        let head = list.first().and_then(Sexpr::as_sym).unwrap_or("");
        match head {
            "pad" => {
                parsed_pads.extend(parse_pad(list)?);
            }
            "fp_line" | "fp_rect" | "fp_poly" | "fp_arc" | "fp_circle" => {
                let layer = find_list(list, "layer")
                    .and_then(|l| l.get(1))
                    .and_then(|s| s.as_str().or_else(|| s.as_sym()));
                let target = match layer {
                    Some("F.SilkS") => &mut silk,
                    Some("F.Fab") => &mut fab,
                    Some("F.CrtYd") => &mut courtyard,
                    _ => continue,
                };
                target.push(parse_graphic(head, list));
            }
            "model" => {
                models.push(parse_model_block(list)?);
            }
            "embedded_files" => {
                for file in list.iter().skip(1).filter_map(Sexpr::as_list) {
                    if file.first().and_then(Sexpr::as_sym) != Some("file") {
                        continue;
                    }
                    if let Some((name, bytes)) = parse_embedded_file(file)? {
                        embedded_files.push((name, bytes));
                    }
                }
            }
            _ => {}
        }
    }

    // Copper SMD lands, by pad number, for telling thermal vias from pins.
    let lands: Vec<(String, PadShape)> = parsed_pads
        .iter()
        .filter(|(_, _, _, pad_type, layers)| {
            pad_type == "smd" && layers.iter().any(|l| l == "F.Cu")
        })
        .map(|(pad, _, name, _, _)| (name.clone(), pad.clone()))
        .collect();
    for (pad, drill, pad_name, pad_type, layers) in parsed_pads {
        let is_connected_tht = pad_type == "thru_hole" && !pad_name.trim().is_empty();
        if is_connected_tht && is_thermal_via(drill.as_ref(), &pad_name, &lands) {
            continue;
        }
        let has_literal_f_cu = layers.iter().any(|l| l == "F.Cu");
        let has_wildcard_cu = layers.iter().any(|l| l == "*.Cu" || l == "F&B.Cu");
        let is_tht = matches!(pad_type.as_str(), "thru_hole" | "np_thru_hole");
        match pad_type.as_str() {
            "smd" if has_literal_f_cu => smd_pad_count += 1,
            "thru_hole" | "np_thru_hole" => thru_hole_pad_count += 1,
            _ => {}
        }
        has_f_cu |= has_literal_f_cu || (has_wildcard_cu && pad_type == "thru_hole");
        if is_tht {
            let drill_shape = drill.clone().unwrap_or_else(|| pad.clone());
            physical_drills.push(drill_shape.clone());
            if !is_connected_tht {
                mechanical_drills.push(drill_shape);
            }
        }
        if is_connected_tht {
            connected_holes.push(drill.unwrap_or(pad));
        }
    }

    let mut model = select_best_model(models);

    // Resolve `kicad-embed://` references against the embedded_files map.
    if let Some(m) = &mut model
        && let Some(stripped) = m.path.strip_prefix("kicad-embed://")
    {
        let target_stem = Path::new(stripped)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        m.embedded_step = embedded_files.iter().find_map(|(n, b)| {
            let stem = Path::new(n)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            (n == stripped || stem == target_stem).then(|| b.clone())
        });
    }

    if !has_f_cu {
        bail!("footprint has no F.Cu pads");
    }

    Ok(FootprintData {
        path: path.to_path_buf(),
        name,
        lands: merge_nested_lands(&lands),
        physical_drills,
        connected_holes,
        mechanical_drills,
        silk: outline_bounds(&silk),
        fab: outline_bounds(&fab),
        courtyard: outline_bounds(&courtyard),
        model,
        smd_pad_count,
        thru_hole_pad_count,
    })
}

/// True for a via that stitches a copper land, such as an exposed pad, to
/// other layers. No model pin goes through it.
fn is_thermal_via(drill: Option<&PadShape>, name: &str, lands: &[(String, PadShape)]) -> bool {
    const MAX_VIA_DRILL_MM: f64 = 0.5;
    drill.is_some_and(|d| {
        d.size[0].max(d.size[1]) <= MAX_VIA_DRILL_MM
            && lands.iter().any(|(land_name, land)| {
                land_name == name && point_inside_polygon(&pad_to_polygon(land), d.at[0], d.at[1])
            })
    })
}

/// One shape per land. Large lands are often drawn as one pad with smaller
/// pads of the same number inside it, for solder paste openings.
fn merge_nested_lands(lands: &[(String, PadShape)]) -> Vec<(String, PadShape)> {
    /// Nested pads often share an edge with the land around them.
    const EDGE_SLACK_MM: f64 = 0.02;
    let area = |land: &PadShape| land.size[0] * land.size[1];
    let is_inside = |land: &PadShape, other: &PadShape| {
        let mut inner = land.clone();
        inner.size = inner.size.map(|size| (size - 2.0 * EDGE_SLACK_MM).max(0.0));
        let outer = pad_to_polygon(other);
        let [x0, y0, x1, y1] = pad_to_polygon(&inner).bounds;
        [[x0, y0], [x1, y0], [x0, y1], [x1, y1]]
            .iter()
            .all(|&[x, y]| point_inside_polygon(&outer, x, y))
    };
    lands
        .iter()
        .filter(|(name, land)| {
            !lands.iter().any(|(other_name, other)| {
                other_name == name && area(other) > area(land) && is_inside(land, other)
            })
        })
        .cloned()
        .collect()
}

/// Select the best `(model ...)` block from a list of candidates.
///
/// Priority: `kicad-embed://` paths first, then `.step`/`.stp` extensions.
/// Returns `None` if `models` is empty or all models reference unusable
/// formats (e.g. `.wrl`).
fn select_best_model(models: Vec<ModelSpec>) -> Option<ModelSpec> {
    if let Some(m) = models
        .iter()
        .find(|m| m.path.starts_with("kicad-embed://") && is_step_path(&m.path))
    {
        return Some(m.clone());
    }
    if let Some(m) = models.iter().find(|m| is_step_path(&m.path)) {
        return Some(m.clone());
    }
    None
}

fn is_step_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".step") || lower.ends_with(".stp")
}

type ParsedPad = (PadShape, Option<PadShape>, String, String, Vec<String>);

fn parse_pad(list: &[Sexpr]) -> Result<Option<ParsedPad>> {
    // (pad "<num>" <type> <shape> (at x y [angle]) (size w h) (layers ...))
    // KiCad 5 and older write the number without quotes.
    let pad_name = list
        .get(1)
        .and_then(Sexpr::atom_text)
        .unwrap_or_default()
        .to_string();
    let pad_type = list
        .get(2)
        .and_then(|s| s.as_sym().or_else(|| s.as_str()))
        .unwrap_or("")
        .to_string();
    let shape = list
        .get(3)
        .and_then(|s| s.as_sym().or_else(|| s.as_str()))
        .unwrap_or("")
        .to_ascii_lowercase();
    let Some(at) = find_list(list, "at") else {
        return Ok(None);
    };
    let Some(size) = find_list(list, "size") else {
        return Ok(None);
    };
    let layers = find_list(list, "layers")
        .map(|l| {
            l.iter()
                .skip(1)
                .filter_map(|s| s.as_str().or_else(|| s.as_sym()).map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let (x, y, angle) = read_xy_maybe_angle(at);
    let (w, h) = read_xy(size);
    if w <= f64::EPSILON || h <= f64::EPSILON {
        return Ok(None);
    }
    let kind = match shape.as_str() {
        "rect" => PadKind::Rect,
        "roundrect" => PadKind::RoundRect,
        "trapezoid" => PadKind::Trapezoid,
        "circle" => PadKind::Circle,
        "oval" => PadKind::Oval,
        _ => return Ok(None),
    };
    // `(drill ... (offset x y))` moves the copper; the hole stays at `(at ...)`.
    let (ox, oy) = find_list(list, "drill")
        .and_then(|drill| find_list(drill, "offset"))
        .map(read_xy)
        .unwrap_or((0.0, 0.0));
    let (sin, cos) = angle.to_radians().sin_cos();
    let pad = PadShape {
        kind,
        at: [x + ox * cos + oy * sin, y - ox * sin + oy * cos],
        size: [w, h],
        angle_deg: angle,
    };
    let drill = parse_drill_shape(list, [x, y], angle);
    Ok(Some((pad, drill, pad_name, pad_type, layers)))
}

fn parse_drill_shape(list: &[Sexpr], at: [f64; 2], angle_deg: f64) -> Option<PadShape> {
    let drill = find_list(list, "drill")?;
    let (kind, size) = match drill.get(1).and_then(|s| s.as_sym().or_else(|| s.as_str())) {
        Some("oval") => {
            let w = drill.get(2).and_then(read_number)?;
            let h = drill.get(3).and_then(read_number)?;
            (PadKind::Oval, [w, h])
        }
        _ => {
            let diameter = drill.get(1).and_then(read_number)?;
            (PadKind::Circle, [diameter, diameter])
        }
    };
    Some(PadShape {
        kind,
        at,
        size,
        angle_deg,
    })
}

fn parse_graphic(head: &str, list: &[Sexpr]) -> Graphic {
    let point = |key: &str| {
        find_list(list, key).map(|l| {
            let (x, y) = read_xy(l);
            [x, y]
        })
    };
    let points = match head {
        "fp_circle" => match (point("center"), point("end")) {
            (Some([cx, cy]), Some([ex, ey])) => {
                let r = (ex - cx).hypot(ey - cy);
                vec![[cx - r, cy - r], [cx + r, cy + r]]
            }
            _ => Vec::new(),
        },
        "fp_poly" => find_list(list, "pts")
            .unwrap_or_default()
            .iter()
            .filter_map(Sexpr::as_list)
            .filter(|l| l.first().and_then(Sexpr::as_sym) == Some("xy"))
            .map(|l| {
                let (x, y) = read_xy(l);
                [x, y]
            })
            .collect(),
        _ => match (point("start"), point("mid"), point("end")) {
            (Some(start), Some(mid), Some(end)) => arc_extremes(start, mid, end),
            (start, _, end) => start.into_iter().chain(end).collect(),
        },
    };
    Graphic {
        points,
        is_circle: head == "fp_circle",
    }
}

/// The ends of an arc and its leftmost, rightmost, highest and lowest points.
fn arc_extremes(start: [f64; 2], mid: [f64; 2], end: [f64; 2]) -> Vec<[f64; 2]> {
    let mut points = vec![start, mid, end];
    let [bx, by] = [mid[0] - start[0], mid[1] - start[1]];
    let [cx, cy] = [end[0] - start[0], end[1] - start[1]];
    let d = 2.0 * (bx * cy - by * cx);
    if d.abs() < 1e-9 {
        return points;
    }
    let (b2, c2) = (bx * bx + by * by, cx * cx + cy * cy);
    let (ux, uy) = ((cy * b2 - by * c2) / d, (bx * c2 - cx * b2) / d);
    let radius = ux.hypot(uy);
    let center = [start[0] + ux, start[1] + uy];
    // A point of the circle is on the arc when it is on the same side of the
    // chord as `mid`.
    let side = |p: [f64; 2]| cx * (p[1] - start[1]) - cy * (p[0] - start[0]);
    points.extend(
        [[radius, 0.0], [-radius, 0.0], [0.0, radius], [0.0, -radius]]
            .map(|[x, y]| [center[0] + x, center[1] + y])
            .into_iter()
            .filter(|&p| side(p) * side(mid) > 0.0),
    );
    points
}

/// Bounds of a component outline. A circle much smaller than the rest of the
/// layer is a pin-1 dot, which often sits outside the body, so it is left out.
fn outline_bounds(graphics: &[Graphic]) -> Option<[f64; 4]> {
    let bounds = |circles: bool| {
        graphics
            .iter()
            .filter(|g| circles || !g.is_circle)
            .flat_map(|g| &g.points)
            .fold(None, |b: Option<[f64; 4]>, &[x, y]| {
                let [x0, y0, x1, y1] = b.unwrap_or([x, y, x, y]);
                Some([x0.min(x), y0.min(y), x1.max(x), y1.max(y)])
            })
    };
    let extent = |b: [f64; 4]| (b[2] - b[0]).max(b[3] - b[1]);
    let Some(lines) = bounds(false) else {
        return bounds(true);
    };
    let has_round_body = graphics
        .iter()
        .filter(|g| g.is_circle && !g.points.is_empty())
        .any(|g| g.points[1][0] - g.points[0][0] >= 0.5 * extent(lines));
    if has_round_body {
        bounds(true)
    } else {
        Some(lines)
    }
}

fn parse_model_block(list: &[Sexpr]) -> Result<ModelSpec> {
    let path = list
        .get(1)
        .and_then(|s| s.as_str().or_else(|| s.as_sym()))
        .unwrap_or("")
        .to_string();
    let filename = path
        .trim_start_matches("kicad-embed://")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string();
    let rotate = read_xyz(list, "rotate").unwrap_or([0.0, 0.0, 0.0]);
    let offset = read_xyz(list, "offset").unwrap_or([0.0, 0.0, 0.0]);
    Ok(ModelSpec {
        path,
        filename,
        rotate: EulerPose::new(
            rotate[0].round() as i32,
            rotate[1].round() as i32,
            rotate[2].round() as i32,
        ),
        offset,
        embedded_step: None,
    })
}

fn parse_embedded_file(list: &[Sexpr]) -> Result<Option<(String, Vec<u8>)>> {
    let name = match find_list(list, "name").and_then(|l| {
        l.get(1)
            .and_then(|s| s.as_str().or_else(|| s.as_sym()).map(str::to_string))
    }) {
        Some(n) => n,
        None => return Ok(None),
    };
    let Some(data_list) = find_list(list, "data") else {
        return Ok(None);
    };
    // KiCad encodes embedded files as `(data |<base64>|)`, where the base64
    // payload is wrapped with `|` delimiters and can span many lines. The
    // bar-atom syntax is a KiCad extension that `pcb-sexpr` does not model
    // — its tokenizer breaks on whitespace, so everything between `|...|`
    // arrives as a sequence of Symbol children under the `data` list. We
    // stitch them back together and strip the delimiter / whitespace.
    let mut b64_clean = String::new();
    for item in data_list.iter().skip(1) {
        let atom = item.atom_text().unwrap_or_default();
        for ch in atom.chars() {
            if !ch.is_whitespace() && ch != '|' {
                b64_clean.push(ch);
            }
        }
    }
    if b64_clean.is_empty() {
        return Ok(None);
    }
    let compressed = base64::engine::general_purpose::STANDARD
        .decode(b64_clean.as_bytes())
        .context("embedded data is not valid base64")?;
    let decompressed = pcb_sexpr::kicad::embedded::decode_zstd_stream(&compressed)
        .map_err(anyhow::Error::msg)
        .context("zstd decompress")?;
    Ok(Some((name, decompressed)))
}

fn find_list<'a>(list: &'a [Sexpr], name: &str) -> Option<&'a [Sexpr]> {
    list.iter()
        .filter_map(Sexpr::as_list)
        .find(|l| l.first().and_then(Sexpr::as_sym) == Some(name))
}

fn read_xy(list: &[Sexpr]) -> (f64, f64) {
    let x = list.get(1).and_then(read_number).unwrap_or(0.0);
    let y = list.get(2).and_then(read_number).unwrap_or(0.0);
    (x, y)
}

fn read_xy_maybe_angle(list: &[Sexpr]) -> (f64, f64, f64) {
    let x = list.get(1).and_then(read_number).unwrap_or(0.0);
    let y = list.get(2).and_then(read_number).unwrap_or(0.0);
    let a = list.get(3).and_then(read_number).unwrap_or(0.0);
    (x, y, a)
}

fn read_xyz(parent: &[Sexpr], key: &str) -> Option<[f64; 3]> {
    let block = find_list(parent, key)?;
    // Either `(key (xyz x y z))` or `(key x y z)`.
    let inner = find_list(block, "xyz").unwrap_or(block);
    let x = inner.get(1).and_then(read_number)?;
    let y = inner.get(2).and_then(read_number)?;
    let z = inner.get(3).and_then(read_number)?;
    Some([x, y, z])
}

fn read_number(s: &Sexpr) -> Option<f64> {
    match &s.kind {
        SexprKind::Int(n) => Some(*n as f64),
        SexprKind::F64(f) => Some(*f),
        SexprKind::Symbol(s) | SexprKind::String(s) => s.parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_footprint(model_blocks: &str) -> String {
        format!(
            r#"(footprint "test"
  (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu"))
  {model_blocks}
)"#
        )
    }

    #[test]
    fn selects_step_over_wrl() {
        let content = make_footprint(
            r#"(model "a.wrl" (offset (xyz 0 0 0)) (rotate (xyz 0 0 0)))
  (model "b.step" (offset (xyz 1 2 3)) (rotate (xyz 90 0 0)))"#,
        );
        let fp = parse_content(&content, Path::new("test.kicad_mod")).unwrap();
        let model = fp.model.expect("should have a model");
        assert_eq!(model.path, "b.step");
    }

    #[test]
    fn wrl_only_yields_none() {
        let content =
            make_footprint(r#"(model "only.wrl" (offset (xyz 0 0 0)) (rotate (xyz 0 0 0)))"#);
        let fp = parse_content(&content, Path::new("test.kicad_mod")).unwrap();
        assert!(
            fp.model.is_none(),
            "wrl-only footprint should have model=None"
        );
    }

    #[test]
    fn prefers_kicad_embed_listed_second() {
        let content = make_footprint(
            r#"(model "a.step" (offset (xyz 0 0 0)) (rotate (xyz 0 0 0)))
  (model "kicad-embed://steps/b.step" (offset (xyz 0 0 0)) (rotate (xyz 90 0 0)))"#,
        );
        let fp = parse_content(&content, Path::new("test.kicad_mod")).unwrap();
        let model = fp.model.expect("should have a model");
        assert!(model.path.starts_with("kicad-embed://"));
    }

    #[test]
    fn ignores_embedded_wrl_when_step_exists() {
        let content = make_footprint(
            r#"(model "kicad-embed://models/a.wrl" (offset (xyz 0 0 0)) (rotate (xyz 0 0 0)))
  (model "b.step" (offset (xyz 1 2 3)) (rotate (xyz 90 0 0)))"#,
        );
        let fp = parse_content(&content, Path::new("test.kicad_mod")).unwrap();
        let model = fp.model.expect("should have a usable STEP model");
        assert_eq!(model.path, "b.step");
    }

    #[test]
    fn no_model_block_yields_none() {
        let content = make_footprint("");
        let fp = parse_content(&content, Path::new("test.kicad_mod")).unwrap();
        assert!(fp.model.is_none());
    }

    #[test]
    fn classifies_smd_tht_and_mixed_footprints() {
        let smd = parse_content(&make_footprint(""), Path::new("test.kicad_mod")).unwrap();
        assert_eq!(smd.footprint_kind(), FootprintKind::SmdOnly);

        let tht = parse_content(
            r#"(footprint "test"
  (pad "1" thru_hole circle (at 0 0) (size 1 1) (drill 0.5) (layers "*.Cu"))
)"#,
            Path::new("test.kicad_mod"),
        )
        .unwrap();
        assert_eq!(tht.footprint_kind(), FootprintKind::ThtOnly);

        let mixed = parse_content(
            r#"(footprint "test"
  (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu"))
  (pad "2" thru_hole circle (at 2 0) (size 1 1) (layers "*.Cu"))
)"#,
            Path::new("test.kicad_mod"),
        )
        .unwrap();
        assert_eq!(mixed.footprint_kind(), FootprintKind::Mixed);
    }

    #[test]
    fn connected_holes_use_drill_geometry_and_ignore_mechanical_holes() {
        let fp = parse_content(
            r#"(footprint "test"
  (pad "" thru_hole circle (at -2 0) (size 3 3) (drill 1.4) (layers "*.Cu"))
  (pad "1" thru_hole circle (at 0 0) (size 2 2) (drill 0.6) (layers "*.Cu"))
  (pad "2" np_thru_hole circle (at 2 0) (size 2 2) (drill 1.2) (layers "*.Cu"))
)"#,
            Path::new("test.kicad_mod"),
        )
        .unwrap();

        assert_eq!(fp.physical_drills.len(), 3);
        assert_eq!(fp.connected_holes.len(), 1);
        assert_eq!(fp.mechanical_drills.len(), 2);
        assert_eq!(fp.thru_hole_pad_count, 3);
        assert_eq!(fp.physical_drills[0].size, [1.4, 1.4]);
        assert_eq!(fp.physical_drills[2].size, [1.2, 1.2]);
        assert_eq!(fp.connected_holes[0].size, [0.6, 0.6]);
        assert_eq!(fp.mechanical_drills[0].size, [1.4, 1.4]);
        assert_eq!(fp.mechanical_drills[1].size, [1.2, 1.2]);
        assert_eq!(fp.footprint_kind(), FootprintKind::ThtOnly);
    }

    #[test]
    fn reads_pad_numbers_without_quotes() {
        let fp = parse_content(
            r#"(module test (layer F.Cu)
  (pad 1 thru_hole circle (at 0 0) (size 2 2) (drill 1) (layers *.Cu))
  (pad "" np_thru_hole circle (at 5 0) (size 1 1) (drill 1) (layers *.Cu))
  (pad 2 smd rect (at 2 0) (size 1 1) (layers F.Cu))
  (pad A3 smd rect (at 4 0) (size 1 1) (layers F.Cu))
)"#,
            Path::new("test.kicad_mod"),
        )
        .unwrap();

        let numbers: Vec<_> = fp.lands.iter().map(|(number, _)| number).collect();
        assert_eq!(numbers, ["2", "A3"]);
        assert_eq!(fp.connected_holes.len(), 1);
        assert_eq!(fp.mechanical_drills.len(), 1);
    }

    #[test]
    fn thermal_vias_and_paste_pads_belong_to_their_land() {
        let fp = parse_content(
            r#"(footprint "test"
  (pad "1" smd rect (at -3 0) (size 1 0.5) (layers "F.Cu"))
  (pad "9" smd rect (at 0 0) (size 3 3) (layers "F.Cu"))
  (pad "9" smd rect (at 0.75 0.75) (size 1.2 1.2) (layers "F.Cu" "F.Paste"))
  (pad "9" thru_hole circle (at 1 1) (size 0.5 0.5) (drill 0.2) (layers "*.Cu"))
  (pad "2" thru_hole circle (at 1 -1) (size 0.5 0.5) (drill 0.2) (layers "*.Cu"))
  (pad "9" thru_hole circle (at 4 0) (size 0.5 0.5) (drill 0.2) (layers "*.Cu"))
  (pad "9" smd rect (at 1.4 0) (size 1 1) (layers "F.Cu"))
  (pad "9" thru_hole oval (at 2.2 0) (size 2 0.5) (drill 0.4 (offset -0.9 0)) (layers "*.Cu"))
)"#,
            Path::new("test.kicad_mod"),
        )
        .unwrap();

        let lands: Vec<_> = fp.lands.iter().map(|(_, land)| land.at).collect();
        // A pad that reaches past the land adds copper, so it stays.
        assert_eq!(lands, [[-3.0, 0.0], [0.0, 0.0], [1.4, 0.0]]);
        // Another net's hole and holes outside the land stay pins.
        let holes: Vec<_> = fp.connected_holes.iter().map(|hole| hole.at).collect();
        assert_eq!(holes, [[1.0, -1.0], [4.0, 0.0], [2.2, 0.0]]);
    }

    #[test]
    fn drill_offset_moves_the_copper_and_not_the_hole() {
        let fp = parse_content(
            r#"(footprint "test"
  (pad "1" thru_hole rect (at 2 3 90) (size 1 2) (drill 0.8 (offset 0.5 0)) (layers "*.Cu"))
  (pad "2" smd rect (at 6 3 90) (size 1 2) (drill (offset 0.5 0)) (layers "F.Cu"))
)"#,
            Path::new("test.kicad_mod"),
        )
        .unwrap();

        assert_eq!(fp.connected_holes[0].at, [2.0, 3.0]);
        // At 90 degrees the pad's own +X points up the board, toward -Y.
        let [x, y] = fp.lands[0].1.at;
        assert!((x - 6.0).abs() < 1e-9 && (y - 2.5).abs() < 1e-9);
    }

    #[test]
    fn outline_covers_every_shape_but_not_the_pin_1_dot() {
        let outline = |graphics: &str| {
            parse_content(&make_footprint(graphics), Path::new("test.kicad_mod"))
                .unwrap()
                .fab
        };
        assert_eq!(
            outline(
                r#"(fp_rect (start -2 -1) (end 2 1) (layer "F.Fab"))
  (fp_poly (pts (xy 2 0) (xy 3 1) (xy 2 1)) (layer "F.Fab"))
  (fp_arc (start -2 -1) (mid 0 -1.5) (end 2 -1) (layer "F.Fab"))
  (fp_circle (center -4 -2) (end -3.8 -2) (layer "F.Fab"))"#
            ),
            Some([-2.0, -1.5, 3.0, 1.0])
        );
        // Three quarters of a circle: its left edge is none of the three points.
        let arc = outline(
            r#"(fp_arc (start 5 0) (mid -3.5355339 3.5355339) (end 0 -5) (layer "F.Fab"))"#,
        )
        .unwrap();
        for (found, expected) in arc.iter().zip([-5.0, -5.0, 5.0, 5.0]) {
            assert!((found - expected).abs() < 1e-6, "{arc:?}");
        }
        assert_eq!(
            outline(
                r#"(fp_circle (center 0 0) (end 4 0) (layer "F.Fab"))
  (fp_line (start -1 0) (end 1 0) (layer "F.Fab"))"#
            ),
            Some([-4.0, -4.0, 4.0, 4.0])
        );
    }

    #[test]
    fn require_model_error_message_distinguishes_cases() {
        let wrl_content =
            make_footprint(r#"(model "only.wrl" (offset (xyz 0 0 0)) (rotate (xyz 0 0 0)))"#);
        let fp = parse_content(&wrl_content, Path::new("test.kicad_mod")).unwrap();
        let err = fp.require_model().unwrap_err();
        assert!(
            format!("{err}").contains("no usable STEP model"),
            "error should mention no usable STEP model, got: {err}"
        );
    }

    #[test]
    fn single_step_model_selected() {
        let content =
            make_footprint(r#"(model "part.step" (offset (xyz 1 2 3)) (rotate (xyz 0 0 90)))"#);
        let fp = parse_content(&content, Path::new("test.kicad_mod")).unwrap();
        let model = fp.model.expect("should have a model");
        assert_eq!(model.path, "part.step");
        assert_eq!(model.rotate.z, 90);
    }
}
