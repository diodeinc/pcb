//! Parse `.kicad_mod` footprints via `pcb-sexpr`.
//!
//! Only the subset of the sexpr that the pose solver needs is extracted:
//! pads (with SMD/THT classification and F.Cu filter), holes, silk/fab/
//! courtyard outline bounds, and the `(model ...)` block's path/rotate/offset
//! plus any embedded STEP bytes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use pcb_ir::geom::{BBox, ContourSet, Resolution};
use pcb_sexpr::{Sexpr, SexprKind};

use crate::geometry::{self, Drill};
use crate::pose::EulerPose;

/// Everything the pose solver needs from a `.kicad_mod` file.
#[derive(Debug)]
pub struct FootprintData {
    pub path: PathBuf,
    pub name: String,
    pub lands: Vec<Land>,
    /// Holes that a pin of the model goes through.
    pub connected_holes: Vec<Drill>,
    /// Holes that carry no pad number or no plating, such as those for
    /// alignment pegs.
    pub mechanical_drills: Vec<Drill>,
    /// Bounds `[min_x, min_y, max_x, max_y]` of the outline on each layer.
    pub silk: Option<[f64; 4]>,
    pub fab: Option<[f64; 4]>,
    pub courtyard: Option<[f64; 4]>,
    /// The selected model block, if a usable one was found. `None` when all
    /// model blocks reference unusable formats (e.g. `.wrl` only) or the
    /// footprint has no `(model ...)` block at all.
    pub model: Option<ModelSpec>,
}

impl FootprintData {
    pub fn footprint_kind(&self) -> FootprintKind {
        match (!self.lands.is_empty(), self.drills().next().is_some()) {
            (true, true) => FootprintKind::Mixed,
            (true, false) => FootprintKind::SmdOnly,
            (false, true) => FootprintKind::ThtOnly,
            (false, false) => FootprintKind::Other,
        }
    }

    /// Every hole, connected ones first.
    pub fn drills(&self) -> impl Iterator<Item = &Drill> {
        self.connected_holes.iter().chain(&self.mechanical_drills)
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

/// A connected piece of front copper that one lead or terminal is soldered to.
#[derive(Debug, Clone)]
pub struct Land {
    pub number: String,
    pub copper: ContourSet,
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

    let mut pads: Vec<Pad> = Vec::new();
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
                pads.push(parse_pad(list)?);
            }
            "fp_line" | "fp_rect" | "fp_poly" | "fp_arc" | "fp_circle" | "fp_curve" => {
                let layer = find_list(list, "layer")
                    .and_then(|l| l.get(1))
                    .and_then(|s| s.as_str().or_else(|| s.as_sym()));
                let target = match layer {
                    Some("F.SilkS") => &mut silk,
                    Some("F.Fab") => &mut fab,
                    Some("F.CrtYd") => &mut courtyard,
                    _ => continue,
                };
                target.extend(geometry::graphic_path(list).map(|path| Graphic {
                    bounds: path.bbox,
                    is_circle: geometry::is_circle(&path),
                }));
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

    if !pads.iter().any(|pad| pad.is_on_front) {
        bail!("footprint has no F.Cu pads");
    }
    let lands = connect_lands(&pads)?;
    let mut connected_holes = Vec::new();
    let mut mechanical_drills = Vec::new();
    for pad in pads {
        let Some(drill) = pad.drill else { continue };
        if !pad.is_plated || pad.number.trim().is_empty() {
            mechanical_drills.push(drill);
        } else if !is_thermal_via(&drill, &pad.number, &lands) {
            connected_holes.push(drill);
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

    Ok(FootprintData {
        path: path.to_path_buf(),
        name,
        lands,
        connected_holes,
        mechanical_drills,
        silk: outline_bounds(&silk),
        fab: outline_bounds(&fab),
        courtyard: outline_bounds(&courtyard),
        model,
    })
}

/// True for a via that stitches a copper land, such as an exposed pad, to
/// other layers. No model pin goes through it.
fn is_thermal_via(drill: &Drill, number: &str, lands: &[Land]) -> bool {
    const MAX_VIA_DRILL_MM: f64 = 0.5;
    drill.length() <= MAX_VIA_DRILL_MM
        && lands
            .iter()
            .any(|land| land.number == number && land.copper.contains_point(drill.center()))
}

/// The lands that the SMD pads form. A land is often drawn as several pads of
/// the same number that overlap, for its outline or its solder paste openings.
fn connect_lands(pads: &[Pad]) -> Result<Vec<Land>> {
    let mut by_number: BTreeMap<&str, Vec<ContourSet>> = BTreeMap::new();
    for pad in pads {
        let copper = by_number.entry(&pad.number).or_default();
        copper.extend(pad.land.clone());
    }
    let mut lands = Vec::new();
    for (number, copper) in by_number {
        let copper = ContourSet::union_all(Resolution::default(), copper)
            .with_context(|| format!("copper of pad {number:?}"))?;
        lands.extend(
            copper
                .connected_components()
                .into_iter()
                .map(|copper| Land {
                    number: number.to_string(),
                    copper,
                }),
        );
    }
    Ok(lands)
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

struct Pad {
    number: String,
    is_on_front: bool,
    is_plated: bool,
    /// Copper of an SMD pad on the front.
    land: Option<ContourSet>,
    /// Hole of a through-hole pad.
    drill: Option<Drill>,
}

/// Parses `(pad "<number>" <type> <shape> (at x y [angle]) (size w h) (layers ...))`.
fn parse_pad(list: &[Sexpr]) -> Result<Pad> {
    // KiCad 5 and older write the number without quotes.
    let text = |index| {
        list.get(index)
            .and_then(Sexpr::atom_text)
            .unwrap_or_default()
    };
    let (number, kind) = (text(1), text(2));
    let has_layer = |names: &[&str]| {
        find_list(list, "layers")
            .unwrap_or_default()
            .iter()
            .any(|layer| layer.atom_text().is_some_and(|l| names.contains(&&*l)))
    };
    let is_plated = kind == "thru_hole";
    let is_on_f_cu = has_layer(&["F.Cu"]);
    let land = if kind == "smd" && is_on_f_cu {
        geometry::pad_copper(list).with_context(|| format!("pad {number:?}"))?
    } else {
        None
    };
    Ok(Pad {
        number: number.to_string(),
        is_on_front: is_on_f_cu || (is_plated && has_layer(&["*.Cu", "F&B.Cu"])),
        is_plated,
        land,
        drill: (is_plated || kind == "np_thru_hole")
            .then(|| geometry::pad_drill(list))
            .flatten(),
    })
}

/// One graphic item on an outline layer.
struct Graphic {
    bounds: BBox,
    is_circle: bool,
}

/// Bounds of a component outline. A circle much smaller than the rest of the
/// layer is a pin-1 dot, which often sits outside the body, so it is left out.
fn outline_bounds(graphics: &[Graphic]) -> Option<[f64; 4]> {
    let size = |b: BBox| b.width().max(b.height());
    let lines = graphics
        .iter()
        .filter(|g| !g.is_circle)
        .fold(BBox::empty(), |all, g| all.union(g.bounds));
    let has_round_body = lines.is_empty()
        || graphics
            .iter()
            .any(|g| g.is_circle && size(g.bounds) >= 0.5 * size(lines));
    let all = graphics
        .iter()
        .filter(|g| has_round_body || !g.is_circle)
        .fold(BBox::empty(), |all, g| all.union(g.bounds));
    (!all.is_empty()).then_some([all.min.x, all.min.y, all.max.x, all.max.y])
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

pub(crate) fn find_list<'a>(list: &'a [Sexpr], name: &str) -> Option<&'a [Sexpr]> {
    list.iter()
        .filter_map(Sexpr::as_list)
        .find(|l| l.first().and_then(Sexpr::as_sym) == Some(name))
}

pub(crate) fn read_xy(list: &[Sexpr]) -> (f64, f64) {
    let x = list.get(1).and_then(read_number).unwrap_or(0.0);
    let y = list.get(2).and_then(read_number).unwrap_or(0.0);
    (x, y)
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

pub(crate) fn read_number(s: &Sexpr) -> Option<f64> {
    match &s.kind {
        SexprKind::Int(n) => Some(*n as f64),
        SexprKind::F64(f) => Some(*f),
        SexprKind::Symbol(s) | SexprKind::String(s) => s.parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use pcb_ir::geom::Point;

    use super::*;

    fn parse_text(content: &str) -> FootprintData {
        parse_content(content, Path::new("test.kicad_mod")).unwrap()
    }

    /// The lands of a footprint made of `pads`.
    fn lands(pads: &str) -> Vec<Land> {
        parse_text(&format!(r#"(footprint "test" {pads})"#)).lands
    }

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
    fn custom_pads_cover_their_anchor_and_primitives() {
        // A square ring around the anchor, and a bar from the anchor out
        // through one side of the ring. Turned 90 degrees, the bar points to -y.
        let lands = lands(
            r#"(pad "2" smd custom (at 5 2 90) (size 0.4 0.4) (layers "F.Cu")
  (options (clearance outline) (anchor rect))
  (primitives
    (gr_rect (start -1 -1) (end 1 1) (width 0.2) (fill no))
    (gr_line (start 0 0) (end 2 0) (width 0.4))))"#,
        );
        assert_eq!(lands.len(), 1);
        for (x, y, is_inside) in [
            (5.0, 2.15, true), // anchor
            (6.0, 2.5, true),  // ring
            (5.0, 0.2, true),  // bar, outside the ring
            (5.5, 2.5, false), // inside the ring
            (5.0, 3.5, false), // the bar turned the wrong way
            (6.5, 2.0, false), // the bar not turned
        ] {
            let found = lands[0].copper.contains_point(Point::new(x, y));
            assert_eq!(found, is_inside, "({x}, {y})");
        }
    }

    #[test]
    fn pads_and_slots_turn_counter_clockwise_on_screen() {
        for shape in ["rect", "roundrect", "oval", "trapezoid"] {
            let lands = lands(&format!(
                r#"(pad "1" smd {shape} (at 0 0 30) (size 4 0.4) (layers "F.Cu"))"#
            ));
            let reaches = |x, y| lands[0].copper.contains_point(Point::new(x, y));
            assert!(reaches(1.5, -0.866) && !reaches(1.5, 0.866), "{shape}");
        }
        let slot = parse_text(
            r#"(footprint "test"
  (pad "1" thru_hole oval (at 0 0 30) (size 5 1) (drill oval 4 0.4) (layers "*.Cu")))"#,
        );
        let opening = slot.connected_holes[0].opening(0.0).unwrap();
        assert!(opening.contains_point(Point::new(1.5, -0.866)));
    }

    #[test]
    fn the_same_copper_gives_the_same_lands_however_it_is_drawn() {
        let inner = r#"(pad "9" smd rect (at 0.75 0.75) (size 1.2 1.2) (layers "F.Cu" "F.Paste"))"#;
        let square = "(xy -1.5 -1.5) (xy 1.5 -1.5) (xy 1.5 1.5) (xy -1.5 1.5)";
        let halves = r#"(pad "9" smd rect (at -0.5 0) (size 2 3) (layers "F.Cu"))
  (pad "9" smd rect (at 0.5 0) (size 2 3) (layers "F.Cu"))"#;
        let custom = format!(
            r#"(pad "9" smd custom (at 0 0) (size 0.5 0.5) (layers "F.Cu")
  (options (anchor rect)) (primitives (gr_poly (pts {square}) (width 0) (fill yes))))"#
        );
        let rect = r#"(pad "9" smd rect (at 0 0) (size 3 3) (layers "F.Cu"))"#;
        for outer in [rect, halves, &custom] {
            let lands = lands(&format!("{outer} {inner}"));
            assert_eq!(lands.len(), 1, "{outer}");
            assert!((lands[0].copper.area() - 9.0).abs() < 1e-3, "{outer}");
        }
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

        let diameters = |drills: &[Drill]| drills.iter().map(|d| d.diameter).collect::<Vec<_>>();
        assert_eq!(diameters(&fp.connected_holes), [0.6]);
        assert_eq!(diameters(&fp.mechanical_drills), [1.4, 1.2]);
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

        let numbers: Vec<_> = fp.lands.iter().map(|land| &land.number).collect();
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

        // The pad that reaches past the land adds its copper to it.
        let bounds: Vec<_> = fp
            .lands
            .iter()
            .map(|land| geometry::bounds(&land.copper))
            .collect();
        assert_eq!(bounds.len(), 2);
        for (found, expected) in bounds[1].iter().zip([-1.5, -1.5, 1.9, 1.5]) {
            assert!((found - expected).abs() < 1e-6, "{bounds:?}");
        }
        // Another net's hole and holes outside the land stay pins.
        let holes: Vec<_> = fp.connected_holes.iter().map(Drill::center).collect();
        assert_eq!(
            holes,
            [(1.0, -1.0), (4.0, 0.0), (2.2, 0.0)].map(|(x, y)| Point::new(x, y))
        );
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

        assert_eq!(fp.connected_holes[0].center(), Point::new(2.0, 3.0));
        // At 90 degrees the pad's own +X points up the board, toward -Y.
        let center = geometry::centroid(&fp.lands[0].copper);
        assert!(center.distance_to(Point::new(6.0, 2.5)) < 1e-6);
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
            r#"(fp_arc (start 5 0) (mid -3.5355339 3.5355339) (end 0 -5) (angle 90) (layer "F.Fab"))"#,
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
    fn a_pin_1_ring_drawn_as_an_arc_is_not_part_of_the_outline() {
        // KiCad 5 arc: center, start point and sweep.
        let fp = parse_text(&make_footprint(
            r#"(fp_line (start -2 -2.5) (end 2 2.5) (layer F.Fab))
  (fp_arc (start 0 -2.5) (end -0.6 -2.5) (angle -359) (layer F.Fab))"#,
        ));
        assert_eq!(fp.fab, Some([-2.0, -2.5, 2.0, 2.5]));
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
