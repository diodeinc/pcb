//! Deriving the physical view from an IPC design.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result};
use ipc2581::Symbol;
use ipc2581::types::{LayerFunction, PackagePinElectricalType};

use super::*;
use crate::dialects::artwork;
use crate::dialects::ipc::stackup::{
    feature_definitely_spans_layer, feature_spans_layer, feature_spans_overlap,
    physical_stackup_layers,
};
use crate::dialects::ipc::{
    ArtworkScope, ArtworkTarget, Design, Feature, FeatureDomain, FeatureKind, FeatureOccurrence,
    SimpleShape, feature_occurrence_id, is_copper, layer_role, lower_layer_to_artwork_with,
    side_for_layer,
};
use crate::geom::dfm::BBoxIndex;
use crate::geom::{Polarity, Resolution, Span, tol};

#[derive(Debug, Clone, Default)]
struct FeatureEvidence {
    component_refs: Vec<Symbol>,
    pin: Option<Symbol>,
    geometry_ref: Option<Symbol>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PhysicalTerminationKey {
    component: ComponentOccurrenceId,
    pin: Symbol,
    padstack: Symbol,
    x: u64,
    y: u64,
}

impl PhysicalTerminationKey {
    fn new(component: ComponentOccurrenceId, pin: Symbol, padstack: Symbol, at: Point) -> Self {
        Self {
            component,
            pin,
            padstack,
            x: exact_coordinate(at.x),
            y: exact_coordinate(at.y),
        }
    }
}

fn exact_coordinate(value: f64) -> u64 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

impl Design {
    /// Derive surviving final copper lands without materializing unrelated physical
    /// layers.
    pub fn physical_lands(
        &self,
        scope: ArtworkScope,
        resolution: Resolution,
    ) -> Result<Vec<PhysicalLand>> {
        let components = self.component_index(scope)?;
        self.derive_physical_lands(scope, &components, false, &|_| true, resolution)
    }

    /// Derive exact electrical terminations without materializing paste, mask,
    /// hole, or source-land evidence.
    pub fn physical_terminations(
        &self,
        scope: ArtworkScope,
        resolution: Resolution,
    ) -> Result<Vec<PhysicalTermination>> {
        let components = self.component_index(scope)?;
        let lands = self.derive_physical_lands_filtered(
            scope,
            &components,
            false,
            false,
            &|_| true,
            None,
            &|feature| {
                is_land(feature) && feature.padstack_ref.is_some() && !feature.pin_refs.is_empty()
            },
            resolution,
        )?;
        Ok(self.derive_physical_terminations(&lands))
    }

    /// Source lands and every drilled opening of `scope` linked to them, without
    /// the assembly evidence of [`Self::physical_view`].
    pub(crate) fn source_lands_and_holes(
        &self,
        scope: ArtworkScope,
        resolution: Resolution,
    ) -> Result<(Vec<PhysicalLand>, Vec<PhysicalHole>)> {
        let components = self.component_index(scope)?;
        let all = |_: &FeatureOccurrence| true;
        let lands = self.derive_physical_lands(scope, &components, true, &all, resolution)?;
        let holes = self.derive_physical_holes(scope, &lands, &all, resolution)?;
        Ok((lands, holes))
    }

    /// The drilled openings that one Step occurrence of `scope` holds itself
    /// and their source-land relationships, without the assembly evidence of
    /// [`Self::physical_view`]: no final copper is composed and no assembly,
    /// paste, or mask layer is materialized. Only a land of an
    /// opening's own board can claim it, so only the occurrences sharing the
    /// board of `occurrence` are imaged: a panel of one board derives that
    /// board's openings from one placement of it, not from all of them.
    pub fn physical_holes_of(
        &self,
        scope: ArtworkScope,
        occurrence: LayoutOccurrenceId,
        resolution: Resolution,
    ) -> Result<Vec<PhysicalHole>> {
        let board = self
            .step_occurrences(scope)?
            .iter()
            .find(|step| step.layout == occurrence)
            .context("layout occurrence is outside the materialized scope")?
            .board;
        let components = self.component_index(scope)?;
        let hole_boxes = BBoxIndex::new(
            self.drilled_features(scope)?
                .into_iter()
                .filter(|(_, hole, _)| hole.id.layout == occurrence)
                .map(|(_, hole, feature)| {
                    feature
                        .bbox
                        .transformed(hole.root_from_local)
                        .expand(tol::REGION_MM * 4.0)
                })
                .collect(),
        );
        let lands = self.derive_physical_lands_filtered(
            scope,
            &components,
            true,
            true,
            &|land| land.board == board,
            Some(&hole_boxes),
            &is_land,
            resolution,
        )?;
        self.derive_physical_holes(
            scope,
            &lands,
            &|hole| hole.id.layout == occurrence,
            resolution,
        )
    }

    /// Every hole and slot a drill or rout layer of `scope` makes, with its
    /// layer: the openings [`Self::physical_view`] derives.
    fn drilled_features(
        &self,
        scope: ArtworkScope,
    ) -> Result<Vec<(LayerId, FeatureOccurrence, &Feature)>> {
        let mut features = Vec::new();
        for (index, layer) in self.layer_definitions.iter().enumerate() {
            if !matches!(
                layer.layer_function,
                LayerFunction::Drill | LayerFunction::Rout
            ) {
                continue;
            }
            let layer = LayerId(index as u32);
            for occurrence in self.feature_occurrences(layer, scope)? {
                let feature = self
                    .feature_definition(occurrence.id.feature)
                    .context("physical opening references a missing feature definition")?;
                if matches!(feature.kind, FeatureKind::Hole | FeatureKind::Slot) {
                    features.push((layer, occurrence, feature));
                }
            }
        }
        Ok(features)
    }

    /// Top/bottom: every hole and slot that opens onto the surface, given the
    /// outer copper layers in that order, before mask, caps and fill.
    pub fn surface_drills(
        &self,
        scope: ArtworkScope,
        copper: [Symbol; 2],
        resolution: Resolution,
    ) -> Result<[ContourSet; 2]> {
        let mut drills = [Vec::new(), Vec::new()];
        for (_, occurrence, feature) in self.drilled_features(scope)? {
            let image = self.feature_region(occurrence, resolution)?;
            for (drills, surface) in drills.iter_mut().zip(copper) {
                let span = feature.intent.span;
                if self.span_opens_onto(span, surface, copper).unwrap_or(true) {
                    drills.push(image.clone());
                }
            }
        }
        let [top, bottom] = drills.map(|drills| ContourSet::union_all(resolution, drills));
        Ok([top?, bottom?])
    }

    /// Whether a drilled or routed `span` opens onto the surface whose outer
    /// copper is `surface`, given the top and bottom outer copper `outer`. An
    /// end the span leaves out is the outer copper on its side, as the import
    /// reads slot spans; `None` when the span is unknown or an end names no
    /// copper layer, unless the other end is `surface`.
    pub fn span_opens_onto(
        &self,
        span: FeatureSpan,
        surface: Symbol,
        outer: [Symbol; 2],
    ) -> Option<bool> {
        let copper = |name| {
            self.layer_definitions
                .iter()
                .any(|layer| layer.name == name && is_copper(layer.layer_function))
        };
        let ends = match span {
            FeatureSpan::ThroughBoard => return Some(true),
            FeatureSpan::Unknown => return None,
            FeatureSpan::Layer(layer) => [layer; 2],
            FeatureSpan::FromTo { from, to } => [from.unwrap_or(outer[0]), to.unwrap_or(outer[1])],
        };
        match ends.contains(&surface) {
            true => Some(true),
            false => ends.into_iter().all(copper).then_some(false),
        }
    }

    /// Top/bottom surface openings after mask, caps and fill, given the outer
    /// copper layers in that order. Unknown drill depth remains open; unknown
    /// fill depth cannot establish protection at a surface.
    pub fn surface_openings(
        &self,
        scope: ArtworkScope,
        copper: [Symbol; 2],
        resolution: Resolution,
    ) -> Result<[ContourSet; 2]> {
        // Only holes, their protection and the mask bear on what is open: no land, termination
        // or paste is derived.
        let all = |_: &FeatureOccurrence| true;
        let mut holes = self
            .derive_physical_holes(scope, &[], &all, resolution)
            .context("read the holes that open measurement surfaces")?;
        // Each surface asks below which side's protection reaches it; no
        // termination has given these holes an assembly side to ask by.
        self.attach_hole_protection(
            scope,
            &mut holes,
            &[LayerFunction::HoleFill],
            false,
            resolution,
        )?;
        let mut fills = HashMap::new();
        for hole in &holes {
            for evidence in &hole.protection {
                if let Entry::Vacant(fill) = fills.entry(evidence.layer) {
                    fill.insert(self.composed_layer_image(evidence.layer, scope, resolution)?);
                }
            }
        }
        let mut result = [ContourSet::empty(resolution), ContourSet::empty(resolution)];
        for (index, (side, surface)) in [Side::Top, Side::Bottom]
            .into_iter()
            .zip(copper)
            .enumerate()
        {
            let mut mask = Vec::new();
            for (index, layer) in self.layer_definitions.iter().enumerate() {
                let sided = matches!(side_for_layer(layer.side), Side::None)
                    || side_for_layer(layer.side) == side;
                if layer.layer_function == LayerFunction::Soldermask && sided {
                    let layer = LayerId(index as u32);
                    mask.push(self.composed_layer_image(layer, scope, resolution)?);
                }
            }
            let mask = ContourSet::union_all(resolution, mask)?;
            let known_mask = !mask.is_empty();
            let reaches = |span, unknown| {
                self.span_opens_onto(span, surface, copper)
                    .unwrap_or(unknown)
            };
            // Vias open only where the mask does. Holes under the same mask and fills are
            // clipped together: one pass over each.
            let mut groups = BTreeMap::<_, Vec<_>>::new();
            for hole in &holes {
                if !reaches(hole.span, true) || hole.plating == PlatingKind::ViaCapped {
                    continue;
                }
                let masked = known_mask && hole.plating == PlatingKind::Via;
                let filled = hole
                    .protection
                    .iter()
                    .filter(|evidence| {
                        (evidence.side == side || evidence.side == Side::None)
                            && reaches(evidence.span, evidence.side == side)
                    })
                    .map(|evidence| evidence.layer)
                    .collect::<BTreeSet<_>>();
                groups
                    .entry((masked, filled))
                    .or_default()
                    .push(hole.image.clone());
            }
            let mut openings = Vec::new();
            for ((masked, filled), images) in groups {
                let mut opening = ContourSet::union_all(resolution, images)?;
                for layer in filled {
                    opening = opening.difference(&fills[&layer])?;
                }
                if masked {
                    opening = opening.intersection(&mask)?;
                }
                openings.push(opening);
            }
            result[index] = ContourSet::union_all(resolution, openings)?;
        }
        Ok(result)
    }

    /// Derive physical lands, exact electrical terminations, independent paste
    /// islands, mask openings, and drilled openings without reinterpreting
    /// source XML or duplicating geometry.
    pub fn physical_view(
        &self,
        scope: ArtworkScope,
        resolution: Resolution,
    ) -> Result<PhysicalView> {
        let components = self.component_index(scope)?;
        let all = |_: &FeatureOccurrence| true;
        let lands = self.derive_physical_lands(scope, &components, false, &all, resolution)?;
        let terminations = self.derive_physical_terminations(&lands);
        let source_lands =
            self.derive_physical_lands(scope, &components, true, &all, resolution)?;
        let paste_islands =
            self.paste_islands(scope, &components, &source_lands, &terminations, resolution)?;
        let mask_openings = self.mask_openings(scope, &lands, resolution)?;
        let mut holes = self.derive_physical_holes(scope, &source_lands, &all, resolution)?;
        self.attach_hole_terminations(&source_lands, &terminations, &mut holes)?;
        self.attach_hole_protection(
            scope,
            &mut holes,
            &[
                LayerFunction::HoleFill,
                LayerFunction::CoatingCond,
                LayerFunction::CoatingNonCond,
            ],
            true,
            resolution,
        )?;
        Ok(PhysicalView {
            source_lands,
            lands,
            terminations,
            paste_islands,
            mask_openings,
            holes,
        })
    }

    /// Derive the lands, terminations, paste islands, and drilled openings of
    /// [`Self::physical_view`], with the same termination associations, for
    /// component assembly. No soldermask or hole-protection layer is
    /// materialized, and openings are not linked to source lands.
    pub fn assembly_view(
        &self,
        scope: ArtworkScope,
        resolution: Resolution,
    ) -> Result<AssemblyView> {
        let components = self.component_index(scope)?;
        let all = |_: &FeatureOccurrence| true;
        let lands = self.derive_physical_lands(scope, &components, false, &all, resolution)?;
        let terminations = self.derive_physical_terminations(&lands);
        // Paste links only through termination lands, so no other source
        // land needs an image.
        let termination_lands = terminations
            .iter()
            .flat_map(|termination| &termination.lands)
            .collect::<HashSet<_>>();
        let source_lands = self.derive_physical_lands(
            scope,
            &components,
            true,
            &|land| termination_lands.contains(&LandId(land.id)),
            resolution,
        )?;
        let paste_islands =
            self.paste_islands(scope, &components, &source_lands, &terminations, resolution)?;
        let paste_regions = paste_regions(&paste_islands, &terminations, resolution)?;
        let mut holes = self.derive_physical_holes(scope, &[], &all, resolution)?;
        self.attach_hole_terminations(&source_lands, &terminations, &mut holes)?;
        Ok(AssemblyView {
            lands,
            terminations,
            paste_islands,
            paste_regions,
            holes: holes
                .into_iter()
                .map(|hole| AssemblyHole {
                    id: hole.id,
                    image: hole.image,
                    plating: hole.plating,
                    termination: hole.termination,
                    termination_basis: hole.termination_basis,
                    pad: hole.pad,
                })
                .collect(),
        })
    }

    /// Component occurrences of `scope` by the designator IPC evidence names
    /// them with, in occurrence order.
    fn component_index(&self, scope: ArtworkScope) -> Result<ComponentIndex> {
        let mut index = ComponentIndex::new();
        for occurrence in self.component_occurrences(scope)? {
            if let Some(designator) = self
                .component_definition(occurrence.id.component)
                .and_then(|definition| definition.source.ref_des)
            {
                index
                    .entry((occurrence.id.layout, designator))
                    .or_default()
                    .push(occurrence.id);
            }
        }
        Ok(index)
    }

    fn derive_physical_lands(
        &self,
        scope: ArtworkScope,
        components: &ComponentIndex,
        source_geometry: bool,
        include: &(dyn Fn(&FeatureOccurrence) -> bool + Sync),
        resolution: Resolution,
    ) -> Result<Vec<PhysicalLand>> {
        self.derive_physical_lands_filtered(
            scope,
            components,
            source_geometry,
            true,
            include,
            None,
            &is_land,
            resolution,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn derive_physical_lands_filtered(
        &self,
        scope: ArtworkScope,
        components: &ComponentIndex,
        source_geometry: bool,
        need_images: bool,
        include: &(dyn Fn(&FeatureOccurrence) -> bool + Sync),
        image_filter: Option<&BBoxIndex>,
        feature_filter: &(dyn Fn(&Feature) -> bool + Sync),
        resolution: Resolution,
    ) -> Result<Vec<PhysicalLand>> {
        let copper_layers = self
            .layer_definitions
            .iter()
            .enumerate()
            .filter(|(_, layer)| is_copper(layer.layer_function))
            .collect::<Vec<_>>();
        let per_layer = |(layer_index, layer): (usize, &ipc2581::types::Layer)| {
            let layer_id = LayerId(layer_index as u32);
            let side = side_for_layer(layer.side);
            let images = if source_geometry {
                self.feature_occurrences(layer_id, scope)?
                    .into_iter()
                    .map(|occurrence| (occurrence, None))
                    .collect::<Vec<_>>()
            } else {
                self.attributed_feature_images_with(
                    layer_id,
                    scope,
                    feature_filter,
                    need_images,
                    resolution,
                )?
                .into_iter()
                .map(|(occurrence, image)| (occurrence, Some(image)))
                .collect()
            };
            let mut layer_lands = Vec::new();
            let mut pad_cache: HashMap<(Symbol, [u64; 6]), (Point, ContourSet)> = HashMap::new();
            for (occurrence, image) in images {
                let source = occurrence.id;
                let feature = self
                    .feature_definition(source.feature)
                    .context("physical land references a missing feature definition")?;
                if !is_land(feature) || !include(&occurrence) {
                    continue;
                }
                let evidence = self.feature_evidence(source);
                let at = occurrence.root_from_local.transform_point(feature.center);
                let image = match image {
                    Some(img) => img,
                    None if image_filter.is_some_and(|idx| {
                        idx.query(feature.bbox.transformed(occurrence.root_from_local))
                            .is_empty()
                    }) =>
                    {
                        ContourSet::empty(resolution)
                    }
                    None => {
                        let cache_key = feature
                            .primitive_ref
                            .and_then(|p| match p {
                                crate::dialects::ipc::PrimitiveRef::Standard(s) => Some(s),
                                _ => None,
                            })
                            .filter(|_| {
                                feature.paths.count == 1
                                    && matches!(
                                        self.geometry.arena.paths[feature.paths.start as usize]
                                            .paint,
                                        crate::geom::Paint::Fill {
                                            rule: crate::geom::FillRule::NonZero
                                        }
                                    )
                            })
                            .map(|sym| {
                                let tf = occurrence.root_from_local.concat(feature.transform);
                                (
                                    sym,
                                    [
                                        tf.m00,
                                        tf.m01,
                                        tf.m10,
                                        tf.m11,
                                        feature.bbox.width(),
                                        feature.bbox.height(),
                                    ]
                                    .map(f64::to_bits),
                                )
                            });
                        if let Some(key) = cache_key {
                            if let Some((origin, cached)) = pad_cache.get(&key) {
                                cached.translated(at - *origin)?
                            } else {
                                let built = self.feature_region(occurrence, resolution)?;
                                pad_cache.insert(key, (at, built.clone()));
                                built
                            }
                        } else {
                            self.feature_region(occurrence, resolution)?
                        }
                    }
                };
                layer_lands.push(PhysicalLand {
                    id: LandId(source),
                    layer: layer_id,
                    side,
                    at,
                    image,
                    board: occurrence.board,
                    component: component_association(source, &evidence, components),
                    component_refs: evidence.component_refs.clone(),
                    pin: evidence.pin,
                    padstack: feature.padstack_ref,
                    primitive: feature.primitive_ref.and_then(|primitive| primitive.id()),
                    net: feature.net,
                });
            }
            Ok::<_, anyhow::Error>(layer_lands)
        };
        use rayon::prelude::*;
        let mut lands: Vec<PhysicalLand> = copper_layers
            .into_par_iter()
            .map(per_layer)
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        lands.sort_by_key(|land| (land.layer, land.id));
        Ok(lands)
    }

    fn derive_physical_terminations(&self, lands: &[PhysicalLand]) -> Vec<PhysicalTermination> {
        let mut terminations = Vec::<PhysicalTermination>::new();
        let mut by_identity = HashMap::<PhysicalTerminationKey, usize>::new();
        for land in lands {
            let Some(component) = land.component.resolved().copied() else {
                continue;
            };
            let (Some(pin), Some(padstack)) = (land.pin, land.padstack) else {
                continue;
            };
            let Some(package_pin) = self.package_pin(component, pin) else {
                continue;
            };
            if package_pin.electrical_type != Some(PackagePinElectricalType::Electrical) {
                continue;
            }

            let key = PhysicalTerminationKey::new(component, pin, padstack, land.at);
            if let Some(index) = by_identity.get(&key).copied() {
                let termination = &mut terminations[index];
                termination.lands.push(land.id);
                if let Some(net) = land.net {
                    termination.net =
                        match std::mem::replace(&mut termination.net, Association::Unresolved) {
                            Association::Unresolved => Association::Resolved(net),
                            Association::Resolved(first) if first == net => {
                                Association::Resolved(first)
                            }
                            Association::Resolved(first) => {
                                Association::Conflicting(vec![first, net])
                            }
                            Association::Conflicting(mut nets)
                            | Association::Ambiguous(mut nets) => {
                                if !nets.contains(&net) {
                                    nets.push(net);
                                }
                                Association::Conflicting(nets)
                            }
                        };
                }
                continue;
            }

            let index = terminations.len();
            by_identity.insert(key, index);
            let definition = self
                .component_definition(component.component)
                .expect("physical land component references its imported definition");
            let side = side_for_layer(
                self.layer_definitions
                    .iter()
                    .find(|layer| layer.name == definition.source.layer_ref)
                    .and_then(|layer| layer.side),
            );
            terminations.push(PhysicalTermination {
                id: PhysicalTerminationId(0),
                pad: PadId(0),
                component,
                pin,
                pin_type: package_pin.pin_type,
                mount_type: package_pin.mount_type,
                padstack,
                at: land.at,
                side,
                population: definition.population,
                lands: vec![land.id],
                net: land
                    .net
                    .map_or(Association::Unresolved, Association::Resolved),
            });
        }

        terminations.sort_by(|left, right| {
            left.component
                .cmp(&right.component)
                .then_with(|| self.resolve(left.pin).cmp(self.resolve(right.pin)))
                .then_with(|| {
                    self.resolve(left.padstack)
                        .cmp(self.resolve(right.padstack))
                })
                .then_with(|| left.at.x.total_cmp(&right.at.x))
                .then_with(|| left.at.y.total_cmp(&right.at.y))
        });
        let firsts = pad_firsts(terminations.iter().map(|termination| {
            let land = (termination.padstack, termination.at);
            (termination.component, Some(termination.pin), Some(land))
        }));
        let mut pads = Vec::<PadId>::with_capacity(terminations.len());
        let mut count = 0;
        for (index, first) in firsts.into_iter().enumerate() {
            pads.push(if first == index {
                count += 1;
                PadId(count - 1)
            } else {
                pads[first]
            });
        }
        for (index, (termination, pad)) in terminations.iter_mut().zip(pads).enumerate() {
            termination.id = PhysicalTerminationId(index as u32);
            termination.pad = pad;
        }
        terminations
    }

    fn package_pin(
        &self,
        component: ComponentOccurrenceId,
        pin: Symbol,
    ) -> Option<&ipc2581::types::PackagePin> {
        let package = self
            .component_definition(component.component)?
            .package
            .and_then(|package| self.package_definition(package))?;
        package
            .source
            .pins
            .iter()
            .find(|candidate| candidate.number == pin)
            .or_else(|| {
                package
                    .source
                    .topside
                    .as_ref()?
                    .pins
                    .iter()
                    .find(|candidate| candidate.number == pin)
            })
    }

    fn paste_islands(
        &self,
        scope: ArtworkScope,
        components: &ComponentIndex,
        source_lands: &[PhysicalLand],
        terminations: &[PhysicalTermination],
        resolution: Resolution,
    ) -> Result<Vec<PasteIsland>> {
        let termination_by_identity = terminations
            .iter()
            .map(|termination| {
                (
                    PhysicalTerminationKey::new(
                        termination.component,
                        termination.pin,
                        termination.padstack,
                        termination.at,
                    ),
                    termination.id,
                )
            })
            .collect::<HashMap<_, _>>();
        // Source lands, so routing and clears cannot hide the land under paste.
        let termination_lands = TerminationIndex::new(self, source_lands, terminations);
        let mut islands = Vec::new();
        for (layer_index, layer) in self.layer_definitions.iter().enumerate() {
            if !matches!(
                layer.layer_function,
                LayerFunction::Solderpaste | LayerFunction::Pastemask
            ) {
                continue;
            }
            let layer_id = LayerId(layer_index as u32);
            let side = side_for_layer(layer.side);
            for (occurrence, image) in
                self.attributed_feature_images(layer_id, scope, |_| true, resolution)?
            {
                let source = occurrence.id;
                let feature = self
                    .feature_definition(source.feature)
                    .context("paste island references a missing feature definition")?;
                let evidence = self.feature_evidence(source);
                let board = occurrence.board;
                let at = occurrence.root_from_local.transform_point(feature.center);
                let component = component_association(source, &evidence, components);
                let population = component
                    .resolved()
                    .and_then(|component| self.component_definition(component.component))
                    .map(|component| component.population)
                    .unwrap_or_default();
                // The exact identity its termination was keyed by.
                let identity = component
                    .resolved()
                    .zip(evidence.pin)
                    .zip(feature.padstack_ref)
                    .and_then(|((component, pin), padstack)| {
                        termination_by_identity
                            .get(&PhysicalTerminationKey::new(*component, pin, padstack, at))
                            .copied()
                    });
                for (island, image) in image.connected_components().into_iter().enumerate() {
                    let (termination, termination_basis) = if let Some(termination) = identity {
                        (
                            Association::Resolved(termination),
                            Some(AssociationBasis::SourceIdentity),
                        )
                    } else {
                        let overlapped = termination_lands
                            .overlapping(&image, board, |land| {
                                side == Side::None || land.side == side
                            })?
                            .into_iter()
                            .collect::<BTreeSet<_>>();
                        // Paste naming components links only to their
                        // terminations; lands of another one contradict it.
                        let own = overlapped
                            .iter()
                            .copied()
                            .filter(|termination| {
                                let owner = &terminations[termination.0 as usize].component;
                                match &component {
                                    Association::Resolved(component) => owner == component,
                                    Association::Ambiguous(named)
                                    | Association::Conflicting(named) => named.contains(owner),
                                    Association::Unresolved => evidence.component_refs.is_empty(),
                                }
                            })
                            .collect::<Vec<_>>();
                        let association = match own.as_slice() {
                            [] if overlapped.is_empty() => Association::Unresolved,
                            [] => Association::Conflicting(overlapped.into_iter().collect()),
                            [termination] => Association::Resolved(*termination),
                            _ => Association::Ambiguous(own),
                        };
                        let basis = (association != Association::Unresolved)
                            .then_some(AssociationBasis::ExactGeometry);
                        (association, basis)
                    };
                    islands.push(PasteIsland {
                        id: PasteIslandId {
                            source,
                            island: island as u32,
                        },
                        layer: layer_id,
                        side,
                        at,
                        image,
                        board,
                        component: component.clone(),
                        pin: evidence.pin,
                        padstack: feature.padstack_ref,
                        population,
                        termination,
                        termination_basis,
                    });
                }
            }
        }
        islands.sort_by_key(|island| (island.layer, island.id));
        Ok(islands)
    }

    fn mask_openings(
        &self,
        scope: ArtworkScope,
        lands: &[PhysicalLand],
        resolution: Resolution,
    ) -> Result<Vec<MaskOpening>> {
        // One index per mask side; an unsided mask layer may open any land.
        let lands_by_side = self
            .layer_definitions
            .iter()
            .filter(|layer| layer.layer_function == LayerFunction::Soldermask)
            .map(|layer| side_for_layer(layer.side))
            .collect::<HashSet<_>>()
            .into_iter()
            .map(|side| {
                let index = LandIndex::new(
                    lands
                        .iter()
                        .filter(|land| side == Side::None || land.side == side)
                        .collect(),
                );
                (side, index)
            })
            .collect::<HashMap<_, _>>();
        let mut openings = Vec::new();
        for (layer_index, layer) in self.layer_definitions.iter().enumerate() {
            if layer.layer_function != LayerFunction::Soldermask {
                continue;
            }
            let layer_id = LayerId(layer_index as u32);
            let side = side_for_layer(layer.side);
            for (occurrence, image) in
                self.attributed_feature_images(layer_id, scope, |_| true, resolution)?
            {
                let source = occurrence.id;
                let evidence = self.feature_evidence(source);
                let board = occurrence.board;
                let candidates = &lands_by_side[&side];
                for (island, image) in image.connected_components().into_iter().enumerate() {
                    openings.push(MaskOpening {
                        id: MaskOpeningId {
                            source,
                            island: island as u32,
                        },
                        layer: layer_id,
                        side,
                        image: image.clone(),
                        board,
                        lands: associate_lands(&image, board, side, &evidence, candidates)?,
                    });
                }
            }
        }
        openings.sort_by_key(|opening| (opening.layer, opening.id));
        Ok(openings)
    }

    fn derive_physical_holes(
        &self,
        scope: ArtworkScope,
        lands: &[PhysicalLand],
        include: &dyn Fn(&FeatureOccurrence) -> bool,
        resolution: Resolution,
    ) -> Result<Vec<PhysicalHole>> {
        let layer_order = physical_stackup_layers(&self.stackups, &self.layer_definitions)?
            .unwrap_or_else(|| {
                self.layer_definitions
                    .iter()
                    .map(|layer| layer.name)
                    .collect()
            });
        let mut lands_by_layer = BTreeMap::<_, Vec<_>>::new();
        for land in lands {
            lands_by_layer.entry(land.layer).or_default().push(land);
        }
        let lands_by_layer = lands_by_layer
            .into_iter()
            .map(|(layer, lands)| (layer, LandIndex::new(lands)))
            .collect::<BTreeMap<_, _>>();
        let drilled: Vec<_> = self
            .drilled_features(scope)?
            .into_iter()
            .filter(|(_, occurrence, _)| include(occurrence))
            .collect();
        let build_hole =
            |(layer_id, occurrence, feature): (LayerId, FeatureOccurrence, &Feature)| {
                let image = self.feature_region(occurrence, resolution)?;
                let evidence = self.feature_evidence(occurrence.id);
                let at = occurrence.root_from_local.transform_point(feature.center);
                let mut layer_lands = Vec::new();
                for (&copper_layer, candidates) in &lands_by_layer {
                    if !feature_spans_layer(
                        feature.intent.span,
                        self.layer_definitions[copper_layer.0 as usize].name,
                        &layer_order,
                    ) {
                        continue;
                    }
                    let land = associate_lands(
                        &image,
                        occurrence.board,
                        Side::None,
                        &evidence,
                        candidates,
                    )?;
                    // An opening through several lands of one pad is drilled
                    // through each. Lands of different pads stay ambiguous.
                    let lands = match land {
                        Association::Ambiguous(lands) if candidates.one_pad(&lands) => {
                            lands.into_iter().map(Association::Resolved).collect()
                        }
                        // Of the padstack a hole names, the land at the hole's
                        // location is its own, and any other is a neighbour's
                        // that the drill touches.
                        Association::Ambiguous(lands) if evidence.geometry_ref.is_some() => {
                            let own = candidates
                                .lands
                                .iter()
                                .filter(|land| land.at == at && lands.contains(&land.id))
                                .map(|land| Association::Resolved(land.id))
                                .collect::<Vec<_>>();
                            if own.is_empty() {
                                vec![Association::Ambiguous(lands)]
                            } else {
                                own
                            }
                        }
                        land => vec![land],
                    };
                    layer_lands.extend(lands.into_iter().map(|land| LayerLandAssociation {
                        layer: copper_layer,
                        land,
                    }));
                }
                Ok::<_, anyhow::Error>(PhysicalHole {
                    id: HoleId(occurrence.id),
                    layer: layer_id,
                    source_name: feature.source_name,
                    kind: match (feature.kind, feature.shape) {
                        (FeatureKind::Hole, Some(SimpleShape::Square { .. })) => {
                            PhysicalHoleKind::Square
                        }
                        (FeatureKind::Hole, _) => PhysicalHoleKind::Round,
                        (FeatureKind::Slot, _) => PhysicalHoleKind::Slot,
                        _ => unreachable!("physical opening is a hole or slot"),
                    },
                    at,
                    finished_diameter: feature.shape.and_then(SimpleShape::hole_size),
                    assembly_side: feature.intent.side,
                    image,
                    board: occurrence.board,
                    plating: feature.intent.plating,
                    padstack: feature.padstack_ref,
                    net: feature.net,
                    span: feature.intent.span,
                    spec_refs: self
                        .feature_spec_refs(&self.layer_definitions[layer_id.0 as usize], feature),
                    termination: Association::Unresolved,
                    termination_basis: None,
                    pad: Association::Unresolved,
                    protection: Vec::new(),
                    lands: layer_lands,
                })
            };
        use rayon::prelude::*;
        let mut holes: Vec<PhysicalHole> = drilled
            .into_par_iter()
            .map(build_hole)
            .collect::<Result<Vec<_>>>()?;
        holes.sort_by_key(|hole| (hole.layer, hole.id));
        Ok(holes)
    }

    /// Link each hole to the termination its evidence names or, without
    /// evidence, whose source lands it overlaps, and to that termination's
    /// pad. Source lands, because a slot clears the copper it passes through.
    fn attach_hole_terminations(
        &self,
        source_lands: &[PhysicalLand],
        terminations: &[PhysicalTermination],
        holes: &mut [PhysicalHole],
    ) -> Result<()> {
        let stackup = physical_stackup_layers(&self.stackups, &self.layer_definitions)?;
        let index = TerminationIndex::new(self, source_lands, terminations);
        for hole in holes.iter_mut() {
            let evidence = self.feature_evidence(hole.id.0);
            let (termination, basis) =
                self.hole_termination_association(hole, &evidence, &index, stackup.as_deref())?;
            if let Some(side) = index.common_side(&termination) {
                hole.assembly_side = side;
            }
            hole.pad = linked_pad([&termination], terminations);
            hole.termination = termination;
            hole.termination_basis = basis;
        }
        Ok(())
    }

    fn hole_termination_association(
        &self,
        hole: &PhysicalHole,
        evidence: &FeatureEvidence,
        terminations: &TerminationIndex<'_>,
        stackup: Option<&[Symbol]>,
    ) -> Result<(Association<PhysicalTerminationId>, Option<AssociationBasis>)> {
        if !evidence.component_refs.is_empty() || evidence.pin.is_some() {
            let claimed = terminations.claimed(hole.id.0.layout, evidence);
            let association = match claimed.as_slice() {
                [termination] => Association::Resolved(*termination),
                // Naming no termination that exists contradicts the source.
                [] => Association::Conflicting(Vec::new()),
                _ => Association::Ambiguous(claimed),
            };
            return Ok((association, Some(AssociationBasis::SourceIdentity)));
        }

        let overlapped = terminations
            .overlapping(&hole.image, hole.board, |land| {
                feature_definitely_spans_layer(
                    hole.span,
                    self.layer_definitions[land.layer.0 as usize].name,
                    stackup,
                )
            })?
            .into_iter()
            .collect::<BTreeSet<_>>();
        // A hole is its own padstack's: of the terminations it overlaps,
        // those of that padstack own it. A hole of another padstack, such as
        // a via in a pad, links to every termination it overlaps.
        let own = |id: &PhysicalTerminationId| {
            Some(terminations.terminations[id.0 as usize].padstack) == evidence.geometry_ref
        };
        let candidates = if overlapped.iter().any(own) {
            overlapped.into_iter().filter(own).collect()
        } else {
            overlapped.into_iter().collect::<Vec<_>>()
        };
        let association = match candidates.as_slice() {
            [] => return Ok((Association::Unresolved, None)),
            [termination] => Association::Resolved(*termination),
            _ => Association::Ambiguous(candidates),
        };
        Ok((association, Some(AssociationBasis::ExactGeometry)))
    }

    /// Give each hole the features over it on layers of `functions`. `on_assembly_side`
    /// keeps sided protection only on holes assembled from that side.
    fn attach_hole_protection(
        &self,
        scope: ArtworkScope,
        holes: &mut [PhysicalHole],
        functions: &[LayerFunction],
        on_assembly_side: bool,
        resolution: Resolution,
    ) -> Result<()> {
        let stackup = physical_stackup_layers(&self.stackups, &self.layer_definitions)?;
        let stackup = stackup.as_deref();
        let hole_bounds = BBoxIndex::new(holes.iter().map(|hole| hole.image.bbox()).collect());
        for (layer_index, layer) in self.layer_definitions.iter().enumerate() {
            if !functions.contains(&layer.layer_function) {
                continue;
            }
            let layer_id = LayerId(layer_index as u32);
            let protect = |(occurrence, image): (FeatureOccurrence, ContourSet)| {
                let feature = self
                    .feature_definition(occurrence.id.feature)
                    .context("hole protection references a missing feature definition")?;
                let evidence = HoleProtectionEvidence {
                    source: occurrence.id,
                    layer: layer_id,
                    function: layer.layer_function,
                    side: feature.intent.side,
                    span: feature.intent.span,
                    spec_refs: self.feature_spec_refs(layer, feature),
                };
                let mut protected = Vec::new();
                for id in hole_bounds.query(image.bbox()) {
                    let hole = &holes[id];
                    if hole.board == occurrence.board
                        && (!on_assembly_side
                            || protection_side_compatible(hole.assembly_side, evidence.side))
                        && feature_spans_overlap(hole.span, evidence.span, stackup)
                        && hole.image.intersection(&image)?.area() > tol::REGION_MM.powi(2)
                    {
                        protected.push((id, evidence.clone()));
                    }
                }
                Ok(protected)
            };
            use rayon::prelude::*;
            let protected = self
                .attributed_feature_images(layer_id, scope, |_| true, resolution)?
                .into_par_iter()
                .map(protect)
                .collect::<Result<Vec<_>>>()?;
            for (id, evidence) in protected.into_iter().flatten() {
                holes[id].protection.push(evidence);
            }
        }
        for hole in holes {
            hole.protection
                .sort_by_key(|evidence| (evidence.layer, evidence.source));
        }
        Ok(())
    }

    fn feature_spec_refs(&self, layer: &ipc2581::types::Layer, feature: &Feature) -> Vec<Symbol> {
        let mut spec_refs = layer.spec_refs.clone();
        spec_refs.extend(
            feature
                .spec_refs
                .slice(&self.geometry.spec_refs)
                .iter()
                .map(|reference| reference.spec),
        );
        if let Some(set) = feature
            .set
            .and_then(|set| self.geometry.feature_sets.get(set as usize))
        {
            spec_refs.extend(
                set.spec_refs
                    .slice(&self.geometry.spec_refs)
                    .iter()
                    .map(|reference| reference.spec),
            );
        }
        spec_refs.sort_by_key(|spec| self.resolve(*spec));
        spec_refs.dedup();
        spec_refs
    }

    /// The final image of every feature occurrence on `layer` that `include`
    /// names, after the whole layer's clears.
    fn attributed_feature_images(
        &self,
        layer: LayerId,
        scope: ArtworkScope,
        include: impl Fn(&Feature) -> bool,
        resolution: Resolution,
    ) -> Result<Vec<(FeatureOccurrence, ContourSet)>> {
        self.attributed_feature_images_with(layer, scope, include, true, resolution)
    }

    fn attributed_feature_images_with(
        &self,
        layer: LayerId,
        scope: ArtworkScope,
        include: impl Fn(&Feature) -> bool,
        need_images: bool,
        resolution: Resolution,
    ) -> Result<Vec<(FeatureOccurrence, ContourSet)>> {
        let definition = self
            .layer_definition(layer)
            .context("layer id is outside the imported design")?;
        let occurrences = self
            .feature_occurrences(layer, scope)?
            .into_iter()
            .map(|occurrence| (occurrence.id, occurrence))
            .collect::<std::collections::HashMap<_, _>>();
        if !occurrences
            .keys()
            .any(|id| self.feature_definition(id.feature).is_some_and(&include))
        {
            return Ok(Vec::new());
        }
        let keep = |feature: &Feature| {
            feature.polarity == Polarity::Clear
                || feature.clears_previous_in_set
                || feature.bucket == crate::dialects::ipc::FeatureBucket::Cutout
                || feature_occurrence_id(feature)
                    .and_then(|id| self.feature_definition(id.feature))
                    .is_some_and(&include)
        };
        let mut document = self.materialize_layer_filtered(layer, scope, &keep)?;
        crate::dialects::ipc::process::expand_feature_placement_groups(&mut document);
        crate::dialects::ipc::process::retain_features(&mut document, &keep);
        crate::dialects::ipc::process::normalize_for_artwork(&mut document, resolution)?;
        crate::dialects::ipc::validate_artwork_ready(&document).map_err(anyhow::Error::msg)?;
        let header = artwork::Layer {
            name: document.layers[0].name.clone(),
            role: layer_role(definition.layer_function),
            side: side_for_layer(definition.side),
            objects: Span::EMPTY,
            bbox: document.layers[0].bbox,
            meta: definition.layer_function,
        };
        let artwork = lower_layer_to_artwork_with(
            &document,
            0,
            header,
            &ArtworkTarget::default(),
            &|_, feature| {
                Some(
                    feature_occurrence_id(feature)
                        .expect("canonical imported feature has a definition id"),
                )
            },
        );
        let owner_fn = |owner: &Option<FeatureOccurrenceId>| {
            let owner = (*owner)?;
            self.feature_definition(owner.feature)
                .filter(|feature| include(feature))
                .map(|_| owner)
        };
        let (mut layers, _) = if need_images {
            artwork::compose_owner_regions(&artwork, owner_fn, resolution)?
        } else {
            artwork::compose_owner_presence(&artwork, owner_fn, resolution)?
        };
        let owners = layers
            .pop()
            .context("attributed physical composition produced no layer")?;
        owners
            .into_iter()
            .map(|(owner, image)| {
                Ok((
                    *occurrences
                        .get(&owner)
                        .context("composed feature has no canonical occurrence")?,
                    image,
                ))
            })
            .collect()
    }

    fn feature_evidence(&self, occurrence: FeatureOccurrenceId) -> FeatureEvidence {
        let Some(feature) = self.feature_definition(occurrence.feature) else {
            return FeatureEvidence::default();
        };
        let set = feature
            .set
            .and_then(|set| self.geometry.feature_sets.get(set as usize));
        let mut component_refs = feature
            .pin_refs
            .slice(&self.geometry.pin_refs)
            .iter()
            .filter_map(|pin| pin.component_ref)
            .collect::<Vec<_>>();
        if let Some(component) = set.and_then(|set| set.component_ref) {
            component_refs.push(component);
        }
        component_refs.sort_by_key(|symbol| self.resolve(*symbol));
        component_refs.dedup();
        let mut pins = feature
            .pin_refs
            .slice(&self.geometry.pin_refs)
            .iter()
            .map(|pin| pin.pin)
            .collect::<Vec<_>>();
        pins.sort_by_key(|symbol| self.resolve(*symbol));
        pins.dedup();
        FeatureEvidence {
            component_refs,
            pin: (pins.len() == 1).then(|| pins[0]),
            geometry_ref: set
                .and_then(|set| set.source_geometry_ref)
                .or(feature.padstack_ref),
        }
    }
}

/// A dark copper padstack: what a land is before anything clears it.
fn is_land(feature: &Feature) -> bool {
    feature.kind == FeatureKind::Padstack
        && feature.polarity == Polarity::Dark
        && feature.intent.domain == FeatureDomain::Copper
}

/// Component occurrences by `(layout occurrence, designator)`.
type ComponentIndex = HashMap<(LayoutOccurrenceId, Symbol), Vec<ComponentOccurrenceId>>;

fn component_association(
    occurrence: FeatureOccurrenceId,
    evidence: &FeatureEvidence,
    components: &ComponentIndex,
) -> Association<ComponentOccurrenceId> {
    let candidates = match evidence.component_refs.as_slice() {
        [] => return Association::Unresolved,
        [designator] => components
            .get(&(occurrence.layout, *designator))
            .cloned()
            .unwrap_or_default(),
        designators => {
            // Conflicting evidence lists every claimed component in
            // occurrence order, which is component then layout order.
            let mut candidates = designators
                .iter()
                .filter_map(|designator| components.get(&(occurrence.layout, *designator)))
                .flatten()
                .copied()
                .collect::<Vec<_>>();
            candidates.sort_by_key(|candidate| candidate.component);
            return Association::Conflicting(candidates);
        }
    };
    match candidates.as_slice() {
        [] => Association::Unresolved,
        [component] => Association::Resolved(*component),
        _ => Association::Ambiguous(candidates),
    }
}

/// The connected components of the union of each side and board's paste
/// islands, each linked to the pad its islands name.
fn paste_regions(
    islands: &[PasteIsland],
    terminations: &[PhysicalTermination],
    resolution: Resolution,
) -> Result<Vec<PasteRegion>> {
    let mut groups = Vec::<((Side, Option<LayoutOccurrenceId>), Vec<&PasteIsland>)>::new();
    let mut group_of = HashMap::new();
    for island in islands {
        let key = (island.side, island.board);
        let group = *group_of.entry(key).or_insert_with(|| {
            groups.push((key, Vec::new()));
            groups.len() - 1
        });
        groups[group].1.push(island);
    }
    let pad_population = terminations
        .iter()
        .map(|termination| (termination.pad, termination.population))
        .collect::<HashMap<_, _>>();
    let mut regions = Vec::new();
    for ((side, board), group) in groups {
        let images =
            ContourSet::union_all(resolution, group.iter().map(|island| island.image.clone()))?
                .connected_components();
        let bounds = BBoxIndex::new(images.iter().map(ContourSet::bbox).collect());
        let mut members = vec![Vec::<&PasteIsland>::new(); images.len()];
        for island in group {
            let mut most = None::<(usize, f64)>;
            for index in bounds.query(island.image.bbox()) {
                let area = if images[index].rings().eq(island.image.rings()) {
                    island.image.area()
                } else {
                    images[index].intersection(&island.image)?.area()
                };
                if area > most.map_or(0.0, |(_, most)| most) {
                    most = Some((index, area));
                }
            }
            if let Some((index, _)) = most {
                members[index].push(island);
            }
        }
        for (image, members) in images.into_iter().zip(members) {
            let links = members.iter().map(|island| &island.termination);
            let pad = linked_pad(links, terminations);
            let pad_basis = (pad != Association::Unresolved).then(|| {
                if members.iter().all(|island| {
                    island.termination_basis == Some(AssociationBasis::SourceIdentity)
                }) {
                    AssociationBasis::SourceIdentity
                } else {
                    AssociationBasis::ExactGeometry
                }
            });
            let mut states = Vec::new();
            let known = pad
                .resolved()
                .map(|pad| pad_population[pad])
                .into_iter()
                .chain(
                    members
                        .iter()
                        .filter(|island| island.component.resolved().is_some())
                        .map(|island| island.population),
                );
            for state in known {
                if !states.contains(&state) {
                    states.push(state);
                }
            }
            let population = match states.as_slice() {
                [] => Association::Unresolved,
                [state] => Association::Resolved(*state),
                _ => Association::Conflicting(states),
            };
            regions.push(PasteRegion {
                id: PasteRegionId(regions.len() as u32),
                side,
                board,
                image,
                islands: members.iter().map(|island| island.id).collect(),
                pad,
                pad_basis,
                population,
            });
        }
    }
    Ok(regions)
}

/// The pad that termination links name: `Resolved` when they name one pad,
/// `Ambiguous` when they name several, and `Conflicting` when any link is.
fn linked_pad<'a>(
    links: impl IntoIterator<Item = &'a Association<PhysicalTerminationId>>,
    terminations: &[PhysicalTermination],
) -> Association<PadId> {
    // Termination ids are positions in `terminations`.
    let pad = |id: &PhysicalTerminationId| terminations[id.0 as usize].pad;
    let mut named = BTreeSet::new();
    let mut conflicting = false;
    for link in links {
        match link {
            Association::Resolved(id) => {
                named.insert(pad(id));
            }
            Association::Ambiguous(ids) => named.extend(ids.iter().map(pad)),
            Association::Conflicting(ids) => {
                conflicting = true;
                named.extend(ids.iter().map(pad));
            }
            Association::Unresolved => {}
        }
    }
    let named = named.into_iter().collect::<Vec<_>>();
    match named.as_slice() {
        _ if conflicting => Association::Conflicting(named),
        [] => Association::Unresolved,
        [pad] => Association::Resolved(*pad),
        _ => Association::Ambiguous(named),
    }
}

/// A contact's component, pin, and padstack with its location.
type PadContact = (
    ComponentOccurrenceId,
    Option<Symbol>,
    Option<(Symbol, Point)>,
);

/// The pad rule of [`PadId`]: for each contact, the index of the first
/// contact of its pad. Contacts of one component join through an equal pin,
/// or through an exactly equal padstack and location.
fn pad_firsts(contacts: impl IntoIterator<Item = PadContact>) -> Vec<usize> {
    fn find(root: &mut [usize], mut index: usize) -> usize {
        while root[index] != index {
            root[index] = root[root[index]];
            index = root[index];
        }
        index
    }
    let mut root = Vec::new();
    let mut by_pin = HashMap::new();
    let mut by_land = HashMap::new();
    for (index, (component, pin, land)) in contacts.into_iter().enumerate() {
        root.push(index);
        let pin = pin.map(|pin| *by_pin.entry((component, pin)).or_insert(index));
        let land = land.map(|(padstack, at)| {
            let land = (
                component,
                padstack,
                exact_coordinate(at.x),
                exact_coordinate(at.y),
            );
            *by_land.entry(land).or_insert(index)
        });
        for first in pin.into_iter().chain(land) {
            let (a, b) = (find(&mut root, index), find(&mut root, first));
            root[a.max(b)] = a.min(b);
        }
    }
    (0..root.len())
        .map(|index| find(&mut root, index))
        .collect()
}

/// Lands of one association context in view order, indexed once by image
/// bounds and by the identities IPC evidence can name.
struct LandIndex<'a> {
    lands: Vec<&'a PhysicalLand>,
    bounds: BBoxIndex,
    by_component_ref: HashMap<Symbol, Vec<u32>>,
    by_padstack: HashMap<Symbol, Vec<u32>>,
}

impl<'a> LandIndex<'a> {
    fn new(lands: Vec<&'a PhysicalLand>) -> Self {
        let mut by_component_ref = HashMap::<_, Vec<u32>>::new();
        let mut by_padstack = HashMap::<_, Vec<u32>>::new();
        for (id, land) in lands.iter().enumerate() {
            for reference in &land.component_refs {
                by_component_ref
                    .entry(*reference)
                    .or_default()
                    .push(id as u32);
            }
            if let Some(padstack) = land.padstack {
                by_padstack.entry(padstack).or_default().push(id as u32);
            }
        }
        Self {
            bounds: BBoxIndex::new(lands.iter().map(|land| land.image.bbox()).collect()),
            lands,
            by_component_ref,
            by_padstack,
        }
    }

    /// Whether `lands` are one pad of one resolved component ([`pad_firsts`]).
    fn one_pad(&self, lands: &[LandId]) -> bool {
        let contacts = lands.iter().map(|id| {
            let land = self.lands.iter().find(|land| land.id == *id)?;
            let placement = land.padstack.map(|padstack| (padstack, land.at));
            Some((*land.component.resolved()?, land.pin, placement))
        });
        let contacts = contacts.collect::<Option<Vec<_>>>().unwrap_or_default();
        !contacts.is_empty() && pad_firsts(contacts).iter().all(|&first| first == 0)
    }

    /// Ascending ids of a superset of the lands `evidence` names, through
    /// its most selective identity.
    fn claimed(&self, evidence: &FeatureEvidence) -> Vec<u32> {
        if !evidence.component_refs.is_empty() {
            let mut ids = evidence
                .component_refs
                .iter()
                .filter_map(|reference| self.by_component_ref.get(reference))
                .flatten()
                .copied()
                .collect::<Vec<_>>();
            ids.sort_unstable();
            ids.dedup();
            ids
        } else if let Some(padstack) = evidence.geometry_ref {
            self.by_padstack.get(&padstack).cloned().unwrap_or_default()
        } else {
            (0..self.lands.len() as u32).collect()
        }
    }
}

fn region_contains_disk(region: &ContourSet, center: Point, radius: f64) -> bool {
    region.bbox().contains_point(center)
        && region.contains_point(center)
        && region.rings().all(|ring| {
            (0..ring.len()).all(|i| {
                let ([x0, y0], [x1, y1]) = (ring[i], ring[(i + 1) % ring.len()]);
                crate::geom::dist::point_segment(center, Point::new(x0, y0), Point::new(x1, y1)).0
                    > radius
            })
        })
}

fn associate_lands(
    image: &ContourSet,
    board: Option<LayoutOccurrenceId>,
    side: Side,
    evidence: &FeatureEvidence,
    index: &LandIndex<'_>,
) -> Result<Association<LandId>> {
    let has_explicit_evidence = !evidence.component_refs.is_empty()
        || evidence.pin.is_some()
        || evidence.geometry_ref.is_some();
    // Every source identity the feature carries must agree with the land's.
    let claims = |land: &PhysicalLand| {
        land.board == board
            && (side == Side::None || land.side == side)
            && (evidence.pin.is_none() || land.pin == evidence.pin)
            && (evidence.geometry_ref.is_none() || land.padstack == evidence.geometry_ref)
            && (evidence.component_refs.is_empty()
                || land
                    .component_refs
                    .iter()
                    .any(|reference| evidence.component_refs.contains(reference)))
    };
    let mut overlapping = Vec::new();
    let probe = image.bbox().center();
    let probe_inside_image = region_contains_disk(image, probe, tol::REGION_MM);
    for id in index.bounds.query(image.bbox()) {
        let land = index.lands[id];
        if !claims(land) {
            continue;
        }
        // If a disk of radius `tol::REGION_MM` around `probe` lies inside both
        // regions and their combined budget is satisfied, their intersection
        // has area >= pi * tol^2 > tol^2 without running a polygon boolean overlay.
        let fast_budget_ok = land.image.resolution == image.resolution
            && land
                .image
                .budget()
                .check(
                    land.image.uncertainty_mm.max(image.uncertainty_mm)
                        + crate::geom::accuracy::numerical_error(
                            land.image.bbox().union(image.bbox()),
                        ),
                )
                .is_ok();
        if (fast_budget_ok
            && probe_inside_image
            && region_contains_disk(&land.image, probe, tol::REGION_MM))
            || land.image.intersection(image)?.area() > tol::REGION_MM.powi(2)
        {
            overlapping.push(land.id);
        }
    }

    Ok(match overlapping.as_slice() {
        [land] => Association::Resolved(*land),
        [_, _, ..] => Association::Ambiguous(overlapping),
        // Named lands that the image misses contradict the source.
        [] if has_explicit_evidence => {
            let claimed = index
                .claimed(evidence)
                .into_iter()
                .map(|id| index.lands[id as usize])
                .filter(|land| claims(land))
                .map(|land| land.id)
                .collect::<Vec<_>>();
            if claimed.is_empty() {
                Association::Unresolved
            } else {
                Association::Conflicting(claimed)
            }
        }
        [] => Association::Unresolved,
    })
}

/// One land of a sided termination, for exact-geometry association.
struct TerminationLand<'a> {
    termination: PhysicalTerminationId,
    land: &'a PhysicalLand,
}

/// Terminations of one physical view by id, by the identities hole evidence
/// can name, and by the bounds of their lands.
struct TerminationIndex<'a> {
    terminations: &'a [PhysicalTermination],
    by_layout: HashMap<LayoutOccurrenceId, Vec<u32>>,
    by_designator: HashMap<(LayoutOccurrenceId, Symbol), Vec<u32>>,
    /// In termination then land order, so bounds queries keep that order.
    lands: Vec<TerminationLand<'a>>,
    land_bounds: BBoxIndex,
}

impl<'a> TerminationIndex<'a> {
    fn new(
        design: &Design,
        lands: &'a [PhysicalLand],
        terminations: &'a [PhysicalTermination],
    ) -> Self {
        let land_by_id = lands
            .iter()
            .map(|land| (land.id, land))
            .collect::<HashMap<_, _>>();
        let mut by_layout = HashMap::<_, Vec<u32>>::new();
        let mut by_designator = HashMap::<_, Vec<u32>>::new();
        for (index, termination) in terminations.iter().enumerate() {
            let layout = termination.component.layout;
            by_layout.entry(layout).or_default().push(index as u32);
            if let Some(designator) = design
                .component_definition(termination.component.component)
                .and_then(|component| component.source.ref_des)
            {
                by_designator
                    .entry((layout, designator))
                    .or_default()
                    .push(index as u32);
            }
        }
        let termination_lands = terminations
            .iter()
            .filter(|termination| termination.side != Side::None)
            .flat_map(|termination| {
                let land_by_id = &land_by_id;
                termination.lands.iter().filter_map(move |land| {
                    let land = land_by_id[land];
                    (land.side == termination.side).then_some(TerminationLand {
                        termination: termination.id,
                        land,
                    })
                })
            })
            .collect::<Vec<_>>();
        Self {
            terminations,
            by_layout,
            by_designator,
            land_bounds: BBoxIndex::new(
                termination_lands
                    .iter()
                    .map(|entry| entry.land.image.bbox())
                    .collect(),
            ),
            lands: termination_lands,
        }
    }

    /// Terminations of `layout` agreeing with every identity in `evidence`,
    /// in id order.
    fn claimed(
        &self,
        layout: LayoutOccurrenceId,
        evidence: &FeatureEvidence,
    ) -> Vec<PhysicalTerminationId> {
        let named = evidence
            .component_refs
            .iter()
            .filter_map(|designator| self.by_designator.get(&(layout, *designator)));
        let unnamed = evidence
            .component_refs
            .is_empty()
            .then(|| self.by_layout.get(&layout))
            .flatten();
        named
            .chain(unnamed)
            .flatten()
            .map(|&index| &self.terminations[index as usize])
            .filter(|termination| evidence.pin.is_none() || evidence.pin == Some(termination.pin))
            .map(|termination| termination.id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// The termination of every land on `board` that `keep` accepts and
    /// `image` overlaps by positive area, in index order.
    fn overlapping(
        &self,
        image: &ContourSet,
        board: Option<LayoutOccurrenceId>,
        keep: impl Fn(&PhysicalLand) -> bool,
    ) -> Result<Vec<PhysicalTerminationId>> {
        let mut terminations = Vec::new();
        for id in self.land_bounds.query(image.bbox()) {
            let TerminationLand { termination, land } = self.lands[id];
            if land.board == board
                && keep(land)
                && land.image.intersection(image)?.area() > tol::REGION_MM.powi(2)
            {
                terminations.push(termination);
            }
        }
        Ok(terminations)
    }

    /// The side every termination of `association` mounts on, if they agree.
    fn common_side(&self, association: &Association<PhysicalTerminationId>) -> Option<Side> {
        let ids = match association {
            Association::Resolved(id) => std::slice::from_ref(id),
            Association::Ambiguous(ids) | Association::Conflicting(ids) => ids,
            Association::Unresolved => return None,
        };
        // Ids are positions: terminations are numbered in their sorted order.
        let side = |id: &PhysicalTerminationId| {
            let termination = self.terminations.get(id.0 as usize)?;
            (termination.id == *id).then_some(termination.side)
        };
        let first = side(ids.first()?)?;
        (first != Side::None && ids.iter().all(|id| side(id) == Some(first))).then_some(first)
    }
}

fn protection_side_compatible(assembly_side: Side, protection_side: Side) -> bool {
    protection_side == Side::None
        || (assembly_side != Side::None && assembly_side == protection_side)
}

#[cfg(test)]
mod tests;
