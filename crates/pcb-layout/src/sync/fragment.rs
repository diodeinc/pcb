//! Module layouts: the board a module was laid out on by itself, which seeds
//! the placement and routing of a new instance of that module.
//!
//! A fragment is read like any board and never written. [`find`] gives the
//! pose of a component in it and [`copy`] its routing, zones and graphics as
//! new top-level items for the board that instantiates the module. That is
//! little enough for [`from_kicad_9`] to read a fragment from KiCad 9
//! without KiCad.

use anyhow::{Context, Result, bail};
use pcb_sexpr::edit::{Edit, apply};
use pcb_sexpr::formatter::quote_string;
use pcb_sexpr::{Arena, Node, Span};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::board::{
    Board, FORMAT_VERSION, Footprint, KICAD_9, child, child_list, child_numbers, child_text,
    drawing_rank, duplicates, format_version, number, tag,
};
use super::footprint::{Frame, Pose, bounds, child_uuid, item_bbox, mm, nm};
use super::geometry::rotate;
use super::hierplace::{Rect, merge};
use super::nets::{on_net, propagated};

/// Module layouts by directory, as KiCad 10 board text.
pub type Fragments = BTreeMap<PathBuf, String>;

/// The board of the KiCad project in `dir`, or `None` when the module has no
/// layout yet.
pub fn load(dir: &Path) -> Result<Option<String>> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let Some(files) = crate::utils::discover_kicad_files(dir)? else {
        return Ok(None);
    };
    let board = files.kicad_pcb();
    if !board.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&board)
        .with_context(|| format!("Failed to read {}", board.display()))?;
    // A layout from KiCad 9 is read here. One from an older KiCad is saved
    // by KiCad 10 first, as a board is.
    match format_version(&text) {
        Some(KICAD_9) => from_kicad_9(&text).map(Some),
        _ => super::board::current(text, &board).map(Some),
    }
}

/// The child lists of `list` with the tag `name`.
fn children<'a, 'n>(list: &'a [Node<'n>], name: &'a str) -> impl Iterator<Item = &'a Node<'n>> {
    list.iter().filter(move |part| tag(part) == Some(name))
}

/// A layout that KiCad 9 saved, with what a new instance takes from it as
/// KiCad 10 reads it: the nets of its pads, and its tracks, vias, zones and
/// shapes. The rest of the text is still KiCad 9's and is not read.
///
/// Two things mean something else in a board of KiCad 10, and are changed:
/// KiCad 9 numbers the nets of a board where KiCad 10 names them, and its
/// vias are ones that nothing covers, plugs, caps or fills, which a via of
/// KiCad 10 has to say. KiCad also gives the copper of any board it loads
/// the nets of the pads it touches: see [`propagated`]. And it saves one of
/// the shapes and texts that it cannot tell apart: see [`duplicates`].
///
/// All else KiCad 10 reads as KiCad 9 wrote it, and stays as it is, but for
/// what most layouts have, which is put as KiCad 10 writes it so that KiCad
/// saves the board back unchanged: how a zone removes islands and which of
/// its fills are islands, the layers KiCad 9 names with a wildcard, and that
/// the text of a box is not cut out of it.
fn from_kicad_9(text: &str) -> Result<String> {
    let arena = Arena::new();
    let root = arena.parse(text)?;
    let items = root.as_list().unwrap_or_default();
    let names: BTreeMap<i64, &str> = children(items, "net")
        .filter_map(|net| {
            let net = net.as_list()?;
            Some((net.get(1)?.as_int()?, net.get(2)?.as_atom()?))
        })
        .collect();
    let layers = child_list(items, "layers");
    let layers = layers.unwrap_or_default().iter();
    let layers: Vec<&str> = layers
        .filter_map(|layer| layer.as_list()?.get(1)?.as_atom())
        .collect();
    let moved = propagated(items);
    let duplicates = duplicates(items).into_iter();
    let duplicates: BTreeSet<usize> = duplicates.map(|item| item.span().start).collect();

    let mut edits = Vec::new();
    let set = |edits: &mut Vec<Edit>, node: &Node<'_>, text: String| {
        edits.push(Edit {
            span: node.span(),
            text,
        })
    };
    // `(net 3)` and `(net 3 "name")` become `(net "name")`. Net 0, and a
    // number the board does not name, are no net, which `bare` is how to
    // say.
    let named = |edits: &mut Vec<Edit>, list: &[Node<'_>], bare: &str| {
        for net in children(list, "net") {
            let Some(number) = net.as_list().and_then(|net| net.get(1)?.as_int()) else {
                continue;
            };
            let text = match names.get(&number).filter(|name| !name.is_empty()) {
                Some(name) => format!("(net {})", quote_string(name)),
                None => bare.to_string(),
            };
            set(edits, net, text);
        }
    };
    for item in &items[1..] {
        let (Some(list), Some(kind)) = (item.as_list(), tag(item)) else {
            continue;
        };
        if duplicates.contains(&item.span().start) {
            set(&mut edits, item, String::new());
            continue;
        }
        match kind {
            "version" => {
                if let Some(version) = list.get(1) {
                    set(&mut edits, version, FORMAT_VERSION.to_string());
                }
            }
            "net" => set(&mut edits, item, String::new()),
            "footprint" => {
                for pad in children(list, "pad") {
                    named(&mut edits, pad.as_list().unwrap_or_default(), "");
                }
            }
            _ => {
                // A track without a net says so, and the rest say nothing.
                let bare = match kind {
                    "segment" | "arc" | "via" => r#"(net "")"#,
                    _ => "",
                };
                // Copper that KiCad gives another net is on that net.
                let other = moved.get(&item.span().start);
                let other = other.and_then(|net| names.get(net));
                match other.filter(|name| !name.is_empty()) {
                    Some(name) => edits.extend(on_net(list, name)),
                    None => named(&mut edits, list, bare),
                }
            }
        }
        if kind == "via" {
            // These go after what says where the via is and before the rest.
            let later = ["teardrops", "net", "uuid"];
            let later = |part: &Node<'_>| tag(part).is_some_and(|tag| later.contains(&tag));
            if let Some(last) = list.iter().rev().find(|part| !later(part)) {
                let at = last.span().end;
                edits.push(Edit {
                    span: Span::new(at, at),
                    text: " (capping no) (covering (front no) (back no)) \
                           (plugging (front no) (back no)) (filling no)"
                        .to_string(),
                });
            }
        }
        if kind == "gr_text_box" {
            // KiCad 10 says of every box whether its text is cut out of it,
            // before the outline it keeps of a text in a font.
            let last = list
                .iter()
                .rev()
                .find(|part| tag(part) != Some("render_cache"));
            if let Some(last) = last {
                let at = last.span().end;
                edits.push(Edit {
                    span: Span::new(at, at),
                    text: " (knockout no)".to_string(),
                });
            }
        }
        if kind == "zone" {
            for gone in ["net_name", "filled_areas_thickness"] {
                for part in children(list, gone) {
                    set(&mut edits, part, String::new());
                }
            }
            edits.extend(children(list, "fill").flat_map(island_removal));
            // KiCad 10 says yes of a fill that is an island.
            let fills = children(list, "filled_polygon").filter_map(|fill| fill.as_list());
            for island in fills.flat_map(|fill| children(fill, "island")) {
                if island.as_list().is_some_and(|island| island.len() == 1) {
                    set(&mut edits, island, "(island yes)".to_string());
                }
            }
            // KiCad 10 lists the layers that KiCad 9 names with a wildcard:
            // `*.Cu` is every copper layer, and `F&B.Cu` the two outer ones.
            for wild in children(list, "layers") {
                let names = wild.as_list().unwrap_or_default()[1..].iter();
                let names: Vec<&str> = names.filter_map(Node::as_atom).collect();
                let listed = names.iter().flat_map(|name| -> Vec<String> {
                    match (name.strip_prefix('*'), name.strip_prefix("F&B")) {
                        (Some(kind), _) => {
                            let of_kind = layers.iter().filter(|layer| layer.ends_with(kind));
                            of_kind.map(|layer| layer.to_string()).collect()
                        }
                        (_, Some(kind)) => vec![format!("F{kind}"), format!("B{kind}")],
                        _ => vec![name.to_string()],
                    }
                });
                let listed: Vec<String> = listed.map(|name| quote_string(&name)).collect();
                if names.iter().any(|name| name.contains(['*', '&'])) && !listed.is_empty() {
                    set(&mut edits, wild, format!("(layers {})", listed.join(" ")));
                }
            }
        }
    }
    Ok(apply(text, edits))
}

/// The edits that make a zone's `(fill ...)` say how the zone removes
/// islands as KiCad 10 says it of every zone: always, unless told, and how
/// small an island may be only where that is what decides.
fn island_removal(fill: &Node<'_>) -> Vec<Edit> {
    let settings = fill.as_list().unwrap_or_default();
    let mode = child_numbers(settings, "island_removal_mode")
        .first()
        .copied();
    let by_area = mode == Some(2.0);
    let area = children(settings, "island_area_min").filter(|_| !by_area);
    let mut edits: Vec<Edit> = area
        .map(|area| Edit {
            span: area.span(),
            text: String::new(),
        })
        .collect();
    // The mode goes before how small an island may be and how the zone is
    // hatched.
    let later = |part: &Node<'_>| {
        tag(part).is_some_and(|tag| tag == "island_area_min" || tag.starts_with("hatch_"))
    };
    let last = settings.iter().rev().find(|part| !later(part));
    if let Some(last) = last.filter(|_| mode.is_none()) {
        let at = last.span().end;
        edits.push(Edit {
            span: Span::new(at, at),
            text: " (island_removal_mode 0)".to_string(),
        });
    }
    edits
}

/// The index of the fragment's footprint for the component at `relative` path
/// in the module: the one with that `Path`, or else the one a lone name
/// refers to.
pub fn find(fragment: &Board<'_>, relative: &str) -> Option<usize> {
    let named = |name: &str| {
        let is = |fp: &Footprint<'_>| {
            fp.text("Path") == Some(name) || fp.text("Reference") == Some(name)
        };
        fragment.footprints.iter().rposition(is)
    };
    named(relative).or_else(|| named(relative.rsplit('.').next().unwrap_or(relative)))
}

/// The bounding box of the routing, zones and shapes that [`copy`] copies.
pub fn extent(fragment: &Board<'_>) -> Option<Rect> {
    let numbers = |list: &[Node<'_>], name: &str| child_numbers(list, name);
    let boxes = fragment.items[1..].iter().filter_map(|item| {
        let list = item.as_list()?;
        match tag(item)? {
            "via" => {
                let (at, size) = (numbers(list, "at"), numbers(list, "size"));
                let (x, y, half) = (nm(*at.first()?), nm(*at.get(1)?), nm(*size.first()?) / 2);
                Some((x - half, y - half, 2 * half, 2 * half))
            }
            "barcode" => barcode_bounds(list),
            "zone" => {
                let outlines = list.iter().filter(|part| tag(part) == Some("polygon"));
                let pts =
                    outlines.filter_map(|outline| child(outline.as_list()?, "pts")?.as_list());
                let xy = pts.flatten().filter_map(|xy| {
                    let xy: Vec<f64> = xy.as_list()?[1..].iter().filter_map(number).collect();
                    Some((nm(*xy.first()?) as f64, nm(*xy.get(1)?) as f64))
                });
                let points: Vec<(f64, f64)> = xy.collect();
                (!points.is_empty()).then(|| bounds(&points, 0))
            }
            _ => item_bbox(item, Pose::default(), Frame::Board, |_| true),
        }
    });
    boxes.reduce(merge)
}

/// Reserve room for the symbol and its optional label (1 mm below it),
/// including the quiet area KiCad plots around an inverted barcode.
fn barcode_bounds(list: &[Node<'_>]) -> Option<Rect> {
    let at = child_numbers(list, "at");
    let size = child_numbers(list, "size");
    let (x, y, w, h) = (
        nm(*at.first()?),
        nm(*at.get(1)?),
        *size.first()?,
        *size.get(1)?,
    );
    let (mut half_w, mut top, mut bottom) = (w / 2., -h / 2., h / 2.);
    if child_text(list, "hide") != Some("yes")
        && let Some(text) = child_text(list, "text")
        && let Some(&height) = child_numbers(list, "text_height").first()
        && let Some((tw, th)) = pcb_step::stroke_label_size(text, height)
    {
        half_w = half_w.max(tw / 2.);
        bottom += 1.0 + th;
    }
    if child_text(list, "knockout") == Some("yes") {
        let min = w.min(h).ceil() / 10.;
        let margins = child_numbers(list, "margins");
        half_w += min.max(margins.first().copied().unwrap_or(0.));
        let vertical = min.max(margins.get(1).copied().unwrap_or(0.));
        top -= vertical;
        bottom += vertical;
    }
    let angle = at.get(2).copied().unwrap_or(0.);
    let corners = [
        (-half_w, top),
        (half_w, top),
        (-half_w, bottom),
        (half_w, bottom),
    ]
    .map(|(dx, dy)| {
        let (dx, dy) = rotate((nm(dx), nm(dy)), angle);
        ((x + dx) as f64, (y + dy) as f64)
    });
    Some(bounds(&corners, 0))
}

/// Top-level items that are left in the fragment, with a warning.
const NOT_COPIED: &[&str] = &["generated", "target", "point"];

/// Lists that hold a board position in their first two numbers.
const POSITIONS: &[&str] = &["xy", "start", "mid", "end", "center", "at"];

/// A copy of a fragment's routing, zones and graphics.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Copy {
    /// The new top-level items.
    pub items: Vec<String>,
    /// The UUIDs of the new items by the fragment group they were in; `""`
    /// for those in no group.
    pub members: BTreeMap<String, Vec<String>>,
    pub tracks: usize,
    pub vias: usize,
    pub zones: usize,
    pub graphics: usize,
    /// Kinds of item the fragment has that are not copied.
    pub skipped: BTreeSet<String>,
}

/// Copy the fragment's items for the group with `group_uuid`, moved by
/// `(dx, dy)` nanometres. `net` gives the board net for a fragment net, or
/// `None` when the board has no such net.
pub fn copy(
    src: &str,
    fragment: &Board<'_>,
    group_uuid: &str,
    (dx, dy): (i64, i64),
    net: impl Fn(&str) -> Option<String>,
) -> Result<Copy> {
    let grouped: BTreeMap<&str, &str> = fragment
        .groups
        .iter()
        .flat_map(|group| {
            group
                .member_uuids()
                .into_iter()
                .map(|uuid| (uuid, group.name))
        })
        .collect();
    let mut copy = Copy::default();
    for item in &fragment.items[1..] {
        let Some(kind) = tag(item) else { continue };
        let list = item.as_list().unwrap_or_default();
        match kind {
            "segment" | "arc" => copy.tracks += 1,
            "via" => copy.vias += 1,
            "zone" => copy.zones += 1,
            _ if drawing_rank(kind).is_some() => copy.graphics += 1,
            _ => {
                copy.skipped
                    .extend(NOT_COPIED.contains(&kind).then(|| kind.to_string()));
                continue;
            }
        }
        let old_uuid = child_text(list, "uuid").unwrap_or("");
        let board_net = child_text(list, "net")
            .filter(|name| !name.is_empty())
            .and_then(&net);
        let mover = Mover {
            src,
            group_uuid,
            dx,
            dy,
            net: board_net.as_deref(),
        };
        copy.items.push(mover.item(item)?);
        let group = grouped.get(old_uuid).copied().unwrap_or("");
        let uuid = child_uuid(group_uuid, "fragment", old_uuid);
        copy.members
            .entry(group.to_string())
            .or_default()
            .push(uuid);
    }
    Ok(copy)
}

/// Rewrites one fragment item for the board it is copied to.
struct Mover<'s> {
    src: &'s str,
    group_uuid: &'s str,
    dx: i64,
    dy: i64,
    net: Option<&'s str>,
}

impl Mover<'_> {
    fn item(&self, item: &Node<'_>) -> Result<String> {
        let list = item.as_list().unwrap_or_default();
        let is_zone = tag(item) == Some("zone");
        let mut parts = Vec::new();
        // KiCad writes a zone's priority after its hatch.
        let mut priority_at = None;
        for part in list {
            match tag(part) {
                // A net the board does not have is dropped. A track without
                // a net says so, and the rest say nothing.
                Some("net") => {
                    let track = matches!(tag(item), Some("segment" | "arc" | "via"));
                    let net = self.net.or(track.then_some(""));
                    parts.extend(net.map(|net| format!("(net {})", quote_string(net))))
                }
                // A copied zone fills before the board's own.
                Some("priority") if is_zone => {
                    let priority = part.as_list().and_then(|p| p.get(1)?.as_int()).unwrap_or(0);
                    parts.push(format!("(priority {})", priority + 1));
                    priority_at = None;
                }
                Some("hatch") if is_zone => {
                    parts.push(self.emit(part)?);
                    priority_at = Some(parts.len());
                }
                _ => parts.push(self.emit(part)?),
            }
        }
        if let Some(at) = priority_at {
            parts.insert(at, "(priority 1)".to_string());
        }
        Ok(format!("({})", parts.join(" ")))
    }

    fn emit(&self, node: &Node<'_>) -> Result<String> {
        let Some(list) = node.as_list() else {
            return Ok(self.src[node.span().start..node.span().end].to_string());
        };
        let kind = tag(node).unwrap_or("");
        if kind == "uuid" {
            let old = list.get(1).and_then(Node::as_atom).unwrap_or("");
            return Ok(format!(
                "(uuid \"{}\")",
                child_uuid(self.group_uuid, "fragment", old)
            ));
        }
        let mut parts = Vec::with_capacity(list.len());
        let moved = POSITIONS.contains(&kind) && list.len() >= 3;
        for (index, part) in list.iter().enumerate() {
            let delta = match index {
                1 if moved => self.dx,
                2 if moved => self.dy,
                _ => {
                    parts.push(self.emit(part)?);
                    continue;
                }
            };
            let Some(value) = number(part) else {
                bail!("fragment {kind} has no coordinates");
            };
            parts.push(mm(nm(value) + delta));
        }
        Ok(format!("({})", parts.join(" ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::board::extract;
    use pcb_sexpr::Arena;

    fn copied(items: &str, net: Option<&str>) -> Copy {
        let src = format!("(kicad_pcb (version 20260206) (generator \"pcbnew\") {items})");
        let arena = Arena::new();
        let board = extract(arena.parse(&src).unwrap()).unwrap();
        copy(&src, &board, "group", (1_000_000, -2_000_000), |_| {
            net.map(String::from)
        })
        .unwrap()
    }

    #[test]
    fn a_via_from_kicad_9_has_the_net_kicad_gives_it_on_a_pad() {
        let board = |via: &str| {
            format!(
                r#"(kicad_pcb (version {KICAD_9}) (generator "pcbnew")
                (layers (0 "F.Cu" signal) (2 "B.Cu" signal))
                (net 0 "") (net 1 "GND") (net 2 "VIN")
                (footprint "R" (at 10 10)
                    (pad "1" smd rect (at 0 0) (size 4 2) (layers "F.Cu") (net 2 "VIN") (uuid "p")))
                (via (at {via}) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (net 1) (uuid "v")))"#
            )
        };
        let on_pad = from_kicad_9(&board("11 10")).unwrap();
        assert!(on_pad.contains(r#"(net "VIN") (uuid "v")"#), "{on_pad}");
        let off_pad = from_kicad_9(&board("14 10")).unwrap();
        assert!(off_pad.contains(r#"(net "GND") (uuid "v")"#), "{off_pad}");
    }

    /// KiCad 9 says nothing of the net of a shape without one.
    #[test]
    fn a_copper_shape_from_kicad_9_without_a_net_has_the_net_of_the_pad_it_is_on() {
        let board = |end: &str| {
            format!(
                r#"(kicad_pcb (version {KICAD_9}) (generator "pcbnew")
                (layers (0 "F.Cu" signal) (2 "B.Cu" signal))
                (net 0 "") (net 1 "GND")
                (footprint "R" (at 10 10)
                    (pad "1" smd rect (at 0 0) (size 4 2) (layers "F.Cu") (net 1 "GND") (uuid "p")))
                (gr_line (start 20 10) (end {end}) (stroke (width 0.2) (type solid)) (layer "F.Cu") (uuid "l")))"#
            )
        };
        let on_pad = from_kicad_9(&board("10 10")).unwrap();
        assert!(
            on_pad.contains(r#"(layer "F.Cu") (net "GND") (uuid "l")"#),
            "{on_pad}"
        );
        let off_pad = from_kicad_9(&board("15 10")).unwrap();
        assert!(
            off_pad.contains(r#"(layer "F.Cu") (uuid "l")"#),
            "{off_pad}"
        );
    }

    /// Which of these `kicad-cli pcb upgrade` of KiCad 10 saves.
    #[test]
    fn drawings_from_kicad_9_that_kicad_cannot_tell_apart_are_read_once() {
        let line = |start: &str, rest: &str, uuid: &str| {
            format!(
                r#"(gr_line (start {start}) (end 5 1) (stroke (width 0.1) (type solid)) {rest} (uuid "{uuid}"))"#
            )
        };
        let text = |says: &str, uuid: &str| {
            format!(
                r#"(gr_text "{says}" (at 1 1) (layer "Cmts.User") (uuid "{uuid}") (effects (font (size 1 1))))"#
            )
        };
        // Two outlines with the same corners, one bowed out and one in.
        let poly = |mid: &str, uuid: &str| {
            format!(
                r#"(gr_poly (pts (xy 0 0) (xy 4 0) (arc (start 4 0) (mid {mid}) (end 4 4)) (xy 0 4))
                (stroke (width 0.1) (type solid)) (fill yes) (layer "Cmts.User") (uuid "{uuid}"))"#
            )
        };
        let user = r#"(layer "Cmts.User")"#;
        let items = [
            line("1 1", user, "first"),
            line("1 1", user, "same"),
            line("1 1", r#"(layer "Dwgs.User")"#, "other-layer"),
            line("1.000002 1", user, "near"),
            line("1.000003 1", user, "far"),
            line("1 2", r#"(layer "F.Cu") (net 1)"#, "copper"),
            line("1 2", r#"(layer "F.Cu") (net 2)"#, "other-net"),
            text("A", "text"),
            text("A", "same-text"),
            text("B", "other-text"),
            poly("5 2", "bowed-out"),
            poly("5 2", "same-bow"),
            poly("3 2", "bowed-in"),
        ];
        let board = format!(
            r#"(kicad_pcb (version {KICAD_9}) (net 0 "") (net 1 "GND") (net 2 "VIN") {})"#,
            items.join(" ")
        );
        let read = from_kicad_9(&board).unwrap();
        let kept: Vec<&str> = read.split("(uuid \"").skip(1).collect();
        let kept: Vec<&str> = kept
            .iter()
            .filter_map(|rest| rest.split('"').next())
            .collect();
        assert_eq!(
            kept,
            [
                "first",
                "other-layer",
                "far",
                "copper",
                "text",
                "other-text",
                "bowed-out",
                "bowed-in"
            ]
        );
        assert!(read.contains(r#"(net "GND") (uuid "copper")"#), "{read}");
    }

    /// The items are as KiCad 9.0 writes them and the expected ones as
    /// `kicad-cli pcb upgrade` of KiCad 10 saves them, but for the last,
    /// which KiCad 10 writes in its own way when it next saves the board.
    #[test]
    fn a_layout_from_kicad_9_is_read_as_kicad_10_saves_it() {
        let board = |version: i64, items: &str| {
            format!("(kicad_pcb (version {version}) (generator \"pcbnew\") {items})")
        };
        let nets = r#"(net 0 "") (net 1 "GND") (net 2 "VIN")"#;
        let read = |items: &str| {
            let text = from_kicad_9(&board(KICAD_9, &format!("{nets} {items}"))).unwrap();
            let kept: Vec<&str> = text.split_whitespace().collect();
            kept.join(" ")
        };
        let saved = |items: &str| board(FORMAT_VERSION, items);

        assert_eq!(
            read(
                r#"(footprint "R" (pad "1" smd rect (net 2 "VIN") (uuid "p")) (pad "2" smd rect (uuid "q")))"#
            ),
            saved(
                r#"(footprint "R" (pad "1" smd rect (net "VIN") (uuid "p")) (pad "2" smd rect (uuid "q")))"#
            )
        );
        assert_eq!(
            read(
                r#"(segment (start 1 2) (end 3 2) (width 0.2) (layer "F.Cu") (net 1) (uuid "s"))"#
            ),
            saved(
                r#"(segment (start 1 2) (end 3 2) (width 0.2) (layer "F.Cu") (net "GND") (uuid "s"))"#
            )
        );
        assert_eq!(
            read(
                r#"(via (at 1 2) (size 0.5) (drill 0.3) (layers "F.Cu" "B.Cu") (free yes) (net 2) (uuid "v"))"#
            ),
            saved(
                r#"(via (at 1 2) (size 0.5) (drill 0.3) (layers "F.Cu" "B.Cu") (free yes) (capping no) (covering (front no) (back no)) (plugging (front no) (back no)) (filling no) (net "VIN") (uuid "v"))"#
            )
        );
        assert_eq!(
            read(
                r#"(zone (net 1) (net_name "GND") (layer "F.Cu") (uuid "z") (hatch edge 0.5) (min_thickness 0.125) (filled_areas_thickness no) (fill yes (thermal_gap 0.5) (thermal_bridge_width 0.5)) (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1))))"#
            ),
            saved(
                r#"(zone (net "GND") (layer "F.Cu") (uuid "z") (hatch edge 0.5) (min_thickness 0.125) (fill yes (thermal_gap 0.5) (thermal_bridge_width 0.5) (island_removal_mode 0)) (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1))))"#
            )
        );
        // How small an island may be is said only where that decides, and
        // a fill that is an island says yes.
        assert_eq!(
            read(
                r#"(zone (net 1) (layer "F.Cu") (uuid "a") (fill yes (island_removal_mode 1) (island_area_min 10) (hatch_gap 1))) (zone (net 1) (layer "F.Cu") (uuid "b") (fill yes (island_removal_mode 2) (island_area_min 10)) (filled_polygon (layer "F.Cu") (island) (pts (xy 0 0))))"#
            ),
            saved(
                r#"(zone (net "GND") (layer "F.Cu") (uuid "a") (fill yes (island_removal_mode 1) (hatch_gap 1))) (zone (net "GND") (layer "F.Cu") (uuid "b") (fill yes (island_removal_mode 2) (island_area_min 10)) (filled_polygon (layer "F.Cu") (island yes) (pts (xy 0 0))))"#
            )
        );
        // A zone that keeps copper out has no net.
        assert_eq!(
            read(
                r#"(zone (net 0) (net_name "") (layers "F.Cu" "B.Cu") (uuid "k") (fill (thermal_gap 0.5)))"#
            ),
            saved(
                r#"(zone (layers "F.Cu" "B.Cu") (uuid "k") (fill (thermal_gap 0.5) (island_removal_mode 0)))"#
            )
        );

        // A track of no net, or of one the board does not name, says so.
        for net in [0, 7] {
            assert_eq!(
                read(&format!(
                    r#"(arc (start 1 2) (mid 2 3) (end 3 2) (width 0.2) (layer "F.Cu") (net {net}) (uuid "a"))"#
                )),
                saved(
                    r#"(arc (start 1 2) (mid 2 3) (end 3 2) (width 0.2) (layer "F.Cu") (net "") (uuid "a"))"#
                )
            );
        }
        let layers = r#"(layers (0 "F.Cu" signal) (4 "In1.Cu" signal) (2 "B.Cu" signal) (5 "F.SilkS" user))"#;
        assert_eq!(
            read(&format!(
                r#"{layers} (zone (net 1) (net_name "GND") (layers "*.Cu") (uuid "z") (fill yes)) (zone (net 1) (net_name "GND") (layers "F&B.Cu") (uuid "y") (fill yes))"#
            )),
            saved(&format!(
                r#"{layers} (zone (net "GND") (layers "F.Cu" "In1.Cu" "B.Cu") (uuid "z") (fill yes (island_removal_mode 0))) (zone (net "GND") (layers "F.Cu" "B.Cu") (uuid "y") (fill yes (island_removal_mode 0)))"#
            ))
        );

        assert_eq!(
            read(
                r#"(gr_text_box "A" (start 0 0) (end 4 2) (layer "F.Fab") (uuid "b") (effects (font (size 1 1))) (border yes) (stroke (width 0.1) (type solid)) (render_cache "A" 0))"#
            ),
            saved(
                r#"(gr_text_box "A" (start 0 0) (end 4 2) (layer "F.Fab") (uuid "b") (effects (font (size 1 1))) (border yes) (stroke (width 0.1) (type solid)) (knockout no) (render_cache "A" 0))"#
            )
        );

        // KiCad 10 reads the rest as KiCad 9 wrote it, and it stays so.
        for items in [
            r#"(gr_text "A" (at 0 0) (layer "F.SilkS") (uuid "t") (render_cache "A" 0))"#,
            r#"(dimension (type aligned) (layer "Dwgs.User") (uuid "d"))"#,
        ] {
            assert_eq!(read(items), saved(items));
        }
        assert_eq!(
            read(
                r#"(via (at 1 2) (size 0.5) (layers "F.Cu" "B.Cu") (tenting front) (net 1) (uuid "v"))"#
            ),
            saved(
                r#"(via (at 1 2) (size 0.5) (layers "F.Cu" "B.Cu") (tenting front) (capping no) (covering (front no) (back no)) (plugging (front no) (back no)) (filling no) (net "GND") (uuid "v"))"#
            )
        );
    }

    #[test]
    fn a_copied_track_moves_and_takes_the_board_net() {
        let copy = copied(
            r#"(segment (start 1 2) (end 3.5 2) (width 0.2) (layer "F.Cu") (net "LOCAL") (uuid "a"))"#,
            Some("BOARD"),
        );
        let uuid = child_uuid("group", "fragment", "a");
        assert_eq!(
            copy.items[0],
            format!(
                r#"(segment (start 2 0) (end 4.5 0) (width 0.2) (layer "F.Cu") (net "BOARD") (uuid "{uuid}"))"#
            )
        );
        assert_eq!((copy.tracks, copy.members[""].clone()), (1, vec![uuid]));

        // On a net the board does not have, it is a track without a net.
        let via = r#"(via (at 1 2) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (net "LOCAL") (uuid "v"))"#;
        assert!(copied(via, None).items[0].contains(r#"(layers "F.Cu" "B.Cu") (net "") (uuid "#));
    }

    #[test]
    fn a_copied_zone_loses_an_unknown_net_and_gains_priority() {
        let copy = copied(
            r#"(zone (net "LOCAL") (layer "F.Cu") (uuid "z") (hatch edge 0.5) (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1))))"#,
            None,
        );
        assert!(copy.items[0].starts_with(r#"(zone (layer "F.Cu") (uuid "#));
        assert!(copy.items[0].contains(
            "(hatch edge 0.5) (priority 1) (polygon (pts (xy 1 -2) (xy 2 -2) (xy 2 -1)))"
        ));
    }

    #[test]
    fn copied_items_keep_their_fragment_group() {
        let copy = copied(
            r#"(barcode (at 7 8 90) (size 2 3) (layer "F.SilkS") (text "SERIAL") (uuid "a"))
               (group "Sub" (uuid "g") (members "a"))"#,
            None,
        );
        assert_eq!(
            copy.members["Sub"],
            vec![child_uuid("group", "fragment", "a")]
        );
        assert_eq!(copy.graphics, 1);
        assert!(
            copy.items[0].contains(r#"(at 8 6 90) (size 2 3) (layer "F.SilkS") (text "SERIAL")"#)
        );
    }
}
