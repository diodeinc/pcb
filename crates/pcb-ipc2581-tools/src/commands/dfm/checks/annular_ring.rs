use std::collections::HashMap;
use std::sync::OnceLock;

use pcb_ir::geom::dfm::{Distance, circular_region};
use pcb_ir::geom::region::ring_edges;
use pcb_ir::geom::{BBox, ContourSet, Point, tol};

use super::drilled_board_edge_clearance::slot_evidence;
use super::{
    Evaluation, Measured, MeasuredSite, hole_subject, holes_of_class, layers, slot_subject,
    slots_of_plating, spanned_layers, violates,
};
use crate::commands::dfm::design::{CopperLayer, Design, Hole, HoleClass, Land};
use crate::commands::dfm::par_map;
use crate::commands::dfm::pdk::SlotPlating;
use crate::commands::dfm::report::{Evidence, MeasurementKind, SourceLocator, Subject};
use crate::commands::dfm::rules::Conditions;

struct RingSubject<'a> {
    copper: &'a CopperLayer,
    land: Option<&'a Land>,
    in_copper: bool,
}

pub(super) fn evaluate(
    limit_mm: f64,
    superseded_below_mm: Option<f64>,
    class: HoleClass,
    conditions: &Conditions,
    design: &Design,
) -> anyhow::Result<Evaluation> {
    if class == HoleClass::Npth {
        return npth_lands(limit_mm, conditions, design);
    }
    let holes = holes_of_class(design, class);
    if holes.is_empty() {
        return Ok(Evaluation {
            checked: 0,
            measured: Vec::new(),
        });
    }
    let coppers = &design.copper_layers;
    let cache = design.annular_enclosures.get_or_init(|| {
        (0..design.holes.len() * coppers.len())
            .map(|_| OnceLock::new())
            .collect()
    });
    let mut circles = HashMap::<u64, ContourSet>::new();
    for &(_, h) in &holes {
        let r = h.diameter_mm / 2.0 + limit_mm;
        if let std::collections::hash_map::Entry::Vacant(e) = circles.entry(r.to_bits()) {
            e.insert(circular_region(Point::ZERO, r, design.resolution)?);
        }
    }
    let per_hole: Vec<_> = par_map(&holes, |&(hi, hole)| {
        let radius = hole.diameter_mm / 2.0;
        let req_r = radius + limit_mm;
        let enclosures: Vec<_> = spanned_layers(design, &hole.drill_span, conditions)
            .filter_map(|(ci, copper)| {
                let land = design.hole_lands[hi]
                    .iter()
                    .find(|&&(lci, _)| lci as usize == ci)
                    .map(|&(_, li)| &copper.lands[li as usize]);
                let &(in_copper, enc) = cache[hi * coppers.len() + ci].get_or_init(|| {
                    let b = &copper.boundary;
                    let inside = b.contains_regular_point(hole.center);
                    let enc = inside
                        .then(|| b.circular_enclosure(hole.center, radius, f64::INFINITY))
                        .flatten();
                    (inside, enc)
                });
                let required = land.is_some() || hole.drill_span.terminates_on(ci);
                (in_copper || required).then_some((
                    RingSubject { copper, land, in_copper },
                    if in_copper {
                        enc.filter(|d| d.mm <= limit_mm + tol::EPSILON_MM)
                    } else {
                        Some(Distance::exact(0.0, hole.center, hole.center))
                    },
                ))
            })
            .collect();
        let mut worst = enclosures
            .iter()
            .filter_map(|(s, e)| e.map(|e| (s, e)))
            .min_by(|(_, a), (_, b)| a.mm.total_cmp(&b.mm))
            .map(|(s, e)| measured(design, hole, s, e, req_r));
        if let Some(worst) = &mut worst
            && !superseded_below_mm.is_some_and(|req| violates(&worst.distance, req))
        {
            worst.sites = enclosures
                .iter()
                .filter_map(|(s, e)| Some((s, (*e).filter(|d| violates(d, limit_mm))?)))
                .map(|(s, e)| {
                    let detail = measured(design, hole, s, e, req_r);
                    let req = circles[&req_r.to_bits()].translated(hole.center)?;
                    let mut ev = ring_evidence(hole, s, req_r);
                    let clip = req.bbox.expand(4.0 * tol::REGION_MM);
                    let missing = if !s.in_copper && !s.copper.boundary.segments_meeting(clip).any(|_| true) {
                        req
                    } else {
                        let local = s.copper.image.clip_to_bbox(clip, &s.copper.boundary);
                        if local.is_empty() { req } else { req.difference(&local)? }
                    };
                    ev.push(Evidence::region("missing_copper", &missing));
                    let mut site = MeasuredSite::new(
                        e,
                        detail.bbox,
                        detail.layers,
                        ev,
                        if s.in_copper {
                            MeasurementKind::RadialEnclosure
                        } else {
                            MeasurementKind::MissingCopper
                        },
                    );
                    site.subjects = detail.subjects;
                    site.note = if !s.in_copper {
                        Some("Required copper is absent at the drill center; this layer has zero enclosure.".to_owned())
                    } else if e.mm < 0.0 {
                        Some("The drilled hole breaches the copper boundary; the annular enclosure is signed.".to_owned())
                    } else {
                        None
                    };
                    Ok::<_, anyhow::Error>(site)
                })
                .collect::<anyhow::Result<_>>()?;
        }
        Ok::<_, anyhow::Error>((enclosures.len(), worst))
    })
    .into_iter()
    .collect::<anyhow::Result<_>>()?;
    Ok(Evaluation {
        checked: per_hole.iter().map(|(c, _)| c).sum(),
        measured: per_hole.into_iter().filter_map(|(_, m)| m).collect(),
    })
}

fn npth_lands(
    limit_mm: f64,
    conditions: &Conditions,
    design: &Design,
) -> anyhow::Result<Evaluation> {
    let (mut checked, mut out) = (0, Vec::new());
    for (hi, hole) in holes_of_class(design, HoleClass::Npth) {
        let (r, req_r) = (hole.diameter_mm / 2.0, hole.diameter_mm / 2.0 + limit_mm);
        let mut encs = Vec::new();
        for (ci, copper) in spanned_layers(design, &hole.drill_span, conditions) {
            let lands: Vec<_> = design.npth_lands[hi]
                .iter()
                .filter(|&&(lci, _)| lci as usize == ci)
                .map(|&(_, li)| &copper.lands[li as usize])
                .collect();
            let Some(&first) = lands.first() else {
                continue;
            };
            checked += 1;
            let imgs = lands.iter().filter_map(|l| l.image.as_ref());
            let union = ContourSet::union_all(design.resolution, imgs.clone().cloned())?;
            let cleared =
                union.difference(&copper.image.clip_to_bbox(union.bbox, &copper.boundary))?;
            let filled = ContourSet::union_all(
                design.resolution,
                imgs.map(crate::commands::dfm::design::filled_outline),
            )?
            .difference(&cleared)?;
            let enc = filled
                .prepare_query()
                .circular_enclosure(hole.center, r, limit_mm);
            encs.push((
                RingSubject {
                    copper,
                    land: Some(first),
                    in_copper: true,
                },
                enc,
            ));
        }
        let Some((s, e)) = encs
            .iter()
            .filter_map(|(s, e)| e.map(|e| (s, e)))
            .min_by(|(_, a), (_, b)| a.mm.total_cmp(&b.mm))
        else {
            continue;
        };
        let mut worst = measured(design, hole, s, e, req_r);
        for (s, e) in &encs {
            let Some(e) = (*e).filter(|d| violates(d, limit_mm)) else {
                continue;
            };
            let detail = measured(design, hole, s, e, req_r);
            let mut site = MeasuredSite::new(
                e,
                detail.bbox,
                detail.layers,
                ring_evidence(hole, s, req_r),
                MeasurementKind::RadialEnclosure,
            );
            site.subjects = detail.subjects;
            site.note = Some(
                "The NPTH's intentional land: the radial extent of its filled outline beyond the drill."
                    .to_owned(),
            );
            worst.sites.push(site);
        }
        out.push(worst);
    }
    Ok(Evaluation {
        checked,
        measured: out,
    })
}

fn measured(
    design: &Design,
    hole: &Hole,
    s: &RingSubject,
    enclosure: Distance,
    req_r: f64,
) -> Measured {
    let land = s.land.map_or_else(
        || Subject {
            role: "land",
            kind: "composed_copper",
            name: Some(s.copper.layer.name.clone()),
            ..Subject::default()
        },
        |l| Subject {
            role: "land",
            kind: "padstack_land",
            name: design.resolve(l.primitive_ref),
            reference_designator: design.resolve(l.reference_designator),
            pin: design.resolve(l.pin),
            net: design.resolve(l.net),
            padstack_ref: design.resolve(Some(l.padstack)),
            source: Some(SourceLocator {
                step: design.resolve(l.step),
                layer: Some(s.copper.layer.name.clone()),
                set_index: Some(l.source_set_index),
                feature_index: Some(l.source_feature_index),
                instance_index: None,
            }),
            provenance: Some(l.provenance.clone()),
            ..Subject::default()
        },
    );
    Measured {
        distance: enclosure,
        bbox: BBox::from_point(hole.center).expand(req_r),
        layers: layers([&hole.layer, &s.copper.layer]),
        subjects: vec![hole_subject(design, hole, "hole"), land],
        sites: Vec::new(),
    }
}

fn ring_evidence(hole: &Hole, s: &RingSubject, req_r: f64) -> Vec<Evidence> {
    [
        Evidence::circle("drilled_hole", hole.center, hole.diameter_mm),
        Evidence::circle("required_copper_envelope", hole.center, 2.0 * req_r),
    ]
    .into_iter()
    .chain(
        s.land
            .map(|l| Evidence::bounds("source_padstack_land_bounds", l.bbox)),
    )
    .collect()
}

pub(super) fn plated_slot_enclosure(
    limit_mm: f64,
    conditions: &Conditions,
    design: &Design,
) -> anyhow::Result<Evaluation> {
    let (mut checked, mut measured) = (0, Vec::new());
    for (si, slot) in slots_of_plating(design, SlotPlating::Plated) {
        let (mut sites, mut least): (Vec<MeasuredSite>, Option<(Distance, Vec<_>)>) =
            (Vec::new(), None);
        for (ci, copper) in spanned_layers(design, &slot.drill_span, conditions) {
            let required = slot.drill_span.terminates_on(ci)
                || design.slot_lands[si]
                    .iter()
                    .any(|&(lci, _)| lci as usize == ci);
            let touching = slot
                .outline
                .rings
                .iter()
                .flat_map(ring_edges)
                .any(|(s, e)| {
                    copper
                        .boundary
                        .segment_nearest_within(s, e, tol::REGION_MM)
                        .is_some_and(|d| d.mm <= tol::REGION_MM)
                });
            if !required && !touching && slot.outline.intersection(&copper.image)?.is_empty() {
                continue;
            }
            checked += 1;
            let filled = copper
                .image
                .clip_to_bbox(
                    slot.outline.bbox.expand(limit_mm + 4.0 * tol::REGION_MM),
                    &copper.boundary,
                )
                .union(&slot.outline.disk_dilate(tol::REGION_MM)?)?;
            let b = filled.prepare_query();
            let Some(mut d) = slot
                .outline
                .rings
                .iter()
                .flat_map(ring_edges)
                .filter_map(|(s, e)| b.segment_nearest_within(s, e, limit_mm))
                .min_by(|a, b| a.mm.total_cmp(&b.mm))
                .map(|d| d.also_uncertain(slot.outline.uncertainty_mm))
            else {
                continue;
            };
            if d.mm <= tol::REGION_MM {
                (d.mm, d.second) = (0.0, d.first);
            }
            let fl = layers([&slot.layer, &copper.layer]);
            if least.as_ref().is_none_or(|(l, _)| d.mm < l.mm) {
                least = Some((d, fl.clone()));
            }
            if !violates(&d, limit_mm) {
                continue;
            }
            let env = slot.outline.disk_dilate(limit_mm)?;
            let mut site = MeasuredSite::new(
                d,
                env.bbox,
                fl,
                vec![
                    slot_evidence(slot),
                    Evidence::region("required_copper_envelope", &env.difference(&slot.outline)?),
                    Evidence::region("missing_copper", &env.difference(&filled)?),
                ],
                if d.mm <= f64::EPSILON {
                    MeasurementKind::MissingCopper
                } else {
                    MeasurementKind::Clearance
                },
            );
            site.subjects = vec![slot_subject(design, slot, "slot")];
            if d.mm <= f64::EPSILON {
                site.note = Some(
                    "Copper does not enclose the complete slot boundary; nominal enclosure is zero."
                        .to_owned(),
                );
            }
            sites.push(site);
        }
        if let Some(w) = sites
            .iter()
            .min_by(|a, b| a.distance.mm.total_cmp(&b.distance.mm))
        {
            measured.push(Measured {
                distance: w.distance,
                bbox: w.bbox,
                layers: w.layers.clone(),
                subjects: w.subjects.clone(),
                sites,
            });
        } else if let Some((distance, layers)) = least {
            measured.push(Measured {
                distance,
                bbox: slot.bbox,
                layers,
                subjects: vec![slot_subject(design, slot, "slot")],
                sites: Vec::new(),
            });
        }
    }
    Ok(Evaluation { checked, measured })
}

#[cfg(test)]
mod tests {
    use pcb_ir::dialects::ipc::ArtworkScope;
    use pcb_ir::geom::Resolution;

    use crate::commands::dfm::fixtures;
    use crate::ipc2581::Ipc2581;

    use super::*;

    /// A 1 mm plated hole at the origin through copper layers `L0..Ln`,
    /// with a 2 mm copper square on each layer named in `copper_on`, and
    /// an optional drill span.
    fn board(layer_count: usize, copper_on: &[usize], span: Option<(usize, usize)>) -> Ipc2581 {
        Ipc2581::parse(&board_xml(layer_count, copper_on, span)).unwrap()
    }

    fn board_xml(layer_count: usize, copper_on: &[usize], span: Option<(usize, usize)>) -> String {
        let layer_names = (0..layer_count).map(|index| format!("L{index}"));
        let refs = layer_names
            .clone()
            .map(|name| format!(r#"<LayerRef name="{name}"/>"#))
            .collect::<String>();
        let layers = layer_names
            .clone()
            .map(|name| {
                format!(
                    r#"<Layer name="{name}" layerFunction="CONDUCTOR" side="INTERNAL" polarity="POSITIVE"/>"#
                )
            })
            .collect::<String>();
        let drill_span = span
            .map(|(from, to)| format!(r#"<Span fromLayer="L{from}" toLayer="L{to}"/>"#))
            .unwrap_or_default();
        let copper = copper_on
            .iter()
            .map(|index| {
                format!(
                    r#"<LayerFeature layerRef="L{index}"><Set polarity="POSITIVE"><Features><Contour><Polygon>
                      <PolyBegin x="-1" y="-1"/><PolyStepSegment x="1" y="-1"/><PolyStepSegment x="1" y="1"/>
                      <PolyStepSegment x="-1" y="1"/><PolyStepSegment x="-1" y="-1"/>
                    </Polygon></Contour></Features></Set></LayerFeature>"#
                )
            })
            .collect::<String>();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="FABRICATION"/>
    <StepRef name="board"/>
    {refs}
    <LayerRef name="DRILL"/>
  </Content>
  <Ecad>
    <CadHeader units="MILLIMETER"/>
    <CadData>
      {layers}
      <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE">{drill_span}</Layer>
      <Step name="board" type="BOARD">
        <Datum x="0" y="0"/>
        {copper}
        <LayerFeature layerRef="DRILL">
          <Set polarity="POSITIVE">
            <Hole name="H1" diameter="1" platingStatus="PLATED" x="0" y="0"/>
          </Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#
        )
    }

    fn evaluate_pth(ipc: &Ipc2581) -> Evaluation {
        let rules = fixtures::rules(&fixtures::pdk(
            r#"[[rules.copper.annular_ring]]
id = "pth-ring"
select = { hole = "pth" }
limit = { minimum = "0.2 mm" }"#,
        ));
        let imported = pcb_ir::import::ipc2581::import_design(ipc, Resolution::default()).unwrap();
        let design = Design::board(&imported, &rules, Resolution::default());
        evaluate(0.2, None, HoleClass::Pth, &rules[0].conditions, &design).unwrap()
    }

    #[test]
    fn a_plated_hole_drilling_only_surface_pins_is_judged_as_a_via() {
        // A 0.3 mm plated hole with 0.4 mm lands (0.05 mm rings), drilled
        // through pin 1 of U1.
        let xml = |pin_type: &str| {
            let pads = ["L0", "L1"]
                .map(|layer| {
                    format!(
                        r#"<LayerFeature layerRef="{layer}"><Set net="N1"><Pad padstackDefRef="P"><Location x="0" y="0"/>
                        <StandardPrimitiveRef id="land"/><PinRef componentRef="U1" pin="1"/></Pad></Set></LayerFeature>"#
                    )
                })
                .concat();
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/>
    <LayerRef name="L0"/><LayerRef name="L1"/><LayerRef name="DRILL"/>
    <DictionaryStandard units="MILLIMETER"><EntryStandard id="land"><Circle diameter="0.4"/></EntryStandard></DictionaryStandard>
  </Content>
  <Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="L0" layerFunction="CONDUCTOR" side="TOP" polarity="POSITIVE"/>
    <Layer name="L1" layerFunction="CONDUCTOR" side="BOTTOM" polarity="POSITIVE"/>
    <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"/>
    <Step name="board" type="BOARD">
      <Datum x="0" y="0"/>
      <PadStackDef name="P">
        <PadstackHoleDef name="H" diameter="0.3" platingStatus="PLATED" plusTol="0" minusTol="0" x="0" y="0"/>
        <PadstackPadDef layerRef="L0" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef>
        <PadstackPadDef layerRef="L1" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef>
      </PadStackDef>
      <Package name="pkg" type="OTHER"><Pin number="1" type="{pin_type}"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pin></Package>
      <Component refDes="U1" packageRef="pkg" layerRef="L0" mountType="THMT" part="u"><Location x="0" y="0"/></Component>
      {pads}
      <LayerFeature layerRef="DRILL"><Set geometry="P" net="N1">
        <Hole name="H1" diameter="0.3" platingStatus="PLATED" plusTol="0" minusTol="0" x="0" y="0"/>
      </Set></LayerFeature>
    </Step>
  </CadData></Ecad>
</IPC-2581>"#
            )
        };
        let pdk = fixtures::pdk(
            r#"[[rules.copper.annular_ring]]
id = "via-ring"
select = { hole = "via" }
limit = { minimum = "0.04 mm" }

[[rules.copper.annular_ring]]
id = "pth-ring"
select = { hole = "pth" }
limit = { minimum = "0.2 mm" }"#,
        );
        let judged = |pin_type: &str| {
            let report = fixtures::report(&xml(pin_type), &pdk, crate::LayoutTarget::Board);
            // Whether each rule judged the hole, and how many findings it made.
            let judged = |id: &str| {
                let rule = report.rules.iter().find(|rule| rule.id == id).unwrap();
                (rule.checked > 0, rule.finding_count)
            };
            (judged("via-ring"), judged("pth-ring"))
        };
        // A surface pin carries no lead: the 0.05 mm ring meets the via
        // minimum, and no PTH is left to judge.
        assert_eq!(judged("SURFACE"), ((true, 0), (false, 0)));
        // A through pin's hole holds a lead and keeps the PTH minimum.
        assert_eq!(judged("THRU"), ((false, 0), (true, 1)));
        // The class does not depend on which other rules the PDK has.
        let diameter = fixtures::pdk(
            "[[rules.drilling.hole_diameter]]\nid = \"via-drill\"\nselect = { hole = \"via\" }\nlimit = { minimum = \"0.1 mm\" }",
        );
        let report = fixtures::report(&xml("SURFACE"), &diameter, crate::LayoutTarget::Board);
        assert!(
            report
                .rules
                .iter()
                .any(|rule| rule.id == "via-drill" && rule.checked == 1)
        );
    }

    #[test]
    fn intermediate_antipad_without_a_source_land_is_not_an_annular_subject() {
        let evaluation = evaluate_pth(&board(3, &[0, 2], None));

        assert_eq!(evaluation.checked, 2);
        assert!(evaluation.measured.is_empty());
    }

    #[test]
    fn passing_annular_minimum_does_not_hide_a_larger_preferred_ring() {
        let pdk = fixtures::pdk(
            r#"[[rules.copper.annular_ring]]
id = "ring"
select = { hole = "pth" }
limit = { minimum = "0.4 mm", preferred = "0.6 mm" }"#,
        );
        let report = fixtures::report(
            &board_xml(3, &[0, 2], None),
            &pdk,
            crate::LayoutTarget::Board,
        );
        let ring_findings = report
            .findings
            .iter()
            .filter(|finding| finding.rule_id.starts_with("ring"))
            .collect::<Vec<_>>();
        assert_eq!(ring_findings.len(), 1);
        let finding = ring_findings[0];
        assert_eq!(finding.rule_id, "ring.preferred");
        assert_eq!(finding.measurement.actual_mm(), Some(0.5));
        assert_eq!(finding.sites.len(), 2);
        for site in &finding.sites {
            assert_eq!(site.measurement.actual_mm(), Some(0.5));
            assert!(site.layers.iter().all(|layer| layer.name != "L1"));
        }
    }

    #[test]
    fn independent_ring_rules_sharing_prefix_export_sqlite_report() {
        let pdk = fixtures::pdk(
            r#"[[rules.copper.annular_ring]]
id = "ring"
select = { hole = "pth" }
cases = [{ id = "outer", when = { copper = { position = "outer" } }, limit = { minimum = "0.4 mm" } }]

[[rules.copper.annular_ring]]
id = "ring.outer"
select = { hole = "pth" }
limit = { preferred = "0.6 mm" }"#,
        );
        // 3-layer board: outer L0/L2 have 0.5 mm rings (pass 0.4 mm minimum),
        // while inner L1 has a 0.25 mm ring (< 0.4 mm, violating 0.6 mm preferred).
        let xml = board_xml(3, &[0, 1, 2], None).replace(
            r#"<LayerFeature layerRef="L1"><Set polarity="POSITIVE"><Features><Contour><Polygon>
                      <PolyBegin x="-1" y="-1"/><PolyStepSegment x="1" y="-1"/><PolyStepSegment x="1" y="1"/>
                      <PolyStepSegment x="-1" y="1"/><PolyStepSegment x="-1" y="-1"/>"#,
            r#"<LayerFeature layerRef="L1"><Set polarity="POSITIVE"><Features><Contour><Polygon>
                      <PolyBegin x="-0.75" y="-0.75"/><PolyStepSegment x="0.75" y="-0.75"/><PolyStepSegment x="0.75" y="0.75"/>
                      <PolyStepSegment x="-0.75" y="0.75"/><PolyStepSegment x="-0.75" y="-0.75"/>"#,
        );
        let report = fixtures::report(&xml, &pdk, crate::LayoutTarget::Board);
        let pref = report
            .findings
            .iter()
            .find(|f| f.rule_id == "ring.outer.preferred")
            .expect("ring.outer.preferred finding");
        assert!(!pref.sites.is_empty());
        assert_eq!(pref.measurement.actual_mm(), Some(0.25));
        crate::commands::dfm::store::database(&report).expect("sqlite report exports cleanly");
    }

    #[test]
    fn fully_cleared_intermediate_source_land_still_requires_an_annular_ring() {
        let ipc = Ipc2581::parse(
            r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="land"><Circle diameter="2"/></EntryStandard>
    </DictionaryStandard>
  </Content>
  <Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="L0" layerFunction="CONDUCTOR" side="TOP" polarity="POSITIVE"/>
    <Layer name="L1" layerFunction="CONDUCTOR" side="INTERNAL" polarity="POSITIVE"/>
    <Layer name="L2" layerFunction="CONDUCTOR" side="BOTTOM" polarity="POSITIVE"/>
    <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE">
      <Span fromLayer="L0" toLayer="L2"/>
    </Layer>
    <Step name="board" type="BOARD"><Datum x="0" y="0"/>
      <LayerFeature layerRef="L0"><Set><Pad padstackDefRef="stack"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pad></Set></LayerFeature>
      <LayerFeature layerRef="L1">
        <Set><Pad padstackDefRef="stack"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pad></Set>
        <Set polarity="NEGATIVE"><Features><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Features></Set>
      </LayerFeature>
      <LayerFeature layerRef="L2"><Set><Pad padstackDefRef="stack"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pad></Set></LayerFeature>
      <LayerFeature layerRef="DRILL"><Set geometry="stack">
        <Hole name="H1" diameter="1" platingStatus="PLATED" x="0" y="0"/>
      </Set></LayerFeature>
    </Step>
  </CadData></Ecad>
</IPC-2581>"#,
        )
        .unwrap();
        let imported = pcb_ir::import::ipc2581::import_design(&ipc, Resolution::default()).unwrap();
        let middle = imported.layer_id("L1").unwrap();
        assert!(
            imported
                .physical_lands(ArtworkScope::Board, Resolution::default())
                .unwrap()
                .iter()
                .all(|land| land.layer != middle),
            "the source land has no final copper"
        );
        let evaluation = evaluate_pth(&ipc);
        assert_eq!(evaluation.checked, 3, "source identity makes L1 required");
        assert_eq!(evaluation.measured.len(), 1);
        let measured = &evaluation.measured[0];
        assert_eq!(measured.distance.mm, 0.0);
        assert_eq!(measured.layers[1].name, "L1");
        assert_eq!(measured.subjects[1].kind, "padstack_land");
        assert_eq!(measured.subjects[1].padstack_ref.as_deref(), Some("stack"));
    }

    #[test]
    fn physical_terminals_are_independent_of_copper_declaration_order() {
        let stackup = [0, 1, 2, 3].map(|i| format!(r#"<StackupLayer layerOrGroupRef="L{i}" thickness="0.035" tolPlus="0" tolMinus="0" sequence="{i}"/>"#)).join("");
        for span in [None, Some((1, 2))] {
            let terminals = if span.is_some() { [1, 2] } else { [0, 3] };
            for copper_on in [&terminals[..], &terminals[..1]] {
                let xml = board_xml(4, copper_on, span).replace(r#"<Step name="board""#, &format!(r#"
                    <Stackup name="Primary" overallThickness="0.14" tolPlus="0" tolMinus="0" whereMeasured="METAL" stackupStatus="PROPOSED">
                      <StackupGroup name="Group" thickness="0.14" tolPlus="0" tolMinus="0">{stackup}</StackupGroup>
                    </Stackup><Step name="board""#));
                let shuffled = xml
                    .replace(r#"<Layer name="L1""#, r#"<Layer name="TEMP""#)
                    .replace(r#"<Layer name="L3""#, r#"<Layer name="L1""#)
                    .replace(r#"<Layer name="TEMP""#, r#"<Layer name="L3""#);
                for xml in [&xml, &shuffled] {
                    let evaluation = evaluate_pth(&Ipc2581::parse(xml).unwrap());
                    assert_eq!(evaluation.checked, 2, "span {span:?}");
                    assert_eq!(
                        evaluation.measured.len(),
                        2 - copper_on.len(),
                        "span {span:?}"
                    );
                    if let Some(finding) = evaluation.measured.first() {
                        assert_eq!(finding.layers[1].name, format!("L{}", terminals[1]));
                        assert_eq!(finding.distance.mm, 0.0);
                    }
                }
            }
        }
    }

    #[test]
    fn all_failing_terminal_layers_have_independent_geometry_sites() {
        let evaluation = evaluate_pth(&board(4, &[], None));
        assert_eq!(evaluation.measured.len(), 1, "retain one finding per hole");
        let finding = &evaluation.measured[0];
        assert_eq!(finding.sites.len(), 2);
        assert_eq!(
            finding.layers[1].name, "L0",
            "retain the original worst-layer representative"
        );
        assert_eq!(
            finding
                .sites
                .iter()
                .map(|site| site.layers[1].name.as_str())
                .collect::<Vec<_>>(),
            vec!["L0", "L3"]
        );
        assert!(finding.sites.iter().all(|site| {
            matches!(site.measurement_kind, MeasurementKind::MissingCopper)
                && site.evidence.iter().any(|evidence| {
                    evidence.role == "missing_copper" && !evidence.shape.paths.is_empty()
                })
        }));
        for site in &finding.sites {
            let evidence = site
                .evidence
                .iter()
                .find(|evidence| evidence.role == "missing_copper")
                .unwrap();
            assert!(!evidence.shape.paths.is_empty());
            let envelope = site
                .evidence
                .iter()
                .find(|evidence| evidence.role == "required_copper_envelope")
                .unwrap();
            assert!((envelope.shape.diameter.unwrap() - 1.4).abs() < 1e-12);
            assert_eq!(site.distance.mm, 0.0);
        }
    }

    #[test]
    fn local_missing_copper_keeps_enclosing_planes_holes_and_repainted_islands() {
        use pcb_ir::geom::Point;
        let resolution = Resolution::default();

        let rectangle = |x0, y0, x1, y1| {
            ContourSet::rectangle(
                BBox {
                    min: Point::new(x0, y0),
                    max: Point::new(x1, y1),
                },
                resolution,
            )
        };
        let copper = rectangle(-100.0, -100.0, 100.0, 100.0)
            .difference(&rectangle(-0.4, -0.4, 0.4, 0.4))
            .unwrap()
            .union(&rectangle(-0.1, -0.1, 0.1, 0.1))
            .unwrap()
            .union(&rectangle(200.0, 200.0, 201.0, 201.0))
            .unwrap();
        let required = circular_region(Point::ZERO, 0.6, resolution).unwrap();
        let boundary = copper.prepare_query();
        let local = required
            .difference(&copper.clip_to_bbox(required.bbox, &boundary))
            .unwrap();
        let complete = required.difference(&copper).unwrap();
        // The two differences round on different integer grids, so compare
        // by area rather than by exact boundary.
        let negligible = resolution.tolerance_mm.powi(2);
        assert!(local.difference(&complete).unwrap().area() <= negligible);
        assert!(complete.difference(&local).unwrap().area() <= negligible);
        assert!(
            !local.contains_point(Point::ZERO),
            "repainted island supplies copper"
        );
        assert!(
            local.contains_point(Point::new(0.3, 0.0)),
            "hole remains missing copper"
        );
        assert!(
            !local.contains_point(Point::new(0.5, 0.0)),
            "enclosing plane is retained"
        );
    }
}

#[cfg(test)]
mod slot_tests {
    use super::*;
    use crate::LayoutTarget;
    use crate::commands::dfm::report::{RuleStatus, Verdict};
    use crate::commands::dfm::{self, fixtures};
    use pcb_ir::geom::Resolution;

    const RULE: &str = r#"[[rules.copper.plated_slot_enclosure]]
id = "slot-enclosure"
limit = { minimum = "0.2 mm", preferred = "0.3 mm" }"#;

    fn copper(right: f64) -> String {
        format!(
            r#"<Set><Features><Contour><Polygon>
          <PolyBegin x="-2" y="-1"/><PolyStepSegment x="{right}" y="-1"/>
          <PolyStepSegment x="{right}" y="1"/><PolyStepSegment x="-2" y="1"/>
          <PolyStepSegment x="-2" y="-1"/>
        </Polygon></Contour></Features></Set>"#
        )
    }

    fn board(shape: &str, copper: [&str; 3], span: &str) -> String {
        let artwork: String = copper
            .iter()
            .enumerate()
            .map(|(i, c)| format!(r#"<LayerFeature layerRef="L{i}">{c}</LayerFeature>"#))
            .collect();
        format!(
            r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
          <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/>
            <LayerRef name="L0"/><LayerRef name="L1"/><LayerRef name="L2"/><LayerRef name="ROUT"/>
          </Content><Ecad><CadHeader units="MILLIMETER"/><CadData>
            <Layer name="L2" layerFunction="CONDUCTOR" side="BOTTOM" polarity="POSITIVE"/>
            <Layer name="L0" layerFunction="CONDUCTOR" side="TOP" polarity="POSITIVE"/>
            <Layer name="L1" layerFunction="CONDUCTOR" side="INTERNAL" polarity="POSITIVE"/>
            <Layer name="ROUT" layerFunction="ROUT" side="ALL" polarity="POSITIVE">{span}</Layer>
            <Stackup name="Primary" overallThickness="1.6" whereMeasured="METAL">
              <StackupGroup name="G" thickness="1.6">
                <StackupLayer layerOrGroupRef="L0" thickness="0.05" sequence="0"/>
                <StackupLayer layerOrGroupRef="L1" thickness="0.05" sequence="1"/>
                <StackupLayer layerOrGroupRef="L2" thickness="0.05" sequence="2"/>
              </StackupGroup>
            </Stackup>
            <Step name="board" type="BOARD"><Profile><Polygon><PolyBegin x="-50" y="-50"/><PolyStepSegment x="50" y="-50"/><PolyStepSegment x="50" y="50"/><PolyStepSegment x="-50" y="50"/><PolyStepSegment x="-50" y="-50"/></Polygon></Profile>{artwork}
              <LayerFeature layerRef="ROUT"><Set>
                <SlotCavity name="S" platingStatus="PLATED">{shape}</SlotCavity>
              </Set></LayerFeature>
            </Step>
          </CadData></Ecad></IPC-2581>"#
        )
    }

    fn check(xml: &str) -> dfm::DfmReport {
        let support = "[profiles.test.support]\ndrill_spans = [\"blind\", \"buried\"]\n";
        fixtures::report(
            xml,
            &fixtures::pdk(&format!("{support}{RULE}")),
            LayoutTarget::Board,
        )
    }

    const OVAL: &str = r#"<Location x="0" y="0"/><Oval width="2" height="0.6"/>"#;
    const THROUGH: &str = r#"<Span fromLayer="L0" toLayer="L2"/>"#;

    #[test]
    fn full_boundary_enclosure_and_report_tiers_include_asymmetric_copper() {
        for (right, failures) in [(1.4, 0), (1.25, 1), (1.1, 2)] {
            let copper = copper(right);
            let report = check(&board(OVAL, [&copper, "", &copper], THROUGH));
            assert_eq!(report.rules[0].checked, 2);
            assert_eq!(report.findings.len(), failures.min(1));
            assert_eq!(matches!(report.verdict, Verdict::Fail), failures == 2);
            assert_eq!(
                matches!(report.rules[1].status, RuleStatus::Warning),
                failures > 0
            );
            for finding in &report.findings {
                assert!((finding.measurement.actual_mm().unwrap() - (right - 1.0)).abs() < 1e-8);
                assert_eq!(finding.sites.len(), 2);
                assert!(
                    finding
                        .sites
                        .iter()
                        .all(|s| matches!(s.measurement_kind, MeasurementKind::Clearance))
                );
            }
        }
    }

    #[test]
    fn missing_or_breached_terminal_copper_is_zero_and_span_is_respected() {
        let copper = copper(1.4);
        let breached = copper.replace("1.4", "0.9");
        for terminal in ["", breached.as_str()] {
            let report = check(&board(
                OVAL,
                ["", terminal, &copper],
                r#"<Span fromLayer="L1" toLayer="L2"/>"#,
            ));
            assert_eq!(report.rules[0].checked, 2);
            let finding = &report.findings[0];
            assert_eq!(finding.measurement.actual_mm(), Some(0.0));
            assert_eq!(finding.sites.len(), 1);
            assert_eq!(finding.sites[0].layers[1].name, "L1");
            assert!(matches!(
                finding.sites[0].measurement_kind,
                MeasurementKind::MissingCopper
            ));
            assert!(
                finding.sites[0]
                    .evidence
                    .iter()
                    .any(|e| e.role == "missing_copper" && !e.shape.paths.is_empty())
            );
        }
    }

    #[test]
    fn cleared_intermediate_source_land_remains_required() {
        let copper = copper(1.4);
        let land = r#"<Set><Pad padstackDefRef="P"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pad></Set>"#;
        let inner = format!(
            "{land}{}",
            copper.replace("<Set>", "<Set polarity=\"NEGATIVE\">")
        );
        let xml = board(OVAL, [&copper, &inner, &copper], THROUGH)
            .replace("</Content>", r#"<DictionaryStandard units="MILLIMETER"><EntryStandard id="land"><Oval width="2.6" height="1"/></EntryStandard></DictionaryStandard></Content>"#)
            .replace("<Step name=\"board\" type=\"BOARD\">", r#"<Step name="board" type="BOARD"><PadStackDef name="P"><PadstackPadDef layerRef="L1" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef></PadStackDef>"#);
        let report = check(&xml);
        assert_eq!(report.rules[0].checked, 3);
        assert_eq!(report.findings[0].sites.len(), 1);
        assert_eq!(report.findings[0].sites[0].layers[1].name, "L1");
        assert_eq!(report.findings[0].measurement.actual_mm(), Some(0.0));
    }

    #[test]
    fn outline_slot_uses_its_sloped_boundary_not_a_bounding_box() {
        let shape = r#"<Outline><Polygon><PolyBegin x="-1" y="-1"/><PolyStepSegment x="1" y="1"/><PolyStepSegment x="1" y="1.4"/><PolyStepSegment x="-1" y="-0.6"/><PolyStepSegment x="-1" y="-1"/></Polygon><LineDesc lineEnd="ROUND" lineWidth="0"/></Outline>"#;
        let copper = r#"<Set><Features><Contour><Polygon><PolyBegin x="-2" y="-2.3"/><PolyStepSegment x="2" y="1.7"/><PolyStepSegment x="2" y="2.7"/><PolyStepSegment x="-2" y="-1.3"/><PolyStepSegment x="-2" y="-2.3"/></Polygon></Contour></Features></Set>"#;
        let report = check(&board(shape, [copper, "", copper], THROUGH));
        assert!(matches!(report.rules[0].status, RuleStatus::Pass));
        assert_eq!(report.findings.len(), 1);
        assert!(
            (report.findings[0].measurement.actual_mm().unwrap() - 0.3 / 2_f64.sqrt()).abs() < 1e-8
        );
    }

    #[test]
    fn a_rout_layer_without_a_span_is_through_board() {
        let copper = copper(1.4);
        let undeclared = check(&board(OVAL, [&copper, "", &copper], ""));
        let declared = check(&board(OVAL, [&copper, "", &copper], THROUGH));
        assert_eq!(undeclared.rules[0].checked, 2);
        assert_eq!(undeclared.rules[0].checked, declared.rules[0].checked);
        assert_eq!(undeclared.findings.len(), declared.findings.len());
    }

    #[test]
    fn missing_stackup_or_span_cannot_be_certified_even_with_adequate_copper() {
        let copper = copper(1.4);
        let rules = fixtures::rules(&fixtures::pdk(RULE));
        for span in [r#"<Span fromLayer="L0"/>"#, THROUGH] {
            let mut imported = fixtures::import(&board(OVAL, [&copper, "", &copper], span));
            if span == THROUGH {
                imported.stackups.clear();
            }
            let design = Design::board(&imported, &rules, Resolution::default());
            let results =
                crate::commands::dfm::checks::run(&rules, std::slice::from_ref(&design)).unwrap();
            assert!(results.findings.is_empty());
            for rule in &results.rules {
                assert!(matches!(rule.status, RuleStatus::Incomplete));
                assert!(
                    rule.skip_reason
                        .as_deref()
                        .unwrap()
                        .contains(if span == THROUGH {
                            "physical stackup"
                        } else {
                            "no resolvable drill span"
                        })
                );
            }
            assert!(results.rules[0].blocks_verdict());
        }
    }
}
