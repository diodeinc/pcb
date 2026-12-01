use ipc2581::types::LayerFunction;
use pcb_ir::geom::dfm::COMPARISON_EPSILON_MM;

use super::{DirectEvaluation, make_finding};
use crate::accessors::{ColorInfo, format_ounces, nominal_copper_weight};
use crate::assembly::{component_diagnostic_message, report as ar};
use crate::commands::dfm::design::{
    AssemblyComponent, Design, PhysicalStackup, layer_ref as make_layer_ref,
};
use crate::commands::dfm::pdk::{
    AssemblyDiagnostic, CopperWeight, LayerPosition, Length, PartialDepth, SoldermaskColor,
    StackupBuild, StackupTemplate, SurfaceFinish, ThicknessLimit,
};
use crate::commands::dfm::report::{
    Finding, LayerRef, Measurement, RuleStatus, SourceLocator, Subject,
};
use crate::commands::dfm::rules::{
    Allowed, Comparison, Conditions, LimitValue, Rule, RuleKind, position_label,
};
use crate::layers;

type Unjudged = (RuleStatus, String);

fn judged(
    checked: usize,
    findings: impl IntoIterator<Item = (Option<Vec<u32>>, Finding)>,
) -> DirectEvaluation {
    DirectEvaluation {
        checked,
        findings: findings.into_iter().collect(),
        ..DirectEvaluation::default()
    }
}
fn incomplete(reason: impl Into<String>) -> Unjudged {
    (RuleStatus::Incomplete, reason.into())
}
fn unstated(reason: &str) -> Unjudged {
    (RuleStatus::NotApplicable, reason.to_owned())
}
fn stackup<'a>(design: &'a Design<'_>) -> &'a PhysicalStackup {
    design
        .stackup
        .as_ref()
        .expect("stackup rule requests stackup")
}
fn nc(
    rule: &Rule,
    message: String,
    layers: Vec<LayerRef>,
    kind: &'static str,
    name: impl Into<String>,
) -> (Option<Vec<u32>>, Finding) {
    let mut f = make_finding(rule, 0, message, Measurement::maximum_count(1, 0));
    f.layers = layers;
    f.subjects = vec![Subject::named("measured", kind, name)];
    (None, f)
}

pub(super) fn evaluate(rule: &Rule, design: &Design) -> DirectEvaluation {
    match evaluate_inner(rule, design) {
        Ok(ev) => ev,
        Err(u) => DirectEvaluation {
            unjudged: Some(u),
            ..DirectEvaluation::default()
        },
    }
}

fn evaluate_inner(rule: &Rule, design: &Design) -> Result<DirectEvaluation, Unjudged> {
    use {Allowed as A, RuleKind as K};
    if rule.kind == K::CopperLayerCount {
        let s = stackup(design);
        let actual = u32::try_from(s.copper_layers.len()).expect("copper layer count fits in u32");
        let limit = rule.limit.count();
        let (bad, req, meas) = match rule.comparison {
            Comparison::Minimum => (
                actual < limit,
                format!("requires at least {limit}"),
                Measurement::minimum_count(actual, limit),
            ),
            Comparison::Maximum => (
                actual > limit,
                format!("permits at most {limit}"),
                Measurement::maximum_count(actual, limit),
            ),
        };
        let f = bad.then(|| {
            let mut p = nc(
                rule,
                format!("copper layer count is {actual}; the PDK {req}"),
                s.copper_layers.clone(),
                "stackup",
                s.name.clone(),
            );
            p.1.measurement = meas;
            p
        });
        return Ok(judged(design.placements.len(), f));
    }
    let at = rule.limit.allowed().describe();
    match (rule.kind, rule.limit.allowed()) {
        (K::CopperWeight(pos), A::CopperWeights(a)) => copper_weight(rule, pos, a, &at, design),
        (K::BoardThickness, A::Thickness(limit)) => {
            let s = stackup(design);
            let t = s.total_thickness().map_err(incomplete)?.0;
            let fits = limit.nominal.iter().any(|n| {
                let n = n.millimeters();
                (t - n).abs() <= limit.tolerance_mm(n) + COMPARISON_EPSILON_MM
            });
            let msg = format!("finished board thickness is {t:.4} mm; the PDK allows {at}");
            Ok(judged(
                1,
                (!fits).then(|| nc(rule, msg, Vec::new(), "stackup", s.name.clone())),
            ))
        }
        (K::CopperLayerParity, A::EvenCopperLayers) => {
            let s = stackup(design);
            let n = s.copper_layers.len();
            let msg = format!(
                "copper layer count is {n}; the profile builds only even copper layer counts"
            );
            Ok(judged(
                1,
                (n % 2 == 1).then(|| {
                    nc(
                        rule,
                        msg,
                        s.copper_layers.clone(),
                        "stackup",
                        s.name.clone(),
                    )
                }),
            ))
        }
        (
            K::DielectricGaps,
            A::StackupTemplates {
                tolerance,
                builds,
                thickness,
            },
        ) => dielectric_gaps(rule, tolerance, builds, thickness, design),
        (K::DrillSpans, A::DrillSpans(a)) => drill_spans(a, &at, design),
        (K::SurfaceFinish, A::Finishes(a)) => surface_finish(rule, a, &at, design),
        (K::SoldermaskColor, A::Colors(a)) => soldermask_color(rule, a, &at, design),
        (K::BoardSize, A::Size(limit)) => {
            let b = design
                .report_layout()
                .bounding_box
                .ok_or_else(|| unstated("the selected layout target has no board profile"))?;
            let (w, h) = (b.max.x - b.min.x, b.max.y - b.min.y);
            let ext = [w.max(h), w.min(h)];
            let bad = limit
                .minimum()
                .is_some_and(|m| (0..2).any(|i| ext[i] < m[i] - COMPARISON_EPSILON_MM))
                || limit
                    .maximum()
                    .is_some_and(|m| (0..2).any(|i| ext[i] > m[i] + COMPARISON_EPSILON_MM));
            let msg = format!(
                "board extents are {:.3} × {:.3} mm; the PDK allows {at}",
                ext[0], ext[1]
            );
            Ok(judged(
                1,
                bad.then(|| nc(rule, msg, Vec::new(), "board", "layout profile")),
            ))
        }
        (kind, _) => unreachable!("{kind:?} is not a board property with this limit"),
    }
}

fn copper_weight(
    rule: &Rule,
    pos: LayerPosition,
    allowed: &[CopperWeight],
    allowed_text: &str,
    design: &Design,
) -> Result<DirectEvaluation, Unjudged> {
    let s = stackup(design);
    let assumed = match pos {
        LayerPosition::Outer => rule.conditions.assumed_outer_copper_weight_oz,
        LayerPosition::Inner => rule.conditions.assumed_inner_copper_weight_oz,
    };
    let mut eval = judged(0, []);
    for (layer, stated) in s.copper_layers.iter().zip(&s.copper_weights_oz) {
        let lp = if layer.side == Some("inner") {
            LayerPosition::Inner
        } else {
            LayerPosition::Outer
        };
        if lp != pos {
            continue;
        }
        let oz = match (stated, assumed) {
            (Some(oz), _) => *oz,
            (None, Some(oz)) => {
                eval.assumptions.push(format!("copper layer '{}' states no weight or thickness; used selected profile defaults.{}_copper_weight = {oz} oz.", layer.name, position_label(pos)));
                oz
            }
            (None, None) => {
                return Err(incomplete(format!(
                    "copper layer '{}' states no weight or thickness",
                    layer.name
                )));
            }
        };
        eval.checked += 1;
        let nom = nominal_copper_weight(oz, pos == LayerPosition::Outer);
        if !allowed.iter().any(|w| Some(w.ounces()) == nom) {
            let wt = nom.map_or_else(
                || "no standard weight".into(),
                |n| format!("{} oz standard weight", format_ounces(n)),
            );
            let msg = format!(
                "{} copper layer '{}' is {oz:.2} oz ({wt}); the PDK allows {allowed_text}",
                position_label(pos),
                layer.name
            );
            eval.findings.push(nc(
                rule,
                msg,
                vec![layer.clone()],
                "copper_layer",
                layer.name.clone(),
            ));
        }
    }
    Ok(eval)
}

type Gap = (String, f64);

fn stackup_build<'a>(
    builds: &'a [StackupBuild],
    thickness_limits: &[(Conditions, ThicknessLimit)],
    design: &Design,
) -> Result<(&'a StackupBuild, Vec<Gap>), Unjudged> {
    let s = stackup(design);
    let layers = s.copper_layers.len() as u32;
    let builds: Vec<_> = builds
        .iter()
        .filter(|b| b.copper_layers == layers)
        .collect();
    if builds.is_empty() {
        return Err((
            RuleStatus::NotApplicable,
            format!("the PDK lists no stackup templates for {layers}-layer boards"),
        ));
    }
    let gaps = s.dielectric_gaps().map_err(incomplete)?;
    let thickness = s.total_thickness().map_err(incomplete)?.0;
    let (mut outer, mut inner) = (Vec::new(), Vec::new());
    for (layer, oz) in s.copper_layers.iter().zip(&s.copper_weights_oz) {
        let oz = oz.ok_or_else(|| {
            incomplete(format!(
                "copper layer '{}' states no weight or thickness",
                layer.name
            ))
        })?;
        let is_outer = layer.side != Some("inner");
        (if is_outer { &mut outer } else { &mut inner }).push(nominal_copper_weight(oz, is_outer));
    }
    let off = |b: &&StackupBuild| (b.board_thickness.millimeters() - thickness).abs();
    let best = builds.iter().map(off).fold(f64::INFINITY, f64::min);
    let limits: Vec<_> = thickness_limits
        .iter()
        .filter(|(c, _)| c.applies_to_design(design))
        .map(|(_, l)| l)
        .collect();
    let admits = |b: &&StackupBuild| {
        let nom = b.board_thickness.millimeters();
        if limits.is_empty() {
            off(b) <= best + COMPARISON_EPSILON_MM
        } else {
            limits.iter().all(|l| {
                l.nominal
                    .iter()
                    .any(|x| (x.millimeters() - nom).abs() <= COMPARISON_EPSILON_MM)
                    && off(b) <= l.tolerance_mm(nom) + COMPARISON_EPSILON_MM
            })
        }
    };
    let nearer = |a: &&StackupBuild, b: &&StackupBuild| {
        if (off(a) - off(b)).abs() <= COMPARISON_EPSILON_MM {
            b.board_thickness
                .millimeters()
                .total_cmp(&a.board_thickness.millimeters())
        } else {
            off(a).total_cmp(&off(b))
        }
    };
    let build = builds.iter().copied()
        .filter(|b| admits(b)
            && outer.iter().all(|w| *w == outer[0]) && inner.iter().all(|w| *w == inner[0])
            && outer[0] == Some(b.outer_copper_weight.ounces())
            && inner.first().copied().flatten() == Some(b.inner_copper_weight.ounces()))
        .min_by(nearer)
        .ok_or_else(|| incomplete(format!(
            "no stackup template exists for a {layers}-layer {} build with these copper weights; the process combination needs qualification",
            builds.iter().copied().min_by(nearer).expect("builds non-empty").board_thickness.original()
        )))?;
    Ok((build, gaps))
}

pub(in crate::commands::dfm) fn stackup_template<'a>(
    rules: &'a [Rule],
    design: &Design,
) -> Option<(&'a StackupBuild, &'a StackupTemplate)> {
    design.stackup.as_ref()?;
    let (builds, thickness) = rules.iter().find_map(|r| match &r.limit {
        LimitValue::Allowed(Allowed::StackupTemplates {
            builds, thickness, ..
        }) if r.conditions.applies_to_design(design) => Some((builds, thickness)),
        _ => None,
    })?;
    let (build, gaps) = stackup_build(builds, thickness, design).ok()?;
    Some((build, closest_template(build, &gaps)))
}

fn dielectric_gaps(
    rule: &Rule,
    tolerance: &Length,
    builds: &[StackupBuild],
    thickness: &[(Conditions, ThicknessLimit)],
    design: &Design,
) -> Result<DirectEvaluation, Unjudged> {
    let (build, gaps) = stackup_build(builds, thickness, design)?;
    let s = stackup(design);
    let msg = mismatch(build, &gaps, tolerance);
    if let Some(m) = msg.as_ref()
        && !s.required
    {
        return Err((
            RuleStatus::NotApplicable,
            format!(
                "{m}; the stackup is a reference, not a requirement (its IPC-2581 stackupStatus is not SPECIFIED), so the fab builds it on a template for the build"
            ),
        ));
    }
    Ok(judged(
        1,
        msg.map(|m| nc(rule, m, Vec::new(), "stackup", s.name.clone())),
    ))
}

fn closest_template<'a>(build: &'a StackupBuild, gaps: &[Gap]) -> &'a StackupTemplate {
    let off = |exp: &[f64]| {
        gaps.iter()
            .zip(exp)
            .map(|((_, g), e)| (g - e).abs())
            .fold(0.0, f64::max)
    };
    build
        .templates
        .iter()
        .min_by(|a, b| {
            off(&a.dielectric_gaps_mm)
                .total_cmp(&off(&b.dielectric_gaps_mm))
                .then(b.default.cmp(&a.default))
        })
        .expect("a stackup build lists at least one template")
}

fn mismatch(build: &StackupBuild, gaps: &[Gap], tolerance: &Length) -> Option<String> {
    let closest = closest_template(build, gaps);
    let limit = tolerance.millimeters() + COMPARISON_EPSILON_MM;
    let mut outside: Vec<_> = gaps
        .iter()
        .zip(&closest.dielectric_gaps_mm)
        .filter(|((_, g), e)| (g - *e).abs() > limit)
        .collect();
    if outside.is_empty() {
        return None;
    }
    outside.sort_by(|((_, a), ae), ((_, b), be)| (b - *be).abs().total_cmp(&(a - *ae).abs()));
    let outside = outside
        .iter()
        .map(|((l, g), e)| format!("{l} is {g:.4} mm, template {e:.4} mm"))
        .collect::<Vec<_>>()
        .join("; ");
    let default = match build.templates.iter().find(|t| t.default) {
        _ if closest.default => String::new(),
        Some(d) => format!("; the build's default is {}", d.name),
        None => "; the build has no default template".to_owned(),
    };
    Some(format!(
        "dielectric gaps match no stackup template for the {}-layer {}, {} outer / {} inner build within ± {}; closest is {}: {outside}{default}",
        build.copper_layers,
        build.board_thickness.original(),
        build.outer_copper_weight.original(),
        build.inner_copper_weight.original(),
        tolerance.original(),
        closest.name,
    ))
}

fn drill_spans(
    allowed: &[PartialDepth],
    allowed_text: &str,
    design: &Design,
) -> Result<DirectEvaluation, Unjudged> {
    let copper = &stackup(design).copper_layers;
    let mut spans: Vec<(String, usize)> = Vec::new();
    for (feat, span) in &design.partial_spans {
        let depth = span.partial_depth.expect("a partial span has a depth");
        if allowed.contains(&depth) {
            continue;
        }
        let label = format!(
            "{} {feat} {}–{}",
            depth.label(),
            copper[usize::from(span.first_copper_index)].name,
            copper[usize::from(span.last_copper_index)].name
        );
        match spans.iter_mut().find(|(k, _)| *k == label) {
            Some((_, n)) => *n += 1,
            None => spans.push((label, 1)),
        }
    }
    if spans.is_empty() {
        return Ok(judged(design.partial_spans.len(), []));
    }
    let list = spans
        .iter()
        .map(|(s, n)| format!("{s} ×{n}"))
        .collect::<Vec<_>>()
        .join(", ");
    Err(incomplete(format!(
        "the profile does not state it drills these spans: {list}; it states [{allowed_text}]. No hole or slot rule measured them"
    )))
}

pub(super) fn outline(rule: &Rule, design: &Design) -> DirectEvaluation {
    let layout = design.report_layout();
    judged(
        1,
        layout.bounding_box.is_none().then(|| {
            nc(
                rule,
                "the selected layout target has no board outline".into(),
                Vec::new(),
                "board",
                layout.selected_step.unwrap_or_default(),
            )
        }),
    )
}

fn layer_ref(imp: &pcb_ir::dialects::ipc::Design, l: &ipc2581::types::Layer) -> LayerRef {
    let side = match layers::ir_side(l.side) {
        pcb_ir::dialects::Side::Top => Some("top"),
        pcb_ir::dialects::Side::Bottom => Some("bottom"),
        _ => None,
    };
    make_layer_ref(imp.resolve(l.name), l.layer_function, side)
}

fn surface_finish(
    rule: &Rule,
    allowed: &[SurfaceFinish],
    allowed_text: &str,
    design: &Design,
) -> Result<DirectEvaluation, Unjudged> {
    use ipc2581::types::FinishType;
    let imp = design.imported;
    let mut finishes: Vec<(&str, FinishType, Vec<LayerRef>)> = Vec::new();
    for sl in imp.stackups.iter().flat_map(|s| &s.layers) {
        let Some(coating) = imp.layer_definitions.iter().find(|l| {
            l.name == sl.layer_ref
                && matches!(
                    l.layer_function,
                    LayerFunction::CoatingCond | LayerFunction::CoatingNonCond
                )
        }) else {
            continue;
        };
        let Some((spec, fin)) = sl
            .spec_ref
            .and_then(|s| imp.specs.get(&s))
            .and_then(|s| Some((imp.resolve(s.name), s.surface_finish.as_ref()?)))
        else {
            continue;
        };
        let lr = layer_ref(imp, coating);
        match finishes.iter_mut().find(|(n, ..)| *n == spec) {
            Some((.., ls)) => ls.push(lr),
            None => finishes.push((spec, fin.finish_type, vec![lr])),
        }
    }
    if finishes.is_empty() {
        return Err(unstated("the IPC-2581 file states no surface finish"));
    }
    let mut nonconforming = Vec::new();
    for (spec, fin, ls) in &finishes {
        let stated = match (fin, SurfaceFinish::from_ipc(*fin)) {
            (_, Some(f)) if allowed.contains(&f) => continue,
            (_, Some(f)) => f.label(),
            (FinishType::S, None) => match (
                allowed.contains(&SurfaceFinish::Hasl),
                allowed.contains(&SurfaceFinish::LeadFreeHasl),
            ) {
                (true, true) => continue,
                (false, false) => "solder leveling (IPC S)",
                _ => {
                    return Err(incomplete(format!(
                        "surface finish spec '{spec}' states solder leveling (IPC S) without its lead content; the PDK allows {allowed_text}"
                    )));
                }
            },
            (_, None) => "OTHER",
        };
        nonconforming.push(nc(
            rule,
            format!("surface finish is {stated}; the PDK allows {allowed_text}"),
            ls.clone(),
            "surface_finish",
            *spec,
        ));
    }
    Ok(judged(finishes.len(), nonconforming))
}

fn soldermask_color(
    rule: &Rule,
    allowed: &[SoldermaskColor],
    allowed_text: &str,
    design: &Design,
) -> Result<DirectEvaluation, Unjudged> {
    let imp = design.imported;
    let sls: Vec<_> = imp.stackups.iter().flat_map(|s| &s.layers).collect();
    let masks: Vec<_> = imp
        .layer_definitions
        .iter()
        .filter(|l| l.layer_function == LayerFunction::Soldermask)
        .collect();
    if masks.is_empty() {
        return Err(unstated("the design has no soldermask layers"));
    }
    let (mut nonconforming, mut stated) = (Vec::new(), 0);
    for mask in &masks {
        let name = imp.resolve(mask.name);
        let Some(ink) = sls
            .iter()
            .find(|l| l.layer_ref == mask.name)
            .and_then(|l| imp.specs.get(&l.spec_ref?))
            .map(|s| ColorInfo::of_spec(s, |sym| imp.resolve(sym)))
            .filter(ColorInfo::is_stated)
        else {
            continue;
        };
        stated += 1;
        let color = ink.color_name().map(|c| SoldermaskColor::new(&c));
        if !color.as_ref().is_some_and(|c| allowed.contains(c)) {
            let label = color.as_ref().map_or_else(
                || {
                    format!(
                        "an unrecognized colour ({})",
                        ink.hex_color()
                            .or_else(|| ink.name.clone())
                            .unwrap_or_default()
                    )
                },
                |c| c.name().to_owned(),
            );
            nonconforming.push(nc(
                rule,
                format!("soldermask layer '{name}' is {label}; the PDK allows {allowed_text}"),
                vec![layer_ref(imp, mask)],
                "soldermask_layer",
                name,
            ));
        }
    }
    if stated == 0 {
        return Err(unstated("the IPC-2581 file states no soldermask colour"));
    }
    Ok(judged(stated, nonconforming))
}

pub(super) fn assembly(
    rule: &Rule,
    diagnostic: AssemblyDiagnostic,
    design: &Design,
) -> DirectEvaluation {
    use AssemblyDiagnostic as AD;
    use ar::DiagnosticCode as DC;
    let subject = |c: &AssemblyComponent| {
        let step = design
            .imported
            .resolve(design.imported.geometry.layout.steps[design.step as usize].source_step_ref);
        Subject {
            reference_designator: c.facts.reference_designator.clone(),
            source: Some(SourceLocator {
                step: Some(step.to_owned()),
                ..SourceLocator::default()
            }),
            anchor: Some(c.anchor.into()),
            ..Subject::named("affected_component", "component", &c.facts.id)
        }
    };
    let finding = |c: &AssemblyComponent, msg: String, placements: Option<Vec<u32>>| {
        let mut f = make_finding(rule, 0, msg, Measurement::maximum_count(1, 0));
        f.subjects = vec![subject(c)];
        (placements, f)
    };
    let code = match diagnostic {
        AD::MissingPopulation => DC::MissingPopulation,
        AD::ConflictingPopulation => DC::ConflictingPopulation,
        AD::MissingReferenceDesignator => DC::MissingReferenceDesignator,
        AD::MissingPackage => DC::MissingPackage,
        AD::MissingPhysicalTerminations => DC::MissingPhysicalTerminations,
        AD::NonstandardBottomRotation => {
            let defect = design.imported.flipped_rotation_defect.as_ref();
            let populated: Vec<_> = design
                .components
                .iter()
                .filter(|c| c.facts.population == ar::Population::Populate)
                .collect();
            let issues = populated.iter().filter_map(|c| {
                let (defect, source) = defect.zip(c.corrected_source_rotation)?;
                let label = c.facts.reference_designator.as_deref().unwrap_or(&c.facts.id);
                Some(finding(
                    c,
                    format!(
                        "{} wrote bottom-side component '{label}' with rotation {source}° in a non-standard form; pcb corrected it. Re-export with KiCad 10.0.5 or later.",
                        defect.exporter
                    ),
                    None,
                ))
            });
            return judged(populated.len() * design.placements.len(), issues);
        }
    };
    let (mut issues, mut checked) = (Vec::new(), 0);
    for c in design.components.iter().filter(|c| c.facts.included) {
        checked += design.placements.len();
        let placements = if diagnostic == AD::MissingPhysicalTerminations {
            let missing: Vec<_> = (0..design.placements.len() as u32)
                .filter(|p| c.terminated_placements.binary_search(p).is_err())
                .collect();
            if missing.is_empty() {
                continue;
            }
            (missing.len() != design.placements.len()).then_some(missing)
        } else {
            None
        };
        let mut facts = c.facts.clone();
        facts.has_terminations = false;
        if let Some(msg) = component_diagnostic_message(&facts, code) {
            issues.push(finding(c, msg, placements));
        }
    }
    judged(checked, issues)
}
