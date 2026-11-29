use super::*;
use crate::geom::{Affine2, ContourBuf, Paint, PathArena, PathCmd, shapes};

pub(super) fn res(tolerance_mm: f64) -> Resolution {
    Resolution::default().with_tolerance(tolerance_mm)
}

#[test]
fn indexed_union_keeps_holes_separated_islands_contacts_and_budgets() {
    let resolution = res(0.0);
    let rectangle = |x0, y0, x1, y1| ContourSet::rectangle(rect(x0, y0, x1, y1), resolution);
    let frame = rectangle(0.0, 0.0, 8.0, 6.0)
        .difference(&rectangle(1.0, 1.0, 7.0, 5.0))
        .unwrap();
    let regions = [
        frame,
        rectangle(2.0, 2.0, 3.0, 4.0),
        rectangle(2.2, 2.2, 2.6, 3.8),
        rectangle(8.0, 2.0, 10.0, 3.0),
        rectangle(7.0, 2.0, 9.0, 4.0),
        rectangle(10.000003, 2.0, 11.000003, 3.0),
    ];
    let boundaries = regions
        .iter()
        .map(ContourSet::prepare_query)
        .collect::<Vec<_>>();
    let (union, boundary) =
        ContourSet::union_partitioned(resolution, regions.iter().zip(&boundaries)).unwrap();
    assert!((union.area() - 30.0).abs() < 1e-9);
    assert_eq!(union.connected_components().len(), 3);
    // Analytic distances in the frame, hole, island, merged seam and tiny gap.
    for (point, expected) in [
        (Point::new(0.5, 3.0), -0.5),
        (Point::new(5.0, 3.0), 2.0),
        (Point::new(2.5, 3.0), -0.5),
        (Point::new(8.0, 3.0), -1.0),
        (Point::new(10.0000015, 2.5), 0.0000015),
        (Point::new(12.0, 2.5), 0.999997),
    ] {
        let actual = boundary.signed_distance(point).unwrap();
        assert!((actual.mm - expected).abs() < 1e-12, "{point:?}");
        assert_eq!(actual.uncertainty_mm, union.uncertainty_mm);
        assert_eq!(union.contains_point(point), expected < 0.0);
        assert_eq!(boundary.contains_regular_point(point), expected < 0.0);
    }
    let mut exhausted = rectangle(-4.0, -3.0, -2.0, -1.0);
    exhausted.uncertainty_mm = resolution.accuracy.max_error_mm();
    let boundary = exhausted.prepare_query();
    assert!(matches!(
        ContourSet::union_partitioned(resolution, [(&exhausted, &boundary)]),
        Err(AccuracyError::BudgetExceeded { .. })
    ));
}

#[test]
fn components_keep_nested_holes_islands_and_point_contacts() {
    // A long zigzag outer boundary with many holes, each holding an island.
    // The top's alternating 20/20.2 heights give area 40 * 30.1 = 1204.
    let mut outer = vec![[-20.0, -10.0], [20.0, -10.0]];
    outer.extend((0..=80).map(|i| [20.0 - f64::from(i) * 0.5, 20.0 + f64::from(i % 2) * 0.2]));
    let mut rings = vec![outer];
    for i in 0..12 {
        let x = -18.0 + f64::from(i) * 3.0;
        rings.push(vec![[x, 0.0], [x, 1.0], [x + 1.0, 1.0], [x + 1.0, 0.0]]);
        rings.push(vec![
            [x + 0.25, 0.25],
            [x + 0.75, 0.25],
            [x + 0.75, 0.75],
            [x + 0.25, 0.75],
        ]);
    }
    rings.extend([
        vec![[22.0, 1.0], [24.0, 1.0], [24.0, 2.0], [22.0, 2.0]],
        vec![[24.0, 2.0], [25.0, 2.0], [25.0, 4.0], [24.0, 4.0]],
    ]);
    let region = ContourSet::from_rings(rings, FillRule::NonZero, res(0.0)).unwrap();
    let components = region.connected_components();
    assert_eq!(components.len(), 15);
    let surrounding = components.iter().find(|c| c.area() > 4.0).unwrap();
    assert!((surrounding.area() - 1192.0).abs() < 1e-8);
    assert!((components.iter().map(ContourSet::area).sum::<f64>() - 1199.0).abs() < 1e-8);
    assert!(components.iter().all(|c| c.resolution == region.resolution && c.uncertainty_mm == region.uncertainty_mm));
    for i in 0..12 {
        let x = -18.0 + f64::from(i) * 3.0;
        assert!(!surrounding.contains_point(Point::new(x + 0.5, 0.5)));
        assert!(
            components
                .iter()
                .any(|c| c.contains_point(Point::new(x + 0.5, 0.5))
                    && (c.area() - 0.25).abs() < 1e-10)
        );
        assert!(!region.contains_point(Point::new(x + 0.1, 0.5)));
    }
}

#[test]
fn width_requires_a_disk_that_survives_boundary_uncertainty() {
    let mut region = ContourSet::rectangle(rect(0.0, 0.0, 1.0, 0.003), res(1e-6));
    assert!(
        !crate::geom::dfm::thin_features(&region, 0.127)
            .unwrap()
            .is_empty()
    );
    region.uncertainty_mm = 0.002;
    assert!(
        crate::geom::dfm::thin_features(&region, 0.127)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn prepared_width_queries_keep_short_edges_and_thresholds() {
    let mut region = ContourSet::from_regularized(
        vec![vec![
            [0.123, 5.125],
            [0.1230001, 5.125],
            [3.8, 5.125],
            [3.8, 5.128],
            [0.123, 5.128],
        ]],
        res(1e-6),
        0.0,
    );
    for limit in [0.0029, 0.0031] {
        let boundary = region.prepare_query();
        let pieces =
            crate::geom::dfm::thin_features_with_boundary(&region, limit, Some(&boundary)).unwrap();
        assert_eq!(pieces.len(), usize::from(limit > 0.003));
        if let Some(piece) = pieces.first() {
            assert!((piece.width.mm - 0.003).abs() < 1e-12);
        }
    }
    region.uncertainty_mm = 0.002;
    assert!(
        crate::geom::dfm::thin_features_with_boundary(
            &region,
            0.0031,
            Some(&region.prepare_query())
        )
        .unwrap()
        .is_empty()
    );
    region.uncertainty_mm = region.budget().max_error_mm().next_up();
    assert!(
        crate::geom::dfm::thin_features_with_boundary(
            &region,
            0.0031,
            Some(&region.prepare_query())
        )
        .is_err()
    );
}

#[test]
fn erosion_of_a_convex_polygon_does_not_spend_round_join_error() {
    let accuracy = GeometryAccuracy::new(1e-6).unwrap();
    let region = ContourSet::rectangle(rect(0.0, 0.0, 10.0, 10.0), Resolution::new(0.0, accuracy));
    let inset = region.disk_erode(1.0).unwrap();
    assert!((inset.area() - 64.0).abs() < 1e-8);
    assert!(inset.uncertainty_mm < 1e-9);
    assert!(region.disk_dilate(1.0).is_err());
}

#[test]
fn fixed_grid_coordinates_retain_the_supported_range() {
    // Sub-grid tie handling must not overflow before the final grid division.
    // Using a power-of-two grid makes these expected coordinates exact.
    let limit = 1_i64 << 50;
    let grid = 1.0 / 1024.0;
    for coordinate in [-limit, -limit + 1, limit - 1, limit] {
        assert_eq!(grid_coordinate(coordinate as f64 * grid, grid), coordinate);
    }
}

#[test]
fn fixed_grid_regularization_removes_sub_grid_geometry() {
    let rings = decompose_on_grid(
        vec![
            vec![
                [0.0004, 0.0004],
                [1.0004, 0.0004],
                [1.00049, 0.00049],
                [1.0004, 1.0004],
                [0.0004, 1.0004],
            ],
            vec![
                [2.0001, 0.0],
                [2.0004, 0.0],
                [2.0004, 0.0003],
                [2.0001, 0.0003],
            ],
        ],
        FillRule::NonZero,
        0.001,
        5000,
    )
    .unwrap();

    assert_eq!(rings.len(), 1);
    assert!((rings_area(&rings) - 1.0).abs() < 1e-9);
    for ring in &rings {
        for point in ring {
            assert!((point[0] * 1000.0 - (point[0] * 1000.0).round()).abs() < 1e-9);
            assert!((point[1] * 1000.0 - (point[1] * 1000.0).round()).abs() < 1e-9);
        }
        for (start, end) in ring
            .iter()
            .zip(ring.iter().cycle().skip(1))
            .take(ring.len())
        {
            assert!((start[0] - end[0]).hypot(start[1] - end[1]) >= 0.001);
        }
    }
}

/// Partial cells are the whole point: a sampled estimate would round each
/// of these to nothing or to everything.
#[test]
fn grid_coverage_measures_partly_covered_cells_exactly() {
    let square = block(0.5, 0.5, 2.5, 2.5);

    let coverage = square.grid_coverage(rect(0.0, 0.0, 3.0, 3.0), 3, 3);

    #[rustfmt::skip]
        let expected = [
            0.25, 0.5, 0.25,
            0.5,  1.0, 0.5,
            0.25, 0.5, 0.25,
        ];
    assert_eq!(coverage, expected);

    // Only what lies within the grid counts, on every side of it.
    let inner = square.grid_coverage(rect(1.0, 1.0, 2.0, 3.0), 1, 2);
    assert_eq!(inner, [1.0, 0.5]);
    let beside = square.grid_coverage(rect(3.0, 0.0, 5.0, 3.0), 2, 3);
    assert_eq!(beside, [0.0; 6]);
}

/// The measure every cell must reproduce: the ring clipped to the cell by
/// four half-planes, and the signed area of what is left.
fn grid_coverage_by_clipping(
    region: &ContourSet,
    bounds: BBox,
    columns: usize,
    rows: usize,
) -> Vec<f64> {
    fn clip(ring: &Ring, inside: impl Fn([f64; 2]) -> f64) -> Ring {
        let mut clipped = Ring::new();
        for index in 0..ring.len() {
            let start = ring[index];
            let end = ring[(index + 1) % ring.len()];
            let (from, to) = (inside(start), inside(end));
            if (from < 0.0) != (to < 0.0) {
                let step = from / (from - to);
                clipped.push([
                    start[0] + step * (end[0] - start[0]),
                    start[1] + step * (end[1] - start[1]),
                ]);
            }
            if to >= 0.0 {
                clipped.push(end);
            }
        }
        clipped
    }
    let width = bounds.width() / columns as f64;
    let height = bounds.height() / rows as f64;
    (0..rows)
        .flat_map(|row| (0..columns).map(move |column| (row, column)))
        .map(|(row, column)| {
            let left = bounds.min.x + column as f64 * width;
            let floor = bounds.min.y + row as f64 * height;
            let area: f64 = region
                .rings
                .iter()
                .map(|ring| {
                    let ring = clip(ring, |point| point[0] - left);
                    let ring = clip(&ring, |point| left + width - point[0]);
                    let ring = clip(&ring, |point| point[1] - floor);
                    ring_signed_area(&clip(&ring, |point| floor + height - point[1]))
                })
                .sum();
            area / (width * height)
        })
        .collect()
}

#[test]
fn grid_coverage_agrees_with_clipping_every_cell() {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = |scale: f64| {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 11) as f64 / (1_u64 << 53) as f64 * scale
    };
    let mut partial = 0;
    for case in 0..300 {
        // Star-shaped rings around random centres overlap, nest and leave
        // holes once regularized, and reach past the grid on every side.
        let rings = (0..1 + case % 4)
            .map(|_| {
                let (x, y, radius) = (next(10.0), next(10.0), 0.5 + next(6.0));
                let vertices = 3 + next(12.0) as usize;
                (0..vertices)
                    .map(|vertex| {
                        let angle = std::f64::consts::TAU * vertex as f64 / vertices as f64;
                        let reach = radius * (0.2 + next(0.8));
                        [x + reach * angle.cos(), y + reach * angle.sin()]
                    })
                    .collect()
            })
            .collect();
        let rule = [FillRule::NonZero, FillRule::EvenOdd][case % 2];
        let region = ContourSet::from_rings(rings, rule, res(0.0)).unwrap();
        let bounds = rect(1.0, 2.0, 9.0, 8.5);
        let (columns, rows) = (1 + case % 7, 1 + case % 5);
        let measured = region.grid_coverage(bounds, columns, rows);
        let expected = grid_coverage_by_clipping(&region, bounds, columns, rows);
        assert_eq!(measured.len(), expected.len());
        for (measured, expected) in measured.iter().zip(&expected) {
            assert!(
                (measured - expected).abs() <= 1e-12 * expected.abs().max(1.0),
                "case {case}: {measured} != {expected}"
            );
            // A boundary that only passes a cell by leaves no trace in it.
            assert!(
                *expected != 0.0 || *measured == 0.0,
                "case {case}: {measured}"
            );
            partial += usize::from((0.01..0.99).contains(expected));
        }
    }
    assert!(partial > 1000, "the fixture must cut through cells");
}

#[test]
fn filled_contour_region_is_winding_insensitive() {
    let clockwise = rectangle_contour(0.0, 0.0, 10.0, 5.0);
    let counter_clockwise =
        contour_from_vertices(&[[0.0, 5.0], [10.0, 5.0], [10.0, 0.0], [0.0, 0.0]]);

    let a = ContourSet::from_filled_contours(std::slice::from_ref(&clockwise), res(tol::REGION_MM))
        .unwrap();
    let b = ContourSet::from_filled_contours(
        std::slice::from_ref(&counter_clockwise),
        res(tol::REGION_MM),
    )
    .unwrap();
    let unioned =
        ContourSet::from_filled_contours(&[clockwise, counter_clockwise], res(tol::REGION_MM))
            .unwrap();

    assert!(!a.is_empty());
    assert!((a.area() - b.area()).abs() <= 1e-9);
    assert!((unioned.area() - 50.0).abs() <= 1e-6);
}

#[test]
fn containment_observes_boundaries_and_holes() {
    let outer = block(0.0, 0.0, 10.0, 10.0);
    let hole = block(4.0, 4.0, 6.0, 6.0);
    let region = outer.difference(&hole).unwrap();

    assert!(region.contains_point(Point::new(2.0, 2.0)));
    assert!(region.contains_point(Point::new(0.0, 5.0)));
    assert!(!region.contains_point(Point::new(5.0, 5.0)));
    // The boundary has the same tolerance wherever it lies, the edges of
    // the region's bounds included.
    let slack = region.tolerance() * 0.4;
    assert!(region.contains_point(Point::new(-slack, 5.0)));
    assert!(region.contains_point(Point::new(4.0 + slack, 5.0)));
    assert!(!region.contains_point(Point::new(-4.0 * slack, 5.0)));

    let boundary = region.prepare_query();
    for (subject, side) in [
        (block(1.0, 1.0, 3.0, 2.0), Some(true)),
        (block(4.2, 4.3, 5.7, 5.6), Some(false)),
        (block(5.5, 4.5, 6.5, 5.5), None),
        (block(3.0, 3.0, 7.0, 7.0), None),
        (block(12.0, 1.0, 13.0, 3.0), Some(false)),
        (block(6.0, 4.5, 7.0, 5.5), None),
        (ContourSet::empty(region.resolution), Some(false)),
    ] {
        assert_eq!(subject.side_of(&boundary), side, "{:?}", subject.bbox);
    }

    // Interleaved boundary-tree leaves can hold edges of several rings.
    // Ignoring only some crossings of a ring outside the query point would
    // give a false winding inside a hole or between disconnected islands.
    let region = region
        .union(&block(12.0, 1.0, 15.0, 3.0))
        .unwrap()
        .difference(&block(7.0, 7.0, 11.0, 11.0))
        .unwrap();
    let boundary = region.prepare_query();
    for x in -2..17 {
        for y in -2..12 {
            let point = Point::new(f64::from(x) + 0.25, f64::from(y) + 0.75);
            let expected = ((0.0..10.0).contains(&point.x)
                && (0.0..10.0).contains(&point.y)
                && !((4.0..6.0).contains(&point.x) && (4.0..6.0).contains(&point.y))
                && !(point.x >= 7.0 && point.y >= 7.0))
                || ((12.0..15.0).contains(&point.x) && (1.0..3.0).contains(&point.y));
            assert_eq!(boundary.winding(point) != 0, expected, "{point:?}");
            assert_eq!(
                boundary.contains_regular_point(point),
                expected,
                "{point:?}"
            );
            assert_eq!(
                boundary.signed_distance(point).unwrap().mm < 0.0,
                expected,
                "{point:?}"
            );
        }
    }
    // Tangent continuations and exact contacts need the half-open winding
    // convention; a zero cross product alone cannot choose the material side.
    for (point, inside) in [
        (Point::new(-1.0, 0.0), false),
        (Point::new(5.0, 0.0), true),
        (Point::new(0.0, 5.0), true),
        (Point::new(10.0, 5.0), false),
        (Point::new(5.0, 10.0), false),
        (Point::new(7.0 - 1e-10, 7.0 - 2e-10), true),
        (Point::new(7.0 + 1e-10, 7.0 + 2e-10), false),
        (Point::new(5.0, 5.0), false),
    ] {
        assert_eq!(boundary.contains_regular_point(point), inside, "{point:?}");
        assert_eq!(
            boundary
                .signed_distance(point)
                .unwrap()
                .mm
                .is_sign_negative(),
            inside,
            "{point:?}"
        );
    }
}

#[test]
fn regular_containment_keeps_tangent_crossings_and_nested_islands() {
    let hole = ContourSet::from_rings(
        vec![vec![[4.0, 2.0], [3.0, 4.0], [5.0, 4.0]]],
        FillRule::NonZero,
        res(0.0),
    )
    .unwrap();
    let region = block(0.0, 0.0, 9.0, 7.0)
        .difference(&hole)
        .unwrap()
        .union(&block(3.9, 2.9, 4.2, 3.3))
        .unwrap();
    let boundary = region.prepare_query();
    for (point, expected) in [
        (Point::new(6.0, 2.0), true),
        (Point::new(6.0, 4.0), true),
        (Point::new(4.0, 2.0 - 1e-9), true),
        (Point::new(4.0, 2.0 + 1e-9), false),
        (Point::new(4.0, 2.7), false),
        (Point::new(4.0, 3.1), true),
        (Point::new(4.3, 3.1), false),
        (Point::new(10.0, 2.0), false),
    ] {
        assert_eq!(
            boundary.contains_regular_point(point),
            expected,
            "{point:?}"
        );
    }
}

type ExpectedSpan = ((f64, f64), (f64, f64));

#[test]
fn batched_containment_survives_heights_that_differ_by_an_ulp() {
    let square = ContourSet::rectangle(
        BBox::new(Point::new(0.0, 0.0), Point::new(4.0, 4.0)),
        res(tol::REGION_MM),
    );
    // Two heights one ulp apart share a sweep line. The lower one lies
    // farther right, so height order is not x order along that line.
    let above = f64::from_bits(2.0_f64.to_bits() + 1);
    let points = [Point::new(6.0, 2.0), Point::new(2.0, above)];
    assert_eq!(square.contains_points_batch(&points), [false, true]);
}

fn assert_spans(actual: Vec<(Point, Point)>, expected: &[ExpectedSpan]) {
    assert_eq!(actual.len(), expected.len(), "{actual:?}");
    for ((start, end), &(from, to)) in actual.iter().zip(expected) {
        assert!(
            start.distance_to(Point::new(from.0, from.1)) <= 1e-8,
            "{actual:?}"
        );
        assert!(
            end.distance_to(Point::new(to.0, to.1)) <= 1e-8,
            "{actual:?}"
        );
    }
}

#[test]
fn segment_spans_preserve_holes_and_clip_to_the_query() {
    let outer = block(0.0, 0.0, 10.0, 10.0);
    let hole = block(4.0, 2.0, 6.0, 8.0);
    let ring = outer.difference(&hole).unwrap();

    assert_spans(
        ring.segment_spans(Point::new(-2.0, 5.0), Point::new(12.0, 5.0)),
        &[((0.0, 5.0), (4.0, 5.0)), ((6.0, 5.0), (10.0, 5.0))],
    );
    assert_spans(
        ring.segment_spans(Point::new(2.0, 5.0), Point::new(9.0, 5.0)),
        &[((2.0, 5.0), (4.0, 5.0)), ((6.0, 5.0), (9.0, 5.0))],
    );
}

#[test]
fn segment_spans_preserve_disconnected_and_concave_regions() {
    let left = block(0.0, 0.0, 2.0, 2.0);
    let concave = ContourSet::from_rings(
        vec![vec![
            [4.0, 0.0],
            [8.0, 0.0],
            [8.0, 1.0],
            [5.0, 1.0],
            [5.0, 2.0],
            [4.0, 2.0],
        ]],
        FillRule::NonZero,
        res(tol::REGION_MM),
    )
    .unwrap();
    assert_spans(
        left.union(&concave)
            .unwrap()
            .segment_spans(Point::new(-1.0, 1.5), Point::new(9.0, 1.5)),
        &[((0.0, 1.5), (2.0, 1.5)), ((4.0, 1.5), (5.0, 1.5))],
    );
}

#[test]
fn segment_spans_follow_reversed_arbitrary_direction() {
    let square = block(0.0, 0.0, 4.0, 4.0);
    assert_spans(
        square.segment_spans(Point::new(6.0, 6.0), Point::new(-2.0, -2.0)),
        &[((4.0, 4.0), (0.0, 0.0))],
    );
}

#[test]
fn segment_spans_include_boundary_but_not_tangencies() {
    let square = block(0.0, 0.0, 4.0, 4.0);
    assert_spans(
        square.segment_spans(Point::new(-1.0, 0.0), Point::new(3.0, 0.0)),
        &[((0.0, 0.0), (3.0, 0.0))],
    );
    assert!(
        square
            .segment_spans(Point::new(-1.0, 1.0), Point::new(1.0, -1.0))
            .is_empty()
    );
}

#[test]
fn segment_spans_survive_a_slope_of_one_ulp() {
    // Every midpoint lies within an ulp of one height, in descending x.
    let region = block(-5.0, 0.0, 5.0, 10.0);
    let above = f64::from_bits(5.0_f64.to_bits() + 1);
    assert_spans(
        region.segment_spans(Point::new(10.0, 5.0), Point::new(0.0, above)),
        &[((5.0, 5.0), (0.0, 5.0))],
    );
}

#[test]
fn segment_spans_keep_a_fifty_micron_gap_open() {
    let region = ContourSet::from_contours(
        &[
            shapes::circle(0.6).unwrap(),
            shapes::circle(0.2).unwrap(),
            shapes::circle(0.2)
                .unwrap()
                .transformed(Affine2::translation(Point::new(0.45, 0.0))),
        ],
        FillRule::EvenOdd,
        Resolution::new(1e-6, GeometryAccuracy::new(0.0001).unwrap()),
    )
    .unwrap();
    assert_spans(
        region.segment_spans(Point::new(-1.0, 0.0), Point::new(1.0, 0.0)),
        &[
            ((-0.3, 0.0), (-0.1, 0.0)),
            ((0.1, 0.0), (0.3, 0.0)),
            ((0.35, 0.0), (0.55, 0.0)),
        ],
    );
}

#[test]
fn segment_spans_omit_degenerate_and_sub_tolerance_intervals() {
    let square = ContourSet::rectangle(rect(0.0, 0.0, 4.0, 4.0), res(tol::EPSILON_MM));
    assert!(
        square
            .segment_spans(Point::new(1.0, 1.0), Point::new(1.0, 1.0))
            .is_empty()
    );
    assert!(
        square
            .segment_spans(Point::new(-1e-10, 2.0), Point::new(0.0, 2.0))
            .is_empty()
    );
    assert_spans(
        square.segment_spans(Point::new(-1e-5, 2.0), Point::new(1e-5, 2.0)),
        &[((0.0, 2.0), (1e-5, 2.0))],
    );
}

#[test]
fn offsets_collapse_curves_to_their_analytic_shapes() {
    use std::f64::consts::PI;
    let resolution = Resolution::default().with_accuracy(GeometryAccuracy::new(0.00025).unwrap());
    let prepare = |contours: &[ContourBuf], fill_rule| {
        ContourSet::from_contours(contours, fill_rule, resolution).unwrap()
    };
    let assert_area = |region: ContourSet, expected: f64, perimeter: f64| {
        let tolerance = region.uncertainty_mm * perimeter + 1e-9;
        assert!(
            (region.area() - expected).abs() <= tolerance,
            "{} vs {expected} within {tolerance}",
            region.area()
        );
    };
    let pad = prepare(
        &[shapes::rounded_rect(0.56, 0.62, 0.15, shapes::ALL_CORNERS).unwrap()],
        FillRule::NonZero,
    );
    // Eroding by a corner's radius or more leaves the sharp inner rectangle.
    for d in [0.15, 0.2] {
        let (w, h) = (0.56 - 2.0 * d, 0.62 - 2.0 * d);
        assert_area(pad.disk_erode(d).unwrap(), w * h, 2.0 * (w + h));
    }
    // A disk narrower than the erosion vanishes, and a hole narrower than
    // the dilation fills.
    let circle = prepare(&[shapes::circle(0.65).unwrap()], FillRule::NonZero);
    assert!(circle.disk_erode(0.35).unwrap().is_empty());
    let washer = prepare(
        &[shapes::circle(2.0).unwrap(), shapes::circle(0.65).unwrap()],
        FillRule::EvenOdd,
    );
    assert_area(
        washer.disk_dilate(0.35).unwrap(),
        PI * 1.35 * 1.35,
        2.0 * PI * 1.35,
    );
    // A slotted washer's bore turns through more than half a circle, so the
    // dilation that closes it must not leave its centre open.
    let slot = shapes::rect(1.2, 0.25)
        .unwrap()
        .transformed(Affine2::translation(Point::new(0.6, 0.0)));
    let closed = washer
        .difference(&prepare(&[slot], FillRule::NonZero))
        .unwrap()
        .disk_dilate(0.5)
        .unwrap();
    assert_eq!(closed.ring_count(), 1);
    assert!(closed.contains_point(Point::ZERO));
}

#[test]
fn dilation_fills_a_reentrant_notch_to_the_disk_radius() {
    // The notch walls turn 120 degrees at its tip, 30 degrees off vertical,
    // so a point `t` above the tip on the bisector lies `t / 2` from both.
    let w = 5.0 * 30f64.to_radians().tan();
    let notched = ContourSet::from_rings(
        vec![vec![
            [0.0, 0.0],
            [10.0, 0.0],
            [10.0, 10.0],
            [5.0 + w, 10.0],
            [5.0, 5.0],
            [5.0 - w, 10.0],
            [0.0, 10.0],
        ]],
        FillRule::NonZero,
        res(tol::REGION_MM),
    )
    .unwrap();
    let dilated = notched.disk_dilate(1.0).unwrap();
    assert!(dilated.contains_point(Point::new(5.0, 6.8)));
    assert!(!dilated.contains_point(Point::new(5.0, 7.2)));
}

#[test]
fn erodes_outer_boundaries_and_expands_holes() {
    let outer = block(0.0, 0.0, 10.0, 10.0);
    let hole = block(4.0, 4.0, 6.0, 6.0);

    let eroded = outer.difference(&hole).unwrap().disk_erode(0.5).unwrap();

    assert!((eroded.bbox.min.x - 0.5).abs() <= 1e-9);
    assert!((eroded.bbox.min.y - 0.5).abs() <= 1e-9);
    assert!((eroded.bbox.max.x - 9.5).abs() <= 1e-9);
    assert!((eroded.bbox.max.y - 9.5).abs() <= 1e-9);
    let area = eroded.area();
    assert!(
        (area - 72.214601837).abs() <= 2e-2,
        "unexpected eroded area {area}"
    );

    for (width, height) in [(6.0, 2.0), (2.0, 6.0)] {
        let narrow = block(0.0, 0.0, width, height);
        assert!((narrow.disk_erode(0.9).unwrap().area() - 0.84).abs() < 1e-9);
        assert!(narrow.disk_erode(1.1).unwrap().is_empty());
    }
}

#[test]
fn disk_opening_rounds_corners_and_stays_inside_source() {
    let region = block(0.0, 0.0, 10.0, 10.0);

    let opened = region.disk_open(0.5).unwrap();

    assert!(opened.difference(&region).unwrap().is_empty());
    assert!((opened.bbox.min.x - 0.0).abs() <= 1e-9);
    assert!((opened.bbox.min.y - 0.0).abs() <= 1e-9);
    assert!((opened.bbox.max.x - 10.0).abs() <= 1e-9);
    assert!((opened.bbox.max.y - 10.0).abs() <= 1e-9);
    assert!((opened.area() - (99.0 + std::f64::consts::PI / 4.0)).abs() <= 2e-2);
}

#[test]
fn disk_opening_removes_sub_diameter_slivers_and_small_islands() {
    let body = block(0.0, 0.0, 10.0, 10.0);
    let sliver = block(12.0, 0.0, 20.0, 0.8);
    let island = block(22.0, 0.0, 22.8, 0.8);
    let region = body.union(&sliver).unwrap().union(&island).unwrap();

    let opened = region.disk_open(0.5).unwrap();

    assert_eq!(opened.connected_components().len(), 1);
    assert!(opened.intersection(&body).unwrap().area() > 99.0);
    assert!(opened.intersection(&sliver).unwrap().is_empty());
    assert!(opened.intersection(&island).unwrap().is_empty());
}

#[test]
fn disk_opening_is_idempotent_within_offset_tolerance() {
    let outer = block(0.0, 0.0, 10.0, 10.0);
    let notch = block(4.0, 8.0, 6.0, 10.0);
    let region = outer.difference(&notch).unwrap();

    let once = region.disk_open(0.5).unwrap();
    let twice = once.disk_open(0.5).unwrap();
    let symmetric_difference = once
        .difference(&twice)
        .unwrap()
        .union(&twice.difference(&once).unwrap())
        .unwrap();

    assert!(
        symmetric_difference.area() <= 2e-2,
        "opening changed by {:.9} mm² on repetition",
        symmetric_difference.area()
    );
}

#[test]
fn disk_closing_fills_only_sub_diameter_gaps_and_stays_outside_source() {
    let left = block(0.0, 0.0, 4.0, 10.0);
    for (gap_end, filled) in [(4.8, true), (5.2, false)] {
        let right = block(gap_end, 0.0, 10.0, 10.0);
        let region = left.union(&right).unwrap();

        let closed = region.disk_close(0.5).unwrap();
        let middle = block(4.0, 1.0, gap_end, 9.0);

        assert!(region.difference(&closed).unwrap().is_empty());
        let bridge = closed.intersection(&middle).unwrap();
        assert_eq!(bridge.area() > 6.3, filled);
        assert_eq!(bridge.is_empty(), !filled);
    }
}

#[test]
fn disk_gap_violations_report_close_distinct_components() {
    let left = block(0.0, 0.0, 4.0, 10.0);
    let close = block(4.8, 0.0, 10.0, 10.0);
    let wide = block(5.2, 0.0, 10.0, 10.0);

    let close_violations = left
        .union(&close)
        .unwrap()
        .disk_gap_violations(0.5)
        .unwrap();
    let wide_violations = left.union(&wide).unwrap().disk_gap_violations(0.5).unwrap();

    assert!(close_violations.area() > 1.5);
    assert!(wide_violations.is_empty());
    assert!(left.disk_gap_violations(0.5).unwrap().is_empty());
}

#[test]
fn disk_gap_regularization_sweeps_a_void_thinner_than_the_axis_stroke() {
    // A 3 µm gap is two-sided but too thin to carry a medial-axis stroke;
    // the whole-component sweep must still make progress instead of
    // stalling into an error.
    let left = block(0.0, 0.0, 5.0, 6.0);
    let right = block(5.003, 0.0, 10.0, 6.0);
    let region = left.union(&right).unwrap();
    assert!(!region.disk_gap_violations(0.5).unwrap().is_empty());

    let regularization = region.disk_regularize_gaps(0.5, 0.5, 0.025).unwrap();

    assert!(
        regularization
            .kept
            .disk_gap_violations(0.5)
            .unwrap()
            .is_empty()
    );
    assert!(regularization.removed.area() > 0.0);
}

#[test]
fn disk_gap_violations_exclude_isolated_void_corners() {
    let outer = block(0.0, 0.0, 10.0, 10.0);
    let wide_hole = block(3.0, 3.0, 7.0, 7.0);
    let region = outer.difference(&wide_hole).unwrap();
    let raw_closing_residual = region.disk_close(0.5).unwrap().difference(&region).unwrap();

    assert!(raw_closing_residual.area() > 0.1);
    assert!(region.disk_gap_violations(0.5).unwrap().is_empty());
}

#[test]
fn disk_gap_regularization_rejects_invalid_scales() {
    let region = block(0.0, 0.0, 10.0, 10.0);

    assert!(region.disk_regularize_gaps(0.0, 0.5, 0.025).is_err());
    assert!(region.disk_regularize_gaps(0.5, f64::NAN, 0.025).is_err());
    assert!(region.disk_regularize_gaps(0.5, 0.5, -0.025).is_err());
}

#[test]
fn disk_gap_regularization_widens_a_gap_thinner_than_the_guard() {
    let left = block(0.0, 0.0, 4.0, 10.0);
    let right = block(4.01, 0.0, 10.0, 10.0);
    let region = left.union(&right).unwrap();

    let before = region.disk_gap_violations(0.5).unwrap();
    let result = region.disk_regularize_gaps(0.5, 0.5, 0.025).unwrap();

    assert!(before.area() > 0.05);
    assert!(before.disk_open(0.025).unwrap().is_empty());
    assert!(result.removed.area() > 0.0);
    assert!(result.kept.disk_gap_violations(0.5).unwrap().is_empty());
}

#[test]
fn disk_gap_regularization_trims_a_close_pair_locally() {
    let left = block(0.0, 0.0, 10.0, 10.0);
    let right = block(10.8, 0.0, 20.8, 10.0);
    let distant = block(24.0, 0.0, 30.0, 10.0);
    let region = left.union(&right).unwrap().union(&distant).unwrap();

    let result = region.disk_regularize_gaps(0.5, 0.5, 0.025).unwrap();

    assert_eq!(result.kept.connected_components().len(), 3);
    assert!(result.kept.difference(&region).unwrap().is_empty());
    assert!(
        result.removed.area() < 4.0,
        "removed {:.9} mm²",
        result.removed.area()
    );
    assert!(result.removed.intersection(&distant).unwrap().area() <= 0.25);
    assert!(result.kept.disk_gap_violations(0.5).unwrap().is_empty());
}

#[test]
fn disk_gap_regularization_trims_mouse_bite_corners_without_artifacts() {
    // Drilled holes beside the rounded corners of a routed board, as
    // mouse-bite tabs leave them. Each corner needs a trim, and one needs a
    // second. Reopening the whole region on every trim, or keeping the
    // sub-tolerance vertex clusters an opening leaves where it retraces its
    // source, made the boundary compound and the closing find artifact gaps
    // beside every cut, until an offset ran out of memory on a production
    // panel.
    let resolution = Resolution::new(0.001, GeometryAccuracy::new(0.05).unwrap());
    let at = |contour: ContourBuf, [x, y]: [f64; 2]| {
        contour.transformed(Affine2::translation(Point::new(x, y)))
    };
    let board = shapes::rounded_rect(20.0, 20.0, 1.5, shapes::ALL_CORNERS).unwrap();
    let mut voids = vec![at(board, [20.0, 20.0])];
    for center in [[9.7, 12.8], [30.21, 12.89], [12.8, 30.3], [27.35, 30.36]] {
        voids.push(at(shapes::circle(2.5).unwrap(), center));
    }
    let voids = ContourSet::from_contours(&voids, FillRule::NonZero, resolution).unwrap();
    let region = ContourSet::rectangle(rect(0.0, 0.0, 40.0, 40.0), resolution)
        .difference(&voids)
        .unwrap()
        .disk_open(0.5)
        .unwrap();
    let vertices = |region: &ContourSet| region.rings().map(<[_]>::len).sum::<usize>();

    let result = region.disk_regularize_gaps(0.5, 0.5, 0.025).unwrap();

    assert!(result.kept.disk_gap_violations(0.5).unwrap().is_empty());
    assert!(result.kept.difference(&region).unwrap().is_empty());
    assert!(
        result.removed.area() < 2.4,
        "removed {:.9} mm²",
        result.removed.area()
    );
    assert!(
        2 * vertices(&result.kept) <= 3 * vertices(&region),
        "{} vertices from {}",
        vertices(&result.kept),
        vertices(&region)
    );
}

#[test]
fn disk_gap_regularization_is_symmetric_at_a_three_way_conflict() {
    let lower_left = block(0.0, 0.0, 4.0, 4.0);
    let lower_right = block(4.8, 0.0, 8.8, 4.0);
    let upper = block(2.4, 4.8, 6.4, 8.8);
    let region = lower_left
        .union(&lower_right)
        .unwrap()
        .union(&upper)
        .unwrap();

    let result = region.disk_regularize_gaps(0.5, 0.5, 0.025).unwrap();

    assert_eq!(result.kept.connected_components().len(), 3);
    for source in [&lower_left, &lower_right, &upper] {
        assert!(result.kept.intersection(source).unwrap().area() > 13.0);
    }
    let violations = result.kept.disk_gap_violations(0.5).unwrap();
    assert!(
        violations.is_empty(),
        "remaining void-gap violation area {:.9} mm²",
        violations.area(),
    );
}

#[test]
fn disk_gap_regularization_widens_a_same_component_hairpin() {
    let outer = block(0.0, 0.0, 10.0, 10.0);
    let narrow_notch = block(4.6, 3.0, 5.4, 10.0);
    let hairpin = outer.difference(&narrow_notch).unwrap();

    let before = hairpin.disk_gap_violations(0.5).unwrap();
    let result = hairpin.disk_regularize_gaps(0.5, 0.5, 0.025).unwrap();
    let after = result.kept.disk_gap_violations(0.5).unwrap();

    assert_eq!(hairpin.connected_components().len(), 1);
    assert!(before.area() > 1.0);
    assert!(result.removed.area() > 1.0);
    assert!(
        after.is_empty(),
        "remaining hairpin gap {:.9} mm²",
        after.area()
    );
}

#[test]
fn disk_gap_regularization_fits_a_tolerance_coarser_than_its_budget() {
    // Significance and accuracy are independent: cleaning up a trim must
    // not spend a tolerance the budget cannot afford.
    let resolution = Resolution::new(0.02, GeometryAccuracy::new(0.01).unwrap());
    let outer = ContourSet::rectangle(rect(0.0, 0.0, 10.0, 10.0), resolution);
    let notch = ContourSet::rectangle(rect(4.6, 3.0, 5.4, 10.0), resolution);
    let hairpin = outer.difference(&notch).unwrap();

    let result = hairpin.disk_regularize_gaps(0.5, 0.5, 0.0025).unwrap();

    assert!(result.removed.area() > 1.0);
    assert!(result.kept.disk_gap_violations(0.5).unwrap().is_empty());
}

#[test]
fn disk_gap_regularization_widens_a_narrow_internal_void() {
    let outer = block(0.0, 0.0, 10.0, 10.0);
    let narrow_hole = block(4.6, 3.0, 5.4, 7.0);
    let region = outer.difference(&narrow_hole).unwrap();

    let before = region.disk_gap_violations(0.5).unwrap();
    let result = region.disk_regularize_gaps(0.5, 0.5, 0.025).unwrap();
    let after = result.kept.disk_gap_violations(0.5).unwrap();

    assert!(before.area() > 3.0);
    assert!(result.removed.area() > 1.0);
    assert!(result.kept.contains_point(Point::new(2.0, 5.0)));
    assert!(
        after.is_empty(),
        "remaining internal-void gap {:.9} mm²",
        after.area(),
    );
}

#[test]
fn offsets_read_through_sub_tolerance_vertex_clusters() {
    // A nanometre zigzag on one edge, as an overlay leaves where it resolves
    // near-coincident boundaries. Offset edge by edge, every vertex of it
    // joins through a full-radius spike or arc in an arbitrary direction,
    // which cost a production panel minutes and gigabytes per closing.
    let mut ring = vec![[0.0, 0.0]];
    ring.extend((0..200).map(|k| [5.0 + k as f64 * 1e-8, if k % 2 == 0 { 1e-6 } else { -1e-6 }]));
    ring.extend([[10.0, 0.0], [10.0, 10.0], [0.0, 10.0]]);
    let zigzag = ContourSet::from_regularized(vec![ring], res(tol::REGION_MM), 0.0);
    let square = block(0.0, 0.0, 10.0, 10.0);
    let vertices = |region: &ContourSet| region.rings().map(<[_]>::len).sum::<usize>();

    for (offset, expected) in [
        (
            zigzag.disk_erode(0.5).unwrap(),
            square.disk_erode(0.5).unwrap(),
        ),
        (
            zigzag.disk_dilate(0.5).unwrap(),
            square.disk_dilate(0.5).unwrap(),
        ),
    ] {
        assert!(
            vertices(&offset) <= vertices(&expected) + 2,
            "{} vertices where a clean edge offsets to {}",
            vertices(&offset),
            vertices(&expected)
        );
        assert!(offset.difference(&expected).unwrap().area() <= 1e-6);
        assert!(expected.difference(&offset).unwrap().area() <= 1e-6);
    }
}

#[test]
fn dilation_shrinks_but_preserves_a_large_hole() {
    let outer = block(0.0, 0.0, 10.0, 10.0);
    let hole = block(3.0, 3.0, 7.0, 7.0);

    let dilated = outer.difference(&hole).unwrap().disk_dilate(0.5).unwrap();
    let expected_hole = block(3.5, 3.5, 6.5, 6.5);

    assert!(dilated.intersection(&expected_hole).unwrap().is_empty());
    let area = dilated.area();
    assert!(
        (area - 111.785398163).abs() <= 2e-2,
        "unexpected dilated area {area}"
    );
}

#[test]
fn union_contains_both_regions_when_a_hole_overlaps_filled_material() {
    let outer = block(0.0, 0.0, 10.0, 10.0);
    let hole = block(3.0, 3.0, 7.0, 7.0);
    let frame = outer.difference(&hole).unwrap();
    let plug = block(4.0, 4.0, 6.0, 6.0);

    let union = frame.union(&plug).unwrap();

    assert!(frame.difference(&union).unwrap().is_empty());
    assert!(plug.difference(&union).unwrap().is_empty());
    assert!((union.area() - 88.0).abs() <= 1e-6);
}

#[test]
fn regularization_preserves_wound_star_fill() {
    // A pentagram has consistent local turns but winds twice. Treating it
    // as a simple convex ring would fill its EvenOdd central hole.
    let star = vec![
        [0.0, 3.0],
        [-2.0, -3.0],
        [3.0, 1.0],
        [-3.0, 1.0],
        [2.0, -3.0],
    ];
    for fill in [FillRule::NonZero, FillRule::EvenOdd] {
        let region = ContourSet::from_rings(vec![star.clone()], fill, res(0.0)).unwrap();
        assert_eq!(
            region.contains_point(Point::ZERO),
            fill == FillRule::NonZero
        );
        assert!(region.contains_point(Point::new(0.0, 2.5)));
        assert!(!region.contains_point(Point::new(2.8, 2.5)));
    }
}

#[test]
fn large_rectangle_unions_preserve_holes_islands_and_narrow_gaps() {
    let rectangle = |x0, y0, x1, y1| vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
    let rings = vec![
        rectangle(0.0, 0.0, 1.0, 7.0),
        rectangle(0.0, 0.0, 9.0, 2.0),
        rectangle(0.0, 6.0, 9.0, 7.0),
        rectangle(8.0, 0.0, 9.0, 7.0),
        rectangle(3.0, 3.0, 4.0, 4.0),
        rectangle(3.0, 4.01, 4.0, 5.0),
    ];
    for copies in [7_990, 8_010] {
        let mut repeated = rings.clone();
        repeated.extend(std::iter::repeat_n(rings[0].clone(), copies));
        let union = ContourSet::from_rings(repeated, FillRule::NonZero, res(1e-6)).unwrap();
        assert!((union.area() - 36.99).abs() < 1e-7);
        assert_eq!(union.ring_count(), 4);
        assert!(union.contains_point(Point::new(0.5, 3.0)));
        assert!(union.contains_point(Point::new(3.5, 3.5)));
        assert!(!union.contains_point(Point::new(6.0, 3.0)));
        assert!(!union.contains_point(Point::new(3.5, 4.005)));
    }

    // Nearby vertices can kink a rectangle during on-edge splitting. Adding
    // distant duplicate material must not change those winding pockets. Two
    // overlapping positive covers must retain their multiplicity around a
    // negative pocket; zero significance keeps even that tiny hole visible.
    let mut kinked = rings;
    kinked.extend([
        rectangle(5.0, 3.0, 6.0, 4.0),
        rectangle(6.0 - 2e-7, 3.0 + 7e-7, 6.12, 3.2),
        rectangle(6.0 - 7e-7, 3.0 + 2e-7, 6.05, 3.3),
        rectangle(5.9, 2.9, 6.1, 3.1),
        rectangle(5.9, 2.9, 6.1, 3.1),
    ]);
    let control = ContourSet::from_rings(kinked.clone(), FillRule::NonZero, res(0.0)).unwrap();
    kinked.extend(std::iter::repeat_n(kinked[0].clone(), 8_010));
    let repeated = ContourSet::from_rings(kinked, FillRule::NonZero, res(0.0)).unwrap();
    assert_eq!(repeated.to_rings(), control.to_rings());
}

#[test]
fn large_rectangle_batches_preserve_signed_and_parity_multiplicity() {
    let outer = vec![[0.0, 0.0], [9.0, 0.0], [9.0, 7.0], [0.0, 7.0]];
    let inner = vec![[2.0, 3.0], [4.0, 3.0], [4.0, 6.0], [2.0, 6.0]];
    let mut rings = vec![outer; 8_002];
    rings.push(inner);
    let parity = ContourSet::from_rings(rings.clone(), FillRule::EvenOdd, res(1e-6)).unwrap();
    assert!((parity.area() - 6.0).abs() < 1e-7);
    assert!(parity.contains_point(Point::new(3.0, 4.0)));
    assert!(!parity.contains_point(Point::new(1.0, 1.0)));

    rings.last_mut().unwrap().reverse();
    let signed = ContourSet::from_rings(rings, FillRule::NonZero, res(1e-6)).unwrap();
    assert!((signed.area() - 63.0).abs() < 1e-7);
    assert!(signed.contains_point(Point::new(3.0, 4.0)));
    assert!(signed.contains_point(Point::new(1.0, 1.0)));
}

#[test]
fn overlapping_rectangle_batches_match_independent_cell_coverage() {
    let mut rectangles = vec![
        [0, 33, 0, 1],
        [0, 33, 30, 31],
        [0, 1, 0, 31],
        [32, 33, 0, 31],
        [13, 15, 11, 14],
    ];
    let mut state = 293_u32;
    for _ in 0..120 {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        let left = state as usize % 28;
        let bottom = (state >> 8) as usize % 27;
        let right = (left + 1 + (state >> 16) as usize % 6).min(33);
        let top = (bottom + 1 + (state >> 24) as usize % 5).min(31);
        if right <= 11 || left >= 19 || top <= 9 || bottom >= 17 {
            rectangles.push([left, right, bottom, top]);
        }
    }
    let rings = (0..8_100)
        .map(|i| {
            let [a, b, c, d] = rectangles[i % rectangles.len()].map(|n| n as f64);
            vec![[a, c], [b, c], [b, d], [a, d]]
        })
        .collect();
    let region = ContourSet::from_rings(rings, FillRule::NonZero, res(0.0)).unwrap();
    let mut area = 0;
    for x in 0..33 {
        for y in 0..31 {
            let expected = rectangles
                .iter()
                .any(|&[a, b, c, d]| a <= x && x < b && c <= y && y < d);
            area += usize::from(expected);
            assert_eq!(
                region.contains_point(Point::new(x as f64 + 0.5, y as f64 + 0.5)),
                expected,
                "cell ({x},{y})"
            );
        }
    }
    assert!((region.area() - area as f64).abs() < 1e-9);
}

/// Reduced chain of narrow complement pockets from the ControlHub A5
/// rounded-board/V-score corner. A positive offset must contain every
/// source point even when all of these holes collapse.
#[test]
fn dilation_is_monotone_for_a5_corner_hole_chain() {
    let outer = block(22.8473, 110.5175, 27.8973, 115.5675);
    let holes = ContourSet::from_filled_contours(
        &[
            contour_from_vertices(&[
                [22.947299957275405, 111.0119310617447],
                [22.947299957275405, 111.0245145559311],
                [22.95425641536714, 111.06290817260744],
            ]),
            contour_from_vertices(&[
                [23.024561643600478, 111.42717397212984],
                [23.034708142280593, 111.47974538803102],
                [23.044173359870925, 111.51395440101625],
            ]),
            contour_from_vertices(&[
                [23.121961593627944, 111.79509580135347],
                [23.14569699764253, 111.88088023662569],
                [23.17426168918611, 111.95898854732515],
            ]),
            contour_from_vertices(&[
                [23.255928039550795, 112.18230032920839],
                [23.288409471511855, 112.27111899852754],
                [23.340039849281325, 112.38374710083009],
            ]),
            contour_from_vertices(&[
                [23.42500483989717, 112.56909239292146],
                [23.46326601505281, 112.65255665779115],
                [23.54809403419496, 112.80427730083467],
            ]),
            contour_from_vertices(&[
                [23.626791238784804, 112.94503259658815],
                [23.66619455814363, 113.01550805568696],
                [23.791095137596145, 113.20204389095308],
            ]),
            contour_from_vertices(&[
                [23.864429831504836, 113.31156766414644],
                [23.89930665493013, 113.36365520954134],
                [24.080685615539565, 113.59284710884096],
            ]),
            contour_from_vertices(&[
                [24.131775259971633, 113.65740430355073],
                [24.158974766731276, 113.69177389144899],
                [24.444096326828017, 113.99821996688844],
                [24.75268936157228, 114.28101646900178],
                [25.08276188373567, 114.53819620609285],
                [25.115122795104995, 114.55951189994813],
                [24.76722896099092, 114.29204106330873],
                [24.431027054786696, 113.98377299308778],
            ]),
            contour_from_vertices(&[
                [25.20675671100618, 114.61986958980562],
                [25.432661533355727, 114.76866948604585],
                [25.4813165664673, 114.795392036438],
            ]),
            contour_from_vertices(&[
                [25.624097824096694, 114.87381088733675],
                [25.797136902809157, 114.96884799003602],
                [25.857525467872634, 114.99598038196565],
            ]),
            contour_from_vertices(&[
                [26.056700825691237, 115.08546924591066],
                [26.179885625839248, 115.1408157348633],
                [26.24467504024507, 115.16395568847658],
            ]),
            contour_from_vertices(&[
                [26.486665248870864, 115.25038421154024],
                [26.5711922645569, 115.2805736064911],
                [26.634812474250808, 115.29765975475313],
            ]),
            contour_from_vertices(&[
                [26.93655109405519, 115.37869584560396],
                [26.973154783248916, 115.38852632045747],
                [27.011330246925368, 115.39559543132783],
            ]),
            contour_from_vertices(&[
                [27.390587329864516, 115.46582400798799],
                [27.396905422210708, 115.46750009059907],
                [27.402869582176223, 115.46750009059907],
            ]),
        ],
        res(tol::REGION_MM),
    )
    .unwrap();
    let source = outer.difference(&holes).unwrap();

    let dilated = source.disk_dilate(0.525).unwrap();
    let removed_source = source.difference(&dilated).unwrap();

    assert!(
        removed_source.is_empty(),
        "dilation removed {:.9} mm² from its source",
        removed_source.area()
    );
}

#[test]
fn painted_path_region_unions_fills_and_native_strokes() {
    let mut arena = PathArena::default();
    let filled = arena.push_path(
        Paint::Fill {
            rule: FillRule::EvenOdd,
        },
        [rectangle_contour(0.0, 0.0, 1.0, 1.0)],
    );
    let stroked = arena.push_path(
        Paint::Stroke(crate::geom::StrokeStyle::round(1.0)),
        [ContourBuf::new(vec![
            PathCmd::move_to(Point::new(2.0, 0.5)),
            PathCmd::line_to(Point::new(4.0, 0.5)),
        ])],
    );
    let unpainted = arena.push_path(Paint::None, [rectangle_contour(10.0, 10.0, 20.0, 20.0)]);

    let region = ContourSet::from_painted_paths(
        &arena,
        [filled, stroked, unpainted]
            .iter()
            .map(|&index| arena.path(index)),
        res(tol::REGION_MM),
    )
    .unwrap();

    // The stroke's round cap is flattened, so its extent is only as exact
    // as the region says it is.
    assert!((region.bbox.min.x - 0.0).abs() <= 1e-9);
    assert!((region.bbox.min.y - 0.0).abs() <= 1e-9);
    assert!((region.bbox.max.x - 4.5).abs() <= region.uncertainty_mm);
    assert!((region.bbox.max.y - 1.0).abs() <= 1e-9);
    assert!(region.area() > 3.5);
    assert!(region.area() < 4.0);
}

/// A rectangle of material at the default significance.
pub(super) fn block(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> ContourSet {
    ContourSet::rectangle(rect(min_x, min_y, max_x, max_y), res(tol::REGION_MM))
}

pub(super) fn rect(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> BBox {
    BBox::new(Point::new(min_x, min_y), Point::new(max_x, max_y))
}

fn rectangle_contour(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> ContourBuf {
    contour_from_vertices(&[
        [min_x, min_y],
        [max_x, min_y],
        [max_x, max_y],
        [min_x, max_y],
    ])
}

fn contour_from_vertices(vertices: &[[f64; 2]]) -> ContourBuf {
    shapes::closed_polygon(vertices.iter().map(|&[x, y]| Point::new(x, y)).collect()).unwrap()
}

/// Regression: V-score relief tool-center region from a real board whose
/// boolean output carried sub-micrometer float-debris segments. Dilation
/// must handle it without panicking or losing the region.
#[test]
fn dilates_boolean_debris_with_submicron_segments() {
    let contour = contour_from_vertices(&[
        [38.0, 160.0],
        [38.0, 156.894598],
        [38.0171578, 156.764663],
        [38.0503974, 156.684556],
        [38.0504384, 156.684832],
        [38.1270673, 157.070071],
        [38.1389899, 157.117669],
        [38.2530098, 157.493541],
        [38.2695398, 157.539739],
        [38.419852, 157.902626],
        [38.4408314, 157.946984],
        [38.6259894, 158.29339],
        [38.6512156, 158.335477],
        [38.8694365, 158.662066],
        [38.8986657, 158.701478],
        [39.1478457, 159.005105],
        [39.1807983, 159.041462],
        [39.4585402, 159.319203],
        [39.4948957, 159.352154],
        [39.7985227, 159.601335],
        [39.8379354, 159.630565],
        [40.1645255, 159.848785],
        [40.2066116, 159.874011],
        [40.5530176, 160.059169],
        [40.5973749, 160.080148],
        [40.9602618, 160.23046],
        [41.0064602, 160.24699],
        [41.3823323, 160.36101],
        [41.4299297, 160.372933],
        [41.8151686, 160.449562],
        [41.8154452, 160.449603],
        [41.735338, 160.482842],
        [41.6054032, 160.5],
        [38.5, 160.5],
        [38.3675704, 160.482272],
        [38.2503393, 160.433321],
        [38.1464467, 160.353553],
        [38.0666795, 160.249661],
        [38.0177281, 160.13243],
    ]);
    let region = ContourSet::from_filled_contours(&[contour], res(tol::REGION_MM)).unwrap();

    let grown = region.disk_dilate(0.5).unwrap();

    assert!(grown.area() > region.area());
}

/// Regression: minimal boundary fragment from a real board that crashed
/// an arc-preserving offset library's slice stitching when grown by the
/// route-tool radius.
#[test]
fn dilates_relief_boundary_fragment() {
    let contour = contour_from_vertices(&[
        [31.901232957840, 63.057707951027],
        [31.859204053879, 63.115636036354],
        [31.806460976601, 63.248603985268],
        [31.793315052986, 63.391045973259],
        [32.526947975159, 63.811510965782],
        [32.643206000328, 63.728166029411],
        [32.689244031906, 63.673370048958],
        [33.861821055412, 62.191123053986],
    ]);
    let region = ContourSet::from_filled_contours(&[contour], res(tol::REGION_MM)).unwrap();

    let grown = region.disk_dilate(0.5).unwrap();

    assert!(grown.area() > region.area());
}
#[test]
fn mismatched_arc_radii_fail_the_budget_instead_of_flattening_without_bound() {
    // Start radius 1, end radius 1.5: the source arc is inconsistent by
    // far more than the budget allows.
    let contour = ContourBuf::new(vec![
        PathCmd::move_to(Point::new(1.0, 0.0)),
        PathCmd::arc_to(Point::new(0.0, 1.5), Point::ZERO, false),
        PathCmd::close(),
    ]);
    let error = ContourSet::from_contours(&[contour], FillRule::NonZero, res(0.0)).unwrap_err();
    assert!(matches!(error, AccuracyError::BudgetExceeded { .. }));
}

#[test]
fn overlapping_and_adjoining_rectangles_equal_one_rectangle() {
    for seam in [2.0, 1.0] {
        let left = ContourSet::rectangle(rect(0.0, 0.0, seam, 1.0), res(0.0));
        let right = ContourSet::rectangle(rect(1.0, 0.0, 3.0, 1.0), res(0.0));
        let whole = ContourSet::rectangle(rect(0.0, 0.0, 3.0, 1.0), res(0.0));

        let union = left.union(&right).unwrap();

        assert_eq!(union.rings.len(), 1);
        assert!((union.area() - 3.0).abs() < 1e-9);
        assert!(union.difference(&whole).unwrap().is_empty());
        assert!(whole.difference(&union).unwrap().is_empty());
        assert!(union.uncertainty_mm < 1e-9);
        for x in [0.5, 1.0, 1.5, 2.0] {
            let point = Point::new(x, 0.5);
            assert_eq!(union.contains_point(point), whole.contains_point(point));
            let seamed = union.prepare_query().signed_distance(point).unwrap().mm;
            let exact = whole.prepare_query().signed_distance(point).unwrap().mm;
            assert!((seamed - exact).abs() < 1e-9, "x={x}: {seamed} vs {exact}");
        }
    }
}

#[test]
fn repeated_regularization_keeps_fill_significance_and_accuracy_separate() {
    let ring = (0..5000)
        .map(|index| {
            let angle = index as f64 * std::f64::consts::TAU / 5000.0;
            [2.0 * angle.cos(), angle.sin()]
        })
        .collect::<Ring>();
    let rings = vec![ring.clone(), ring];
    let resolution = res(0.0);
    let nonzero = ContourSet::from_rings(rings.clone(), FillRule::NonZero, resolution).unwrap();
    assert!((nonzero.area() - 2.0 * std::f64::consts::PI).abs() < 1e-5);
    assert!(
        ContourSet::from_rings(rings.clone(), FillRule::EvenOdd, resolution)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        ContourSet::from_rings(rings.clone(), FillRule::NonZero, resolution).unwrap(),
        nonzero
    );
    assert!(
        ContourSet::from_rings(rings.clone(), FillRule::NonZero, res(3.0))
            .unwrap()
            .is_empty()
    );
    let strict = resolution.with_accuracy(GeometryAccuracy::new(1e-30).unwrap());
    assert!(matches!(
        ContourSet::from_rings(rings, FillRule::NonZero, strict),
        Err(AccuracyError::BudgetExceeded { .. })
    ));
}

#[test]
fn mixed_budget_booleans_fail_when_the_coarser_history_does_not_fit() {
    let coarse_resolution = Resolution::new(0.0, GeometryAccuracy::new(0.05).unwrap());
    let fine_resolution = Resolution::new(0.0, GeometryAccuracy::new(0.001).unwrap());
    let coarse = ContourSet::from_contours(
        &[shapes::circle(4.0).unwrap()],
        FillRule::NonZero,
        coarse_resolution,
    )
    .unwrap();
    let fine = ContourSet::rectangle(rect(0.0, 0.0, 1.0, 1.0), fine_resolution);
    assert!(coarse.uncertainty_mm > fine_resolution.accuracy.max_error_mm());

    assert!(matches!(
        coarse.union(&fine),
        Err(AccuracyError::BudgetExceeded { .. })
    ));
    assert!(matches!(
        fine.difference(&coarse),
        Err(AccuracyError::BudgetExceeded { .. })
    ));
    assert!(matches!(
        fine.intersection(&coarse),
        Err(AccuracyError::BudgetExceeded { .. })
    ));

    // The same operands fit the coarser budget, and the result keeps it
    // together with the coarse history.
    let loose = ContourSet::rectangle(rect(3.0, 0.0, 4.0, 1.0), coarse_resolution);
    let union = coarse.union(&loose).unwrap();
    assert_eq!(union.budget(), coarse_resolution.accuracy);
    assert!(union.uncertainty_mm >= coarse.uncertainty_mm);
    assert!(union.contains_point(Point::new(3.5, 0.5)));
    assert!((union.area() - coarse.area() - 1.0).abs() < 1e-6);
}

#[test]
fn enclosing_booleans_keep_holes_islands_and_accuracy_history() {
    let resolution = res(0.0);
    let rectangle = |x0, y0, x1, y1| ContourSet::rectangle(rect(x0, y0, x1, y1), resolution);
    let hole = rectangle(0.0, 0.0, 3.0, 2.0);
    let source = rectangle(-2.0, -1.0, 5.0, 4.0)
        .difference(&hole)
        .unwrap()
        .union(&rectangle(0.7, 0.5, 1.2, 1.4))
        .unwrap();
    let diamond = ContourSet::from_rings(
        vec![vec![[-8.0, 1.0], [2.0, -9.0], [12.0, 1.0], [2.0, 11.0]]],
        FillRule::NonZero,
        resolution,
    )
    .unwrap();
    for (cover, area) in [
        (rectangle(-9.0, -10.0, 13.0, 12.0), 484.0),
        (diamond.clone(), 200.0),
    ] {
        for result in [source.intersection(&cover), cover.intersection(&source)] {
            let result = result.unwrap();
            assert!((result.area() - 29.45).abs() < 1e-9);
            assert_eq!(result.connected_components().len(), 2);
            assert!(!result.contains_point(Point::new(2.0, 1.0)));
            assert!(result.contains_point(Point::new(0.9, 0.8)));
            assert!(result.contains_point(Point::new(-1.0, 0.0)));
        }
        assert!(source.difference(&cover).unwrap().is_empty());
        for result in [source.union(&cover), cover.union(&source)] {
            assert!((result.unwrap().area() - area).abs() < 1e-9);
        }
        let mut exhausted = source.clone();
        exhausted.uncertainty_mm = resolution.accuracy.max_error_mm();
        for result in [
            exhausted.intersection(&cover),
            exhausted.difference(&cover),
            exhausted.union(&cover),
            cover.intersection(&exhausted),
        ] {
            assert!(matches!(result, Err(AccuracyError::BudgetExceeded { .. })));
        }
    }
    // Bounding-box containment cannot certify a cover, nor can its outer
    // ring alone when there are holes.
    assert!(
        diamond
            .intersection(&rectangle(9.0, 8.0, 10.0, 9.0))
            .unwrap()
            .is_empty()
    );
    assert!(
        diamond
            .difference(&hole)
            .unwrap()
            .intersection(&rectangle(1.7, 0.4, 2.4, 1.5))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn shared_and_indexed_booleans_equal_the_separate_booleans() {
    let resolution = res(tol::REGION_MM);
    let square = |x: f64, y: f64, size: f64| -> Ring {
        vec![[x, y], [x + size, y], [x + size, y + size], [x, y + size]]
    };
    let region =
        |rings: Vec<Ring>| ContourSet::from_rings(rings, FillRule::EvenOdd, resolution).unwrap();
    // A pour with a grid of holes, and openings that straddle hole edges,
    // sit inside a hole, share the pour's edge or touch it at a corner.
    let pour = region(
        std::iter::once(square(0.0, 0.0, 20.0))
            .chain(
                (0..16)
                    .map(|i| square(2.0 + 4.5 * (i % 4) as f64, 2.0 + 4.5 * (i / 4) as f64, 1.5)),
            )
            .collect(),
    );
    let openings = |shift: f64| {
        region(vec![
            square(1.5 + shift, 1.5, 1.0),
            square(6.75, 2.25, 0.5),
            square(10.0 + shift, 10.0 - shift, 2.5),
            square(20.0, 8.0 + shift, 1.0),
            square(-1.0, -1.0, 1.0),
            square(15.0 - shift, 15.0, 6.0),
        ])
    };
    // A far island the openings never reach, so the two booleans group
    // the subject differently.
    let island = region(vec![square(100.0, 100.0, 3.0), square(101.0, 101.0, 1.0)]);
    // Pads abutting along edges and at a corner, and openings sharing their
    // edges exactly.
    let pads = region(vec![
        square(30.0, 0.0, 1.0),
        square(31.0, 0.0, 1.0),
        square(32.0, 1.0, 1.0),
        square(40.0, 0.0, 1.0),
    ]);
    let pad_openings = region(vec![square(31.0, 0.0, 1.0), square(33.0, 1.0, 1.0)]);
    let disc = |diameter: f64, center: f64| {
        let contour = shapes::circle(diameter).unwrap();
        let offset = Affine2::translation(Point::new(center, center));
        ContourSet::from_contours(
            &[contour.transformed(offset)],
            FillRule::NonZero,
            resolution,
        )
        .unwrap()
    };
    // An island in an L's notch shares the L's group in the difference
    // but is out of the disc's reach, and its extent coarsens the lattice
    // the difference group snaps the disc's vertices to.
    let notched = region(vec![
        vec![
            [0.0, 0.0],
            [25.0, 0.0],
            [25.0, 10.0],
            [10.0, 10.0],
            [10.0, 25.0],
            [0.0, 25.0],
        ],
        vec![[15.0, 15.0], [300.0, 15.0], [300.0, 20.0], [15.0, 20.0]],
    ]);
    let empty = ContourSet::empty(resolution);
    let mut lossy_empty = empty.clone();
    lossy_empty.uncertainty_mm = 1e-4;
    let fine = Resolution::new(0.0, GeometryAccuracy::new(0.001).unwrap());
    let coarse = ContourSet::from_contours(
        &[shapes::circle(4.0).unwrap()],
        FillRule::NonZero,
        Resolution::new(0.0, GeometryAccuracy::new(0.05).unwrap()),
    )
    .unwrap();
    let fine_square = ContourSet::rectangle(rect(0.0, 0.0, 1.0, 1.0), fine);
    let mut exhausted = fine_square.clone();
    exhausted.uncertainty_mm = fine.accuracy.max_error_mm();
    let disjoint = ContourSet::rectangle(rect(4.0, 0.0, 5.0, 1.0), fine);
    assert!(matches!(
        exhausted.intersection(&disjoint),
        Err(AccuracyError::BudgetExceeded { .. })
    ));

    let mut pairs = (0..6)
        .map(|step| (pour.clone(), openings(0.37 * step as f64)))
        .collect::<Vec<_>>();
    pairs.extend([
        (pour.union(&island).unwrap(), openings(0.0)),
        (
            pour.union(&pads).unwrap(),
            openings(0.5).union(&pad_openings).unwrap(),
        ),
        (pads.clone(), pad_openings.clone()),
        (pour.clone(), disc(7.0, 10.0)),
        (notched, disc(4.0, 3.0)),
        (pour.clone(), pour.clone()),
        (pour.clone(), empty.clone()),
        (pour.clone(), lossy_empty.clone()),
        (empty.clone(), empty.clone()),
        (fine_square.clone(), coarse.clone()),
        (exhausted, disjoint),
        (pour.clone(), region(vec![square(2.25, 2.25, 0.5)])),
    ]);
    let same = |actual: Result<ContourSet, AccuracyError>,
                expected: Result<ContourSet, AccuracyError>| match (actual, expected)
    {
        (Ok(actual), Ok(expected)) => {
            assert_eq!(actual.rings, expected.rings);
            assert_eq!(actual.resolution, expected.resolution);
            assert_eq!(
                actual.uncertainty_mm.to_bits(),
                expected.uncertainty_mm.to_bits()
            );
        }
        (actual, expected) => assert_eq!(actual.err(), expected.err()),
    };
    for (subject, clip) in pairs.iter().flat_map(|(a, b)| [(a, b), (b, a)]) {
        let (inside, outside) = match subject.intersection_and_difference(clip) {
            Ok((inside, outside)) => (Ok(inside), Ok(outside)),
            Err(error) => (Err(error.clone()), Err(error)),
        };
        same(inside, subject.intersection(clip));
        same(outside, subject.difference(clip));
        same(
            subject.intersection_with_index(clip, &clip.prepare_query()),
            subject.intersection(clip),
        );
    }
}

#[test]
fn polygon_preparation_checks_coordinate_rounding_against_the_budget() {
    let far = vec![[0.0, 0.0], [1000.0, 0.0], [1000.0, 1000.0], [0.0, 1000.0]];
    let resolution = Resolution::new(0.0, GeometryAccuracy::new(1e-15).unwrap());
    assert!(matches!(
        ContourSet::from_rings(vec![far.clone()], FillRule::NonZero, resolution),
        Err(AccuracyError::BudgetExceeded { .. })
    ));
    assert!(ContourSet::from_rings(vec![far], FillRule::NonZero, res(0.0)).is_ok());
}

#[test]
fn regularization_drops_rings_below_significance() {
    let square = vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let sliver = vec![[2.0, 0.0], [12.0, 0.0], [12.0, 5e-6], [2.0, 5e-6]];
    let rings = || vec![square.clone(), sliver.clone()];

    let significant = ContourSet::from_rings(rings(), FillRule::NonZero, res(0.01)).unwrap();
    assert_eq!(significant.rings.len(), 1);
    assert!((significant.area() - 1.0).abs() < 1e-9);

    let exact = ContourSet::from_rings(rings(), FillRule::NonZero, res(0.0)).unwrap();
    assert_eq!(exact.rings.len(), 2);
}

#[test]
fn preparation_scales_to_panel_sized_curve_sets() {
    // A flattened panel legitimately needs millions of chord vertices;
    // the subdivision guard must only reject absurd budgets.
    let circles = (0..125)
        .flat_map(|row| (0..120).map(move |column| (row, column)))
        .map(|(row, column)| {
            crate::geom::shapes::circle(1.0)
                .unwrap()
                .transformed(Affine2::translation(Point::new(
                    2.0 * column as f64,
                    2.0 * row as f64,
                )))
        })
        .collect::<Vec<_>>();

    let region =
        ContourSet::from_contours(&circles, FillRule::NonZero, Resolution::default()).unwrap();

    assert_eq!(region.rings.len(), circles.len());
}

#[test]
fn union_merges_polygons_abutting_along_a_rounded_diagonal() {
    // The decimal vertex lies on the lower fill's edge; its float does not.
    let lower = vec![
        [157.2, -121.3],
        [157.625, -121.3],
        [157.625, -121.15],
        [157.2, -120.725],
    ];
    let upper = vec![
        [157.2, -120.725],
        [157.542953, -121.067953],
        [157.575, -120.7],
        [157.2, -120.5],
    ];
    let resolution = Resolution::default();
    let [lower, upper] = [lower, upper]
        .map(|ring| ContourSet::from_rings(vec![ring], FillRule::NonZero, resolution).unwrap());
    let area = lower.area() + upper.area();
    for union in [
        lower.union(&upper).unwrap(),
        ContourSet::union_all(resolution, [lower.clone(), upper.clone()]).unwrap(),
    ] {
        assert_eq!(union.rings.len(), 1, "{:?}", union.rings);
        assert!((union.area() - area).abs() < 1e-12);
    }
}

#[test]
fn union_joins_a_fill_cut_along_an_edge_and_rounded_off_it() {
    // KiCad cut the pour along the zone's diagonal and rounded the end of
    // the cut to its grid, 0.025 nm outside the zone.
    let zone = vec![
        [156.623082, 117.179899],
        [154.602277, 115.159093],
        [155.27958, 114.28076],
        [157.400901, 116.402081],
    ];
    let pour = vec![
        [156.551669, 117.108486],
        [156.623082, 117.179899],
        [157.400901, 116.402081],
        [157.8, 117.0],
        [156.64, 117.3],
        [156.617239, 117.21502],
        [156.589462, 117.160503],
    ];
    let [zone, pour] = [zone, pour].map(|ring| {
        ContourSet::from_rings(vec![ring], FillRule::NonZero, Resolution::default()).unwrap()
    });
    let union = zone.union(&pour).unwrap();
    assert!(
        crate::geom::dfm::thin_features(&union, 0.09)
            .unwrap()
            .is_empty()
    );
}

/// Bounds on the area a union of disks covers of a region and spills
/// outside it, the way jet measures paste dots.
fn coverage(region: &ContourSet, disks: &[(Point, f64)]) -> [AreaBounds; 2] {
    let circles = disks
        .iter()
        .map(|&(center, radius)| {
            shapes::circle(2.0 * radius)
                .unwrap()
                .transformed(Affine2::translation(center))
        })
        .collect::<Vec<_>>();
    let disks =
        ContourSet::from_contours(&circles, FillRule::NonZero, region.resolution.strict()).unwrap();
    [
        disks.intersection(region).unwrap().area_bounds(),
        disks.difference(region).unwrap().area_bounds(),
    ]
}

#[test]
fn area_bounds_of_disk_booleans_contain_analytic_areas() {
    use std::f64::consts::PI;
    let disk = |r: f64| PI * r * r;
    // The part of a disk beyond a chord `h` from its center.
    let segment = |r: f64, h: f64| r * r * (h / r).acos() - h * (r * r - h * h).sqrt();
    // A slab with a hole, an island inside the hole, and a separate island.
    let region = block(0.0, 0.0, 6.0, 4.0)
        .difference(&block(3.0, 1.0, 5.0, 3.0))
        .unwrap()
        .union(&block(3.8, 1.8, 4.2, 2.2))
        .unwrap()
        .union(&block(8.0, 0.0, 9.0, 1.0))
        .unwrap();
    let r = 0.25;
    let point = Point::new;
    let disks = [
        // Overlapping pair halved by the bottom edge.
        (point(1.0, 0.0), r),
        (point(1.3, 0.0), r),
        // The same disk twice, wholly inside.
        (point(1.0, 2.0), r),
        (point(1.0, 2.0), r),
        // Halved by the hole's edge, by the corner, and wholly outside.
        (point(3.0, 2.0), r),
        (point(6.0, 4.0), r),
        (point(7.0, 2.0), r),
        // Halved by the edge of the island inside the hole.
        (point(4.2, 2.0), 0.15),
        // Mostly above the separate island, reaching 0.15 into it.
        (point(8.5, 1.1), r),
    ];
    let pair = 2.0 * disk(r) - 2.0 * segment(r, 0.15);
    let covered =
        pair / 2.0 + disk(r) + disk(r) / 2.0 + disk(r) / 4.0 + disk(0.15) / 2.0 + segment(r, 0.1);
    let spill = pair / 2.0
        + disk(r) / 2.0
        + 3.0 * disk(r) / 4.0
        + disk(r)
        + disk(0.15) / 2.0
        + (disk(r) - segment(r, 0.1));
    let perimeter = 2.0 * PI * (7.0 * r + 0.15);

    let mut widths = Vec::new();
    for budget in [0.01, 1e-4] {
        let region = region
            .clone()
            .rebudget(GeometryAccuracy::new(budget).unwrap())
            .unwrap();
        let area = coverage(&region, &disks);
        for (bounds, exact) in [(area[0], covered), (area[1], spill)] {
            assert!(
                bounds.lower <= exact && exact <= bounds.upper,
                "{exact} outside {bounds:?} at budget {budget}"
            );
            assert!(bounds.upper - bounds.lower <= 2.0 * budget * perimeter);
            widths.push(bounds.upper - bounds.lower);
        }
    }
    // A hundredfold finer budget narrows the intervals about a hundredfold.
    assert!(widths[2] * 50.0 < widths[0] && widths[3] * 50.0 < widths[1]);
}

#[test]
fn area_bounds_hold_for_the_region_source() {
    // Strips cross one disk many times, so most of what the bounds must
    // allow for is where the source may lie off the region's edges.
    let uncertainty = 0.009;
    let strips = |grow: f64| {
        (-9..=9).map(move |k| (k as f64 * 0.1 - 0.025 - grow, k as f64 * 0.1 + 0.025 + grow))
    };
    let mut region = ContourSet::union_all(
        res(0.0),
        strips(0.0).map(|(left, right)| block(left, -2.0, right, 2.0)),
    )
    .unwrap();
    region.uncertainty_mm = uncertainty;
    // Unit disk area between two verticals.
    let primitive = |x: f64| {
        let x = x.clamp(-1.0, 1.0);
        x * (1.0 - x * x).sqrt() + x.asin()
    };
    let area = coverage(&region, &[(Point::ZERO, 1.0)]);
    for grow in [-uncertainty, 0.0, uncertainty] {
        let covered = strips(grow)
            .map(|(left, right)| primitive(right) - primitive(left))
            .sum::<f64>();
        let spill = std::f64::consts::PI - covered;
        assert!(
            area[0].lower <= covered && covered <= area[0].upper,
            "{grow}: {covered} outside {:?}",
            area[0]
        );
        assert!(
            area[1].lower <= spill && spill <= area[1].upper,
            "{grow}: {spill} outside {:?}",
            area[1]
        );
    }
}
