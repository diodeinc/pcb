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

use anyhow::Result;
use ipc2581::types::{LayerFunction, Side as IpcSide};
use odbpp::write::{
    Drill, Eda, EndPoint, Exposure, FeatureKind, Fid, FidKind, LayerType, Net, NetPoint, Netlist,
    NetlistNet, PlaneCutout, PlaneFill, Side, Subnet, SubnetKind, legal_net_name,
};
use pcb_ir::dialects::ipc::{
    ArtworkScope, Design, FeatureKind as IrFeatureKind, FeatureRole, LayerId, PlatingKind,
};
use pcb_ir::dialects::nc;
use pcb_ir::geom::path::PathOp;
use pcb_ir::geom::{BBox, Point, Polarity};

use super::Row;
use crate::manufacturing::drill::{XncSpanKey, nc_from_design, xnc_span_key};

const VIEW: ArtworkScope = ArtworkScope::Board;
/// Center match tolerance for joining copper pads to holes/vias and trace ends.
const MATCH_TOL_MM: f64 = 0.01;
const MASK_CELL_MM: f64 = 2.0;

/// Build `eda/data` and `netlists/cadnet/netlist` for the board step.
pub(super) fn board_connectivity(imported: &Design, rows: &[Row]) -> Result<(Eda, Netlist)> {
    let copper = imported.copper_stack();
    let copper_rows = map_copper_rows(imported, &copper, rows);
    let copper_sides = copper_layer_sides(imported, &copper, &copper_rows);
    let top_mask = build_mask_grid(imported, IpcSide::Top)?;
    let bot_mask = build_mask_grid(imported, IpcSide::Bottom)?;
    let exposure = |at: Point| match (top_mask.contains(at), bot_mask.contains(at)) {
        (true, true) => Exposure::Exposed,
        (true, false) => Exposure::CoveredBottom,
        (false, true) => Exposure::CoveredTop,
        (false, false) => Exposure::Covered,
    };

    // Single pass over copper layers: collect pads/fiducials and trace anchors.
    let mut pads = Vec::<PadEntry>::new();
    let mut pad_index = PointIndex::<()>::default();
    let mut trace_anchors = AnchorIndex::default();
    for (copper_idx, &sym) in copper.iter().enumerate() {
        let Some(layer_id) = layer_id_of(imported, sym) else {
            continue;
        };
        let row = copper_rows.get(&copper_idx).copied();
        for occ in imported.feature_occurrences(layer_id, VIEW)? {
            let Some(feature) = imported.feature_definition(occ.id.feature) else {
                continue;
            };
            if feature.polarity != Polarity::Dark {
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
                pads.push(PadEntry {
                    net,
                    at,
                    bbox,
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
                            trace_anchors.insert(net.as_deref(), pt);
                        }
                    }
                }
            }
        }
    }

    // Plated drill holes and slots from NC lowering.
    let nc = nc_from_design(imported, VIEW)?;
    let mut raw_points = Vec::<(Option<String>, NetPoint)>::new();
    let mut comp_holes = PointIndex::<()>::default();
    let mut via_holes = PointIndex::<(i64, i64)>::default();
    let mut plated_hole_bboxes = Vec::<(Option<String>, (usize, usize), Point)>::new();

    for object in &nc.objects {
        if object.plating != nc::Plating::Plated {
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
        let span = xnc_span_key(&copper, &object.span);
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
        // 8.1 excludes internal holes from cadnet side `I` points.
        let Some(side) = hole_side(span, &copper_sides) else {
            continue;
        };
        let epoint = if is_via && trace_anchors.count(net.as_deref(), at) >= 2 {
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
                exposure: exposure(at),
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
            // Copper land of a slotted PTH pad whose PadStackDef has no hole def.
            continue;
        }
        let Some(&side) = copper_sides.get(pad.copper_idx) else {
            continue;
        };
        let w = (pad.bbox.max.x - pad.bbox.min.x).max(0.0);
        let h = (pad.bbox.max.y - pad.bbox.min.y).max(0.0);
        raw_points.push((
            pad.net.clone(),
            NetPoint {
                at: pad.at,
                drill_radius: None,
                size: (w > 0.0 && h > 0.0).then_some((w, h)),
                side,
                epoint: EndPoint::End,
                exposure: exposure(pad.at),
                via: pad.is_via,
                fiducial: pad.is_fiducial,
                testpoint: false,
                staggered: None,
            },
        ));
    }

    // Shared canonical net name mapping across eda/data and cadnet/netlist.
    let net_map = build_net_name_map(rows, &raw_points);

    let netlist = assemble_netlist(&raw_points, &net_map);
    let eda = assemble_eda(rows, &net_map, &via_holes, &pad_index);

    Ok((eda, netlist))
}

struct PadEntry {
    net: Option<String>,
    at: Point,
    bbox: BBox,
    is_via: bool,
    is_plated: bool,
    is_fiducial: bool,
    copper_idx: usize,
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
    copper: &[ipc2581::Symbol],
    rows: &[Row],
) -> HashMap<usize, usize> {
    let mut map = HashMap::new();
    for (copper_idx, &sym) in copper.iter().enumerate() {
        let name = imported.resolve(sym);
        if let Some(row_idx) = rows.iter().position(|r| {
            matches!(
                r.layer.kind,
                LayerType::Signal | LayerType::PowerGround | LayerType::Mixed
            ) && r.layer.name == name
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

#[derive(Default)]
struct AnchorIndex {
    unassigned: HashMap<(i64, i64), u32>,
    named: HashMap<String, HashMap<(i64, i64), u32>>,
}

impl AnchorIndex {
    fn insert(&mut self, net: Option<&str>, at: Point) {
        let cell = quantize(at, MATCH_TOL_MM);
        let map = match net {
            None => &mut self.unassigned,
            Some(name) => self.named.entry(name.to_string()).or_default(),
        };
        *map.entry(cell).or_insert(0) += 1;
    }

    fn count(&self, net: Option<&str>, at: Point) -> u32 {
        let Some(map) = (match net {
            None => Some(&self.unassigned),
            Some(name) => self.named.get(name),
        }) else {
            return 0;
        };
        let (cx, cy) = quantize(at, MATCH_TOL_MM);
        let mut total = 0u32;
        for dx in -1..=1 {
            for dy in -1..=1 {
                if let Some(&n) = map.get(&(cx + dx, cy + dy)) {
                    total = total.saturating_add(n);
                }
            }
        }
        total
    }
}

fn build_net_name_map(
    rows: &[Row],
    points: &[(Option<String>, NetPoint)],
) -> HashMap<String, String> {
    let mut raw_names = BTreeSet::<String>::new();
    for row in rows {
        if is_eda_layer(row.layer.kind) {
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

fn assemble_netlist(
    raw_points: &[(Option<String>, NetPoint)],
    net_map: &HashMap<String, String>,
) -> Netlist {
    let mut unassigned = Vec::new();
    let mut by_net = BTreeMap::<String, Vec<NetPoint>>::new();
    for (net, point) in raw_points {
        match net {
            None => unassigned.push(point.clone()),
            Some(raw) => {
                let name = net_map[raw].clone();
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
    rows: &[Row],
    net_map: &HashMap<String, String>,
    via_holes: &PointIndex<(i64, i64)>,
    pad_index: &PointIndex<()>,
) -> Eda {
    let mut unassigned = NetSubnets::default();
    let mut by_net = BTreeMap::<String, NetSubnets>::new();

    for (row_idx, row) in rows.iter().enumerate() {
        if !is_eda_layer(row.layer.kind) {
            continue;
        }
        let is_hole_layer = matches!(row.layer.kind, LayerType::Drill | LayerType::Rout);
        let kinds = row.features.kinds();
        let mut covered = vec![false; kinds.len()];

        for (raw_net, range) in &row.nets {
            let legal = &net_map[raw_net];
            let entry = by_net.entry(legal.clone()).or_default();
            for f_idx in range.clone() {
                if f_idx >= kinds.len() {
                    continue;
                }
                covered[f_idx] = true;
                record_eda_feature(
                    entry,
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

        // Unassigned plated holes and copper pads belong to NET $NONE$.
        for (f_idx, &kind) in kinds.iter().enumerate() {
            if covered[f_idx] {
                continue;
            }
            if is_hole_layer {
                record_eda_feature(
                    &mut unassigned,
                    true,
                    row_idx,
                    f_idx,
                    kind,
                    None,
                    via_holes,
                    pad_index,
                );
            } else {
                let at = match kind {
                    FeatureKind::Pad {
                        at,
                        polarity: Polarity::Dark,
                    } => Some(at),
                    FeatureKind::Surface {
                        center,
                        polarity: Polarity::Dark,
                    } => Some(center),
                    _ => None,
                };
                if let Some(at) = at {
                    if let Some(&vkey) = via_holes.find(None, row_idx, at) {
                        unassigned.vias.entry(vkey).or_default().push(Fid {
                            kind: FidKind::Copper,
                            row: row_idx,
                            feature: f_idx,
                        });
                    } else if pad_index.find(None, row_idx, at).is_some() {
                        unassigned.traces.push(Fid {
                            kind: FidKind::Copper,
                            row: row_idx,
                            feature: f_idx,
                        });
                    }
                }
            }
        }
    }

    let mut nets = Vec::with_capacity(by_net.len() + 1);
    let unassigned_subnets = into_subnets(unassigned);
    if !unassigned_subnets.is_empty() {
        nets.push(Net {
            name: "$NONE$".to_string(),
            subnets: unassigned_subnets,
        });
    }
    for (name, acc) in by_net {
        let subnets = into_subnets(acc);
        if !subnets.is_empty() {
            nets.push(Net { name, subnets });
        }
    }
    Eda { nets }
}

#[allow(clippy::too_many_arguments)]
fn record_eda_feature(
    entry: &mut NetSubnets,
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
            } => {
                let vkey = quantize(at, 0.001);
                entry.vias.entry(vkey).or_default().push(Fid {
                    kind: FidKind::Hole,
                    row: row_idx,
                    feature: f_idx,
                });
            }
            FeatureKind::Hole {
                drill: Drill::Plated,
                ..
            } => {
                entry.traces.push(Fid {
                    kind: FidKind::Hole,
                    row: row_idx,
                    feature: f_idx,
                });
            }
            FeatureKind::Hole {
                drill: Drill::NonPlated,
                ..
            } => {}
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
        FeatureKind::Line { .. } | FeatureKind::Arc { .. } => {
            entry.traces.push(fid);
        }
        FeatureKind::Pad { at, .. } => {
            if let Some(&vkey) = via_holes.find(raw_net, row_idx, at) {
                entry.vias.entry(vkey).or_default().push(fid);
            } else {
                entry.traces.push(fid);
            }
        }
        FeatureKind::Surface { center, .. } => {
            if let Some(&vkey) = via_holes.find(raw_net, row_idx, center) {
                entry.vias.entry(vkey).or_default().push(fid);
            } else if pad_index.find(raw_net, row_idx, center).is_some() {
                entry.traces.push(fid);
            } else {
                entry.planes.entry(row_idx).or_default().push(fid);
            }
        }
        FeatureKind::Hole { .. } => {}
    }
}

fn into_subnets(acc: NetSubnets) -> Vec<Subnet> {
    let mut subnets = Vec::new();
    if !acc.traces.is_empty() {
        subnets.push(Subnet {
            kind: SubnetKind::Trace,
            fids: acc.traces,
        });
    }
    for (_, fids) in acc.vias {
        subnets.push(Subnet {
            kind: SubnetKind::Via,
            fids,
        });
    }
    for (_, fids) in acc.planes {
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

/// Spatial index of soldermask openings (`dark` minus `clear`).
#[derive(Default)]
struct MaskGrid {
    dark: BBoxGrid,
    clear: BBoxGrid,
}

impl MaskGrid {
    fn contains(&self, p: Point) -> bool {
        self.dark.contains(p) && !self.clear.contains(p)
    }
}

#[derive(Default)]
struct BBoxGrid {
    cells: HashMap<(i32, i32), Vec<BBox>>,
    large: Vec<BBox>,
}

impl BBoxGrid {
    fn insert(&mut self, bbox: BBox) {
        if bbox.is_empty() {
            return;
        }
        let x0 = (bbox.min.x / MASK_CELL_MM).floor() as i32;
        let y0 = (bbox.min.y / MASK_CELL_MM).floor() as i32;
        let x1 = (bbox.max.x / MASK_CELL_MM).floor() as i32;
        let y1 = (bbox.max.y / MASK_CELL_MM).floor() as i32;
        let count = (i64::from(x1) - i64::from(x0) + 1) * (i64::from(y1) - i64::from(y0) + 1);
        if count > 16 {
            self.large.push(bbox);
            return;
        }
        for x in x0..=x1 {
            for y in y0..=y1 {
                self.cells.entry((x, y)).or_default().push(bbox);
            }
        }
    }

    fn contains(&self, p: Point) -> bool {
        if self.large.iter().any(|&b| bbox_contains(b, p)) {
            return true;
        }
        let cx = (p.x / MASK_CELL_MM).floor() as i32;
        let cy = (p.y / MASK_CELL_MM).floor() as i32;
        self.cells
            .get(&(cx, cy))
            .is_some_and(|list| list.iter().any(|&b| bbox_contains(b, p)))
    }
}

fn build_mask_grid(imported: &Design, side: IpcSide) -> Result<MaskGrid> {
    let mut grid = MaskGrid::default();
    for (index, layer) in imported.layer_definitions.iter().enumerate() {
        if layer.layer_function != LayerFunction::Soldermask || layer.side != Some(side) {
            continue;
        }
        for occ in imported.feature_occurrences(LayerId(index as u32), VIEW)? {
            let Some(feature) = imported.feature_definition(occ.id.feature) else {
                continue;
            };
            let bbox = feature.bbox.transformed(occ.root_from_local);
            match feature.polarity {
                Polarity::Dark => grid.dark.insert(bbox),
                Polarity::Clear => grid.clear.insert(bbox),
            }
        }
    }
    Ok(grid)
}
