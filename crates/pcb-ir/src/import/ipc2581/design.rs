//! Importing a parsed IPC-2581 file into one [`Design`].

use super::*;

/// Import the complete source design once, retaining step-local geometry.
pub fn import_design(ipc: &Ipc2581, resolution: Resolution) -> Result<Design> {
    let mut geometry = extract_layout(ipc)?;
    let slot_layer_order =
        ExtractContext::for_layers(ipc, resolution, &mut geometry).slot_layer_order;
    ipc.ecad().context("IPC-2581 file has no ECAD section")?;
    import_design_inner(
        ipc,
        None,
        geometry,
        FlippedRotationDefect::of(ipc),
        slot_layer_order,
        resolution,
        |_, _| true,
    )
}

/// Like [`import_design`], but consumes `ipc`, skips non-fabrication layers
/// where `keep_layer` returns `false`, and frees each chunk's parsed
/// `LayerFeature`s as soon as they are extracted so the IPC AST and IR
/// geometry do not coexist at full size.
pub fn import_design_owned(
    mut ipc: Ipc2581,
    resolution: Resolution,
    keep_layer: impl Fn(&ipc2581::types::Step, &Layer) -> bool + Sync,
) -> Result<Design> {
    let mut geometry = extract_layout(&ipc)?;
    let defect = FlippedRotationDefect::of(&ipc);
    let slot_layer_order =
        ExtractContext::for_layers(&ipc, resolution, &mut geometry).slot_layer_order;
    let ecad = ipc
        .take_ecad()
        .context("IPC-2581 file has no ECAD section")?;
    import_design_inner(
        &ipc,
        Some(ecad),
        geometry,
        defect,
        slot_layer_order,
        resolution,
        keep_layer,
    )
}

fn import_design_inner(
    ipc: &Ipc2581,
    mut owned_ecad: Option<ipc2581::types::Ecad>,
    mut geometry: GeometryDocument,
    flipped_rotation_defect: Option<FlippedRotationDefect>,
    slot_layer_order: Option<Vec<Symbol>>,
    resolution: Resolution,
    keep_layer: impl Fn(&ipc2581::types::Step, &Layer) -> bool + Sync,
) -> Result<Design> {
    use rayon::prelude::*;

    fn ecad_of<'a>(
        ipc: &'a Ipc2581,
        owned: &'a Option<ipc2581::types::Ecad>,
    ) -> &'a ipc2581::types::Ecad {
        owned.as_ref().unwrap_or_else(|| ipc.ecad().unwrap())
    }
    let step_ids: Vec<u32> = ecad_of(ipc, &owned_ecad)
        .cad_data
        .steps
        .iter()
        .map(|step| ensure_layout_step_for_step(&mut geometry, step))
        .collect();
    let step_net_shorts: Vec<Vec<(Symbol, ipc2581::types::NetShort)>> = ecad_of(ipc, &owned_ecad)
        .cad_data
        .steps
        .iter()
        .map(|step| {
            step.layer_features
                .iter()
                .flat_map(|l| l.net_shorts.iter().cloned().map(|s| (l.layer_ref, s)))
                .collect()
        })
        .collect();

    if let Some(e) = &mut owned_ecad {
        let layers = &e.cad_data.layers;
        for step in &mut e.cad_data.steps {
            let kept: std::collections::HashSet<Symbol> = layers
                .iter()
                .filter(|l| l.layer_function.is_fabrication() || keep_layer(step, l))
                .map(|l| l.name)
                .collect();
            step.layer_features
                .retain(|lf| kept.contains(&lf.layer_ref));
        }
    }

    let global_diagnostics = Span::new(0, geometry.diagnostics.len() as u32);
    let mut layer_diagnostics = HashMap::new();
    let mut step_layers = Vec::new();
    geometry.arena.recompute_bounds();

    let chunk_size = crate::pool().current_num_threads().max(1);
    for (step_idx, &step_id) in step_ids.iter().enumerate() {
        let n_layers = ecad_of(ipc, &owned_ecad).cad_data.layers.len();
        for base in (0..n_layers).step_by(chunk_size) {
            let end = (base + chunk_size).min(n_layers);
            let extracted = {
                let cad = &ecad_of(ipc, &owned_ecad).cad_data;
                let step = &cad.steps[step_idx];
                let mut context = ExtractContext::new(ipc.interner(), ipc.content(), resolution);
                context.slot_layer_order = slot_layer_order.clone();
                context.enter_step(step);
                crate::pool().install(|| {
                    cad.layers[base..end]
                        .par_iter()
                        .enumerate()
                        .filter(|(_, layer)| keep_layer(step, layer))
                        .map(|(offset, source_layer)| {
                            let mut local = GeometryDocument::new();
                            let doc_layer = append_step_layer(
                                &context,
                                &mut local,
                                step,
                                &cad.layers,
                                source_layer,
                                ipc.resolve(source_layer.name),
                            )?;
                            local.arena.recompute_bounds();
                            Ok::<_, anyhow::Error>((base + offset, doc_layer.is_some(), local))
                        })
                        .collect::<Result<Vec<_>>>()
                })?
            };
            if let Some(e) = &mut owned_ecad {
                let chunk = &e.cad_data.layers[base..end];
                for lf in &mut e.cad_data.steps[step_idx].layer_features {
                    if chunk
                        .iter()
                        .any(|l| l.name == lf.layer_ref && !l.layer_function.is_fabrication())
                    {
                        lf.sets = Vec::new();
                        lf.features = Vec::new();
                    }
                }
            }
            for (layer_index, has_layer, local) in extracted {
                let feature_start = geometry.features.len() as u32;
                let diagnostic_start = geometry.diagnostics.len() as u32;
                let document_layer = merge_layer_doc(&mut geometry, local, has_layer);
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
    }

    let ecad = ecad_of(ipc, &owned_ecad);
    crate::dialects::ipc::process::normalize_doc_bounds(&mut geometry);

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
            .zip(step_net_shorts)
            .map(|(step, net_shorts)| StepDefinition {
                name: step.name,
                step_type: step.step_type,
                datum: step.datum,
                step_repeats: step.step_repeats.clone(),
                net_shorts,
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

fn merge_layer_doc(
    target: &mut GeometryDocument,
    local: GeometryDocument,
    has_layer: bool,
) -> Option<u32> {
    let shift = |s: Span, base: u32| {
        if s.is_empty() {
            Span::EMPTY
        } else {
            Span::new(s.start + base, s.count)
        }
    };
    target.diagnostics.extend(local.diagnostics);
    if !has_layer {
        return None;
    }
    let (
        layer_idx,
        cmds_base,
        contours_base,
        paths_base,
        placements_base,
        groups_base,
        pin_refs_base,
        spec_refs_base,
        sets_base,
        features_base,
    ) = (
        target.layers.len() as u32,
        target.arena.cmds.len() as u32,
        target.arena.contours.len() as u32,
        target.arena.paths.len() as u32,
        target.feature_placements.len() as u32,
        target.feature_placement_groups.len() as u32,
        target.pin_refs.len() as u32,
        target.spec_refs.len() as u32,
        target.feature_sets.len() as u32,
        target.features.len() as u32,
    );
    target.arena.cmds.extend(local.arena.cmds);
    target
        .arena
        .contours
        .extend(local.arena.contours.into_iter().map(|mut c| {
            c.cmds = shift(c.cmds, cmds_base);
            c
        }));
    target
        .arena
        .paths
        .extend(local.arena.paths.into_iter().map(|mut p| {
            p.contours = shift(p.contours, contours_base);
            p
        }));
    target.feature_placements.extend(local.feature_placements);
    target
        .feature_placement_groups
        .extend(local.feature_placement_groups.into_iter().map(|mut g| {
            g.placements = shift(g.placements, placements_base);
            g.features = shift(g.features, features_base);
            g
        }));
    target.pin_refs.extend(local.pin_refs);
    target.spec_refs.extend(local.spec_refs);
    target
        .feature_sets
        .extend(local.feature_sets.into_iter().map(|mut s| {
            s.layer = layer_idx;
            s.spec_refs = shift(s.spec_refs, spec_refs_base);
            s.features = shift(s.features, features_base);
            s
        }));
    target
        .features
        .extend(local.features.into_iter().map(|mut f| {
            f.spec_refs = shift(f.spec_refs, spec_refs_base);
            f.set = f.set.map(|s| s + sets_base);
            f.placement_group = f.placement_group.map(|g| g + groups_base);
            f.paths = shift(f.paths, paths_base);
            f.pin_refs = shift(f.pin_refs, pin_refs_base);
            f
        }));
    target.layers.extend(local.layers.into_iter().map(|mut l| {
        l.spec_refs = shift(l.spec_refs, spec_refs_base);
        l.sets = shift(l.sets, sets_base);
        l.features = shift(l.features, features_base);
        l
    }));
    Some(layer_idx)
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
