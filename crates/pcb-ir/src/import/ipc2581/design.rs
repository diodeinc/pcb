//! Importing a parsed IPC-2581 file into one [`Design`].

use super::*;

/// Import the complete source design once, retaining step-local geometry.
pub fn import_design(ipc: &Ipc2581, resolution: Resolution) -> Result<Design> {
    let ecad = ipc.ecad().context("IPC-2581 file has no ECAD section")?;
    let mut geometry = extract_layout(ipc)?;

    // The layout traversal only needs reachable steps, while the canonical
    // document retains every source step definition.
    let step_ids = ecad
        .cad_data
        .steps
        .iter()
        .map(|step| ensure_layout_step_for_step(&mut geometry, step))
        .collect::<Vec<_>>();

    let mut context = ExtractContext::for_layers(ipc, resolution, &mut geometry);
    let global_diagnostics = Span::new(0, geometry.diagnostics.len() as u32);
    let mut layer_diagnostics = HashMap::new();
    let mut step_layers = Vec::new();
    for (step, &step_id) in ecad.cad_data.steps.iter().zip(&step_ids) {
        context.enter_step(step);
        for (layer_index, source_layer) in ecad.cad_data.layers.iter().enumerate() {
            let feature_start = geometry.features.len() as u32;
            let diagnostic_start = geometry.diagnostics.len() as u32;
            let document_layer = append_step_layer(
                &context,
                &mut geometry,
                step,
                &ecad.cad_data.layers,
                source_layer,
                ipc.resolve(source_layer.name),
            )?;
            let diagnostics = Span::new(
                diagnostic_start,
                geometry.diagnostics.len() as u32 - diagnostic_start,
            );
            if !diagnostics.is_empty() {
                layer_diagnostics.insert((step_id, LayerId(layer_index as u32)), diagnostics);
            }
            let Some(document_layer) = document_layer else {
                continue;
            };
            for definition in feature_start..geometry.features.len() as u32 {
                let feature = &mut geometry.features[definition as usize];
                feature.source.definition = Some(definition);
                if let Some(group) = feature.placement_group {
                    feature.source_placement = Some(
                        geometry.feature_placement_groups[group as usize]
                            .placements
                            .start,
                    );
                }
            }
            step_layers.push(StepLayer {
                step: step_id,
                layer: LayerId(layer_index as u32),
                document_layer,
            });
        }
    }
    crate::dialects::ipc::process::normalize_bounds(&mut geometry);

    let mut packages = Vec::new();
    let mut package_ids = HashMap::<Symbol, Vec<PackageDefinitionId>>::new();
    for (step, &step_id) in ecad.cad_data.steps.iter().zip(&step_ids) {
        for (source_index, package) in step.packages.iter().enumerate() {
            let id = PackageDefinitionId(packages.len() as u32);
            package_ids.entry(package.name).or_default().push(id);
            packages.push(PackageDefinition {
                step: step_id,
                source_index: source_index as u32,
                source: package.clone(),
            });
        }
    }

    let flipped_rotation_defect = FlippedRotationDefect::of(ipc);
    let bom_references = bom_references_by_designator(ipc.boms());
    let primary_bom = crate::dialects::ipc::design::primary_bom(ipc.content(), ipc.boms());
    let mut components = Vec::new();
    for (step, &step_id) in ecad.cad_data.steps.iter().zip(&step_ids) {
        for (source_index, component) in step.components.iter().enumerate() {
            let mut xform = component.xform;
            let corrected_source_rotation = flipped_rotation_defect
                .as_ref()
                .zip(xform.as_mut().filter(|xform| xform.mirror))
                .map(|(defect, xform)| {
                    let source = xform.rotation;
                    xform.rotation = defect.standard_rotation(source);
                    source
                });
            let placement = ipc_placement(
                Point::new(component.location.x, component.location.y),
                xform,
            );
            // A packageRef names its own Step's Package; only a name the Step
            // lacks resolves across Steps.
            let package = component.package_ref.and_then(|reference| {
                let candidates = package_ids.get(&reference)?;
                candidates
                    .iter()
                    .find(|id| packages[id.0 as usize].step == step_id)
                    .or(candidates.first())
                    .copied()
            });
            // A BOM that lists Steps speaks only for those.
            let bom_references = component
                .ref_des
                .and_then(|reference| bom_references.get(&reference))
                .into_iter()
                .flatten()
                .copied()
                .filter(|reference| {
                    ipc.boms()[reference.bom as usize]
                        .header
                        .as_ref()
                        .is_none_or(|header| {
                            header.step_refs.is_empty() || header.step_refs.contains(&step.name)
                        })
                })
                .collect::<Vec<_>>();
            let population = population_state(ipc.boms(), &bom_references, primary_bom);
            components.push(ComponentDefinition {
                step: step_id,
                source_index: source_index as u32,
                source: component.clone(),
                package,
                bom_references,
                local_from_component: placement.transform,
                corrected_source_rotation,
                population,
            });
        }
    }

    Ok(Design {
        strings: ipc.interner().clone(),
        revision: ipc.revision().to_owned(),
        content: ipc.content().clone(),
        specs: ecad.cad_header.specs.clone(),
        logistic_header: ipc.logistic_header().cloned(),
        history_record: ipc.history_record().cloned(),
        boms: ipc.boms().to_vec(),
        avl: ipc.avl().cloned(),
        geometry,
        layer_definitions: ecad.cad_data.layers.clone(),
        stackups: ecad.cad_data.stackups.clone(),
        steps: ecad
            .cad_data
            .steps
            .iter()
            .map(|step| StepDefinition {
                name: step.name,
                step_type: step.step_type,
                datum: step.datum,
                step_repeats: step.step_repeats.clone(),
                net_shorts: step
                    .layer_features
                    .iter()
                    .flat_map(|layer| {
                        layer
                            .net_shorts
                            .iter()
                            .cloned()
                            .map(|short| (layer.layer_ref, short))
                    })
                    .collect(),
            })
            .collect(),
        step_layers,
        packages,
        components,
        flipped_rotation_defect,
        layer_diagnostics,
        global_diagnostics,
    })
}

/// Every BOM reference designator by name, in BOM order.
fn bom_references_by_designator(
    boms: &[ipc2581::types::Bom],
) -> HashMap<Symbol, Vec<BomReferenceId>> {
    let mut references = HashMap::<Symbol, Vec<BomReferenceId>>::new();
    for (bom_index, bom) in boms.iter().enumerate() {
        for (item_index, item) in bom.items.iter().enumerate() {
            for (designator_index, designator) in item.designators.iter().enumerate() {
                if let ipc2581::types::BomDesignator::Reference(reference) = designator {
                    references
                        .entry(reference.name)
                        .or_default()
                        .push(BomReferenceId {
                            bom: bom_index as u32,
                            item: item_index as u32,
                            designator: designator_index as u32,
                        });
                }
            }
        }
    }
    references
}

/// A component's population in the BOM that speaks for it. Other BOMs
/// populate other variants; only that BOM disagreeing with itself conflicts.
fn population_state(
    boms: &[ipc2581::types::Bom],
    references: &[BomReferenceId],
    primary_bom: Option<u32>,
) -> Population {
    let preferred = BomReferenceId::preferred(references, primary_bom);
    references
        .iter()
        .filter(|id| Some(id.bom) == preferred.map(|preferred| preferred.bom))
        .filter_map(|id| bom_reference(boms, *id)?.populate)
        .map(|populate| {
            if populate {
                Population::Populate
            } else {
                Population::DoNotPopulate
            }
        })
        .fold(Population::Unspecified, |state, incoming| match state {
            Population::Unspecified => incoming,
            Population::Conflicting => Population::Conflicting,
            state if state == incoming => state,
            Population::Populate | Population::DoNotPopulate => Population::Conflicting,
        })
}

pub(super) fn bom_reference(
    boms: &[ipc2581::types::Bom],
    reference: BomReferenceId,
) -> Option<&ipc2581::types::BomRefDes> {
    let designator = boms
        .get(reference.bom as usize)?
        .items
        .get(reference.item as usize)?
        .designators
        .get(reference.designator as usize)?;
    match designator {
        ipc2581::types::BomDesignator::Reference(reference) => Some(reference),
        _ => None,
    }
}

#[cfg(test)]
pub(super) fn extract_layer(
    ipc: &Ipc2581,
    layer_name: &str,
    resolution: Resolution,
) -> Result<GeometryDocument> {
    extract_layer_for_view(ipc, layer_name, ArtworkScope::ArrayFlattened, resolution)
}

#[cfg(test)]
pub(super) fn extract_layer_for_view(
    ipc: &Ipc2581,
    layer_name: &str,
    view: ArtworkScope,
    resolution: Resolution,
) -> Result<GeometryDocument> {
    let design = import_design(ipc, resolution)?;
    let layer = design
        .layer_id(layer_name)
        .with_context(|| format!("IPC-2581 layer '{layer_name}' was not found"))?;
    design.materialize_layer(layer, view)
}
