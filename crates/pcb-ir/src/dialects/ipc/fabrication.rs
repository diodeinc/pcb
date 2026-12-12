//! A design's board-array fabrication profile: its V-score lines, and the
//! holes and pads on them that relief routing must expose.

use anyhow::{Context, Result, bail};
use ipc2581::Symbol;
use ipc2581::types::LayerFunction;

use crate::dialects::ipc::lower::layout_fabrication_profile;
use crate::dialects::ipc::relief::{
    DEFAULT_RELIEF_TOLERANCE_MM, DEFAULT_SCORE_ALIGNMENT_TOLERANCE_MM, VScoreLine,
    VScoreReliefDebug, vscore_lines_for,
};
use crate::dialects::ipc::{
    ArtworkScope, BoardArrayFabricationProfile, Design, Document, Feature, FeatureBucket,
    FeatureDomain, FeatureKind, LayerId, PlatingKind, is_copper,
};
use crate::geom::dfm::BBoxIndex;
use crate::geom::{BBox, ContourBuf, ContourSet, Point, Polarity, Resolution};

/// V-score centerlines per scoring layer (`VCut` and `Score` functions) for
/// the given artwork scope.
pub fn vscore_lines(
    imported: &Design,
    scope: ArtworkScope,
) -> Result<Vec<(Symbol, LayerFunction, VScoreLine)>> {
    let mut lines = Vec::new();
    for (layer_index, source_layer) in
        imported
            .layer_definitions
            .iter()
            .enumerate()
            .filter(|(_, layer)| {
                matches!(
                    layer.layer_function,
                    LayerFunction::VCut | LayerFunction::Score
                )
            })
    {
        let layer_name = imported.resolve(source_layer.name);
        let doc = imported
            .materialize_layer(LayerId(layer_index as u32), scope)
            .with_context(|| format!("failed to extract IPC-2581 V-score layer '{layer_name}'"))?;
        lines.extend(
            vscore_lines_for(&doc)
                .into_iter()
                .map(|line| (source_layer.name, source_layer.layer_function, line)),
        );
    }
    Ok(lines)
}

/// The V-score centerlines of the whole array.
pub fn board_array_vscore_lines(imported: &Design) -> Result<Vec<VScoreLine>> {
    Ok(vscore_lines(imported, ArtworkScope::ArrayFlattened)?
        .into_iter()
        .map(|(_, _, line)| line)
        .collect())
}

impl Design {
    /// Compose the root stock with this design's own score lines and cutouts.
    pub fn array_fabrication_profile(
        &self,
        resolution: Resolution,
    ) -> Result<BoardArrayFabricationProfile> {
        board_array_fabrication_profile(
            self,
            &self.geometry,
            &board_array_vscore_lines(self)?,
            resolution,
        )
    }
}

/// The outline and material removal of `layout`'s board array, relieved
/// where `score_lines` cross the design's holes and slots.
pub fn board_array_fabrication_profile(
    imported: &Design,
    layout: &Document,
    score_lines: &[VScoreLine],
    resolution: Resolution,
) -> Result<BoardArrayFabricationProfile> {
    let (profile, _) = fabrication_profile(imported, layout, score_lines, resolution, false)?;
    Ok(profile)
}

/// [`board_array_fabrication_profile`] with each relief's construction
/// geometry.
pub fn board_array_fabrication_profile_with_debug(
    imported: &Design,
    layout: &Document,
    score_lines: &[VScoreLine],
    resolution: Resolution,
) -> Result<(BoardArrayFabricationProfile, VScoreReliefDebug)> {
    fabrication_profile(imported, layout, score_lines, resolution, true)
}

fn fabrication_profile(
    imported: &Design,
    layout: &Document,
    score_lines: &[VScoreLine],
    resolution: Resolution,
    debug: bool,
) -> Result<(BoardArrayFabricationProfile, VScoreReliefDebug)> {
    let score_blockers = score_blockers(imported, score_lines, resolution)?;
    Ok(layout_fabrication_profile(
        layout,
        score_lines,
        score_blockers,
        debug,
        resolution,
    )?)
}

/// What must be exposed along a scored board edge: the aperture of each
/// non-plated hole or slot a score line crosses, and the pad envelope of
/// each plated one. Only material outside the finished board is sacrificial;
/// these never authorize inward cuts.
fn score_blockers(
    imported: &Design,
    score_lines: &[VScoreLine],
    resolution: Resolution,
) -> Result<Vec<ContourBuf>> {
    if score_lines.is_empty() {
        return Ok(Vec::new());
    }

    let resolution = resolution.with_tolerance(DEFAULT_RELIEF_TOLERANCE_MM);
    let (cutouts, envelopes) = collect_relief_feature_candidates(imported)?;
    let strips = score_lines
        .iter()
        .map(|line| score_line_strip(*line, resolution))
        .collect::<Vec<_>>();
    // Regions are prepared only near a score line: on a dense panel almost
    // every hole is nowhere near one.
    let mut crossing = Vec::new();
    for cutout in prepare_candidates(cutouts, resolution, |cutout| {
        strips
            .iter()
            .any(|strip| cutout.bbox.intersects(strip.bbox))
    })? {
        if strips.iter().try_fold(false, |hit, strip| {
            Ok::<_, anyhow::Error>(hit || overlaps(&cutout.region, strip)?)
        })? {
            crossing.push(cutout);
        }
    }
    // Dense panels carry a pad envelope per hole per copper layer; indexed
    // bounds keep pairing them with the crossing cutouts linear.
    let crossing_index = BBoxIndex::new(crossing.iter().map(|cutout| cutout.bbox).collect());
    let envelopes = prepare_candidates(envelopes, resolution, |envelope| {
        !crossing_index.query(envelope.bbox).is_empty()
    })?;
    let envelope_index = BBoxIndex::new(envelopes.iter().map(|envelope| envelope.bbox).collect());
    // Every blocker joins one batched union: unioning them one at a time is
    // quadratic in the number of cutouts on dense panels.
    let mut blockers = Vec::new();
    for cutout in crossing {
        if plated_like(cutout.plating) {
            let mut matches = Vec::new();
            for envelope in envelope_index.query(cutout.bbox) {
                let envelope = &envelopes[envelope];
                if envelope.matches_cutout(&cutout)? {
                    matches.push(envelope.region.clone());
                }
            }
            if matches.is_empty() {
                bail!(
                    "plated edge cutout at [{:.3}, {:.3}]..[{:.3}, {:.3}] has no matching pad envelope for V-score relief generation",
                    cutout.bbox.min.x,
                    cutout.bbox.min.y,
                    cutout.bbox.max.x,
                    cutout.bbox.max.y
                );
            }
            blockers.extend(matches);
        } else {
            blockers.push(cutout.region);
        }
    }
    Ok(ContourSet::union_all(resolution, blockers)?.to_contours())
}

fn collect_relief_feature_candidates(
    imported: &Design,
) -> Result<(Vec<ReliefFeatureCandidate>, Vec<ReliefFeatureCandidate>)> {
    let mut cutouts = Vec::new();
    let mut envelopes = Vec::new();

    for (layer_index, layer) in imported
        .layer_definitions
        .iter()
        .enumerate()
        .filter(|(_, layer)| relief_feature_layer(layer.layer_function))
    {
        let layer_name = imported.resolve(layer.name);
        let doc = imported
            .materialize_layer(LayerId(layer_index as u32), ArtworkScope::ArrayFlattened)
            .with_context(|| format!("failed to extract IPC-2581 layer '{layer_name}'"))?;
        for feature in &doc.features {
            if is_through_cutout(feature) {
                cutouts.push(ReliefFeatureCandidate::new(&doc, feature));
            } else if is_pad_envelope(feature) {
                envelopes.push(ReliefFeatureCandidate::new(&doc, feature));
            }
        }
    }

    Ok((cutouts, envelopes))
}

/// Prepare the region of every candidate `keep` selects.
fn prepare_candidates(
    candidates: Vec<ReliefFeatureCandidate>,
    resolution: Resolution,
    keep: impl Fn(&ReliefFeatureCandidate) -> bool,
) -> Result<Vec<ReliefRegion>> {
    candidates
        .into_iter()
        .filter(keep)
        .map(|candidate| candidate.prepare(resolution))
        .collect()
}

/// A through cutout or pad envelope as its source contours.
#[derive(Debug, Clone)]
struct ReliefFeatureCandidate {
    contours: Vec<ContourBuf>,
    bbox: BBox,
    plating: PlatingKind,
    padstack_ref: Option<Symbol>,
    net: Option<Symbol>,
}

/// A candidate with its region prepared.
#[derive(Debug, Clone)]
struct ReliefRegion {
    region: ContourSet,
    bbox: BBox,
    plating: PlatingKind,
    padstack_ref: Option<Symbol>,
    net: Option<Symbol>,
}

impl ReliefFeatureCandidate {
    fn new(doc: &Document, feature: &Feature) -> Self {
        Self {
            contours: doc.placed_feature_contours(feature),
            bbox: feature.bbox,
            plating: feature.intent.plating,
            padstack_ref: feature.padstack_ref,
            net: feature.net,
        }
    }

    fn prepare(self, resolution: Resolution) -> Result<ReliefRegion> {
        Ok(ReliefRegion {
            region: ContourSet::from_filled_contours(&self.contours, resolution)?,
            bbox: self.bbox,
            plating: self.plating,
            padstack_ref: self.padstack_ref,
            net: self.net,
        })
    }
}

impl ReliefRegion {
    /// Whether this pad envelope belongs to `cutout`: same net when both are
    /// known, the same padstack, or overlapping copper.
    fn matches_cutout(&self, cutout: &ReliefRegion) -> Result<bool> {
        if !self.bbox.intersects(cutout.bbox) {
            return Ok(false);
        }
        if let (Some(envelope_net), Some(cutout_net)) = (self.net, cutout.net)
            && envelope_net != cutout_net
        {
            return Ok(false);
        }
        if let (Some(envelope_padstack), Some(cutout_padstack)) =
            (self.padstack_ref, cutout.padstack_ref)
            && envelope_padstack == cutout_padstack
        {
            return Ok(true);
        }
        overlaps(&self.region, &cutout.region)
    }
}

fn overlaps(region: &ContourSet, other: &ContourSet) -> Result<bool> {
    Ok(!region.intersection(other)?.is_empty())
}

fn relief_feature_layer(layer_function: LayerFunction) -> bool {
    matches!(layer_function, LayerFunction::Drill | LayerFunction::Rout)
        || is_copper(layer_function)
}

fn is_through_cutout(feature: &Feature) -> bool {
    matches!(feature.kind, FeatureKind::Hole | FeatureKind::Slot)
        && feature.bucket == FeatureBucket::Cutout
        && matches!(
            feature.intent.plating,
            PlatingKind::Plated
                | PlatingKind::NonPlated
                | PlatingKind::Via
                | PlatingKind::ViaCapped
        )
}

fn is_pad_envelope(feature: &Feature) -> bool {
    feature.kind == FeatureKind::Padstack
        && feature.polarity == Polarity::Dark
        && feature.intent.domain == FeatureDomain::Copper
}

fn plated_like(plating: PlatingKind) -> bool {
    matches!(
        plating,
        PlatingKind::Plated | PlatingKind::Via | PlatingKind::ViaCapped
    )
}

fn score_line_strip(line: VScoreLine, resolution: Resolution) -> ContourSet {
    let width = DEFAULT_SCORE_ALIGNMENT_TOLERANCE_MM.max(line.width / 2.0);
    let bbox = BBox {
        min: Point::new(
            line.start.x.min(line.end.x) - width,
            line.start.y.min(line.end.y) - width,
        ),
        max: Point::new(
            line.start.x.max(line.end.x) + width,
            line.start.y.max(line.end.y) + width,
        ),
    };
    ContourSet::rectangle(bbox, resolution)
}
