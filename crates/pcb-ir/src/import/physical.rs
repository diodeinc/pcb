//! Derived physical occurrences and source-backed relationships.
//!
//! This is a view over [`ImportedDesign`], not another design representation:
//! geometry remains owned once by the canonical IPC document and final images
//! are composed on demand for the requested layout scope.

use crate::geom::Resolution;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result, bail, ensure};
use ipc2581::Symbol;
use ipc2581::types::{
    LayerFunction, PackagePinElectricalType, PackagePinMountType, PackagePinType,
};

use crate::dialects::Side;
use crate::dialects::artwork;
use crate::dialects::ipc::{
    ArtworkScope, ArtworkTarget, Feature, FeatureDomain, FeatureKind, FeatureSpan, PlatingKind,
    SimpleShape, lower_layer_to_artwork_with,
};
use crate::geom::dfm::BBoxIndex;
use crate::geom::{ContourSet, Point, Polarity, Span, tol};
use crate::import::ipc2581::{
    ComponentOccurrenceId, FeatureOccurrence, FeatureOccurrenceId, ImportedDesign, LayerId,
    LayoutOccurrenceId, PopulationState, feature_occurrence_id, is_copper, layer_role,
    side_for_layer,
};

/// A relationship whose uncertainty is part of the result rather than hidden
/// behind a guessed nearest object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Association<T> {
    Resolved(T),
    Unresolved,
    Ambiguous(Vec<T>),
    Conflicting(Vec<T>),
}

impl<T> Association<T> {
    pub fn resolved(&self) -> Option<&T> {
        match self {
            Self::Resolved(value) => Some(value),
            Self::Unresolved | Self::Ambiguous(_) | Self::Conflicting(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LandId(pub FeatureOccurrenceId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PhysicalTerminationId(pub u32);

/// One contact of one component occurrence. Terminations of a component
/// share a pad when they name the same pin, so one pin drawn as several
/// lands is one pad, or when their lands have exactly equal padstack and
/// location, so stacked pins such as USB-C A1 and B12 are one pad. No
/// geometric tolerance applies. Pads are numbered in termination order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PadId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PasteRegionId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PasteIslandId {
    pub source: FeatureOccurrenceId,
    pub island: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MaskOpeningId {
    pub source: FeatureOccurrenceId,
    pub island: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HoleId(pub FeatureOccurrenceId);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssociationBasis {
    SourceIdentity,
    ExactGeometry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhysicalHoleKind {
    Round,
    Square,
    Slot,
}

#[derive(Debug, Clone)]
pub struct HoleProtectionEvidence {
    pub source: FeatureOccurrenceId,
    pub layer: LayerId,
    pub function: LayerFunction,
    pub side: Side,
    pub span: FeatureSpan,
    pub spec_refs: Vec<Symbol>,
}

#[derive(Debug, Clone)]
pub struct PhysicalLand {
    pub id: LandId,
    pub layer: LayerId,
    pub side: Side,
    pub at: Point,
    pub image: ContourSet,
    pub board: Option<LayoutOccurrenceId>,
    pub component: Association<ComponentOccurrenceId>,
    pub component_refs: Vec<Symbol>,
    pub pin: Option<Symbol>,
    pub padstack: Option<Symbol>,
    pub primitive: Option<Symbol>,
    pub net: Option<Symbol>,
}

/// One explicitly identified electrical package contact on the board.
///
/// Copper-layer replicas share a termination only when their IPC component,
/// pin, padstack, and location identities are exactly equal.
#[derive(Debug, Clone)]
pub struct PhysicalTermination {
    pub id: PhysicalTerminationId,
    pub pad: PadId,
    pub component: ComponentOccurrenceId,
    pub pin: Symbol,
    pub pin_type: PackagePinType,
    pub mount_type: Option<PackagePinMountType>,
    pub padstack: Symbol,
    pub at: Point,
    pub side: Side,
    pub population: PopulationState,
    pub lands: Vec<LandId>,
    /// The net its lands name: `Unresolved` when none names one, and
    /// `Conflicting` lists the nets, in land order, when they disagree. A
    /// land with no net names none and disagrees with nothing.
    pub net: Association<Symbol>,
}

#[derive(Debug, Clone)]
pub struct PasteIsland {
    pub id: PasteIslandId,
    pub layer: LayerId,
    pub side: Side,
    pub at: Point,
    pub image: ContourSet,
    pub board: Option<LayoutOccurrenceId>,
    pub component: Association<ComponentOccurrenceId>,
    pub pin: Option<Symbol>,
    pub padstack: Option<Symbol>,
    pub population: PopulationState,
    /// The electrical termination this paste feeds. IPC component, pin,
    /// padstack, and location identity decides when it names a termination.
    /// Otherwise the island links to the one termination whose source lands
    /// on its mounting side it overlaps; lands of no termination do not
    /// count. When the paste names components, found or not, only their
    /// terminations count, and overlapping only other components' is
    /// `Conflicting`.
    pub termination: Association<PhysicalTerminationId>,
    pub termination_basis: Option<AssociationBasis>,
}

/// One connected component of the paste printed on one side of one board:
/// the union of its paste islands, so overlapping and duplicate features
/// count once and clears stay cut out.
#[derive(Debug, Clone)]
pub struct PasteRegion {
    pub id: PasteRegionId,
    pub side: Side,
    pub board: Option<LayoutOccurrenceId>,
    pub image: ContourSet,
    /// The islands of [`AssemblyView::paste_islands`] that each overlap this
    /// region more than any other.
    pub islands: Vec<PasteIslandId>,
    /// The pad its islands' termination links name: `Resolved` when they
    /// name one pad, `Ambiguous` when they name several, and `Conflicting`
    /// when any island's link is.
    pub pad: Association<PadId>,
    /// `SourceIdentity` only when every island links by identity.
    pub pad_basis: Option<AssociationBasis>,
    /// The population of the linked pad's component and of every component
    /// an island resolves to; `Conflicting` lists the states when they
    /// disagree.
    pub population: Association<PopulationState>,
}

#[derive(Debug, Clone)]
pub struct MaskOpening {
    pub id: MaskOpeningId,
    pub layer: LayerId,
    pub side: Side,
    pub image: ContourSet,
    pub board: Option<LayoutOccurrenceId>,
    pub lands: Association<LandId>,
}

#[derive(Debug, Clone)]
pub struct PhysicalHole {
    pub id: HoleId,
    pub layer: LayerId,
    pub source_name: Option<Symbol>,
    pub kind: PhysicalHoleKind,
    pub at: Point,
    pub finished_diameter: Option<f64>,
    pub assembly_side: Side,
    pub image: ContourSet,
    pub board: Option<LayoutOccurrenceId>,
    pub plating: PlatingKind,
    pub padstack: Option<Symbol>,
    pub net: Option<Symbol>,
    pub span: FeatureSpan,
    pub spec_refs: Vec<Symbol>,
    /// The termination its evidence names. Without evidence, the terminations
    /// whose source lands it overlaps, or only those of its own padstack when
    /// it overlaps any.
    pub termination: Association<PhysicalTerminationId>,
    pub termination_basis: Option<AssociationBasis>,
    /// The pad of `termination`: `Resolved` when several candidate
    /// terminations are one pad.
    pub pad: Association<PadId>,
    pub protection: Vec<HoleProtectionEvidence>,
    /// One explicit result per copper layer the opening geometrically reaches,
    /// or one resolved result per land where it reaches several lands of one
    /// pad ([`PadId`]). Associations use source geometry before routing and
    /// clears, so links can name lands with no surviving final copper.
    pub lands: Vec<LayerLandAssociation>,
}

#[derive(Debug, Clone)]
pub struct LayerLandAssociation {
    pub layer: LayerId,
    pub land: Association<LandId>,
}

/// The physical facts used by manufacturing and DFM consumers in one common
/// coordinate frame for a selected layout scope.
#[derive(Debug, Clone, Default)]
pub struct PhysicalView {
    /// Lands before routing and clears. Hole-linked IDs resolve here.
    pub source_lands: Vec<PhysicalLand>,
    /// Surviving copper, with the same IDs as `source_lands`.
    pub lands: Vec<PhysicalLand>,
    /// Electrical contacts derived from surviving lands.
    pub terminations: Vec<PhysicalTermination>,
    pub paste_islands: Vec<PasteIsland>,
    pub mask_openings: Vec<MaskOpening>,
    pub holes: Vec<PhysicalHole>,
}

/// The part of [`PhysicalView`] that component assembly consumes, as
/// [`ImportedDesign::assembly_view`] derives it.
#[derive(Debug, Clone, Default)]
pub struct AssemblyView {
    /// Surviving copper, as in [`PhysicalView::lands`].
    pub lands: Vec<PhysicalLand>,
    pub terminations: Vec<PhysicalTermination>,
    pub paste_islands: Vec<PasteIsland>,
    /// The paste of each side and board as disjoint regions, in island order.
    pub paste_regions: Vec<PasteRegion>,
    pub holes: Vec<AssemblyHole>,
}

/// A drilled opening and the termination it serves, as in [`PhysicalHole`].
#[derive(Debug, Clone)]
pub struct AssemblyHole {
    pub id: HoleId,
    /// The hole's opening, as in [`PhysicalHole::image`].
    pub image: ContourSet,
    pub plating: PlatingKind,
    pub termination: Association<PhysicalTerminationId>,
    pub termination_basis: Option<AssociationBasis>,
    pub pad: Association<PadId>,
}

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

impl ImportedDesign {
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
        let lands = self.derive_physical_lands(scope, &components, false, &|_| true, resolution)?;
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
        let lands = self.derive_physical_lands(
            scope,
            &components,
            true,
            &|land| land.board == board,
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
    fn span_opens_onto(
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
        self.attach_hole_protection(scope, &mut holes, false, resolution)?;
        let mut fills = HashMap::new();
        for hole in &holes {
            for evidence in &hole.protection {
                if evidence.function == LayerFunction::HoleFill
                    && !fills.contains_key(&evidence.layer)
                {
                    fills.insert(
                        evidence.layer,
                        self.composed_layer_image(evidence.layer, scope, resolution)?,
                    );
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
            // Vias open only where the mask does, clipped together: one pass over the mask.
            let (mut openings, mut vias) = (Vec::new(), Vec::new());
            let reaches = |span, unknown| {
                self.span_opens_onto(span, surface, copper)
                    .unwrap_or(unknown)
            };
            for hole in &holes {
                if !reaches(hole.span, true) || hole.plating == PlatingKind::ViaCapped {
                    continue;
                }
                let mut opening = hole.image.clone();
                for evidence in &hole.protection {
                    if (evidence.side == side || evidence.side == Side::None)
                        && reaches(evidence.span, evidence.side == side)
                        && let Some(fill) = fills.get(&evidence.layer)
                    {
                        opening = opening.difference(fill)?;
                    }
                }
                if known_mask && hole.plating == PlatingKind::Via {
                    vias.push(opening);
                } else {
                    openings.push(opening);
                }
            }
            openings.push(ContourSet::union_all(resolution, vias)?.intersection(&mask)?);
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
        self.attach_hole_protection(scope, &mut holes, true, resolution)?;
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
        include: &dyn Fn(&FeatureOccurrence) -> bool,
        resolution: Resolution,
    ) -> Result<Vec<PhysicalLand>> {
        let mut lands = Vec::new();
        for (layer_index, layer) in self.layer_definitions.iter().enumerate() {
            if !is_copper(layer.layer_function) {
                continue;
            }
            let layer_id = LayerId(layer_index as u32);
            let side = side_for_layer(layer.side);
            // Associations need source lands even when composition removes
            // their entire copper image. Share identity extraction below.
            let images = if source_geometry {
                self.feature_occurrences(layer_id, scope)?
                    .into_iter()
                    .map(|occurrence| (occurrence, None))
                    .collect::<Vec<_>>()
            } else {
                self.attributed_feature_images(layer_id, scope, is_land, resolution)?
                    .into_iter()
                    .map(|(occurrence, image)| (occurrence, Some(image)))
                    .collect()
            };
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
                lands.push(PhysicalLand {
                    id: LandId(source),
                    layer: layer_id,
                    side,
                    at,
                    image: image.map_or_else(|| self.feature_region(occurrence, resolution), Ok)?,
                    board: occurrence.board,
                    component: component_association(source, &evidence, components),
                    component_refs: evidence.component_refs.clone(),
                    pin: evidence.pin,
                    padstack: feature.padstack_ref,
                    primitive: feature.primitive_ref.and_then(|primitive| primitive.id()),
                    net: feature.net,
                });
            }
        }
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
        let mut holes = Vec::new();
        for (layer_id, occurrence, feature) in self.drilled_features(scope)? {
            if !include(&occurrence) {
                continue;
            }
            let image = self.feature_region(occurrence, resolution)?;
            let evidence = self.feature_evidence(occurrence.id);
            let mut layer_lands = Vec::new();
            for (&copper_layer, candidates) in &lands_by_layer {
                if !feature_spans_layer(
                    feature.intent.span,
                    self.layer_definitions[copper_layer.0 as usize].name,
                    &layer_order,
                ) {
                    continue;
                }
                let land =
                    associate_lands(&image, occurrence.board, Side::None, &evidence, candidates)?;
                // An opening through several lands of one pad is drilled
                // through each. Lands of different pads stay ambiguous.
                let lands = match land {
                    Association::Ambiguous(lands) if candidates.one_pad(&lands) => {
                        lands.into_iter().map(Association::Resolved).collect()
                    }
                    land => vec![land],
                };
                layer_lands.extend(lands.into_iter().map(|land| LayerLandAssociation {
                    layer: copper_layer,
                    land,
                }));
            }
            holes.push(PhysicalHole {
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
                at: occurrence.root_from_local.transform_point(feature.center),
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
            });
        }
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

    /// Give each hole the fill and coating features over it. `on_assembly_side`
    /// keeps sided protection only on holes assembled from that side.
    fn attach_hole_protection(
        &self,
        scope: ArtworkScope,
        holes: &mut [PhysicalHole],
        on_assembly_side: bool,
        resolution: Resolution,
    ) -> Result<()> {
        let stackup = physical_stackup_layers(&self.stackups, &self.layer_definitions)?;
        let stackup = stackup.as_deref();
        let hole_bounds = BBoxIndex::new(holes.iter().map(|hole| hole.image.bbox()).collect());
        for (layer_index, layer) in self.layer_definitions.iter().enumerate() {
            if !matches!(
                layer.layer_function,
                LayerFunction::HoleFill
                    | LayerFunction::CoatingCond
                    | LayerFunction::CoatingNonCond
            ) {
                continue;
            }
            let layer_id = LayerId(layer_index as u32);
            for (occurrence, image) in
                self.attributed_feature_images(layer_id, scope, |_| true, resolution)?
            {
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
                for hole in hole_bounds.query(image.bbox()) {
                    let hole = &mut holes[hole];
                    if hole.board == occurrence.board
                        && (!on_assembly_side
                            || protection_side_compatible(hole.assembly_side, evidence.side))
                        && feature_spans_overlap(hole.span, evidence.span, stackup)
                        && hole.image.intersection(&image)?.area() > tol::REGION_MM.powi(2)
                    {
                        hole.protection.push(evidence.clone());
                    }
                }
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
        let definition = self
            .layer_definition(layer)
            .context("layer id is outside the imported design")?;
        let occurrences = self
            .feature_occurrences(layer, scope)?
            .into_iter()
            .map(|occurrence| (occurrence.id, occurrence))
            .collect::<std::collections::HashMap<_, _>>();
        let mut document = self.materialize_layer(layer, scope)?;
        crate::dialects::ipc::process::expand_feature_placement_groups(&mut document);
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
        let (mut layers, _) = artwork::compose_owner_regions(
            &artwork,
            |owner| {
                let owner = (*owner)?;
                self.feature_definition(owner.feature)
                    .filter(|feature| include(feature))
                    .map(|_| owner)
            },
            resolution,
        )?;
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
    for id in index.bounds.query(image.bbox()) {
        let land = index.lands[id];
        if claims(land) && land.image.intersection(image)?.area() > tol::REGION_MM.powi(2) {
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
        design: &ImportedDesign,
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

fn feature_spans_layer(span: FeatureSpan, target: Symbol, layer_order: &[Symbol]) -> bool {
    // Source-land links retain candidates for unresolved spans, unlike exact
    // assembly evidence. Resolve known spans with the same physical predicate.
    if let FeatureSpan::FromTo { .. } | FeatureSpan::Unknown = span
        && span_endpoints(span).is_none_or(|ends| ends.iter().any(|end| !layer_order.contains(end)))
    {
        return true;
    }
    feature_definitely_spans_layer(span, target, Some(layer_order))
}

pub(super) fn feature_definitely_spans_layer(
    span: FeatureSpan,
    target: Symbol,
    stackup: Option<&[Symbol]>,
) -> bool {
    let (from, to) = match span {
        FeatureSpan::Unknown | FeatureSpan::FromTo { from: None, .. } => return false,
        FeatureSpan::ThroughBoard => return true,
        FeatureSpan::Layer(layer) => return layer == target,
        FeatureSpan::FromTo { to: None, .. } => return false,
        FeatureSpan::FromTo {
            from: Some(from),
            to: Some(to),
        } => (from, to),
    };
    if target == from || target == to {
        return true;
    }
    let Some(layers) = stackup else {
        return false;
    };
    let Some((from, to)) = span_range_in_stackup([from, to], layers) else {
        return false;
    };
    layers
        .iter()
        .position(|layer| *layer == target)
        .is_some_and(|target| (from..=to).contains(&target))
}

fn feature_spans_overlap(
    left: FeatureSpan,
    right: FeatureSpan,
    stackup: Option<&[Symbol]>,
) -> bool {
    if matches!(left, FeatureSpan::ThroughBoard) {
        return matches!(right, FeatureSpan::ThroughBoard) || span_endpoints(right).is_some();
    }
    if matches!(right, FeatureSpan::ThroughBoard) {
        return span_endpoints(left).is_some();
    }
    let Some(left) = span_endpoints(left) else {
        return false;
    };
    let Some(right) = span_endpoints(right) else {
        return false;
    };
    let ranges = stackup.and_then(|layers| {
        Some((
            span_range_in_stackup(left, layers)?,
            span_range_in_stackup(right, layers)?,
        ))
    });
    match ranges {
        // A span occupies the depth between its terminal layers, so spans that
        // only meet at a shared terminal layer, such as stacked microvias,
        // share none. A single-layer span has no depth of its own and meets
        // every span that reaches its layer.
        Some((left, right)) => {
            let (first, last) = (left.0.max(right.0), left.1.min(right.1));
            first < last || (first == last && (left.0 == left.1 || right.0 == right.1))
        }
        // Without a resolved order, a shared terminal layer is the only evidence.
        None => left.iter().any(|layer| right.contains(layer)),
    }
}

fn span_endpoints(span: FeatureSpan) -> Option<[Symbol; 2]> {
    match span {
        FeatureSpan::Layer(layer) => Some([layer, layer]),
        FeatureSpan::FromTo {
            from: Some(from),
            to: Some(to),
        } => Some([from, to]),
        FeatureSpan::Unknown | FeatureSpan::ThroughBoard | FeatureSpan::FromTo { .. } => None,
    }
}

fn span_range_in_stackup(span: [Symbol; 2], stackup: &[Symbol]) -> Option<(usize, usize)> {
    let from = stackup.iter().position(|layer| *layer == span[0])?;
    let to = stackup.iter().position(|layer| *layer == span[1])?;
    Some((from.min(to), from.max(to)))
}

/// Resolve physical order, distinguishing absent, invalid, and ambiguous stacks.
/// Unnumbered stacks and tied sequence numbers retain their source order, as in
/// the canonical IPC view.
pub fn physical_stackup_layers(
    stackups: &[ipc2581::types::Stackup],
    declarations: &[ipc2581::types::Layer],
) -> Result<Option<Vec<Symbol>>> {
    let stackup = match stackups {
        [] => return Ok(None),
        [stackup] => stackup,
        _ => bail!(
            "physical layer spans require exactly one stackup; per-step stackup selection is unsupported"
        ),
    };
    let mut layers = stackup.layers.iter().collect::<Vec<_>>();
    ensure!(!layers.is_empty(), "physical stackup contains no layers");
    if layers.iter().all(|layer| layer.layer_number.is_some()) {
        layers.sort_by_key(|layer| layer.layer_number);
    } else {
        ensure!(
            layers.iter().all(|layer| layer.layer_number.is_none()),
            "physical stackup mixes numbered and unnumbered layers"
        );
    }
    let order = layers
        .into_iter()
        .map(|layer| layer.layer_ref)
        .collect::<Vec<_>>();
    let unique = order.iter().copied().collect::<HashSet<_>>();
    ensure!(
        unique.len() == order.len(),
        "physical stackup repeats a layer reference"
    );
    let mut copper = HashSet::new();
    for layer in declarations
        .iter()
        .filter(|layer| is_copper(layer.layer_function))
    {
        ensure!(
            copper.insert(layer.name),
            "duplicate copper layer declarations make physical spans ambiguous"
        );
        ensure!(
            unique.contains(&layer.name),
            "physical stackup omits declared copper layers"
        );
    }
    Ok(Some(order))
}

#[cfg(test)]
mod tests {
    use ipc2581::Ipc2581;

    use super::*;
    use crate::geom::path::{ContourBuf, PathCmd};
    use crate::geom::{LineCap, Paint, StrokeStyle};
    use crate::import::ipc2581::import_design;

    fn import(xml: &str) -> ImportedDesign {
        import_design(&Ipc2581::parse(xml).unwrap(), Resolution::default()).unwrap()
    }

    /// Every drilled opening of the Board scope, which its one occurrence holds.
    fn board_holes(imported: &ImportedDesign, resolution: Resolution) -> Result<Vec<PhysicalHole>> {
        imported.physical_holes_of(ArtworkScope::Board, LayoutOccurrenceId::Root, resolution)
    }

    fn board_image(imported: &ImportedDesign, layer: &str) -> ContourSet {
        let layer = imported.layer_id(layer).unwrap();
        imported
            .composed_layer_image(layer, ArtworkScope::Board, Resolution::default())
            .unwrap()
    }

    /// Whether `image` leaves `hole` open, up to the uncertainty of both.
    fn is_cut_out(image: &ContourSet, hole: &ContourSet) -> bool {
        let core = hole.disk_erode(image.uncertainty_mm + hole.uncertainty_mm);
        image.intersection(&core.unwrap()).unwrap().is_empty()
    }

    #[test]
    fn stacked_spans_share_no_depth_but_single_layer_spans_meet_their_layer() {
        let mut interner = ipc2581::Interner::default();
        let layers = ["L1", "D1", "L2", "D2", "L3"].map(|name| interner.intern(name));
        let [l1, _, l2, _, l3] = layers;
        let span = |from, to| FeatureSpan::FromTo {
            from: Some(from),
            to: Some(to),
        };
        let overlap = |left, right| feature_spans_overlap(left, right, Some(&layers));
        assert!(!overlap(span(l1, l2), span(l2, l3)), "stacked microvias");
        assert!(overlap(span(l1, l3), span(l2, l3)), "nested spans");
        assert!(
            overlap(span(l1, l2), FeatureSpan::Layer(l2)),
            "terminal layer"
        );
        assert!(
            overlap(span(l1, l3), FeatureSpan::Layer(l2)),
            "interior layer"
        );
        assert!(!overlap(span(l1, l2), FeatureSpan::Layer(l3)));
        assert!(
            feature_spans_overlap(span(l1, l2), span(l2, l3), None),
            "an unresolved order keeps the shared terminal layer as evidence"
        );
    }

    #[test]
    fn physical_associations_propagate_geometry_budget_errors() {
        let imported = import(physical_fixture());
        let scope = ArtworkScope::Board;
        let coarse = Resolution::default();
        let fine = coarse.with_accuracy(crate::geom::GeometryAccuracy::new(0.0001).unwrap());
        let lands = imported.physical_lands(scope, coarse).unwrap();

        // Individually valid images can exceed the tighter budget when combined.
        let hole_error = imported
            .derive_physical_holes(scope, &lands, &|_| true, fine)
            .unwrap_err();
        let mask_error = imported.mask_openings(scope, &lands, fine).unwrap_err();
        let terminations = imported.derive_physical_terminations(&lands);
        let mut holes = board_holes(&imported, fine).unwrap();
        holes[0].span = FeatureSpan::ThroughBoard;
        let assembly_error = imported
            .attach_hole_terminations(&lands, &terminations, &mut holes)
            .unwrap_err();
        for error in [hole_error, mask_error, assembly_error] {
            assert!(
                matches!(
                    error.downcast_ref::<crate::geom::AccuracyError>(),
                    Some(crate::geom::AccuracyError::BudgetExceeded { .. })
                ),
                "{error}"
            );
        }
    }

    #[test]
    fn domain_queries_do_not_materialize_unrelated_layers() {
        // Neither a paste layer nor a hole-protection layer is any business
        // of the land and opening queries.
        for function in ["SOLDERPASTE", "HOLEFILL"] {
            let xml = physical_fixture().replace(
                "<Layer name=\"PASTE\" layerFunction=\"SOLDERPASTE\"",
                &format!("<Layer name=\"PASTE\" layerFunction=\"{function}\""),
            );
            let mut imported = import(&xml);
            make_artwork_invalid(&mut imported, "PASTE");

            let lands = imported.physical_lands(ArtworkScope::Board, Resolution::default());
            assert_eq!(lands.unwrap().len(), 7);
            let holes = board_holes(&imported, Resolution::default()).unwrap();
            assert_eq!(holes.len(), 1);
            assert_eq!(holes[0].termination, Association::Unresolved);
            assert!(holes[0].protection.is_empty());
            assert!(
                imported
                    .physical_view(ArtworkScope::Board, Resolution::default())
                    .unwrap_err()
                    .to_string()
                    .contains("mixes Fill and Stroke paths"),
                "{function}"
            );
        }
    }

    #[test]
    fn a_sided_hole_fill_closes_only_its_own_surface() {
        // A through hole on an unsided drill layer under fill declared on
        // the top side alone.
        let xml = physical_fixture()
            .replace(
                "<Layer name=\"DRILL\"",
                r#"<Layer name="FILL" layerFunction="HOLEFILL" side="TOP" polarity="POSITIVE"><Span fromLayer="TOP" toLayer="BOTTOM"/></Layer>
      <Layer name="DRILL""#,
            )
            .replace(
                "      </Step>",
                r#"        <LayerFeature layerRef="FILL"><Set><Features><Location x="5" y="5"/><StandardPrimitiveRef id="paste"/></Features></Set></LayerFeature>
      </Step>"#,
            );
        Ipc2581::validate(&xml).unwrap();
        let imported = import(&xml);
        let copper = ["TOP", "BOTTOM"].map(|name| {
            let layer = imported.layer_id(name).unwrap();
            imported.layer_definition(layer).unwrap().name
        });
        let [top, bottom] = imported
            .surface_openings(ArtworkScope::Board, copper, Resolution::default())
            .unwrap();
        let hole = Point::new(5.0, 5.0);
        assert!(!top.contains_point(hole));
        assert!(bottom.contains_point(hole));
    }

    #[test]
    fn assembly_view_matches_physical_view_on_assembly_facts() {
        // A spanned plated hole under a hole-fill feature, so the full view
        // carries protection evidence the assembly view leaves out.
        let xml = physical_fixture()
            .replace(
                "<Layer name=\"DRILL\" layerFunction=\"DRILL\" side=\"ALL\" polarity=\"POSITIVE\"/>",
                r#"<Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"><Span fromLayer="TOP" toLayer="BOTTOM"/></Layer>
      <Layer name="FILL" layerFunction="HOLEFILL" side="ALL" polarity="POSITIVE"><Span fromLayer="TOP" toLayer="BOTTOM"/></Layer>"#,
            )
            .replace(
                "      </Step>",
                r#"        <LayerFeature layerRef="FILL"><Set><Features><Location x="5" y="5"/><StandardPrimitiveRef id="paste"/></Features></Set></LayerFeature>
      </Step>"#,
            );
        Ipc2581::validate(&xml).unwrap();
        let mut imported = import(&xml);
        let (scope, resolution) = (ArtworkScope::Board, Resolution::default());
        let full = imported.physical_view(scope, resolution).unwrap();
        assert!(!full.mask_openings.is_empty());
        assert!(!full.holes[0].protection.is_empty());
        assert!(full.holes[0].termination.resolved().is_some());
        assert!(
            full.paste_islands
                .iter()
                .any(|island| island.termination.resolved().is_some())
        );
        let holes = full
            .holes
            .iter()
            .map(|hole| AssemblyHole {
                id: hole.id,
                image: hole.image.clone(),
                plating: hole.plating,
                termination: hole.termination.clone(),
                termination_basis: hole.termination_basis,
                pad: hole.pad.clone(),
            })
            .collect::<Vec<_>>();
        let expected = format!(
            "{:?}",
            (&full.lands, &full.terminations, &full.paste_islands, &holes)
        );
        let narrow = |imported: &ImportedDesign| {
            let view = imported.assembly_view(scope, resolution).unwrap();
            format!(
                "{:?}",
                (
                    view.lands,
                    view.terminations,
                    view.paste_islands,
                    view.holes
                )
            )
        };
        assert_eq!(narrow(&imported), expected);

        // Mask and hole-protection artwork no physical view accepts leaves
        // the assembly facts unchanged.
        make_artwork_invalid(&mut imported, "MASK");
        make_artwork_invalid(&mut imported, "FILL");
        assert!(imported.physical_view(scope, resolution).is_err());
        assert_eq!(narrow(&imported), expected);

        // Paste artwork is the assembly view's own business.
        make_artwork_invalid(&mut imported, "PASTE");
        let error = imported.assembly_view(scope, resolution).unwrap_err();
        assert!(error.to_string().contains("mixes Fill and Stroke paths"));
    }

    #[test]
    fn unresolved_hole_spans_keep_land_links_without_geometry_association() {
        let xml = physical_fixture().replace(
            "<Layer name=\"DRILL\" layerFunction=\"DRILL\" side=\"ALL\" polarity=\"POSITIVE\"/>",
            "<Layer name=\"DRILL\" layerFunction=\"DRILL\" side=\"ALL\" polarity=\"POSITIVE\"><Span fromLayer=\"TOP\"/></Layer>",
        );
        Ipc2581::validate(&xml).expect("one-ended drill span conforms to IPC-2581C");
        let imported = import(&xml);
        let holes = board_holes(&imported, Resolution::default()).unwrap();

        assert_eq!(holes.len(), 1);
        assert_eq!(holes[0].lands.len(), 2);
        assert!(
            holes[0]
                .lands
                .iter()
                .any(|association| matches!(association.land, Association::Resolved(_)))
        );
        assert_eq!(holes[0].termination, Association::Unresolved);
        assert_eq!(
            imported
                .physical_view(ArtworkScope::Board, Resolution::default())
                .unwrap()
                .holes[0]
                .termination,
            Association::Unresolved
        );
    }

    #[test]
    fn slot_land_links_survive_routing_without_changing_final_copper() {
        for height in [0.4, 1.2] {
            let xml = physical_fixture().replace(
                "<Layer name=\"DRILL\" layerFunction=\"DRILL\" side=\"ALL\" polarity=\"POSITIVE\"/>",
                "<Layer name=\"DRILL\" layerFunction=\"DRILL\" side=\"ALL\" polarity=\"POSITIVE\"><Span fromLayer=\"TOP\" toLayer=\"BOTTOM\"/></Layer>",
            ).replace(
                "<Hole name=\"H1\" diameter=\"0.3\" platingStatus=\"PLATED\" plusTol=\"0\" minusTol=\"0\" x=\"5\" y=\"5\"/>",
                &format!("<SlotCavity name=\"S1\" platingStatus=\"PLATED\" plusTol=\"0\" minusTol=\"0\"><Location x=\"5\" y=\"5\"/><Oval width=\"2\" height=\"{height}\"/></SlotCavity>"),
            );
            Ipc2581::validate(&xml).unwrap();
            let imported = import(&xml);
            let holes = board_holes(&imported, Resolution::default()).unwrap();
            assert_eq!(holes.len(), 1);
            let hole = &holes[0];
            assert_eq!(hole.kind, PhysicalHoleKind::Slot);
            let top = imported.layer_id("TOP").unwrap();
            let link = hole.lands.iter().find(|link| link.layer == top).unwrap();
            let land = *link
                .land
                .resolved()
                .expect("routing must not erase source identity");
            let source = imported.feature_definition(land.0.feature).unwrap();
            assert_eq!(source.center, Point::new(5.0, 5.0));
            let final_lands = imported
                .physical_lands(ArtworkScope::Board, Resolution::default())
                .unwrap();
            let residue = final_lands.iter().find(|candidate| candidate.id == land);
            if height < 1.0 {
                let residue = residue.expect("narrow slot leaves copper on both sides");
                assert_eq!(residue.image.connected_components().len(), 2);
                assert!(residue.image.intersection(&hole.image).unwrap().is_empty());
            } else {
                assert!(residue.is_none(), "wide slot removes all land copper");
            }
            let view = imported
                .physical_view(ArtworkScope::Board, Resolution::default())
                .unwrap();
            assert_eq!(view.lands.len(), final_lands.len());
            assert_eq!(
                view.holes[0]
                    .lands
                    .iter()
                    .find(|link| link.layer == top)
                    .unwrap()
                    .land,
                Association::Resolved(land)
            );
            // The slot sits inside its pin's source land, so it serves that
            // pin even though it clears the copper it overlaps. A wide slot
            // leaves no surviving copper and so no termination.
            let termination = view
                .terminations
                .iter()
                .find(|termination| termination.lands.contains(&land))
                .map(|termination| termination.id);
            assert_eq!(termination.is_some(), height < 1.0);
            let expected = termination.map_or(Association::Unresolved, Association::Resolved);
            assert_eq!(view.holes[0].termination, expected);
            let assembly = imported
                .assembly_view(ArtworkScope::Board, Resolution::default())
                .unwrap();
            assert_eq!(assembly.holes[0].termination, expected);
        }
    }

    #[test]
    fn source_contacts_survive_complete_routing_and_clearing_in_a_panel() {
        for clear in [false, true] {
            let mut pads = String::new();
            let mut slots = String::new();
            for (x, y) in [(10, 20), (10, 22), (8, 20), (8, 22)] {
                pads.push_str(&format!(r#"<Set><Pad padstackDefRef="P"><Location x="{x}" y="{y}"/><StandardPrimitiveRef id="land"/><PinRef componentRef="J1" pin="S1"/></Pad></Set>"#));
                let height = if clear { 0.4 } else { 1.2 };
                slots.push_str(&format!(r#"<Set geometry="P"><SlotCavity name="slot-{x}-{y}" platingStatus="PLATED" plusTol="0" minusTol="0"><Location x="{x}" y="{y}"/><Oval width="1.8" height="{height}"/></SlotCavity></Set>"#));
                if clear {
                    pads.push_str(&format!(r#"<Set polarity="NEGATIVE"><Features><Location x="{x}" y="{y}"/><StandardPrimitiveRef id="clear"/></Features></Set>"#));
                }
            }
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="ASSEMBLY"/><StepRef name="panel"/>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="land"><Circle diameter="1"/></EntryStandard>
      <EntryStandard id="clear"><Circle diameter="1.5"/></EntryStandard>
    </DictionaryStandard>
  </Content>
  <Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
    <Layer name="ROUT" layerFunction="ROUT" side="ALL" polarity="POSITIVE"><Span fromLayer="TOP" toLayer="TOP"/></Layer>
    <Step name="board" type="BOARD">
      <PadStackDef name="P"/>
      <Component refDes="J1" packageRef="pkg" part="part" layerRef="TOP" mountType="THMT"><Xform rotation="90"/><Location x="10" y="20"/></Component>
      <LayerFeature layerRef="TOP">{pads}</LayerFeature>
      <LayerFeature layerRef="ROUT">{slots}</LayerFeature>
    </Step>
    <Step name="panel" type="PALLET"><StepRepeat stepRef="board" x="100" y="50" nx="2" ny="1" dx="30" dy="0" mirror="true"/></Step>
  </CadData></Ecad>
</IPC-2581>"#
            );
            let accuracy = crate::geom::GeometryAccuracy::new(0.001).unwrap();
            let resolution = Resolution::default().with_accuracy(accuracy);
            let imported = import_design(&Ipc2581::parse(&xml).unwrap(), resolution).unwrap();
            for (scope, count) in [(ArtworkScope::Board, 4), (ArtworkScope::ArrayFlattened, 8)] {
                let view = imported.physical_view(scope, resolution).unwrap();
                assert!(view.lands.is_empty(), "all final copper must stay removed");
                assert_eq!(view.source_lands.len(), count);
                assert_eq!(view.holes.len(), count);
                let by_id = view
                    .source_lands
                    .iter()
                    .map(|land| (land.id, land))
                    .collect::<HashMap<_, _>>();
                let mut linked = BTreeSet::new();
                for hole in &view.holes {
                    assert_eq!(hole.lands.len(), 1);
                    let id = *hole.lands[0].land.resolved().unwrap();
                    let land = by_id[&id];
                    assert_eq!(imported.resolve(land.pin.unwrap()), "S1");
                    assert_eq!(land.component.resolved().unwrap().layout, id.0.layout);
                    assert!(!land.image.is_empty());
                    assert_eq!(hole.at, land.at);
                    assert_eq!(hole.board, land.board);
                    assert!(
                        linked.insert(id),
                        "each slot must link a distinct source land"
                    );
                }
                assert_eq!(linked.len(), count);

                // One occurrence's openings are the scope's, derived alone.
                let facts = |hole: &PhysicalHole| {
                    let lands = hole.lands.iter();
                    let lands = lands.map(|link| (link.layer, link.land.clone()));
                    (hole.id, hole.at, hole.board, lands.collect::<Vec<_>>())
                };
                let mut alone = Vec::new();
                for (_, occurrence) in imported.layout_occurrences(scope).unwrap() {
                    let holes = imported
                        .physical_holes_of(scope, occurrence, resolution)
                        .unwrap();
                    assert!(holes.iter().all(|hole| hole.id.0.layout == occurrence));
                    alone.extend(holes.iter().map(facts));
                }
                alone.sort_by_key(|(id, ..)| *id);
                assert_eq!(alone, view.holes.iter().map(facts).collect::<Vec<_>>());
            }
        }
    }

    fn spanned_slot_fixture(order: [&str; 3], clear_inner: bool) -> String {
        let layers = order.map(|name| {
            let side = match name {
                "L0" => "TOP",
                "L1" => "INTERNAL",
                "L2" => "BOTTOM",
                _ => unreachable!(),
            };
            format!(r#"<Layer name="{name}" layerFunction="SIGNAL" side="{side}" polarity="POSITIVE"/>"#)
        }).join("\n");
        let clear = if clear_inner {
            r#"<Set polarity="NEGATIVE"><Features><Location x="0" y="0"/><Contour><Polygon>
              <PolyBegin x="-3" y="-3"/><PolyStepSegment x="3" y="-3"/>
              <PolyStepSegment x="3" y="3"/><PolyStepSegment x="-3" y="3"/>
              <PolyStepSegment x="-3" y="-3"/>
            </Polygon></Contour></Features></Set>"#
        } else {
            ""
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/>
    <DictionaryStandard units="MILLIMETER"><EntryStandard id="land"><Oval width="2.6" height="1"/></EntryStandard></DictionaryStandard>
  </Content>
  <Ecad name="design"><CadHeader units="MILLIMETER"/><CadData>
    {layers}
    <Layer name="ROUT" layerFunction="ROUT" side="ALL" polarity="POSITIVE"><Span fromLayer="L0" toLayer="L2"/></Layer>
    <Stackup name="stack"><StackupGroup name="group">
      <StackupLayer layerOrGroupRef="L2" sequence="2"/>
      <StackupLayer layerOrGroupRef="L0" sequence="0"/>
      <StackupLayer layerOrGroupRef="L1" sequence="1"/>
    </StackupGroup></Stackup>
    <Step name="board" type="BOARD">
      <PadStackDef name="P"/>
      <LayerFeature layerRef="L0"><Set><Pad padstackDefRef="P"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pad></Set></LayerFeature>
      <LayerFeature layerRef="L1"><Set><Pad padstackDefRef="P"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pad></Set>{clear}</LayerFeature>
      <LayerFeature layerRef="L2"><Set><Pad padstackDefRef="P"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pad></Set></LayerFeature>
      <LayerFeature layerRef="ROUT"><Set geometry="P">
        <SlotCavity name="slot" platingStatus="PLATED" plusTol="0" minusTol="0"><Location x="0" y="0"/><Oval width="2" height="0.6"/></SlotCavity>
      </Set></LayerFeature>
    </Step>
  </CadData></Ecad>
</IPC-2581>"#
        )
    }

    #[test]
    fn hole_land_links_follow_physical_order_under_declaration_permutations() {
        for order in [["L0", "L1", "L2"], ["L2", "L0", "L1"], ["L1", "L2", "L0"]] {
            let xml = spanned_slot_fixture(order, true);
            let imported = import(&xml);
            let holes = board_holes(&imported, Resolution::default()).unwrap();
            assert_eq!(holes.len(), 1);
            assert!(board_image(&imported, "L1").is_empty());
            let linked_layers = holes[0]
                .lands
                .iter()
                .map(|link| {
                    assert!(link.land.resolved().is_some());
                    imported.resolve(imported.layer_definitions[link.layer.0 as usize].name)
                })
                .collect::<BTreeSet<_>>();
            assert_eq!(
                linked_layers,
                BTreeSet::from(["L0", "L1", "L2"]),
                "declarations {order:?}"
            );
        }
    }

    #[test]
    fn slot_cutouts_follow_physical_order_under_declaration_permutations() {
        let mut reference = None;
        for order in [["L0", "L1", "L2"], ["L2", "L0", "L1"], ["L1", "L2", "L0"]] {
            let xml = spanned_slot_fixture(order, false);
            let imported = import(&xml);
            let holes = board_holes(&imported, Resolution::default()).unwrap();
            for name in ["L0", "L1", "L2"] {
                let image = board_image(&imported, name);
                assert!(!image.is_empty());
                assert!(
                    is_cut_out(&image, &holes[0].image),
                    "{name}, declarations {order:?}"
                );
                let expected = reference.get_or_insert_with(|| image.clone());
                assert!(image.difference(expected).unwrap().is_empty());
                assert!(expected.difference(&image).unwrap().is_empty());
            }
        }
    }

    #[test]
    fn tied_stackup_sequences_keep_source_order() {
        // KiCad 9 numbers every ply of a multi-ply dielectric the same.
        let xml = spanned_slot_fixture(["L0", "L1", "L2"], false)
            .replace("sequence=\"1\"", "sequence=\"0\"");
        let imported = import(&xml);
        let holes = board_holes(&imported, Resolution::default()).unwrap();
        assert_eq!(holes.len(), 1);
        assert_eq!(holes[0].lands.len(), 3);
    }

    #[test]
    fn invalid_or_ambiguous_physical_stacks_do_not_fall_back_to_declarations() {
        let xml = spanned_slot_fixture(["L0", "L1", "L2"], false);
        for (from, to, message) in [
            ("sequence=\"1\"", "", "mixes numbered and unnumbered"),
            (
                "layerOrGroupRef=\"L1\"",
                "layerOrGroupRef=\"L0\"",
                "repeats a layer reference",
            ),
            (
                "<StackupLayer layerOrGroupRef=\"L1\" sequence=\"1\"/>",
                "",
                "omits declared copper",
            ),
            (
                "</Stackup>",
                "</Stackup><Stackup name=\"extra\"/>",
                "exactly one stackup",
            ),
        ] {
            // Import reports the unusable order and keeps going; the
            // association query, which cannot answer without it, rejects it.
            let invalid = Ipc2581::parse(&xml.replace(from, to)).unwrap();
            let imported = import_design(&invalid, Resolution::default()).unwrap();
            assert!(
                imported
                    .geometry
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.message.contains(message)),
                "{:?}",
                imported.geometry.diagnostics
            );
            let error = board_holes(&imported, Resolution::default()).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[test]
    fn slot_extraction_degrades_under_a_malformed_stackup() {
        let xml = spanned_slot_fixture(["L0", "L1", "L2"], false)
            .replace(" sequence=\"1\"", "")
            .replace(
                "<Stackup name=",
                "<Layer name=\"DRILL\" layerFunction=\"DRILL\" side=\"ALL\"/><Stackup name=",
            );
        for z_axis in [false, true] {
            let xml = if z_axis {
                xml.replace("</SlotCavity>", "<MaterialCut depth=\"0.1\"/></SlotCavity>")
            } else {
                xml.clone()
            };
            let ipc = Ipc2581::parse(&xml).unwrap();
            let cad = &ipc.ecad().unwrap().cad_data;
            // Without a physical order the slot reaches only the layers its
            // span names: L0 and L2, never the L1 between them.
            for (name, through_slots) in [("ROUT", 1), ("DRILL", 0), ("L0", 1), ("L1", 0)] {
                let layer = cad
                    .layers
                    .iter()
                    .find(|layer| ipc.resolve(layer.name) == name)
                    .unwrap();
                let document = crate::import::ipc2581::extract_step_layer_local(
                    &ipc,
                    &cad.steps[0],
                    &cad.layers,
                    layer,
                    name,
                    Resolution::default(),
                )
                .expect("an invalid stackup never fails extraction");
                let copper = name.starts_with('L');
                assert_eq!(
                    document
                        .features
                        .iter()
                        .filter(|feature| feature.kind == FeatureKind::Slot)
                        .count(),
                    if z_axis && copper { 0 } else { through_slots },
                    "{name} z_axis={z_axis}"
                );
                // Reported once per import, and only when a through slot
                // on a spanned layer needs the order at all.
                assert_eq!(
                    document
                        .diagnostics
                        .iter()
                        .filter(|diagnostic| diagnostic.message.contains("stackup is invalid"))
                        .count(),
                    usize::from(!z_axis),
                    "{name} z_axis={z_axis}"
                );
            }
        }
    }

    #[test]
    fn slot_spans_preserve_unnumbered_and_absent_stackup_order() {
        let xml = spanned_slot_fixture(["L0", "L1", "L2"], false);
        let start = xml.find("<Stackup name=").unwrap();
        let end = xml.find("</Stackup>").unwrap() + "</Stackup>".len();
        for stackup in [
            "",
            r#"<Stackup name="stack"><StackupGroup name="group">
              <StackupLayer layerOrGroupRef="L0"/>
              <StackupLayer layerOrGroupRef="L1"/>
              <StackupLayer layerOrGroupRef="L2"/>
            </StackupGroup></Stackup>"#,
        ] {
            let mut xml = xml.clone();
            xml.replace_range(start..end, stackup);
            let imported = import(&xml);
            let holes = board_holes(&imported, Resolution::default()).unwrap();
            assert_eq!(holes[0].lands.len(), 3);
            let image = board_image(&imported, "L1");
            assert!(!image.is_empty());
            assert!(is_cut_out(&image, &holes[0].image));
        }
    }

    #[test]
    fn derives_exact_physical_terminations_separately_from_paste() {
        Ipc2581::validate(physical_fixture()).expect("fixture conforms to IPC-2581C");
        let imported = import(physical_fixture());
        let physical = imported
            .physical_view(ArtworkScope::Board, Resolution::default())
            .unwrap();

        assert_eq!(physical.lands.len(), 7);
        let u1_pin = imported
            .components
            .iter()
            .find(|component| {
                component
                    .source
                    .ref_des
                    .is_some_and(|reference| imported.resolve(reference) == "U1")
            })
            .unwrap();
        let u1 = u1_pin.source.ref_des.unwrap();
        let shared_pin_lands = physical
            .lands
            .iter()
            .filter(|land| {
                land.component_refs.contains(&u1)
                    && land.pin.is_some_and(|pin| imported.resolve(pin) == "1")
            })
            .collect::<Vec<_>>();
        assert_eq!(shared_pin_lands.len(), 3);
        assert_eq!(
            shared_pin_lands
                .iter()
                .map(|land| land.id)
                .collect::<BTreeSet<_>>()
                .len(),
            3,
            "physical lands remain distinct even when they share one logical pin"
        );

        assert_eq!(physical.terminations.len(), 5);
        assert_eq!(
            physical
                .terminations
                .iter()
                .filter(|termination| {
                    imported
                        .component_definition(termination.component.component)
                        .is_some_and(|component| component.source.ref_des == Some(u1))
                })
                .count(),
            3,
            "separate lands with one logical pin remain separate terminations"
        );
        assert!(
            physical
                .terminations
                .iter()
                .all(|termination| imported.resolve(termination.pin) != "PAD0")
        );
        assert_eq!(
            physical
                .terminations
                .iter()
                .filter(|termination| termination.pin_type == PackagePinType::Surface)
                .count(),
            4
        );
        let through = physical
            .terminations
            .iter()
            .find(|termination| termination.pin_type == PackagePinType::Through)
            .unwrap();
        assert_eq!(through.lands.len(), 2);
        assert_eq!(
            through.mount_type,
            Some(PackagePinMountType::ThroughHolePin)
        );

        assert_eq!(physical.paste_islands.len(), 9);
        // Pads by their location; graphic features by the area they cover.
        let association = |at: Point| {
            let island = physical
                .paste_islands
                .iter()
                .find(|island| island.at == at)
                .or_else(|| {
                    physical
                        .paste_islands
                        .iter()
                        .find(|island| island.image.bbox().contains_point(at))
                })
                .unwrap();
            (island.termination.clone(), island.termination_basis)
        };
        let u1_pin_at = |at: Point| {
            physical
                .terminations
                .iter()
                .find(|termination| {
                    termination.at == at && termination.population == PopulationState::DoNotPopulate
                })
                .unwrap()
                .id
        };
        let linked_surface = physical
            .paste_islands
            .iter()
            .find(|island| island.at == Point::new(5.0, 5.0))
            .unwrap();
        assert_eq!(linked_surface.population, PopulationState::DoNotPopulate);
        assert_eq!(
            association(Point::new(5.0, 5.0)),
            (
                Association::Resolved(u1_pin_at(Point::new(5.0, 5.0))),
                Some(AssociationBasis::SourceIdentity)
            )
        );
        assert_eq!(
            association(Point::new(40.0, 5.0)),
            (
                Association::Resolved(through.id),
                Some(AssociationBasis::SourceIdentity)
            )
        );
        // An offset location breaks identity, but the paste still sits on
        // the pin's land.
        assert_eq!(
            association(Point::new(5.1, 5.0)),
            (
                Association::Resolved(u1_pin_at(Point::new(5.0, 5.0))),
                Some(AssociationBasis::ExactGeometry)
            )
        );
        // Wide paste over two separate terminations of one logical pin.
        assert_eq!(
            association(Point::new(15.0, 5.0)),
            (
                Association::Ambiguous(vec![
                    u1_pin_at(Point::new(14.0, 5.0)),
                    u1_pin_at(Point::new(16.0, 5.0)),
                ]),
                Some(AssociationBasis::ExactGeometry)
            )
        );
        // Paste named for U1 over U2's land contradicts its own component.
        let u2_pin = physical
            .terminations
            .iter()
            .find(|termination| termination.at == Point::new(25.0, 5.0))
            .unwrap()
            .id;
        assert_eq!(
            association(Point::new(25.0, 5.0)),
            (
                Association::Conflicting(vec![u2_pin]),
                Some(AssociationBasis::ExactGeometry)
            )
        );
        // Only a non-electrical land, or no land at all, lies under these.
        assert_eq!(
            association(Point::new(8.0, 5.0)),
            (Association::Unresolved, None)
        );
        assert_eq!(
            association(Point::new(35.0, 5.0)),
            (Association::Unresolved, None)
        );

        assert_eq!(physical.mask_openings.len(), 1);
        assert!(matches!(
            physical.mask_openings[0].lands,
            Association::Resolved(_)
        ));
        assert_eq!(physical.holes.len(), 1);
        assert_eq!(physical.holes[0].lands.len(), 2);
        assert!(
            physical.holes[0]
                .lands
                .iter()
                .any(|association| matches!(association.land, Association::Resolved(_)))
        );
    }

    #[test]
    fn termination_net_comes_from_its_lands_and_keeps_disagreement() {
        // J1 pin 1 is one termination with a TOP and a BOTTOM land.
        let top = r#"<Set net="N3"><Pad padstackDefRef="tht-padstack"><Location x="40" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="J1" pin="1"/></Pad></Set>
        </LayerFeature>"#;
        let bottom =
            r#"<LayerFeature layerRef="BOTTOM"><Set net="N3"><Pad padstackDefRef="tht-padstack">"#;
        let j1_net = |top_net: &str, bottom_net: &str| {
            let xml = physical_fixture()
                .replace(top, &top.replace(r#" net="N3""#, top_net))
                .replace(bottom, &bottom.replace(r#" net="N3""#, bottom_net));
            let imported = import(&xml);
            let physical = imported
                .physical_view(ArtworkScope::Board, Resolution::default())
                .unwrap();
            let j1 = physical
                .terminations
                .iter()
                .find(|termination| termination.pin_type == PackagePinType::Through)
                .unwrap();
            assert_eq!(j1.lands.len(), 2);
            let name = |net: &Symbol| imported.resolve(*net).to_owned();
            match &j1.net {
                Association::Resolved(net) => Association::Resolved(name(net)),
                Association::Unresolved => Association::Unresolved,
                Association::Ambiguous(nets) => {
                    Association::Ambiguous(nets.iter().map(name).collect())
                }
                Association::Conflicting(nets) => {
                    Association::Conflicting(nets.iter().map(name).collect())
                }
            }
        };
        let resolved = |net: &str| Association::Resolved(net.to_owned());

        assert_eq!(j1_net(r#" net="N3""#, r#" net="N3""#), resolved("N3"));
        assert_eq!(
            j1_net(r#" net="N3""#, r#" net="N4""#),
            Association::Conflicting(vec!["N3".to_owned(), "N4".to_owned()])
        );
        assert_eq!(j1_net("", r#" net="N3""#), resolved("N3"));
        assert_eq!(j1_net("", ""), Association::Unresolved);
    }

    #[test]
    fn paste_links_by_identity_then_by_the_one_termination_it_overlaps() {
        let xml = paste_link_fixture();
        Ipc2581::validate(xml).expect("fixture conforms to IPC-2581C");
        let imported = import(xml);
        let physical = imported
            .physical_view(ArtworkScope::Board, Resolution::default())
            .unwrap();
        let termination = |designator: &str, pin: &str| {
            physical
                .terminations
                .iter()
                .find(|termination| {
                    imported.resolve(termination.pin) == pin
                        && imported
                            .component_definition(termination.component.component)
                            .and_then(|component| component.source.ref_des)
                            .is_some_and(|reference| imported.resolve(reference) == designator)
                })
                .unwrap()
                .id
        };
        let association = |at: Point| {
            let island = physical
                .paste_islands
                .iter()
                .find(|island| island.image.bbox().contains_point(at))
                .unwrap();
            (island.termination.clone(), island.termination_basis)
        };
        assert_eq!(physical.paste_islands.len(), 4);

        // KiCad names an exposed pad's paste windows PAD0, PAD1, and so on,
        // which no package pin matches. The window lies inside pin 9's land.
        assert_eq!(
            association(Point::new(0.5, 0.5)),
            (
                Association::Resolved(termination("U1", "9")),
                Some(AssociationBasis::ExactGeometry)
            )
        );
        // Paste naming both J1 and J2 contradicts U1's land.
        assert_eq!(
            association(Point::new(-0.5, -0.5)),
            (
                Association::Conflicting(vec![termination("U1", "9")]),
                Some(AssociationBasis::ExactGeometry)
            )
        );
        // A1 and B12 share one stacked land; identity picks A1.
        assert_ne!(termination("J1", "A1"), termination("J1", "B12"));
        assert_eq!(
            association(Point::new(10.0, 0.0)),
            (
                Association::Resolved(termination("J1", "A1")),
                Some(AssociationBasis::SourceIdentity)
            )
        );
        // Paste larger than its pin also covers a mechanical land, which is
        // no termination.
        assert_eq!(
            association(Point::new(20.3, 0.0)),
            (
                Association::Resolved(termination("J2", "1")),
                Some(AssociationBasis::ExactGeometry)
            )
        );
    }

    #[test]
    fn paste_regions_union_islands_and_link_one_pad_each() {
        let xml = paste_region_fixture();
        Ipc2581::validate(xml).expect("fixture conforms to IPC-2581C");
        let imported = import(xml);
        let view = imported
            .assembly_view(ArtworkScope::Board, Resolution::default())
            .unwrap();
        let pad = |designator: &str, pin: &str| {
            view.terminations
                .iter()
                .find(|termination| {
                    imported.resolve(termination.pin) == pin
                        && imported
                            .component_definition(termination.component.component)
                            .and_then(|component| component.source.ref_des)
                            .is_some_and(|reference| imported.resolve(reference) == designator)
                })
                .unwrap()
                .pad
        };
        let region = |x: f64, y: f64| {
            let at = Point::new(x, y);
            let mut regions = view
                .paste_regions
                .iter()
                .filter(|region| region.image.bbox().contains_point(at));
            let region = regions.next().unwrap();
            assert!(regions.next().is_none());
            region
        };
        let populated = Association::Resolved(PopulationState::Populate);
        assert_eq!(view.paste_islands.len(), 13);
        assert_eq!(view.paste_regions.len(), 6);
        // Every island belongs to exactly one region.
        let mut islands = view
            .paste_regions
            .iter()
            .flat_map(|region| region.islands.iter().copied())
            .collect::<Vec<_>>();
        islands.sort();
        let mut expected = view
            .paste_islands
            .iter()
            .map(|island| island.id)
            .collect::<Vec<_>>();
        expected.sort();
        assert_eq!(islands, expected);

        // A 3 by 3 parent aperture drawn over its own four windows is one
        // region, the rectangle. The windows link by geometry.
        let exposed = region(0.0, 0.0);
        assert_eq!(exposed.islands.len(), 5);
        assert!((exposed.image.area() - 9.0).abs() < 1e-6);
        assert_eq!(exposed.pad, Association::Resolved(pad("U1", "9")));
        assert_eq!(exposed.pad_basis, Some(AssociationBasis::ExactGeometry));
        assert_eq!(exposed.population, populated);

        // A1 and B12 share one exactly stacked land, so each pin's paste
        // prints the same pad. So does a duplicated paste feature.
        assert_eq!(pad("J1", "A1"), pad("J1", "B12"));
        for x in [10.0, 20.0] {
            let stacked = region(x, 0.0);
            assert_eq!(stacked.islands.len(), 2);
            assert!((stacked.image.area() - 0.09).abs() < 1e-6);
            assert_eq!(stacked.pad_basis, Some(AssociationBasis::SourceIdentity));
            assert_eq!(stacked.population, populated);
        }
        assert_eq!(
            region(10.0, 0.0).pad,
            Association::Resolved(pad("J1", "A1"))
        );
        assert_eq!(region(20.0, 0.0).pad, Association::Resolved(pad("J2", "1")));

        // A clear inside the paste stays cut out of its region.
        let cleared = region(40.0, 0.0);
        let hole = std::f64::consts::PI * 0.25 * 0.25;
        // Arcs flatten to chords, which leave the hole slightly smaller.
        assert!((cleared.image.area() - (4.0 - hole)).abs() < 0.01);
        assert_eq!(cleared.pad, Association::Resolved(pad("U3", "1")));

        // One pin drawn as two lands is one pad, so paste over both resolves.
        assert_ne!(pad("Q1", "1"), pad("Q1", "2"));
        let lands = region(30.25, 0.0);
        let island = view
            .paste_islands
            .iter()
            .find(|island| island.id == lands.islands[0])
            .unwrap();
        assert!(matches!(&island.termination, Association::Ambiguous(ids) if ids.len() == 2));
        assert_eq!(lands.pad, Association::Resolved(pad("Q1", "1")));
        assert_eq!(lands.pad_basis, Some(AssociationBasis::ExactGeometry));

        // Paste of two different pads that touches is one region naming
        // both, and parts that disagree on population conflict.
        let touching = region(30.0, 2.0);
        assert_eq!(touching.islands.len(), 2);
        assert!((touching.image.area() - 0.5).abs() < 1e-6);
        assert_eq!(
            touching.pad,
            Association::Ambiguous(vec![pad("Q1", "2"), pad("Q2", "1")])
        );
        assert_eq!(touching.pad_basis, Some(AssociationBasis::SourceIdentity));
        assert_eq!(
            touching.population,
            Association::Conflicting(vec![
                PopulationState::Populate,
                PopulationState::DoNotPopulate
            ])
        );
    }

    fn make_artwork_invalid(imported: &mut ImportedDesign, layer: &str) {
        let layer = imported.layer_id(layer).unwrap();
        let source_layer = imported
            .step_layers
            .iter()
            .find(|step_layer| step_layer.layer == layer)
            .unwrap()
            .document_layer as usize;
        let feature = imported.geometry.layers[source_layer].features.start as usize;
        let start = imported.geometry.arena.paths.len() as u32;
        imported.geometry.push_path(
            Paint::Fill {
                rule: crate::geom::FillRule::NonZero,
            },
            [ContourBuf::new(vec![
                PathCmd::move_to(Point::new(0.0, 0.0)),
                PathCmd::line_to(Point::new(1.0, 0.0)),
                PathCmd::line_to(Point::new(1.0, 1.0)),
                PathCmd::close(),
            ])],
        );
        imported.geometry.push_path(
            Paint::Stroke(StrokeStyle::new(0.1, LineCap::Round)),
            [ContourBuf::new(vec![
                PathCmd::move_to(Point::new(0.0, 0.0)),
                PathCmd::line_to(Point::new(1.0, 1.0)),
            ])],
        );
        imported.geometry.features[feature].paths = Span::new(start, 2);
    }

    #[test]
    fn physical_preparation_can_refine_retained_source_geometry() {
        let imported = import(physical_fixture());
        let coarse = imported
            .physical_view(ArtworkScope::Board, Resolution::default())
            .unwrap();
        let accuracy = crate::geom::GeometryAccuracy::new(0.0001).unwrap();
        let fine_resolution = Resolution::default().with_accuracy(accuracy);
        let fine = imported
            .physical_view(ArtworkScope::Board, fine_resolution)
            .unwrap();
        assert_eq!(fine.lands.len(), coarse.lands.len());
        assert_eq!(fine.paste_islands.len(), coarse.paste_islands.len());
        for (coarse, fine) in coarse.lands.iter().zip(&fine.lands) {
            assert!(fine.image.uncertainty_mm < coarse.image.uncertainty_mm);
            accuracy.check(fine.image.uncertainty_mm).unwrap();
        }
        for region in fine
            .paste_islands
            .iter()
            .map(|p| &p.image)
            .chain(fine.mask_openings.iter().map(|p| &p.image))
            .chain(fine.holes.iter().map(|p| &p.image))
        {
            accuracy.check(region.uncertainty_mm).unwrap();
        }
        let layer = imported.layer_id("TOP").unwrap();
        let image = imported
            .composed_layer_image(layer, ArtworkScope::Board, fine_resolution)
            .unwrap();
        accuracy.check(image.uncertainty_mm).unwrap();
    }

    #[test]
    fn headless_preparation_rejects_already_coarse_feature_commands() {
        let mut imported = import(physical_fixture());
        let layer = imported.layer_id("TOP").unwrap();
        let occurrence = imported
            .feature_occurrences(layer, ArtworkScope::Board)
            .unwrap()[0];
        let coarse = imported
            .feature_region(occurrence, Resolution::default())
            .unwrap();
        let start = imported.geometry.arena.paths.len() as u32;
        imported.geometry.arena.push_path(
            crate::geom::Paint::Fill {
                rule: crate::geom::FillRule::NonZero,
            },
            coarse.to_contours(),
        );
        imported.geometry.features[occurrence.id.feature.0 as usize].paths = Span::single(start);
        let fine = Resolution::default()
            .with_accuracy(crate::geom::GeometryAccuracy::new(0.0001).unwrap());
        assert!(imported.feature_region(occurrence, fine).is_err());
        assert!(imported.physical_view(ArtworkScope::Board, fine).is_err());
    }

    fn physical_fixture() -> &'static str {
        r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="board"/>
    <BomRef name="bom"/>
    <DictionaryLineDesc units="MILLIMETER">
      <EntryLineDesc id="line"><LineDesc lineWidth="0" lineEnd="ROUND"/></EntryLineDesc>
    </DictionaryLineDesc>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="land"><Circle diameter="1"/></EntryStandard>
      <EntryStandard id="paste"><Circle diameter="0.4"/></EntryStandard>
      <EntryStandard id="wide-paste"><Circle diameter="3"/></EntryStandard>
    </DictionaryStandard>
  </Content>
  <LogisticHeader>
    <Role id="owner" roleFunction="OWNER"/>
    <Enterprise id="owner-enterprise" code="owner" name="Owner"/>
    <Person name="Owner" enterpriseRef="owner-enterprise" roleRef="owner"/>
  </LogisticHeader>
  <HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="test" lastChange="2026-01-01T00:00:00Z">
    <FileRevision fileRevisionId="1" comment="test">
      <SoftwarePackage name="test" vendor="test" revision="1"><Certification certificationStatus="SELFTEST"/></SoftwarePackage>
    </FileRevision>
  </HistoryRecord>
  <Bom name="bom">
    <BomHeader assembly="board" revision="1"/>
    <BomItem OEMDesignNumberRef="part-u1" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="U1" packageRef="pkg" populate="false" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-u2" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="U2" packageRef="pkg" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-j1" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="J1" packageRef="pkg-tht" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
  </Bom>
  <Ecad name="design">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="BOTTOM" layerFunction="SIGNAL" side="BOTTOM" polarity="POSITIVE"/>
      <Layer name="PASTE" layerFunction="SOLDERPASTE" side="TOP" polarity="POSITIVE"/>
      <Layer name="BOTTOM_PASTE" layerFunction="SOLDERPASTE" side="BOTTOM" polarity="POSITIVE"/>
      <Layer name="MASK" layerFunction="SOLDERMASK" side="TOP" polarity="POSITIVE"/>
      <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"/>
      <Step name="board" type="BOARD">
        <PadStackDef name="padstack">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef>
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="paste"/></PadstackPadDef>
          <PadstackPadDef layerRef="MASK" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="tht-padstack">
          <PadstackHoleDef name="J1-H1" diameter="0.3" platingStatus="PLATED" plusTol="0" minusTol="0" x="0" y="0"/>
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef>
          <PadstackPadDef layerRef="BOTTOM" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></PadstackPadDef>
          <PadstackPadDef layerRef="BOTTOM_PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="paste"/></PadstackPadDef>
        </PadStackDef>
        <Datum x="0" y="0"/>
        <Package name="pkg" type="OTHER" pinOne="1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pin>
          <Pin number="PAD0" type="SURFACE" electricalType="UNDEFINED" mountType="UNDEFINED"><Location x="3" y="0"/><StandardPrimitiveRef id="land"/></Pin>
        </Package>
        <Package name="pkg-tht" type="OTHER" pinOne="1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="1" type="THRU" electricalType="ELECTRICAL" mountType="THROUGH_HOLE_PIN"><Location x="0" y="0"/><StandardPrimitiveRef id="land"/></Pin>
        </Package>
        <Component refDes="U1" packageRef="pkg" part="part-u1" layerRef="TOP" mountType="SMT">
          <Location x="5" y="5"/>
        </Component>
        <Component refDes="U2" packageRef="pkg" part="part-u2" layerRef="TOP" mountType="SMT">
          <Location x="25" y="5"/>
        </Component>
        <Component refDes="J1" packageRef="pkg-tht" part="part-j1" layerRef="TOP" mountType="THMT">
          <Location x="40" y="5"/>
        </Component>
        <LayerFeature layerRef="TOP">
          <Set net="N1"><Pad padstackDefRef="padstack"><Location x="5" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="U1" pin="1"/></Pad></Set>
          <Set net="N1"><Pad padstackDefRef="padstack"><Location x="14" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="U1" pin="1"/></Pad></Set>
          <Set net="N1"><Pad padstackDefRef="padstack"><Location x="16" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="U1" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="padstack"><Location x="8" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="U1" pin="PAD0"/></Pad></Set>
          <Set net="N2"><Pad padstackDefRef="padstack"><Location x="25" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="U2" pin="1"/></Pad></Set>
          <Set net="N3"><Pad padstackDefRef="tht-padstack"><Location x="40" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="J1" pin="1"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="BOTTOM"><Set net="N3"><Pad padstackDefRef="tht-padstack"><Location x="40" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="J1" pin="1"/></Pad></Set></LayerFeature>
        <LayerFeature layerRef="PASTE">
          <Set><Pad padstackDefRef="padstack"><Location x="5" y="5"/><StandardPrimitiveRef id="paste"/><PinRef componentRef="U1" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="padstack"><Location x="5.1" y="5"/><StandardPrimitiveRef id="paste"/><PinRef componentRef="U1" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="padstack"><Location x="8" y="5"/><StandardPrimitiveRef id="paste"/><PinRef componentRef="U1" pin="PAD0"/></Pad></Set>
          <Set componentRef="U1" geometryUsage="GRAPHIC"><Features><Location x="4.7" y="5"/><Location x="5.3" y="5"/><StandardPrimitiveRef id="paste"/></Features></Set>
          <Set componentRef="U1" geometryUsage="GRAPHIC"><Features><Location x="15" y="5"/><StandardPrimitiveRef id="wide-paste"/></Features></Set>
          <Set componentRef="U1" geometryUsage="GRAPHIC"><Features><Location x="25" y="5"/><StandardPrimitiveRef id="paste"/></Features></Set>
          <Set geometryUsage="GRAPHIC"><Features><Location x="35" y="5"/><StandardPrimitiveRef id="paste"/></Features></Set>
        </LayerFeature>
        <LayerFeature layerRef="BOTTOM_PASTE"><Set><Pad padstackDefRef="tht-padstack"><Location x="40" y="5"/><StandardPrimitiveRef id="paste"/><PinRef componentRef="J1" pin="1"/></Pad></Set></LayerFeature>
        <LayerFeature layerRef="MASK">
          <Set><Pad padstackDefRef="padstack"><Location x="5" y="5"/><StandardPrimitiveRef id="land"/><PinRef componentRef="U1" pin="1"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="DRILL">
          <Set geometry="padstack"><Hole name="H1" diameter="0.3" platingStatus="PLATED" plusTol="0" minusTol="0" x="5" y="5"/></Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#
    }
    fn paste_link_fixture() -> &'static str {
        r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="board"/>
    <BomRef name="bom"/>
    <DictionaryLineDesc units="MILLIMETER">
      <EntryLineDesc id="line"><LineDesc lineWidth="0" lineEnd="ROUND"/></EntryLineDesc>
    </DictionaryLineDesc>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="exposed"><RectCenter width="3" height="3"/></EntryStandard>
      <EntryStandard id="window"><RectCenter width="1" height="1"/></EntryStandard>
      <EntryStandard id="contact"><RectCenter width="0.3" height="0.3"/></EntryStandard>
      <EntryStandard id="wide-paste"><Circle diameter="1.2"/></EntryStandard>
    </DictionaryStandard>
  </Content>
  <LogisticHeader>
    <Role id="owner" roleFunction="OWNER"/>
    <Enterprise id="owner-enterprise" code="owner" name="Owner"/>
    <Person name="Owner" enterpriseRef="owner-enterprise" roleRef="owner"/>
  </LogisticHeader>
  <HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="test" lastChange="2026-01-01T00:00:00Z">
    <FileRevision fileRevisionId="1" comment="test">
      <SoftwarePackage name="test" vendor="test" revision="1"><Certification certificationStatus="SELFTEST"/></SoftwarePackage>
    </FileRevision>
  </HistoryRecord>
  <Bom name="bom">
    <BomHeader assembly="board" revision="1"/>
    <BomItem OEMDesignNumberRef="part-u1" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="U1" packageRef="qfn" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-j1" quantity="1" pinCount="2" category="ELECTRICAL">
      <RefDes name="J1" packageRef="usb-c" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-j2" quantity="1" pinCount="2" category="ELECTRICAL">
      <RefDes name="J2" packageRef="header" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
  </Bom>
  <Ecad name="design">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="PASTE" layerFunction="SOLDERPASTE" side="TOP" polarity="POSITIVE"/>
      <Step name="board" type="BOARD">
        <PadStackDef name="exposed">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="window">
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="window"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="contact">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></PadstackPadDef>
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="wide-paste">
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="wide-paste"/></PadstackPadDef>
        </PadStackDef>
        <Datum x="0" y="0"/>
        <Package name="qfn" type="OTHER" pinOne="9" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="9" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/></Pin>
        </Package>
        <Package name="usb-c" type="OTHER" pinOne="A1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="A1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
          <Pin number="B12" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
        </Package>
        <Package name="header" type="OTHER" pinOne="1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
          <Pin number="MP" type="SURFACE" electricalType="MECHANICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0.6" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
        </Package>
        <Component refDes="U1" packageRef="qfn" part="part-u1" layerRef="TOP" mountType="SMT">
          <Location x="0" y="0"/>
        </Component>
        <Component refDes="J1" packageRef="usb-c" part="part-j1" layerRef="TOP" mountType="SMT">
          <Location x="10" y="0"/>
        </Component>
        <Component refDes="J2" packageRef="header" part="part-j2" layerRef="TOP" mountType="SMT">
          <Location x="20" y="0"/>
        </Component>
        <LayerFeature layerRef="TOP">
          <Set net="GND"><Pad padstackDefRef="exposed"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/><PinRef componentRef="U1" pin="9"/></Pad></Set>
          <Set net="GND"><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="A1"/></Pad></Set>
          <Set net="GND"><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="B12"/></Pad></Set>
          <Set net="N1"><Pad padstackDefRef="contact"><Location x="20" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J2" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="contact"><Location x="20.6" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J2" pin="MP"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="PASTE">
          <Set><Pad padstackDefRef="window"><Location x="0.5" y="0.5"/><StandardPrimitiveRef id="window"/><PinRef componentRef="U1" pin="PAD0"/></Pad></Set>
          <Set componentRef="J1"><Pad padstackDefRef="window"><Location x="-0.5" y="-0.5"/><StandardPrimitiveRef id="window"/><PinRef componentRef="J2" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="A1"/></Pad></Set>
          <Set><Pad padstackDefRef="wide-paste"><Location x="20.3" y="0"/><StandardPrimitiveRef id="wide-paste"/><PinRef componentRef="J2" pin="PAD3"/></Pad></Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#
    }
    fn paste_region_fixture() -> &'static str {
        r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="ASSEMBLY"/>
    <StepRef name="board"/>
    <BomRef name="bom"/>
    <DictionaryLineDesc units="MILLIMETER">
      <EntryLineDesc id="line"><LineDesc lineWidth="0" lineEnd="ROUND"/></EntryLineDesc>
    </DictionaryLineDesc>
    <DictionaryStandard units="MILLIMETER">
      <EntryStandard id="exposed"><RectCenter width="3" height="3"/></EntryStandard>
      <EntryStandard id="window"><RectCenter width="1" height="1"/></EntryStandard>
      <EntryStandard id="contact"><RectCenter width="0.3" height="0.3"/></EntryStandard>
      <EntryStandard id="half"><RectCenter width="0.5" height="0.5"/></EntryStandard>
      <EntryStandard id="big"><RectCenter width="2" height="2"/></EntryStandard>
      <EntryStandard id="clear"><Circle diameter="0.5"/></EntryStandard>
      <EntryStandard id="wide-paste"><Circle diameter="1.2"/></EntryStandard>
    </DictionaryStandard>
  </Content>
  <LogisticHeader>
    <Role id="owner" roleFunction="OWNER"/>
    <Enterprise id="owner-enterprise" code="owner" name="Owner"/>
    <Person name="Owner" enterpriseRef="owner-enterprise" roleRef="owner"/>
  </LogisticHeader>
  <HistoryRecord number="1" origination="2026-01-01T00:00:00Z" software="test" lastChange="2026-01-01T00:00:00Z">
    <FileRevision fileRevisionId="1" comment="test">
      <SoftwarePackage name="test" vendor="test" revision="1"><Certification certificationStatus="SELFTEST"/></SoftwarePackage>
    </FileRevision>
  </HistoryRecord>
  <Bom name="bom">
    <BomHeader assembly="board" revision="1"/>
    <BomItem OEMDesignNumberRef="part-u1" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="U1" packageRef="qfn" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-j1" quantity="1" pinCount="2" category="ELECTRICAL">
      <RefDes name="J1" packageRef="usb-c" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-j2" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="J2" packageRef="single" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-q1" quantity="1" pinCount="2" category="ELECTRICAL">
      <RefDes name="Q1" packageRef="fet" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-q2" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="Q2" packageRef="single" populate="false" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
    <BomItem OEMDesignNumberRef="part-u3" quantity="1" pinCount="1" category="ELECTRICAL">
      <RefDes name="U3" packageRef="block" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL"/>
    </BomItem>
  </Bom>
  <Ecad name="design">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="PASTE" layerFunction="SOLDERPASTE" side="TOP" polarity="POSITIVE"/>
      <Step name="board" type="BOARD">
        <PadStackDef name="exposed">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/></PadstackPadDef>
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="window">
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="window"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="contact">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></PadstackPadDef>
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="half">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="half"/></PadstackPadDef>
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="half"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="big">
          <PadstackPadDef layerRef="TOP" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="big"/></PadstackPadDef>
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="big"/></PadstackPadDef>
        </PadStackDef>
        <PadStackDef name="wide-paste">
          <PadstackPadDef layerRef="PASTE" padUse="REGULAR"><Location x="0" y="0"/><StandardPrimitiveRef id="wide-paste"/></PadstackPadDef>
        </PadStackDef>
        <Datum x="0" y="0"/>
        <Package name="qfn" type="OTHER" pinOne="9" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="9" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/></Pin>
        </Package>
        <Package name="usb-c" type="OTHER" pinOne="A1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="A1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
          <Pin number="B12" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
        </Package>
        <Package name="single" type="OTHER" pinOne="1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
        </Package>
        <Package name="fet" type="OTHER" pinOne="1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="contact"/></Pin>
          <Pin number="2" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="2"/><StandardPrimitiveRef id="half"/></Pin>
        </Package>
        <Package name="block" type="OTHER" pinOne="1" pinOneOrientation="OTHER">
          <Outline><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="0" y="0"/></Polygon><LineDescRef id="line"/></Outline>
          <Pin number="1" type="SURFACE" electricalType="ELECTRICAL" mountType="SURFACE_MOUNT_PAD"><Location x="0" y="0"/><StandardPrimitiveRef id="big"/></Pin>
        </Package>
        <Component refDes="U1" packageRef="qfn" part="part-u1" layerRef="TOP" mountType="SMT"><Location x="0" y="0"/></Component>
        <Component refDes="J1" packageRef="usb-c" part="part-j1" layerRef="TOP" mountType="SMT"><Location x="10" y="0"/></Component>
        <Component refDes="J2" packageRef="single" part="part-j2" layerRef="TOP" mountType="SMT"><Location x="20" y="0"/></Component>
        <Component refDes="Q1" packageRef="fet" part="part-q1" layerRef="TOP" mountType="SMT"><Location x="30" y="0"/></Component>
        <Component refDes="Q2" packageRef="single" part="part-q2" layerRef="TOP" mountType="SMT"><Location x="30.5" y="2"/></Component>
        <Component refDes="U3" packageRef="block" part="part-u3" layerRef="TOP" mountType="SMT"><Location x="40" y="0"/></Component>
        <LayerFeature layerRef="TOP">
          <Set net="GND"><Pad padstackDefRef="exposed"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/><PinRef componentRef="U1" pin="9"/></Pad></Set>
          <Set net="GND"><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="A1"/></Pad></Set>
          <Set net="GND"><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="B12"/></Pad></Set>
          <Set net="N1"><Pad padstackDefRef="contact"><Location x="20" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J2" pin="1"/></Pad></Set>
          <Set net="N2"><Pad padstackDefRef="contact"><Location x="30" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="Q1" pin="1"/></Pad></Set>
          <Set net="N2"><Pad padstackDefRef="contact"><Location x="30.5" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="Q1" pin="1"/></Pad></Set>
          <Set net="N3"><Pad padstackDefRef="half"><Location x="30" y="2"/><StandardPrimitiveRef id="half"/><PinRef componentRef="Q1" pin="2"/></Pad></Set>
          <Set net="N4"><Pad padstackDefRef="half"><Location x="30.5" y="2"/><StandardPrimitiveRef id="half"/><PinRef componentRef="Q2" pin="1"/></Pad></Set>
          <Set net="N5"><Pad padstackDefRef="big"><Location x="40" y="0"/><StandardPrimitiveRef id="big"/><PinRef componentRef="U3" pin="1"/></Pad></Set>
        </LayerFeature>
        <LayerFeature layerRef="PASTE">
          <Set><Pad padstackDefRef="exposed"><Location x="0" y="0"/><StandardPrimitiveRef id="exposed"/><PinRef componentRef="U1" pin="9"/></Pad></Set>
          <Set><Pad padstackDefRef="window"><Location x="-0.6" y="-0.6"/><StandardPrimitiveRef id="window"/><PinRef componentRef="U1" pin="PAD0"/></Pad></Set>
          <Set><Pad padstackDefRef="window"><Location x="0.6" y="-0.6"/><StandardPrimitiveRef id="window"/><PinRef componentRef="U1" pin="PAD1"/></Pad></Set>
          <Set><Pad padstackDefRef="window"><Location x="-0.6" y="0.6"/><StandardPrimitiveRef id="window"/><PinRef componentRef="U1" pin="PAD2"/></Pad></Set>
          <Set><Pad padstackDefRef="window"><Location x="0.6" y="0.6"/><StandardPrimitiveRef id="window"/><PinRef componentRef="U1" pin="PAD3"/></Pad></Set>
          <Set><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="A1"/></Pad></Set>
          <Set><Pad padstackDefRef="contact"><Location x="10" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J1" pin="B12"/></Pad></Set>
          <Set><Pad padstackDefRef="contact"><Location x="20" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J2" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="contact"><Location x="20" y="0"/><StandardPrimitiveRef id="contact"/><PinRef componentRef="J2" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="wide-paste"><Location x="30.25" y="0"/><StandardPrimitiveRef id="wide-paste"/><PinRef componentRef="Q1" pin="PAD0"/></Pad></Set>
          <Set><Pad padstackDefRef="half"><Location x="30" y="2"/><StandardPrimitiveRef id="half"/><PinRef componentRef="Q1" pin="2"/></Pad></Set>
          <Set><Pad padstackDefRef="half"><Location x="30.5" y="2"/><StandardPrimitiveRef id="half"/><PinRef componentRef="Q2" pin="1"/></Pad></Set>
          <Set><Pad padstackDefRef="big"><Location x="40" y="0"/><StandardPrimitiveRef id="big"/><PinRef componentRef="U3" pin="1"/></Pad></Set>
          <Set polarity="NEGATIVE"><Features><Location x="40" y="0"/><StandardPrimitiveRef id="clear"/></Features></Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#
    }
}
