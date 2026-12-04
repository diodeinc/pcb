//! Sliver-free all-lines hexagonal honeycomb web construction.
//!
//! Lowers a solved perforated copper-balance field into dark-only round-capped
//! polylines: one perimeter trace along the safe-region boundary and shared
//! Voronoi cell walls chained by aperture width. Every stroke lies strictly
//! inside `usable`, every copper feature has width `>= min_copper_web_mm`,
//! grazing contacts and narrow rim void slivers are suppressed, and dangling
//! interior stubs are pruned.

use std::collections::BTreeMap;
use std::collections::hash_map::Entry;

use rayon::prelude::*;
use rustc_hash::FxHashMap;

use super::lattice::SiteTable;
use super::{DenseCopperBalanceProfile, DenseCopperLattice, DenseCopperLatticeSite, SQRT_3};
use crate::geom::path::{ContourBuf, PathCmd, stroke_to_fill};
use crate::geom::region::PreparedRegion;
use crate::geom::{
    AccuracyError, BBox, ContourSet, FillRule, GeometryAccuracy, Point, StrokeStyle,
};

/// Quantization step between consecutive honeycomb wall apertures (40 µm).
/// Keeps per-layer aperture counts small (~5–12 standard round `C` apertures)
/// while letting smooth density gradients step cleanly.
const WALL_WIDTH_STEP_MM: f64 = 0.04;

/// Extra inward erosion margin so stroked round caps stay strictly inside
/// `usable` after 1 µm Gerber coordinate rounding and curve tessellation.
const CONTAINMENT_GUARD_MM: f64 = 0.005;

/// Minimum kept clipped edge length when an edge touches the boundary.
const MIN_CLIPPED_SEGMENT_MM: f64 = 0.08;

/// Grid resolution for topological vertex keys during pruning and chaining.
const VERTEX_KEY_MM: f64 = 0.001;

/// Maximum rim void-sliver pruning iterations per calibration pass.
const MAX_SLIVER_PASSES: usize = 6;

/// Clearance guard for grazing stroke contacts.
const STROKE_ACCURACY: GeometryAccuracy = GeometryAccuracy::micrometres(15);

/// Resolve contacts at the vertex-key scale before classifying a pocket.
/// The area solver's coarser chords can leave a closed cap-to-rim joint open.
fn rim_resolution(res: crate::geom::Resolution) -> crate::geom::Resolution {
    res.with_accuracy(res.accuracy.min(GeometryAccuracy::micrometres(1)))
}

type VertexKey = (i64, i64);

/// Side of the square tiles the stroked rim is united in.
const RIM_TILE_MM: f64 = 12.0;

/// How far the local stroke union extends beyond the tile before a hole
/// has to be grown in a larger window.
const RIM_TILE_MARGIN_MM: f64 = 2.0;

/// Clearance past the sliver inradius that proves a void is no sliver
/// without eroding it, well beyond the error of the erosion itself.
const SLIVER_PROOF_MARGIN_MM: f64 = 0.05;

/// One continuous round-capped polyline of the copper-balancing honeycomb web.
#[derive(Debug, Clone, PartialEq)]
pub struct HoneycombPolyline {
    pub width_mm: f64,
    pub points: Vec<Point>,
}

#[derive(Debug, Clone)]
pub(super) struct BuiltHoneycombWeb {
    pub(super) polylines: Vec<HoneycombPolyline>,
    pub(super) area_mm2: f64,
}

#[derive(Debug, Clone, Copy)]
struct ClippedEdge {
    start: Point,
    end: Point,
    width_um: i64,
    start_on_boundary: bool,
    end_on_boundary: bool,
    interior_cell_edge: bool,
    sites: (DenseCopperLatticeSite, DenseCopperLatticeSite),
}

impl ClippedEdge {
    fn width_mm(self) -> f64 {
        self.width_um as f64 / 1000.0
    }

    fn midpoint(self) -> Point {
        Point::new(
            0.5 * (self.start.x + self.end.x),
            0.5 * (self.start.y + self.end.y),
        )
    }

    fn bbox(self, pad: f64) -> BBox {
        BBox::new(
            Point::new(self.start.x.min(self.end.x), self.start.y.min(self.end.y)),
            Point::new(self.start.x.max(self.end.x), self.start.y.max(self.end.y)),
        )
        .expand(pad)
    }
}

/// One tile of the stroked rim: the union of every stroke reaching its
/// window, and the void slivers owned by its core.
struct RimTile {
    core: BBox,
    window: BBox,
    /// The perimeter rim's band clipped to the window, as contours filled
    /// nonzero alongside the wall strokes.
    boundary: std::sync::Arc<Vec<ContourBuf>>,
    /// The whole band, for uniting wider windows around long voids.
    band: std::sync::Arc<Option<ContourSet>>,
    /// The wall strokes `union` was built from, as width, start and end.
    strokes: Option<Vec<(i64, Point, Point)>>,
    union: Option<ContourSet>,
    /// Slivers whole inside the window, which only its strokes decide.
    local_slivers: usize,
    /// A point and the extent of each thin open part reaching the window's
    /// edge: its void depends on strokes beyond the window, so it grows
    /// again on every refresh.
    seeds: Vec<(Point, BBox)>,
    slivers: Vec<Vec<[f64; 2]>>,
}

impl RimTile {
    /// Unite the tile again if the rim walls reaching it changed.
    fn refresh(
        &mut self,
        rim_edges: &[ClippedEdge],
        rim: &RimLine,
        usable: &ContourSet,
        pitch: f64,
        min_void_inradius: f64,
        resolution: crate::geom::Resolution,
    ) -> Result<(), AccuracyError> {
        let strokes = rim_edges
            .iter()
            .filter(|edge| edge.bbox(0.5 * edge.width_mm()).intersects(self.window))
            .map(|edge| (edge.width_um, edge.start, edge.end))
            .collect::<Vec<_>>();
        let judge = Judge {
            core: self.core,
            usable,
            rim,
            rim_edges,
            pitch,
            min_void_inradius,
            resolution,
        };
        if self.strokes.as_ref() == Some(&strokes) {
            self.slivers.truncate(self.local_slivers);
            return self.judge_seeds(rim_edges, &judge);
        }
        let mut by_width: BTreeMap<i64, Vec<(Point, Point)>> = BTreeMap::new();
        for &(width_um, start, end) in &strokes {
            by_width.entry(width_um).or_default().push((start, end));
        }
        let mut outlines = self.boundary.as_ref().clone();
        for (width_um, segments) in by_width {
            let contours = chain_segments(&segments)
                .iter()
                .filter_map(|chain| polyline_contour(chain))
                .collect::<Vec<_>>();
            outlines.extend(stroke_outlines(&contours, width_um as f64 / 1000.0)?);
        }
        self.strokes = Some(strokes);
        self.slivers.clear();
        self.seeds.clear();
        self.local_slivers = 0;
        self.union = None;
        if outlines.is_empty() {
            return Ok(());
        }
        // Stroke outlines all wind counter-clockwise and the band's holes
        // against its outer rings, so filling nonzero unites them in one pass.
        let union = ContourSet::from_contours(
            &outlines,
            FillRule::NonZero,
            rim_resolution(resolution).strict(),
        )?;
        // Holes inside the window are whole there.
        for ring in union.rings() {
            if ring_signed_area(ring) < 0.0
                && strictly_inside(ring_bbox(ring), self.window)
                && judge.is_sliver(ring)?
            {
                self.slivers.push(ring.to_vec());
            }
        }
        // A void leaving the window may be closed by strokes beyond it. A
        // sliver owned by the core leaves a thin open part of the window
        // reaching both the core and the window's edge; voids holding the
        // sliver disc or the size of a full cell there are no slivers.
        let w = self.window;
        let frame = ContourSet::from_rings(
            vec![vec![
                [w.min.x, w.min.y],
                [w.max.x, w.min.y],
                [w.max.x, w.max.y],
                [w.min.x, w.max.y],
            ]],
            FillRule::NonZero,
            resolution,
        )?;
        let open = frame.difference(&union)?;
        let inner = w.expand(-1e-6);
        for piece in open.rings().filter(|ring| ring_signed_area(ring) > 0.0) {
            let piece_bbox = ring_bbox(piece);
            if strictly_inside(piece_bbox, inner)
                || !piece_bbox.intersects(self.core)
                || judge.is_large(piece, piece_bbox)
                || centroid_clearance(piece) >= min_void_inradius + SLIVER_PROOF_MARGIN_MM
            {
                continue;
            }
            let single = ContourSet::from_rings(
                vec![piece.to_vec()],
                FillRule::NonZero,
                resolution.strict(),
            )?;
            if fits_disk(&single, min_void_inradius + STROKE_ACCURACY.max_error_mm())? {
                continue;
            }
            if let Some(seed) = interior_point(piece) {
                self.seeds.push((seed, piece_bbox));
            }
        }
        self.local_slivers = self.slivers.len();
        self.judge_seeds(rim_edges, &judge)?;
        self.union = Some(union);
        Ok(())
    }

    /// Grow each seed's void and keep those that are slivers.
    fn judge_seeds(
        &mut self,
        rim_edges: &[ClippedEdge],
        judge: &Judge<'_>,
    ) -> Result<(), AccuracyError> {
        for (seed, reach) in self.seeds.clone() {
            if let Some(whole) = self.grow_hole(seed, reach, rim_edges, judge.resolution)?
                && !self.slivers.contains(&whole)
                && judge.is_sliver(&whole)?
            {
                self.slivers.push(whole);
            }
        }
        Ok(())
    }

    /// The whole hole holding `seed`, found by uniting ever wider windows
    /// around it until one holds it.
    fn grow_hole(
        &self,
        seed: Point,
        mut reach: BBox,
        rim_edges: &[ClippedEdge],
        resolution: crate::geom::Resolution,
    ) -> Result<Option<Vec<[f64; 2]>>, AccuracyError> {
        let mut window = self.window;
        let bounds = rim_edges
            .iter()
            .map(|edge| edge.bbox(0.5 * edge.width_mm()))
            .chain(self.band.iter().map(|band| band.bbox))
            .fold(BBox::empty(), BBox::union);
        loop {
            window = window.union(reach.expand(RIM_TILE_MARGIN_MM));
            let mut outlines = self
                .band
                .iter()
                .flat_map(|band| {
                    band.reaching(window)
                        .rings()
                        .filter_map(|ring| clip_ring(ring, window))
                        .map(|ring| ring_contour(&ring))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            let mut by_width: BTreeMap<i64, Vec<(Point, Point)>> = BTreeMap::new();
            for edge in rim_edges
                .iter()
                .filter(|edge| edge.bbox(0.5 * edge.width_mm()).intersects(window))
            {
                by_width
                    .entry(edge.width_um)
                    .or_default()
                    .push((edge.start, edge.end));
            }
            for (width_um, segments) in by_width {
                let contours = chain_segments(&segments)
                    .iter()
                    .filter_map(|chain| polyline_contour(chain))
                    .collect::<Vec<_>>();
                outlines.extend(stroke_outlines(&contours, width_um as f64 / 1000.0)?);
            }
            let union = ContourSet::from_contours(
                &outlines,
                FillRule::NonZero,
                rim_resolution(resolution).strict(),
            )?;
            // The innermost hole around the seed.
            let Some(hole) = union
                .rings()
                .filter(|ring| ring_signed_area(ring) < 0.0 && ring_contains(ring, seed))
                .min_by(|a, b| ring_signed_area(b).total_cmp(&ring_signed_area(a)))
            else {
                // Still open: widen by a tile, unless nothing is left to add.
                if strictly_inside(bounds, window) {
                    return Ok(None);
                }
                reach = window.expand(RIM_TILE_MM);
                continue;
            };
            reach = ring_bbox(hole);
            if strictly_inside(reach, window) || strictly_inside(bounds, window) {
                return Ok(Some(hole.to_vec()));
            }
        }
    }
}

/// The tests a whole void passes to count as a sliver of its owning tile.
struct Judge<'a> {
    core: BBox,
    usable: &'a ContourSet,
    rim: &'a RimLine,
    rim_edges: &'a [ClippedEdge],
    pitch: f64,
    min_void_inradius: f64,
    resolution: crate::geom::Resolution,
}

impl Judge<'_> {
    /// Whether a void spans more than a cell, too large to be a sliver.
    fn is_large(&self, ring: &[[f64; 2]], bbox: BBox) -> bool {
        ring_signed_area(ring).abs() > 2.5 * self.pitch * self.pitch
            && bbox.width().min(bbox.height()) > 1.5 * self.pitch
    }

    fn is_sliver(&self, ring: &[[f64; 2]]) -> Result<bool, AccuracyError> {
        let hole_bbox = ring_bbox(ring);
        // The owning tile must see part of the hole to seed it. The bounding
        // box centre can lie a whole tile away from either arm of a bent void.
        let &[x, y] = ring
            .iter()
            .min_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])))
            .unwrap();
        if !self.core.contains_point(Point::new(x, y)) || self.is_large(ring, hole_bbox) {
            return Ok(false);
        }
        // A void holding a disc well past the sliver inradius around its
        // centroid is no sliver, which saves eroding it.
        if centroid_clearance(ring) >= self.min_void_inradius + SLIVER_PROOF_MARGIN_MM {
            return Ok(false);
        }
        let mut ccw = ring.to_vec();
        ccw.reverse();
        // Significance filtering is for output features. Here even a pocket
        // smaller than the area tolerance needs a wall removed to open it.
        let void_poly =
            ContourSet::from_rings(vec![ccw], FillRule::NonZero, self.resolution.strict())?;
        if void_poly.is_empty()
            || fits_disk(
                &void_poly,
                self.min_void_inradius + STROKE_ACCURACY.max_error_mm(),
            )?
            || self.stroke_disk_fits(ring, hole_bbox)
        {
            return Ok(false);
        }
        // Skip clearance cutouts that lie outside `usable`.
        let window = hole_bbox.expand(0.01);
        let nearby = self
            .usable
            .reaching(window)
            .rings()
            .filter_map(|ring| clip_ring(ring, window))
            .collect::<Vec<_>>();
        let outside = void_poly.difference(&ContourSet::from_rings(
            nearby,
            FillRule::NonZero,
            self.resolution.strict(),
        )?)?;
        Ok(outside.is_empty() || outside.area() <= 0.25 * void_poly.area())
    }

    /// The chord guard proves a disk fits, but cannot prove it does not fit.
    /// At the floor, grow each emitted round stroke by the requested radius.
    /// A bounded gap between these capsules has a vertex where two meet;
    /// even a single surviving tangent point is a valid disk centre.
    fn stroke_disk_fits(&self, ring: &[[f64; 2]], bounds: BBox) -> bool {
        use crate::geom::tol::EPSILON_MM;
        let radius = self.min_void_inradius;
        let centers = bounds.expand(-radius + EPSILON_MM);
        if centers.min.x > centers.max.x || centers.min.y > centers.max.y {
            return false;
        }
        let mut strokes = Vec::new();
        let mut add = |a: Point, b: Point, half_w: f64| {
            let reach = radius + half_w;
            if BBox::spanning(a, b).expand(reach).intersects(centers) {
                strokes.push((a, b, reach));
            }
        };
        for edge in self.rim_edges {
            add(edge.start, edge.end, 0.5 * edge.width_mm());
        }
        let search = centers.expand(radius);
        for cell in grid_cells(search.min, search.max, 0.) {
            if let Some(segments) = self.rim.grid.get(&cell) {
                for &(a, b) in segments {
                    // Visit a rim segment once, in its first shared grid cell.
                    let first = BBox::spanning(a, b).expand(self.rim.half_w).min;
                    if cell
                        == (
                            first.x.max(search.min.x).floor() as i32,
                            first.y.max(search.min.y).floor() as i32,
                        )
                    {
                        add(a, b, self.rim.half_w);
                    }
                }
            }
        }
        let fits = |p| {
            centers.contains_point(p)
                && ring_contains(ring, p)
                && strokes
                    .iter()
                    .all(|&(a, b, r)| point_segment_distance(p, a, b) >= r - EPSILON_MM)
        };
        if fits(centers.center()) {
            return true;
        }
        // Full supporting lines and circles are enough: the clearance test
        // rejects intersections on extensions that do not give a valid disk.
        let mut lines = Vec::new();
        let mut circles = Vec::new();
        for &(a, b, r) in &strokes {
            let d = (b - a) / (b - a).length();
            let n = Point::new(-d.y, d.x);
            for origin in [a + n * r, a - n * r] {
                for &(o, dir) in &lines {
                    let det = cross(d, dir);
                    if det != 0. && fits(origin + d * (cross(o - origin, dir) / det)) {
                        return true;
                    }
                }
                lines.push((origin, d));
            }
            circles.extend([(a, r), (b, r)]);
        }
        for (i, &(c, r)) in circles.iter().enumerate() {
            for &(o, d) in &lines {
                let foot = o + d * dot(c - o, d);
                let h2 = r * r - dot(c - foot, c - foot);
                if h2 >= 0.
                    && [foot + d * h2.sqrt(), foot - d * h2.sqrt()]
                        .into_iter()
                        .any(fits)
                {
                    return true;
                }
            }
            for &(other, s) in &circles[..i] {
                let gap = other - c;
                let dist = gap.length();
                if dist == 0. || dist > r + s || dist < (r - s).abs() {
                    continue;
                }
                let d = gap / dist;
                let along = 0.5 * (dist + (r - s) * (r + s) / dist);
                let foot = c + d * along;
                let offset = Point::new(-d.y, d.x) * (r * r - along * along).max(0.).sqrt();
                if fits(foot + offset) || fits(foot - offset) {
                    return true;
                }
            }
        }
        false
    }
}

/// Offsetting a collapsed pocket can leave a numerical remnant. Accept a
/// surviving disk centre only if it has the clearance in the original pocket.
fn fits_disk(pocket: &ContourSet, radius: f64) -> Result<bool, AccuracyError> {
    let centers = pocket.disk_erode(radius)?;
    if centers.is_empty() {
        return Ok(false);
    }
    let query = pocket.prepare_query();
    Ok(centers.rings().flatten().any(|&[x, y]| {
        query
            .signed_distance(Point::new(x, y))
            .is_some_and(|d| -d.mm >= radius - crate::geom::tol::EPSILON_MM)
    }))
}

fn strictly_inside(inner: BBox, outer: BBox) -> bool {
    inner.min.x > outer.min.x
        && inner.min.y > outer.min.y
        && inner.max.x < outer.max.x
        && inner.max.y < outer.max.y
}

/// Even-odd point-in-ring test.
fn ring_contains(ring: &[[f64; 2]], p: Point) -> bool {
    let mut inside = false;
    for (i, a) in ring.iter().enumerate() {
        let b = ring[(i + 1) % ring.len()];
        if (a[1] > p.y) != (b[1] > p.y) && p.x < a[0] + (p.y - a[1]) / (b[1] - a[1]) * (b[0] - a[0])
        {
            inside = !inside;
        }
    }
    inside
}

/// A point just inside a counter-clockwise ring, off its longest edge.
fn interior_point(ring: &[[f64; 2]]) -> Option<Point> {
    let n = ring.len();
    let mut edges = (0..n).collect::<Vec<_>>();
    let length = |i: usize| {
        let (a, b) = (ring[i], ring[(i + 1) % n]);
        (b[0] - a[0]).hypot(b[1] - a[1])
    };
    edges.sort_by(|&i, &j| length(j).total_cmp(&length(i)));
    edges.into_iter().take(8).find_map(|i| {
        let (a, b) = (ring[i], ring[(i + 1) % n]);
        let len = length(i);
        if len <= 0.0 {
            return None;
        }
        let nudge = 1e-4;
        let p = Point::new(
            0.5 * (a[0] + b[0]) - (b[1] - a[1]) / len * nudge,
            0.5 * (a[1] + b[1]) + (b[0] - a[0]) / len * nudge,
        );
        ring_contains(ring, p).then_some(p)
    })
}

/// The perimeter rim's band, whole and clipped to each tile's window.
type RimBand = (
    std::sync::Arc<Option<ContourSet>>,
    Vec<std::sync::Arc<Vec<ContourBuf>>>,
);

struct DraftPass {
    rim_w: f64,
    boundary_rings: Vec<Vec<Point>>,
    edges: Vec<ClippedEdge>,
    area_mm2: f64,
    area_slope_mm: f64,
}

/// Cached inward signed distance into `usable` (positive inside, negative outside).
struct DepthField<'a> {
    region: &'a PreparedRegion,
    cache: FxHashMap<VertexKey, f64>,
}

impl<'a> DepthField<'a> {
    fn new(region: &'a PreparedRegion) -> Self {
        Self {
            region,
            cache: FxHashMap::default(),
        }
    }

    /// Measure every point not yet cached, side by side.
    fn prefill(&mut self, points: impl IntoIterator<Item = Point>) {
        let mut missing = Vec::new();
        let mut seen = rustc_hash::FxHashSet::default();
        for point in points {
            let key = vertex_key(point);
            if !self.cache.contains_key(&key) && seen.insert(key) {
                missing.push((key, point));
            }
        }
        let region = self.region;
        let depths = missing
            .par_iter()
            .map(|(_, point)| {
                region
                    .signed_distance(*point)
                    .map_or(f64::NEG_INFINITY, |d| -d.mm)
            })
            .collect::<Vec<_>>();
        self.cache
            .extend(missing.into_iter().map(|(key, _)| key).zip(depths));
    }

    /// The depth of a point `prefill` measured.
    fn cached(&self, p: Point) -> f64 {
        self.cache[&vertex_key(p)]
    }

    fn depth(&mut self, p: Point) -> f64 {
        *self.cache.entry(vertex_key(p)).or_insert_with(|| {
            self.region
                .signed_distance(p)
                .map_or(f64::NEG_INFINITY, |d| -d.mm)
        })
    }
}

struct WebBuilder<'a> {
    usable: &'a ContourSet,
    depths: DepthField<'a>,
    rim_cache: FxHashMap<i64, Option<Vec<Vec<Point>>>>,
    /// Per rim width: whether it pinches a channel.
    pinch_cache: FxHashMap<u64, bool>,
    /// Per rim width: the perimeter rim's band, whole and clipped to each
    /// tile.
    boundary_cache: FxHashMap<u64, RimBand>,
    lattice: DenseCopperLattice,
    site_table: SiteTable,
    site_radii: Vec<f64>,
    fallback_radius_mm: f64,
    w_min: f64,
    w_max: f64,
    profile: DenseCopperBalanceProfile,
}

/// Build the sliver-free all-lines honeycomb web for a perforated balance
/// layer from its smooth solved squared void radii, calibrating the discrete
/// aperture ladder to match `target_area_mm2`.
pub(super) fn build_honeycomb_web(
    usable: &ContourSet,
    lattice: DenseCopperLattice,
    sites: &[DenseCopperLatticeSite],
    squared_radii: &[f64],
    fallback_radius_mm: f64,
    target_area_mm2: f64,
    profile: DenseCopperBalanceProfile,
) -> Result<BuiltHoneycombWeb, AccuracyError> {
    if usable.is_empty() {
        return Ok(BuiltHoneycombWeb {
            polylines: Vec::new(),
            area_mm2: 0.0,
        });
    }

    let mut site_table = SiteTable::spanning(sites.iter());
    for site in sites {
        site_table.admit(*site);
    }
    let site_radii: Vec<f64> = squared_radii.iter().map(|r2| r2.max(0.0).sqrt()).collect();

    let w_min = profile.min_copper_web_mm;
    let w_max = (profile.pitch_mm - SQRT_3 * profile.min_void_radius_mm).max(w_min);
    let fallback_w = (profile.pitch_mm - SQRT_3 * fallback_radius_mm).clamp(w_min, w_max);
    let mean_w = if site_radii.is_empty() {
        fallback_w
    } else {
        let mean_r = site_radii.iter().sum::<f64>() / site_radii.len() as f64;
        (profile.pitch_mm - SQRT_3 * mean_r).clamp(w_min, w_max)
    };

    let prepared_usable = usable.prepare_query();
    let mut builder = WebBuilder {
        usable,
        depths: DepthField::new(&prepared_usable),
        rim_cache: FxHashMap::default(),
        pinch_cache: FxHashMap::default(),
        boundary_cache: FxHashMap::default(),
        lattice,
        site_table,
        site_radii,
        fallback_radius_mm,
        w_min,
        w_max,
        profile,
    };

    // Build first pass at zero width shift, then run up to 3 Newton/secant
    // calibration steps on a uniform additive width shift `delta_w` so the
    // discrete all-lines web matches `target_area_mm2`.
    let tolerance_mm2 = (usable.area() * 1.5e-3).max(1e-4);
    let mut best = builder.build_pass(mean_w, 0.0)?;
    let mut prev_delta = 0.0_f64;
    let mut prev_area = best.area_mm2;
    let mut prior_delta = 0.0_f64;
    let mut prior_area = best.area_mm2;
    let max_shift = (w_max - w_min).max(0.0);

    for iter in 0..3 {
        let area_error = target_area_mm2 - prev_area;
        if area_error.abs() <= tolerance_mm2 {
            break;
        }
        let next_delta = if iter == 0 {
            let slope = best
                .area_slope_mm
                .max(sites.len().max(1) as f64 * SQRT_3 * (profile.pitch_mm - mean_w).max(0.1));
            (prev_delta + area_error / slope).clamp(-max_shift, max_shift)
        } else {
            let d_area = prev_area - prior_area;
            let d_w = prev_delta - prior_delta;
            if d_area.abs() > 1e-6 && d_w.abs() > 1e-6 {
                (prev_delta + area_error / (d_area / d_w).max(1e-3)).clamp(-max_shift, max_shift)
            } else {
                break;
            }
        };
        if (next_delta - prev_delta).abs() < 0.001 {
            break;
        }
        let candidate = builder.build_pass(mean_w, next_delta)?;
        let cand_area = candidate.area_mm2;
        if (target_area_mm2 - cand_area).abs() < (target_area_mm2 - best.area_mm2).abs() {
            best = candidate;
        }
        prior_delta = prev_delta;
        prior_area = prev_area;
        prev_delta = next_delta;
        prev_area = cand_area;
    }

    Ok(BuiltHoneycombWeb {
        polylines: assemble_polylines(&best.edges, best.rim_w, &best.boundary_rings),
        area_mm2: best.area_mm2,
    })
}

impl<'a> WebBuilder<'a> {
    fn build_pass(&mut self, mean_w: f64, delta_w: f64) -> Result<DraftPass, AccuracyError> {
        let anchor_w = (mean_w + delta_w).clamp(self.w_min, self.w_max);
        let (rim_w, boundary_rings) = self.resolve_perimeter_rim(anchor_w)?;
        let ladder = build_width_ladder(anchor_w, self.w_min, self.w_max, rim_w);

        let pitch = self.lattice.pitch_mm;
        let cell_radius = pitch / SQRT_3;
        let vertices = hex_offsets(cell_radius);

        // Enumerate canonical Voronoi edges once (3 outgoing edges per lattice site)
        // and clip each against `{p : depth(p) >= w/2 + CONTAINMENT_GUARD_MM}`.
        let search_bbox = self.usable.bbox.expand(cell_radius);
        let mut walls = Vec::new();
        for site in self
            .lattice
            .sites_covering(self.usable.bbox.expand(cell_radius + pitch))
        {
            let center = self.lattice.center(site);
            let cell_box = BBox::new(
                Point::new(center.x - cell_radius, center.y - cell_radius),
                Point::new(center.x + cell_radius, center.y + cell_radius),
            );
            if !search_bbox.intersects(cell_box) {
                continue;
            }
            let r0 = self.site_radius(site);
            for (nbr, vi, vj) in outgoing_hex_neighbors(site) {
                let r_avg = match (r0, self.site_radius(nbr)) {
                    (Some(a), Some(b)) => 0.5 * (a + b),
                    (Some(a), None) | (None, Some(a)) => a,
                    (None, None) => self
                        .neighbor_radius(site)
                        .unwrap_or(self.fallback_radius_mm),
                };
                let w_um = quantize_width_um(
                    (pitch - SQRT_3 * r_avg + delta_w).clamp(self.w_min, self.w_max),
                    &ladder,
                );
                walls.push((
                    center + vertices[vi],
                    center + vertices[vj],
                    w_um,
                    (site, nbr),
                ));
            }
        }
        // Wall ends are shared between passes and neighbours: measure each
        // once, then clip the walls side by side.
        self.depths
            .prefill(walls.iter().flat_map(|&(p0, p1, ..)| [p0, p1]));
        let depths = &self.depths;
        let mut edges = walls
            .par_iter()
            .flat_map_iter(|&(p0, p1, w_um, sites)| {
                clip_wall(depths, p0, p1, w_um, sites, cell_radius)
            })
            .collect::<Vec<_>>();

        prune_dangling_stubs(&mut edges);
        let area_mm2 = self.prune_and_measure_area(&boundary_rings, rim_w, &mut edges)?;
        let area_slope_mm = edges
            .iter()
            .map(|e| e.start.distance_to(e.end) * (1.0 - e.width_mm() / pitch).max(0.15))
            .sum();

        Ok(DraftPass {
            rim_w,
            boundary_rings,
            edges,
            area_mm2,
            area_slope_mm,
        })
    }

    fn resolve_perimeter_rim(
        &mut self,
        anchor_w: f64,
    ) -> Result<(f64, Vec<Vec<Point>>), AccuracyError> {
        let floor_w = self.profile.boundary_web_mm;
        let min_void = self.profile.minimum_partial_void_inradius_mm();
        // Safe rim width for even the narrowest certified strip (~1.0 mm from
        // the 0.5 mm opening radius), keeping a `> 2 * min_void` channel.
        let safe_rail_w = (0.5 - min_void - 0.03).max(floor_w).min(self.w_max);
        let desired_w = ((0.5 * anchor_w).clamp(floor_w, self.w_max) * 100.0).round() / 100.0;

        // Try `desired_w`, then `safe_rail_w` (if narrower), then `floor_w`,
        // skipping widths that collapse `usable` or pinch an interior channel
        // narrower than `2 * min_void`.
        let mut candidates = [desired_w, safe_rail_w.min(desired_w), floor_w];
        candidates.sort_by(|a, b| b.total_cmp(a));
        let mut last_um = None;
        for w in candidates {
            let w_um = (w * 1000.0).round() as i64;
            if last_um == Some(w_um) {
                continue;
            }
            last_um = Some(w_um);
            // The inset and the pinch test erode independently: run them
            // side by side when neither is cached.
            if !self.rim_cache.contains_key(&w_um) && !self.pinch_cache.contains_key(&w.to_bits()) {
                let usable = self.usable;
                let (rings, pinches) = rayon::join(
                    || inset_rings(usable, w_um),
                    || pinches_narrow_channel(usable, w, min_void),
                );
                self.rim_cache.insert(w_um, rings?);
                self.pinch_cache.insert(w.to_bits(), pinches?);
            }
            let Some(rings) = self.rim_rings(w_um)? else {
                continue;
            };
            if w > floor_w && self.rim_pinches_narrow_channel(w, min_void)? {
                continue;
            }
            return Ok((w, rings));
        }
        Ok((floor_w, Vec::new()))
    }

    fn rim_pinches_narrow_channel(
        &mut self,
        rim_w: f64,
        min_void_inradius: f64,
    ) -> Result<bool, AccuracyError> {
        if let Some(&pinches) = self.pinch_cache.get(&rim_w.to_bits()) {
            return Ok(pinches);
        }
        let pinches = pinches_narrow_channel(self.usable, rim_w, min_void_inradius)?;
        self.pinch_cache.insert(rim_w.to_bits(), pinches);
        Ok(pinches)
    }

    fn rim_rings(&mut self, width_um: i64) -> Result<Option<Vec<Vec<Point>>>, AccuracyError> {
        if let Entry::Vacant(slot) = self.rim_cache.entry(width_um) {
            slot.insert(inset_rings(self.usable, width_um)?);
        }
        Ok(self.rim_cache[&width_um].clone())
    }

    fn site_radius(&self, site: DenseCopperLatticeSite) -> Option<f64> {
        self.site_table
            .sample(site)
            .and_then(|idx| self.site_radii.get(idx).copied())
    }

    fn neighbor_radius(&self, site: DenseCopperLatticeSite) -> Option<f64> {
        let mut sum = 0.0;
        let mut count = 0usize;
        for nbr in hex_neighbors(site) {
            if let Some(r) = self.site_radius(nbr) {
                sum += r;
                count += 1;
            }
        }
        (count > 0).then(|| sum / count as f64)
    }

    /// Iteratively prune grazing contacts and rim void slivers, then measure
    /// copper area: in closed form for walled cells clear of the rim (see
    /// [`cell_copper_mm2`]) and by the stroked rim's union for the rest.
    ///
    /// The rim is united tile by tile: a tile's window holds every stroke
    /// that reaches it, so inside the window the local union is the global
    /// one. Each tile measures the area of its core and judges the void
    /// slivers owned there, and a sliver pass re-unites only the tiles
    /// whose strokes it changed.
    fn prune_and_measure_area(
        &mut self,
        boundary_rings: &[Vec<Point>],
        rim_w: f64,
        edges: &mut Vec<ClippedEdge>,
    ) -> Result<f64, AccuracyError> {
        let resolution = self.usable.resolution;
        let mut tiles = self.rim_tiles(boundary_rings, rim_w)?;

        let cell_radius = self.lattice.pitch_mm / SQRT_3;
        let min_copper = self.profile.min_copper_web_mm;
        // Deeper than a wall can reach the rim or a clipped wall.
        let deep_reach = rim_w
            + 1.5 * self.w_max
            + STROKE_ACCURACY.max_error_mm()
            + CONTAINMENT_GUARD_MM
            + 0.5 * cell_radius;
        let deep_cell_margin = rim_w + cell_radius + 0.05;
        let rim_line = RimLine::new(boundary_rings, rim_w);

        for pass in 0..MAX_SLIVER_PASSES {
            let depths = &self.depths.cache;
            drop_pinching_walls(edges, boundary_rings, rim_w, min_copper, |p| {
                depths.get(&vertex_key(p)).is_some_and(|&d| d > deep_reach)
            });
            let (deep_cells, deep_area_mm2) = self.classify_deep_cells(edges, deep_cell_margin);
            let rim_indices = (0..edges.len())
                .filter(|&idx| {
                    let sites = edges[idx].sites;
                    !(deep_cells.contains_key(&sites.0) && deep_cells.contains_key(&sites.1))
                })
                .collect::<Vec<_>>();
            let mut rim_edges = rim_indices
                .iter()
                .map(|&idx| edges[idx])
                .collect::<Vec<_>>();
            // A deep/deep wall has no exposed side, but its cap can project
            // beyond the other two walls at a corner into the measured rim.
            let mut rim_width = FxHashMap::default();
            for edge in &rim_edges {
                for p in [edge.start, edge.end] {
                    let w = rim_width.entry(vertex_key(p)).or_insert(0);
                    *w = (*w).max(edge.width_um);
                }
            }
            let mut cap_mask = rustc_hash::FxHashSet::default();
            for &edge in edges.iter() {
                if deep_cells.contains_key(&edge.sites.0)
                    && deep_cells.contains_key(&edge.sites.1)
                    && [edge.start, edge.end].iter().any(|&p| {
                        rim_width
                            .get(&vertex_key(p))
                            .is_some_and(|&w| w < edge.width_um)
                    })
                {
                    rim_edges.push(edge);
                    // The far cap may touch a deep cell behind the border.
                    cap_mask.extend(hex_neighbors(edge.sites.0));
                }
            }
            if rim_edges.is_empty() && tiles.iter().all(|tile| tile.boundary.is_empty()) {
                return Ok(deep_area_mm2);
            }
            let usable = self.usable;
            let min_void_inradius = self.profile.minimum_partial_void_inradius_mm();
            let pitch = self.lattice.pitch_mm;
            tiles
                .par_iter_mut()
                .map(|tile| {
                    tile.refresh(
                        &rim_edges,
                        &rim_line,
                        usable,
                        pitch,
                        min_void_inradius,
                        resolution,
                    )
                })
                .collect::<Vec<_>>()
                .into_iter()
                .collect::<Result<(), _>>()?;

            if pass + 1 < MAX_SLIVER_PASSES
                && !rim_edges.is_empty()
                && let Some(drop_flags) = self.find_sliver_edges_to_drop(
                    &tiles,
                    &self.rim_wedges(&rim_indices, edges, &rim_line),
                    &rim_indices,
                    edges,
                )
            {
                let mut idx = 0usize;
                edges.retain(|_| {
                    let keep = !drop_flags[idx];
                    idx += 1;
                    keep
                });
                prune_dangling_stubs(edges);
                continue;
            }

            let rim_area_mm2 = self.measure_rim_area(&tiles, &deep_cells, &cap_mask)?;
            return Ok(deep_area_mm2 + rim_area_mm2);
        }

        unreachable!("loop returns on final pass")
    }

    /// The tiles the rim is united in, each with the perimeter rim of
    /// `rim_w` where it reaches the tile's window.
    fn rim_tiles(
        &mut self,
        boundary_rings: &[Vec<Point>],
        rim_w: f64,
    ) -> Result<Vec<RimTile>, AccuracyError> {
        let bounds = self.usable.bbox;
        let count = |span: f64| ((span / RIM_TILE_MM).ceil() as usize).max(1);
        let (columns, rows) = (count(bounds.width()), count(bounds.height()));
        let edge = |index: usize, count: usize, min: f64, max: f64| {
            if index == count {
                max
            } else {
                min + index as f64 * RIM_TILE_MM
            }
        };
        let cores = (0..rows)
            .flat_map(|row| (0..columns).map(move |column| (row, column)))
            .map(|(row, column)| {
                BBox::new(
                    Point::new(
                        edge(column, columns, bounds.min.x, bounds.max.x),
                        edge(row, rows, bounds.min.y, bounds.max.y),
                    ),
                    Point::new(
                        edge(column + 1, columns, bounds.min.x, bounds.max.x),
                        edge(row + 1, rows, bounds.min.y, bounds.max.y),
                    ),
                )
            })
            .collect::<Vec<_>>();
        let key = rim_w.to_bits();
        if !self.boundary_cache.contains_key(&key) {
            let band = if boundary_rings.is_empty() {
                None
            } else {
                self.rim_band(boundary_rings, rim_w)?
            };
            let boundaries = cores
                .par_iter()
                .map(|core| {
                    let window = core.expand(RIM_TILE_MARGIN_MM);
                    std::sync::Arc::new(
                        band.iter()
                            .flat_map(|band| band.rings())
                            .filter_map(|ring| clip_ring(ring, window))
                            .map(|ring| ring_contour(&ring))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>();
            self.boundary_cache
                .insert(key, (std::sync::Arc::new(band), boundaries));
        }
        let (band, boundaries) = &self.boundary_cache[&key];
        Ok(cores
            .into_iter()
            .zip(boundaries)
            .map(|(core, boundary)| RimTile {
                core,
                window: core.expand(RIM_TILE_MARGIN_MM),
                boundary: boundary.clone(),
                band: band.clone(),
                strokes: None,
                union: None,
                local_slivers: 0,
                seeds: Vec::new(),
                slivers: Vec::new(),
            })
            .collect())
    }

    /// The perimeter rim stroked at `rim_w` along `boundary_rings`, exactly
    /// as the web emits it.
    fn rim_band(
        &self,
        boundary_rings: &[Vec<Point>],
        rim_w: f64,
    ) -> Result<Option<ContourSet>, AccuracyError> {
        let contours = boundary_rings
            .iter()
            .filter_map(|ring| polyline_contour(ring))
            .collect::<Vec<_>>();
        let outlines = stroke_outlines(&contours, rim_w)?;
        if outlines.is_empty() {
            return Ok(None);
        }
        Ok(Some(ContourSet::from_filled_contours(
            &outlines,
            rim_resolution(self.usable.resolution),
        )?))
    }

    fn classify_deep_cells(
        &mut self,
        edges: &[ClippedEdge],
        deep_cell_margin: f64,
    ) -> (FxHashMap<DenseCopperLatticeSite, f64>, f64) {
        let pitch = self.lattice.pitch_mm;
        let mut site_walls: FxHashMap<DenseCopperLatticeSite, Vec<ClippedEdge>> =
            FxHashMap::default();
        // The round cap every wall ending at a corner leaves there: the
        // widest of them.
        let mut corner_radius: FxHashMap<VertexKey, f64> = FxHashMap::default();
        for edge in edges {
            for point in [edge.start, edge.end] {
                let radius = corner_radius.entry(vertex_key(point)).or_insert(0.0);
                *radius = radius.max(0.5 * edge.width_mm());
            }
            if edge.interior_cell_edge {
                site_walls.entry(edge.sites.0).or_default().push(*edge);
                site_walls.entry(edge.sites.1).or_default().push(*edge);
            }
        }
        // Sums and ring order must not follow the map's iteration order,
        // which differs between targets.
        let mut site_walls = site_walls.into_iter().collect::<Vec<_>>();
        site_walls.sort_unstable_by_key(|(site, _)| (site.column, site.row));
        let mut deep_cells = FxHashMap::default();
        let mut deep_area_mm2 = 0.0;
        for (site, walls) in &site_walls {
            let center = self.lattice.center(*site);
            if walls.len() == 6
                && self.depths.depth(center) >= deep_cell_margin
                && let Some(cell_cu) = cell_copper_mm2(center, walls, &corner_radius, pitch)
            {
                deep_cells.insert(*site, cell_cu);
                deep_area_mm2 += cell_cu;
            }
        }
        (deep_cells, deep_area_mm2)
    }

    /// One rim edge to drop per void sliver: the closest boundary-side edge
    /// touching it, breaking ties by shortest then narrowest wall. Slivers
    /// are taken tile by tile, in ring order, so the depth cache fills the
    /// same way however the tiles were united.
    fn find_sliver_edges_to_drop(
        &mut self,
        tiles: &[RimTile],
        wedges: &[Vec<[f64; 2]>],
        rim_indices: &[usize],
        edges: &[ClippedEdge],
    ) -> Option<Vec<bool>> {
        let cell_sz = self.lattice.pitch_mm.max(0.5);
        let cell = |v: f64| (v / cell_sz).floor() as i32;
        let mut rim_grid: FxHashMap<(i32, i32), Vec<usize>> = FxHashMap::default();
        for &idx in rim_indices {
            let eb = edges[idx].bbox(0.5 * edges[idx].width_mm() + 0.04);
            for gx in cell(eb.min.x)..=cell(eb.max.x) {
                for gy in cell(eb.min.y)..=cell(eb.max.y) {
                    rim_grid.entry((gx, gy)).or_default().push(idx);
                }
            }
        }

        let mut drop_flags = vec![false; edges.len()];
        let mut dropped_any = false;
        for ring in tiles.iter().flat_map(|tile| &tile.slivers).chain(wedges) {
            let hole_bbox = ring_bbox(ring);
            let mut best: Option<(usize, (u8, i64, i64, i64))> = None;
            for gx in cell(hole_bbox.min.x)..=cell(hole_bbox.max.x) {
                for gy in cell(hole_bbox.min.y)..=cell(hole_bbox.max.y) {
                    let Some(bucket) = rim_grid.get(&(gx, gy)) else {
                        continue;
                    };
                    for &idx in bucket {
                        let edge = edges[idx];
                        let pad = 0.5 * edge.width_mm() + 0.04;
                        if !edge.bbox(pad).intersects(hole_bbox)
                            || !ring.iter().any(|&[x, y]| {
                                point_segment_distance(Point::new(x, y), edge.start, edge.end)
                                    <= pad
                            })
                        {
                            continue;
                        }
                        let tier = match (edge.start_on_boundary, edge.end_on_boundary) {
                            (true, true) => 0,
                            (true, false) | (false, true) => 1,
                            (false, false) => 2,
                        };
                        let score = (
                            tier,
                            (self.depths.depth(edge.midpoint()) * 1000.0).round() as i64,
                            (edge.start.distance_to(edge.end) * 1000.0).round() as i64,
                            edge.width_um,
                        );
                        if best.is_none_or(|(_, s)| score < s) {
                            best = Some((idx, score));
                        }
                    }
                }
            }
            if let Some((idx, _)) = best {
                drop_flags[idx] = true;
                dropped_any = true;
            }
        }
        dropped_any.then_some(drop_flags)
    }

    /// Voids next to the rim too thin for the united rim to resolve: wedges two
    /// walls leave at a cell corner whose tip pokes past the rim's inner edge
    /// by micrometres. Each comes back as a point touching both walls.
    fn rim_wedges(
        &self,
        rim_indices: &[usize],
        edges: &[ClippedEdge],
        rim_line: &RimLine,
    ) -> Vec<Vec<[f64; 2]>> {
        // Wedges any taller show in the united rim.
        const REACH_MM: f64 = 0.02;
        let mut site_walls: FxHashMap<DenseCopperLatticeSite, Vec<ClippedEdge>> =
            FxHashMap::default();
        for &idx in rim_indices {
            let edge = edges[idx];
            site_walls.entry(edge.sites.0).or_default().push(edge);
            site_walls.entry(edge.sites.1).or_default().push(edge);
        }
        let mut site_walls = site_walls.into_iter().collect::<Vec<_>>();
        site_walls.sort_unstable_by_key(|(site, _)| (site.column, site.row));
        let mut wedges = Vec::new();
        for (site, walls) in &site_walls {
            let center = self.lattice.center(*site);
            for (i, a) in walls.iter().enumerate() {
                for (j, b) in walls.iter().enumerate().skip(i + 1) {
                    let Some((corner, a_far, b_far)) = [
                        (a.start, a.end, b.start, b.end),
                        (a.start, a.end, b.end, b.start),
                        (a.end, a.start, b.start, b.end),
                        (a.end, a.start, b.end, b.start),
                    ]
                    .into_iter()
                    .find(|&(ac, _, bc, _)| vertex_key(ac) == vertex_key(bc))
                    .map(|(ac, af, _, bf)| (ac, af, bf)) else {
                        continue;
                    };
                    // Each wall's edge facing the cell: (p - corner)·n = w/2.
                    let facing = |far: Point| {
                        let d = far - corner;
                        let n = Point::new(-d.y, d.x) / d.length();
                        if dot(n, center - corner) < 0.0 { -n } else { n }
                    };
                    let (na, nb) = (facing(a_far), facing(b_far));
                    let det = cross(na, nb);
                    if det.abs() < 1e-9 {
                        continue;
                    }
                    let (ha, hb) = (0.5 * a.width_mm(), 0.5 * b.width_mm());
                    let tip =
                        corner + Point::new(ha * nb.y - hb * na.y, hb * na.x - ha * nb.x) / det;
                    let axis = tip - corner;
                    if axis.length() <= 0.0 || rim_line.covers(tip) {
                        continue;
                    }
                    let covered = |p: Point| {
                        walls
                            .iter()
                            .enumerate()
                            // The tip is on these two wall faces by construction.
                            // Roundoff must not let either wall bury its own tip.
                            .any(|(k, w)| {
                                k != i
                                    && k != j
                                    && point_segment_distance(p, w.start, w.end)
                                        < 0.5 * w.width_mm()
                            })
                    };
                    if covered(tip) {
                        continue;
                    }
                    if rim_line.covers(tip + axis / axis.length() * REACH_MM) {
                        wedges.push(vec![[tip.x, tip.y]]);
                    }
                }
            }
        }
        wedges
    }

    /// Rim copper outside the deep cells, which are counted analytically:
    /// each tile's union over its core, less the deep cells bordering the rim.
    fn measure_rim_area(
        &self,
        tiles: &[RimTile],
        deep_cells: &FxHashMap<DenseCopperLatticeSite, f64>,
        cap_mask: &rustc_hash::FxHashSet<DenseCopperLatticeSite>,
    ) -> Result<f64, AccuracyError> {
        let hex = hex_offsets(self.lattice.pitch_mm / SQRT_3);
        let mut border = deep_cells
            .keys()
            .copied()
            .filter(|&site| {
                cap_mask.contains(&site)
                    || hex_neighbors(site)
                        .iter()
                        .any(|n| !deep_cells.contains_key(n))
            })
            .collect::<Vec<_>>();
        border.sort_unstable_by_key(|site| (site.column, site.row));
        let border_polys: Vec<Vec<[f64; 2]>> = border
            .into_iter()
            .map(|site| {
                let c = self.lattice.center(site);
                hex.iter().map(|&o| [c.x + o.x, c.y + o.y]).collect()
            })
            .collect();
        let resolution = self.usable.resolution;
        let areas = tiles
            .par_iter()
            .map(|tile| {
                let Some(union) = &tile.union else {
                    return Ok(0.0);
                };
                let core = ContourSet::rectangle(tile.core, resolution);
                let mask = border_polys
                    .iter()
                    .filter(|poly| ring_bbox(poly).intersects(tile.core))
                    .cloned()
                    .collect::<Vec<_>>();
                let clip = if mask.is_empty() {
                    core
                } else {
                    core.difference(&ContourSet::from_rings(
                        mask,
                        FillRule::NonZero,
                        resolution,
                    )?)?
                };
                Ok(union.intersection(&clip)?.area())
            })
            .collect::<Vec<Result<f64, AccuracyError>>>();
        areas.into_iter().sum()
    }
}

/// The wall `p0..p1` clipped to where its stroke of `w_um` stays inside
/// `usable` with the containment guard, in pieces long enough to keep.
fn clip_wall(
    depths: &DepthField<'_>,
    p0: Point,
    p1: Point,
    w_um: i64,
    sites: (DenseCopperLatticeSite, DenseCopperLatticeSite),
    edge_len: f64,
) -> Vec<ClippedEdge> {
    let min_depth = 0.5 * (w_um as f64 / 1000.0) + CONTAINMENT_GUARD_MM;
    let (d0, d1) = (depths.cached(p0), depths.cached(p1));
    // Signed distance is 1-Lipschitz: `(d0 + d1 + L)/2 < min_depth` proves the
    // segment lies wholly outside; `(d0 + d1 - L)/2 >= min_depth` proves it
    // lies wholly inside.
    if d0 < min_depth && d1 < min_depth && d0 + d1 + edge_len < 2.0 * min_depth {
        return Vec::new();
    }
    let interior = || {
        vec![ClippedEdge {
            start: p0,
            end: p1,
            width_um: w_um,
            start_on_boundary: false,
            end_on_boundary: false,
            interior_cell_edge: true,
            sites,
        }]
    };
    if d0 >= min_depth && d1 >= min_depth && d0 + d1 - edge_len >= 2.0 * min_depth {
        return interior();
    }
    let spans = clip_segment_by_depth(depths.region, p0, p1, d0, d1, min_depth);
    if spans.len() == 1 && spans[0].0.distance_to(p0) < 1e-4 && spans[0].1.distance_to(p1) < 1e-4 {
        return interior();
    }
    spans
        .into_iter()
        .filter(|(a, b)| a.distance_to(*b) >= MIN_CLIPPED_SEGMENT_MM)
        .map(|(a, b)| ClippedEdge {
            start: a,
            end: b,
            width_um: w_um,
            start_on_boundary: a.distance_to(p0) >= 1e-4,
            end_on_boundary: b.distance_to(p1) >= 1e-4,
            interior_cell_edge: false,
            sites,
        })
        .collect()
}

/// The copper inside one walled hexagonal cell, in closed form: the cell
/// less its void, which is the cell inset from each wall by half that
/// wall's width, less the round caps reaching into it at its corners. `None`
/// when caps at neighbouring corners overlap inside the void, which only
/// exact measurement resolves.
fn cell_copper_mm2(
    center: Point,
    walls: &[ClippedEdge],
    corner_radius: &FxHashMap<VertexKey, f64>,
    pitch: f64,
) -> Option<f64> {
    let cell_radius = pitch / SQRT_3;
    let corners = hex_offsets(cell_radius).map(|offset| center + offset);
    let mut void = corners.to_vec();
    for wall in walls {
        let along = (wall.end - wall.start) / wall.start.distance_to(wall.end);
        let mut inward = Point::new(-along.y, along.x);
        if dot(center - wall.start, inward) < 0.0 {
            inward = -inward;
        }
        void = clip_half_plane(&void, wall.start + inward * (0.5 * wall.width_mm()), inward);
        if void.len() < 3 {
            return None;
        }
    }
    let radii = corners.map(|corner| corner_radius.get(&vertex_key(corner)).copied());
    let mut caps = 0.0;
    let mut intruding = [false; 6];
    for (index, (corner, radius)) in corners.iter().zip(radii).enumerate() {
        let radius = radius?;
        if polygon_distance(&void, *corner) < radius {
            intruding[index] = true;
            caps += disk_polygon_area(*corner, radius, &void);
        }
    }
    for index in 0..6 {
        let next = (index + 1) % 6;
        if intruding[index] && intruding[next] && radii[index]? + radii[next]? > cell_radius {
            return None;
        }
    }
    let void_area = polygon_area(&void) - caps;
    Some((SQRT_3 / 2.0) * pitch * pitch - void_area)
}

fn dot(a: Point, b: Point) -> f64 {
    a.x * b.x + a.y * b.y
}

fn cross(a: Point, b: Point) -> f64 {
    a.x * b.y - a.y * b.x
}

/// The part of convex `polygon` on the side of the line through `origin`
/// that `normal` points to.
fn clip_half_plane(polygon: &[Point], origin: Point, normal: Point) -> Vec<Point> {
    let side = |p: Point| dot(p - origin, normal);
    let mut clipped = Vec::with_capacity(polygon.len() + 1);
    for (index, &current) in polygon.iter().enumerate() {
        let previous = polygon[(index + polygon.len() - 1) % polygon.len()];
        let (sp, sc) = (side(previous), side(current));
        if (sp >= 0.0) != (sc >= 0.0) {
            clipped.push(previous + (current - previous) * (sp / (sp - sc)));
        }
        if sc >= 0.0 {
            clipped.push(current);
        }
    }
    clipped
}

fn polygon_area(polygon: &[Point]) -> f64 {
    let n = polygon.len();
    (0..n)
        .map(|i| cross(polygon[i], polygon[(i + 1) % n]))
        .sum::<f64>()
        .abs()
        / 2.0
}

/// Distance from `point` to convex `polygon`, zero inside it.
fn polygon_distance(polygon: &[Point], point: Point) -> f64 {
    let n = polygon.len();
    let ccw = (0..n)
        .map(|i| cross(polygon[i], polygon[(i + 1) % n]))
        .sum::<f64>()
        > 0.0;
    let inside = (0..n).all(|i| {
        let turn = cross(polygon[(i + 1) % n] - polygon[i], point - polygon[i]);
        if ccw { turn >= 0.0 } else { turn <= 0.0 }
    });
    if inside {
        return 0.0;
    }
    (0..n)
        .map(|i| point_segment_distance(point, polygon[i], polygon[(i + 1) % n]))
        .fold(f64::INFINITY, f64::min)
}

/// Area of convex `polygon` within `radius` of `center`.
fn disk_polygon_area(center: Point, radius: f64, polygon: &[Point]) -> f64 {
    let n = polygon.len();
    (0..n)
        .map(|i| disk_triangle_area(polygon[i] - center, polygon[(i + 1) % n] - center, radius))
        .sum::<f64>()
        .abs()
}

/// Signed area of the triangle `(origin, a, b)` within `radius` of the origin.
fn disk_triangle_area(a: Point, b: Point, radius: f64) -> f64 {
    let sector = |p: Point, q: Point| 0.5 * radius * radius * cross(p, q).atan2(dot(p, q));
    let r2 = radius * radius;
    if dot(a, a) <= r2 && dot(b, b) <= r2 {
        return 0.5 * cross(a, b);
    }
    let d = b - a;
    let (qa, qb, qc) = (dot(d, d), dot(a, d), dot(a, a) - r2);
    let discriminant = qb * qb - qa * qc;
    if qa <= 0.0 || discriminant <= 0.0 {
        return sector(a, b);
    }
    let root = discriminant.sqrt();
    let (t1, t2) = ((-qb - root) / qa, (-qb + root) / qa);
    if t2 <= 0.0 || t1 >= 1.0 {
        return sector(a, b);
    }
    let p1 = a + d * t1.max(0.0);
    let p2 = a + d * t2.min(1.0);
    let mut area = 0.5 * cross(p1, p2);
    if t1 > 0.0 {
        area += sector(a, p1);
    }
    if t2 < 1.0 {
        area += sector(p2, b);
    }
    area
}

/// The boundary rings a perimeter rim of `width_um` is traced along: `usable`
/// inset by half the rim and the guard. `None` when nothing is left.
/// The perimeter rim's centreline, bucketed so points under it are found
/// without a scan.
struct RimLine {
    half_w: f64,
    grid: FxHashMap<(i32, i32), Vec<(Point, Point)>>,
}

impl RimLine {
    /// Each segment is filed under every 1 mm cell its stroke reaches.
    fn new(boundary_rings: &[Vec<Point>], rim_w: f64) -> Self {
        let half_w = 0.5 * rim_w;
        let mut grid: FxHashMap<(i32, i32), Vec<(Point, Point)>> = FxHashMap::default();
        for pair in boundary_rings.iter().flat_map(|r| r.windows(2)) {
            for key in grid_cells(pair[0], pair[1], half_w) {
                grid.entry(key).or_default().push((pair[0], pair[1]));
            }
        }
        Self { half_w, grid }
    }

    /// Whether `p` lies under the rim's stroke.
    fn covers(&self, p: Point) -> bool {
        self.grid
            .get(&(p.x.floor() as i32, p.y.floor() as i32))
            .is_some_and(|segments| {
                segments
                    .iter()
                    .any(|&(a, b)| point_segment_distance(p, a, b) <= self.half_w)
            })
    }
}

fn inset_rings(
    usable: &ContourSet,
    width_um: i64,
) -> Result<Option<Vec<Vec<Point>>>, AccuracyError> {
    let inset = usable.disk_erode(0.5 * (width_um as f64 / 1000.0) + CONTAINMENT_GUARD_MM)?;
    if inset.is_empty() {
        Ok(None)
    } else {
        Ok(Some(extract_boundary_rings(&inset)?))
    }
}

/// Whether a rim of `rim_w` leaves a channel of `usable` narrower than the
/// smallest partial void.
fn pinches_narrow_channel(
    usable: &ContourSet,
    rim_w: f64,
    min_void_inradius: f64,
) -> Result<bool, AccuracyError> {
    let inner = usable.disk_erode(rim_w + CONTAINMENT_GUARD_MM)?;
    // Results in component order: the first pinch wins over a later error.
    for erosion in inner
        .connected_components()
        .par_iter()
        .map(|comp| comp.disk_erode(min_void_inradius))
        .collect::<Vec<_>>()
    {
        if erosion?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn assemble_polylines(
    edges: &[ClippedEdge],
    rim_w: f64,
    boundary_rings: &[Vec<Point>],
) -> Vec<HoneycombPolyline> {
    let mut segs_by_width: BTreeMap<i64, Vec<(Point, Point)>> = BTreeMap::new();
    for edge in edges {
        segs_by_width
            .entry(edge.width_um)
            .or_default()
            .push((edge.start, edge.end));
    }
    let rim_w_um = (rim_w * 1000.0).round() as i64;
    if !boundary_rings.is_empty() {
        segs_by_width.entry(rim_w_um).or_default();
    }

    let mut polylines = Vec::new();
    for (w_um, segs) in segs_by_width {
        let width_mm = w_um as f64 / 1000.0;
        for points in chain_segments(&segs) {
            polylines.push(HoneycombPolyline { width_mm, points });
        }
        if w_um == rim_w_um {
            for ring in boundary_rings {
                if ring.len() >= 2 {
                    polylines.push(HoneycombPolyline {
                        width_mm,
                        points: ring.clone(),
                    });
                }
            }
        }
    }
    polylines
}

fn hex_offsets(cell_radius: f64) -> [Point; 6] {
    std::array::from_fn(|i| {
        let angle = i as f64 * std::f64::consts::FRAC_PI_3;
        Point::new(cell_radius * angle.cos(), cell_radius * angle.sin())
    })
}

fn hex_neighbors(site: DenseCopperLatticeSite) -> [DenseCopperLatticeSite; 6] {
    let p = site.column.rem_euclid(2);
    [
        DenseCopperLatticeSite {
            column: site.column,
            row: site.row + 1,
        },
        DenseCopperLatticeSite {
            column: site.column,
            row: site.row - 1,
        },
        DenseCopperLatticeSite {
            column: site.column + 1,
            row: site.row + p,
        },
        DenseCopperLatticeSite {
            column: site.column + 1,
            row: site.row + p - 1,
        },
        DenseCopperLatticeSite {
            column: site.column - 1,
            row: site.row + p,
        },
        DenseCopperLatticeSite {
            column: site.column - 1,
            row: site.row + p - 1,
        },
    ]
}

fn outgoing_hex_neighbors(
    site: DenseCopperLatticeSite,
) -> [(DenseCopperLatticeSite, usize, usize); 3] {
    let p = site.column.rem_euclid(2);
    [
        (
            DenseCopperLatticeSite {
                column: site.column,
                row: site.row + 1,
            },
            1,
            2,
        ),
        (
            DenseCopperLatticeSite {
                column: site.column + 1,
                row: site.row + p,
            },
            0,
            1,
        ),
        (
            DenseCopperLatticeSite {
                column: site.column + 1,
                row: site.row + p - 1,
            },
            5,
            0,
        ),
    ]
}

fn extract_boundary_rings(web_inset: &ContourSet) -> Result<Vec<Vec<Point>>, AccuracyError> {
    if web_inset.is_empty() {
        return Ok(Vec::new());
    }
    let decimated = web_inset.decimate_inward_within(0.010)?;
    let mut rings = Vec::with_capacity(decimated.ring_count());
    for ring in decimated.rings() {
        if ring.len() < 3 {
            continue;
        }
        let mut pts: Vec<Point> = ring.iter().map(|&[x, y]| Point::new(x, y)).collect();
        pts.push(pts[0]);
        rings.push(pts);
    }
    Ok(rings)
}

fn build_width_ladder(anchor_w: f64, w_min: f64, w_max: f64, boundary_web_mm: f64) -> Vec<i64> {
    let to_um = |w: f64| (w.clamp(w_min, w_max) * 1000.0).round() as i64;
    let min_um = to_um(w_min);
    let max_um = to_um(w_max);
    let anchor_um = to_um(anchor_w);
    let step_um = (WALL_WIDTH_STEP_MM * 1000.0).round() as i64;

    let mut widths = vec![min_um, max_um, anchor_um];
    if boundary_web_mm >= w_min && boundary_web_mm <= w_max {
        widths.push(to_um(boundary_web_mm));
    }
    for k in 1..=30 {
        if anchor_um + k * step_um <= max_um {
            widths.push(anchor_um + k * step_um);
        }
        if anchor_um - k * step_um >= min_um {
            widths.push(anchor_um - k * step_um);
        }
    }
    widths.sort_unstable();
    widths.dedup();
    widths
}

fn quantize_width_um(w_mm: f64, ladder: &[i64]) -> i64 {
    let target = (w_mm * 1000.0).round() as i64;
    *ladder
        .iter()
        .min_by_key(|&&cand| (cand - target).abs())
        .expect("width ladder is non-empty")
}

fn vertex_key(p: Point) -> VertexKey {
    (
        (p.x / VERTEX_KEY_MM).round() as i64,
        (p.y / VERTEX_KEY_MM).round() as i64,
    )
}

/// Clip `start..end` against `{p : depth_inside(p) >= min_depth}` using exact
/// 1-Lipschitz recursive subdivision on `PreparedRegion::signed_distance`.
fn clip_segment_by_depth(
    region: &PreparedRegion,
    start: Point,
    end: Point,
    d_start: f64,
    d_end: f64,
    min_depth: f64,
) -> Vec<(Point, Point)> {
    const LEAF_TOL_MM: f64 = 0.002;
    let delta = end - start;
    let total_len = delta.length();
    if total_len <= 1e-12 {
        return Vec::new();
    }

    struct Ctx<'a> {
        region: &'a PreparedRegion,
        start: Point,
        delta: Point,
        total_len: f64,
        min_depth: f64,
    }

    fn recurse(ctx: &Ctx<'_>, t0: f64, t1: f64, d0: f64, d1: f64, out: &mut Vec<(f64, f64)>) {
        let h = (t1 - t0) * ctx.total_len;
        if d0 < ctx.min_depth && d1 < ctx.min_depth && d0 + d1 + h < 2.0 * ctx.min_depth {
            return;
        }
        if (d0 >= ctx.min_depth && d1 >= ctx.min_depth)
            && (d0 + d1 - h >= 2.0 * ctx.min_depth || h <= LEAF_TOL_MM)
        {
            if let Some(last) = out.last_mut()
                && (last.1 - t0).abs() <= 1e-9
            {
                last.1 = t1;
            } else {
                out.push((t0, t1));
            }
            return;
        }
        if h <= LEAF_TOL_MM {
            return;
        }
        let tm = 0.5 * (t0 + t1);
        let dm = ctx
            .region
            .signed_distance(ctx.start + ctx.delta * tm)
            .map_or(f64::NEG_INFINITY, |d| -d.mm);
        recurse(ctx, t0, tm, d0, dm, out);
        recurse(ctx, tm, t1, dm, d1, out);
    }

    let ctx = Ctx {
        region,
        start,
        delta,
        total_len,
        min_depth,
    };
    let mut ts = Vec::new();
    recurse(&ctx, 0.0, 1.0, d_start, d_end, &mut ts);
    ts.into_iter()
        .map(|(t0, t1)| (start + delta * t0, start + delta * t1))
        .collect()
}

/// 1 mm grid cells overlapped by segment `a..b` padded by `pad`.
fn grid_cells(a: Point, b: Point, pad: f64) -> impl Iterator<Item = (i32, i32)> {
    let span =
        move |u: f64, v: f64| (u.min(v) - pad).floor() as i32..=(u.max(v) + pad).floor() as i32;
    span(a.x, b.x).flat_map(move |gx| span(a.y, b.y).map(move |gy| (gx, gy)))
}

/// Drop walls whose capsule comes within `STROKE_ACCURACY` of a non-adjacent
/// wall or rim ring without overlapping in a neck >= `min_copper` wide, unless
/// a third stroke buries the contact. Repeats until stable (dropping a wall can
/// uncover a buried contact); walls with both ends `deep` are skipped.
fn drop_pinching_walls(
    edges: &mut Vec<ClippedEdge>,
    rim: &[Vec<Point>],
    rim_w: f64,
    min_copper: f64,
    deep: impl Fn(Point) -> bool,
) {
    let min_gap = STROKE_ACCURACY.max_error_mm();
    while !edges.is_empty() {
        let walls = edges.len();
        // Owner: wall index for walls, `walls + ring` for each rim ring.
        let mut strokes: Vec<_> = edges
            .iter()
            .enumerate()
            .map(|(i, e)| (e.start, e.end, 0.5 * e.width_mm(), i))
            .collect();
        let mut ring_starts = Vec::with_capacity(rim.len());
        for (ring, pts) in rim.iter().enumerate() {
            ring_starts.push(strokes.len());
            for w in pts.windows(2) {
                strokes.push((w[0], w[1], 0.5 * rim_w, walls + ring));
            }
        }
        let mut grid: FxHashMap<(i32, i32), Vec<usize>> = FxHashMap::default();
        for (k, &(a, b, r, _)) in strokes.iter().enumerate() {
            for key in grid_cells(a, b, r + min_gap) {
                grid.entry(key).or_default().push(k);
            }
        }
        // Covered by a stroke other than the pair, including another segment of the same ring.
        let buried = |p: Point, ka: usize, kb: usize| {
            grid.get(&(p.x.floor() as i32, p.y.floor() as i32))
                .into_iter()
                .flatten()
                .filter(|&&k| k != ka && k != kb)
                .any(|&k| {
                    let (a, b, r, _) = strokes[k];
                    point_segment_distance(p, a, b) <= r - 0.5 * min_copper
                })
        };
        let mut drop = vec![false; walls];
        for i in 0..walls {
            let (a0, a1, ra, _) = strokes[i];
            if deep(a0) && deep(a1) {
                continue;
            }
            let ends = [vertex_key(a0), vertex_key(a1)];
            // Closest approach per joint and wall part (cap or side).
            let mut closest = FxHashMap::default();
            for &k in grid_cells(a0, a1, ra + min_gap)
                .filter_map(|key| grid.get(&key))
                .flatten()
            {
                let (b0, b1, rb, owner) = strokes[k];
                if owner <= i
                    || (owner < walls && [b0, b1].iter().any(|&p| ends.contains(&vertex_key(p))))
                {
                    continue;
                }
                let (pa, pb, ta, tb) = segment_contact(a0, a1, b0, b1);
                let gap = pa.distance_to(pb) - ra - rb;
                if gap >= min_gap {
                    continue;
                }
                // Consecutive rim segments form one joint only if their
                // shared vertex also reaches the wall. Separate approaches
                // by the same ring must each meet the neck requirement.
                let mut joint = k;
                if owner >= walls {
                    let first = ring_starts[owner - walls];
                    let last = first + rim[owner - walls].len() - 2;
                    while point_segment_distance(strokes[joint].0, a0, a1) < ra + rb + min_gap {
                        joint = if joint == first { last } else { joint - 1 };
                        if joint == k {
                            joint = first;
                            break;
                        }
                    }
                }
                let left = 0.0 < ta && ta < 1.0 && cross(a1 - a0, pb - pa) > 0.0;
                let key = (joint, ta == 0.0, ta == 1.0, left);
                if closest.get(&key).is_none_or(|&(g, _, _, _)| gap < g) {
                    let contact = pa + (pb - pa) * (ra / (ra + rb));
                    let cb = (tb == 0.0 || tb == 1.0).then_some(rb);
                    closest.insert(key, (gap, contact, cb, k));
                }
            }
            for ((_, s, e, _), (gap, contact, cb, k)) in closest {
                let owner = strokes[k].3;
                if (gap < 0.0 && neck_width((s || e).then_some(ra), cb, -gap) >= min_copper)
                    || buried(contact, i, k)
                {
                    continue;
                }
                // Drop the wall clipped nearest the contact, else the shorter.
                let score = |k: usize| {
                    let e = edges[k];
                    let r = 0.5 * e.width_mm() + min_gap;
                    let clipped = (e.start_on_boundary && e.start.distance_to(contact) <= r)
                        || (e.end_on_boundary && e.end.distance_to(contact) <= r);
                    let len = (e.start.distance_to(e.end) * 1000.0).round() as i64;
                    (!clipped, len, e.width_um, k)
                };
                let victim = if owner < walls && score(owner) < score(i) {
                    owner
                } else {
                    i
                };
                drop[victim] = true;
            }
        }
        if !drop.contains(&true) {
            break;
        }
        let mut drop = drop.into_iter();
        edges.retain(|_| !drop.next().unwrap());
        prune_dangling_stubs(edges);
    }
}

fn prune_dangling_stubs(edges: &mut Vec<ClippedEdge>) {
    loop {
        let mut degree: FxHashMap<VertexKey, usize> = FxHashMap::default();
        let mut on_boundary: FxHashMap<VertexKey, bool> = FxHashMap::default();
        for edge in edges.iter() {
            let (k0, k1) = (vertex_key(edge.start), vertex_key(edge.end));
            *degree.entry(k0).or_insert(0) += 1;
            *degree.entry(k1).or_insert(0) += 1;
            *on_boundary.entry(k0).or_insert(false) |= edge.start_on_boundary;
            *on_boundary.entry(k1).or_insert(false) |= edge.end_on_boundary;
        }
        let before = edges.len();
        edges.retain(|edge| {
            let (k0, k1) = (vertex_key(edge.start), vertex_key(edge.end));
            (on_boundary[&k0] || degree[&k0] >= 2) && (on_boundary[&k1] || degree[&k1] >= 2)
        });
        if edges.len() == before {
            break;
        }
    }
}

/// Greedily chain undirected segments of one aperture width into maximal
/// continuous polylines, starting from odd-degree vertices for fewer `D02` moves.
fn chain_segments(segments: &[(Point, Point)]) -> Vec<Vec<Point>> {
    if segments.is_empty() {
        return Vec::new();
    }
    type AdjEntry = (usize, Point, Point, VertexKey);
    let mut adj: FxHashMap<VertexKey, Vec<AdjEntry>> = FxHashMap::default();
    for (idx, &(p0, p1)) in segments.iter().enumerate() {
        let (k0, k1) = (vertex_key(p0), vertex_key(p1));
        if k0 == k1 {
            continue;
        }
        adj.entry(k0).or_default().push((idx, p0, p1, k1));
        adj.entry(k1).or_default().push((idx, p1, p0, k0));
    }
    let mut nodes: Vec<VertexKey> = adj.keys().copied().collect();
    nodes.sort_unstable_by_key(|k| (adj[k].len().is_multiple_of(2), *k));

    let mut used = vec![false; segments.len()];
    let mut polylines = Vec::new();
    let walk = |adj: &FxHashMap<VertexKey, Vec<AdjEntry>>,
                used: &mut [bool],
                mut cur: VertexKey,
                out: &mut Vec<Point>| {
        while let Some((nidx, _, np1, nk)) = adj
            .get(&cur)
            .and_then(|list| list.iter().find(|e| !used[e.0]).copied())
        {
            used[nidx] = true;
            out.push(np1);
            cur = nk;
        }
    };

    for start_node in nodes {
        let edges_at_start = adj[&start_node].clone();
        for (idx, p0, p1, next_k) in edges_at_start {
            if used[idx] {
                continue;
            }
            used[idx] = true;
            let mut chain = vec![p0, p1];
            walk(&adj, &mut used, next_k, &mut chain);
            let mut back = Vec::new();
            walk(&adj, &mut used, start_node, &mut back);
            if !back.is_empty() {
                back.reverse();
                back.extend(chain);
                chain = back;
            }
            polylines.push(chain);
        }
    }
    polylines
}

fn ring_signed_area(ring: &[[f64; 2]]) -> f64 {
    if ring.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..ring.len() {
        let [x0, y0] = ring[i];
        let [x1, y1] = ring[(i + 1) % ring.len()];
        sum += x0 * y1 - x1 * y0;
    }
    0.5 * sum
}

/// How far the centroid of `ring` lies inside it: its distance to the
/// nearest edge, or zero when it is outside.
fn centroid_clearance(ring: &[[f64; 2]]) -> f64 {
    let area = ring_signed_area(ring);
    if area == 0.0 {
        return 0.0;
    }
    let (mut cx, mut cy) = (0.0, 0.0);
    for (i, &[x0, y0]) in ring.iter().enumerate() {
        let [x1, y1] = ring[(i + 1) % ring.len()];
        let cross = x0 * y1 - x1 * y0;
        cx += (x0 + x1) * cross;
        cy += (y0 + y1) * cross;
    }
    let c = Point::new(cx / (6.0 * area), cy / (6.0 * area));
    let mut inside = false;
    let mut clearance = f64::INFINITY;
    for (i, &[x0, y0]) in ring.iter().enumerate() {
        let [x1, y1] = ring[(i + 1) % ring.len()];
        if (y0 > c.y) != (y1 > c.y) && c.x < x0 + (c.y - y0) * (x1 - x0) / (y1 - y0) {
            inside = !inside;
        }
        clearance = clearance.min(point_segment_distance(
            c,
            Point::new(x0, y0),
            Point::new(x1, y1),
        ));
    }
    if inside { clearance } else { 0.0 }
}

/// `ring` clipped to `window`, keeping its orientation; `None` when nothing
/// of it is left. Where a concave ring leaves and re-enters the window the
/// pieces stay joined along the window's edge, by bridges of no area.
fn clip_ring(ring: &[[f64; 2]], window: BBox) -> Option<Vec<[f64; 2]>> {
    if ring_bbox(ring).min.x >= window.min.x
        && ring_bbox(ring).min.y >= window.min.y
        && ring_bbox(ring).max.x <= window.max.x
        && ring_bbox(ring).max.y <= window.max.y
    {
        return Some(ring.to_vec());
    }
    let mut points = ring.to_vec();
    // Each window edge as the axis it bounds, its value, and which side is in.
    for (axis, bound, keep_below) in [
        (0, window.min.x, false),
        (0, window.max.x, true),
        (1, window.min.y, false),
        (1, window.max.y, true),
    ] {
        let inside = |p: &[f64; 2]| (p[axis] <= bound) == keep_below || p[axis] == bound;
        let mut clipped = Vec::with_capacity(points.len());
        for (i, current) in points.iter().enumerate() {
            let previous = &points[(i + points.len() - 1) % points.len()];
            if inside(current) != inside(previous) {
                let t = (bound - previous[axis]) / (current[axis] - previous[axis]);
                let mut crossing = [
                    previous[0] + t * (current[0] - previous[0]),
                    previous[1] + t * (current[1] - previous[1]),
                ];
                crossing[axis] = bound;
                clipped.push(crossing);
            }
            if inside(current) {
                clipped.push(*current);
            }
        }
        points = clipped;
        if points.len() < 3 {
            return None;
        }
    }
    Some(points)
}

fn ring_bbox(ring: &[[f64; 2]]) -> BBox {
    let mut bbox = BBox::empty();
    for &[x, y] in ring {
        bbox.include_point(Point::new(x, y));
    }
    bbox
}

/// Width of the copper neck where two strokes overlap by `overlap` (`Some(r)`
/// at a round cap, `None` along a straight side), or infinite when no waist
/// forms (parallel sides, or chord past a centre).
fn neck_width(ra: Option<f64>, rb: Option<f64>, overlap: f64) -> f64 {
    let (r, x) = match (ra, rb) {
        (Some(ra), Some(rb)) => {
            let d = ra + rb - overlap;
            let x = (d * d + ra * ra - rb * rb) / (2.0 * d);
            if !(d > 0.0 && (0.0..d).contains(&x)) {
                return f64::INFINITY;
            }
            (ra, x)
        }
        (Some(r), None) | (None, Some(r)) if overlap < r => (r, r - overlap),
        _ => return f64::INFINITY,
    };
    2.0 * (r * r - x * x).max(0.0).sqrt()
}

/// Closest points of two segments and their parameters in `0..=1` (0 or 1 at
/// a round cap, interior along a straight side).
fn segment_contact(a0: Point, a1: Point, b0: Point, b1: Point) -> (Point, Point, f64, f64) {
    let (ab, cd) = (a1 - a0, b1 - b0);
    let det = cross(ab, cd);
    if det != 0.0 {
        let (ta, tb) = (cross(b0 - a0, cd) / det, cross(b0 - a0, ab) / det);
        if ta > 0.0 && ta < 1.0 && tb > 0.0 && tb < 1.0 {
            let p = a0 + ab * ta;
            return (p, p, ta, tb);
        }
    }
    let closest = |p: Point, s0: Point, s1: Point| {
        let d = s1 - s0;
        let len2 = dot(d, d);
        let t = if len2 > 0.0 {
            (dot(p - s0, d) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (s0 + d * t, t)
    };
    let on_b = |p, ta| {
        let (q, tb) = closest(p, b0, b1);
        (p, q, ta, tb)
    };
    let on_a = |p, tb| {
        let (q, ta) = closest(p, a0, a1);
        (q, p, ta, tb)
    };
    [on_b(a0, 0.0), on_b(a1, 1.0), on_a(b0, 0.0), on_a(b1, 1.0)]
        .into_iter()
        .min_by(|x, y| x.0.distance_to(x.1).total_cmp(&y.0.distance_to(y.1)))
        .unwrap()
}

fn point_segment_distance(p: Point, a: Point, b: Point) -> f64 {
    let ab = b - a;
    let len2 = ab.x * ab.x + ab.y * ab.y;
    if len2 <= 1e-18 {
        return p.distance_to(a);
    }
    let ap = p - a;
    let t = ((ap.x * ab.x + ap.y * ab.y) / len2).clamp(0.0, 1.0);
    p.distance_to(Point::new(a.x + t * ab.x, a.y + t * ab.y))
}

/// The outlines of `contours` stroked round at `width_mm`.
fn stroke_outlines(
    contours: &[ContourBuf],
    width_mm: f64,
) -> Result<Vec<ContourBuf>, AccuracyError> {
    if contours.is_empty() {
        return Ok(Vec::new());
    }
    Ok(
        stroke_to_fill(contours, StrokeStyle::round(width_mm), STROKE_ACCURACY)?
            .unwrap_or_default(),
    )
}

/// A closed ring as a contour.
fn ring_contour(ring: &[[f64; 2]]) -> ContourBuf {
    let mut cmds = Vec::with_capacity(ring.len() + 1);
    cmds.push(PathCmd::move_to(Point::new(ring[0][0], ring[0][1])));
    for &[x, y] in &ring[1..] {
        cmds.push(PathCmd::line_to(Point::new(x, y)));
    }
    cmds.push(PathCmd::close());
    ContourBuf::new(cmds)
}

fn polyline_contour(points: &[Point]) -> Option<ContourBuf> {
    let (&first, rest) = points.split_first()?;
    if rest.is_empty() {
        return None;
    }
    let mut cmds = Vec::with_capacity(points.len());
    cmds.push(PathCmd::move_to(first));
    for &point in rest {
        cmds.push(PathCmd::line_to(point));
    }
    Some(ContourBuf::new(cmds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::copper_balance::{
        DenseCopperBalanceMode, DenseCopperBalanceResult, SpatialCopperBalance,
        SpatialCopperBalanceLayerRequest, SpatialCopperBalanceRequest,
        generate_spatial_dense_copper_balance,
    };
    use crate::geom::{Resolution, shapes};

    const V1: DenseCopperBalanceProfile = DenseCopperBalanceProfile::V1;

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> ContourSet {
        let res = Resolution::default().with_accuracy(GeometryAccuracy::micrometres(50));
        ContourSet::from_rings(
            vec![vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]]],
            FillRule::NonZero,
            res,
        )
        .unwrap()
    }

    /// Solve `layers`, each `(safe region, existing copper, target density,
    /// stack weight)` with `panel` as its density domain.
    fn solve(
        profile: DenseCopperBalanceProfile,
        panel: &ContourSet,
        layers: &[(&ContourSet, &ContourSet, f64, f64)],
    ) -> SpatialCopperBalance {
        let layers = layers
            .iter()
            .map(
                |&(safe_region, existing_copper, target_density, stack_weight_mm2)| {
                    SpatialCopperBalanceLayerRequest {
                        safe_region,
                        existing_copper,
                        density_domain: panel,
                        target_density,
                        stack_weight_mm2,
                    }
                },
            )
            .collect::<Vec<_>>();
        generate_spatial_dense_copper_balance(
            profile,
            SpatialCopperBalanceRequest {
                panel_region: panel,
                lattice_origin: Point::ZERO,
                layers: &layers,
            },
        )
        .unwrap()
    }

    fn solve_single_layer(safe: &ContourSet, target: f64) -> DenseCopperBalanceResult {
        let empty = ContourSet::empty(safe.resolution);
        solve(V1, safe, &[(safe, &empty, target, 0.0)])
            .layers
            .pop()
            .unwrap()
    }

    fn stroke_web(polylines: &[HoneycombPolyline], res: Resolution) -> ContourSet {
        let fills: Vec<_> = polylines
            .iter()
            .filter_map(|poly| {
                let c = polyline_contour(&poly.points)?;
                let filled = stroke_to_fill(&[c], StrokeStyle::round(poly.width_mm), res.accuracy)
                    .unwrap()?;
                Some(ContourSet::from_filled_contours(&filled, res).unwrap())
            })
            .collect();
        ContourSet::union_all(res, fills).unwrap()
    }

    /// The bent channel enters three tiles, but its bbox centre lies in
    /// the fourth. Opening its far end must also invalidate the grown hole.
    #[test]
    fn sliver_crossing_a_tile_seam_is_found_once() {
        let usable = rect(0.0, 0.0, 24.0, 24.0);
        let site = DenseCopperLatticeSite { column: 0, row: 0 };
        // Walls 0.2 mm wide around a 0.1 mm channel.
        let wall = |start: Point, end: Point| ClippedEdge {
            start,
            end,
            width_um: 200,
            start_on_boundary: false,
            end_on_boundary: false,
            interior_cell_edge: false,
            sites: (site, site),
        };
        let corners = [
            Point::new(7.85, 7.85),
            Point::new(17.15, 7.85),
            Point::new(17.15, 8.15),
            Point::new(8.15, 8.15),
            Point::new(8.15, 17.15),
            Point::new(7.85, 17.15),
        ];
        let walls = (0..corners.len())
            .map(|i| wall(corners[i], corners[(i + 1) % corners.len()]))
            .collect::<Vec<_>>();
        let tiles = [(0., 0.), (12., 0.), (0., 12.), (12., 12.)].map(|(x, y)| {
            let core = BBox::new(Point::new(x, y), Point::new(x + 12., y + 12.));
            let mut tile = RimTile {
                core,
                window: core.expand(RIM_TILE_MARGIN_MM),
                boundary: std::sync::Arc::new(Vec::new()),
                band: std::sync::Arc::new(None),
                strokes: None,
                union: None,
                local_slivers: 0,
                seeds: Vec::new(),
                slivers: Vec::new(),
            };
            tile.refresh(
                &walls,
                &RimLine::new(&[], 0.),
                &usable,
                V1.pitch_mm,
                V1.minimum_partial_void_inradius_mm(),
                usable.resolution,
            )
            .unwrap();
            tile
        });
        let [mut left, others @ ..] = tiles;
        assert_eq!(left.slivers.len(), 1, "left tile: {:?}", left.slivers);
        assert!(others.iter().all(|tile| tile.slivers.is_empty()));
        let bbox = ring_bbox(&left.slivers[0]);
        assert!(
            bbox.min.x < 8.0 && bbox.max.x > 17.0 && bbox.max.y > 17.0,
            "{bbox:?}"
        );

        // The closing wall at x = 17.15 lies beyond the left window.
        let opened = walls
            .iter()
            .copied()
            .filter(|wall| wall.start.x != 17.15 || wall.end.x != 17.15)
            .collect::<Vec<_>>();
        assert_eq!(opened.len(), walls.len() - 1);
        left.refresh(
            &opened,
            &RimLine::new(&[], 0.),
            &usable,
            V1.pitch_mm,
            V1.minimum_partial_void_inradius_mm(),
            usable.resolution,
        )
        .unwrap();
        assert!(left.slivers.is_empty(), "stale: {:?}", left.slivers);
    }

    /// Ghiblet A7 rail fiducial regression: 1.004 mm caps overlapping by 1.3 µm
    /// (a 52 µm neck) are dropped; clear caps and necks >= min copper stay.
    #[test]
    fn drop_pinching_walls_removes_kissing_caps_only() {
        let site = DenseCopperLatticeSite { column: 0, row: 0 };
        let wall = |start, end| ClippedEdge {
            start,
            end,
            width_um: 1004,
            start_on_boundary: true,
            end_on_boundary: true,
            interior_cell_edge: false,
            sites: (site, site),
        };
        let kept = |dx: f64| {
            let mut edges = vec![
                wall(Point::new(5.45596, 75.6), Point::new(5.144648, 75.060791)),
                wall(
                    Point::new(5.734543 + dx, 74.25),
                    Point::new(6.235383 + dx, 74.25),
                ),
            ];
            drop_pinching_walls(&mut edges, &[], 0.2, V1.min_copper_web_mm, |_| false);
            edges.len()
        };
        assert_eq!(kept(0.0), 1);
        assert_eq!(kept(0.06), 2); // 35 µm gap
        assert_eq!(kept(-0.3), 2); // 0.52 mm neck

        // One rim ring touching both sides of a wall: a sound 0.35 mm joint
        // below must not hide a 0.06 mm graze above.
        let ring = |top: f64, other_top: f64| {
            let pts = [
                (-1.0, -1.5),
                (0.5, -1.5),
                (1.0, -0.5),
                (1.5, -1.5),
                (3.0, -1.5),
            ];
            let top = [
                (3.0, 1.6),
                (1.8, other_top),
                (1.5, 1.6),
                (1.0, top),
                (0.5, 1.6),
                (-1.0, 1.6),
                (-1.0, -1.5),
            ];
            pts.into_iter()
                .chain(top)
                .map(|(x, y)| Point::new(x, y))
                .collect()
        };
        let kept = |top: f64, other_top: f64| {
            let mut edges = vec![ClippedEdge {
                width_um: 800,
                ..wall(Point::new(0.0, 0.0), Point::new(2.0, 0.0))
            }];
            drop_pinching_walls(
                &mut edges,
                &[ring(top, other_top)],
                0.4,
                V1.min_copper_web_mm,
                |_| false,
            );
            edges.len()
        };
        assert_eq!(kept(0.598, 1.6), 0);
        assert_eq!(kept(0.7, 1.6), 1);
        // Two notches on the same side: only the second pinches.
        assert_eq!(kept(0.5, 0.598), 0);
        assert_eq!(kept(0.5, 0.7), 1);

        // A narrow wall crossing the rim next to a bend: the crossing segment
        // covers the bend's 1 µm cap overlap, so the wall stays.
        let mut edges = vec![ClippedEdge {
            width_um: 240,
            ..wall(Point::new(0.63, 0.0), Point::new(-0.08, 0.0))
        }];
        let bend = [
            (0.0, 2.0),
            (0.0, -0.319),
            (2.0, -0.5),
            (2.0, 2.0),
            (0.0, 2.0),
        ];
        let bend = bend.map(|(x, y)| Point::new(x, y)).to_vec();
        drop_pinching_walls(&mut edges, &[bend], 0.4, V1.min_copper_web_mm, |_| false);
        assert_eq!(edges.len(), 1);
    }

    fn test_builder<'a>(
        usable: &'a ContourSet,
        query: &'a PreparedRegion,
        origin: Point,
    ) -> WebBuilder<'a> {
        WebBuilder {
            usable,
            depths: DepthField::new(query),
            lattice: DenseCopperLattice {
                origin,
                pitch_mm: V1.pitch_mm,
            },
            profile: V1,
            rim_cache: Default::default(),
            pinch_cache: Default::default(),
            boundary_cache: Default::default(),
            site_table: SiteTable::spanning(std::iter::empty()),
            site_radii: vec![],
            fallback_radius_mm: 0.5,
            w_min: 0.2,
            w_max: 1.004,
        }
    }

    /// A straight wall closes the mouth of a shallow notch in the rim. At
    /// its apex the round rim reaches `bottom + r * sqrt(1 + slope²)`.
    #[test]
    fn prune_only_closed_notches_below_the_void_floor() {
        let usable = rect(0., 0., 5., 3.);
        let query = usable.prepare_query();
        let site = DenseCopperLatticeSite { column: 0, row: 0 };
        for (bottom, kept) in [(0.8993, 0), (0.91, 1), (0.695, 0), (0.675, 1), (0.55, 1)] {
            let rim = [
                (0., 1.),
                (1., 1.),
                (2., bottom),
                (3., 1.),
                (4., 1.),
                (4., 0.1),
                (0., 0.1),
                (0., 1.),
            ]
            .map(|(x, y)| Point::new(x, y));
            let mut edges = vec![ClippedEdge {
                start: Point::new(0.5, 1.2),
                end: Point::new(3.5, 1.2),
                width_um: 400,
                start_on_boundary: true,
                end_on_boundary: true,
                interior_cell_edge: false,
                sites: (site, site),
            }];
            test_builder(&usable, &query, Point::ZERO)
                .prune_and_measure_area(&[rim.to_vec()], 0.2, &mut edges)
                .unwrap();
            assert_eq!(edges.len(), kept, "notch bottom {bottom}");
        }
    }

    #[test]
    fn prune_pocket_between_two_round_caps_and_the_rim() {
        let usable = rect(0., 0., 4., 3.);
        let query = usable.prepare_query();
        let site = DenseCopperLatticeSite { column: 0, row: 0 };
        // A disk tangent to both caps has its centre on their bisector,
        // sqrt((R+r)²-a²) above the cap centres, where 2a is their spacing.
        for (r, kept) in [(0.099_f64, 1), (0.100, 2), (0.101, 2)] {
            let rim_y = 1. + ((0.5 + r).powi(2) - 0.48_f64.powi(2)).sqrt() + r + 0.1;
            let rim = [(0., rim_y), (4., rim_y), (4., 2.8), (0., 2.8), (0., rim_y)]
                .map(|(x, y)| Point::new(x, y));
            let mut edges = [2. - 0.48, 2. + 0.48]
                .map(|x| ClippedEdge {
                    start: Point::new(x, 0.3),
                    end: Point::new(x, 1.),
                    width_um: 1000,
                    start_on_boundary: true,
                    end_on_boundary: true,
                    interior_cell_edge: false,
                    sites: (site, site),
                })
                .to_vec();
            test_builder(&usable, &query, Point::ZERO)
                .prune_and_measure_area(&[rim.to_vec()], 0.2, &mut edges)
                .unwrap();
            assert_eq!(edges.len(), kept, "cap pocket inradius {r}");
        }
    }

    #[test]
    fn wide_shared_caps_contribute_to_measured_rim() {
        // Compare the area partition at the same tessellation budget as the
        // independent full stroke union, isolating it from curve flattening.
        let res = Resolution::default().with_accuracy(GeometryAccuracy::micrometres(1));
        let usable = ContourSet::rectangle(BBox::new(Point::ZERO, Point::new(12., 12.)), res);
        let query = usable.prepare_query();
        let mut builder = test_builder(&usable, &query, Point::new(5., 5.));
        let corners = hex_offsets(V1.pitch_mm / SQRT_3);
        let in_pair = |s: DenseCopperLatticeSite| s.column == 0 && (0..=1).contains(&s.row);
        let mut edges = Vec::new();
        for column in -1..=0 {
            for row in -1..=2 {
                let site = DenseCopperLatticeSite { column, row };
                let c = builder.lattice.center(site);
                for (other, i, j) in outgoing_hex_neighbors(site) {
                    if in_pair(site) || in_pair(other) {
                        edges.push(ClippedEdge {
                            start: c + corners[i],
                            end: c + corners[j],
                            width_um: if in_pair(site) && in_pair(other) {
                                1000
                            } else {
                                600
                            },
                            start_on_boundary: false,
                            end_on_boundary: false,
                            interior_cell_edge: true,
                            sites: (site, other),
                        });
                    }
                }
            }
        }
        assert_eq!(edges.len(), 11);
        let reported = builder
            .prune_and_measure_area(&[], 0.2, &mut edges)
            .unwrap();
        assert_eq!(edges.len(), 11);
        let emitted = stroke_web(&assemble_polylines(&edges, 0.2, &[]), res).area();
        assert!(
            (reported - emitted).abs() < 0.003,
            "reported {reported}, emitted {emitted}"
        );
    }

    /// The rim passes just beyond the intersection of two
    /// wall faces. Translation cannot change whether the wedge is open.
    #[test]
    fn rim_wedge_survives_translation() {
        let usable = rect(0., 0., 100., 100.);
        let query = usable.prepare_query();
        let site = DenseCopperLatticeSite { column: 0, row: 0 };
        for corner in [Point::new(2., 2.), Point::new(53., 16.)] {
            let builder = test_builder(&usable, &query, corner + Point::new(0.4, -0.675));
            let walls = [
                (Point::new(-0.5, -0.5 * SQRT_3), -1, 0),
                (Point::new(1., 0.), 0, 1),
            ]
            .map(|(far, column, row)| ClippedEdge {
                start: corner,
                end: corner + far,
                width_um: 240,
                start_on_boundary: false,
                end_on_boundary: true,
                interior_cell_edge: false,
                sites: (site, DenseCopperLatticeSite { column, row }),
            });
            let tip = corner + Point::new(0.12 / SQRT_3, -0.12);
            let rim =
                [-1., 1.].map(|x| tip + Point::new(x, 0.25 * x - 0.10001 * 1.0_f64.hypot(0.25)));
            let ring = RimLine::new(&[rim.to_vec()], 0.2);
            assert!(!builder.rim_wedges(&[0, 1], &walls, &ring).is_empty());
        }
    }

    /// The closed-form copper of a walled cell matches the measured union of
    /// its round-capped walls and the walls leaving its corners, uniform or
    /// mixed, with and without caps reaching into the void.
    #[test]
    fn cell_copper_matches_measured_wall_union() {
        let res = Resolution::default().with_accuracy(GeometryAccuracy::micrometres(1));
        let pitch = V1.pitch_mm;
        let cell_radius = pitch / SQRT_3;
        let center = Point::new(3.0, -2.0);
        let corners = hex_offsets(cell_radius).map(|offset| center + offset);
        let site = DenseCopperLatticeSite { column: 0, row: 0 };
        // Cell walls, then the walls leaving each corner, in micrometres.
        for (walls_um, spokes_um) in [
            ([400; 6], [400; 6]),
            (
                [200, 520, 360, 840, 280, 600],
                [440, 200, 960, 320, 720, 240],
            ),
            (
                [200, 240, 200, 280, 200, 240],
                [960, 200, 920, 240, 1000, 200],
            ),
        ] {
            let mut walls = Vec::new();
            let mut strokes = Vec::new();
            for k in 0..6 {
                let (a, b) = (corners[k], corners[(k + 1) % 6]);
                let spoke_end = corners[k] + (corners[k] - center);
                for (start, end, width_um, interior) in [
                    (a, b, walls_um[k], true),
                    (corners[k], spoke_end, spokes_um[k], false),
                ] {
                    let edge = ClippedEdge {
                        start,
                        end,
                        width_um,
                        start_on_boundary: false,
                        end_on_boundary: false,
                        interior_cell_edge: interior,
                        sites: (site, site),
                    };
                    if interior {
                        walls.push(edge);
                    }
                    strokes.push(edge);
                }
            }
            let mut corner_radius = FxHashMap::default();
            for edge in &strokes {
                for point in [edge.start, edge.end] {
                    let radius = corner_radius.entry(vertex_key(point)).or_insert(0.0);
                    *radius = f64::max(*radius, 0.5 * edge.width_mm());
                }
            }
            let measured = ContourSet::union_all(
                res,
                strokes.iter().map(|edge| {
                    let line = polyline_contour(&[edge.start, edge.end]).unwrap();
                    let outline =
                        stroke_to_fill(&[line], StrokeStyle::round(edge.width_mm()), res.accuracy)
                            .unwrap()
                            .unwrap();
                    ContourSet::from_filled_contours(&outline, res).unwrap()
                }),
            )
            .unwrap()
            .intersection(
                &ContourSet::from_rings(
                    vec![corners.iter().map(|p| [p.x, p.y]).collect()],
                    FillRule::NonZero,
                    res,
                )
                .unwrap(),
            )
            .unwrap()
            .area();
            let closed_form = cell_copper_mm2(center, &walls, &corner_radius, pitch).unwrap();
            // The measured union sheds a sub-micron band along its boundary.
            assert!(
                (closed_form - measured).abs() < 1e-3,
                "{walls_um:?} {spokes_um:?}: closed form {closed_form}, measured {measured}"
            );
        }
    }

    fn assert_web_clean(safe: &ContourSet, res: &DenseCopperBalanceResult) -> ContourSet {
        let profile = DenseCopperBalanceProfile::V1;
        let copper = stroke_web(&res.web, safe.resolution);
        let leakage = copper.difference(safe).unwrap().area();
        assert!(leakage <= 1e-3, "leakage={leakage}");

        let exact_density = copper.area() / safe.area();
        assert!(
            (res.solution.achieved_density - exact_density).abs() <= 0.005,
            "measured={} exact={exact_density}",
            res.solution.achieved_density
        );

        let min_void_inradius = profile.minimum_partial_void_inradius_mm();
        for ring in copper.rings() {
            if ring_signed_area(ring) >= 0.0 {
                continue;
            }
            let mut ccw = ring.to_vec();
            ccw.reverse();
            let vp = ContourSet::from_rings(vec![ccw], FillRule::NonZero, safe.resolution).unwrap();
            let outside = vp.difference(safe).unwrap();
            if !outside.is_empty() && outside.area() > 0.25 * vp.area() {
                continue;
            }
            assert!(
                !vp.disk_erode(min_void_inradius).unwrap().is_empty(),
                "void sliver at {:?} area={}",
                vp.bbox,
                vp.area()
            );
        }
        let thin_cu = crate::geom::dfm::thin_features(&copper, 0.15).unwrap();
        assert!(thin_cu.is_empty(), "thin copper: {:?}", thin_cu[0].width);
        assert!(
            copper
                .disk_inter_component_gap_violations(0.08)
                .unwrap()
                .is_empty(),
            "inter-component copper gap violation"
        );
        copper
    }

    #[test]
    fn web_area_containment_and_slivers_across_densities() {
        for ((w, h), target) in [
            ((20.0, 10.0), 0.35),
            ((20.0, 10.0), 0.50),
            ((20.0, 10.0), 0.75),
            ((24.0, 16.0), 0.90),
            ((24.0, 16.0), 0.94),
            ((12.0, 1.10), 0.90),
            ((12.0, 0.90), 0.90),
        ] {
            let safe = rect(0.0, 0.0, w, h);
            let res = solve_single_layer(&safe, target);
            assert_web_clean(&safe, &res);
        }
    }

    #[test]
    fn web_has_zero_slivers_around_curved_holes_and_concave_corners() {
        let res = Resolution::default().with_accuracy(DenseCopperBalanceProfile::V1.accuracy);
        let mut safe = rect(0.0, 0.0, 24.0, 16.0)
            .difference(&rect(14.0, 8.0, 24.0, 16.0))
            .unwrap();
        for (center, radius) in [
            (Point::new(5.2, 4.7), 1.6),
            (Point::new(10.1, 11.3), 2.4),
            (Point::new(18.5, 4.1), 1.1),
            (Point::new(6.8, 12.2), 0.75),
        ] {
            let disk = ContourSet::from_contours(
                &[shapes::circle(radius).unwrap()],
                FillRule::NonZero,
                res,
            )
            .unwrap()
            .translated(center)
            .unwrap();
            safe = safe.difference(&disk).unwrap();
        }

        for target in [0.40, 0.65, 0.85] {
            let result = solve_single_layer(&safe, target);
            assert!(
                (result.solution.achieved_density - target).abs() <= 0.01,
                "target={target} achieved={}",
                result.solution.achieved_density
            );
            assert_web_clean(&safe, &result);
        }
    }

    /// Regression test for RS0001: a high-density horizontal honeycomb wall
    /// aligned nearly tangentially with a slightly sloped perimeter rim must
    /// not be left in grazing contact (which creates a sub-min-web copper pinch
    /// neck between the rim stroke and the parallel wall stroke).
    #[test]
    fn web_avoids_rim_grazing_copper_pinches() {
        let profile = DenseCopperBalanceProfile::V1;
        let res = Resolution::default().with_accuracy(profile.accuracy);
        let row_step = profile.pitch_mm * SQRT_3 / 2.0;

        for step in 0..16 {
            let top_y = 14.0 + (step as f64 / 16.0) * row_step;
            let safe = ContourSet::from_rings(
                vec![vec![
                    [0.0, 0.0],
                    [16.0, 0.0],
                    [16.0, top_y - 0.006],
                    [0.0, top_y],
                ]],
                FillRule::NonZero,
                res,
            )
            .unwrap();

            let result = solve_single_layer(&safe, 0.90);
            let copper = assert_web_clean(&safe, &result);

            let before = (copper.connected_components().len(), copper.rings().count());
            let eroded = copper.disk_erode(0.08).unwrap();
            let after = (eroded.connected_components().len(), eroded.rings().count());
            assert_eq!(
                before, after,
                "step={step} top_y={top_y:.4} thin copper pinch changed topology {before:?} -> {after:?}"
            );
        }
    }

    #[test]
    fn fill_selection_uses_thinner_stroked_web_at_low_density_crossover() {
        let safe = rect(0.0, 0.0, 40.0, 40.0);

        // At 14.6% on a broad gutter, the 0.20 mm honeycomb web (~27.4%) is
        // strictly closer to target than bare copper (0%), even though the
        // legacy rounded-hex model (~31.8%) would have chosen `None`.
        let crossover = solve_single_layer(&safe, 0.146);
        assert!(matches!(
            crossover.solution.mode,
            DenseCopperBalanceMode::Perforated { .. }
        ));
        assert!(crossover.solution.residual_error < 0.146);
        assert_web_clean(&safe, &crossover);

        // Between the stroked floor (~27.4%) and the legacy floor (~31.8%),
        // an unweighed layer calibrates down to the requested density.
        let low_band = solve_single_layer(&safe, 0.29);
        assert!(matches!(
            low_band.solution.mode,
            DenseCopperBalanceMode::Perforated { .. }
        ));
        assert!(
            low_band.solution.residual_error < 0.015,
            "expected ~0.29, got {:.4}",
            low_band.solution.achieved_density
        );
        assert_web_clean(&safe, &low_band);

        // Far below half the minimum web coverage still stays bare.
        let bare = solve_single_layer(&safe, 0.10);
        assert_eq!(bare.solution.mode, DenseCopperBalanceMode::None);
        assert!(bare.web.is_empty());

        // On a weighed stackup, crossover promotion happens before stack-moment
        // settlement so the mirror layer shifts toward the promoted web's
        // actual copper rather than away from it.
        let panel = rect(0.0, 0.0, 40.0, 40.0);
        let existing_l1 = rect(0.0, 0.0, 10.0, 40.0); // 25% fixed copper
        let safe_l1 = rect(10.0, 0.0, 40.0, 40.0); // 75% usable; desired +15% = 20% of usable
        let empty = ContourSet::empty(safe.resolution);
        // Layer 1's target is +11% of the panel, 14.7% of its usable region.
        let weighted = solve(
            V1,
            &panel,
            &[
                (&safe_l1, &existing_l1, 0.36, 1.0),
                (&panel, &empty, 0.36, -1.0),
            ],
        );
        assert!(matches!(
            weighted.layers[0].solution.mode,
            DenseCopperBalanceMode::Perforated { .. }
        ));
        let field = weighted.moment_field.expect("weighed stackup");
        assert!(
            field.achieved_rms <= field.initial_rms + 1e-6,
            "stack moment worsened: {field:?}"
        );

        // When the promoted crossover layer is lighter than a mirror saturated
        // at `max_void_radius_mm`, stack settlement widens the promoted web to
        // actually reduce the emitted copper imbalance.
        let run_mirrored = |stack_flex_density: f64| {
            solve(
                DenseCopperBalanceProfile {
                    stack_flex_density,
                    ..V1
                },
                &panel,
                &[(&panel, &empty, 0.146, 1.0), (&panel, &empty, 0.25, -1.0)],
            )
        };
        let pinned = run_mirrored(0.0);
        let flexed = run_mirrored(V1.stack_flex_density);
        assert!(
            flexed.layers[0].solution.generated_area_mm2
                > pinned.layers[0].solution.generated_area_mm2 + 10.0,
            "promoted web did not widen under stack flex: pinned={:.2}, flexed={:.2}",
            pinned.layers[0].solution.generated_area_mm2,
            flexed.layers[0].solution.generated_area_mm2
        );
        let pinned_imbalance = (pinned.layers[0].solution.generated_area_mm2
            - pinned.layers[1].solution.generated_area_mm2)
            .abs();
        let flexed_imbalance = (flexed.layers[0].solution.generated_area_mm2
            - flexed.layers[1].solution.generated_area_mm2)
            .abs();
        assert!(
            flexed_imbalance < pinned_imbalance * 0.5,
            "stack imbalance did not shrink: pinned={pinned_imbalance:.2}, flexed={flexed_imbalance:.2}"
        );
        let flexed_field = flexed.moment_field.expect("weighed stackup");
        assert!(
            flexed_field.achieved_rms < flexed_field.initial_rms,
            "moment_field did not reflect widened promoted web: {flexed_field:?}"
        );
        assert_web_clean(&panel, &flexed.layers[0]);
    }
}
