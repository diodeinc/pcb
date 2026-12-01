use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use pcb_ir::geom::dfm::{
    BBoxIndex, ThinPiece, circular_region, thin_features, thin_features_with_boundary, thin_gaps,
};
use pcb_ir::geom::region::ring_edges;
use pcb_ir::geom::{BBox, ContourSet, Point, PreparedRegion, Resolution, tol};

use super::drilled_board_edge_clearance::slot_evidence;
use super::{Evaluation, Measured, MeasuredSite, slot_subject, slots_of_plating, violates};
use crate::commands::dfm::design::{
    CopperConductor, CopperLayer, Design, MaskLayer, MaskOwner, spans,
};
use crate::commands::dfm::pdk::SlotPlating;
use crate::commands::dfm::report::{Evidence, LayerRef, MeasurementKind, SourceLocator, Subject};
use crate::commands::dfm::rules::{Conditions, CopperUse};
use crate::commands::dfm::{par_into_map, par_map};

pub(crate) struct LayerThin {
    pieces: Vec<ThinPiece>,
    survivors: Option<Survivors>,
}

pub(crate) type ThinCopperCache = Mutex<HashMap<(usize, u64), Arc<Result<LayerThin, String>>>>;

pub(super) fn canonical_layer(design: &Design, layer: &CopperLayer) -> usize {
    design
        .copper_layers
        .iter()
        .position(|c| c.image.same_representation(&layer.image))
        .unwrap_or(0)
}

pub(super) fn cached_layer_thin(
    design: &Design,
    layer: &CopperLayer,
    limit_mm: f64,
) -> anyhow::Result<Arc<Result<LayerThin, String>>> {
    let key = (canonical_layer(design, layer), limit_mm.to_bits());
    let hit = design.thin_copper.lock().unwrap().get(&key).cloned();
    let entry = match hit {
        Some(e) => e,
        None => {
            // Compute outside the lock so nested Rayon work cannot deadlock.
            let res = (|| {
                let pieces =
                    thin_features_with_boundary(&layer.image, limit_mm, Some(&layer.boundary))?;
                let survivors = (!pieces.is_empty())
                    .then(|| Survivors::of(&layer.image, &pieces))
                    .transpose()?;
                Ok::<_, anyhow::Error>(LayerThin { pieces, survivors })
            })()
            .map_err(|e| format!("{e:#}"));
            Arc::clone(
                design
                    .thin_copper
                    .lock()
                    .unwrap()
                    .entry(key)
                    .or_insert_with(|| Arc::new(res)),
            )
        }
    };
    entry
        .as_ref()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(entry)
}

pub(super) fn copper_feature_width(
    limit_mm: f64,
    copper: CopperUse,
    conditions: &Conditions,
    design: &Design,
) -> anyhow::Result<Evaluation> {
    let mut groups: Vec<Vec<(usize, &CopperLayer)>> = Vec::new();
    for (i, layer) in design
        .copper_layers
        .iter()
        .enumerate()
        .filter(|(_, l)| conditions.applies_to_layer(l))
    {
        if copper == CopperUse::Text && !layer.conductors.iter().any(|c| c.id.is_text()) {
            continue;
        }
        match groups
            .iter_mut()
            .find(|g| g[0].1.image.same_representation(&layer.image))
        {
            Some(g) => g.push((i, layer)),
            None => groups.push(vec![(i, layer)]),
        }
    }
    let measure = |layer: &CopperLayer, pieces: &[ThinPiece], survivors: &Survivors| {
        let near = &layer.conductors_near;
        par_map(pieces, |piece| {
            let owner = unique_piece_owner(piece, &layer.conductors, near, design.resolution)?;
            if owner.is_some_and(|o| o.id.is_text()) != (copper == CopperUse::Text) {
                return Ok(None);
            }
            let mut measured = measured_piece(piece, limit_mm, &layer.layer, "copper_image")?;
            let consequence = survivors.consequence(&piece.candidate, design.resolution)?;
            for site in &mut measured.sites {
                let note = site.note.take().unwrap_or_default();
                site.note = Some(format!("{consequence} {note}"));
            }
            if let Some(o) = owner {
                measured.subjects[0].provenance =
                    copper_subject(design, o, &layer.layer).provenance;
            }
            for (geom, site) in piece.sites.iter().zip(&mut measured.sites) {
                let local_owner = match owner {
                    Some(o) => Some(o),
                    None => {
                        let win = ContourSet::rectangle(
                            geom.bbox.expand(limit_mm / 2.0),
                            piece.candidate.resolution,
                        );
                        let disk = circular_region(
                            geom.disk.center,
                            geom.disk.radius_mm,
                            design.resolution,
                        )?;
                        let local = piece.candidate.intersection(&win)?.union(&disk)?;
                        unique_copper_owner(&local, &layer.conductors, near)?
                    }
                };
                if let Some(o) = local_owner {
                    site.subjects = vec![copper_subject(design, o, &layer.layer)];
                }
            }
            Ok::<_, anyhow::Error>(Some(measured))
        })
        .into_iter()
        .collect::<anyhow::Result<Vec<_>>>()
    };
    let mut measured: Vec<_> = par_into_map(groups, |group| {
        let entry = cached_layer_thin(design, group[0].1, limit_mm)?;
        let cached = entry.as_ref().as_ref().unwrap();
        let Some(survivors) = cached.survivors.as_ref() else {
            return Ok(Vec::new());
        };
        group
            .into_iter()
            .map(|(i, l)| measure(l, &cached.pieces, survivors).map(|m| (i, m)))
            .collect::<anyhow::Result<Vec<_>>>()
    })
    .into_iter()
    .collect::<anyhow::Result<Vec<_>>>()?
    .into_iter()
    .flatten()
    .collect();
    measured.sort_unstable_by_key(|(i, _)| *i);
    let checked = design
        .copper_layers
        .iter()
        .filter(|l| conditions.applies_to_layer(l))
        .count();
    Ok(Evaluation {
        checked,
        measured: measured
            .into_iter()
            .flat_map(|(_, m)| m)
            .flatten()
            .collect(),
    })
}

pub(super) fn soldermask_web(limit_mm: f64, design: &Design) -> anyhow::Result<Evaluation> {
    let per_layer = par_map(&design.mask_layers, |layer: &MaskLayer| {
        let bounds: Vec<_> = layer
            .owners
            .iter()
            .map(|o| (o.image.bbox, o.image.prepare_query()))
            .collect();
        let mut out = Vec::new();
        for piece in thin_gaps(&layer.image, limit_mm)? {
            let mut m = measured_piece(&piece, limit_mm, &layer.layer, "soldermask_image")?;
            let (mut agg, mut one, mut placed, mut spanned) = (None, true, None, false);
            for (geom, site) in piece.sites.iter().zip(&mut m.sites) {
                let Some(owners) = wall_owners(&geom.walls, &bounds) else {
                    (one, spanned) = (false, true);
                    continue;
                };
                one &= owners.len() == 1 && agg.is_none_or(|o| owners[0] == o);
                agg = agg.or_else(|| owners.first().copied());
                for &i in &owners {
                    let b = layer.owners[i].branch;
                    spanned |= spans(b, *placed.get_or_insert(b));
                }
                site.subjects = owners
                    .into_iter()
                    .map(|i| mask_subject(design, &layer.owners[i], &layer.layer))
                    .collect();
            }
            if one && let Some(i) = agg {
                m.subjects[0].provenance =
                    mask_subject(design, &layer.owners[i], &layer.layer).provenance;
            }
            if spanned {
                out.push(m);
            }
        }
        Ok::<_, anyhow::Error>(out)
    });
    let measured = per_layer
        .into_iter()
        .collect::<anyhow::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    Ok(Evaluation {
        checked: design.mask_layers.len(),
        measured,
    })
}

struct Survivors {
    components: Vec<ContourSet>,
    boundaries: Vec<OnceLock<PreparedRegion>>,
    near: BBoxIndex,
}

impl Survivors {
    fn of(image: &ContourSet, pieces: &[ThinPiece]) -> anyhow::Result<Self> {
        let (mut rings, mut unc) = (Vec::new(), 0.0_f64);
        for p in pieces {
            rings.extend(p.candidate.rings.iter().cloned());
            unc = unc.max(p.candidate.uncertainty_mm);
        }
        let thin = ContourSet::from_regularized(rings, image.resolution, unc);
        let components = image.difference(&thin)?.connected_components();
        let near = BBoxIndex::new(components.iter().map(|c| c.bbox).collect());
        let boundaries = (0..components.len()).map(|_| OnceLock::new()).collect();
        Ok(Self {
            components,
            boundaries,
            near,
        })
    }

    fn consequence(
        &self,
        candidate: &ContourSet,
        resolution: Resolution,
    ) -> anyhow::Result<&'static str> {
        const LOST: &str = "Consequence: lost detail; this copper is a spur, an edge, or a whole feature too narrow to form.";
        let pad = 4.0 * resolution.tolerance_mm + tol::REGION_MM;
        let qpad = pad + candidate.uncertainty_mm + resolution.accuracy.max_error_mm();
        let touching: Vec<_> = self
            .near
            .query(candidate.bbox.expand(qpad))
            .into_iter()
            .filter(|&i| {
                let b = self.boundaries[i].get_or_init(|| self.components[i].prepare_query());
                candidate.rings.iter().filter(|r| !r.is_empty()).any(|r| {
                    b.contains_regular_point(Point::new(r[0][0], r[0][1]))
                        || ring_edges(r).any(|(s, e)| b.has_segment_within(s, e, qpad))
                })
            })
            .collect();
        if touching.is_empty() {
            return Ok(LOST);
        }
        let grown = candidate.disk_dilate(pad)?;
        let (mut comps, mut contacts) = (0, 0);
        for i in touching {
            let b = self.boundaries[i].get_or_init(|| self.components[i].prepare_query());
            let shared = grown.intersection_with_index(&self.components[i], b)?;
            if !shared.is_empty() {
                comps += 1;
                contacts += shared.connected_components().len();
            }
        }
        Ok(match (comps, contacts) {
            (2.., _) => {
                "Consequence: severed connection; losing this copper splits the copper it joins."
            }
            (1, 2..) => {
                "Consequence: narrowed conductor; the copper it joins keeps another path, but this neck still carries current, heat or signal."
            }
            _ => LOST,
        })
    }
}

fn measured_piece(
    piece: &ThinPiece,
    limit_mm: f64,
    layer: &LayerRef,
    kind: &'static str,
) -> anyhow::Result<Measured> {
    Ok(Measured {
        distance: piece.width,
        bbox: piece.bbox,
        layers: vec![layer.clone()],
        subjects: vec![Subject {
            role: "offender",
            kind,
            name: Some(layer.name.clone()),
            ..Subject::default()
        }],
        sites: piece_sites(piece, limit_mm, layer)?,
    })
}

fn unique_piece_owner<'a>(
    piece: &ThinPiece,
    owners: &'a [CopperConductor],
    near: &BBoxIndex,
    resolution: Resolution,
) -> anyhow::Result<Option<&'a CopperConductor>> {
    if piece.candidate.is_empty() {
        return Ok(None);
    }
    let eps = 2.0 * resolution.accuracy.max_error_mm() + tol::REGION_MM;
    let total = piece.sites.iter().fold(piece.candidate.bbox, |b, s| {
        b.union(BBox::from_point(s.disk.center).expand(s.disk.radius_mm + eps))
    });
    let candidates = near.query(total);
    if candidates.is_empty() {
        return Ok(None);
    }
    let (mut covering, mut ambiguous) = (None, false);
    for &i in &candidates {
        let (owner, b) = (&owners[i], owners[i].boundary());
        let side = if owner.image.bbox.intersects(piece.candidate.bbox) {
            piece.candidate.side_of(b)
        } else {
            Some(false)
        };
        match side {
            Some(true) if covering.is_none() => {
                covering = Some(i);
                continue;
            }
            Some(true) | None => {
                ambiguous = true;
                break;
            }
            Some(false) => {
                if piece.sites.iter().any(|s| {
                    let r = s.disk.radius_mm + eps;
                    owner
                        .image
                        .bbox
                        .intersects(BBox::from_point(s.disk.center).expand(r))
                        && (b.contains_regular_point(s.disk.center)
                            || b.nearest_within(s.disk.center, r).is_some())
                }) {
                    ambiguous = true;
                    break;
                }
            }
        }
    }
    if !ambiguous
        && let Some(i) = covering
        && piece
            .sites
            .iter()
            .all(|s| owners[i].boundary().contains_regular_point(s.disk.center))
    {
        return Ok(Some(&owners[i]));
    }
    let mut construction = piece.candidate.clone();
    for s in &piece.sites {
        construction.union_assign(&circular_region(
            s.disk.center,
            s.disk.radius_mm,
            resolution,
        )?)?;
    }
    unique_copper_owner(&construction, owners, near)
}

fn unique_copper_owner<'a>(
    region: &ContourSet,
    owners: &'a [CopperConductor],
    near: &BBoxIndex,
) -> anyhow::Result<Option<&'a CopperConductor>> {
    if region.is_empty() {
        return Ok(None);
    }
    let mut hits = Vec::new();
    for i in near.query(region.bbox) {
        let owner = &owners[i];
        let covered = match region.side_of(owner.boundary()) {
            Some(true) => true,
            Some(false) => continue,
            None => {
                let (inside, outside) = region
                    .intersection_and_difference_with_index(&owner.image, owner.boundary())?;
                if inside.is_empty() {
                    continue;
                }
                outside.is_empty()
            }
        };
        hits.push((owner, covered));
    }
    Ok(match hits.as_slice() {
        [(owner, true)] => Some(*owner),
        _ => None,
    })
}

fn owner_subject(
    design: &Design,
    role: &'static str,
    kind: &'static str,
    layer: &LayerRef,
    net: Option<ipc2581::Symbol>,
    step: Option<ipc2581::Symbol>,
    instance_index: Option<u32>,
) -> Subject {
    Subject {
        role,
        kind,
        name: Some(layer.name.clone()),
        net: design.resolve(net),
        provenance: Some(SourceLocator {
            step: design.resolve(step),
            layer: Some(layer.name.clone()),
            set_index: None,
            feature_index: None,
            instance_index,
        }),
        ..Subject::default()
    }
}

fn copper_subject(design: &Design, o: &CopperConductor, layer: &LayerRef) -> Subject {
    owner_subject(
        design,
        "offender",
        "copper_conductor",
        layer,
        o.id.net(),
        o.id.step,
        o.id.instance,
    )
}

fn mask_subject(design: &Design, o: &MaskOwner, layer: &LayerRef) -> Subject {
    owner_subject(
        design,
        "opening_boundary",
        "soldermask_opening",
        layer,
        None,
        o.step,
        o.instance_index,
    )
}

fn wall_owners(walls: &[(Point, Point)], bounds: &[(BBox, PreparedRegion)]) -> Option<Vec<usize>> {
    const EPS: f64 = 1e-6;
    if walls.is_empty() {
        return None;
    }
    let mut owners = Vec::new();
    for &(s, e) in walls {
        let bb = BBox::spanning(s, e).expand(EPS);
        let len = s.distance_to(e);
        let mut ivs: Vec<_> = bounds
            .iter()
            .enumerate()
            .filter(|(_, (ob, _))| bb.intersects(*ob))
            .flat_map(|(i, (_, b))| {
                b.segment_boundary_intervals(s, e, EPS)
                    .into_iter()
                    .map(move |(lo, hi)| (lo, hi, i))
            })
            .collect();
        if ivs.is_empty() {
            return None;
        }
        ivs.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        let mut covered = 0.0_f64;
        for (pos, &(lo, hi, owner)) in ivs.iter().enumerate() {
            if lo > covered + 1e-12
                || ivs[..pos].iter().any(|&(plo, phi, po)| {
                    po != owner && (len <= EPS || (hi.min(phi) - lo.max(plo)) * len > 4.0 * EPS)
                })
            {
                return None;
            }
            covered = covered.max(hi);
            owners.push(owner);
        }
        if covered < 1.0 - 1e-12 {
            return None;
        }
    }
    owners.sort_unstable();
    owners.dedup();
    Some(owners)
}

pub(super) fn slot_width(
    limit_mm: f64,
    plating: SlotPlating,
    design: &Design,
) -> anyhow::Result<Evaluation> {
    let measured = slots_of_plating(design, plating)
        .map(|(i, slot)| {
            let w = design.slot_widths[i]
                .as_ref()
                .expect("width pool measures every own slot");
            let sites = if !violates(&w.width, limit_mm) {
                Vec::new()
            } else if let Some(nom) = slot.nominal_width_mm {
                let c = w.disk.center;
                let dir = (w.disk.width.first - c) / (w.disk.width.first - c).length();
                let mut site = MeasuredSite::new(
                    w.width,
                    slot.bbox.union(BBox::from_point(c).expand(limit_mm / 2.0)),
                    vec![slot.layer.clone()],
                    vec![
                        slot_evidence(slot),
                        Evidence::circle("nominal_width_disk", c, nom),
                        Evidence::segment("nominal_width_dimension", c - dir * (nom / 2.0), c + dir * (nom / 2.0)),
                        Evidence::circle("required_width_disk", c, limit_mm),
                    ],
                    MeasurementKind::NominalWidth,
                );
                site.note = Some("The slot primitive declares this width; its materialized outline was checked for agreement.".to_owned());
                vec![site]
            } else {
                thin_features(&slot.outline, limit_mm)?
                    .iter()
                    .map(|p| piece_sites(p, limit_mm, &slot.layer))
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .into_iter()
                    .flatten()
                    .collect()
            };
            Ok::<_, anyhow::Error>(Measured {
                distance: w.width,
                bbox: slot.bbox,
                layers: vec![slot.layer.clone()],
                subjects: vec![slot_subject(design, slot, "offender")],
                sites,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(Evaluation {
        checked: measured.len(),
        measured,
    })
}

pub(super) fn piece_sites(
    piece: &ThinPiece,
    limit_mm: f64,
    layer: &LayerRef,
) -> anyhow::Result<Vec<MeasuredSite>> {
    piece
        .sites
        .iter()
        .map(|g| {
            let d = g.disk;
            let bbox = g.bbox.union(BBox::from_point(d.center).expand(limit_mm / 2.0));
            let cand = if bbox.contains_point(piece.candidate.bbox.min)
                && bbox.contains_point(piece.candidate.bbox.max)
            {
                piece.candidate.clone()
            } else {
                piece
                    .candidate
                    .intersection(&ContourSet::rectangle(bbox, piece.candidate.resolution))?
            };
            let mut ev = vec![
                Evidence::region("candidate_region", &cand),
                Evidence::circle("inscribed_width_disk", d.center, d.radius_mm * 2.0),
                Evidence::circle("required_width_disk", d.center, limit_mm),
            ];
            if !g.axis.is_empty() {
                ev.push(Evidence::path(
                    "verified_width_axis",
                    g.axis.iter().map(|p| p.iter().copied().map(Into::into).collect()).collect(),
                ));
            }
            if !g.walls.is_empty() {
                ev.push(Evidence::path(
                    "width_boundary",
                    g.walls.iter().map(|&(s, e)| vec![s.into(), e.into()]).collect(),
                ));
            }
            let mut site = MeasuredSite::new(
                d.width,
                bbox,
                vec![layer.clone()],
                ev,
                MeasurementKind::InscribedWidth,
            );
            site.note = Some("Width is the inscribed disk diameter. Candidate contours are context; highlighted axis portions are verified below the limit, including geometric uncertainty.".to_owned());
            Ok(site)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::dfm::design::{ConductorId, ConductorKind, conductor_index};
    use pcb_ir::geom::Resolution;

    fn unique_copper_owner<'a>(
        region: &ContourSet,
        owners: &'a [CopperConductor],
    ) -> anyhow::Result<Option<&'a CopperConductor>> {
        super::unique_copper_owner(region, owners, &conductor_index(owners))
    }

    fn rectangle(x0: f64, y0: f64, x1: f64, y1: f64) -> ContourSet {
        ContourSet::rectangle(
            BBox {
                min: Point::new(x0, y0),
                max: Point::new(x1, y1),
            },
            Resolution::default(),
        )
    }

    fn conductor(image: ContourSet, instance: u32) -> CopperConductor {
        CopperConductor {
            id: ConductorId {
                step: None,
                instance: Some(instance),
                kind: ConductorKind::Auxiliary(0),
            },
            branch: Some(instance),
            image,
            boundary: Default::default(),
        }
    }

    fn boundaries(images: &[ContourSet]) -> Vec<(BBox, PreparedRegion)> {
        images
            .iter()
            .map(|image| (image.bbox, image.prepare_query()))
            .collect()
    }

    #[test]
    fn copper_ownership_requires_unique_complete_material_coverage() {
        let candidate = rectangle(0.0, 0.0, 0.08, 2.0);
        let decoy = rectangle(-1.0, -1.0, 1.0, 3.0)
            .difference(&rectangle(-0.1, -0.1, 0.2, 2.1))
            .unwrap();
        let owners = [conductor(decoy, 8), conductor(candidate.clone(), 3)];
        assert_eq!(
            unique_copper_owner(&candidate, &owners)
                .unwrap()
                .unwrap()
                .id
                .instance,
            Some(3)
        );

        let split = [
            conductor(rectangle(0.0, 0.0, 0.04, 2.0), 3),
            conductor(rectangle(0.04, 0.0, 0.08, 2.0), 4),
        ];
        assert!(
            unique_copper_owner(&candidate, &split).unwrap().is_none(),
            "a connected image can span occurrences"
        );
        assert!(
            unique_copper_owner(&candidate, &split[..1])
                .unwrap()
                .is_none(),
            "one intersecting owner does not prove complete coverage"
        );
        let overlapping = [
            conductor(candidate.clone(), 3),
            conductor(candidate.clone(), 4),
        ];
        assert!(
            unique_copper_owner(&candidate, &overlapping)
                .unwrap()
                .is_none(),
            "coincident material remains ambiguous"
        );
    }

    #[test]
    fn web_wall_ownership_keeps_both_physical_occurrences() {
        let left = rectangle(0.0, 0.0, 1.0, 1.0);
        let right = rectangle(1.1, 0.0, 2.1, 1.0);
        let walls = [
            (Point::new(1.0, 0.2), Point::new(1.0, 0.8)),
            (Point::new(1.1, 0.2), Point::new(1.1, 0.8)),
        ];
        assert_eq!(
            wall_owners(&walls, &boundaries(&[left.union(&right).unwrap()])),
            Some(vec![0])
        );
        assert_eq!(
            wall_owners(&walls, &boundaries(&[left.clone(), right.clone()])),
            Some(vec![0, 1])
        );
        assert!(wall_owners(&walls, &boundaries(std::slice::from_ref(&left))).is_none());
        assert!(
            wall_owners(&walls, &boundaries(&[left.clone(), right, left])).is_none(),
            "duplicate ownership of one wall is ambiguous"
        );
    }

    #[test]
    fn wall_endpoints_do_not_prove_the_interior_span() {
        let incomplete = rectangle(0.0, 0.0, 1.0, 0.4)
            .union(&rectangle(0.0, 0.6, 1.0, 1.0))
            .unwrap();
        let walls = [(Point::new(1.0, 0.1), Point::new(1.0, 0.9))];
        assert!(wall_owners(&walls, &boundaries(&[incomplete])).is_none());
        let contiguous = [rectangle(0.0, 0.0, 1.0, 0.5), rectangle(0.0, 0.5, 1.0, 1.0)];
        assert_eq!(
            wall_owners(&walls, &boundaries(&contiguous)),
            Some(vec![0, 1])
        );
    }

    #[test]
    fn nominal_slot_display_retains_native_curves_and_the_checked_outline() {
        let imported = crate::commands::dfm::fixtures::import(
            r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
          <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/><LayerRef name="ROUT"/></Content>
          <Ecad><CadHeader units="MILLIMETER"/><CadData>
            <Layer name="ROUT" layerFunction="ROUT" side="ALL" polarity="POSITIVE"/>
            <Step name="board" type="BOARD"><LayerFeature layerRef="ROUT"><Set>
              <SlotCavity name="S1" platingStatus="PLATED" plusTol="0" minusTol="0">
                <Location x="10" y="20"/><Oval width="1.8" height="0.6"/>
              </SlotCavity>
            </Set></LayerFeature></Step>
          </CadData></Ecad>
        </IPC-2581>"#,
        );
        let rules = crate::commands::dfm::fixtures::rules(&crate::commands::dfm::fixtures::pdk(
            r#"[[rules.drilling.slot_width]]
id = "slot-width"
select = { plating = "plated" }
limit = { minimum = "0.8 mm" }"#,
        ));
        let design = Design::board(&imported, &rules, Resolution::default());
        let evaluation = slot_width(0.8, SlotPlating::Plated, &design).unwrap();
        assert_eq!(evaluation.measured.len(), 1);
        assert_eq!(
            slot_width(0.8, SlotPlating::Nonplated, &design)
                .unwrap()
                .checked,
            0
        );
        let site = &evaluation.measured[0].sites[0];
        assert!(matches!(
            site.measurement_kind,
            MeasurementKind::NominalWidth
        ));
        assert_eq!(site.distance.mm, 0.6);
        assert_eq!(site.distance.uncertainty_mm, 0.0);
        let slot = site
            .evidence
            .iter()
            .find(|e| e.role == "routed_slot")
            .unwrap();
        let measured = Evidence::region("routed_slot", &design.slots[0].outline);
        assert_eq!(
            serde_json::to_value(&slot.shape.paths).unwrap(),
            serde_json::to_value(&measured.shape.paths).unwrap()
        );
        assert!(slot.shape.paths[0].len() > 8);
    }
}
