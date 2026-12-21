use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use ipc2581::Symbol;
use ipc2581::types::LayerFunction;
use pcb_ir::dialects::assembly::{
    ComponentDefinitionId, ComponentOccurrenceId, LayoutOccurrenceId, Population,
};
use pcb_ir::dialects::ipc::{
    self, ArtworkScope, ArtworkTarget, Feature, FeatureBucket, FeatureDomain, FeatureKind,
    FeatureOccurrenceId, FeatureSpan, LayerId, LayoutPurpose, LayoutStepKind, PlatingKind,
    ProfileSet, SimpleShape, feature_occurrence_id, lower_layer_to_artwork_with,
    profile_occurrences_for,
};
use pcb_ir::dialects::physical::{Association, LandId, PhysicalHole};
use pcb_ir::dialects::{LayerRole, Side, artwork};
use pcb_ir::geom::dfm::{
    BBoxIndex, Distance, WidthDisk, min_width_disk, region_clearance_within, thin_gaps_reach_mm,
};
use pcb_ir::geom::region::{PaintComposer, ring_edges, ring_signed_area};
use pcb_ir::geom::{
    Affine2, BBox, ContourSet, Point, Polarity, PreparedRegion, Resolution, Span, tol,
};

use super::pdk::PartialDepth;
use super::report::{
    DrillSpan, Frame, LayerRef, LayoutContext, LayoutOccurrence, Placement, SourceLocator,
};
use super::rules::{self, Pools, Rule};
use super::{par_into_map, par_join, par_map};
use crate::accessors::copper_weight_oz;
use crate::assembly::{self, ComponentFacts};
use crate::layers;

type AnnularEnclosure = (bool, Option<Distance>);
pub(super) type Blocker = (Pools, String);
pub(super) type HoleLand = (u32, u32);
pub(super) type SpanThickness = (f64, &'static str);

macro_rules! rec {
    ($($(#[$m:meta])* $vis:vis struct $name:ident $(<$lt:lifetime>)? { $($fvis:vis $f:ident : $t:ty),* $(,)? })+) => {
        $($(#[$m])* $vis struct $name $(<$lt>)? { $($fvis $f: $t),* })+
    };
}

rec! {
    pub(super) struct Design<'a> {
        pub imported: &'a ipc::Design, pub scope: ArtworkScope, pub step: u32,
        pub placements: Vec<LayoutOccurrenceId>, pub resolution: Resolution,
        pub stackup: Option<PhysicalStackup>, pub holes: Vec<Hole>, pub slots: Vec<Slot>,
        pub slot_widths: Vec<Option<SlotWidth>>, pub copper_layers: Vec<CopperLayer>,
        pub annular_enclosures: OnceLock<Vec<OnceLock<AnnularEnclosure>>>,
        pub thin_copper: super::checks::thin_regions::ThinCopperCache,
        pub hole_lands: Vec<Vec<HoleLand>>, pub slot_lands: Vec<Vec<HoleLand>>, pub npth_lands: Vec<Vec<HoleLand>>,
        pub partial_spans: Vec<(&'static str, DrillSpan)>, pub mask_layers: Vec<MaskLayer>,
        pub scores: Vec<Score>, pub inherited_scores: Vec<(Score, Vec<u32>)>,
        pub board_outlines: Vec<BoardOutline>, pub board_arrays: Vec<BoardArray>,
        pub components: Vec<AssemblyComponent>, pub blockers: Vec<Blocker>,
    }
    pub(super) struct AssemblyComponent { pub facts: ComponentFacts, pub anchor: Point, pub terminated_placements: Vec<u32>, pub corrected_source_rotation: Option<f64> }
    #[derive(Clone, Copy)] struct Source<'a> { imported: &'a ipc::Design, scope: ArtworkScope, root: LayoutOccurrenceId, resolution: Resolution, conductor_limit_mm: f64, web_context_mm: f64, supported_spans: [bool; 2] }
    #[derive(Debug)] pub(super) struct PhysicalStackup { pub name: String, pub copper_layers: Vec<LayerRef>, pub copper_weights_oz: Vec<Option<f64>>, pub required: bool, overall_thickness_mm: Option<f64>, layers: Vec<(Symbol, String, Option<f64>, Option<u16>)> }
    #[derive(Debug, Clone)] pub(super) struct DrillMeta { pub id: FeatureOccurrenceId, pub bbox: BBox, pub layer: LayerRef, pub drill_span: DrillSpan, pub provenance: SourceLocator, pub branch: Option<u32>, pub step: Option<Symbol>, pub padstack: Option<Symbol>, pub net: Option<Symbol>, pub source_set_index: u32, pub source_feature_index: u32 }
    #[derive(Debug, Clone)] pub(super) struct Hole { pub class: HoleClass, pub center: Point, pub diameter_mm: f64, pub meta: DrillMeta }
    #[derive(Debug, Clone)] pub(super) struct Slot { pub plating: PlatingKind, pub nominal_width_mm: Option<f64>, pub outline: ContourSet, pub meta: DrillMeta }
    #[derive(Debug, Clone)] pub(super) struct SlotWidth { pub width: Distance, pub disk: WidthDisk }
    #[derive(Debug, Clone)] pub(super) struct Land { pub id: LandId, pub bbox: BBox, pub center: Point, pub image: Option<ContourSet>, pub step: Option<Symbol>, pub padstack: Symbol, pub primitive_ref: Option<Symbol>, pub net: Option<Symbol>, pub reference_designator: Option<Symbol>, pub pin: Option<Symbol>, pub source_set_index: u32, pub source_feature_index: u32, pub provenance: SourceLocator }
    #[derive(Debug)] pub(super) struct CopperLayer { pub layer: LayerRef, pub position: super::pdk::LayerPosition, pub copper_weight_oz: Option<f64>, pub image: ContourSet, pub boundary: PreparedRegion, pub scene_source: Option<ipc::Document>, pub conductors: Vec<CopperConductor>, pub conductors_near: BBoxIndex, pub net_shorts: Vec<NetShort>, pub piece_pairs: usize, pub lands: Vec<Land> }
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)] pub(super) struct ConductorId { pub step: Option<Symbol>, pub instance: Option<u32>, pub kind: ConductorKind }
    #[derive(Debug)] pub(super) struct CopperConductor { pub id: ConductorId, pub branch: Option<u32>, pub image: ContourSet, pub boundary: OnceLock<Box<PreparedRegion>> }
    #[derive(Debug, Clone)] pub(super) struct NetShort { pub nets: [ConductorId; 2], pub location: Point, pub description: String }
    #[derive(Debug)] pub(super) struct MaskLayer { pub layer: LayerRef, pub image: ContourSet, pub owners: Vec<MaskOwner> }
    #[derive(Debug)] pub(super) struct MaskOwner { pub step: Option<Symbol>, pub instance_index: Option<u32>, pub branch: Option<u32>, pub image: ContourSet }
    #[derive(Debug, Clone)] pub(super) struct Score { pub start: Point, pub end: Point, pub layer: LayerRef, pub provenance: SourceLocator }
    #[derive(Debug, Clone)] pub(super) struct BoardOutline { pub name: String, pub kind: LayoutStepKind, pub region: ContourSet, pub boundary: PreparedRegion, pub bbox: BBox }
    #[derive(Debug, Clone)] pub(super) struct BoardArray { pub name: String, pub instance_index: u32, pub region: ContourSet }
    struct Outside { bounds: Vec<(BBox, Option<u32>)>, near: BBoxIndex }
}

fn unwrap_pool<T: Default>(res: Option<Result<T>>, pools: Pools, blockers: &mut Vec<Blocker>) -> T {
    match res {
        Some(Ok(v)) => v,
        Some(Err(e)) => {
            blockers.push((pools, format!("{e:#}")));
            T::default()
        }
        None => T::default(),
    }
}

fn pool<T: Default>(
    wanted: Pools,
    pools: Pools,
    inputs: Pools,
    blockers: &mut Vec<Blocker>,
    build: impl FnOnce() -> Result<T>,
) -> T {
    let blocked = blockers.iter().any(|(p, _)| p.intersects(inputs));
    unwrap_pool(
        (wanted.intersects(pools) && !blocked).then(build),
        pools,
        blockers,
    )
}

impl Source<'_> {
    fn reach(&self, limit_mm: f64) -> f64 {
        limit_mm + 2.0 * self.resolution.accuracy.max_error_mm()
    }
    fn layer_of(
        &self,
        li: usize,
        held: &dyn Fn(LayoutOccurrenceId) -> bool,
    ) -> Result<ipc::Document> {
        self.imported
            .materialize_occurrence_layer(LayerId(li as u32), self.scope, self.root, held)
    }

    fn layer_within(
        &self,
        li: usize,
        reach_mm: f64,
        others: &[(BBox, Option<u32>)],
    ) -> Result<ipc::Document> {
        let own = self.layer_of(li, &|occ| occ == self.root)?;
        let placed: Vec<_> = self
            .imported
            .occurrence_layer_bounds(LayerId(li as u32), self.scope, self.root)?
            .into_iter()
            .filter_map(|(occ, b)| match occ {
                LayoutOccurrenceId::Instance(i) if occ != self.root => {
                    Some((occ, b, self.branch(Some(i))))
                }
                _ => None,
            })
            .collect();
        let outside = Outside::of(
            own.features
                .iter()
                .map(|f| (f.bbox, None))
                .chain(others.iter().copied())
                .chain(placed.iter().map(|&(_, b, br)| (b, br))),
        );
        let held: HashSet<_> = placed
            .into_iter()
            .filter(|&(_, b, br)| outside.reaches(b, br, reach_mm))
            .map(|(o, ..)| o)
            .collect();
        if held.is_empty() {
            Ok(own)
        } else {
            self.layer_of(li, &|occ| occ == self.root || held.contains(&occ))
        }
    }

    fn placed(&self, feature: &Feature) -> Option<u32> {
        let own = match self.root {
            LayoutOccurrenceId::Root => None,
            LayoutOccurrenceId::Instance(i) => Some(i),
        };
        feature
            .source_instance
            .filter(|_| feature.source_instance != own)
    }

    fn branch(&self, placed: Option<u32>) -> Option<u32> {
        let insts = &self.imported.geometry.layout.instances;
        std::iter::successors(placed, |&at| insts[at as usize].parent_instance)
            .take_while(|&at| LayoutOccurrenceId::Instance(at) != self.root)
            .last()
    }
}

pub(super) fn spans(a: Option<u32>, b: Option<u32>) -> bool {
    a.is_none() || a != b
}

impl<'a> Design<'a> {
    pub fn frames(
        imported: &'a ipc::Design,
        scope: ArtworkScope,
        rules: &[Rule],
        resolution: Resolution,
    ) -> Result<Vec<Self>> {
        let wanted = rules::pools(rules, !imported.stackups.is_empty());
        Self::frames_wanting(imported, scope, rules, wanted, resolution)
    }

    /// The frames with exactly the `wanted` pools extracted, for a caller
    /// that reads a pool no rule of `rules` asks for.
    pub fn frames_wanting(
        imported: &'a ipc::Design,
        scope: ArtworkScope,
        rules: &[Rule],
        wanted: Pools,
        resolution: Resolution,
    ) -> Result<Vec<Self>> {
        let occurrences = imported.layout_occurrences(scope)?;
        let mut steps = Vec::<(u32, Vec<LayoutOccurrenceId>)>::new();
        for &(step, occ) in &occurrences {
            match steps.iter_mut().find(|(s, _)| *s == step) {
                Some((_, ps)) => ps.push(occ),
                None => steps.push((step, vec![occ])),
            }
        }
        let max_len = |pred: fn(&Rule) -> bool| {
            rules
                .iter()
                .filter(|r| pred(r))
                .map(|r| r.limit.length().millimeters())
                .fold(0.0, f64::max)
        };
        let conductor_limit_mm = max_len(|r| {
            matches!(
                r.kind,
                rules::RuleKind::CopperClearance(_)
                    | rules::RuleKind::HoleToCopperClearance(_)
                    | rules::RuleKind::SlotToCopperClearance(_)
            )
        });
        let web_context_mm = rules
            .iter()
            .filter(|r| r.kind == rules::RuleKind::SoldermaskWeb)
            .map(|r| thin_gaps_reach_mm(r.limit.length().millimeters(), resolution))
            .fold(0.0, f64::max);
        let reach_mm = max_len(|r| {
            r.kind == rules::RuleKind::LineworkToCopperClearance(rules::Linework::VScore)
        });
        let supported_spans = [PartialDepth::Blind, PartialDepth::Buried].map(|d| {
            rules.iter().all(|r| !matches!(&r.limit, rules::LimitValue::Allowed(rules::Allowed::DrillSpans(s)) if !s.contains(&d)))
        });
        let needs_terms = wanted.intersects(Pools::COMPONENT_TERMINATIONS)
            && imported.components.iter().any(|c| {
                component_is_included(imported, c)
                    && c.population == Population::Populate
                    && matches!(
                        c.source.mount_type,
                        ipc2581::types::MountType::Smt | ipc2581::types::MountType::Thmt
                    )
            });
        let (terminations, mut designs) = par_join(
            || {
                needs_terms.then(|| {
                    imported
                        .physical_terminations(scope, resolution)
                        .map(|ts| ts.into_iter().map(|t| t.component).collect::<HashSet<_>>())
                        .map_err(|e| format!("{e:#}"))
                })
            },
            || {
                steps
                    .into_iter()
                    .map(|(step, ps)| {
                        let source = Source {
                            imported,
                            scope,
                            root: ps[0],
                            resolution,
                            conductor_limit_mm,
                            web_context_mm,
                            supported_spans,
                        };
                        Self::extract(source, step, ps, wanted)
                    })
                    .collect::<Vec<_>>()
            },
        );
        for d in &mut designs {
            if let Some(Err(r)) = &terminations {
                d.blockers.push((Pools::COMPONENT_TERMINATIONS, r.clone()));
            }
            if wanted.intersects(Pools::COMPONENTS) {
                let ts = terminations.as_ref().and_then(|r| r.as_ref().ok());
                d.components = collect_assembly_components(imported, d.step, &d.placements, ts);
            }
        }
        let inherited: Vec<_> = designs
            .iter()
            .map(|d| d.scores_from_above(&designs, reach_mm))
            .collect();
        for (d, scores) in designs.iter_mut().zip(inherited) {
            d.inherited_scores = scores;
        }
        let placed: Vec<Vec<_>> = designs
            .iter()
            .map(|d| {
                occurrences
                    .iter()
                    .filter(|&&(_, occ)| d.placed(occ).1 == Some(d.placements[0]))
                    .filter_map(|&(step, _)| designs.iter().position(|h| h.step == step))
                    .collect()
            })
            .collect();
        count_piece_pairs(&mut designs, &placed);
        Ok(designs)
    }

    pub fn placed(&self, occ: LayoutOccurrenceId) -> (Affine2, Option<LayoutOccurrenceId>) {
        match occ {
            LayoutOccurrenceId::Root => (Affine2::IDENTITY, None),
            LayoutOccurrenceId::Instance(i) => {
                let inst = &self.imported.geometry.layout.instances[i as usize];
                let parent = inst
                    .parent_instance
                    .map_or(LayoutOccurrenceId::Root, LayoutOccurrenceId::Instance);
                (inst.transform, Some(parent))
            }
        }
    }

    fn scores_from_above(&self, designs: &[Self], reach_mm: f64) -> Vec<(Score, Vec<u32>)> {
        let copper = self
            .copper_layers
            .iter()
            .fold(BBox::empty(), |b, l| b.union(l.image.bbox));
        if copper.is_empty() {
            return Vec::new();
        }
        let window = ContourSet::rectangle(copper.expand(reach_mm), self.resolution);
        let layout = &self.imported.geometry.layout;
        let tol = self.resolution.tolerance_mm;
        let mut inherited = Vec::<(Score, Vec<u32>)>::new();
        for (index, &placement) in self.placements.iter().enumerate() {
            let (scope_from_frame, above) = self.placed(placement);
            let Some(frame_from_scope) = scope_from_frame.inverse() else {
                continue;
            };
            for occ in std::iter::successors(above, |&a| self.placed(a).1) {
                let step = match occ {
                    LayoutOccurrenceId::Root => layout.root_step,
                    LayoutOccurrenceId::Instance(i) => {
                        Some(layout.instances[i as usize].child_step)
                    }
                };
                let xf = frame_from_scope.concat(self.placed(occ).0);
                let scores = designs
                    .iter()
                    .filter(|d| Some(d.step) == step)
                    .flat_map(|d| &d.scores);
                for score in scores {
                    let (a, b) = (
                        xf.transform_point(score.start),
                        xf.transform_point(score.end),
                    );
                    for (start, end) in window.segment_spans(a, b) {
                        let same = |k: &Score| {
                            k.layer.name == score.layer.name
                                && ((k.start.distance_to(start) <= tol
                                    && k.end.distance_to(end) <= tol)
                                    || (k.start.distance_to(end) <= tol
                                        && k.end.distance_to(start) <= tol))
                        };
                        match inherited.iter_mut().find(|(k, _)| same(k)) {
                            Some((_, ps)) if ps.last() == Some(&(index as u32)) => {}
                            Some((_, ps)) => ps.push(index as u32),
                            None => inherited.push((
                                Score {
                                    start,
                                    end,
                                    ..score.clone()
                                },
                                vec![index as u32],
                            )),
                        }
                    }
                }
            }
        }
        inherited
    }

    fn extract(
        source: Source<'a>,
        step: u32,
        placements: Vec<LayoutOccurrenceId>,
        wanted: Pools,
    ) -> Self {
        let (imported, scope, resolution) = (source.imported, source.scope, source.resolution);
        let need = |p| wanted.intersects(p);
        let mut blockers = Vec::new();
        let stackup = pool(wanted, Pools::STACKUP, Pools::NONE, &mut blockers, || {
            collect_physical_stackup(imported).map(Some)
        });
        let (holes, slots, unusable) = pool(
            wanted,
            Pools::HOLES | Pools::SLOTS,
            Pools::NONE,
            &mut blockers,
            || collect_drilled(source, stackup.as_ref()),
        );
        blockers.extend(unusable);
        let drilled: Vec<_> = holes
            .iter()
            .map(|h| (h.bbox, h.branch))
            .chain(slots.iter().map(|s| (s.bbox, s.branch)))
            .collect();
        let supported = |span: &DrillSpan| {
            span.partial_depth
                .is_none_or(|d| source.supported_spans[d as usize])
        };
        let partial_spans = holes
            .iter()
            .map(|h| ("hole", &h.meta))
            .chain(slots.iter().map(|s| ("slot", &s.meta)))
            .filter(|(_, m)| m.branch.is_none() && m.drill_span.partial_depth.is_some())
            .map(|(f, m)| (f, m.drill_span.clone()))
            .collect();
        let mut holes: Vec<_> = holes
            .into_iter()
            .filter(|h| supported(&h.drill_span))
            .collect();
        reclass_leadless_holes(imported, &mut holes);
        let slots: Vec<_> = slots
            .into_iter()
            .filter(|s| supported(&s.drill_span))
            .collect();
        let net_shorts = pool(
            wanted,
            Pools::NET_SHORTS,
            Pools::NONE,
            &mut blockers,
            || collect_net_shorts(source, step),
        );
        let lands = Pools::HOLE_LANDS | Pools::SLOT_LANDS;
        let slots_ok = !blockers.iter().any(|(p, _)| p.intersects(Pools::SLOTS));
        let land_drilled: Vec<BBox> = holes
            .iter()
            .filter(|h| h.branch.is_none() && (h.class != HoleClass::Via || h.padstack.is_none()))
            .map(|h| h.bbox)
            .chain(
                slots
                    .iter()
                    .filter(|s| s.branch.is_none() && s.padstack.is_none())
                    .map(|s| s.bbox),
            )
            .collect();
        let (
            (copper_res, physical),
            ((mask_res, scores_res), (outlines_res, arrays_res, slot_widths_res)),
        ) = par_join(
            || {
                par_join(
                    || {
                        need(Pools::COPPER).then(|| {
                            collect_copper_layers(
                                source,
                                stackup.as_ref(),
                                &drilled,
                                &land_drilled,
                                &net_shorts,
                            )
                        })
                    },
                    || {
                        need(lands).then(|| -> Result<HashMap<_, _>> {
                            Ok(imported
                                .physical_holes_of(scope, source.root, resolution)?
                                .into_iter()
                                .map(|h| (h.id.0, h))
                                .collect())
                        })
                    },
                )
            },
            || {
                par_join(
                    || {
                        (
                            need(Pools::MASKS).then(|| collect_mask_layers(source)),
                            need(Pools::SCORES).then(|| collect_scores(source)),
                        )
                    },
                    || {
                        (
                            need(Pools::BOARD_OUTLINES)
                                .then(|| collect_board_outlines(source, step)),
                            need(Pools::BOARD_ARRAYS).then(|| collect_board_arrays(source)),
                            (need(Pools::SLOT_WIDTHS) && slots_ok)
                                .then(|| collect_slot_widths(&slots)),
                        )
                    },
                )
            },
        );
        let (copper_layers, unusable) = unwrap_pool(copper_res, Pools::COPPER, &mut blockers);
        blockers.extend(unusable);
        if need(Pools::CONDUCTOR_OWNERSHIP) {
            blockers.extend(unattributed_copper(imported, &copper_layers));
        }
        let land_indices = pool(wanted, lands, Pools::COPPER, &mut blockers, || {
            if let Some(Err(e)) = &physical {
                bail!("{e:#}");
            }
            Ok(copper_layers
                .iter()
                .enumerate()
                .flat_map(|(ci, l)| {
                    l.lands
                        .iter()
                        .enumerate()
                        .map(move |(li, x)| (x.id, (ci as u32, li as u32)))
                })
                .collect::<HashMap<_, _>>())
        });
        let link = |p, inp, ids: Vec<_>, blockers: &mut Vec<Blocker>| {
            pool(wanted, p, inp, blockers, || match &physical {
                Some(Ok(ph)) => link_lands(ids, &land_indices, ph),
                _ => Ok(Vec::new()),
            })
        };
        let npth_lands = if need(Pools::HOLE_LANDS) {
            intentional_npth_lands(imported, &holes, &copper_layers)
        } else {
            vec![Vec::new(); holes.len()]
        };
        let hole_ids = holes
            .iter()
            .map(|h| h.branch.is_none().then_some(h.id))
            .collect();
        let slot_ids = slots
            .iter()
            .map(|s| s.branch.is_none().then_some(s.id))
            .collect();
        let hole_lands = link(
            Pools::HOLE_LANDS,
            Pools::COPPER | Pools::HOLES,
            hole_ids,
            &mut blockers,
        );
        let slot_lands = link(
            Pools::SLOT_LANDS,
            Pools::COPPER | Pools::SLOTS,
            slot_ids,
            &mut blockers,
        );
        Self {
            imported,
            scope,
            step,
            placements,
            resolution,
            stackup,
            holes,
            slots,
            copper_layers,
            annular_enclosures: OnceLock::new(),
            thin_copper: Default::default(),
            slot_widths: unwrap_pool(slot_widths_res, Pools::SLOT_WIDTHS, &mut blockers),
            mask_layers: unwrap_pool(mask_res, Pools::MASKS, &mut blockers),
            scores: unwrap_pool(scores_res, Pools::SCORES, &mut blockers),
            board_outlines: unwrap_pool(outlines_res, Pools::BOARD_OUTLINES, &mut blockers),
            board_arrays: unwrap_pool(arrays_res, Pools::BOARD_ARRAYS, &mut blockers),
            hole_lands,
            slot_lands,
            npth_lands,
            partial_spans,
            inherited_scores: Vec::new(),
            components: Vec::new(),
            blockers,
        }
    }

    #[cfg(test)]
    pub fn board(imported: &'a ipc::Design, rules: &[Rule], resolution: Resolution) -> Self {
        Self::frames(imported, ArtworkScope::Board, rules, resolution)
            .unwrap()
            .remove(0)
    }

    pub fn resolve(&self, symbol: Option<Symbol>) -> Option<String> {
        symbol.map(|s| self.imported.resolve(s).to_owned())
    }

    pub fn report_frame(&self, placements: &[u32]) -> Frame {
        let layout = &self.imported.geometry.layout;
        Frame {
            step: self
                .imported
                .resolve(layout.steps[self.step as usize].source_step_ref)
                .to_owned(),
            placements: placements
                .iter()
                .map(|&i| {
                    let occ = self.placements[i as usize];
                    Placement {
                        instance: match occ {
                            LayoutOccurrenceId::Root => None,
                            LayoutOccurrenceId::Instance(inst) => Some(inst),
                        },
                        transform: matrix(self.placed(occ).0),
                    }
                })
                .collect(),
        }
    }

    pub fn report_layout(&self) -> LayoutContext {
        let layout = &self.imported.geometry;
        let graph = &layout.layout;
        let board = self.scope == ArtworkScope::Board;
        let selected = if board {
            graph.steps.iter().find(|s| s.kind == LayoutStepKind::Board)
        } else {
            graph.root_step.and_then(|i| graph.steps.get(i as usize))
        };
        let pset = if board {
            ProfileSet::BoardOutlines
        } else {
            ProfileSet::RootOnly
        };
        let bounds = profile_occurrences_for(layout, pset)
            .into_iter()
            .fold(BBox::empty(), |b, o| {
                b.union(o.profile.bbox.transformed(o.transform))
            });
        let instances = if board {
            Vec::new()
        } else {
            graph
                .instances
                .iter()
                .enumerate()
                .map(|(i, inst)| {
                    let step = &graph.steps[inst.child_step as usize];
                    LayoutOccurrence {
                        index: i as u32,
                        parent_index: inst.parent_instance,
                        step: self.imported.resolve(inst.source_step_ref).to_owned(),
                        kind: step_kind(step.kind),
                        purpose: match step.purpose {
                            LayoutPurpose::Product => "product",
                            LayoutPurpose::FabricationPanel => "fabrication_panel",
                        },
                        transform: matrix(inst.transform),
                        bounding_box: (!inst.bbox.is_empty()).then(|| inst.bbox.into()),
                        repeat_index_x: inst.repeat_index_x,
                        repeat_index_y: inst.repeat_index_y,
                    }
                })
                .collect()
        };
        LayoutContext {
            kind: selected.map_or("unknown", |s| match (s.kind, s.purpose) {
                (_, LayoutPurpose::FabricationPanel) => "fab_panel",
                (LayoutStepKind::Board, _) => "board",
                (LayoutStepKind::Panel, _) => "board_array",
                (kind, _) => step_kind(kind),
            }),
            selected_step: selected.map(|s| self.imported.resolve(s.source_step_ref).to_owned()),
            coordinate_frame: if board {
                "selected_board"
            } else {
                "root_layout"
            },
            bounding_box: (!bounds.is_empty()).then(|| bounds.into()),
            instances,
        }
    }
}

fn collect_assembly_components(
    imported: &ipc::Design,
    step: u32,
    placements: &[LayoutOccurrenceId],
    terminations: Option<&HashSet<ComponentOccurrenceId>>,
) -> Vec<AssemblyComponent> {
    let mut out = Vec::new();
    for (i, c) in imported.components.iter().enumerate() {
        if c.step != step {
            continue;
        }
        let cid = ComponentDefinitionId(i as u32);
        let terminated_placements = match terminations {
            Some(ts) => placements
                .iter()
                .enumerate()
                .filter(|&(_, &layout)| {
                    ts.contains(&ComponentOccurrenceId {
                        component: cid,
                        layout,
                    })
                })
                .map(|(pi, _)| pi as u32)
                .collect(),
            None => Vec::new(),
        };
        let ref_des = c.source.ref_des.map(|v| imported.resolve(v).to_owned());
        out.push(AssemblyComponent {
            facts: ComponentFacts {
                id: ref_des
                    .clone()
                    .unwrap_or_else(|| format!("component:{step}:{}", c.source_index)),
                reference_designator: ref_des,
                population: assembly::population(c.population),
                included: component_is_included(imported, c),
                has_package: c.package.is_some(),
                solder_mounted: matches!(
                    c.source.mount_type,
                    ipc2581::types::MountType::Smt | ipc2581::types::MountType::Thmt
                ),
                has_terminations: false,
            },
            anchor: c.local_from_component.transform_point(Point::ZERO),
            terminated_placements,
            corrected_source_rotation: c.corrected_source_rotation,
        });
    }
    out
}

fn component_is_included(imported: &ipc::Design, component: &ipc::ComponentDefinition) -> bool {
    !imported
        .preferred_bom_reference(component)
        .and_then(|r| imported.bom_item(r))
        .is_some_and(|item| item.category == Some(ipc2581::types::BomCategory::Document))
}

fn matrix(t: Affine2) -> [f64; 6] {
    [t.m00, t.m10, t.m01, t.m11, t.m02, t.m12]
}

fn step_kind(kind: LayoutStepKind) -> &'static str {
    match kind {
        LayoutStepKind::Board => "board",
        LayoutStepKind::Panel => "panel",
        LayoutStepKind::Coupon => "coupon",
        LayoutStepKind::Tooling => "tooling",
        LayoutStepKind::Ic => "ic",
        LayoutStepKind::Unknown => "unknown",
    }
}

impl PhysicalStackup {
    pub fn span_thickness(&self, span: &DrillSpan) -> std::result::Result<SpanThickness, String> {
        match span.interpretation {
            "declared_through_board" => self.total_thickness(),
            "declared_layer_span" => {
                let pos = |ci: u16| self.layers.iter().position(|l| l.3 == Some(ci))
                    .ok_or_else(|| format!("physical stackup has no copper layer at drill-span index {ci}"));
                let (a, b) = (pos(span.first_copper_index)?, pos(span.last_copper_index)?);
                let (first, last) = (a.min(b), a.max(b));
                let bottom = self.copper_layers.len().saturating_sub(1);
                match (span.first_copper_index == 0, usize::from(span.last_copper_index) == bottom) {
                    (true, false) if first < last => self.layer_thicknesses(first, last - 1),
                    (false, true) if first < last => self.layer_thicknesses(first + 1, last),
                    _ => self.layer_thicknesses(first, last),
                }
            }
            _ => Err("drill span is not resolved in the physical stackup; board-thickness fallback is permitted only for a through hole".into()),
        }
    }

    pub fn total_thickness(&self) -> std::result::Result<SpanThickness, String> {
        if let Some(t) = self.overall_thickness_mm
            && t.is_finite()
            && t > 0.0
        {
            return Ok((t, "ipc_2581_overall_thickness"));
        }
        self.layer_thicknesses(0, self.layers.len().saturating_sub(1))
    }

    pub fn dielectric_gaps(&self) -> std::result::Result<Vec<(String, f64)>, String> {
        let copper: Vec<_> = (0..self.layers.len())
            .filter(|&i| self.layers[i].3.is_some())
            .collect();
        copper
            .windows(2)
            .map(|p| {
                let (u, l) = (&self.layers[p[0]].1, &self.layers[p[1]].1);
                if p[1] == p[0] + 1 {
                    return Err(format!(
                        "physical stackup states no dielectric between '{u}' and '{l}'"
                    ));
                }
                Ok((
                    format!("{u}–{l}"),
                    self.layer_thicknesses(p[0] + 1, p[1] - 1)?.0,
                ))
            })
            .collect()
    }

    fn layer_thicknesses(
        &self,
        first: usize,
        last: usize,
    ) -> std::result::Result<SpanThickness, String> {
        let mut total = 0.0;
        for (_, name, th, _) in &self.layers[first..=last] {
            let t =
                th.ok_or_else(|| format!("physical stackup layer '{name}' has no thickness"))?;
            if !t.is_finite() || t < 0.0 {
                return Err(format!(
                    "physical stackup layer '{name}' has a negative or non-finite thickness"
                ));
            }
            total += t;
        }
        if !(total.is_finite() && total > 0.0) {
            return Err("physical drilled span has no positive finite thickness".into());
        }
        Ok((total, "ipc_2581_stackup_layer_thicknesses"))
    }
}

pub(super) fn flexible_technology(
    imported: &ipc::Design,
) -> Option<(super::pdk::Technology, Vec<String>)> {
    use LayerFunction::*;
    let (mut flexible, mut rigid) = (Vec::new(), false);
    for layer in imported.stackups.iter().flat_map(|s| &s.layers) {
        let Some(func) = imported
            .layer_definitions
            .iter()
            .find(|d| d.name == layer.layer_ref)
            .map(|d| d.layer_function)
            .filter(|f| matches!(f, DielBase | DielCore | DielPreg))
        else {
            continue;
        };
        let _ = func;
        let mat = layer.material.or_else(|| {
            layer
                .spec_ref
                .and_then(|s| imported.specs.get(&s))
                .and_then(|s| s.material)
        });
        let Some(mat) = mat else {
            continue;
        };
        let material = imported.resolve(mat);
        let name = material.to_lowercase();
        if ["adhesive", "bond", "coverlay", "cover lay", "acrylic"]
            .iter()
            .any(|w| name.contains(w))
        {
            continue;
        }
        if name.contains("polyimide") || name.contains("kapton") {
            if !flexible.iter().any(|k| k == material) {
                flexible.push(material.to_owned());
            }
        } else {
            rigid = true;
        }
    }
    let tech = if rigid {
        super::pdk::Technology::RigidFlex
    } else {
        super::pdk::Technology::Flex
    };
    (!flexible.is_empty()).then_some((tech, flexible))
}

fn collect_physical_stackup(imported: &ipc::Design) -> Result<PhysicalStackup> {
    let stackup = match imported.stackups.as_slice() {
        [s] => s,
        [] => bail!("IPC-2581 file carries no physical stackup"),
        ss => bail!(
            "IPC-2581 file carries {} physical stackups; physical-stackup DFM requires exactly one",
            ss.len()
        ),
    };
    let sname = imported.resolve(stackup.name);
    let mut copper_by_name = HashMap::new();
    for l in imported
        .layer_definitions
        .iter()
        .filter(|l| layers::is_copper(l.layer_function))
    {
        if copper_by_name.insert(l.name, l).is_some() {
            bail!(
                "IPC-2581 file declares copper layer '{}' more than once",
                imported.resolve(l.name)
            );
        }
    }
    if copper_by_name.is_empty() {
        bail!("IPC-2581 file declares no copper layers");
    }
    let mut sls: Vec<_> = stackup.layers.iter().collect();
    if sls.iter().all(|l| l.layer_number.is_some()) {
        sls.sort_by_key(|l| l.layer_number);
    }
    let (mut seen, mut ordered, mut physical_layers, mut ordinal) =
        (HashSet::new(), Vec::new(), Vec::new(), 0u16);
    for sl in sls {
        let copper_index = if let Some(&l) = copper_by_name.get(&sl.layer_ref) {
            if !seen.insert(l.name) {
                bail!(
                    "physical stackup '{sname}' contains copper layer '{}' more than once",
                    imported.resolve(l.name)
                );
            }
            ordered.push(l);
            let idx = ordinal;
            ordinal = ordinal
                .checked_add(1)
                .context("physical stackup has too many copper layers")?;
            Some(idx)
        } else {
            None
        };
        let lname = imported.resolve(sl.layer_ref).to_owned();
        physical_layers.push((sl.layer_ref, lname, sl.thickness, copper_index));
    }
    if physical_layers.is_empty() {
        bail!("physical stackup '{sname}' contains no layers");
    }
    let mut missing: Vec<_> = copper_by_name
        .keys()
        .filter(|n| !seen.contains(*n))
        .map(|n| imported.resolve(*n))
        .collect();
    missing.sort_unstable();
    if !missing.is_empty() {
        bail!(
            "physical stackup '{sname}' omits declared copper layer(s): {}",
            missing.join(", ")
        );
    }
    let total = ordered.len();
    let copper_weights_oz = ordered
        .iter()
        .map(|l| copper_weight_oz(imported, l.name))
        .collect();
    let copper_layers = ordered
        .into_iter()
        .enumerate()
        .map(|(i, l)| {
            let side = side_label(layers::ir_side(l.side)).unwrap_or_else(|| stack_side(i, total));
            layer_ref(imported.resolve(l.name), l.layer_function, Some(side))
        })
        .collect();
    Ok(PhysicalStackup {
        name: sname.to_owned(),
        copper_weights_oz,
        copper_layers,
        required: stackup.status == Some(ipc2581::types::StackupStatus::Specified),
        overall_thickness_mm: stackup.overall_thickness,
        layers: physical_layers,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HoleClass {
    Via,
    Pth,
    Npth,
    MouseBite,
}

impl HoleClass {
    pub fn label(self) -> &'static str {
        match self {
            Self::Via => "via",
            Self::Pth => "PTH",
            Self::Npth => "NPTH",
            Self::MouseBite => "mouse-bite",
        }
    }

    pub fn subject_kind(self) -> &'static str {
        match self {
            Self::Via => "via_hole",
            Self::Pth => "plated_hole",
            Self::Npth | Self::MouseBite => "nonplated_hole",
        }
    }

    pub fn against_neighbours(self) -> Self {
        match self {
            Self::MouseBite => Self::Npth,
            class => class,
        }
    }
}

impl std::ops::Deref for Hole {
    type Target = DrillMeta;
    fn deref(&self) -> &DrillMeta {
        &self.meta
    }
}

impl std::ops::Deref for Slot {
    type Target = DrillMeta;
    fn deref(&self) -> &DrillMeta {
        &self.meta
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ConductorKind {
    Net(Symbol, Option<FeatureOccurrenceId>),
    Isolated(FeatureOccurrenceId),
    Auxiliary(u32),
    Island {
        occurrence: FeatureOccurrenceId,
        island: u32,
        net: Option<Symbol>,
        text: bool,
    },
    Unattributed(FeatureOccurrenceId, u32, u32),
}

impl ConductorId {
    pub fn net(self) -> Option<Symbol> {
        match self.kind {
            ConductorKind::Net(net, _) => Some(net),
            ConductorKind::Island { net, .. } => net,
            _ => None,
        }
    }

    pub fn is_text(self) -> bool {
        matches!(self.kind, ConductorKind::Island { text: true, .. })
    }

    pub fn electrical(self) -> Self {
        match self.kind {
            ConductorKind::Net(net, _) | ConductorKind::Island { net: Some(net), .. } => Self {
                kind: ConductorKind::Net(net, None),
                ..self
            },
            _ => self,
        }
    }
}

impl CopperConductor {
    pub fn boundary(&self) -> &PreparedRegion {
        self.boundary
            .get_or_init(|| Box::new(self.image.prepare_query()))
    }
}

pub(super) fn conductor_index(conductors: &[CopperConductor]) -> BBoxIndex {
    for c in conductors {
        c.boundary();
    }
    BBoxIndex::new(conductors.iter().map(|c| c.image.bbox).collect())
}

pub(super) const NET_SHORT_LOCATION_TOLERANCE_MM: f64 = 0.000002;

impl BoardOutline {
    pub fn is_board(&self) -> bool {
        self.kind == LayoutStepKind::Board
    }
}

fn collect_drilled(
    source: Source<'_>,
    stackup: Option<&PhysicalStackup>,
) -> Result<(Vec<Hole>, Vec<Slot>, Vec<Blocker>)> {
    let (imported, resolution) = (source.imported, source.resolution);
    let copper_count = imported
        .layer_definitions
        .iter()
        .filter(|l| layers::is_copper(l.layer_function))
        .count();
    let whole_stack = (0, copper_count.max(1) as u16 - 1);
    let (mut holes, mut slots, mut unusable) = (Vec::new(), Vec::new(), Vec::new());
    for (li, src_layer) in imported.layer_definitions.iter().enumerate() {
        if !matches!(
            src_layer.layer_function,
            LayerFunction::Drill | LayerFunction::Rout
        ) {
            continue;
        }
        let layer_name = imported.resolve(src_layer.name);
        let mut doc = source
            .layer_of(li, &|_| true)
            .with_context(|| format!("failed to extract drill layer '{layer_name}'"))?;
        pcb_ir::dialects::ipc::process::expand_feature_placement_groups(&mut doc);
        for f in doc.features.iter().filter(|f| f.is_drill_like()) {
            let placed = source.placed(f);
            let mut block = |pools, reason: String| {
                if placed.is_none() {
                    unusable.push((pools, reason));
                }
            };
            let make_meta = |bbox| -> Result<DrillMeta> {
                Ok(DrillMeta {
                    id: feature_occurrence_id(f)
                        .context("materialized drilled feature has no occurrence identity")?,
                    bbox,
                    layer: layer_ref(layer_name, src_layer.layer_function, None),
                    drill_span: drill_span(
                        f.intent.span,
                        &imported.layer_definitions,
                        whole_stack,
                        stackup,
                    ),
                    provenance: feature_provenance(source, layer_name, f),
                    branch: source.branch(placed),
                    step: f.source_step_ref,
                    padstack: f.padstack_ref,
                    net: f.net.or_else(|| doc.feature_set(f).and_then(|s| s.net)),
                    source_set_index: f.source.set_index,
                    source_feature_index: f.source.feature_index,
                })
            };
            if f.kind == FeatureKind::Hole {
                let at = format!(
                    "drilled hole on layer '{layer_name}' at ({:.6}, {:.6})",
                    f.center.x, f.center.y
                );
                let Some(d) = f
                    .shape
                    .and_then(SimpleShape::hole_size)
                    .filter(|s| *s > 0.0 && s.is_finite())
                else {
                    block(
                        Pools::HOLES,
                        format!("{at} has no positive finite diameter"),
                    );
                    continue;
                };
                let Some(class) = hole_class(f) else {
                    block(Pools::HOLES, format!("{at} has unknown plating"));
                    continue;
                };
                if matches!(f.shape, Some(SimpleShape::Square { .. })) {
                    block(
                        Pools::HOLES,
                        format!("{at} is square, not a circular drill"),
                    );
                    continue;
                }
                holes.push(Hole {
                    class,
                    center: f.center,
                    diameter_mm: d,
                    meta: make_meta(BBox::from_point(f.center).expand(d / 2.0))?,
                });
            } else if f.kind == FeatureKind::Slot {
                let outline =
                    ContourSet::from_filled_contours(&doc.placed_feature_contours(f), resolution)?;
                let c = f.bbox.center();
                let at = format!(
                    "routed slot on layer '{layer_name}' at ({:.6}, {:.6})",
                    c.x, c.y
                );
                if !matches!(
                    f.intent.plating,
                    PlatingKind::Plated | PlatingKind::NonPlated
                ) {
                    block(Pools::SLOTS, format!("{at} has unknown plating"));
                    continue;
                }
                if outline.is_empty() {
                    block(Pools::SLOTS, format!("{at} has no filled outline"));
                    continue;
                }
                let nominal_width_mm = f
                    .shape
                    .and_then(SimpleShape::slot_width)
                    .filter(|w| *w > 0.0 && w.is_finite());
                slots.push(Slot {
                    plating: f.intent.plating,
                    nominal_width_mm,
                    outline,
                    meta: make_meta(f.bbox)?,
                });
            }
        }
    }
    let cmp4 = |a: [f64; 4], b: [f64; 4]| {
        a.into_iter()
            .zip(b)
            .find_map(|(x, y)| match x.total_cmp(&y) {
                std::cmp::Ordering::Equal => None,
                ord => Some(ord),
            })
            .unwrap_or(std::cmp::Ordering::Equal)
    };
    holes.sort_by(|a, b| {
        cmp4(
            [a.bbox.min.x, a.center.x, a.center.y, a.diameter_mm],
            [b.bbox.min.x, b.center.x, b.center.y, b.diameter_mm],
        )
    });
    slots.sort_by(|a, b| {
        cmp4(
            [a.bbox.min.x, a.bbox.min.y, a.bbox.max.x, a.bbox.max.y],
            [b.bbox.min.x, b.bbox.min.y, b.bbox.max.x, b.bbox.max.y],
        )
    });
    Ok((holes, slots, unusable))
}

fn collect_slot_widths(slots: &[Slot]) -> Result<Vec<Option<SlotWidth>>> {
    par_map(slots, |slot| {
        if slot.branch.is_some() {
            return Ok(None);
        }
        let at = format!(
            "routed slot on layer '{}' at ({:.6}, {:.6})",
            slot.layer.name,
            slot.bbox.center().x,
            slot.bbox.center().y
        );
        let disk = min_width_disk(&slot.outline)
            .with_context(|| at.clone())?
            .with_context(|| format!("{at} has no measurable outline"))?;
        let width = slot_width(slot.nominal_width_mm, disk.width).with_context(|| at)?;
        Ok(Some(SlotWidth { width, disk }))
    })
    .into_iter()
    .collect()
}

fn slot_width(stated_mm: Option<f64>, measured: Distance) -> Result<Distance> {
    let Some(stated_mm) = stated_mm else {
        return Ok(measured);
    };
    if (measured.mm - stated_mm).abs() > measured.uncertainty_mm {
        bail!(
            "states width {stated_mm:.6} mm but its outline measures {:.6} mm",
            measured.mm
        );
    }
    Ok(Distance::exact(stated_mm, measured.first, measured.second))
}

fn span_bounds<T: Ord + Copy>(
    span: FeatureSpan,
    lookup: impl Fn(Symbol) -> Option<T>,
) -> Option<(T, T)> {
    match span {
        FeatureSpan::Layer(l) => lookup(l).map(|i| (i, i)),
        FeatureSpan::FromTo {
            from: Some(a),
            to: Some(b),
        } => {
            let (a, b) = (lookup(a)?, lookup(b)?);
            Some((a.min(b), a.max(b)))
        }
        _ => None,
    }
}

fn drill_span(
    span: FeatureSpan,
    layers: &[ipc2581::types::Layer],
    whole_stack: (u16, u16),
    stackup: Option<&PhysicalStackup>,
) -> DrillSpan {
    let resolved = match stackup {
        Some(s) => span_bounds(span, |name| {
            s.layers.iter().find(|l| l.0 == name).and_then(|l| l.3)
        }),
        None => span_bounds(span, |name| layers.iter().position(|l| l.name == name)).and_then(
            |(lo, hi)| {
                let (mut first, mut last, mut ord) = (None, None, 0u16);
                for (i, l) in layers.iter().enumerate() {
                    if !layers::is_copper(l.layer_function) {
                        continue;
                    }
                    if (lo..=hi).contains(&i) {
                        first.get_or_insert(ord);
                        last = Some(ord);
                    }
                    ord += 1;
                }
                Some((first?, last?))
            },
        ),
    };
    let (first_copper_index, last_copper_index) = resolved.unwrap_or(whole_stack);
    let declared_through =
        matches!(span, FeatureSpan::ThroughBoard) || resolved == Some(whole_stack);
    let outer = |i: u16| i == whole_stack.0 || i == whole_stack.1;
    DrillSpan {
        first_copper_index,
        last_copper_index,
        partial_depth: match (
            declared_through || resolved.is_none(),
            outer(first_copper_index) || outer(last_copper_index),
        ) {
            (true, _) => None,
            (false, true) => Some(PartialDepth::Blind),
            (false, false) => Some(PartialDepth::Buried),
        },
        interpretation: match (declared_through, resolved) {
            (true, _) => "declared_through_board",
            (false, Some(_)) => "declared_layer_span",
            (false, None) => "assumed_whole_stack",
        },
    }
}

fn feature_provenance(source: Source<'_>, layer: &str, feature: &Feature) -> SourceLocator {
    let imported = source.imported;
    let occ = feature_occurrence_id(feature)
        .expect("materialized DFM feature must retain its occurrence identity");
    let def = imported
        .feature_definition(occ.feature)
        .expect("materialized DFM feature must reference its imported definition")
        .source;
    SourceLocator {
        step: feature
            .source_step_ref
            .map(|s| imported.resolve(s).to_owned()),
        layer: Some(layer.to_owned()),
        set_index: Some(def.set_index),
        feature_index: Some(def.feature_index),
        instance_index: source.placed(feature),
    }
}

fn hole_class(feature: &Feature) -> Option<HoleClass> {
    match feature.intent.plating {
        PlatingKind::Via | PlatingKind::ViaCapped => Some(HoleClass::Via),
        PlatingKind::Plated => Some(HoleClass::Pth),
        PlatingKind::NonPlated if feature.is_mouse_bite() => Some(HoleClass::MouseBite),
        PlatingKind::NonPlated => Some(HoleClass::Npth),
        PlatingKind::Unknown | PlatingKind::None => None,
    }
}

const LEADLESS_VIA_MAX_DRILL_MM: f64 = 0.5;

fn reclass_leadless_holes(imported: &ipc::Design, holes: &mut [Hole]) {
    let doc = &imported.geometry;
    let surface_pins: HashSet<_> = imported
        .components
        .iter()
        .filter_map(|c| {
            Some((
                part(imported, c)?,
                &imported.package_definition(c.package?)?.source.pins,
            ))
        })
        .flat_map(|((step, part), pins)| {
            pins.iter()
                .filter(|p| p.pin_type == ipc2581::types::PackagePinType::Surface)
                .map(move |p| (step, part, p.number))
        })
        .collect();
    let mut pads = HashMap::<(Option<Symbol>, Symbol), Vec<(Point, bool)>>::new();
    for f in doc.features.iter().filter(|f| {
        f.kind == FeatureKind::Padstack
            && f.polarity == Polarity::Dark
            && f.intent.domain == FeatureDomain::Copper
    }) {
        let Some(padstack) = f.padstack_ref else {
            continue;
        };
        let surface = f
            .pin_refs
            .slice(&doc.pin_refs)
            .first()
            .and_then(|p| Some((f.source_step_ref, p.component_ref?, p.pin)))
            .is_some_and(|pin| surface_pins.contains(&pin));
        pads.entry((f.source_step_ref, padstack))
            .or_default()
            .push((f.center, surface));
    }
    for hole in holes.iter_mut().filter(|h| {
        h.class == HoleClass::Pth
            && h.branch.is_none()
            && h.diameter_mm <= LEADLESS_VIA_MAX_DRILL_MM
    }) {
        let mut lands = hole
            .padstack
            .and_then(|p| pads.get(&(hole.step, p)))
            .into_iter()
            .flatten()
            .filter(|(c, _)| c.distance_to(hole.center) <= tol::REGION_MM)
            .peekable();
        if lands.peek().is_some() && lands.all(|&(_, s)| s) {
            hole.class = HoleClass::Via;
        }
    }
}

fn copper_conductor(source: Source<'_>, document: &ipc::Document, f: &Feature) -> ConductorId {
    let (step, instance) = (f.source_step_ref, source.placed(f));
    let kind = if let Some(net) = f.net {
        let at_tie = instance.is_none()
            && component_copper(document, f).is_some()
            && source
                .imported
                .steps
                .iter()
                .filter(|d| Some(d.name) == step)
                .flat_map(|d| &d.net_shorts)
                .any(|(layer, s)| {
                    Some(*layer) == f.source_layer_ref
                        && s.nets.contains(&net)
                        && f.bbox
                            .expand(
                                source.resolution.accuracy.max_error_mm()
                                    + NET_SHORT_LOCATION_TOLERANCE_MM,
                            )
                            .contains_point(Point::new(s.location.x, s.location.y))
                });
        ConductorKind::Net(
            net,
            at_tie.then(|| {
                feature_occurrence_id(f)
                    .expect("component copper must retain its occurrence identity")
            }),
        )
    } else if f.kind == FeatureKind::Padstack {
        ConductorKind::Isolated(
            feature_occurrence_id(f)
                .expect("materialized copper pad must retain its occurrence identity"),
        )
    } else if f.is_fiducial() || document.feature_set(f).is_some_and(|s| s.copper_balance) {
        ConductorKind::Auxiliary(f.source.set_index)
    } else {
        ConductorKind::Unattributed(
            feature_occurrence_id(f)
                .expect("materialized copper must retain its occurrence identity"),
            f.source.set_index,
            f.source.feature_index,
        )
    };
    ConductorId {
        step,
        instance,
        kind,
    }
}

pub(super) fn component_copper(document: &ipc::Document, feature: &Feature) -> Option<Symbol> {
    if feature.kind == FeatureKind::Padstack {
        feature
            .pin_refs
            .slice(&document.pin_refs)
            .first()
            .and_then(|p| p.component_ref)
    } else {
        document.feature_set(feature).and_then(|s| s.component_ref)
    }
}

impl Outside {
    fn of(subjects: impl Iterator<Item = (BBox, Option<u32>)>) -> Self {
        let (mut placements, mut bounds) = (HashMap::<u32, BBox>::new(), Vec::new());
        for (bbox, branch) in subjects.filter(|(b, _)| !b.is_empty()) {
            match branch {
                Some(b) => {
                    let h = placements.entry(b).or_insert(BBox::empty());
                    *h = h.union(bbox);
                }
                None => bounds.push((bbox, None)),
            }
        }
        bounds.extend(placements.into_iter().map(|(b, h)| (h, Some(b))));
        Self {
            near: BBoxIndex::new(bounds.iter().map(|&(b, _)| b).collect()),
            bounds,
        }
    }

    fn reaches(&self, bounds: BBox, branch: Option<u32>, reach_mm: f64) -> bool {
        self.near
            .query(bounds.expand(reach_mm))
            .into_iter()
            .any(|s| self.bounds[s].1 != branch)
    }
}

fn carried_conductors(
    source: Source<'_>,
    document: &ipc::Document,
    drilled: &[(BBox, Option<u32>)],
) -> HashSet<ConductorId> {
    let mut conductors = HashMap::<ConductorId, BBox>::new();
    let copper = document.features.iter().map(|f| {
        let id = copper_conductor(source, document, f);
        if id.instance.is_some() {
            let b = conductors.entry(id).or_insert(BBox::empty());
            *b = b.union(f.bbox);
        }
        (f.bbox, source.branch(id.instance))
    });
    let outside = Outside::of(copper.chain(drilled.iter().copied()));
    let reach_mm = source.reach(source.conductor_limit_mm);
    conductors
        .into_iter()
        .filter(|&(id, b)| outside.reaches(b, source.branch(id.instance), reach_mm))
        .map(|(id, _)| id)
        .collect()
}

fn lower_attributed_artwork<Owner: Clone>(
    document: &ipc::Document,
    role: LayerRole,
    owner: &dyn Fn(&ipc::Document, &Feature) -> Owner,
) -> Result<artwork::Document<LayerFunction, Option<Owner>>> {
    pcb_ir::dialects::ipc::validate_artwork_ready(document)
        .map_err(|e| anyhow::anyhow!("layer is not artwork-ready: {e}"))?;
    let layer = document
        .layers
        .first()
        .context("extracted artwork document has no layer")?;
    let header = artwork::Layer {
        name: layer.name.clone(),
        role,
        side: Side::None,
        objects: Span::EMPTY,
        bbox: layer.bbox,
        meta: layer.layer_function,
    };
    Ok(lower_layer_to_artwork_with(
        document,
        0,
        header,
        &ArtworkTarget::default(),
        &|doc, feat| Some(owner(doc, feat)),
    ))
}

fn conductor_order(
    imported: &ipc::Design,
    id: ConductorId,
) -> (
    u8,
    &str,
    Option<u32>,
    &str,
    u32,
    u32,
    Option<FeatureOccurrenceId>,
) {
    let def = |occ: FeatureOccurrenceId| {
        imported
            .feature_definition(occ.feature)
            .expect("conductor must reference its imported definition")
            .source
    };
    let (kind, net, si, fi, occ) = match id.kind {
        ConductorKind::Net(net, obj) => (0, imported.resolve(net), 0, 0, obj),
        ConductorKind::Isolated(occ) => {
            let s = def(occ);
            (1, "", s.set_index, s.feature_index, Some(occ))
        }
        ConductorKind::Auxiliary(si) => (2, "", si, 0, None),
        ConductorKind::Island { occurrence, .. } => {
            let s = def(occurrence);
            (3, "", s.set_index, s.feature_index, Some(occurrence))
        }
        ConductorKind::Unattributed(_, si, fi) => (4, "", si, fi, None),
    };
    (
        kind,
        id.step.map_or("", |s| imported.resolve(s)),
        id.instance,
        net,
        si,
        fi,
        occ,
    )
}

fn collect_copper_layer(
    source: Source<'_>,
    (ordinal, total): (usize, usize),
    li: usize,
    layer: &ipc2581::types::Layer,
    drilled: &[(BBox, Option<u32>)],
    land_drilled: &[BBox],
    net_shorts: &HashMap<Symbol, Vec<NetShort>>,
) -> Result<(CopperLayer, Vec<Blocker>)> {
    let imported = source.imported;
    let name = imported.resolve(layer.name);
    let mut doc = source
        .layer_within(li, source.reach(source.conductor_limit_mm), drilled)
        .with_context(|| format!("failed to extract IPC-2581 copper layer '{name}'"))?;
    pcb_ir::dialects::ipc::process::expand_feature_placement_groups(&mut doc);
    let own_drilled = BBoxIndex::new(land_drilled.to_vec());
    let mut lands = Vec::new();
    for f in &doc.features {
        if f.kind != FeatureKind::Padstack
            || f.polarity != Polarity::Dark
            || f.intent.domain != FeatureDomain::Copper
            || source.placed(f).is_some()
        {
            continue;
        }
        let Some(padstack) = f.padstack_ref else {
            continue;
        };
        let pin_ref = f.pin_refs.slice(&doc.pin_refs).first();
        let image = (!own_drilled.query(f.bbox).is_empty())
            .then(|| {
                ContourSet::from_painted_paths(
                    &doc.arena,
                    f.paths.slice(&doc.arena.paths),
                    source.resolution,
                )
            })
            .transpose()?;
        lands.push(Land {
            id: LandId(
                feature_occurrence_id(f).context("materialized land has no occurrence identity")?,
            ),
            bbox: f.bbox,
            center: f.center,
            image,
            step: f.source_step_ref,
            padstack,
            primitive_ref: f.primitive_ref.and_then(|p| p.id()),
            net: f.net,
            reference_designator: pin_ref.and_then(|p| p.component_ref),
            pin: pin_ref.map(|p| p.pin),
            source_set_index: f.source.set_index,
            source_feature_index: f.source.feature_index,
            provenance: feature_provenance(source, name, f),
        });
    }
    pcb_ir::dialects::ipc::process::normalize_for_artwork(&mut doc, source.resolution)?;
    let carried = carried_conductors(source, &doc, drilled);
    let net_shorts = net_shorts.get(&layer.name).cloned().unwrap_or_default();
    let artwork = lower_attributed_artwork(&doc, LayerRole::Copper, &|d, f| {
        copper_conductor(source, d, f)
    })?;
    let (mut images, diags) = artwork::compose_owner_regions(
        &artwork,
        |o| o.filter(|id| id.instance.is_none() || carried.contains(id)),
        source.resolution,
    )?;
    let blockers = if !net_shorts.is_empty() && !diags.is_empty() {
        vec![(
            Pools::CONDUCTOR_OWNERSHIP,
            format!("NetShort copper artwork has unresolved geometry: {diags:?}"),
        )]
    } else {
        Vec::new()
    };
    let owners = images.pop().context("missing copper image")?;
    let conductors: Vec<_> = owners
        .into_iter()
        .map(|(id, image)| CopperConductor {
            id,
            branch: source.branch(id.instance),
            image,
            boundary: OnceLock::new(),
        })
        .collect();
    par_map(&conductors, |c| {
        if c.id.instance.is_none() {
            c.boundary();
        }
    });
    let own_imgs = conductors
        .iter()
        .filter(|c| c.id.instance.is_none())
        .map(|c| (&c.image, c.boundary()));
    let (image, boundary) = ContourSet::union_partitioned(source.resolution, own_imgs)?;
    let mut conductors = copper_islands(source, conductors, drilled)?;
    conductors.sort_by_key(|c| conductor_order(imported, c.id));
    let side = side_label(layers::ir_side(layer.side)).unwrap_or(stack_side(ordinal, total));
    let layer = CopperLayer {
        layer: layer_ref(name, layer.layer_function, Some(side)),
        position: if side == "inner" {
            super::pdk::LayerPosition::Inner
        } else {
            super::pdk::LayerPosition::Outer
        },
        copper_weight_oz: copper_weight_oz(imported, layer.name),
        image,
        boundary,
        scene_source: doc
            .features
            .iter()
            .all(|f| source.placed(f).is_none())
            .then_some(doc),
        conductors_near: conductor_index(&conductors),
        conductors,
        net_shorts,
        piece_pairs: 0,
        lands,
    };
    Ok((layer, blockers))
}

fn collect_copper_layers(
    source: Source<'_>,
    stackup: Option<&PhysicalStackup>,
    drilled: &[(BBox, Option<u32>)],
    land_drilled: &[BBox],
    net_shorts: &HashMap<Symbol, Vec<NetShort>>,
) -> Result<(Vec<CopperLayer>, Vec<Blocker>)> {
    let imported = source.imported;
    let mut copper_layers: Vec<_> = imported
        .layer_definitions
        .iter()
        .enumerate()
        .filter(|(_, l)| layers::is_copper(l.layer_function))
        .collect();
    if let Some(stackup) = stackup {
        copper_layers.sort_by_key(|(_, l)| {
            stackup
                .copper_layers
                .iter()
                .position(|p| p.name == imported.resolve(l.name))
                .expect("validated stackup includes every copper layer")
        });
    }
    let total = copper_layers.len();
    let (layers, blockers): (Vec<_>, Vec<_>) = par_into_map(
        copper_layers.into_iter().enumerate().collect(),
        |(ord, (li, l))| {
            collect_copper_layer(
                source,
                (ord, total),
                li,
                l,
                drilled,
                land_drilled,
                net_shorts,
            )
        },
    )
    .into_iter()
    .collect::<Result<Vec<_>>>()?
    .into_iter()
    .unzip();
    Ok((layers, blockers.into_iter().flatten().collect()))
}

fn artwork_parts(imported: &ipc::Design) -> HashSet<(Option<Symbol>, Symbol)> {
    let doc = &imported.geometry;
    let netted: HashSet<_> = doc
        .features
        .iter()
        .filter(|f| f.net.is_some() && f.intent.domain == FeatureDomain::Copper)
        .filter_map(|f| Some((f.source_step_ref, component_copper(doc, f)?)))
        .collect();
    imported
        .components
        .iter()
        .filter(|c| c.population == Population::DoNotPopulate)
        .filter_map(|c| part(imported, c))
        .filter(|p| !netted.contains(p))
        .collect()
}

fn part(imported: &ipc::Design, c: &ipc::ComponentDefinition) -> Option<(Option<Symbol>, Symbol)> {
    Some((
        Some(imported.geometry.layout.steps[c.step as usize].source_step_ref),
        c.source.ref_des?,
    ))
}

fn declared_text(
    imported: &ipc::Design,
    artwork: &HashSet<(Option<Symbol>, Symbol)>,
    id: ConductorId,
) -> bool {
    let (ConductorKind::Unattributed(occ, ..) | ConductorKind::Isolated(occ)) = id.kind else {
        return false;
    };
    let Some(f) = imported.feature_definition(occ.feature) else {
        return false;
    };
    imported
        .geometry
        .feature_set(f)
        .is_some_and(|s| s.geometry_usage == Some(ipc2581::types::GeometryUsage::Text))
        || component_copper(&imported.geometry, f)
            .is_some_and(|p| artwork.contains(&(f.source_step_ref, p)))
}

fn copper_islands(
    source: Source<'_>,
    conductors: Vec<CopperConductor>,
    drilled: &[(BBox, Option<u32>)],
) -> Result<Vec<CopperConductor>> {
    let artwork = artwork_parts(source.imported);
    let conductors = netless_islands(source, conductors, drilled, true, |id| {
        declared_text(source.imported, &artwork, id)
    })?;
    netless_islands(source, conductors, drilled, false, |id| {
        matches!(id.kind, ConductorKind::Unattributed(..))
    })
}

fn netless_islands(
    source: Source<'_>,
    conductors: Vec<CopperConductor>,
    drilled: &[(BBox, Option<u32>)],
    text: bool,
    select: impl Fn(ConductorId) -> bool,
) -> Result<Vec<CopperConductor>> {
    let (netless, mut others): (Vec<_>, Vec<_>) = conductors
        .into_iter()
        .partition(|c| c.id.instance.is_none() && select(c.id));
    if netless.is_empty() {
        return Ok(others);
    }
    let mut union = PaintComposer::new(source.resolution);
    for c in &netless {
        union.push(Polarity::Dark, c.image.clone());
    }
    let islands = union.finish()?.connected_components();
    let near = conductor_index(&others);
    let drills = BBoxIndex::new(drilled.iter().map(|(b, _)| *b).collect());
    let mut members = Vec::with_capacity(islands.len());
    for island in &islands {
        let boundary = island.prepare_query();
        let has_drill = drills.query(island.bbox).into_iter().any(|i| {
            let rect = ContourSet::rectangle(drilled[i].0, source.resolution);
            island.intersection(&rect).is_ok_and(|x| !x.is_empty())
        });
        let mut touched = Vec::new();
        for i in near.query(island.bbox.expand(tol::REGION_MM)) {
            let o = &others[i];
            let id = o.id.electrical();
            if touched.contains(&id) {
                continue;
            }
            let max_d = island.uncertainty_mm + o.image.uncertainty_mm + tol::REGION_MM;
            if region_clearance_within(island, &boundary, &o.image, o.boundary(), tol::REGION_MM)
                .is_some_and(|d| d.mm <= max_d)
            {
                touched.push(id);
            }
        }
        let mut owned = Vec::new();
        for (i, c) in netless.iter().enumerate() {
            if c.image.bbox.intersects(island.bbox) && !island.intersection(&c.image)?.is_empty() {
                owned.push(i);
            }
        }
        let net = match (has_drill, &touched[..]) {
            (false, []) => Some(None),
            (
                false,
                [
                    ConductorId {
                        instance: None,
                        kind: ConductorKind::Net(net, _),
                        ..
                    },
                ],
            ) => Some(Some(*net)),
            _ => None,
        };
        members.push((net, owned));
    }
    let mut blocked: Vec<_> = members.iter().map(|(net, _)| net.is_none()).collect();
    let mut tainted = vec![false; netless.len()];
    while {
        let mut changed = false;
        for ((_, owned), b) in members.iter().zip(&mut blocked) {
            if *b {
                for &i in owned {
                    changed |= !std::mem::replace(&mut tainted[i], true);
                }
            } else if owned.iter().any(|&i| tainted[i]) {
                *b = true;
                changed = true;
            }
        }
        changed
    } {}
    let (mut claimed, mut merged) = (vec![false; netless.len()], Vec::new());
    for (((net, owned), island), blocked) in members.into_iter().zip(islands).zip(blocked) {
        let Some(net) = net.filter(|_| !blocked && !owned.is_empty()) else {
            continue;
        };
        let occurrence = owned
            .iter()
            .filter_map(|&i| match netless[i].id.kind {
                ConductorKind::Unattributed(occ, ..) | ConductorKind::Isolated(occ) => Some(occ),
                _ => None,
            })
            .min()
            .expect("netless copper is unattributed or isolated");
        for &i in &owned {
            claimed[i] = true;
        }
        let kind = ConductorKind::Island {
            occurrence,
            island: merged.len() as u32,
            net,
            text,
        };
        merged.push(CopperConductor {
            id: ConductorId {
                step: netless[owned[0]].id.step,
                instance: None,
                kind,
            },
            branch: None,
            image: island,
            boundary: OnceLock::new(),
        });
    }
    others.extend(
        netless
            .into_iter()
            .zip(claimed)
            .filter_map(|(c, cl)| (!cl).then_some(c)),
    );
    others.extend(merged);
    Ok(others)
}

fn collect_net_shorts(source: Source<'_>, step: u32) -> Result<HashMap<Symbol, Vec<NetShort>>> {
    let imported = source.imported;
    let name = imported.geometry.layout.steps[step as usize].source_step_ref;
    let def = imported
        .steps
        .iter()
        .find(|s| s.name == name)
        .context("missing NetShort Step definition")?;
    let mut shorts = HashMap::<_, Vec<_>>::new();
    for (containing_layer, short) in &def.net_shorts {
        let description = format!(
            "NetShort{} for nets [{}] at ({}, {}) in Step '{}' on layer '{}'",
            short
                .id
                .map_or_else(String::new, |id| format!(" '{}'", imported.resolve(id))),
            short
                .nets
                .iter()
                .map(|n| imported.resolve(*n))
                .collect::<Vec<_>>()
                .join(", "),
            short.location.x,
            short.location.y,
            imported.resolve(name),
            imported.resolve(*containing_layer),
        );
        let [first, second] = short.nets.as_slice() else {
            bail!("{description}: expected two NetRefs");
        };
        if first == second || short.layers.as_slice() != [*containing_layer] {
            bail!("{description}: expected distinct nets and the containing copper layer only");
        }
        imported
            .layer_definitions
            .iter()
            .find(|l| l.name == *containing_layer && layers::is_copper(l.layer_function))
            .with_context(|| format!("{description}: missing or non-copper layer"))?;
        shorts.entry(*containing_layer).or_default().push(NetShort {
            nets: [first, second].map(|&net| ConductorId {
                step: Some(name),
                instance: None,
                kind: ConductorKind::Net(net, None),
            }),
            location: Point::new(short.location.x, short.location.y),
            description,
        });
    }
    Ok(shorts)
}

fn count_piece_pairs(designs: &mut [Design<'_>], placed: &[Vec<usize>]) {
    type Pieces = (u64, u64);
    let add = |(c, sq): Pieces, (mc, msq): Pieces| (c + mc, sq + msq);
    let pairs = |(c, sq): Pieces| (c * c - sq) / 2;
    let own: Vec<Vec<Pieces>> = designs
        .iter()
        .map(|d| {
            d.copper_layers
                .iter()
                .map(|layer| {
                    let mut counts = HashMap::<ConductorId, u64>::new();
                    for c in layer.conductors.iter().filter(|c| c.branch.is_none()) {
                        *counts.entry(c.id.electrical()).or_default() +=
                            c.image
                                .rings
                                .iter()
                                .filter(|r| ring_signed_area(r) > 0.0)
                                .count() as u64;
                    }
                    counts
                        .into_values()
                        .fold((0, 0), |acc, n| add(acc, (n, n * n)))
                })
                .collect()
        })
        .collect();
    fn held(design: usize, layer: usize, own: &[Vec<Pieces>], placed: &[Vec<usize>]) -> Pieces {
        placed[design].iter().fold(
            own[design].get(layer).copied().unwrap_or_default(),
            |(c, sq), &s| {
                let (mc, msq) = held(s, layer, own, placed);
                (c + mc, sq + msq)
            },
        )
    }
    for (i, design) in designs.iter_mut().enumerate() {
        for (li, layer) in design.copper_layers.iter_mut().enumerate() {
            let ps: Vec<_> = placed[i]
                .iter()
                .map(|&s| held(s, li, &own, placed))
                .collect();
            layer.piece_pairs = (pairs(ps.iter().copied().fold(own[i][li], add))
                - ps.into_iter().map(pairs).sum::<u64>()) as usize;
        }
    }
}

fn unattributed_copper(imported: &ipc::Design, layers: &[CopperLayer]) -> Vec<Blocker> {
    layers.iter().filter_map(|layer| {
        let id = layer.conductors.iter().map(|c| c.id).find(|id| id.instance.is_none() && matches!(id.kind, ConductorKind::Unattributed(..)))?;
        let ConductorKind::Unattributed(occ, si, fi) = id.kind else { unreachable!() };
        let comp = imported.feature_definition(occ.feature).and_then(|f| imported.geometry.feature_set(f)).and_then(|s| s.component_ref)
            .map(|n| format!(", component '{}'", imported.resolve(n))).unwrap_or_default();
        let step = id.step.map_or("<root>", |s| imported.resolve(s));
        Some((Pools::CONDUCTOR_OWNERSHIP, format!(
            "copper layer '{}' has final functional copper without net attribution in Step '{step}', Set {si}, feature {fi}{comp}; NetShort declares contact, not ownership of netless copper",
            layer.layer.name,
        )))
    }).collect()
}

fn side_label(side: Side) -> Option<&'static str> {
    match side {
        Side::Top => Some("top"),
        Side::Bottom => Some("bottom"),
        Side::Inner => Some("inner"),
        Side::None => None,
    }
}

fn stack_side(ordinal: usize, total: usize) -> &'static str {
    if ordinal == 0 {
        "top"
    } else if ordinal + 1 == total {
        "bottom"
    } else {
        "inner"
    }
}

fn opens_mask(f: &Feature) -> bool {
    f.polarity == Polarity::Dark && !f.clears_previous_in_set && f.bucket != FeatureBucket::Cutout
}

fn webbed_openings(source: Source<'_>, document: &ipc::Document) -> BBoxIndex {
    let openings: Vec<_> = document
        .features
        .iter()
        .filter(|f| opens_mask(f) && !f.bbox.is_empty())
        .map(|f| (f.bbox, source.branch(source.placed(f))))
        .collect();
    let outside = Outside::of(openings.iter().copied());
    let mut placements = HashMap::<u32, Vec<BBox>>::new();
    for (bbox, branch) in openings {
        if let Some(b) = branch {
            placements.entry(b).or_default().push(bbox);
        }
    }
    let reach_mm = source.reach(source.web_context_mm);
    let webbed = placements.into_iter().flat_map(|(branch, openings)| {
        let near = BBoxIndex::new(openings.clone());
        let mut held = vec![false; openings.len()];
        let mut frontier: Vec<_> = (0..openings.len())
            .filter(|&i| outside.reaches(openings[i], Some(branch), reach_mm))
            .collect();
        while let Some(i) = frontier.pop() {
            if !std::mem::replace(&mut held[i], true) {
                frontier.extend(
                    near.query(openings[i].expand(reach_mm))
                        .into_iter()
                        .filter(|&o| !held[o]),
                );
            }
        }
        openings
            .into_iter()
            .zip(held)
            .filter_map(|(b, h)| h.then_some(b))
    });
    BBoxIndex::new(webbed.collect())
}

fn collect_mask_layer(
    source: Source<'_>,
    li: usize,
    layer: &ipc2581::types::Layer,
) -> Result<MaskLayer> {
    let (imported, res) = (source.imported, source.resolution);
    let name = imported.resolve(layer.name);
    let mut doc = source
        .layer_within(li, source.reach(source.web_context_mm), &[])
        .with_context(|| format!("failed to extract soldermask layer '{name}'"))?;
    let webbed = webbed_openings(source, &doc);
    pcb_ir::dialects::ipc::process::retain_features(&mut doc, |f| {
        source.placed(f).is_none() || !opens_mask(f) || !webbed.query(f.bbox).is_empty()
    });
    let owner_of = |f: &Feature| (f.source_step_ref, source.placed(f));
    let mut dark = doc
        .features
        .iter()
        .filter(|f| f.polarity == Polarity::Dark)
        .map(owner_of);
    let first = dark.next();
    let separate = (!dark.all(|o| Some(o) == first))
        .then(|| {
            doc.clone()
                .into_layer_image(0, LayerRole::Soldermask, Side::None, res)
        })
        .transpose()?;
    pcb_ir::dialects::ipc::process::expand_feature_placement_groups(&mut doc);
    pcb_ir::dialects::ipc::process::normalize_for_artwork(&mut doc, res)?;
    let artwork = lower_attributed_artwork(&doc, LayerRole::Soldermask, &|_, f| owner_of(f))?;
    let owners = artwork::compose_owner_regions(&artwork, |o| *o, res)?
        .0
        .pop()
        .context("missing soldermask image")?;
    let image = separate.unwrap_or_else(|| {
        owners
            .first()
            .map_or_else(|| ContourSet::empty(res), |(_, img)| img.clone())
    });
    Ok(MaskLayer {
        layer: layer_ref(
            name,
            layer.layer_function,
            side_label(layers::ir_side(layer.side)),
        ),
        image,
        owners: owners
            .into_iter()
            .map(|((step, instance_index), image)| MaskOwner {
                step,
                instance_index,
                branch: source.branch(instance_index),
                image,
            })
            .collect(),
    })
}

fn collect_mask_layers(source: Source<'_>) -> Result<Vec<MaskLayer>> {
    let layers: Vec<_> = source
        .imported
        .layer_definitions
        .iter()
        .enumerate()
        .filter(|(_, l)| l.layer_function == LayerFunction::Soldermask)
        .collect();
    par_into_map(layers, |(li, l)| collect_mask_layer(source, li, l))
        .into_iter()
        .collect()
}

fn link_lands(
    drilled: Vec<Option<FeatureOccurrenceId>>,
    land_indices: &HashMap<LandId, HoleLand>,
    physical_holes: &HashMap<FeatureOccurrenceId, PhysicalHole>,
) -> Result<Vec<Vec<HoleLand>>> {
    drilled.into_iter().map(|own| {
        let Some(id) = own else { return Ok(Vec::new()); };
        let ph = physical_holes.get(&id).context("DFM hole is missing from the canonical physical view")?;
        let mut links = Vec::new();
        for rel in &ph.lands {
            match &rel.land {
                Association::Resolved(land) if land.0.layout == id.layout => links.push(*land_indices.get(land).context("resolved physical land is missing from the DFM copper pool")?),
                Association::Resolved(_) | Association::Unresolved => {}
                Association::Ambiguous(c) => bail!("drilled feature has an ambiguous physical-land association ({} candidates)", c.len()),
                Association::Conflicting(c) => bail!("drilled feature has conflicting physical-land evidence ({} candidates)", c.len()),
            }
        }
        Ok(links)
    }).collect()
}

fn intentional_npth_lands(
    imported: &ipc::Design,
    holes: &[Hole],
    copper_layers: &[CopperLayer],
) -> Vec<Vec<HoleLand>> {
    let doc = &imported.geometry;
    let npth: HashSet<_> = holes
        .iter()
        .filter(|h| h.class == HoleClass::Npth && h.branch.is_none())
        .filter_map(|h| Some((h.step, h.padstack?)))
        .collect();
    let mut instances = HashMap::<(Option<Symbol>, Symbol), Vec<(Point, Symbol)>>::new();
    for f in &doc.features {
        let Some(ps) = (f.kind == FeatureKind::Padstack)
            .then_some(f.padstack_ref)
            .flatten()
            .filter(|&p| npth.contains(&(f.source_step_ref, p)))
        else {
            continue;
        };
        for pin in f.pin_refs.slice(&doc.pin_refs) {
            if let Some(comp) = pin.component_ref {
                instances
                    .entry((f.source_step_ref, ps))
                    .or_default()
                    .push((f.center, comp));
            }
        }
    }
    let mut out = Vec::with_capacity(holes.len());
    for hole in holes {
        let mut found = Vec::new();
        if hole.class != HoleClass::Npth || hole.branch.is_some() {
            out.push(found);
            continue;
        }
        let mut comps: Vec<_> = hole
            .padstack
            .and_then(|p| instances.get(&(hole.step, p)))
            .into_iter()
            .flatten()
            .filter(|(c, _)| c.distance_to(hole.center) <= tol::REGION_MM)
            .map(|&(_, comp)| comp)
            .collect();
        comps.sort_unstable_by_key(|c| imported.resolve(*c));
        comps.dedup();
        let owner = match (hole.padstack, &comps[..]) {
            (Some(_), [comp]) => Some(*comp),
            (Some(_), _) => {
                out.push(found);
                continue;
            }
            (None, _) => None,
        };
        let r = hole.diameter_mm / 2.0;
        for (ci, layer) in copper_layers.iter().enumerate() {
            if !hole.drill_span.contains_copper(ci) {
                continue;
            }
            for (li, land) in layer.lands.iter().enumerate() {
                let owns = match owner {
                    Some(c) => land.reference_designator == Some(c),
                    None => {
                        land.reference_designator.is_some()
                            && land.center.distance_to(hole.center) <= tol::REGION_MM
                    }
                };
                if land.step == hole.step
                    && owns
                    && land
                        .image
                        .as_ref()
                        .is_some_and(|img| holds_disk(img, hole.center, r))
                {
                    found.push((ci as u32, li as u32));
                }
            }
        }
        out.push(found);
    }
    out
}

pub(super) fn filled_outline(image: &ContourSet) -> ContourSet {
    ContourSet::from_regularized(
        image
            .rings
            .iter()
            .filter(|r| ring_signed_area(r) > 0.0)
            .cloned()
            .collect(),
        image.resolution,
        image.uncertainty_mm,
    )
}

fn holds_disk(image: &ContourSet, center: Point, radius_mm: f64) -> bool {
    let filled = filled_outline(image);
    let bores_ok = image
        .rings
        .iter()
        .filter(|r| ring_signed_area(r) < 0.0)
        .all(|ring| {
            if ring_edges(ring).all(|(a, b)| {
                pcb_ir::geom::dist::point_segment(center, a, b).0 <= radius_mm + tol::REGION_MM
            }) {
                return true;
            }
            let op = ContourSet::from_regularized(
                vec![ring.iter().rev().copied().collect()],
                image.resolution,
                image.uncertainty_mm,
            );
            !op.contains_point(center)
                && op
                    .prepare_query()
                    .nearest_within(center, radius_mm + tol::REGION_MM)
                    .is_none()
        });
    bores_ok
        && filled.contains_point(center)
        && filled
            .prepare_query()
            .nearest_within(center, radius_mm - tol::REGION_MM)
            .is_none()
}

fn collect_scores(source: Source<'_>) -> Result<Vec<Score>> {
    let imported = source.imported;
    let mut scores = Vec::new();
    for (li, layer) in imported
        .layer_definitions
        .iter()
        .enumerate()
        .filter(|(_, l)| matches!(l.layer_function, LayerFunction::VCut | LayerFunction::Score))
    {
        let doc = source.layer_of(li, &|occ| occ == source.root)?;
        let name = imported.resolve(layer.name);
        scores.extend(
            pcb_ir::dialects::ipc::relief::vscore_feature_lines_for(&doc)
                .into_iter()
                .map(|(fi, line)| Score {
                    start: line.start,
                    end: line.end,
                    layer: layer_ref(name, layer.layer_function, None),
                    provenance: feature_provenance(source, name, &doc.features[fi]),
                }),
        );
    }
    Ok(scores)
}

fn collect_board_outlines(source: Source<'_>, step: u32) -> Result<Vec<BoardOutline>> {
    let (imported, resolution) = (source.imported, source.resolution);
    let layout = &imported.geometry;
    let def = &layout.layout.steps[step as usize];
    let mut out = Vec::new();
    for profile in def.profiles.slice(&layout.profiles) {
        let mut native = layout.transformed_path_contours(profile.outer_path, Affine2::IDENTITY);
        let outer_count = native.len();
        for cutout in profile.cutouts.slice(&layout.profile_cutouts) {
            native.extend(layout.transformed_path_contours(cutout.path, Affine2::IDENTITY));
        }
        let region =
            ContourSet::from_filled_contours(&native[..outer_count], resolution)?.difference(
                &ContourSet::from_filled_contours(&native[outer_count..], resolution)?,
            )?;
        if !region.is_empty() {
            out.push(BoardOutline {
                name: imported.resolve(def.source_step_ref).to_owned(),
                kind: def.kind,
                bbox: region.bbox,
                boundary: region.prepare_query(),
                region,
            });
        }
    }
    Ok(out)
}

fn collect_board_arrays(source: Source<'_>) -> Result<Vec<BoardArray>> {
    let (imported, resolution) = (source.imported, source.resolution);
    let layout = &imported.geometry;
    let own = match source.root {
        LayoutOccurrenceId::Root => None,
        LayoutOccurrenceId::Instance(i) => Some(i),
    };
    let frame_from_scope = own
        .map(|i| layout.layout.instances[i as usize].transform)
        .unwrap_or(Affine2::IDENTITY)
        .inverse()
        .context("layout occurrence has a singular placement")?;
    let mut arrays = Vec::new();
    for (idx, inst) in layout.layout.instances.iter().enumerate() {
        let step = &layout.layout.steps[inst.child_step as usize];
        let mut ch = layout
            .layout
            .instances
            .iter()
            .filter(|c| c.parent_instance == Some(idx as u32));
        let wraps_single = matches!((ch.next(), ch.next()), (Some(only), None) if layout.layout.steps[only.child_step as usize].kind == LayoutStepKind::Board);
        if inst.parent_instance != own || step.kind != LayoutStepKind::Panel || wraps_single {
            continue;
        }
        let placement = frame_from_scope.concat(inst.transform);
        let contours: Vec<_> = step
            .profiles
            .slice(&layout.profiles)
            .iter()
            .flat_map(|p| layout.transformed_path_contours(p.outer_path, placement))
            .collect();
        let region = ContourSet::from_filled_contours(&contours, resolution)?;
        if !region.is_empty() {
            arrays.push(BoardArray {
                name: imported.resolve(step.source_step_ref).to_owned(),
                instance_index: idx as u32,
                region,
            });
        }
    }
    Ok(arrays)
}

pub(super) fn layer_ref(
    name: &str,
    function: LayerFunction,
    side: Option<&'static str>,
) -> LayerRef {
    LayerRef {
        name: name.to_owned(),
        function: function.as_str().to_owned(),
        side,
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{self, import};
    use super::*;

    fn root(imported: &ipc::Design, scope: ArtworkScope) -> Source<'_> {
        Source {
            imported,
            scope,
            root: LayoutOccurrenceId::Root,
            resolution: Resolution::default(),
            conductor_limit_mm: 0.0,
            web_context_mm: 0.0,
            supported_spans: [true; 2],
        }
    }

    #[test]
    fn mask_owners_preserve_composed_openings_and_repeat_identity() {
        let resolution = Resolution::default();

        let rectangle = |polarity, min, max| {
            format!(
                r#"<Set polarity="{polarity}"><Features><UserSpecial><Contour><Polygon>
                <PolyBegin x="{min}" y="{min}"/>
                <PolyStepSegment x="{max}" y="{min}"/>
                <PolyStepSegment x="{max}" y="{max}"/>
                <PolyStepSegment x="{min}" y="{max}"/>
            </Polygon></Contour></UserSpecial></Features></Set>"#
            )
        };
        let source = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="FABRICATION"/>
    <StepRef name="panel"/><LayerRef name="F.Mask"/>
  </Content>
  <Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="F.Mask" layerFunction="SOLDERMASK" side="TOP" polarity="POSITIVE"/>
    <Step name="board" type="BOARD">
      <LayerFeature layerRef="F.Mask">{}{}{}</LayerFeature>
    </Step>
    <Step name="panel" type="PALLET">
      <StepRepeat stepRef="board" x="10" y="20" nx="2" ny="1" dx="10" dy="0"/>
    </Step>
  </CadData></Ecad>
</IPC-2581>"#,
            rectangle("POSITIVE", 0.0, 4.0),
            rectangle("NEGATIVE", 1.0, 3.0),
            rectangle("POSITIVE", 1.8, 2.2),
        );
        let imported = import(&source);
        let document = imported
            .materialize_layer(
                imported.layer_id("F.Mask").unwrap(),
                ArtworkScope::ArrayFlattened,
            )
            .unwrap();
        let previous = document
            .into_layer_image(
                0,
                LayerRole::Soldermask,
                pcb_ir::dialects::Side::None,
                resolution,
            )
            .unwrap();
        // The repeats stand 6 mm apart: within this reach, all of both is held.
        let source = Source {
            web_context_mm: 10.0,
            ..root(&imported, ArtworkScope::ArrayFlattened)
        };
        let layer = collect_mask_layers(source).unwrap().remove(0);
        assert_eq!(
            layer.image.rings, previous.rings,
            "source attribution must not change the measured image"
        );
        assert_eq!(layer.owners.len(), 2);
        let mut instances = HashSet::new();
        for (owner, x) in layer.owners.iter().zip([10.0, 20.0]) {
            assert_eq!(owner.step.map(|step| imported.resolve(step)), Some("board"));
            assert!(instances.insert(owner.instance_index.unwrap()));
            assert!(owner.image.contains_point(Point::new(x + 0.5, 20.5)));
            assert!(
                !owner.image.contains_point(Point::new(x + 1.5, 21.5)),
                "clear set removes the opening"
            );
            assert!(
                owner.image.contains_point(Point::new(x + 2.0, 22.0)),
                "later positive set repaints the opening"
            );
            assert!(
                owner.image.bbox.max.x < x + 5.0,
                "owners do not absorb neighboring repeats"
            );
        }
    }

    #[test]
    fn a_design_holds_the_placed_openings_that_chain_to_another_placement() {
        let resolution = Resolution::default();
        // Four openings across a 10 mm board: one 0.02 mm from each side
        // edge, one 0.05 mm before the right one, and one alone in the middle.
        let openings = [(0.02, 1.0), (4.0, 5.0), (8.0, 8.85), (8.9, 9.98)]
            .map(|(x0, x1)| {
                format!(
                    r#"<Set polarity="POSITIVE"><Features><Contour><Polygon><PolyBegin x="{x0}" y="2"/><PolyStepSegment x="{x1}" y="2"/><PolyStepSegment x="{x1}" y="8"/><PolyStepSegment x="{x0}" y="8"/><PolyStepSegment x="{x0}" y="2"/></Polygon></Contour></Features></Set>"#
                )
            })
            .concat();
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="panel"/><LayerRef name="F.Mask"/></Content>
  <Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="F.Mask" layerFunction="SOLDERMASK" side="TOP" polarity="POSITIVE"/>
    <Step name="board" type="BOARD"><Datum x="0" y="0"/>
      <LayerFeature layerRef="F.Mask">{openings}</LayerFeature>
    </Step>
    <Step name="panel" type="PALLET"><Datum x="0" y="0"/>
      <StepRepeat stepRef="board" x="0" y="0" nx="2" ny="1" dx="10" dy="0" angle="0" mirror="false"/>
    </Step>
  </CadData></Ecad>
</IPC-2581>"#
        );
        let imported = import(&xml);
        let source = Source {
            web_context_mm: thin_gaps_reach_mm(0.1, resolution),
            ..root(&imported, ArtworkScope::ArrayFlattened)
        };
        let layer = collect_mask_layers(source).unwrap().remove(0);
        // The first board's right opening faces the second board's left one,
        // and the opening before it chains to it. Every other web is walled
        // by one board alone.
        let mut held = layer
            .image
            .connected_components()
            .iter()
            .map(|opening| (opening.bbox.min.x, opening.bbox.max.x))
            .collect::<Vec<_>>();
        held.sort_by(|left, right| left.0.total_cmp(&right.0));
        assert_eq!(held, [(8.0, 8.85), (8.9, 9.98), (10.02, 11.0)]);
        let owned = |instance: u32| {
            let mut owners = layer.owners.iter();
            let owner = owners.find(|owner| owner.instance_index == Some(instance));
            owner.unwrap().image.connected_components().len()
        };
        assert_eq!((layer.owners.len(), owned(0), owned(1)), (2, 2, 1));
    }

    /// Three 10 mm boards placed `pitch` apart, whose net EDGE reaches
    /// 0.02 mm from both side edges and whose net INNER stays 4 mm inside.
    fn edge_panel(pitch: f64) -> String {
        let rectangle = |x0: f64, x1: f64| {
            format!(
                r#"<Features><Contour><Polygon><PolyBegin x="{x0}" y="2"/><PolyStepSegment x="{x1}" y="2"/><PolyStepSegment x="{x1}" y="8"/><PolyStepSegment x="{x0}" y="8"/><PolyStepSegment x="{x0}" y="2"/></Polygon></Contour></Features>"#
            )
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="panel"/><LayerRef name="TOP"/></Content>
  <Ecad><CadHeader units="MILLIMETER"/><CadData>
    <Layer name="TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
    <Step name="board" type="BOARD"><Datum x="0" y="0"/>
      <LayerFeature layerRef="TOP">
        <Set net="EDGE" polarity="POSITIVE">{}</Set>
        <Set net="INNER" polarity="POSITIVE">{}</Set>
        <Set net="EDGE" polarity="POSITIVE">{}</Set>
      </LayerFeature>
    </Step>
    <Step name="panel" type="PALLET"><Datum x="0" y="0"/>
      <StepRepeat stepRef="board" x="0" y="0" nx="3" ny="1" dx="{pitch}" dy="0" angle="0" mirror="false"/>
    </Step>
  </CadData></Ecad>
</IPC-2581>"#,
            rectangle(0.02, 3.0),
            rectangle(4.0, 6.0),
            rectangle(7.0, 9.98),
        )
    }

    #[test]
    fn a_layer_leaves_out_the_occurrences_beyond_reach_of_all_outside_them() {
        let imported = import(&edge_panel(12.0));
        let source = root(&imported, ArtworkScope::ArrayFlattened);
        let top = imported.layer_id("TOP").unwrap().0 as usize;
        let held = |reach_mm: f64, others: &[(BBox, Option<u32>)]| {
            let document = source.layer_within(top, reach_mm, others).unwrap();
            let features = document.features.iter();
            features
                .map(|feature| feature.source_instance.unwrap())
                .collect::<std::collections::BTreeSet<_>>()
        };
        // The boards' copper stands 2.04 mm apart.
        assert!(held(2.0, &[]).is_empty());
        assert_eq!(held(2.1, &[]).into_iter().collect::<Vec<_>>(), [0, 1, 2]);
        // Something of the panel's own 0.07 mm past the last board's copper.
        let own = BBox::new(Point::new(34.05, 4.0), Point::new(35.0, 5.0));
        assert_eq!(
            held(0.1, &[(own, None)]).into_iter().collect::<Vec<_>>(),
            [2]
        );
        assert!(held(0.05, &[(own, None)]).is_empty());
    }

    #[test]
    fn a_design_holds_the_placed_conductors_within_reach_and_counts_them_all() {
        let resolution = Resolution::default();
        let imported = import(&edge_panel(10.0));
        let frames = |limit: &str| {
            let rules = fixtures::rules(&fixtures::pdk(&format!(
                "[[rules.copper.clearance]]\nid = \"copper\"\nlimit = {{ minimum = \"{limit}\" }}"
            )));
            Design::frames(&imported, ArtworkScope::ArrayFlattened, &rules, resolution).unwrap()
        };
        let (near, all) = (frames("0.1 mm"), frames("1000 mm"));
        let held = |designs: &[Design<'_>]| {
            designs[0].copper_layers[0]
                .conductors
                .iter()
                .map(|conductor| imported.resolve(conductor.id.net().unwrap()).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(held(&near), ["EDGE", "EDGE", "EDGE"]);
        assert_eq!(
            held(&all),
            ["EDGE", "INNER", "EDGE", "INNER", "EDGE", "INNER"]
        );

        // A held conductor is composed as it would be among all the others.
        let everything = &all[0].copper_layers[0];
        for conductor in &near[0].copper_layers[0].conductors {
            let same = everything
                .conductors
                .iter()
                .find(|other| other.id == conductor.id);
            assert_eq!(same.unwrap().image.rings, conductor.image.rings);
        }

        // Pairs are counted over every placed conductor, held or not.
        let pieces = |conductor: &CopperConductor| {
            let rings = conductor.image.rings.iter();
            rings.filter(|ring| ring_signed_area(ring) > 0.0).count()
        };
        let pairs = everything
            .conductors
            .iter()
            .enumerate()
            .flat_map(|(index, left)| {
                let later = everything.conductors[index + 1..].iter();
                later.map(move |right| (left, right))
            })
            .filter(|(left, right)| spans(left.branch, right.branch))
            .map(|(left, right)| pieces(left) * pieces(right))
            .sum::<usize>();
        assert_eq!(pairs, 27);
        for designs in [&near, &all] {
            assert_eq!(designs[0].copper_layers[0].piece_pairs, pairs);
            assert_eq!(designs[1].copper_layers[0].piece_pairs, 2);
        }
    }

    fn slot_fixture(shape: &str) -> ipc::Design {
        import(&format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="owner">
    <FunctionMode mode="FABRICATION"/>
    <StepRef name="board"/>
    <LayerRef name="ROUT"/>
  </Content>
  <Ecad>
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="ROUT" layerFunction="ROUT" side="ALL" polarity="POSITIVE"/>
      <Step name="board" type="BOARD">
        <LayerFeature layerRef="ROUT">
          <Set>
            <SlotCavity name="S1" platingStatus="PLATED" plusTol="0" minusTol="0">
              {shape}
            </SlotCavity>
          </Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>"#
        ))
    }

    #[test]
    fn slot_width_is_stated_when_given_and_measured_otherwise() {
        let oval = slot_fixture(
            r#"<Location x="10" y="20"/>
              <Oval width="1.8" height="0.6"/>"#,
        );
        let (_, slots, _) = collect_drilled(root(&oval, ArtworkScope::Board), None).unwrap();
        assert_eq!(slots.len(), 1);
        let widths = collect_slot_widths(&slots).unwrap();
        let stated = widths[0].as_ref().unwrap().width;
        assert!((stated.mm - 0.6).abs() < 1e-9);
        assert_eq!(stated.uncertainty_mm, 0.0, "a stated width is exact");
        assert!(
            slot_width(Some(0.9), stated).is_err(),
            "a stated width must match the outline"
        );

        let outline = slot_fixture(
            r#"<Outline>
                <Polygon>
                  <PolyBegin x="10" y="20"/>
                  <PolyStepSegment x="10.6" y="20"/>
                  <PolyStepSegment x="10.6" y="21.8"/>
                  <PolyStepSegment x="10" y="21.8"/>
                  <PolyStepSegment x="10" y="20"/>
                </Polygon>
                <LineDesc lineWidth="0" lineEnd="ROUND"/>
              </Outline>"#,
        );
        let (_, slots, _) = collect_drilled(root(&outline, ArtworkScope::Board), None).unwrap();
        assert_eq!(slots.len(), 1);
        let widths = collect_slot_widths(&slots).unwrap();
        let width = widths[0].as_ref().unwrap().width;
        assert!(
            (width.mm - 0.6).abs() < 1e-8,
            "measured width was {}",
            width.mm
        );
        assert!(
            width.uncertainty_mm > 0.0,
            "a measured outline carries uncertainty"
        );
    }
}
