//! Analysis only: canonical board outline clearance, not a mouse-bite panel.
use anyhow::{Context, Result, bail};
use ipc2581::{
    Ipc2581, Symbol,
    types::{LayerFunction, UserPrimitive, UserShapeType, ecad::SetFeature},
};
use pcb_ir::{
    dialects::ipc::{
        ArtworkScope, Design, LayerId, LayoutStepKind, PlatingKind, ProfileSet,
        layout_steps_by_kind, profile_occurrences_for, root_step,
    },
    geom::{
        BBox, ContourBuf, ContourSet, FillRule, PathCmd, PathOp, Point, Resolution, Segment,
        attachment::{
            QueryTolerance,
            outline::{OutlineFootprint, OutlineObstacle, eligible_outline},
        },
        region::ring_signed_area,
    },
    import::ipc2581::import_design,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The board's material: every board outline less its cutouts. Empty when
/// the board has no Profile.
pub(crate) fn board_substrate(imported: &Design, resolution: Resolution) -> Result<ContourSet> {
    let doc = &imported.geometry;
    let mut substrate = ContourSet::empty(resolution);
    for occurrence in profile_occurrences_for(doc, ProfileSet::BoardOutlines) {
        let mut region = ContourSet::from_contours(
            &doc.transformed_path_contours(occurrence.profile.outer_path, occurrence.transform),
            FillRule::EvenOdd,
            resolution,
        )?;
        for cutout in occurrence.profile.cutouts.slice(&doc.profile_cutouts) {
            let hole = ContourSet::from_contours(
                &doc.transformed_path_contours(cutout.path, occurrence.transform),
                FillRule::EvenOdd,
                resolution,
            )?;
            region = region.difference(&hole)?;
        }
        substrate = substrate.union(&region)?;
    }
    Ok(substrate)
}

pub(super) struct Evidence {
    pub id: String,
    /// What the obstacle is, in words; several pieces of evidence can share it.
    pub label: String,
    /// The side it is on, or none for what runs through the board.
    pub side: pcb_ir::dialects::Side,
    pub region: ContourSet,
}

pub(super) struct Prepared {
    /// Nominal thickness for stiffness, or the copper span when omitted.
    pub thickness_mm: Option<f64>,
    pub substrate: ContourSet,
    pub evidence: Vec<Evidence>,
    pub bodies: ContourSet,
    pub intervals: Vec<pcb_ir::geom::attachment::outline::OutlineInterval>,
    /// What the analysis report states beside the geometry.
    footprint: OutlineFootprint,
    resolution: Resolution,
    ignored_footprints: Vec<String>,
    diagnostics: Vec<(String, String)>,
}

struct CourtyardGroup {
    component: Option<ipc2581::Symbol>,
    contours: Vec<ContourBuf>,
    sources: Vec<String>,
    positive: bool,
}

enum Courtyard {
    Absent,
    Closed(ContourSet),
    ConservativelyEnclosed(ContourSet),
    /// Present but not closed: bounded by the box around all its strokes.
    Malformed(ContourSet),
}

/// Analyze one canonical board, including profile cutouts. No coverage is
/// inferred for unexported keep-outs, and no manufacturing allowances are
/// selected here. Unresolved courtyard references are unsupported.
pub fn analyze(xml: &str, footprint: OutlineFootprint, resolution: Resolution) -> Result<Value> {
    let ipc = Ipc2581::parse(xml).context("Failed to parse IPC-2581 input")?;
    let imported = import_board(&ipc, resolution)?;
    let mut report = prepare(&ipc, &imported, footprint, false, resolution)?.report();
    report["source_xml_sha256"] = json!(hex::encode(Sha256::digest(xml.as_bytes())));
    Ok(report)
}

pub(super) fn import_board(ipc: &Ipc2581, resolution: Resolution) -> Result<Design> {
    validate_courtyard_references(ipc)?;
    import_design(ipc, resolution.strict())
}

pub(super) fn prepare(
    ipc: &Ipc2581,
    imported: &Design,
    footprint: OutlineFootprint,
    component_relief: bool,
    resolution: Resolution,
) -> Result<Prepared> {
    // Keep small substrate cutouts and courtyard regions; accuracy remains the
    // caller's existing geometry budget (--accuracy-um in the CLI).
    let resolution = resolution.strict();
    let doc = &imported.geometry;
    if !root_step(doc).is_some_and(|(_, step)| step.kind == LayoutStepKind::Board)
        && layout_steps_by_kind(doc, LayoutStepKind::Board).count() != 1
    {
        bail!("unsupported input: outline eligibility requires exactly one board definition");
    }
    let profiles = profile_occurrences_for(doc, ProfileSet::BoardOutlines);
    if profiles.is_empty() {
        bail!(
            "unsupported input: the board step has no Profile: the layout has no closed board \
             outline on its edge-cuts layer, so there is no outline to place tabs on; draw the \
             outline and export again"
        );
    }
    let substrate = board_substrate(imported, resolution)?;
    let (mut evidence, ignored_footprints) = courtyard_evidence(imported, resolution)?;
    let (thickness_mm, models) = if component_relief {
        relief_evidence(ipc, imported, &substrate)?
    } else {
        let nominal = imported
            .stackups
            .first()
            .and_then(|s| s.overall_thickness)
            .filter(|t| t.is_finite() && *t > 0.0);
        (nominal, Vec::new())
    };
    let bodies = ContourSet::union_all(resolution, models.iter().map(|m| m.region.clone()))?;
    evidence.extend(models);
    evidence.extend(edge_plating_evidence(
        imported,
        &substrate,
        footprint.inward_mm,
        resolution,
    )?);
    let obstacles = evidence
        .iter()
        .map(|e| OutlineObstacle {
            id: &e.id,
            region: Some(&e.region),
        })
        .collect::<Vec<_>>();
    // Only an outer ring faces the frame a tab has to reach; a hole's ring
    // can never carry one.
    let outer_rings = (0..substrate.rings.len())
        .filter(|&ring| ring_signed_area(&substrate.rings[ring]) > 0.0)
        .collect::<Vec<_>>();
    let intervals = eligible_outline(&substrate, &outer_rings, &obstacles, footprint, TOLERANCE)?;
    Ok(Prepared {
        thickness_mm,
        substrate,
        evidence,
        bodies,
        intervals,
        footprint,
        resolution,
        ignored_footprints,
        diagnostics: doc
            .diagnostics
            .iter()
            .map(|d| (format!("{:?}", d.severity), d.message.clone()))
            .collect(),
    })
}

fn relief_evidence(
    ipc: &Ipc2581,
    imported: &Design,
    substrate: &ContourSet,
) -> Result<(Option<f64>, Vec<Evidence>)> {
    let accessor = crate::accessors::IpcAccessor::new(ipc);
    // The solver models one plate. Use the weakest region: bending
    // rigidity scales with thickness cubed, regardless of declaration order.
    let mut thickness_mm: Option<f64> = None;
    let mut span_mm = None;
    for (index, region) in imported.stackups.iter().enumerate() {
        let nominal = region
            .overall_thickness
            .filter(|t| t.is_finite() && *t > 0.0);
        // Only a single region gives an unambiguous pair of mounting planes.
        let section = accessor
            .stackup_details_at(index)
            .and_then(|s| crate::step::board_section(imported, &s));
        if imported.stackups.len() == 1 {
            span_mm = section
                .as_ref()
                .map(|s| s.surface.1 - s.surface.0)
                .filter(|mm| mm.is_finite() && *mm > 0.0);
        }
        if let Some(t) = nominal.or_else(|| section.as_ref()?.measured_span_mm) {
            thickness_mm = Some(thickness_mm.map_or(t, |min| min.min(t)));
        } else if imported.stackups.len() > 1
            || region.overall_thickness.is_some()
            || region.layers.iter().any(|layer| layer.thickness.is_some())
        {
            bail!(
                "unsupported input: tab stiffness requires an overall thickness or complete layer thicknesses for stackup {}",
                imported.resolve(region.name)
            );
        }
    }
    let models = super::relief::model_evidence(
        ipc,
        imported,
        substrate,
        span_mm.unwrap_or(super::placement::PRESET.default_thickness_mm),
    )?;
    Ok((thickness_mm, models))
}

const TOLERANCE: QueryTolerance = QueryTolerance {
    boundary_mm: 0.0,
    numerical_mm: pcb_ir::geom::tol::EPSILON_MM,
};

impl Prepared {
    /// The eligibility analysis as JSON. Building a panel never asks for it.
    pub(super) fn report(&self) -> Value {
        let Self {
            footprint,
            resolution,
            evidence,
            intervals,
            ..
        } = self;
        json!({
            "phase": "outline-eligibility-only",
            "manufacturing_ready": false,
            "scope": "canonical-board",
            "units": "mm",
            "ignored_footprints": self.ignored_footprints,
            "policy": {
                "missing_courtyard": "use-embedded-model-if-available",
                "unclosed_courtyard": "bound-strokes",
                "width_mm": footprint.width_mm, "inward_mm": footprint.inward_mm,
                "outward_mm": footprint.outward_mm,
                "accuracy_mm": resolution.accuracy.max_error_mm(),
                "significance_mm": resolution.tolerance_mm,
                "boundary_mm": TOLERANCE.boundary_mm, "numerical_mm": TOLERANCE.numerical_mm,
            },
            "limitations": [
                "Eligibility checks courtyards, projected edge models and plating the outline cuts through. Interval endpoints carry no guarantee.",
                "Closed courtyard contours are filled conservatively, regardless of outline ink styling. Both board sides are included without additional mirroring.",
                "ignored_footprints lists missing courtyard evidence. An embedded model can still block a tab. An open courtyard blocks the box around its strokes. Only usable embedded STEP models generate component relief cuts.",
                "General keep-out export coverage is not established. Copper inside the outline, stackup and 3D collisions are not checked.",
                "No tabs, perforations, frame connections, router access, mechanics or panel export are generated."
            ],
            "diagnostics": self.diagnostics.iter().map(|(severity, message)| json!({"severity": severity, "message": message})).collect::<Vec<_>>(),
            "evidence": evidence.iter().map(|e| &e.id).collect::<Vec<_>>(),
            "intervals": intervals.iter().map(|i| json!({
                "ring": i.boundary.ring, "edge": i.edge,
                "start_mm": i.start_mm, "end_mm": i.end_mm,
                "start": [i.start.x, i.start.y], "end": [i.end.x, i.end.y],
                "state": format!("{:?}", i.state), "landing": format!("{:?}", i.landing),
                "obstacles": i.obstacles.iter().map(|&index| &evidence[index].id).collect::<Vec<_>>(),
                "uncertainty_mm": i.uncertainty_mm,
            })).collect::<Vec<_>>(),
        })
    }
}

pub(super) fn courtyard_evidence(
    imported: &Design,
    resolution: Resolution,
) -> Result<(Vec<Evidence>, Vec<String>)> {
    let mut evidence = Vec::new();
    let mut ignored = Vec::new();
    let mut record = |id: String, label: String, side, courtyard: Courtyard| match courtyard {
        Courtyard::Absent => ignored.push(id),
        Courtyard::Closed(region)
        | Courtyard::ConservativelyEnclosed(region)
        | Courtyard::Malformed(region) => {
            evidence.push(Evidence {
                id,
                label,
                side,
                region,
            });
        }
    };
    let mut covered = Vec::new();
    for (index, layer) in imported
        .layer_definitions
        .iter()
        .enumerate()
        .filter(|(_, layer)| layer.layer_function == LayerFunction::Courtyard)
    {
        let mut groups: Vec<CourtyardGroup> = Vec::new();
        for occurrence in
            imported.feature_occurrences(LayerId(index as u32), ArtworkScope::Board)?
        {
            let feature = imported.feature_definition(occurrence.id.feature).unwrap();
            if feature.source_layer_ref != Some(layer.name) {
                continue;
            }
            let component = feature
                .set
                .and_then(|set| imported.geometry.feature_sets[set as usize].component_ref);
            let contours = feature
                .paths
                .indices()
                .flat_map(|path| {
                    imported
                        .geometry
                        .transformed_path_contours(path, occurrence.root_from_local)
                })
                .collect::<Vec<_>>();
            let source = format!(
                "feature-{}:placement-{:?}",
                occurrence.id.feature.0, occurrence.id.placement
            );
            let positive = feature.polarity == pcb_ir::geom::Polarity::Dark && !contours.is_empty();
            if let Some(group) = groups
                .iter_mut()
                .find(|g| component.is_some() && g.component == component)
            {
                group.contours.extend(contours);
                group.sources.push(source);
                group.positive &= positive;
            } else {
                groups.push(CourtyardGroup {
                    component,
                    contours,
                    sources: vec![source],
                    positive,
                });
            }
        }
        // Unassociated linework has nothing tying one courtyard's sides
        // together, so features whose own bounds meet, directly or through a
        // chain of others, are taken as one courtyard: an open one is then
        // bounded as a whole, not side by side.
        let bounds = groups
            .iter()
            .map(|group| {
                group
                    .contours
                    .iter()
                    .fold(BBox::empty(), |bbox, c| bbox.union(c.bbox))
                    .expand(resolution.accuracy.max_error_mm())
            })
            .collect::<Vec<_>>();
        let mut root = (0..groups.len()).collect::<Vec<_>>();
        let find = |root: &mut Vec<usize>, mut i: usize| {
            while root[i] != i {
                root[i] = root[root[i]];
                i = root[i];
            }
            i
        };
        for i in 0..groups.len() {
            for j in 0..i {
                if groups[i].component.is_none()
                    && groups[j].component.is_none()
                    && bounds[i].intersects(bounds[j])
                {
                    let (a, b) = (find(&mut root, i), find(&mut root, j));
                    root[a.max(b)] = a.min(b);
                }
            }
        }
        let mut merged: Vec<CourtyardGroup> = Vec::new();
        let mut slot = vec![usize::MAX; groups.len()];
        for (i, group) in groups.into_iter().enumerate() {
            let r = find(&mut root, i);
            if slot[r] == usize::MAX {
                slot[r] = merged.len();
                merged.push(group);
            } else {
                let into = &mut merged[slot[r]];
                into.contours.extend(group.contours);
                into.sources.extend(group.sources);
                into.positive &= group.positive;
            }
        }
        for group in merged {
            let courtyard = if group.positive {
                courtyard_region(&group.contours, resolution)?
            } else {
                stroke_bound(&group.contours, resolution)
            };
            covered.push(group.component);
            let side = pcb_ir::dialects::ipc::side_for_layer(layer.side);
            let layer = imported.resolve(layer.name);
            let name = group.component.map(|c| imported.resolve(c));
            record(
                format!(
                    "courtyard:{layer}:{}:{}",
                    name.unwrap_or("unassociated"),
                    group.sources.join(",")
                ),
                match name {
                    Some(c) => format!("{c}'s courtyard on {layer}"),
                    None => format!("an unassociated courtyard on {layer}"),
                },
                side,
                courtyard,
            );
        }
    }
    for occurrence in imported.component_occurrences(ArtworkScope::Board)? {
        let component = imported
            .component_definition(occurrence.id.component)
            .unwrap();
        if component.source.ref_des.is_none() || !covered.contains(&component.source.ref_des) {
            let name = component
                .source
                .ref_des
                .map(|r| imported.resolve(r))
                .unwrap_or("unnamed");
            record(
                format!("{name}:component-{}", occurrence.id.component.0),
                name.into(),
                pcb_ir::dialects::Side::None,
                Courtyard::Absent,
            );
        }
    }
    Ok((evidence, ignored))
}

/// JLCPCB keeps stamp holes this far from castellation lands.
const STAMP_HOLE_CLEARANCE_MM: f64 = 1.0;

/// Plating a tab's perforations could reach: castellations, and any plated
/// hole or pad on the board within `inward_mm` of its outline. A tab there
/// would tear the copper and drill its break holes through it. Barrel and
/// pads alike count, on whatever layer carries them, so nothing has to know
/// what a castellation is; all of it keeps tabs [`STAMP_HOLE_CLEARANCE_MM`]
/// away. The reach is widened by the geometry error so plating that only
/// touches it still counts: the outline check treats touching as contact,
/// and this filter must not decide otherwise.
fn edge_plating_evidence(
    imported: &Design,
    substrate: &ContourSet,
    inward_mm: f64,
    resolution: Resolution,
) -> Result<Vec<Evidence>> {
    let interior = substrate.disk_erode(inward_mm + resolution.accuracy.max_error_mm())?;
    let mut evidence = Vec::new();
    for (index, layer) in imported.layer_definitions.iter().enumerate() {
        for occurrence in
            imported.feature_occurrences(LayerId(index as u32), ArtworkScope::Board)?
        {
            let feature = imported.feature_definition(occurrence.id.feature).unwrap();
            if !matches!(
                feature.intent.plating,
                PlatingKind::Plated | PlatingKind::Via | PlatingKind::ViaCapped
            ) {
                continue;
            }
            let contours = feature
                .paths
                .indices()
                .flat_map(|path| {
                    imported
                        .geometry
                        .transformed_path_contours(path, occurrence.root_from_local)
                })
                .collect::<Vec<_>>();
            let region = ContourSet::from_filled_contours(&contours, resolution)?;
            if region.difference(&interior)?.is_empty()
                || region.intersection(substrate)?.is_empty()
            {
                continue;
            }
            evidence.push(Evidence {
                label: "edge plating".into(),
                side: pcb_ir::dialects::Side::None,
                region: region.disk_dilate(STAMP_HOLE_CLEARANCE_MM)?,
                id: format!(
                    "plating:{}:feature-{}:placement-{:?}",
                    imported.resolve(layer.name),
                    occurrence.id.feature.0,
                    occurrence.id.placement
                ),
            });
        }
    }
    Ok(evidence)
}

// Import is intentionally permissive and may discard unresolved references,
// including nested shapes without diagnostics. Check source evidence first:
// a surviving sibling must not make an incomplete courtyard appear complete.
pub(super) fn validate_courtyard_references(ipc: &Ipc2581) -> Result<()> {
    let layout = crate::geometry::extract_layout(ipc)?;
    let (_, board) = layout_steps_by_kind(&layout, LayoutStepKind::Board)
        .next()
        .context("IPC-2581 primary step has no board definition")?;
    let cad = &ipc
        .ecad()
        .context("IPC-2581 file has no ECAD section")?
        .cad_data;
    let mut features = cad
        .steps
        .iter()
        .filter(|step| step.name == board.source_step_ref)
        .flat_map(|step| &step.layer_features)
        .filter(|features| {
            cad.layers.iter().any(|layer| {
                layer.name == features.layer_ref && layer.layer_function == LayerFunction::Courtyard
            })
        })
        .flat_map(|layer| &layer.features)
        .collect::<Vec<_>>();
    while let Some(feature) = features.pop() {
        match feature {
            SetFeature::PlacementGroup(group) => features.extend(&group.features),
            SetFeature::StandardPrimitiveRef(reference) => {
                if !ipc
                    .content()
                    .dictionary_standard
                    .entries
                    .iter()
                    .any(|entry| entry.id == reference.id)
                {
                    bail!(
                        "unsupported input: missing courtyard standard primitive '{}'",
                        ipc.resolve(reference.id)
                    );
                }
            }
            SetFeature::UserPrimitiveRef(reference) => {
                let primitive = ipc
                    .content()
                    .dictionary_user
                    .entries
                    .iter()
                    .rev() // Match the importer's last-definition-wins map.
                    .find(|entry| entry.id == reference.id)
                    .with_context(|| {
                        format!(
                            "unsupported input: missing courtyard user primitive '{}'",
                            ipc.resolve(reference.id)
                        )
                    })?;
                validate_user_primitive(ipc, &primitive.primitive, &mut vec![reference.id])?;
            }
            SetFeature::UserPrimitive(feature) => {
                validate_user_primitive(ipc, &feature.primitive, &mut Vec::new())?
            }
            // Padstack selection has its own permissive reference resolution;
            // it is not a supported source of courtyard envelopes in this phase.
            SetFeature::Pad(_) => bail!("unsupported input: courtyard padstack evidence"),
            _ => {}
        }
    }
    Ok(())
}

fn validate_user_primitive(
    ipc: &Ipc2581,
    primitive: &UserPrimitive,
    ancestors: &mut Vec<Symbol>,
) -> Result<()> {
    let UserPrimitive::UserSpecial(special) = primitive;
    for shape in &special.shapes {
        if let UserShapeType::UserPrimitive(primitive) = &shape.shape {
            validate_user_primitive(ipc, primitive, ancestors)?;
        }
        if let UserShapeType::UserPrimitiveRef(id) = shape.shape {
            if ancestors.contains(&id) {
                bail!(
                    "unsupported input: cyclic courtyard user primitive '{}'",
                    ipc.resolve(id)
                );
            }
            let entry = ipc
                .content()
                .dictionary_user
                .entries
                .iter()
                .rev()
                .find(|entry| entry.id == id)
                .with_context(|| {
                    format!(
                        "unsupported input: missing courtyard user primitive '{}'",
                        ipc.resolve(id)
                    )
                })?;
            ancestors.push(id);
            validate_user_primitive(ipc, &entry.primitive, ancestors)?;
            ancestors.pop();
        }
    }
    Ok(())
}

// KiCad can export a single courtyard as separate line/arc features. Join only
// exact endpoints within one component/layer occurrence. No gap
// snapping, hull, or ink-width envelope substitutes for missing source evidence.
fn courtyard_region(contours: &[ContourBuf], resolution: Resolution) -> Result<Courtyard> {
    let mut regions = Vec::new();
    let mut segments: Vec<Segment> = Vec::new();
    let mut conservative = false;
    let uncertainty = contours
        .iter()
        .map(|c| c.uncertainty_mm)
        .fold(0.0, f64::max);
    for contour in contours {
        if contour.cmds.last().is_some_and(|c| c.op == PathOp::Close) {
            let filled = ContourSet::from_contours(
                std::slice::from_ref(contour),
                FillRule::EvenOdd,
                resolution.strict(),
            )?;
            if filled.is_empty() {
                return Ok(stroke_bound(contours, resolution));
            }
            regions.push(filled);
        } else {
            for segment in contour.segments() {
                conservative |= !insert_edge(&mut segments, segment);
            }
        }
    }
    conservative |= split_shared_sides(&mut segments);
    let mut covered = vec![false; segments.len()];
    for cycle in courtyard_cycles(&segments) {
        let mut cmds = vec![PathCmd::move_to(cycle[0].0)];
        for &(start, edge) in &cycle {
            let segment = segments[edge];
            cmds.push(segment.to_path_cmd(segment.start() != start));
        }
        cmds.push(PathCmd::close());
        let contour = ContourBuf::new(cmds).with_uncertainty(uncertainty);
        let filled = ContourSet::from_contours(&[contour], FillRule::EvenOdd, resolution.strict())?;
        if !filled.is_empty() {
            regions.push(filled);
            for (_, edge) in cycle {
                conservative |= covered[edge];
                covered[edge] = true;
            }
        }
    }
    let region = ContourSet::union_all(resolution, regions)?;
    if region.is_empty() {
        return Ok(stroke_bound(contours, resolution));
    }
    // A bridge or degenerate remnant needs independent proof that its entire
    // extent (including curve extrema and uncertainty) is strictly inside.
    let guard = uncertainty + region.uncertainty_mm + resolution.accuracy.max_error_mm();
    for (segment, closed) in segments.iter().zip(covered) {
        if closed {
            continue;
        }
        conservative = true;
        let bbox = segment.bbox().expand(guard);
        if !bbox.is_valid()
            || bbox.width() <= 0.0
            || bbox.height() <= 0.0
            || !ContourSet::rectangle(bbox, resolution)
                .difference(&region)?
                .is_empty()
        {
            return Ok(stroke_bound(contours, resolution));
        }
    }
    Ok(if conservative {
        Courtyard::ConservativelyEnclosed(region)
    } else {
        Courtyard::Closed(region)
    })
}

// Whatever the strokes of a courtyard that does not close would enclose lies
// inside the box around them, curve extrema included, so that box blocks at
// least what the closed courtyard would have. It is widened by the geometry
// error so a lone straight stroke still has area. No strokes, no evidence.
fn stroke_bound(contours: &[ContourBuf], resolution: Resolution) -> Courtyard {
    let bbox = contours
        .iter()
        .flat_map(ContourBuf::segments)
        .fold(BBox::empty(), |bbox, segment| bbox.union(segment.bbox()));
    if bbox.is_empty() {
        return Courtyard::Absent;
    }
    let guard = contours
        .iter()
        .map(|c| c.uncertainty_mm)
        .fold(0.0, f64::max)
        + resolution.accuracy.max_error_mm();
    Courtyard::Malformed(ContourSet::rectangle(bbox.expand(guard), resolution))
}

// A retraced spur must not count as a two-edge loop.
fn insert_edge(segments: &mut Vec<Segment>, edge: Segment) -> bool {
    if segments.iter().any(|s| {
        *s == edge || (s.start() == edge.end() && s.to_path_cmd(false) == edge.to_path_cmd(true))
    }) {
        return false;
    }
    segments.push(edge);
    true
}

// A full side and its subdivisions otherwise form a zero-area DFS cycle.
// Split only at exact joins: an isolated mark on a boundary is still open.
fn split_shared_sides(segments: &mut Vec<Segment>) -> bool {
    let mut joins = Vec::new();
    for (i, edge) in segments.iter().enumerate() {
        for p in [edge.start(), edge.end()] {
            if segments[..i].iter().any(|s| s.start() == p || s.end() == p) {
                joins.push(p);
            }
        }
    }
    let mut split = false;
    let mut i = 0;
    while i < segments.len() {
        let Segment::Line { start, end } = segments[i] else {
            i += 1;
            continue;
        };
        let delta = end - start;
        let Some(&mid) = joins.iter().find(|&&p| {
            let offset = p - start;
            p != start
                && p != end
                && segments[i].bbox().contains_point(p)
                && delta.x * offset.y == delta.y * offset.x
        }) else {
            i += 1;
            continue;
        };
        split = true;
        segments.swap_remove(i);
        insert_edge(segments, Segment::Line { start, end: mid });
        insert_edge(segments, Segment::Line { start: mid, end });
    }
    split
}

// Each DFS back edge closes a fundamental cycle along the active path. Every
// other loop is an XOR of these cycles, so unioning their even-odd fills
// covers every loop without guessing a pairing at shared vertices.
fn courtyard_cycles(segments: &[Segment]) -> Vec<Vec<(Point, usize)>> {
    let mut cycles = Vec::new();
    let mut used = vec![false; segments.len()];
    let mut path = Vec::new();
    for (root, segment) in segments.iter().enumerate() {
        if used[root] {
            continue;
        }
        let mut point = segment.start();
        loop {
            let next = segments
                .iter()
                .enumerate()
                .find(|(i, s)| !used[*i] && (s.start() == point || s.end() == point));
            if let Some((edge, s)) = next {
                used[edge] = true;
                path.push((point, edge));
                let end = if s.start() == point {
                    s.end()
                } else {
                    s.start()
                };
                if let Some(i) = path.iter().position(|&(p, _)| p == end) {
                    cycles.push(path[i..].to_vec());
                    path.pop();
                } else {
                    point = end;
                }
            } else if let Some((parent, _)) = path.pop() {
                point = parent;
            } else {
                break;
            }
        }
    }
    cycles
}

#[cfg(test)]
mod tests {
    use super::*;

    // Asymmetric local outline, translated/rotated top occurrence, and a
    // separately placed bottom occurrence. Component placement must not be
    // applied to already placed feature geometry (nor bottom mirrored again).
    fn fixture() -> String {
        let courtyard = r#"<Set componentRef="U1"><Features>
            <Xform rotation="90"/><Location x="8" y="1"/>
            <Polygon><PolyBegin x="0" y="0"/>
            <PolyStepSegment x="4" y="0"/><PolyStepSegment x="4" y="2"/>
            <PolyStepSegment x="0" y="2"/><PolyStepSegment x="0" y="0"/>
            <LineDesc lineWidth="0.05" lineEnd="ROUND"/><FillDesc fillProperty="HOLLOW"/>
            </Polygon></Features></Set>"#;
        format!(
            r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
          <Content roleRef="owner"><FunctionMode mode="ASSEMBLY"/><StepRef name="board"/></Content>
          <Ecad><CadHeader units="MILLIMETER"/><CadData>
          <Layer name="TOP" layerFunction="SIGNAL" side="TOP"/>
          <Layer name="BOTTOM" layerFunction="SIGNAL" side="BOTTOM"/>
          <Layer name="F.Courtyard" layerFunction="COURTYARD" side="TOP"/>
          <Layer name="B.Courtyard" layerFunction="COURTYARD" side="BOTTOM"/>
          <Step name="board" type="BOARD"><Datum x="0" y="0"/>
          <Profile><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="20" y="0"/>
          <PolyStepSegment x="20" y="10"/><PolyStepSegment x="0" y="10"/>
          <PolyStepSegment x="0" y="0"/></Polygon>
          <Cutout><Polygon><PolyBegin x="10" y="3"/><PolyStepSegment x="12" y="3"/>
          <PolyStepSegment x="12" y="5"/><PolyStepSegment x="10" y="5"/>
          <PolyStepSegment x="10" y="3"/></Polygon></Cutout></Profile>
          <Component refDes="U1" part="p" layerRef="TOP" mountType="SMT"><Location x="100" y="100"/></Component>
          <Component refDes="U2" part="p" layerRef="BOTTOM" mountType="SMT"><Xform mirror="true"/><Location x="200" y="100"/></Component>
          <LayerFeature layerRef="F.Courtyard">{courtyard}</LayerFeature>
          <LayerFeature layerRef="B.Courtyard">{bottom}</LayerFeature>
          </Step></CadData></Ecad></IPC-2581>"#,
            bottom = courtyard
                .replace("U1", "U2")
                .replace("x=\"8\" y=\"1\"", "x=\"23\" y=\"6\"")
                .replace("rotation=\"90\"", "rotation=\"0\" mirror=\"true\"")
        )
    }

    fn footprint() -> OutlineFootprint {
        OutlineFootprint {
            width_mm: 1.0,
            inward_mm: 0.2,
            outward_mm: 1.0,
        }
    }

    #[test]
    fn surviving_courtyard_does_not_hide_unresolved_source_references() {
        for (feature, dictionary) in [
            ("<UserPrimitiveRef id=\"missing\"/>", ""),
            ("<StandardPrimitiveRef id=\"missing\"/>", ""),
            (
                "<UserPrimitiveRef id=\"outer\"/>",
                r#"<DictionaryUser units="MILLIMETER"><EntryUser id="outer"><UserSpecial><Circle diameter="1"/><UserPrimitiveRef id="missing"/></UserSpecial></EntryUser></DictionaryUser>"#,
            ),
            (
                "<UserPrimitiveRef id=\"outer\"/>",
                r#"<DictionaryUser units="MILLIMETER"><EntryUser id="outer"><UserSpecial><Circle diameter="1"/></UserSpecial></EntryUser><EntryUser id="outer"><UserSpecial><UserPrimitiveRef id="missing"/></UserSpecial></EntryUser></DictionaryUser>"#,
            ),
        ] {
            let xml = fixture()
                .replace("</Content>", &format!("{dictionary}</Content>"))
                .replacen("</LayerFeature>", &format!("<Set componentRef=\"U1\"><Features><Location x=\"19\" y=\"1\"/>{feature}</Features></Set></LayerFeature>"), 1);
            let error = analyze(&xml, footprint(), Resolution::default()).unwrap_err();
            assert!(error.to_string().contains("missing"), "{error:#}");
        }
    }

    #[test]
    fn shared_nested_primitives_are_valid_but_cycles_are_unsupported() {
        let dictionary = r#"<DictionaryUser units="MILLIMETER">
          <EntryUser id="outer"><UserSpecial><UserPrimitiveRef id="inner"/><UserPrimitiveRef id="inner"/></UserSpecial></EntryUser>
          <EntryUser id="inner"><UserSpecial><Circle diameter="1"/></UserSpecial></EntryUser>
          </DictionaryUser>"#;
        let xml = fixture().replace("</Content>", &format!("{dictionary}</Content>"))
            .replacen("</LayerFeature>", r#"<Set componentRef="U1"><Features><Location x="8" y="3"/><UserPrimitiveRef id="outer"/></Features></Set></LayerFeature>"#, 1);
        let report = analyze(&xml, footprint(), Resolution::default()).unwrap();
        assert_eq!(report["evidence"].as_array().unwrap().len(), 2);
        let cyclic = xml.replace(
            "<Circle diameter=\"1\"/>",
            "<UserPrimitiveRef id=\"outer\"/>",
        );
        let error = analyze(&cyclic, footprint(), Resolution::default()).unwrap_err();
        assert!(error.to_string().contains("cyclic"), "{error:#}");
    }

    #[test]
    fn zero_count_board_repeat_cannot_mix_substrate_and_evidence() {
        let xml = fixture().replace("<StepRef name=\"board\"/>", "<StepRef name=\"panel\"/>")
            .replace("<Step name=\"board\"", r#"<Step name="panel" type="PALLET"><StepRepeat stepRef="unused" nx="0" ny="1"/><StepRepeat stepRef="board" nx="1" ny="1"/></Step>
              <Step name="unused" type="BOARD"><Profile><Polygon><PolyBegin x="100" y="100"/><PolyStepSegment x="120" y="100"/><PolyStepSegment x="120" y="110"/><PolyStepSegment x="100" y="110"/><PolyStepSegment x="100" y="100"/></Polygon></Profile></Step>
              <Step name="board""#);
        let error = analyze(&xml, footprint(), Resolution::default()).unwrap_err();
        assert!(
            error.to_string().contains("one board definition"),
            "{error:#}"
        );
    }

    #[test]
    fn fragmented_courtyard_joins_by_component_and_an_open_one_is_bounded() {
        let xml = fixture();
        let start = xml.find("<LayerFeature layerRef=\"F.Courtyard\">").unwrap();
        let end = start + xml[start..].find("</LayerFeature>").unwrap();
        let lines = [(0, 0, 4, 0), (4, 2, 4, 0), (0, 2, 4, 2), (0, 2, 0, 0)];
        let sets = |set: &str| {
            lines.iter().map(|(x1, y1, x2, y2)| format!(r#"<{set}><Features><Xform rotation="90"/><Location x="8" y="1"/><Line startX="{x1}" startY="{y1}" endX="{x2}" endY="{y2}"><LineDesc lineWidth="0.05" lineEnd="ROUND"/></Line></Features></Set>"#)).collect::<Vec<_>>()
        };
        // Separate sets with no component reference join where they meet.
        for (set, count) in [
            ("Set componentRef=\"U1\"", 4),
            ("Set componentRef=\"U1\"", 3),
            ("Set", 4),
            ("Set", 3),
        ] {
            let mut xml = xml.clone();
            xml.replace_range(
                start..end,
                &format!(
                    "<LayerFeature layerRef=\"F.Courtyard\">{}",
                    sets(set)[..count].join("")
                ),
            );
            let imported =
                import_design(&Ipc2581::parse(&xml).unwrap(), Resolution::default()).unwrap();
            let (evidence, _) = courtyard_evidence(&imported, Resolution::default()).unwrap();
            let top = &evidence[0];
            assert_eq!(top.id.matches("feature-").count(), count);
            // Without its local x=0 side (board y=1) the courtyard does not
            // close, so the box around its three sides blocks the whole
            // rectangle, the open side included.
            let query = top.region.prepare_query();
            for (point, inside) in [
                ((7.0, 3.0), -0.9),
                ((7.0, 1.05), 0.0),
                ((7.0, 0.9), f64::NAN),
            ] {
                let mm = query
                    .signed_distance(Point::new(point.0, point.1))
                    .unwrap()
                    .mm;
                if inside.is_nan() {
                    assert!(mm > 0.0, "{point:?}: {mm}");
                } else {
                    assert!(mm < inside, "{point:?}: {mm}");
                }
            }
        }
    }

    fn fragmented_rectangle_with(extra: Vec<ContourBuf>) -> Vec<ContourBuf> {
        let point = |x, y| Point::new(x, y);
        let mut contours = [
            (point(0.0, 0.0), point(10.0, 0.0)),
            (point(10.0, 0.0), point(10.0, 6.0)),
            (point(10.0, 6.0), point(0.0, 6.0)),
            (point(0.0, 6.0), point(0.0, 0.0)),
        ]
        .into_iter()
        .map(|(start, end)| ContourBuf::new(vec![PathCmd::move_to(start), PathCmd::line_to(end)]))
        .collect::<Vec<_>>();
        contours.extend(extra);
        contours
    }

    fn open_line(start: Point, end: Point) -> ContourBuf {
        ContourBuf::new(vec![PathCmd::move_to(start), PathCmd::line_to(end)])
    }

    fn classify(contours: &[ContourBuf]) -> Courtyard {
        courtyard_region(contours, Resolution::default()).unwrap()
    }

    #[test]
    fn rotated_triangles_share_a_diagonal_without_filling_the_concavity() {
        let rotate = |x: f64, y: f64| Point::new(x - y, x + y);
        let a = rotate(0.0, 0.0);
        let b = rotate(4.0, 0.0);
        let c = rotate(1.0, 1.0);
        let d = rotate(0.0, 4.0);
        let mut lines = vec![
            open_line(a, c),
            open_line(b, c),
            open_line(a, b),
            open_line(d, a),
            open_line(c, d),
        ];
        for _ in 0..lines.len() {
            lines.rotate_left(1);
            let Courtyard::ConservativelyEnclosed(region) = classify(&lines) else {
                panic!("expected both triangles")
            };
            assert!((region.area() - 8.0).abs() < 1e-9);
        }
        lines[4] = open_line(c, Point::new(d.x.next_up(), d.y));
        assert!(matches!(classify(&lines), Courtyard::Malformed(_)));
    }

    #[test]
    fn full_and_subdivided_sides_enclose_the_same_area_in_any_order() {
        let [a, b, c, d, e, f] = [
            (0., 0.),
            (10., 0.),
            (10., 6.),
            (0., 6.),
            (0., 2.),
            (10., 2.),
        ]
        .map(|(x, y)| Point::new(x, y));
        let mut lines = [
            (b, c),
            (c, d),
            (d, a),
            (a, b),
            (d, e),
            (f, c),
            (a, e),
            (b, f),
            (e, f),
        ]
        .map(|(p, q)| open_line(p, q));
        for _ in 0..lines.len() {
            let Courtyard::ConservativelyEnclosed(region) = classify(&lines) else {
                panic!("expected shared sides")
            };
            assert!((region.area() - 60.).abs() < 1e-9);
            lines.rotate_left(1);
        }
    }

    #[test]
    fn even_a_retraced_exterior_spur_is_not_a_loop() {
        let a = Point::ZERO;
        let b = Point::new(-1.0, 0.0);
        let lines = fragmented_rectangle_with(vec![open_line(a, b), open_line(b, a)]);
        assert!(matches!(classify(&lines), Courtyard::Malformed(_)));
    }

    #[test]
    fn shared_courtyard_edges_still_require_a_complete_enclosure() {
        let mut contours = fragmented_rectangle_with(vec![
            open_line(Point::new(0.0, 6.0), Point::new(10.0, 6.0)),
            open_line(Point::new(0.0, 6.0), Point::new(0.0, 2.0)),
            open_line(Point::new(0.0, 2.0), Point::new(10.0, 2.0)),
            open_line(Point::new(10.0, 2.0), Point::new(10.0, 6.0)),
        ]);
        let Courtyard::ConservativelyEnclosed(region) = classify(&contours) else {
            panic!("expected shared enclosure")
        };
        assert!((region.area() - 60.0).abs() < 1e-9);
        contours.remove(0);
        assert!(matches!(classify(&contours), Courtyard::Malformed(_)));
    }

    #[test]
    fn fragmented_enclosure_allows_only_fully_enclosed_open_components() {
        let center_marks = vec![
            open_line(Point::new(4.0, 2.0), Point::new(6.0, 2.0)),
            open_line(Point::new(5.0, 1.0), Point::new(5.0, 3.0)),
        ];
        let Courtyard::Closed(expected) = classify(&fragmented_rectangle_with(Vec::new())) else {
            panic!("expected closed loop")
        };
        let Courtyard::ConservativelyEnclosed(accepted) =
            classify(&fragmented_rectangle_with(center_marks))
        else {
            panic!("expected enclosed marks")
        };
        assert!(accepted.difference(&expected).unwrap().is_empty());
        assert!(expected.difference(&accepted).unwrap().is_empty());

        for y in [6.0, 7.0] {
            let outside = open_line(Point::new(4.0, y), Point::new(6.0, y));
            assert!(matches!(
                classify(&fragmented_rectangle_with(vec![outside])),
                Courtyard::Malformed(_)
            ));
        }
    }

    #[test]
    fn open_only_and_curves_bulging_outside_are_rejected() {
        assert!(matches!(
            classify(&[open_line(Point::new(1.0, 1.0), Point::new(2.0, 1.0))]),
            Courtyard::Malformed(_)
        ));

        // Both endpoints are inside, but the upper semicircle reaches y=7.
        let arc = ContourBuf::new(vec![
            PathCmd::move_to(Point::new(1.0, 3.0)),
            PathCmd::arc_to(Point::new(9.0, 3.0), Point::new(5.0, 3.0), false),
        ]);
        assert!(matches!(
            classify(&fragmented_rectangle_with(vec![arc])),
            Courtyard::Malformed(_)
        ));
    }

    #[test]
    fn reversed_curve_join_preserves_the_enclosed_side_and_uncertainty() {
        let arc = ContourBuf::new(vec![
            PathCmd::move_to(Point::new(2.0, 0.0)),
            PathCmd::arc_to(Point::new(-2.0, 0.0), Point::new(0.0, 0.0), false),
        ])
        .with_uncertainty(0.001);
        // Joining starts with this line and must reverse the arc.
        let line = ContourBuf::new(vec![
            PathCmd::move_to(Point::new(2.0, 0.0)),
            PathCmd::line_to(Point::new(-2.0, 0.0)),
        ]);
        let Courtyard::Closed(region) = classify(&[line, arc]) else {
            panic!("expected closed semicircle")
        };
        assert!(
            region
                .prepare_query()
                .signed_distance(Point::new(0.0, 1.0))
                .unwrap()
                .mm
                < -0.9
        );
        assert!(
            region
                .prepare_query()
                .signed_distance(Point::new(0.0, -1.0))
                .unwrap()
                .mm
                > 0.9
        );
        assert!(region.uncertainty_mm >= 0.001);
    }

    #[test]
    fn courtyard_occurrences_fill_hollow_envelopes_on_both_sides() {
        let ipc = Ipc2581::parse(&fixture()).unwrap();
        let imported = import_design(&ipc, Resolution::default()).unwrap();
        let (evidence, ignored) = courtyard_evidence(&imported, Resolution::default()).unwrap();
        assert!(ignored.is_empty());
        assert_eq!(
            evidence.len(),
            2,
            "both components have applicable evidence"
        );
        let top = &evidence[0].region;
        let bottom = &evidence[1].region;
        assert!(
            top.prepare_query()
                .signed_distance(Point::new(7.0, 3.0))
                .unwrap()
                .mm
                < -0.9
        );
        assert!(
            bottom
                .prepare_query()
                .signed_distance(Point::new(21.0, 7.0))
                .unwrap()
                .mm
                < -0.9
        );
        assert!(
            top.prepare_query()
                .signed_distance(Point::new(3.0, 7.0))
                .unwrap()
                .mm
                > 0.0
        );
        let report = analyze(&fixture(), footprint(), Resolution::default()).unwrap();
        assert_eq!(report["manufacturing_ready"], false);
        assert!(
            report["intervals"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["state"] == "Eligible")
        );
        // The profile cutout is substrate a landing may lack, never an
        // outline a tab could sit on.
        assert!(
            report["intervals"]
                .as_array()
                .unwrap()
                .iter()
                .all(|i| i["ring"] == 0)
        );
        assert!(report["intervals"].as_array().unwrap().iter().any(|i| {
            i["state"] == "Blocked"
                && i["obstacles"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|id| id.as_str().unwrap().contains("B.Courtyard:U2"))
        }));
    }

    #[test]
    fn absent_courtyard_is_disclosed_without_poisoning_supplied_evidence() {
        let xml = fixture().replace(
            "<Component refDes=\"U2\"",
            "<Component refDes=\"NO_COURTYARD\"",
        );
        let report = analyze(&xml, footprint(), Resolution::default()).unwrap();
        let original = analyze(&fixture(), footprint(), Resolution::default()).unwrap();
        assert_eq!(report["intervals"], original["intervals"]);
        assert_eq!(
            report["ignored_footprints"],
            json!(["NO_COURTYARD:component-1"])
        );
        assert_eq!(
            report["policy"]["missing_courtyard"],
            "use-embedded-model-if-available"
        );
        assert!(
            report["intervals"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["state"] == "Eligible")
        );
        assert!(
            report["intervals"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["state"] == "Blocked")
        );
    }

    #[test]
    fn an_invalid_footprint_is_an_error() {
        let invalid = OutlineFootprint {
            width_mm: 0.0,
            ..footprint()
        };
        assert!(analyze(&fixture(), invalid, Resolution::default()).is_err());
    }

    #[test]
    fn plating_the_outline_cuts_through_blocks_the_edge_it_sits_on() {
        // A castellation on the bottom edge, a plated hole just inside it
        // within the perforations' reach, one touching the end of that reach,
        // and the castellation's padstack well inside the board: the first
        // three are evidence, the last is ordinary copper.
        let xml = fixture()
            .replace(
                "<Step name=\"board\"",
                r#"<Layer name="Drill" layerFunction="DRILL" side="ALL"/><Step name="board""#,
            )
            .replace(
                "<Datum x=\"0\" y=\"0\"/>",
                r#"<PadStackDef name="edge"><PadstackHoleDef name="h" diameter="0.6" platingStatus="PLATED" plusTol="0" minusTol="0" x="0" y="0"/>
                   <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><RectCenter width="1" height="1"/></PadstackPadDef></PadStackDef>
                   <Datum x="0" y="0"/>"#,
            )
            .replace(
                "<LayerFeature layerRef=\"F.Courtyard\">",
                r#"<LayerFeature layerRef="TOP"><Set><Pad padstackDefRef="edge"><Location x="16" y="0"/></Pad></Set>
                   <Set><Pad padstackDefRef="edge"><Location x="16" y="5"/></Pad></Set></LayerFeature>
                   <LayerFeature layerRef="Drill"><Set><Hole name="H1" diameter="0.6" platingStatus="PLATED" plusTol="0" minusTol="0" x="16" y="0"/></Set>
                   <Set><Hole name="H2" diameter="0.6" platingStatus="PLATED" plusTol="0" minusTol="0" x="16" y="5"/></Set>
                   <Set><Hole name="H3" diameter="0.6" platingStatus="PLATED" plusTol="0" minusTol="0" x="4" y="0.35"/></Set>
                   <Set><Hole name="H4" diameter="0.6" platingStatus="PLATED" plusTol="0" minusTol="0" x="10" y="0.5"/></Set></LayerFeature>
                   <LayerFeature layerRef="F.Courtyard">"#,
            );
        let report = analyze(&xml, footprint(), Resolution::default()).unwrap();
        let plating = report["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .filter(|id| id.starts_with("plating:"))
            .collect::<Vec<_>>();
        assert_eq!(plating.len(), 4, "{plating:?}");
        assert!(plating.iter().any(|id| id.starts_with("plating:TOP:")));
        assert!(plating.iter().any(|id| id.starts_with("plating:Drill:")));
        // The 1 mm footprint is blocked wherever it would come within 1 mm
        // of either, and nowhere else because of them.
        let touched = report["intervals"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| {
                i["obstacles"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|id| id.as_str().unwrap().starts_with("plating:"))
            })
            .collect::<Vec<_>>();
        assert!(touched.iter().any(|i| i["state"] == "Blocked"));
        for interval in touched {
            assert_ne!(interval["state"], "Eligible");
            assert_eq!(interval["start"][1], 0.0);
            assert_eq!(interval["end"][1], 0.0);
            let (lo, hi) = (
                interval["start"][0].as_f64().unwrap(),
                interval["end"][0].as_f64().unwrap(),
            );
            let near = |x: f64| lo.min(hi) > x - 2.1 && lo.max(hi) < x + 2.1;
            assert!(near(16.0) || near(4.0) || near(10.0), "{lo} {hi}");
        }
    }
}
