//! Widths on unsnapped segment bisectors. All classification boundaries are
//! quadratic roots; polylines are made only after measurement, for display.

use rustc_hash::FxHashMap;

use super::PreparedRegion;
use crate::geom::{BBox, Point, accuracy::numerical_error, dist};

fn vertex_key(p: Point) -> (u64, u64) {
    let norm = |v: f64| if v == 0.0 { 0.0 } else { v };
    (norm(p.x).to_bits(), norm(p.y).to_bits())
}

pub(crate) struct VertexEdges {
    ranges: FxHashMap<(u64, u64), (u32, u32)>,
    edges: Vec<usize>,
}

impl VertexEdges {
    pub(crate) fn new(boundary: &PreparedRegion) -> Self {
        let mut counts: FxHashMap<(u64, u64), u32> =
            FxHashMap::with_capacity_and_hasher(boundary.segments.len(), Default::default());
        for &(a, b) in &boundary.segments {
            *counts.entry(vertex_key(a)).or_insert(0) += 1;
            if a != b {
                *counts.entry(vertex_key(b)).or_insert(0) += 1;
            }
        }
        let mut ranges: FxHashMap<(u64, u64), (u32, u32)> =
            FxHashMap::with_capacity_and_hasher(counts.len(), Default::default());
        let mut total = 0u32;
        for (k, c) in counts {
            ranges.insert(k, (total, total));
            total += c;
        }
        let mut edges = vec![0usize; total as usize];
        for (id, &(a, b)) in boundary.segments.iter().enumerate() {
            for p in [Some(a), (a != b).then_some(b)].into_iter().flatten() {
                let (_, end) = ranges.get_mut(&vertex_key(p)).unwrap();
                edges[*end as usize] = id;
                *end += 1;
            }
        }
        Self { ranges, edges }
    }

    fn incident(&self, p: Point) -> &[usize] {
        self.ranges
            .get(&vertex_key(p))
            .map_or(&[], |&(s, e)| &self.edges[s as usize..e as usize])
    }
}

type Polynomial = [f64; 3];

fn dot(a: Point, b: Point) -> f64 {
    a.x * b.x + a.y * b.y
}

fn perpendicular(p: Point) -> Point {
    Point::new(-p.y, p.x)
}

fn value(p: Polynomial, t: f64) -> f64 {
    p[2].mul_add(t, p[1]).mul_add(t, p[0])
}

fn roots([c, b, a]: Polynomial) -> ([f64; 2], usize) {
    if a == 0.0 {
        return if b == 0.0 {
            ([0.0; 2], 0)
        } else {
            ([-c / b, 0.0], 1)
        };
    }
    let discriminant = b.mul_add(b, -4.0 * a * c);
    if discriminant < 0.0 {
        return ([0.0; 2], 0);
    }
    let q = -0.5 * (b + discriminant.sqrt().copysign(b));
    if q == 0.0 {
        ([-b / (2.0 * a), 0.0], 1)
    } else {
        ([q / a, c / q], 2)
    }
}

/// The same polynomials supply both cell cuts and open-cell membership.
struct SegmentClearance {
    bounds: BBox,
    projection: Polynomial,
    length: f64,
    endpoints: [Polynomial; 2],
    line: [Polynomial; 2],
    line_len: u8,
}

impl SegmentClearance {
    fn contains(&self, t: f64, disk_bounds: BBox) -> bool {
        if !self.bounds.intersects(disk_bounds) {
            return true;
        }
        let projection = value(self.projection, t);
        if projection <= 0.0 {
            value(self.endpoints[0], t) >= 0.0
        } else if projection >= self.length {
            value(self.endpoints[1], t) >= 0.0
        } else if self.line_len == 1 {
            value(self.line[0], t) >= 0.0
        } else {
            value(self.line[0], t) * value(self.line[1], t) >= 0.0
        }
    }
}

/// A line or parabola, with its active point/interior-segment contacts.
/// Degenerate contact segments denote endpoints, not short supporting lines.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WidthAxis {
    center: [Point; 3],
    radius: Polynomial,
    squared_radius: bool,
    contacts: [(Point, Point); 2],
    range: (f64, f64),
}

impl WidthAxis {
    #[cfg(test)]
    pub fn between(first: (Point, Point), second: (Point, Point), bounds: BBox) -> Vec<Self> {
        let mut axes = Vec::with_capacity(9);
        Self::push_between(first, second, bounds, &mut |_| true, &mut axes);
        axes
    }

    pub(crate) fn push_between(
        first: (Point, Point),
        second: (Point, Point),
        bounds: BBox,
        accept: &mut impl FnMut([(Point, Point); 2]) -> bool,
        axes: &mut Vec<Self>,
    ) {
        let features = |(a, b)| {
            if a == b {
                ([(a, a), (a, a), (a, a)], 1)
            } else {
                ([(a, a), (b, b), (a, b)], 3)
            }
        };
        let (f1, n1) = features(first);
        let (f2, n2) = features(second);
        for &first in &f1[..n1] {
            for &second in &f2[..n2] {
                let (mut first, mut second) = (first, second);
                // Put the point first in point/line pairs.
                if first.0 != first.1 && second.0 == second.1 {
                    std::mem::swap(&mut first, &mut second);
                }
                let contacts = [first, second];
                if !accept(contacts) {
                    continue;
                }
                if first.0 == first.1 && second.0 == second.1 {
                    let across = second.0 - first.0;
                    let diameter = across.length();
                    if diameter > 0.0 {
                        let half = diameter / 2.0;
                        axes.push(Self {
                            center: [
                                first.0.midpoint(second.0),
                                perpendicular(across) / diameter,
                                Point::ZERO,
                            ],
                            radius: [half * half, 0.0, 1.0],
                            squared_radius: true,
                            contacts,
                            range: (-half, half),
                        });
                    }
                } else if first.0 == first.1 {
                    let along = (second.1 - second.0) / second.0.distance_to(second.1);
                    let foot = second.0 + along * dot(first.0 - second.0, along);
                    let height = first.0.distance_to(foot);
                    if height > numerical_error(bounds) {
                        let normal = (first.0 - foot) / height;
                        axes.push(Self {
                            center: [foot.midpoint(first.0), along, normal / (2.0 * height)],
                            radius: [height / 2.0, 0.0, 1.0 / (2.0 * height)],
                            squared_radius: false,
                            contacts,
                            range: (-height, height),
                        });
                    }
                } else {
                    let edges = contacts.map(|(a, b)| b - a);
                    let normals = contacts.map(|(a, b)| perpendicular(b - a) / a.distance_to(b));
                    // Each edge subtracts two coordinates. Propagate their
                    // numerical error through the unnormalized dot product;
                    // normalizing first would hide cancellation in short edges.
                    let edge_error = 2.0
                        * numerical_error(
                            BBox::spanning(first.0, first.1)
                                .union(BBox::spanning(second.0, second.1)),
                        );
                    let dot_error = edge_error * (edges[0].length() + edges[1].length())
                        + edge_error * edge_error;
                    for sign in [-1.0, 1.0] {
                        // Signed-distance equality fixes the contact angle on
                        // this branch. Right-angle line pairs never qualify.
                        if sign * dot(edges[0], edges[1]) >= -dot_error {
                            continue;
                        }
                        let normal = normals[0] - normals[1] * sign;
                        let norm2 = dot(normal, normal);
                        if norm2 == 0.0 {
                            continue;
                        }
                        let middle = bounds.center();
                        let offset = sign * dot(normals[1], first.0 - second.0);
                        let origin =
                            middle + normal * ((offset - dot(normal, middle - first.0)) / norm2);
                        let direction = perpendicular(normal) / norm2.sqrt();
                        let extent = bounds.min.distance_to(bounds.max) / 2.0;
                        axes.push(Self {
                            center: [origin, direction, Point::ZERO],
                            radius: [
                                dot(normals[0], origin - first.0),
                                dot(normals[0], direction),
                                0.0,
                            ],
                            squared_radius: false,
                            contacts,
                            range: (-extent, extent),
                        });
                    }
                }
            }
        }
    }

    fn at(self, t: f64) -> Point {
        self.center[0] + (self.center[1] + self.center[2] * t) * t
    }

    fn radius_at(self, t: f64) -> f64 {
        let r = value(self.radius, t);
        if self.squared_radius {
            r.max(0.0).sqrt()
        } else {
            r.abs()
        }
    }

    fn projection(self, origin: Point, direction: Point) -> Polynomial {
        [
            dot(self.center[0] - origin, direction),
            dot(self.center[1], direction),
            dot(self.center[2], direction),
        ]
    }

    fn bounds(self) -> BBox {
        let (start, end) = self.endpoints();
        let mut bounds = BBox::spanning(start, end);
        for (linear, quadratic) in [
            (self.center[1].x, self.center[2].x),
            (self.center[1].y, self.center[2].y),
        ] {
            if quadratic != 0.0 {
                bounds.include_point(
                    self.at((-linear / (2.0 * quadratic)).clamp(self.range.0, self.range.1)),
                );
            }
        }
        bounds
    }

    /// Bounds of all disks along the axis. The constructed radius functions
    /// are convex, so their maximum lies at an endpoint.
    fn disk_bounds(self, error: f64) -> BBox {
        let radius = self
            .radius_at(self.range.0)
            .max(self.radius_at(self.range.1));
        self.bounds().expand(radius + error)
    }

    /// Partition by every predicate root, keeping valid singleton intersections
    /// as well as intervals. Identically zero polynomials need no subdivision.
    fn clip(self, mut cuts: Vec<f64>, valid: impl Fn(f64, bool) -> bool) -> Vec<Self> {
        cuts.retain(|t| t.is_finite() && *t > self.range.0 && *t < self.range.1);
        cuts.extend([self.range.0, self.range.1]);
        cuts.sort_by(f64::total_cmp);
        cuts.dedup();
        let mut kept: Vec<Self> = Vec::new();
        let mut add = |start, end| {
            if let Some(last) = kept.last_mut()
                && last.range.1 == start
            {
                last.range.1 = end;
            } else {
                kept.push(Self {
                    range: (start, end),
                    ..self
                });
            }
        };
        for (index, &start) in cuts.iter().enumerate() {
            if valid(start, true) {
                add(start, start);
            }
            if let Some(&end) = cuts.get(index + 1)
                && valid(start.midpoint(end), false)
            {
                add(start, end);
            }
        }
        kept
    }

    pub fn clipped_radius(self, minimum: f64, maximum: f64) -> Vec<Self> {
        let mut cuts = Vec::new();
        for limit in [minimum, maximum] {
            for sign in [-1.0, 1.0] {
                let mut polynomial = self.radius;
                polynomial[0] -= if self.squared_radius {
                    limit * limit
                } else {
                    sign * limit
                };
                let (r, n) = roots(polynomial);
                cuts.extend_from_slice(&r[..n]);
            }
        }
        self.clip(cuts, |t, _| {
            (minimum..=maximum).contains(&self.radius_at(t))
        })
    }

    /// Squared distance to a point minus the squared common radius. Using
    /// a point contact cancels the fourth-degree terms of a parabola exactly.
    fn point_clearance(self, point: Point) -> Polynomial {
        if self.contacts[0].0 == self.contacts[0].1 {
            let contact = self.contacts[0].0;
            let delta = contact - point;
            [
                dot(delta, (self.center[0] - contact) * 2.0 + delta),
                2.0 * dot(delta, self.center[1]),
                2.0 * dot(delta, self.center[2]),
            ]
        } else {
            let delta = self.center[0] - point;
            let [r0, r1, _] = self.radius;
            [
                dot(delta, delta) - r0 * r0,
                2.0 * (dot(delta, self.center[1]) - r0 * r1),
                dot(self.center[1], self.center[1]) - r1 * r1,
            ]
        }
    }

    #[cfg(test)]
    pub(crate) fn in_region_fast(
        self,
        region: &PreparedRegion,
        boundary: &PreparedRegion,
        radius_cap: f64,
    ) -> Vec<Self> {
        self.in_region_indexed(region, boundary, None, radius_cap)
    }

    pub(crate) fn in_region_indexed(
        self,
        region: &PreparedRegion,
        boundary: &PreparedRegion,
        vertex_edges: Option<&VertexEdges>,
        radius_cap: f64,
    ) -> Vec<Self> {
        let bounds = self.bounds();
        if !bounds.intersects(region.bounds()) {
            return Vec::new();
        }
        let error = numerical_error(bounds.union(region.bounds()));
        // Narrow the parameter range to radii the downstream measurement can
        // keep before doing any contact-index or BVH work.
        let mut narrowed = self;
        if radius_cap.is_finite() {
            let Some(range) = narrowed.range_with_radius_below(radius_cap + error) else {
                return Vec::new();
            };
            narrowed.range = (narrowed.range.0.max(range.0), narrowed.range.1.min(range.1));
            if narrowed.range.0 > narrowed.range.1 {
                return Vec::new();
            }
            if !narrowed.bounds().intersects(region.bounds()) {
                return Vec::new();
            }
        }
        let cut_bounds = narrowed.disk_bounds(error);
        let original_box = self.disk_bounds(error);
        let mut constraints = Vec::with_capacity(8);
        // Apply finite-segment contact constraints first so degenerate or
        // out-of-range axes exit before touching the BVH for point cones.
        for (a, b) in self.contacts {
            if a != b {
                let length = a.distance_to(b);
                let projection = self.projection(a, (b - a) / length);
                let p0 = projection;
                let p1 = [length - projection[0], -projection[1], -projection[2]];
                for constraint in [p0, p1] {
                    constraints.push(constraint);
                    let mut guarded = constraint;
                    guarded[0] += 2.0 * error;
                    let Some(range) = Self::sublevel_hull(guarded, false, narrowed.range) else {
                        return Vec::new();
                    };
                    narrowed.range = range;
                }
            }
        }
        if !narrowed.bounds().intersects(region.bounds()) {
            return Vec::new();
        }
        for (a, b) in self.contacts {
            if a == b {
                let mut aborted = false;
                let mut apply_incident = |id: usize| {
                    if aborted {
                        return;
                    }
                    let (start, end) = boundary.segments[id];
                    let direction = if a == start {
                        end - start
                    } else if a == end {
                        start - end
                    } else {
                        return;
                    };
                    if !BBox::spanning(start, end).intersects(original_box) {
                        return;
                    }
                    let len = direction.length();
                    if len > 0.0 {
                        let constraint = self.projection(a, -direction / len);
                        constraints.push(constraint);
                        let mut guarded = constraint;
                        guarded[0] += 2.0 * error;
                        match Self::sublevel_hull(guarded, false, narrowed.range) {
                            Some(range) => narrowed.range = range,
                            None => aborted = true,
                        }
                    }
                };
                if let Some(index) = vertex_edges {
                    for &id in index.incident(a) {
                        apply_incident(id);
                    }
                } else {
                    boundary.for_each_segment_meeting(BBox::from_point(a), apply_incident);
                }
                if aborted {
                    return Vec::new();
                }
            }
        }
        if !narrowed.bounds().intersects(region.bounds()) {
            return Vec::new();
        }
        let clearance_bounds = narrowed.disk_bounds(error);
        // Reject impossible axes against the tight post-constraint box before
        // querying and allocating the wider `cut_bounds` source list.
        {
            let radius = narrowed
                .radius_at(narrowed.range.0)
                .max(narrowed.radius_at(narrowed.range.1));
            let guard = 8.0 * error * radius.max(1.0);
            let mut hull = narrowed.range;
            let mut rejected = false;
            boundary.for_each_segment_meeting(clearance_bounds, |id| {
                if rejected {
                    return;
                }
                let (a, b) = boundary.segments[id];
                let mut clearance = narrowed.point_clearance(a.midpoint(b));
                clearance[0] += guard;
                match Self::sublevel_hull(clearance, false, hull) {
                    Some(range) => hull = range,
                    None => rejected = true,
                }
            });
            if rejected {
                return Vec::new();
            }
        }
        let cut_sources = boundary.segments_meeting(cut_bounds).collect();
        narrowed.in_region_narrowed(region, error, cut_sources, constraints, clearance_bounds)
    }

    /// Hull of the `{t ∈ range}` sublevel set of a polynomial predicate.
    /// The hull is a superset, used only to drop provably useless spans.
    fn sublevel_hull(poly: Polynomial, le_zero: bool, range: (f64, f64)) -> Option<(f64, f64)> {
        let poly = if le_zero { poly } else { poly.map(|p| -p) };
        let (crossings_arr, crossings_len) = roots(poly);
        let crossings = &crossings_arr[..crossings_len];
        let mut points = [0.0; 4];
        let mut n = 2;
        points[0] = range.0;
        points[1] = range.1;
        for &t in crossings {
            if t > range.0 && t < range.1 {
                points[n] = t;
                n += 1;
            }
        }
        let pts = &mut points[..n];
        pts.sort_by(f64::total_cmp);
        let mut low = f64::INFINITY;
        let mut high = f64::NEG_INFINITY;
        let satisfies = |t| value(poly, t) <= 0.0;
        for &point in pts.iter() {
            if satisfies(point) || crossings.contains(&point) {
                low = low.min(point);
                high = high.max(point);
            }
        }
        for pair in pts.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if a != b && satisfies(a.midpoint(b)) {
                low = low.min(a);
                high = high.max(b);
            }
        }
        (low <= high).then_some((low, high))
    }

    /// Hull of the parameter range where the axis radius is at most `cap`.
    fn range_with_radius_below(&self, cap: f64) -> Option<(f64, f64)> {
        if self.squared_radius {
            // radius = sqrt(radius[0] + radius[1]*t + radius[2]*t^2).
            let mut poly = self.radius;
            poly[0] -= cap * cap;
            return Self::sublevel_hull(poly, true, self.range);
        }
        // radius = |radius[0] + radius[1]*t + radius[2]*t^2|: both sides.
        let mut upper = self.radius;
        upper[0] -= cap;
        let mut lower = self.radius;
        lower[0] += cap;
        let below = Self::sublevel_hull(upper, true, self.range)?;
        let above = Self::sublevel_hull(lower, false, self.range)?;
        Some((below.0.max(above.0), below.1.min(above.1)))
    }

    fn in_region_narrowed(
        mut self,
        region: &PreparedRegion,
        error: f64,
        cut_sources: Vec<(Point, Point)>,
        constraints: Vec<Polynomial>,
        clearance_bounds: BBox,
    ) -> Vec<Self> {
        // Small residues already reject centers cheaply. On large ones, any
        // point on a source wall must lie outside a valid disk. Guard these
        // necessary constraints beyond singleton slack, retaining every
        // original wall cut and final predicate after narrowing the search.
        if region.segments.len() >= cut_sources.len() || cut_sources.len() >= 8 {
            let radius = self
                .radius_at(self.range.0)
                .max(self.radius_at(self.range.1));
            // Converting positional slack to squared clearance costs 2rε.
            // Leave additional rounding headroom so a new hull endpoint
            // cannot itself establish a tolerated singleton.
            let guard = 8.0 * error * radius.max(1.0);
            let mut hull = self.range;
            for &(a, b) in &cut_sources {
                let mut clearance = self.point_clearance(a.midpoint(b));
                clearance[0] += guard;
                let Some(range) = Self::sublevel_hull(clearance, false, hull) else {
                    return Vec::new();
                };
                hull = range;
            }
            if region.segments.len() >= cut_sources.len() {
                self.range = hull;
            }
        }
        let (r_lo, r_hi) = self.range;
        let push_roots = |cuts: &mut Vec<f64>, p: Polynomial| {
            let (r, n) = roots(p);
            for &t in &r[..n] {
                if t > r_lo && t < r_hi {
                    cuts.push(t);
                }
            }
        };
        let mut cuts = Vec::with_capacity(constraints.len() * 2 + 16);
        for &polynomial in &constraints {
            push_roots(&mut cuts, polynomial);
        }
        push_roots(&mut cuts, self.radius);
        // Containment changes only when the center crosses a finite region
        // edge. Remote supporting lines do not introduce containment events.
        // Keep an error margin for tangencies at rounded range endpoints.
        region.for_each_segment_meeting(self.bounds().expand(error), |id| {
            let (a, b) = region.segments[id];
            push_roots(&mut cuts, self.projection(a, perpendicular(b - a)));
        });
        let mut clearance = Vec::with_capacity(cut_sources.len());
        let mut nearby = Vec::with_capacity(cut_sources.len());
        for &(a, b) in &cut_sources {
            let seg_bbox = BBox::spanning(a, b);
            let local = seg_bbox.intersects(clearance_bounds);
            if local {
                nearby.push((a, b, seg_bbox));
            }
            // These equalities hold by construction, including endpoint
            // contacts after their incident normal-cone constraints above.
            if self.contacts.iter().any(|&(p, q)| {
                (p == a && q == b) || (p == b && q == a) || (p == q && (p == a || p == b))
            }) {
                continue;
            }
            let length = a.distance_to(b);
            let direction = if length == 0.0 {
                Point::ZERO
            } else {
                (b - a) / length
            };
            let projection = self.projection(a, direction);
            push_roots(&mut cuts, projection);
            push_roots(
                &mut cuts,
                [projection[0] - length, projection[1], projection[2]],
            );
            if !local {
                continue;
            }
            let endpoints = [self.point_clearance(a), self.point_clearance(b)];
            push_roots(&mut cuts, endpoints[0]);
            push_roots(&mut cuts, endpoints[1]);
            let distance = self.projection(a, perpendicular(direction));
            let (line, line_len) = if self.squared_radius {
                (
                    [
                        [
                            distance[0] * distance[0] - self.radius[0],
                            2.0 * distance[0] * distance[1] - self.radius[1],
                            distance[1] * distance[1] - self.radius[2],
                        ],
                        [0.0; 3],
                    ],
                    1u8,
                )
            } else {
                // d²-r² = (d-r)(d+r); both factors are quadratic.
                (
                    [-1.0, 1.0]
                        .map(|sign| std::array::from_fn(|i| distance[i] + sign * self.radius[i])),
                    2u8,
                )
            };
            for &p in &line[..line_len as usize] {
                push_roots(&mut cuts, p);
            }
            clearance.push(SegmentClearance {
                bounds: seg_bbox,
                projection,
                length,
                endpoints,
                line,
                line_len,
            });
        }
        // Small residue boundaries reject centers cheaply. For large residues,
        // let a nearby wall reject the disk before paying for containment.
        let inside_first = region.segments.len() < nearby.len();
        self.clip(cuts, |t, isolated| {
            let center = self.at(t);
            // Exactly on an edge counts as inside whatever the winding rule
            // makes of it; rounding keeps such a point within `error` of the
            // edge's bounds.
            let inside = || {
                if region.winding(center) != 0 {
                    return true;
                }
                let mut on_edge = false;
                region.for_each_segment_meeting(BBox::from_point(center).expand(error), |id| {
                    if !on_edge {
                        let (a, b) = region.segments[id];
                        if dot(center - a, perpendicular(b - a)) == 0.0
                            && dot(center - a, center - b) <= 0.0
                        {
                            on_edge = true;
                        }
                    }
                });
                on_edge
            };
            if inside_first && !inside() {
                return false;
            }
            let radius = self.radius_at(t);
            let disk_bounds = BBox::from_point(center).expand(radius + error);
            let clear = if isolated {
                let vectors = self
                    .contacts
                    .map(|(a, b)| dist::point_segment(center, a, b).1 - center);
                radius > error
                    && constraints.iter().all(|&p| value(p, t) >= -error)
                    && dot(vectors[0], vectors[1])
                        < -error * (vectors[0].length() + vectors[1].length())
                    && nearby
                        .iter()
                        .filter(|&&(_, _, sb)| sb.intersects(disk_bounds))
                        .all(|&(a, b, _)| dist::point_segment(center, a, b).0 >= radius - error)
            } else {
                // Tolerant point checks must never certify an open interval:
                // its membership is constant only for these exact root predicates.
                radius > 0.0
                    && constraints.iter().all(|&p| value(p, t) >= 0.0)
                    && clearance.iter().all(|wall| wall.contains(t, disk_bounds))
            };
            clear && (inside_first || inside())
        })
    }

    pub fn endpoints(self) -> (Point, Point) {
        (self.at(self.range.0), self.at(self.range.1))
    }

    pub fn minimum(self) -> (Point, f64, Point, Point) {
        let mut candidates = vec![self.range.0, self.range.1];
        if self.radius[2] != 0.0 {
            candidates
                .push((-self.radius[1] / (2.0 * self.radius[2])).clamp(self.range.0, self.range.1));
        }
        if !self.squared_radius {
            let (r, n) = roots(self.radius);
            candidates.extend(
                r[..n]
                    .iter()
                    .copied()
                    .filter(|t| (self.range.0..=self.range.1).contains(t)),
            );
        }
        let t = candidates
            .into_iter()
            .min_by(|&a, &b| self.radius_at(a).total_cmp(&self.radius_at(b)))
            .unwrap();
        let center = self.at(t);
        let contacts = self
            .contacts
            .map(|(a, b)| dist::point_segment(center, a, b).1);
        (center, self.radius_at(t), contacts[0], contacts[1])
    }

    pub fn walls(self) -> [(Point, Point); 2] {
        let (start, end) = self.endpoints();
        self.contacts.map(|(a, b)| {
            (
                dist::point_segment(start, a, b).1,
                dist::point_segment(end, a, b).1,
            )
        })
    }

    pub fn polyline(self, tolerance_mm: f64) -> Vec<Point> {
        let mut points = vec![self.at(self.range.0)];
        let mut pending = vec![self.range];
        while let Some((start, end)) = pending.pop() {
            let middle = start.midpoint(end);
            // Exact maximum deviation of a quadratic from its chord.
            let deviation = self.center[2].length() * (end - start).powi(2) / 4.0;
            if deviation > tolerance_mm && middle != start && middle != end {
                pending.push((middle, end));
                pending.push((start, middle));
            } else {
                points.push(self.at(end));
            }
        }
        points
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::{ContourSet, Resolution};

    fn region() -> ContourSet {
        ContourSet::rectangle(
            BBox::new(Point::new(-2.0, -2.0), Point::new(2.0, 2.0)),
            Resolution::default(),
        )
    }

    fn validate(axis: WidthAxis, region: &ContourSet, boundary: &PreparedRegion) -> Vec<WidthAxis> {
        axis.in_region_fast(&region.prepare_query(), boundary, f64::INFINITY)
    }

    #[test]
    fn predicate_hull_keeps_singletons_and_endpoints() {
        assert_eq!(
            WidthAxis::sublevel_hull([1.0, -2.0, 1.0], true, (-3.0, 4.0)),
            Some((1.0, 1.0))
        );
        assert_eq!(
            WidthAxis::sublevel_hull([0.0, 1.0, 0.0], true, (0.0, 2.0)),
            Some((0.0, 0.0))
        );
        assert_eq!(
            WidthAxis::sublevel_hull([0.0, 1.0, 0.0], false, (-2.0, 0.0)),
            Some((0.0, 0.0))
        );
        assert_eq!(
            WidthAxis::sublevel_hull([1.0, 0.0, 1.0], true, (-3.0, 4.0)),
            None
        );
        for (poly, expected) in [([0.0, 1.0, 0.0], Some((0.0, 0.0))), ([1.0, 0.0, 0.0], None)] {
            assert_eq!(WidthAxis::sublevel_hull(poly, true, (0.0, 0.0)), expected);
        }
    }

    #[test]
    fn remote_wall_cuts_preserve_tolerated_singletons() {
        let point = (Point::new(0.0, 1.0), Point::new(0.0, 1.0));
        let wall = (Point::new(-0.0045, 0.0), Point::new(0.0045, 0.0));
        let occluder = (Point::new(-3.0, 1.0 - 1e-14), Point::new(3.0, 1.0 - 1e-14));
        let remote = (Point::new(0.0, 1.5), Point::new(1.0, 1.5));
        let region = region();
        let boundary = PreparedRegion::from_segments(vec![point, wall, occluder, remote], 0.0);
        let axes = WidthAxis::between(point, wall, region.bbox)
            .into_iter()
            .flat_map(|a| validate(a, &region, &boundary))
            .collect::<Vec<_>>();
        assert_eq!(axes.len(), 1);
        assert_eq!(axes[0].range, (0.0, 0.0));
        assert_eq!(axes[0].minimum().0, Point::new(0.0, 0.5));
        assert_eq!(axes[0].minimum().1, 0.5);

        // A cut just outside a finite contact still qualifies within the
        // existing singleton tolerance. Exact contact pruning would lose it.
        let wall = (Point::new(1e-14, 0.0), Point::new(0.0045, 0.0));
        let boundary = PreparedRegion::from_segments(vec![point, wall, occluder, remote], 0.0);
        let axis = WidthAxis::between(point, wall, region.bbox)
            .into_iter()
            .find(|a| a.contacts == [point, wall])
            .unwrap();
        // At cap=.75 the radius-only query still reaches the remote wall at
        // y=1.5; the contact-narrowed clearance box does not. Its projection
        // gives t=0, and the finite contact starts at t=1e-14. Neither root
        // may disappear, and no guarded hull endpoint may be added.
        for cap in [f64::INFINITY, 0.75] {
            let axes = axis.in_region_fast(&region.prepare_query(), &boundary, cap);
            assert_eq!(
                axes.iter().map(|a| a.range).collect::<Vec<_>>(),
                [(0.0, 0.0), (1e-14, 1e-14)],
                "radius cap {cap}"
            );
            for axis in axes {
                assert_eq!(axis.minimum().1, 0.5);
            }
        }
    }

    #[test]
    fn off_grid_parallel_walls_have_equal_radii() {
        let first = (Point::new(-3.0, 0.00037), Point::new(3.0, 0.00037));
        let second = (Point::new(-3.0, 0.00837), Point::new(3.0, 0.00837));
        let region = region();
        let boundary = PreparedRegion::from_segments(vec![first, second], 0.0);
        let axes = WidthAxis::between(first, second, region.bbox)
            .into_iter()
            .flat_map(|a| validate(a, &region, &boundary))
            .collect::<Vec<_>>();
        assert!(!axes.is_empty());
        for axis in axes {
            let (center, radius, first, second) = axis.minimum();
            assert!((radius - 0.004).abs() < 1e-12);
            assert!((center.y - 0.00437).abs() < 1e-12);
            assert!((center.distance_to(first) - radius).abs() < 1e-12);
            assert!((center.distance_to(second) - radius).abs() < 1e-12);
        }
    }

    #[test]
    fn oblique_bisectors_remain_equidistant_throughout_their_spans() {
        let transform = |p: Point| {
            Point::new(
                123.4567 + 0.6 * p.x - 0.8 * p.y,
                -98.7654 + 0.8 * p.x + 0.6 * p.y,
            )
        };
        let point = Point::new(0.0, 0.7);
        for (first, second) in [
            (
                (Point::new(-2.0, -0.3), Point::new(2.0, -0.1)),
                (Point::new(-2.0, 0.4), Point::new(2.0, 0.2)),
            ),
            (
                (point, point),
                (Point::new(-2.0, -0.1), Point::new(2.0, 0.2)),
            ),
            (
                (point, point),
                (Point::new(0.4, -0.3), Point::new(0.4, -0.3)),
            ),
        ] {
            let walls = [first, second].map(|(a, b)| (transform(a), transform(b)));
            let region = ContourSet::rectangle(
                BBox::from_point(transform(Point::ZERO)).expand(1.5),
                Resolution::default(),
            );
            let boundary = PreparedRegion::from_segments(walls.to_vec(), 0.0);
            let axes = WidthAxis::between(walls[0], walls[1], region.bbox)
                .into_iter()
                .flat_map(|a| validate(a, &region, &boundary))
                .collect::<Vec<_>>();
            assert!(!axes.is_empty());
            for axis in axes {
                for i in 0..=7 {
                    let t = axis.range.0 + (axis.range.1 - axis.range.0) * i as f64 / 7.0;
                    let center = axis.at(t);
                    let radius = axis.radius_at(t);
                    for (a, b) in walls {
                        assert!((dist::point_segment(center, a, b).0 - radius).abs() < 1e-10);
                    }
                }
            }
        }
    }

    #[test]
    fn a_shadowed_step_endpoint_cannot_establish_width() {
        // On the point/line parabola y=(h²-x²)/(2h), obtuse contacts require
        // y>0, but the adjoining vertical wall makes the point valid only
        // for y<=0. No vertex or span satisfies both conditions.
        let q = Point::ZERO;
        let wall = (Point::new(-1.0, 0.05), Point::new(1.0, 0.05));
        let boundary = PreparedRegion::from_segments(
            vec![wall, (q, Point::new(0.0, 0.05)), (q, Point::new(1.0, 0.0))],
            0.0,
        );
        let region = ContourSet::rectangle(
            BBox::new(Point::new(-0.2, -0.1), Point::new(0.2, 0.1)),
            Resolution::default(),
        );
        let axes = WidthAxis::between((q, q), wall, region.bbox);
        assert!(
            axes.into_iter()
                .flat_map(|a| validate(a, &region, &boundary))
                .next()
                .is_none()
        );
    }

    #[test]
    fn contact_query_treats_signed_zero_as_equal() {
        // `Point` equality treats `-0.0 == 0.0`; BVH point queries must too,
        // or a contact misses an incident segment while clearance skips it.
        let segments = vec![
            (Point::new(-0.0, 0.0), Point::new(1.0, 0.0)),
            (Point::new(0.0, -0.0), Point::new(0.0, 1.0)),
        ];
        let boundary = PreparedRegion::from_segments(segments, 0.0);
        for query in [Point::new(0.0, 0.0), Point::new(-0.0, -0.0)] {
            let mut ids = Vec::new();
            boundary.for_each_segment_meeting(BBox::from_point(query), |id| ids.push(id));
            ids.sort_unstable();
            assert_eq!(ids, vec![0, 1]);
        }
    }

    #[test]
    fn third_wall_clips_the_interior_not_just_endpoints() {
        let first = (Point::new(-3.0, -1.0), Point::new(3.0, -1.0));
        let second = (Point::new(-3.0, 1.0), Point::new(3.0, 1.0));
        let boundary = PreparedRegion::from_segments(
            vec![first, second, (Point::new(0.0, 0.5), Point::new(0.0, 0.6))],
            0.0,
        );
        let region = region();
        let axes = WidthAxis::between(first, second, region.bbox)
            .into_iter()
            .flat_map(|a| validate(a, &region, &boundary))
            .collect::<Vec<_>>();
        assert_eq!(axes.len(), 2);
        for axis in axes {
            let (start, end) = axis.endpoints();
            let nearer = start.x.abs().min(end.x.abs());
            assert!((nearer - 0.75_f64.sqrt()).abs() < 1e-12);
            assert!(start.x * end.x > 0.0);
        }
    }

    #[test]
    fn a_nearly_coincident_wall_cannot_validate_a_root_free_span() {
        let point = (Point::new(0.0, 1.0), Point::new(0.0, 1.0));
        let wall = (Point::new(-3.0, 0.0), Point::new(3.0, 0.0));
        let region = region();
        for displacement in [-1e-14, 0.0, 1e-8] {
            let third = (
                Point::new(-3.0, 1.0 + displacement),
                Point::new(3.0, 1.0 + displacement),
            );
            let boundary = PreparedRegion::from_segments(vec![point, wall, third], 0.0);
            let axes = WidthAxis::between(point, wall, region.bbox)
                .into_iter()
                .flat_map(|a| validate(a, &region, &boundary))
                .collect::<Vec<_>>();
            if displacement < 0.0 {
                assert!(axes.is_empty());
            } else {
                assert_eq!(axes.len(), 1);
                let (start, end) = axes[0].endpoints();
                assert!((start.x + displacement.sqrt()).abs() < 1e-10);
                assert!((end.x - displacement.sqrt()).abs() < 1e-10);
            }
            for axis in axes {
                // Checking only the minimum misses the original defect:
                // at t=.5 its reported radius .625 exceeded clearance .375.
                for fraction in [0.0, 0.25, 0.75, 1.0] {
                    let t = axis.range.0 + fraction * (axis.range.1 - axis.range.0);
                    assert!(
                        dist::point_segment(axis.at(t), third.0, third.1).0
                            >= axis.radius_at(t) - 1e-12
                    );
                }
            }
        }
    }

    #[test]
    fn parabola_measurement_is_independent_of_display_flattening() {
        let point = (Point::new(0.0, 1.0), Point::new(0.0, 1.0));
        let wall = (Point::new(-3.0, 0.0), Point::new(3.0, 0.0));
        let boundary = PreparedRegion::from_segments(vec![point, wall], 0.0);
        let region = region();
        let axes = WidthAxis::between(point, wall, region.bbox)
            .into_iter()
            .flat_map(|a| validate(a, &region, &boundary))
            .collect::<Vec<_>>();
        assert_eq!(axes.len(), 1);
        let axis = axes[0];
        assert!((axis.minimum().1 - 0.5).abs() < 1e-12);
        assert!(axis.polyline(0.001).len() > axis.polyline(0.1).len());
        let clipped = axis.clipped_radius(0.0, 0.625);
        assert_eq!(clipped.len(), 1);
        let (start, end) = clipped[0].endpoints();
        assert!((start.x + 0.5).abs() < 1e-12 && (end.x - 0.5).abs() < 1e-12);
        assert!((start.y - 0.625).abs() < 1e-12);
        // A genuinely nearest, barely obtuse pair is not discarded by a
        // significance-sized angular margin: t=.999 lies strictly inside.
        let center = axis.at(0.999);
        let region = ContourSet::rectangle(
            BBox::from_point(center).expand(1e-5),
            Resolution::default().with_tolerance(1e-7),
        );
        assert!(!validate(axis, &region, &boundary).is_empty());
    }
}
