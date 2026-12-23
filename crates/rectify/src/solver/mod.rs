//! Finds the placement of a STEP model that fits its footprint best.
//!
//! Every axis-aligned rotation proposes seating heights and XY translations
//! ([`candidates`]), and one score ranks them all ([`evidence`]).

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::footprint::{self, FootprintData};
use crate::mesh::{self, MeshData};
use crate::pose::{EulerPose, candidate_poses};

mod candidates;
mod evidence;

pub use evidence::Evidence;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateResult {
    pub pose: EulerPose,
    pub translation: [f64; 2],
    pub z_offset: f64,
    pub score: f64,
    pub translation_source: String,
}

impl CandidateResult {
    /// The placement as KiCad's `(offset (xyz ...))`, whose Y points up the board.
    pub fn offset(&self) -> [f64; 3] {
        [self.translation[0], -self.translation[1], self.z_offset]
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SolveReport {
    pub path: PathBuf,
    pub footprint: String,
    pub previous_rotate: [i32; 3],
    pub previous_offset: [f64; 3],
    pub best: Option<CandidateResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ranked: Vec<CandidateResult>,
}

pub fn solve_best(fp: &FootprintData) -> Result<CandidateResult> {
    rank_poses(fp)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("solver produced no candidates"))
}

pub fn solve_json(path: &Path, include_ranked: bool) -> Result<SolveReport> {
    let fp = footprint::parse(path)?;
    let mut ranked = rank_poses(&fp)?;
    let best = ranked.first().cloned();
    if !include_ranked {
        ranked.clear();
    }
    Ok(SolveReport {
        path: path.to_path_buf(),
        footprint: fp.name.clone(),
        previous_rotate: fp
            .require_model()
            .map(|m| [m.rotate.x, m.rotate.y, m.rotate.z])
            .unwrap_or([0, 0, 0]),
        previous_offset: fp.require_model().map(|m| m.offset).unwrap_or([0.0; 3]),
        best,
        ranked,
    })
}

fn load_step_bytes(fp: &FootprintData) -> Result<Cow<'_, [u8]>> {
    let model = fp.require_model()?;
    if let Some(bytes) = &model.embedded_step {
        return Ok(Cow::Borrowed(bytes));
    }
    if model.path.starts_with("kicad-embed://") {
        anyhow::bail!(
            "footprint references embedded model {} but no embedded bytes were found",
            model.filename
        );
    }
    let p = Path::new(&model.path);
    let resolved = if p.is_absolute() {
        p.to_path_buf()
    } else {
        fp.path.parent().unwrap_or(Path::new(".")).join(p)
    };
    let bytes = std::fs::read(&resolved)
        .with_context(|| format!("failed to read STEP at {}", resolved.display()))?;
    Ok(Cow::Owned(bytes))
}

/// Every placement the solver scores for a footprint, after `origin` becomes the
/// STEP file's origin.
pub fn placements(
    fp: &FootprintData,
    origin: [f64; 3],
) -> Result<Vec<(CandidateResult, Evidence)>> {
    let mut mesh = mesh::tessellate(&load_step_bytes(fp)?)?;
    for (value, shift) in mesh.vertices.iter_mut().zip(origin.into_iter().cycle()) {
        *value -= shift;
    }
    let board = evidence::Board::new(fp)?;
    Ok(candidate_poses()
        .par_iter()
        .flat_map_iter(|&pose| candidates::placements(&board, &mesh, pose))
        .collect())
}

fn rank_poses(fp: &FootprintData) -> Result<Vec<CandidateResult>> {
    let mesh = mesh::tessellate(&load_step_bytes(fp)?)?;
    rank_mesh_poses(fp, &mesh)
}

/// The best placement in each rotation, best first.
fn rank_mesh_poses(fp: &FootprintData, mesh: &MeshData) -> Result<Vec<CandidateResult>> {
    let board = evidence::Board::new(fp)?;
    let mut ranked: Vec<CandidateResult> = candidate_poses()
        .par_iter()
        .filter_map(|&pose| candidates::best_for_pose(&board, mesh, pose))
        .collect();
    ranked.sort_by(|a, b| b.score.total_cmp(&a.score));
    Ok(ranked)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimum and maximum corner, in the STEP frame (Y up, Z away from the board).
    type Block = [[f64; 3]; 2];

    const PLASTIC: u16 = 0;
    const METAL: u16 = 1;

    /// A model made of blocks, with its STEP origin moved to `origin`.
    fn model(blocks: &[(u16, Block)], origin: [f64; 3]) -> MeshData {
        const FACES: [[u32; 4]; 6] = [
            [0, 1, 3, 2],
            [4, 5, 7, 6],
            [0, 1, 5, 4],
            [2, 3, 7, 6],
            [0, 2, 6, 4],
            [1, 3, 7, 5],
        ];
        let mut mesh = MeshData {
            vertices: Vec::new(),
            faces: Vec::new(),
            materials: Vec::new(),
        };
        for (material, block) in blocks {
            let base = mesh.num_vertices() as u32;
            for corner in 0..8 {
                for axis in 0..3 {
                    mesh.vertices
                        .push(block[(corner >> axis) & 1][axis] - origin[axis]);
                }
            }
            for [a, b, c, d] in FACES {
                mesh.faces.extend([a, b, c, a, c, d].map(|i| base + i));
                mesh.materials.extend([*material; 2]);
            }
        }
        mesh
    }

    /// Asserts that the best placement keeps the part upright and unrotated and
    /// puts the STEP origin at `offset`, in KiCad's `(offset (xyz ...))` frame.
    fn assert_placed(footprint: &str, mesh: &MeshData, offset: [f64; 3]) {
        let fp = footprint::parse_content(footprint, Path::new("test.kicad_mod")).unwrap();
        let best = rank_mesh_poses(&fp, mesh).unwrap().remove(0);
        let found = best.offset();
        assert_eq!(best.pose, EulerPose { x: 0, y: 0, z: 0 }, "{best:?}");
        for axis in 0..3 {
            assert!(
                (found[axis] - offset[axis]).abs() <= 0.1,
                "expected {offset:?}, found {best:?}"
            );
        }
    }

    /// TO-263 shape: the lands reach past the leads and the tab by different
    /// amounts, and the tab land is drawn as nested pads. Turned by 180 degrees
    /// the part fits its outline as well, but its tab shorts the lead lands.
    #[test]
    fn power_package_keeps_its_tab_off_the_lead_lands() {
        let rows = [-3.81, -2.54, -1.27, 1.27, 2.54, 3.81];
        let leads: String = rows
            .iter()
            .enumerate()
            .map(|(i, y)| {
                format!(r#"(pad "{i}" smd rect (at -7.65 {y}) (size 4.6 0.8) (layers "F.Cu"))"#)
            })
            .collect();
        let footprint = format!(
            r#"(footprint "test"
  (fp_rect (start -9.325 -5) (end 5.625 5) (layer "F.Fab"))
  {leads}
  (pad "tab" smd rect (at -0.925 -2.775) (size 4.55 5.25) (layers "F.Cu"))
  (pad "tab" smd rect (at 1.5 0) (size 9.4 10.8) (layers "F.Cu"))
  (pad "tab" smd rect (at 3.925 2.775) (size 4.55 5.25) (layers "F.Cu"))
)"#
        );
        let mut part = vec![
            (PLASTIC, [[-4.625, -5.0, 0.1], [4.625, 5.0, 4.4]]),
            (METAL, [[-2.4, -4.5, 0.0], [5.625, 4.5, 1.27]]),
        ];
        for y in rows {
            part.push((METAL, [[-9.325, y - 0.3, 0.0], [-7.0, y + 0.3, 0.5]]));
            part.push((METAL, [[-7.5, y - 0.3, 0.4], [-4.5, y + 0.3, 3.0]]));
        }
        assert_placed(&footprint, &model(&part, [0.0; 3]), [0.0; 3]);
    }

    /// The STEP origin sits inside the pins, so Z = 0 would hold the body above
    /// the board.
    #[test]
    fn through_hole_body_rests_on_the_board_when_the_step_origin_is_arbitrary() {
        let footprint = r#"(footprint "test"
  (fp_rect (start -1.5 -2) (end 6.5 3) (layer "F.Fab"))
  (pad "1" thru_hole circle (at 0 0) (size 1.7 1.7) (drill 1) (layers "*.Cu"))
  (pad "2" thru_hole circle (at 2.5 0) (size 1.7 1.7) (drill 1) (layers "*.Cu"))
  (pad "3" thru_hole circle (at 5 0) (size 1.7 1.7) (drill 1) (layers "*.Cu"))
)"#;
        let pin = |x: f64| (METAL, [[x - 0.32, -0.32, -3.0], [x + 0.32, 0.32, 1.0]]);
        let part = [
            (PLASTIC, [[-1.5, -3.0, 0.0], [6.5, 2.0, 8.0]]),
            pin(0.0),
            pin(2.5),
            pin(5.0),
        ];
        let origin = [1.3, -0.7, -0.9];
        assert_placed(footprint, &model(&part, origin), origin);
    }

    /// The part turned over, as if its model were drawn upside down.
    fn upside_down(part: &[(u16, Block)]) -> Vec<(u16, Block)> {
        let turn = |[x, y, z]: [f64; 3]| [x, -y, -z];
        part.iter()
            .map(|&(material, [min, max])| {
                let ([x0, y1, z1], [x1, y0, z0]) = (turn(min), turn(max));
                (material, [[x0, y0, z0], [x1, y1, z1]])
            })
            .collect()
    }

    /// Asserts that the best placement turns a model back over that is drawn
    /// upside down, with its Z axis pointing into the board.
    fn assert_turned_over(footprint: &str, part: &[(u16, Block)]) {
        let fp = footprint::parse_content(footprint, Path::new("test.kicad_mod")).unwrap();
        let best = rank_mesh_poses(&fp, &model(&upside_down(part), [0.0; 3]))
            .unwrap()
            .remove(0);
        let up = crate::raster::board_frame_matrix(best.pose).z_axis;
        assert!(up.z < -0.5, "{best:?}");
    }

    /// The top and the bottom of a leadless package are equally flat and fit the
    /// outline equally well. Only the metal tells which side is soldered.
    #[test]
    fn leadless_package_puts_its_terminals_on_the_lands() {
        let rows = [-0.8, -0.4, 0.0, 0.4, 0.8];
        let mut lands = String::new();
        let mut part = vec![(PLASTIC, [[-0.9, -1.0, 0.02], [0.9, 1.0, 0.55]])];
        for (i, y) in rows.iter().enumerate() {
            for (side, x) in [-0.75, 0.75].into_iter().enumerate() {
                let number = i + rows.len() * side;
                lands += &format!(
                    r#"(pad "{number}" smd rect (at {x} {y}) (size 0.5 0.2) (layers "F.Cu"))"#
                );
                part.push((METAL, [[x - 0.15, y - 0.1, 0.0], [x + 0.15, y + 0.1, 0.15]]));
            }
        }
        let footprint = format!(
            r#"(footprint "test"
  (fp_rect (start -0.9 -1) (end 0.9 1) (layer "F.Fab"))
  {lands}
)"#
        );
        assert_turned_over(&footprint, &part);
    }

    /// Turned over, the body goes through the board and covers every drill.
    #[test]
    fn body_through_the_board_does_not_count_as_pins() {
        let footprint = r#"(footprint "test"
  (fp_rect (start -3 -2) (end 8 9) (layer "F.Fab"))
  (pad "1" thru_hole circle (at 0 0) (size 1.7 1.7) (drill 1) (layers "*.Cu"))
  (pad "2" thru_hole circle (at 2.5 0) (size 1.7 1.7) (drill 1) (layers "*.Cu"))
  (pad "3" thru_hole circle (at 5 0) (size 1.7 1.7) (drill 1) (layers "*.Cu"))
)"#;
        let pin = |x: f64| (METAL, [[x - 0.32, -0.32, -3.0], [x + 0.32, 0.32, 1.0]]);
        // The housing overhangs the drawn outline, so the outline says little.
        let part = [
            (PLASTIC, [[-3.0, -9.0, 0.0], [8.0, 2.0, 6.0]]),
            (PLASTIC, [[-3.0, -12.0, 1.0], [8.0, -9.0, 5.0]]),
            pin(0.0),
            pin(2.5),
            pin(5.0),
        ];
        assert_turned_over(footprint, &part);
    }
}
