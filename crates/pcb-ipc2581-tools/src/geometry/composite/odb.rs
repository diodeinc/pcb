//! A board as it looks from either side, drawn by
//! [`pcb_ir::render::composite`] from an ODB++ product model: the matrix's
//! outer copper, mask and legend rows, the drills that open onto each side,
//! and the step's profile.

use std::collections::hash_map::{Entry, HashMap};

use anyhow::{Context, Result, anyhow};
use odbpp::Job;
use odbpp::to_artwork::{LayerReader, Matrix, MatrixLayer, positive_objects, step_profile};
use pcb_ir::dialects::artwork::Object;
use pcb_ir::render::composite::{Composite, CompositeStyle, Fabrication, Face};

use super::{mask_color, rgb};
use crate::BoardSide;
use crate::accessors::{ColorInfo, SurfaceFinishCategory, SurfaceFinishInfo};

/// Draw `sides` of `step`, left to right.
pub fn odb_composite(job: &Job, step: &str, sides: &[BoardSide]) -> Result<Composite<()>> {
    let matrix = Matrix::read(job)?;
    let board: Vec<&MatrixLayer> = matrix
        .layers
        .iter()
        .filter(|layer| layer.context == "board")
        .collect();
    let is_copper =
        |layer: &&MatrixLayer| matches!(layer.kind.as_str(), "signal" | "power_ground" | "mixed");
    let first = board
        .iter()
        .position(is_copper)
        .context("the matrix has no copper layer")?;
    let last = board.iter().rposition(is_copper).expect("a copper layer");
    let metadata = job
        .file("misc/metadata.xml")
        .map(|f| String::from_utf8_lossy(&f.data));
    let metadata = metadata.as_deref().unwrap_or("");
    let mut composite = Composite::new();
    let mut reader = LayerReader::new(job, &matrix);
    let mut drills: HashMap<usize, Vec<Object<()>>> = HashMap::new();
    let mut faces = Vec::with_capacity(sides.len());
    for &side in sides {
        let top = side == BoardSide::Top;
        // What lies above the first copper is the top's, below the last the
        // bottom's.
        let outside = |index: usize| if top { index < first } else { index > last };
        let mut face = Face {
            side: side.ir_side(),
            style: style(metadata, side),
            copper: reader.read_layer(
                &mut composite.artwork,
                step,
                board[if top { first } else { last }],
            )?,
            masked: false,
            openings: Vec::new(),
            legend: Vec::new(),
            cutouts: Vec::new(),
        };
        let mut layer_image = |layer| {
            let objects = reader.read_layer(&mut composite.artwork, step, layer)?;
            positive_objects(&mut composite.artwork, objects)
        };
        for (index, layer) in board.iter().enumerate() {
            match layer.kind.as_str() {
                "solder_mask" if outside(index) => {
                    face.masked = true;
                    face.openings.extend(layer_image(layer)?);
                }
                "silk_screen" if outside(index) => face.legend.extend(layer_image(layer)?),
                "drill" if opens_onto(layer, board[first], board[last], top) => {
                    let cached = match drills.entry(index) {
                        Entry::Occupied(e) => e.into_mut(),
                        Entry::Vacant(e) => e.insert(layer_image(layer)?),
                    };
                    face.cutouts.extend_from_slice(cached);
                }
                _ => {}
            }
        }
        faces.push(face);
    }
    let material = composite
        .material(step_profile(job, step)?)
        .with_context(|| format!("step `{step}` has no closed profile"))?;
    composite
        .draw(&material, &Fabrication::default(), faces)
        .map_err(|error| anyhow!("invalid composite artwork: {error}"))?;
    Ok(composite)
}

/// Whether a drill row opens onto the top or the bottom: its span starts at
/// the first copper row or ends at the last. A row without a span goes
/// through.
fn opens_onto(drill: &MatrixLayer, first: &MatrixLayer, last: &MatrixLayer, top: bool) -> bool {
    drill.span.as_ref().is_none_or(|(from, to)| match top {
        true => from == &first.name || to == &first.name,
        false => from == &last.name || to == &last.name,
    })
}

/// The colours `misc/metadata.xml` gives `side`: its mask, its legend and the
/// surface finish. What it leaves unsaid keeps the default.
fn style(metadata: &str, side: BoardSide) -> CompositeStyle {
    let value = |name: &str| {
        let node = metadata.split(&format!("name=\"{name}\"")).nth(1)?;
        let value = node.split("value=\"").nth(1)?.split('"').next()?;
        (!value.is_empty()).then(|| value.to_owned())
    };
    let ink = |what: &str| {
        value(&format!("{side}_{what}_color")).map(|name| ColorInfo {
            name: Some(name),
            rgb: None,
        })
    };
    let finish = value("surface_finish_pads").map(|name| SurfaceFinishInfo {
        name,
        category: SurfaceFinishCategory::Other,
    });
    CompositeStyle::with_colors(
        ink("soldermask").as_ref().and_then(mask_color),
        ink("legend").and_then(|ink| Some(rgb(ink.rgb_color()?))),
        finish.map(|finish| rgb(finish.rgb_color())),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcb_ir::dialects::artwork::compose_owner_regions;
    use pcb_ir::geom::{Point, Resolution};

    #[test]
    fn mask_clear_feature_does_not_paint_copper_or_legend() {
        let matrix = "\
STEP {\nCOL=1\nNAME=PCB\n}\n\
LAYER {\nROW=1\nCONTEXT=BOARD\nTYPE=SILK_SCREEN\nNAME=SILK\nPOLARITY=POSITIVE\n}\n\
LAYER {\nROW=2\nCONTEXT=BOARD\nTYPE=SOLDER_MASK\nNAME=MASK\nPOLARITY=POSITIVE\n}\n\
LAYER {\nROW=3\nCONTEXT=BOARD\nTYPE=SIGNAL\nNAME=TOP\nPOLARITY=POSITIVE\n}\n\
LAYER {\nROW=4\nCONTEXT=BOARD\nTYPE=DRILL\nNAME=DRILL\nPOLARITY=POSITIVE\n}\n";
        let profile = "\
UNITS=MM\nS P 0\nOB 0 0 I\nOS 10 0\nOS 10 10\nOS 0 10\nOS 0 0\nOE\nSE\n";
        // Large positive mask opening at (5,5) (r=3mm) with smaller concentric clear feature (r=1mm).
        // Empty legend and empty copper.
        let mask = "UNITS=MM\n$0 r6000\n$1 r2000\nP 5 5 0 P 0 0\nP 5 5 1 N 0 0\n";
        let files = [
            ("matrix/matrix", matrix),
            ("misc/info", "UNITS=MM\n"),
            ("steps/pcb/profile", profile),
            ("steps/pcb/layers/mask/features", mask),
            (
                "steps/pcb/layers/drill/features",
                "$0 r500\nP 2 2 0 P 0 0\nP 3 2 0 N 0 0\n",
            ),
        ]
        .into_iter()
        .map(|(p, t)| (format!("m/{p}"), t.as_bytes().to_vec()));
        let job = Job::from_files("test", files).remove(0);

        let composite = odb_composite(&job, "pcb", &[BoardSide::Top]).unwrap();
        let options = pcb_ir::render::RenderOptions::default()
            .with_accuracy(pcb_ir::geom::GeometryAccuracy::micrometres(1));
        pcb_ir::render::artwork_svg(&composite.artwork, &options).unwrap();
        let (layers, _) =
            compose_owner_regions(&composite.artwork, |_| Some(()), Resolution::default()).unwrap();
        let layer_image = |name: &str| {
            let idx = composite
                .artwork
                .layers
                .iter()
                .position(|l| l.name == name)
                .expect("layer exists");
            layers[idx]
                .first()
                .map(|(_, set)| set.clone())
                .unwrap_or_else(|| pcb_ir::geom::ContourSet::empty(Resolution::default()))
        };

        // Legend and Copper must stay completely empty (not painted by the mask's clear feature).
        assert!(layer_image("Legend").is_empty());
        assert!(layer_image("Copper").is_empty());
        let substrate = layer_image("Substrate");
        assert!(!substrate.contains_point(Point::new(2.0, 2.0)));
        assert!(substrate.contains_point(Point::new(3.0, 2.0)));
        // Mask covers the center island (5,5) and outside the opening (1,1), while opening the ring at (7,5).
        let mask_img = layer_image("Mask");
        assert!(mask_img.contains_point(Point::new(5.0, 5.0)));
        assert!(mask_img.contains_point(Point::new(1.0, 1.0)));
        assert!(!mask_img.contains_point(Point::new(7.0, 5.0)));
    }
}
