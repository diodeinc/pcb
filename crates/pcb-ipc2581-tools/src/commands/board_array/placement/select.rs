//! Pure tab-set selection: the fewest sites that keep a board's worst-case
//! deflection under a process load within a limit.
//!
//! Two mechanisms carry a point load on a board held by tabs. The board moves
//! as a rigid plate on its tabs, each tab a short beam between board and
//! rail with transverse, bending and twisting stiffness from its own
//! geometry, in series with the twist and bending of the rail it lands on;
//! a 3x3 solve gives that motion, so one tab is a soft cantilever hinge, two
//! collinear tabs a stiffer one, and three spread tabs rigid. And the board
//! bends locally between the load and its nearest tab, taken as a cantilever
//! strip whose effective width grows with the distance. Nothing here counts
//! tabs or sides; the count follows from thickness and size. Units are N
//! and mm.
//!
//! A tab only adds stiffness and brings support nearer, so every site at
//! once bounds what any tab set can do: a point that bends past the limit
//! even then is not something tabs can hold, so it is reported with that
//! bound rather than counted against the tabs; the limit applies to the rest.

use pcb_ir::geom::Point;

/// Material, tab and process inputs the model is derived from.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct Physics {
    /// Equivalent isotropic laminate, N/mm².
    pub youngs_modulus_mpa: f64,
    pub shear_modulus_mpa: f64,
    pub poisson_ratio: f64,
    /// The neck is a beam of this width between board and rail, its section
    /// reduced by perforation.
    pub neck_width_mm: f64,
    pub neck_perforation_factor: f64,
    /// Point load that may act anywhere on the board, N.
    pub load_n: f64,
    /// Allowed deflection under that load, mm.
    pub deflection_limit_mm: f64,
}

/// Stiffnesses derived for one board's thickness, slot and rails.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct Model {
    pub thickness_mm: f64,
    /// The rail a tab lands on: a strip of the board's thickness, this wide
    /// and held where cross rails meet it, this far apart.
    pub rail_width_mm: f64,
    pub rail_span_mm: f64,
    /// Plate flexural rigidity D = E t³ / 12(1 − ν²), N·mm.
    pub rigidity_n_mm: f64,
    /// Stiffness against board displacement across the slot, N/mm.
    pub tab_transverse_n_per_mm: f64,
    /// Stiffness against board rotation about the edge: neck bending in
    /// series with rail twist, N·mm/rad.
    pub tab_bending_n_mm: f64,
    /// Stiffness against board rotation about the tab axis: neck twist in
    /// series with rail bending, N·mm/rad.
    pub tab_twist_n_mm: f64,
    pub load_n: f64,
    pub deflection_limit_mm: f64,
    /// Farthest a load may sit from any tab before local bending alone
    /// exceeds the limit; the search prunes with it.
    pub reach_mm: f64,
    /// Manufacturing: closest two tabs may sit.
    pub min_separation_mm: f64,
}

/// A point load `d` from the nearest tab bends the board like a cantilever
/// strip about `2d` wide: F d³ / (3 D · 2d) = F d² / (6 D).
const BENDING_SPREAD: f64 = 6.0;

impl Model {
    pub fn new(
        thickness_mm: f64,
        rail_width_mm: f64,
        rail_span_mm: f64,
        neck_length_mm: f64,
        physics: Physics,
        min_separation_mm: f64,
    ) -> Self {
        let Physics {
            youngs_modulus_mpa: e,
            shear_modulus_mpa: g,
            poisson_ratio: nu,
            neck_width_mm: w,
            neck_perforation_factor: f,
            load_n,
            deflection_limit_mm,
        } = physics;
        let (t, l) = (thickness_mm, neck_length_mm);
        let neck_inertia = w * t.powi(3) / 12.0;
        let rail_inertia = rail_width_mm * t.powi(3) / 12.0;
        // Neck as a beam guided at both ends; rail loaded at mid-span between
        // its supports, by a torque for the neck's bending and by a moment
        // for the neck's twist.
        let neck_transverse = f * 12.0 * e * neck_inertia / l.powi(3);
        let neck_bending = f * 4.0 * e * neck_inertia / l;
        let neck_twist = f * g * torsion_constant(w, t) / l;
        let rail_twist = 4.0 * g * torsion_constant(rail_width_mm, t) / rail_span_mm;
        let rail_bending = 12.0 * e * rail_inertia / rail_span_mm;
        let rigidity_n_mm = e * t.powi(3) / (12.0 * (1.0 - nu * nu));
        Self {
            thickness_mm,
            rail_width_mm,
            rail_span_mm,
            rigidity_n_mm,
            tab_transverse_n_per_mm: neck_transverse,
            tab_bending_n_mm: series(neck_bending, rail_twist),
            tab_twist_n_mm: series(neck_twist, rail_bending),
            load_n,
            deflection_limit_mm,
            reach_mm: (BENDING_SPREAD * rigidity_n_mm * deflection_limit_mm / load_n).sqrt(),
            min_separation_mm,
        }
    }
}

/// Saint-Venant torsion constant of a rectangular section.
fn torsion_constant(a: f64, b: f64) -> f64 {
    let (wide, thin) = (a.max(b), a.min(b));
    wide * thin.powi(3) / 3.0 * (1.0 - 0.63 * thin / wide)
}

fn series(a: f64, b: f64) -> f64 {
    a * b / (a + b)
}

#[derive(Debug, Clone, Copy)]
pub struct Site {
    pub point: Point,
    pub outward_normal: Point,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Violation {
    NoTabs,
    Deflection {
        deflection_mm: f64,
        limit_mm: f64,
    },
    Separation {
        distance_mm: f64,
        minimum_mm: f64,
    },
    /// Load points no tab set holds, and the least any tab set could bend
    /// the worst of them.
    Unholdable {
        points: usize,
        deflection_mm: f64,
        limit_mm: f64,
    },
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoTabs => write!(f, "no candidate sites on the outline"),
            Self::Deflection {
                deflection_mm,
                limit_mm,
            } => write!(f, "deflects {deflection_mm:.2} mm, limit {limit_mm:.2}"),
            Self::Separation {
                distance_mm,
                minimum_mm,
            } => write!(f, "tabs {distance_mm:.1} mm apart, minimum {minimum_mm:.1}"),
            Self::Unholdable {
                points,
                deflection_mm,
                limit_mm,
            } => write!(
                f,
                "{points} outline points bend at least {deflection_mm:.2} mm whatever the tabs, \
                 limit {limit_mm:.2}"
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Selection {
    pub chosen: Vec<usize>,
    /// Worst deflection over the load points some tab set holds.
    pub deflection_mm: f64,
    /// Index of that load point.
    pub worst_point: Option<usize>,
    pub violations: Vec<Violation>,
    /// Whether every smaller set was exhaustively ruled out.
    pub proven: bool,
}

impl Selection {
    pub fn satisfied(&self) -> bool {
        self.violations.is_empty()
    }

    /// Fewer violations first, then less deflection.
    fn better_than(&self, other: &Self) -> bool {
        (self.violations.len(), self.deflection_mm) < (other.violations.len(), other.deflection_mm)
    }
}

/// Exhaustive search stops after this many tabs.
const EXHAUSTIVE_TABS: usize = 4;
/// Subsets the exhaustive phase may enumerate per tab count.
const EXHAUSTIVE_BUDGET: f64 = 3.0e7;

/// Fewest tabs whose worst deflection is within the limit wherever some tab
/// set holds the board. A greedy pass with pruning and swapping gives a
/// feasible set; the exhaustive search then finds the best set no larger than
/// it, smallest count first, up to `EXHAUSTIVE_TABS` and while the
/// enumeration stays within budget, which is what `proven` records. Always
/// returns a set; check `violations`, which also name the outline no tab set
/// holds.
pub fn select(sites: &[Site], loads: &[Point], model: &Model) -> Selection {
    select_with_recovery(sites, loads, model, false)
}

pub(in crate::commands::board_array) fn select_with_recovery(
    sites: &[Site],
    loads: &[Point],
    model: &Model,
    swap_blocked: bool,
) -> Selection {
    let evaluator = Evaluator::new(sites, loads, model);
    let mut selection = evaluator.fewest(swap_blocked);
    if let Some(unholdable) = evaluator.unholdable() {
        selection.violations.push(unholdable);
        selection.proven = false;
    }
    selection
}

fn combinations(n: usize, k: usize) -> f64 {
    (0..k).fold(1.0, |acc, i| acc * (n - i) as f64 / (i + 1) as f64)
}

#[derive(Clone, Copy)]
enum Move {
    Add,
    Drop,
    Swap,
}

struct Evaluator<'a> {
    sites: &'a [Site],
    model: &'a Model,
    /// Load points relative to their centroid, as rigid-plane rows [1, x, y].
    rows: Vec<[f64; 3]>,
    /// Sites relative to the same centroid.
    offsets: Vec<Point>,
    /// Distance between each pair of sites.
    spacing: Vec<Vec<f64>>,
    /// Squared distance from each site to each load point.
    distance2: Vec<Vec<f64>>,
    /// Per site, the load points within reach, as bit words.
    within_reach: Vec<Vec<u64>>,
    /// Per load point, the least any tab set bends it: every site at once.
    floor: Vec<f64>,
    /// The load points whose floor is within the limit: the ones tabs can
    /// hold, as bit words.
    holdable: Vec<u64>,
}

impl<'a> Evaluator<'a> {
    fn new(sites: &'a [Site], loads: &'a [Point], model: &'a Model) -> Self {
        let centroid = loads.iter().fold(Point::ZERO, |c, p| c + *p) / loads.len().max(1) as f64;
        let distance2: Vec<Vec<f64>> = sites
            .iter()
            .map(|site| {
                loads
                    .iter()
                    .map(|p| {
                        let d = *p - site.point;
                        d.x * d.x + d.y * d.y
                    })
                    .collect()
            })
            .collect();
        let reach2 = model.reach_mm * model.reach_mm;
        let within_reach = distance2
            .iter()
            .map(|row| bit_words(row.iter().map(|&d2| d2 <= reach2)))
            .collect();
        let mut evaluator = Self {
            sites,
            model,
            rows: loads
                .iter()
                .map(|p| [1.0, p.x - centroid.x, p.y - centroid.y])
                .collect(),
            offsets: sites.iter().map(|s| s.point - centroid).collect(),
            spacing: sites
                .iter()
                .map(|a| sites.iter().map(|b| a.point.distance_to(b.point)).collect())
                .collect(),
            distance2,
            within_reach,
            floor: Vec::new(),
            holdable: Vec::new(),
        };
        let every: Vec<usize> = (0..sites.len()).collect();
        evaluator.floor = match evaluator.rigid_compliance(&every) {
            Some(compliance) => (0..loads.len())
                .map(|j| evaluator.deflection(&compliance, &every, j))
                .collect(),
            None => vec![f64::INFINITY; loads.len()],
        };
        evaluator.holdable = bit_words(
            evaluator
                .floor
                .iter()
                .map(|&d| d <= model.deflection_limit_mm),
        );
        evaluator
    }

    /// The fewest tabs, as `select` describes.
    fn fewest(&self, swap_blocked: bool) -> Selection {
        let n = self.sites.len();
        let mut greedy = self.greedy(swap_blocked);
        let largest = if greedy.satisfied() {
            greedy.chosen.len()
        } else {
            EXHAUSTIVE_TABS
        };
        for k in 1..=largest.min(EXHAUSTIVE_TABS).min(n) {
            if combinations(n, k) > EXHAUSTIVE_BUDGET {
                return greedy;
            }
            if let Some(mut best) = self.exhaustive(k) {
                best.proven = true;
                return best;
            }
        }
        greedy.proven = greedy.satisfied() && greedy.chosen.len() <= EXHAUSTIVE_TABS + 1;
        greedy
    }

    /// Whether some tab set holds load point `j`.
    fn holdable(&self, j: usize) -> bool {
        self.holdable[j / 64] & (1 << (j % 64)) != 0
    }

    /// The load points no tab set holds, with the worst of their floors.
    fn unholdable(&self) -> Option<Violation> {
        let limit_mm = self.model.deflection_limit_mm;
        let (points, deflection_mm) = self
            .floor
            .iter()
            .filter(|&&d| d > limit_mm)
            .fold((0, 0.0f64), |(n, worst), &d| (n + 1, worst.max(d)));
        // Without sites nothing is held; that is `NoTabs`, not this.
        (points > 0 && deflection_mm.is_finite()).then_some(Violation::Unholdable {
            points,
            deflection_mm,
            limit_mm,
        })
    }

    /// Best separated pair, or the best single site when no two are clear of
    /// each other, then add whichever site helps most while adding still
    /// helps, then drop and swap tabs while that keeps the limit and lowers
    /// the deflection. Moves only ever offer sites clear of the tabs kept, so
    /// a separation violation never has to be repaired.
    fn greedy(&self, swap_blocked: bool) -> Selection {
        let n = self.sites.len();
        let seeds = (0..n)
            .map(|a| vec![a])
            .chain((0..n).flat_map(|a| (a + 1..n).map(move |b| vec![a, b])))
            .filter(|set| self.clear(set[0], &set[1..]));
        let mut incumbent = self
            .best_separated(seeds, 0)
            .unwrap_or_else(|| self.evaluate(&[]));
        while !incumbent.satisfied() {
            // An earlier tab may exclude every site that can reach the
            // worst load. More distant tabs can stiffen the rigid plane
            // indefinitely without ever fixing that local bending.
            let blocked = swap_blocked
                && incumbent.worst_point.is_some_and(|j| {
                    !(0..n).any(|i| {
                        self.within_reach[i][j / 64] & (1 << (j % 64)) != 0
                            && (incumbent.chosen.contains(&i) || self.clear(i, &incumbent.chosen))
                    })
                });
            let kind = if blocked { Move::Swap } else { Move::Add };
            match self.best_neighbor(&incumbent, kind) {
                Some(better) if better.better_than(&incumbent) => incumbent = better,
                _ => break,
            }
        }
        loop {
            let pruned = self
                .best_neighbor(&incumbent, Move::Drop)
                .filter(|s| s.satisfied());
            if let Some(pruned) = pruned {
                incumbent = pruned;
                continue;
            }
            match self.best_neighbor(&incumbent, Move::Swap) {
                Some(swapped) if swapped.satisfied() && swapped.better_than(&incumbent) => {
                    incumbent = swapped
                }
                _ => break,
            }
        }
        incumbent
    }

    /// Whether `site` is unused by and separated from every tab in `kept`.
    fn clear(&self, site: usize, kept: &[usize]) -> bool {
        kept.iter()
            .all(|&j| j != site && self.spacing[site][j] >= self.model.min_separation_mm)
    }

    /// The best selection one move away from `from`. A neighbor whose running
    /// maximum already exceeds the best one found cannot win, so its
    /// evaluation stops there; starting from the incumbent's worst point
    /// makes that happen early.
    fn best_neighbor(&self, from: &Selection, kind: Move) -> Option<Selection> {
        let n = self.sites.len();
        let k = from.chosen.len();
        let start = from.worst_point.unwrap_or(0);
        let add = |kept: Vec<usize>| {
            (0..n).filter_map(move |i| {
                if !self.clear(i, &kept) {
                    return None;
                }
                let mut next = Vec::with_capacity(kept.len() + 1);
                next.extend_from_slice(&kept);
                next.insert(kept.partition_point(|&j| j < i), i);
                Some(next)
            })
        };
        let drops = (0..k).map(|slot| without(&from.chosen, slot));
        match kind {
            Move::Add => self.best_separated(add(from.chosen.clone()), start),
            Move::Drop => self.best_separated(drops, start),
            Move::Swap => self.best_separated(drops.flat_map(add), start),
        }
    }

    /// Both seed pairs and neighbors are already separated. Stop scanning
    /// a set as soon as one load exceeds the best complete result so far.
    fn best_separated(
        &self,
        sets: impl IntoIterator<Item = Vec<usize>>,
        start: usize,
    ) -> Option<Selection> {
        let mut best: Option<Selection> = None;
        for chosen in sets {
            let bound = best.as_ref().map_or(f64::INFINITY, |b| b.deflection_mm);
            if let Some(candidate) = self.evaluate_bounded(&chosen, start, bound)
                && best.as_ref().is_none_or(|b| candidate.better_than(b))
            {
                best = Some(candidate);
            }
        }
        best
    }

    /// Best rule-satisfying `k`-subset, enumerated with separation pruning
    /// and skipping sets whose local bending alone exceeds the limit.
    fn exhaustive(&self, k: usize) -> Option<Selection> {
        let mut best: Option<Selection> = None;
        self.search(k, &mut Vec::with_capacity(k), &mut |chosen| {
            let bound = best
                .as_ref()
                .map_or(self.model.deflection_limit_mm, |b| b.deflection_mm);
            if let Some(candidate) = self.evaluate_bounded(chosen, 0, bound)
                && candidate.satisfied()
                && best.as_ref().is_none_or(|b| candidate.better_than(b))
            {
                best = Some(candidate);
            }
        });
        best
    }

    fn search(&self, k: usize, chosen: &mut Vec<usize>, visit: &mut impl FnMut(&[usize])) {
        if chosen.len() == k {
            if self.all_within_reach(chosen) {
                visit(chosen);
            }
            return;
        }
        let start = chosen.last().map_or(0, |&i| i + 1);
        for i in start..=self.sites.len() - (k - chosen.len()) {
            if self.clear(i, chosen) {
                chosen.push(i);
                self.search(k, chosen, visit);
                chosen.pop();
            }
        }
    }

    fn all_within_reach(&self, chosen: &[usize]) -> bool {
        self.holdable.iter().enumerate().all(|(w, &all)| {
            chosen
                .iter()
                .fold(0u64, |acc, &i| acc | self.within_reach[i][w])
                & all
                == all
        })
    }

    fn evaluate(&self, chosen: &[usize]) -> Selection {
        self.evaluate_bounded(chosen, 0, f64::INFINITY)
            .expect("an unbounded evaluation always completes")
    }

    /// Evaluate `chosen`, scanning load points from `start`, and give up with
    /// `None` once the deflection exceeds `bound`. Callers compare sets with
    /// the same separation state, so a larger deflection can never rank
    /// better.
    fn evaluate_bounded(&self, chosen: &[usize], start: usize, bound: f64) -> Option<Selection> {
        let model = self.model;
        let mut selection = Selection {
            chosen: chosen.to_vec(),
            deflection_mm: f64::INFINITY,
            worst_point: None,
            violations: Vec::new(),
            proven: false,
        };
        let Some(compliance) = self.rigid_compliance(chosen) else {
            selection.violations.push(Violation::NoTabs);
            return Some(selection);
        };
        selection.deflection_mm = 0.0;
        let count = self.rows.len();
        for j in (start..count).chain(0..start).filter(|&j| self.holdable(j)) {
            let d = self.deflection(&compliance, chosen, j);
            if d > selection.deflection_mm {
                (selection.worst_point, selection.deflection_mm) = (Some(j), d);
                if d > bound {
                    return None;
                }
            }
        }
        // Only compute pairwise distances for sets that survive the bound.
        let separation = chosen
            .iter()
            .enumerate()
            .flat_map(|(i, &a)| chosen[i + 1..].iter().map(move |&b| self.spacing[a][b]))
            .fold(f64::INFINITY, f64::min);
        if separation < model.min_separation_mm {
            selection.violations.push(Violation::Separation {
                distance_mm: separation,
                minimum_mm: model.min_separation_mm,
            });
        }
        if selection.deflection_mm > model.deflection_limit_mm {
            selection.violations.push(Violation::Deflection {
                deflection_mm: selection.deflection_mm,
                limit_mm: model.deflection_limit_mm,
            });
        }
        Some(selection)
    }

    /// Deflection at load point `j` on the `chosen` tabs, whose rigid plane
    /// has `compliance`: that plane's motion plus local bending from the
    /// nearest tab.
    fn deflection(&self, compliance: &[[f64; 3]; 3], chosen: &[usize], j: usize) -> f64 {
        let model = self.model;
        let nearest2 = chosen
            .iter()
            .map(|&i| self.distance2[i][j])
            .fold(f64::INFINITY, f64::min);
        model.load_n
            * (quadratic_form(compliance, &self.rows[j])
                + nearest2 / (BENDING_SPREAD * model.rigidity_n_mm))
    }

    /// Inverse stiffness of the rigid plane `[w, ∂w/∂x, ∂w/∂y]` on the chosen
    /// tabs: transverse springs at each tab, bending springs on the slope
    /// along each tab's normal, twist springs on the slope along its tangent.
    /// `None` without tabs, when the plane is free.
    fn rigid_compliance(&self, chosen: &[usize]) -> Option<[[f64; 3]; 3]> {
        let model = self.model;
        let mut k = [[0.0; 3]; 3];
        for &i in chosen {
            let p = self.offsets[i];
            let n = self.sites[i].outward_normal;
            let t = Point::new(-n.y, n.x);
            for (row, stiffness) in [
                ([1.0, p.x, p.y], model.tab_transverse_n_per_mm),
                ([0.0, n.x, n.y], model.tab_bending_n_mm),
                ([0.0, t.x, t.y], model.tab_twist_n_mm),
            ] {
                for a in 0..3 {
                    for b in 0..3 {
                        k[a][b] += stiffness * row[a] * row[b];
                    }
                }
            }
        }
        invert_symmetric(k)
    }
}

/// `flags` packed into 64-bit words.
fn bit_words(flags: impl ExactSizeIterator<Item = bool>) -> Vec<u64> {
    let mut words = vec![0u64; flags.len().div_ceil(64)];
    for (j, _) in flags.enumerate().filter(|&(_, flag)| flag) {
        words[j / 64] |= 1 << (j % 64);
    }
    words
}

/// `chosen` without the entry at `slot`.
fn without(chosen: &[usize], slot: usize) -> Vec<usize> {
    let mut next = chosen.to_vec();
    next.remove(slot);
    next
}

fn quadratic_form(m: &[[f64; 3]; 3], v: &[f64; 3]) -> f64 {
    (0..3)
        .map(|a| v[a] * (0..3).map(|b| m[a][b] * v[b]).sum::<f64>())
        .sum()
}

fn invert_symmetric(m: [[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
    let [[a, b, c], [_, d, e], [_, _, f]] = m;
    let det = a * (d * f - e * e) - b * (b * f - c * e) + c * (b * e - c * d);
    if !det.is_finite() || det.abs() <= f64::MIN_POSITIVE {
        return None;
    }
    let cofactor = [
        [d * f - e * e, c * e - b * f, b * e - c * d],
        [c * e - b * f, a * f - c * c, b * c - a * e],
        [b * e - c * d, b * c - a * e, a * d - b * b],
    ];
    Some(cofactor.map(|row| row.map(|x| x / det)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FR4: Physics = Physics {
        youngs_modulus_mpa: 22_000.0,
        shear_modulus_mpa: 4_500.0,
        poisson_ratio: 0.13,
        neck_width_mm: 2.0,
        neck_perforation_factor: 0.5,
        load_n: 5.0,
        deflection_limit_mm: 0.25,
    };

    fn model(thickness_mm: f64) -> Model {
        Model::new(thickness_mm, 6.0, 60.0, 2.0, FR4, 10.0)
    }

    #[test]
    fn a_narrow_rail_softens_the_hinge_a_tab_makes() {
        // The rail twists under a tab's bending moment, and its torsion
        // constant falls faster than its width: the rail two 2.4 mm margins
        // leave is about a quarter as stiff a hinge as a 6 mm one.
        let wide = model(1.6);
        let narrow = Model::new(1.6, 2.0, 60.0, 2.0, FR4, 10.0);
        let ratio = narrow.tab_bending_n_mm / wide.tab_bending_n_mm;
        assert!((0.15..0.3).contains(&ratio), "{ratio}");
        assert!(narrow.tab_twist_n_mm < wide.tab_twist_n_mm);
        assert_eq!(narrow.tab_transverse_n_per_mm, wide.tab_transverse_n_per_mm);
    }

    /// Rectangle `w` by `h` at the origin, sampled every mm along the outline,
    /// with candidate sites every `pitch` on all four sides.
    fn rectangle(w: f64, h: f64, pitch: f64) -> (Vec<Point>, Vec<Site>) {
        let mut outline = Vec::new();
        let mut sites = Vec::new();
        let sides = [
            (
                Point::new(0.0, 0.0),
                Point::new(1.0, 0.0),
                Point::new(0.0, -1.0),
                w,
            ),
            (
                Point::new(w, 0.0),
                Point::new(0.0, 1.0),
                Point::new(1.0, 0.0),
                h,
            ),
            (
                Point::new(w, h),
                Point::new(-1.0, 0.0),
                Point::new(0.0, 1.0),
                w,
            ),
            (
                Point::new(0.0, h),
                Point::new(0.0, -1.0),
                Point::new(-1.0, 0.0),
                h,
            ),
        ];
        for (start, tangent, normal, length) in sides {
            let mut s = 0.0;
            while s < length {
                outline.push(start + tangent * s);
                s += 1.0;
            }
            let mut s = pitch / 2.0;
            while s < length {
                sites.push(Site {
                    point: start + tangent * s,
                    outward_normal: normal,
                });
                s += pitch;
            }
        }
        (outline, sites)
    }

    fn tabs(w: f64, h: f64, thickness_mm: f64) -> Selection {
        let (outline, sites) = rectangle(w, h, 5.0);
        select(&sites, &outline, &model(thickness_mm))
    }

    #[test]
    fn swaps_a_blocking_tab_instead_of_saturating_the_other_edges() {
        let (outline, mut sites) = rectangle(60.0, 30.0, 5.0);
        // A connector occupies the first 25 mm of the bottom edge.
        sites.retain(|s| s.point.y != 0.0 || s.point.x >= 25.0);
        let selection = select_with_recovery(&sites, &outline, &model(0.7), true);
        assert!(selection.satisfied(), "{selection:?}");
    }

    #[test]
    fn stiffnesses_follow_the_beam_formulas() {
        let m = model(1.6);
        let inertia = 2.0 * 1.6f64.powi(3) / 12.0;
        assert!((m.tab_transverse_n_per_mm - 0.5 * 12.0 * 22_000.0 * inertia / 8.0).abs() < 1e-6);
        // The rail's twist limits the neck's bending stiffness.
        let neck_bending = 0.5 * 4.0 * 22_000.0 * inertia / 2.0;
        assert!(m.tab_bending_n_mm < 0.25 * neck_bending && m.tab_bending_n_mm > 0.0);
        assert!(m.tab_twist_n_mm > 0.0);
        let rigidity = 22_000.0 * 1.6f64.powi(3) / (12.0 * (1.0 - 0.13 * 0.13));
        assert!((m.rigidity_n_mm - rigidity).abs() < 1e-6);
    }

    #[test]
    fn no_sites_and_one_tab_are_reported_not_solved() {
        let (outline, sites) = rectangle(40.0, 20.0, 5.0);
        let m = model(1.6);
        let none = select(&[], &outline, &m);
        assert_eq!(none.violations, vec![Violation::NoTabs]);
        assert!(none.chosen.is_empty() && !none.proven);
        let one = Evaluator::new(&sites, &outline, &m).evaluate(&[0]);
        assert!(one.deflection_mm.is_finite());
        assert!(one.deflection_mm > m.deflection_limit_mm);
        // A lone site is still chosen, and reported as not holding the board:
        // it is every site at once, so what it cannot hold nothing can.
        let lone = select(&sites[..1], &outline, &m);
        assert_eq!(lone.chosen, vec![0]);
        assert!(matches!(
            lone.violations[..],
            [Violation::Unholdable { .. }]
        ));
    }

    #[test]
    fn count_grows_with_board_size_and_small_counts_are_proven() {
        let small = tabs(20.0, 10.0, 1.6);
        let medium = tabs(60.0, 30.0, 1.6);
        assert!(small.satisfied() && medium.satisfied());
        assert!(small.chosen.len() <= 2, "{:?}", small.chosen);
        assert!(medium.chosen.len() >= 3);
        assert!(small.proven && medium.proven);
        // A long board needs more still: see `dense_candidates_still_yield_a_separated_set`.
    }

    #[test]
    fn thinner_boards_take_more_tabs() {
        let thick = tabs(120.0, 60.0, 1.6);
        let thin = tabs(120.0, 60.0, 0.8);
        assert!(thick.satisfied() && thin.satisfied());
        assert!(
            thin.chosen.len() > thick.chosen.len(),
            "{} vs {}",
            thin.chosen.len(),
            thick.chosen.len()
        );
    }

    #[test]
    fn pairs_hinge_where_a_triangle_holds() {
        let (outline, sites) = rectangle(60.0, 30.0, 5.0);
        let m = model(1.6);
        let evaluator = Evaluator::new(&sites, &outline, &m);
        let at = |x: f64, y: f64| {
            sites
                .iter()
                .position(|s| (s.point.x - x).abs() < 1e-9 && (s.point.y - y).abs() < 1e-9)
                .unwrap()
        };
        let opposed = evaluator.evaluate(&[at(32.5, 0.0), at(32.5, 30.0)]);
        let same_edge = evaluator.evaluate(&[at(12.5, 0.0), at(47.5, 0.0)]);
        let triangle = evaluator.evaluate(&[at(32.5, 0.0), at(2.5, 30.0), at(57.5, 30.0)]);
        assert!(opposed.deflection_mm > 3.0 * triangle.deflection_mm);
        assert!(same_edge.deflection_mm > 3.0 * triangle.deflection_mm);
    }

    #[test]
    fn outline_no_site_reaches_is_reported_not_chased() {
        // A 120 x 60 board with its top edge closed to tabs, as a row of
        // right-angle headers closes it: the middle of that edge is beyond
        // the reach of every site, and no number of tabs changes its bending.
        let (outline, sites) = rectangle(120.0, 60.0, 2.5);
        let open: Vec<_> = sites.iter().copied().filter(|s| s.point.y < 60.0).collect();
        let m = model(1.2);
        let selection = select(&open, &outline, &m);
        let [
            Violation::Unholdable {
                points,
                deflection_mm,
                limit_mm,
            },
        ] = selection.violations[..]
        else {
            panic!("{:?}", selection.violations);
        };
        assert!(points > 0 && deflection_mm > limit_mm);
        // Everywhere a tab can reach is held, by an ordinary handful of tabs
        // rather than by every site on three edges.
        assert!(selection.deflection_mm <= m.deflection_limit_mm);
        assert!(selection.chosen.len() <= 6, "{:?}", selection.chosen);
    }

    #[test]
    fn outline_in_reach_that_no_tab_set_holds_is_not_chased() {
        // A thin 18 x 25.5 module open to tabs only at its top end, as
        // castellations close the rest. Its far corners sit inside the
        // local-bending reach of the side sites, yet even every site at once
        // bends them past the limit: tabs that only shave that deflection
        // are not worth adding.
        let (outline, sites) = rectangle(18.0, 25.5, 2.5);
        let open: Vec<_> = sites.iter().copied().filter(|s| s.point.y > 20.0).collect();
        let m = Model::new(0.79, 7.2, 25.5, 1.4, FR4, 4.0);
        let selection = select(&open, &outline, &m);
        assert!(
            matches!(selection.violations[..], [Violation::Unholdable { .. }]),
            "{:?}",
            selection.violations
        );
        assert_eq!(selection.chosen.len(), 3, "{:?}", selection.chosen);
    }

    #[test]
    fn dense_candidates_still_yield_a_separated_set() {
        let (outline, sites) = rectangle(250.0, 30.0, 2.5);
        let m = model(1.6);
        let selection = select(&sites, &outline, &m);
        assert!(selection.satisfied(), "{:?}", selection.violations);
        assert!(selection.chosen.len() > 4);
        // The count grows with the board: a long board takes more tabs than a
        // medium one.
        assert!(selection.chosen.len() > tabs(60.0, 30.0, 1.6).chosen.len());
        for (i, &a) in selection.chosen.iter().enumerate() {
            for &b in &selection.chosen[i + 1..] {
                assert!(sites[a].point.distance_to(sites[b].point) >= m.min_separation_mm);
            }
        }
    }

    #[test]
    fn crowded_candidates_report_separation_instead_of_failing() {
        let (outline, sites) = rectangle(60.0, 30.0, 5.0);
        let crowded: Vec<_> = sites
            .iter()
            .copied()
            .filter(|s| s.point.x < 12.0 && s.point.y == 0.0)
            .collect();
        let selection = select(&crowded, &outline, &model(1.6));
        assert!(!selection.chosen.is_empty());
        assert!(!selection.satisfied());
    }
}
