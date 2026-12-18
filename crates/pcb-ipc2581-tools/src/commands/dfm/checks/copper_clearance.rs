use std::collections::HashSet;
use std::sync::OnceLock;

use pcb_ir::dialects::ipc::FeatureKind;
use pcb_ir::geom::BBox;
use pcb_ir::geom::dfm::{region_clearance_sites_with_index, region_clearance_within};

use super::{Evaluation, Measured, linework_clearance, violates};
use crate::commands::dfm::design::{
    ConductorId, ConductorKind, CopperLayer, Design, NET_SHORT_LOCATION_TOLERANCE_MM,
    component_copper, spans,
};
use crate::commands::dfm::par_into_map;
use crate::commands::dfm::report::{SourceLocator, Subject};
use crate::commands::dfm::rules::{Conditions, CopperUse};

struct Piece {
    conductor_index: usize,
    region: pcb_ir::geom::ContourSet,
    whole: bool,
}

pub(super) fn evaluate(
    limit_mm: f64,
    copper: CopperUse,
    conditions: &Conditions,
    design: &Design,
) -> anyhow::Result<Evaluation> {
    let measure = |layer: &CopperLayer| {
        let cs = &layer.conductors;
        if copper == CopperUse::Text && cs.iter().filter(|c| c.id.is_text()).count() < 2 {
            return Ok(Vec::new());
        }
        let ties = TiePermissions::of(design, layer)?;
        let permitted = |a: ConductorId, b: ConductorId| {
            (a.is_text() && b.is_text()) != (copper == CopperUse::Text)
                || a.electrical() == b.electrical()
                || ties.graphic_meets(a, b)
                || ties.graphic_meets(b, a)
                || ties.pad_pairs.contains(&(a, b))
                || ties.pad_pairs.contains(&(b, a))
        };
        let mut by_x: Vec<_> = (0..cs.len()).collect();
        by_x.sort_by(|&a, &b| cs[a].image.bbox.min.x.total_cmp(&cs[b].image.bbox.min.x));
        let mut near = vec![false; cs.len()];
        for (pos, &li) in by_x.iter().enumerate() {
            let l = &cs[li];
            for &ri in by_x[pos + 1..]
                .iter()
                .take_while(|&&ri| cs[ri].image.bbox.min.x - l.image.bbox.max.x < limit_mm)
            {
                let r = &cs[ri];
                if !permitted(l.id, r.id)
                    && spans(l.branch, r.branch)
                    && l.image.bbox.distance_to(r.image.bbox) < limit_mm
                {
                    near[li] = true;
                    near[ri] = true;
                }
            }
        }
        let mut pieces: Vec<_> = par_into_map(
            cs.iter()
                .zip(near)
                .enumerate()
                .filter_map(|(ci, (c, n))| n.then_some((ci, c)))
                .collect(),
            |(ci, c)| {
                let comps = c.image.connected_components();
                let whole = comps.len() == 1;
                comps
                    .into_iter()
                    .map(move |region| Piece {
                        conductor_index: ci,
                        region,
                        whole,
                    })
                    .collect::<Vec<_>>()
            },
        )
        .into_iter()
        .flatten()
        .collect();
        pieces.sort_by(|a, b| {
            a.region
                .bbox
                .min
                .x
                .total_cmp(&b.region.bbox.min.x)
                .then_with(|| a.region.bbox.min.y.total_cmp(&b.region.bbox.min.y))
        });
        let lazy_bounds: Vec<OnceLock<pcb_ir::geom::PreparedRegion>> =
            (0..pieces.len()).map(|_| OnceLock::new()).collect();
        let boundary_of = |i: usize| -> &pcb_ir::geom::PreparedRegion {
            let p = &pieces[i];
            if p.whole {
                cs[p.conductor_index].boundary()
            } else {
                lazy_bounds[i].get_or_init(|| p.region.prepare_query())
            }
        };
        let pairs: Vec<_> = pieces
            .iter()
            .enumerate()
            .flat_map(|(li, l)| {
                pieces[li + 1..]
                    .iter()
                    .enumerate()
                    .take_while(move |(_, r)| r.region.bbox.min.x - l.region.bbox.max.x < limit_mm)
                    .filter(move |(_, r)| {
                        let (lc, rc) = (&cs[l.conductor_index], &cs[r.conductor_index]);
                        !permitted(lc.id, rc.id)
                            && spans(lc.branch, rc.branch)
                            && l.region.bbox.distance_to(r.region.bbox) < limit_mm
                    })
                    .map(move |(off, _)| (li, li + 1 + off))
            })
            .collect();
        par_into_map(pairs, |(li, ri)| {
            let (l, r) = (&pieces[li], &pieces[ri]);
            let (lb, rb) = (boundary_of(li), boundary_of(ri));
            let Some(distance) = region_clearance_within(&l.region, lb, &r.region, rb, limit_mm)
            else {
                return Ok(None);
            };
            let (lid, rid) = (cs[l.conductor_index].id, cs[r.conductor_index].id);
            let enters = |t, inc: ConductorId, pt| {
                ties.enters_pad(layer, t, |e| e.electrical() == inc.electrical(), pt)
            };
            if enters(lid, rid, distance.first) || enters(rid, lid, distance.second) {
                return Ok(None);
            }
            Ok::<_, anyhow::Error>(Some(Measured {
                distance,
                bbox: BBox::spanning(distance.first, distance.second),
                layers: vec![layer.layer.clone()],
                subjects: vec![
                    conductor_subject(design, lid, "first_conductor", &layer.layer.name),
                    conductor_subject(design, rid, "second_conductor", &layer.layer.name),
                ],
                sites: if violates(&distance, limit_mm) {
                    let sites =
                        region_clearance_sites_with_index(&l.region, lb, &r.region, rb, limit_mm)?;
                    linework_clearance::report_sites(
                        sites,
                        std::slice::from_ref(&layer.layer),
                        limit_mm,
                    )
                } else {
                    Vec::new()
                },
            }))
        })
        .into_iter()
        .collect::<anyhow::Result<Vec<_>>>()
    };
    let active: Vec<_> = design
        .copper_layers
        .iter()
        .filter(|l| conditions.applies_to_layer(l))
        .collect();
    let checked = active.iter().map(|l| l.piece_pairs).sum();
    let measured = par_into_map(active, measure)
        .into_iter()
        .collect::<anyhow::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    Ok(Evaluation { checked, measured })
}

pub(super) struct TiePermissions {
    graphics: HashSet<(ConductorId, ConductorId)>,
    pad_pairs: HashSet<(ConductorId, ConductorId)>,
}

impl TiePermissions {
    pub(super) fn of(design: &Design, layer: &CopperLayer) -> anyhow::Result<Self> {
        let (mut graphics, mut pad_pairs) = (HashSet::new(), HashSet::new());
        for short in &layer.net_shorts {
            let objects = short.nets.map(|net| {
                layer
                    .conductors
                    .iter()
                    .filter_map(|c| {
                        let ConductorKind::Net(_, Some(obj)) = c.id.kind else {
                            return None;
                        };
                        if c.id.electrical() != net
                            || c.image.prepare_query().signed_distance(short.location)?.mm
                                > c.image.uncertainty_mm + NET_SHORT_LOCATION_TOLERANCE_MM
                        {
                            return None;
                        }
                        let feat = design.imported.feature_definition(obj.feature)?;
                        Some((
                            c.id,
                            component_copper(&design.imported.geometry, feat)?,
                            feat.kind,
                        ))
                    })
                    .collect::<Vec<_>>()
            });
            let mut matched = false;
            for &(a, ca, ka) in &objects[0] {
                for &(b, cb, kb) in &objects[1] {
                    if ca != cb {
                        continue;
                    }
                    match (ka == FeatureKind::Padstack, kb == FeatureKind::Padstack) {
                        (false, true) => {
                            graphics.insert((a, b));
                        }
                        (true, false) => {
                            graphics.insert((b, a));
                        }
                        (true, true) => {
                            pad_pairs.insert((a, b));
                        }
                        (false, false) => continue,
                    }
                    matched = true;
                }
            }
            anyhow::ensure!(
                matched,
                "{} has no matching component graphic/pad or pad/pad contact",
                short.description
            );
        }
        Ok(Self {
            graphics,
            pad_pairs,
        })
    }

    pub(super) fn graphic_meets(&self, graphic: ConductorId, net: ConductorId) -> bool {
        self.graphic_pads(graphic)
            .any(|p| p.electrical() == net.electrical())
    }

    pub(super) fn graphic_pads(&self, graphic: ConductorId) -> impl Iterator<Item = ConductorId> {
        self.graphics
            .iter()
            .filter(move |(t, _)| *t == graphic)
            .map(|&(_, p)| p)
    }

    pub(super) fn enters_pad(
        &self,
        layer: &CopperLayer,
        target: ConductorId,
        entry: impl Fn(ConductorId) -> bool,
        point: pcb_ir::geom::Point,
    ) -> bool {
        self.pad_pairs.iter().any(|&(a, b)| {
            let partner = if a == target {
                b
            } else if b == target {
                a
            } else {
                return false;
            };
            entry(partner)
                && layer
                    .conductors
                    .iter()
                    .find(|c| c.id == partner)
                    .and_then(|c| {
                        c.image.prepare_query().signed_distance(point).map(|d| {
                            d.mm <= c.image.uncertainty_mm + NET_SHORT_LOCATION_TOLERANCE_MM
                        })
                    })
                    .unwrap_or(false)
        })
    }
}

pub(super) fn conductor_subject(
    design: &Design,
    id: ConductorId,
    role: &'static str,
    layer: &str,
) -> Subject {
    let def_src = |feat| {
        let s = design
            .imported
            .feature_definition(feat)
            .expect("conductor definition")
            .source;
        (Some(s.set_index), Some(s.feature_index))
    };
    let (kind, name, (set_index, feature_index)) = match id.kind {
        ConductorKind::Net(_, Some(o)) => ("electrical_net", None, def_src(o.feature)),
        ConductorKind::Net(_, None) => ("electrical_net", None, (None, None)),
        ConductorKind::Isolated(occ) => (
            "auxiliary_copper",
            Some("isolated pad"),
            def_src(occ.feature),
        ),
        ConductorKind::Auxiliary(si) => (
            "auxiliary_copper",
            Some("auxiliary copper"),
            (Some(si), None),
        ),
        ConductorKind::Island {
            occurrence, text, ..
        } => (
            if text {
                "copper_text"
            } else {
                "unattributed_copper"
            },
            Some(if text {
                "netless text"
            } else {
                "functional copper without net attribution"
            }),
            def_src(occurrence.feature),
        ),
        ConductorKind::Unattributed(_, si, fi) => (
            "unattributed_copper",
            Some("functional copper without net attribution"),
            (Some(si), Some(fi)),
        ),
    };
    let loc = SourceLocator {
        step: design.resolve(id.step),
        layer: Some(layer.to_owned()),
        set_index,
        feature_index,
        instance_index: id.instance,
    };
    Subject {
        role,
        kind,
        name: name.map(str::to_owned),
        net: design.resolve(id.net()),
        provenance: matches!(id.kind, ConductorKind::Net(..)).then(|| loc.clone()),
        source: Some(loc),
        ..Subject::default()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crate::commands::dfm::report::{RuleStatus, Severity};
    use crate::commands::dfm::{checks, design::Design, fixtures};
    use ipc2581::Ipc2581;
    use pcb_ir::dialects::ipc::ArtworkScope;
    use pcb_ir::geom::Resolution;

    const BOARD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="FABRICATION"/>
    <StepRef name="board"/>
    <LayerRef name="TOP"/>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="pad"><Circle diameter="0.1"/></EntryStandard>
      <EntryStandard id="tie-pad"><RectCenter width="1" height="1"/></EntryStandard>
    </DictionaryStandard>
  </Content>
  <Ecad>
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Step name="board" type="BOARD">
        <Profile><Polygon><PolyBegin x="-50" y="-50"/><PolyStepSegment x="50" y="-50"/><PolyStepSegment x="50" y="50"/><PolyStepSegment x="-50" y="50"/><PolyStepSegment x="-50" y="-50"/></Polygon></Profile>
        <PadStackDef name="padstack">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="pad"/></PadstackPadDef>
        </PadStackDef>
        <LayerFeature layerRef="TOP">
          <Set net="N1"><Features><UserSpecial><Contour><Polygon>
            <PolyBegin x="0" y="0"/>
            <PolyStepSegment x="2" y="0"/>
            <PolyStepSegment x="2" y="2"/>
            <PolyStepSegment x="1.05" y="2"/>
            <PolyStepSegment x="1.05" y="0.5"/>
            <PolyStepSegment x="0.95" y="0.5"/>
            <PolyStepSegment x="0.95" y="2"/>
            <PolyStepSegment x="0" y="2"/>
            <PolyStepSegment x="0" y="0"/>
          </Polygon></Contour></UserSpecial></Features></Set>
          <Set net="N2"><Features><UserSpecial><Contour><Polygon>
            <PolyBegin x="4" y="0"/><PolyStepSegment x="5" y="0"/>
            <PolyStepSegment x="5" y="1"/><PolyStepSegment x="4" y="1"/>
            <PolyStepSegment x="4" y="0"/>
          </Polygon></Contour></UserSpecial></Features></Set>
          <Set net="N3"><Features><UserSpecial><Contour><Polygon>
            <PolyBegin x="5.05" y="0"/><PolyStepSegment x="6.05" y="0"/>
            <PolyStepSegment x="6.05" y="1"/><PolyStepSegment x="5.05" y="1"/>
            <PolyStepSegment x="5.05" y="0"/>
          </Polygon></Contour></UserSpecial></Features></Set>
          <Set net="N4" componentRef="NT1"><Features><UserSpecial><Contour><Polygon>
            <PolyBegin x="8" y="0"/><PolyStepSegment x="9" y="0"/>
            <PolyStepSegment x="9" y="1"/><PolyStepSegment x="8" y="1"/>
            <PolyStepSegment x="8" y="0"/>
          </Polygon></Contour></UserSpecial></Features></Set>
          <Set net="N4"><Pad padstackDefRef="padstack">
            <Location x="7.75" y="0.5"/><StandardPrimitiveRef id="tie-pad"/>
            <PinRef componentRef="NT1" pin="1"/>
          </Pad></Set>
          <Set net="N5"><Pad padstackDefRef="padstack">
            <Location x="9" y="0.5"/><StandardPrimitiveRef id="tie-pad"/>
            <PinRef componentRef="NT1" pin="2"/>
          </Pad></Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#;

    fn run(xml: &str) -> checks::Results {
        let rule = "[[rules.copper.clearance]]\nid = \"copper-clearance\"\nlimit = { minimum = \"0.15 mm\" }";
        fixtures::run_board(xml, &fixtures::pdk(rule))
    }

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> String {
        format!(
            r#"<Contour><Polygon><PolyBegin x="{x0}" y="{y0}"/><PolyStepSegment x="{x1}" y="{y0}"/>
            <PolyStepSegment x="{x1}" y="{y1}"/><PolyStepSegment x="{x0}" y="{y1}"/>
            <PolyStepSegment x="{x0}" y="{y0}"/></Polygon></Contour>"#
        )
    }

    /// A board with netless LOGO1 and U1, whose pad is on N1, plus `sets`.
    fn declared_components(sets: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/><LayerRef name="TOP"/>
    <DictionaryStandard units="MILLIMETER"><EntryStandard id="pad"><RectCenter width="1" height="1"/></EntryStandard></DictionaryStandard>
  </Content>
  <Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
    <Step name="board" type="BOARD">
      <Profile><Polygon><PolyBegin x="-50" y="-50"/><PolyStepSegment x="50" y="-50"/><PolyStepSegment x="50" y="50"/><PolyStepSegment x="-50" y="50"/><PolyStepSegment x="-50" y="-50"/></Polygon></Profile>
      <PadStackDef name="padstack"><PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="pad"/></PadstackPadDef></PadStackDef>
      <Component refDes="LOGO1" packageRef="logo" layerRef="TOP" mountType="OTHER" part="logo"><Location x="0" y="0"/></Component>
      <Component refDes="U1" packageRef="ic" layerRef="TOP" mountType="SMT" part="ic"><Location x="20" y="0"/></Component>
      <LayerFeature layerRef="TOP">
        <Set net="N1"><Pad padstackDefRef="padstack"><Location x="20" y="0"/><StandardPrimitiveRef id="pad"/><PinRef componentRef="U1" pin="1"/></Pad></Set>
        {sets}
      </LayerFeature>
    </Step>
  </CadData></Ecad>
</IPC-2581>"#
        )
    }

    #[test]
    fn only_declared_text_and_artwork_is_judged_as_text() {
        let pdk = fixtures::pdk(
            r#"[[rules.copper.feature_width]]
id = "width"
limit = { minimum = "0.10 mm" }

[[rules.copper.clearance]]
id = "gap"
limit = { minimum = "0.15 mm" }"#,
        );
        // Two islands 0.1 mm apart, the first with a 0.05 mm spur.
        let shapes = format!(
            "{}{}{}",
            rect(0.0, 0.0, 1.0, 1.0),
            rect(1.0, 0.475, 2.0, 0.525),
            rect(0.0, 1.1, 1.0, 2.1)
        );
        let judge = |xml: &str| {
            let report = fixtures::report(xml, &pdk, crate::LayoutTarget::Board);
            let mut findings = report
                .findings
                .iter()
                .map(|finding| (finding.rule_id.clone(), finding.severity))
                .collect::<Vec<_>>();
            findings.sort_by(|left, right| left.0.cmp(&right.0));
            let incomplete = report
                .rules
                .iter()
                .filter(|rule| rule.status == RuleStatus::Incomplete)
                .map(|rule| rule.id.clone())
                .collect::<Vec<_>>();
            (findings, incomplete)
        };
        let judged = |sets: &str| judge(&declared_components(sets));
        let set = |usage: &str, component: &str, shapes: &str| {
            format!(
                r#"<Set geometryUsage="{usage}" componentRef="{component}"><Features>{shapes}</Features></Set>"#
            )
            .replace(r#" componentRef="""#, "")
        };
        let found = |findings: &[(&str, Severity)]| {
            findings
                .iter()
                .map(|(id, severity)| (id.to_string(), *severity))
                .collect::<Vec<_>>()
        };
        let (error, warning) = (Severity::Error, Severity::Warning);
        // Each functional island is its own conductor.
        let functional = (found(&[("gap", error), ("width", error)]), Vec::new());
        let text = (
            found(&[("gap.text", warning), ("width.text", warning)]),
            Vec::new(),
        );

        for component in ["", "LOGO1"] {
            assert_eq!(
                judged(&set("TEXT", component, &shapes)),
                text,
                "{component}"
            );
        }
        // A graphic, even an isolated terminal-free one, stays functional.
        for component in ["LOGO1", "", "U1"] {
            assert_eq!(
                judged(&set("GRAPHIC", component, &shapes)),
                functional,
                "{component}"
            );
        }
        // Unless it is the copper of a part the BOM leaves unpopulated; a
        // populated part's copper stays functional.
        let bom = |populate: &str| {
            format!(
                r#"<Bom name="bom"><BomHeader revision="1" assembly="a"><StepRef name="board"/></BomHeader>
                <BomItem OEMDesignNumberRef="logo" quantity="1" category="ELECTRICAL">
                <RefDes name="LOGO1" packageRef="logo" populate="{populate}" layerRef="TOP"/></BomItem></Bom>"#
            )
        };
        let with_bom = |populate: &str| {
            judge(
                &declared_components(&set("GRAPHIC", "LOGO1", &shapes)).replacen(
                    "<Ecad>",
                    &format!("{}<Ecad>", bom(populate)),
                    1,
                ),
            )
        };
        assert_eq!(with_bom("false"), text);
        assert_eq!(with_bom("true"), functional);
        // Two islands one feature draws are still two islands.
        let one_feature = format!(
            r#"<Set geometryUsage="TEXT"><Features><UserSpecial>{}{}</UserSpecial></Features></Set>"#,
            rect(0.0, 0.0, 1.0, 1.0),
            rect(0.0, 1.05, 1.0, 2.05)
        );
        assert_eq!(
            judged(&one_feature),
            (found(&[("gap.text", warning)]), Vec::new())
        );
        // Text touching only N1 is N1's artwork: its spur is lost detail,
        // and N1's copper 0.1 mm from the other island is a functional gap.
        let touching = format!(
            "{}<Set net=\"N1\"><Features>{}</Features></Set>",
            set("TEXT", "", &shapes),
            rect(-1.0, 0.0, 0.0, 1.0)
        );
        assert_eq!(
            judged(&touching),
            (
                found(&[
                    ("gap", error),
                    ("gap.text", warning),
                    ("width.text", warning)
                ]),
                Vec::new()
            )
        );
        // Text bridging two nets stays functional copper without a net.
        let bridging = format!(
            "{}<Set net=\"N1\"><Features>{}</Features></Set><Set net=\"N2\"><Features>{}</Features></Set>",
            set("TEXT", "", &shapes),
            rect(-1.0, 0.0, 0.0, 1.0),
            rect(0.0, -1.0, 1.0, 0.0)
        );
        let (findings, incomplete) = judged(&bridging);
        assert_eq!(findings, found(&[("width", error)]));
        assert!(incomplete.contains(&"gap".to_owned()), "{incomplete:?}");
        // One feature spanning an isolated island and one touching N1: both
        // are artwork, so the isolated sliver is a text warning.
        let split = format!(
            r#"<Set geometryUsage="TEXT"><Features><UserSpecial>{}{}</UserSpecial></Features></Set><Set net="N1"><Features>{}</Features></Set>"#,
            rect(5.0, 0.0, 5.05, 1.0),
            rect(8.0, 0.0, 9.0, 1.0),
            rect(9.0, 0.0, 10.0, 1.0)
        );
        assert_eq!(
            judged(&split),
            (found(&[("width.text", warning)]), Vec::new())
        );
        // The same feature also touching N2 keeps all of it functional.
        let split = split
            + &format!(
                "<Set net=\"N2\"><Features>{}</Features></Set>",
                rect(8.0, -1.0, 9.0, 0.0)
            );
        let (findings, incomplete) = judged(&split);
        assert_eq!(findings, found(&[("width", error)]));
        assert!(incomplete.contains(&"gap".to_owned()), "{incomplete:?}");
    }

    #[test]
    fn text_is_judged_by_every_tier_and_reported_once() {
        // Two isolated text islands `gap` apart, one with a `width` spur.
        let judged = |limits: &str, width: f64, gap: f64| {
            let shapes = format!(
                "{}{}{}",
                rect(0.0, 0.0, 1.0, 1.0),
                rect(1.0, 0.5 - width / 2.0, 2.0, 0.5 + width / 2.0),
                rect(0.0, 1.0 + gap, 1.0, 2.0 + gap)
            );
            let xml = declared_components(&format!(
                r#"<Set geometryUsage="TEXT"><Features>{shapes}</Features></Set>"#
            ));
            let report = fixtures::report(&xml, &fixtures::pdk(limits), crate::LayoutTarget::Board);
            let mut findings = report
                .findings
                .iter()
                .map(|finding| {
                    assert_eq!(finding.severity, Severity::Warning);
                    finding.rule_id.clone()
                })
                .collect::<Vec<_>>();
            findings.sort();
            findings
        };
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let preferred_only = r#"[[rules.copper.feature_width]]
id = "width"
limit = { preferred = "0.10 mm" }

[[rules.copper.clearance]]
id = "gap"
limit = { preferred = "0.15 mm" }"#;
        assert_eq!(
            judged(preferred_only, 0.05, 0.1),
            ids(&["gap.text.preferred", "width.text.preferred"])
        );
        assert_eq!(judged(preferred_only, 0.12, 0.2), ids(&[]));

        let both = r#"[[rules.copper.feature_width]]
id = "width"
limit = { minimum = "0.10 mm", preferred = "0.20 mm" }

[[rules.copper.clearance]]
id = "gap"
limit = { minimum = "0.15 mm", preferred = "0.25 mm" }"#;
        assert_eq!(judged(both, 0.05, 0.1), ids(&["gap.text", "width.text"]));
        assert_eq!(
            judged(both, 0.15, 0.2),
            ids(&["gap.text.preferred", "width.text.preferred"])
        );
        assert_eq!(judged(both, 0.25, 0.3), ids(&[]));
    }

    #[test]
    fn a_thin_functional_feature_reports_what_losing_it_does() {
        let pdk = fixtures::pdk(
            "[[rules.copper.feature_width]]\nid = \"width\"\nlimit = { minimum = \"0.10 mm\" }",
        );
        // N1 copper with three 0.05 mm features: a spur off a block; a
        // bridge that alone joins two blocks; and the same bridge between
        // blocks a wide bar also joins.
        let shapes = [
            rect(0.0, 0.0, 1.0, 1.0),
            rect(1.0, 0.475, 2.0, 0.525),
            rect(5.0, 0.0, 6.0, 1.0),
            rect(6.0, 0.475, 6.5, 0.525),
            rect(6.5, 0.0, 7.5, 1.0),
            rect(10.0, 0.0, 11.0, 1.0),
            rect(11.0, 0.475, 11.5, 0.525),
            rect(11.5, 0.0, 12.5, 1.0),
            rect(10.0, 1.0, 12.5, 2.0),
        ]
        .concat();
        let report = fixtures::report(
            &declared_components(&format!(
                r#"<Set net="N1"><Features>{shapes}</Features></Set>"#
            )),
            &pdk,
            crate::LayoutTarget::Board,
        );
        let mut consequences = report
            .findings
            .iter()
            .flat_map(|finding| &finding.sites)
            .filter_map(|site| {
                let note = site.note.as_deref()?.strip_prefix("Consequence: ")?;
                let x = site.bounding_box.as_bbox().min.x;
                Some((x.round() as i64, note.split(';').next()?.to_owned()))
            })
            .collect::<Vec<_>>();
        consequences.sort();
        assert!(
            report
                .findings
                .iter()
                .all(|finding| finding.severity == Severity::Error)
        );
        assert_eq!(
            consequences,
            [
                (1, "lost detail".to_owned()),
                (6, "severed connection".to_owned()),
                (11, "narrowed conductor".to_owned()),
            ]
        );
    }

    #[test]
    fn graphic_permission_does_not_spread_to_other_objects_in_the_same_set() {
        let declared = BOARD.replace(
            "</Step>",
            r#"
          <LayerFeature layerRef="TOP"><Set><NetShort>
            <NetRef name="N4"/><NetRef name="N5"/>
            <Location x="8.75" y="0.5"/><LayerRef name="TOP"/>
          </NetShort></Set></LayerFeature></Step>"#,
        );
        // This graphic touches the first graphic but is 0.05 mm from the pad.
        // Neither shared Set/component/net nor copper continuity grants permission.
        let extra = r#"<Features><UserSpecial><Contour><Polygon>
          <PolyBegin x="8.2" y="0.75"/><PolyStepSegment x="8.45" y="0.75"/>
          <PolyStepSegment x="8.45" y="1.5"/><PolyStepSegment x="8.2" y="1.5"/>
          <PolyStepSegment x="8.2" y="0.75"/>
        </Polygon></Contour></UserSpecial></Features>"#;
        let xml = declared.replace(
            r#"<Set net="N4" componentRef="NT1">"#,
            &format!(r#"<Set net="N4" componentRef="NT1">{extra}"#),
        );
        let plain = run(&declared);
        assert_eq!(plain.findings.len(), 1, "only the N2/N3 gap remains");
        let results = run(&xml);
        assert_eq!(results.findings.len(), 2);
        assert!(results.findings.iter().any(|finding| {
            finding
                .subjects
                .iter()
                .any(|s| s.net.as_deref() == Some("N4"))
                && (finding.measurement.actual_mm().unwrap() - 0.05).abs() < 1e-6
        }));
    }

    #[test]
    fn pad_tie_allows_pad_entry_but_not_remote_shorts_on_the_same_nets() {
        let pad = r#"<Set net="A"><Pad padstackDefRef="padstack">
          <Location x="12" y="0.5"/><StandardPrimitiveRef id="tie-pad"/>
          <PinRef componentRef="NT2" pin="1"/></Pad></Set>"#;
        let other = pad
            .replace("net=\"A\"", "net=\"B\"")
            .replace("pin=\"1\"", "pin=\"2\"")
            .replace("x=\"12\"", "x=\"12.4\"");
        let tie = r#"<Set><NetShort><NetRef name="A"/><NetRef name="B"/>
          <Location x="12.2" y="0.5"/><LayerRef name="TOP"/></NetShort></Set>"#;
        let board = BOARD.replace(
            "</Step>",
            &format!(
                r#"
          <LayerFeature layerRef="TOP">{pad}{other}{tie}</LayerFeature></Step>"#
            ),
        );
        assert_eq!(
            run(&board).findings.len(),
            2,
            "only the original violations remain"
        );
        // Entry through the tied pad is allowed, as in KiCad.
        let track = r#"<Set net="A"><Features><UserSpecial>
          <Line startX="12" startY="0.5" endX="11" endY="0.5"><LineDesc lineWidth="0.2" lineEnd="ROUND"/></Line>
        </UserSpecial></Features></Set>"#;
        let board = board.replace(
            "</Step>",
            &format!(
                r#"
          <LayerFeature layerRef="TOP">{track}</LayerFeature></Step>"#
            ),
        );
        assert_eq!(run(&board).findings.len(), 2);
        let remote = other.replace("x=\"12.4\"", "x=\"10.75\"");
        let board = board.replace(
            "</Step>",
            &format!(
                r#"
          <LayerFeature layerRef="TOP">{remote}</LayerFeature></Step>"#
            ),
        );
        let results = run(&board);
        assert_eq!(results.findings.len(), 3);
        assert!(
            results.findings.iter().any(|f| f
                .subjects
                .iter()
                .any(|s| s.net.as_deref() == Some("B"))
                && f.measurement.actual_mm() == Some(0.0))
        );
    }

    const ANTENNA: &str = include_str!("../fixtures/antenna.xml");
    const TIE: &str = r#"<NetShort><NetRef name="GND"/><NetRef name="WIFI.RF_ANT"/><Location x="168.9" y="-100.439392"/><LayerRef name="F.Cu"/></NetShort>"#;

    fn annotated_antenna() -> String {
        let set = r#"<Set geometryUsage="GRAPHIC" componentRef="E1">"#;
        ANTENNA.replacen(
            set,
            &format!(r#"<Set net="GND" geometryUsage="GRAPHIC" componentRef="E1">{TIE}"#),
            1,
        )
    }

    fn antenna_check(xml: &str, pdk_name: &str) -> anyhow::Result<crate::commands::dfm::DfmReport> {
        use crate::commands::dfm::{self, CheckRequest, PdkSource, report::FileIdentity};
        let ipc = Ipc2581::parse(xml)?;
        let imported = pcb_ir::import::ipc2581::import_design(&ipc, Resolution::default())?;
        let report = dfm::check(
            &imported,
            CheckRequest {
                input: FileIdentity::new("antenna.xml", xml.as_bytes()),
                pdk: PdkSource::Builtin(pdk_name),
                layout_target: crate::LayoutTarget::Board,
                generated_at: "2026-09-06T00:00:00Z".parse().unwrap(),
            },
            Resolution::default(),
        )?;
        if let Some(rule) = report
            .rules
            .iter()
            .find(|rule| rule.status == RuleStatus::Incomplete)
        {
            anyhow::bail!("{}", rule.skip_reason.as_deref().unwrap());
        }
        Ok(report)
    }

    #[test]
    fn antenna_requires_explicit_intent_for_both_pdks() {
        for pdk in ["standard", "global"] {
            let error = antenna_check(ANTENNA, pdk).err().unwrap().to_string();
            for detail in [
                "F.Cu",
                "antenna",
                "component 'E1'",
                "Set 0",
                "feature 0",
                "NetShort",
            ] {
                assert!(error.contains(detail), "missing {detail}: {error}");
            }
            let results = antenna_check(&annotated_antenna(), pdk).unwrap();
            assert!(
                results
                    .findings
                    .iter()
                    .all(|finding| !finding.subjects.iter().any(|s| s.role == "first_conductor")),
                "{pdk}: {:?}",
                results.findings
            );
            // Complete is not synonymous with passing: the faithful 0.5 mm
            // ground pad around a 0.3 mm drill still has a 0.1 mm annular ring.
            assert!(
                results
                    .findings
                    .iter()
                    .any(|finding| finding.rule_id.contains("pth_annular_ring")
                        && finding
                            .measurement
                            .actual_mm()
                            .is_some_and(|mm| (mm - 0.1).abs() < 1e-6)),
                "{pdk}: missing real annular-ring violation"
            );
        }
    }

    #[test]
    fn a_tied_graphic_may_meet_the_partner_nets_hole_but_not_a_third_nets() {
        // The radiator is the feed net's and runs over the grounded PTH, as
        // a feed-net antenna graphic tied to ground at that pin does.
        let feed = |tie: bool| {
            let set = r#"<Set geometryUsage="GRAPHIC" componentRef="E1">"#;
            let tie = if tie {
                // Where the radiator's grounded leg overlaps pad 2.
                TIE.replace(
                    r#"x="168.9" y="-100.439392""#,
                    r#"x="169.1" y="-98.689392""#,
                )
            } else {
                String::new()
            };
            ANTENNA.replacen(
                set,
                &format!(
                    r#"<Set net="WIFI.RF_ANT" geometryUsage="GRAPHIC" componentRef="E1">{tie}"#
                ),
                1,
            )
        };
        let via = r#"<LayerFeature layerRef="F.Cu_B.Cu"><Set net="UNRELATED">
            <Hole name="V1" diameter="0.30" platingStatus="VIA" plusTol="0.0" minusTol="0.0" x="173.8" y="-100.439392"/>
          </Set></LayerFeature></Step>"#;
        let hole_findings = |xml: &str| {
            antenna_check(xml, "global")
                .unwrap()
                .findings
                .into_iter()
                .filter(|finding| finding.rule_id.contains("hole_clearance"))
                .map(|finding| {
                    let hole = &finding.subjects[0];
                    (hole.kind, finding.subjects[1].net.clone().unwrap())
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            hole_findings(&feed(false)),
            [("plated_hole", "WIFI.RF_ANT".to_owned())],
            "untied, the feed copper over a ground hole is a short"
        );
        assert_eq!(hole_findings(&feed(true)), []);
        // The tie permits ground, not every net the radiator reaches.
        let third = hole_findings(&feed(true).replacen("</Step>", via, 1));
        assert!(
            third.contains(&("via_hole", "WIFI.RF_ANT".to_owned())),
            "{third:?}"
        );
    }

    #[test]
    fn antenna_tie_does_not_merge_nets_or_hide_third_net_clearance() {
        // The same two nets short elsewhere; a third-net pad overlaps the
        // radiator, far from either antenna pad. Both must still be reported.
        let xml = annotated_antenna().replace("</Step>", r#"
          <LayerFeature layerRef="F.Cu">
            <Set net="WIFI.RF_ANT"><Pad padstackDefRef="PADSTACK_1"><Location x="162" y="-110"/><StandardPrimitiveRef id="RECT_1"/></Pad></Set>
            <Set net="GND"><Pad padstackDefRef="PADSTACK_1"><Location x="162" y="-110"/><StandardPrimitiveRef id="RECT_1"/></Pad></Set>
            <Set net="UNRELATED"><Pad padstackDefRef="PADSTACK_1"><Location x="173.8" y="-100.439392"/><StandardPrimitiveRef id="RECT_1"/></Pad></Set>
          </LayerFeature>
        </Step>"#);
        for pdk in ["standard", "global"] {
            let results = antenna_check(&xml, pdk).unwrap();
            assert!(
                results.findings.iter().any(|finding| finding
                    .subjects
                    .iter()
                    .any(|s| s.net.as_deref() == Some("WIFI.RF_ANT"))
                    && finding
                        .subjects
                        .iter()
                        .any(|s| s.net.as_deref() == Some("GND"))
                    && finding.measurement.actual_mm() == Some(0.0)),
                "{pdk}: missing remote short"
            );
            let third_net_short = results
                .findings
                .iter()
                .find(|finding| {
                    finding
                        .subjects
                        .iter()
                        .any(|s| s.net.as_deref() == Some("GND"))
                        && finding
                            .subjects
                            .iter()
                            .any(|s| s.net.as_deref() == Some("UNRELATED"))
                        && finding.measurement.actual_mm() == Some(0.0)
                })
                .expect("missing third-net short");
            let graphic = third_net_short
                .subjects
                .iter()
                .find(|s| s.net.as_deref() == Some("GND"))
                .unwrap();
            let locator = graphic.source.as_ref().unwrap();
            assert_eq!(locator.step.as_deref(), Some("antenna"));
            assert_eq!(locator.layer.as_deref(), Some("F.Cu"));
            assert_eq!(locator.set_index, Some(0));
            assert_eq!(locator.feature_index, Some(0));
        }
    }

    #[test]
    fn antenna_declaration_requires_an_actual_contact_not_component_metadata() {
        let annotated = annotated_antenna();
        for xml in [
            annotated.replace(r#"<NetRef name="GND"/>"#, r#"<NetRef name="UNKNOWN"/>"#),
            annotated.replace(r#"<NetRef name="GND"/>"#, r#"<NetRef name="WIFI.RF_ANT"/>"#),
            annotated.replace("</NetShort>", r#"<NetRef name="THIRD"/></NetShort>"#),
            annotated.replace(r#"<Location x="168.9" y="-100.439392"/>"#, ""),
            annotated.replace(TIE, &TIE.replace("168.9", "150")),
            annotated.replace(
                r#"<LayerRef name="F.Cu"/></NetShort>"#,
                r#"<LayerRef name="B.Cu"/></NetShort>"#,
            ),
            annotated.replace("net=\"GND\"", "net=\"WIFI.RF_ANT\""),
            annotated.replace("net=\"GND\"", ""),
            annotated.replace(r#" componentRef="E1""#, ""),
            annotated.replace(
                r#"<PinRef componentRef="E1" pin="1""#,
                r#"<PinRef componentRef="OTHER" pin="1""#,
            ),
        ] {
            let error = antenna_check(&xml, "standard").err().unwrap().to_string();
            assert!(error.contains("NetShort"), "{error}");
        }
        for xml in [
            annotated.replace("</NetShort>", r#"<NetRef name="THIRD"/></NetShort>"#),
            annotated.replace(TIE, &TIE.replace("168.9", "150")),
        ] {
            let xml = xml.replace("<NetShort>", r#"<NetShort id="tie-1">"#);
            let error = antenna_check(&xml, "standard").unwrap_err().to_string();
            for detail in [
                "tie-1",
                "GND",
                "WIFI.RF_ANT",
                "-100.439392",
                "antenna",
                "F.Cu",
            ] {
                assert!(error.contains(detail), "missing {detail}: {error}");
            }
        }
        for xml in [
            annotated.replace(TIE, &format!("{TIE}{TIE}")),
            annotated.replace(TIE, "").replace(
                "</Step>",
                &format!(r#"<LayerFeature layerRef="F.Cu"><Set>{TIE}</Set></LayerFeature></Step>"#),
            ),
        ] {
            // NetShort need not live on the graphic's Set.
            antenna_check(&xml, "standard").unwrap();
        }
        // Source-local Set indices repeat across LayerFeature blocks. A NetShort
        // on one Set must not authorize unrelated copper with the same refdes.
        let xml = annotated.replace(
            "</Step>",
            r#"<LayerFeature layerRef="F.Cu">
          <Set geometryUsage="GRAPHIC" componentRef="E1"><Features><Location x="168.90" y="-100.439392"/>
            <UserPrimitiveRef id="UPOLY_1"/></Features></Set></LayerFeature></Step>"#,
        );
        assert!(
            antenna_check(&xml, "standard")
                .err()
                .unwrap()
                .to_string()
                .contains("final functional copper without net attribution")
        );
        let xml = xml.replace(
            r#"componentRef="E1"><Features><Location x="168.90""#,
            r#"componentRef="E2"><Features><Location x="168.90""#,
        );
        let error = antenna_check(&xml, "standard").err().unwrap().to_string();
        assert!(error.contains("component 'E2'"), "{error}");
    }

    #[test]
    fn net_tie_import_warnings_are_scoped_to_the_checked_step_and_layer() {
        let board = BOARD.replace(
            "</Step>",
            r#"
          <LayerFeature layerRef="TOP"><Set><NetShort>
            <NetRef name="N4"/><NetRef name="N5"/>
            <Location x="8.75" y="0.5"/><LayerRef name="TOP"/>
          </NetShort></Set></LayerFeature></Step>"#,
        );
        let pdk = fixtures::pdk(
            r#"
[[rules.copper.clearance]]
id = "clearance"
limit = { minimum = "0.15 mm" }
[[rules.copper.feature_width]]
id = "width"
limit = { minimum = "0.15 mm" }
"#,
        );
        let missing = r#"<Set><Features><StandardPrimitiveRef id="absent"/></Features></Set>"#;
        let legend = board
            .replace(
                "<CadData>",
                r#"<CadData><Layer name="LEGEND" layerFunction="SILKSCREEN" side="TOP"/>"#,
            )
            .replace(
                "</Step>",
                &format!(r#"<LayerFeature layerRef="LEGEND">{missing}</LayerFeature></Step>"#,),
            );
        let other_step = board.replace("</CadData>", &format!(
            r#"<Step name="unused"><LayerFeature layerRef="TOP">{missing}</LayerFeature></Step></CadData>"#,
        ));
        let missing_copper = board.replace(
            "</Step>",
            &format!(r#"<LayerFeature layerRef="TOP">{missing}</LayerFeature></Step>"#,),
        );
        let patterned_copper = board.replace(
            r#"<RectCenter width="1" height="1"/>"#,
            r#"<RectCenter width="1" height="1"><FillDesc fillProperty="HATCH"/></RectCenter>"#,
        );
        for (xml, status) in [
            (legend, RuleStatus::Fail),
            (other_step, RuleStatus::Fail),
            (missing_copper, RuleStatus::Incomplete),
            (patterned_copper, RuleStatus::Incomplete),
        ] {
            assert!(!fixtures::import(&xml).geometry.diagnostics.is_empty());
            let report = fixtures::report(&xml, &pdk, crate::LayoutTarget::Board);
            let clearance = report
                .rules
                .iter()
                .find(|rule| rule.id == "clearance")
                .unwrap();
            assert_eq!(clearance.status, status, "{clearance:?}");
            let width = report.rules.iter().find(|rule| rule.id == "width").unwrap();
            assert_eq!(width.status, RuleStatus::Pass);
            if status == RuleStatus::Fail {
                assert_eq!(
                    report.findings.len(),
                    1,
                    "only the unrelated N2/N3 gap remains"
                );
            }
        }
    }

    #[test]
    fn parent_net_tie_respects_placed_clear_copper() {
        let pdk = fixtures::pdk(
            "[[rules.copper.clearance]]\nid = \"clearance\"\nlimit = { minimum = \"0.15 mm\" }",
        );
        let xml = BOARD
            .replace(r#"<StepRef name="board"/>"#, r#"<StepRef name="panel"/>"#)
            .replace(
                r#"<Step name="board" type="BOARD">"#,
                r#"<Step name="panel" type="PALLET">
                <StepRepeat stepRef="clear-child" x="0" y="0" nx="1" ny="1" dx="0" dy="0"/>"#,
            )
            .replace(
                "</Step>",
                r#"
              <LayerFeature layerRef="TOP"><Set><NetShort>
                <NetRef name="N4"/><NetRef name="N5"/>
                <Location x="8.75" y="0.5"/><LayerRef name="TOP"/>
              </NetShort></Set></LayerFeature></Step>"#,
            )
            .replace(
                "</CadData>",
                r#"
              <Step name="clear-child" type="BOARD"><LayerFeature layerRef="TOP">
                <Set polarity="NEGATIVE"><Features><UserSpecial><Contour><Polygon>
                  <PolyBegin x="8.65" y="0"/><PolyStepSegment x="8.85" y="0"/>
                  <PolyStepSegment x="8.85" y="1"/><PolyStepSegment x="8.65" y="1"/>
                  <PolyStepSegment x="8.65" y="0"/>
                </Polygon></Contour></UserSpecial></Features></Set>
              </LayerFeature></Step></CadData>"#,
            );
        for (xml, expected) in [
            (xml.clone(), RuleStatus::Incomplete),
            (
                xml.replace(
                    r#"stepRef="clear-child" x="0""#,
                    r#"stepRef="clear-child" x="0.9""#,
                ),
                RuleStatus::Fail,
            ),
        ] {
            let report = fixtures::report(&xml, &pdk, crate::LayoutTarget::BoardArray);
            assert_eq!(report.rules[0].status, expected, "{:?}", report.rules[0]);
            if expected == RuleStatus::Incomplete {
                assert!(
                    report.rules[0]
                        .skip_reason
                        .as_deref()
                        .unwrap()
                        .contains("contact")
                );
            } else {
                assert_eq!(
                    report.findings.len(),
                    1,
                    "only the unrelated N2/N3 gap remains"
                );
            }
        }
    }

    #[test]
    fn unsupported_net_shorts_only_block_checks_requiring_ownership() {
        let pdk = fixtures::pdk(
            r#"
[[rules.copper.clearance]]
id = "clearance"
limit = { minimum = "0.15 mm" }
[[rules.copper.feature_width]]
id = "width"
limit = { minimum = "0.15 mm" }
"#,
        );
        let annotated = annotated_antenna();
        for xml in [
            annotated.replace("</NetShort>", r#"<NetRef name="THIRD"/></NetShort>"#),
            annotated.replace("</NetShort>", r#"<LayerRef name="B.Cu"/></NetShort>"#),
            // A declaration on a layer with no copper must not disappear
            // while importing the layer's empty artwork.
            annotated.replace(TIE, "").replace(
                "</Step>",
                &format!(
                    r#"<LayerFeature layerRef="B.Cu"><Set>{}</Set></LayerFeature></Step>"#,
                    TIE.replace("F.Cu", "B.Cu")
                ),
            ),
        ] {
            let report = fixtures::report(&xml, &pdk, crate::LayoutTarget::Board);
            let clearance = report
                .rules
                .iter()
                .find(|rule| rule.id == "clearance")
                .unwrap();
            assert_eq!(clearance.status, RuleStatus::Incomplete);
            assert!(
                clearance
                    .skip_reason
                    .as_deref()
                    .unwrap()
                    .contains("NetShort")
            );
            let width = report.rules.iter().find(|rule| rule.id == "width").unwrap();
            assert_eq!(width.status, RuleStatus::Pass);
        }
    }

    #[test]
    fn antenna_bridge_still_requires_third_net_spacing_and_drill_clearance() {
        // A 0.5 mm pad is 0.05 mm from the end of a 0.5 mm radiator arm.
        let xml = annotated_antenna().replace("</Step>", r#"
          <LayerFeature layerRef="F.Cu"><Set net="UNRELATED">
            <Pad padstackDefRef="PADSTACK_1"><Location x="169.31" y="-112.039392"/><StandardPrimitiveRef id="RECT_1"/></Pad>
          </Set></LayerFeature>
          <LayerFeature layerRef="F.Cu_B.Cu"><Set net="WIFI.RF_ANT">
            <Hole name="UNRELATED_DRILL" diameter="0.30" platingStatus="PLATED" plusTol="0" minusTol="0" x="173.8" y="-100.439392"/>
          </Set></LayerFeature>
        </Step>"#);
        for pdk in ["standard", "global"] {
            let report = antenna_check(&xml, pdk).unwrap();
            assert!(
                report.findings.iter().any(|finding| finding
                    .subjects
                    .iter()
                    .any(|s| s.net.as_deref() == Some("GND"))
                    && finding
                        .subjects
                        .iter()
                        .any(|s| s.net.as_deref() == Some("UNRELATED"))
                    && finding
                        .measurement
                        .actual_mm()
                        .is_some_and(|mm| (mm - 0.05).abs() < 1e-6)),
                "{pdk}: missing 0.05 mm gap"
            );
        }
        // The IPC profile also checks hole-to-copper clearance. Only the added
        // drill, not E1's ground pad, may hit the tie.
        use crate::commands::dfm::fixtures;
        let report = fixtures::report(&xml, fixtures::IPC, crate::LayoutTarget::Board);
        assert_eq!(
            report
                .findings
                .iter()
                .filter(|finding| finding.rule_id.contains("pth_hole_clearance")
                    && finding
                        .subjects
                        .iter()
                        .any(|s| s.net.as_deref() == Some("GND"))
                    && finding.subjects.iter().any(|s| s.kind == "plated_hole"))
                .count(),
            1,
            "{:?}",
            report.findings
        );
        let clean = fixtures::report(
            &annotated_antenna(),
            fixtures::IPC,
            crate::LayoutTarget::Board,
        );
        assert!(
            clean
                .findings
                .iter()
                .all(|finding| !finding.rule_id.contains("pth_hole_clearance"))
        );
    }

    #[test]
    fn antenna_net_tie_permissions_do_not_leak_between_layout_occurrences() {
        let xml = annotated_antenna()
            .replacen(
                r#"<StepRef name="antenna"/>"#,
                r#"<StepRef name="panel"/>"#,
                1,
            )
            .replace(
                "</CadData>",
                r#"<Step name="panel" type="PALLET">
              <StepRepeat stepRef="antenna" x="0" y="0" nx="2" ny="1" dx="40" dy="0"/>
            </Step></CadData>"#,
            );
        let ipc = Ipc2581::parse(&xml).unwrap();
        let imported = pcb_ir::import::ipc2581::import_design(&ipc, Resolution::default()).unwrap();
        let rules = fixtures::rules(&fixtures::pdk(
            "[[rules.copper.clearance]]\nid = \"clearance\"\nlimit = { minimum = \"0.15 mm\" }",
        ));
        let designs = Design::frames(
            &imported,
            ArtworkScope::ArrayFlattened,
            &rules,
            Resolution::default(),
        )
        .unwrap();
        assert_eq!(designs.len(), 2);
        assert!(
            designs[0]
                .copper_layers
                .iter()
                .all(|layer| layer.net_shorts.is_empty())
        );
        assert_eq!(designs[1].placements.len(), 2);
        let layer = &designs[1]
            .copper_layers
            .iter()
            .find(|layer| layer.layer.name == "F.Cu")
            .unwrap();
        let ties = &layer.net_shorts;
        assert_eq!(ties.len(), 1);
        assert_eq!(ties[0].nets[0].instance, None);
        for design in &designs {
            assert!(
                super::evaluate(
                    0.15,
                    super::CopperUse::Functional,
                    &super::Conditions::default(),
                    design
                )
                .unwrap()
                .measured
                .is_empty()
            );
        }

        // A declaration inside one board cannot authorize contact with a
        // different placement, even when both boards declare the same tie.
        let xml = xml.replace(r#"dx="40""#, r#"dx="0""#);
        let ipc = Ipc2581::parse(&xml).unwrap();
        let imported = pcb_ir::import::ipc2581::import_design(&ipc, Resolution::default()).unwrap();
        let designs = Design::frames(
            &imported,
            ArtworkScope::ArrayFlattened,
            &rules,
            Resolution::default(),
        )
        .unwrap();
        assert!(
            super::evaluate(
                0.15,
                super::CopperUse::Functional,
                &super::Conditions::default(),
                &designs[0]
            )
            .unwrap()
            .measured
            .iter()
            .any(|measurement| measurement.distance.mm == 0.0)
        );
    }

    #[test]
    fn declared_graphic_permits_group_nets_at_other_contacts_and_gaps() {
        let xml = annotated_antenna().replace("</Step>", r#"
          <LayerFeature layerRef="F.Cu"><Set net="WIFI.RF_ANT">
            <Pad padstackDefRef="PADSTACK_1"><Location x="173.8" y="-100.439392"/><StandardPrimitiveRef id="RECT_1"/></Pad>
          </Set></LayerFeature></Step>"#);
        for pdk in ["standard", "global"] {
            let report = antenna_check(&xml, pdk).unwrap();
            assert!(
                report
                    .findings
                    .iter()
                    .all(|f| !f.subjects.iter().any(|s| s.role == "first_conductor"))
            );

            let gap = xml.replace("</Step>", r#"
              <LayerFeature layerRef="F.Cu"><Set net="WIFI.RF_ANT">
                <Pad padstackDefRef="PADSTACK_1"><Location x="169.31" y="-112.039392"/><StandardPrimitiveRef id="RECT_1"/></Pad>
              </Set></LayerFeature></Step>"#);
            let report = antenna_check(&gap, pdk).unwrap();
            assert!(
                report
                    .findings
                    .iter()
                    .all(|f| !f.subjects.iter().any(|s| s.role == "first_conductor"))
            );
        }
    }

    #[test]
    fn net_short_accepts_partial_and_curved_pad_contacts() {
        for width in ["0.50001", "0.60"] {
            let xml = annotated_antenna().replacen(
                r#"<RectCenter width="0.50" height="0.50"/>"#,
                &format!(r#"<RectCenter width="{width}" height="0.50"/>"#),
                1,
            );
            let report = antenna_check(&xml, "standard").unwrap();
            assert!(
                report
                    .findings
                    .iter()
                    .all(|f| !f.subjects.iter().any(|s| s.role == "first_conductor"))
            );
        }
        let xml = annotated_antenna().replacen(
            r#"<RectCenter width="0.50" height="0.50"/>"#,
            r#"<Circle diameter="0.50"/>"#,
            1,
        );
        antenna_check(&xml, "standard").unwrap();
        // A clear away from the declared point does not change object permission.
        let xml = annotated_antenna().replace(
            "</Step>",
            r#"
          <LayerFeature layerRef="F.Cu"><Set polarity="NEGATIVE"><Features>
            <Location x="169.0" y="-100.439392"/>
            <UserSpecial><Circle diameter="0.05"/></UserSpecial>
          </Features></Set></LayerFeature></Step>"#,
        );
        antenna_check(&xml, "standard").unwrap();
        let xml = annotated_antenna().replace(TIE, "");
        let report = antenna_check(&xml, "standard").unwrap();
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.subjects.iter().any(|s| s.role == "first_conductor")
                    && f.measurement.actual_mm() == Some(0.0))
        );
    }

    #[test]
    fn net_short_in_a_gap_does_not_authorize_nearby_copper() {
        let pdk = fixtures::pdk(
            "[[rules.copper.clearance]]\nid = \"clearance\"\nlimit = { minimum = \"0.15 mm\" }",
        );
        // The graphic ends at x=9. The pad starts at its centre minus 0.5.
        for (pad_x, short_x, status) in [
            ("9.5", "9", RuleStatus::Fail),
            ("9.5015", "9.00075", RuleStatus::Incomplete),
        ] {
            let board = BOARD.replace(
                r#"<Location x="9" y="0.5"/>"#,
                &format!(r#"<Location x="{pad_x}" y="0.5"/>"#),
            );
            let xml = board.replace(
                "</Step>",
                &format!(
                    r#"
              <LayerFeature layerRef="TOP"><Set><NetShort>
                <NetRef name="N4"/><NetRef name="N5"/>
                <Location x="{short_x}" y="0.5"/><LayerRef name="TOP"/>
              </NetShort></Set></LayerFeature></Step>"#
                ),
            );
            let report = fixtures::report(&xml, &pdk, crate::LayoutTarget::Board);
            assert_eq!(report.rules[0].status, status);
            if status == RuleStatus::Incomplete {
                assert!(
                    report.rules[0]
                        .skip_reason
                        .as_deref()
                        .unwrap()
                        .contains("contact")
                );
                assert!(run(&board).findings.iter().any(|finding| {
                    finding
                        .subjects
                        .iter()
                        .any(|s| s.net.as_deref() == Some("N5"))
                        && (finding.measurement.actual_mm().unwrap() - 0.0015).abs() < 1e-8
                }));
            } else {
                assert_eq!(report.findings.len(), 1, "only the N2/N3 gap remains");
            }
        }
    }

    #[test]
    fn net_short_matches_rounded_boundary_locations() {
        for (x, y, accepted) in [
            ("168.650000", "-100.439392", true),
            ("168.6499995", "-100.439392", true),
            ("168.649997", "-100.439392", false),
            ("168.6495", "-100.439392", false),
            ("168.6485", "-100.439392", false),
            // The fork's exporter chooses this pad/graphic corner.
            ("169.150", "-100.689392", true),
            ("169.1500005", "-100.6893925", true),
            ("169.150003", "-100.689395", false),
            ("169.1505", "-100.689892", false),
            ("169.1515", "-100.690892", false),
        ] {
            let xml = annotated_antenna()
                .replace(TIE, &TIE.replace("168.9", x).replace("-100.439392", y));
            for pdk in ["standard", "global"] {
                let result = antenna_check(&xml, pdk);
                if accepted {
                    let report = result.unwrap();
                    assert!(
                        report
                            .findings
                            .iter()
                            .all(|f| !f.subjects.iter().any(|s| s.role == "first_conductor"))
                    );
                } else {
                    assert!(result.unwrap_err().to_string().contains("contact"));
                }
            }
        }
    }

    #[test]
    fn net_ties_do_not_change_the_netless_copper_significance_threshold() {
        let pdk = fixtures::pdk(
            "[[rules.copper.clearance]]\nid = \"clearance\"\nlimit = { minimum = \"0.15 mm\" }",
        );
        let tie = r#"<Set><NetShort><NetRef name="N4"/><NetRef name="N5"/>
          <Location x="8.75" y="0.5"/><LayerRef name="TOP"/></NetShort></Set>"#;
        // Both rectangles bridge N2 and N3. Their areas straddle the normal
        // 1 µm² significance threshold, despite both having a long edge.
        for (height, status) in [
            (0.00001, RuleStatus::Fail),
            (0.00004, RuleStatus::Incomplete),
        ] {
            for declaration in ["", tie] {
                let xml = BOARD.replace("</Step>", &format!(r#"
                  <LayerFeature layerRef="TOP">
                    <Set geometryUsage="GRAPHIC"><Features><Location x="5" y="0.5"/>
                      <UserSpecial><Contour><Polygon>
                        <PolyBegin x="0" y="0"/><PolyStepSegment x="0.05" y="0"/>
                        <PolyStepSegment x="0.05" y="{height}"/><PolyStepSegment x="0" y="{height}"/>
                        <PolyStepSegment x="0" y="0"/>
                      </Polygon></Contour></UserSpecial>
                    </Features></Set>{declaration}
                  </LayerFeature></Step>"#));
                let report = fixtures::report(&xml, &pdk, crate::LayoutTarget::Board);
                assert_eq!(
                    report.rules[0].status,
                    status,
                    "height {height}, tie {}: {:?}",
                    !declaration.is_empty(),
                    report.rules[0]
                );
                if status == RuleStatus::Incomplete {
                    assert!(
                        report.rules[0]
                            .skip_reason
                            .as_deref()
                            .unwrap()
                            .contains("without net attribution")
                    );
                } else {
                    // The N2/N3 gap remains; the N4/N5 short is exempt only
                    // when declared. The sliver contributes neither.
                    assert_eq!(
                        report.findings.len(),
                        if declaration.is_empty() { 2 } else { 1 }
                    );
                }
            }
        }
    }

    #[test]
    fn antenna_feed_arc_has_the_same_permission_as_its_narrower_trace() {
        // The saved board's 0.26 mm arc ends in a 0.20 mm trace entering the
        // tied pad. Both can approach the entire declared graphic.
        let xml = annotated_antenna().replace("</Step>", r#"
          <LayerFeature layerRef="F.Cu"><Set net="WIFI.RF_ANT"><Features><UserSpecial>
            <Line startX="168.850" startY="-100.439392" endX="168.498427" endY="-100.439392">
              <LineDesc lineWidth="0.20" lineEnd="ROUND"/>
            </Line>
            <Arc startX="167.084213" startY="-101.025179" endX="168.498427" endY="-100.439392" centerX="168.49840" centerY="-102.43940" clockwise="true">
              <LineDesc lineWidth="0.260" lineEnd="ROUND"/>
            </Arc>
          </UserSpecial></Features></Set></LayerFeature></Step>"#);
        for pdk in ["standard", "global"] {
            let report = antenna_check(&xml, pdk).unwrap();
            assert!(
                report
                    .findings
                    .iter()
                    .all(|f| !f.subjects.iter().any(|s| s.role == "first_conductor")),
                "{pdk}: unexpected electrical clearance: {:?}",
                report.findings
            );
        }
    }

    #[test]
    fn ignores_same_net_notches_but_reports_distinct_gaps_and_overlaps() {
        let results = run(BOARD);

        assert_eq!(results.findings.len(), 2);
        let pairs = results
            .findings
            .iter()
            .map(|finding| {
                let mut pair = finding
                    .subjects
                    .iter()
                    .map(|subject| subject.net.clone().unwrap())
                    .collect::<Vec<_>>();
                pair.sort();
                pair
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            pairs,
            BTreeSet::from([
                vec!["N2".to_owned(), "N3".to_owned()],
                vec!["N4".to_owned(), "N5".to_owned()],
            ])
        );
        assert!(results.findings.iter().all(|finding| {
            finding
                .subjects
                .iter()
                .all(|subject| subject.net.as_deref() != Some("N1"))
        }));
        let actual = results
            .findings
            .iter()
            .map(|finding| finding.measurement.actual_mm().unwrap())
            .collect::<Vec<_>>();
        assert!(actual.iter().any(|value| value.abs() < 1e-9));
        assert!(actual.iter().any(|value| (value - 0.05).abs() < 1e-9));
    }

    #[test]
    fn netless_functional_copper_belongs_to_the_one_net_it_touches() {
        let with = |shape: String| {
            run(&BOARD.replace(
                "</LayerFeature>",
                &format!(
                    r#"<Set geometryUsage="GRAPHIC"><Features>{shape}</Features></Set></LayerFeature>"#
                ),
            ))
        };
        let pairs = |results: &checks::Results| {
            let mut pairs = results
                .findings
                .iter()
                .map(|finding| {
                    let mut pair = finding
                        .subjects
                        .iter()
                        .map(|subject| subject.net.clone().unwrap_or(subject.kind.to_owned()))
                        .collect::<Vec<_>>();
                    pair.sort();
                    let mm = finding.measurement.actual_mm().unwrap();
                    (pair, (mm * 1000.0).round() / 1000.0)
                })
                .collect::<Vec<_>>();
            pairs.sort_by(|left, right| left.partial_cmp(right).unwrap());
            pairs
        };
        let pair =
            |first: &str, second: &str, mm: f64| (vec![first.to_owned(), second.to_owned()], mm);
        let base = [pair("N2", "N3", 0.05), pair("N4", "N5", 0.0)];

        // Copper touching only N2 is N2's.
        let joined = with(rect(2.1, 0.0, 4.0, 1.0));
        assert_eq!(joined.rules[0].status, RuleStatus::Fail);
        assert_eq!(
            pairs(&joined),
            [pair("N1", "N2", 0.1), base[0].clone(), base[1].clone()]
        );
        // Unless a drill crosses it, even with no hole rules.
        let drilled = run(&BOARD
            .replace(
                r#"<Layer name="TOP""#,
                r#"<Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"/><Layer name="TOP""#,
            )
            .replace(
                "</LayerFeature>",
                &format!(
                    r#"<Set geometryUsage="GRAPHIC"><Features>{}</Features></Set></LayerFeature>
                    <LayerFeature layerRef="DRILL"><Set><Hole name="V1" diameter="0.3" platingStatus="VIA" plusTol="0" minusTol="0" x="3" y="0.5"/></Set></LayerFeature>"#,
                    rect(2.1, 0.0, 4.0, 1.0)
                ),
            ));
        assert_eq!(drilled.rules[0].status, RuleStatus::Incomplete);
        // Copper touching nothing is its own conductor.
        let alone = with(rect(6.1, 0.0, 7.0, 1.0));
        assert_eq!(alone.rules[0].status, RuleStatus::Fail);
        let unattributed = "unattributed_copper";
        assert_eq!(
            pairs(&alone),
            [
                base[0].clone(),
                pair("N3", unattributed, 0.05),
                base[1].clone()
            ]
        );
        // Copper bridging N2 and N3 belongs to neither.
        let bridge = with(rect(4.5, 0.25, 5.5, 0.75));
        let rule = &bridge.rules[0];
        assert_eq!(rule.status, RuleStatus::Incomplete);
        assert!(rule.blocks_verdict());
        assert!(
            rule.skip_reason
                .as_deref()
                .unwrap()
                .contains("final functional copper without net attribution")
        );
    }

    #[test]
    fn checks_netless_pads_as_isolated_copper() {
        let xml = BOARD.replace(
            "</Step>",
            r#"<LayerFeature layerRef="TOP"><Set>
          <Pad padstackDefRef="padstack"><Location x="3.85" y="0.5"/><PinRef componentRef="FID1" pin="PAD0"/></Pad>
        </Set></LayerFeature>
        <LayerFeature layerRef="TOP"><Set>
          <Pad padstackDefRef="padstack"><Location x="3.65" y="0.5"/><PinRef componentRef="FID2" pin="PAD0"/></Pad>
        </Set></LayerFeature>
      </Step>"#,
        );

        let results = run(&xml);

        assert_eq!(results.findings.len(), 4);
        assert_eq!(
            results
                .findings
                .iter()
                .filter(|finding| {
                    finding
                        .subjects
                        .iter()
                        .any(|subject| subject.name.as_deref() == Some("isolated pad"))
                })
                .count(),
            2
        );
    }
}
