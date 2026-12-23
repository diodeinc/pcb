//! Rasterization primitives used by the pose solver.
//!
//! Direct ports of the Python solver's `build_mask_grid` / `build_pose_raster`
//! / `build_contact_grid` stack, reshaped for Rust's ndarray. Coordinate
//! conventions and grid resolution mirror `solver.py` exactly so per-pixel
//! counts and centroids match.

use std::sync::Arc;

use ndarray::Array2;
use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::footprint::{PadKind, PadShape};
use crate::mesh::MeshData;
use crate::pose::EulerPose;
use crate::pose::{KICAD_IMPORT_BASIS, Mat3, apply_mat, rotation_matrix_kicad};

pub const RESOLUTION_MM: f64 = 0.10;

/// Small buffer in mm used when deciding whether a pixel center is inside a
/// pad polygon. Matches `poly.buffer(resolution_mm * 0.02)` in the Python
/// rasterizer.
const POLY_EPS_FRAC: f64 = 0.02;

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

    /// Labels each edge-connected patch of pixels whose lowest surface is at a
    /// height that `keep` accepts.
    pub fn label_patches(&self, keep: impl Fn(f64) -> bool) -> LabelGrid {
        let (h, w) = self.bottom_z.dim();
        let mut labels = Array2::<u16>::zeros((h, w));
        let mut count = 0u16;
        let mut open = Vec::new();
        for start in ndarray::indices((h, w)) {
            open.push(start);
            let mut is_new = true;
            while let Some((r, c)) = open.pop() {
                if labels[(r, c)] != 0 || !keep(self.bottom_z[(r, c)]) {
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

pub fn rasterize_labels(pads: &[PadShape], resolution_mm: f64) -> Option<LabelGrid> {
    if pads.is_empty() {
        return None;
    }
    let polys: Vec<Polygon> = pads.iter().map(pad_to_polygon).collect();
    let bounds = union_bounds(&polys)?;
    let (width, height) = bounds_to_grid_size(bounds, resolution_mm);
    let mut labels = Array2::<u16>::zeros((height, width));
    let eps = resolution_mm * POLY_EPS_FRAC;
    for (idx, poly) in polys.iter().enumerate() {
        let pad_id = (idx + 1) as u16;
        rasterize_polygon_label_into(poly, bounds, resolution_mm, eps, &mut labels, pad_id);
    }
    Some(LabelGrid {
        labels,
        bounds,
        resolution_mm,
    })
}

fn rasterize_polygon_label_into(
    poly: &Polygon,
    grid_bounds: [f64; 4],
    resolution_mm: f64,
    eps: f64,
    labels: &mut Array2<u16>,
    label: u16,
) {
    let (grid_h, grid_w) = labels.dim();
    let [grid_min_x, grid_min_y, _, _] = grid_bounds;
    let [pb_min_x, pb_min_y, pb_max_x, pb_max_y] = poly.bounds;
    let row0 = (((pb_min_y - eps - grid_min_y) / resolution_mm).floor() as isize)
        .max(0)
        .min(grid_h as isize) as usize;
    let row1 = (((pb_max_y + eps - grid_min_y) / resolution_mm).ceil() as isize)
        .max(0)
        .min(grid_h as isize) as usize;
    let col0 = (((pb_min_x - eps - grid_min_x) / resolution_mm).floor() as isize)
        .max(0)
        .min(grid_w as isize) as usize;
    let col1 = (((pb_max_x + eps - grid_min_x) / resolution_mm).ceil() as isize)
        .max(0)
        .min(grid_w as isize) as usize;
    if row1 <= row0 || col1 <= col0 {
        return;
    }

    let mut xs = Vec::new();
    for r in row0..row1 {
        let y = grid_min_y + ((r as f64) + 0.5) * resolution_mm;
        for ring in &poly.rings {
            scanline_intersections(ring, y, &mut xs);
            for span in xs.as_chunks::<2>().0 {
                let start = first_col_with_center_gt(span[0], grid_min_x, resolution_mm)
                    .max(col0 as isize)
                    .min(col1 as isize) as usize;
                let end = first_col_with_center_ge(span[1], grid_min_x, resolution_mm)
                    .max(col0 as isize)
                    .min(col1 as isize) as usize;
                if end <= start {
                    continue;
                }
                for c in start..end {
                    if labels[(r, c)] == 0 {
                        labels[(r, c)] = label;
                    }
                }
            }
        }
    }
}

fn scanline_intersections(ring: &[[f64; 2]], y: f64, xs: &mut Vec<f64>) {
    xs.clear();
    let n = ring.len();
    if n < 3 {
        return;
    }
    let mut j = n - 1;
    for i in 0..n {
        let xi = ring[i][0];
        let yi = ring[i][1];
        let xj = ring[j][0];
        let yj = ring[j][1];
        if (yi > y) != (yj > y) {
            xs.push((xj - xi) * (y - yi) / (yj - yi + f64::EPSILON) + xi);
        }
        j = i;
    }
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
}

fn first_col_with_center_gt(x: f64, grid_min_x: f64, resolution_mm: f64) -> isize {
    (((x - grid_min_x) / resolution_mm - 0.5).floor() as isize) + 1
}

fn first_col_with_center_ge(x: f64, grid_min_x: f64, resolution_mm: f64) -> isize {
    ((x - grid_min_x) / resolution_mm - 0.5).ceil() as isize
}

/// Rasterize a union of pad shapes onto a fixed grid.
pub fn rasterize_pad_union(pads: &[PadShape], resolution_mm: f64) -> Option<MaskGrid> {
    let polys: Vec<Polygon> = pads.iter().map(pad_to_polygon).collect();
    if polys.is_empty() {
        return None;
    }
    let bounds = union_bounds(&polys)?;
    let (width, height) = bounds_to_grid_size(bounds, resolution_mm);
    let mut mask = Array2::from_elem((height, width), false);
    let eps = resolution_mm * POLY_EPS_FRAC;
    for poly in &polys {
        rasterize_polygon_into(poly, bounds, resolution_mm, eps, &mut mask);
    }
    Some(MaskGrid {
        mask,
        bounds,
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
    triangles: &[[[f64; 3]; 3]],
    resolution_mm: f64,
) -> Option<PoseRaster> {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for tri in triangles {
        for p in tri {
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

    let mut target = RasterTarget {
        bottom_z: &mut bottom_z,
        bounds,
        resolution_mm,
    };
    for &[v0, v1, v2] in triangles {
        rasterize_triangle(v0, v1, v2, &mut target);
    }

    Some(PoseRaster {
        bottom_z,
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

// ---------------------------------------------------------------------------
// Polygon + rasterization helpers
// ---------------------------------------------------------------------------

/// 2D polygon, possibly as a union of convex rings (pads compose from one or
/// more rings after rotation/translation).
#[derive(Debug, Clone)]
pub struct Polygon {
    pub rings: Vec<Vec<[f64; 2]>>,
    pub bounds: [f64; 4],
}

impl Polygon {
    fn from_rings(rings: Vec<Vec<[f64; 2]>>) -> Self {
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for ring in &rings {
            for p in ring {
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
        Self {
            rings,
            bounds: [min_x, min_y, max_x, max_y],
        }
    }
}

fn union_bounds(polys: &[Polygon]) -> Option<[f64; 4]> {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for p in polys {
        min_x = min_x.min(p.bounds[0]);
        min_y = min_y.min(p.bounds[1]);
        max_x = max_x.max(p.bounds[2]);
        max_y = max_y.max(p.bounds[3]);
    }
    if !min_x.is_finite() {
        None
    } else {
        Some([min_x, min_y, max_x, max_y])
    }
}

fn bounds_to_grid_size(bounds: [f64; 4], resolution_mm: f64) -> (usize, usize) {
    let w = ((bounds[2] - bounds[0]) / resolution_mm).ceil().max(1.0) as usize;
    let h = ((bounds[3] - bounds[1]) / resolution_mm).ceil().max(1.0) as usize;
    (w, h)
}

pub fn pad_to_polygon(pad: &PadShape) -> Polygon {
    let [cx, cy] = pad.at;
    let [w, h] = pad.size;
    let angle = pad.angle_deg.to_radians();
    let (sa, ca) = angle.sin_cos();
    let transform = |x: f64, y: f64| -> [f64; 2] { [cx + ca * x - sa * y, cy + sa * x + ca * y] };
    let rings = match pad.kind {
        PadKind::Rect | PadKind::RoundRect | PadKind::Trapezoid => {
            vec![rect_ring(w, h, &transform)]
        }
        PadKind::Circle => vec![circle_ring(w * 0.5, cx, cy, 48)],
        PadKind::Oval => vec![capsule_ring(w, h, &transform)],
    };
    Polygon::from_rings(rings)
}

fn rect_ring<F: Fn(f64, f64) -> [f64; 2]>(w: f64, h: f64, xf: &F) -> Vec<[f64; 2]> {
    let hw = w * 0.5;
    let hh = h * 0.5;
    vec![xf(-hw, -hh), xf(hw, -hh), xf(hw, hh), xf(-hw, hh)]
}

fn circle_ring(r: f64, cx: f64, cy: f64, n: usize) -> Vec<[f64; 2]> {
    let mut ring = Vec::with_capacity(n);
    for i in 0..n {
        let a = (i as f64) / (n as f64) * std::f64::consts::TAU;
        ring.push([cx + r * a.cos(), cy + r * a.sin()]);
    }
    ring
}

fn capsule_ring<F: Fn(f64, f64) -> [f64; 2]>(w: f64, h: f64, xf: &F) -> Vec<[f64; 2]> {
    // Approximate the oval as a high-segment polygon via explicit sampling.
    let r = w.min(h) * 0.5;
    let mut ring = Vec::with_capacity(48);
    if w >= h {
        let half = ((w * 0.5) - r).max(0.0);
        // right semicircle
        for i in 0..=24 {
            let a = -std::f64::consts::FRAC_PI_2 + (i as f64) / 24.0 * std::f64::consts::PI;
            ring.push(xf(half + r * a.cos(), r * a.sin()));
        }
        // left semicircle
        for i in 0..=24 {
            let a = std::f64::consts::FRAC_PI_2 + (i as f64) / 24.0 * std::f64::consts::PI;
            ring.push(xf(-half + r * a.cos(), r * a.sin()));
        }
    } else {
        let half = ((h * 0.5) - r).max(0.0);
        for i in 0..=24 {
            let a = (i as f64) / 24.0 * std::f64::consts::PI;
            ring.push(xf(r * a.cos(), half + r * a.sin()));
        }
        for i in 0..=24 {
            let a = std::f64::consts::PI + (i as f64) / 24.0 * std::f64::consts::PI;
            ring.push(xf(r * a.cos(), -half + r * a.sin()));
        }
    }
    ring
}

fn rasterize_polygon_into(
    poly: &Polygon,
    grid_bounds: [f64; 4],
    resolution_mm: f64,
    eps: f64,
    mask: &mut Array2<bool>,
) {
    let (grid_h, grid_w) = mask.dim();
    let [grid_min_x, grid_min_y, _, _] = grid_bounds;
    let [pb_min_x, pb_min_y, pb_max_x, pb_max_y] = poly.bounds;
    let col0 = (((pb_min_x - eps - grid_min_x) / resolution_mm).floor() as isize).max(0) as usize;
    let col1 = (((pb_max_x + eps - grid_min_x) / resolution_mm).ceil() as isize)
        .min(grid_w as isize)
        .max(0) as usize;
    let row0 = (((pb_min_y - eps - grid_min_y) / resolution_mm).floor() as isize).max(0) as usize;
    let row1 = (((pb_max_y + eps - grid_min_y) / resolution_mm).ceil() as isize)
        .min(grid_h as isize)
        .max(0) as usize;
    for r in row0..row1 {
        let y = grid_min_y + ((r as f64) + 0.5) * resolution_mm;
        for c in col0..col1 {
            if mask[(r, c)] {
                continue;
            }
            let x = grid_min_x + ((c as f64) + 0.5) * resolution_mm;
            if point_inside_polygon(poly, x, y) {
                mask[(r, c)] = true;
            }
        }
    }
}

/// Point-in-polygon test. Even-odd rule
/// across all rings (disjoint-ring sums approximate `unary_union`'s behaviour
/// for the convex pad shapes we emit).
pub fn point_inside_polygon(poly: &Polygon, x: f64, y: f64) -> bool {
    for ring in &poly.rings {
        if ring_contains(ring, x, y) {
            return true;
        }
    }
    false
}

fn ring_contains(ring: &[[f64; 2]], x: f64, y: f64) -> bool {
    let mut inside = false;
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let mut j = n - 1;
    for i in 0..n {
        let xi = ring[i][0];
        let yi = ring[i][1];
        let xj = ring[j][0];
        let yj = ring[j][1];
        let crosses =
            (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi + f64::EPSILON) + xi;
        if crosses {
            inside = !inside;
        }
        j = i;
    }
    inside
}

// ---------------------------------------------------------------------------
// Triangle rasterization
// ---------------------------------------------------------------------------

fn rotate_triangles(mesh: &MeshData, m: &Mat3) -> Vec<[[f64; 3]; 3]> {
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
        tris.push([rotated[a], rotated[b], rotated[c]]);
    }
    tris
}

struct RasterTarget<'a> {
    bottom_z: &'a mut Array2<f64>,
    bounds: [f64; 4],
    resolution_mm: f64,
}

/// Rasterize a single triangle, taking the minimum Z per covered pixel.
fn rasterize_triangle(v0: [f64; 3], v1: [f64; 3], v2: [f64; 3], target: &mut RasterTarget<'_>) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn brute_label(poly: &Polygon, bounds: [f64; 4], resolution_mm: f64) -> Array2<u16> {
        let (width, height) = bounds_to_grid_size(bounds, resolution_mm);
        let mut labels = Array2::<u16>::zeros((height, width));
        let eps = resolution_mm * POLY_EPS_FRAC;
        let [pb_min_x, pb_min_y, pb_max_x, pb_max_y] = poly.bounds;
        let col0 =
            (((pb_min_x - eps - bounds[0]) / resolution_mm).floor() as isize).max(0) as usize;
        let col1 = (((pb_max_x + eps - bounds[0]) / resolution_mm).ceil() as isize)
            .min(width as isize)
            .max(0) as usize;
        let row0 =
            (((pb_min_y - eps - bounds[1]) / resolution_mm).floor() as isize).max(0) as usize;
        let row1 = (((pb_max_y + eps - bounds[1]) / resolution_mm).ceil() as isize)
            .min(height as isize)
            .max(0) as usize;
        for r in row0..row1 {
            let y = bounds[1] + ((r as f64) + 0.5) * resolution_mm;
            for c in col0..col1 {
                let x = bounds[0] + ((c as f64) + 0.5) * resolution_mm;
                if point_inside_polygon(poly, x, y) {
                    labels[(r, c)] = 1;
                }
            }
        }
        labels
    }

    #[test]
    fn scanline_pad_label_matches_point_in_polygon_for_pad_shapes() {
        let pads = [
            PadShape {
                kind: PadKind::Rect,
                at: [0.13, -0.07],
                size: [1.7, 0.9],
                angle_deg: 23.0,
            },
            PadShape {
                kind: PadKind::Circle,
                at: [0.11, 0.19],
                size: [1.3, 1.3],
                angle_deg: 0.0,
            },
            PadShape {
                kind: PadKind::Oval,
                at: [-0.21, 0.17],
                size: [2.1, 0.8],
                angle_deg: -31.0,
            },
        ];
        let resolution_mm = 0.17;
        for pad in pads {
            let poly = pad_to_polygon(&pad);
            let bounds = poly.bounds;
            let (width, height) = bounds_to_grid_size(bounds, resolution_mm);
            let mut labels = Array2::<u16>::zeros((height, width));
            rasterize_polygon_label_into(
                &poly,
                bounds,
                resolution_mm,
                resolution_mm * POLY_EPS_FRAC,
                &mut labels,
                1,
            );
            let brute = brute_label(&poly, bounds, resolution_mm);
            assert_eq!(labels, brute);
        }
    }

    #[test]
    fn pad_labels_keep_lowest_pad_id_for_overlaps() {
        let pads = vec![
            PadShape {
                kind: PadKind::Rect,
                at: [0.0, 0.0],
                size: [1.0, 1.0],
                angle_deg: 0.0,
            },
            PadShape {
                kind: PadKind::Rect,
                at: [0.0, 0.0],
                size: [1.0, 1.0],
                angle_deg: 0.0,
            },
        ];
        let labels = rasterize_labels(&pads, 0.25).expect("labels");
        assert!(labels.labels.iter().any(|&label| label == 1));
        assert!(!labels.labels.iter().any(|&label| label == 2));
    }
}
