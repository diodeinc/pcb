//! The plan: every change that makes a board match a view, as data.
//!
//! [`plan`] is pure. It reads the view, the board, the library footprints and
//! the module layouts, and returns the operations without touching a file, so
//! a sync that cannot finish fails here, before anything is written. Each
//! operation carries the text it adds. A board is in sync exactly when its
//! plan is empty.

use anyhow::{Context, Result, bail};
use pcb_sexpr::Arena;
use pcb_sexpr::formatter::{FormatMode, prettify};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::Path;

use super::board::{Alignment, Board, Footprint, Group, align, child_list, child_text, extract};
use super::footprint::{
    Donor, EmbeddedFile, Frame, LibFootprint, Library, Pose, Sources, Spot, attr_flags, bbox,
    board_names, embedded_file, embedded_names, footprint_uuid, group_uuid, instantiate, mismarked,
    outline_bbox, same_file, uuids,
};
use super::fragment::{self, Copy, Fragments};
use super::hierplace::{self, Rect, merge};
use super::view::{Flags, View};

#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    RemoveGroup {
        name: String,
        uuid: String,
    },
    /// `index` is the footprint's position in [`Board::footprints`].
    RemoveFootprint {
        index: usize,
        path: String,
        why: Removal,
    },
    AddFootprint {
        path: String,
        pose: Pose,
        placed: Placed,
        text: String,
    },
    /// The library's footprint in place of the board's, which keeps its pose,
    /// its UUIDs and its fields as the designer arranged them.
    ReplaceFootprint {
        index: usize,
        path: String,
        old: String,
        new: String,
        text: String,
    },
    /// The routing, zones and graphics of a module's own layout, moved by
    /// `(dx, dy)` with the module's footprints.
    CopyLayout {
        group: String,
        dx: i64,
        dy: i64,
        copy: Copy,
    },
    /// A file the board holds for its footprints, such as a 3D model.
    EmbedFile {
        name: String,
        text: String,
        /// The board has a file of this name with another payload.
        replaces: bool,
    },
    AddGroup {
        name: String,
        uuid: String,
        members: Vec<String>,
    },
    /// Set the reference, the value or another field; `old` is `None` for a new field.
    SetField {
        path: String,
        field: String,
        old: Option<String>,
        new: String,
    },
    /// Give fields, by name, the UUIDs that say whether they are the
    /// netlist's: on a board from before sync marked them, or where someone
    /// added or renamed one.
    MarkFields {
        path: String,
        fields: Vec<(String, String)>,
    },
    /// Remove a field the netlist set and no longer does, and that the
    /// library does not have.
    RemoveField {
        path: String,
        field: String,
        old: String,
    },
    SetFlags {
        path: String,
        old: Flags,
        new: Flags,
    },
    SetPadNet {
        path: String,
        pad: String,
        old: Option<String>,
        new: Option<String>,
    },
    SetPadPinType {
        path: String,
        pad: String,
        old: Option<String>,
        new: Option<String>,
    },
    /// Member UUIDs to add to and remove from the group with `uuid`.
    SetGroupMembers {
        name: String,
        uuid: String,
        add: Vec<String>,
        remove: Vec<String>,
    },
}

/// How a new footprint got its pose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placed {
    /// Packed next to what is on the board.
    Packed,
    /// As in the layout of the module with this path.
    Layout(String),
    /// Packed beside that module's layout, which does not have it.
    BesideLayout(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removal {
    /// The component is no longer in the netlist.
    NotInNetlist,
    /// The footprint names a component but is not the footprint sync made for it.
    NotManaged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub kind: &'static str,
    pub message: String,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub ops: Vec<Op>,
    pub diagnostics: Vec<Diagnostic>,
    pub alignment: Alignment,
}

/// What `plan` does beyond matching the view.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlanOptions {
    /// Replace every footprint that differs from its library definition.
    pub sync_footprints: bool,
}

/// What [`plan`] reads besides the board and the view.
#[derive(Debug, Default)]
pub struct Needs<'v> {
    /// Library footprints to place: `.kicad_mod` files by FPID.
    pub footprints: BTreeMap<&'v str, &'v Path>,
    /// Library footprints whose embedded files or fields are compared with
    /// the board's: `.kicad_mod` files by FPID.
    pub sources: BTreeMap<&'v str, &'v Path>,
    /// Directories of module layouts.
    pub fragments: BTreeSet<&'v Path>,
}

pub fn needs<'v>(view: &'v View, board: &Board<'_>, options: PlanOptions) -> Needs<'v> {
    let alignment = align(view, board);
    let mut needs = Needs::default();
    for (path, wanted) in &view.footprints {
        let kept = alignment
            .managed
            .get(path)
            .map(|index| &board.footprints[*index])
            .filter(|placed| placed.fpid == wanted.fpid && !options.sync_footprints);
        match kept {
            // A footprint that stays as it is needs its library only to
            // tell whether a file it embeds has changed there, and what a
            // field is that the netlist dropped.
            Some(placed)
                if embedded_names(placed.items).is_empty()
                    && !mismarked(placed, wanted).iter().any(|wrong| wrong.dropped) => {}
            Some(_) => _ = needs.sources.insert(&wanted.fpid, &wanted.source),
            None => _ = needs.footprints.insert(&wanted.fpid, &wanted.source),
        }
    }
    let on_board: BTreeSet<&str> = board.groups.iter().map(|group| group.name).collect();
    for (name, group) in &view.groups {
        if !on_board.contains(name.as_str()) {
            needs.fragments.extend(group.layout.as_deref());
        }
    }
    needs
}

/// Where the added footprints go, and what comes with them.
#[derive(Default)]
struct Placement<'v> {
    poses: BTreeMap<&'v str, (Pose, bool, Placed)>,
    copies: Vec<Op>,
    /// UUIDs of copied items by the board group they join.
    members: BTreeMap<String, Vec<String>>,
    /// The UUIDs of the new groups whose layouts were copied.
    groups: BTreeMap<&'v str, String>,
    diagnostics: Vec<Diagnostic>,
}

/// The UUIDs on the board, so that nothing a sync adds has one of them. A
/// new item's UUID is a hash of its name, and the board can still hold what
/// was made under that name before: a footprint renamed since, or the
/// routing of a module that left the netlist and is back.
struct Taken<'a> {
    board: &'a str,
    /// The board's UUIDs, read when the first item is added.
    on_board: Option<HashSet<&'a str>>,
    added: HashSet<String>,
}

impl<'a> Taken<'a> {
    fn of(board: &'a str) -> Self {
        Taken {
            board,
            on_board: None,
            added: HashSet::new(),
        }
    }

    /// `make(0)`, or the first `make(nth)` none of whose UUIDs, which `ids`
    /// lists, is taken.
    fn fresh<T>(
        &mut self,
        mut make: impl FnMut(usize) -> Result<T>,
        ids: impl Fn(&T) -> Vec<String>,
    ) -> Result<T> {
        let on_board = self
            .on_board
            .get_or_insert_with(|| uuids(self.board).collect());
        for nth in 0.. {
            let made = make(nth)?;
            let ids = ids(&made);
            let taken = |id: &String| on_board.contains(id.as_str()) || self.added.contains(id);
            if !ids.iter().any(taken) {
                self.added.extend(ids);
                return Ok(made);
            }
        }
        unreachable!("some UUID is free")
    }
}

/// A new instance of a module that starts from the module's own layout.
struct Seed<'v, 'f> {
    group: &'v str,
    src: &'f str,
    fragment: Board<'f>,
    /// The module's new footprints that the layout has, with its footprint.
    matched: Vec<(&'v str, usize)>,
    /// The bounding box of what the module gets, in the layout's coordinates:
    /// its new footprints and the routing, zones and graphics copied with them.
    block: Option<Rect>,
}

/// Place the added footprints clear of `occupied`, the bounding box of
/// what stays on the board.
fn place<'v>(
    view: &'v View,
    occupied: Option<Rect>,
    library: &Library,
    fragments: &Fragments,
    added: &[&'v str],
    added_groups: &BTreeSet<&'v str>,
    taken: &mut Taken<'_>,
) -> Result<Placement<'v>> {
    let mut placement = Placement::default();
    if added.is_empty() {
        return Ok(placement);
    }
    let lib = |path: &str| -> Result<&LibFootprint> {
        let fpid = &view.footprints[path].fpid;
        library
            .get(fpid)
            .with_context(|| format!("{path}: footprint {fpid} is not loaded"))
    };
    let within = |group: &str, path: &str| {
        path.strip_prefix(group)
            .is_some_and(|rest| rest.starts_with('.'))
    };

    // A new module with a layout of its own starts from that layout, unless a
    // module around it does. A module some of whose footprints are already on
    // the board, its own or those of a module inside it, is never moved as a
    // block, so it does not qualify.
    let mut seeded: Vec<(&str, &String)> = Vec::new();
    for group in added_groups {
        let Some(text) = view.groups[*group]
            .layout
            .as_ref()
            .and_then(|dir| fragments.get(dir))
        else {
            continue;
        };
        let mut inside = view.footprints.keys().filter(|path| within(group, path));
        let all_new = inside.all(|path| added.contains(&path.as_str()));
        if all_new && !seeded.iter().any(|(outer, _)| within(outer, group)) {
            seeded.push((group, text));
        }
    }
    let covered = |path: &str| seeded.iter().any(|(group, _)| within(group, path));

    let arenas: Vec<Arena> = seeded.iter().map(|_| Arena::new()).collect();
    let mut seeds: Vec<Seed<'v, '_>> = Vec::new();
    for ((group, text), arena) in seeded.iter().zip(&arenas) {
        let root = arena
            .parse(text)
            .map_err(|e| anyhow::anyhow!("layout of {group}: {e}"))?;
        let fragment = extract(root).with_context(|| format!("layout of {group}"))?;
        let mut seed = Seed {
            group,
            src: text,
            fragment,
            matched: Vec::new(),
            block: None,
        };
        seed.block = fragment::extent(&seed.fragment);
        let mut orphans = Vec::new();
        for path in added.iter().filter(|path| within(group, path)) {
            let Some(index) = fragment::find(&seed.fragment, &path[group.len() + 1..]) else {
                orphans.push((*path, lib(path)?.room()));
                continue;
            };
            let found = &seed.fragment.footprints[index];
            seed.matched.push((path, index));
            seed.block = lib(path)?
                .bbox_at(found.pose)
                .into_iter()
                .chain(seed.block)
                .reduce(merge);
            let placed = Placed::Layout(group.to_string());
            placement
                .poses
                .insert(path, (found.pose, found.locked, placed));
        }
        // Footprints the layout does not have are packed beside it.
        let sizes: Vec<(&str, (i64, i64))> = orphans
            .iter()
            .map(|(path, rect)| (*path, (rect.2, rect.3)))
            .collect();
        let corners = hierplace::pack(&sizes, 0, seed.block, false);
        for (path, (left, top, w, h)) in orphans {
            let (x, y) = corners
                .get(path)
                .map_or((0, 0), |(x, y)| (x - left, y - top));
            let pose = Pose {
                x,
                y,
                ..Pose::default()
            };
            seed.block = Some((x + left, y + top, w, h))
                .into_iter()
                .chain(seed.block)
                .reduce(merge);
            let placed = Placed::BesideLayout(group.to_string());
            placement.poses.insert(path, (pose, false, placed));
        }
        seeds.push(seed);
    }

    // Everything else is packed around what stays on the board, each seeded
    // module as one block.
    let mut boxes: BTreeMap<&str, Rect> = BTreeMap::new();
    for path in added.iter().filter(|path| !covered(path)) {
        boxes.insert(path, lib(path)?.room());
    }
    let mut leaves: BTreeMap<String, (i64, i64)> = boxes
        .iter()
        .map(|(path, rect)| (path.to_string(), (rect.2, rect.3)))
        .collect();
    for seed in &seeds {
        leaves.extend(
            seed.block
                .map(|block| (seed.group.to_string(), (block.2, block.3))),
        );
    }
    let groups = added_groups.iter().filter(|group| !covered(group));
    let groups: BTreeSet<String> = groups.map(|group| group.to_string()).collect();
    let corners = hierplace::place(&leaves, &groups, occupied);
    for (path, (left, top, _, _)) in boxes {
        let (x, y) = corners
            .get(path)
            .map_or((0, 0), |(x, y)| (x - left, y - top));
        let pose = Pose {
            x,
            y,
            ..Pose::default()
        };
        placement.poses.insert(path, (pose, false, Placed::Packed));
    }

    let nets: BTreeSet<&str> = view
        .footprints
        .values()
        .flat_map(|footprint| footprint.pads.values().map(|pad| pad.net.as_str()))
        .collect();
    for seed in seeds {
        let group = seed.group;
        let (dx, dy) = match (corners.get(group), seed.block) {
            (Some((x, y)), Some(block)) => (x - block.0, y - block.1),
            _ => (0, 0),
        };
        for (path, (pose, _, _)) in &mut placement.poses {
            if within(group, path) {
                (pose.x, pose.y) = (pose.x + dx, pose.y + dy);
            }
        }
        // The layout's nets are the module's own; a pad tells which board
        // net each one is in this instance.
        let mut remap: BTreeMap<&str, &str> = BTreeMap::new();
        for (path, index) in &seed.matched {
            for pad in &seed.fragment.footprints[*index].pads {
                let (Some(local), Some(wanted)) =
                    (pad.net_name(), view.footprints[*path].pads.get(pad.number))
                else {
                    continue;
                };
                let previous = remap.insert(local, &wanted.net);
                if let Some(previous) = previous.filter(|previous| *previous != wanted.net) {
                    remap.insert(local, previous);
                    placement.diagnostics.push(Diagnostic {
                        kind: "layout.sync.fragment",
                        message: format!(
                            "Net {local} in the layout of {group} is both {previous} and {} on \
                             the board; its routing is copied as {previous}",
                            wanted.net
                        ),
                    });
                }
            }
        }
        let net = |local: &str| {
            let board = remap.get(local).copied().or(nets.get(local).copied());
            board.map(String::from)
        };
        // The copied items' UUIDs are hashes of the group's.
        let copy_of = |nth| {
            let uuid = group_uuid(group, nth);
            let copy = fragment::copy(seed.src, &seed.fragment, &uuid, (dx, dy), net)
                .with_context(|| format!("layout of {group}"))?;
            Ok((uuid, copy))
        };
        let (uuid, copy) = taken.fresh(copy_of, |(uuid, copy): &(String, Copy)| {
            let copied = copy.items.iter().flat_map(|item| uuids(item));
            copied.chain([uuid.as_str()]).map(String::from).collect()
        })?;
        placement.groups.insert(group, uuid);
        for kind in &copy.skipped {
            placement.diagnostics.push(Diagnostic {
                kind: "layout.sync.fragment",
                message: format!("The layout of {group} has a {kind}, which is not copied"),
            });
        }
        // A copied item joins the group it was in, when the board has it.
        for (relative, uuids) in &copy.members {
            let nested = format!("{group}.{relative}");
            let target = if view.groups.contains_key(&nested) {
                &nested
            } else {
                group
            };
            placement
                .members
                .entry(target.to_string())
                .or_default()
                .extend(uuids.iter().cloned());
        }
        if !copy.items.is_empty() {
            placement.copies.push(Op::CopyLayout {
                group: group.to_string(),
                dx,
                dy,
                copy,
            });
        }
    }
    Ok(placement)
}

/// Whether two footprints are the same but for how their text is laid out.
fn same_text(a: &str, b: &str) -> bool {
    prettify(a, FormatMode::Normal) == prettify(b, FormatMode::Normal)
}

/// Give each file of the `library` footprints the name the board holds it by.
///
/// A board holds one file per name for all its footprints, so of different
/// files with one name only one has that name on the board: the one the board
/// has, while a footprint uses it, or else the first. The others are named by
/// their content, which gives a file the same name on every sync: see
/// [`board_names`]. Only models are renamed, as the netlist can link to other
/// files. `kept` are the names used by the board's footprints that stay as
/// they are.
fn name_files(
    library: &mut Library,
    board_files: &BTreeMap<String, EmbeddedFile>,
    kept: BTreeSet<&str>,
) -> Result<()> {
    let mut held: BTreeMap<String, String> = BTreeMap::new();
    let files = library.values().flat_map(|footprint| &footprint.files);
    let used = files.filter_map(|(name, file)| {
        let on_board = board_files.get(name)?;
        same_file(&on_board.payload, &file.payload).then_some(name.as_str())
    });
    for name in used.chain(kept) {
        if let Some(file) = board_files.get(name) {
            held.insert(name.to_string(), file.payload.clone());
        }
    }
    for (fpid, footprint) in library {
        let mut renamed = BTreeMap::new();
        for (name, file) in &footprint.files {
            let mut free = |name: &str| {
                let held = held
                    .entry(name.to_string())
                    .or_insert_with(|| file.payload.clone());
                same_file(held, &file.payload)
            };
            if free(name) {
                continue;
            }
            if !file.model {
                bail!(
                    "Cannot embed file `{name}` of footprint {fpid}: another footprint on the \
                     board has a different file under that name"
                );
            }
            let other = board_names(name, &file.payload).find(|name| free(name));
            let other = other.context("some name is free")?;
            renamed.insert(name.clone(), other);
        }
        if !renamed.is_empty() {
            *footprint = footprint
                .with_models_renamed(&renamed)
                .with_context(|| format!("footprint {fpid}"))?;
        }
    }
    Ok(())
}

pub fn plan(
    view: &View,
    src: &str,
    board: &Board<'_>,
    mut library: Library,
    sources: &Sources,
    fragments: &Fragments,
    options: PlanOptions,
) -> Result<Plan> {
    let alignment = align(view, board);
    let mut ops = Vec::new();
    let mut diagnostics = Vec::new();
    // The layers the board has, which a new footprint's zones keep to.
    let board_layers = child_list(board.items, "layers");
    let board_layers: BTreeSet<&str> = board_layers
        .unwrap_or_default()
        .iter()
        .filter_map(|layer| layer.as_list()?.get(1)?.as_atom())
        .collect();
    let reference =
        |footprint: &Footprint<'_>| footprint.text("Reference").unwrap_or("?").to_string();

    for (index, path) in &alignment.duplicates {
        if view.footprints.contains_key(path) {
            diagnostics.push(Diagnostic {
                kind: "layout.sync.duplicate_footprint",
                message: format!(
                    "Footprint {} is a second footprint for {path}; sync leaves it alone",
                    reference(&board.footprints[*index])
                ),
            });
        }
    }

    // A group lists only what the board has: KiCad saves a board without
    // the shapes it has twice, and still lists them in their groups.
    let on_board = board
        .items
        .iter()
        .filter_map(|item| child_text(item.as_list()?, "uuid"));
    let on_board: BTreeSet<&str> = on_board.collect();
    let size = |group: &Group| {
        let members = group.member_uuids();
        members
            .iter()
            .filter(|uuid| on_board.contains(*uuid))
            .count()
    };
    // A module has one group. Of several with its name, the one that holds
    // the most stays (of equals, the last) and takes what the others hold.
    let mut board_groups: BTreeMap<&str, usize> = BTreeMap::new();
    for (index, group) in board.groups.iter().enumerate() {
        if group.is_module_group() && view.groups.contains_key(group.name) {
            let kept = board_groups.entry(group.name).or_insert(index);
            if size(group) >= size(&board.groups[*kept]) {
                *kept = index;
            }
        }
    }
    // Every other group named as a module goes. Its contents stay on the board.
    let mut removed: BTreeSet<&str> = BTreeSet::new();
    let mut stale: Vec<&Group> = board
        .groups
        .iter()
        .enumerate()
        .filter_map(|(index, group)| {
            let goes = group.is_module_group() && board_groups.get(group.name) != Some(&index);
            goes.then_some(group)
        })
        .collect();
    stale.sort_by_key(|group| (group.name, group.uuid));
    for group in stale {
        removed.insert(group.uuid);
        ops.push(Op::RemoveGroup {
            name: group.name.to_string(),
            uuid: group.uuid.to_string(),
        });
    }

    // Footprints that go, and footprints the library replaces.
    let mut removals: Vec<(usize, &str, Removal)> = alignment
        .unexpected
        .iter()
        .map(|(index, path)| (*index, path.as_str(), Removal::NotManaged))
        .collect();
    // Every footprint of a component that left the netlist goes with it.
    let left = alignment.duplicates.iter();
    let left = left.filter(|(_, path)| !view.footprints.contains_key(path));
    removals.extend(left.map(|(index, path)| (*index, path.as_str(), Removal::NotInNetlist)));

    // The files of the library footprints, by names that leave the files of
    // the footprints that stay as they are.
    let board_files = child_list(board.items, "embedded_files");
    let board_files: BTreeMap<String, EmbeddedFile> = board_files
        .unwrap_or_default()
        .iter()
        .filter_map(|file| embedded_file(src, file))
        .collect();
    let managed: BTreeMap<usize, &str> = alignment
        .managed
        .iter()
        .map(|(path, index)| (*index, path.as_str()))
        .collect();
    let stays = |index: usize| match managed.get(&index) {
        Some(path) => view.footprints.get(*path).is_some_and(|wanted| {
            wanted.fpid == board.footprints[index].fpid && !options.sync_footprints
        }),
        None => !removals.iter().any(|(removed, ..)| *removed == index),
    };
    let kept = (0..board.footprints.len()).filter(|index| stays(*index));
    let kept = kept.flat_map(|index| embedded_names(board.footprints[index].items));
    name_files(&mut library, &board_files, kept.collect())?;

    // Paths of replaced footprints, with their index on the board.
    let mut replaced: BTreeMap<&str, usize> = BTreeMap::new();
    let mut replacements = Vec::new();
    for (path, index) in &alignment.managed {
        let Some(wanted) = view.footprints.get(path) else {
            removals.push((*index, path, Removal::NotInNetlist));
            continue;
        };
        let placed = &board.footprints[*index];
        let changed = placed.fpid != wanted.fpid;
        if !changed && !options.sync_footprints {
            continue;
        }
        let library = library
            .get(&wanted.fpid)
            .with_context(|| format!("{path}: footprint {} is not loaded", wanted.fpid))?;
        let donor = Donor {
            src,
            footprint: placed,
        };
        let spot = Spot {
            uuid: placed.uuid,
            pose: placed.pose,
            locked: placed.locked,
            board_layers: Some(&board_layers),
        };
        let text = instantiate(library, path, wanted, spot, Some(&donor))
            .with_context(|| format!("footprint {} for {path}", wanted.fpid))?;
        if !changed
            && same_text(
                &text,
                &src[placed.node.span().start..placed.node.span().end],
            )
        {
            continue;
        }
        replaced.insert(path, *index);
        replacements.push(Op::ReplaceFootprint {
            index: *index,
            path: path.clone(),
            old: placed.fpid.to_string(),
            new: wanted.fpid.clone(),
            text,
        });
    }
    removals.sort_by_key(|(index, path, _)| (*path, *index));
    let mut gone: BTreeSet<usize> = replaced.values().copied().collect();
    for (index, path, why) in removals {
        removed.insert(board.footprints[index].uuid);
        gone.insert(index);
        ops.push(Op::RemoveFootprint {
            index,
            path: path.to_string(),
            why,
        });
    }
    ops.extend(replacements);

    // Footprints that come.
    let added: Vec<&str> = view
        .footprints
        .keys()
        .filter(|path| !alignment.managed.contains_key(*path))
        .map(String::as_str)
        .collect();
    let added_groups: BTreeSet<&str> = view
        .groups
        .keys()
        .filter(|name| !board_groups.contains_key(name.as_str()))
        .map(String::as_str)
        .collect();
    let occupied = board
        .footprints
        .iter()
        .filter(|footprint| !removed.contains(footprint.uuid))
        .filter_map(|footprint| {
            bbox(footprint.items, footprint.pose, Frame::Board).filter(|rect| rect.2 > 0)
        })
        .chain(outline_bbox(board.items))
        .reduce(merge);
    let mut taken = Taken::of(src);
    let mut placement = place(
        view,
        occupied,
        &library,
        fragments,
        &added,
        &added_groups,
        &mut taken,
    )?;
    let mut added_ids: BTreeMap<&str, String> = BTreeMap::new();
    for path in &added {
        let wanted = &view.footprints[*path];
        let (pose, locked, placed) = placement
            .poses
            .remove(path)
            .context("footprint is placed")?;
        let footprint = |nth| {
            let uuid = footprint_uuid(path, &wanted.fpid, nth);
            let spot = Spot {
                uuid: &uuid,
                pose,
                locked,
                board_layers: Some(&board_layers),
            };
            let text = instantiate(&library[&wanted.fpid], path, wanted, spot, None)
                .with_context(|| format!("footprint {} for {path}", wanted.fpid))?;
            Ok((uuid, text))
        };
        let (uuid, text) = taken.fresh(footprint, |(_, text): &(String, String)| {
            uuids(text).map(String::from).collect()
        })?;
        added_ids.insert(path, uuid);
        ops.push(Op::AddFootprint {
            path: path.to_string(),
            pose,
            placed,
            text,
        });
    }
    ops.append(&mut placement.copies);
    diagnostics.append(&mut placement.diagnostics);

    for (index, placed) in board.footprints.iter().enumerate() {
        if gone.contains(&index) {
            continue;
        }
        // The library's file against the board's copy of it.
        let library = managed
            .get(&index)
            .and_then(|path| sources.get(&view.footprints[*path].fpid))
            .map(|source| &source.files);
        let names = embedded_names(placed.items);
        let stale = library.into_iter().flatten().find(|(name, library)| {
            let held = |on_board: &str| Some(&board_files.get(on_board)?.payload);
            let renamed = |on_board: &&&str| {
                held(on_board).is_some_and(|held| {
                    board_names(name, held)
                        .take_while(|name| name.len() <= on_board.len())
                        .any(|name| name == **on_board)
                })
            };
            let on_board = names
                .get(name.as_str())
                .or_else(|| names.iter().find(renamed));
            on_board
                .and_then(|on_board| held(on_board))
                .is_some_and(|held| !same_file(library, held))
        });
        if let Some((name, _)) = stale {
            diagnostics.push(Diagnostic {
                kind: "layout.sync.stale_footprint",
                message: format!(
                    "{} keeps its board copy; the library model `{name}` changed (use \
                     --sync-footprints to replace)",
                    reference(placed)
                ),
            });
        }
    }
    let brought: BTreeMap<&String, &EmbeddedFile> = library
        .values()
        .flat_map(|footprint| &footprint.files)
        .collect();
    for (name, file) in brought {
        let held = board_files.get(name);
        if held.is_none_or(|held| !same_file(&held.payload, &file.payload)) {
            ops.push(Op::EmbedFile {
                name: name.clone(),
                text: file.text.clone(),
                replaces: held.is_some(),
            });
        }
    }

    // What the netlist says about the footprints that stay.
    for (path, wanted) in &view.footprints {
        let Some(index) = alignment
            .managed
            .get(path)
            .filter(|_| !replaced.contains_key(path.as_str()))
        else {
            continue;
        };
        let placed = &board.footprints[*index];
        let texts = [("Reference", &wanted.reference), ("Value", &wanted.value)]
            .into_iter()
            .chain(
                wanted
                    .fields
                    .iter()
                    .map(|(name, value)| (name.as_str(), value)),
            );
        for (field, new) in texts {
            let old = placed.text(field);
            if old != Some(new.as_str()) {
                ops.push(Op::SetField {
                    path: path.clone(),
                    field: field.to_string(),
                    old: old.map(String::from),
                    new: new.clone(),
                });
            }
        }
        let mut marks = Vec::new();
        for wrong in mismarked(placed, wanted) {
            let field = wrong.field.name.to_string();
            if wrong.dropped {
                let old = wrong.field.value.as_atom().unwrap_or_default().to_string();
                let library = sources.get(&wanted.fpid);
                let path = path.clone();
                match library.and_then(|library| library.fields.get(&field)) {
                    None => {
                        ops.push(Op::RemoveField { path, field, old });
                        continue;
                    }
                    Some(new) if *new != old => ops.push(Op::SetField {
                        path,
                        field: field.clone(),
                        old: Some(old),
                        new: new.clone(),
                    }),
                    Some(_) => {}
                }
            }
            marks.push((field, wrong.uuid));
        }
        if !marks.is_empty() {
            ops.push(Op::MarkFields {
                path: path.clone(),
                fields: marks,
            });
        }
        let old = attr_flags(placed.attr);
        if old != wanted.flags {
            ops.push(Op::SetFlags {
                path: path.clone(),
                old,
                new: wanted.flags,
            });
        }
        let mut seen = BTreeSet::new();
        for pad in &placed.pads {
            if pad.number.is_empty() || !seen.insert(pad.number) {
                continue;
            }
            let same_number = || {
                placed
                    .pads
                    .iter()
                    .filter(|other| other.number == pad.number)
            };
            let wanted = wanted.pads.get(pad.number);
            let net = wanted.map(|pad| pad.net.as_str());
            if let Some(other) = same_number().find(|other| other.net_name() != net) {
                ops.push(Op::SetPadNet {
                    path: path.clone(),
                    pad: pad.number.to_string(),
                    old: other.net_name().map(String::from),
                    new: net.map(String::from),
                });
            }
            let pintype = wanted.filter(|pad| pad.no_connect).map(|_| "no_connect");
            if let Some(other) = same_number().find(|other| other.pintype_name() != pintype) {
                ops.push(Op::SetPadPinType {
                    path: path.clone(),
                    pad: pad.number.to_string(),
                    old: other.pintype_name().map(String::from),
                    new: pintype.map(String::from),
                });
            }
        }
    }

    // Group membership: each footprint and each group in the deepest group around it.
    let footprint_id = |path: &str| match alignment.managed.get(path) {
        Some(index) => board.footprints[*index].uuid.to_string(),
        None => added_ids[path].clone(),
    };
    let mut new_groups = std::mem::take(&mut placement.groups);
    for name in &added_groups {
        if !new_groups.contains_key(name) {
            let uuid = taken.fresh(|nth| Ok(group_uuid(name, nth)), |uuid| vec![uuid.clone()])?;
            new_groups.insert(name, uuid);
        }
    }
    let group_id = |name: &str| match board_groups.get(name) {
        Some(index) => board.groups[*index].uuid.to_string(),
        None => new_groups[name].clone(),
    };

    // A group holds what the view puts in it. A member the designer has
    // grouped again inside the group is in it already, and stays where the
    // designer put it. KiCad gives an item one group, so what a group holds
    // leaves every other group.
    let module_groups: BTreeSet<usize> = board_groups.values().copied().collect();
    let mut listed: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, group) in board.groups.iter().enumerate() {
        for uuid in group.member_uuids() {
            listed.entry(uuid).or_default().push(index);
        }
    }
    // Whether the group at `target`, or another group of its name, lists `uuid`.
    let lists = |target: usize, uuid: &str| {
        let name = board.groups[target].name;
        let mut groups = listed.get(uuid).into_iter().flatten();
        groups.any(|group| board.groups[*group].name == name)
    };
    // The groups the designer made that list `uuid` and stay on the board.
    let designers = |group: &usize| {
        !module_groups.contains(group) && !removed.contains(board.groups[*group].uuid)
    };
    let designer_groups_of = |uuid: &str| {
        let groups = listed.get(uuid).into_iter().flatten().copied();
        groups.filter(designers)
    };
    // The module groups that hold `uuid` through groups the designer made.
    let holds_through = |uuid: &str| {
        let mut seen: BTreeSet<usize> = designer_groups_of(uuid).collect();
        let mut queue: Vec<usize> = seen.iter().copied().collect();
        let mut modules = BTreeSet::new();
        while let Some(group) = queue.pop() {
            let group = board.groups[group].uuid;
            let outer = listed.get(group).into_iter().flatten();
            let outer = outer.map(|outer| board.groups[*outer].name);
            modules.extend(outer.filter(|name| board_groups.contains_key(name)));
            queue.extend(designer_groups_of(group).filter(|outer| seen.insert(*outer)));
        }
        modules
    };
    let lens_owned: BTreeSet<&str> = alignment
        .managed
        .values()
        .map(|index| board.footprints[*index].uuid)
        .chain(module_groups.iter().map(|index| board.groups[*index].uuid))
        .collect();
    let remains = |uuid: &str| on_board.contains(uuid) && !removed.contains(uuid);
    // What the groups that go for a group of their name hold of the designer's.
    let mut merged: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for group in &board.groups {
        if removed.contains(group.uuid) && board_groups.contains_key(group.name) {
            let mut theirs = group.member_uuids();
            theirs.retain(|uuid| remains(uuid) && !lens_owned.contains(uuid));
            let theirs = theirs.into_iter().map(String::from);
            merged.entry(group.name).or_default().extend(theirs);
        }
    }
    let mut wanted: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    // The group that holds a member itself, by the member's UUID. `None` is
    // the board, which holds what the view puts in no group.
    let mut holder: BTreeMap<String, Option<&str>> = BTreeMap::new();
    for name in view.groups.keys() {
        let members: BTreeSet<String> = view
            .footprints
            .keys()
            .filter(|path| view.group_of(path) == Some(name))
            .map(|path| footprint_id(path))
            .chain(
                view.groups
                    .keys()
                    .filter(|child| view.group_of(child) == Some(name))
                    .map(|child| group_id(child)),
            )
            .chain(placement.members.remove(name).unwrap_or_default())
            .chain(merged.remove(name.as_str()).unwrap_or_default())
            .collect();
        let on_board = board_groups.get(name.as_str());
        for uuid in &members {
            let stays = on_board.is_some_and(|index| {
                !lists(*index, uuid) && holds_through(uuid).contains(name.as_str())
            });
            if !stays {
                holder.insert(uuid.clone(), Some(name));
            }
        }
        wanted.insert(name, members);
    }
    // What the board holds stays in a group the designer made on the board,
    // and leaves one that is inside a module's group.
    for (path, index) in &alignment.managed {
        let uuid = board.footprints[*index].uuid;
        if view.group_of(path).is_none() && !holds_through(uuid).is_empty() {
            holder.insert(uuid.to_string(), None);
        }
    }
    for (name, index) in &board_groups {
        let uuid = board.groups[*index].uuid;
        if view.group_of(name).is_none() && !holds_through(uuid).is_empty() {
            holder.insert(uuid.to_string(), None);
        }
    }
    // What every group that stays holds after the sync: of what it lists,
    // what stays on the board and is not another's, and what it takes.
    // Routing and graphics in a module's group are the designer's and stay.
    let held = |name: &str| -> Vec<String> {
        let held = |uuid: &&String| holder.get(*uuid) == Some(&Some(name));
        wanted[name].iter().filter(held).cloned().collect()
    };
    let mut holds: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    for (index, group) in board.groups.iter().enumerate() {
        if removed.contains(group.uuid) {
            continue;
        }
        let name = module_groups.contains(&index).then_some(group.name);
        let mut members = group.member_uuids();
        members.retain(|uuid| remains(uuid));
        members.retain(|uuid| match (holder.get(*uuid), name) {
            (Some(holder), _) => name.is_some() && *holder == name,
            (None, Some(name)) => !lens_owned.contains(uuid) || wanted[name].contains(*uuid),
            (None, None) => true,
        });
        let members = members.into_iter().map(String::from);
        let taken = name.into_iter().flat_map(held);
        holds.insert(index, members.chain(taken).collect());
    }
    // KiCad keeps no group without members: one left with nothing goes, and
    // so can the group that held only it.
    let emptied = |holds: &BTreeMap<usize, BTreeSet<String>>| {
        let mut empty = holds.iter().filter(|(_, members)| members.is_empty());
        empty.next().map(|(index, _)| *index)
    };
    while let Some(index) = emptied(&holds) {
        let group = &board.groups[index];
        holds.remove(&index);
        holds.values_mut().for_each(|members| {
            members.remove(group.uuid);
        });
        ops.push(Op::RemoveGroup {
            name: group.name.to_string(),
            uuid: group.uuid.to_string(),
        });
    }
    let set_members = |index: usize| {
        let group = &board.groups[index];
        let members = holds.get(&index)?;
        let existing: BTreeSet<&str> = group.member_uuids().into_iter().collect();
        let add = members
            .iter()
            .filter(|uuid| !existing.contains(uuid.as_str()));
        let add: Vec<String> = add.cloned().collect();
        let remove = existing.iter().filter(|uuid| !members.contains(**uuid));
        let remove: Vec<String> = remove.map(|uuid| uuid.to_string()).collect();
        (!add.is_empty() || !remove.is_empty()).then(|| Op::SetGroupMembers {
            name: group.name.to_string(),
            uuid: group.uuid.to_string(),
            add,
            remove,
        })
    };
    for name in wanted.keys() {
        match board_groups.get(name) {
            Some(index) => ops.extend(set_members(*index)),
            None => ops.push(Op::AddGroup {
                name: name.to_string(),
                uuid: group_id(name),
                members: held(name),
            }),
        }
    }
    let designers = holds.keys().filter(|index| !module_groups.contains(index));
    ops.extend(designers.filter_map(|index| set_members(*index)));

    Ok(Plan {
        ops,
        diagnostics,
        alignment,
    })
}

fn show(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or("-")
}

fn flags(flags: Flags) -> String {
    let names = [
        ("dnp", flags.dnp),
        ("exclude_from_bom", flags.exclude_from_bom),
        ("exclude_from_pos", flags.exclude_from_pos),
    ];
    let set: Vec<_> = names
        .iter()
        .filter(|(_, on)| *on)
        .map(|(name, _)| *name)
        .collect();
    if set.is_empty() {
        "-".to_string()
    } else {
        set.join(",")
    }
}

/// One line per operation, as the sync log shows it.
impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Op::RemoveGroup { name, .. } => write!(f, "GR_REMOVE path={name}"),
            Op::RemoveFootprint { path, why, .. } => {
                let why = match why {
                    Removal::NotInNetlist => "not_in_netlist",
                    Removal::NotManaged => "not_managed",
                };
                write!(f, "FP_REMOVE path={path} why={why}")
            }
            Op::AddFootprint {
                path, pose, placed, ..
            } => {
                let side = if pose.back { "back" } else { "front" };
                let placed = match placed {
                    Placed::Packed => "packed".to_string(),
                    Placed::Layout(group) => format!("layout:{group}"),
                    Placed::BesideLayout(group) => format!("beside-layout:{group}"),
                };
                write!(
                    f,
                    "FP_ADD path={path} x={} y={} rotation={} side={side} placed={placed}",
                    pose.x, pose.y, pose.rotation
                )
            }
            Op::ReplaceFootprint { path, old, new, .. } => {
                write!(f, "FP_REPLACE path={path} old={old} new={new}")
            }
            Op::CopyLayout {
                group,
                dx,
                dy,
                copy,
                ..
            } => write!(
                f,
                "LAYOUT_COPY path={group} dx={dx} dy={dy} tracks={} vias={} zones={} graphics={}",
                copy.tracks, copy.vias, copy.zones, copy.graphics
            ),
            Op::EmbedFile { name, replaces, .. } => {
                write!(f, "FILE_EMBED name={name:?} replaces={replaces}")
            }
            Op::AddGroup { name, members, .. } => {
                write!(f, "GR_ADD path={name} members={}", members.len())
            }
            Op::SetField {
                path,
                field,
                old,
                new,
            } => write!(
                f,
                "FP_SET path={path} field={field:?} old={:?} new={new:?}",
                show(old)
            ),
            Op::MarkFields { path, fields } => {
                let names: Vec<&str> = fields.iter().map(|(name, _)| name.as_str()).collect();
                write!(f, "FP_MARK path={path} fields={}", names.join(","))
            }
            Op::RemoveField { path, field, old } => {
                write!(f, "FP_UNSET path={path} field={field:?} old={old:?}")
            }
            Op::SetFlags { path, old, new } => {
                write!(
                    f,
                    "FP_FLAGS path={path} old={} new={}",
                    flags(*old),
                    flags(*new)
                )
            }
            Op::SetPadNet {
                path,
                pad,
                old,
                new,
            } => write!(
                f,
                "PAD_NET path={path} pad={pad} old={:?} new={:?}",
                show(old),
                show(new)
            ),
            Op::SetPadPinType {
                path,
                pad,
                old,
                new,
            } => write!(
                f,
                "PAD_PINTYPE path={path} pad={pad} old={} new={}",
                show(old),
                show(new)
            ),
            Op::SetGroupMembers {
                name, add, remove, ..
            } => write!(
                f,
                "GR_MEMBERS path={name} add={} remove={}",
                add.len(),
                remove.len()
            ),
        }
    }
}
