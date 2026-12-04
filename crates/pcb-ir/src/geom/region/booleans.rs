//! Set operations and ordered dark/clear paint composition.

use super::simplification::{
    ON_EDGE_MM, bounds_connected_groups, overlay, overlay_rules, resolve_groups, untagged,
};
use super::{ContourSet, PreparedRegion, Ring, Shape, flatten_shapes, rings_bbox};
use crate::geom::accuracy::{lattice_per_mm, numerical_error};
use crate::geom::{AccuracyError, BBox, Polarity, Resolution};
use i_overlay::core::fill_rule::FillRule as OverlayFillRule;
use i_overlay::core::overlay_rule::OverlayRule;
use rustc_hash::FxHashMap;

/// Difference keeping the connected-shape structure of the result.
pub(crate) fn difference_shapes(subject: Vec<Ring>, cutters: Vec<Ring>) -> Vec<Shape> {
    overlay(
        &subject,
        &cutters,
        OverlayRule::Difference,
        OverlayFillRule::NonZero,
    )
}

/// Rings tagged with the regularized source they belong to.
fn sourced(rings: Vec<Ring>, source: u32) -> impl Iterator<Item = (Ring, u32)> {
    rings.into_iter().map(move |ring| (ring, source))
}

/// Partition out rings of the most populous `subject` source inside a single
/// connected group whose bounds stay clear of every other source and every clip
/// ring. Snapping bypassed rings to the group's lattice preserves exact
/// coordinates when `active` retains the same lattice scale.
fn bypass_untouched_dominant(subject: Vec<(Ring, u32)>, clip: &[Ring]) -> (Vec<Ring>, Vec<Ring>) {
    if subject.len() < 16 {
        return (untagged(subject), Vec::new());
    }
    let mut counts: FxHashMap<u32, usize> = FxHashMap::default();
    for &(_, src) in &subject {
        *counts.entry(src).or_insert(0) += 1;
    }
    let Some((&dom, &dom_count)) = counts.iter().max_by_key(|&(_, &c)| c) else {
        return (untagged(subject), Vec::new());
    };
    if dom_count < 16 || (counts.len() == 1 && clip.is_empty()) {
        return (untagged(subject), Vec::new());
    }
    let subj_boxes: Vec<BBox> = subject
        .iter()
        .map(|(r, _)| rings_bbox(std::slice::from_ref(r)))
        .collect();
    let mut other_boxes = Vec::new();
    let mut total_bbox = BBox::empty();
    for (&bb, &(_, src)) in subj_boxes.iter().zip(&subject) {
        total_bbox = total_bbox.union(bb);
        if src != dom {
            other_boxes.push(bb);
        }
    }
    for r in clip {
        let bb = rings_bbox(std::slice::from_ref(r));
        total_bbox = total_bbox.union(bb);
        other_boxes.push(bb);
    }
    if other_boxes.is_empty() {
        return (untagged(subject), Vec::new());
    }
    let other_idx =
        (other_boxes.len() > 8).then(|| crate::geom::dfm::BBoxIndex::new(other_boxes.clone()));
    let mut is_bypass = vec![false; subject.len()];
    let mut active_bbox = clip.iter().fold(BBox::empty(), |a, r| {
        a.union(rings_bbox(std::slice::from_ref(r)))
    });
    let mut any_bypass = false;
    for (i, (&bb, &(_, src))) in subj_boxes.iter().zip(&subject).enumerate() {
        if src == dom {
            let query = bb.expand(ON_EDGE_MM);
            let hits = match &other_idx {
                Some(idx) => !idx.query(query).is_empty(),
                None => other_boxes.iter().any(|b| b.intersects(query)),
            };
            if !hits {
                is_bypass[i] = true;
                any_bypass = true;
                continue;
            }
        }
        active_bbox = active_bbox.union(bb);
    }
    let scale = lattice_per_mm(total_bbox);
    if !any_bypass || lattice_per_mm(active_bbox) != scale {
        return (untagged(subject), Vec::new());
    }
    let mut active = Vec::with_capacity(subject.len());
    let mut bypass = Vec::new();
    for ((mut ring, _), skip) in subject.into_iter().zip(is_bypass) {
        if skip {
            for p in &mut ring {
                p[0] = (p[0] * scale).round() / scale;
                p[1] = (p[1] * scale).round() / scale;
            }
            bypass.push(ring);
        } else {
            active.push(ring);
        }
    }
    (active, bypass)
}

fn merge_bypass(mut out: Vec<Ring>, mut bypass: Vec<Ring>) -> Vec<Ring> {
    if bypass.is_empty() {
        return out;
    }
    out.append(&mut bypass);
    let mut keyed: Vec<_> = out
        .into_iter()
        .map(|r| {
            let k = r
                .iter()
                .copied()
                .min_by(|p, q| p[0].total_cmp(&q[0]).then_with(|| p[1].total_cmp(&q[1])))
                .unwrap_or([0.0, 0.0]);
            (k, r)
        })
        .collect();
    keyed.sort_by(|(a, _), (b, _)| a[0].total_cmp(&b[0]).then_with(|| a[1].total_cmp(&b[1])));
    keyed.into_iter().map(|(_, r)| r).collect()
}

/// Union of regularized sources. Each source winds once over its own interior
/// and not at all outside, so their sum is nonzero exactly on the union and
/// one simplification replaces the pairwise overlay. A group drawn from a
/// single source is already regular and passes through untouched, so adding
/// to a large image costs only the neighbourhoods the addition reaches.
fn union_rings(rings: Vec<(Ring, u32)>) -> Vec<Ring> {
    resolve_groups(rings, 0.0, |group| {
        let source = group[0].1;
        if group.iter().all(|(_, other)| *other == source) {
            return untagged(group);
        }
        let (active, bypass) = bypass_untouched_dominant(group, &[]);
        let out = if active.is_empty() {
            Vec::new()
        } else {
            flatten_shapes(overlay(
                &active,
                &[],
                OverlayRule::Subject,
                OverlayFillRule::NonZero,
            ))
        };
        merge_bypass(out, bypass)
    })
}

/// Union a dark run and subtract its following clear run in one graph.
/// Each dark source winds zero or one, so their sum denotes their union.
fn union_difference_rings(subject: Vec<(Ring, u32)>, clip: Vec<Ring>) -> Vec<Ring> {
    resolve_groups(
        subject
            .into_iter()
            .map(|(ring, id)| (ring, Some(id)))
            .chain(clip.into_iter().map(|ring| (ring, None)))
            .collect(),
        0.0,
        |group| {
            let (subject, clip): (Vec<_>, Vec<_>) =
                group.into_iter().partition(|(_, source)| source.is_some());
            if subject.is_empty() {
                Vec::new()
            } else if clip.is_empty() {
                union_rings(
                    subject
                        .into_iter()
                        .map(|(ring, id)| (ring, id.unwrap()))
                        .collect(),
                )
            } else {
                let subj = subject
                    .into_iter()
                    .map(|(ring, id)| (ring, id.unwrap()))
                    .collect();
                let clip = untagged(clip);
                let (active, bypass) = bypass_untouched_dominant(subj, &clip);
                let out = if active.is_empty() {
                    Vec::new()
                } else {
                    flatten_shapes(overlay(
                        &active,
                        &clip,
                        OverlayRule::Difference,
                        OverlayFillRule::NonZero,
                    ))
                };
                merge_bypass(out, bypass)
            }
        },
    )
}

/// Difference or intersection of two regularized operands. A group holding
/// only one operand needs no overlay: subject rings no clip ring reaches
/// survive a difference verbatim, and everything else contributes nothing.
fn overlay_rings(subject: Vec<Ring>, clip: Vec<Ring>, rule: OverlayRule) -> Vec<Ring> {
    let mut bypass = Vec::new();
    let (subject, clip) = if matches!(rule, OverlayRule::Difference | OverlayRule::Intersect)
        && subject.len() >= 16
        && !clip.is_empty()
    {
        let clip_boxes: Vec<BBox> = clip
            .iter()
            .map(|r| rings_bbox(std::slice::from_ref(r)))
            .collect();
        let clip_idx =
            (clip.len() > 8).then(|| crate::geom::dfm::BBoxIndex::new(clip_boxes.clone()));
        let mut active_subject = Vec::new();
        let mut active_boxes = Vec::new();
        for ring in subject {
            let bb = rings_bbox(std::slice::from_ref(&ring));
            let query = bb.expand(ON_EDGE_MM);
            let hits = match &clip_idx {
                Some(idx) => !idx.query(query).is_empty(),
                None => clip_boxes.iter().any(|b| b.intersects(query)),
            };
            if hits {
                active_boxes.push(bb);
                active_subject.push(ring);
            } else if rule == OverlayRule::Difference {
                bypass.push(ring);
            }
        }
        if active_subject.is_empty() {
            return bypass;
        }
        let active_clip = if clip.len() >= 16 {
            let subj_idx = crate::geom::dfm::BBoxIndex::new(active_boxes);
            clip.into_iter()
                .zip(clip_boxes)
                .filter_map(|(r, bb)| {
                    (!subj_idx.query(bb.expand(ON_EDGE_MM)).is_empty()).then_some(r)
                })
                .collect()
        } else {
            clip
        };
        (active_subject, active_clip)
    } else {
        (subject, clip)
    };
    let rings = sourced(subject, 0).chain(sourced(clip, 1)).collect();
    let out = resolve_groups(rings, 0.0, |group| {
        let (subject, clip): (Vec<_>, Vec<_>) =
            group.into_iter().partition(|(_, source)| *source == 0);
        let (subject, clip) = (untagged(subject), untagged(clip));
        if subject.is_empty() {
            Vec::new()
        } else if clip.is_empty() {
            match rule {
                OverlayRule::Difference => subject,
                _ => Vec::new(),
            }
        } else {
            flatten_shapes(overlay(&subject, &clip, rule, OverlayFillRule::NonZero))
        }
    });
    merge_bypass(out, bypass)
}

/// Intersection and difference of two regularized operands, each resolved
/// group by group exactly as [`overlay_rings`] resolves it alone. The
/// difference groups every `subject` ring; the intersection groups only
/// `reaching`, when that is not all of them. A group holding the same
/// operands under both groupings is overlaid once for both rules, which is
/// every group when the whole subject is within the clip's reach.
fn split_rings(
    subject: Vec<Ring>,
    reaching: Option<Vec<Ring>>,
    clip: Vec<Ring>,
) -> (Vec<Ring>, Vec<Ring>) {
    let groups = |subject: Vec<Ring>, clip: Vec<Ring>| {
        // Clip rings carry their index, so a group can be found again under
        // the other grouping through its first clip ring.
        let rings = sourced(subject, u32::MAX)
            .chain(clip.into_iter().zip(0..))
            .collect();
        bounds_connected_groups(rings, 0.0)
            .into_iter()
            .map(|group| {
                let (subject, clip): (Vec<_>, Vec<_>) =
                    group.into_iter().partition(|(_, index)| *index == u32::MAX);
                let first = clip.first().map(|(_, index)| *index);
                (untagged(subject), untagged(clip), first)
            })
            .collect::<Vec<_>>()
    };
    let overlay_one = |subject: &[Ring], clip: &[Ring], rule| {
        flatten_shapes(overlay(subject, clip, rule, OverlayFillRule::NonZero))
    };
    let overlay_both = |subject: &[Ring], clip: &[Ring]| {
        overlay_rules(
            subject,
            clip,
            [OverlayRule::Intersect, OverlayRule::Difference],
            OverlayFillRule::NonZero,
        )
        .map(flatten_shapes)
    };

    // Only groups holding both operands contribute to the intersection.
    let intersected = reaching.map(|reaching| {
        groups(reaching, clip.clone())
            .into_iter()
            .filter(|(subject, clip, _)| !subject.is_empty() && !clip.is_empty())
            .collect::<Vec<_>>()
    });
    let slots = intersected.iter().flatten().enumerate();
    let slot_of = slots
        .map(|(slot, (_, _, first))| (first.unwrap(), slot))
        .collect::<FxHashMap<_, _>>();
    let mut inside = Vec::new();
    let mut shared = vec![None; slot_of.len()];
    let mut outside = Vec::new();
    for (subject, clip, first) in groups(subject, clip) {
        let Some(first) = first else {
            outside.extend(subject);
            continue;
        };
        if subject.is_empty() {
            continue;
        }
        let Some(intersected) = &intersected else {
            let [intersection, difference] = overlay_both(&subject, &clip);
            inside.extend(intersection);
            outside.extend(difference);
            continue;
        };
        match slot_of.get(&first) {
            Some(&slot) if intersected[slot].0 == subject && intersected[slot].1 == clip => {
                let [intersection, difference] = overlay_both(&subject, &clip);
                shared[slot] = Some(intersection);
                outside.extend(difference);
            }
            _ => outside.extend(overlay_one(&subject, &clip, OverlayRule::Difference)),
        }
    }
    for ((subject, clip, _), shared) in intersected.into_iter().flatten().zip(shared) {
        inside
            .extend(shared.unwrap_or_else(|| overlay_one(&subject, &clip, OverlayRule::Intersect)));
    }
    (inside, outside)
}

fn clip_segment_to_bbox(
    a: crate::geom::Point,
    b: crate::geom::Point,
    bbox: BBox,
) -> Option<(crate::geom::Point, crate::geom::Point)> {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let (mut t0, mut t1) = (0.0_f64, 1.0_f64);
    for (p, q) in [
        (-dx, a.x - bbox.min.x),
        (dx, bbox.max.x - a.x),
        (-dy, a.y - bbox.min.y),
        (dy, bbox.max.y - a.y),
    ] {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return None;
                }
                t0 = t0.max(r);
            } else {
                if r < t0 {
                    return None;
                }
                t1 = t1.min(r);
            }
        }
    }
    let eps = numerical_error(bbox);
    let endpoint = |t: f64, orig: crate::geom::Point| {
        if t == 0.0 || t == 1.0 {
            return orig;
        }
        let mut x = a.x + t * dx;
        let mut y = a.y + t * dy;
        if (x - bbox.min.x).abs() <= eps {
            x = bbox.min.x;
        } else if (x - bbox.max.x).abs() <= eps {
            x = bbox.max.x;
        }
        if (y - bbox.min.y).abs() <= eps {
            y = bbox.min.y;
        } else if (y - bbox.max.y).abs() <= eps {
            y = bbox.max.y;
        }
        crate::geom::Point::new(x, y)
    };
    Some((endpoint(t0, a), endpoint(t1, b)))
}

impl ContourSet {
    /// Localize this region for an operation confined to `clip_bbox`, using a
    /// `boundary` prepared from this region. The result agrees inside the box,
    /// but may retain whole rings extending outside it. For a geometric clip,
    /// intersect with [`Self::rectangle`] instead.
    pub fn clip_to_bbox(&self, clip_bbox: BBox, boundary: &PreparedRegion) -> Self {
        if self.is_empty()
            || !self.bbox.intersects(clip_bbox)
            || clip_bbox.width() <= 0.0
            || clip_bbox.height() <= 0.0
        {
            return Self::empty(self.resolution);
        }
        if boundary.segments.len() <= 256
            || (self.ring_count() <= 64
                && self
                    .bounded_rings()
                    .filter(|(_, b)| b.intersects(clip_bbox))
                    .map(|(r, _)| r.len())
                    .sum::<usize>()
                    <= 256)
        {
            return self.reaching(clip_bbox);
        }
        let (x0, x1, y0, y1) = (
            clip_bbox.min.x,
            clip_bbox.max.x,
            clip_bbox.min.y,
            clip_bbox.max.y,
        );
        let mut chords = Vec::new();
        let mut clipped_any = false;
        let (mut bottom, mut right, mut top, mut left) =
            (vec![x0, x1], vec![y0, y1], vec![x0, x1], vec![y0, y1]);
        boundary.for_each_segment_meeting(clip_bbox, |id| {
            let (a, b) = boundary.segments[id];
            let Some((p, q)) = clip_segment_to_bbox(a, b, clip_bbox) else {
                return;
            };
            if p != a || q != b {
                clipped_any = true;
            }
            if p == q
                || (p.x == q.x && (p.x == x0 || p.x == x1))
                || (p.y == q.y && (p.y == y0 || p.y == y1))
            {
                return;
            }
            for pt in [p, q] {
                if pt.y == y0 {
                    bottom.push(pt.x);
                }
                if pt.x == x1 {
                    right.push(pt.y);
                }
                if pt.y == y1 {
                    top.push(pt.x);
                }
                if pt.x == x0 {
                    left.push(pt.y);
                }
            }
            chords.push((p, q));
        });
        if chords.is_empty() {
            return if boundary.winding(clip_bbox.center()) != 0 {
                Self::from_regularized(
                    vec![vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]]],
                    self.resolution,
                    self.uncertainty_mm,
                )
            } else {
                Self::empty(self.resolution)
            };
        }
        let max_step = clip_bbox.width().min(clip_bbox.height()) * 0.25;
        let mut border_edges = Vec::new();
        for (coords, rev, inward, horiz, fixed) in [
            (
                &mut bottom,
                false,
                crate::geom::Point::new(0.0, 1.0),
                true,
                y0,
            ),
            (
                &mut right,
                false,
                crate::geom::Point::new(-1.0, 0.0),
                false,
                x1,
            ),
            (&mut top, true, crate::geom::Point::new(0.0, -1.0), true, y1),
            (
                &mut left,
                true,
                crate::geom::Point::new(1.0, 0.0),
                false,
                x0,
            ),
        ] {
            coords.sort_by(f64::total_cmp);
            coords.dedup();
            if rev {
                coords.reverse();
            }
            let pt = |c: f64| {
                if horiz {
                    crate::geom::Point::new(c, fixed)
                } else {
                    crate::geom::Point::new(fixed, c)
                }
            };
            for pair in coords.windows(2) {
                if pair[0] == pair[1] {
                    continue;
                }
                let (u, v) = (pt(pair[0]), pt(pair[1]));
                let mid = u.midpoint(v);
                let d_min = if chords.len() > 32 {
                    boundary
                        .nearest_within(mid, max_step)
                        .map_or(max_step, |d| d.mm)
                } else {
                    chords
                        .iter()
                        .map(|&(a, b)| crate::geom::dist::point_segment(mid, a, b).0)
                        .fold(max_step, f64::min)
                };
                if boundary.winding(mid + inward * (d_min * 0.5).max(1e-12)) != 0 {
                    border_edges.push((u, v));
                }
            }
        }
        let unclipped_inside = !clipped_any && border_edges.is_empty();
        chords.extend(border_edges);
        let key = |p: crate::geom::Point| {
            (
                (if p.x == 0.0 { 0.0 } else { p.x }).to_bits(),
                (if p.y == 0.0 { 0.0 } else { p.y }).to_bits(),
            )
        };
        let mut out: FxHashMap<(u64, u64), Vec<crate::geom::Point>> =
            FxHashMap::with_capacity_and_hasher(chords.len(), Default::default());
        let mut branched = false;
        for (u, v) in chords {
            let entry = out.entry(key(u)).or_default();
            if !entry.is_empty() {
                branched = true;
            }
            entry.push(v);
        }
        let mut raw_rings = Vec::new();
        let keys: Vec<_> = out.keys().copied().collect();
        for start_key in keys {
            while let Some(mut next) = out.get_mut(&start_key).and_then(Vec::pop) {
                let mut ring = vec![[f64::from_bits(start_key.0), f64::from_bits(start_key.1)]];
                while key(next) != start_key {
                    ring.push([next.x, next.y]);
                    let Some(n) = out.get_mut(&key(next)).and_then(Vec::pop) else {
                        return self.reaching(clip_bbox);
                    };
                    next = n;
                }
                if ring.len() >= 3 {
                    raw_rings.push(ring);
                }
            }
        }
        let simplified = if unclipped_inside && !branched {
            raw_rings
        } else {
            super::simplify_rings(raw_rings, crate::geom::FillRule::NonZero)
        };
        if simplified.is_empty() {
            Self::empty(self.resolution)
        } else {
            Self::from_regularized(simplified, self.resolution, self.uncertainty_mm)
        }
    }

    pub fn union_all(
        resolution: Resolution,
        regions: impl IntoIterator<Item = Self>,
    ) -> Result<Self, AccuracyError> {
        let mut composer = PaintComposer::new(resolution);
        for region in regions {
            composer.push(Polarity::Dark, region);
        }
        composer.finish()
    }

    /// Union using source boundary indexes to prove disjoint material even
    /// when bounds overlap, retaining their trees for the union's index.
    /// Each index must describe its paired region.
    pub fn union_partitioned<'a>(
        mut resolution: Resolution,
        regions: impl IntoIterator<Item = (&'a Self, &'a PreparedRegion)>,
    ) -> Result<(Self, PreparedRegion), AccuracyError> {
        let regions = regions.into_iter().collect::<Vec<_>>();
        let mut bounds = BBox::empty();
        let mut uncertainty: f64 = 0.0;
        for &(region, _) in &regions {
            resolution = resolution.meet(region.resolution);
            uncertainty = uncertainty.max(region.uncertainty_mm);
            bounds = bounds.union(region.bbox);
        }
        let numeric = numerical_error(bounds);
        let guard = ON_EDGE_MM + 2.0 * numeric;
        let mut parents = (0..regions.len()).collect::<Vec<_>>();
        fn root(parents: &mut [usize], mut id: usize) -> usize {
            while parents[id] != id {
                parents[id] = parents[parents[id]];
                id = parents[id];
            }
            id
        }
        let contains = |region: &Self, boundary: &PreparedRegion| {
            region.rings().any(|ring| {
                boundary.contains_regular_point(crate::geom::Point::new(ring[0][0], ring[0][1]))
            })
        };
        let bboxes: Vec<BBox> = regions
            .iter()
            .map(|(region, _)| region.bbox.expand(guard))
            .collect();
        let bbox_index = crate::geom::dfm::BBoxIndex::new(bboxes);
        let mut candidate_pairs = Vec::new();
        for (first, &(left, _)) in regions.iter().enumerate() {
            for second in bbox_index.query(left.bbox) {
                if second < first {
                    candidate_pairs.push((first, second));
                }
            }
        }
        let test_pair = |&(first, second): &(usize, usize)| -> bool {
            let (left, left_boundary) = regions[first];
            let (right, right_boundary) = regions[second];
            left_boundary.has_boundary_within(right_boundary, guard)
                || contains(left, right_boundary)
                || contains(right, left_boundary)
        };
        use rayon::prelude::*;
        let touching: Vec<_> = if candidate_pairs.len() >= 128 {
            candidate_pairs
                .par_iter()
                .filter(|p| test_pair(p))
                .copied()
                .collect()
        } else {
            candidate_pairs
                .into_iter()
                .filter(|p| test_pair(p))
                .collect()
        };
        for (first, second) in touching {
            let a = root(&mut parents, first);
            let b = root(&mut parents, second);
            if a != b {
                parents[a] = b;
            }
        }
        let mut groups = (0..regions.len()).map(|_| Vec::new()).collect::<Vec<_>>();
        for (id, region) in regions.into_iter().enumerate() {
            groups[root(&mut parents, id)].push(region);
        }
        let non_empty: Vec<_> = groups
            .into_iter()
            .filter(|group| !group.is_empty())
            .collect();
        let merge_group = |group: Vec<(&'a Self, &'a PreparedRegion)>| -> (Vec<Ring>, std::borrow::Cow<'a, PreparedRegion>) {
            if let [(region, boundary)] = group.as_slice() {
                (region.to_rings(), std::borrow::Cow::Borrowed(*boundary))
            } else {
                let group = Self::from_regularized(
                    union_rings(
                        group
                            .into_iter()
                            .enumerate()
                            .flat_map(|(id, (region, _))| sourced(region.to_rings(), id as u32))
                            .collect(),
                    ),
                    resolution,
                    uncertainty + numeric,
                );
                let boundary = std::borrow::Cow::Owned(group.prepare_query());
                (group.into_rings(), boundary)
            }
        };
        let merged: Vec<_> = if non_empty.len() >= 16 {
            non_empty.into_par_iter().map(merge_group).collect()
        } else {
            non_empty.into_iter().map(merge_group).collect()
        };
        let mut rings = Vec::new();
        let mut boundaries = Vec::with_capacity(merged.len());
        for (group_rings, boundary) in merged {
            rings.extend(group_rings);
            boundaries.push(boundary);
        }
        let region = Self::from_regularized(rings, resolution, uncertainty + numeric).checked()?;
        let boundary = PreparedRegion::joined(
            &boundaries.iter().map(|b| b.as_ref()).collect::<Vec<_>>(),
            region.uncertainty_mm,
        );
        Ok((region, boundary))
    }

    pub fn union(&self, other: &Self) -> Result<Self, AccuracyError> {
        // An empty operand that lost nothing on its way here leaves the
        // other's rings as they are, at the resolution the two share.
        for (empty, kept) in [(self, other), (other, self)] {
            if empty.is_empty() && empty.uncertainty_mm == 0.0 {
                return Self::from_regularized(
                    kept.to_rings(),
                    self.resolution.meet(other.resolution),
                    kept.uncertainty_mm,
                )
                .checked();
            }
        }
        self.boolean(other, OverlayRule::Union)
    }

    pub fn union_assign(&mut self, other: &Self) -> Result<(), AccuracyError> {
        *self = self.union(other)?;
        Ok(())
    }

    pub fn difference(&self, cutters: &Self) -> Result<Self, AccuracyError> {
        self.boolean(cutters, OverlayRule::Difference)
    }

    pub fn intersection(&self, clip: &Self) -> Result<Self, AccuracyError> {
        self.boolean(clip, OverlayRule::Intersect)
    }

    /// The same intersection, reusing `clip.prepare_query()` to prove an
    /// empty result without an overlay. Contact and ambiguous cases use the
    /// ordinary boolean; even an empty result retains its uncertainty and
    /// checks the same accuracy budget.
    /// `boundary` must have been prepared from `clip`.
    pub fn intersection_with_index(
        &self,
        clip: &Self,
        boundary: &PreparedRegion,
    ) -> Result<Self, AccuracyError> {
        let numeric = numerical_error(self.bbox.union(clip.bbox));
        let resolution = self.resolution.meet(clip.resolution);
        let uncertainty = self.uncertainty_mm.max(clip.uncertainty_mm) + numeric;
        let separated = match self.side_of(boundary) {
            Some(true) if boundary.segments.len() > 256 => {
                return Self::from_regularized(self.to_rings(), resolution, uncertainty).checked();
            }
            Some(true) => false,
            Some(false) => true,
            None => {
                // Overlapping boxes need not mean overlapping regions. With
                // separated boundaries, winding is constant along each ring.
                // Check both containment directions, including clip islands
                // enclosed by the subject. Near contacts still use the kernel.
                let guard = ON_EDGE_MM + 2.0 * numeric;
                self.rings().all(|ring| {
                    !boundary
                        .contains_regular_point(crate::geom::Point::new(ring[0][0], ring[0][1]))
                }) && self
                    .edges()
                    .all(|(a, b)| !boundary.has_segment_within(a, b, guard))
                    && {
                        let subject = self.prepare_query();
                        boundary
                            .segments_meeting(self.bbox.expand(guard))
                            .all(|(a, _)| !subject.contains_regular_point(a))
                    }
            }
        };
        if separated {
            return Self::from_regularized(Vec::new(), resolution, uncertainty).checked();
        }
        if boundary.segments.len() <= 256 {
            return self.intersection(clip);
        }
        let local_clip = clip.clip_to_bbox(
            self.bbox
                .expand(numeric + 4.0 * crate::geom::tol::REGION_MM),
            boundary,
        );
        let rings = if local_clip.is_empty() {
            Vec::new()
        } else {
            overlay_rings(
                self.to_rings(),
                local_clip.into_rings(),
                OverlayRule::Intersect,
            )
        };
        Self::from_regularized(rings, resolution, uncertainty).checked()
    }

    /// The parts of `self` inside and outside `clip`: exactly
    /// `(self.intersection(clip)?, self.difference(clip)?)`, with each group
    /// of rings the two share overlaid once for both. A ring of `self` that
    /// stays clear of `clip`'s bounds but shares a group with rings that
    /// reach them leaves the two with different groups, overlaid apart.
    pub fn intersection_and_difference(&self, clip: &Self) -> Result<(Self, Self), AccuracyError> {
        let numeric = numerical_error(self.bbox.union(clip.bbox));
        let reaching = self.reaching(clip.bbox.expand(numeric));
        let reaching = (reaching.rings.len() < self.rings.len()).then(|| reaching.into_rings());
        let (inside, outside) = split_rings(
            self.to_rings(),
            reaching,
            clip.reaching(self.bbox.expand(numeric)).into_rings(),
        );
        let resolution = self.resolution.meet(clip.resolution);
        let uncertainty = self.uncertainty_mm.max(clip.uncertainty_mm) + numeric;
        Ok((
            Self::from_regularized(inside, resolution, uncertainty).checked()?,
            Self::from_regularized(outside, resolution, uncertainty).checked()?,
        ))
    }

    pub fn intersection_and_difference_with_index(
        &self,
        clip: &Self,
        boundary: &PreparedRegion,
    ) -> Result<(Self, Self), AccuracyError> {
        let numeric = numerical_error(self.bbox.union(clip.bbox));
        let resolution = self.resolution.meet(clip.resolution);
        let uncertainty = self.uncertainty_mm.max(clip.uncertainty_mm) + numeric;
        if let Some(inside) = self.side_of(boundary) {
            let empty = Self::from_regularized(Vec::new(), resolution, uncertainty).checked()?;
            let copy =
                Self::from_regularized(self.to_rings(), resolution, uncertainty).checked()?;
            return Ok(if inside { (copy, empty) } else { (empty, copy) });
        }
        let local_clip = clip.clip_to_bbox(
            self.bbox
                .expand(numeric + 4.0 * crate::geom::tol::REGION_MM),
            boundary,
        );
        if local_clip.is_empty() {
            let empty = Self::from_regularized(Vec::new(), resolution, uncertainty).checked()?;
            let copy =
                Self::from_regularized(self.to_rings(), resolution, uncertainty).checked()?;
            return Ok((empty, copy));
        }
        let reaching = self.reaching(local_clip.bbox.expand(numeric));
        let reaching = (reaching.rings.len() < self.rings.len()).then(|| reaching.into_rings());
        let (inside, outside) = split_rings(self.to_rings(), reaching, local_clip.into_rings());
        Ok((
            Self::from_regularized(inside, resolution, uncertainty).checked()?,
            Self::from_regularized(outside, resolution, uncertainty).checked()?,
        ))
    }

    /// Whether `self` lies wholly inside (`Some(true)`) or wholly outside
    /// (`Some(false)`) the region `boundary` was prepared from. `None` when
    /// a boundary passes close enough to the bounds of `self` that only a
    /// boolean can decide. An empty region is outside.
    pub fn side_of(&self, boundary: &PreparedRegion) -> Option<bool> {
        if self.is_empty() {
            return Some(false);
        }
        let numeric = numerical_error(self.bbox.union(boundary.bounds()));
        // With no boundary in the expanded box, winding is constant there.
        boundary
            .segments_meeting(self.bbox.expand(ON_EDGE_MM + 2.0 * numeric))
            .next()
            .is_none()
            .then(|| boundary.contains_regular_point(self.bbox.center()))
    }

    /// Every point of the result's boundary is a point of an operand's
    /// boundary or a crossing of two, so it stays within the larger operand
    /// uncertainty of the source geometry; the overlay adds coordinate
    /// rounding. The result takes the tighter budget and fails when the
    /// operands' history does not fit it.
    fn boolean(&self, other: &Self, rule: OverlayRule) -> Result<Self, AccuracyError> {
        let numeric = numerical_error(self.bbox.union(other.bbox));
        let covers = |region: &Self, bounds: BBox| {
            if region.ring_count() != 1
                || !region.bbox.contains_point(bounds.min)
                || !region.bbox.contains_point(bounds.max)
            {
                return false;
            }
            // The intersection of a simple CCW ring's inward half-planes
            // lies inside it, even when the ring is concave. Test the least
            // favorable box corner against each plane. Keep near contacts
            // in the kernel, including its joint on-edge splitting.
            let guard = ON_EDGE_MM + 2.0 * numeric;
            super::edges_of(region.ring(0)).all(|(a, b)| {
                let delta = b - a;
                let x = if delta.y >= 0.0 {
                    bounds.max.x
                } else {
                    bounds.min.x
                };
                let y = if delta.x >= 0.0 {
                    bounds.min.y
                } else {
                    bounds.max.y
                };
                delta.x * (y - a.y) - delta.y * (x - a.x) > guard * (delta.x.abs() + delta.y.abs())
            })
        };
        // Only rings that reach the other operand can change the result, so
        // cutting a small subject out of a panel-sized region never copies
        // the panel.
        let rings = match rule {
            // A certified cover cannot change the contained operand's holes
            // or islands. The ordinary uncertainty and budget check below
            // still apply, although no new lattice pass is necessary.
            OverlayRule::Intersect if covers(other, self.bbox) => self.to_rings(),
            OverlayRule::Intersect if covers(self, other.bbox) => other.to_rings(),
            OverlayRule::Difference if covers(other, self.bbox) => Vec::new(),
            OverlayRule::Union if covers(other, self.bbox) => other.to_rings(),
            OverlayRule::Union if covers(self, other.bbox) => self.to_rings(),
            OverlayRule::Union => union_rings(
                sourced(self.to_rings(), 0)
                    .chain(sourced(other.to_rings(), 1))
                    .collect(),
            ),
            OverlayRule::Difference => overlay_rings(
                self.to_rings(),
                other.reaching(self.bbox.expand(numeric)).into_rings(),
                rule,
            ),
            _ => overlay_rings(
                self.reaching(other.bbox.expand(numeric)).into_rings(),
                other.reaching(self.bbox.expand(numeric)).into_rings(),
                rule,
            ),
        };
        let uncertainty = self.uncertainty_mm.max(other.uncertainty_mm) + numeric;
        Self::from_regularized(rings, self.resolution.meet(other.resolution), uncertainty).checked()
    }
    /// The rings whose bounds reach `window`: everything that can matter to
    /// an operation or query confined to it. A hole lies within its outer
    /// ring's bounds, so a kept hole always keeps the material around it.
    pub fn reaching(&self, window: BBox) -> Self {
        let rings = self
            .bounded_rings()
            .filter(|(_, bounds)| bounds.intersects(window))
            .map(|(ring, _)| ring.to_vec())
            .collect();
        Self::from_regularized(rings, self.resolution, self.uncertainty_mm)
    }

    /// Connected components, each retaining its own hole rings, in the same
    /// order every time for the same region.
    pub fn connected_components(&self) -> Vec<Self> {
        // The source is already regularized. Re-overlaying it reconstructs
        // intersections that no longer exist and can snap its boundary again.
        // Recover the nesting instead, retaining the prepared coordinates.
        let (owners, outers) = self.ring_components();
        let mut shapes = outers
            .iter()
            .map(|&outer| vec![self.ring(outer).to_vec()])
            .collect::<Vec<_>>();
        for (ring, &owner) in owners.iter().enumerate() {
            if ring != outers[owner] {
                shapes[owner].push(self.ring(ring).to_vec());
            }
        }
        shapes
            .into_iter()
            .map(|shape| Self::from_regularized(shape, self.resolution, self.uncertainty_mm))
            .collect()
    }
}

/// Compose an ordered dark/clear paint stream into a final positive image.
///
/// Consecutive same-polarity pushes are batched into one boolean operation.
/// The image is prepared at the composer's resolution, tightened to the
/// budget of any input.
#[derive(Debug)]
pub struct PaintComposer {
    image: Vec<Ring>,
    /// A dark run deferred until the following clear run can cut it directly.
    pending_dark: Vec<(Ring, u32)>,
    /// The pending same-polarity run, each ring tagged with the pushed
    /// region it came from; the image itself is source zero.
    run: Vec<(Ring, u32)>,
    run_sources: u32,
    run_polarity: Option<Polarity>,
    resolution: Resolution,
    uncertainty_mm: f64,
}

impl PaintComposer {
    pub fn new(resolution: Resolution) -> Self {
        Self {
            image: Vec::new(),
            pending_dark: Vec::new(),
            run: Vec::new(),
            run_sources: 0,
            run_polarity: None,
            resolution,
            uncertainty_mm: 0.0,
        }
    }

    pub fn push(&mut self, polarity: Polarity, region: ContourSet) {
        // An empty input still contributes its history: material within its
        // uncertainty band may have been lost before it arrived here.
        self.uncertainty_mm = self.uncertainty_mm.max(region.uncertainty_mm);
        self.resolution = self.resolution.meet(region.resolution);
        if region.is_empty() {
            return;
        }
        if self.run_polarity != Some(polarity) {
            if self.run_polarity == Some(Polarity::Dark) && polarity == Polarity::Clear {
                self.pending_dark = sourced(std::mem::take(&mut self.image), 0)
                    .chain(std::mem::take(&mut self.run))
                    .collect();
                // Retain the original run's conservative error charge even
                // though its rounding pass is no longer necessary.
                self.uncertainty_mm += numerical_error(
                    self.pending_dark
                        .iter()
                        .map(|(ring, _)| rings_bbox(std::slice::from_ref(ring)))
                        .fold(BBox::empty(), |a, b| a.union(b)),
                );
                self.run_sources = 0;
            } else {
                self.flush_run();
            }
            self.run_polarity = Some(polarity);
        }
        self.run_sources += 1;
        self.run
            .extend(sourced(region.into_rings(), self.run_sources));
    }

    /// The composed image, checked against its budget.
    pub fn finish(mut self) -> Result<ContourSet, AccuracyError> {
        self.flush_run();
        ContourSet::from_regularized(self.image, self.resolution, self.uncertainty_mm).checked()
    }

    fn flush_run(&mut self) {
        let Some(polarity) = self.run_polarity.take() else {
            return;
        };
        let run = std::mem::take(&mut self.run);
        let image = std::mem::take(&mut self.image);
        let pending_dark = std::mem::take(&mut self.pending_dark);
        let run_sources = self.run_sources;
        self.run_sources = 0;
        self.uncertainty_mm += numerical_error(
            run.iter()
                .chain(&pending_dark)
                .map(|(ring, _)| rings_bbox(std::slice::from_ref(ring)))
                .fold(rings_bbox(&image), |bbox, ring| bbox.union(ring)),
        );
        self.image = match polarity {
            Polarity::Dark if image.is_empty() && run_sources <= 1 => untagged(run),
            Polarity::Dark => union_rings(sourced(image, 0).chain(run).collect()),
            Polarity::Clear if !pending_dark.is_empty() => {
                union_difference_rings(pending_dark, untagged(run))
            }
            Polarity::Clear => overlay_rings(image, untagged(run), OverlayRule::Difference),
        };
    }
}
