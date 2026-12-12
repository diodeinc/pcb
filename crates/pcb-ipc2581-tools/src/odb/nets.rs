//! Step connectivity for bare-board fabrication: `eda/data` (nets, subnets,
//! feature IDs) and `netlists/cadnet/netlist` (electrical test points).
//!
//! Without assembly component layers (`comp_+_top`/`comp_+_bot`), ODB++ 8.1
//! forbids `SNT TOP` toeprint subnets because they must index existing
//! component and toeprint records. KiCad's exporter handles componentless
//! output by dropping `SNT TOP` subnets entirely, which strips every component
//! pad and PTH hole from `eda/data`. Instead, we keep `SNT VIA` strictly for
//! vias and `SNT PLN S E 0` strictly for copper pours/planes, and place
//! component pads (`FID C`) and plated component holes (`FID H`) under
//! `SNT TRC` so net-aware CAM DFM still sees every conductive feature's net
//! without misclassifying component pins as vias.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result, bail};
use gerberx2::from_artwork::ArtworkDocument;
use ipc2581::Symbol;
use ipc2581::types::{LayerFunction, Side as IpcSide};
use odbpp::from_artwork::Lowered;
use odbpp::write::{
    Drill, Eda, EndPoint, Exposure, FeatureKind, Fid, FidKind, Layer, LayerType, Net, NetPoint,
    Netlist, NetlistNet, PlaneCutout, PlaneFill, Side, Subnet, SubnetKind, legal_net_name,
};
use pcb_ir::dialects::ipc::{
    Design, FeatureKind as IrFeatureKind, FeatureOccurrence, FeatureRole, LayerId, PlatingKind,
    layer_role, side_for_layer as ir_side,
};
use pcb_ir::dialects::{artwork, nc};
use pcb_ir::geom::attachment::transform_region;
use pcb_ir::geom::dfm::{BBoxIndex, region_clearance_within};
use pcb_ir::geom::path::{ContourBuf, PathCmd, PathOp};
use pcb_ir::geom::region::PreparedRegion;
use pcb_ir::geom::{Affine2, BBox, ContourSet, Point, Polarity, Resolution};

use crate::manufacturing::drill::{XncSpanKey, xnc_span_key};

/// Center match tolerance for joining copper pads to holes/vias and trace ends.
const MATCH_TOL_MM: f64 = 0.01;

struct StepCopper {
    owners: artwork::OwnerImages<Option<String>>,
    index: BBoxIndex,
    boundaries: Vec<std::cell::OnceCell<PreparedRegion>>,
}

impl StepCopper {
    fn compose(doc: &ArtworkDocument, resolution: Resolution) -> Result<Self> {
        let (mut layers, _) =
            artwork::compose_owner_regions(doc, |m| Some(m.net.clone()), resolution)?;
        let owners = layers.remove(0);
        Ok(Self {
            index: BBoxIndex::new(owners.iter().map(|(_, r)| r.bbox).collect()),
            boundaries: (0..owners.len()).map(|_| Default::default()).collect(),
            owners,
        })
    }

    fn contact<'a>(
        &'a self,
        other: &'a Self,
        other_from_self: Affine2,
        root_from_other: Affine2,
        stock: &ContourSet,
    ) -> Result<Option<(&'a str, &'a str, Point)>> {
        for (net, region) in &self.owners {
            let candidates = other.index.query(region.bbox.transformed(other_from_self));
            if candidates.is_empty() {
                continue;
            }
            let image = transform_region(region, other_from_self)?;
            let boundary = image.prepare_query();
            for k in candidates {
                let (name, target) = &other.owners[k];
                let prepared = other.boundaries[k].get_or_init(|| target.prepare_query());
                if region_clearance_within(&image, &boundary, target, prepared, 0.0).is_none() {
                    continue;
                }
                // A routed opening can remove some or all contacts. Recheck
                // both images, not just the first witness, on the output stock.
                let a = transform_region(&image, root_from_other)?.intersection(stock)?;
                let b = transform_region(target, root_from_other)?.intersection(stock)?;
                if let Some(hit) =
                    region_clearance_within(&a, &a.prepare_query(), &b, &b.prepare_query(), 0.0)
                {
                    return Ok(Some((
                        net.as_deref().unwrap_or("<unnamed>"),
                        name.as_deref().unwrap_or("<unnamed>"),
                        hit.first,
                    )));
                }
            }
        }
        Ok(None)
    }
}

/// CADNET is local to a step. Each placement is a separate electrical
/// namespace, even for two copies of GND. Include unattributed rail copper:
/// it can bridge boards without ever appearing in a CADNET file.
pub(super) fn check_isolation(
    plan: &pcb_ir::dialects::ipc::FabricationPlan<'_>,
    steps: &[super::PlannedStep<'_>],
    art: &[ArtworkDocument],
    stock: &ContourSet,
) -> Result<()> {
    let mut placed = Vec::new();
    let mut bounds = Vec::new();
    for (id, step, transform) in plan.placements() {
        let row = steps
            .iter()
            .position(|s| s.id == step)
            .context("missing ODB++ step")?;
        let bbox = art[row].layers[0].bbox;
        if !bbox.is_empty() {
            placed.push((id, row, transform));
            bounds.push(bbox.transformed(transform));
        }
    }
    let near = BBoxIndex::new(bounds.clone());
    let mut cache = HashMap::new();
    for (i, &bbox) in bounds.iter().enumerate() {
        for j in near.query(bbox).into_iter().filter(|&j| j < i) {
            // Query the smaller step against the larger in local coordinates.
            // Widely spaced rail marks often surround a whole array.
            let (mut a, mut b) = (placed[i], placed[j]);
            if art[a.1].objects.len() > art[b.1].objects.len() {
                std::mem::swap(&mut a, &mut b);
            }
            let (aid, ar, at) = a;
            let (bid, br, bt) = b;
            let relative = bt.inverse().context("singular step placement")?.concat(at);
            if !art[ar].objects.iter().any(|o| {
                o.bbox
                    .transformed(relative)
                    .intersects(art[br].layers[0].bbox)
            }) {
                continue;
            }
            for row in [ar, br] {
                if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry(row) {
                    entry.insert(StepCopper::compose(&art[row], stock.resolution)?);
                }
            }
            if let Some((net, other, p)) = cache[&ar].contact(&cache[&br], relative, bt, stock)? {
                bail!(
                    "cross-instance copper contact on {} at ({:.6}, {:.6}) mm: {} {aid:?} net {net} and {} {bid:?} net {other}",
                    art[ar].layers[0].name,
                    p.x,
                    p.y,
                    steps[ar].name,
                    steps[br].name,
                );
            }
        }
    }
    Ok(())
}

/// Build `eda/data` and `netlists/cadnet/netlist` for one board step from its
/// own lowered rows and NC holes.
pub(super) fn step_connectivity(
    imported: &Design,
    step: &super::PlannedStep<'_>,
    copper: &[Symbol],
    layers: &[Layer],
    rows: &[Lowered<String>],
    nc_objects: &[(nc::Object, super::layers::HoleSpecs)],
    resolution: Resolution,
) -> Result<(Eda, Netlist)> {
    let step_id = step.id;
    let copper_rows = map_copper_rows(imported, copper, layers);
    let copper_sides = copper_layer_sides(imported, copper, &copper_rows);
    let top_mask = mask_openings(imported, step_id, false, resolution)?;
    let bot_mask = mask_openings(imported, step_id, true, resolution)?;
    // A face without the point's copper covers it, whatever its mask paints there.
    let exposure = |at: Point, side: Side| match (
        matches!(side, Side::Top | Side::Both) && top_mask.exposes(at),
        matches!(side, Side::Bottom | Side::Both) && bot_mask.exposes(at),
    ) {
        (true, true) => Exposure::Exposed,
        (true, false) => Exposure::CoveredBottom,
        (false, true) => Exposure::CoveredTop,
        (false, false) => Exposure::Covered,
    };

    // Single pass over copper layers: collect pads/fiducials and trace anchors.
    let mut pads = Vec::<PadEntry>::new();
    let mut pad_index = PointIndex::<()>::default();
    let mut trace_anchors = PointIndex::<()>::default();
    // Clear features per copper layer, in paint order: each erases the pads
    // painted before it, a set's void only those of its own set.
    let mut clears =
        vec![Vec::<(usize, BBox, Option<u32>, FeatureOccurrence)>::new(); copper.len()];
    for (copper_idx, &sym) in copper.iter().enumerate() {
        let Some(layer_id) = layer_id_of(imported, sym) else {
            continue;
        };
        let row = copper_rows.get(&copper_idx).copied();
        for (order, occ) in imported
            .step_feature_occurrences(step_id, layer_id)?
            .into_iter()
            .enumerate()
        {
            let Some(feature) = imported.feature_definition(occ.id.feature) else {
                continue;
            };
            if feature.polarity != Polarity::Dark {
                let bbox = feature.bbox.transformed(occ.root_from_local);
                let scope = feature.set.filter(|_| feature.clears_previous_in_set);
                clears[copper_idx].push((order, bbox, scope, occ));
                continue;
            }
            let net = feature.net.map(|s| imported.resolve(s).to_string());
            if feature.kind == IrFeatureKind::Padstack || feature.is_fiducial() {
                let at = occ.root_from_local.transform_point(feature.center);
                let bbox = feature.bbox.transformed(occ.root_from_local);
                let is_via = feature.intent.role == FeatureRole::Via
                    || matches!(
                        feature.intent.plating,
                        PlatingKind::Via | PlatingKind::ViaCapped
                    );
                let is_plated = feature.intent.plating == PlatingKind::Plated;
                if let Some(row) = row {
                    pad_index.insert(net.as_deref(), row, at, ());
                }
                let reach = pad_reach(imported, feature);
                pads.push(PadEntry {
                    net,
                    occ,
                    order,
                    set: feature.set,
                    at,
                    bbox,
                    reach,
                    is_via,
                    is_plated,
                    is_fiducial: feature.is_fiducial(),
                    copper_idx,
                });
            } else if feature.kind == IrFeatureKind::Trace {
                for path in feature.paths.slice(&imported.geometry.arena.paths) {
                    for contour in imported.geometry.arena.contours(path.contours) {
                        let cmds = imported.geometry.arena.cmds(*contour);
                        let first = cmds.first().filter(|c| c.op != PathOp::Close);
                        let last = cmds.iter().rev().find(|c| c.op != PathOp::Close);
                        for cmd in first.into_iter().chain(last) {
                            let pt = occ.root_from_local.transform_point(cmd.p0);
                            trace_anchors.insert(net.as_deref(), 0, pt, ());
                        }
                    }
                }
            }
        }
    }

    // Plated drill holes and slots from NC lowering.
    let mut raw_points = Vec::<(Option<String>, NetPoint)>::new();
    let mut comp_holes = PointIndex::<()>::default();
    let mut via_holes = PointIndex::<(i64, i64)>::default();
    let mut plated_hole_bboxes = Vec::<(Option<String>, (usize, usize), Point)>::new();
    let mut npth_drills = PointIndex::<f64>::default();
    // Non-plated drills and slots per copper row, as swept segments.
    let mut npth_holes = HashMap::<usize, Vec<(Point, Point, f64)>>::new();

    for (object, specs) in nc_objects {
        if object.plating != nc::Plating::Plated {
            let (start, end) = match object.geometry {
                nc::Geometry::Drill { at, .. } => (at, at),
                nc::Geometry::Slot { start, end, .. } => (start, end),
            };
            let radius = object.geometry.diameter() / 2.0;
            let (from, to) = xnc_span_key(copper, &object.span).layer_numbers(copper.len().max(1));
            for copper_idx in from.saturating_sub(1)..to.min(copper.len()) {
                if let Some(&row) = copper_rows.get(&copper_idx) {
                    if start == end {
                        npth_drills.insert(None, row, start, radius);
                    }
                    npth_holes
                        .entry(row)
                        .or_default()
                        .push((start, end, radius));
                }
            }
            continue;
        }
        let at = match object.geometry {
            nc::Geometry::Drill { at, .. } => at,
            nc::Geometry::Slot { start, end, .. } => {
                Point::new((start.x + end.x) / 2.0, (start.y + end.y) / 2.0)
            }
        };
        let radius = object.geometry.diameter() / 2.0;
        let is_via = object.function == nc::Function::Via;
        let net = object.net.map(|s| imported.resolve(s).to_string());
        let span = xnc_span_key(copper, &object.span);
        let (from, to) = span.layer_numbers(copper.len().max(1));
        let span_0 = (from.saturating_sub(1), to.saturating_sub(1));
        let hole_key = quantize(at, 0.001);

        if is_via {
            for copper_idx in span_0.0..=span_0.1.min(copper.len().saturating_sub(1)) {
                if let Some(&row) = copper_rows.get(&copper_idx) {
                    via_holes.insert(net.as_deref(), row, at, hole_key);
                }
            }
        } else {
            for copper_idx in span_0.0..=span_0.1.min(copper.len().saturating_sub(1)) {
                if let Some(&row) = copper_rows.get(&copper_idx) {
                    comp_holes.insert(net.as_deref(), row, at, ());
                }
            }
            plated_hole_bboxes.push((net.clone(), span_0, at));
        }

        // Completely buried holes are inaccessible from top and bottom; ODB++
        // 8.1 excludes internal holes from cadnet side `I` points. A backdrill
        // leaves the plating, and so the access, only on the side it spares;
        // the pads it drills away stay claimed by the hole.
        let (mut top, mut bottom) = (from, to);
        for bd in &specs.backdrills {
            if bd.drilled_from_bottom() {
                bottom = bottom.min(bd.to - 1);
            } else {
                top = top.max(bd.to + 1);
            }
        }
        let plated = if specs.backdrills.is_empty() {
            span
        } else {
            XncSpanKey::FromTo {
                from: top,
                to: bottom,
            }
        };
        let Some(side) = hole_side(plated, &copper_sides) else {
            continue;
        };
        let epoint = if is_via && trace_anchors.count_cell_neighbors(net.as_deref(), 0, at) >= 2 {
            EndPoint::Mid
        } else {
            EndPoint::End
        };
        raw_points.push((
            net,
            NetPoint {
                at,
                drill_radius: Some(radius),
                size: None,
                side,
                epoint,
                exposure: exposure(at, side),
                via: is_via,
                fiducial: false,
                testpoint: false,
                staggered: Some((0.0, 0.0, 0.0)),
            },
        ));
    }

    // Non-drilled copper pads for cadnet/netlist.
    for pad in &pads {
        let row = copper_rows.get(&pad.copper_idx).copied();
        if pad.is_via
            && row.is_some_and(|r| via_holes.find(pad.net.as_deref(), r, pad.at).is_some())
        {
            continue;
        }
        if pad.is_plated {
            let matched = row
                .is_some_and(|r| comp_holes.find(pad.net.as_deref(), r, pad.at).is_some())
                || plated_hole_bboxes.iter().any(|(net, (lo, hi), hole_at)| {
                    *net == pad.net
                        && pad.copper_idx >= *lo
                        && pad.copper_idx <= *hi
                        && bbox_contains(pad.bbox, *hole_at)
                });
            if matched {
                continue;
            }
        } else if !pad.is_via
            && row.is_some_and(|r| comp_holes.find(pad.net.as_deref(), r, pad.at).is_some())
        {
            // Copper land of a PTH whose PadStackDef has no hole def.
            continue;
        }
        let w = (pad.bbox.max.x - pad.bbox.min.x).max(0.0);
        let h = (pad.bbox.max.y - pad.bbox.min.y).max(0.0);
        // A non-plated drill through the pad that reaches all its copper
        // leaves nothing to probe.
        if row
            .and_then(|r| npth_drills.find(None, r, pad.at))
            .is_some_and(|&r| r + MATCH_TOL_MM >= pad.reach)
        {
            continue;
        }
        let Some(&side) = copper_sides.get(pad.copper_idx) else {
            continue;
        };
        // Probe the copper left after later clears and non-plated holes.
        let mut copper = imported.feature_region(pad.occ, resolution)?;
        for &(_, _, _, occ) in clears[pad.copper_idx]
            .iter()
            .filter(|(order, bbox, scope, _)| {
                *order > pad.order
                    && bbox.intersects(pad.bbox)
                    && scope.is_none_or(|set| pad.set == Some(set))
            })
        {
            copper = copper.difference(&imported.feature_region(occ, resolution)?)?;
        }
        let holes: Vec<_> = (row.and_then(|r| npth_holes.get(&r)).into_iter().flatten())
            .filter(|(a, e, r)| {
                let swept = BBox::new(*a, *a).union(BBox::new(*e, *e)).expand(*r);
                swept.intersects(pad.bbox)
            })
            .map(|&(a, e, r)| capsule(a, e, r))
            .collect();
        if !holes.is_empty() {
            copper = copper.difference(&ContourSet::from_filled_contours(&holes, resolution)?)?;
        }
        if copper.is_empty() {
            continue;
        }
        let Some(at) = probe_point(&copper, pad.at, |p| exposure(p, side) != Exposure::Covered)
        else {
            continue;
        };
        raw_points.push((
            pad.net.clone(),
            NetPoint {
                at,
                drill_radius: None,
                size: (w > 0.0 && h > 0.0).then_some((w, h)),
                side,
                epoint: EndPoint::End,
                exposure: exposure(at, side),
                via: pad.is_via,
                fiducial: pad.is_fiducial,
                testpoint: false,
                staggered: None,
            },
        ));
    }

    // Shared canonical net name mapping across eda/data and cadnet/netlist.
    let net_map = build_net_name_map(layers, rows, &raw_points);

    let ties = tied_nets(imported, &step.def.net_shorts);
    let netlist = assemble_netlist(&raw_points, &net_map, &ties);
    let eda = assemble_eda(layers, rows, &net_map, &via_holes, &pad_index);

    Ok((eda, netlist))
}

struct PadEntry {
    net: Option<String>,
    occ: FeatureOccurrence,
    /// Paint order on its layer.
    order: usize,
    set: Option<u32>,
    at: Point,
    bbox: BBox,
    /// Distance from `at` to the pad's farthest copper.
    reach: f64,
    is_via: bool,
    is_plated: bool,
    is_fiducial: bool,
    copper_idx: usize,
}

/// An upper bound on the distance from a pad's center to its copper.
fn pad_reach(imported: &Design, feature: &pcb_ir::dialects::ipc::Feature) -> f64 {
    let c = feature.center;
    let b = feature.bbox;
    let boxed = (b.min.x - c.x)
        .abs()
        .max((b.max.x - c.x).abs())
        .hypot((b.min.y - c.y).abs().max((b.max.y - c.y).abs()));
    let arena = &imported.geometry.arena;
    let mut reach = 0.0f64;
    for path in feature.paths.slice(&arena.paths) {
        if !path.is_filled() {
            return boxed;
        }
        for contour in arena.contours(path.contours) {
            for cmd in arena.cmds(*contour) {
                reach = reach.max(match cmd.op {
                    PathOp::MoveTo | PathOp::LineTo => (cmd.p0 - c).length(),
                    PathOp::ArcTo => (cmd.p1 - c).length() + (cmd.p0 - cmd.p1).length(),
                    PathOp::EllipseTo => {
                        // The axes' largest singular value is the ellipse's semimajor axis.
                        let (u, v) = (cmd.p2, cmd.p3);
                        let sum = u.x * u.x + u.y * u.y + v.x * v.x + v.y * v.y;
                        let det = u.x * v.y - u.y * v.x;
                        let major =
                            ((sum + (sum * sum - 4.0 * det * det).max(0.0).sqrt()) / 2.0).sqrt();
                        (cmd.p1 - c).length() + major
                    }
                    PathOp::Close => 0.0,
                });
            }
        }
    }
    reach.min(boxed)
}

fn layer_id_of(imported: &Design, sym: ipc2581::Symbol) -> Option<LayerId> {
    imported
        .layer_definitions
        .iter()
        .position(|l| l.name == sym)
        .map(|i| LayerId(i as u32))
}

fn map_copper_rows(
    imported: &Design,
    copper: &[Symbol],
    layers: &[Layer],
) -> HashMap<usize, usize> {
    let mut map = HashMap::new();
    for (copper_idx, &sym) in copper.iter().enumerate() {
        let name = imported.resolve(sym);
        if let Some(row_idx) = layers.iter().position(|l| {
            matches!(
                l.kind,
                LayerType::Signal | LayerType::PowerGround | LayerType::Mixed
            ) && l.name == name
        }) {
            map.insert(copper_idx, row_idx);
        }
    }
    map
}

fn copper_layer_sides(
    imported: &Design,
    copper: &[ipc2581::Symbol],
    copper_rows: &HashMap<usize, usize>,
) -> Vec<Side> {
    if copper.len() == 1 {
        let side = imported
            .layer_definitions
            .iter()
            .find(|l| l.name == copper[0])
            .and_then(|l| l.side);
        return vec![match side {
            Some(IpcSide::Bottom) => Side::Bottom,
            _ => Side::Top,
        }];
    }
    (0..copper.len())
        .map(|i| {
            if i == 0 {
                Side::Top
            } else if i + 1 == copper.len() {
                Side::Bottom
            } else {
                Side::Inner(copper_rows.get(&i).copied().unwrap_or(0))
            }
        })
        .collect()
}

fn hole_side(span: XncSpanKey, copper_sides: &[Side]) -> Option<Side> {
    if copper_sides.is_empty() {
        return Some(Side::Both);
    }
    if copper_sides.len() == 1 {
        return Some(copper_sides[0]);
    }
    match span {
        XncSpanKey::ThroughBoard => Some(Side::Both),
        XncSpanKey::FromTo { from, to } => match (from == 1, to == copper_sides.len()) {
            (true, true) => Some(Side::Both),
            (true, false) => Some(Side::Top),
            (false, true) => Some(Side::Bottom),
            (false, false) => None,
        },
    }
}

fn build_net_name_map(
    layers: &[Layer],
    rows: &[Lowered<String>],
    points: &[(Option<String>, NetPoint)],
) -> HashMap<String, String> {
    let mut raw_names = BTreeSet::<String>::new();
    for (layer, row) in layers.iter().zip(rows) {
        if is_eda_layer(layer.kind) {
            for (name, _) in &row.nets {
                raw_names.insert(name.clone());
            }
        }
    }
    for (net, _) in points {
        if let Some(name) = net {
            raw_names.insert(name.clone());
        }
    }
    let mut used = BTreeSet::<String>::new();
    used.insert("$NONE$".to_string());
    let mut map = HashMap::with_capacity(raw_names.len());
    for raw in raw_names {
        let base = legal_net_name(&raw);
        let mut candidate = base.clone();
        for n in 2usize.. {
            if !used.contains(&candidate) {
                break;
            }
            candidate = format!("{base}_{n}");
        }
        used.insert(candidate.clone());
        map.insert(raw, candidate);
    }
    map
}

/// Each net a declared net tie joins to others, mapped to the tie group's
/// first net by name: the copper joins them on purpose, so a bare-board
/// tester must see one net.
fn tied_nets(
    imported: &Design,
    shorts: &[(Symbol, ipc2581::types::NetShort)],
) -> HashMap<String, String> {
    let mut groups: Vec<BTreeSet<String>> = Vec::new();
    for (_, short) in shorts {
        let mut group: BTreeSet<String> = (short.nets.iter())
            .map(|&net| imported.resolve(net).to_string())
            .collect();
        groups.retain(|other| {
            let joins = !other.is_disjoint(&group);
            if joins {
                group.extend(other.iter().cloned());
            }
            !joins
        });
        groups.push(group);
    }
    let mut ties = HashMap::new();
    for group in groups {
        let first = group.first().cloned().unwrap_or_default();
        for net in group {
            ties.insert(net, first.clone());
        }
    }
    ties
}

fn assemble_netlist(
    raw_points: &[(Option<String>, NetPoint)],
    net_map: &HashMap<String, String>,
    ties: &HashMap<String, String>,
) -> Netlist {
    let mut unassigned = Vec::new();
    let mut by_net = BTreeMap::<String, Vec<NetPoint>>::new();
    for (net, point) in raw_points {
        match net {
            None => unassigned.push(point.clone()),
            Some(raw) => {
                let tied = ties.get(raw).filter(|net| net_map.contains_key(*net));
                let name = net_map[tied.unwrap_or(raw)].clone();
                by_net.entry(name).or_default().push(point.clone());
            }
        }
    }
    let mut nets = Vec::with_capacity(by_net.len() + usize::from(!unassigned.is_empty()));
    if !unassigned.is_empty() {
        nets.push(NetlistNet {
            name: "$NONE$".to_string(),
            points: unassigned,
        });
    }
    for (name, points) in by_net {
        nets.push(NetlistNet { name, points });
    }
    Netlist { nets }
}

#[derive(Default)]
struct NetSubnets {
    traces: Vec<Fid>,
    vias: BTreeMap<(i64, i64), Vec<Fid>>,
    planes: BTreeMap<usize, Vec<Fid>>,
}

fn assemble_eda(
    layers: &[Layer],
    rows: &[Lowered<String>],
    net_map: &HashMap<String, String>,
    via_holes: &PointIndex<(i64, i64)>,
    pad_index: &PointIndex<()>,
) -> Eda {
    let mut unassigned = NetSubnets::default();
    let mut by_net = BTreeMap::<String, NetSubnets>::new();

    for (row_idx, (layer, row)) in layers.iter().zip(rows).enumerate() {
        if !is_eda_layer(layer.kind) {
            continue;
        }
        let is_hole_layer = matches!(layer.kind, LayerType::Drill | LayerType::Rout);
        let kinds = row.features.kinds();
        let mut covered = vec![false; kinds.len()];

        for (raw_net, range) in &row.nets {
            let entry = by_net.entry(net_map[raw_net].clone()).or_default();
            for f_idx in range.clone() {
                if f_idx >= kinds.len() {
                    continue;
                }
                covered[f_idx] = true;
                entry.record(
                    is_hole_layer,
                    row_idx,
                    f_idx,
                    kinds[f_idx],
                    Some(raw_net.as_str()),
                    via_holes,
                    pad_index,
                );
            }
        }

        // Every other plated hole and dark copper feature belongs to NET $NONE$.
        for (f_idx, &kind) in kinds.iter().enumerate() {
            if covered[f_idx] {
                continue;
            }
            if is_hole_layer {
                unassigned.record(true, row_idx, f_idx, kind, None, via_holes, pad_index);
                continue;
            }
            let at = match kind {
                FeatureKind::Pad {
                    at,
                    polarity: Polarity::Dark,
                } => Some(at),
                FeatureKind::Surface {
                    center,
                    polarity: Polarity::Dark,
                } => Some(center),
                FeatureKind::Line {
                    polarity: Polarity::Dark,
                }
                | FeatureKind::Arc {
                    polarity: Polarity::Dark,
                } => None,
                _ => continue,
            };
            let fid = Fid {
                kind: FidKind::Copper,
                row: row_idx,
                feature: f_idx,
            };
            match at.and_then(|at| via_holes.find(None, row_idx, at)) {
                Some(&vkey) => unassigned.vias.entry(vkey).or_default().push(fid),
                None => unassigned.traces.push(fid),
            }
        }
    }

    let mut nets = Vec::with_capacity(by_net.len() + 1);
    let unassigned_subnets = unassigned.into_subnets();
    if !unassigned_subnets.is_empty() {
        nets.push(Net {
            name: "$NONE$".to_string(),
            subnets: unassigned_subnets,
        });
    }
    for (name, acc) in by_net {
        let subnets = acc.into_subnets();
        if !subnets.is_empty() {
            nets.push(Net { name, subnets });
        }
    }
    Eda { nets }
}

impl NetSubnets {
    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        is_hole_layer: bool,
        row_idx: usize,
        f_idx: usize,
        kind: FeatureKind,
        raw_net: Option<&str>,
        via_holes: &PointIndex<(i64, i64)>,
        pad_index: &PointIndex<()>,
    ) {
        if is_hole_layer {
            match kind {
                FeatureKind::Hole {
                    at,
                    drill: Drill::Via,
                } => self.vias.entry(quantize(at, 0.001)).or_default().push(Fid {
                    kind: FidKind::Hole,
                    row: row_idx,
                    feature: f_idx,
                }),
                FeatureKind::Hole {
                    drill: Drill::Plated,
                    ..
                } => self.traces.push(Fid {
                    kind: FidKind::Hole,
                    row: row_idx,
                    feature: f_idx,
                }),
                _ => {}
            }
            return;
        }

        let fid = Fid {
            kind: FidKind::Copper,
            row: row_idx,
            feature: f_idx,
        };
        match kind {
            FeatureKind::Line { .. } | FeatureKind::Arc { .. } => self.traces.push(fid),
            FeatureKind::Pad { at, .. } => {
                if let Some(&vkey) = via_holes.find(raw_net, row_idx, at) {
                    self.vias.entry(vkey).or_default().push(fid);
                } else {
                    self.traces.push(fid);
                }
            }
            FeatureKind::Surface { center, .. } => {
                if let Some(&vkey) = via_holes.find(raw_net, row_idx, center) {
                    self.vias.entry(vkey).or_default().push(fid);
                } else if pad_index.find(raw_net, row_idx, center).is_some() {
                    self.traces.push(fid);
                } else {
                    self.planes.entry(row_idx).or_default().push(fid);
                }
            }
            FeatureKind::Hole { .. } => {}
        }
    }

    fn into_subnets(self) -> Vec<Subnet> {
        let mut subnets = Vec::new();
        if !self.traces.is_empty() {
            subnets.push(Subnet {
                kind: SubnetKind::Trace,
                fids: self.traces,
            });
        }
        for (_, fids) in self.vias {
            subnets.push(Subnet {
                kind: SubnetKind::Via,
                fids,
            });
        }
        for (_, fids) in self.planes {
            subnets.push(Subnet {
                kind: SubnetKind::Plane {
                    fill: PlaneFill::Solid,
                    cutout: PlaneCutout::Exact,
                    fill_size: 0.0,
                },
                fids,
            });
        }
        subnets
    }
}

fn is_eda_layer(kind: LayerType) -> bool {
    matches!(
        kind,
        LayerType::Signal
            | LayerType::PowerGround
            | LayerType::Mixed
            | LayerType::Drill
            | LayerType::Rout
    )
}

fn quantize(p: Point, grid: f64) -> (i64, i64) {
    ((p.x / grid).round() as i64, (p.y / grid).round() as i64)
}

fn bbox_contains(b: BBox, p: Point) -> bool {
    !b.is_empty()
        && p.x >= b.min.x - 1e-4
        && p.x <= b.max.x + 1e-4
        && p.y >= b.min.y - 1e-4
        && p.y <= b.max.y + 1e-4
}

/// The region a round tool sweeps from `a` to `b`.
fn capsule(a: Point, b: Point, r: f64) -> ContourBuf {
    let d = b - a;
    let len = d.length();
    let (dx, dy) = if len > 0.0 {
        (d.x / len, d.y / len)
    } else {
        (1.0, 0.0)
    };
    let n = Point::new(-dy * r, dx * r);
    let f = Point::new(dx * r, dy * r);
    ContourBuf::new(vec![
        PathCmd::move_to(a - n),
        PathCmd::line_to(b - n),
        PathCmd::arc_to(b + f, b, false),
        PathCmd::arc_to(b + n, b, false),
        PathCmd::line_to(a + n),
        PathCmd::arc_to(a - f, a, false),
        PathCmd::arc_to(a - n, a, false),
        PathCmd::close(),
    ])
}

/// A test point on a pad's remaining copper, clear of its edges: the anchor
/// when it is clear and exposed, else the best of a few candidates,
/// preferring exposed copper, then clearance, then the center. A custom
/// pad's anchor can sit on its edge or in a recess. `None` when no candidate
/// is clear.
fn probe_point(
    copper: &ContourSet,
    anchor: Point,
    exposed: impl Fn(Point) -> bool,
) -> Option<Point> {
    let b = copper.bbox();
    let clearance = |p: Point| {
        if !copper.contains_point(p) {
            return 0.0;
        }
        let edge = copper.edges().map(|(a, e)| segment_distance(p, a, e));
        edge.fold(f64::INFINITY, f64::min)
    };
    if clearance(anchor) > MATCH_TOL_MM && exposed(anchor) {
        return Some(anchor);
    }
    let center = b.center();
    let lines = (1..8).flat_map(|k| {
        let t = k as f64 / 8.0;
        let y = b.min.y + (b.max.y - b.min.y) * t;
        let x = b.min.x + (b.max.x - b.min.x) * t;
        [
            (Point::new(b.min.x, y), Point::new(b.max.x, y)),
            (Point::new(x, b.min.y), Point::new(x, b.max.y)),
        ]
    });
    let chords = lines.flat_map(|(from, to)| copper.segment_spans(from, to));
    let midpoints = chords.map(|(a, e)| Point::new((a.x + e.x) / 2.0, (a.y + e.y) / 2.0));
    let candidates = [anchor, center].into_iter().chain(midpoints);
    let key = |p: Point| {
        let clear = clearance(p);
        let usable = clear > MATCH_TOL_MM;
        let micron = (clear * 1e3).round() as i64;
        (usable, usable && exposed(p), micron, -(p - center).length())
    };
    candidates
        .map(|p| (key(p), p))
        .max_by(|(a, _), (b, _)| a.partial_cmp(b).unwrap())
        .filter(|((usable, ..), _)| *usable)
        .map(|(_, p)| p)
}

pub(super) fn segment_distance(p: Point, a: Point, b: Point) -> f64 {
    let (d, v) = (b - a, p - a);
    let t =
        ((v.x * d.x + v.y * d.y) / (d.x * d.x + d.y * d.y).max(f64::MIN_POSITIVE)).clamp(0.0, 1.0);
    (v - d * t).length()
}

type CellBuckets<V> = HashMap<(usize, (i64, i64)), Vec<(Point, V)>>;

/// 2D spatial hash keyed by `(net, row, cell)` for O(1) zero-alloc center matching.
struct PointIndex<V> {
    unassigned: CellBuckets<V>,
    named: HashMap<String, CellBuckets<V>>,
}

impl<V> Default for PointIndex<V> {
    fn default() -> Self {
        Self {
            unassigned: HashMap::new(),
            named: HashMap::new(),
        }
    }
}

impl<V> PointIndex<V> {
    fn insert(&mut self, net: Option<&str>, row: usize, at: Point, value: V) {
        let cell = quantize(at, MATCH_TOL_MM);
        let map = match net {
            None => &mut self.unassigned,
            Some(name) => self.named.entry(name.to_string()).or_default(),
        };
        map.entry((row, cell)).or_default().push((at, value));
    }

    fn count_cell_neighbors(&self, net: Option<&str>, row: usize, at: Point) -> usize {
        let Some(map) = (match net {
            None => Some(&self.unassigned),
            Some(name) => self.named.get(name),
        }) else {
            return 0;
        };
        let (cx, cy) = quantize(at, MATCH_TOL_MM);
        let mut total = 0;
        for dx in -1..=1 {
            for dy in -1..=1 {
                if let Some(entries) = map.get(&(row, (cx + dx, cy + dy))) {
                    total += entries.len();
                }
            }
        }
        total
    }

    fn find(&self, net: Option<&str>, row: usize, at: Point) -> Option<&V> {
        let map = match net {
            None => &self.unassigned,
            Some(name) => self.named.get(name)?,
        };
        let (cx, cy) = quantize(at, MATCH_TOL_MM);
        let tol_sq = MATCH_TOL_MM * MATCH_TOL_MM;
        for dx in -1..=1 {
            for dy in -1..=1 {
                if let Some(entries) = map.get(&(row, (cx + dx, cy + dy))) {
                    for (pt, val) in entries {
                        let d2 = (pt.x - at.x).powi(2) + (pt.y - at.y).powi(2);
                        if d2 <= tol_sq {
                            return Some(val);
                        }
                    }
                }
            }
        }
        None
    }
}

/// A face's soldermask openings, as the step's mask artwork paints them;
/// `None` when no soldermask reaches the face, so all of it is bare.
struct MaskOpenings(Option<PreparedRegion>);

impl MaskOpenings {
    fn exposes(&self, p: Point) -> bool {
        self.0
            .as_ref()
            .is_none_or(|openings| openings.contains_regular_point(p))
    }
}

fn mask_openings(
    imported: &Design,
    step_id: u32,
    bottom: bool,
    resolution: Resolution,
) -> Result<MaskOpenings> {
    let mut images = Vec::new();
    for (index, layer) in imported.layer_definitions.iter().enumerate() {
        let (on_top, on_bottom) = super::layers::faces(layer.side);
        if layer.layer_function != LayerFunction::Soldermask
            || !if bottom { on_bottom } else { on_top }
        {
            continue;
        }
        let doc = imported.materialize_step_layer(step_id, LayerId(index as u32))?;
        images.push(doc.into_layer_image(
            0,
            layer_role(layer.layer_function),
            ir_side(layer.side),
            resolution,
        )?);
    }
    if images.is_empty() {
        return Ok(MaskOpenings(None));
    }
    let openings = ContourSet::union_all(resolution, images)?;
    Ok(MaskOpenings(Some(openings.prepare_query())))
}
