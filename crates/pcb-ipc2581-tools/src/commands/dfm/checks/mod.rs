mod annular_ring;
mod board_property;
pub(super) use board_property::stackup_template;
mod copper_clearance;
mod drilled_board_edge_clearance;
mod hole_clearance;
mod hole_pair_clearance;
mod linework_clearance;
pub(super) mod thin_regions;

use std::collections::{HashMap, HashSet};

use ipc2581::Symbol;
use pcb_ir::dialects::assembly::LayoutOccurrenceId;
use pcb_ir::dialects::ipc::ArtworkScope;
use pcb_ir::geom::dfm::{COMPARISON_EPSILON_MM, Distance};
use pcb_ir::geom::region::PaintComposer;
use pcb_ir::geom::{BBox, ContourSet, Point, Polarity, Resolution};
use sha2::{Digest, Sha256};

use super::design::{
    ConductorId, ConductorKind, CopperConductor, Design, DrillMeta, Hole, HoleClass, Land, Slot,
};
use super::pdk::SlotPlating;
use super::report::{
    DrillSpan, Evidence, Finding, LayerRef, Location, Measurement, MeasurementKind, ReportPoint,
    RuleResult, RuleStatus, Severity, Site, SourceLocator, Subject, Unresolved, Witness,
};
use super::rules::{
    Comparison, CopperUse, Linework, Pools, Rule, RuleKind, required_tier, slot_label,
};

macro_rules! rec {
    ($($(#[$m:meta])* $vis:vis struct $name:ident $(<$lt:lifetime>)? { $($(#[$fm:meta])* $fvis:vis $f:ident : $t:ty),* $(,)? })+) => {
        $($(#[$m])* $vis struct $name $(<$lt>)? { $($(#[$fm])* $fvis $f: $t),* })+
    };
}

rec! {
    #[derive(Default)] pub(super) struct Results { pub(super) rules: Vec<RuleResult>, pub(super) frames: Vec<(u32, Vec<u32>)>, pub(super) findings: Vec<Finding> }
    struct Measured { distance: Distance, bbox: BBox, layers: Vec<LayerRef>, subjects: Vec<Subject>, sites: Vec<MeasuredSite> }
    struct MeasuredSite { distance: Distance, bbox: BBox, layers: Vec<LayerRef>, subjects: Vec<Subject>, evidence: Vec<Evidence>, measurement_kind: MeasurementKind, note: Option<String> }
    struct Evaluation { checked: usize, measured: Vec<Measured> }
    #[derive(Default)] pub(super) struct DirectEvaluation { pub checked: usize, pub findings: Vec<(Option<Vec<u32>>, Finding)>, pub assumptions: Vec<String>, pub unjudged: Option<(RuleStatus, String)> }
    pub(super) struct Ownership<'a> { step: Option<Symbol>, instance: Option<u32>, nets: Vec<Symbol>, lands: Vec<pcb_ir::dialects::physical::LandId>, drilled: Drilled<'a> }
    #[derive(serde::Serialize)] struct StableSubject<'a> { role: &'static str, kind: &'static str, reference_designator: &'a Option<String>, pin: &'a Option<String>, net: &'a Option<String>, source: Option<StableSource<'a>>, drill_span: &'a Option<DrillSpan>, #[serde(skip_serializing_if = "Option::is_none")] anchor: Option<[i64; 2]> }
    #[derive(serde::Serialize)] struct StableSource<'a> { step: &'a Option<String>, layer: &'a Option<String>, instance_index: Option<u32> }
}

impl MeasuredSite {
    fn new(
        distance: Distance,
        bbox: BBox,
        layers: Vec<LayerRef>,
        evidence: Vec<Evidence>,
        measurement_kind: MeasurementKind,
    ) -> Self {
        Self {
            distance,
            bbox,
            layers,
            evidence,
            measurement_kind,
            subjects: Vec::new(),
            note: None,
        }
    }
}

enum RuleEvaluation {
    Distance(Vec<(Option<Vec<u32>>, Evaluation)>),
    Direct(DirectEvaluation),
}

impl From<Evaluation> for RuleEvaluation {
    fn from(evaluation: Evaluation) -> Self {
        Self::Distance(vec![(None, evaluation)])
    }
}

pub(super) fn run(rules: &[Rule], designs: &[Design]) -> anyhow::Result<Results> {
    let base_frames: Vec<(u32, Vec<u32>)> = designs
        .iter()
        .enumerate()
        .map(|(i, d)| (i as u32, (0..d.placements.len() as u32).collect()))
        .collect();

    let mut thin_jobs = HashSet::new();
    for (di, d) in designs.iter().enumerate() {
        for r in rules.iter().filter(|r| unevaluated(r, d).is_none()) {
            if let RuleKind::CopperFeatureWidth(cu) = r.kind {
                let bits = r.limit.length().millimeters().to_bits();
                for l in d.copper_layers.iter().filter(|l| {
                    r.conditions.applies_to_layer(l)
                        && (cu != CopperUse::Text || l.conductors.iter().any(|c| c.id.is_text()))
                }) {
                    thin_jobs.insert((di, thin_regions::canonical_layer(d, l), bits));
                }
            }
        }
    }
    super::par_into_map(thin_jobs.into_iter().collect(), |(di, ci, bits)| {
        let d = &designs[di];
        let _ = thin_regions::cached_layer_thin(d, &d.copper_layers[ci], f64::from_bits(bits));
    });

    let per_rule = super::par_map(rules, |rule| {
        let mut result = RuleResult::new(rule);
        let mut local_frames = base_frames.clone();
        let mut local_findings = Vec::new();
        let mut incomplete = Vec::new();
        let mut not_applicable = None;
        for (index, design) in designs.iter().enumerate() {
            let reason = unevaluated(rule, design).or_else(|| {
                judge_in(
                    rule,
                    rules,
                    (index as u32, design),
                    &mut result,
                    &mut local_frames,
                    &mut local_findings,
                )
                .unwrap_or_else(|e| Some((RuleStatus::Incomplete, format!("{e:#}"))))
            });
            match reason {
                Some((RuleStatus::Incomplete, r)) if !incomplete.contains(&r) => incomplete.push(r),
                Some((RuleStatus::NotApplicable, r)) => {
                    not_applicable.get_or_insert(r);
                }
                _ => {}
            }
        }
        if !incomplete.is_empty() {
            result.leave_unevaluated(RuleStatus::Incomplete, incomplete.join("; "));
        } else if result.checked == 0 {
            result.leave_unevaluated(
                RuleStatus::NotApplicable,
                not_applicable.unwrap_or_else(|| {
                    format!(
                        "no measurable {} subjects in the selected layout target",
                        rule.kind.semantics().subject
                    )
                }),
            );
        }
        (result, local_frames, local_findings)
    });

    let mut results = Results {
        frames: base_frames,
        ..Results::default()
    };
    let base_len = designs.len();
    for (mut result, local_frames, mut local_findings) in per_rule {
        if local_frames.len() > base_len {
            let mut map: Vec<u32> = (0..base_len as u32).collect();
            for (design, placements) in local_frames.into_iter().skip(base_len) {
                map.push(frame_at(&mut results.frames, design, Some(placements)));
            }
            for f in &mut local_findings {
                f.frame = map[f.frame as usize];
            }
            for u in &mut result.unresolved {
                u.frame = map[u.frame as usize];
            }
        }
        results.rules.push(result);
        results.findings.extend(local_findings);
    }
    results.rules = report_uncovered(rules, std::mem::take(&mut results.rules), designs);
    let count = |findings: &[Finding]| {
        let mut per_rule: HashMap<String, usize> = HashMap::new();
        for f in findings {
            *per_rule.entry(f.rule_id.clone()).or_default() += 1;
        }
        per_rule
    };
    let violations = count(&results.findings);
    drop_preferred_repeats(&mut results.findings);
    #[cfg(test)]
    for finding in &results.findings {
        assert_eq!(
            !finding.sites.is_empty(),
            matches!(
                finding.measurement,
                Measurement::Distance { .. } | Measurement::Ratio { .. }
            ),
            "finding {} violates the spatial-site contract",
            finding.rule_id,
        );
    }
    assign_ids(&mut results.findings);
    let reported = count(&results.findings);
    for result in &mut results.rules {
        result.finish(
            violations.get(&result.id).copied().unwrap_or(0),
            reported.get(&result.id).copied().unwrap_or(0),
        );
    }
    Ok(results)
}

fn frame_at(frames: &mut Vec<(u32, Vec<u32>)>, design: u32, placements: Option<Vec<u32>>) -> u32 {
    let Some(placements) = placements else {
        return design;
    };
    frames
        .iter()
        .position(|f| (f.0, &f.1) == (design, &placements))
        .unwrap_or_else(|| {
            frames.push((design, placements));
            frames.len() - 1
        }) as u32
}

pub(super) fn make_finding(
    rule: &Rule,
    frame: u32,
    message: String,
    measurement: Measurement,
) -> Finding {
    Finding {
        id: String::new(),
        rule_id: rule.id.clone(),
        severity: rule.severity,
        message,
        measurement,
        location: Location::default(),
        layers: Vec::new(),
        subjects: Vec::new(),
        sites: Vec::new(),
        frame,
    }
}

fn push_assumptions(dst: &mut Vec<String>, src: Vec<String>) {
    for a in src {
        if !dst.contains(&a) {
            dst.push(a);
        }
    }
}

fn judge_in(
    rule: &Rule,
    rules: &[Rule],
    (index, design): (u32, &Design),
    result: &mut RuleResult,
    frames: &mut Vec<(u32, Vec<u32>)>,
    findings: &mut Vec<Finding>,
) -> anyhow::Result<Option<(RuleStatus, String)>> {
    match evaluate(rule, rules, design)? {
        RuleEvaluation::Distance(evals) => {
            debug_assert_eq!(rule.comparison, Comparison::Minimum);
            let limit = rule.limit.length().millimeters();
            for (placements, ev) in evals {
                let frame = frame_at(frames, index, placements);
                for m in ev.measured {
                    match judge(&m.distance, limit) {
                        Judgement::Violates => findings.push(distance_finding(rule, frame, m)),
                        Judgement::Unresolved => result.unresolved.push(Unresolved {
                            frame,
                            actual_mm: m.distance.mm,
                            uncertainty_mm: m.distance.uncertainty_mm,
                            point: m.distance.midpoint().into(),
                            layers: m.layers.into_iter().map(|l| l.name).collect(),
                        }),
                        Judgement::Meets => {}
                    }
                }
                result.checked += ev.checked * frames[frame as usize].1.len();
            }
        }
        RuleEvaluation::Direct(ev) => {
            push_assumptions(&mut result.assumptions, ev.assumptions);
            if let Some(unjudged) = ev.unjudged {
                return Ok(Some(unjudged));
            }
            for (placements, mut f) in ev.findings {
                f.frame = frame_at(frames, index, placements);
                findings.push(f);
            }
            result.checked += ev.checked;
        }
    }
    Ok(None)
}

#[derive(PartialEq)]
enum Judgement {
    Meets,
    Unresolved,
    Violates,
}

fn judge(distance: &Distance, limit_mm: f64) -> Judgement {
    let limit_mm = limit_mm - COMPARISON_EPSILON_MM;
    if distance.certainly_below(limit_mm) {
        Judgement::Violates
    } else if distance.mm < limit_mm {
        Judgement::Unresolved
    } else {
        Judgement::Meets
    }
}

fn violates(distance: &Distance, limit_mm: f64) -> bool {
    judge(distance, limit_mm) == Judgement::Violates
}

fn exceeds(thickness_mm: f64, diameter_mm: f64, maximum: f64) -> bool {
    thickness_mm > maximum * diameter_mm + COMPARISON_EPSILON_MM
}

fn unevaluated(rule: &Rule, design: &Design) -> Option<(RuleStatus, String)> {
    let pools = rule.pools(!design.imported.stackups.is_empty());
    let blocked = |pools: Pools| {
        let reasons: Vec<_> = design
            .blockers
            .iter()
            .filter(|(p, _)| p.intersects(pools))
            .map(|(_, r)| r.as_str())
            .collect();
        (!reasons.is_empty()).then(|| (RuleStatus::Incomplete, reasons.join("; ")))
    };
    if pools.intersects(Pools::STACKUP)
        && let Some(b) = blocked(Pools::STACKUP)
    {
        return Some(b);
    }
    if !rule.conditions.applies_to_design(design) {
        return Some((
            RuleStatus::NotApplicable,
            "rule conditions do not apply to this stackup".to_owned(),
        ));
    }
    if let Some(b) = blocked(pools)
        .or_else(|| unresolved_span(rule, design).map(|r| (RuleStatus::Incomplete, r)))
    {
        return Some(b);
    }
    let layers = (pools.intersects(Pools::COPPER)
        && design
            .copper_layers
            .iter()
            .all(|l| !rule.conditions.applies_to_layer(l)))
    .then_some("applicable copper layers")
    .or_else(|| {
        (pools.intersects(Pools::MASKS) && design.mask_layers.is_empty())
            .then_some("soldermask layers")
    })
    .map(|what| format!("no {what} in the selected layout target"));
    missing_subjects(rule.kind, design)
        .or(layers)
        .map(|r| (RuleStatus::NotApplicable, r))
}

fn report_uncovered(
    rules: &[Rule],
    results: Vec<RuleResult>,
    designs: &[Design],
) -> Vec<RuleResult> {
    let design = &designs[0];
    let mut results = results.into_iter();
    rules
        .chunk_by(|l, r| l.authored_id == r.authored_id)
        .flat_map(|cases| {
            let mut reported: Vec<_> = results.by_ref().take(cases.len()).collect();
            let decidable = reported
                .iter()
                .all(|r| !matches!(r.status, RuleStatus::Incomplete))
                && designs
                    .iter()
                    .any(|d| missing_subjects(cases[0].kind, d).is_none());
            if let Some(reason) = decidable.then(|| uncovered(cases, design)).flatten() {
                let tier = cases
                    .iter()
                    .min_by_key(|c| c.severity != Severity::Error)
                    .expect("an authored rule lowers to at least one rule");
                let mut r = RuleResult::new(&Rule {
                    id: tier.authored_id.clone(),
                    ..tier.clone()
                });
                r.leave_unevaluated(RuleStatus::Incomplete, reason);
                reported.push(r);
            }
            reported
        })
        .collect()
}

fn uncovered(cases: &[Rule], design: &Design) -> Option<String> {
    let applicable: Vec<_> = cases
        .iter()
        .filter(|c| c.conditions.applies_to_design(design))
        .collect();
    if applicable.is_empty() {
        let layers = design.stackup.as_ref().map_or(0, |s| s.copper_layers.len());
        return Some(format!(
            "no case applies to a design with {layers} copper layer(s)"
        ));
    }
    if !cases[0].kind.semantics().pools.intersects(Pools::COPPER) {
        return None;
    }
    let layers: Vec<_> = design
        .copper_layers
        .iter()
        .filter(|l| applicable.iter().all(|c| !c.conditions.applies_to_layer(l)))
        .map(|l| {
            let pos = super::rules::position_label(l.position);
            match l.copper_weight_oz {
                Some(w) => format!("'{}' ({pos}, {w:.2} oz)", l.layer.name),
                None => format!("'{}' ({pos})", l.layer.name),
            }
        })
        .collect();
    (!layers.is_empty())
        .then(|| format!("no case applies to copper layer(s) {}", layers.join(", ")))
}

fn missing_subjects(kind: RuleKind, design: &Design) -> Option<String> {
    use RuleKind as K;
    let what = match kind {
        K::AssemblyDiagnostic(_) => design
            .components
            .is_empty()
            .then(|| "assembly components".into()),
        K::CopperLayerCount
        | K::CopperLayerParity
        | K::CopperWeight(_)
        | K::BoardThickness
        | K::DielectricGaps
        | K::SurfaceFinish
        | K::SoldermaskColor
        | K::BoardSize
        | K::BoardOutline => {
            (design.placements[0] != LayoutOccurrenceId::Root).then(|| "stackup".into())
        }
        K::BoardArrayPairClearance if design.scope != ArtworkScope::ArrayFlattened => {
            return Some("board-array spacing requires --layout-target board-array".into());
        }
        K::BoardArrayPairClearance => (design.board_arrays.len() < 2)
            .then(|| "two or more direct board-array instances".into()),
        K::HoleDiameter(c)
        | K::HoleAspectRatio(c)
        | K::AnnularRing(c)
        | K::HoleToBoardEdgeClearance(c) => design
            .holes
            .iter()
            .all(|h| h.class != c)
            .then(|| format!("{} holes", c.label())),
        K::HoleToCopperClearance(c) => design
            .holes
            .iter()
            .all(|h| h.class.against_neighbours() != c)
            .then(|| format!("{} holes", c.label())),
        K::HolePairClearance(a, b) => (!has_hole_pair(design, a, b))
            .then(|| format!("an eligible {}-to-{} hole pair", a.label(), b.label())),
        K::PlatedSlotEnclosure => design
            .slots
            .iter()
            .all(|s| !slot_matches(s.plating, SlotPlating::Plated))
            .then(|| "plated routed slots".into()),
        K::SlotWidth(p) | K::SlotToCopperClearance(p) | K::SlotToBoardEdgeClearance(p) => design
            .slots
            .iter()
            .all(|s| !slot_matches(s.plating, p))
            .then(|| format!("{} routed slots", slot_label(p))),
        K::LineworkToCopperClearance(Linework::VScore) => (design.scores.is_empty()
            && design.inherited_scores.is_empty())
        .then(|| "V-score centerlines".into()),
        K::LineworkToCopperClearance(Linework::BoardEdge) => design
            .board_outlines
            .iter()
            .all(|o| !o.is_board())
            .then(|| "board profile outlines".into()),
        K::DrillSpans => design
            .partial_spans
            .is_empty()
            .then(|| "blind or buried holes or slots".into()),
        K::CopperFeatureWidth(_) | K::CopperClearance(_) | K::SoldermaskWeb => None,
    };
    what.map(|w| format!("no {w} in the selected layout target"))
}

fn unresolved_span(rule: &Rule, design: &Design) -> Option<String> {
    let unresolved = |span: &DrillSpan| {
        span.interpretation == "assumed_whole_stack"
            && design
                .copper_layers
                .iter()
                .enumerate()
                .any(|(i, l)| span.contains_copper(i) && rule.conditions.applies_to_layer(l))
    };
    match rule.kind {
        RuleKind::HoleToCopperClearance(class) => design
            .holes
            .iter()
            .find(|h| {
                h.class.against_neighbours() == class
                    && h.branch.is_none()
                    && unresolved(&h.drill_span)
            })
            .map(|h| {
                format!(
                    "{} hole on layer '{}' at ({:.6}, {:.6}) has no resolvable drill span",
                    h.class.label(),
                    h.layer.name,
                    h.center.x,
                    h.center.y
                )
            }),
        RuleKind::SlotToCopperClearance(_) | RuleKind::PlatedSlotEnclosure => {
            let expected = match rule.kind {
                RuleKind::SlotToCopperClearance(p) => p,
                _ => SlotPlating::Plated,
            };
            design
                .slots
                .iter()
                .find(|s| {
                    slot_matches(s.plating, expected)
                        && s.branch.is_none()
                        && unresolved(&s.drill_span)
                })
                .map(|s| {
                    format!(
                        "routed slot on layer '{}' has no resolvable drill span",
                        s.layer.name
                    )
                })
        }
        _ => None,
    }
}

fn evaluate(rule: &Rule, rules: &[Rule], design: &Design) -> anyhow::Result<RuleEvaluation> {
    use RuleKind as K;
    let lim = || rule.limit.length().millimeters();
    let c = &rule.conditions;
    Ok(match rule.kind {
        K::AssemblyDiagnostic(d) => {
            RuleEvaluation::Direct(board_property::assembly(rule, d, design))
        }
        K::HoleDiameter(cls) => {
            let (limit_mm, holes) = (lim(), holes_of_class(design, cls));
            let measured = holes
                .iter()
                .map(|(_, h)| {
                    let r = Point::new(h.diameter_mm / 2.0, 0.0);
                    let d = Distance::exact(h.diameter_mm, h.center - r, h.center + r);
                    let sb = BBox::from_point(h.center).expand(h.diameter_mm.max(limit_mm) / 2.0);
                    let ev = vec![
                        Evidence::circle("drilled_hole", h.center, h.diameter_mm),
                        Evidence::circle("required_hole_diameter", h.center, limit_mm),
                    ];
                    Measured {
                        distance: d,
                        bbox: h.bbox,
                        layers: vec![h.layer.clone()],
                        subjects: vec![hole_subject(design, h, "offender")],
                        sites: vec![MeasuredSite::new(
                            d,
                            sb,
                            vec![h.layer.clone()],
                            ev,
                            MeasurementKind::Diameter,
                        )],
                    }
                })
                .collect();
            Evaluation {
                checked: holes.len(),
                measured,
            }
            .into()
        }
        K::HoleAspectRatio(cls) => RuleEvaluation::Direct(hole_aspect_ratio(rule, cls, design)),
        K::SlotWidth(p) => thin_regions::slot_width(lim(), p, design)?.into(),
        K::HolePairClearance(a, b) => hole_pair_clearance::evaluate(lim(), a, b, design)?.into(),
        K::HoleToBoardEdgeClearance(cls) => {
            drilled_board_edge_clearance::evaluate_holes(lim(), cls, design)?.into()
        }
        K::SlotToBoardEdgeClearance(p) => {
            drilled_board_edge_clearance::evaluate_slots(lim(), p, design)?.into()
        }
        K::AnnularRing(cls) => {
            let req = required_tier(&rule.id)
                .filter(|id| required_tier(id).is_none())
                .and_then(|id| {
                    rules.iter().find(|r| {
                        r.id == id
                            && r.kind == rule.kind
                            && r.conditions == *c
                            && r.limit.length().millimeters() <= lim()
                            && unevaluated(r, design).is_none()
                    })
                })
                .map(|r| r.limit.length().millimeters());
            annular_ring::evaluate(lim(), req, cls, c, design)?.into()
        }
        K::PlatedSlotEnclosure => annular_ring::plated_slot_enclosure(lim(), c, design)?.into(),
        K::HoleToCopperClearance(cls) => {
            hole_clearance::evaluate_holes(lim(), cls, c, design)?.into()
        }
        K::SlotToCopperClearance(p) => hole_clearance::evaluate_slots(lim(), p, c, design)?.into(),
        K::LineworkToCopperClearance(lw) => {
            RuleEvaluation::Distance(linework_clearance::evaluate(lim(), lw, c, design)?)
        }
        K::BoardArrayPairClearance => {
            linework_clearance::board_array_spacing(lim(), design)?.into()
        }
        K::CopperFeatureWidth(cu) => {
            thin_regions::copper_feature_width(lim(), cu, c, design)?.into()
        }
        K::CopperClearance(cu) => copper_clearance::evaluate(lim(), cu, c, design)?.into(),
        K::SoldermaskWeb => thin_regions::soldermask_web(lim(), design)?.into(),
        K::BoardOutline => RuleEvaluation::Direct(board_property::outline(rule, design)),
        K::CopperLayerCount
        | K::CopperLayerParity
        | K::CopperWeight(_)
        | K::BoardThickness
        | K::DielectricGaps
        | K::SurfaceFinish
        | K::SoldermaskColor
        | K::BoardSize
        | K::DrillSpans => RuleEvaluation::Direct(board_property::evaluate(rule, design)),
    })
}

fn hole_aspect_ratio(rule: &Rule, class: HoleClass, design: &Design) -> DirectEvaluation {
    debug_assert_eq!(rule.comparison, Comparison::Maximum);
    let holes = holes_of_class(design, class);
    let stackup = design
        .stackup
        .as_ref()
        .expect("hole aspect-ratio rules request stackup");
    let (max, qlabel) = (rule.limit.ratio(), rule.kind.semantics().quantity_label);
    let mut ev = DirectEvaluation {
        checked: holes.len() * design.placements.len(),
        ..DirectEvaluation::default()
    };
    let fail = |hole: &Hole, reason: String, assumptions| DirectEvaluation {
        assumptions,
        unjudged: Some((
            RuleStatus::Incomplete,
            format!(
                "incomplete physical thickness data for {} hole at ({:.6}, {:.6}): {reason}",
                class.label(),
                hole.center.x,
                hole.center.y
            ),
        )),
        ..DirectEvaluation::default()
    };
    for &(_, hole) in &holes {
        let (th, src) = match stackup.span_thickness(&hole.drill_span) {
            Ok(t) => t,
            Err(r) if hole.drill_span.interpretation == "declared_through_board" => {
                let Some(def) = rule.conditions.assumed_board_thickness.as_ref() else {
                    return fail(hole, r, ev.assumptions);
                };
                if ev.assumptions.is_empty() {
                    ev.assumptions.push(format!(
                        "IPC-2581 through-hole thickness is incomplete ({r}); used selected profile defaults.board_thickness = '{}'.",
                        def.original()
                    ));
                }
                (def.millimeters(), "profile_default_board_thickness")
            }
            Err(r) => return fail(hole, r, ev.assumptions),
        };
        let ratio = th / hole.diameter_mm;
        if !(ratio.is_finite() && ratio > 0.0) {
            return fail(
                hole,
                "computed ratio is not positive and finite".into(),
                ev.assumptions,
            );
        }
        if !exceeds(th, hole.diameter_mm, max) {
            continue;
        }
        let meas = Measurement::maximum_ratio(ratio, max, th, hole.diameter_mm, src);
        let (layers, subjects) = (
            vec![hole.layer.clone()],
            vec![hole_subject(design, hole, "offender")],
        );
        let site = Site {
            id: String::new(),
            measurement: meas.clone(),
            measurement_kind: MeasurementKind::AspectRatio,
            uncertainty_mm: 0.0,
            witnesses: Vec::new(),
            bounding_box: hole.bbox.into(),
            layers: layers.clone(),
            subjects: subjects.clone(),
            evidence: vec![Evidence::circle(
                "drilled_hole",
                hole.center,
                hole.diameter_mm,
            )],
            note: Some(format!(
                "Aspect ratio uses {th:.6} mm drilled-span thickness from {src} and {:.6} mm finished circular hole diameter.",
                hole.diameter_mm
            )),
        };
        let mut f = make_finding(
            rule,
            0,
            format!(
                "{qlabel} is {ratio:.6} ({th:.6} mm drilled span / {:.6} mm finished diameter); the PDK permits at most {max:.6}; thickness source is {src}",
                hole.diameter_mm
            ),
            meas,
        );
        f.location = Location {
            point: Some(hole.center.into()),
            bounding_box: Some(hole.bbox.into()),
        };
        f.layers = layers;
        f.subjects = subjects;
        f.sites = vec![site];
        ev.findings.push((None, f));
    }
    ev
}

pub(super) fn slot_matches(
    actual: pcb_ir::dialects::ipc::PlatingKind,
    expected: SlotPlating,
) -> bool {
    use pcb_ir::dialects::ipc::PlatingKind;
    matches!(
        (actual, expected),
        (PlatingKind::Plated, SlotPlating::Plated)
            | (PlatingKind::NonPlated, SlotPlating::Nonplated)
    )
}

fn has_hole_pair(design: &Design, first: HoleClass, second: HoleClass) -> bool {
    let count = |cls| {
        design
            .holes
            .iter()
            .filter(|h| h.class.against_neighbours() == cls)
            .take(2)
            .count()
    };
    if first == second {
        count(first) == 2
    } else {
        count(first) > 0 && count(second) > 0
    }
}

fn distance_finding(rule: &Rule, frame: u32, measured: Measured) -> Finding {
    let limit = rule.limit.length().millimeters();
    let semantics = rule.kind.semantics();
    let [first_role, second_role] = semantics
        .witness_roles
        .expect("distance-valued rules define witness roles");
    let distance = measured.distance;
    let sites = measured
        .sites
        .into_iter()
        .filter(|s| violates(&s.distance, limit))
        .map(|s| Site {
            id: String::new(),
            measurement: Measurement::minimum_distance(s.distance.mm, limit),
            measurement_kind: s.measurement_kind,
            uncertainty_mm: s.distance.uncertainty_mm,
            witnesses: vec![
                Witness::new(first_role, s.distance.first),
                Witness::new(second_role, s.distance.second),
            ],
            bounding_box: s.bbox.into(),
            layers: s.layers,
            subjects: if s.subjects.is_empty() {
                measured.subjects.clone()
            } else {
                s.subjects
            },
            evidence: s.evidence,
            note: s.note,
        })
        .collect();
    let on_layers = if measured.layers.is_empty() {
        String::new()
    } else {
        format!(
            " on {}",
            measured
                .layers
                .iter()
                .map(|l| l.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let mut f = make_finding(
        rule,
        frame,
        format!(
            "{} is {:.6} mm{on_layers}; the PDK requires at least {limit:.6} mm",
            semantics.quantity_label, distance.mm
        ),
        Measurement::minimum_distance(distance.mm, limit),
    );
    f.location = Location {
        point: Some(distance.midpoint().into()),
        bounding_box: Some(measured.bbox.into()),
    };
    f.layers = measured.layers;
    f.subjects = measured.subjects;
    f.sites = sites;
    f
}

/// `conductor`'s copper without those of `lands` that belong to it, or
/// `None` when none does. A land is cut from its own conductor only, so
/// another owner's copper under it is still measured.
/// When `window` is supplied, only queries confined to it are valid.
pub(super) fn without_own_lands<'a>(
    conductor: &CopperConductor,
    lands: impl IntoIterator<Item = &'a Land>,
    resolution: Resolution,
    window: Option<BBox>,
) -> anyhow::Result<Option<ContourSet>> {
    let mut own = lands
        .into_iter()
        .filter(|land| match (conductor.id.instance, conductor.id.kind) {
            (None, ConductorKind::Net(net, None)) => {
                conductor.id.step == land.step && land.net == Some(net)
            }
            (None, ConductorKind::Isolated(occ)) => occ == land.id.0,
            _ => false,
        })
        .filter_map(|land| land.image.as_ref())
        .peekable();
    if own.peek().is_none() {
        return Ok(None);
    }
    let mut composer = PaintComposer::new(resolution);
    let dark = match window {
        Some(window) => conductor
            .image
            .clip_to_bbox(window.expand(0.01), conductor.boundary()),
        None => conductor.image.clone(),
    };
    composer.push(Polarity::Dark, dark);
    for land in own {
        composer.push(Polarity::Clear, land.clone());
    }
    Ok(Some(composer.finish()?))
}

#[derive(Clone, Copy)]
pub(super) enum Drilled<'a> {
    Disk { center: Point, radius_mm: f64 },
    Outline(&'a ContourSet),
}

impl Drilled<'_> {
    fn within(self, copper: &ContourSet) -> anyhow::Result<bool> {
        Ok(match self {
            Self::Disk { center, radius_mm } => {
                copper.contains_point(center)
                    && copper
                        .prepare_query()
                        .nearest_within(center, radius_mm)
                        .is_none()
            }
            Self::Outline(outline) => {
                copper.bbox.intersects(outline.bbox) && outline.difference(copper)?.is_empty()
            }
        })
    }
}

impl<'a> Ownership<'a> {
    pub(super) fn of(
        design: &Design,
        meta: &DrillMeta,
        links: &[super::design::HoleLand],
        drilled: Drilled<'a>,
    ) -> anyhow::Result<Self> {
        let mut lands = Vec::new();
        for pad in links.chunk_by(|a, b| a.0 == b.0) {
            let pad = pad
                .iter()
                .map(|&(ci, li)| &design.copper_layers[ci as usize].lands[li as usize]);
            let mut nets = pad.clone().filter_map(|l| l.net);
            let one_net = nets.next().is_none_or(|n| nets.all(|o| o == n));
            let own = match meta.padstack {
                // Without a net of its own, a drill through two nets joins
                // them, so it owns neither.
                Some(_) if meta.net.is_none() && !one_net => Vec::new(),
                Some(ps) => pad.filter(|l| l.padstack == ps).collect(),
                None => {
                    let imgs: Vec<_> = pad.clone().filter_map(|l| l.image.as_ref()).collect();
                    let held = one_net
                        && match imgs.as_slice() {
                            [img] => drilled.within(img)?,
                            imgs => drilled.within(&ContourSet::union_all(
                                design.resolution,
                                imgs.iter().copied().cloned(),
                            )?)?,
                        };
                    if held { pad.collect() } else { Vec::new() }
                }
            };
            lands.extend(
                own.into_iter()
                    .filter(|l| meta.net.zip(l.net).is_none_or(|(a, b)| a == b)),
            );
        }
        Ok(Self {
            step: meta.step,
            instance: meta.provenance.instance_index,
            nets: meta
                .net
                .into_iter()
                .chain(lands.iter().filter_map(|l| l.net))
                .collect(),
            lands: lands.iter().map(|l| l.id).collect(),
            drilled,
        })
    }

    fn tied(
        &self,
        ties: &copper_clearance::TiePermissions,
        layer: &super::design::CopperLayer,
        conductor: ConductorId,
        point: Point,
    ) -> anyhow::Result<bool> {
        for pad in ties.graphic_pads(conductor) {
            let ConductorKind::Net(_, Some(object)) = pad.kind else {
                continue;
            };
            if self.lands.iter().any(|l| l.0 == object) {
                return Ok(true);
            }
            if self.owns(pad.electrical())
                && let Some(c) = layer.conductors.iter().find(|c| c.id == pad)
                && self.drilled.within(&c.image)?
            {
                return Ok(true);
            }
        }
        Ok(ties.enters_pad(layer, conductor, |partner| self.owns(partner), point))
    }

    pub(super) fn owns(&self, conductor: ConductorId) -> bool {
        match conductor.kind {
            ConductorKind::Net(net, _) => {
                conductor.step == self.step
                    && conductor.instance == self.instance
                    && self.nets.contains(&net)
            }
            ConductorKind::Isolated(occ) => self.lands.iter().any(|l| l.0 == occ),
            _ => false,
        }
    }
}

fn spanned_layers<'a>(
    design: &'a Design<'a>,
    span: &'a DrillSpan,
    conditions: &'a super::rules::Conditions,
) -> impl Iterator<Item = (usize, &'a super::design::CopperLayer)> {
    design
        .copper_layers
        .iter()
        .enumerate()
        .filter(move |(i, c)| span.contains_copper(*i) && conditions.applies_to_layer(c))
}

fn holes_of_class<'a>(design: &'a Design<'a>, class: HoleClass) -> Vec<(usize, &'a Hole)> {
    design
        .holes
        .iter()
        .enumerate()
        .filter(|(_, h)| h.class == class && h.branch.is_none())
        .collect()
}

fn slots_of_plating<'a>(
    design: &'a Design<'a>,
    plating: SlotPlating,
) -> impl Iterator<Item = (usize, &'a Slot)> {
    design
        .slots
        .iter()
        .enumerate()
        .filter(move |(_, s)| slot_matches(s.plating, plating) && s.branch.is_none())
}

fn drilled_subject(
    design: &Design,
    role: &'static str,
    kind: &'static str,
    m: &DrillMeta,
    anchor: Point,
    drill_span: Option<DrillSpan>,
) -> Subject {
    Subject {
        role,
        kind,
        net: design.resolve(m.net),
        padstack_ref: design.resolve(m.padstack),
        source: Some(SourceLocator {
            step: design.resolve(m.step),
            layer: Some(m.layer.name.clone()),
            set_index: Some(m.source_set_index),
            feature_index: Some(m.source_feature_index),
            instance_index: None,
        }),
        provenance: Some(m.provenance.clone()),
        anchor: Some(anchor.into()),
        drill_span,
        ..Subject::default()
    }
}

fn hole_subject(design: &Design, h: &Hole, role: &'static str) -> Subject {
    drilled_subject(
        design,
        role,
        h.class.subject_kind(),
        &h.meta,
        h.center,
        Some(h.drill_span.clone()),
    )
}

fn slot_subject(design: &Design, s: &Slot, role: &'static str) -> Subject {
    drilled_subject(
        design,
        role,
        "routed_slot",
        &s.meta,
        s.bbox.center(),
        design.stackup.as_ref().map(|_| s.drill_span.clone()),
    )
}

impl<'a> From<&'a Subject> for StableSubject<'a> {
    fn from(s: &'a Subject) -> Self {
        Self {
            role: s.role,
            kind: s.kind,
            reference_designator: &s.reference_designator,
            pin: &s.pin,
            net: &s.net,
            source: s.source.as_ref().map(|src| StableSource {
                step: &src.step,
                layer: &src.layer,
                instance_index: src.instance_index,
            }),
            drill_span: &s.drill_span,
            anchor: s.anchor.map(micrometres),
        }
    }
}

fn micrometres(p: ReportPoint) -> [i64; 2] {
    [p.x, p.y].map(|mm| (mm * 1000.0 + 0.25).floor() as i64)
}

fn layers<'a>(layers: impl IntoIterator<Item = &'a LayerRef>) -> Vec<LayerRef> {
    let mut out: Vec<_> = layers.into_iter().cloned().collect();
    out.dedup_by(|l, r| l.name == r.name);
    out
}

fn identity(rule_id: &str, finding: &Finding) -> Vec<u8> {
    let subjects: Vec<_> = finding.subjects.iter().map(StableSubject::from).collect();
    let anchored = subjects.iter().any(|s| s.anchor.is_some());
    serde_json::to_vec(&(
        rule_id,
        &subjects,
        &finding.layers,
        finding
            .location
            .point
            .filter(|_| !anchored)
            .map(micrometres),
    ))
    .expect("finding identity serializes")
}

fn drop_preferred_repeats(findings: &mut Vec<Finding>) {
    let required: HashSet<_> = findings
        .iter()
        .filter(|f| required_tier(&f.rule_id).is_none())
        .map(|f| (f.frame, identity(&f.rule_id, f)))
        .collect();
    findings.retain(|f| {
        required_tier(&f.rule_id)
            .is_none_or(|tier| !required.contains(&(f.frame, identity(tier, f))))
    });
}

fn unique_id(seen: &mut HashMap<String, usize>, prefix: &str, bytes: &[u8]) -> String {
    let digest = hex::encode(&Sha256::digest(bytes)[..6]);
    let n = *seen
        .entry(digest.clone())
        .and_modify(|n| *n += 1)
        .or_insert(1);
    if n == 1 {
        format!("{prefix}{digest}")
    } else {
        format!("{prefix}{digest}-{n}")
    }
}

fn assign_ids(findings: &mut [Finding]) {
    findings.sort_by(|l, r| {
        l.rule_id
            .cmp(&r.rule_id)
            .then_with(|| l.frame.cmp(&r.frame))
            .then_with(|| match (l.location.point, r.location.point) {
                (Some(a), Some(b)) => a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y)),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
    });
    let mut seen = HashMap::new();
    for f in findings.iter_mut() {
        f.id = unique_id(&mut seen, "dfm-", &identity(&f.rule_id, f));
        let mut sites_seen = HashMap::new();
        for s in &mut f.sites {
            let b = s.bounding_box;
            let bytes = serde_json::to_vec(&(
                &s.layers,
                &s.measurement_kind,
                s.subjects
                    .iter()
                    .map(StableSubject::from)
                    .collect::<Vec<_>>(),
                [micrometres(b.min), micrometres(b.max)],
            ))
            .expect("site identity serializes");
            s.id = unique_id(&mut sites_seen, "", &bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::dfm::report::ReportPoint;

    fn finding_at(x: f64) -> Finding {
        Finding {
            id: String::new(),
            rule_id: "rule".to_owned(),
            severity: super::super::report::Severity::Error,
            message: String::new(),
            measurement: Measurement::minimum_distance(0.0, 1.0),
            location: Location {
                point: Some(ReportPoint { x, y: 0.0 }),
                bounding_box: None,
            },
            layers: Vec::new(),
            subjects: Vec::new(),
            sites: Vec::new(),
            frame: 0,
        }
    }

    fn site_at(center: Point, subjects: Vec<Subject>) -> Site {
        Site {
            id: String::new(),
            measurement: Measurement::minimum_distance(0.1, 0.2),
            measurement_kind: MeasurementKind::Clearance,
            uncertainty_mm: 0.0,
            witnesses: Vec::new(),
            bounding_box: BBox::from_point(center).expand(0.05).into(),
            layers: Vec::new(),
            subjects,
            evidence: vec![Evidence::circle("hole", center, 0.1)],
            note: None,
        }
    }

    #[test]
    fn a_shortfall_inside_the_measurement_uncertainty_is_unresolved_not_passed() {
        let measured = |mm: f64| Distance::with_uncertainty(mm, Point::ZERO, Point::ZERO, 0.003);
        assert!(judge(&measured(0.0960), 0.1) == Judgement::Violates);
        assert!(judge(&measured(0.0985), 0.1) == Judgement::Unresolved);
        assert!(judge(&measured(0.1000), 0.1) == Judgement::Meets);
        // Unit conversion noise on the limit itself is not a shortfall.
        assert!(judge(&measured(0.1 - 1e-9), 0.1) == Judgement::Meets);
        // An exact measurement is never unresolved.
        let exact = Distance::exact(0.0999, Point::ZERO, Point::ZERO);
        assert!(judge(&exact, 0.1) == Judgement::Violates);
    }

    #[test]
    fn a_ratio_sitting_on_its_maximum_does_not_exceed_it() {
        // Summed decimal layer thicknesses: 0.1 + 0.2 is 0.30000000000000004.
        let summed = 0.1 + 0.2;
        assert!(summed / 0.1 > 3.0);
        assert!(!exceeds(summed, 0.1, 3.0));
        assert!(exceeds(0.31, 0.1, 3.0));
    }

    #[test]
    fn ids_stay_with_their_location_when_findings_are_added() {
        let mut two = vec![finding_at(2.0), finding_at(1.0)];
        assign_ids(&mut two);
        let id_at = |findings: &[Finding], x: f64| {
            findings
                .iter()
                .find(|finding| finding.location.point.unwrap().x == x)
                .unwrap()
                .id
                .clone()
        };
        assert_ne!(id_at(&two, 1.0), id_at(&two, 2.0));
        // Location disambiguates in the hash itself: no ordinal suffix.
        assert_eq!(id_at(&two, 2.0).matches('-').count(), 1);

        // A new violation earlier in sort order must not move existing ids.
        let mut three = vec![finding_at(0.5), finding_at(1.0), finding_at(2.0)];
        assign_ids(&mut three);
        assert_eq!(id_at(&two, 1.0), id_at(&three, 1.0));
        assert_eq!(id_at(&two, 2.0), id_at(&three, 2.0));
    }

    #[test]
    fn visual_metadata_does_not_change_the_id() {
        let mut finding = finding_at(1.0);
        finding.subjects.push(Subject {
            role: "hole",
            kind: "via_hole",
            ..Subject::default()
        });
        assign_ids(std::slice::from_mut(&mut finding));
        let id = finding.id.clone();
        finding.subjects[0].provenance = Some(SourceLocator {
            step: Some("board".into()),
            layer: Some("DRILL".into()),
            set_index: Some(3),
            feature_index: Some(1),
            instance_index: Some(7),
        });
        let site = site_at(Point::new(1.0, 0.0), finding.subjects.clone());
        finding.sites.push(site);
        assign_ids(std::slice::from_mut(&mut finding));
        assert_eq!(finding.id, id);
    }

    #[test]
    fn noise_level_coordinate_changes_do_not_rekey_findings_or_sites() {
        // Placed by its drilled subject; and by its measured point, here the
        // midpoint of gridded coordinates, on the half-micrometre lattice.
        for anchored in [true, false] {
            let ids = |noise: f64| {
                let center = Point::new(12.3455 + noise, -4.0005 - noise);
                let subject = Subject {
                    role: "hole",
                    kind: "via_hole",
                    anchor: anchored.then(|| center.into()),
                    ..Subject::default()
                };
                let mut finding = finding_at(0.0);
                // The witness of an anchored finding may be any equally near point.
                finding.location.point = Some(if anchored {
                    Point::new(12.0 + 1e3 * noise, -4.0).into()
                } else {
                    center.into()
                });
                finding.subjects.push(subject.clone());
                finding.sites.push(site_at(center, vec![subject]));
                assign_ids(std::slice::from_mut(&mut finding));
                (finding.id.clone(), finding.sites[0].id.clone())
            };
            let reference = ids(0.0);
            for noise in [1e-12, -1e-12, 3e-10] {
                assert_eq!(ids(noise), reference, "anchored {anchored}, noise {noise}");
            }
            assert_ne!(
                ids(0.002).0,
                reference.0,
                "two micrometres away is elsewhere"
            );
        }
    }

    #[test]
    fn annular_ids_ignore_generated_export_identity_and_evidence_paths() {
        let mut finding = finding_at(1.0);
        finding.rule_id = "annular".to_owned();
        finding.subjects.push(Subject {
            role: "land",
            kind: "padstack_land",
            name: Some("OVAL_32".into()),
            reference_designator: Some("U1".into()),
            pin: Some("3".into()),
            net: Some("GND".into()),
            padstack_ref: Some("PADSTACK_17".into()),
            source: Some(SourceLocator {
                step: Some("board".into()),
                layer: Some("F.Cu".into()),
                set_index: Some(8),
                feature_index: Some(13),
                instance_index: Some(2),
            }),
            drill_span: Some(DrillSpan {
                first_copper_index: 0,
                last_copper_index: 1,
                interpretation: "declared",
                partial_depth: None,
            }),
            anchor: Some(Point::new(2.0, 3.0).into()),
            ..Subject::default()
        });
        let site = site_at(Point::new(1.0, 0.0), finding.subjects.clone());
        finding.sites.push(site);
        assign_ids(std::slice::from_mut(&mut finding));
        let finding_id = finding.id.clone();
        let site_id = finding.sites[0].id.clone();

        for subject in [&mut finding.subjects[0], &mut finding.sites[0].subjects[0]] {
            subject.name = Some("OVAL_10".into());
            subject.padstack_ref = Some("PADSTACK_4".into());
            let source = subject.source.as_mut().unwrap();
            source.set_index = Some(10);
            source.feature_index = Some(29);
        }
        finding.sites[0].evidence[0].shape.paths = vec![vec![
            Point::new(0.95, -0.05).into(),
            Point::new(1.05, 0.05).into(),
        ]];
        finding.location.point = Some(Point::new(9.0, 9.0).into());
        assign_ids(std::slice::from_mut(&mut finding));

        assert_eq!(finding.id, finding_id);
        assert_eq!(finding.sites[0].id, site_id);

        let mut different_hole = finding_at(9.0);
        different_hole.rule_id = "annular".to_owned();
        different_hole.subjects = finding.subjects.clone();
        different_hole.subjects[0].anchor = Some(Point::new(5.0, 3.0).into());
        different_hole.layers = finding.layers.clone();
        assign_ids(std::slice::from_mut(&mut different_hole));
        assert_ne!(different_hole.id, finding.id);
    }
}

#[cfg(test)]
mod aspect_ratio_tests {
    use crate::LayoutTarget;
    use crate::commands::dfm::fixtures;
    use crate::commands::dfm::report::{
        DfmReport, Measurement, MeasurementKind, RuleResult, RuleStatus, Verdict,
    };

    const BOARD: &str = r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/>
    <LayerRef name="TOP"/><LayerRef name="INNER1"/><LayerRef name="INNER2"/><LayerRef name="BOTTOM"/>
    <LayerRef name="DRILL"/><LayerRef name="BLIND"/><LayerRef name="BURIED"/>
  </Content>
  <Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
    <Layer name="INNER2" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
    <Layer name="INNER1" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
    <Layer name="BOTTOM" layerFunction="SIGNAL" side="BOTTOM" polarity="POSITIVE"/>
    <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="TOP" toLayer="BOTTOM"/></Layer>
    <Layer name="BLIND" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="TOP" toLayer="INNER1"/></Layer>
    <Layer name="BURIED" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="INNER1" toLayer="INNER2"/></Layer>
    <Stackup name="Primary" overallThickness="1.6" whereMeasured="METAL">
      <StackupGroup name="Primary_Group" thickness="1.6">
        <StackupLayer layerOrGroupRef="TOP" thickness="0.05" sequence="0"/>
        <StackupLayer layerOrGroupRef="D1" thickness="0.20" sequence="1"/>
        <StackupLayer layerOrGroupRef="INNER1" thickness="0.05" sequence="2"/>
        <StackupLayer layerOrGroupRef="D2" thickness="0.40" sequence="3"/>
        <StackupLayer layerOrGroupRef="INNER2" thickness="0.05" sequence="4"/>
        <StackupLayer layerOrGroupRef="D3" thickness="0.80" sequence="5"/>
        <StackupLayer layerOrGroupRef="BOTTOM" thickness="0.05" sequence="6"/>
      </StackupGroup>
    </Stackup>
    <Step name="board" type="BOARD">
      <Profile><Polygon><PolyBegin x="-50" y="-50"/><PolyStepSegment x="50" y="-50"/><PolyStepSegment x="50" y="50"/><PolyStepSegment x="-50" y="50"/><PolyStepSegment x="-50" y="-50"/></Polygon></Profile>
      <LayerFeature layerRef="DRILL"><Set><Hole name="PTH" diameter="0.2" platingStatus="PLATED" x="1" y="1"/></Set></LayerFeature>
      <LayerFeature layerRef="BLIND"><Set><Hole name="BLIND" diameter="0.03" platingStatus="VIA" x="2" y="2"/></Set></LayerFeature>
      <LayerFeature layerRef="BURIED"><Set><Hole name="BURIED" diameter="0.05" platingStatus="VIA" x="3" y="3"/></Set></LayerFeature>
    </Step>
  </CadData></Ecad>
</IPC-2581>"#;

    const PTH: &str = r#"[[rules.drilling.hole_aspect_ratio]]
id = "pth-aspect-ratio"
select = { hole = "pth" }
limit = { maximum = 8.0 }"#;

    const VIA: &str = r#"[[rules.drilling.hole_aspect_ratio]]
id = "via-aspect-ratio"
select = { hole = "via" }
cases = [
  { id = "4-layer", when = { copper_layers = { exact = 4 } }, limit = { maximum = 8.0 } },
]"#;

    fn run(xml: &str, default_thickness: Option<&str>, rule: &str) -> DfmReport {
        let defaults = default_thickness.map_or(String::new(), |thickness| {
            format!("[profiles.test.defaults]\nboard_thickness = \"{thickness}\"\n")
        });
        let support = "[profiles.test.support]\ndrill_spans = [\"blind\", \"buried\"]\n";
        let pdk = fixtures::pdk(&format!("{defaults}{support}{rule}"));
        fixtures::report(xml, &pdk, LayoutTarget::Board)
    }

    fn only_rule(report: &DfmReport) -> &RuleResult {
        let [rule, outline, spans] = report.rules.as_slice() else {
            panic!("one rule besides the reserved ones: {:?}", report.rules);
        };
        assert_eq!(outline.id, "board.outline");
        assert_eq!(spans.id, "profile.support.drill_spans");
        rule
    }

    #[test]
    fn through_hole_passes_at_boundary_and_prefers_explicit_overall_thickness() {
        let report = run(BOARD, Some("3.2 mm"), PTH);
        let rule = only_rule(&report);
        assert!(matches!(report.verdict, Verdict::Pass));
        assert!(matches!(rule.status, RuleStatus::Pass));
        assert_eq!(rule.checked, 1);
        assert_eq!(rule.comparison, "maximum");
        assert_eq!(rule.subject, "hole");
        assert_eq!(rule.limit.normalized_unit, "ratio");
        assert_eq!(rule.limit.normalized_value, 8.0);
        assert!(rule.assumptions.is_empty());
    }

    #[test]
    fn through_hole_failure_and_report_json_expose_scalar_evidence() {
        let report = run(
            &BOARD.replace("diameter=\"0.2\"", "diameter=\"0.16\""),
            None,
            PTH,
        );
        assert!(matches!(report.verdict, Verdict::Fail));
        let rule = only_rule(&report);
        assert!(matches!(rule.status, RuleStatus::Fail));
        let finding = &report.findings[0];
        assert!(matches!(
            finding.measurement,
            Measurement::Ratio {
                actual_ratio: 10.0,
                maximum_ratio: 8.0,
                drilled_span_thickness_mm: 1.6,
                finished_hole_diameter_mm: 0.16,
                thickness_source: "ipc_2581_overall_thickness",
                ..
            }
        ));
        assert_eq!(report.rules[0].comparison, "maximum");
        assert_eq!(report.rules[0].subject, "hole");
        let span = finding.subjects[0].drill_span.as_ref().unwrap();
        assert_eq!(
            (
                span.first_copper_index,
                span.last_copper_index,
                span.interpretation
            ),
            (0, 3, "declared_through_board")
        );
        let site = &finding.sites[0];
        assert!(matches!(
            site.measurement_kind,
            MeasurementKind::AspectRatio
        ));
        assert!(site.witnesses.is_empty());
        assert_eq!(site.evidence[0].shape.kind, "circle");
    }

    #[test]
    fn through_hole_uses_and_reports_profile_default_fallback() {
        let xml = BOARD
            .replace(" overallThickness=\"1.6\"", "")
            .replace(
                "layerOrGroupRef=\"D1\" thickness=\"0.20\"",
                "layerOrGroupRef=\"D1\"",
            )
            .replace("diameter=\"0.2\"", "diameter=\"0.16\"");
        let report = run(&xml, Some("1.6 mm"), PTH);
        let rule = only_rule(&report);
        assert_eq!(rule.assumptions.len(), 1);
        assert!(rule.assumptions[0].contains("defaults.board_thickness = '1.6 mm'"));
        assert!(matches!(
            report.findings[0].measurement,
            Measurement::Ratio {
                actual_ratio: 10.0,
                thickness_source: "profile_default_board_thickness",
                ..
            }
        ));
    }

    #[test]
    fn through_hole_with_missing_thickness_and_no_default_is_incomplete() {
        let xml = BOARD.replace(" overallThickness=\"1.6\"", "").replace(
            "layerOrGroupRef=\"D1\" thickness=\"0.20\"",
            "layerOrGroupRef=\"D1\"",
        );
        let report = run(&xml, None, PTH);
        let rule = only_rule(&report);
        assert!(matches!(report.verdict, Verdict::Fail));
        assert!(matches!(rule.status, RuleStatus::Incomplete));
        assert_eq!(rule.checked, 0);
        assert!(
            rule.skip_reason
                .as_deref()
                .unwrap()
                .contains("physical stackup layer 'D1' has no thickness")
        );
        assert!(report.findings.is_empty());
    }

    #[test]
    fn blind_and_buried_holes_use_only_their_physical_spans() {
        let report = run(BOARD, Some("1.6 mm"), VIA);
        let rule = only_rule(&report);
        assert_eq!(rule.id, "via-aspect-ratio.4-layer");
        assert_eq!(rule.checked, 2);
        assert_eq!(report.findings.len(), 2);
        let measurements: Vec<_> = report
            .findings
            .iter()
            .map(|finding| match finding.measurement {
                Measurement::Ratio {
                    actual_ratio,
                    drilled_span_thickness_mm,
                    thickness_source,
                    ..
                } => (actual_ratio, drilled_span_thickness_mm, thickness_source),
                _ => panic!("expected ratio measurement"),
            })
            .collect();
        assert_eq!(
            measurements,
            [
                (0.25 / 0.03, 0.25, "ipc_2581_stackup_layer_thicknesses"),
                (10.0, 0.50, "ipc_2581_stackup_layer_thicknesses"),
            ]
        );
        let spans: Vec<_> = report
            .findings
            .iter()
            .map(|f| {
                let s = f.subjects[0].drill_span.as_ref().unwrap();
                (s.first_copper_index, s.last_copper_index)
            })
            .collect();
        assert_eq!(spans, [(0, 1), (1, 2)]);
        let from_bottom = run(
            &BOARD.replace(
                r#"<Span fromLayer="TOP" toLayer="INNER1"/>"#,
                r#"<Span fromLayer="INNER2" toLayer="BOTTOM"/>"#,
            ),
            Some("1.6 mm"),
            VIA,
        );
        assert!(from_bottom.findings.iter().any(|finding| matches!(
            finding.measurement,
            Measurement::Ratio { drilled_span_thickness_mm, .. }
                if (drilled_span_thickness_mm - 0.85).abs() < 1e-12
        )));
    }

    #[test]
    fn missing_blind_span_thickness_is_incomplete_instead_of_using_board_default() {
        let xml = BOARD.replace(
            "layerOrGroupRef=\"D2\" thickness=\"0.40\"",
            "layerOrGroupRef=\"D2\"",
        );
        let report = run(&xml, Some("1.6 mm"), VIA);
        let rule = only_rule(&report);
        assert!(matches!(report.verdict, Verdict::Fail));
        assert_eq!(report.summary.rules_incomplete, 1);
        assert!(matches!(rule.status, RuleStatus::Incomplete));
        assert_eq!(rule.checked, 0);
        assert!(rule.assumptions.is_empty());
        assert!(
            rule.skip_reason
                .as_deref()
                .unwrap()
                .contains("physical stackup layer 'D2' has no thickness")
        );
        assert!(report.findings.is_empty());
    }
}
