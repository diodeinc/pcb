use std::ops::Range;

use pcb_ir::geom::dfm::{
    ClearanceSite, Distance, linework_clearance_sites, region_clearance, region_clearance_sites,
};
use pcb_ir::geom::region::{PaintComposer, ring_edges};
use pcb_ir::geom::{BBox, ContourSet, Point, Polarity, PreparedRegion};

use super::{Evaluation, Measured, MeasuredSite, layers, violates, without_own_lands};
use crate::accessors::castellations;
use crate::commands::dfm::design::{BoardOutline, Design, HoleClass, Score};
use crate::commands::dfm::report::{
    Evidence, LayerRef, MeasurementKind, ReportPoint, SourceLocator, Subject,
};
use crate::commands::dfm::rules::{Conditions, Linework};

struct LineworkItem {
    segments: Range<usize>,
    uncertainty_mm: f64,
    layer: Option<LayerRef>,
    subject: Subject,
}

#[derive(Default)]
struct LineworkPool {
    items: Vec<LineworkItem>,
    segments: Vec<(Point, Point)>,
}

impl LineworkPool {
    fn push(&mut self, segs: Vec<(Point, Point)>, item: impl FnOnce(Range<usize>) -> LineworkItem) {
        let start = self.segments.len();
        self.segments.extend(segs);
        self.items.push(item(start..self.segments.len()));
    }

    fn push_score(&mut self, score: &Score) {
        self.push(vec![(score.start, score.end)], |segments| LineworkItem {
            segments,
            uncertainty_mm: 0.0,
            layer: Some(score.layer.clone()),
            subject: Subject {
                role: "reference",
                kind: "vscore_centerline",
                name: Some(score.layer.name.clone()),
                provenance: Some(score.provenance.clone()),
                ..Subject::default()
            },
        });
    }
}

fn linework_pools(linework: Linework, design: &Design) -> Vec<(Option<Vec<u32>>, LineworkPool)> {
    let mut pools = vec![(None, LineworkPool::default())];
    match linework {
        Linework::VScore => {
            for s in &design.scores {
                pools[0].1.push_score(s);
            }
            for (s, placements) in &design.inherited_scores {
                let at = Some(placements);
                let i = pools
                    .iter()
                    .position(|(k, _)| k.as_ref() == at)
                    .unwrap_or_else(|| {
                        pools.push((at.cloned(), LineworkPool::default()));
                        pools.len() - 1
                    });
                pools[i].1.push_score(s);
            }
        }
        Linework::BoardEdge => {
            for o in design.board_outlines.iter().filter(|o| o.is_board()) {
                pools[0].1.push(
                    o.region.rings.iter().flat_map(ring_edges).collect(),
                    |segments| LineworkItem {
                        segments,
                        uncertainty_mm: o.region.uncertainty_mm,
                        layer: None,
                        subject: outline_subject(o, "reference"),
                    },
                );
            }
        }
    }
    pools.retain(|(_, p)| !p.items.is_empty());
    pools
}

pub(super) fn evaluate(
    limit_mm: f64,
    linework: Linework,
    conditions: &Conditions,
    design: &Design,
) -> anyhow::Result<Vec<(Option<Vec<u32>>, Evaluation)>> {
    let cuts = match linework {
        Linework::BoardEdge => castellation_cuts(design)?,
        Linework::VScore => Vec::new(),
    };
    linework_pools(linework, design)
        .into_iter()
        .map(|(ps, pool)| Ok((ps, measure(limit_mm, &pool, conditions, design, &cuts)?)))
        .collect()
}

fn castellation_cuts(design: &Design) -> anyhow::Result<Vec<Option<(ContourSet, PreparedRegion)>>> {
    let edges: Vec<_> = design
        .board_outlines
        .iter()
        .filter(|o| o.is_board())
        .collect();
    let castellated: Vec<_> = design
        .holes
        .iter()
        .enumerate()
        .filter(|(_, h)| {
            h.class == HoleClass::Pth
                && h.branch.is_none()
                && edges.iter().any(|o| {
                    o.boundary
                        .signed_distance(h.center)
                        .is_some_and(|d| castellations::on_edge(d.mm, h.diameter_mm))
                })
        })
        .collect();
    let mut lands = vec![Vec::new(); design.copper_layers.len()];
    if castellated.len() >= castellations::MIN_CASTELLATED_HOLES {
        for (hi, h) in castellated {
            for &(ci, li) in design.hole_lands.get(hi).into_iter().flatten() {
                let l = &design.copper_layers[ci as usize].lands[li as usize];
                if h.padstack == Some(l.padstack)
                    && h.net.zip(l.net).is_none_or(|(a, b)| a == b)
                    && l.image.is_some()
                {
                    lands[ci as usize].push(l);
                }
            }
        }
    }
    design
        .copper_layers
        .iter()
        .zip(lands)
        .map(|(copper, lands)| {
            if lands.is_empty() {
                return Ok(None);
            }
            let mut image = PaintComposer::new(design.resolution);
            for c in copper.conductors.iter().filter(|c| c.id.instance.is_none()) {
                let own = without_own_lands(c, lands.iter().copied(), design.resolution, None)?;
                image.push(Polarity::Dark, own.unwrap_or_else(|| c.image.clone()));
            }
            let image = image.finish()?;
            let boundary = image.prepare_query();
            Ok(Some((image, boundary)))
        })
        .collect()
}

fn measure(
    limit_mm: f64,
    pool: &LineworkPool,
    conditions: &Conditions,
    design: &Design,
    cuts: &[Option<(ContourSet, PreparedRegion)>],
) -> anyhow::Result<Evaluation> {
    let (items, segs) = (&pool.items, &pool.segments);
    let active: Vec<_> = design
        .copper_layers
        .iter()
        .enumerate()
        .filter(|(_, c)| conditions.applies_to_layer(c))
        .collect();
    let mut measured = Vec::new();
    for &(ci, copper) in &active {
        let (image, boundary) = match cuts.get(ci) {
            Some(Some((img, b))) => (img, b),
            _ => (&copper.image, &copper.boundary),
        };
        let inside: Vec<_> = segs
            .iter()
            .flat_map(|&(s, e)| [s, e])
            .map(|p| boundary.winding(p) != 0)
            .collect();
        for item in items {
            let Some(nearest) = item
                .segments
                .clone()
                .filter_map(|si| {
                    let (s, e) = segs[si];
                    match (inside[2 * si], inside[2 * si + 1]) {
                        (true, _) => {
                            Some(Distance::with_uncertainty(0.0, s, s, image.uncertainty_mm))
                        }
                        (_, true) => {
                            Some(Distance::with_uncertainty(0.0, e, e, image.uncertainty_mm))
                        }
                        _ => boundary.segment_nearest_within(s, e, limit_mm),
                    }
                })
                .min_by(|a, b| a.mm.total_cmp(&b.mm))
            else {
                continue;
            };
            let distance = nearest.also_uncertain(item.uncertainty_mm);
            let site_layers = layers(item.layer.iter().chain([&copper.layer]));
            let sites = if violates(&distance, limit_mm) {
                report_sites(
                    linework_clearance_sites(
                        &segs[item.segments.clone()],
                        image,
                        boundary,
                        limit_mm,
                        item.uncertainty_mm,
                    ),
                    &site_layers,
                    limit_mm,
                )
            } else {
                Vec::new()
            };
            measured.push(Measured {
                distance,
                bbox: BBox::spanning(distance.first, distance.second),
                layers: site_layers,
                subjects: vec![
                    item.subject.clone(),
                    Subject {
                        role: "offender",
                        kind: "copper_image",
                        name: Some(copper.layer.name.clone()),
                        ..Subject::default()
                    },
                ],
                sites,
            });
        }
    }
    Ok(Evaluation {
        checked: active.len() * items.len(),
        measured,
    })
}

pub(super) fn report_sites(
    geometry: Vec<ClearanceSite>,
    layers: &[LayerRef],
    limit_mm: f64,
) -> Vec<MeasuredSite> {
    geometry
        .into_iter()
        .map(|g| {
            let mut ev: Vec<_> = [("first_boundary", &g.first_paths), ("second_boundary", &g.second_paths)]
                .into_iter()
                .filter(|(_, ps)| !ps.is_empty())
                .map(|(role, ps)| Evidence::path(role, joined_boundary_paths(ps)))
                .collect();
            let mut bbox = g.bbox;
            let band = joined_boundary_paths(&g.first_paths);
            if band.iter().any(|p| p.len() >= 2) {
                for p in band.iter().flatten() {
                    bbox = bbox.union(BBox::from_point(Point::new(p.x, p.y)).expand(limit_mm));
                }
                ev.push(Evidence::stroke("required_clearance_band", band, 2.0 * limit_mm));
            }
            let overlaps = !g.overlap.is_empty();
            if overlaps {
                ev.push(Evidence::region("overlap_region", &g.overlap));
            }
            let mut site = MeasuredSite::new(
                g.distance,
                bbox,
                layers.to_vec(),
                ev,
                if g.distance.mm == 0.0 {
                    MeasurementKind::Overlap
                } else {
                    MeasurementKind::Clearance
                },
            );
            site.note = Some(
                if overlaps {
                    "The filled regions overlap; their clearance is zero."
                } else if g.distance.mm == 0.0 {
                    "The subjects touch or intersect; their clearance is zero."
                } else {
                    "Highlighted boundary spans are below the limit after accounting for geometric uncertainty."
                }
                .to_owned(),
            );
            site
        })
        .collect()
}

fn joined_boundary_paths(paths: &[Vec<Point>]) -> Vec<Vec<ReportPoint>> {
    let (mut joined, mut prev): (Vec<Vec<ReportPoint>>, Option<Point>) = (Vec::new(), None);
    for path in paths {
        let cont = !path.is_empty() && prev == path.first().copied();
        if !cont {
            joined.push(Vec::new());
        }
        joined.last_mut().unwrap().extend(
            path.iter()
                .skip(usize::from(cont))
                .copied()
                .map(ReportPoint::from),
        );
        prev = path.last().copied();
    }
    joined
}

pub(super) fn outline_subject(outline: &BoardOutline, role: &'static str) -> Subject {
    step_subject(&outline.name, "board_outline", role, None)
}

fn step_subject(
    name: &str,
    kind: &'static str,
    role: &'static str,
    instance_index: Option<u32>,
) -> Subject {
    let loc = SourceLocator {
        step: Some(name.to_owned()),
        instance_index,
        ..SourceLocator::default()
    };
    Subject {
        source: Some(loc.clone()),
        provenance: Some(loc),
        ..Subject::named(role, kind, name)
    }
}

pub(super) fn board_array_spacing(limit_mm: f64, design: &Design) -> anyhow::Result<Evaluation> {
    let arrays = &design.board_arrays;
    let pairs = arrays
        .iter()
        .enumerate()
        .flat_map(|(i, a)| arrays[i + 1..].iter().map(move |b| (a, b)));
    let measured = pairs
        .clone()
        .filter(|(a, b)| {
            Distance::exact(
                a.region.bbox.distance_to(b.region.bbox),
                a.region.bbox.center(),
                b.region.bbox.center(),
            )
            .certainly_below(limit_mm)
        })
        .map(|(a, b)| {
            let distance = region_clearance(&a.region, &b.region).expect("non-empty board arrays");
            let sub = |ar: &crate::commands::dfm::design::BoardArray, role| {
                step_subject(
                    &ar.name,
                    "board_array_outline",
                    role,
                    Some(ar.instance_index),
                )
            };
            Ok::<_, anyhow::Error>(Measured {
                distance,
                bbox: a.region.bbox.union(b.region.bbox),
                layers: Vec::new(),
                subjects: vec![sub(a, "first"), sub(b, "second")],
                sites: if violates(&distance, limit_mm) {
                    report_sites(
                        region_clearance_sites(&a.region, &b.region, limit_mm)?,
                        &[],
                        limit_mm,
                    )
                } else {
                    Vec::new()
                },
            })
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(Evaluation {
        checked: pairs.count(),
        measured,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearance_display_keeps_certified_spans_and_an_exact_round_stroke() {
        let first_paths = vec![
            vec![Point::new(1.0, 2.0), Point::new(3.0, 2.0)],
            vec![Point::new(3.0, 2.0), Point::new(3.0, 4.0)],
            vec![Point::new(8.0, 8.0), Point::new(9.0, 9.0)],
        ];
        let geometry = ClearanceSite {
            distance: Distance::with_uncertainty(
                0.1,
                Point::new(3.0, 2.0),
                Point::new(3.1, 2.0),
                0.005,
            ),
            bbox: BBox::new(Point::new(1.0, 2.0), Point::new(9.0, 9.0)),
            first_paths,
            second_paths: vec![vec![Point::new(3.1, 2.0), Point::new(3.1, 4.0)]],
            overlap: pcb_ir::geom::ContourSet::empty(pcb_ir::geom::Resolution::default()),
        };
        let site = report_sites(vec![geometry], &[], 0.2).pop().unwrap();
        let band = site
            .evidence
            .iter()
            .find(|evidence| evidence.role == "required_clearance_band")
            .unwrap();
        assert_eq!(band.shape.kind, "stroke");
        assert_eq!(
            band.shape.width_mm,
            Some(0.4),
            "the band extends the full limit on each side"
        );
        let paths = &band.shape.paths;
        assert_eq!(paths.len(), 2, "disconnected spans must stay disconnected");
        assert_eq!(
            paths[0].iter().map(|p| (p.x, p.y)).collect::<Vec<_>>(),
            vec![(1.0, 2.0), (3.0, 2.0), (3.0, 4.0)]
        );
        assert_eq!(
            paths[1].iter().map(|p| (p.x, p.y)).collect::<Vec<_>>(),
            vec![(8.0, 8.0), (9.0, 9.0)]
        );
        assert_eq!(site.distance.mm, 0.1);
        assert_eq!(site.distance.uncertainty_mm, 0.005);
    }

    #[test]
    fn boundary_path_joining_preserves_directed_segments_and_discontinuities() {
        let point = |x| Point::new(x, 0.0);
        let paths = vec![
            vec![point(0.0), point(1.0)],
            vec![point(1.0), point(2.0)],
            vec![point(4.0), point(5.0)],
            vec![point(5.0), point(4.0)],
            vec![point(4.0 + 1e-12), point(6.0)],
        ];
        let joined = joined_boundary_paths(&paths)
            .into_iter()
            .map(|path| {
                path.into_iter()
                    .map(|p| Point::new(p.x, p.y))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(joined.len(), 3);
        assert_eq!(joined[0], vec![point(0.0), point(1.0), point(2.0)]);
        assert_eq!(joined[1], vec![point(4.0), point(5.0), point(4.0)]);
        let segments = |paths: &[Vec<Point>]| {
            paths
                .iter()
                .flat_map(|path| path.windows(2).map(|pair| (pair[0], pair[1])))
                .collect::<Vec<_>>()
        };
        assert_eq!(segments(&paths), segments(&joined));
    }

    /// A 10 mm board whose left edge at x = 0 cuts plated half-holes at
    /// each `y`, each on a 2 × 1 mm land of its own net, plus `extra`.
    fn castellated(ys: &[f64], extra: &str) -> String {
        let (mut lands, mut holes) = (String::new(), String::new());
        for (index, y) in ys.iter().enumerate() {
            lands.push_str(&format!(
                r#"<Set net="N{index}"><Pad padstackDefRef="castle"><Location x="0" y="{y}"/><StandardPrimitiveRef id="land"/><PinRef componentRef="J1" pin="{index}"/></Pad></Set>"#
            ));
            holes.push_str(&format!(
                r#"<Set geometry="castle" net="N{index}"><Hole name="H{index}" diameter="0.6" platingStatus="PLATED" x="0" y="{y}"/></Set>"#
            ));
        }
        format!(
            r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/>
    <LayerRef name="TOP"/><LayerRef name="DRILL"/>
    <DictionaryStandard units="MILLIMETER"><EntryStandard id="land"><RectCenter width="2" height="1"/></EntryStandard></DictionaryStandard>
  </Content>
  <Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="TOP" layerFunction="CONDUCTOR" side="TOP" polarity="POSITIVE"/>
    <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="TOP" toLayer="TOP"/></Layer>
    <Step name="board" type="BOARD">
      <Profile><Polygon>
        <PolyBegin x="0" y="0"/><PolyStepSegment x="10" y="0"/>
        <PolyStepSegment x="10" y="10"/><PolyStepSegment x="0" y="10"/>
        <PolyStepSegment x="0" y="0"/>
      </Polygon></Profile>
      <PadStackDef name="castle">
        <PadstackHoleDef name="castle-hole" diameter="0.6" platingStatus="PLATED" plusTol="0" minusTol="0" x="0" y="0"/>
        <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef>
      </PadStackDef>
      <LayerFeature layerRef="TOP">{lands}{extra}</LayerFeature>
      <LayerFeature layerRef="DRILL">{holes}</LayerFeature>
    </Step>
  </CadData></Ecad>
</IPC-2581>"#
        )
    }

    #[test]
    fn castellation_lands_meet_the_edge_but_nothing_else_near_them_does() {
        use crate::commands::dfm::fixtures;
        let pdk = fixtures::pdk(
            "[[rules.copper.board_edge_clearance]]\nid = \"edge\"\nlimit = { minimum = \"0.20 mm\" }",
        );
        let edge = |xml: &str| {
            fixtures::run_board(xml, &pdk)
                .findings
                .iter()
                .map(|finding| finding.measurement.actual_mm().unwrap())
                .collect::<Vec<_>>()
        };
        let strip = |net: &str, x: f64, y: f64| {
            format!(
                r#"<Set net="{net}"><Features><Contour><Polygon>
                  <PolyBegin x="{x}" y="{y}"/><PolyStepSegment x="2" y="{y}"/>
                  <PolyStepSegment x="2" y="{}"/><PolyStepSegment x="{x}" y="{}"/>
                  <PolyStepSegment x="{x}" y="{y}"/>
                </Polygon></Contour></Features></Set>"#,
                y + 0.2,
                y + 0.2
            )
        };
        assert_eq!(edge(&castellated(&[3.0, 6.0], "")), Vec::<f64>::new());
        // One plated hole on the edge may be a stray, as for board arrays.
        assert_eq!(edge(&castellated(&[3.0], "")), [0.0]);
        // A land's own net running on along the edge, and another net
        // between the castellations, are both ordinary edge copper.
        // Another net's copper wholly under a castellation land still
        // touches the edge: only the land's own copper is set aside.
        let under = r#"<Set net="OTHER"><Features><Contour><Polygon>
          <PolyBegin x="0" y="2.8"/><PolyStepSegment x="0.1" y="2.8"/>
          <PolyStepSegment x="0.1" y="2.9"/><PolyStepSegment x="0" y="2.9"/>
          <PolyStepSegment x="0" y="2.8"/>
        </Polygon></Contour></Features></Set>"#;
        let [touch] = edge(&castellated(&[3.0, 6.0], under)).try_into().unwrap();
        assert!(touch < 1e-9, "{touch}");
        for extra in [strip("N0", 0.05, 3.6), strip("OTHER", 0.1, 4.4)] {
            let found = edge(&castellated(&[3.0, 6.0], &extra));
            assert_eq!(found.len(), 1, "{extra}");
            assert!(found[0] > 0.0 && found[0] < 0.2, "{found:?}");
        }
    }
}
