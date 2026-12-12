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
    pub region: ContourSet,
}

pub(super) struct Prepared {
    /// Overall stackup thickness, when the source states one.
    pub thickness_mm: Option<f64>,
    pub substrate: ContourSet,
    pub evidence: Vec<Evidence>,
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

/// Analyze one canonical board, including profile cutouts. No coverage is
/// inferred for unexported keep-outs, and no manufacturing allowances are
/// selected here. Unresolved courtyard references are unsupported.
pub fn analyze(xml: &str, footprint: OutlineFootprint, resolution: Resolution) -> Result<Value> {
    let ipc = Ipc2581::parse(xml).context("Failed to parse IPC-2581 input")?;
    let mut report = prepare(&ipc, footprint, resolution)?.report();
    report["source_xml_sha256"] = json!(hex::encode(Sha256::digest(xml.as_bytes())));
    Ok(report)
}

pub(super) fn prepare(
    ipc: &Ipc2581,
    footprint: OutlineFootprint,
    resolution: Resolution,
) -> Result<Prepared> {
    validate_courtyard_references(ipc)?;
    let thickness_mm = crate::accessors::IpcAccessor::new(ipc)
        .stackup_details()
        .and_then(|stackup| stackup.overall_thickness_mm)
        .filter(|t| t.is_finite() && *t > 0.0);
    // Keep small substrate cutouts and courtyard regions; accuracy remains the
    // caller's existing geometry budget (--accuracy-um in the CLI).
    let resolution = resolution.strict();
    let imported = import_design(ipc, resolution)?;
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
    let substrate = board_substrate(&imported, resolution)?;
    let (mut evidence, ignored_footprints) = courtyard_evidence(&imported, resolution)?;
    evidence.extend(edge_plating_evidence(
        &imported,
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
                "missing_courtyard": "ignore-footprint",
                "width_mm": footprint.width_mm, "inward_mm": footprint.inward_mm,
                "outward_mm": footprint.outward_mm,
                "accuracy_mm": resolution.accuracy.max_error_mm(),
                "significance_mm": resolution.tolerance_mm,
                "boundary_mm": TOLERANCE.boundary_mm, "numerical_mm": TOLERANCE.numerical_mm,
            },
            "limitations": [
                "Eligible means clear only of courtyards and of plating the outline cuts through, on the prepared polygon model; interval endpoints carry no guarantee.",
                "Closed courtyard contours are filled conservatively, regardless of outline ink styling. Both board sides are included without additional mirroring.",
                "Footprints without courtyard evidence contribute no obstruction and are listed in ignored_footprints. Clearance is conditional on supplied courtyards being complete; ignored physical components may overhang. Present but unusable courtyards are errors.",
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

fn courtyard_evidence(
    imported: &Design,
    resolution: Resolution,
) -> Result<(Vec<Evidence>, Vec<String>)> {
    let mut evidence = Vec::new();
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
        for group in groups {
            let region = if group.positive {
                courtyard_region(&group.contours, resolution)?
            } else {
                None
            };
            let Some(region) = region.filter(|r| !r.is_empty()) else {
                bail!(
                    "unusable courtyard on {} for {} ({})",
                    imported.resolve(layer.name),
                    group
                        .component
                        .map(|c| imported.resolve(c))
                        .unwrap_or("unassociated"),
                    group.sources.join(",")
                );
            };
            covered.push(group.component);
            let layer = imported.resolve(layer.name);
            evidence.push(Evidence {
                label: match group.component {
                    Some(c) => format!("{}'s courtyard on {layer}", imported.resolve(c)),
                    None => format!("an unassociated courtyard on {layer}"),
                },
                id: format!(
                    "courtyard:{layer}:{}:{}",
                    group
                        .component
                        .map(|c| imported.resolve(c))
                        .unwrap_or("unassociated"),
                    group.sources.join(",")
                ),
                region,
            });
        }
    }
    let mut ignored = Vec::new();
    for occurrence in imported.component_occurrences(ArtworkScope::Board)? {
        let component = imported
            .component_definition(occurrence.id.component)
            .unwrap();
        if component.source.ref_des.is_none() || !covered.contains(&component.source.ref_des) {
            ignored.push(format!(
                "{}:component-{}",
                component
                    .source
                    .ref_des
                    .map(|r| imported.resolve(r))
                    .unwrap_or("unnamed"),
                occurrence.id.component.0
            ));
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
fn validate_courtyard_references(ipc: &Ipc2581) -> Result<()> {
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
// exact, unambiguous endpoints within one component/layer occurrence. No gap
// snapping, hull, or ink-width envelope substitutes for missing source evidence.
fn courtyard_region(contours: &[ContourBuf], resolution: Resolution) -> Result<Option<ContourSet>> {
    let mut loops = Vec::new();
    let mut segments = Vec::new();
    let uncertainty = contours
        .iter()
        .map(|c| c.uncertainty_mm)
        .fold(0.0, f64::max);
    for contour in contours {
        if contour.cmds.last().is_some_and(|c| c.op == PathOp::Close) {
            loops.push(contour.clone());
        } else {
            segments.extend(contour.segments());
        }
    }
    let mut open_components = Vec::new();
    while let Some(first) = segments.pop() {
        let mut component = vec![first];
        let mut index = 0;
        while index < component.len() {
            let endpoints = [component[index].start(), component[index].end()];
            let mut candidate = 0;
            while candidate < segments.len() {
                if endpoints.contains(&segments[candidate].start())
                    || endpoints.contains(&segments[candidate].end())
                {
                    component.push(segments.remove(candidate));
                } else {
                    candidate += 1;
                }
            }
            index += 1;
        }
        let closed = component.iter().all(|segment| {
            [segment.start(), segment.end()].iter().all(|point| {
                component
                    .iter()
                    .map(|other| {
                        usize::from(other.start() == *point) + usize::from(other.end() == *point)
                    })
                    .sum::<usize>()
                    == 2
            })
        });
        if closed {
            loops.push(closed_component(component, uncertainty)?);
        } else if let Some(envelope) = rectangular_enclosure(&component) {
            loops.push(envelope.with_uncertainty(uncertainty));
        } else {
            open_components.push(component);
        }
    }
    if loops.is_empty() {
        return Ok(None);
    }
    let region = ContourSet::from_filled_contours(&loops, resolution)?;
    // An open component is harmless only when its entire conservative bounds
    // fit strictly inside the enclosure. Segment bboxes include curve extrema
    // (cubic control bounds are conservative); source and prepared-boundary
    // uncertainty plus the requested preparation error expand the proof
    // rectangle. This is not gap snapping: expansion can only reject evidence,
    // makes boundary contact fail, and gives axial lines a nonzero area that
    // survives the region representation.
    for component in open_components {
        let guard = uncertainty + region.uncertainty_mm + resolution.accuracy.max_error_mm();
        let bbox = component
            .iter()
            .fold(BBox::empty(), |bbox, segment| bbox.union(segment.bbox()))
            .expand(guard);
        if !bbox.is_valid()
            || bbox.width() <= 0.0
            || bbox.height() <= 0.0
            || !ContourSet::rectangle(bbox, resolution)
                .difference(&region)?
                .is_empty()
        {
            return Ok(None);
        }
    }
    Ok(Some(region))
}

// Overlapping courtyards can share corners and duplicate edges. The bounds
// are an enclosure only if all four complete sides were actually drawn.
fn rectangular_enclosure(segments: &[Segment]) -> Option<ContourBuf> {
    let bounds = segments
        .iter()
        .fold(BBox::empty(), |b, s| b.union(s.bbox()));
    let BBox { min, max } = bounds;
    if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
        return None;
    }
    let corners = [
        min,
        Point::new(max.x, min.y),
        max,
        Point::new(min.x, max.y),
        min,
    ];
    // A quarter turn can move a corner by a few ulps. Locate its source
    // vertex, then require exact endpoint matches, never bridging gaps.
    let mut vertices = corners;
    for vertex in &mut vertices {
        *vertex = segments
            .iter()
            .flat_map(|s| [s.start(), s.end()])
            .find(|p| p.distance_to(*vertex) <= pcb_ir::geom::tol::EPSILON_MM)?;
    }
    for edge in vertices.windows(2) {
        if !segments.iter().any(|s| {
            matches!(s, Segment::Line { start, end }
            if [*start, *end] == edge || [*end, *start] == edge)
        }) {
            return None;
        }
    }
    pcb_ir::geom::shapes::closed_polygon(corners[..4].to_vec())
}

fn closed_component(mut segments: Vec<Segment>, uncertainty: f64) -> Result<ContourBuf> {
    let first = segments.pop().context("empty closed courtyard component")?;
    let start = first.start();
    let mut end = first.end();
    let mut cmds = vec![PathCmd::move_to(start), first.to_path_cmd(false)];
    while end != start {
        let index = segments
            .iter()
            .position(|segment| segment.start() == end || segment.end() == end)
            .context("disconnected closed courtyard component")?;
        let segment = segments.remove(index);
        let reverse = segment.end() == end;
        end = if reverse {
            segment.start()
        } else {
            segment.end()
        };
        cmds.push(segment.to_path_cmd(reverse));
    }
    cmds.push(PathCmd::close());
    Ok(ContourBuf::new(cmds).with_uncertainty(uncertainty))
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
    fn fragmented_courtyard_joins_by_component_but_gaps_are_errors() {
        let xml = fixture();
        let start = xml.find("<LayerFeature layerRef=\"F.Courtyard\">").unwrap();
        let end = start + xml[start..].find("</LayerFeature>").unwrap();
        let lines = [(0, 0, 4, 0), (4, 2, 4, 0), (0, 2, 4, 2), (0, 2, 0, 0)];
        let sets = lines.iter().map(|(x1, y1, x2, y2)| format!(r#"<Set componentRef="U1"><Features><Xform rotation="90"/><Location x="8" y="1"/><Line startX="{x1}" startY="{y1}" endX="{x2}" endY="{y2}"><LineDesc lineWidth="0.05" lineEnd="ROUND"/></Line></Features></Set>"#)).collect::<Vec<_>>();
        for count in [4, 3] {
            let mut xml = xml.clone();
            xml.replace_range(
                start..end,
                &format!(
                    "<LayerFeature layerRef=\"F.Courtyard\">{}",
                    sets[..count].join("")
                ),
            );
            let imported =
                import_design(&Ipc2581::parse(&xml).unwrap(), Resolution::default()).unwrap();
            let result = courtyard_evidence(&imported, Resolution::default());
            if count == 3 {
                assert!(
                    result
                        .err()
                        .unwrap()
                        .to_string()
                        .contains("unusable courtyard")
                );
                continue;
            }
            let (evidence, _) = result.unwrap();
            let top = &evidence[0];
            assert!(
                top.region
                    .prepare_query()
                    .signed_distance(Point::new(7.0, 3.0))
                    .unwrap()
                    .mm
                    < -0.9
            );
            assert_eq!(top.id.matches("feature-").count(), 4);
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

    #[test]
    fn shared_courtyard_edges_still_require_a_complete_enclosure() {
        let mut contours = fragmented_rectangle_with(vec![
            open_line(Point::new(0.0, 6.0), Point::new(10.0, 6.0)),
            open_line(Point::new(0.0, 6.0), Point::new(0.0, 2.0)),
            open_line(Point::new(0.0, 2.0), Point::new(10.0, 2.0)),
            open_line(Point::new(10.0, 2.0), Point::new(10.0, 6.0)),
        ]);
        let region = courtyard_region(&contours, Resolution::default())
            .unwrap()
            .unwrap();
        assert!((region.area() - 60.0).abs() < 1e-9);
        contours.remove(0);
        assert!(
            courtyard_region(&contours, Resolution::default())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn fragmented_enclosure_allows_only_fully_enclosed_open_components() {
        let center_marks = vec![
            open_line(Point::new(4.0, 2.0), Point::new(6.0, 2.0)),
            open_line(Point::new(5.0, 1.0), Point::new(5.0, 3.0)),
        ];
        let expected = courtyard_region(
            &fragmented_rectangle_with(Vec::new()),
            Resolution::default(),
        )
        .unwrap()
        .unwrap();
        let accepted = courtyard_region(
            &fragmented_rectangle_with(center_marks),
            Resolution::default(),
        )
        .unwrap()
        .unwrap();
        assert!(accepted.difference(&expected).unwrap().is_empty());
        assert!(expected.difference(&accepted).unwrap().is_empty());

        for y in [6.0, 7.0] {
            let outside = open_line(Point::new(4.0, y), Point::new(6.0, y));
            assert!(
                courtyard_region(
                    &fragmented_rectangle_with(vec![outside]),
                    Resolution::default()
                )
                .unwrap()
                .is_none()
            );
        }
    }

    #[test]
    fn open_only_and_curves_bulging_outside_are_rejected() {
        assert!(
            courtyard_region(
                &[open_line(Point::new(1.0, 1.0), Point::new(2.0, 1.0))],
                Resolution::default()
            )
            .unwrap()
            .is_none()
        );

        // Both endpoints are inside, but the upper semicircle reaches y=7.
        let arc = ContourBuf::new(vec![
            PathCmd::move_to(Point::new(1.0, 3.0)),
            PathCmd::arc_to(Point::new(9.0, 3.0), Point::new(5.0, 3.0), false),
        ]);
        assert!(
            courtyard_region(&fragmented_rectangle_with(vec![arc]), Resolution::default())
                .unwrap()
                .is_none()
        );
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
        let region = courtyard_region(&[arc, line], Resolution::default())
            .unwrap()
            .unwrap();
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
        assert_eq!(report["policy"]["missing_courtyard"], "ignore-footprint");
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
