//! One experimental mouse-bite attachment, not a panelizer or fracture model.
//!
//! See `mouse_bite/README.md` for dimensional provenance and coupon protocol.
//! All results inherit `attachment`'s bounded polygon-model guarantees. No
//! source-curve topology, manufacturing yield, or physical release is certified.

use super::attachment::{
    BoundaryId, BoundaryQuery, Decision, Obstacle, PolygonTopology, QueryError, QueryTolerance,
    check_footprint, material_after_break, validate_region,
};
use super::{
    AccuracyError, Affine2, ContourBuf, ContourSet, LineCap, PathCmd, Point, Resolution,
    StrokeStyle,
};

/// Opinionated, experimental shallow-intrusion adaptation of SparkFun's pattern.
/// Constants are millimeters. There are deliberately no strength-tuning knobs.
pub struct SparkFunShallow;

impl SparkFunShallow {
    pub const HOLE_DIAMETER_MM: f64 = 0.015 * 25.4;
    /// SparkFun's 25 mil and 5 µm more, so that hole centers rounded to the
    /// nanometer on export cannot bring a web below a 10 mil DFM limit.
    pub const PITCH_MM: f64 = 0.64;
    pub const NOMINAL_LIGAMENT_MM: f64 = Self::PITCH_MM - Self::HOLE_DIAMETER_MM;
    /// Our experimental adaptation, NOT a tested SparkFun recommendation.
    pub const OUTWARD_OFFSET_MM: f64 = 0.005 * 25.4;
    pub const NOMINAL_INTRUSION_MM: f64 = Self::HOLE_DIAMETER_MM / 2.0 - Self::OUTWARD_OFFSET_MM;
    pub const HOLE_COUNT: usize = 5;
    pub const NECK_WIDTH_MM: f64 = 2.0;
    pub const CUTTER_RADIUS_MM: f64 = 0.5;
}

/// Fully specified single attachment. `stock` is the material before routing;
/// `board` and `support` are disjoint connected subsets of it. The straight neck
/// joins the supplied boundary station to `support_anchor`, which must lie in
/// support. It is not a placement search. Witnesses must be interior material.
pub struct Attachment<'a> {
    pub stock: &'a ContourSet,
    pub board: &'a ContourSet,
    pub support: &'a ContourSet,
    pub boundary: BoundaryId,
    pub station_mm: f64,
    pub support_anchor: Point,
    pub board_witness: Point,
    pub tolerance: QueryTolerance,
}

/// Analytic circular unplated drill, independent of its flattened boolean mask.
#[derive(Debug, Clone, Copy)]
pub struct Npth {
    pub center: Point,
    pub diameter_mm: f64,
}

#[derive(Debug, Clone)]
pub struct TabGeometry {
    /// Final material after BOTH routing and drilling, including board/support.
    pub retained_substrate: ContourSet,
    /// Router removal alone; do not union drill masks into routed profiles.
    pub routed_removal: ContourSet,
    pub npth: Vec<Npth>,
    /// Full circular masks, including portions overlapping routed void.
    pub perforations: ContourSet,
    /// Open polygon path following the offset boundary, through every drill.
    /// This is a proposed fracture locus, NOT a predicted crack trajectory.
    pub break_path: ContourBuf,
    /// The straight bridge from the board boundary to the support anchor,
    /// before the cutter's fillets: what [`routed_void`] keeps out of a void.
    pub neck: ContourSet,
    /// Minimum all-pairs chord clearance, not arc pitch minus diameter on curves.
    pub minimum_ligament_mm: f64,
}

impl TabGeometry {
    /// Virtual removal along the entire supplied row. Width is an explicit
    /// geometric test probe, not a fracture-process parameter or router kerf.
    pub fn after_break(
        &self,
        probe_width_mm: f64,
        witnesses: &[Point],
        tolerance: QueryTolerance,
    ) -> Result<PolygonTopology, QueryError> {
        if !probe_width_mm.is_finite() || probe_width_mm <= 0.0 {
            return Err(QueryError::InvalidInput(
                "expected positive break probe width",
            ));
        }
        material_after_break(
            &self.retained_substrate,
            &stroke(
                &self.break_path,
                probe_width_mm,
                self.retained_substrate.resolution.strict(),
            )?,
            witnesses,
            tolerance,
        )
    }
}

/// What the router removes of `void`, the ideal gap between a board and the
/// material around it, where `necks` bridge it. The cutter's disk cannot reach
/// into the corners a neck makes with the void's walls, so the void is opened
/// by the cutter around the necks, leaving rounded shoulders beside them, and
/// follows its walls exactly everywhere else.
pub fn routed_void(void: &ContourSet, necks: &ContourSet) -> Result<ContourSet, AccuracyError> {
    let radius = SparkFunShallow::CUTTER_RADIUS_MM;
    let void = void.difference(necks)?;
    void.disk_open(radius)?
        .union(&void.difference(&necks.disk_dilate(2.0 * radius)?)?)
}

fn stroke(path: &ContourBuf, width: f64, resolution: Resolution) -> Result<ContourSet, QueryError> {
    let contours = super::path::stroke_to_fill(
        std::slice::from_ref(path),
        StrokeStyle::new(width, LineCap::Round),
        resolution.accuracy,
    )?
    .ok_or(QueryError::InvalidInput("expected positive stroke width"))?;
    Ok(ContourSet::from_filled_contours(&contours, resolution)?)
}

/// The portion of the offset boundary carrying the drill row, with its
/// vertices, and the drill centers. Consecutive centers sit one pitch apart
/// in a straight line rather than along the curve, so the web between holes
/// is the same on any curvature while the row still follows the boundary.
fn row(
    region: &ContourSet,
    query: &BoundaryQuery<'_>,
    boundary: BoundaryId,
    center: f64,
) -> Result<(ContourBuf, Vec<(f64, Point)>), QueryError> {
    let ring = &region.rings[boundary.ring];
    let perimeter = query.perimeter(boundary)?;
    let mut centers = vec![(center, query.site(boundary, center)?.point)];
    for direction in [1.0, -1.0] {
        let mut last = centers[0];
        for _ in 0..SparkFunShallow::HOLE_COUNT / 2 {
            last = chord_step(ring, perimeter, last, SparkFunShallow::PITCH_MM, direction)?;
            if direction > 0.0 {
                centers.push(last);
            } else {
                centers.insert(0, last);
            }
        }
    }
    let first = centers[0].0 - SparkFunShallow::CUTTER_RADIUS_MM;
    let length = centers[centers.len() - 1].0 + SparkFunShallow::CUTTER_RADIUS_MM - first;
    if length >= perimeter {
        return Err(QueryError::InvalidInput("attachment boundary too short"));
    }
    let mut stations = vec![0.0, length];
    let mut cumulative = 0.0;
    for (a, b) in super::region::ring_edges(ring) {
        let s = (cumulative - first).rem_euclid(perimeter);
        if s > 0.0 && s < length {
            stations.push(s);
        }
        cumulative += a.distance_to(b);
    }
    stations.extend(centers.iter().map(|(s, _)| s - first));
    stations.sort_by(f64::total_cmp);
    stations.dedup();
    let points = stations
        .into_iter()
        .map(|s| query.site(boundary, first + s).map(|site| site.point))
        .collect::<Result<Vec<_>, _>>()?;
    let mut cmds = vec![PathCmd::move_to(points[0])];
    cmds.extend(points[1..].iter().copied().map(PathCmd::line_to));
    Ok((
        ContourBuf::new(cmds).with_uncertainty(region.uncertainty_mm),
        centers,
    ))
}

/// Walk the ring from `from` in `direction` to the first point a straight
/// `chord` away from it, returning that point with its unwrapped station.
fn chord_step(
    ring: &[[f64; 2]],
    perimeter: f64,
    from: (f64, Point),
    chord: f64,
    direction: f64,
) -> Result<(f64, Point), QueryError> {
    let n = ring.len();
    let vertex = |i: usize| Point::new(ring[i % n][0], ring[i % n][1]);
    let mut stations = vec![0.0];
    for i in 0..n {
        stations.push(stations[i] + vertex(i).distance_to(vertex(i + 1)));
    }
    let forward = direction > 0.0;
    let s = match from.0.rem_euclid(perimeter) {
        0.0 if !forward => perimeter,
        s => s,
    };
    let mut edge = if forward {
        stations.partition_point(|&v| v <= s)
    } else {
        stations.partition_point(|&v| v < s)
    }
    .saturating_sub(1)
    .min(n - 1);
    let (mut station, mut point) = from;
    for _ in 0..=n {
        let end = if forward {
            vertex(edge + 1)
        } else {
            vertex(edge)
        };
        let segment = end - point;
        let length = segment.length();
        if length > 0.0 {
            // Leaving the circle of radius `chord` around the origin: the
            // larger root, since the walk starts inside it.
            let offset = point - from.1;
            let a = segment.x * segment.x + segment.y * segment.y;
            let b = 2.0 * (offset.x * segment.x + offset.y * segment.y);
            let c = offset.x * offset.x + offset.y * offset.y - chord * chord;
            let discriminant = b * b - 4.0 * a * c;
            if discriminant >= 0.0 {
                let t = (-b + discriminant.sqrt()) / (2.0 * a);
                if t > 0.0 && t <= 1.0 {
                    return Ok((station + direction * t * length, point + segment * t));
                }
            }
        }
        station += direction * length;
        point = end;
        edge = if forward { edge + 1 } else { edge + n - 1 } % n;
    }
    Err(QueryError::InvalidInput(
        "boundary too short for the drill row",
    ))
}

/// Build one tab. Unsupported geometry is an error, never a fallback pattern.
/// The caller remains responsible for complete obstacle/cutter access checks
/// in its actual panel workspace, not just this local construction.
pub fn build(input: Attachment<'_>) -> Result<TabGeometry, QueryError> {
    let query = BoundaryQuery::new(input.board, input.tolerance)?;
    validate_region(input.stock)?;
    validate_region(input.support)?;
    let site = query.site(input.boundary, input.station_mm)?;
    let interior = |region: &ContourSet, point: Point| {
        point.is_finite()
            && region
                .prepare_query()
                .signed_distance(point)
                .is_some_and(|d| {
                    d.mm < -input.tolerance.boundary_mm.max(d.uncertainty_mm)
                        - input.tolerance.numerical_mm
                })
    };
    let protected = input.board.union(input.support)?;
    // Operands that share an edge, as a frame clipped to its cell shares the
    // cell's, leave residue along it no thicker than the rounding of the
    // booleans that made it. Material is what survives eroding by the
    // caller's own tolerance.
    let slack =
        input.tolerance.boundary_mm.max(protected.uncertainty_mm) + input.tolerance.numerical_mm;
    let is_residue = |region: ContourSet| region.disk_erode(slack).map(|core| core.is_empty());
    let expected = [
        (
            input.board.connected_components().len() == 1,
            "expected one connected board",
        ),
        (
            input.support.connected_components().len() == 1,
            "expected one connected support",
        ),
        (
            is_residue(input.board.intersection(input.support)?)?,
            "expected disjoint board and support",
        ),
        (
            is_residue(protected.difference(input.stock)?)?,
            "expected board and support inside stock",
        ),
        (
            interior(input.support, input.support_anchor),
            "expected the support anchor inside support",
        ),
        (
            interior(input.board, input.board_witness),
            "expected the board witness inside the board",
        ),
    ];
    if let Some((_, message)) = expected.iter().find(|(holds, _)| !holds) {
        return Err(QueryError::InvalidInput(message));
    }
    // The neck runs from the site toward the anchor: the outline's normal on
    // a straight edge, the bisector across a corner.
    let outward =
        (input.support_anchor - site.point) / input.support_anchor.distance_to(site.point);
    let radius = SparkFunShallow::CUTTER_RADIUS_MM;
    let resolution = input.stock.resolution.strict().with_accuracy(
        input
            .stock
            .budget()
            .min(input.board.budget())
            .min(input.support.budget()),
    );
    let neck = stroke(
        &ContourBuf::new(vec![
            PathCmd::move_to(site.point - outward * radius),
            PathCmd::line_to(input.support_anchor),
        ])
        .with_uncertainty(input.board.uncertainty_mm),
        SparkFunShallow::NECK_WIDTH_MM,
        resolution,
    )?;
    let routed_removal = routed_void(&input.stock.difference(&protected)?, &neck)?;
    let undrilled = input.stock.difference(&routed_removal)?;

    // Offset the whole region first, rather than guessing normals on a curved
    // row or assigning straight-line pitch to the source curve's arc length.
    let offset = input
        .board
        .disk_dilate(SparkFunShallow::OUTWARD_OFFSET_MM)?;
    let offset_query = BoundaryQuery::new(&offset, input.tolerance)?;
    let target = site.point + outward * SparkFunShallow::OUTWARD_OFFSET_MM;
    let projection = offset_query
        .boundaries()
        .map(|id| offset_query.project(id, target))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .min_by(|a, b| a.distance.mm.total_cmp(&b.distance.mm))
        .ok_or(QueryError::InvalidInput("empty offset boundary"))?;
    let (break_path, centers) = row(
        &offset,
        &offset_query,
        projection.site.boundary,
        projection.site.station_mm,
    )?;
    let centers: Vec<Point> = centers.into_iter().map(|(_, p)| p).collect();
    let diameter = SparkFunShallow::HOLE_DIAMETER_MM;
    let minimum_ligament_mm = centers
        .iter()
        .enumerate()
        .flat_map(|(i, a)| {
            centers[i + 1..]
                .iter()
                .map(move |b| a.distance_to(*b) - diameter)
        })
        .fold(f64::INFINITY, f64::min);
    // The web between any two holes is a straight-line DFM distance and may
    // not fall below the pattern's nominal ligament, less the uncertainty.
    let boundary_band = input.tolerance.boundary_mm.max(offset.uncertainty_mm);
    if minimum_ligament_mm
        < SparkFunShallow::NOMINAL_LIGAMENT_MM - 2.0 * boundary_band - input.tolerance.numerical_mm
    {
        return Err(QueryError::InvalidInput(
            "drill web below the pattern's ligament",
        ));
    }
    let circle = super::shapes::circle(diameter)
        .unwrap()
        .with_uncertainty(offset.uncertainty_mm);
    let perforations = ContourSet::from_filled_contours(
        &centers
            .iter()
            .map(|&center| circle.clone().transformed(Affine2::translation(center)))
            .collect::<Vec<_>>(),
        resolution,
    )?;
    let npth = centers
        .iter()
        .map(|&center| Npth {
            center,
            diameter_mm: diameter,
        })
        .collect();
    // Only the board interface is perforated. Require the complete drill mask
    // to clear support, including both stored and caller-supplied uncertainty.
    if check_footprint(
        &perforations,
        &[Obstacle {
            id: "support",
            region: input.support,
        }],
        0.0,
        input.tolerance,
    )?
    .iter()
    .any(|check| check.decision != Decision::Admissible)
    {
        return Err(QueryError::InvalidInput(
            "perforations overlap support or clearance is unresolved",
        ));
    }
    let result = TabGeometry {
        retained_substrate: undrilled.difference(&perforations)?,
        routed_removal,
        npth,
        perforations,
        break_path,
        neck,
        minimum_ligament_mm,
    };
    // Check every inter-hole ligament as material, not merely positive spacing.
    let mut witnesses = vec![input.board_witness, input.support_anchor];
    witnesses.extend(centers.windows(2).map(|p| (p[0] + p[1]) / 2.0));
    let before = material_after_break(
        &result.retained_substrate,
        &ContourSet::empty(resolution),
        &witnesses,
        input.tolerance,
    )?;
    if before.components.len() != 1
        || (1..witnesses.len()).any(|i| before.connected(0, i) != Ok(Some(true)))
    {
        return Err(QueryError::InvalidInput(
            "attachment does not retain connected ligaments",
        ));
    }
    // Reject wraparound/oblique necks that bypass the finite row. This 2µm
    // virtual removal is only a polygon topology probe, not a fracture kerf.
    let after = result.after_break(0.002, &witnesses[..2], input.tolerance)?;
    if after.components.len() != 2 || after.connected(0, 1)? != Some(false) {
        return Err(QueryError::InvalidInput(
            "break row does not completely separate board and support in the polygon model",
        ));
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
