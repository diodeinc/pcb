//! Two-sided morphology residues, local widths, and void-gap regularization.

use super::simplification::{bounds_connected_groups, integer_shapes_on_grid, overlay, untagged};
use super::widths::{VertexEdges, WidthAxis};
use super::{
    ContourSet, PreparedRegion, edges_of, flatten_shapes, horizontal_crossing, ring_winding,
    rings_bbox, signed_area_of, simplify_rings,
};
use crate::geom::accuracy::numerical_error;
use crate::geom::dist;
use crate::geom::path::{ContourBuf, PathCmd};
use crate::geom::store::PathArena;
use crate::geom::{AccuracyError, BBox, FillRule, Paint, Point, Resolution, tol};
use rayon::prelude::*;
use rustc_hash::FxHashSet;
use std::borrow::Cow;
use std::fmt;
use std::sync::OnceLock;

use boostvoronoi::prelude::{
    Builder as VoronoiBuilder, CellIndex as VoronoiCellIndex, Diagram as VoronoiDiagram,
    EdgeIndex as VoronoiEdgeIndex, Line as VoronoiLine, Point as VoronoiPoint, SourceCategory,
    VoronoiVisualUtils,
};
use boostvoronoi::utils::visual_utils::SimpleAffine;
use i_overlay::core::overlay::IntOverlayOptions;

/// Result of enforcing a minimum width for every two-sided void gap.
#[derive(Debug, Clone)]
pub struct DiskGapRegularization {
    /// Input material retained after local gap trimming and disk opening.
    pub kept: ContourSet,
    /// `source \ kept`.
    pub removed: ContourSet,
}

/// One connected opening/closing residue with resolved opposing contacts
/// on its medial axis. The caller measures only these axis cells, not the
/// conservative residue or a separate set of sampled disks.
#[derive(Debug, Clone)]
pub(crate) struct TwoSidedResidualComponent {
    pub region: ContourSet,
    pub boundary_uncertainty_mm: f64,
    pub axis: Vec<WidthAxis>,
}

/// Failure to construct a boundary Voronoi diagram or regularize a gap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GapRegularizationError(String);

impl fmt::Display for GapRegularizationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GapRegularizationError {}
impl From<AccuracyError> for GapRegularizationError {
    fn from(error: AccuracyError) -> Self {
        Self(error.to_string())
    }
}

impl ContourSet {
    /// The part of `bounds` closer to this filled region than to `other`.
    /// Overlap belongs to `other`. Distances are to the supplied polygons;
    /// the accuracy budget covers snapping and flattening the bisector.
    pub fn closer_region(
        &self,
        other: &Self,
        bounds: BBox,
    ) -> Result<Self, GapRegularizationError> {
        let resolution = self.resolution.meet(other.resolution);
        let window = Self::rectangle(bounds, resolution);
        if self.is_empty() || window.is_empty() {
            return Ok(Self::empty(resolution));
        }
        if other.is_empty() {
            return Ok(window);
        }

        // Outside the union only exposed edges can win. Resolve crossings before
        // building the diagram, keeping the source vertices along straight runs.
        let walls = voronoi_walls(
            resolution.strict(),
            self.uncertainty_mm.max(other.uncertainty_mm),
            self.rings()
                .chain(other.rings())
                .map(|r| r.to_vec())
                .collect(),
        );
        if walls.is_empty() {
            return Err(GapRegularizationError(
                "sites collapsed on the Voronoi grid".into(),
            ));
        }
        let own = self.prepare_query();
        let rival = other.prepare_query();
        let extent = walls.bbox.union(bounds);
        let origin = walls.bbox.min;
        // A frame farther away than any real site closes the exterior cells
        // without taking any of the requested window.
        let span = extent.width().hypot(extent.height());
        let frame = Self::rectangle(extent.expand(2.0 * span), resolution.strict());
        // An exterior vertex cell can only come from an original convex
        // corner. Test it before snapping: a shared corner owns no area,
        // even when both incident edges are ours.
        let scale = VORONOI_COORDINATES_PER_MM;
        // Match integer_shapes_on_grid's half-up rounding before shifting origin.
        let snap = |v| super::grid_coordinate(v, 1.0 / scale) as f64 / scale;
        let mut corners = FxHashSet::default();
        for (p, _) in self.edges() {
            if rival.signed_distance(p).unwrap().mm > tol::EPSILON_MM {
                let vertex = quantize_voronoi_point(Point::new(snap(p.x), snap(p.y)), origin)?;
                corners.insert((vertex.x, vertex.y));
            }
        }
        // A snapped midpoint can be inside the exposed wall and on a hidden
        // one. Signed distances still give the outer solid precedence.
        let ours: Vec<_> = walls
            .edges()
            .map(|(a, b)| {
                let mid = (a + b) * 0.5;
                own.signed_distance(mid).unwrap().mm < rival.signed_distance(mid).unwrap().mm
            })
            .collect();
        let mut segments = Vec::new();
        for (a, b) in walls.edges().chain(frame.edges()) {
            segments.push(VoronoiLine::new(
                quantize_voronoi_point(a, origin)?,
                quantize_voronoi_point(b, origin)?,
            ));
        }
        let diagram = VoronoiBuilder::<i32>::default()
            .with_segments(segments.iter())
            .and_then(VoronoiBuilder::build)
            .map_err(gap_regularization_error)?;
        let prior = walls.uncertainty_mm + std::f64::consts::SQRT_2 / scale;
        let error = resolution.accuracy.allowance(prior)?;
        let mut rings = Vec::new();
        for cell in diagram.cells() {
            if cell.contains_point() {
                let vertex = voronoi_cell_point(&diagram, cell.id(), &segments)?;
                if !corners.contains(&(vertex.x, vertex.y)) {
                    continue;
                }
            } else if ours.get(cell.source_index().usize()) != Some(&true) {
                continue;
            }
            let mut ring = Vec::new();
            for edge in diagram.cell_edge_iterator(cell.id()) {
                let mut samples =
                    voronoi_edge_samples(&diagram, edge, &segments, &window, span, scale, error)?;
                samples.pop(); // The next edge starts at this vertex.
                ring.extend(
                    samples
                        .into_iter()
                        .map(|[x, y]| [origin.x + x / scale, origin.y + y / scale]),
                );
            }
            if ring.len() >= 3 {
                rings.push(ring);
            }
        }
        let mut cells = Self::from_rings(rings, FillRule::NonZero, resolution.strict())?;
        cells.uncertainty_mm += prior + error;
        // Inside the union, distance to a boundary is not distance to the solid.
        // The left operand sets significance. Apply it only to the clipped result.
        Ok(window.intersection(&cells.union(self)?.difference(other)?)?)
    }

    /// The component of each ring, by ring index, and the ring bounding each
    /// component. Regularized rings nest without crossing and holes are
    /// wound opposite their outer ring, so a hole belongs to the smallest
    /// outer ring that is larger than it and contains a point of its
    /// interior. A vertex of the hole would not do: it may be a contact with
    /// the outer ring, where winding decides nothing. A point of the hole's
    /// interior may in turn lie in an island within the hole, but any such
    /// island is smaller than the hole. A clockwise ring nothing encloses is
    /// not regularized input and bounds a component of its own, so every
    /// ring has one.
    pub(crate) fn ring_components(&self) -> (Vec<usize>, Vec<usize>) {
        let areas: Vec<f64> = self.rings().map(signed_area_of).collect();
        let mut outers: Vec<usize> = (0..self.ring_count()).filter(|&r| areas[r] > 0.0).collect();
        outers.sort_by(|&l, &r| areas[l].total_cmp(&areas[r]));
        let mut components = vec![usize::MAX; self.ring_count()];
        for (c, &o) in outers.iter().enumerate() {
            components[o] = c;
        }
        let enclosing = outers.len();
        let holes: Vec<usize> = (0..self.ring_count())
            .filter(|&r| areas[r] <= 0.0)
            .collect();
        let many_holes = holes.len() >= 8;
        let outer_index = (enclosing >= 16 && many_holes).then(|| {
            crate::geom::dfm::BBoxIndex::new(outers.iter().map(|&r| self.ring_bounds(r)).collect())
        });
        let boundaries: Vec<OnceLock<PreparedRegion>> =
            (0..enclosing).map(|_| OnceLock::new()).collect();
        let contains = |idx: usize, point: Point| {
            let outer = outers[idx];
            if !self.ring_bounds(outer).contains_point(point) {
                return false;
            }
            if many_holes && self.ring(outer).len() >= 64 {
                boundaries[idx]
                    .get_or_init(|| {
                        PreparedRegion::from_segments(
                            edges_of(self.ring(outer)).collect(),
                            self.uncertainty_mm,
                        )
                    })
                    .winding(point)
                    != 0
            } else {
                ring_winding(self.ring(outer), point) != 0
            }
        };
        let find_outer = |&hole: &usize| -> Option<usize> {
            let point = ring_interior_point(self.ring(hole), self.ring_bounds(hole))?;
            let larger = outers[..enclosing].partition_point(|&o| areas[o] <= -areas[hole]);
            if let Some(index) = outer_index.as_ref() {
                let mut cands: Vec<usize> = index
                    .query(BBox::from_point(point))
                    .into_iter()
                    .filter(|&i| i >= larger)
                    .collect();
                cands.sort_unstable();
                cands
                    .into_iter()
                    .find(|&i| contains(i, point))
                    .map(|i| outers[i])
            } else {
                (larger..enclosing)
                    .find(|&i| contains(i, point))
                    .map(|i| outers[i])
            }
        };
        let found: Vec<Option<usize>> = if holes.len() >= 64 {
            holes.par_iter().map(find_outer).collect()
        } else {
            holes.iter().map(find_outer).collect()
        };
        for (hole, outer) in holes.into_iter().zip(found) {
            components[hole] = outer.map_or(outers.len(), |o| components[o]);
            if outer.is_none() {
                outers.push(hole);
            }
        }
        (components, outers)
    }

    /// The material within `reach_mm` of walls that face each other across
    /// material within `material_mm` or across void within `void_mm`.
    ///
    /// Every ring within reach of such a wall comes along with the outer
    /// ring of its component, and the material is clipped to the reach
    /// around the facing walls. A hole farther away is filled and material
    /// farther away is cut, since neither reaches the facing walls; the
    /// cut's own edges disturb the morphology only within a disk diameter
    /// of themselves, so a reach of three radii keeps the residue at the
    /// facing walls exact.
    ///
    /// Walls face when they are not [`same_wall`]. Material lies to the left
    /// of travel, so two walls of one component face across material when
    /// each has the other's nearest point on its left and across void when
    /// each has it on its right; a nearest point along a wall's own line, as
    /// at the corners of a notch or of aligned holes, leaves the side open
    /// and both reaches apply. Distinct components always face across void.
    fn facing_components(
        &self,
        material_mm: f64,
        void_mm: f64,
        reach_mm: f64,
        prepared: &FacingBoundary,
    ) -> Result<Self, AccuracyError> {
        let (components, outers) = self.ring_components();
        let FacingBoundary {
            segments, boundary, ..
        } = prepared;
        let sees_left = |wall: &OrientedBoundarySegment, across: Point| {
            let along = wall.end - wall.start;
            let turn = along.x * across.y - along.y * across.x;
            let scale = 1e-6 * along.length() * across.length();
            (turn.abs() > scale).then_some(turn > 0.0)
        };
        let faces = |left: &OrientedBoundarySegment, right: &OrientedBoundarySegment| {
            let same_component = components[left.topology.ring] == components[right.topology.ring];
            let farthest = if same_component {
                material_mm.max(void_mm)
            } else {
                void_mm
            };
            if !left.bbox.expand(farthest).intersects(right.bbox) || same_wall(left, right) {
                return false;
            }
            let (separation, nearest_left, nearest_right) =
                dist::segments(left.start, left.end, right.start, right.end);
            let across = nearest_right - nearest_left;
            let reach = match (
                same_component,
                sees_left(left, across),
                sees_left(right, -across),
            ) {
                (false, ..) | (true, Some(false), Some(false)) => void_mm,
                (true, Some(true), Some(true)) => material_mm,
                _ => material_mm.max(void_mm),
            };
            separation <= reach
        };
        let reach = material_mm.max(void_mm);
        let is_strictly_convex = |r: &[[f64; 2]], sign: f64| -> bool {
            r.len() >= 3
                && signed_area_of(r) * sign > 0.0
                && (0..r.len()).all(|i| {
                    let a = r[i];
                    let b = r[(i + 1) % r.len()];
                    let c = r[(i + 2) % r.len()];
                    let (ux, uy) = (b[0] - a[0], b[1] - a[1]);
                    let (vx, vy) = (c[0] - b[0], c[1] - b[1]);
                    let cross = (ux * vy - uy * vx) * sign;
                    let len2 = (ux * ux + uy * uy) * (vx * vx + vy * vy);
                    cross > 0.0 && cross * cross > 1e-8 * len2
                })
        };
        let (diff_reach, edge_comp, edge_convex, convex_ring) = if material_mm > void_mm {
            let convex_hole: Vec<bool> =
                self.rings().map(|r| is_strictly_convex(r, -1.0)).collect();
            let mut ec = vec![u32::MAX; boundary.segments.len()];
            let mut eh = vec![u32::MAX; boundary.segments.len()];
            for seg in segments {
                ec[seg.source_edge] = components[seg.topology.ring] as u32;
                if convex_hole[seg.topology.ring] {
                    eh[seg.source_edge] = seg.topology.ring as u32;
                }
            }
            (void_mm, ec, eh, convex_hole)
        } else if material_mm == 0.0 {
            let convex_outer: Vec<bool> =
                self.rings().map(|r| is_strictly_convex(r, 1.0)).collect();
            let mut eo = vec![u32::MAX; boundary.segments.len()];
            for seg in segments {
                if convex_outer[seg.topology.ring] {
                    eo[seg.source_edge] = seg.topology.ring as u32;
                }
            }
            (-1.0, Vec::new(), eo, convex_outer)
        } else {
            (reach, Vec::new(), Vec::new(), Vec::new())
        };
        let facing = boundary.paired_segments(
            reach,
            diff_reach,
            &edge_comp,
            &edge_convex,
            |left, right| {
                let (Some(left), Some(right)) = (prepared.wall_ids[left], prepared.wall_ids[right])
                else {
                    return false;
                };
                let (left, right) = (&segments[left], &segments[right]);
                if !convex_ring.is_empty()
                    && left.topology.ring == right.topology.ring
                    && convex_ring[left.topology.ring]
                    && (diff_reach < 0.0 || !left.bbox.expand(diff_reach).intersects(right.bbox))
                {
                    return false;
                }
                left.bbox.expand(reach).intersects(right.bbox) && faces(left, right)
            },
        );
        let mut kept = vec![false; self.ring_count()];
        let mut windows = Vec::new();
        for segment in segments
            .iter()
            .filter(|segment| facing[segment.source_edge])
        {
            let window = segment.bbox.expand(reach_mm);
            windows.push(window);
            boundary.for_each_segment_meeting(window, |id| {
                if let Some(other) = prepared.wall_ids[id] {
                    kept[segments[other].topology.ring] = true;
                }
            });
        }
        for (ring, &component) in components.iter().enumerate() {
            if kept[ring] {
                kept[outers[component]] = true;
            }
        }
        let material = Self::from_regularized(
            self.rings()
                .zip(&kept)
                .filter(|&(_, &keep)| keep)
                .map(|(ring, _)| ring.to_vec())
                .collect(),
            self.resolution,
            self.uncertainty_mm,
        );
        let win_rings = union_rectangles(&windows);
        if win_rings.is_empty() || material.is_empty() {
            return Ok(Self::empty(self.resolution));
        }
        let win_groups =
            bounds_connected_groups(win_rings.iter().cloned().map(|r| (r, ())).collect(), 0.0);
        if win_groups.len() >= 2 && material.ring_count() >= 64 {
            let mat_boxes: Vec<BBox> = material.bounded_rings().map(|(_, b)| b).collect();
            let mat_idx = crate::geom::dfm::BBoxIndex::new(mat_boxes.clone());
            let pad = super::simplification::ON_EDGE_MM;
            let parts: Vec<Vec<super::Ring>> = win_groups
                .into_par_iter()
                .map(|g| {
                    let group = untagged(g);
                    let bb = rings_bbox(&group);
                    let hits = mat_idx.query(bb.expand(pad));
                    if hits.is_empty() {
                        return Vec::new();
                    }
                    let clip_bb = bb.expand(0.01_f64.max(pad * 16.0));
                    let mut clipped = Vec::with_capacity(hits.len());
                    for hi in hits {
                        let ring = material.ring(hi);
                        let rbb = mat_boxes[hi];
                        if ring.len() >= 64
                            && (rbb.min.x < clip_bb.min.x
                                || rbb.max.x > clip_bb.max.x
                                || rbb.min.y < clip_bb.min.y
                                || rbb.max.y > clip_bb.max.y)
                        {
                            let c = clip_ring_to_bbox(ring, clip_bb);
                            if c.len() >= 3 {
                                clipped.push(c);
                            }
                        } else {
                            clipped.push(ring.to_vec());
                        }
                    }
                    if clipped.is_empty() {
                        return Vec::new();
                    }
                    flatten_shapes(overlay(
                        &clipped,
                        &group,
                        i_overlay::core::overlay_rule::OverlayRule::Intersect,
                        i_overlay::core::fill_rule::FillRule::NonZero,
                    ))
                })
                .collect();
            let rings: Vec<_> = parts.into_iter().flatten().collect();
            let win_bbox = rings_bbox(&win_rings);
            let uncertainty =
                material.uncertainty_mm + numerical_error(material.bbox.union(win_bbox));
            return Self::from_regularized(rings, self.resolution, uncertainty).checked();
        }
        material.intersection(&Self::from_regularized(win_rings, self.resolution, 0.0))
    }
    /// Diagnose distinct components whose Euclidean separation is less than
    /// the disk diameter `2 * radius`.
    ///
    /// For connected components `C_i`, returns
    /// `⋃_{i<j} (((C_i ⊕ D_r) ∩ (C_j ⊕ D_r)) \ self)` for pairs with
    /// `distance(C_i, C_j) < 2r`. Subtracting `self` localizes the diagnostic
    /// to the intervening void. Bounding-box pruning and segment distance avoid
    /// constructing dilations for non-conflicting pairs.
    ///
    /// Verification-only diagnostic: production gap analysis goes through
    /// [`ContourSet::disk_gap_violations`], which also covers gaps within one
    /// connected component.
    #[cfg(test)]
    pub(crate) fn disk_inter_component_gap_violations(
        &self,
        radius: f64,
    ) -> Result<Self, AccuracyError> {
        if self.is_empty() || radius <= 0.0 {
            return Ok(Self::empty(self.resolution));
        }

        let components = self.connected_components();
        let mut violations = Self::empty(self.resolution);
        for (index, left) in components.iter().enumerate() {
            for right in &components[index + 1..] {
                if !regions_within_distance(left, right, 2.0 * radius) {
                    continue;
                }
                let overlap = left
                    .disk_dilate(radius)?
                    .intersection(&right.disk_dilate(radius)?)?
                    .difference(self)?;
                violations = violations.union(&overlap)?;
            }
        }
        Ok(violations)
    }

    /// Enforce a diameter-`2 * gap_radius` minimum for every two-sided void gap.
    ///
    /// The result is the fixed point, reached from `self`, of one pure
    /// contraction `T` that removes a guard-widened tube around the boundary
    /// medial axis inside the narrow void phase and reopens with the
    /// filled-region disk:
    ///
    /// ```text
    /// T(S) = open(S \ (Γ(G_gap_radius(S)) ⊕ disk(gap_radius + guard)), disk(filled_radius))
    /// ```
    ///
    /// `G_r(X)` is the two-sided part of `close(X, disk(r)) \ X`, and `Γ(N)`
    /// is the boundary medial axis inside that phase — the least local cut,
    /// trimming both sides of every narrow gap without widening one-sided edge
    /// clearance. The guard keeps every checked quantity strictly separated
    /// from every constructed one: a cut leaves a `2 (gap_radius + guard)`
    /// void, so construction noise cannot push a trimmed gap back under the
    /// nominal test. An opening lies within what it opens, so `T` only removes
    /// material and iterating from the source converges; a step that removes
    /// almost nothing is reported as an error instead of a silent stall.
    pub fn disk_regularize_gaps(
        &self,
        gap_radius: f64,
        filled_radius: f64,
        guard: f64,
    ) -> Result<DiskGapRegularization, GapRegularizationError> {
        if !gap_radius.is_finite()
            || gap_radius <= 0.0
            || !filled_radius.is_finite()
            || filled_radius <= 0.0
        {
            return Err(GapRegularizationError(
                "gap and filled-region radii must be finite and positive".to_string(),
            ));
        }
        if !guard.is_finite() || guard < 0.0 {
            return Err(GapRegularizationError(
                "gap-regularization guard must be finite and non-negative".to_string(),
            ));
        }

        let mut kept = self.clone();
        let mut opened = false;
        while let Some(next) = kept.narrow_gap_trim(gap_radius, filled_radius, guard, opened)? {
            opened = true;
            // `next` lies within `kept`, so what the step removed is the area lost.
            if kept.area() - next.area() <= self.tolerance().powi(2) {
                return Err(GapRegularizationError(format!(
                    "gap regularization stalled with {:.9} mm² of void-gap violations",
                    kept.disk_gap_violations(gap_radius)?.area()
                )));
            }
            kept = next;
        }
        Ok(DiskGapRegularization {
            removed: self.difference(&kept)?,
            kept: kept.checked()?,
        })
    }

    /// One application of the gap-regularization contraction `T`, or `None`
    /// at its fixed point, where every two-sided void gap already admits the
    /// rolling disk. `opened` asserts `self` is already open by
    /// `filled_radius`, as every application of `T` leaves it.
    fn narrow_gap_trim(
        &self,
        gap_radius: f64,
        filled_radius: f64,
        guard: f64,
        opened: bool,
    ) -> Result<Option<Self>, GapRegularizationError> {
        let narrow_voids = self.disk_gap_violations(gap_radius)?;
        if narrow_voids.is_empty() {
            return Ok(None);
        }
        let keep_out = narrow_void_keep_out(self, &narrow_voids, gap_radius + guard)?;
        let trimmed = self.difference(&keep_out)?;
        let reopened = if opened {
            trimmed.reopen_near(&keep_out, filled_radius)?
        } else {
            trimmed.disk_open(filled_radius)?
        };
        // Where the opening retraces the source boundary, the overlay keeps
        // both near-coincident copies and every crossing between them as
        // sub-tolerance vertex clusters. Their edges point anywhere, so the
        // next closing reads them as opposing walls and finds artifact gaps
        // beside every cut, and its offsets spike at each one. Absorbing
        // them inward, within what significance and the remaining budget
        // allow, keeps the region within what it was.
        Ok(Some(reopened.decimate_inward_within(self.tolerance())?))
    }

    /// `open(self, disk(radius))` for `self = S \ cut` with `S` already open
    /// by `radius`, rebuilt only near `cut`.
    ///
    /// A point of `S` farther than `2 radius` from `cut` lies in a disk of
    /// `S` that misses `cut`, so the opening keeps it; nearer, the disks that
    /// decide it lie within `4 radius` of `cut`. Reopening only that
    /// neighbourhood keeps the rest of the boundary verbatim. Reopening the
    /// whole region would instead overlay its boundary with a rebuilt copy
    /// of itself, which keeps both and every crossing between them, so each
    /// trim would compound the boundary until the next offset exhausts
    /// memory.
    ///
    /// The windows only select where to reopen, so they are exact rectangles
    /// around each piece of `cut` and add no error to the result. The source
    /// is open only within its error, which the budget bounds.
    fn reopen_near(&self, cut: &Self, radius: f64) -> Result<Self, AccuracyError> {
        let slack = self.budget().max_error_mm() + self.tolerance();
        let pieces = cut.connected_components();
        let window = |reach: f64| {
            Self::union_all(
                self.resolution,
                pieces
                    .iter()
                    .map(|piece| Self::rectangle(piece.bbox().expand(reach), self.resolution)),
            )
        };
        let affected = window(2.0 * radius + slack)?;
        let neighbourhood = window(4.0 * radius + slack)?;
        let reopened = self.intersection(&neighbourhood)?.disk_open(radius)?;
        let removed = self.intersection(&affected)?.difference(&reopened)?;
        self.difference(&removed)
    }

    /// Unfilled material that violates the two-sided void-gap radius.
    ///
    /// The raw closing residual `close(self, disk(radius)) \ self` also contains
    /// the rounded bite at an isolated concave corner. A residual component is
    /// a gap when it contacts nonincident, separated source-boundary segments
    /// on distinct rings, or on one ring with opposing tangents — the latter
    /// distinguishes hairpins and notches from the bite of a single smooth
    /// concavity. An empty result proves no two facing boundary branches fail
    /// the rolling-disk test.
    pub fn disk_gap_violations(&self, radius: f64) -> Result<Self, AccuracyError> {
        if self.is_empty() || !(radius > 0.0 && radius.is_finite()) {
            return Ok(Self::empty(self.resolution));
        }
        two_sided_gap_residual(self, &closing_residual(self, radius)?).checked()
    }

    /// Facing-wall axes throughout the filled material, without constructing
    /// an opening residue. `limit_mm` must match the downstream radius clip.
    /// A limit-free minimum-width query uses the whole region as its candidate.
    pub(crate) fn material_width_components(
        &self,
        limit_mm: f64,
    ) -> Result<Vec<TwoSidedResidualComponent>, AccuracyError> {
        if self.is_empty() {
            return Ok(Vec::new());
        }
        self.budget().check(self.uncertainty_mm)?;
        Ok(two_sided_residual_components(
            self,
            self,
            limit_mm / 2.0,
            limit_mm,
            &FacingBoundary::new(self),
        ))
    }

    /// Connected material residues of the opening by `radius` whose local
    /// width can be under `width_mm`, with the local width of each.
    /// `minimum_mm` is the reported acceptance threshold the downstream
    /// measurement clips to; it must be the exact value the caller passes to
    /// `pieces`, since the radius cap derived from it has to match that clip.
    pub(crate) fn disk_feature_violation_components(
        &self,
        radius: f64,
        width_mm: f64,
        minimum_mm: f64,
        prepared: Option<&PreparedRegion>,
    ) -> Result<Vec<TwoSidedResidualComponent>, AccuracyError> {
        // A width is a disk touching two facing walls, so it is at least
        // their separation: material whose walls never face each other that
        // closely has no width to find. Any width lies within a radius of
        // its walls, and the disks through a residue point reach a diameter
        // from it, so only the material within a few radii of facing walls
        // decides the residue there. Separate components share a width only
        // where they touch within tolerance. The analytic width construction
        // uses the source walls directly, and `M \ (X ∩ M)` is `M \ X`, so
        // the opening's clip to the source is not needed to find what the
        // opening removed.
        self.two_sided_residual(radius, minimum_mm, prepared, |region, radius, boundary| {
            let facing = width_mm + 4.0 * region.tolerance();
            let touching = 3.0 * region.tolerance() + region.uncertainty_mm;
            let reach = 3.0 * (radius + 2.0 * region.tolerance());
            let candidates = region.facing_components(facing, touching, reach, boundary)?;
            candidates.difference(&candidates.disk_erode(radius)?.disk_dilate(radius)?)
        })
    }

    /// Connected void residues of the closing by `radius` whose local width
    /// can be under `width_mm`, with the local width of each. `minimum_mm`
    /// must be the exact acceptance threshold passed to `pieces`.
    pub(crate) fn disk_gap_violation_components(
        &self,
        radius: f64,
        width_mm: f64,
        minimum_mm: f64,
    ) -> Result<Vec<TwoSidedResidualComponent>, AccuracyError> {
        // A gap is a disk touching two walls facing across void, so it is
        // at least their separation. A residue point lies within a radius
        // of its walls and the disks that decide it reach a diameter
        // further, so the closing of the material within two diameters of
        // facing walls is the closing of the whole region there.
        self.two_sided_residual(radius, minimum_mm, None, |region, radius, boundary| {
            let facing = width_mm + 4.0 * region.tolerance();
            let reach = gap_reach_mm(radius, region.tolerance());
            let candidates = region.facing_components(0.0, facing, reach, boundary)?;
            closing_residual(&candidates, radius)
        })
    }

    /// Morphological residue of this region, kept only where two distinct
    /// source-boundary branches wall it. A degenerate disk has no residue.
    fn two_sided_residual(
        &self,
        radius: f64,
        minimum_mm: f64,
        prepared: Option<&PreparedRegion>,
        residual: impl FnOnce(&Self, f64, &FacingBoundary) -> Result<Self, AccuracyError>,
    ) -> Result<Vec<TwoSidedResidualComponent>, AccuracyError> {
        self.budget().check(self.uncertainty_mm)?;
        if self.is_empty() || !(radius > 0.0 && radius.is_finite()) {
            return Ok(Vec::new());
        }
        let boundary = FacingBoundary::with_boundary(self, prepared);
        let residue = residual(self, radius, &boundary)?;
        Ok(two_sided_residual_components(
            self, &residue, radius, minimum_mm, &boundary,
        ))
    }
}

/// How far from the bounds of facing walls the closing by `radius` reads the
/// material: two diameters, as [`ContourSet::disk_gap_violation_components`]
/// derives. Material beyond it changes nothing the closing finds there.
pub(crate) fn gap_reach_mm(radius: f64, tolerance_mm: f64) -> f64 {
    4.0 * (radius + 2.0 * tolerance_mm)
}

/// A point strictly inside a ring that encloses area: the middle of the
/// widest span the ring covers along the horizontal line at its mid-height.
/// That line runs strictly between the ring's lowest and highest vertices,
/// so it passes through the ring's interior.
fn ring_interior_point(ring: &[[f64; 2]], bounds: BBox) -> Option<Point> {
    let y = bounds.min.y.midpoint(bounds.max.y);
    let mut crossings = edges_of(ring)
        .filter_map(|(start, end)| horizontal_crossing(start, end, y))
        .collect::<Vec<_>>();
    crossings.sort_by(|left, right| left.0.total_cmp(&right.0));
    crossings
        .windows(2)
        .scan(0, |winding, pair| {
            *winding += pair[0].1;
            Some((*winding != 0).then_some((pair[0].0, pair[1].0)))
        })
        .flatten()
        .max_by(|left, right| (left.1 - left.0).total_cmp(&(right.1 - right.0)))
        .map(|(from, to)| Point::new(from.midpoint(to), y))
}

const VORONOI_COORDINATES_PER_MM: f64 = 100_000.0;

#[derive(Debug, Clone, Copy)]
struct BoundarySegment {
    ring: usize,
    index: usize,
    ring_len: usize,
}

#[derive(Debug, Clone, Copy)]
struct OrientedBoundarySegment {
    /// Edge id in the complete source boundary, including short edges.
    source_edge: usize,
    topology: BoundarySegment,
    start: Point,
    end: Point,
    /// Source-ring direction averaged across one flattening-tolerance on
    /// either side. Sub-resolution backtracking must not turn one wall into
    /// two opposing walls.
    tangent: Point,
    bbox: BBox,
}

fn closing_residual(region: &ContourSet, radius: f64) -> Result<ContourSet, AccuracyError> {
    region
        .disk_dilate(radius)?
        .disk_erode(radius)?
        .difference(region)
}

/// Every source boundary edge longer than the region tolerance, in ring
/// order. The kept edges are numbered consecutively, so two that meet
/// across a dropped sub-tolerance edge remain adjacent.
fn source_boundary_segments(source: &ContourSet) -> Vec<OrientedBoundarySegment> {
    let mut source_offset = 0;
    source
        .rings()
        .enumerate()
        .filter(|(_, ring)| signed_area_of(ring) != 0.0)
        .flat_map(|(ring_id, ring)| {
            let first_edge = source_offset;
            source_offset += ring.len();
            let metric = RingArcLength::new(ring);
            // Keep the two-sided chord local even when the whole ring is
            // smaller than the ordinary geometry resolution.
            let tangent_radius = source
                .uncertainty_mm
                .max(source.tolerance())
                .max(numerical_error(source.bbox))
                .min(metric.perimeter() / 8.0);
            let kept = edges_of(ring)
                .enumerate()
                .filter(|(_, (start, end))| start.distance_to(*end) > source.tolerance())
                .collect::<Vec<_>>();
            let ring_len = kept.len();
            kept.into_iter()
                .enumerate()
                .map(
                    move |(index, (edge, (start, end)))| OrientedBoundarySegment {
                        source_edge: first_edge + edge,
                        topology: BoundarySegment {
                            ring: ring_id,
                            index,
                            ring_len,
                        },
                        start,
                        end,
                        tangent: metric.edge_tangent(edge, tangent_radius),
                        bbox: BBox::spanning(start, end),
                    },
                )
        })
        .collect()
}

/// A spatial index over boundary segments, keeping their ids.
fn boundary_index(segments: &[OrientedBoundarySegment], uncertainty_mm: f64) -> PreparedRegion {
    PreparedRegion::from_segments(
        segments
            .iter()
            .map(|segment| (segment.start, segment.end))
            .collect(),
        uncertainty_mm,
    )
}

/// One complete source index for wall selection and axis validation. Wall
/// eligibility is metadata over stable source edge ids, not a second BVH.
struct FacingBoundary<'a> {
    segments: Vec<OrientedBoundarySegment>,
    boundary: Cow<'a, PreparedRegion>,
    wall_ids: Vec<Option<usize>>,
    vertex_edges: OnceLock<VertexEdges>,
}

impl<'a> FacingBoundary<'a> {
    fn new(source: &ContourSet) -> Self {
        Self::with_boundary(source, None)
    }

    fn with_boundary(source: &ContourSet, complete: Option<&'a PreparedRegion>) -> Self {
        let boundary = complete.map_or_else(|| Cow::Owned(source.prepare_query()), Cow::Borrowed);
        let segments = source_boundary_segments(source);
        let mut wall_ids = vec![None; boundary.segments.len()];
        for (id, segment) in segments.iter().enumerate() {
            wall_ids[segment.source_edge] = Some(id);
        }
        Self {
            segments,
            boundary,
            wall_ids,
            vertex_edges: OnceLock::new(),
        }
    }

    fn vertex_edges(&self) -> &VertexEdges {
        self.vertex_edges
            .get_or_init(|| VertexEdges::new(&self.boundary))
    }

    fn walls_meeting(&self, bounds: BBox) -> Vec<usize> {
        self.boundary
            .segment_ids_meeting(bounds)
            .into_iter()
            .filter_map(|id| self.wall_ids[id])
            .collect()
    }
}

/// Canonical arc-length parameterization of a closed polygonal ring.
/// Consecutive entries are the stations at the ends of each source edge.
struct RingArcLength<'a> {
    ring: &'a [[f64; 2]],
    stations: Vec<f64>,
}

impl<'a> RingArcLength<'a> {
    fn new(ring: &'a [[f64; 2]]) -> Self {
        let stations = std::iter::once(0.0)
            .chain(edges_of(ring).scan(0.0, |station, (start, end)| {
                *station += start.distance_to(end);
                Some(*station)
            }))
            .collect();
        Self { ring, stations }
    }

    fn perimeter(&self) -> f64 {
        self.stations[self.ring.len()]
    }

    /// Point at a periodic arc-length station. Selecting by edge-end station
    /// skips zero-length edges as a consequence of the parameterization.
    fn point_at(&self, station: f64) -> Point {
        let station = station.rem_euclid(self.perimeter());
        let index = self.stations[1..].partition_point(|&end| end <= station);
        let start_station = self.stations[index];
        let end_station = self.stations[index + 1];
        let [start_x, start_y] = self.ring[index];
        let [end_x, end_y] = self.ring[(index + 1) % self.ring.len()];
        let start = Point::new(start_x, start_y);
        let end = Point::new(end_x, end_y);
        start + (end - start) * ((station - start_station) / (end_station - start_station))
    }

    /// Direction at one edge, measured as the chord between equal arc-length
    /// offsets around its midpoint. Tiny reversals therefore retain the
    /// direction of their resolution-scale wall instead of becoming an
    /// opposing wall.
    fn edge_tangent(&self, index: usize, radius: f64) -> Point {
        let midpoint = (self.stations[index] + self.stations[index + 1]) / 2.0;
        self.point_at(midpoint + radius) - self.point_at(midpoint - radius)
    }
}

/// Each connected component of `residual` that two distinct source-boundary
/// branches wall, with its local width.
///
/// A point of the residue is nearer than `reach` to the source boundary —
/// no disk of that radius covers it — so the boundary segments within
/// `reach` of the component are every segment its inscribed disks can
/// touch. Their pairwise analytic bisectors restricted to the component
/// form the medial axis there. The narrowest maximal inscribed disk on that
/// axis is the component's width. Disks tangent only to one wall — incident
/// segments, or segments of one ring turned the same way — are corner disks,
/// not widths: discarding those leaves one-sided residue — the bite a corner
/// sheds — with no width at all.
fn two_sided_residual_components(
    source: &ContourSet,
    residual: &ContourSet,
    reach: f64,
    minimum_mm: f64,
    prepared: &FacingBoundary,
) -> Vec<TwoSidedResidualComponent> {
    if residual.is_empty() {
        return Vec::new();
    }
    let boundary_uncertainty = source.uncertainty_mm + numerical_error(source.bbox);
    // The downstream measurement only keeps axis portions whose radius is at
    // most this acceptance threshold (see `pieces`): it matches that clip
    // exactly, so narrowing to it cannot change the kept set.
    let radius_cap = ((minimum_mm - 2.0 * boundary_uncertainty) / 2.0).next_down();
    // Candidates use significant walls; validation uses every source edge.
    // A component without an axis has no width.
    // Only disks below the acceptance threshold survive. Their contacts
    // cannot be farther than half the minimum width from their centers;
    // keep the original sites and clip predicates, but bound pair searches.
    let eff_reach = reach.min(minimum_mm / 2.0);
    let measure = |component: ContourSet| {
        let error = numerical_error(component.bbox);
        let mut sites = prepared.walls_meeting(component.bbox.expand(eff_reach + error));
        if sites.len() < 2 {
            return None;
        }
        let segments = &prepared.segments;
        let clearance_bound = sites.iter().fold(eff_reach, |bound, &site| {
            let s = &segments[site];
            if s.bbox.distance_to(component.bbox) >= bound {
                return bound;
            }
            component
                .rings()
                .flat_map(|r| r.iter())
                .try_fold(0.0, |farthest: f64, &[x, y]| {
                    let distance = dist::point_segment(Point::new(x, y), s.start, s.end).0;
                    (distance < bound).then_some(farthest.max(distance))
                })
                .unwrap_or(bound)
        }) + error;
        let query_bb = component.bbox.expand(clearance_bound);
        sites.retain(|&site| segments[site].bbox.intersects(query_bb));
        let candidate_diameter = (2.0 * eff_reach + error).min(2.0 * radius_cap + 4.0 * error);
        if sites.len() < 2
            || !sites.iter().enumerate().any(|(i, &a)| {
                let wa = &segments[a];
                let a_bb = wa.bbox.expand(candidate_diameter);
                sites[i + 1..].iter().any(|&b| {
                    let wb = &segments[b];
                    a_bb.intersects(wb.bbox) && !same_wall(wa, wb)
                })
            })
        {
            return None;
        }
        let axis = component_axis(
            &sites,
            prepared,
            &component.prepare_query(),
            eff_reach,
            clearance_bound,
            radius_cap,
        );
        (!axis.is_empty()).then_some(TwoSidedResidualComponent {
            region: component,
            boundary_uncertainty_mm: boundary_uncertainty,
            axis,
        })
    };
    // Components are independent: each measures its own medial axis against
    // shared read-only indexes. Parallel iteration preserves component order,
    // so reports are identical to the sequential run rayon falls back to on
    // wasm, which has no threads.
    residual
        .connected_components()
        .into_par_iter()
        .filter_map(measure)
        .collect()
}

/// Enumerate exact bisectors of every reachable pair of facing walls,
/// then let the analytic axis clip and validate itself against the residue
/// and the complete source boundary. `sites` are the ids, ascending, of the
/// significant walls near the component.
fn component_axis(
    sites: &[usize],
    prepared: &FacingBoundary,
    component: &PreparedRegion,
    reach: f64,
    clearance_bound: f64,
    radius_cap: f64,
) -> Vec<WidthAxis> {
    if sites.len() < 2 {
        return Vec::new();
    }
    let FacingBoundary {
        segments, boundary, ..
    } = prepared;
    let error = numerical_error(component.bounds());
    let reachable = sites
        .iter()
        .map(|&site| &segments[site])
        .map(|site| component.has_segment_within(site.start, site.end, clearance_bound))
        .collect::<Vec<_>>();
    if reachable.iter().filter(|&&r| r).count() < 2 {
        return Vec::new();
    }
    // A disk touching two finite walls is at least their separation wide.
    // Radius clipping retains at most radius_cap + error, and contact
    // constraints allow another error at each wall. Pairs beyond that
    // cannot contribute a retained axis, even at a tolerated endpoint.
    let candidate_diameter = (2.0 * reach + error).min(2.0 * radius_cap + 4.0 * error);

    // Adjacent walls share vertices, so naive pair enumeration generates the
    // same point-segment bisector twice and point-point bisector four times.
    // Deduplicate contact pairs before running `in_region_indexed`.
    let norm = |v: f64| if v == 0.0 { 0.0 } else { v };
    let contact_key = |[a, b]: [(Point, Point); 2]| {
        [
            norm(a.0.x).to_bits(),
            norm(a.0.y).to_bits(),
            norm(a.1.x).to_bits(),
            norm(a.1.y).to_bits(),
            norm(b.0.x).to_bits(),
            norm(b.0.y).to_bits(),
            norm(b.1.x).to_bits(),
            norm(b.1.y).to_bits(),
        ]
    };
    let mut seen: FxHashSet<[u64; 8]> = FxHashSet::default();
    let mut candidates = Vec::new();
    let mut seconds = Vec::new();
    for (first, &site) in sites.iter().enumerate() {
        if !reachable[first] {
            continue;
        }
        let wall = &segments[site];
        seconds.clear();
        boundary.for_each_segment_meeting(wall.bbox.expand(candidate_diameter), |id| {
            if let Some(wall_id) = prepared.wall_ids[id]
                && let Ok(second) = sites.binary_search(&wall_id)
                && second > first
                && reachable[second]
            {
                seconds.push(second);
            }
        });
        seconds.sort_unstable();
        seconds.dedup();
        for &second in &seconds {
            let partner = &segments[sites[second]];
            if same_wall(wall, partner)
                || dist::segments(wall.start, wall.end, partner.start, partner.end).0
                    > candidate_diameter
            {
                continue;
            }
            WidthAxis::push_between(
                (wall.start, wall.end),
                (partner.start, partner.end),
                component.bounds(),
                &mut |contacts| seen.insert(contact_key(contacts)),
                &mut candidates,
            );
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    let vertex_edges = prepared.vertex_edges();
    if candidates.len() >= 128 {
        candidates
            .into_par_iter()
            .map(|axis| axis.in_region_indexed(component, boundary, Some(vertex_edges), radius_cap))
            .collect::<Vec<_>>()
            .into_iter()
            .flatten()
            .collect()
    } else {
        candidates
            .into_iter()
            .flat_map(|axis| {
                axis.in_region_indexed(component, boundary, Some(vertex_edges), radius_cap)
            })
            .collect()
    }
}

/// The closing residue kept only where two distinct source-boundary
/// branches wall it — the balancing certificate's conservative notion of a
/// narrow void. Contacts on distinct rings always face each other across
/// void, whatever their relative angle; same-ring contacts must oppose, so
/// the rounded bite of one smooth concavity is not mistaken for a gap.
fn two_sided_gap_residual(source: &ContourSet, residual: &ContourSet) -> ContourSet {
    let source_segments = source_boundary_segments(source);
    let boundary = boundary_index(&source_segments, source.uncertainty_mm);
    let contact_tolerance = source
        .tolerance()
        .max(residual.tolerance())
        .max(numerical_error(source.bbox));

    let rings = residual
        .connected_components()
        .into_iter()
        .filter(|component| {
            let edges = component.prepare_query();
            let contacts = boundary
                .segment_ids_meeting(component.bbox.expand(contact_tolerance))
                .into_iter()
                .map(|id| &source_segments[id])
                .filter(|segment| {
                    edges.has_segment_within(segment.start, segment.end, contact_tolerance)
                })
                .collect::<Vec<_>>();
            contacts.iter().enumerate().any(|(index, left)| {
                contacts[index + 1..].iter().any(|right| {
                    let (separation, _, _) =
                        dist::segments(left.start, left.end, right.start, right.end);
                    // Same-ring walls at exactly 90° remain ambiguous by
                    // construction.
                    !same_wall(left, right) && separation > contact_tolerance
                })
            })
        })
        .flat_map(ContourSet::into_rings)
        .collect();
    ContourSet::from_regularized(
        simplify_rings(rings, FillRule::NonZero),
        residual.resolution,
        residual.uncertainty_mm,
    )
}

/// Whether two source-boundary segments are one wall, which nothing between
/// them can be a width or gap of. The candidate filter and the width
/// construction share this judgement, so no limit's filter drops a residue
/// the construction measures. A ring traverses the two sides of a channel in
/// opposite directions, so segments of one ring are one wall when adjacent
/// or turned no more than a quarter turn apart: a disk touching a wall and
/// the end of a short step beside it is the step corner's. Resolution-scale
/// tangents keep a microscopic reversal from making an opposing branch.
/// Segments of distinct rings are one wall only where they touch.
fn same_wall(left: &OrientedBoundarySegment, right: &OrientedBoundarySegment) -> bool {
    if left.topology.ring != right.topology.ring {
        return [left.start, left.end]
            .iter()
            .any(|point| [right.start, right.end].contains(point));
    }
    boundary_segments_are_incident(left.topology, right.topology)
        || left.tangent.x * right.tangent.x + left.tangent.y * right.tangent.y >= 0.0
}

/// Keep-out whose removal widens every narrow void: a radius-`radius` tube
/// around the boundary medial axis inside the narrow phase. A void component
/// thinner than the axis stroke has no representable axis and is swept whole
/// instead; it sits far below the regularization scale, so even that blunt
/// cut stays local, and the keep-out always covers every component.
fn narrow_void_keep_out(
    source: &ContourSet,
    narrow_voids: &ContourSet,
    radius: f64,
) -> Result<ContourSet, GapRegularizationError> {
    let mut keep_out = vec![narrow_void_medial_axis_keep_out(
        source,
        narrow_voids,
        radius,
    )?];
    for component in narrow_voids.connected_components() {
        if component.intersection(&keep_out[0])?.is_empty() {
            keep_out.push(component.disk_dilate(radius)?);
        }
    }
    Ok(ContourSet::union_all(source.resolution, keep_out)?)
}

fn voronoi_walls(
    resolution: Resolution,
    uncertainty_mm: f64,
    rings: Vec<super::Ring>,
) -> ContourSet {
    // The diagram takes integer segments that meet only at their ends.
    // Rounding each vertex on its own can swap walls a few nanometres
    // apart, so the boundaries are resolved on the diagram's
    // grid instead, which keeps a vertex at every contact it creates.
    ContourSet::from_regularized(
        integer_shapes_on_grid(
            rings,
            FillRule::NonZero,
            1.0 / VORONOI_COORDINATES_PER_MM,
            IntOverlayOptions::keep_output_points(),
        )
        .into_iter()
        .flatten()
        .map(|ring| {
            let millimetres = |units: i64| units as f64 / VORONOI_COORDINATES_PER_MM;
            ring.into_iter()
                .map(|point| [millimetres(point.x), millimetres(point.y)])
                .collect()
        })
        .collect(),
        resolution,
        uncertainty_mm,
    )
}

fn narrow_void_medial_axis_keep_out(
    source: &ContourSet,
    narrow_voids: &ContourSet,
    radius: f64,
) -> Result<ContourSet, GapRegularizationError> {
    if narrow_voids.is_empty() {
        return Ok(ContourSet::empty(source.resolution));
    }
    let accuracy = source.budget();
    let walls = voronoi_walls(
        source.resolution,
        source.uncertainty_mm,
        source
            .reaching(narrow_voids.bbox.expand(radius))
            .into_rings(),
    );
    // Walls are numbered as every other judgement of incidence numbers
    // them, so two that meet across a sub-tolerance edge stay adjacent.
    let walls_segments = source_boundary_segments(&walls);
    let boundary = boundary_index(&walls_segments, source.uncertainty_mm);
    // A closing residual is within the disk radius of its nearest source boundary.
    let void_boundary = narrow_voids.prepare_query();
    let mut relevant = narrow_voids
        .bounded_rings()
        .flat_map(|(_, bounds)| boundary.segment_ids_meeting(bounds.expand(radius)))
        .filter(|&id| {
            let (start, end) = boundary.segments[id];
            void_boundary
                .segment_nearest_within(start, end, radius)
                .is_some()
        })
        .collect::<Vec<_>>();
    relevant.sort_unstable();
    relevant.dedup();
    let origin = walls.bbox.min;
    let (segments, boundary_segments): (Vec<_>, Vec<_>) = relevant
        .into_iter()
        .map(|id| &walls_segments[id])
        .map(|wall| {
            let start = quantize_voronoi_point(wall.start, origin)?;
            let end = quantize_voronoi_point(wall.end, origin)?;
            Ok((VoronoiLine::new(start, end), wall.topology))
        })
        .collect::<Result<Vec<_>, GapRegularizationError>>()?
        .into_iter()
        .unzip();

    let diagram = VoronoiBuilder::<i32>::default()
        .with_segments(segments.iter())
        .and_then(VoronoiBuilder::build)
        .map_err(|error| {
            GapRegularizationError(format!(
                "could not construct boundary Voronoi diagram: {error}"
            ))
        })?;
    let mut contours = Vec::new();
    for edge in diagram.edges() {
        let twin = edge.twin().map_err(gap_regularization_error)?;
        if edge.id() > twin || !edge.is_primary() {
            continue;
        }
        let left = diagram
            .cell(edge.cell().map_err(gap_regularization_error)?)
            .map_err(gap_regularization_error)?;
        let right = diagram
            .cell(
                diagram
                    .edge(twin)
                    .and_then(|edge| edge.cell())
                    .map_err(gap_regularization_error)?,
            )
            .map_err(gap_regularization_error)?;
        let wall = |source: usize| {
            boundary_segments.get(source).copied().ok_or_else(|| {
                GapRegularizationError(
                    "Voronoi cell references an unknown boundary segment".to_string(),
                )
            })
        };
        if boundary_segments_are_incident(
            wall(left.source_index().usize())?,
            wall(right.source_index().usize())?,
        ) {
            continue;
        }
        let samples = voronoi_edge_samples(
            &diagram,
            edge.id(),
            &segments,
            source,
            radius,
            VORONOI_COORDINATES_PER_MM,
            accuracy.allowance(source.uncertainty_mm)?,
        )?;
        let mut commands = Vec::with_capacity(samples.len());
        for sample in samples {
            let point = Point::new(
                sample[0] / VORONOI_COORDINATES_PER_MM + origin.x,
                sample[1] / VORONOI_COORDINATES_PER_MM + origin.y,
            );
            if commands
                .last()
                .and_then(|command: &PathCmd| command.end_point())
                .is_some_and(|previous| previous.distance_to(point) <= tol::EPSILON_MM)
            {
                continue;
            }
            commands.push(if commands.is_empty() {
                PathCmd::move_to(point)
            } else {
                PathCmd::line_to(point)
            });
        }
        if commands.len() >= 2 {
            contours.push(ContourBuf::new(commands).with_uncertainty(
                source.uncertainty_mm
                    + accuracy.allowance(source.uncertainty_mm)?
                    + std::f64::consts::SQRT_2 / VORONOI_COORDINATES_PER_MM,
            ));
        }
    }

    if contours.is_empty() {
        return Ok(ContourSet::empty(source.resolution));
    }
    // A narrow filled stroke makes the one-dimensional axis available to the
    // existing set algebra. Intersecting with a slightly eroded narrow-void
    // phase removes the finite stroke's boundary fringe and the exterior axis.
    let axis_stroke_radius = tol::REGION_MM;
    let mut arena = PathArena::default();
    let path = arena.push_path(
        Paint::Stroke(crate::geom::StrokeStyle::round(2.0 * axis_stroke_radius)),
        contours,
    );
    let medial_axis = ContourSet::from_painted_paths(
        &arena,
        std::iter::once(&arena.paths[path as usize]),
        source.resolution,
    )?;
    let interior_axis =
        medial_axis.intersection(&narrow_voids.disk_erode(2.0 * axis_stroke_radius)?)?;
    let keep_out = interior_axis.disk_dilate(radius)?;
    Ok(keep_out.intersection(&source.disk_dilate(radius)?)?)
}

fn boundary_segments_are_incident(left: BoundarySegment, right: BoundarySegment) -> bool {
    if left.ring != right.ring {
        return false;
    }
    let distance = left.index.abs_diff(right.index);
    distance.min(left.ring_len - distance) <= 1
}

fn quantize_voronoi_point(
    point: Point,
    origin: Point,
) -> Result<VoronoiPoint<i32>, GapRegularizationError> {
    fn coordinate(value: f64, origin: f64) -> Result<i32, GapRegularizationError> {
        let scaled = ((value - origin) * VORONOI_COORDINATES_PER_MM).round();
        if !scaled.is_finite() || scaled < i32::MIN as f64 || scaled > i32::MAX as f64 {
            return Err(GapRegularizationError(
                "component geometry exceeds the Voronoi coordinate range".to_string(),
            ));
        }
        Ok(scaled as i32)
    }

    Ok(VoronoiPoint::new(
        coordinate(point.x, origin.x)?,
        coordinate(point.y, origin.y)?,
    ))
}

fn gap_regularization_error(error: boostvoronoi::BvError) -> GapRegularizationError {
    GapRegularizationError(format!("invalid boundary Voronoi diagram: {error}"))
}

fn voronoi_edge_samples(
    diagram: &VoronoiDiagram,
    edge_id: VoronoiEdgeIndex,
    segments: &[VoronoiLine<i32>],
    region: &ContourSet,
    radius: f64,
    units_per_mm: f64,
    approximation_mm: f64,
) -> Result<Vec<[f64; 2]>, GapRegularizationError> {
    let edge = diagram.edge(edge_id).map_err(gap_regularization_error)?;
    let affine = SimpleAffine::default();
    let mut samples = if let (Some(start), Some(end)) = (
        edge.vertex0(),
        diagram
            .edge_get_vertex1(edge_id)
            .map_err(gap_regularization_error)?,
    ) {
        let start = diagram.vertex(start).map_err(gap_regularization_error)?;
        let end = diagram.vertex(end).map_err(gap_regularization_error)?;
        vec![
            affine.transform(start.x(), start.y()),
            affine.transform(end.x(), end.y()),
        ]
    } else {
        clip_infinite_voronoi_edge(diagram, edge_id, segments, region, radius, units_per_mm)?
    };

    if edge.is_curved() {
        let cell = edge.cell().map_err(gap_regularization_error)?;
        let twin_cell = diagram
            .edge(edge.twin().map_err(gap_regularization_error)?)
            .and_then(|edge| edge.cell())
            .map_err(gap_regularization_error)?;
        let (point_cell, segment_cell) = if diagram
            .cell(cell)
            .map_err(gap_regularization_error)?
            .contains_point()
        {
            (cell, twin_cell)
        } else {
            (twin_cell, cell)
        };
        let point = voronoi_cell_point(diagram, point_cell, segments)?;
        let segment = voronoi_cell_segment(diagram, segment_cell, segments)?;
        VoronoiVisualUtils::discretize(
            &point,
            segment,
            approximation_mm * units_per_mm,
            &affine,
            &mut samples,
        );
    }
    Ok(samples)
}

fn clip_infinite_voronoi_edge(
    diagram: &VoronoiDiagram,
    edge_id: VoronoiEdgeIndex,
    segments: &[VoronoiLine<i32>],
    region: &ContourSet,
    radius: f64,
    units_per_mm: f64,
) -> Result<Vec<[f64; 2]>, GapRegularizationError> {
    let edge = diagram.edge(edge_id).map_err(gap_regularization_error)?;
    let cell = edge.cell().map_err(gap_regularization_error)?;
    let twin_cell = diagram
        .edge(edge.twin().map_err(gap_regularization_error)?)
        .and_then(|edge| edge.cell())
        .map_err(gap_regularization_error)?;
    let left = diagram.cell(cell).map_err(gap_regularization_error)?;
    let right = diagram.cell(twin_cell).map_err(gap_regularization_error)?;
    let (origin, direction) = if left.contains_point() && right.contains_point() {
        let left = voronoi_cell_point(diagram, cell, segments)?;
        let right = voronoi_cell_point(diagram, twin_cell, segments)?;
        (
            [
                (left.x as f64 + right.x as f64) * 0.5,
                (left.y as f64 + right.y as f64) * 0.5,
            ],
            [
                left.y as f64 - right.y as f64,
                right.x as f64 - left.x as f64,
            ],
        )
    } else {
        let (point_cell, segment_cell) = if left.contains_segment() {
            (twin_cell, cell)
        } else {
            (cell, twin_cell)
        };
        let point = voronoi_cell_point(diagram, point_cell, segments)?;
        let segment = voronoi_cell_segment(diagram, segment_cell, segments)?;
        let origin = [point.x as f64, point.y as f64];
        let dx = segment.end.x - segment.start.x;
        let dy = segment.end.y - segment.start.y;
        let direction = if ([segment.start.x as f64, segment.start.y as f64] == origin)
            ^ left.contains_point()
        {
            [dy as f64, -dx as f64]
        } else {
            [-dy as f64, dx as f64]
        };
        (origin, direction)
    };
    let reach = (region.bbox.width().max(region.bbox.height()) + 4.0 * radius) * units_per_mm;
    let direction_scale = direction[0].abs().max(direction[1].abs());
    if direction_scale == 0.0 {
        return Err(GapRegularizationError(
            "infinite Voronoi edge has no direction".to_string(),
        ));
    }
    let coefficient = reach / direction_scale;
    let affine = SimpleAffine::default();
    // The edge's own vertex where it has one, else the point `reach` along it.
    let end = |vertex: Option<_>, toward: f64| -> Result<_, GapRegularizationError> {
        let vertex = vertex
            .map(|vertex| diagram.vertex(vertex))
            .transpose()
            .map_err(gap_regularization_error)?;
        Ok(vertex.map_or(
            [
                origin[0] + toward * direction[0] * coefficient,
                origin[1] + toward * direction[1] * coefficient,
            ],
            |vertex| affine.transform(vertex.x(), vertex.y()),
        ))
    };
    let start = end(edge.vertex0(), -1.0)?;
    let vertex1 = diagram
        .edge_get_vertex1(edge_id)
        .map_err(gap_regularization_error)?;
    Ok(vec![start, end(vertex1, 1.0)?])
}

fn voronoi_cell_point(
    diagram: &VoronoiDiagram,
    cell: VoronoiCellIndex,
    segments: &[VoronoiLine<i32>],
) -> Result<VoronoiPoint<i32>, GapRegularizationError> {
    let cell = diagram.cell(cell).map_err(gap_regularization_error)?;
    let segment = segments.get(cell.source_index().usize()).ok_or_else(|| {
        GapRegularizationError("Voronoi point references an unknown segment".to_string())
    })?;
    Ok(match cell.source_category() {
        SourceCategory::SegmentStart => segment.start,
        SourceCategory::Segment | SourceCategory::SegmentEnd => segment.end,
        SourceCategory::SinglePoint => {
            return Err(GapRegularizationError(
                "unexpected standalone point in component Voronoi diagram".to_string(),
            ));
        }
    })
}

fn voronoi_cell_segment<'a>(
    diagram: &VoronoiDiagram,
    cell: VoronoiCellIndex,
    segments: &'a [VoronoiLine<i32>],
) -> Result<&'a VoronoiLine<i32>, GapRegularizationError> {
    let index = diagram
        .cell(cell)
        .map_err(gap_regularization_error)?
        .source_index()
        .usize();
    segments.get(index).ok_or_else(|| {
        GapRegularizationError("Voronoi cell references an unknown segment".to_string())
    })
}

fn norm_zero(v: f64) -> f64 {
    if v == 0.0 { 0.0 } else { v }
}

fn f64_order_key(v: f64) -> u64 {
    let b = norm_zero(v).to_bits();
    if b >> 63 != 0 { !b } else { b ^ (1 << 63) }
}

fn interval_diff(a: &[(f64, f64)], b: &[(f64, f64)], out: &mut Vec<(f64, f64)>) {
    out.clear();
    let mut j = 0;
    for &(mut lo, hi) in a {
        while j < b.len() && b[j].1 <= lo {
            j += 1;
        }
        for &(b0, b1) in &b[j..] {
            if b0 >= hi {
                break;
            }
            if b0 > lo {
                out.push((lo, b0));
            }
            lo = lo.max(b1);
            if lo >= hi {
                break;
            }
        }
        if lo < hi {
            out.push((lo, hi));
        }
    }
}

fn clip_ring_to_bbox(ring: &[[f64; 2]], bb: BBox) -> Vec<[f64; 2]> {
    let mut cur: Vec<[f64; 2]> = ring.to_vec();
    let mut next: Vec<[f64; 2]> = Vec::with_capacity(cur.len());
    let clip_axis =
        |src: &[[f64; 2]], dst: &mut Vec<[f64; 2]>, axis: usize, limit: f64, keep_ge: bool| {
            dst.clear();
            let n = src.len();
            if n == 0 {
                return;
            }
            let inside = |p: [f64; 2]| {
                if keep_ge {
                    p[axis] >= limit
                } else {
                    p[axis] <= limit
                }
            };
            let mut prev = src[n - 1];
            let mut prev_in = inside(prev);
            for &pt in src {
                let pt_in = inside(pt);
                if pt_in != prev_in {
                    let t = (limit - prev[axis]) / (pt[axis] - prev[axis]);
                    let mut hit = [
                        prev[0] + t * (pt[0] - prev[0]),
                        prev[1] + t * (pt[1] - prev[1]),
                    ];
                    hit[axis] = limit;
                    dst.push(hit);
                }
                if pt_in {
                    dst.push(pt);
                }
                prev = pt;
                prev_in = pt_in;
            }
        };
    for (axis, limit, keep_ge) in [
        (0, bb.min.x, true),
        (0, bb.max.x, false),
        (1, bb.min.y, true),
        (1, bb.max.y, false),
    ] {
        clip_axis(&cur, &mut next, axis, limit, keep_ge);
        std::mem::swap(&mut cur, &mut next);
        if cur.len() < 3 {
            cur.clear();
            break;
        }
    }
    cur
}

/// Exact union of axis-aligned rectangles as non-crossing CCW outer / CW hole rings.
fn union_rectangles(rects: &[BBox]) -> Vec<Vec<[f64; 2]>> {
    use std::collections::{BTreeMap, HashMap};

    let mut events: Vec<_> = rects
        .iter()
        .filter_map(|r| {
            let (x0, x1, y0, y1) = (
                norm_zero(r.min.x),
                norm_zero(r.max.x),
                norm_zero(r.min.y),
                norm_zero(r.max.y),
            );
            (x0 < x1 && y0 < y1).then_some([(x0, true, y0, y1), (x1, false, y0, y1)])
        })
        .flatten()
        .collect();
    if events.is_empty() {
        return Vec::new();
    }
    events.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));

    let mut active: BTreeMap<(u64, u64), (f64, f64, u32)> = BTreeMap::new();
    let mut prev: Vec<(f64, f64)> = Vec::new();
    let mut curr: Vec<(f64, f64)> = Vec::new();
    let mut diff: Vec<(f64, f64)> = Vec::new();
    let (mut h_edges, mut edges) = (Vec::new(), Vec::new());
    let (mut prev_x, mut i) = (events[0].0, 0);

    while i < events.len() {
        let x = events[i].0;
        if x > prev_x {
            for &(y0, y1) in &prev {
                h_edges.push((y0, true, prev_x, x));
                h_edges.push((y1, false, prev_x, x));
            }
        }
        while i < events.len() && events[i].0 == x {
            let (_, is_start, y0, y1) = events[i];
            let key = (f64_order_key(y0), f64_order_key(y1));
            if is_start {
                active
                    .entry(key)
                    .and_modify(|e| e.2 += 1)
                    .or_insert((y0, y1, 1));
            } else if let std::collections::btree_map::Entry::Occupied(mut e) = active.entry(key) {
                if e.get().2 <= 1 {
                    e.remove();
                } else {
                    e.get_mut().2 -= 1;
                }
            }
            i += 1;
        }
        curr.clear();
        for &(y0, y1, _) in active.values() {
            if let Some(last) = curr.last_mut().filter(|l| y0 <= l.1) {
                last.1 = last.1.max(y1);
            } else {
                curr.push((y0, y1));
            }
        }
        interval_diff(&curr, &prev, &mut diff);
        edges.extend(diff.iter().map(|&(y0, y1)| ([x, y1], [x, y0], 0i8, -1i8)));
        interval_diff(&prev, &curr, &mut diff);
        edges.extend(diff.iter().map(|&(y0, y1)| ([x, y0], [x, y1], 0i8, 1i8)));
        std::mem::swap(&mut prev, &mut curr);
        prev_x = x;
    }

    h_edges.sort_unstable_by_key(|&(y, r, x0, _)| (f64_order_key(y), r, f64_order_key(x0)));
    let mut k = 0;
    while k < h_edges.len() {
        let (y, is_right, x_lo, mut x_hi) = h_edges[k];
        k += 1;
        while k < h_edges.len()
            && h_edges[k].0 == y
            && h_edges[k].1 == is_right
            && h_edges[k].2 == x_hi
        {
            x_hi = h_edges[k].3;
            k += 1;
        }
        edges.push(if is_right {
            ([x_lo, y], [x_hi, y], 1, 0)
        } else {
            ([x_hi, y], [x_lo, y], -1, 0)
        });
    }

    let pt_key = |p: [f64; 2]| [norm_zero(p[0]).to_bits(), norm_zero(p[1]).to_bits()];
    let mut out_map: HashMap<[u64; 2], [usize; 2]> = HashMap::with_capacity(edges.len());
    for (idx, &(start, ..)) in edges.iter().enumerate() {
        out_map
            .entry(pt_key(start))
            .and_modify(|s| s[1] = idx)
            .or_insert([idx, usize::MAX]);
    }
    let (mut used, mut rings) = (vec![false; edges.len()], Vec::new());
    for start_idx in 0..edges.len() {
        if used[start_idx] {
            continue;
        }
        let (mut ring, mut cur) = (Vec::new(), start_idx);
        loop {
            used[cur] = true;
            let (p0, p1, dx, dy) = edges[cur];
            ring.push(p0);
            let s = out_map[&pt_key(p1)];
            let next = if s[1] == usize::MAX || (edges[s[0]].2, edges[s[0]].3) == (-dy, dx) {
                s[0]
            } else {
                s[1]
            };
            if next == start_idx {
                break;
            }
            cur = next;
        }
        if ring.len() >= 3 {
            rings.push(ring);
        }
    }
    rings
}

#[cfg(test)]
fn regions_within_distance(left: &ContourSet, right: &ContourSet, distance: f64) -> bool {
    if !left.bbox.expand(distance).intersects(right.bbox) {
        return false;
    }
    let threshold = distance + left.tolerance().max(right.tolerance());
    left.edges().any(|(left_start, left_end)| {
        let left_bbox = BBox::spanning(left_start, left_end).expand(threshold);
        right.edges().any(|(right_start, right_end)| {
            left_bbox.intersects(BBox::spanning(right_start, right_end))
                && dist::segments(left_start, left_end, right_start, right_end).0 <= threshold
        })
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::{block, res};
    use super::*;
    #[test]
    fn ring_components_group_holes_with_the_smallest_outer_ring_around_them() {
        let region = block(0.0, 0.0, 10.0, 10.0)
            .difference(&block(2.0, 2.0, 8.0, 8.0))
            .unwrap()
            .union(&block(3.0, 3.0, 7.0, 7.0))
            .unwrap()
            .difference(&block(4.0, 4.0, 6.0, 6.0))
            .unwrap()
            .union(&block(20.0, 0.0, 30.0, 10.0))
            .unwrap();
        assert_eq!(region.rings.len(), 5);

        let (components, _) = region.ring_components();
        let component_of = |min_x: f64| {
            let ring = region
                .ring_bounds
                .iter()
                .position(|bounds| bounds.min.x == min_x)
                .unwrap();
            components[ring]
        };
        assert_eq!(component_of(0.0), component_of(2.0));
        assert_eq!(component_of(3.0), component_of(4.0));
        assert_ne!(component_of(0.0), component_of(3.0));
        assert_ne!(component_of(0.0), component_of(20.0));
        assert_ne!(component_of(3.0), component_of(20.0));
    }

    #[test]
    fn a_hole_touching_its_outer_ring_at_its_first_vertex_joins_that_component() {
        // The hole starts at its contact with the outer ring's top edge, where
        // the half-open winding rule sees no edge of the outer ring at all.
        let outer = vec![[0.0, 0.0], [20.0, 0.0], [20.0, 15.0], [0.0, 15.0]];
        let hole = vec![[5.0, 15.0], [8.0, 14.0], [8.0, 12.0]];
        let region = ContourSet::from_regularized(vec![outer, hole], res(tol::REGION_MM), 0.0);
        assert_eq!(region.ring_components(), (vec![0, 0], vec![0]));
        // The hole's walls face the outer wall they touch, which brings the
        // hole's component along.
        let facing = region
            .facing_components(0.0, 0.3, 1.0, &FacingBoundary::new(&region))
            .unwrap();
        assert!(!facing.is_empty());
    }

    #[test]
    fn a_clockwise_ring_nothing_encloses_is_its_own_component() {
        let island = vec![[0.0, 0.0], [4.0, 0.0], [4.0, 4.0], [0.0, 4.0]];
        let orphan = vec![[10.0, 0.0], [10.0, 4.0], [10.2, 4.0], [10.2, 0.0]];
        let region = ContourSet::from_regularized(vec![island, orphan], res(tol::REGION_MM), 0.0);
        let (components, outers) = region.ring_components();
        assert_eq!(outers, [0, 1]);
        assert_eq!(components, [0, 1]);
        assert!(
            region
                .facing_components(0.3, 0.3, 1.0, &FacingBoundary::new(&region))
                .is_ok()
        );
    }

    fn notch(corner: &[[f64; 2]]) -> ContourSet {
        let mut ring = vec![
            [0.0, 0.0],
            [10.0, 0.0],
            [10.0, 10.0],
            [5.4, 10.0],
            [5.4, 3.0],
        ];
        ring.extend_from_slice(corner);
        ring.extend([[4.6, 10.0], [0.0, 10.0]]);
        ContourSet::from_rings(vec![ring], FillRule::NonZero, res(tol::REGION_MM)).unwrap()
    }

    #[test]
    fn a_sub_tolerance_edge_at_a_corner_leaves_its_walls_incident() {
        // Debris a quarter of a micron long chamfers one corner at the foot
        // of the notch. The walls it separates still meet there, so their
        // bisector is a corner spoke and no part of the medial axis.
        let keep_out = |region: &ContourSet| {
            let narrow_voids = region.disk_gap_violations(0.5).unwrap();
            narrow_void_medial_axis_keep_out(region, &narrow_voids, 0.525).unwrap()
        };
        let clean = keep_out(&notch(&[[4.6, 3.0]]));
        let chamfered = keep_out(&notch(&[[4.6002, 3.0], [4.6, 3.0002]]));
        assert!(clean.area() > 1.0);
        assert!(
            (chamfered.area() - clean.area()).abs() < 1e-3,
            "{} mm² against {} mm²",
            chamfered.area(),
            clean.area()
        );
    }

    #[test]
    fn walls_that_cross_once_rounded_still_have_a_medial_axis() {
        // The upper wall clears the lower by under a nanometre at x = 6, and
        // rounding each vertex to the diagram's grid on its own would swap
        // them there.
        let lower = vec![
            [0.0, -1.0],
            [10.0, -1.0],
            [10.0, 0.0000151],
            [0.0, 0.0000049],
        ];
        let upper = vec![[2.0, 0.00002], [6.0, 0.0000114], [6.0, 1.0], [2.0, 1.0]];
        let region =
            ContourSet::from_rings(vec![lower, upper], FillRule::NonZero, res(0.0)).unwrap();
        assert_eq!(region.rings.len(), 2);
        let narrow_voids = region.disk_gap_violations(0.5).unwrap();
        assert!(narrow_void_medial_axis_keep_out(&region, &narrow_voids, 0.525).is_ok());
    }

    #[test]
    fn facing_components_keep_only_walls_within_reach_of_each_other() {
        let trace = block(0.0, 0.0, 5.0, 0.1);
        let pad = block(10.0, 0.0, 12.0, 2.0);
        let neighbour = block(12.15, 0.0, 14.0, 2.0);
        let region = trace.union(&pad).unwrap().union(&neighbour).unwrap();
        assert_eq!(region.rings.len(), 3);

        let same_bounds = |left: BBox, right: BBox| {
            left.min.distance_to(right.min) < 1e-6 && left.max.distance_to(right.max) < 1e-6
        };
        // The trace's long walls face across material; a reach past the
        // whole trace keeps all of it and none of the pads.
        let boundary = FacingBoundary::new(&region);
        let material = region.facing_components(0.2, 0.01, 1.0, &boundary).unwrap();
        assert_eq!(material.rings.len(), 1);
        assert!(same_bounds(material.bbox, trace.bbox));

        // The pads face each other across their gap, along their whole
        // aligned edges, and the trace is out of reach.
        let void = region.facing_components(0.0, 0.2, 0.5, &boundary).unwrap();
        assert_eq!(void.rings.len(), 2);
        assert!(same_bounds(void.bbox, pad.bbox.union(neighbour.bbox)));

        let with_context = region.facing_components(0.0, 0.2, 10.0, &boundary).unwrap();
        assert_eq!(with_context.rings.len(), 3);

        // A notch faces across void; a plane web between holes across material.
        let notched = block(0.0, 0.0, 4.0, 4.0)
            .difference(&block(1.9, 2.0, 2.1, 4.5))
            .unwrap();
        assert_eq!(
            notched
                .facing_components(0.0, 0.3, 1.0, &FacingBoundary::new(&notched))
                .unwrap()
                .rings
                .len(),
            1
        );
        assert!(
            notched
                .facing_components(0.15, 0.15, 1.0, &FacingBoundary::new(&notched))
                .unwrap()
                .is_empty()
        );
        let webbed = block(0.0, 0.0, 8.0, 4.0)
            .difference(&block(1.0, 1.0, 1.9, 3.0))
            .unwrap()
            .difference(&block(2.1, 1.0, 3.0, 3.0))
            .unwrap()
            .difference(&block(6.0, 1.0, 7.0, 3.0))
            .unwrap();
        let boundary = FacingBoundary::new(&webbed);
        let nearby_web = webbed.facing_components(0.3, 0.0, 1.0, &boundary).unwrap();
        assert_eq!(nearby_web.rings.len(), 3);
        assert!(nearby_web.contains_point(Point::new(2.0, 2.0)));
        assert!(nearby_web.contains_point(Point::new(2.0, 3.5)));
        assert!(!nearby_web.contains_point(Point::new(6.5, 2.0)));
        assert!(!nearby_web.contains_point(Point::new(5.0, 3.5)));
        assert!(
            webbed
                .facing_components(0.0, 0.15, 1.0, &boundary)
                .unwrap()
                .is_empty()
        );
    }
}
