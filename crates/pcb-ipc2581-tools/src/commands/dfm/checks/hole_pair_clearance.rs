use pcb_ir::geom::dfm::{circular_region, disk_clearance};

use super::{COMPARISON_EPSILON_MM, Evaluation, Measured, MeasuredSite, hole_subject, layers};
use crate::commands::dfm::design::{Design, HoleClass, spans};
use crate::commands::dfm::report::{Evidence, MeasurementKind};

pub(super) fn evaluate(
    limit_mm: f64,
    c1: HoleClass,
    c2: HoleClass,
    design: &Design,
) -> anyhow::Result<Evaluation> {
    let holes: Vec<_> = design
        .holes
        .iter()
        .filter(|h| {
            let c = h.class.against_neighbours();
            c == c1 || c == c2
        })
        .collect();
    let reach = limit_mm - COMPARISON_EPSILON_MM;
    let mut measured = Vec::new();
    for (i, a) in holes.iter().enumerate() {
        for b in holes[i + 1..]
            .iter()
            .take_while(|b| b.bbox.min.x - a.bbox.max.x < reach)
        {
            let cs = (a.class.against_neighbours(), b.class.against_neighbours());
            let y_gap = (b.bbox.min.y - a.bbox.max.y)
                .max(a.bbox.min.y - b.bbox.max.y)
                .max(0.0);
            if (cs != (c1, c2) && cs != (c2, c1))
                || y_gap >= reach
                || !spans(a.branch, b.branch)
                || !a.drill_span.overlaps(&b.drill_span)
            {
                continue;
            }
            let d = disk_clearance(a.center, a.diameter_mm / 2.0, b.center, b.diameter_mm / 2.0);
            let mut ev = vec![
                Evidence::circle("first_hole", a.center, a.diameter_mm),
                Evidence::circle("second_hole", b.center, b.diameter_mm),
                Evidence::circle(
                    "required_hole_separation",
                    a.center,
                    a.diameter_mm + 2.0 * limit_mm,
                ),
            ];
            let overlap = a.center.distance_to(b.center) < (a.diameter_mm + b.diameter_mm) / 2.0;
            if overlap {
                let ov = circular_region(a.center, a.diameter_mm / 2.0, design.resolution)?
                    .intersection(&circular_region(
                        b.center,
                        b.diameter_mm / 2.0,
                        design.resolution,
                    )?)?;
                ev.push(Evidence::region("overlap_region", &ov));
            }
            let fl = layers([&a.layer, &b.layer]);
            let mut site = MeasuredSite::new(
                d,
                a.bbox.expand(limit_mm).union(b.bbox),
                fl.clone(),
                ev,
                if d.mm == 0.0 {
                    MeasurementKind::Overlap
                } else {
                    MeasurementKind::Clearance
                },
            );
            site.note = if overlap {
                Some("Drilled regions overlap; the edge clearance is zero.".to_owned())
            } else if d.mm == 0.0 {
                Some("Drilled regions touch; the edge clearance is zero.".to_owned())
            } else {
                None
            };
            measured.push(Measured {
                distance: d,
                bbox: a.bbox.union(b.bbox),
                layers: fl,
                subjects: vec![
                    hole_subject(design, a, "first"),
                    hole_subject(design, b, "second"),
                ],
                sites: vec![site],
            });
        }
    }
    Ok(Evaluation {
        checked: holes.iter().filter(|h| h.branch.is_none()).count(),
        measured,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::dfm::fixtures;
    use pcb_ir::geom::Resolution;

    /// The PTH-to-PTH pairs of `xml` measured against a 0.2 mm limit.
    fn evaluate_pth_pairs(xml: &str) -> Evaluation {
        let rules = fixtures::rules(&fixtures::pdk(
            r#"[[rules.drilling.hole_to_hole_clearance]]
id = "hole-clearance"
select = { first_hole = "pth", second_hole = "pth" }
limit = { minimum = "0.2 mm" }"#,
        ));
        let imported = fixtures::import(xml);
        let design = Design::board(&imported, &rules, Resolution::default());
        evaluate(0.2, HoleClass::Pth, HoleClass::Pth, &design).unwrap()
    }

    #[test]
    fn physical_overlap_is_independent_of_copper_declaration_order() {
        for order in [[0, 1, 2, 3], [0, 2, 1, 3], [0, 3, 1, 2]] {
            // Disjoint blind spans must not interact, nor spans stacked on a
            // shared terminal layer; nested spans must.
            for (first, second, findings) in [
                ((0, 1), (2, 3), 0),
                ((0, 1), (1, 2), 0),
                ((0, 3), (1, 2), 1),
            ] {
                let layers = order.map(|i| format!(r#"<Layer name="L{i}" layerFunction="CONDUCTOR" side="INTERNAL" polarity="POSITIVE"/>"#)).join("");
                let stackup = [0, 1, 2, 3].map(|i| format!(r#"<StackupLayer layerOrGroupRef="L{i}" thickness="0.035" tolPlus="0" tolMinus="0" sequence="{i}"/>"#)).join("");
                let evaluation = evaluate_pth_pairs(&format!(
                    r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
                  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/>
                    <LayerRef name="L0"/><LayerRef name="L1"/><LayerRef name="L2"/><LayerRef name="L3"/><LayerRef name="D1"/><LayerRef name="D2"/>
                  </Content><Ecad><CadHeader units="MILLIMETER"/><CadData>{layers}
                    <Layer name="D1" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="L{}" toLayer="L{}"/></Layer>
                    <Layer name="D2" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="L{}" toLayer="L{}"/></Layer>
                    <Stackup name="Primary" overallThickness="0.14" tolPlus="0" tolMinus="0" whereMeasured="METAL" stackupStatus="PROPOSED">
                      <StackupGroup name="Group" thickness="0.14" tolPlus="0" tolMinus="0">{stackup}</StackupGroup>
                    </Stackup>
                    <Step name="board" type="BOARD">
                      <LayerFeature layerRef="D1"><Set><Hole name="H1" diameter="1" platingStatus="PLATED" x="0" y="0"/></Set></LayerFeature>
                      <LayerFeature layerRef="D2"><Set><Hole name="H2" diameter="1" platingStatus="PLATED" x="0.1" y="0"/></Set></LayerFeature>
                    </Step>
                  </CadData></Ecad></IPC-2581>"#,
                    first.0, first.1, second.0, second.1
                ));
                assert_eq!(evaluation.checked, 2);
                assert_eq!(
                    evaluation.measured.len(),
                    findings,
                    "declarations {order:?}, spans {first:?}, {second:?}"
                );
            }
        }
    }

    #[test]
    fn overlapping_drills_retain_exact_circle_intersection_parameters() {
        let evaluation = evaluate_pth_pairs(
            r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
          <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/><LayerRef name="DRILL"/></Content>
          <Ecad><CadHeader units="MILLIMETER"/><CadData>
            <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"/>
            <Step name="board" type="BOARD"><LayerFeature layerRef="DRILL"><Set>
              <Hole name="H1" diameter="1.2" platingStatus="PLATED" x="10" y="-20"/>
              <Hole name="H2" diameter="0.8" platingStatus="PLATED" x="10.5" y="-20"/>
            </Set></LayerFeature></Step>
          </CadData></Ecad>
        </IPC-2581>"#,
        );
        assert_eq!(evaluation.measured.len(), 1);
        let site = &evaluation.measured[0].sites[0];
        let overlap = site
            .evidence
            .iter()
            .find(|evidence| evidence.role == "overlap_region")
            .unwrap();
        assert!(
            !overlap.shape.paths.is_empty(),
            "the measured polygon remains in the report"
        );
        assert_eq!(site.distance.mm, 0.0);
        assert_eq!(
            site.distance.uncertainty_mm, 0.0,
            "disk separation is exact"
        );
    }
}
