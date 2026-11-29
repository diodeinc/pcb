//! Render a plan as edits to the board's text.
//!
//! Each operation edits the span of the node it changes, or inserts new text
//! where KiCad would save it. Everything else in the file passes through as
//! the designer and KiCad left it.

use anyhow::{Context, Result};
use pcb_sexpr::edit::{Edit, apply};
use pcb_sexpr::formatter::{FormatMode, prettify, quote_string};
use pcb_sexpr::{Arena, Node, Span};
use std::collections::{BTreeMap, BTreeSet};

use super::board::{Board, Footprint, Order, child, child_text, tag};
use super::footprint::{attr_anchor, attr_text, net_anchor, net_text, new_field, pintype_text};
use super::plan::{Op, Plan};

/// The top-level lists KiCad writes after everything sync adds.
const TAIL: &[&str] = &["generated", "embedded_fonts", "embedded_files"];

fn insert(at: usize, text: String) -> Edit {
    Edit {
        span: Span::new(at, at),
        text,
    }
}

/// Removes `node`. The gap it leaves is closed when the result is formatted.
fn delete(node: &Node<'_>) -> Edit {
    replace(node, " ".to_string())
}

fn replace(node: &Node<'_>, text: String) -> Edit {
    Edit {
        span: node.span(),
        text,
    }
}

/// Edits that add `new` top-level items to the board `root`, each before the
/// first item that KiCad saves after it.
fn inserts(root: &Node<'_>, new: &[&str]) -> Result<Vec<Edit>> {
    let arena = Arena::new();
    let parse = |text| {
        arena
            .parse(text)
            .copied()
            .map_err(|e| anyhow::anyhow!("{e}"))
    };
    let nodes: Vec<Node<'_>> = new.iter().copied().map(parse).collect::<Result<_>>()?;
    let items = root.as_list().unwrap_or_default();
    let order = Order::new(items, &nodes);
    let existing: Vec<_> = items[1..]
        .iter()
        .filter_map(|item| Some((order.slot(item)?, item.span().start)))
        .collect();
    let tail = items[1..]
        .iter()
        .find(|item| tag(item).is_some_and(|tag| TAIL.contains(&tag)))
        .map_or(root.span().end - 1, |item| item.span().start);
    let mut sorted = BTreeMap::new();
    for (node, text) in nodes.iter().zip(new) {
        sorted.insert(
            order.slot(node).context("item has a place on a board")?,
            *text,
        );
    }
    let mut inserts: BTreeMap<usize, String> = BTreeMap::new();
    for (slot, text) in sorted {
        let after = existing.iter().find(|(other, _)| *other > slot);
        inserts
            .entry(after.map_or(tail, |(_, at)| *at))
            .or_default()
            .push_str(text);
    }
    Ok(inserts
        .into_iter()
        .map(|(at, text)| insert(at, text))
        .collect())
}

/// The board text after `plan`, in KiCad's formatting.
pub fn render(src: &str, board: &Board<'_>, plan: &Plan) -> Result<String> {
    let close = board.root.span().end - 1;
    let managed = |path: &str| -> Result<&Footprint<'_>> {
        let index = plan.alignment.managed.get(path);
        Ok(&board.footprints[*index.with_context(|| format!("{path} is not on the board"))?])
    };

    let mut edits = Vec::new();
    let mut footprints: Vec<&str> = Vec::new();
    // The other new top-level items: routing, zones, graphics and groups.
    let mut rest: Vec<String> = Vec::new();
    let mut files = String::new();

    for op in &plan.ops {
        match op {
            Op::RemoveGroup { uuid, .. } => {
                let group = board.groups.iter().find(|group| group.uuid == uuid);
                edits.push(delete(group.context("group is not on the board")?.node));
            }
            Op::RemoveFootprint { index, .. } => {
                edits.push(delete(board.footprints[*index].node));
            }
            Op::AddFootprint { text, .. } => footprints.push(text),
            Op::ReplaceFootprint { index, text, .. } => {
                edits.push(replace(board.footprints[*index].node, text.clone()));
            }
            Op::CopyLayout { copy, .. } => {
                rest.extend(copy.items.iter().cloned());
            }
            Op::EmbedFile { name, text, .. } => {
                let held = child(board.items, "embedded_files")
                    .and_then(|files| files.as_list())
                    .unwrap_or_default()
                    .iter()
                    .find(|file| file.as_list().and_then(|f| child_text(f, "name")) == Some(name));
                match held {
                    Some(file) => edits.push(replace(file, text.clone())),
                    None => files.push_str(text),
                }
            }
            Op::AddGroup {
                name,
                uuid,
                members,
            } => {
                rest.push(format!(
                    "(group {} (uuid \"{uuid}\") {})",
                    quote_string(name),
                    members_text(members.iter().map(String::as_str))
                ));
            }
            Op::SetField {
                path, field, new, ..
            } => {
                let footprint = managed(path)?;
                edits.push(match footprint.property(field) {
                    Some(property) => replace(property.value, quote_string(new)),
                    None => insert(
                        footprint
                            .properties
                            .last()
                            .map_or(footprint.node.span().end - 1, |last| last.node.span().end),
                        new_field(field, new, footprint.pose.back, footprint.uuid),
                    ),
                });
            }
            Op::SetFlags { path, new, .. } => {
                let footprint = managed(path)?;
                edits.push(match (footprint.attr, attr_text(footprint.attr, *new)) {
                    (Some(attr), Some(text)) => replace(attr, text),
                    (Some(attr), None) => delete(attr),
                    (None, Some(text)) => {
                        let after = &footprint.items[attr_anchor(footprint.items)];
                        insert(after.span().end, text)
                    }
                    (None, None) => continue,
                });
            }
            Op::SetPadNet { path, pad, new, .. } => {
                for placed in managed(path)?.pads.iter().filter(|p| p.number == pad) {
                    if placed.net_name() == new.as_deref() {
                        continue;
                    }
                    edits.push(match (placed.net, new) {
                        (Some(net), Some(new)) => replace(net, net_text(new)),
                        (Some(net), None) => delete(net),
                        (None, Some(new)) => insert(
                            placed.items[net_anchor(placed.items)].span().end,
                            net_text(new),
                        ),
                        (None, None) => continue,
                    });
                }
            }
            Op::SetPadPinType { path, pad, new, .. } => {
                for placed in managed(path)?.pads.iter().filter(|p| p.number == pad) {
                    if placed.pintype_name() == new.as_deref() {
                        continue;
                    }
                    edits.push(match (placed.pintype, new) {
                        (Some(pintype), Some(new)) => replace(pintype, pintype_text(new)),
                        (Some(pintype), None) => delete(pintype),
                        (None, Some(new)) => {
                            let after = child(placed.items, "pinfunction")
                                .or(placed.net)
                                .unwrap_or(&placed.items[net_anchor(placed.items)]);
                            insert(after.span().end, pintype_text(new))
                        }
                        (None, None) => continue,
                    });
                }
            }
            Op::SetGroupMembers {
                uuid, add, remove, ..
            } => {
                let group = board.groups.iter().find(|group| group.uuid == uuid);
                let group = group.context("group is not on the board")?;
                let members: BTreeSet<&str> = group
                    .member_uuids()
                    .into_iter()
                    .filter(|member| !remove.iter().any(|removed| removed == member))
                    .chain(add.iter().map(String::as_str))
                    .collect();
                let text = members_text(members.into_iter());
                edits.push(match group.members {
                    Some(node) => replace(node, text),
                    None => insert(group.node.span().end - 1, text),
                });
            }
        }
    }

    edits.extend(inserts(board.root, &footprints)?);
    if !files.is_empty() {
        edits.push(match child(board.items, "embedded_files") {
            Some(held) => insert(held.span().end - 1, files),
            None => insert(close, format!("(embedded_files {files})")),
        });
    }
    // An insertion at the start of a node that is itself replaced goes first.
    edits.sort_by_key(|edit| (edit.span.start, !edit.span.is_empty()));
    let mut text = apply(src, edits);

    // Where the rest goes depends on the footprints: KiCad saves tracks by
    // net in the order the footprints' pads name the nets, and a group by the
    // layers of its members.
    if !rest.is_empty() {
        let arena = Arena::new();
        let root = arena.parse(&text).map_err(|e| anyhow::anyhow!("{e}"))?;
        let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
        text = apply(&text, inserts(root, &rest)?);
    }
    Ok(prettify(&text, FormatMode::Normal))
}

fn members_text<'m>(members: impl Iterator<Item = &'m str>) -> String {
    let members: BTreeSet<&str> = members.collect();
    let quoted: Vec<String> = members.into_iter().map(quote_string).collect();
    format!("(members {})", quoted.join(" "))
}
