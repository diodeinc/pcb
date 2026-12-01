use pcb_ir::geom::dfm::{Distance, circular_region};
use pcb_ir::geom::region::ring_edges;
use pcb_ir::geom::{AccuracyError, BBox, ContourSet, Point};

use super::{
    Evaluation, Measured, MeasuredSite, hole_subject, holes_of_class, linework_clearance,
    slot_subject, slots_of_plating,
};
use crate::commands::dfm::design::{BoardOutline, Design, Hole, HoleClass, Slot};
use crate::commands::dfm::pdk::SlotPlating;
use crate::commands::dfm::report::{Evidence, LayerRef, MeasurementKind, Subject};

pub(super) fn evaluate_holes(
    limit_mm: f64,
    class: HoleClass,
    design: &Design,
) -> anyhow::Result<Evaluation> {
    let holes = holes_of_class(design, class);
    let mut out = Vec::new();
    for &(_, h) in &holes {
        let outline = enclosing_outline(&design.board_outlines, h.center);
        let Some((d, outside)) = hole_clearance(h, outline, limit_mm) else {
            continue;
        };
        let ev = vec![
            Evidence::circle("drilled_hole", h.center, h.diameter_mm),
            Evidence::circle(
                "required_board_edge_clearance",
                h.center,
                h.diameter_mm + 2.0 * limit_mm,
            ),
        ];
        out.push(measured(
            hole_subject(design, h, "offender"),
            h.bbox,
            &h.layer,
            ev,
            outline,
            d,
            outside,
            limit_mm,
            |board| {
                circular_region(h.center, h.diameter_mm / 2.0, design.resolution)?.difference(board)
            },
        )?);
    }
    Ok(Evaluation {
        checked: holes.len(),
        measured: out,
    })
}

pub(super) fn evaluate_slots(
    limit_mm: f64,
    plating: SlotPlating,
    design: &Design,
) -> anyhow::Result<Evaluation> {
    let slots: Vec<_> = slots_of_plating(design, plating).collect();
    let mut out = Vec::new();
    for &(_, s) in &slots {
        let outline = enclosing_outline(&design.board_outlines, s.bbox.center());
        let Some((d, outside)) = slot_clearance(s, outline, limit_mm)? else {
            continue;
        };
        let ev = vec![
            slot_evidence(s),
            Evidence::region(
                "required_board_edge_clearance",
                &s.outline.disk_dilate(limit_mm)?,
            ),
        ];
        out.push(measured(
            slot_subject(design, s, "offender"),
            s.bbox,
            &s.layer,
            ev,
            outline,
            d,
            outside,
            limit_mm,
            |board| s.outline.difference(board),
        )?);
    }
    Ok(Evaluation {
        checked: slots.len(),
        measured: out,
    })
}

fn enclosing_outline(outlines: &[BoardOutline], p: Point) -> Option<&BoardOutline> {
    let pb = BBox::from_point(p);
    outlines.iter().min_by(|a, b| {
        (!a.region.contains_point(p))
            .cmp(&!b.region.contains_point(p))
            .then_with(|| a.bbox.distance_to(pb).total_cmp(&b.bbox.distance_to(pb)))
            .then_with(|| a.region.area().total_cmp(&b.region.area()))
    })
}

fn broad_search(a: BBox, b: BBox) -> f64 {
    let u = a.union(b);
    u.width().hypot(u.height()).max(1.0)
}

fn hole_clearance(
    h: &Hole,
    outline: Option<&BoardOutline>,
    limit_mm: f64,
) -> Option<(Distance, bool)> {
    let Some(outline) = outline else {
        return Some((Distance::exact(0.0, h.center, h.center), true));
    };
    if !outline.region.contains_point(h.center) {
        let d = match outline
            .boundary
            .canonical_nearest_within(h.center, broad_search(h.bbox, outline.bbox))
        {
            None => Distance::exact(0.0, h.center, h.center),
            Some(n) => {
                let dir = pcb_ir::geom::dfm::unit_dir(n.second - h.center);
                Distance::with_uncertainty(
                    0.0,
                    h.center + dir * (h.diameter_mm / 2.0),
                    n.second,
                    n.uncertainty_mm,
                )
            }
        };
        return Some((d, true));
    }
    let d = outline
        .boundary
        .circular_enclosure(h.center, h.diameter_mm / 2.0, limit_mm)?;
    Some(if d.mm <= 0.0 {
        (Distance { mm: 0.0, ..d }, true)
    } else {
        (d, false)
    })
}

fn slot_clearance(
    s: &Slot,
    outline: Option<&BoardOutline>,
    limit_mm: f64,
) -> anyhow::Result<Option<(Distance, bool)>> {
    let Some(outline) = outline else {
        let p = s.bbox.center();
        return Ok(Some((Distance::exact(0.0, p, p), true)));
    };
    let outside = !s.outline.difference(&outline.region)?.is_empty();
    let search = if outside {
        broad_search(s.bbox, outline.bbox)
    } else {
        limit_mm
    };
    let Some(d) = s
        .outline
        .rings
        .iter()
        .flat_map(ring_edges)
        .filter_map(|(a, b)| outline.boundary.segment_nearest_within(a, b, search))
        .min_by(|a, b| a.mm.total_cmp(&b.mm))
        .map(|d| d.also_uncertain(s.outline.uncertainty_mm))
    else {
        return Ok(None);
    };
    Ok(Some(if outside {
        (Distance { mm: 0.0, ..d }, true)
    } else {
        (d, false)
    }))
}

#[allow(clippy::too_many_arguments)]
fn measured(
    subject: Subject,
    bbox: BBox,
    layer: &LayerRef,
    mut ev: Vec<Evidence>,
    outline: Option<&BoardOutline>,
    distance: Distance,
    outside: bool,
    limit_mm: f64,
    outside_of: impl FnOnce(&ContourSet) -> Result<ContourSet, AccuracyError>,
) -> anyhow::Result<Measured> {
    let mut subjects = vec![subject];
    if let Some(o) = outline {
        subjects.push(linework_clearance::outline_subject(o, "reference"));
        ev.push(Evidence::region("board_profile", &o.region));
        if outside {
            let out = outside_of(&o.region)?;
            if !out.is_empty() {
                ev.push(Evidence::region("outside_board_material", &out));
            }
        }
    }
    let kind = if outside {
        MeasurementKind::OutsideBoard
    } else {
        MeasurementKind::Clearance
    };
    let site_bbox = bbox
        .union(BBox::spanning(distance.first, distance.second))
        .expand(limit_mm);
    let mut site = MeasuredSite::new(distance, site_bbox, vec![layer.clone()], ev, kind);
    if outside {
        let msg = if outline.is_some() {
            "The drilled feature crosses or lies outside its physical board profile; its clearance is zero."
        } else {
            "The drilled feature has no physical board profile in its Step occurrence; its clearance is zero."
        };
        site.note = Some(msg.to_owned());
    }
    Ok(Measured {
        distance,
        bbox,
        layers: vec![layer.clone()],
        subjects,
        sites: vec![site],
    })
}

pub(super) fn slot_evidence(slot: &Slot) -> Evidence {
    Evidence::region("routed_slot", &slot.outline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LayoutTarget;
    use crate::commands::dfm::fixtures::{pdk, report as check};
    use crate::commands::dfm::report::{Measurement, RuleStatus, Site, Verdict};

    fn board(features: &str, cutout: &str) -> String {
        format!(
            r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/><LayerRef name="DRILL"/><LayerRef name="ROUT"/></Content>
  <Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"/>
    <Layer name="ROUT" layerFunction="ROUT" side="ALL" polarity="POSITIVE"/>
    <Step name="board" type="BOARD">
      <Profile><Polygon>
        <PolyBegin x="0" y="0"/><PolyStepSegment x="10" y="0"/>
        <PolyStepSegment x="10" y="10"/><PolyStepSegment x="0" y="10"/>
        <PolyStepSegment x="0" y="0"/>
      </Polygon>{cutout}</Profile>
      {features}
    </Step>
  </CadData></Ecad>
</IPC-2581>"#
        )
    }

    fn actual_mm(measurement: &Measurement) -> f64 {
        measurement.actual_mm().unwrap()
    }

    /// The board profile a site measures to.
    fn board_profile(site: &Site) -> &Evidence {
        site.evidence
            .iter()
            .find(|evidence| evidence.role == "board_profile")
            .unwrap()
    }

    #[test]
    fn circular_holes_pass_and_fail_on_true_edge_clearance_with_evidence() {
        let xml = board(
            r#"<LayerFeature layerRef="DRILL"><Set>
              <Hole name="pass" diameter="1" platingStatus="PLATED" x="5" y="2"/>
              <Hole name="fail" diameter="1" platingStatus="PLATED" x="0.7" y="2"/>
            </Set></LayerFeature>"#,
            "",
        );
        let pdk = pdk(r#"[[rules.drilling.hole_to_board_edge_clearance]]
id = "pth-edge"
select = { hole = "pth" }
limit = { minimum = "0.3 mm", preferred = "0.4 mm" }"#);
        let report = check(&xml, &pdk, LayoutTarget::Board);

        assert!(matches!(report.verdict, Verdict::Fail));
        assert_eq!(report.rules[0].checked, 2);
        assert!(matches!(report.rules[0].status, RuleStatus::Fail));
        assert_eq!(report.rules[1].checked, 2, "preferred tier is lowered");
        assert!(matches!(report.rules[1].status, RuleStatus::Warning));
        assert_eq!(
            report.findings.len(),
            1,
            "the required error stands for the preferred tier"
        );
        let required = report
            .findings
            .iter()
            .find(|finding| finding.rule_id == "pth-edge")
            .unwrap();
        assert!((actual_mm(&required.measurement) - 0.2).abs() < 1e-9);
        assert_eq!(required.layers[0].name, "DRILL");
        assert_eq!(required.subjects[0].kind, "plated_hole");
        assert_eq!(required.subjects[1].kind, "board_outline");
        let site = &required.sites[0];
        assert!(matches!(site.measurement_kind, MeasurementKind::Clearance));
        assert_eq!(board_profile(site).shape.kind, "region");
        assert!(site.evidence.iter().any(|evidence| {
            evidence.role == "drilled_hole"
                && evidence.shape.kind == "circle"
                && evidence.shape.diameter == Some(1.0)
        }));
    }

    #[test]
    fn a_square_hole_is_never_measured_as_a_disk() {
        // A disk of the side length misses the corners by 41 % of the radius.
        let xml = board(
            r#"<LayerFeature layerRef="DRILL"><Set>
              <Hole name="round" diameter="1" platingStatus="NONPLATED" x="5" y="5"/>
              <Hole name="square" type="SQUARE" diameter="1" platingStatus="NONPLATED" x="5" y="2"/>
            </Set></LayerFeature>"#,
            "",
        );
        let pdk = pdk(r#"[[rules.drilling.hole_to_board_edge_clearance]]
id = "npth-edge"
select = { hole = "npth" }
limit = { minimum = "0.3 mm" }"#);
        let report = check(&xml, &pdk, LayoutTarget::Board);

        assert!(matches!(report.verdict, Verdict::Fail));
        assert!(matches!(report.rules[0].status, RuleStatus::Incomplete));
        assert!(
            report.rules[0]
                .skip_reason
                .as_deref()
                .unwrap()
                .contains("square")
        );
        assert!(report.findings.is_empty());
    }

    #[test]
    fn crossing_and_outside_holes_have_zero_clearance() {
        let xml = board(
            r#"<LayerFeature layerRef="DRILL"><Set>
              <Hole name="crossing" diameter="0.5" platingStatus="NONPLATED" x="0.2" y="2"/>
              <Hole name="outside" diameter="0.5" platingStatus="NONPLATED" x="-1" y="2"/>
            </Set></LayerFeature>"#,
            "",
        );
        let pdk = pdk(r#"[[rules.drilling.hole_to_board_edge_clearance]]
id = "npth-edge"
select = { hole = "npth" }
limit = { minimum = "0.3 mm" }"#);
        let report = check(&xml, &pdk, LayoutTarget::Board);

        assert_eq!(report.rules[0].checked, 2);
        assert_eq!(report.findings.len(), 2);
        assert!(
            report
                .findings
                .iter()
                .all(|finding| actual_mm(&finding.measurement) == 0.0)
        );
        assert!(report.findings.iter().all(|finding| matches!(
            finding.sites[0].measurement_kind,
            MeasurementKind::OutsideBoard
        )));
    }

    #[test]
    fn profile_cutouts_are_physical_board_edges() {
        let xml = board(
            r#"<LayerFeature layerRef="DRILL"><Set>
              <Hole name="cutout-edge" diameter="0.4" platingStatus="VIA" x="3.7" y="5"/>
            </Set></LayerFeature>"#,
            r#"<Cutout>
              <PolyBegin x="4" y="4"/><PolyStepSegment x="6" y="4"/>
              <PolyStepSegment x="6" y="6"/><PolyStepSegment x="4" y="6"/>
              <PolyStepSegment x="4" y="4"/>
            </Cutout>"#,
        );
        let pdk = pdk(r#"[[rules.drilling.hole_to_board_edge_clearance]]
id = "via-edge"
select = { hole = "via" }
limit = { minimum = "0.2 mm" }"#);
        let report = check(&xml, &pdk, LayoutTarget::Board);

        assert_eq!(report.findings.len(), 1);
        assert!((actual_mm(&report.findings[0].measurement) - 0.1).abs() < 1e-9);
        let profile = board_profile(&report.findings[0].sites[0]);
        assert_eq!(profile.shape.paths.len(), 2, "the cutout ring is retained");
    }

    #[test]
    fn materialized_slots_measure_clearance_and_crossing_as_zero() {
        let xml = board(
            r#"<LayerFeature layerRef="ROUT"><Set>
              <SlotCavity name="pass" platingStatus="PLATED"><Location x="5" y="2"/><Oval width="2" height="0.6"/></SlotCavity>
              <SlotCavity name="fail" platingStatus="PLATED"><Location x="0.8" y="2"/><Oval width="1" height="0.6"/></SlotCavity>
              <SlotCavity name="crossing" platingStatus="NONPLATED"><Location x="0.2" y="5"/><Oval width="1" height="0.6"/></SlotCavity>
            </Set></LayerFeature>"#,
            "",
        );
        let pdk = pdk(r#"[[rules.drilling.slot_to_board_edge_clearance]]
id = "plated-slot-edge"
select = { plating = "plated" }
limit = { minimum = "0.4 mm" }

[[rules.drilling.slot_to_board_edge_clearance]]
id = "nonplated-slot-edge"
select = { plating = "nonplated" }
limit = { minimum = "0.4 mm" }"#);
        let report = check(&xml, &pdk, LayoutTarget::Board);

        assert_eq!(report.rules[0].checked, 2);
        assert_eq!(report.rules[1].checked, 1);
        assert_eq!(report.findings.len(), 2);
        let plated = report
            .findings
            .iter()
            .find(|finding| finding.rule_id == "plated-slot-edge")
            .unwrap();
        assert!((actual_mm(&plated.measurement) - 0.3).abs() < 1e-8);
        assert!(matches!(
            plated.sites[0].measurement_kind,
            MeasurementKind::Clearance
        ));
        assert!(
            plated.sites[0].evidence.iter().any(|evidence| {
                evidence.role == "routed_slot" && evidence.shape.kind == "region"
            })
        );
        let nonplated = report
            .findings
            .iter()
            .find(|finding| finding.rule_id == "nonplated-slot-edge")
            .unwrap();
        assert_eq!(actual_mm(&nonplated.measurement), 0.0);
        assert!(matches!(
            nonplated.sites[0].measurement_kind,
            MeasurementKind::OutsideBoard
        ));
    }

    #[test]
    fn unmeasurable_slot_width_keeps_other_valid_findings() {
        let xml = board(
            r#"<LayerFeature layerRef="DRILL"><Set>
              <Hole name="small" diameter="0.1" platingStatus="VIA" x="5" y="5"/>
            </Set></LayerFeature>
            <LayerFeature layerRef="ROUT"><Set>
              <SlotCavity name="tiny" platingStatus="PLATED"><Outline><Polygon>
                <PolyBegin x="0.1" y="5"/><PolyStepSegment x="0.100293" y="4.999293"/>
                <PolyStepSegment x="0.101" y="4.999"/><PolyStepSegment x="0.101707" y="4.999293"/>
                <PolyStepSegment x="0.102" y="5"/><PolyStepSegment x="0.101707" y="5.000707"/>
                <PolyStepSegment x="0.101" y="5.001"/><PolyStepSegment x="0.100293" y="5.000707"/>
                <PolyStepSegment x="0.1" y="5"/>
              </Polygon><LineDesc lineWidth="0" lineEnd="ROUND"/></Outline></SlotCavity>
            </Set></LayerFeature>"#,
            "",
        );
        let pdk = pdk(r#"[[rules.drilling.hole_diameter]]
id = "via-diameter"
select = { hole = "via" }
limit = { minimum = "0.2 mm" }

[[rules.drilling.slot_width]]
id = "slot-width"
select = { plating = "plated" }
limit = { minimum = "0.5 mm" }

[[rules.drilling.slot_to_board_edge_clearance]]
id = "slot-edge"
select = { plating = "plated" }
limit = { minimum = "0.2 mm" }"#);
        let report = check(&xml, &pdk, LayoutTarget::Board);
        let width = report
            .rules
            .iter()
            .find(|rule| rule.id == "slot-width")
            .unwrap();
        assert!(matches!(width.status, RuleStatus::Incomplete));
        assert_eq!(report.findings.len(), 2);
        for rule_id in ["via-diameter", "slot-edge"] {
            let rule = report.rules.iter().find(|rule| rule.id == rule_id).unwrap();
            assert!(matches!(rule.status, RuleStatus::Fail));
            assert_eq!(rule.checked, 1);
            let finding = report
                .findings
                .iter()
                .find(|finding| finding.rule_id == rule_id)
                .unwrap();
            assert!((actual_mm(&finding.measurement) - 0.1).abs() < 1e-9);
            assert!(!finding.sites.is_empty());
        }
    }

    #[test]
    fn a_repeated_board_is_measured_once_to_its_own_profile_not_the_panel() {
        let xml = r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
          <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="panel"/><LayerRef name="DRILL"/></Content>
          <Ecad><CadHeader units="MILLIMETER"/><CadData>
            <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"/>
            <Step name="board" type="BOARD">
              <Profile><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="10" y="0"/><PolyStepSegment x="10" y="10"/><PolyStepSegment x="0" y="10"/><PolyStepSegment x="0" y="0"/></Polygon></Profile>
              <LayerFeature layerRef="DRILL"><Set><Hole name="edge" diameter="1" platingStatus="PLATED" x="0.7" y="5"/></Set></LayerFeature>
            </Step>
            <Step name="panel" type="PALLET">
              <Profile><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="100" y="0"/><PolyStepSegment x="100" y="50"/><PolyStepSegment x="0" y="50"/><PolyStepSegment x="0" y="0"/></Polygon></Profile>
              <StepRepeat stepRef="board" x="10" y="10" nx="2" ny="1" dx="30" dy="0"/>
            </Step>
          </CadData></Ecad>
        </IPC-2581>"#;
        let pdk = pdk(r#"[[rules.drilling.hole_to_board_edge_clearance]]
id = "pth-edge"
select = { hole = "pth" }
limit = { minimum = "0.3 mm" }"#);
        let report = check(xml, &pdk, LayoutTarget::BoardArray);

        assert_eq!(report.rules[0].checked, 2, "one hole on each placed board");
        let [finding] = report.findings.as_slice() else {
            panic!("the board is measured once: {:?}", report.findings);
        };
        assert!((actual_mm(&finding.measurement) - 0.2).abs() < 1e-8);
        let frame = &report.frames[finding.frame as usize];
        assert_eq!(frame.step, "board");
        assert_eq!(
            frame
                .placements
                .iter()
                .map(|placement| (placement.instance, placement.transform[4]))
                .collect::<Vec<_>>(),
            [(Some(0), 10.0), (Some(1), 40.0)],
            "the finding occurs wherever the panel places the board"
        );
        for subject in &finding.subjects {
            let provenance = subject
                .provenance
                .as_ref()
                .or(subject.source.as_ref())
                .unwrap();
            assert_eq!(provenance.step.as_deref(), Some("board"));
            assert_eq!(provenance.instance_index, None, "the board's own");
        }
        let profile = board_profile(&finding.sites[0])
            .shape
            .bounding_box
            .unwrap()
            .as_bbox();
        assert_eq!(
            (profile.min, profile.max),
            (Point::new(0.0, 0.0), Point::new(10.0, 10.0)),
            "measured to the board's profile, in the board's own frame"
        );
        assert!(
            profile.contains_point(
                finding
                    .location
                    .point
                    .map(|p| Point::new(p.x, p.y))
                    .unwrap()
            )
        );
    }
}
