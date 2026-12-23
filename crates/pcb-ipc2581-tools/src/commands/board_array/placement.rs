//! Where mouse-bite tabs go on one canonical board. Analysis only: no tab
//! geometry or panel export.
//!
//! [`candidates`] finds where a tab could sit on the eligible outline and
//! [`select`] chooses the fewest of them that hold the board under a process
//! load. Placement and export share the same relieved frame boundary.

pub mod candidates;
pub mod select;

use anyhow::{Context, Result, ensure};
use ipc2581::Ipc2581;
use pcb_ir::geom::{
    ContourSet, Resolution, attachment::outline::OutlineFootprint, mouse_bite::SparkFunShallow,
    region::ring_signed_area,
};
use serde_json::{Value, json};
use sha2::Digest;

use super::{BoardMarginMm, eligibility};
use select::{Model, Physics};

/// Opinionated placement preset, in millimeters and newtons. Not user knobs.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct Preset {
    /// Include embedded STEP bodies in tab exclusion and frame routing.
    #[serde(skip)]
    pub component_relief: bool,
    /// Tab width along the outline: neck plus router shoulders.
    pub tab_width_mm: f64,
    /// How far the perforations reach into the board.
    pub inward_mm: f64,
    /// Routed slot between the board outline and the frame; the neck spans
    /// it. It is cut from the board's margin, so the array fits exactly as a
    /// scored one does.
    pub routing_gap_mm: f64,
    /// Frame material a tab must reach beyond the slot.
    pub frame_landing_mm: f64,
    /// Candidate spacing along eligible outline runs.
    pub candidate_pitch_mm: f64,
    /// Tightest curve a tab may sit on; the coupon-validated radius. The
    /// outline may turn no more within the tab than an arc of this radius
    /// would, which keeps tabs off corners without excluding round boards.
    pub min_tab_radius_mm: f64,
    /// Closest two tabs may sit, in a straight line: side by side with a slot
    /// one cutter wide between them. The slot between two tabs follows the
    /// outline, so it is never shorter than that line.
    pub min_separation_mm: f64,
    /// Spacing of the outline points a load may act at.
    pub load_point_spacing_mm: f64,
    /// Assumed when the source states no stackup thickness.
    pub default_thickness_mm: f64,
    pub physics: Physics,
}

pub const PRESET: Preset = Preset {
    component_relief: false,
    tab_width_mm: SparkFunShallow::NECK_WIDTH_MM + 2.0 * SparkFunShallow::CUTTER_RADIUS_MM,
    inward_mm: 0.2,
    routing_gap_mm: 1.4,
    frame_landing_mm: 1.0,
    candidate_pitch_mm: 2.5,
    min_tab_radius_mm: 10.0,
    min_separation_mm: SparkFunShallow::NECK_WIDTH_MM + 4.0 * SparkFunShallow::CUTTER_RADIUS_MM,
    load_point_spacing_mm: 2.0,
    default_thickness_mm: 1.6,
    physics: Physics {
        // Typical rigid FR-4, in-plane, treated as isotropic.
        youngs_modulus_mpa: 22_000.0,
        shear_modulus_mpa: 4_500.0,
        poisson_ratio: 0.13,
        // Perforation halves the neck's section.
        neck_width_mm: SparkFunShallow::NECK_WIDTH_MM,
        neck_perforation_factor: 0.5,
        // A finger or placement nozzle anywhere on the board, and the sag that
        // still leaves the surface flat enough for placement.
        load_n: 5.0,
        deflection_limit_mm: 0.25,
    },
};

impl Preset {
    pub const fn new(component_relief: bool) -> Self {
        Self {
            component_relief,
            ..PRESET
        }
    }

    /// The band checked for obstacles: the tab from its perforations to its
    /// frame landing.
    pub fn footprint(&self) -> OutlineFootprint {
        OutlineFootprint {
            width_mm: self.tab_width_mm,
            inward_mm: self.inward_mm,
            outward_mm: self.routing_gap_mm + self.frame_landing_mm,
        }
    }
}

/// One board's eligibility, candidate sites and chosen tabs.
pub(super) struct Placement {
    pub prepared: eligibility::Prepared,
    pub board: ContourSet,
    pub slot: ContourSet,
    pub clearance: ContourSet,
    pub sites: candidates::Sites,
    pub loads: Vec<pcb_ir::geom::Point>,
    pub model: Model,
    pub selection: select::Selection,
}

/// A board hole stays with the board. An island of frame enclosed by a
/// relief pocket would come loose, so the router clears it too.
pub(super) fn filled_outline(region: &ContourSet) -> ContourSet {
    ContourSet::from_regularized(
        region
            .rings
            .iter()
            .filter(|ring| ring_signed_area(ring) > 0.0)
            .cloned()
            .collect(),
        region.resolution,
        region.uncertainty_mm,
    )
}

/// Place tabs on the canonical board of `ipc`.
pub(super) fn place(
    ipc: &Ipc2581,
    preset: &Preset,
    options: Option<&super::BoardArrayCreateOptions>,
    resolution: Resolution,
) -> Result<Placement> {
    let imported = eligibility::import_board(ipc, resolution)?;
    let prepared = eligibility::prepare(
        ipc,
        &imported,
        preset.footprint(),
        preset.component_relief,
        resolution,
    )?;
    let substrate = &prepared.substrate;
    let bbox = substrate.bbox();
    let automatic;
    let options = match options {
        Some(options) => options,
        None if !preset.component_relief => &super::BoardArrayCreateOptions {
            columns: 2,
            rows: 2,
            board_margin_mm: BoardMarginMm::all(super::MIN_BOARD_CELL_FIDUCIAL_MARGIN_MM),
            edge_rail_mm: BoardMarginMm::all(super::MIN_EDGE_RAIL_WIDTH_MM),
        },
        None => {
            automatic = super::auto_board_array_options(ipc, &imported, bbox, None)?.0;
            &automatic
        }
    };
    drop(imported);
    let islands = substrate.component_count();
    ensure!(
        islands == 1,
        "placement models one connected board; this substrate has {islands} separate islands"
    );
    let board = filled_outline(substrate);
    let nominal = board.disk_dilate(preset.routing_gap_mm)?;
    let (slot, clearance, gap, mut sites) = if preset.component_relief {
        let overhang = prepared.bodies.difference(&board)?;
        let clearance = overhang
            .disk_dilate(super::relief::CLEARANCE_MM)?
            .difference(&board)?;
        let pockets = super::relief::pockets(
            &overhang,
            &clearance,
            &board,
            &nominal,
            preset.physics.neck_width_mm,
        )?;
        let slot = filled_outline(&nominal.union(&pockets)?);
        let bounds = slot.bbox();
        let gap = BoardMarginMm {
            top: bounds.max.y - bbox.max.y,
            bottom: bbox.min.y - bounds.min.y,
            left: bbox.min.x - bounds.min.x,
            right: bounds.max.x - bbox.max.x,
        };
        for ((side, depth), (_, margin)) in gap
            .sides()
            .into_iter()
            .zip(options.routing_margin().sides())
        {
            let required = depth + preset.frame_landing_mm;
            ensure!(
                margin + super::EPSILON >= required,
                "increase board margin {side} to at least {required:.3} mm for component relief and frame landing"
            );
        }
        let sites = candidates::find_with_slot(
            substrate,
            &nominal,
            &slot,
            &prepared.intervals,
            preset,
            resolution,
        )?;
        (slot, clearance, gap, sites)
    } else {
        let sites = candidates::find(substrate, &prepared.intervals, preset, resolution)?;
        (
            nominal,
            ContourSet::empty(resolution),
            BoardMarginMm::all(preset.routing_gap_mm),
            sites,
        )
    };
    let loads = candidates::load_points(substrate, preset.load_point_spacing_mm);
    let rail_width_mm = super::narrowest_rail_mm(options, gap);
    // Cross rails sit one board span apart, so the rail a tab lands on is
    // held that far apart at worst.
    let model = Model::new(
        prepared.thickness_mm.unwrap_or(preset.default_thickness_mm),
        rail_width_mm,
        bbox.width().max(bbox.height()),
        preset.routing_gap_mm,
        preset.physics,
        preset.min_separation_mm,
    );
    let choose = |sites: &candidates::Sites| {
        select::select_with_recovery(
            &sites.candidates.iter().map(|c| c.site).collect::<Vec<_>>(),
            &loads,
            &model,
            preset.component_relief,
        )
    };
    let mut selection = choose(&sites);
    // Corners join only when the straight outline cannot hold the board.
    if !selection.satisfied() && !sites.corners.is_empty() {
        let corners = std::mem::take(&mut sites.corners);
        sites.candidates.extend(corners);
        selection = choose(&sites);
    }
    Ok(Placement {
        prepared,
        board,
        slot,
        clearance,
        sites,
        loads,
        model,
        selection,
    })
}

/// Analyze one canonical board: eligibility plus tab placement, as JSON. No
/// array exists yet, so tabs land on the rails the smallest automatic array
/// would leave.
pub fn analyze(xml: &str, preset: &Preset, resolution: Resolution) -> Result<Value> {
    let ipc = Ipc2581::parse(xml).context("Failed to parse IPC-2581 input")?;
    let placement = place(&ipc, preset, None, resolution)?;
    let Placement {
        prepared,
        sites,
        loads,
        model,
        selection,
        ..
    } = &placement;
    let substrate = &prepared.substrate;
    let bbox = substrate.bbox();
    let rings = |region: &ContourSet| {
        region
            .rings
            .iter()
            .map(|ring| ring.iter().map(|p| json!([p[0], p[1]])).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    };
    let mut report = prepared.report();
    report["phase"] = json!("tab-placement-only");
    report["source_xml_sha256"] = json!(hex::encode(sha2::Sha256::digest(xml.as_bytes())));
    report["placement"] = json!({
        "preset": preset,
        "model": model,
        "thickness_source": if prepared.thickness_mm.is_some() { "stackup" } else { "default" },
        "board": {"bbox": [bbox.min.x, bbox.min.y, bbox.max.x, bbox.max.y]},
        "substrate": rings(substrate),
        "frame": rings(&sites.frame),
        "obstacles": prepared.evidence.iter().map(|e| json!({"id": e.id, "rings": rings(&e.region)})).collect::<Vec<_>>(),
        "candidates": sites.candidates.iter().enumerate().map(|(i, c)| json!({
            "id": i, "ring": c.ring, "station_mm": c.station_mm,
            "point": [c.site.point.x, c.site.point.y],
            "normal": [c.site.outward_normal.x, c.site.outward_normal.y],
        })).collect::<Vec<_>>(),
        "rejected": sites.rejected.iter().map(|r| json!({
            "ring": r.ring, "station_mm": r.station_mm, "point": [r.point.x, r.point.y], "reason": r.reason,
        })).collect::<Vec<_>>(),
        "selected": selection.chosen,
        "tab_count": selection.chosen.len(),
        "proven_minimal": selection.proven,
        "deflection_mm": selection.deflection_mm.is_finite().then_some(selection.deflection_mm),
        "worst_point": selection.worst_point.map(|j| [loads[j].x, loads[j].y]),
        "satisfied": selection.satisfied(),
        "violations": selection.violations.iter().map(ToString::to_string).collect::<Vec<_>>(),
    });
    Ok(report)
}

#[cfg(feature = "cli")]
pub fn execute(
    input: &std::path::Path,
    output: &std::path::Path,
    component_relief: bool,
    resolution: Resolution,
) -> Result<()> {
    let xml = crate::utils::file::load_ipc_file(input)?;
    let report = analyze(&xml, &Preset::new(component_relief), resolution)?;
    let mut json = serde_json::to_vec_pretty(&report)?;
    json.push(b'\n');
    if output.as_os_str() == "-" {
        pcb_ui::write_stdout(|stdout| stdout.write_all(&json))?;
    } else {
        std::fs::write(output, json)?;
    }
    anstream::eprintln!("Tab placement analysis only; no mouse-bite panel generated.");
    Ok(())
}
