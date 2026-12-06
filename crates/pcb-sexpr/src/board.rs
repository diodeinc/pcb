//! KiCad board file (.kicad_pcb) utilities.
//!
//! Structural predicates for identifying specific string positions in KiCad PCB files.

use crate::{
    Node, NodeWalkCtx, PatchSet, Sexpr, Span, find_named_list_index, formatter, number_as_f64,
};
use std::collections::{BTreeMap, HashSet};

fn net_name_index(items: &[Node<'_>]) -> Option<usize> {
    if items.first().and_then(Node::as_sym) != Some("net") {
        return None;
    }
    if items.get(1).and_then(Node::as_str).is_some() {
        Some(1)
    } else if items.get(2).and_then(Node::as_str).is_some() {
        Some(2)
    } else {
        None
    }
}

/// Return the net name from a KiCad `(net ...)` list across KiCad 9 and 10.
pub fn net_name_str<'a>(items: &'a [Node<'a>]) -> Option<&'a str> {
    items.get(net_name_index(items)?).and_then(Node::as_str)
}

/// Check if node is a group name: `(group "NAME" ...)`
pub fn is_group_name(ctx: &NodeWalkCtx<'_>) -> bool {
    ctx.index_in_parent == Some(1) && ctx.parent_tag() == Some("group")
}

/// Check if node is a net name in `(net ...)` across KiCad 9 and 10.
pub fn is_net_name(ctx: &NodeWalkCtx<'_>) -> bool {
    let Some(items) = ctx.parent().and_then(Node::as_list) else {
        return false;
    };
    ctx.index_in_parent == net_name_index(items)
}

/// Check if node is a footprint Path property: `(property "Path" "VALUE")` inside a footprint.
pub fn is_footprint_path_property(ctx: &NodeWalkCtx<'_>) -> bool {
    if ctx.index_in_parent != Some(2) || ctx.parent_tag() != Some("property") {
        return false;
    }
    // Check property name is "Path"
    let parent_items = ctx.parent().and_then(Node::as_list);
    if parent_items.and_then(|items| items.get(1)?.as_str()) != Some("Path") {
        return false;
    }
    // Check grandparent is footprint
    ctx.grandparent_tag() == Some("footprint")
}

/// Check if node is a footprint's internal path (UUID): `(path "/UUID")` inside a footprint.
/// This is KiCad's internal identifier, not our custom Path property.
pub fn is_footprint_kiid_path(ctx: &NodeWalkCtx<'_>) -> bool {
    // (path "/uuid") - string at index 1 inside a path list
    if ctx.index_in_parent != Some(1) || ctx.parent_tag() != Some("path") {
        return false;
    }
    // Check grandparent is footprint
    ctx.grandparent_tag() == Some("footprint")
}

/// Check if node is a legacy zone net_name: `(net_name "NAME")` inside a zone.
pub fn is_zone_net_name(ctx: &NodeWalkCtx<'_>) -> bool {
    // (net_name "NAME") - string at index 1 inside net_name list
    if ctx.index_in_parent != Some(1) || ctx.parent_tag() != Some("net_name") {
        return false;
    }
    // Check grandparent is zone
    ctx.grandparent_tag() == Some("zone")
}

#[derive(Debug, Clone, PartialEq)]
pub struct FootprintAt {
    pub x: f64,
    pub y: f64,
    pub rot: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FootprintPad {
    pub number: String,
    pub uuid: Option<String>,
    pub net_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FootprintInfo {
    /// Footprint identifier from `(footprint "<FPID>" ...)`.
    pub fpid: Option<String>,
    pub uuid: Option<String>,
    pub layer: Option<String>,
    pub at: Option<FootprintAt>,
    /// KiCad PCB footprint `(path "...")` value.
    pub path: String,
    pub sheetname: Option<String>,
    pub sheetfile: Option<String>,
    pub attrs: Vec<String>,
    /// All `(property "NAME" "VALUE" ...)` pairs inside the footprint.
    pub properties: BTreeMap<String, String>,
    pub pads: Vec<FootprintPad>,
    /// Byte span of the full `(footprint ...)` list node within the source text.
    pub span: Span,
}

/// Transform a board-instance footprint from `.kicad_pcb` into a standalone `.kicad_mod` footprint.
///
/// KiCad PCB files embed *placed instances* of footprints. Import cannot assume the original
/// library `.kicad_mod` is available, so we de-instance the embedded S-expression:
///
/// - Drop instance-only fields: root `(at ...)`, `(path ...)`, `(sheetname ...)`, `(sheetfile ...)`,
///   root `(uuid ...)`, and per-pad `(net ...)` / `(uuid ...)`.
/// - Normalize back-side instances to canonical front-side:
///   - Swap `B.* <-> F.*` layers.
///   - Remove `mirror` from `(justify ...)`.
/// - Normalize geometry:
///   - Local points are mirrored when on back side (flip Y).
///   - Footprint-embedded `zone` polygon points are stored in absolute board coords; convert them
///     back to footprint-local via inverse pose.
///   - Pad `(at ... ANGLE)` angles are serialized as board-absolute; convert back to pad-local.
///
/// See `docs/specs/kicad-import.md` for the full math model.
pub fn transform_board_instance_footprint_to_standalone(
    footprint_sexpr: &str,
    board: &Node<'_>,
) -> Result<String, String> {
    let root = crate::parse(footprint_sexpr).map_err(|e| format!("{e:#}"))?;
    let items = root
        .as_list()
        .ok_or_else(|| "footprint is not a list".to_string())?;
    if items.first().and_then(Sexpr::as_sym) != Some("footprint") {
        return Err("expected (footprint ...)".to_string());
    }

    let pose = FootprintInstancePose::from_board_instance_footprint(items);

    let Some(raw_name) = items.get(1).and_then(Sexpr::as_str) else {
        return Err("expected (footprint \"<name>\" ...)".to_string());
    };
    let name = footprint_name_from_fpid(raw_name);

    let mut out_items: Vec<Sexpr> = Vec::new();
    out_items.push(Sexpr::symbol("footprint"));
    out_items.push(Sexpr::string(name.clone()));

    // Embedded footprints inherit the board's format, including version-dependent syntax.
    let board_items = kicad_pcb_items(board)?;
    for tag in ["version", "generator", "generator_version"] {
        if let Some(node) = direct_child(board_items, tag) {
            out_items.push(node.to_sexpr());
        } else if tag == "version" {
            return Err("KiCad PCB is missing its format version".to_string());
        }
    }
    let mut has_fp_text = false;

    // First pass: keep most children, filtering board-instance fields.
    let mut children: Vec<Sexpr> = Vec::new();
    for child in items.iter().skip(2) {
        let Some(list) = child.as_list() else {
            // Preserve raw atoms/comments if any (unlikely, but harmless).
            children.push(child.clone());
            continue;
        };

        let tag = list.first().and_then(Sexpr::as_sym).unwrap_or("");
        match tag {
            "at" | "path" | "sheetname" | "sheetfile" | "property" | "locked" => continue,
            "uuid" => continue,
            "version" | "generator" | "generator_version" => continue,
            "fp_text" => {
                has_fp_text = true;
                children.push(deinstance_node(child, &pose, DeinstanceCtx::default())?);
            }
            "embedded_files" => children.push(inline_embedded_files(list, board_items)),
            _ => children.push(deinstance_node(child, &pose, DeinstanceCtx::default())?),
        }
    }

    // Many `.kicad_mod` footprints contain fp_text reference/value/user.
    // If the instance footprint did not include them, add minimal placeholders.
    if !has_fp_text {
        let fp_texts: Vec<Sexpr> = vec![
            min_fp_text("reference", "REF**", "F.SilkS"),
            min_fp_text("value", &name, "F.Fab"),
            min_fp_text("user", "${REFERENCE}", "F.Fab"),
        ];
        out_items.extend(fp_texts);
    }

    out_items.extend(children);

    Ok(Sexpr::list(out_items).to_string())
}

/// A board stores every footprint's embedded blobs in its own `(embedded_files ...)`;
/// the placed footprint only lists data-less `(file (name ...) (checksum ...))` stubs.
/// Swap each stub for the board's full entry so the standalone footprint is self-contained.
fn inline_embedded_files(stubs: &[Sexpr], board_items: &[Node<'_>]) -> Sexpr {
    fn stub_name(file: &Sexpr) -> Option<&str> {
        file.find_list("name")?.get(1)?.as_atom()
    }
    fn board_file_name<'a>(file: &Node<'a>) -> Option<&'a str> {
        file.find_list("name")?.get(1)?.as_atom()
    }
    let board_files = direct_child(board_items, "embedded_files")
        .and_then(Node::as_list)
        .unwrap_or_default();
    Sexpr::list(
        stubs
            .iter()
            .map(|stub| {
                let name = stub_name(stub);
                board_files
                    .iter()
                    .find(|file| name.is_some() && board_file_name(file) == name)
                    .map(Node::to_sexpr)
                    .unwrap_or_else(|| stub.clone())
            })
            .collect(),
    )
}

/// Convert a KiCad footprint identifier like `lib:fpname` to the footprint name `fpname`.
pub fn footprint_name_from_fpid(fpid: &str) -> String {
    // `lib:fpname` -> `fpname`
    fpid.rsplit_once(':')
        .map(|(_, name)| name)
        .unwrap_or(fpid)
        .trim()
        .to_string()
}

#[derive(Debug, Clone, Copy)]
struct FootprintInstancePose {
    tx: f64,
    ty: f64,
    rot_deg: f64,
    is_back: bool,
}

impl FootprintInstancePose {
    fn from_board_instance_footprint(items: &[Sexpr]) -> Self {
        let mut tx = 0.0;
        let mut ty = 0.0;
        let mut rot_deg = 0.0;
        let mut is_back = false;

        for child in items.iter().skip(2) {
            let Some(list) = child.as_list() else {
                continue;
            };

            match list.first().and_then(Sexpr::as_sym) {
                Some("at") => {
                    if let (Some(x), Some(y)) = (
                        list.get(1).and_then(number_as_f64),
                        list.get(2).and_then(number_as_f64),
                    ) {
                        tx = x;
                        ty = y;
                        rot_deg = list.get(3).and_then(number_as_f64).unwrap_or(0.0);
                    }
                }
                Some("layer") => {
                    if let Some(layer) = list.get(1).and_then(Sexpr::as_str) {
                        is_back = layer.starts_with("B.");
                    }
                }
                _ => {}
            }
        }

        Self {
            tx,
            ty,
            rot_deg,
            is_back,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct DeinstanceCtx {
    coord_space: CoordSpace,
    angle_semantics: AngleSemantics,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum CoordSpace {
    #[default]
    Local,
    ZoneAbs,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum AngleSemantics {
    #[default]
    None,
    PadAbs,
    TextAbs,
}

fn deinstance_node(
    node: &Sexpr,
    pose: &FootprintInstancePose,
    ctx: DeinstanceCtx,
) -> Result<Sexpr, String> {
    let Some(items) = node.as_list() else {
        return Ok(node.clone());
    };
    if items.is_empty() {
        return Ok(node.clone());
    }

    let tag = items.first().and_then(Sexpr::as_sym).unwrap_or("");

    match tag {
        "pad" => return deinstance_pad(node, pose),
        "fp_text" => {
            return deinstance_generic_list(
                node,
                pose,
                DeinstanceCtx {
                    angle_semantics: AngleSemantics::TextAbs,
                    ..ctx
                },
            );
        }
        "zone" => {
            return deinstance_generic_list(
                node,
                pose,
                DeinstanceCtx {
                    coord_space: CoordSpace::ZoneAbs,
                    angle_semantics: AngleSemantics::None,
                },
            );
        }
        "at" => return deinstance_at(node, pose, ctx.angle_semantics),
        "start" | "end" | "center" | "mid" => return deinstance_xy_tag(tag, node, pose, ctx),
        "xy" => return deinstance_xy_tag("xy", node, pose, ctx),
        "layer" => return deinstance_layer(node, pose),
        "layers" => return deinstance_layers(node, pose),
        "justify" => return deinstance_justify(node, pose),
        _ => {}
    }

    deinstance_generic_list(node, pose, ctx)
}

fn deinstance_generic_list(
    node: &Sexpr,
    pose: &FootprintInstancePose,
    ctx: DeinstanceCtx,
) -> Result<Sexpr, String> {
    let items = node
        .as_list()
        .ok_or_else(|| "list is not a list".to_string())?;

    let mut out: Vec<Sexpr> = Vec::with_capacity(items.len());
    out.push(items[0].clone());
    for child in items.iter().skip(1) {
        out.push(deinstance_node(child, pose, ctx)?);
    }
    Ok(Sexpr::list(out))
}

fn deinstance_pad(node: &Sexpr, pose: &FootprintInstancePose) -> Result<Sexpr, String> {
    let items = node
        .as_list()
        .ok_or_else(|| "pad is not a list".to_string())?;
    if items.first().and_then(Sexpr::as_sym) != Some("pad") {
        return Err("expected (pad ...)".to_string());
    }

    let mut out: Vec<Sexpr> = Vec::new();
    out.push(Sexpr::symbol("pad"));

    // Keep pad number/type/shape atoms.
    for item in items.iter().skip(1).take(3) {
        out.push(item.clone());
    }

    let ctx = DeinstanceCtx {
        angle_semantics: AngleSemantics::PadAbs,
        coord_space: CoordSpace::Local,
    };

    for child in items.iter().skip(4) {
        let Some(list) = child.as_list() else {
            out.push(child.clone());
            continue;
        };
        match list.first().and_then(Sexpr::as_sym) {
            Some("net") => continue,
            Some("uuid") => continue,
            _ => out.push(deinstance_node(child, pose, ctx)?),
        }
    }

    Ok(Sexpr::list(out))
}

fn deinstance_at(
    node: &Sexpr,
    pose: &FootprintInstancePose,
    semantics: AngleSemantics,
) -> Result<Sexpr, String> {
    let items = node
        .as_list()
        .ok_or_else(|| "at is not a list".to_string())?;
    if items.first().and_then(Sexpr::as_sym) != Some("at") {
        return Err("expected (at ...)".to_string());
    }
    if items.len() < 3 {
        return Ok(node.clone());
    }

    let Some(x) = items.get(1).and_then(number_as_f64) else {
        return Ok(node.clone());
    };
    let Some(y) = items.get(2).and_then(number_as_f64) else {
        return Ok(node.clone());
    };

    let out_y = if pose.is_back { -y } else { y };

    let mut out: Vec<Sexpr> = Vec::with_capacity(items.len());
    out.push(Sexpr::symbol("at"));
    out.push(Sexpr::float(x));
    out.push(Sexpr::float(out_y));

    let abs_angle = items.get(3).and_then(number_as_f64).unwrap_or(0.0);

    let local_angle = match semantics {
        AngleSemantics::None => None,
        AngleSemantics::PadAbs => Some(if pose.is_back {
            pose.rot_deg - abs_angle
        } else {
            abs_angle - pose.rot_deg
        }),
        AngleSemantics::TextAbs => Some(if pose.is_back {
            pose.rot_deg + 180.0 - abs_angle
        } else {
            abs_angle - pose.rot_deg
        }),
    };

    if let Some(angle) = local_angle {
        let angle = normalize_deg(angle);
        if angle != 0.0 {
            out.push(Sexpr::float(angle));
        }
    } else if items.len() >= 4 {
        // Preserve original angle for nodes we don't reinterpret.
        out.push(items[3].clone());
    }

    // Preserve any trailing items.
    out.extend(items.iter().skip(4).cloned());

    Ok(Sexpr::list(out))
}

fn deinstance_xy_tag(
    tag: &str,
    node: &Sexpr,
    pose: &FootprintInstancePose,
    ctx: DeinstanceCtx,
) -> Result<Sexpr, String> {
    let items = node
        .as_list()
        .ok_or_else(|| format!("{tag} is not a list"))?;
    if items.first().and_then(Sexpr::as_sym) != Some(tag) {
        return Err(format!("expected ({tag} ...)"));
    }
    if items.len() < 3 {
        return Ok(node.clone());
    }

    let Some(x) = items.get(1).and_then(number_as_f64) else {
        return Ok(node.clone());
    };
    let Some(y) = items.get(2).and_then(number_as_f64) else {
        return Ok(node.clone());
    };

    let (out_x, out_y) = match ctx.coord_space {
        CoordSpace::Local => (x, if pose.is_back { -y } else { y }),
        CoordSpace::ZoneAbs => deinstance_point_from_zone_abs(x, y, pose),
    };

    let mut out: Vec<Sexpr> = Vec::with_capacity(items.len());
    out.push(Sexpr::symbol(tag));
    out.push(Sexpr::float(out_x));
    out.push(Sexpr::float(out_y));
    out.extend(items.iter().skip(3).cloned());
    Ok(Sexpr::list(out))
}

fn deinstance_point_from_zone_abs(x: f64, y: f64, pose: &FootprintInstancePose) -> (f64, f64) {
    // Inverse of: p_file = t + R(theta) * (M(p_local) if is_back else p_local)
    let mut px = x - pose.tx;
    let mut py = y - pose.ty;

    let theta = (-pose.rot_deg).to_radians();
    let (s, c) = theta.sin_cos();
    let rx = c * px - s * py;
    let ry = s * px + c * py;
    px = rx;
    py = ry;

    if pose.is_back {
        py = -py;
    }

    (px, py)
}

fn normalize_deg(mut deg: f64) -> f64 {
    deg %= 360.0;
    if deg <= -180.0 {
        deg += 360.0;
    } else if deg > 180.0 {
        deg -= 360.0;
    }

    // Prefer KiCad's canonical 180 instead of -180.
    if (deg + 180.0).abs() < 1e-9 {
        deg = 180.0;
    }

    if deg.abs() < 1e-9 { 0.0 } else { deg }
}

fn deinstance_layer(node: &Sexpr, pose: &FootprintInstancePose) -> Result<Sexpr, String> {
    let items = node
        .as_list()
        .ok_or_else(|| "layer is not a list".to_string())?;
    if items.first().and_then(Sexpr::as_sym) != Some("layer") {
        return Err("expected (layer ...)".to_string());
    }

    if !pose.is_back {
        return Ok(node.clone());
    }

    let Some(layer) = items.get(1).and_then(Sexpr::as_str) else {
        return Ok(node.clone());
    };

    let swapped = swap_layer_side(layer);

    let mut out: Vec<Sexpr> = Vec::with_capacity(items.len());
    out.push(Sexpr::symbol("layer"));
    out.push(Sexpr::string(swapped));
    out.extend(items.iter().skip(2).cloned());
    Ok(Sexpr::list(out))
}

fn deinstance_layers(node: &Sexpr, pose: &FootprintInstancePose) -> Result<Sexpr, String> {
    let items = node
        .as_list()
        .ok_or_else(|| "layers is not a list".to_string())?;
    if items.first().and_then(Sexpr::as_sym) != Some("layers") {
        return Err("expected (layers ...)".to_string());
    }

    if !pose.is_back {
        return Ok(node.clone());
    }

    let mut out: Vec<Sexpr> = Vec::with_capacity(items.len());
    out.push(Sexpr::symbol("layers"));
    for item in items.iter().skip(1) {
        if let Some(layer) = item.as_str() {
            out.push(Sexpr::string(swap_layer_side(layer)));
        } else {
            out.push(item.clone());
        }
    }
    Ok(Sexpr::list(out))
}

fn swap_layer_side(layer: &str) -> String {
    if let Some(rest) = layer.strip_prefix("B.") {
        format!("F.{rest}")
    } else if let Some(rest) = layer.strip_prefix("F.") {
        format!("B.{rest}")
    } else {
        layer.to_string()
    }
}

fn deinstance_justify(node: &Sexpr, pose: &FootprintInstancePose) -> Result<Sexpr, String> {
    let items = node
        .as_list()
        .ok_or_else(|| "justify is not a list".to_string())?;
    if items.first().and_then(Sexpr::as_sym) != Some("justify") {
        return Err("expected (justify ...)".to_string());
    }

    if !pose.is_back {
        return Ok(node.clone());
    }

    let mut out: Vec<Sexpr> = Vec::with_capacity(items.len());
    out.push(Sexpr::symbol("justify"));
    for item in items.iter().skip(1) {
        if item.as_sym() == Some("mirror") {
            continue;
        }
        out.push(item.clone());
    }
    Ok(Sexpr::list(out))
}

fn min_fp_text(kind: &str, value: &str, layer: &str) -> Sexpr {
    Sexpr::list(vec![
        Sexpr::symbol("fp_text"),
        Sexpr::symbol(kind),
        Sexpr::string(value),
        Sexpr::list(vec![Sexpr::symbol("at"), Sexpr::int(0), Sexpr::int(0)]),
        Sexpr::list(vec![Sexpr::symbol("layer"), Sexpr::string(layer)]),
        Sexpr::list(vec![
            Sexpr::symbol("effects"),
            Sexpr::list(vec![
                Sexpr::symbol("font"),
                Sexpr::list(vec![Sexpr::symbol("size"), Sexpr::int(1), Sexpr::int(1)]),
                Sexpr::list(vec![Sexpr::symbol("thickness"), Sexpr::float(0.15)]),
            ]),
        ]),
    ])
}

/// Extract keyed footprints (those with a `(path "/...")`), ignoring unkeyed footprints.
pub fn extract_keyed_footprints(root: &Node<'_>) -> Result<Vec<FootprintInfo>, String> {
    let root_list = root
        .as_list()
        .ok_or_else(|| "KiCad PCB root is not a list".to_string())?;

    let mut out: Vec<FootprintInfo> = Vec::new();

    for node in root_list.iter().skip(1) {
        let Some(items) = node.as_list() else {
            continue;
        };
        if items.first().and_then(Node::as_sym) != Some("footprint") {
            continue;
        }

        let mut path: Option<String> = None;
        let mut uuid: Option<String> = None;
        let mut layer: Option<String> = None;
        let mut at: Option<FootprintAt> = None;
        let mut sheetname: Option<String> = None;
        let mut sheetfile: Option<String> = None;
        let mut attrs: Vec<String> = Vec::new();
        let mut properties: BTreeMap<String, String> = BTreeMap::new();
        let mut pads: Vec<FootprintPad> = Vec::new();

        for child in items.iter().skip(1) {
            let Some(list) = child.as_list() else {
                continue;
            };
            match list.first().and_then(Node::as_sym) {
                Some("path") => {
                    path = list.get(1).and_then(Node::as_str).map(str::to_string);
                }
                Some("uuid") => {
                    uuid = list.get(1).and_then(Node::as_str).map(str::to_string);
                }
                Some("layer") => {
                    layer = list.get(1).and_then(Node::as_str).map(str::to_string);
                }
                Some("at") => {
                    at = parse_at_list(list);
                }
                Some("sheetname") => {
                    sheetname = list.get(1).and_then(Node::as_str).map(str::to_string);
                }
                Some("sheetfile") => {
                    sheetfile = list.get(1).and_then(Node::as_str).map(str::to_string);
                }
                Some("attr") => {
                    attrs.extend(
                        list.iter()
                            .skip(1)
                            .filter_map(|n| n.as_sym().map(str::to_string)),
                    );
                }
                Some("property") => {
                    if let Some(name) = list.get(1).and_then(Node::as_str) {
                        let value = list
                            .get(2)
                            .and_then(Node::as_str)
                            .unwrap_or_default()
                            .to_string();
                        properties.insert(name.to_string(), value);
                    }
                }
                Some("pad") => {
                    if let Some(pad) = parse_pad_list(list) {
                        pads.push(pad);
                    }
                }
                _ => {}
            }
        }

        let Some(path) = path else {
            continue;
        };

        let fpid = items.get(1).and_then(Node::as_str).map(str::to_string);

        out.push(FootprintInfo {
            fpid,
            uuid,
            layer,
            at,
            path,
            sheetname,
            sheetfile,
            attrs,
            properties,
            pads,
            span: node.span(),
        });
    }

    Ok(out)
}

fn parse_at_list(list: &[Node<'_>]) -> Option<FootprintAt> {
    let x = list.get(1)?.as_number_f64()?;
    let y = list.get(2)?.as_number_f64()?;
    let rot = list.get(3).and_then(Node::as_number_f64);
    Some(FootprintAt { x, y, rot })
}

fn parse_pad_list(list: &[Node<'_>]) -> Option<FootprintPad> {
    let number = list.get(1).and_then(Node::as_str)?.to_string();

    let mut uuid: Option<String> = None;
    let mut net_name: Option<String> = None;

    for child in list.iter().skip(2) {
        let Some(items) = child.as_list() else {
            continue;
        };
        match items.first().and_then(Node::as_sym) {
            Some("uuid") => {
                uuid = items.get(1).and_then(Node::as_str).map(str::to_string);
            }
            Some("net") => {
                net_name = net_name_str(items).map(str::to_string);
            }
            _ => {}
        }
    }

    Some(FootprintPad {
        number,
        uuid,
        net_name,
    })
}

/// Extract a mapping from footprint reference designator to KiCad footprint `(path "...")`.
///
/// This is useful as a stable anchor for joining schematic/netlist/PCB data, since the PCB
/// uses `(path ...)` and the schematic/netlist use UUIDs that can be normalized into that path.
pub fn extract_footprint_refdes_to_kiid_path(
    root: &Node<'_>,
) -> Result<BTreeMap<String, String>, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let footprints = extract_keyed_footprints(root)?;
    for fp in footprints {
        let Some(refdes) = fp.properties.get("Reference").cloned() else {
            continue;
        };
        if out.insert(refdes.clone(), fp.path).is_some() {
            return Err(format!(
                "KiCad PCB contains multiple footprints with refdes {refdes}"
            ));
        }
    }

    Ok(out)
}

/// Build patches that remove top-level board items referencing layers absent from `layers`.
///
/// This is intended for stackup/layer-count sync: when the generated `(layers ...)` section
/// removes layers, any top-level segment, via, graphic, or other board item with a direct
/// `(layer "...")` or `(layers "...")` child for a removed layer is pruned. Multi-layer zones are
/// kept when at least one listed layer is still valid; their layer list and cached filled polygons
/// are pruned to the remaining layers. If a pruned item was listed in a KiCad group `(members ...)`
/// list, the stale UUID reference is removed as well.
pub fn build_prune_items_not_in_layers_patchset(
    board: &Node<'_>,
    layers: &Sexpr,
) -> Result<PatchSet, String> {
    let valid_layers = layer_names_from_layers_expr(layers)?;
    build_removed_layer_item_patchset(board, &valid_layers)
}

fn kicad_pcb_items<'a>(board: &'a Node<'a>) -> Result<&'a [Node<'a>], String> {
    let items = board
        .as_list()
        .ok_or_else(|| "PCB root is not an S-expression list".to_string())?;
    if items.first().and_then(Node::as_sym) != Some("kicad_pcb") {
        return Err("PCB root must start with (kicad_pcb ...)".to_string());
    }
    Ok(items)
}

fn layer_names_from_layers_expr(layers: &Sexpr) -> Result<HashSet<String>, String> {
    let items = layers
        .as_list()
        .ok_or_else(|| "Generated layers section is not a list".to_string())?;
    if items.first().and_then(Sexpr::as_sym) != Some("layers") {
        return Err("Generated layers section must start with (layers ...)".to_string());
    }

    let layer_names = items
        .iter()
        .skip(1)
        .filter_map(Sexpr::as_list)
        .filter_map(|item| item.get(1).and_then(Sexpr::as_str))
        .map(str::to_string)
        .collect::<HashSet<_>>();
    if layer_names.is_empty() {
        return Err("Generated layers section does not declare any layers".to_string());
    }

    Ok(layer_names)
}

fn build_removed_layer_item_patchset(
    board: &Node<'_>,
    valid_layers: &HashSet<String>,
) -> Result<PatchSet, String> {
    let root_items = kicad_pcb_items(board)?;
    let mut patches = PatchSet::new();
    let mut removed_uuids = HashSet::new();

    for item in root_items.iter().skip(1) {
        let Some(item_list) = item.as_list() else {
            continue;
        };
        let should_remove = if item_list.first().and_then(Node::as_sym) == Some("zone") {
            prune_zone_removed_layers(item_list, valid_layers, &mut patches)
        } else {
            top_level_item_references_removed_layer(item_list, valid_layers)
        };
        if should_remove {
            if let Some(uuid) = direct_child_string(item_list, "uuid") {
                removed_uuids.insert(uuid.to_string());
            }
            patches.replace_raw(item.span(), String::new());
        }
    }

    if !removed_uuids.is_empty() {
        patches.extend(build_group_member_prune_patchset(
            root_items,
            &removed_uuids,
        ));
    }

    Ok(patches)
}

fn direct_child<'a>(item: &'a [Node<'a>], name: &str) -> Option<&'a Node<'a>> {
    item.iter().skip(1).find(|child| {
        child
            .as_list()
            .and_then(|child_items| child_items.first())
            .and_then(Node::as_sym)
            == Some(name)
    })
}

fn direct_child_string<'a>(item: &'a [Node<'a>], name: &str) -> Option<&'a str> {
    direct_child(item, name)?
        .as_list()?
        .get(1)
        .and_then(Node::as_str)
}

fn build_group_member_prune_patchset(
    root_items: &[Node<'_>],
    removed_uuids: &HashSet<String>,
) -> PatchSet {
    let mut patches = PatchSet::new();

    for item in root_items.iter().skip(1) {
        let Some(item_list) = item.as_list() else {
            continue;
        };
        if item_list.first().and_then(Node::as_sym) != Some("group") {
            continue;
        }
        let Some(members) = direct_child(item_list, "members").and_then(Node::as_list) else {
            continue;
        };
        if !members
            .iter()
            .skip(1)
            .filter_map(Node::as_str)
            .any(|uuid| removed_uuids.contains(uuid))
        {
            continue;
        }

        let mut updated = item.to_sexpr();
        let Some(updated_items) = updated.as_list_mut() else {
            continue;
        };
        let Some(members_idx) = find_named_list_index(updated_items, "members") else {
            continue;
        };
        let Some(members) = updated_items[members_idx].as_list_mut() else {
            continue;
        };

        members.retain(|member| {
            member
                .as_str()
                .is_none_or(|uuid| !removed_uuids.contains(uuid))
        });
        patches.replace_raw(item.span(), updated.to_string());
    }

    patches
}

fn top_level_item_references_removed_layer(
    item: &[Node<'_>],
    valid_layers: &HashSet<String>,
) -> bool {
    item.iter().skip(1).any(|child| {
        let Some(child_items) = child.as_list() else {
            return false;
        };
        match child_items.first().and_then(Node::as_sym) {
            Some("layer") => child_items
                .get(1)
                .and_then(Node::as_str)
                .is_some_and(|layer| !valid_layers.contains(layer)),
            Some("layers") => child_items
                .iter()
                .skip(1)
                .filter_map(Node::as_str)
                .any(|layer| !valid_layers.contains(layer)),
            _ => false,
        }
    })
}

fn prune_zone_removed_layers(
    zone: &[Node<'_>],
    valid_layers: &HashSet<String>,
    patches: &mut PatchSet,
) -> bool {
    if let Some(layer) = direct_child_string(zone, "layer") {
        if !valid_layers.contains(layer) {
            return true;
        }
        prune_zone_cached_fill_layers(zone, valid_layers, patches);
        return false;
    }

    let Some(layers_child) = direct_child(zone, "layers") else {
        return false;
    };
    let Some(layers_items) = layers_child.as_list() else {
        return false;
    };

    let layers = layers_items
        .iter()
        .skip(1)
        .filter_map(Node::as_str)
        .collect::<Vec<_>>();
    let kept_layers = layers
        .iter()
        .copied()
        .filter(|layer| valid_layers.contains(*layer))
        .collect::<Vec<_>>();

    if kept_layers.is_empty() {
        return true;
    }

    if kept_layers.len() != layers.len() {
        patches.replace_raw(layers_child.span(), format_layers_list(&kept_layers));
    }
    prune_zone_cached_fill_layers(zone, valid_layers, patches);

    false
}

fn prune_zone_cached_fill_layers(
    zone: &[Node<'_>],
    valid_layers: &HashSet<String>,
    patches: &mut PatchSet,
) {
    for child in zone.iter().skip(1) {
        let Some(child_items) = child.as_list() else {
            continue;
        };
        if !matches!(
            child_items.first().and_then(Node::as_sym),
            Some("filled_polygon") | Some("fill_segments")
        ) {
            continue;
        }
        if direct_child_string(child_items, "layer")
            .is_some_and(|layer| !valid_layers.contains(layer))
        {
            patches.replace_raw(child.span(), String::new());
        }
    }
}

fn format_layers_list(layers: &[&str]) -> String {
    let mut text = String::from("(layers");
    for layer in layers {
        text.push(' ');
        text.push_str(&formatter::quote_string(layer));
    }
    text.push(')');
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Arena, PatchSet, parse};

    #[test]
    fn test_predicates() {
        let input = r#"(kicad_pcb
            (net 1 "VCC")
            (segment
                (net "SIG")
            )
            (group "Power" (uuid "123"))
            (footprint "R"
                (path "/abc-123")
                (property "Path" "Power.R1")
            )
            (zone
                (net 0)
                (net_name "gnd")
            )
        )"#;

        let arena = Arena::new();
        let board = arena.parse(input).unwrap();
        let mut found = Vec::new();

        board.walk_strings(|value, _span, ctx| {
            if is_net_name(&ctx) {
                found.push(format!("net:{value}"));
            } else if is_group_name(&ctx) {
                found.push(format!("group:{value}"));
            } else if is_footprint_path_property(&ctx) {
                found.push(format!("path_prop:{value}"));
            } else if is_footprint_kiid_path(&ctx) {
                found.push(format!("kiid:{value}"));
            } else if is_zone_net_name(&ctx) {
                found.push(format!("zone_net:{value}"));
            }
        });

        assert_eq!(
            found,
            vec![
                "net:VCC",
                "net:SIG",
                "group:Power",
                "kiid:/abc-123",
                "path_prop:Power.R1",
                "zone_net:gnd"
            ]
        );
    }

    #[test]
    fn test_patch_strings() {
        let input = r#"(kicad_pcb (net 1 "OLD") (segment (net "OLD")))"#;
        let arena = Arena::new();
        let board = arena.parse(input).unwrap();

        let mut patches = PatchSet::new();
        board.walk_strings(|value, span, ctx| {
            if is_net_name(&ctx) && value == "OLD" {
                patches.replace_string(span, "NEW");
            }
        });

        let mut result = Vec::new();
        patches.write_to(input, &mut result).unwrap();
        let result = String::from_utf8(result).unwrap();

        assert!(result.contains("\"NEW\""));
        assert!(!result.contains("\"OLD\""));
    }

    #[test]
    fn prune_items_not_in_layers_deletes_items_and_group_members() {
        let input = r#"(kicad_pcb
            (layers
                (0 "F.Cu" signal)
                (1 "In1.Cu" signal)
                (2 "In2.Cu" signal)
                (31 "B.Cu" signal)
                (39 "User.1" user)
                (41 "User.2" user)
            )
            (segment
                (start 0 0) (end 1 1) (width 0.2) (layer "In1.Cu") (net 1)
                (uuid "removed-inner-segment")
            )
            (segment
                (start 0 0) (end 1 1) (width 0.2) (layer "F.Cu") (net 1)
                (uuid "keep-front-segment")
            )
            (via
                (at 1 1) (size 0.6) (drill 0.3) (layers "F.Cu" "In2.Cu") (net 1)
                (uuid "removed-inner-via")
            )
            (via
                (at 2 2) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (net 1)
                (uuid "keep-through-via")
            )
            (zone
                (net 1) (net_name "VCC") (layer "In2.Cu") (uuid "removed-inner-zone")
            )
            (zone
                (net 1)
                (net_name "GND")
                (layers "F.Cu" "In2.Cu" "B.Cu")
                (uuid "keep-pruned-zone")
                (filled_polygon
                    (layer "F.Cu")
                    (pts (xy 1 1))
                )
                (filled_polygon
                    (layer "In2.Cu")
                    (pts (xy 9 9))
                )
                (fill_segments
                    (layer "In2.Cu")
                    (pts (xy 8 8))
                )
            )
            (gr_line
                (start 0 0) (end 1 1) (stroke (width 0.1) (type solid)) (layer "User.2")
                (uuid "removed-user-graphic")
            )
            (gr_line
                (start 0 0) (end 1 1) (stroke (width 0.1) (type solid)) (layer "User.1")
                (uuid "keep-user-graphic")
            )
            (group "routing"
                (uuid "keep-group")
                (members "removed-inner-segment" "keep-front-segment")
            )
            (footprint "Test:Keep"
                (layer "F.Cu")
                (uuid "keep-footprint")
                (pad "1" thru_hole circle
                    (at 0 0) (size 1 1) (drill 0.5)
                    (layers "*.Cu" "*.Mask")
                )
            )
        )"#;
        let layers = parse(
            r#"(layers
                (0 "F.Cu" signal)
                (2 "B.Cu" signal)
                (39 "User.1" user)
            )"#,
        )
        .unwrap();
        let arena = Arena::new();
        let board = arena.parse(input).unwrap();

        let patches = build_prune_items_not_in_layers_patchset(board, &layers).unwrap();
        let mut result = Vec::new();
        patches.write_to(input, &mut result).unwrap();
        let result = String::from_utf8(result).unwrap();

        assert!(!result.contains(r#"(uuid "removed-inner-segment")"#));
        assert!(!result.contains(r#"(uuid "removed-inner-via")"#));
        assert!(!result.contains(r#"(uuid "removed-inner-zone")"#));
        assert!(!result.contains(r#"(uuid "removed-user-graphic")"#));
        assert!(result.contains(r#"(uuid "keep-pruned-zone")"#));
        assert!(result.contains(r#"(layers "F.Cu" "B.Cu")"#));
        assert!(!result.contains(r#"(layers "F.Cu" "In2.Cu" "B.Cu")"#));
        assert!(result.contains("(xy 1 1)"));
        assert!(!result.contains("(xy 9 9)"));
        assert!(!result.contains("(xy 8 8)"));
        assert!(result.contains(r#"(uuid "keep-front-segment")"#));
        assert!(result.contains(r#"(uuid "keep-through-via")"#));
        assert!(result.contains(r#"(uuid "keep-user-graphic")"#));
        assert!(result.contains(r#"(members "keep-front-segment")"#));
        assert!(result.contains(r#"(uuid "keep-footprint")"#));
        assert!(result.contains(r#"(layers "*.Cu" "*.Mask")"#));
    }

    #[test]
    fn test_extract_footprint_refdes_to_kiid_path() {
        let input = r#"(kicad_pcb
            (footprint "R"
                (path "/abc-123")
                (property "Reference" "R1")
            )
            (footprint "C"
                (path "/def-456")
                (property "Reference" "C1")
            )
        )"#;

        let arena = Arena::new();
        let board = arena.parse(input).unwrap();
        let map = extract_footprint_refdes_to_kiid_path(board).unwrap();
        assert_eq!(map.get("R1").map(String::as_str), Some("/abc-123"));
        assert_eq!(map.get("C1").map(String::as_str), Some("/def-456"));
    }

    #[test]
    fn test_extract_keyed_footprints() {
        let input = r#"(kicad_pcb
            (footprint "R"
                (layer "F.Cu")
                (uuid "u1")
                (at 1 2 90)
                (property "Reference" "R1")
                (path "/abc-123")
                (pad "1" smd (net 1 "VCC") (uuid "p1"))
                (pad "2" smd (net 2 "GND"))
            )
            (footprint "C"
                (property "Reference" "C1")
            )
        )"#;

        let arena = Arena::new();
        let board = arena.parse(input).unwrap();
        let fps = extract_keyed_footprints(board).unwrap();
        assert_eq!(fps.len(), 1);
        let fp = &fps[0];
        assert_eq!(fp.fpid.as_deref(), Some("R"));
        assert_eq!(fp.layer.as_deref(), Some("F.Cu"));
        assert_eq!(fp.uuid.as_deref(), Some("u1"));
        assert_eq!(fp.path, "/abc-123");
        assert_eq!(
            fp.at,
            Some(FootprintAt {
                x: 1.0,
                y: 2.0,
                rot: Some(90.0)
            })
        );
        assert_eq!(
            fp.properties.get("Reference").map(String::as_str),
            Some("R1")
        );
        assert_eq!(fp.pads.len(), 2);
        assert_eq!(
            fp.pads[0],
            FootprintPad {
                number: "1".to_string(),
                uuid: Some("p1".to_string()),
                net_name: Some("VCC".to_string())
            }
        );
        assert_eq!(
            fp.pads[1],
            FootprintPad {
                number: "2".to_string(),
                uuid: None,
                net_name: Some("GND".to_string())
            }
        );
        assert!(!fp.span.is_empty());
    }

    #[test]
    fn test_extract_keyed_footprints_kicad10_net_syntax() {
        let input = r#"(kicad_pcb
            (footprint "R"
                (property "Reference" "R1")
                (path "/abc-123")
                (pad "1" smd (net "VCC") (uuid "p1"))
                (pad "2" smd (net "GND"))
            )
        )"#;

        let arena = Arena::new();
        let board = arena.parse(input).unwrap();
        let fps = extract_keyed_footprints(board).unwrap();
        assert_eq!(fps.len(), 1);
        assert_eq!(fps[0].pads[0].net_name.as_deref(), Some("VCC"));
        assert_eq!(fps[0].pads[1].net_name.as_deref(), Some("GND"));
    }

    #[test]
    fn standalone_footprint_filters_instance_fields() {
        let input = r#"
        (footprint "my-lib:R_0402_1005Metric"
            (layer "F.Cu")
            (uuid "u1")
            (at 10 20)
            (property "Reference" "R1")
            (property "Value" "10k")
            (path "/abc/def")
            (sheetname "Top")
            (sheetfile "top.kicad_sch")
            (attr smd)
            (zone (net 0) (net_name "") (layer "F.Cu")
                (hatch edge 0.5) (connect_pads (clearance 0.2)) (min_thickness 0.25)
                (fill yes (thermal_gap 0.3) (thermal_bridge_width 0.3))
                (polygon (pts (xy 10 20) (xy 12 20) (xy 12 23) (xy 10 23)))
                (filled_polygon (layer "F.Cu")
                    (pts (xy 10 20) (xy 12 20) (xy 12 23) (xy 10 23))))
            (fp_line (start 0 0) (end 1 1) (stroke (width 0.1) (type solid)) (layer "F.SilkS"))
            (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu") (net 1 "VCC") (uuid "p1"))
            (pad "2" smd rect (at 0 0) (size 1 1) (layers "F.Cu") (net 2 "GND"))
        )
        "#;

        let arena = Arena::new();
        let board = arena
            .parse("(kicad_pcb (version 20260206) (generator pcbnew))")
            .unwrap();
        let out = transform_board_instance_footprint_to_standalone(input, board).unwrap();
        let parsed = parse(&out).unwrap();
        let items = parsed.as_list().unwrap();
        assert_eq!(items.first().and_then(Sexpr::as_sym), Some("footprint"));
        assert_eq!(
            items.get(1).and_then(Sexpr::as_str),
            Some("R_0402_1005Metric")
        );

        // Board-instance fields removed.
        assert!(!out.contains("(path "));
        assert!(!out.contains("(sheetname "));
        assert!(!out.contains("(sheetfile "));
        assert!(!out.contains("(property "));
        assert!(!out.contains("(at 10 20"));

        // Pad nets/uuids removed.
        assert!(!out.contains("(net 1 \"VCC\")"));
        assert!(!out.contains("(net 2 \"GND\")"));
        assert!(!out.contains("(uuid \"p1\")"));

        // Has required header fields.
        assert!(out.contains("(version 20260206)"));
        assert!(out.contains("(generator pcbnew)"));
        let zone = crate::find_child_list(items, "zone").unwrap();
        let filled = crate::find_all_child_lists(zone, "filled_polygon");
        assert_eq!(filled.len(), 1);
        let points = crate::find_child_list(filled[0], "pts").unwrap();
        let coordinates: Vec<_> = points
            .iter()
            .skip(1)
            .map(|point| {
                let xy = point.as_list().unwrap();
                (
                    number_as_f64(&xy[1]).unwrap(),
                    number_as_f64(&xy[2]).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            coordinates,
            vec![(0.0, 0.0), (2.0, 0.0), (2.0, 3.0), (0.0, 3.0)]
        );
    }

    #[test]
    fn standalone_footprint_inserts_fp_text_after_headers() {
        let input = r#"
        (footprint "my-lib:R_0402_1005Metric"
            (layer "F.Cu")
            (generator pcbnew)
            (version 20211014)
            (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu") (net 1 "VCC"))
        )
        "#;

        let arena = Arena::new();
        let board = arena
            .parse("(kicad_pcb (version 20211014) (generator pcbnew))")
            .unwrap();
        let out = transform_board_instance_footprint_to_standalone(input, board).unwrap();
        let version_pos = out.find("(version").unwrap();
        let generator_pos = out.find("(generator").unwrap();
        let fp_text_pos = out.find("(fp_text").unwrap();

        assert!(out.contains("(version 20211014)"));
        assert!(version_pos < fp_text_pos);
        assert!(generator_pos < fp_text_pos);
    }

    #[test]
    fn standalone_footprint_canonicalizes_header_order() {
        let input = r#"
        (footprint "my-lib:R_0402_1005Metric"
            (layer "F.Cu")
            (fp_line (start 0 0) (end 1 1) (stroke (width 0.1) (type solid)) (layer "F.SilkS"))
            (version 20211014)
            (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu") (net 1 "VCC"))
            (generator pcbnew)
        )
        "#;

        let arena = Arena::new();
        let board = arena
            .parse(
                r#"(kicad_pcb (generator_version "10.0") (generator "other") (version 20260206))"#,
            )
            .unwrap();
        let out = transform_board_instance_footprint_to_standalone(input, board).unwrap();
        assert!(out.contains("(version 20260206)"));
        assert!(out.contains(r#"(generator "other")"#));
        assert!(out.contains(r#"(generator_version "10.0")"#));
        assert!(!out.contains("20211014"));
        assert!(!out.contains("pcbnew"));
        let root = crate::parse(&out).unwrap();
        let items = root.as_list().unwrap();
        assert_eq!(items.first().and_then(Sexpr::as_sym), Some("footprint"));
        assert_eq!(
            items.get(1).and_then(Sexpr::as_str),
            Some("R_0402_1005Metric")
        );
        assert_eq!(
            items
                .get(2)
                .and_then(|s| s.as_list())
                .and_then(|l| l.first())
                .and_then(Sexpr::as_sym),
            Some("version")
        );
        assert_eq!(
            items
                .get(3)
                .and_then(|s| s.as_list())
                .and_then(|l| l.first())
                .and_then(Sexpr::as_sym),
            Some("generator")
        );
    }

    #[test]
    fn standalone_footprint_deinstances_front_pad_angle() {
        // Board instance: footprint at 90 deg, pad angle serialized as board-absolute.
        let input = r#"
        (footprint "lib:TEST"
            (layer "F.Cu")
            (at 10 20 90)
            (pad "1" smd rect (at 0 0 90) (size 1 1) (layers "F.Cu"))
        )
        "#;

        let arena = Arena::new();
        let board = arena
            .parse("(kicad_pcb (version 20211014) (generator pcbnew))")
            .unwrap();
        let out = transform_board_instance_footprint_to_standalone(input, board).unwrap();
        let parsed = parse(&out).unwrap();

        let mut pad_at: Option<(usize, f64, f64, Option<f64>)> = None;
        parsed.walk(|node, _ctx| {
            if pad_at.is_some() {
                return;
            }
            let Some(items) = node.as_list() else {
                return;
            };
            if items.first().and_then(Sexpr::as_sym) != Some("pad") {
                return;
            }
            if items.get(1).and_then(Sexpr::as_str) != Some("1") {
                return;
            }
            let Some(at) = crate::find_child_list(items, "at") else {
                return;
            };
            let len = at.len();
            let x = at.get(1).and_then(number_as_f64).unwrap_or(f64::NAN);
            let y = at.get(2).and_then(number_as_f64).unwrap_or(f64::NAN);
            let a = at.get(3).and_then(number_as_f64);
            pad_at = Some((len, x, y, a));
        });

        let (len, x, y, a) = pad_at.expect("missing pad at");
        // Expect de-instanced to pad-local 0 deg, so no angle field.
        assert_eq!(len, 3);
        assert!((x - 0.0).abs() < 1e-9);
        assert!((y - 0.0).abs() < 1e-9);
        assert_eq!(a, None);
    }

    #[test]
    fn standalone_footprint_deinstances_back_pad_flip_and_layers() {
        // Board instance: footprint on back side, with flip + rotation baked into pad angle.
        let input = r#"
        (footprint "lib:TEST"
            (layer "B.Cu")
            (at 96.12111 46.5236 180)
            (pad "1" smd roundrect (at -2.38 6.27) (size 0.7 1.1) (layers "B.Cu" "B.Mask" "B.Paste"))
        )
        "#;

        let arena = Arena::new();
        let board = arena
            .parse("(kicad_pcb (version 20211014) (generator pcbnew))")
            .unwrap();
        let out = transform_board_instance_footprint_to_standalone(input, board).unwrap();
        let parsed = parse(&out).unwrap();

        // Root layer should be normalized to F.*.
        let root_items = parsed.as_list().unwrap();
        let root_layer = crate::find_child_list(root_items, "layer").unwrap();
        assert_eq!(root_layer.get(1).and_then(Sexpr::as_str), Some("F.Cu"));

        let mut pad: Option<(f64, f64, Option<f64>, Vec<String>)> = None;
        parsed.walk(|node, _ctx| {
            if pad.is_some() {
                return;
            }
            let Some(items) = node.as_list() else {
                return;
            };
            if items.first().and_then(Sexpr::as_sym) != Some("pad") {
                return;
            }
            if items.get(1).and_then(Sexpr::as_str) != Some("1") {
                return;
            }

            let Some(at) = crate::find_child_list(items, "at") else {
                return;
            };
            let x = at.get(1).and_then(number_as_f64).unwrap_or(f64::NAN);
            let y = at.get(2).and_then(number_as_f64).unwrap_or(f64::NAN);
            let a = at.get(3).and_then(number_as_f64);

            let Some(layers) = crate::find_child_list(items, "layers") else {
                return;
            };
            let layer_names: Vec<String> = layers
                .iter()
                .skip(1)
                .filter_map(|n| n.as_str().map(|s| s.to_string()))
                .collect();

            pad = Some((x, y, a, layer_names));
        });

        let (x, y, a, layer_names) = pad.expect("missing pad");

        // Expected local: y unflipped and local angle restored to 180.
        assert!((x - -2.38).abs() < 1e-9);
        assert!((y - -6.27).abs() < 1e-9);
        assert_eq!(a, Some(180.0));

        assert_eq!(layer_names, vec!["F.Cu", "F.Mask", "F.Paste"]);

        // Ensure we dropped justify mirror when present.
        assert!(!out.contains("justify mirror"));
    }

    #[test]
    fn standalone_footprint_deinstances_zone_points() {
        // A minimal footprint keepout zone point based on the MOLEX-5033981892 board instance.
        // p_file = t + R(180) * M(p_local)
        // where p_local = (-3.22001, 5.72989), t = (96.12111, 46.5236).
        let input = r#"
        (footprint "lib:TEST"
            (layer "B.Cu")
            (at 96.12111 46.5236 180)
            (zone
                (layer "B.Cu")
                (polygon (pts (xy 99.34112 52.25349)))
            )
        )
        "#;

        let arena = Arena::new();
        let board = arena
            .parse("(kicad_pcb (version 20211014) (generator pcbnew))")
            .unwrap();
        let out = transform_board_instance_footprint_to_standalone(input, board).unwrap();
        let parsed = parse(&out).unwrap();

        let mut xy: Option<(f64, f64)> = None;
        parsed.walk(|node, ctx| {
            if xy.is_some() {
                return;
            }
            let Some(items) = node.as_list() else {
                return;
            };
            if items.first().and_then(Sexpr::as_sym) != Some("xy") {
                return;
            }
            if ctx.parent_tag() != Some("pts") {
                return;
            }
            if ctx.grandparent_tag() != Some("polygon") {
                return;
            }

            let x = items.get(1).and_then(number_as_f64).unwrap_or(f64::NAN);
            let y = items.get(2).and_then(number_as_f64).unwrap_or(f64::NAN);
            xy = Some((x, y));
        });

        let (x, y) = xy.expect("missing polygon xy");

        assert!((x - (-3.22001)).abs() < 1e-5);
        assert!((y - 5.72989).abs() < 1e-5);
    }

    #[test]
    fn standalone_footprint_inlines_embedded_files_from_board() {
        // KiCad writes a placed footprint's embedded files as data-less stubs and keeps
        // the blobs in the board-level block. The standalone footprint must carry the data.
        let input = r#"(kicad_pcb (version 20241229) (generator "pcbnew")
            (footprint "Lib:Part" (layer "F.Cu") (at 10 20)
                (embedded_files
                    (file (name part.step) (type model) (checksum "sha-part"))
                    (file (name "orphan name.step") (type model) (checksum "sha-orphan"))
                )
                (model "kicad-embed://part.step" (offset (xyz 0 0 0)))
            )
            (embedded_files
                (file (name part.step) (type model) (data |KLUv/QBYhQAA|) (checksum "sha-part"))
                (file (name other.step) (type model) (data |AAAA|) (checksum "sha-other"))
            )
        )"#;
        let arena = Arena::new();
        let board = arena.parse(input).unwrap();
        let fp = direct_child(board.as_list().unwrap(), "footprint").unwrap();
        let out = transform_board_instance_footprint_to_standalone(
            &input[fp.span().start..fp.span().end],
            board,
        )
        .unwrap();

        let out = parse(&out).unwrap();
        let expected = parse(
            r#"(embedded_files
                (file (name part.step) (type model) (data |KLUv/QBYhQAA|) (checksum "sha-part"))
                (file (name "orphan name.step") (type model) (checksum "sha-orphan"))
            )"#,
        )
        .unwrap();
        assert_eq!(out.find_list("embedded_files"), expected.as_list());
        assert_eq!(
            out.find_list("model")
                .and_then(|model| model.get(1)?.as_str()),
            Some("kicad-embed://part.step")
        );
    }
}
