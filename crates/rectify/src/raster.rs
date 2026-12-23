//! Rasterization primitives used by the pose solver.
//!
//! Direct ports of the Python solver's `build_mask_grid` / `build_pose_raster`
//! / `build_contact_grid` stack, reshaped for Rust's ndarray. Coordinate
//! conventions and grid resolution mirror `solver.py` exactly so per-pixel
//! counts and centroids match.

use std::sync::Arc;

use ndarray::Array2;
use pcb_ir::geom::{ContourSet, Point};
use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::geometry;
use crate::mesh::MeshData;
use crate::pose::EulerPose;
use crate::pose::{KICAD_IMPORT_BASIS, Mat3, apply_mat, rotation_matrix_kicad};

pub const RESOLUTION_MM: f64 = 0.10;

#[derive(Debug, Clone)]
pub struct MaskGrid {
    pub mask: Array2<bool>,
    /// `[min_x, min_y, max_x, max_y]` world-space bounds.
    pub bounds: [f64; 4],
    pub resolution_mm: f64,
}

#[derive(Debug, Clone)]
pub struct PoseRaster {
    /// Per-pixel bottom-Z in mm (in the rotated audit frame). `f64::INFINITY`
    /// where no triangle was rasterized.
    pub bottom_z: Array2<f64>,
    /// Material of that lowest surface.
    pub bottom_material: Array2<u16>,
    pub bounds: [f64; 4],
    pub resolution_mm: f64,
}

impl PoseRaster {
    /// The lowest surface point `[x, y, z]` in each covered pixel, by height.
    pub fn surface_by_height(&self) -> Vec<[f64; 3]> {
        let mut surface: Vec<[f64; 3]> = self
            .bottom_z
            .indexed_iter()
            .filter(|(_, z)| z.is_finite())
            .map(|((row, col), &z)| {
                [
                    self.bounds[0] + (col as f64 + 0.5) * self.resolution_mm,
                    self.bounds[1] + (row as f64 + 0.5) * self.resolution_mm,
                    z,
                ]
            })
            .collect();
        surface.sort_by(|a, b| a[2].total_cmp(&b[2]));
        surface
    }

    /// The covered pixels whose lowest surface is at a height that `keep`
    /// accepts, trimmed to their bounds. `None` when there are none.
    pub fn mask_where(&self, keep: impl Fn(f64) -> bool) -> Option<MaskGrid> {
        let mask = self.bottom_z.mapv(|z| z.is_finite() && keep(z));
        trim_mask(&mask, self.bounds, self.resolution_mm)
    }

    /// Labels each edge-connected patch of pixels for which `kind` returns the
    /// same value. It gets the height and material of the pixel's lowest surface
    /// and returns `None` to leave the pixel out.
    pub fn label_patches(&self, kind: impl Fn(f64, u16) -> Option<u16>) -> LabelGrid {
        let (h, w) = self.bottom_z.dim();
        let mut labels = Array2::<u16>::zeros((h, w));
        let mut count = 0u16;
        let mut open = Vec::new();
        for start in ndarray::indices((h, w)) {
            open.push(start);
            let kind_at = |pixel| kind(self.bottom_z[pixel], self.bottom_material[pixel]);
            let patch = kind_at(start);
            let mut is_new = true;
            while let Some((r, c)) = open.pop() {
                if labels[(r, c)] != 0 || patch.is_none() || kind_at((r, c)) != patch {
                    continue;
                }
                count = count.saturating_add(u16::from(std::mem::take(&mut is_new)));
                labels[(r, c)] = count;
                open.extend((r > 0).then(|| (r - 1, c)));
                open.extend((c > 0).then(|| (r, c - 1)));
                open.extend((r + 1 < h).then_some((r + 1, c)));
                open.extend((c + 1 < w).then_some((r, c + 1)));
            }
        }
        LabelGrid {
            labels,
            bounds: self.bounds,
            resolution_mm: self.resolution_mm,
        }
    }
}

/// Label grid flagging which shape (1-indexed) owns each pixel. `0` means none.
/// Pixels covered by overlapping shapes keep the lowest index.
#[derive(Debug, Clone)]
pub struct LabelGrid {
    pub labels: Array2<u16>,
    pub bounds: [f64; 4],
    pub resolution_mm: f64,
}

impl LabelGrid {
    /// Index of the shape that covers a point.
    pub fn index_at(&self, x: f64, y: f64) -> Option<usize> {
        let col = ((x - self.bounds[0]) / self.resolution_mm).floor();
        let row = ((y - self.bounds[1]) / self.resolution_mm).floor();
        if col < 0.0 || row < 0.0 {
            return None;
        }
        let label = *self.labels.get((row as usize, col as usize))?;
        (label > 0).then(|| label as usize - 1)
    }
}

/// Labels the pixels whose centers each region covers.
pub fn rasterize_labels(regions: &[ContourSet], resolution_mm: f64) -> Option<LabelGrid> {
    let bounds = regions.iter().map(geometry::bounds).reduce(union_bounds)?;
    let (width, height) = bounds_to_grid_size(bounds, resolution_mm);
    let mut labels = Array2::<u16>::zeros((height, width));
    for (region, label) in regions.iter().zip(1..) {
        let [x0, y0, x1, y1] = geometry::bounds(region);
        let cells = |from: f64, to: f64, origin: f64, count: usize| {
            let first = ((from - origin) / resolution_mm).floor() as usize;
            first..(((to - origin) / resolution_mm).ceil() as usize).min(count)
        };
        let columns = cells(x0, x1, bounds[0], width);
        let pixels: Vec<(usize, usize)> = cells(y0, y1, bounds[1], height)
            .flat_map(|row| columns.clone().map(move |column| (row, column)))
            .collect();
        let centers: Vec<Point> = pixels
            .iter()
            .map(|&(row, column)| {
                Point::new(
                    bounds[0] + (column as f64 + 0.5) * resolution_mm,
                    bounds[1] + (row as f64 + 0.5) * resolution_mm,
                )
            })
            .collect();
        for (pixel, is_inside) in pixels
            .into_iter()
            .zip(region.contains_points_batch(&centers))
        {
            if is_inside && labels[pixel] == 0 {
                labels[pixel] = label;
            }
        }
    }
    Some(LabelGrid {
        labels,
        bounds,
        resolution_mm,
    })
}

/// The pixels whose centers any of the regions covers.
pub fn rasterize_union(regions: &[ContourSet], resolution_mm: f64) -> Option<MaskGrid> {
    let grid = rasterize_labels(regions, resolution_mm)?;
    Some(MaskGrid {
        mask: grid.labels.mapv(|label| label > 0),
        bounds: grid.bounds,
        resolution_mm,
    })
}

/// Maps STEP coordinates to the footprint's frame for a stored rotation: X and
/// Y lie on the board with Y down, as in KiCad files, and Z points up. The
/// frame is mirrored, so triangle winding is reversed.
pub fn board_frame_matrix(pose: EulerPose) -> Mat3 {
    let swap_yz = Mat3::from_cols_array(&[1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0]);
    swap_yz * rotation_matrix_kicad(pose) * KICAD_IMPORT_BASIS
}

/// Rasterize a rotated mesh into a bottom-Z height field on a grid.
///
/// The mesh is first mapped into KiCad's import basis (`mesh_to_kicad_import_basis`
/// in `solver.py`), then rotated by `pose`, and finally rasterized on the
/// X/Y plane keeping the minimum triangle-interpolated Z per pixel.
pub fn rasterize_mesh_bottom(
    mesh: &MeshData,
    pose: EulerPose,
    resolution_mm: f64,
) -> Option<PoseRaster> {
    let triangles = rotate_triangles(mesh, &board_frame_matrix(pose));
    if triangles.is_empty() {
        return None;
    }
    build_pose_raster_from_triangles(&triangles, resolution_mm)
}

/// Build a `PoseRaster` from a triangle soup already expressed in the
/// rasterization frame. Exposed so the harness can feed synthetic inputs.
pub fn build_pose_raster_from_triangles(
    triangles: &[Triangle],
    resolution_mm: f64,
) -> Option<PoseRaster> {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for tri in triangles {
        for p in tri.corners {
            if p[0] < min_x {
                min_x = p[0];
            }
            if p[1] < min_y {
                min_y = p[1];
            }
            if p[0] > max_x {
                max_x = p[0];
            }
            if p[1] > max_y {
                max_y = p[1];
            }
        }
    }
    if !min_x.is_finite() || !min_y.is_finite() {
        return None;
    }
    let bounds = [min_x, min_y, max_x, max_y];
    let (width, height) = bounds_to_grid_size(bounds, resolution_mm);
    let mut bottom_z = Array2::from_elem((height, width), f64::INFINITY);
    let mut bottom_material = Array2::zeros((height, width));

    let mut target = RasterTarget {
        bottom_z: &mut bottom_z,
        bottom_material: &mut bottom_material,
        bounds,
        resolution_mm,
    };
    for triangle in triangles {
        rasterize_triangle(triangle, &mut target);
    }

    Some(PoseRaster {
        bottom_z,
        bottom_material,
        bounds: [
            min_x,
            min_y,
            min_x + (width as f64) * resolution_mm,
            min_y + (height as f64) * resolution_mm,
        ],
        resolution_mm,
    })
}

/// Crop a `mask` to its bounding box, rebasing the `bounds` accordingly.
/// Returns `None` when the mask is empty.
fn trim_mask(mask: &Array2<bool>, bounds: [f64; 4], resolution_mm: f64) -> Option<MaskGrid> {
    let (h, w) = mask.dim();
    let mut r_min = usize::MAX;
    let mut r_max = 0usize;
    let mut c_min = usize::MAX;
    let mut c_max = 0usize;
    let mut any = false;
    for r in 0..h {
        for c in 0..w {
            if mask[(r, c)] {
                any = true;
                if r < r_min {
                    r_min = r;
                }
                if r > r_max {
                    r_max = r;
                }
                if c < c_min {
                    c_min = c;
                }
                if c > c_max {
                    c_max = c;
                }
            }
        }
    }
    if !any {
        return None;
    }
    let trimmed_h = r_max - r_min + 1;
    let trimmed_w = c_max - c_min + 1;
    let mut trimmed = Array2::from_elem((trimmed_h, trimmed_w), false);
    for r in 0..trimmed_h {
        for c in 0..trimmed_w {
            trimmed[(r, c)] = mask[(r + r_min, c + c_min)];
        }
    }
    let min_x = bounds[0] + (c_min as f64) * resolution_mm;
    let min_y = bounds[1] + (r_min as f64) * resolution_mm;
    let max_x = min_x + (trimmed_w as f64) * resolution_mm;
    let max_y = min_y + (trimmed_h as f64) * resolution_mm;
    Some(MaskGrid {
        mask: trimmed,
        bounds: [min_x, min_y, max_x, max_y],
        resolution_mm,
    })
}

/// The smallest bounds around both `a` and `b`.
pub fn union_bounds(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

fn bounds_to_grid_size(bounds: [f64; 4], resolution_mm: f64) -> (usize, usize) {
    let w = ((bounds[2] - bounds[0]) / resolution_mm).ceil().max(1.0) as usize;
    let h = ((bounds[3] - bounds[1]) / resolution_mm).ceil().max(1.0) as usize;
    (w, h)
}

// ---------------------------------------------------------------------------
// Triangle rasterization
// ---------------------------------------------------------------------------

pub struct Triangle {
    corners: [[f64; 3]; 3],
    material: u16,
}

fn rotate_triangles(mesh: &MeshData, m: &Mat3) -> Vec<Triangle> {
    let num_v = mesh.num_vertices();
    let mut rotated = Vec::with_capacity(num_v);
    for i in 0..num_v {
        rotated.push(apply_mat(m, mesh.vertex(i)));
    }
    let num_f = mesh.num_faces();
    let mut tris = Vec::with_capacity(num_f);
    for f in 0..num_f {
        let a = mesh.faces[f * 3] as usize;
        let b = mesh.faces[f * 3 + 1] as usize;
        let c = mesh.faces[f * 3 + 2] as usize;
        if a >= num_v || b >= num_v || c >= num_v {
            continue;
        }
        tris.push(Triangle {
            corners: [rotated[a], rotated[b], rotated[c]],
            material: mesh.materials[f],
        });
    }
    tris
}

struct RasterTarget<'a> {
    bottom_z: &'a mut Array2<f64>,
    bottom_material: &'a mut Array2<u16>,
    bounds: [f64; 4],
    resolution_mm: f64,
}

/// Rasterize a single triangle, taking the minimum Z per covered pixel.
fn rasterize_triangle(triangle: &Triangle, target: &mut RasterTarget<'_>) {
    let [v0, v1, v2] = triangle.corners;
    let (grid_h, grid_w) = target.bottom_z.dim();
    let min_x = target.bounds[0];
    let min_y = target.bounds[1];
    let resolution_mm = target.resolution_mm;

    let tri_min_x = v0[0].min(v1[0]).min(v2[0]);
    let tri_max_x = v0[0].max(v1[0]).max(v2[0]);
    let tri_min_y = v0[1].min(v1[1]).min(v2[1]);
    let tri_max_y = v0[1].max(v1[1]).max(v2[1]);
    let ix0 = (((tri_min_x - min_x) / resolution_mm).floor() as isize)
        .max(0)
        .min(grid_w as isize - 1) as usize;
    let ix1 = (((tri_max_x - min_x) / resolution_mm).floor() as isize)
        .max(0)
        .min(grid_w as isize - 1) as usize;
    let iy0 = (((tri_min_y - min_y) / resolution_mm).floor() as isize)
        .max(0)
        .min(grid_h as isize - 1) as usize;
    let iy1 = (((tri_max_y - min_y) / resolution_mm).floor() as isize)
        .max(0)
        .min(grid_h as isize - 1) as usize;

    let denom = (v1[1] - v2[1]) * (v0[0] - v2[0]) + (v2[0] - v1[0]) * (v0[1] - v2[1]);
    if denom.abs() < 1e-12 {
        return;
    }
    let inv_denom = 1.0 / denom;

    for iy in iy0..=iy1 {
        let py = min_y + ((iy as f64) + 0.5) * resolution_mm;
        for ix in ix0..=ix1 {
            let px = min_x + ((ix as f64) + 0.5) * resolution_mm;
            let a = ((v1[1] - v2[1]) * (px - v2[0]) + (v2[0] - v1[0]) * (py - v2[1])) * inv_denom;
            let b = ((v2[1] - v0[1]) * (px - v2[0]) + (v0[0] - v2[0]) * (py - v2[1])) * inv_denom;
            let c = 1.0 - a - b;
            if a < -1e-6 || b < -1e-6 || c < -1e-6 {
                continue;
            }
            let z = a * v0[2] + b * v1[2] + c * v2[2];
            if z < target.bottom_z[(iy, ix)] {
                target.bottom_z[(iy, ix)] = z;
                target.bottom_material[(iy, ix)] = triangle.material;
            }
        }
    }
}

/// Translation that puts the center of `source` on the center of `target`.
pub fn centroid_translation(target: [f64; 4], source: [f64; 4]) -> [f64; 2] {
    [0, 1].map(|i| 0.5 * (target[i] + target[i + 2] - source[i] - source[i + 2]))
}

// ---------------------------------------------------------------------------
// FFT mask correlation (ports `_mask_correlation` / `solve_translation_masks`)
// ---------------------------------------------------------------------------

/// Smallest fast FFT length >= `n`. Mirrors `scipy.fft.next_fast_len` (5-smooth).
fn next_fast_len(n: usize) -> usize {
    if n <= 1 {
        return n.max(1);
    }
    let mut best = usize::MAX;
    let mut p2 = 1usize;
    while p2 < best {
        let mut p3 = p2;
        while p3 < best {
            let mut p5 = p3;
            while p5 < best {
                if p5 >= n {
                    best = p5;
                    break;
                }
                p5 = p5.saturating_mul(5);
            }
            p3 = p3.saturating_mul(3);
            if p3 == 0 {
                break;
            }
        }
        p2 = p2.saturating_mul(2);
        if p2 == 0 {
            break;
        }
    }
    best
}

fn fft2d_inplace(buf: &mut [Complex<f64>], height: usize, width: usize, inverse: bool) {
    let mut planner = FftPlanner::<f64>::new();
    let fft_w: Arc<dyn Fft<f64>> = if inverse {
        planner.plan_fft_inverse(width)
    } else {
        planner.plan_fft_forward(width)
    };
    let fft_h: Arc<dyn Fft<f64>> = if inverse {
        planner.plan_fft_inverse(height)
    } else {
        planner.plan_fft_forward(height)
    };
    // Row-wise FFTs.
    for r in 0..height {
        let row = &mut buf[r * width..(r + 1) * width];
        fft_w.process(row);
    }
    // Transpose to run column FFTs as contiguous rows.
    let mut tmp = vec![Complex::<f64>::new(0.0, 0.0); width * height];
    for r in 0..height {
        for c in 0..width {
            tmp[c * height + r] = buf[r * width + c];
        }
    }
    for c in 0..width {
        let col = &mut tmp[c * height..(c + 1) * height];
        fft_h.process(col);
    }
    for r in 0..height {
        for c in 0..width {
            buf[r * width + c] = tmp[c * height + r];
        }
    }
}

/// 2D cross-correlation of `target` with `source` via zero-padded FFT, matching
/// the `_mask_correlation` output in `solver.py`. Returned grid has shape
/// `(target_h + source_h - 1, target_w + source_w - 1)`.
pub fn mask_correlation(target: &MaskGrid, source: &MaskGrid) -> Array2<f64> {
    let (t_h, t_w) = target.mask.dim();
    let (s_h, s_w) = source.mask.dim();
    let out_h = t_h + s_h - 1;
    let out_w = t_w + s_w - 1;
    let fft_h = next_fast_len(out_h);
    let fft_w = next_fast_len(out_w);

    let mut t_buf = vec![Complex::<f64>::new(0.0, 0.0); fft_h * fft_w];
    for r in 0..t_h {
        for c in 0..t_w {
            if target.mask[(r, c)] {
                t_buf[r * fft_w + c].re = 1.0;
            }
        }
    }
    // Source reversed to get correlation (i.e., conj in freq domain for real).
    let mut s_buf = vec![Complex::<f64>::new(0.0, 0.0); fft_h * fft_w];
    for r in 0..s_h {
        for c in 0..s_w {
            if source.mask[(r, c)] {
                let rr = s_h - 1 - r;
                let cc = s_w - 1 - c;
                s_buf[rr * fft_w + cc].re = 1.0;
            }
        }
    }

    fft2d_inplace(&mut t_buf, fft_h, fft_w, false);
    fft2d_inplace(&mut s_buf, fft_h, fft_w, false);
    let mut product = vec![Complex::<f64>::new(0.0, 0.0); fft_h * fft_w];
    for i in 0..product.len() {
        product[i] = t_buf[i] * s_buf[i];
    }
    fft2d_inplace(&mut product, fft_h, fft_w, true);
    // Normalize the inverse FFT.
    let norm = 1.0 / (fft_h as f64 * fft_w as f64);
    let mut out = Array2::<f64>::zeros((out_h, out_w));
    for r in 0..out_h {
        for c in 0..out_w {
            out[(r, c)] = product[r * fft_w + c].re * norm;
        }
    }
    out
}

/// Translations at the strongest peaks of the overlap between two masks,
/// strongest first.
pub fn fft_translation_candidates(target: &MaskGrid, source: &MaskGrid) -> Vec<[f64; 2]> {
    const MAX_PEAKS: usize = 4;
    const MIN_PEAK_RATIO: f64 = 0.60;

    let overlap = mask_correlation(target, source);
    let (h, w) = overlap.dim();
    let threshold = MIN_PEAK_RATIO * overlap.iter().copied().fold(0.0, f64::max);
    let mut peaks: Vec<(f64, usize, usize)> = overlap
        .indexed_iter()
        .filter(|&(_, &v)| v > 0.5 && v >= threshold)
        .filter(|&((r, c), &v)| {
            let rows = r.saturating_sub(1)..=(r + 1).min(h - 1);
            rows.into_iter().all(|rr| {
                (c.saturating_sub(1)..=(c + 1).min(w - 1)).all(|cc| overlap[(rr, cc)] <= v)
            })
        })
        .map(|((r, c), &v)| (v, r, c))
        .collect();
    peaks.sort_by(|a, b| b.0.total_cmp(&a.0));

    let (source_h, source_w) = source.mask.dim();
    let shift = |target_min: f64, source_min: f64, peak: usize, size: usize| {
        target_min - source_min + (peak as f64 - (size as f64 - 1.0)) * target.resolution_mm
    };
    peaks
        .into_iter()
        .take(MAX_PEAKS)
        .map(|(_, r, c)| {
            [
                shift(target.bounds[0], source.bounds[0], c, source_w),
                shift(target.bounds[1], source.bounds[1], r, source_h),
            ]
        })
        .collect()
}
