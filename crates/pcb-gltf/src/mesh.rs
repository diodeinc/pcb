//! Indexed triangle meshes in millimetres.

use glam::{DVec3, Vec3};
use meshopt_rs::simplify::{SimplificationOptions, simplify};
use meshopt_rs::vertex::Vertex;
use meshopt_rs::vertex::cache::optimize_vertex_cache;
use meshopt_rs::vertex::fetch::optimize_vertex_fetch;
use rayon::prelude::*;
use rustc_hash::FxHashMap;

/// The most triangles one simplification takes. A larger primitive is
/// simplified in spatially compact chunks on the rayon pool; the edges
/// between chunks are borders and stay put, so the mesh stays closed.
const SIMPLIFY_CHUNK: usize = 1 << 17;

/// Triangles of one material.
#[derive(Default)]
pub(crate) struct Primitive {
    pub(crate) positions: Vec<[f32; 3]>,
    pub(crate) normals: Vec<[f32; 3]>,
    /// Per-vertex net id (`0` = no net) on copper/pad/via primitives; empty
    /// on all other primitives.
    pub(crate) net_ids: Vec<u32>,
    pub(crate) indices: Vec<u32>,
}

/// A position, normal and net id, as meshoptimizer simplifies and reorders them.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Corner {
    position: [f32; 3],
    normal: [f32; 3],
    net_id: u32,
}

impl Vertex for Corner {
    fn pos(&self) -> [f32; 3] {
        self.position
    }
}

impl Primitive {
    pub(crate) fn vertex(&mut self, p: DVec3, n: DVec3) -> u32 {
        let index = self.positions.len() as u32;
        self.positions.push(p.as_vec3().to_array());
        self.normals.push(n.as_vec3().to_array());
        index
    }

    /// The vertex at `p` with normal `n`, shared with the last few vertices
    /// if one matches. Consecutive quads along a curved wall share an edge.
    fn recent_vertex(&mut self, p: DVec3, n: DVec3) -> u32 {
        let (p32, n32) = (p.as_vec3().to_array(), n.as_vec3().to_array());
        let recent = self.positions.len().saturating_sub(4)..self.positions.len();
        recent
            .rev()
            .find(|&i| self.positions[i] == p32 && self.normals[i] == n32)
            .map_or_else(|| self.vertex(p, n), |i| i as u32)
    }

    /// A quad `a b c d` facing along `normal`, whatever its winding.
    pub(crate) fn quad(&mut self, corners: [(DVec3, DVec3); 4], normal: DVec3) {
        let [a, b, c, d] = corners;
        let facing = (b.0 - a.0).cross(c.0 - a.0) + (c.0 - a.0).cross(d.0 - a.0);
        let i = corners.map(|(p, n)| self.recent_vertex(p, n));
        if facing.dot(normal) >= 0.0 {
            self.indices.extend([i[0], i[1], i[2], i[0], i[2], i[3]]);
        } else {
            self.indices.extend([i[0], i[2], i[1], i[0], i[3], i[2]]);
        }
    }

    pub(crate) fn unit_cube() -> Self {
        let mut p = Self::default();
        for axis in 0..3 {
            let (u, v) = (DVec3::AXES[(axis + 1) % 3], DVec3::AXES[(axis + 2) % 3]);
            for n in [DVec3::AXES[axis], -DVec3::AXES[axis]] {
                let c = n * 0.5;
                let corners = [
                    c - (u + v) * 0.5,
                    c + (u - v) * 0.5,
                    c + (u + v) * 0.5,
                    c - (u - v) * 0.5,
                ];
                p.quad(corners.map(|q| (q, n)), n);
            }
        }
        p
    }

    pub(crate) fn append(&mut self, other: Primitive) {
        if other.positions.is_empty() && other.indices.is_empty() {
            return;
        }
        debug_assert!(self.net_ids.is_empty() || self.net_ids.len() == self.positions.len());
        debug_assert!(other.net_ids.is_empty() || other.net_ids.len() == other.positions.len());
        debug_assert!(
            self.positions.is_empty() || self.net_ids.is_empty() == other.net_ids.is_empty()
        );
        let base = self.positions.len() as u32;
        self.positions.extend(other.positions);
        self.normals.extend(other.normals);
        self.net_ids.extend(other.net_ids);
        self.indices
            .extend(other.indices.into_iter().map(|i| i + base));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }

    /// Weld vertices with the same position and normal. VRML faces each
    /// have their own vertices; welding joins faces that share smoothed
    /// normals, so they simplify as one surface.
    pub(crate) fn weld(&mut self) {
        let has_nets = !self.net_ids.is_empty();
        debug_assert!(!has_nets || self.net_ids.len() == self.positions.len());
        let mut ids = FxHashMap::with_capacity_and_hasher(self.positions.len(), Default::default());
        let mut unique = Vec::new();
        let remap: Vec<u32> = self
            .corners()
            .map(|corner| {
                let key = (
                    [corner.position, corner.normal].map(|v| v.map(f32::to_bits)),
                    corner.net_id,
                );
                *ids.entry(key).or_insert_with(|| {
                    unique.push(corner);
                    unique.len() as u32 - 1
                })
            })
            .collect();
        self.indices = self.indices.iter().map(|&i| remap[i as usize]).collect();
        self.set_corners(&unique, has_nets);
    }

    /// Simplify within `error` millimetres. Open borders stay put, so
    /// colour boundaries do too, and so do the seams between chunks of a
    /// large primitive. Vertices are not welded first: a STEP face's
    /// vertices stay its own, so a collapse cannot carry a fillet's
    /// normals onto the flat faces beside it.
    pub(crate) fn simplify(&mut self, error: f32) {
        let corners: Vec<Corner> = self.corners().collect();
        let triangles = self.indices.len() / 3;
        self.indices = if triangles <= SIMPLIFY_CHUNK {
            simplify_locked(&self.indices, &corners, error)
        } else {
            chunks(&self.indices, &corners, triangles.div_ceil(SIMPLIFY_CHUNK))
                .par_iter()
                .map(|chunk| simplify_chunk(chunk, &corners, error))
                .flatten_iter()
                .collect()
        };
    }

    /// Order the triangles for the vertex cache and the vertices by first
    /// use, dropping unused ones. This is also the order the meshopt codec
    /// compresses best.
    pub(crate) fn optimize(&mut self) {
        let has_nets = !self.net_ids.is_empty();
        debug_assert!(!has_nets || self.net_ids.len() == self.positions.len());
        let corners: Vec<Corner> = self.corners().collect();
        let mut indices = vec![0; self.indices.len()];
        optimize_vertex_cache(&mut indices, &self.indices, corners.len());
        let mut ordered = vec![Corner::default(); corners.len()];
        let used = optimize_vertex_fetch(&mut ordered, &mut indices, &corners);
        ordered.truncate(used);
        self.indices = indices;
        self.set_corners(&ordered, has_nets);
    }

    fn corners(&self) -> impl Iterator<Item = Corner> + '_ {
        self.positions
            .iter()
            .zip(&self.normals)
            .enumerate()
            .map(|(i, (&position, &normal))| Corner {
                position,
                normal,
                net_id: self.net_ids.get(i).copied().unwrap_or(0),
            })
    }

    fn set_corners(&mut self, corners: &[Corner], has_nets: bool) {
        self.positions = corners.iter().map(|c| c.position).collect();
        self.normals = corners.iter().map(|c| c.normal).collect();
        self.net_ids = if has_nets {
            corners.iter().map(|c| c.net_id).collect()
        } else {
            Vec::new()
        };
    }
}

/// `indices` simplified within `error` millimetres, borders locked.
fn simplify_locked(indices: &[u32], corners: &[Corner], error: f32) -> Vec<u32> {
    let mut out = vec![0; indices.len()];
    let count = simplify(
        &mut out,
        indices,
        corners,
        0,
        error,
        SimplificationOptions::SimplifyErrorAbsolute | SimplificationOptions::SimplifyLockBorder,
        None,
    );
    out.truncate(count);
    out
}

/// One chunk simplified on just the corners it uses, so each job's cost
/// follows its own size.
fn simplify_chunk(indices: &[u32], corners: &[Corner], error: f32) -> Vec<u32> {
    let mut local_of = FxHashMap::with_capacity_and_hasher(indices.len(), Default::default());
    let mut global = Vec::new();
    let mut local_corners = Vec::new();
    let local: Vec<u32> = indices
        .iter()
        .map(|&i| {
            *local_of.entry(i).or_insert_with(|| {
                global.push(i);
                local_corners.push(corners[i as usize]);
                global.len() as u32 - 1
            })
        })
        .collect();
    simplify_locked(&local, &local_corners, error)
        .into_iter()
        .map(|l| global[l as usize])
        .collect()
}

/// The triangles of `indices` in `count` runs of nearly equal size along
/// the Morton order of their centroids, so each run is spatially compact.
fn chunks(indices: &[u32], corners: &[Corner], count: usize) -> Vec<Vec<u32>> {
    let triangles = indices.as_chunks::<3>().0;
    let centroid = |t: &[u32; 3]| {
        t.iter()
            .map(|&i| Vec3::from(corners[i as usize].position))
            .sum::<Vec3>()
            / 3.0
    };
    let (lo, hi) = triangles
        .iter()
        .map(centroid)
        .fold((Vec3::INFINITY, Vec3::NEG_INFINITY), |(lo, hi), c| {
            (lo.min(c), hi.max(c))
        });
    let scale = 1023.0 / (hi - lo).max_element().max(f32::MIN_POSITIVE);
    let morton = |c: Vec3| {
        // Spread the low 10 bits of v to every third bit.
        let spread = |v: u32| {
            let mut x = v & 0x3ff;
            x = (x | (x << 16)) & 0x0300_00ff;
            x = (x | (x << 8)) & 0x0300_f00f;
            x = (x | (x << 4)) & 0x030c_30c3;
            (x | (x << 2)) & 0x0924_9249
        };
        let q = ((c - lo) * scale).as_uvec3();
        spread(q.x) | (spread(q.y) << 1) | (spread(q.z) << 2)
    };
    let mut order: Vec<(u32, u32)> = triangles
        .iter()
        .enumerate()
        .map(|(i, t)| (morton(centroid(t)), i as u32))
        .collect();
    order.sort_unstable();
    order
        .chunks(triangles.len().div_ceil(count))
        .map(|run| {
            run.iter()
                .flat_map(|&(_, t)| triangles[t as usize])
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A primitive large enough to be simplified in chunks stays closed:
    /// every edge still has a triangle on each side.
    #[test]
    fn chunked_simplification_keeps_a_closed_mesh_closed() {
        let (rings, segments) = (260, 520);
        let mut sphere = Primitive::default();
        for i in 0..=rings {
            for j in 0..segments {
                let (theta, phi) = (
                    std::f64::consts::PI * i as f64 / rings as f64,
                    std::f64::consts::TAU * j as f64 / segments as f64,
                );
                let n = DVec3::new(
                    theta.sin() * phi.cos(),
                    theta.sin() * phi.sin(),
                    theta.cos(),
                );
                sphere.vertex(n * 10.0, n);
            }
        }
        let at = |i: u32, j: u32| i * segments + j % segments;
        for i in 0..rings {
            for j in 0..segments {
                let (a, b, c, d) = (at(i, j), at(i, j + 1), at(i + 1, j + 1), at(i + 1, j));
                sphere.indices.extend([a, b, c, a, c, d]);
            }
        }
        // The pole rings collapse to one point each; weld them so the
        // input is closed too.
        for (k, p) in sphere.positions.clone().iter().enumerate() {
            if k % segments as usize != 0 && (p[2].abs() - 10.0).abs() < 1e-4 {
                sphere.positions[k] = sphere.positions[k - k % segments as usize];
                sphere.normals[k] = sphere.normals[k - k % segments as usize];
            }
        }
        assert!(sphere.indices.len() / 3 > SIMPLIFY_CHUNK);

        sphere.weld();
        sphere.simplify(0.01);
        sphere.optimize();
        assert!(sphere.indices.len() / 3 < SIMPLIFY_CHUNK);

        let mut uses: FxHashMap<([u32; 3], [u32; 3]), i32> = FxHashMap::default();
        let key = |i: u32| sphere.positions[i as usize].map(f32::to_bits);
        for t in sphere.indices.as_chunks::<3>().0 {
            for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
                let (a, b) = (key(a), key(b));
                if a == b {
                    continue;
                }
                *uses.entry((a.min(b), a.max(b))).or_default() += if a < b { 1 } else { -1 };
            }
        }
        let open = uses.values().filter(|&&n| n != 0).count();
        assert_eq!(open, 0, "{open} edges without a triangle on each side");
    }

    /// A STEP model's flat faces keep their own normals when the fillet
    /// between them is narrower than the simplification error: shading a
    /// face with a fillet's normals lights it like a curved surface.
    #[test]
    fn simplification_keeps_flat_faces_flat_beside_a_fillet() {
        let (rows, arc) = (8, 6);
        let radius = 0.004;
        let mut part = Primitive::default();
        // One face as a grid: `columns` along x for each of `rows` + 1
        // values of y, each vertex from `at(column, y)`.
        let mut face = |columns: usize, at: &dyn Fn(usize) -> (DVec3, DVec3)| {
            let base = part.positions.len() as u32;
            for i in 0..=rows {
                for c in 0..columns {
                    let (p, n) = at(c);
                    part.vertex(p + DVec3::Y * i as f64 / rows as f64, n);
                }
            }
            let at = |i: usize, c: usize| base + (i * columns + c) as u32;
            for i in 0..rows {
                for c in 0..columns - 1 {
                    let (a, b, cc, d) = (at(i, c), at(i, c + 1), at(i + 1, c + 1), at(i + 1, c));
                    part.indices.extend([a, b, cc, a, cc, d]);
                }
            }
        };
        // Top face, the fillet into the side face, and the side face.
        face(5, &|c| {
            (DVec3::new(c as f64 * 0.25 - 1.0, 0.0, 0.0), DVec3::Z)
        });
        face(arc + 1, &|c| {
            let t = std::f64::consts::FRAC_PI_2 * c as f64 / arc as f64;
            let n = DVec3::new(t.sin(), 0.0, t.cos());
            (DVec3::new(0.0, 0.0, -radius) + n * radius, n)
        });
        face(5, &|c| {
            let p = DVec3::new(radius, 0.0, -radius - c as f64 * 0.25);
            (p, DVec3::X)
        });

        part.simplify(0.01);

        // A triangle centred beyond the fillet lies on a flat face.
        for t in part.indices.as_chunks::<3>().0 {
            let centre = t
                .iter()
                .map(|&i| Vec3::from(part.positions[i as usize]))
                .sum::<Vec3>()
                / 3.0;
            let flat = if centre.x < -0.01 {
                Vec3::Z
            } else if centre.z < -0.01 {
                Vec3::X
            } else {
                continue;
            };
            for &i in t {
                let n = Vec3::from(part.normals[i as usize]);
                assert!(
                    n.dot(flat) > 0.999,
                    "a triangle of the face facing {flat} has a vertex normal {n}"
                );
            }
        }
    }
}
