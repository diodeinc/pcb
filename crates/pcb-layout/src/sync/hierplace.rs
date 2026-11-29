//! HierPlace: where newly added footprints go.
//!
//! It sees only rectangles and paths, so it runs at plan time, before
//! anything is written.

use std::collections::{BTreeMap, BTreeSet};

/// `(x, y, width, height)` in nanometres.
pub type Rect = (i64, i64, i64, i64);

const SHEET_WIDTH: i64 = 297_000_000;
const SHEET_HEIGHT: i64 = 210_000_000;
const BASE_PAD: i64 = 2_000_000;
const MAX_PAD: i64 = 10_000_000;

pub fn merge(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.0.min(b.0), a.1.min(b.1));
    let right = (a.0 + a.2).max(b.0 + b.2);
    let bottom = (a.1 + a.3).max(b.1 + b.3);
    (x, y, right - x, bottom - y)
}

fn intersect(a: Rect, b: Rect) -> bool {
    !(a.0 + a.2 <= b.0 || b.0 + b.2 <= a.0 || a.1 + a.3 <= b.1 || b.1 + b.3 <= a.1)
}

fn pad_for_depth(depth: usize) -> i64 {
    (BASE_PAD * depth as i64).min(MAX_PAD)
}

/// Top-left positions for `rects`, packed greedily at the corners of what is
/// already placed. Without an `anchor` the first rectangle is centred on an A4
/// sheet; `normalize` moves the result's top-left corner to the origin.
pub fn pack(
    rects: &[(&str, (i64, i64))],
    gap: i64,
    anchor: Option<Rect>,
    normalize: bool,
) -> BTreeMap<String, (i64, i64)> {
    let mut valid: Vec<_> = rects
        .iter()
        .filter(|(_, (w, h))| *w > 0 && *h > 0)
        .copied()
        .collect();
    valid.sort_by_key(|(path, (w, h))| (-(*w as i128 * *h as i128), *path));
    let Some(&(_, first)) = valid.first() else {
        return BTreeMap::new();
    };

    let half = gap / 2;
    let grow = |r: Rect| (r.0 - half, r.1 - half, r.2 + 2 * half, r.3 + 2 * half);
    let mut placed: Vec<Rect> = Vec::new();
    // Candidate bottom-left corners.
    let mut points: Vec<(i64, i64)> = Vec::new();
    match anchor {
        Some(anchor) => {
            placed.push(anchor);
            points.push((anchor.0, anchor.1 - gap));
            points.push((anchor.0 + anchor.2 + gap, anchor.1 + anchor.3));
        }
        None => points.push((
            (SHEET_WIDTH - first.0).div_euclid(2),
            (SHEET_HEIGHT - first.1).div_euclid(2) + first.1,
        )),
    }

    let mut result = BTreeMap::new();
    for (path, (w, h)) in valid {
        let mut best: Option<((i64, i64), i64)> = None;
        for &(px, py) in &points {
            let (x, y) = (px, py - h);
            let candidate = grow((x, y, w, h));
            if placed.iter().any(|p| intersect(candidate, grow(*p))) {
                continue;
            }
            let all = placed.iter().fold(candidate, |all, p| merge(all, grow(*p)));
            let size = all.2 + all.3 + (all.2 - all.3).abs();
            if best.is_none_or(|(_, best)| size < best) {
                best = Some(((x, y), size));
            }
        }
        let ((x, y), _) = best.expect("the corner above the first rectangle is always free");
        placed.push((x, y, w, h));
        points.push((x, y - gap));
        points.push((x + w + gap, y + h));
        result.insert(path.to_string(), (x, y));
    }

    if normalize {
        let min_x = result.values().map(|p| p.0).min().unwrap_or(0);
        let min_y = result.values().map(|p| p.1).min().unwrap_or(0);
        for position in result.values_mut() {
            *position = (position.0 - min_x, position.1 - min_y);
        }
    }
    result
}

fn parent(path: &str) -> Option<&str> {
    path.rsplit_once('.').map(|(parent, _)| parent)
}

/// Top-left bounding-box positions for what is added to a board.
///
/// `leaves` are the bounding-box sizes of the added footprints, and of the
/// added groups that move as one block because their contents are already
/// laid out. `groups` are the added groups. Each group's children are packed
/// bottom-up into a block, the blocks are packed around `existing`, and the
/// positions are propagated back down. The result has a position for every
/// leaf that has an area.
pub fn place(
    leaves: &BTreeMap<String, (i64, i64)>,
    groups: &BTreeSet<String>,
    existing: Option<Rect>,
) -> BTreeMap<String, (i64, i64)> {
    let rigid = |path: &str| leaves.contains_key(path);
    // Children by nearest added ancestor group; "" is the root.
    let mut tree: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let paths: BTreeSet<&String> = groups.iter().chain(leaves.keys()).collect();
    for path in paths {
        let owner = std::iter::successors(parent(path), |p| parent(p))
            .find(|p| groups.contains(*p))
            .unwrap_or("");
        tree.entry(owner).or_default().push(path);
    }
    for children in tree.values_mut() {
        children.sort();
    }
    let children = |path: &str| tree.get(path).map(Vec::as_slice).unwrap_or_default();

    fn depth<'a>(
        path: &'a str,
        groups: &BTreeSet<String>,
        tree: &BTreeMap<&'a str, Vec<&'a str>>,
    ) -> usize {
        if !groups.contains(path) {
            return 0;
        }
        let children = tree.get(path).map(Vec::as_slice).unwrap_or_default();
        1 + children
            .iter()
            .map(|child| depth(child, groups, tree))
            .max()
            .unwrap_or(0)
    }
    let gap_for = |path: &str| {
        let deepest = children(path).iter().map(|c| depth(c, groups, &tree)).max();
        pad_for_depth(deepest.unwrap_or(0))
    };

    let mut sizes: BTreeMap<&str, (i64, i64)> = leaves
        .iter()
        .map(|(path, size)| (path.as_str(), *size))
        .collect();
    let rects = |path: &str, sizes: &BTreeMap<&str, (i64, i64)>| -> Vec<(&str, (i64, i64))> {
        children(path)
            .iter()
            .filter_map(|child| Some((*child, *sizes.get(child)?)))
            .filter(|(_, (w, h))| *w > 0 && *h > 0)
            .collect()
    };

    // Bottom-up: deepest groups first.
    let mut local: BTreeMap<&str, BTreeMap<String, (i64, i64)>> = BTreeMap::new();
    let mut ordered: Vec<&str> = groups
        .iter()
        .map(String::as_str)
        .filter(|g| !rigid(g))
        .collect();
    ordered.sort_by_key(|path| (std::cmp::Reverse(path.split('.').count()), *path));
    for group in ordered {
        let rects = rects(group, &sizes);
        let layout = pack(&rects, gap_for(group), None, true);
        let block = rects
            .iter()
            .filter_map(|(path, (w, h))| layout.get(*path).map(|(x, y)| (*x, *y, *w, *h)))
            .reduce(merge);
        sizes.insert(group, block.map_or((0, 0), |block| (block.2, block.3)));
        local.insert(group, layout);
    }

    let mut global = pack(&rects("", &sizes), gap_for(""), existing, false);
    let mut queue: Vec<String> = global
        .keys()
        .filter(|path| groups.contains(*path) && !rigid(path))
        .cloned()
        .collect();
    while let Some(group) = queue.pop() {
        let origin = global[&group];
        for (child, (x, y)) in &local[group.as_str()] {
            global.insert(child.clone(), (origin.0 + x, origin.1 + y));
            if groups.contains(child) && !rigid(child) {
                queue.push(child.clone());
            }
        }
    }
    global.retain(|path, _| leaves.contains_key(path));
    global
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sizes(items: &[(&str, (i64, i64))]) -> BTreeMap<String, (i64, i64)> {
        items.iter().map(|(p, s)| (p.to_string(), *s)).collect()
    }

    /// The positions the pcbnew-based sync this replaced gave the `simple` fixture.
    #[test]
    fn places_a_grouped_pair_where_sync_always_has() {
        let footprints = sizes(&[
            ("BMI270.C.C", (1_870_000, 970_000)),
            ("BMI270.IC", (5_100_000, 4_600_000)),
        ]);
        let groups = BTreeSet::from(["BMI270".to_string()]);
        let placed = place(&footprints, &groups, None);
        assert_eq!(placed["BMI270.C.C"], (145_950_000, 102_215_000));
        assert_eq!(placed["BMI270.IC"], (145_950_000, 103_185_000));
    }

    /// The positions it gave the `not_connected` fixture.
    #[test]
    fn places_ungrouped_footprints_where_sync_always_has() {
        let footprints = sizes(&[
            ("R1.R", (3_010_000, 1_510_000)),
            ("R2.R", (3_010_000, 1_510_000)),
        ]);
        let placed = place(&footprints, &BTreeSet::new(), None);
        assert_eq!(placed["R1.R"], (146_995_000, 104_245_000));
        assert_eq!(placed["R2.R"], (146_995_000, 102_735_000));
    }

    #[test]
    fn packs_around_existing_content_without_overlap() {
        let footprints = sizes(&[("A", (2_000_000, 1_000_000)), ("B", (1_000_000, 1_000_000))]);
        let existing = (10_000_000, 10_000_000, 5_000_000, 5_000_000);
        let placed = place(&footprints, &BTreeSet::new(), Some(existing));
        let rects: Vec<Rect> = footprints
            .iter()
            .map(|(path, (w, h))| (placed[path].0, placed[path].1, *w, *h))
            .collect();
        assert!(rects.iter().all(|r| !intersect(*r, existing)));
        assert!(!intersect(rects[0], rects[1]));
    }
}
