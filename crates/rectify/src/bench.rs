//! Benchmark the solver against a set of `.kicad_mod` files on disk.
//!
//! Each footprint's stored `(rotate ...)` / `(offset ...)` is treated as
//! ground truth. Before solving, the benchmark gives the solver a deterministic
//! randomized initial `(rotate ...)` / `(offset ...)` so solver priors cannot
//! accidentally use the answer key as their starting point. A footprint passes
//! when (a) the predicted rotation matches the stored transform and (b) the
//! predicted offset is within the L∞ tolerance of the stored offset (applied
//! uniformly to X, Y, Z).
//!
//! Two preset modes:
//!
//! | Mode     | Offset tolerance | Z-rotation equivalence |
//! |----------|------------------|------------------------|
//! | `loose`  | 0.20 mm L∞       | allowed                |
//! | `strict` | 0.10 mm L∞       | **not** allowed        |
//!
//! In addition to thresholded pass/fail counts, the bench emits a continuous
//! `reward_score` in `[0, 1]` so optimization runs can see progress before a
//! footprint flips all the way from fail to pass.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use pcb_ir::geom::{Affine2, Mirror, Point};
use rayon::prelude::*;
use serde::Serialize;

use crate::footprint::{self, FootprintData, FootprintKind};
use crate::fs_util;
use crate::geometry::Drill;
use crate::pose::{
    EulerPose, KICAD_ROTATION_ORDER, KICAD_ROTATION_SIGNS, RotationMatch, apply_mat,
    candidate_poses, classify_rotation, matrix_key_for_pose,
};
use crate::progress::batch_bar;
use crate::raster::board_frame_matrix;
use crate::solver::{self, CandidateResult};

/// Offset tolerance for `--mode loose` (default).
const LOOSE_TOLERANCE_MM: f64 = 0.20;
/// Offset tolerance for `--mode strict`.
const STRICT_TOLERANCE_MM: f64 = 0.10;
/// Stable default seed for benchmark initial-transform randomization.
pub const DEFAULT_INITIAL_TRANSFORM_SEED: u64 = 1;

const RANDOM_OFFSET_XY_MIN_ABS_MM: f64 = 1.0;
const RANDOM_OFFSET_XY_MAX_ABS_MM: f64 = 5.0;
const RANDOM_OFFSET_Z_MIN_ABS_MM: f64 = 0.5;
const RANDOM_OFFSET_Z_MAX_ABS_MM: f64 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchMode {
    Loose,
    Strict,
}

impl BenchMode {
    pub fn tolerance_mm(self) -> f64 {
        match self {
            BenchMode::Loose => LOOSE_TOLERANCE_MM,
            BenchMode::Strict => STRICT_TOLERANCE_MM,
        }
    }

    /// An error equal to the tolerance passes. The slack covers the rounding of
    /// STEP coordinates to `f32`, about 1e-5 mm at 100 mm from the origin.
    fn accepts_offset_error(self, l_inf_mm: f64) -> bool {
        const ROUNDING_MM: f64 = 1e-4;
        l_inf_mm <= self.tolerance_mm() + ROUNDING_MM
    }

    /// Strict mode requires exact rotation (no Z-rotation equivalence),
    /// so that future improvements to pin-1 / marking detection can be
    /// measured. Loose mode allows Z-rotation equivalence since the
    /// solver currently cannot distinguish symmetric orientations.
    pub fn allows_z_rotation(self) -> bool {
        matches!(self, BenchMode::Loose)
    }

    pub fn label(self) -> &'static str {
        match self {
            BenchMode::Loose => "loose",
            BenchMode::Strict => "strict",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchKindFilter {
    All,
    Smd,
    Tht,
    Mixed,
}

impl BenchKindFilter {
    fn label(self) -> &'static str {
        match self {
            BenchKindFilter::All => "all",
            BenchKindFilter::Smd => "smd",
            BenchKindFilter::Tht => "tht",
            BenchKindFilter::Mixed => "mixed",
        }
    }

    fn matches(self, kind: FootprintKind) -> bool {
        match self {
            BenchKindFilter::All => true,
            BenchKindFilter::Smd => kind == FootprintKind::SmdOnly,
            BenchKindFilter::Tht => kind == FootprintKind::ThtOnly,
            BenchKindFilter::Mixed => kind == FootprintKind::Mixed,
        }
    }
}

pub struct Args {
    pub paths: Vec<PathBuf>,
    pub mode: BenchMode,
    pub kind: BenchKindFilter,
    pub limit: Option<usize>,
    pub jobs: Option<usize>,
    pub jsonl: bool,
    pub randomize_initial_transform: bool,
    pub initial_transform_seed: u64,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct EvalRecord {
    pub(crate) path: String,
    pub(crate) status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) footprint_kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) predicted_rotate: Option<[i32; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) predicted_offset: Option<[f64; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) predicted_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) translation_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) initial_rotate: Option<[i32; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) initial_offset: Option<[f64; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) repo_rotate: Option<[i32; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) repo_offset: Option<[f64; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) offset_l_inf_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) xy_l_inf_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) z_diff_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rotation_match: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reward_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

#[derive(Default, Serialize)]
struct ChoiceStats {
    translation_source: BTreeMap<String, usize>,
    rotation_match: BTreeMap<String, usize>,
    status_by_translation_source: BTreeMap<String, BTreeMap<String, usize>>,
}

impl ChoiceStats {
    fn add(&mut self, record: &EvalRecord) {
        let status = record.status.to_string();
        if let Some(source) = record.translation_source.as_deref() {
            inc(&mut self.translation_source, source);
            inc_nested(&mut self.status_by_translation_source, source, &status);
        }
        if let Some(rotation) = record.rotation_match {
            inc(&mut self.rotation_match, rotation);
        }
    }
}

fn inc(map: &mut BTreeMap<String, usize>, key: &str) {
    *map.entry(key.to_string()).or_insert(0) += 1;
}

fn inc_nested(map: &mut BTreeMap<String, BTreeMap<String, usize>>, outer: &str, inner: &str) {
    inc(map.entry(outer.to_string()).or_default(), inner);
}

#[derive(Default)]
struct BenchStats {
    pass: usize,
    fail: usize,
    skip: usize,
    error: usize,
    exact_rotation: usize,
    z_rotation: usize,
    mismatch_rotation: usize,
    reward_sum: f64,
    offset_l_inf_errors_mm: Vec<f64>,
    xy_l_inf_errors_mm: Vec<f64>,
    z_diff_errors_mm: Vec<f64>,
}

impl BenchStats {
    fn add(&mut self, record: &EvalRecord) {
        match record.status {
            "pass" => self.pass += 1,
            "fail" => self.fail += 1,
            "skip" => self.skip += 1,
            "error" => self.error += 1,
            _ => {}
        }
        match record.rotation_match {
            Some("exact") => self.exact_rotation += 1,
            Some("z_rotation") => self.z_rotation += 1,
            Some("mismatch") => self.mismatch_rotation += 1,
            _ => {}
        }
        if let Some(reward) = record.reward_score {
            self.reward_sum += reward;
        }
        if let Some(l_inf) = record.offset_l_inf_mm {
            self.offset_l_inf_errors_mm.push(l_inf);
        }
        if let Some(xy) = record.xy_l_inf_mm {
            self.xy_l_inf_errors_mm.push(xy);
        }
        if let Some(z) = record.z_diff_mm {
            self.z_diff_errors_mm.push(z);
        }
    }

    fn inferred(&self) -> usize {
        self.pass + self.fail
    }

    fn total(&self) -> usize {
        self.pass + self.fail + self.skip + self.error
    }

    fn pass_rate(&self) -> f64 {
        rate(self.pass, self.inferred())
    }

    fn reward_score(&self) -> f64 {
        rate_f64(self.reward_sum, self.inferred())
    }

    fn to_json(&self) -> serde_json::Value {
        let inferred = self.inferred();
        serde_json::json!({
            "total": self.total(),
            "inferred": inferred,
            "pass": self.pass,
            "fail": self.fail,
            "skip": self.skip,
            "error": self.error,
            "pass_rate": self.pass_rate(),
            "reward_score": self.reward_score(),
            "exact_rotation_rate": rate(self.exact_rotation, inferred),
            "z_rotation_rate": rate(self.z_rotation, inferred),
            "rotation_mismatch_rate": rate(self.mismatch_rotation, inferred),
            "mean_offset_l_inf_mm": mean(&self.offset_l_inf_errors_mm),
            "median_offset_l_inf_mm": quantile_nearest_rank(&self.offset_l_inf_errors_mm, 0.50),
            "p95_offset_l_inf_mm": quantile_nearest_rank(&self.offset_l_inf_errors_mm, 0.95),
            "mean_xy_l_inf_mm": mean(&self.xy_l_inf_errors_mm),
            "median_xy_l_inf_mm": quantile_nearest_rank(&self.xy_l_inf_errors_mm, 0.50),
            "p95_xy_l_inf_mm": quantile_nearest_rank(&self.xy_l_inf_errors_mm, 0.95),
            "mean_z_diff_mm": mean(&self.z_diff_errors_mm),
            "median_z_diff_mm": quantile_nearest_rank(&self.z_diff_errors_mm, 0.50),
            "p95_z_diff_mm": quantile_nearest_rank(&self.z_diff_errors_mm, 0.95),
        })
    }
}

pub fn run(args: Args) -> Result<()> {
    if args.paths.is_empty() {
        bail!("rectify bench requires at least one path (file or directory)");
    }
    if let Some(jobs) = args.jobs {
        rayon::ThreadPoolBuilder::new()
            .num_threads(jobs)
            .build_global()
            .ok();
    }

    let mut footprints: Vec<PathBuf> = Vec::new();
    for root in &args.paths {
        fs_util::collect_footprints(root, &mut footprints)
            .with_context(|| format!("scanning {}", root.display()))?;
    }
    footprints.sort();
    footprints.dedup();
    if args.kind != BenchKindFilter::All {
        footprints.retain(|path| match footprint::parse(path) {
            Ok(fp) => args.kind.matches(fp.footprint_kind()),
            // Keep malformed footprints in filtered runs so they are reported
            // as errors rather than silently disappearing from the benchmark.
            Err(_) => true,
        });
    }

    let total = args.limit.unwrap_or(footprints.len()).min(footprints.len());
    let tolerance = args.mode.tolerance_mm();
    let mode_label = args.mode.label();
    let kind_label = args.kind.label();
    eprintln!(
        "rectify bench ({mode_label}, kind={kind_label}): {total} footprints, ±{tolerance} mm L∞"
    );
    if args.randomize_initial_transform {
        eprintln!(
            "  initial transforms randomized with seed={} (XY delta {:.1}..{:.1} mm, Z delta {:.1}..{:.1} mm)",
            args.initial_transform_seed,
            RANDOM_OFFSET_XY_MIN_ABS_MM,
            RANDOM_OFFSET_XY_MAX_ABS_MM,
            RANDOM_OFFSET_Z_MIN_ABS_MM,
            RANDOM_OFFSET_Z_MAX_ABS_MM,
        );
    } else {
        eprintln!("  initial transforms use the stored footprint values");
    }

    let selected: Vec<PathBuf> = footprints.into_iter().take(total).collect();
    let bar = batch_bar(total as u64, "bench", args.jsonl);
    let records: Vec<EvalRecord> = selected
        .par_iter()
        .map(|path| {
            let record = evaluate_one(
                path,
                args.mode,
                args.randomize_initial_transform,
                args.initial_transform_seed,
            );
            if !args.jsonl {
                bar.set_message(format!(
                    "{:<6} {}",
                    record.status,
                    display_path(path, &args.paths)
                ));
            }
            bar.inc(1);
            record
        })
        .collect();
    bar.finish_and_clear();

    let mut stats = BenchStats::default();
    let mut by_kind: BTreeMap<&'static str, BenchStats> = BTreeMap::new();
    let mut choices = ChoiceStats::default();
    for record in &records {
        stats.add(record);
        choices.add(record);
        if let Some(kind) = record.footprint_kind {
            by_kind.entry(kind).or_default().add(record);
        }
        if args.jsonl {
            println!("{}", serde_json::to_string(record)?);
        }
    }

    let inferred = stats.inferred();
    let pass = stats.pass;
    let fail = stats.fail;
    let skip = stats.skip;
    let error = stats.error;
    let pass_rate = stats.pass_rate();
    let reward_score = stats.reward_score();
    let exact_rotation_rate = rate(stats.exact_rotation, inferred);
    let p95_offset_l_inf_mm = quantile_nearest_rank(&stats.offset_l_inf_errors_mm, 0.95);
    let by_footprint_kind = by_kind
        .iter()
        .map(|(kind, stats)| ((*kind).to_string(), stats.to_json()))
        .collect::<serde_json::Map<_, _>>();
    let summary = serde_json::json!({
        "kind": "summary",
        "mode": mode_label,
        "kind_filter": kind_label,
        "tolerance_mm": tolerance,
        "randomized_initial_transform": args.randomize_initial_transform,
        "initial_transform_seed": args.initial_transform_seed,
        "total": total,
        "inferred": inferred,
        "pass": pass,
        "fail": fail,
        "skip": skip,
        "error": error,
        "pass_rate": pass_rate,
        "reward_score": reward_score,
        "exact_rotation_rate": exact_rotation_rate,
        "z_rotation_rate": rate(stats.z_rotation, inferred),
        "rotation_mismatch_rate": rate(stats.mismatch_rotation, inferred),
        "mean_offset_l_inf_mm": mean(&stats.offset_l_inf_errors_mm),
        "median_offset_l_inf_mm": quantile_nearest_rank(&stats.offset_l_inf_errors_mm, 0.50),
        "p95_offset_l_inf_mm": p95_offset_l_inf_mm,
        "mean_xy_l_inf_mm": mean(&stats.xy_l_inf_errors_mm),
        "median_xy_l_inf_mm": quantile_nearest_rank(&stats.xy_l_inf_errors_mm, 0.50),
        "p95_xy_l_inf_mm": quantile_nearest_rank(&stats.xy_l_inf_errors_mm, 0.95),
        "mean_z_diff_mm": mean(&stats.z_diff_errors_mm),
        "median_z_diff_mm": quantile_nearest_rank(&stats.z_diff_errors_mm, 0.50),
        "p95_z_diff_mm": quantile_nearest_rank(&stats.z_diff_errors_mm, 0.95),
        "by_footprint_kind": by_footprint_kind,
        "choices": &choices,
    });
    if args.jsonl {
        println!("{}", summary);
    } else {
        // Machine-readable metric line on stdout for autoresearch / CI.
        // Skipped in --jsonl mode to keep the stdout stream valid JSONL
        // (the summary record already contains pass_rate).
        println!("METRIC pass_rate={pass_rate:.6}");
        println!("METRIC reward_score={reward_score:.6}");
        println!("METRIC exact_rotation_rate={exact_rotation_rate:.6}");
        println!("METRIC p95_offset_l_inf_mm={p95_offset_l_inf_mm:.6}");
        for (kind, stats) in &by_kind {
            println!("METRIC {kind}_pass_rate={:.6}", stats.pass_rate());
            println!("METRIC {kind}_reward_score={:.6}", stats.reward_score());
            println!(
                "METRIC {kind}_p95_offset_l_inf_mm={:.6}",
                quantile_nearest_rank(&stats.offset_l_inf_errors_mm, 0.95)
            );
        }
    }

    let pct = |num: usize, denom: usize| {
        if denom == 0 {
            0.0
        } else {
            100.0 * (num as f64) / (denom as f64)
        }
    };
    eprintln!(
        "rectify bench summary ({mode_label}, kind={kind_label}): pass={pass}/{inferred} ({:.2}%) \
         fail={fail} skip={skip} error={error} reward={reward_score:.4} \
         exact_rot={:.2}% p95_l_inf={p95_offset_l_inf_mm:.3} mm",
        pct(pass, inferred),
        exact_rotation_rate * 100.0,
    );
    for (kind, stats) in &by_kind {
        let inferred = stats.inferred();
        eprintln!(
            "  {kind}: pass={}/{} ({:.2}%) fail={} skip={} error={} reward={:.4}",
            stats.pass,
            inferred,
            pct(stats.pass, inferred),
            stats.fail,
            stats.skip,
            stats.error,
            stats.reward_score(),
        );
    }
    log_choice_counts("translation_source", &choices.translation_source);
    log_choice_counts("rotation_match", &choices.rotation_match);
    log_nested_choice_counts(
        "translation_source_status",
        &choices.status_by_translation_source,
    );
    Ok(())
}

fn log_choice_counts(label: &str, counts: &BTreeMap<String, usize>) {
    if counts.is_empty() {
        return;
    }
    eprintln!("  {label} choices:");
    for (key, count) in counts {
        eprintln!("    {key}: {count}");
    }
}

fn log_nested_choice_counts(label: &str, counts: &BTreeMap<String, BTreeMap<String, usize>>) {
    if counts.is_empty() {
        return;
    }
    eprintln!("  {label} choices:");
    for (key, inner) in counts {
        let parts: Vec<String> = inner
            .iter()
            .map(|(status, count)| format!("{status}={count}"))
            .collect();
        eprintln!("    {key}: {}", parts.join(", "));
    }
}

fn rate(num: usize, denom: usize) -> f64 {
    if denom == 0 {
        0.0
    } else {
        (num as f64) / (denom as f64)
    }
}

fn rate_f64(num: f64, denom: usize) -> f64 {
    if denom == 0 {
        0.0
    } else {
        num / (denom as f64)
    }
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / (values.len() as f64)
    }
}

fn quantile_nearest_rank(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let q = q.clamp(0.0, 1.0);
    let rank = ((sorted.len() as f64) * q).ceil().max(1.0) as usize - 1;
    sorted[rank]
}

fn rotation_credit(rotation: RotationMatch) -> f64 {
    match rotation {
        RotationMatch::Exact => 1.0,
        RotationMatch::ZRotation => 0.5,
        RotationMatch::Mismatch => 0.0,
    }
}

fn offset_credit(l_inf_mm: f64, tolerance_mm: f64) -> f64 {
    1.0 / (1.0 + l_inf_mm / tolerance_mm.max(f64::EPSILON))
}

fn reward_score(rotation: RotationMatch, l_inf_mm: f64, tolerance_mm: f64) -> f64 {
    0.5 * rotation_credit(rotation) + 0.5 * offset_credit(l_inf_mm, tolerance_mm)
}

fn display_path(path: &Path, roots: &[PathBuf]) -> String {
    for root in roots {
        if let Ok(rel) = path.strip_prefix(root) {
            return rel.display().to_string();
        }
    }
    path.display().to_string()
}

pub(crate) fn evaluate_one(
    path: &Path,
    mode: BenchMode,
    randomize_initial_transform: bool,
    initial_transform_seed: u64,
) -> EvalRecord {
    let rel = path.display().to_string();
    EvalRecord {
        path: rel,
        ..try_evaluate(
            path,
            mode,
            randomize_initial_transform,
            initial_transform_seed,
        )
    }
}

fn empty_record(status: &'static str) -> EvalRecord {
    EvalRecord {
        path: String::new(),
        status,
        footprint_kind: None,
        model_path: None,
        predicted_rotate: None,
        predicted_offset: None,
        predicted_score: None,
        translation_source: None,
        initial_rotate: None,
        initial_offset: None,
        repo_rotate: None,
        repo_offset: None,
        offset_l_inf_mm: None,
        xy_l_inf_mm: None,
        z_diff_mm: None,
        rotation_match: None,
        reward_score: None,
        error: None,
    }
}

fn try_evaluate(
    path: &Path,
    mode: BenchMode,
    randomize_initial_transform: bool,
    initial_transform_seed: u64,
) -> EvalRecord {
    let mut fp: FootprintData = match footprint::parse(path) {
        Ok(f) => f,
        Err(err) => {
            return EvalRecord {
                error: Some(format!("{err:#}")),
                ..empty_record("error")
            };
        }
    };
    let footprint_kind = fp.footprint_kind();
    let footprint_kind_label = footprint_kind.label();
    let model_spec = match fp.require_model() {
        Ok(m) => m.clone(),
        Err(_) => {
            return EvalRecord {
                footprint_kind: Some(footprint_kind_label),
                ..empty_record("skip")
            };
        }
    };
    let repo_rotate = model_spec.rotate;
    let repo_offset = model_spec.offset;
    let model_path = model_spec.path.clone();
    let initial_transform = if randomize_initial_transform {
        randomized_initial_transform(path, &fp, repo_rotate, repo_offset, initial_transform_seed)
    } else {
        InitialTransform {
            rotate: repo_rotate,
            offset: repo_offset,
        }
    };
    if let Some(model) = fp.model.as_mut() {
        model.rotate = initial_transform.rotate;
        model.offset = initial_transform.offset;
    }
    let best = match solver::solve_best(&fp) {
        Ok(best) => best,
        Err(err) => {
            return EvalRecord {
                footprint_kind: Some(footprint_kind_label),
                model_path: Some(model_path.clone()),
                error: Some(format!("{err:#}")),
                ..empty_record("error")
            };
        }
    };
    let predicted = best.pose;
    let predicted_offset = best.offset();
    let (rotation, offset_errors, passes) = compare(&fp, &best, repo_rotate, repo_offset, mode);
    let l_inf = offset_errors.l_inf_mm;
    let xy_l_inf = offset_errors.xy_l_inf_mm;
    let z_diff = offset_errors.z_diff_mm;
    let status = if passes { "pass" } else { "fail" };
    let reward = reward_score(rotation, l_inf, mode.tolerance_mm());

    EvalRecord {
        path: String::new(),
        status,
        footprint_kind: Some(footprint_kind_label),
        model_path: Some(model_path),
        predicted_rotate: Some([predicted.x, predicted.y, predicted.z]),
        predicted_offset: Some(predicted_offset),
        predicted_score: Some(best.score),
        translation_source: Some(best.translation_source),
        initial_rotate: Some([
            initial_transform.rotate.x,
            initial_transform.rotate.y,
            initial_transform.rotate.z,
        ]),
        initial_offset: Some(initial_transform.offset),
        repo_rotate: Some([repo_rotate.x, repo_rotate.y, repo_rotate.z]),
        repo_offset: Some(repo_offset),
        offset_l_inf_mm: Some(l_inf),
        xy_l_inf_mm: Some(xy_l_inf),
        z_diff_mm: Some(z_diff),
        rotation_match: Some(match rotation {
            RotationMatch::Exact => "exact",
            RotationMatch::ZRotation => "z_rotation",
            RotationMatch::Mismatch => "mismatch",
        }),
        reward_score: Some(reward),
        error: None,
    }
}

/// Compares a placement with a stored transform. The flag tells whether it passes.
///
/// L∞ across all three axes, uniform tolerance. In loose mode, Z-rotation
/// equivalent poses are accepted, so compare the offset in the best equivalent Z
/// frame rather than penalizing a valid 90/180/270-degree in-plane representation.
fn compare(
    fp: &FootprintData,
    predicted: &CandidateResult,
    repo_rotate: EulerPose,
    repo_offset: [f64; 3],
    mode: BenchMode,
) -> (RotationMatch, OffsetErrors, bool) {
    let raw_rotation = classify_rotation(predicted.pose, repo_rotate);
    let rotation = effective_rotation_match(fp, predicted.pose, repo_rotate, raw_rotation);
    let errors = offset_errors(predicted.offset(), repo_offset, rotation, mode);
    let rotation_ok = if mode.allows_z_rotation() {
        rotation.is_equivalent()
    } else {
        rotation == RotationMatch::Exact
    };
    let passes = rotation_ok && mode.accepts_offset_error(errors.l_inf_mm);
    (rotation, errors, passes)
}

/// Prints one JSON record per footprint with every placement the solver scores,
/// as input for `scripts/fit.py`. Each row of `placements` holds whether the
/// placement passes in loose mode, its score, and the values named by `features`.
///
/// `move_origin` gives each STEP file an arbitrary origin.
pub fn print_evidence(paths: &[PathBuf], move_origin: bool) -> Result<()> {
    let mut footprints: Vec<PathBuf> = Vec::new();
    for root in paths {
        fs_util::collect_footprints(root, &mut footprints)
            .with_context(|| format!("scanning {}", root.display()))?;
    }
    footprints.sort();
    footprints.dedup();
    footprints.par_iter().for_each(|path| {
        let record = evidence_record(path, move_origin)
            .unwrap_or_else(|err| serde_json::json!({ "error": format!("{err:#}") }));
        println!("{}", serde_json::json!({ "path": path, "record": record }));
    });
    Ok(())
}

fn evidence_record(path: &Path, move_origin: bool) -> Result<serde_json::Value> {
    let fp = footprint::parse(path)?;
    let model = fp.require_model()?;
    let mut origin = [0.0; 3];
    let mut offset = model.offset;
    if move_origin {
        let seed = DEFAULT_INITIAL_TRANSFORM_SEED;
        let zero = EulerPose::new(0, 0, 0);
        origin = randomized_initial_transform_for_key(&fp.name, zero, origin, seed).offset;
        let [x, y, z] = apply_mat(&board_frame_matrix(model.rotate), origin);
        offset = [offset[0] + x, offset[1] - y, offset[2] + z];
    }
    let mut features = Vec::new();
    let mut placements = Vec::new();
    for (candidate, evidence) in solver::placements(&fp, origin)? {
        let (_, _, passes) = compare(&fp, &candidate, model.rotate, offset, BenchMode::Loose);
        let serde_json::Value::Object(values) = serde_json::to_value(evidence)? else {
            bail!("evidence is not a set of named values");
        };
        if features.is_empty() {
            features = values.keys().cloned().collect();
        }
        let mut row = vec![f64::from(u8::from(passes)), candidate.score];
        row.extend(values.values().filter_map(|value| value.as_f64()));
        placements.push(row);
    }
    Ok(serde_json::json!({ "features": features, "placements": placements }))
}

fn effective_rotation_match(
    fp: &FootprintData,
    predicted: EulerPose,
    repo: EulerPose,
    rotation: RotationMatch,
) -> RotationMatch {
    if rotation != RotationMatch::ZRotation {
        return rotation;
    }
    let Some(delta_z) = z_rotation_delta(predicted, repo) else {
        return rotation;
    };
    if drills_allow_z_rotation(fp, delta_z) {
        rotation
    } else {
        RotationMatch::Mismatch
    }
}

fn z_rotation_delta(predicted: EulerPose, repo: EulerPose) -> Option<i32> {
    let predicted_key = matrix_key_for_pose(predicted, KICAD_ROTATION_ORDER, KICAD_ROTATION_SIGNS);
    for &delta_z in &[90, 180, 270] {
        let rotated = EulerPose::new(repo.x, repo.y, repo.z + delta_z);
        let rotated_key = matrix_key_for_pose(rotated, KICAD_ROTATION_ORDER, KICAD_ROTATION_SIGNS);
        if predicted_key == rotated_key {
            return Some(delta_z);
        }
    }
    None
}

fn drills_allow_z_rotation(fp: &FootprintData, delta_z: i32) -> bool {
    let drills: Vec<&Drill> = fp.drills().collect();
    fp.mechanical_drills.is_empty() || drill_pattern_allows_z_rotation(&drills, delta_z)
}

/// True when turning the holes about their common center puts each on another.
fn drill_pattern_allows_z_rotation(drills: &[&Drill], delta_z: i32) -> bool {
    const TOL_MM: f64 = 0.05;

    let sum = drills
        .iter()
        .fold(Point::ZERO, |sum, drill| sum + drill.center());
    let center = sum / drills.len() as f64;
    let turn = Affine2::placement(center, delta_z.into(), Mirror::NONE, 1.0);
    let mut unmatched = drills.to_vec();
    drills.iter().all(|drill| {
        let [a, b] = drill.ends.map(|end| turn.transform_point(end - center));
        let is_match = |other: &&Drill| {
            let [c, d] = other.ends;
            let apart = |c, d| a.distance_to(c).max(b.distance_to(d));
            (drill.diameter - other.diameter).abs() <= TOL_MM
                && apart(c, d).min(apart(d, c)) <= TOL_MM
        };
        let found = unmatched.iter().position(is_match);
        found.map(|index| unmatched.swap_remove(index)).is_some()
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct InitialTransform {
    rotate: EulerPose,
    offset: [f64; 3],
}

fn randomized_initial_transform(
    path: &Path,
    fp: &FootprintData,
    repo_rotate: EulerPose,
    repo_offset: [f64; 3],
    seed: u64,
) -> InitialTransform {
    let key = format!(
        "{}\n{}\n{}\n{}:{}:{}\n{:.6}:{:.6}:{:.6}",
        path.display(),
        fp.name,
        fp.model
            .as_ref()
            .map(|model| model.filename.as_str())
            .unwrap_or(""),
        repo_rotate.x,
        repo_rotate.y,
        repo_rotate.z,
        repo_offset[0],
        repo_offset[1],
        repo_offset[2],
    );
    randomized_initial_transform_for_key(&key, repo_rotate, repo_offset, seed)
}

fn randomized_initial_transform_for_key(
    key: &str,
    repo_rotate: EulerPose,
    repo_offset: [f64; 3],
    seed: u64,
) -> InitialTransform {
    let mut state = fnv1a64_with_seed(key.as_bytes(), seed);
    let mismatched_poses: Vec<EulerPose> = candidate_poses()
        .into_iter()
        .filter(|&pose| classify_rotation(pose, repo_rotate) == RotationMatch::Mismatch)
        .collect();
    let rotate = if mismatched_poses.is_empty() {
        repo_rotate
    } else {
        let idx = (splitmix64(&mut state) as usize) % mismatched_poses.len();
        mismatched_poses[idx]
    };
    let offset = [
        repo_offset[0]
            + signed_delta(
                &mut state,
                RANDOM_OFFSET_XY_MIN_ABS_MM,
                RANDOM_OFFSET_XY_MAX_ABS_MM,
            ),
        repo_offset[1]
            + signed_delta(
                &mut state,
                RANDOM_OFFSET_XY_MIN_ABS_MM,
                RANDOM_OFFSET_XY_MAX_ABS_MM,
            ),
        repo_offset[2]
            + signed_delta(
                &mut state,
                RANDOM_OFFSET_Z_MIN_ABS_MM,
                RANDOM_OFFSET_Z_MAX_ABS_MM,
            ),
    ];
    InitialTransform { rotate, offset }
}

fn fnv1a64_with_seed(bytes: &[u8], seed: u64) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64 ^ seed;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut value = *state;
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

fn unit_f64(state: &mut u64) -> f64 {
    const SCALE: f64 = 1.0 / ((1u64 << 53) as f64);
    ((splitmix64(state) >> 11) as f64) * SCALE
}

fn signed_delta(state: &mut u64, min_abs: f64, max_abs: f64) -> f64 {
    let sign = if splitmix64(state) & 1 == 0 {
        -1.0
    } else {
        1.0
    };
    sign * (min_abs + unit_f64(state) * (max_abs - min_abs))
}

fn l_infinity(a: [f64; 3], b: [f64; 3]) -> f64 {
    let dx = (a[0] - b[0]).abs();
    let dy = (a[1] - b[1]).abs();
    let dz = (a[2] - b[2]).abs();
    dx.max(dy).max(dz)
}

fn xy_l_infinity(a: [f64; 3], b: [f64; 3]) -> f64 {
    let dx = (a[0] - b[0]).abs();
    let dy = (a[1] - b[1]).abs();
    dx.max(dy)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct OffsetErrors {
    pub(crate) l_inf_mm: f64,
    pub(crate) xy_l_inf_mm: f64,
    pub(crate) z_diff_mm: f64,
}

pub(crate) fn offset_errors(
    predicted: [f64; 3],
    repo: [f64; 3],
    rotation: RotationMatch,
    mode: BenchMode,
) -> OffsetErrors {
    let candidates: &[i32] = if mode.allows_z_rotation() && rotation == RotationMatch::ZRotation {
        &[0, 90, 180, 270]
    } else {
        &[0]
    };
    candidates
        .iter()
        .map(|&z| {
            let rotated = rotate_offset_z(predicted, z);
            OffsetErrors {
                l_inf_mm: l_infinity(rotated, repo),
                xy_l_inf_mm: xy_l_infinity(rotated, repo),
                z_diff_mm: (rotated[2] - repo[2]).abs(),
            }
        })
        .min_by(|a, b| {
            a.l_inf_mm
                .partial_cmp(&b.l_inf_mm)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(OffsetErrors {
            l_inf_mm: l_infinity(predicted, repo),
            xy_l_inf_mm: xy_l_infinity(predicted, repo),
            z_diff_mm: (predicted[2] - repo[2]).abs(),
        })
}

fn rotate_offset_z(offset: [f64; 3], degrees: i32) -> [f64; 3] {
    match degrees.rem_euclid(360) {
        90 => [-offset[1], offset[0], offset[2]],
        180 => [-offset[0], -offset[1], offset[2]],
        270 => [offset[1], -offset[0], offset[2]],
        _ => offset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reward_score_gives_partial_credit_before_pass_threshold() {
        let reward = reward_score(RotationMatch::Exact, 0.15, STRICT_TOLERANCE_MM);
        assert!(reward > 0.5, "expected smooth partial credit, got {reward}");
        assert!(
            reward < 1.0,
            "reward should remain below perfect, got {reward}"
        );
    }

    #[test]
    fn offset_error_equal_to_the_tolerance_passes() {
        let rounded = f64::from(0.2_f32);
        assert!(rounded > LOOSE_TOLERANCE_MM);
        assert!(BenchMode::Loose.accepts_offset_error(rounded));
        assert!(!BenchMode::Loose.accepts_offset_error(0.201));
    }

    #[test]
    fn quantile_nearest_rank_uses_sorted_offsets() {
        let values = [0.4, 0.1, 0.2, 0.3];
        assert_eq!(quantile_nearest_rank(&values, 0.50), 0.2);
        assert_eq!(quantile_nearest_rank(&values, 0.95), 0.4);
    }

    #[test]
    fn randomized_initial_transform_is_stable_and_not_the_answer_key() {
        let repo_rotate = EulerPose::new(0, 0, 0);
        let repo_offset = [1.0, 2.0, 3.0];
        let first =
            randomized_initial_transform_for_key("same-footprint", repo_rotate, repo_offset, 7);
        let second =
            randomized_initial_transform_for_key("same-footprint", repo_rotate, repo_offset, 7);

        assert_eq!(first, second);
        assert_eq!(
            classify_rotation(first.rotate, repo_rotate),
            RotationMatch::Mismatch
        );
        assert!(xy_l_infinity(first.offset, repo_offset) >= RANDOM_OFFSET_XY_MIN_ABS_MM);
        assert!((first.offset[2] - repo_offset[2]).abs() >= RANDOM_OFFSET_Z_MIN_ABS_MM);
    }

    #[test]
    fn randomized_initial_transform_changes_with_seed() {
        let repo_rotate = EulerPose::new(0, 0, 0);
        let repo_offset = [1.0, 2.0, 3.0];
        let first =
            randomized_initial_transform_for_key("same-footprint", repo_rotate, repo_offset, 7);
        let second =
            randomized_initial_transform_for_key("same-footprint", repo_rotate, repo_offset, 8);

        assert_ne!(first, second);
    }

    #[test]
    fn loose_z_rotation_offset_error_uses_best_equivalent_xy_frame() {
        let errors = offset_errors(
            [-8.75, 0.87, 0.65],
            [8.77, -0.84, 0.65],
            RotationMatch::ZRotation,
            BenchMode::Loose,
        );

        assert!(errors.l_inf_mm < 0.04, "got {errors:?}");
    }

    #[test]
    fn strict_z_rotation_offset_error_uses_raw_xy_frame() {
        let errors = offset_errors(
            [-8.75, 0.87, 0.65],
            [8.77, -0.84, 0.65],
            RotationMatch::ZRotation,
            BenchMode::Strict,
        );

        assert!(errors.l_inf_mm > 10.0, "got {errors:?}");
    }

    fn allows_half_turn(drills: &[[[f64; 2]; 2]]) -> bool {
        let drills: Vec<Drill> = drills
            .iter()
            .map(|ends| Drill {
                ends: ends.map(|[x, y]| Point::new(x, y)),
                diameter: 1.02,
            })
            .collect();
        drill_pattern_allows_z_rotation(&drills.iter().collect::<Vec<_>>(), 180)
    }

    #[test]
    fn only_a_symmetric_drill_pattern_allows_a_z_rotation() {
        let round = |x: f64, y: f64| [[x, y]; 2];
        assert!(!allows_half_turn(&[
            round(0.0, 0.0),
            round(0.0, -3.0),
            round(-3.0, -3.94),
            round(3.0, -3.94),
        ]));
        assert!(allows_half_turn(&[
            round(-1.0, -1.0),
            round(1.0, -1.0),
            round(-1.0, 1.0),
            round(1.0, 1.0),
        ]));
        // Two parallel slots, and two that lean toward each other.
        let slot = [[-3.0, -0.5], [-2.0, 0.5]];
        assert!(allows_half_turn(&[slot, [[2.0, -0.5], [3.0, 0.5]]]));
        assert!(!allows_half_turn(&[slot, [[2.0, 0.5], [3.0, -0.5]]]));
    }
}
