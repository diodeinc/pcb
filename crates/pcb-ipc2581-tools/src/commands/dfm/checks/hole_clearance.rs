use std::borrow::Cow;

use pcb_ir::geom::dfm::{
    Distance, circular_region, region_clearance_sites_with_index, region_clearance_within,
};
use pcb_ir::geom::{BBox, ContourSet, Point, PreparedRegion, tol};

use super::copper_clearance::{TiePermissions, conductor_subject};
use super::{
    Drilled, Evaluation, Measured, MeasuredSite, Ownership, hole_subject, layers,
    linework_clearance, slot_matches, slot_subject, spanned_layers, violates, without_own_lands,
};
use crate::commands::dfm::design::{
    ConductorId, CopperLayer, Design, Hole, HoleClass, Slot, spans,
};
use crate::commands::dfm::par_map;
use crate::commands::dfm::pdk::SlotPlating;
use crate::commands::dfm::report::{Evidence, MeasurementKind};
use crate::commands::dfm::rules::Conditions;

enum Target<'a> {
    Hole(usize, &'a Hole, HoleClass),
    Slot(usize, &'a Slot),
}

pub(super) fn evaluate_holes(
    limit_mm: f64,
    class: HoleClass,
    conditions: &Conditions,
    design: &Design,
) -> anyhow::Result<Evaluation> {
    let items: Vec<_> = design
        .holes
        .iter()
        .enumerate()
        .filter(|(_, h)| h.class.against_neighbours() == class)
        .map(|(i, h)| Target::Hole(i, h, class))
        .collect();
    evaluate_targets(
        &items,
        matches!(class, HoleClass::Via | HoleClass::Pth),
        class != HoleClass::Npth,
        limit_mm,
        conditions,
        design,
    )
}

pub(super) fn evaluate_slots(
    limit_mm: f64,
    plating: SlotPlating,
    conditions: &Conditions,
    design: &Design,
) -> anyhow::Result<Evaluation> {
    let items: Vec<_> = design
        .slots
        .iter()
        .enumerate()
        .filter(|(_, s)| slot_matches(s.plating, plating))
        .map(|(i, s)| Target::Slot(i, s))
        .collect();
    let plated = plating == SlotPlating::Plated;
    evaluate_targets(&items, plated, plated, limit_mm, conditions, design)
}

fn evaluate_targets(
    items: &[Target<'_>],
    plated: bool,
    check_own: bool,
    limit_mm: f64,
    conditions: &Conditions,
    design: &Design,
) -> anyhow::Result<Evaluation> {
    let ties = if plated {
        design
            .copper_layers
            .iter()
            .map(|l| TiePermissions::of(design, l))
            .collect::<anyhow::Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    let margin = limit_mm
        + 2.0 * design.resolution.accuracy.max_error_mm()
        + design.resolution.tolerance_mm.max(tol::EPSILON_MM);
    let per = par_map(items, |target| {
        let (meta, links, drilled, subject, qbox, sb) = match *target {
            Target::Hole(i, h, _) => (
                &h.meta,
                &design.hole_lands[i][..],
                Drilled::Disk {
                    center: h.center,
                    radius_mm: h.diameter_mm / 2.0,
                },
                hole_subject(design, h, "hole"),
                h.bbox.expand(limit_mm),
                None,
            ),
            Target::Slot(i, s) => (
                &s.meta,
                &design.slot_lands[i][..],
                Drilled::Outline(&s.outline),
                slot_subject(design, s, "slot"),
                s.outline.bbox.expand(limit_mm + tol::EPSILON_MM),
                Some(s.outline.prepare_query()),
            ),
        };
        let owner = Ownership::of(design, meta, links, drilled)?;
        let (mut checked, mut measured) = (0, Vec::new());
        for (ci, copper) in spanned_layers(design, &meta.drill_span, conditions) {
            checked += usize::from(meta.branch.is_none());
            let rems = match *target {
                Target::Hole(hi, h, HoleClass::Npth | HoleClass::MouseBite) => {
                    npth_land_remainders(hi, ci, copper, design, h.bbox.expand(margin))?
                }
                _ => Vec::new(),
            };
            let mut nearest = None;
            for idx in copper.conductors_near.query(qbox) {
                let c = &copper.conductors[idx];
                if !spans(meta.branch, c.branch) || (check_own && owner.owns(c.id)) {
                    continue;
                }
                let (img, b) = rems
                    .iter()
                    .find(|(id, ..)| *id == c.id)
                    .map_or((&c.image, c.boundary()), |(_, i, b)| (i, b));
                let Some(d) = (match *target {
                    Target::Hole(_, h, _) => {
                        disk_to_copper_clearance(h.center, h.diameter_mm / 2.0, img, b, limit_mm)
                    }
                    Target::Slot(_, s) => {
                        region_clearance_within(&s.outline, sb.as_ref().unwrap(), img, b, limit_mm)
                    }
                }) else {
                    continue;
                };
                if nearest
                    .as_ref()
                    .is_some_and(|(.., best): &(_, _, _, Distance)| d.mm >= best.mm)
                {
                    continue;
                }
                if !ties
                    .get(ci)
                    .map(|t| owner.tied(t, copper, c.id, d.second))
                    .transpose()?
                    .unwrap_or(false)
                {
                    nearest = Some((c, img, b, d));
                }
            }
            let Some((off, img, b, d)) = nearest else {
                continue;
            };
            let fl = layers([&meta.layer, &copper.layer]);
            let subjects = vec![
                subject.clone(),
                conductor_subject(design, off.id, "offender", &copper.layer.name),
            ];
            let mut sites = Vec::new();
            if violates(&d, limit_mm) {
                let (ev, region, rb): (
                    [Evidence; 2],
                    Cow<'_, ContourSet>,
                    Option<&PreparedRegion>,
                ) = match *target {
                    Target::Hole(_, h, _) => (
                        [
                            Evidence::circle("drilled_hole", h.center, h.diameter_mm),
                            Evidence::circle(
                                "required_copper_keepout",
                                h.center,
                                h.diameter_mm + 2.0 * limit_mm,
                            ),
                        ],
                        Cow::Owned(circular_region(
                            h.center,
                            h.diameter_mm / 2.0,
                            design.resolution,
                        )?),
                        None,
                    ),
                    Target::Slot(_, s) => (
                        [
                            Evidence::region("routed_slot", &s.outline),
                            Evidence::bounds("offending_copper", off.image.bbox),
                        ],
                        Cow::Borrowed(&s.outline),
                        sb.as_ref(),
                    ),
                };
                let owned_b;
                let db = match rb {
                    Some(b) => b,
                    None => {
                        owned_b = region.prepare_query();
                        &owned_b
                    }
                };
                sites = linework_clearance::report_sites(
                    region_clearance_sites_with_index(&region, db, img, b, limit_mm)?,
                    &fl,
                    limit_mm,
                );
                for s in &mut sites {
                    s.subjects = subjects.clone();
                    s.evidence.extend(ev.iter().cloned());
                }
                if let Target::Hole(_, h, _) = *target
                    && !sites.iter().any(|s| violates(&s.distance, limit_mm))
                {
                    let kind = if d.mm == 0.0 {
                        MeasurementKind::Overlap
                    } else {
                        MeasurementKind::Clearance
                    };
                    let mut site = MeasuredSite::new(
                        d,
                        BBox::spanning(d.first, d.second).union(h.bbox.expand(limit_mm)),
                        fl.clone(),
                        ev.to_vec(),
                        kind,
                    );
                    site.subjects = subjects.clone();
                    site.note =
                        Some("The analytic drill clearance is below the configured limit.".into());
                    sites.push(site);
                }
            }
            let bbox = match *target {
                Target::Hole(_, h, _) => h.bbox.expand(limit_mm).union(BBox::from_point(d.second)),
                Target::Slot(_, s) => s.bbox.union(BBox::from_point(d.second)),
            };
            measured.push(Measured {
                distance: d,
                bbox,
                layers: fl,
                subjects,
                sites,
            });
        }
        Ok::<_, anyhow::Error>((checked, measured))
    })
    .into_iter()
    .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(Evaluation {
        checked: per.iter().map(|(c, _)| *c).sum(),
        measured: per.into_iter().flat_map(|(_, m)| m).collect(),
    })
}

fn npth_land_remainders(
    hi: usize,
    ci: usize,
    copper: &CopperLayer,
    design: &Design,
    window: BBox,
) -> anyhow::Result<Vec<(ConductorId, ContourSet, PreparedRegion)>> {
    let lands: Vec<_> = design.npth_lands[hi]
        .iter()
        .filter(|&&(lci, _)| lci as usize == ci)
        .map(|&(_, li)| &copper.lands[li as usize])
        .collect();
    if lands.is_empty() {
        return Ok(Vec::new());
    }
    copper
        .conductors
        .iter()
        .filter_map(|c| {
            without_own_lands(c, lands.iter().copied(), design.resolution, Some(window))
                .transpose()
                .map(|img| {
                    let img = img?;
                    let b = img.prepare_query();
                    Ok((c.id, img, b))
                })
        })
        .collect()
}

fn disk_to_copper_clearance(
    center: Point,
    r: f64,
    copper: &ContourSet,
    boundary: &PreparedRegion,
    limit_mm: f64,
) -> Option<Distance> {
    let eps = copper.tolerance().max(tol::EPSILON_MM);
    if copper.bbox.contains_point(center)
        && (boundary.contains_regular_point(center)
            || boundary
                .nearest_within(center, eps)
                .is_some_and(|d| d.mm <= eps))
    {
        return Some(Distance::with_uncertainty(
            0.0,
            center,
            center,
            copper.uncertainty_mm,
        ));
    }
    let nearest = boundary.canonical_nearest_within(center, r + limit_mm)?;
    if nearest.mm <= r {
        return Some(Distance::with_uncertainty(
            0.0,
            nearest.second,
            nearest.second,
            nearest.uncertainty_mm,
        ));
    }
    let dir = pcb_ir::geom::dfm::unit_dir(nearest.second - center);
    Some(Distance::with_uncertainty(
        nearest.mm - r,
        center + dir * r,
        nearest.second,
        nearest.uncertainty_mm,
    ))
}

#[cfg(test)]
mod tests {
    use pcb_ir::geom::Resolution;

    use crate::commands::dfm::report::RuleStatus;
    use crate::commands::dfm::{checks, design::Design, fixtures};

    fn pdk(hole: &str) -> String {
        fixtures::pdk(&format!(
            r#"[[rules.copper.hole_clearance]]
id = "hole-clearance"
select = {{ hole = "{hole}" }}
limit = {{ minimum = "0.20 mm" }}"#
        ))
    }

    fn copper(layer: usize, net: Option<&str>, x: f64) -> String {
        let net = net
            .map(|net| format!(r#" net="{net}""#))
            .unwrap_or_default();
        format!(
            r#"<LayerFeature layerRef="L{layer}"><Set{net} polarity="POSITIVE"><Features><Contour><Polygon>
              <PolyBegin x="{x}" y="-0.5"/><PolyStepSegment x="{}" y="-0.5"/>
              <PolyStepSegment x="{}" y="0.5"/><PolyStepSegment x="{x}" y="0.5"/>
              <PolyStepSegment x="{x}" y="-0.5"/>
            </Polygon></Contour></Features></Set></LayerFeature>"#,
            x + 1.0,
            x + 1.0,
        )
    }

    fn board(plating: &str, span: Option<(usize, usize)>, copper_features: &[String]) -> String {
        let span = span
            .map(|(from, to)| format!(r#"<Span fromLayer="L{from}" toLayer="L{to}"/>"#))
            .unwrap_or_default();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/>
    <LayerRef name="L0"/><LayerRef name="L1"/><LayerRef name="L2"/><LayerRef name="DRILL"/>
  </Content>
  <Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="L0" layerFunction="CONDUCTOR" side="TOP" polarity="POSITIVE"/>
    <Layer name="L1" layerFunction="CONDUCTOR" side="INTERNAL" polarity="POSITIVE"/>
    <Layer name="L2" layerFunction="CONDUCTOR" side="BOTTOM" polarity="POSITIVE"/>
    <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE">{span}</Layer>
    <Stackup name="Primary" overallThickness="0.105" tolPlus="0" tolMinus="0" whereMeasured="METAL" stackupStatus="PROPOSED">
      <StackupGroup name="Primary_Group" thickness="0.105" tolPlus="0" tolMinus="0">
        <StackupLayer layerOrGroupRef="L0" thickness="0.035" tolPlus="0" tolMinus="0" sequence="0"/>
        <StackupLayer layerOrGroupRef="L1" thickness="0.035" tolPlus="0" tolMinus="0" sequence="1"/>
        <StackupLayer layerOrGroupRef="L2" thickness="0.035" tolPlus="0" tolMinus="0" sequence="2"/>
      </StackupGroup>
    </Stackup>
    <Step name="board" type="BOARD"><Datum x="0" y="0"/>
      {}
      <LayerFeature layerRef="DRILL"><Set net="N1" polarity="POSITIVE">
        <Hole name="H1" diameter="1" platingStatus="{plating}" x="0" y="0"/>
      </Set></LayerFeature>
    </Step>
  </CadData></Ecad>
</IPC-2581>"#,
            copper_features.join("\n")
        )
    }

    fn board_with_unowned_land(other_copper: bool) -> String {
        let other_copper = if other_copper {
            r#"<Features><Contour><Polygon>
              <PolyBegin x="0.55" y="-0.5"/><PolyStepSegment x="1.55" y="-0.5"/>
              <PolyStepSegment x="1.55" y="0.5"/><PolyStepSegment x="0.55" y="0.5"/>
              <PolyStepSegment x="0.55" y="-0.5"/>
            </Polygon></Contour></Features>"#
        } else {
            ""
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/>
    <LayerRef name="L0"/><LayerRef name="DRILL"/>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="land"><Circle diameter="1.4"/></EntryStandard>
    </DictionaryStandard>
  </Content>
  <Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="L0" layerFunction="CONDUCTOR" side="TOP" polarity="POSITIVE"/>
    <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE">
      <Span fromLayer="L0" toLayer="L0"/>
    </Layer>
    <Step name="board" type="BOARD"><Datum x="0" y="0"/>
      <PadStackDef name="land-stack">
        <PadstackPadDef layerRef="L0" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef>
      </PadStackDef>
      <LayerFeature layerRef="L0"><Set polarity="POSITIVE">
        <Pad padstackDefRef="land-stack"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pad>
        {other_copper}
      </Set></LayerFeature>
      <LayerFeature layerRef="DRILL"><Set geometry="land-stack" polarity="POSITIVE">
        <Hole name="H1" diameter="1" platingStatus="PLATED" x="0" y="0"/>
      </Set></LayerFeature>
    </Step>
  </CadData></Ecad>
</IPC-2581>"#
        )
    }

    fn run(xml: &str, hole: &str) -> checks::Results {
        fixtures::run_board(xml, &pdk(hole))
    }

    #[test]
    fn passes_and_fails_edge_to_edge_clearance_with_report_evidence() {
        let passing = run(
            &board("VIA", Some((0, 2)), &[copper(0, Some("N2"), 0.8)]),
            "via",
        );
        assert!(passing.findings.is_empty());
        assert_eq!(passing.rules[0].checked, 3);

        let failing = run(
            &board("VIA", Some((0, 2)), &[copper(0, Some("N2"), 0.65)]),
            "via",
        );
        assert_eq!(failing.findings.len(), 1);
        let finding = &failing.findings[0];
        assert!((finding.measurement.actual_mm().unwrap() - 0.15).abs() < 1e-9);
        assert_eq!(finding.subjects[0].role, "hole");
        assert_eq!(finding.subjects[1].role, "offender");
        assert_eq!(finding.subjects[1].net.as_deref(), Some("N2"));
        assert_eq!(finding.layers[1].name, "L0");
        assert!(!finding.id.is_empty());
        assert!(finding.sites.iter().all(|site| {
            site.evidence
                .iter()
                .any(|evidence| evidence.role == "required_copper_keepout")
        }));
    }

    #[test]
    fn hole_clearance_report_includes_spatial_view_and_native_context() {
        let xml = board("VIA", Some((0, 2)), &[copper(0, Some("N2"), 0.65)]);
        let checked = fixtures::report(&xml, &pdk("via"), crate::LayoutTarget::Board);

        assert_eq!(checked.rules[0].view.kind, "hole_to_copper_clearance");
        assert!(checked.rules[0].view.spatial);
        assert_eq!(
            checked.rules[0].view.features,
            ["copper", "drills", "board_outlines"]
        );
        for (feature, layer) in [("copper", "L0"), ("drills", "DRILL")] {
            let mut passes = checked.scene.as_ref().unwrap().passes.iter();
            assert!(
                passes.any(|pass| pass.feature == feature && pass.layer.as_deref() == Some(layer))
            );
        }
    }

    #[test]
    fn excludes_own_net_for_vias_and_pths_but_not_for_npth_or_unattributed_copper() {
        for (hole, plating, own_net_offends) in [
            ("via", "VIA", false),
            ("pth", "PLATED", false),
            ("npth", "NONPLATED", true),
        ] {
            let own_net = run(
                &board(plating, Some((0, 2)), &[copper(0, Some("N1"), 0.55)]),
                hole,
            );
            assert_eq!(
                own_net.findings.len(),
                usize::from(own_net_offends),
                "{hole} own net"
            );

            let unattributed = run(
                &board(plating, Some((0, 2)), &[copper(0, None, 0.55)]),
                hole,
            );
            assert_eq!(unattributed.findings.len(), 1, "{hole} unattributed");
            assert_eq!(
                unattributed.findings[0].subjects[1].kind,
                "unattributed_copper"
            );
        }
    }

    #[test]
    fn npth_exempts_only_its_own_mounting_land_geometry() {
        // A 1 mm NPTH through a 1.2 mm mounting land of net MH on L0.
        let pad = |x: f64, primitive: &str, pin: bool| {
            let pin = if pin {
                r#"<PinRef componentRef="H1" pin="1"/>"#
            } else {
                ""
            };
            format!(
                r#"<LayerFeature layerRef="L0"><Set net="MH" polarity="POSITIVE"><Pad padstackDefRef="land-stack"><Location x="{x}" y="0"/>{primitive}{pin}</Pad></Set></LayerFeature>"#
            )
        };
        let disk = r#"<StandardPrimitiveRef id="land"/>"#;
        let land = |x: f64, pin: bool| pad(x, disk, pin);
        let run = |features: &[String]| {
            let xml = board("NONPLATED", Some((0, 2)), features)
                .replace(
                    r#"<LayerRef name="DRILL"/>"#,
                    r#"<LayerRef name="DRILL"/><DictionaryStandard units="MILLIMETER"><EntryStandard id="land"><Circle diameter="1.2"/></EntryStandard></DictionaryStandard>
    <DictionaryUser units="MILLIMETER"><EntryUser id="ring"><UserSpecial><Circle diameter="1.4"><LineDesc lineWidth="0.3" lineEnd="ROUND"/><FillDesc fillProperty="HOLLOW"/></Circle></UserSpecial></EntryUser></DictionaryUser>"#,
                )
                .replace(
                    r#"<Datum x="0" y="0"/>"#,
                    r#"<Datum x="0" y="0"/><PadStackDef name="land-stack"><PadstackPadDef layerRef="L0" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef></PadStackDef>"#,
                );
            // Each tier has its own keepout and sites, but prepares the same
            // land remainders. The 0.12/0.15 mm cases below pass the minimum
            // and fail only the preferred tier; the 0.05/0.10 mm cases fail both.
            let tiers = fixtures::run_board(
                &xml,
                &pdk("npth").replace(
                    "minimum = \"0.20 mm\"",
                    "minimum = \"0.11 mm\", preferred = \"0.20 mm\"",
                ),
            );
            assert_eq!(tiers.rules.len(), 2);
            assert!(tiers.rules.iter().all(|rule| rule.checked == 3));
            tiers
                .findings
                .iter()
                .map(|finding| {
                    let limit = match finding.rule_id.as_str() {
                        "hole-clearance" => 0.11,
                        "hole-clearance.preferred" => 0.20,
                        other => panic!("unexpected rule {other}"),
                    };
                    let actual = finding.measurement.actual_mm().unwrap();
                    assert!(actual < limit);
                    assert_eq!(actual < 0.11, finding.rule_id == "hole-clearance");
                    for site in &finding.sites {
                        let keepout = site
                            .evidence
                            .iter()
                            .find(|evidence| evidence.role == "required_copper_keepout")
                            .unwrap();
                        assert_eq!(keepout.shape.diameter, Some(1.0 + 2.0 * limit));
                    }
                    (
                        finding.layers[1].name.clone(),
                        finding.subjects[1].net.clone().unwrap_or_default(),
                        (finding.measurement.actual_mm().unwrap() * 1e6).round() / 1e6,
                    )
                })
                .collect::<Vec<_>>()
        };
        let found = |layer: &str, net: &str, mm: f64| vec![(layer.to_owned(), net.to_owned(), mm)];
        // A same-net 1 × 1 mm square from x = `x`, apart from the land or not.
        let same_net = |x: f64| copper(0, Some("MH"), x);

        assert_eq!(run(&[land(0.0, true)]), []);
        // Bare copper is no land, nor, for a free hole, an off-centre pad.
        assert_eq!(run(&[land(0.0, false)]), found("L0", "MH", 0.0));
        assert_eq!(run(&[land(0.1, true)]), found("L0", "MH", 0.0));
        // A ring whose bounds span the drill but whose copper does not cover
        // it is not a land the hole is drilled through: its flattened inner
        // edge is about 0.05 mm away.
        let ring = r#"<UserPrimitiveRef id="ring"/>"#;
        let [(layer, net, mm)] = run(&[pad(0.0, ring, true)]).try_into().unwrap();
        assert_eq!((layer.as_str(), net.as_str()), ("L0", "MH"));
        assert!((0.04..=0.05).contains(&mm), "{mm}");
        // The land's net is not exempt: separate same-net copper 0.12 mm
        // from the drill, and same-net copper joined to the land but 0.10 mm
        // from the drill beyond it, both still violate.
        assert_eq!(
            run(&[land(0.0, true), same_net(0.62)]),
            found("L0", "MH", 0.12)
        );
        // This component is outside the minimum tier's guarded window but
        // inside the preferred tier. Reusing the smaller remainder would
        // silently lose the preferred finding.
        assert_eq!(
            run(&[land(0.0, true), same_net(0.67)]),
            found("L0", "MH", 0.17)
        );
        let [(layer, net, mm)] = run(&[land(0.0, true), same_net(0.55)]).try_into().unwrap();
        assert_eq!((layer.as_str(), net.as_str()), ("L0", "MH"));
        assert!(
            (0.095..=0.1).contains(&mm),
            "the flattened land's edge: {mm}"
        );
        // Other copper near the hole is measured as before: another net on
        // the land's layer, and the land's own net where it has no land.
        assert_eq!(
            run(&[land(0.0, true), copper(0, Some("N2"), 0.65)]),
            found("L0", "N2", 0.15)
        );
        assert_eq!(
            run(&[land(0.0, true), copper(1, Some("MH"), 0.55)]),
            found("L1", "MH", 0.05)
        );
        // Both layers have a land but different remaining copper. Sharing
        // preparation must not substitute one layer's remainder for another.
        let second_land = land(0.0, true).replace("layerRef=\"L0\"", "layerRef=\"L1\"");
        assert_eq!(
            run(&[
                land(0.0, true),
                second_land,
                same_net(0.62),
                copper(1, Some("MH"), 0.65),
            ]),
            vec![
                ("L0".to_owned(), "MH".to_owned(), 0.12),
                ("L1".to_owned(), "MH".to_owned(), 0.15),
            ]
        );
    }

    #[test]
    fn npth_land_is_known_by_identity_and_geometry_not_by_its_anchor() {
        // A 1 mm NPTH drilled by padstack `hole-stack`, whose instance pin
        // names component H1. Its land is a separate H1 pad anchored
        // `anchor` mm off the hole: a 2 mm square (`outer` mm half-width)
        // centred on the hole, with a square bore of `bore` mm half-width.
        let ring = |anchor: f64, outer: f64, bore: f64, shift: f64| {
            let (lo, hi) = (shift - outer - anchor, shift + outer - anchor);
            let (blo, bhi) = (-bore - anchor, bore - anchor);
            format!(
                r#"<EntryUser id="ring"><UserSpecial><Contour><Polygon>
                <PolyBegin x="{lo}" y="{lo2}"/><PolyStepSegment x="{hi}" y="{lo2}"/>
                <PolyStepSegment x="{hi}" y="{hi2}"/><PolyStepSegment x="{lo}" y="{hi2}"/>
                <PolyStepSegment x="{lo}" y="{lo2}"/></Polygon>
                <Cutout><PolyBegin x="{blo}" y="{bore_lo}"/><PolyStepSegment x="{bhi}" y="{bore_lo}"/>
                <PolyStepSegment x="{bhi}" y="{bore}"/><PolyStepSegment x="{blo}" y="{bore}"/>
                <PolyStepSegment x="{blo}" y="{bore_lo}"/></Cutout>
                </Contour></UserSpecial></EntryUser>"#,
                lo2 = -outer,
                hi2 = outer,
                bore_lo = -bore,
            )
        };
        let xml = |anchor: f64,
                   outer: f64,
                   bore: f64,
                   shift: f64,
                   owner: &str,
                   claims: &[&str],
                   extra: &[String]| {
            let claims = claims
                .iter()
                .map(|component| {
                    format!(
                        r#"<Set polarity="POSITIVE"><Pad padstackDefRef="hole-stack"><Location x="0" y="0"/><StandardPrimitiveRef id="bore"/><PinRef componentRef="{component}" pin="NPTH0"/></Pad></Set>"#
                    )
                })
                .collect::<String>();
            let land = format!(
                r#"<LayerFeature layerRef="SM">{claims}</LayerFeature><LayerFeature layerRef="L0"><Set net="MH" polarity="POSITIVE"><Pad padstackDefRef="ring-stack"><Location x="{anchor}" y="0"/><UserPrimitiveRef id="ring"/><PinRef componentRef="{owner}" pin="1"/></Pad></Set></LayerFeature>"#
            );
            let features = std::iter::once(land)
                .chain(extra.iter().cloned())
                .collect::<Vec<_>>();
            board("NONPLATED", Some((0, 2)), &features)
                .replace(
                    r#"<Layer name="DRILL""#,
                    r#"<Layer name="SM" layerFunction="SOLDERMASK" side="TOP" polarity="POSITIVE"/>
    <Layer name="DRILL""#,
                )
                .replace(
                    r#"<LayerRef name="DRILL"/>"#,
                    &format!(
                        r#"<LayerRef name="SM"/><LayerRef name="DRILL"/><DictionaryStandard units="MILLIMETER"><EntryStandard id="bore"><Circle diameter="1"/></EntryStandard></DictionaryStandard>
    <DictionaryUser units="MILLIMETER">{}</DictionaryUser>"#,
                        ring(anchor, outer, bore, shift)
                    ),
                )
                .replace(
                    r#"<Datum x="0" y="0"/>"#,
                    r#"<Datum x="0" y="0"/><PadStackDef name="hole-stack"><PadstackHoleDef name="H" diameter="1" platingStatus="NONPLATED" plusTol="0" minusTol="0" x="0" y="0"/><PadstackPadDef layerRef="SM" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="bore"/></PadstackPadDef></PadStackDef>
      <PadStackDef name="ring-stack"><PadstackPadDef layerRef="L0" padUse="REGULAR"><Location x="0" y="0"/><UserPrimitiveRef id="ring"/></PadstackPadDef></PadStackDef>"#,
                )
                .replace(
                    r#"<LayerFeature layerRef="DRILL"><Set net="N1" polarity="POSITIVE">"#,
                    r#"<LayerFeature layerRef="DRILL"><Set geometry="hole-stack" polarity="POSITIVE">"#,
                )
        };
        let findings = |xml: &str| {
            run(xml, "npth")
                .findings
                .iter()
                .map(|finding| {
                    (
                        finding.subjects[1].net.clone().unwrap_or_default(),
                        (finding.measurement.actual_mm().unwrap() * 1e3).round() / 1e3,
                    )
                })
                .collect::<Vec<_>>()
        };
        let reported = |net: &str, mm: f64| vec![(net.to_owned(), mm)];

        assert_eq!(findings(&xml(2.4, 1.0, 0.3, 0.0, "H1", &["H1"], &[])), []);
        assert_eq!(
            findings(&xml(2.4, 1.0, 0.3, 0.0, "H2", &["H1"], &[])),
            reported("MH", 0.0)
        );
        assert_eq!(
            findings(&xml(2.4, 1.0, 0.3, 0.0, "H1", &["H1", "H2"], &[])),
            reported("MH", 0.0)
        );
        // A bore circumscribing the drill, as a polygonized circle does.
        assert_eq!(findings(&xml(2.4, 1.0, 0.5, 0.0, "H1", &["H1"], &[])), []);
        assert_eq!(
            findings(&xml(2.4, 1.0, 0.52, 0.0, "H1", &["H1"], &[])),
            reported("MH", 0.02)
        );
        assert_eq!(
            findings(&xml(2.4, 1.0, 0.6, 0.0, "H1", &["H1"], &[])),
            reported("MH", 0.1)
        );
        assert_eq!(
            findings(&xml(2.4, 1.0, 0.3, 0.6, "H1", &["H1"], &[])),
            reported("MH", 0.0)
        );
        // Only the land is exempt: copper beside it is still measured.
        assert_eq!(findings(&xml(2.4, 1.0, 0.3, -0.45, "H1", &["H1"], &[])), []);
        for net in ["MH", "N2"] {
            let beside = copper(0, Some(net), 0.62);
            let found = findings(&xml(2.4, 1.0, 0.3, -0.45, "H1", &["H1"], &[beside]));
            assert_eq!(found, reported(net, 0.12), "{net}");
        }

        // The NPTH annular-ring rule measures the recognized land.
        let ring_pdk = fixtures::pdk(
            r#"[[rules.copper.annular_ring]]
id = "npth-ring"
select = { hole = "npth" }
limit = { minimum = "0.45 mm" }"#,
        );
        let rings = |xml: &str| {
            let results = fixtures::run_board(xml, &ring_pdk);
            let rings = results
                .findings
                .iter()
                .map(|finding| (finding.measurement.actual_mm().unwrap() * 1e3).round() / 1e3)
                .collect::<Vec<_>>();
            (results.rules[0].checked, rings)
        };
        assert_eq!(
            rings(&xml(2.4, 1.0, 0.3, 0.0, "H1", &["H1"], &[])),
            (1, vec![])
        );
        assert_eq!(
            rings(&xml(2.4, 1.0, 0.3, -0.45, "H1", &["H1"], &[])),
            (1, vec![0.05])
        );
        assert_eq!(rings(&xml(2.4, 1.0, 0.3, 0.0, "H2", &["H1"], &[])).0, 0);
        // Copper a clear feature removes from the land is no ring.
        let clear = r#"<LayerFeature layerRef="L0"><Set polarity="NEGATIVE"><Features><Contour><Polygon>
              <PolyBegin x="0.55" y="-2"/><PolyStepSegment x="3" y="-2"/>
              <PolyStepSegment x="3" y="2"/><PolyStepSegment x="0.55" y="2"/>
              <PolyStepSegment x="0.55" y="-2"/>
            </Polygon></Contour></Features></Set></LayerFeature>"#;
        assert_eq!(
            rings(&xml(2.4, 1.0, 0.3, 0.0, "H1", &["H1"], &[clear.to_owned()])),
            (1, vec![0.05])
        );
    }

    #[test]
    fn a_via_inside_a_tied_pad_joins_the_tie_by_its_drill_not_by_proximity() {
        // NT1's 3 × 3 mm pad of net `pad_net`, centred at `pad_x`, is tied
        // to NT1's N2 graphic that overlaps it from x = 0.6. The 1 mm via of
        // net `via_net` at the origin is 0.1 mm from the graphic.
        let xml = |via_net: &str, pad_net: &str, pad_x: f64, tie: bool| {
            let tie = if tie {
                r#"<NetShort><NetRef name="N1"/><NetRef name="N2"/><Location x="1.2" y="0"/><LayerRef name="L0"/></NetShort>"#
            } else {
                ""
            };
            let features = [format!(
                r#"<LayerFeature layerRef="L0">
              <Set net="{pad_net}" polarity="POSITIVE"><Pad padstackDefRef="tie-stack"><Location x="{pad_x}" y="0"/><StandardPrimitiveRef id="tie"/><PinRef componentRef="NT1" pin="1"/></Pad></Set>
              <Set net="N2" geometryUsage="GRAPHIC" componentRef="NT1" polarity="POSITIVE">{tie}<Features><Contour><Polygon>
                <PolyBegin x="0.6" y="-0.5"/><PolyStepSegment x="3" y="-0.5"/>
                <PolyStepSegment x="3" y="0.5"/><PolyStepSegment x="0.6" y="0.5"/>
                <PolyStepSegment x="0.6" y="-0.5"/>
              </Polygon></Contour></Features></Set></LayerFeature>"#
            )];
            board("VIA", Some((0, 2)), &features)
                .replace(
                    r#"<LayerRef name="DRILL"/>"#,
                    r#"<LayerRef name="DRILL"/><DictionaryStandard units="MILLIMETER"><EntryStandard id="tie"><RectCenter width="3" height="3"/></EntryStandard></DictionaryStandard>"#,
                )
                .replace(
                    r#"<Datum x="0" y="0"/>"#,
                    r#"<Datum x="0" y="0"/><PadStackDef name="tie-stack"><PadstackPadDef layerRef="L0" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="tie"/></PadstackPadDef></PadStackDef>"#,
                )
                .replace(r#"<Set net="N1" polarity="POSITIVE">"#, &format!(r#"<Set net="{via_net}" polarity="POSITIVE">"#))
        };
        let offenders = |xml: &str| {
            let mut offenders = run(xml, "via")
                .findings
                .iter()
                .map(|finding| {
                    (
                        finding.subjects[1].net.clone().unwrap_or_default(),
                        (finding.measurement.actual_mm().unwrap() * 1e3).round() / 1e3,
                    )
                })
                .collect::<Vec<_>>();
            offenders.sort_by(|left, right| left.0.cmp(&right.0));
            offenders
        };
        let graphic = [("N2".to_owned(), 0.1)];

        assert_eq!(offenders(&xml("N1", "N1", 0.0, false)), graphic.clone());
        assert_eq!(offenders(&xml("N1", "N1", 0.0, true)), []);
        // Moved so the pad no longer holds the drill.
        assert_eq!(offenders(&xml("N1", "N1", 1.2, true)), graphic.clone());
        // The tie permits the graphic, not the N2 net.
        let untied = xml("N1", "N1", 0.0, true).replace(
            "</Step>",
            &format!("{}</Step>", copper(0, Some("N2"), -1.65)),
        );
        assert_eq!(offenders(&untied), [("N2".to_owned(), 0.15)]);
    }

    #[test]
    fn excludes_only_the_resolved_unowned_land_not_other_copper_in_its_set() {
        let own_land = run(&board_with_unowned_land(false), "pth");
        assert!(own_land.findings.is_empty());

        let with_other_copper = run(&board_with_unowned_land(true), "pth");
        assert_eq!(with_other_copper.findings.len(), 1);
        assert_eq!(
            with_other_copper.findings[0].subjects[1].kind,
            "unattributed_copper"
        );
        assert_eq!(
            with_other_copper.findings[0].subjects[1]
                .source
                .as_ref()
                .unwrap()
                .feature_index,
            Some(1)
        );
    }

    #[test]
    fn a_drill_that_names_no_net_does_not_own_stacked_lands_of_two() {
        let source = board_with_unowned_land(false);
        let land = r#"<Set polarity="POSITIVE">
        <Pad padstackDefRef="land-stack"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pad>
        
      </Set>"#;
        assert!(source.contains(land));
        let stacked = |nets: [&str; 2]| {
            let on = |net| land.replace("<Set", &format!(r#"<Set net="{net}""#));
            source.replace(land, &nets.map(on).concat())
        };
        let offenders = |xml: &str| {
            let results = run(xml, "pth");
            assert_eq!(results.rules[0].checked, 1);
            let findings = results.findings.iter();
            findings
                .map(|finding| finding.subjects[1].net.clone().unwrap())
                .collect::<Vec<_>>()
        };
        assert!(offenders(&stacked(["N1", "N1"])).is_empty());
        assert_eq!(offenders(&stacked(["N1", "N2"])).len(), 1);
        // The drill's own net decides which of the two lands is foreign.
        let named = stacked(["N1", "N2"]).replace(
            r#"<Set geometry="land-stack""#,
            r#"<Set geometry="land-stack" net="N1""#,
        );
        assert_eq!(offenders(&named), ["N2"]);
    }

    #[test]
    fn a_drill_through_a_foreign_land_is_not_exempted_by_overlapping_it() {
        // The hole is N1 with its own padstack; the only land it overlaps is
        // N2 copper of another padstack. Overlap links them, identity does not.
        let replace = |xml: String, from: &str, to: &str| {
            assert!(xml.contains(from), "fixture no longer contains {from}");
            xml.replace(from, to)
        };
        let xml = replace(
            board_with_unowned_land(false),
            r#"<PadStackDef name="land-stack">"#,
            r#"<PadStackDef name="other-stack">
        <PadstackPadDef layerRef="L0" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef>
      </PadStackDef>
      <PadStackDef name="land-stack">"#,
        );
        let xml = replace(
            xml,
            r#"<LayerFeature layerRef="L0"><Set polarity="POSITIVE">
        <Pad padstackDefRef="land-stack">"#,
            r#"<LayerFeature layerRef="L0"><Set net="N2" polarity="POSITIVE">
        <Pad padstackDefRef="other-stack">"#,
        );
        // With or without a stated padstack on the drill, which is what
        // decides whether import links the two by overlap alone.
        for drill in [
            r#"<Set geometry="land-stack" net="N1" polarity="POSITIVE">"#,
            r#"<Set net="N1" polarity="POSITIVE">"#,
        ] {
            let xml = replace(
                xml.clone(),
                r#"<Set geometry="land-stack" polarity="POSITIVE">"#,
                drill,
            );
            let results = run(&xml, "pth");
            assert_eq!(
                results.findings.len(),
                1,
                "{drill}: {:?}",
                results.rules[0].skip_reason
            );
            assert_eq!(results.findings[0].measurement.actual_mm(), Some(0.0));
            assert_eq!(results.findings[0].subjects[1].net.as_deref(), Some("N2"));
        }
    }

    #[test]
    fn checks_unattributed_copper_when_layer_features_reuse_land_source_indices() {
        // Both the owned land and the unrelated contour are set 0, feature 0,
        // but they belong to separate LayerFeatures on the same copper layer.
        let xml = board_with_unowned_land(false).replace(
            r#"<LayerFeature layerRef="DRILL">"#,
            &format!(
                "{}\n<LayerFeature layerRef=\"DRILL\">",
                copper(0, None, 0.55)
            ),
        );
        let results = run(&xml, "pth");
        assert_eq!(results.findings.len(), 1);
        let finding = &results.findings[0];
        assert!((finding.measurement.actual_mm().unwrap() - 0.05).abs() < 1e-9);
        let offender = &finding.subjects[1];
        assert_eq!(offender.kind, "unattributed_copper");
        let source = offender.source.as_ref().unwrap();
        assert_eq!(source.set_index, Some(0));
        assert_eq!(source.feature_index, Some(0));
    }

    #[test]
    fn a_layer_or_stackup_no_case_matches_is_reported_not_left_unchecked() {
        let cased = |cases: &str| {
            pdk("via").replace(
                "limit = { minimum = \"0.20 mm\" }",
                &format!("cases = [{cases}]"),
            )
        };
        let outer = r#"{ id = "outer", when = { copper = { position = "outer" } }, limit = { minimum = "0.20 mm" } }"#;
        let inner = r#"{ id = "inner", when = { copper = { position = "inner" } }, limit = { preferred = "0.20 mm" } }"#;
        let through = board("VIA", Some((0, 2)), &[copper(0, Some("N2"), 0.8)]);

        // The through via meets the inner layer, which no case limits.
        let partial = fixtures::run_board(&through, &cased(outer));
        assert_eq!(partial.rules.len(), 2);
        assert!(matches!(partial.rules[0].status, RuleStatus::Pass));
        assert_eq!(
            partial.rules[0].checked, 2,
            "both outer layers are measured"
        );
        let coverage = &partial.rules[1];
        assert_eq!(coverage.id, "hole-clearance");
        assert!(
            coverage.blocks_verdict(),
            "the outer case is a required tier"
        );
        assert_eq!(
            coverage.skip_reason.as_deref(),
            Some("no case applies to copper layer(s) 'L1' (inner, 1.01 oz)")
        );

        let complete = fixtures::run_board(&through, &cased(&format!("{outer}, {inner}")));
        assert_eq!(
            complete
                .rules
                .iter()
                .map(|rule| rule.id.as_str())
                .collect::<Vec<_>>(),
            ["hole-clearance.outer", "hole-clearance.inner.preferred"]
        );

        // Without a via there is nothing the uncovered layer leaves unchecked.
        let no_vias = fixtures::run_board(&board("PLATED", Some((0, 2)), &[]), &cased(outer));
        assert_eq!(no_vias.rules.len(), 1);
        assert!(matches!(no_vias.rules[0].status, RuleStatus::NotApplicable));

        let two_layer = r#"{ id = "two", when = { copper_layers = { exact = 2 } }, limit = { minimum = "0.20 mm" } }"#;
        let count = fixtures::run_board(&through, &cased(two_layer));
        assert!(matches!(count.rules[0].status, RuleStatus::NotApplicable));
        assert_eq!(
            count.rules[1].skip_reason.as_deref(),
            Some("no case applies to a design with 3 copper layer(s)")
        );
    }

    #[test]
    fn a_drill_layer_without_a_span_is_through_board() {
        // Offending copper on the bottom layer: only a through drill meets it.
        let copper = [copper(2, Some("N2"), 0.55)];
        let undeclared = run(&board("VIA", None, &copper), "via");
        let declared = run(&board("VIA", Some((0, 2)), &copper), "via");
        assert_eq!(undeclared.rules[0].checked, 3);
        assert_eq!(undeclared.findings.len(), 1);
        assert_eq!(undeclared.findings[0].layers[1].name, "L2");
        assert_eq!(
            undeclared.findings[0].measurement.actual_mm(),
            declared.findings[0].measurement.actual_mm()
        );
    }

    #[test]
    fn rejects_a_hole_without_a_resolvable_drill_span() {
        let xml = board("VIA", Some((0, 1)), &[copper(0, Some("N2"), 0.8)]).replace(
            r#"<Span fromLayer="L0" toLayer="L1"/>"#,
            r#"<Span fromLayer="L0"/>"#,
        );
        let results = run(&xml, "via");
        let rule = &results.rules[0];
        assert!(rule.blocks_verdict(), "an unknown span must fail closed");
        assert!(
            rule.skip_reason
                .as_deref()
                .unwrap()
                .contains("no resolvable drill span")
        );
    }

    #[test]
    fn physical_drill_span_is_independent_of_copper_declaration_order() {
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            for (offender, expected_findings) in [(1, 1), (2, 0)] {
                let xml = board("VIA", Some((0, 1)), &[copper(offender, Some("N2"), 0.55)]);
                let declarations = xml
                    .lines()
                    .filter(|line| line.contains("<Layer name=\"L"))
                    .collect::<Vec<_>>();
                let xml = xml.replace(
                    &declarations.join("\n"),
                    &order.map(|i| declarations[i]).join("\n"),
                );
                let (imported, rules) = (fixtures::import(&xml), fixtures::rules(&pdk("via")));
                let design = Design::board(&imported, &rules, Resolution::default());
                let mut included = design
                    .copper_layers
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| design.holes[0].drill_span.contains_copper(*index))
                    .map(|(_, layer)| layer.layer.name.as_str())
                    .collect::<Vec<_>>();
                included.sort_unstable();
                assert_eq!(included, ["L0", "L1"], "declarations {order:?}");
                let results = run(&xml, "via");
                assert_eq!(results.rules[0].checked, 2);
                assert_eq!(
                    results.findings.len(),
                    expected_findings,
                    "declarations {order:?}, copper L{offender}"
                );
            }
        }
    }

    #[test]
    fn does_not_require_a_span_for_a_nonapplicable_named_case() {
        let xml = board("VIA", None, &[copper(0, Some("N2"), 0.55)]);
        let source = pdk("via").replace(
            "limit = { minimum = \"0.20 mm\" }",
            "cases = [{ id = \"two-layer\", when = { copper_layers = { exact = 2 } }, limit = { minimum = \"0.20 mm\" } }]",
        );
        let results = fixtures::run_board(&xml, &source);

        assert!(matches!(results.rules[0].status, RuleStatus::NotApplicable));
        assert_eq!(
            results.rules[0].skip_reason.as_deref(),
            Some("rule conditions do not apply to this stackup")
        );
    }
}

#[cfg(test)]
mod slot_tests {
    use crate::LayoutTarget;
    use crate::commands::dfm::fixtures;
    use crate::commands::dfm::{self, report};

    fn pdk(plating: &str) -> String {
        // The fixtures' slots stop short of the full stack, on purpose.
        fixtures::pdk(&format!(
            r#"[profiles.test.support]
drill_spans = ["blind", "buried"]
[[rules.copper.slot_clearance]]
id = "slot-clearance"
select = {{ plating = "{plating}" }}
limit = {{ minimum = "0.20 mm" }}"#
        ))
    }

    // Declaration order deliberately differs from physical copper order.
    fn board(plating: &str, slot_set: &str, copper: &str) -> String {
        format!(
            r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
<Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/>
<LayerRef name="L0"/><LayerRef name="L1"/><LayerRef name="L2"/><LayerRef name="ROUT"/>
<DictionaryStandard units="MILLIMETER"><EntryStandard id="land"><Oval width="2.4" height="1"/></EntryStandard></DictionaryStandard>
</Content><Ecad><CadHeader units="MILLIMETER"/><CadData>
<Layer name="L0" layerFunction="CONDUCTOR" side="TOP" polarity="POSITIVE"/>
<Layer name="L2" layerFunction="CONDUCTOR" side="BOTTOM" polarity="POSITIVE"/>
<Layer name="L1" layerFunction="CONDUCTOR" side="INTERNAL" polarity="POSITIVE"/>
<Layer name="ROUT" layerFunction="ROUT" side="ALL" polarity="POSITIVE"><Span fromLayer="L0" toLayer="L1"/></Layer>
<Stackup name="primary" overallThickness="1.6" tolPlus="0" tolMinus="0" whereMeasured="METAL" stackupStatus="PROPOSED">
<StackupGroup name="group" thickness="1.6" tolPlus="0" tolMinus="0">
<StackupLayer layerOrGroupRef="L0" thickness="0.035" tolPlus="0" tolMinus="0" sequence="0"/>
<StackupLayer layerOrGroupRef="L1" thickness="0.035" tolPlus="0" tolMinus="0" sequence="1"/>
<StackupLayer layerOrGroupRef="L2" thickness="0.035" tolPlus="0" tolMinus="0" sequence="2"/>
</StackupGroup></Stackup>
<Step name="board" type="BOARD"><Datum x="0" y="0"/><Profile><Polygon><PolyBegin x="-50" y="-50"/><PolyStepSegment x="50" y="-50"/><PolyStepSegment x="50" y="50"/><PolyStepSegment x="-50" y="50"/><PolyStepSegment x="-50" y="-50"/></Polygon></Profile>
<PadStackDef name="land-stack"><PadstackPadDef layerRef="L0" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef></PadStackDef>
{copper}
<LayerFeature layerRef="ROUT"><Set {slot_set}>
<SlotCavity name="S1" platingStatus="{plating}"><Location x="0" y="0"/><Oval width="2" height="0.6"/></SlotCavity>
</Set></LayerFeature></Step></CadData></Ecad></IPC-2581>"#
        )
    }

    fn check(xml: &str, pdk: &str) -> report::DfmReport {
        fixtures::report(xml, pdk, LayoutTarget::Board)
    }

    fn copper(net: &str) -> String {
        format!(
            r#"<LayerFeature layerRef="L0"><Set {net}><Features><Contour><Polygon>
<PolyBegin x="1.1" y="-0.5"/><PolyStepSegment x="2" y="-0.5"/>
<PolyStepSegment x="2" y="0.5"/><PolyStepSegment x="1.1" y="0.5"/><PolyStepSegment x="1.1" y="-0.5"/>
</Polygon></Contour></Features></Set></LayerFeature>"#
        )
    }

    #[test]
    fn width_report_states_the_physical_span_with_shuffled_layers() {
        let source = pdk("plated")
            .replace("rules.copper.slot_clearance", "rules.drilling.slot_width")
            .replace("0.20 mm", "0.80 mm");
        let result = check(&board("PLATED", "", ""), &source);
        let finding = &result.findings[0];
        assert!((finding.measurement.actual_mm().unwrap() - 0.6).abs() < 1e-8);
        let span = finding.subjects[0].drill_span.as_ref().unwrap();
        assert_eq!((span.first_copper_index, span.last_copper_index), (0, 1));
    }

    #[test]
    fn standard_slot_copper_checks_require_npth_minimum_and_warn_above_it() {
        let standard = dfm::builtin_pdks()
            .iter()
            .find(|pdk| pdk.name == "standard")
            .unwrap();
        for (plating, gap) in [("PLATED", 0.1), ("NONPLATED", 0.1), ("NONPLATED", 0.3)] {
            let copper = copper("net=\"N2\"").replace("1.1", &(1.0 + gap).to_string());
            let xml = board(plating, "net=\"N1\"", &copper)
                .replace(r#"toLayer="L1""#, r#"toLayer="L2""#)
                .replace("height=\"0.6\"", "height=\"1\"")
                .replace(
                    "<Datum x=\"0\" y=\"0\"/>",
                    r#"<Datum x="0" y="0"/><Profile><Polygon>
<PolyBegin x="-10" y="-10"/><PolyStepSegment x="10" y="-10"/>
<PolyStepSegment x="10" y="10"/><PolyStepSegment x="-10" y="10"/>
<PolyStepSegment x="-10" y="-10"/></Polygon></Profile>"#,
                );
            let result = check(&xml, standard.source);
            let fails = plating == "NONPLATED" && gap < 0.2;
            assert_eq!(matches!(result.verdict, report::Verdict::Fail), fails);
            assert_eq!(result.summary.errors, usize::from(fails));
            let finding = result
                .findings
                .iter()
                .find(|finding| finding.rule_id.contains("slot_clearance"))
                .unwrap();
            assert_eq!(
                finding.severity,
                if fails {
                    report::Severity::Error
                } else {
                    report::Severity::Warning
                }
            );
            assert!((finding.measurement.actual_mm().unwrap() - gap).abs() < 1e-8);
            assert_eq!(finding.subjects[0].kind, "routed_slot");

            let enclosure = result
                .findings
                .iter()
                .find(|finding| finding.rule_id.contains("plated_slot_enclosure"));
            if plating == "PLATED" {
                let enclosure = enclosure.unwrap();
                assert_eq!(enclosure.severity, report::Severity::Warning);
                assert_eq!(enclosure.measurement.actual_mm(), Some(0.0));
            } else {
                assert!(enclosure.is_none(), "nonplated slots need no copper land");
            }

            let missing = xml.replace(
                "<Span fromLayer=\"L0\" toLayer=\"L2\"/>",
                "<Span fromLayer=\"L0\"/>",
            );
            let unresolved = check(&missing, standard.source);
            let slot_rule = unresolved
                .rules
                .iter()
                .find(|rule| {
                    rule.id
                        .contains(&format!(".{}_slot_clearance", plating.to_lowercase()))
                })
                .unwrap();
            assert!(matches!(slot_rule.status, report::RuleStatus::Incomplete));
            assert!(
                slot_rule
                    .skip_reason
                    .as_deref()
                    .unwrap()
                    .contains("no resolvable drill span")
            );
        }
    }

    #[test]
    fn plated_ownership_and_nonplated_clearance_use_the_slot_ends_not_its_width() {
        for (plating, selector, net, fails) in [
            ("PLATED", "plated", "net=\"N1\"", false),
            ("PLATED", "plated", "net=\"N2\"", true),
            ("PLATED", "plated", "", true),
            ("NONPLATED", "nonplated", "net=\"N1\"", true),
        ] {
            let result = check(&board(plating, "net=\"N1\"", &copper(net)), &pdk(selector));
            assert_eq!(result.rules[0].checked, 2);
            assert_eq!(result.findings.len(), usize::from(fails), "{result:#?}");
            if fails {
                let finding = &result.findings[0];
                assert!((finding.measurement.actual_mm().unwrap() - 0.1).abs() < 1e-8);
                assert_eq!(
                    finding.subjects[0]
                        .drill_span
                        .as_ref()
                        .unwrap()
                        .last_copper_index,
                    1
                );
                assert!(!finding.sites.is_empty());
                assert!(
                    result
                        .scene
                        .as_ref()
                        .unwrap()
                        .passes
                        .iter()
                        .any(|pass| pass.feature == "drills"
                            && pass.layer.as_deref() == Some("ROUT"))
                );
            }
        }
    }

    #[test]
    fn only_the_proven_physical_land_is_exempt_not_other_netless_copper() {
        let land = r#"<LayerFeature layerRef="L0"><Set><Pad padstackDefRef="land-stack"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pad></Set></LayerFeature>"#;
        let own = check(
            &board("PLATED", "geometry=\"land-stack\"", land),
            &pdk("plated"),
        );
        assert!(own.findings.is_empty());
        // Unnamed, the land that wholly holds the slot is still its own; moved
        // 0.5 mm, the 2.4 mm land no longer holds the 2 mm slot.
        let held = check(&board("PLATED", "", land), &pdk("plated"));
        assert!(held.findings.is_empty());
        let moved = land.replace(r#"<Location x="0" y="0"/>"#, r#"<Location x="0.5" y="0"/>"#);
        for (identity, copper_land) in [
            ("", moved),
            (
                "geometry=\"land-stack\" net=\"N1\"",
                land.replace("<Set>", "<Set net=\"N2\">"),
            ),
        ] {
            let unproven = check(&board("PLATED", identity, &copper_land), &pdk("plated"));
            assert_eq!(
                unproven.findings.len(),
                1,
                "overlap or conflicting net is not ownership"
            );
        }
        // Two lands of one pad own an unnamed slot only when together they
        // hold it, 0.6 mm either side but not 1.5 mm, and are not two nets.
        let pin = land.replace("</Pad>", r#"<PinRef componentRef="J1" pin="1"/></Pad>"#);
        for (offset, nets, findings) in [
            ("0.6", ["", ""], 0),
            ("1.5", ["", ""], 1),
            ("0.6", [" net=\"N1\"", " net=\"N2\""], 1),
        ] {
            let at = |x: &str, net: &str| {
                pin.replace("<Set>", &format!("<Set{net}>")).replace(
                    r#"<Location x="0""#,
                    &format!(r#"<Location x="{x}{offset}""#),
                )
            };
            let joined = format!(
                r#"<Package name="P" type="OTHER"/><Component refDes="J1" packageRef="P" part="P" layerRef="L0" mountType="SMT"><Location x="0" y="0"/></Component>{}{}"#,
                at("-", nets[0]),
                at("", nets[1])
            );
            let report = check(&board("PLATED", "", &joined), &pdk("plated"));
            assert!(report.rules[0].skip_reason.is_none(), "{report:#?}");
            assert_eq!(report.findings.len(), findings, "{offset} {nets:?}");
        }
        let foreign = check(
            &board(
                "PLATED",
                "geometry=\"land-stack\"",
                &format!("{land}{}", copper("")),
            ),
            &pdk("plated"),
        );
        assert_eq!(foreign.findings.len(), 1);
        assert_eq!(foreign.findings[0].subjects[1].kind, "unattributed_copper");
        let nonplated = check(
            &board("NONPLATED", "geometry=\"land-stack\"", land),
            &pdk("nonplated"),
        );
        assert_eq!(nonplated.findings[0].measurement.actual_mm(), Some(0.0));
    }

    #[test]
    fn a_mirrored_repeat_is_measured_once_and_a_missing_span_fails_closed() {
        let source = pdk("plated");
        let outside = board(
            "PLATED",
            "net=\"N1\"",
            &copper("net=\"N2\"").replace("layerRef=\"L0\"", "layerRef=\"L2\""),
        );
        assert!(check(&outside, &source).findings.is_empty());
        let inside = outside.replace("layerRef=\"L2\"", "layerRef=\"L1\"");
        let panel = inside.replace("<StepRef name=\"board\"/>", "<StepRef name=\"panel\"/>")
            .replace("</CadData>", r#"<Step name="panel" type="PALLET"><Profile><Polygon><PolyBegin x="-50" y="-50"/><PolyStepSegment x="100" y="-50"/><PolyStepSegment x="100" y="100"/><PolyStepSegment x="-50" y="100"/><PolyStepSegment x="-50" y="-50"/></Polygon></Profile><StepRepeat stepRef="board" x="10" y="20" nx="2" ny="1" dx="20" dy="0" mirror="true"/></Step></CadData>"#);
        let repeated = fixtures::report(&panel, &source, LayoutTarget::BoardArray);
        assert_eq!(repeated.rules[0].checked, 4);
        let [finding] = repeated.findings.as_slice() else {
            panic!("the board is measured once: {:?}", repeated.findings);
        };
        assert!((finding.measurement.actual_mm().unwrap() - 0.1).abs() < 1e-8);
        let placements = &repeated.frames[finding.frame as usize].placements;
        assert_eq!(placements.len(), 2);
        assert!(
            placements.iter().all(|placement| {
                let [a, b, c, d, ..] = placement.transform;
                a * d - b * c < 0.0
            }),
            "it occurs at both mirrored placements"
        );
        let missing = inside.replace(
            "<Span fromLayer=\"L0\" toLayer=\"L1\"/>",
            "<Span fromLayer=\"L0\"/>",
        );
        let unresolved = check(&missing, &source);
        assert!(matches!(unresolved.verdict, report::Verdict::Fail));
        assert!(unresolved.findings.is_empty());
        assert!(
            unresolved.rules[0]
                .skip_reason
                .as_deref()
                .unwrap()
                .contains("no resolvable drill span")
        );
        let inactive = source.replace("limit = { minimum = \"0.20 mm\" }", "cases = [{ id = \"two\", when = { copper_layers = { exact = 2 } }, limit = { minimum = \"0.20 mm\" } }]");
        assert!(matches!(
            check(&missing, &inactive).rules[0].status,
            report::RuleStatus::NotApplicable
        ));
    }

    /// KiCad 10.0.8's export of a USB Micro-B footprint, which names no
    /// padstack on a slot's `Set`. Each outer shield slot is drilled through
    /// two F.Cu lands of pin SH: its own oval pad and the SMD pad over it.
    #[test]
    fn a_slot_through_several_lands_is_measured_only_when_they_are_one_pad() {
        // Git may check the fixture out with CRLF on Windows.
        let one_pad = &include_str!("../fixtures/usb_micro_b.xml").replace("\r\n", "\n");
        // The SMD lands renumbered as pin 5: each slot now joins two pads.
        let smd = "<StandardPrimitiveRef id=\"ROUNDRECT_5\"/>\n              <PinRef componentRef=\"J18\" pin=\"";
        let two_pads = one_pad.replace(&format!("{smd}SH"), &format!("{smd}5"));
        assert_ne!(*one_pad, two_pads);
        fn blocked(report: &report::DfmReport) -> Vec<&str> {
            let rules = report.rules.iter();
            rules
                .filter(|rule| matches!(rule.status, report::RuleStatus::Incomplete))
                .filter_map(|rule| rule.skip_reason.as_deref())
                .collect()
        }
        for pdk in dfm::builtin_pdks() {
            let report = check(one_pad, pdk.source);
            assert!(
                matches!(report.verdict, report::Verdict::Pass),
                "{}",
                pdk.name
            );
            assert_eq!(blocked(&report), [""; 0], "{}", pdk.name);
            let report = check(&two_pads, pdk.source);
            assert!(
                blocked(&report)
                    .iter()
                    .any(|reason| reason.contains("ambiguous physical-land")),
                "{}",
                pdk.name
            );
        }
    }
}
