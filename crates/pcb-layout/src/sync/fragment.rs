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
    Board, FORMAT_VERSION, Footprint, KICAD_9, child, child_numbers, child_text, format_version,
    number, tag,
};
use super::footprint::{Frame, Pose, bounds, child_uuid, item_bbox, mm, nm};
use super::hierplace::{Rect, merge};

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
    if let Some(text) = from_kicad_9(&text)? {
        return Ok(Some(text));
    }
    super::board::current(text, &board).map(Some)
}

/// The children of an item from KiCad 9 that [`from_kicad_9`] knows how
/// KiCad 10 writes. An item with any other child is left to KiCad.
const FROM_KICAD_9: &[(&str, &[&str])] = &[
    (
        "segment",
        &["start", "end", "width", "layer", "layers", "net", "uuid"],
    ),
    (
        "via",
        &[
            "at",
            "size",
            "drill",
            "layers",
            "free",
            "teardrops",
            "net",
            "uuid",
        ],
    ),
    (
        "zone",
        &[
            "net",
            "net_name",
            "layer",
            "layers",
            "uuid",
            "hatch",
            "priority",
            "connect_pads",
            "min_thickness",
            "filled_areas_thickness",
            "keepout",
            "placement",
            "fill",
            "polygon",
            "filled_polygon",
        ],
    ),
];

/// The shapes and texts that KiCad 10 writes as KiCad 9 does.
const SAME_IN_KICAD_9: &[&str] = &[
    "gr_line",
    "gr_rect",
    "gr_circle",
    "gr_arc",
    "gr_poly",
    "gr_curve",
    "gr_text",
];

/// The child lists of `list` with the tag `name`.
fn children<'a, 'n>(list: &'a [Node<'n>], name: &'a str) -> impl Iterator<Item = &'a Node<'n>> {
    list.iter().filter(move |part| tag(part) == Some(name))
}

/// A layout that KiCad 9 saved, with what a new instance takes from it as
/// KiCad 10 writes it: the nets of its pads, and its tracks, vias, zones and
/// shapes. The rest of the text is still KiCad 9's and is not read.
///
/// KiCad 9 numbers the nets of a board and KiCad 10 names them where they
/// are used. KiCad 10 also says of every via that nothing covers, plugs,
/// caps or fills it, and of every zone how it removes islands. `None` for a
/// board that is not from KiCad 9, and for one with an item that KiCad 10
/// may write in yet another way, which is left to KiCad.
///
/// One thing KiCad does when it loads any board is not done here: a via on
/// a pad of another net takes that pad's net. Such a via keeps the net its
/// layout gives it until KiCad next saves the board it was copied to.
fn from_kicad_9(text: &str) -> Result<Option<String>> {
    if format_version(text) != Some(KICAD_9) {
        return Ok(None);
    }
    let arena = Arena::new();
    let root = arena.parse(text).map_err(|e| anyhow::anyhow!("{e}"))?;
    let items = root.as_list().unwrap_or_default();
    let names: BTreeMap<i64, &str> = children(items, "net")
        .filter_map(|net| {
            let net = net.as_list()?;
            Some((net.get(1)?.as_int()?, net.get(2)?.as_atom()?))
        })
        .collect();

    let mut edits = Vec::new();
    let set = |edits: &mut Vec<Edit>, node: &Node<'_>, text: String| {
        edits.push(Edit {
            span: node.span(),
            text,
        })
    };
    // `(net 3)` and `(net 3 "name")` become `(net "name")`, and net 0, which
    // is no net, nothing. `None` for a number the board does not name.
    let named = |edits: &mut Vec<Edit>, list: &[Node<'_>]| -> Option<()> {
        for net in children(list, "net") {
            let number = net.as_list()?.get(1)?.as_int()?;
            let name = names.get(&number).filter(|_| number != 0);
            let text = match name {
                Some(name) => format!("(net {})", quote_string(name)),
                None if number == 0 => String::new(),
                None => return None,
            };
            set(edits, net, text);
        }
        Some(())
    };
    let mut convert = |item: &Node<'_>| -> Option<()> {
        let list = item.as_list()?;
        let kind = tag(item)?;
        if let Some(version) = list.get(1).filter(|_| kind == "version") {
            set(&mut edits, version, FORMAT_VERSION.to_string());
        }
        if kind == "net" {
            set(&mut edits, item, String::new());
        }
        if kind == "footprint" {
            for pad in children(list, "pad") {
                named(&mut edits, pad.as_list()?)?;
            }
        }
        if !COPIED.contains(&kind) {
            return Some(());
        }
        if SAME_IN_KICAD_9.contains(&kind) {
            // KiCad 10 draws the outline of a text in a font again.
            return child(list, "render_cache").is_none().then_some(());
        }
        let (_, known) = FROM_KICAD_9.iter().find(|(name, _)| *name == kind)?;
        if !list[1..]
            .iter()
            .all(|part| tag(part).is_some_and(|tag| known.contains(&tag)))
        {
            return None;
        }
        named(&mut edits, list)?;
        if kind == "via" {
            // These go after what says where the via is and before the rest.
            let later = ["teardrops", "net", "uuid"];
            let later = |part: &Node<'_>| tag(part).is_some_and(|tag| later.contains(&tag));
            let last = list.iter().rev().find(|part| !later(part))?;
            let at = last.span().end;
            edits.push(Edit {
                span: Span::new(at, at),
                text: " (capping no) (covering (front no) (back no)) \
                       (plugging (front no) (back no)) (filling no)"
                    .to_string(),
            });
        }
        if kind == "zone" {
            // KiCad 10 lists the layers that KiCad 9 names with a wildcard.
            let layers = child(list, "layers").and_then(|layers| layers.as_list());
            let mut layers = layers.unwrap_or_default().iter().filter_map(Node::as_atom);
            if layers.any(|layer| layer.contains(['*', '&'])) {
                return None;
            }
            for gone in ["net_name", "filled_areas_thickness"] {
                for part in children(list, gone) {
                    set(&mut edits, part, String::new());
                }
            }
            edits.extend(island_removal(child(list, "fill")?));
        }
        Some(())
    };
    let known = items[1..].iter().all(|item| convert(item).is_some());
    Ok(known.then(|| apply(text, edits)))
}

/// The edit that makes a zone's `(fill ...)` say how the zone removes
/// islands, which KiCad 10 says of every zone: always, unless told.
fn island_removal(fill: &Node<'_>) -> Option<Edit> {
    let settings = fill.as_list()?;
    if child(settings, "island_removal_mode").is_some() {
        return None;
    }
    // It goes before how small an island may be and how the zone is hatched.
    let later = |part: &Node<'_>| {
        tag(part).is_some_and(|tag| tag == "island_area_min" || tag.starts_with("hatch_"))
    };
    let at = settings.iter().rev().find(|part| !later(part))?.span().end;
    Some(Edit {
        span: Span::new(at, at),
        text: " (island_removal_mode 0)".to_string(),
    })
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
        match tag(item).filter(|kind| COPIED.contains(kind))? {
            "via" => {
                let (at, size) = (numbers(list, "at"), numbers(list, "size"));
                let (x, y, half) = (nm(*at.first()?), nm(*at.get(1)?), nm(*size.first()?) / 2);
                Some((x - half, y - half, 2 * half, 2 * half))
            }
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

/// Top-level items a new instance of a module takes from its fragment.
const COPIED: &[&str] = &[
    "segment",
    "arc",
    "via",
    "zone",
    "gr_line",
    "gr_rect",
    "gr_circle",
    "gr_arc",
    "gr_poly",
    "gr_curve",
    "gr_text",
    "gr_text_box",
    "dimension",
    "image",
    "table",
];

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
            _ if COPIED.contains(&kind) => copy.graphics += 1,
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
                // A net the board does not have is dropped.
                Some("net") => {
                    parts.extend(self.net.map(|net| format!("(net {})", quote_string(net))))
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

    /// The items are as KiCad 9.0 writes them and the expected ones as
    /// `kicad-cli pcb upgrade` of KiCad 10 saves them.
    #[test]
    fn a_layout_from_kicad_9_is_read_as_kicad_10_saves_it() {
        let board = |version: i64, items: &str| {
            format!("(kicad_pcb (version {version}) (generator \"pcbnew\") {items})")
        };
        let nets = r#"(net 0 "") (net 1 "GND") (net 2 "VIN")"#;
        let from_9 =
            |items: &str| from_kicad_9(&board(KICAD_9, &format!("{nets} {items}"))).unwrap();
        let read = |items: &str| {
            let text = from_9(items).expect("read without KiCad");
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
        // A zone that keeps copper out has no net.
        assert_eq!(
            read(
                r#"(zone (net 0) (net_name "") (layers "F.Cu" "B.Cu") (uuid "k") (fill (thermal_gap 0.5)))"#
            ),
            saved(
                r#"(zone (layers "F.Cu" "B.Cu") (uuid "k") (fill (thermal_gap 0.5) (island_removal_mode 0)))"#
            )
        );

        // What KiCad 10 may write in another way is left to KiCad.
        for items in [
            r#"(via (at 1 2) (size 0.5) (layers "F.Cu" "B.Cu") (tenting front) (net 1) (uuid "v"))"#,
            r#"(segment (start 1 2) (end 3 2) (width 0.2) (layer "F.Cu") (net 7) (uuid "s"))"#,
            r#"(arc (start 1 2) (mid 2 3) (end 3 2) (width 0.2) (layer "F.Cu") (net 1) (uuid "a"))"#,
            r#"(zone (net 1) (net_name "GND") (layers "*.Cu") (uuid "z") (fill yes))"#,
            r#"(gr_text "A" (at 0 0) (layer "F.SilkS") (uuid "t") (render_cache "A" 0))"#,
            r#"(dimension (type aligned) (layer "Dwgs.User") (uuid "d"))"#,
        ] {
            assert_eq!(from_9(items), None, "{items}");
        }
        let from_10 = board(FORMAT_VERSION, r#"(segment (net "GND"))"#);
        assert_eq!(from_kicad_9(&from_10).unwrap(), None);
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
            r#"(gr_line (start 0 0) (end 1 1) (layer "F.SilkS") (uuid "a"))
               (group "Sub" (uuid "g") (members "a"))"#,
            None,
        );
        assert_eq!(
            copy.members["Sub"],
            vec![child_uuid("group", "fragment", "a")]
        );
        assert_eq!(copy.graphics, 1);
    }
}
