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

use i_overlay::core::{fill_rule::FillRule as Winding, overlay_rule::OverlayRule};
use i_overlay::float::single::SingleFloatOverlay;
use i_overlay::i_float::adapter::FloatPointAdapter;
use rayon::prelude::*;
use rustc_hash::FxHashMap;

use super::lattice::SiteTable;
use super::{DenseCopperBalanceProfile, DenseCopperLattice, DenseCopperLatticeSite, SQRT_3};
use crate::geom::dfm::BBoxIndex;
use crate::geom::path::{ContourBuf, PathCmd, stroke_to_fill};
use crate::geom::region::{PreparedRegion, Ring, flatten_within};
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
    res.strict()
        .with_accuracy(res.accuracy.min(GeometryAccuracy::micrometres(1)))
}

/// The rim is the band within half an aperture of the inset boundary.
/// Offset the closed inset as a whole: flattening caps per segment leaves
/// radial steps at shallow turns. Use the same band for pruning and export.
fn rim_band<'a>(
    rings: impl Iterator<Item = &'a [Point]>,
    width: f64,
    resolution: crate::geom::Resolution,
) -> Result<ContourSet, AccuracyError> {
    let rings = rings
        .map(|ring| ring.iter().map(|p| [p.x, p.y]).collect())
        .collect();
    let inset = ContourSet::from_rings(rings, FillRule::NonZero, rim_resolution(resolution))?;
    let outer = inset.disk_dilate(width / 2.)?;
    let inner = inset.disk_erode(width / 2.)?;
    outer.difference(&inner)
}

impl super::DenseCopperBalanceResult {
    /// Filled perimeter of the solved web. All rim rings share one aperture.
    pub fn rim_region(&self) -> Result<ContourSet, AccuracyError> {
        let mut rims = self.web.iter().filter(|line| line.rim).peekable();
        let Some(first) = rims.peek() else {
            return Ok(ContourSet::empty(self.usable.resolution));
        };
        let width = first.width_mm;
        rim_band(
            rims.map(|line| line.points.as_slice()),
            width,
            self.usable.resolution,
        )
    }
}

type VertexKey = (i64, i64);

/// Clearance past the sliver inradius that proves a void is no sliver
/// without eroding it, well beyond the error of the erosion itself.
const SLIVER_PROOF_MARGIN_MM: f64 = 0.05;

/// One continuous round-capped polyline of the copper-balancing honeycomb web.
#[derive(Debug, Clone, PartialEq)]
pub struct HoneycombPolyline {
    pub width_mm: f64,
    pub points: Vec<Point>,
    /// A closed perimeter rim ring rather than a honeycomb wall. Its copper
    /// is emitted as a filled region: a closed copper line around a board
    /// reads to fab tools as the board outline.
    pub rim: bool,
}

#[derive(Debug, Clone)]
pub(super) struct BuiltHoneycombWeb {
    pub(super) polylines: Vec<HoneycombPolyline>,
    pub(super) area_mm2: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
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
        BBox::spanning(self.start, self.end).expand(pad)
    }
}

/// Subtract the overlapping strokes in one overlay. Nonzero winding unites
/// them while finding the closed pockets and the channels crossing a seam.
fn rim_voids(
    window: BBox,
    boundary: &[Ring],
    mut uncertainty: f64,
    edges: &[ClippedEdge],
    resolution: crate::geom::Resolution,
) -> Result<ContourSet, AccuracyError> {
    let mut by_width = BTreeMap::<_, Vec<_>>::new();
    for edge in edges {
        by_width
            .entry(edge.width_um)
            .or_default()
            .push((edge.start, edge.end));
    }
    let resolution = rim_resolution(resolution);
    let mut rings = boundary.to_vec();
    for (width_um, segments) in by_width {
        for chain in chain_segments(&segments) {
            let (pieces, error) =
                stroke_rings(&chain, width_um as f64 / 1000., resolution.accuracy)?;
            rings.extend(pieces);
            uncertainty = uncertainty.max(error);
        }
    }
    // The overlay uses a local i32 grid. Charge its rounding before using
    // the result to classify pockets, including when a window has grown.
    let frame = ContourSet::rectangle(window, resolution).into_rings();
    let grid =
        FloatPointAdapter::<_, i32>::with_iter_conservative(frame.iter().chain(&rings).flatten());
    uncertainty += 2. * grid.inv_scale();
    uncertainty += crate::geom::accuracy::numerical_error(
        window.union(crate::geom::region::rings_bbox(&rings)),
    );
    resolution.accuracy.check(uncertainty)?;
    let open = frame.overlay(&rings, OverlayRule::Difference, Winding::NonZero);
    Ok(ContourSet::from_regularized(
        open.into_iter().flatten().collect(),
        resolution,
        uncertainty,
    ))
}

struct Judge<'a> {
    usable: &'a ContourSet,
    rim: &'a RimLine,
    rim_edges: &'a [ClippedEdge],
    wall_index: BBoxIndex,
    pitch: f64,
    min_void_inradius: f64,
}

/// Reuse a local union until a stroke in its window changes. A larger window
/// is needed only when a potentially undersized pocket runs off its edge.
struct RimWindow {
    core: BBox,
    window: BBox,
    boundary: Option<Vec<Ring>>,
    walls: Vec<ClippedEdge>,
    open: ContourSet,
    slivers: Vec<Vec<[f64; 2]>>,
}

impl RimWindow {
    fn cover(bounds: BBox, resolution: crate::geom::Resolution) -> Vec<Self> {
        const SIDE: f64 = 8.;
        let mut tiles = Vec::new();
        for row in 0..(bounds.height() / SIDE).ceil() as usize {
            for col in 0..(bounds.width() / SIDE).ceil() as usize {
                let x = bounds.min.x + col as f64 * SIDE;
                let y = bounds.min.y + row as f64 * SIDE;
                let max = Point::new(
                    (bounds.min.x + (col + 1) as f64 * SIDE).min(bounds.max.x),
                    (bounds.min.y + (row + 1) as f64 * SIDE).min(bounds.max.y),
                );
                tiles.push(Self::new(BBox::new(Point::new(x, y), max), resolution));
            }
        }
        tiles
    }

    fn new(core: BBox, resolution: crate::geom::Resolution) -> Self {
        Self {
            core,
            window: core.expand(0.9),
            boundary: None,
            walls: Vec::new(),
            open: ContourSet::empty(resolution),
            slivers: Vec::new(),
        }
    }

    fn refresh(&mut self, band: &ContourSet, judge: &Judge<'_>) -> Result<(), AccuracyError> {
        let resolution = judge.usable.resolution;
        'grow: loop {
            let window = self.window;
            let walls: Vec<_> = judge
                .wall_index
                .query(window)
                .into_iter()
                .map(|idx| judge.rim_edges[idx])
                .collect();
            if self.boundary.is_some() && self.walls == walls {
                return Ok(());
            }
            let boundary = self.boundary.get_or_insert_with(|| {
                band.bounded_rings()
                    .filter(|(_, bounds)| bounds.intersects(window))
                    .filter_map(|(r, _)| clip_ring(r, window))
                    .collect()
            });
            let open = rim_voids(window, boundary, band.uncertainty_mm, &walls, resolution)?;
            let inner = window.expand(-1e-6);
            let inside = |b: BBox| inner.contains_point(b.min) && inner.contains_point(b.max);
            self.slivers.clear();
            for (ring, bounds) in open.bounded_rings() {
                if !bounds.intersects(self.core) {
                    continue;
                }
                let area = ring_signed_area(ring);
                if area <= 0.
                    || judge.large(area, bounds)
                    || centroid_clearance(ring, area)
                        >= judge.min_void_inradius + SLIVER_PROOF_MARGIN_MM
                    || judge.stroke_disk_fits(ring, bounds)
                {
                    continue;
                }
                // A partial void that already fits the minimum disk cannot be
                // an undersized pocket. Otherwise look across the seam.
                if !inside(bounds) {
                    if inside(judge.usable.bbox) {
                        continue;
                    }
                    self.window = window.expand(0.5 * window.width().max(window.height()));
                    self.boundary = None;
                    continue 'grow;
                }
                // Use an actual vertex: a bent pocket's box center can be
                // in a core the pocket never enters.
                let &[x, y] = ring
                    .iter()
                    .min_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])))
                    .unwrap();
                // Adjacent grids can round a seam vertex away from both
                // cores. Allow both to flag it: wall drops are idempotent.
                if self
                    .core
                    .expand(open.uncertainty_mm)
                    .contains_point(Point::new(x, y))
                    && judge.in_usable_region(ring, bounds)?
                {
                    self.slivers.push(ring.to_vec());
                }
            }
            self.walls = walls;
            self.open = open;
            return Ok(());
        }
    }
}

impl Judge<'_> {
    fn large(&self, area: f64, bbox: BBox) -> bool {
        area > 2.5 * self.pitch * self.pitch && bbox.width().min(bbox.height()) > 1.5 * self.pitch
    }

    fn in_usable_region(&self, ring: &[[f64; 2]], bounds: BBox) -> Result<bool, AccuracyError> {
        // Significance filtering is for output features. Here even a pocket
        // smaller than the area tolerance needs a wall removed to open it.
        let resolution = self.usable.resolution.strict();
        let void_poly = ContourSet::from_regularized(vec![ring.to_vec()], resolution, 0.);
        // Skip clearance cutouts that lie outside `usable`.
        let window = bounds.expand(0.01);
        let nearby = self
            .usable
            .reaching(window)
            .rings()
            .filter_map(|ring| clip_ring(ring, window))
            .collect::<Vec<_>>();
        let outside = void_poly.difference(&ContourSet::from_rings(
            nearby,
            FillRule::NonZero,
            resolution,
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
        let search = centers.expand(radius);
        let mut strokes = Vec::new();
        for idx in self.wall_index.query(search) {
            let edge = self.rim_edges[idx];
            strokes.push((edge.start, edge.end, radius + 0.5 * edge.width_mm()));
        }
        for (a, b) in self.rim.near(search) {
            strokes.push((a, b, radius + self.rim.half_w));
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
    /// Rejected widths cache `None`, so later calibration passes skip them.
    rim_cache: FxHashMap<u64, Option<Vec<Vec<Point>>>>,
    last_perimeter: Option<Perimeter>,
    lattice: DenseCopperLattice,
    site_table: SiteTable,
    site_radii: Vec<f64>,
    fallback_radius_mm: f64,
    w_min: f64,
    w_max: f64,
    profile: DenseCopperBalanceProfile,
}

struct Perimeter {
    width: f64,
    rings: Vec<Vec<Point>>,
    band: ContourSet,
    windows: Vec<RimWindow>,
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
        last_perimeter: None,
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
        let usable = self.usable;
        for w in [desired_w, safe_rail_w.min(desired_w), floor_w] {
            let rings = match self.rim_cache.entry(w.to_bits()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let (rings, pinches) = rayon::join(
                        || inset_rings(usable, (w * 1000.0).round() as i64),
                        || {
                            if w > floor_w {
                                pinches_narrow_channel(usable, w, min_void)
                            } else {
                                Ok(false)
                            }
                        },
                    );
                    let pinches = pinches?;
                    entry.insert(rings?.filter(|_| !pinches))
                }
            };
            if let Some(rings) = rings {
                return Ok((w, rings.clone()));
            }
        }
        Ok((floor_w, Vec::new()))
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
    fn prune_and_measure_area(
        &mut self,
        boundary_rings: &[Vec<Point>],
        rim_w: f64,
        edges: &mut Vec<ClippedEdge>,
    ) -> Result<f64, AccuracyError> {
        let resolution = self.usable.resolution;
        let mut perimeter = match self.last_perimeter.take() {
            Some(p) if p.width == rim_w && p.rings == boundary_rings => p,
            _ => Perimeter {
                width: rim_w,
                rings: boundary_rings.to_vec(),
                band: rim_band(boundary_rings.iter().map(Vec::as_slice), rim_w, resolution)?,
                windows: RimWindow::cover(self.usable.bbox, resolution),
            },
        };
        let windows = &mut perimeter.windows;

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
            let judge = Judge {
                usable: self.usable,
                rim: &rim_line,
                rim_edges: &rim_edges,
                wall_index: BBoxIndex::new(
                    rim_edges
                        .iter()
                        .map(|e| e.bbox(0.5 * e.width_mm()))
                        .collect(),
                ),
                pitch: self.lattice.pitch_mm,
                min_void_inradius: self.profile.minimum_partial_void_inradius_mm(),
            };
            windows
                .par_iter_mut()
                .map(|w| w.refresh(&perimeter.band, &judge))
                .collect::<Vec<_>>()
                .into_iter()
                .collect::<Result<(), _>>()?;
            let wedges = self.rim_wedges(&rim_indices, edges, &rim_line);

            if pass + 1 < MAX_SLIVER_PASSES
                && !rim_edges.is_empty()
                && let Some(drop_flags) = self.find_sliver_edges_to_drop(
                    windows
                        .iter()
                        .flat_map(|w| &w.slivers)
                        .chain(&wedges)
                        .map(Vec::as_slice),
                    &judge.wall_index,
                    &rim_indices,
                    edges,
                )
            {
                let mut drop = drop_flags.into_iter();
                edges.retain(|_| !drop.next().unwrap());
                prune_dangling_stubs(edges);
                continue;
            }

            let rim_area_mm2 = self.measure_rim_area(windows, &deep_cells, &cap_mask);
            self.last_perimeter = Some(perimeter);
            return Ok(deep_area_mm2 + rim_area_mm2);
        }

        unreachable!("loop returns on final pass")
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
    /// touching it, breaking ties by shortest then narrowest wall.
    fn find_sliver_edges_to_drop<'s>(
        &mut self,
        slivers: impl Iterator<Item = &'s [[f64; 2]]>,
        wall_index: &BBoxIndex,
        rim_indices: &[usize],
        edges: &[ClippedEdge],
    ) -> Option<Vec<bool>> {
        let mut drop_flags = vec![false; edges.len()];
        for ring in slivers {
            let best = wall_index
                .query(ring_bbox(ring).expand(0.04))
                .into_iter()
                // The index also holds projecting deep caps, never drop candidates.
                .filter_map(|i| rim_indices.get(i).copied())
                .filter(|&idx| {
                    let edge = edges[idx];
                    let pad = 0.5 * edge.width_mm() + 0.04;
                    ring.iter().any(|&[x, y]| {
                        point_segment_distance(Point::new(x, y), edge.start, edge.end) <= pad
                    })
                })
                .min_by_key(|&idx| {
                    let edge = edges[idx];
                    (
                        u8::from(!edge.start_on_boundary) + u8::from(!edge.end_on_boundary),
                        (self.depths.depth(edge.midpoint()) * 1000.0).round() as i64,
                        (edge.start.distance_to(edge.end) * 1000.0).round() as i64,
                        edge.width_um,
                    )
                });
            if let Some(idx) = best {
                drop_flags[idx] = true;
            }
        }
        drop_flags.contains(&true).then_some(drop_flags)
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

    /// Rim copper outside the deep cells, which are counted analytically.
    fn measure_rim_area(
        &self,
        windows: &[RimWindow],
        deep_cells: &FxHashMap<DenseCopperLatticeSite, f64>,
        cap_mask: &rustc_hash::FxHashSet<DenseCopperLatticeSite>,
    ) -> f64 {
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
        let border_index =
            BBoxIndex::new(border_polys.iter().map(|poly| ring_bbox(poly)).collect());
        let resolution = self.usable.resolution;
        windows
            .par_iter()
            .map(|w| {
                if w.walls.is_empty() && w.boundary.as_ref().is_none_or(Vec::is_empty) {
                    return 0.;
                }
                let mut mask = w.open.to_rings();
                mask.extend(
                    border_index
                        .query(w.core)
                        .into_iter()
                        .map(|idx| border_polys[idx].clone()),
                );
                ContourSet::rectangle(w.core, resolution)
                    .into_rings()
                    .overlay(&mask, OverlayRule::Difference, Winding::NonZero)
                    .iter()
                    .flatten()
                    .map(|r| ring_signed_area(r))
                    .sum::<f64>()
            })
            .collect::<Vec<_>>()
            .into_iter()
            .sum()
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

/// Index the perimeter centreline by the extent of each round stroke.
struct RimLine {
    half_w: f64,
    segments: Vec<(Point, Point)>,
    index: BBoxIndex,
}

impl RimLine {
    fn new(boundary_rings: &[Vec<Point>], rim_w: f64) -> Self {
        let half_w = 0.5 * rim_w;
        let segments: Vec<_> = boundary_rings
            .iter()
            .flat_map(|r| r.windows(2))
            .map(|p| (p[0], p[1]))
            .collect();
        let index = BBoxIndex::new(
            segments
                .iter()
                .map(|&(a, b)| BBox::spanning(a, b).expand(half_w))
                .collect(),
        );
        Self {
            half_w,
            segments,
            index,
        }
    }

    fn near(&self, bounds: BBox) -> impl Iterator<Item = (Point, Point)> + '_ {
        self.index
            .query(bounds)
            .into_iter()
            .map(|i| self.segments[i])
    }

    /// Whether `p` lies under the rim's stroke.
    fn covers(&self, p: Point) -> bool {
        self.near(BBox::from_point(p))
            .any(|(a, b)| point_segment_distance(p, a, b) <= self.half_w)
    }
}

fn inset_rings(
    usable: &ContourSet,
    width_um: i64,
) -> Result<Option<Vec<Vec<Point>>>, AccuracyError> {
    let inset = usable.disk_erode(0.5 * (width_um as f64 / 1000.0) + CONTAINMENT_GUARD_MM)?;
    if inset.is_empty() {
        return Ok(None);
    }
    let inset = inset.decimate_inward_within(0.010)?;
    let mut rings = Vec::with_capacity(inset.ring_count());
    for ring in inset.rings() {
        let mut pts: Vec<_> = ring.iter().map(|&[x, y]| Point::new(x, y)).collect();
        pts.push(pts[0]);
        rings.push(pts);
    }
    Ok(Some(rings))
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
            polylines.push(HoneycombPolyline {
                width_mm,
                points,
                rim: false,
            });
        }
        if w_um == rim_w_um {
            for ring in boundary_rings {
                if ring.len() >= 2 {
                    polylines.push(HoneycombPolyline {
                        width_mm,
                        points: ring.clone(),
                        rim: true,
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

/// Half the chord at `offset` from a circle's centre, or equivalently
/// the distance to a chord of width `2 * offset`.
fn half_chord(radius: f64, offset: f64) -> f64 {
    (radius * radius - offset * offset).max(0.).sqrt()
}

/// Does the rim cover the full minimum neck on this wall's round end?
fn rim_spans_chord(
    ring: &[Point],
    start: usize,
    (center, radius): (Point, f64),
    (nearest, rim_radius): (Point, f64),
    half: f64,
) -> bool {
    let distance = center.distance_to(nearest);
    let reach = half_chord(radius, half);
    if distance <= reach + half_chord(rim_radius, half) {
        return true; // Even a single round cap spans the chord.
    }
    if distance >= radius + rim_radius {
        return false;
    }

    // Follow the rim only while it overlaps the cap. A separate contact
    // farther around the ring must not supply the other tip of the chord.
    let n = ring.len() - 1;
    let covered = |p: Point| {
        for (mut i, step) in [(start, 1), (start + 1, n - 1)] {
            for _ in 0..n {
                let j = (i + step) % n;
                if point_segment_distance(p, ring[i], ring[j]) <= rim_radius {
                    return true;
                }
                if ring[j].distance_to(center) >= radius + rim_radius {
                    break;
                }
                i = j;
            }
        }
        false
    };

    // The covered arc contains the nearest direction, but need not be
    // centred on it. Bisect towards the covered tip until both tips fit
    // or both miss, keeping the nearest direction between them.
    let normal = (nearest - center) / distance;
    let tangent = Point::new(-normal.y, normal.x);
    let mut hi = half.atan2(reach);
    let mut lo = -hi;
    while hi - lo > crate::geom::tol::EPSILON_MM {
        let angle = (lo + hi) * 0.5;
        let (sin, cos) = angle.sin_cos();
        let mid = center + (normal * cos + tangent * sin) * reach;
        let offset = (tangent * cos - normal * sin) * half;
        match (covered(mid - offset), covered(mid + offset)) {
            (true, true) => return true,
            (false, false) => return false,
            (true, false) => hi = angle,
            (false, true) => lo = angle,
        }
    }
    false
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
    let half = 0.5 * min_copper;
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
                    point_segment_distance(p, a, b) <= r - half
                })
        };
        let mut drop = vec![false; walls];
        // Two strokes can meet in several grid cells. Keep the first visit
        // so equal-gap contacts are still resolved in grid order.
        let mut visited = vec![usize::MAX; strokes.len()];
        // Closest approach per joint and wall part (cap or side).
        let mut closest = FxHashMap::default();
        for i in 0..walls {
            let (a0, a1, ra, _) = strokes[i];
            if deep(a0) && deep(a1) {
                continue;
            }
            let ends = [vertex_key(a0), vertex_key(a1)];
            let reach = BBox::spanning(a0, a1).expand(ra + min_gap);
            for &k in grid_cells(a0, a1, ra + min_gap)
                .filter_map(|key| grid.get(&key))
                .flatten()
            {
                let (b0, b1, rb, owner) = strokes[k];
                if owner <= i || visited[k] == i {
                    continue;
                }
                visited[k] = i;
                if !reach.intersects(BBox::spanning(b0, b1).expand(rb)) {
                    continue;
                }
                if owner < walls && [b0, b1].iter().any(|&p| ends.contains(&vertex_key(p))) {
                    continue;
                }
                let (pa, pb, ta, tb) = segment_contact(a0, a1, b0, b1);
                let distance = pa.distance_to(pb);
                let gap = distance - ra - rb;
                if gap >= min_gap {
                    continue;
                }
                let side = 0.0 < ta && ta < 1.0;
                let cap = tb == 0.0 || tb == 1.0;
                let rim_segment = owner
                    .checked_sub(walls)
                    .map(|r| (&rim[r], k - ring_starts[r]));
                let graze = side && cap && (-min_gap..0.).contains(&gap);
                let mut joint = k;
                if let Some((ring, start)) = rim_segment {
                    let n = ring.len() - 1;
                    if graze {
                        // A grazing bend can separate from a strong joint when
                        // flattened. Ignore it only if the entire overlap is
                        // past both end diameters, inside the continuing leg.
                        let (from, to) = if tb == 0. {
                            (b1, ring[(start + n - 1) % n])
                        } else {
                            (b0, ring[(start + 2) % n])
                        };
                        let radial = (pa - pb) * (rb / distance);
                        let span = half_chord(rb, distance - ra);
                        let ahead = |v: Point| dot(v, radial) > span * v.length();
                        if ahead(pb - from) && ahead(to - pb) {
                            continue;
                        }
                    } else {
                        // A joint starts where the rim first reaches the wall.
                        let first = k - start;
                        while point_segment_distance(strokes[joint].0, a0, a1) < ra + rb + min_gap {
                            joint = if joint == first {
                                first + n - 1
                            } else {
                                joint - 1
                            };
                            if joint == k {
                                joint = first;
                                break;
                            }
                        }
                    }
                }
                let left = side && cross(a1 - a0, pb - pa) > 0.0;
                let key = (joint, ta == 0.0, ta == 1.0, left, graze);
                if closest.get(&key).is_none_or(|&(g, _, _, _)| gap < g) {
                    let contact = pa + (pb - pa) * (ra / (ra + rb));
                    let sound = if let Some((ring, start)) = rim_segment
                        && !side
                    {
                        rim_spans_chord(ring, start, (pa, ra), (pb, rb), half)
                    } else {
                        let a = if side { ra } else { half_chord(ra, half) };
                        let b = if cap { half_chord(rb, half) } else { rb };
                        distance <= a + b
                    };
                    closest.insert(key, (gap, contact, sound, k));
                }
            }
            for (_, (_, contact, sound, k)) in closest.drain() {
                if sound || buried(contact, i, k) {
                    continue;
                }
                let owner = strokes[k].3;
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
    let mut degree: FxHashMap<VertexKey, usize> = FxHashMap::default();
    loop {
        degree.clear();
        // The perimeter supplies the second connection at a clipped end.
        for edge in edges.iter() {
            let (k0, k1) = (vertex_key(edge.start), vertex_key(edge.end));
            *degree.entry(k0).or_default() += 1 + usize::from(edge.start_on_boundary);
            *degree.entry(k1).or_default() += 1 + usize::from(edge.end_on_boundary);
        }
        let before = edges.len();
        edges.retain(|edge| {
            degree[&vertex_key(edge.start)] >= 2 && degree[&vertex_key(edge.end)] >= 2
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
fn centroid_clearance(ring: &[[f64; 2]], area: f64) -> f64 {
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
    let bounds = ring_bbox(ring);
    if window.contains_point(bounds.min) && window.contains_point(bounds.max) {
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

/// The following stroke covers most of the round cap at a shallow turn.
/// Skip chords buried in that stroke before building the intersection graph.
fn stroke_rings(
    points: &[Point],
    width_mm: f64,
    accuracy: GeometryAccuracy,
) -> Result<(Vec<Ring>, f64), AccuracyError> {
    let Some(contour) = polyline_contour(points) else {
        return Ok((Vec::new(), 0.));
    };
    let outlines = stroke_to_fill(&[contour], StrokeStyle::round(width_mm), STROKE_ACCURACY)?
        .unwrap_or_default();
    let (mut rings, error) = flatten_within(&outlines, accuracy)?;
    // One convex outline per segment, except on a degenerate path. A joint
    // starts flat, so only the forward half of the next capsule is available.
    if rings.len() + 1 == points.len() {
        let radius = width_mm * 0.5 - error;
        for (ring, pair) in rings.iter_mut().zip(points[1..].windows(2)) {
            let (a, b) = (pair[0], pair[1]);
            let covered = |&[x, y]: &[f64; 2]| {
                let p = Point::new(x, y);
                dot(p - a, b - a) > 0. && point_segment_distance(p, a, b) < radius
            };
            // Both endpoints of the replacement chord and the removed arc
            // must lie in the same convex stroke. Keep the exposed chords intact.
            if let Some(first) = ring.iter().position(covered) {
                let count = ring[first..].iter().take_while(|p| covered(p)).count();
                if count > 2 {
                    ring.drain(first + 1..first + count - 1);
                }
            }
        }
    }
    Ok((rings, error))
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

    fn stroke_walls(polylines: &[HoneycombPolyline], res: Resolution) -> ContourSet {
        let fills: Vec<_> = polylines
            .iter()
            .filter(|line| !line.rim)
            .filter_map(|poly| {
                let c = polyline_contour(&poly.points)?;
                let filled = stroke_to_fill(&[c], StrokeStyle::round(poly.width_mm), res.accuracy)
                    .unwrap()?;
                Some(ContourSet::from_filled_contours(&filled, res).unwrap())
            })
            .collect();
        ContourSet::union_all(res, fills).unwrap()
    }

    #[test]
    fn shallow_rim_turn_preserves_half_width() {
        let turn = Point::new(5., 0.);
        let ring = [
            Point::ZERO,
            turn,
            Point::new(10., 0.4),
            Point::new(5., 5.),
            Point::ZERO,
        ];
        let resolution = Resolution::default().with_accuracy(V1.accuracy);
        let band = rim_band(std::iter::once(ring.as_slice()), 0.4, resolution).unwrap();
        assert_eq!(band.ring_count(), 2);
        let depth = -band.prepare_query().signed_distance(turn).unwrap().mm;
        assert!((depth - 0.2).abs() < 0.001, "{depth}");
    }

    #[test]
    fn buried_chords_preserve_the_round_stroke_union() {
        let res = rim_resolution(Resolution::default());
        for (dx, dy) in [(1., 0.), (0.7, 0.1), (0.02, -0.03), (-0.5, 0.2), (0., 0.)] {
            // A short next segment can end inside the cap. Its infinite
            // strip would hide chords that its actual outline leaves exposed.
            let points = [
                Point::ZERO,
                Point::new(1., 0.),
                Point::new(1. + dx, dy),
                Point::new(2., 1.),
            ];
            let outlines = stroke_to_fill(
                &[polyline_contour(&points).unwrap()],
                StrokeStyle::round(0.6),
                STROKE_ACCURACY,
            )
            .unwrap()
            .unwrap();
            let reference = ContourSet::from_contours(&outlines, FillRule::NonZero, res).unwrap();
            let (rings, _) = stroke_rings(&points, 0.6, res.accuracy).unwrap();
            let actual = ContourSet::from_rings(rings, FillRule::NonZero, res).unwrap();
            let mismatch = reference.difference(&actual).unwrap().area()
                + actual.difference(&reference).unwrap().area();
            assert!(mismatch < 1e-9, "turn ({dx}, {dy}): {mismatch} mm²");
        }
    }

    /// Check closed pockets and an open channel across tile boundaries.
    #[test]
    fn slivers_across_tile_seams_are_found_only_when_closed() {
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
        let mut windows = RimWindow::cover(usable.bbox, usable.resolution);
        let band = ContourSet::empty(usable.resolution);
        let mut slivers = |walls: &[ClippedEdge]| {
            let rim = RimLine::new(&[], 0.);
            let judge = Judge {
                usable: &usable,
                rim: &rim,
                rim_edges: walls,
                wall_index: BBoxIndex::new(
                    walls.iter().map(|e| e.bbox(0.5 * e.width_mm())).collect(),
                ),
                pitch: V1.pitch_mm,
                min_void_inradius: V1.minimum_partial_void_inradius_mm(),
            };
            for w in &mut windows {
                w.refresh(&band, &judge).unwrap();
            }
            windows
                .iter()
                .flat_map(|w| w.slivers.iter().cloned())
                .collect::<Vec<_>>()
        };
        // The tip of a triangular pocket falls on the shared tile edge.
        // The two local grids can round it to opposite sides of that edge.
        let tip = Point::new(4., 8.);
        let upper = Point::new(4.4, 8.7);
        let lower = Point::new(4.4, 7.3);
        let back = wall(Point::new(4.4, 9.1), Point::new(4.4, 6.9));
        assert!(!slivers(&[wall(tip, upper), back, wall(lower, tip)]).is_empty());

        let closed = slivers(&walls);
        assert_eq!(closed.len(), 1);
        let bbox = ring_bbox(&closed[0]);
        assert!(
            bbox.min.x < 8.0 && bbox.max.x > 17.0 && bbox.max.y > 17.0,
            "{bbox:?}"
        );

        let opened = walls
            .iter()
            .copied()
            .filter(|wall| wall.start.x != 17.15 || wall.end.x != 17.15)
            .collect::<Vec<_>>();
        assert_eq!(opened.len(), walls.len() - 1);
        assert!(slivers(&opened).is_empty());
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

        // An 11 µm overlap would give a 0.209 mm neck against a straight
        // rim. A short flat between two bends rolls off before that width.
        let flat = |x: f64, bottom: f64, top: f64, outer: f64| {
            let mut edges = vec![wall(Point::new(-0.8, 0.), Point::ZERO)];
            let rim = [
                (x, bottom),
                (x, top),
                (outer, 0.15),
                (2., 1.),
                (2., -1.),
                (outer, -0.15),
                (x, bottom),
            ];
            let rim = rim.map(|(x, y)| Point::new(x, y)).to_vec();
            drop_pinching_walls(&mut edges, &[rim], 0.44, V1.min_copper_web_mm, |_| false);
            edges.len()
        };
        assert_eq!(flat(0.711, -0.02, 0.02, 1.), 0);
        assert_eq!(flat(0.711, -0.12, 0.12, 1.), 1);
        assert_eq!(flat(0.711, -0.02, 0.02, 0.711), 1); // Subdivided straight rim.

        // Only one side rolls off. The widest chord is off centre.
        assert_eq!(flat(0.700, -0.02, 0.16, 1.), 1); // 0.242 mm
        assert_eq!(flat(0.707, -0.16, 0.02, 1.), 1); // 0.203 mm
        assert_eq!(flat(0.708, -0.16, 0.02, 1.), 0); // 0.196 mm

        // One rim ring touching both sides of a wall: a sound 0.35 mm joint
        // below must not hide a 0.06 mm graze above.
        let ring = |top: f64, between: f64, other_top: f64| {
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
                (1.5, between),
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
        let kept = |rim| {
            let mut edges = vec![ClippedEdge {
                width_um: 800,
                ..wall(Point::new(0.0, 0.0), Point::new(2.0, 0.0))
            }];
            drop_pinching_walls(&mut edges, &[rim], 0.4, V1.min_copper_web_mm, |_| false);
            edges.len()
        };
        assert_eq!(kept(ring(0.598, 1.6, 1.6)), 0);
        assert_eq!(kept(ring(0.7, 1.6, 1.6)), 1);
        // Two notches on the same side: only the second pinches.
        assert_eq!(kept(ring(0.5, 1.6, 0.598)), 0);
        assert_eq!(kept(ring(0.5, 1.6, 0.7)), 1);

        // One shallow bend: a 2 µm overlap at the shared vertex can
        // separate from the stronger contact when the round join flattens.
        assert_eq!(kept(ring(0.65, 0.598, 0.5)), 0);
        assert_eq!(kept(ring(0.65, 0.55, 0.5)), 1);

        // A steeper taper covers the same 2 µm overlap. Put the bend at
        // the ring seam and approach it from both directions.
        let mut taper = ring(0.9, 0.598, 0.5);
        taper.pop();
        taper.rotate_left(7);
        taper.push(taper[0]);
        assert_eq!(kept(taper.clone()), 1);
        taper.reverse();
        assert_eq!(kept(taper), 1);
        // The continuing stroke still needs a sound joint of its own.
        assert_eq!(kept(ring(0.9, 0.5999, 0.582)), 0);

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
            last_perimeter: None,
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
            let wall = ClippedEdge {
                start: Point::new(0.5, 1.2),
                end: Point::new(3.5, 1.2),
                width_um: 400,
                start_on_boundary: true,
                end_on_boundary: true,
                interior_cell_edge: false,
                sites: (site, site),
            };
            let mut edges = vec![wall];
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
        let emitted = stroke_walls(&assemble_polylines(&edges, 0.2, &[]), res).area();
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
        let rim = res
            .rim_region()
            .unwrap()
            .rebudget(safe.resolution.accuracy)
            .unwrap();
        let copper = stroke_walls(&res.web, safe.resolution).union(&rim).unwrap();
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
