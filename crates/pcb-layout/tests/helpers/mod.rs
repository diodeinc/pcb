use anyhow::{Context, Result};
use assert_fs::TempDir;
use assert_fs::prelude::*;
use pcb_layout::{LayoutOptions, LayoutResult, process_layout};
use pcb_sch::Schematic;
use pcb_sexpr::Sexpr;
use pcb_zen_core::{DefaultFileProvider, Diagnostics};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Gets the path to test resources
pub fn get_resource_path(resource_name: &str) -> PathBuf {
    PathBuf::from(format!("tests/resources/{resource_name}"))
}

macro_rules! assert_test_snapshot {
    ($name:expr, $content:expr) => {{
        let module = module_path!()
            .rsplit("::")
            .next()
            .expect("snapshot assertion must have a module");
        let name = format!("{module}__{}", $name);
        insta::with_settings!({ prepend_module_to_snapshot => false }, {
            insta::assert_snapshot!(name, $content);
        });
    }};
}
pub(crate) use assert_test_snapshot;

/// A copy of the fixture `name` to sync in.
pub fn fixture(name: &str) -> Result<TempDir> {
    let temp = TempDir::new()?;
    temp.copy_from(get_resource_path(name), &["**/*", "!.pcb/cache/**/*"])?;
    Ok(temp)
}

/// The schematic of `<board>.zen` in `dir`.
pub fn schematic(dir: &Path, board: &str) -> Result<Schematic> {
    let workspace_info = pcb_zen::get_workspace_info(&DefaultFileProvider::new(), dir)?;
    let resolution = pcb_zen::resolve_workspace_dependencies(workspace_info, dir, false)?;
    let (output, diagnostics) = pcb_zen::run(
        &dir.join(format!("{board}.zen")),
        resolution,
        Default::default(),
    )
    .unpack();
    for diagnostic in diagnostics {
        eprintln!("{diagnostic:?}");
    }
    output.context("Zen evaluation should produce a schematic")
}

/// Sync the layout of `<board>.zen` in `dir`.
pub fn layout(dir: &Path, board: &str) -> Result<LayoutResult> {
    layout_with(dir, board, LayoutOptions::default())
}

pub fn layout_with(dir: &Path, board: &str, options: LayoutOptions) -> Result<LayoutResult> {
    let schematic = schematic(dir, board)?;
    process_layout(&schematic, options, &mut Diagnostics::default())?
        .context("the board declares a layout")
}

/// What a board file says about one footprint.
#[derive(Debug, Clone, PartialEq)]
pub struct Placed {
    pub fpid: String,
    pub path: String,
    pub uuid: String,
    /// `(x, y)` on the board, in millimetres.
    pub at: (f64, f64),
    /// The footprint's `(at x y rotation)`, side and lock.
    pub placement: String,
    /// The name of the group the footprint is in.
    pub group: Option<String>,
    pub pads: Vec<Pad>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pad {
    pub number: String,
    /// `(x, y)` in the footprint, in millimetres.
    pub at: (f64, f64),
    pub uuid: String,
    pub net: Option<String>,
}

fn tag(node: &Sexpr) -> Option<&str> {
    node.as_list()?.first()?.as_sym()
}

/// The arguments of the child list `(name ...)`, as written.
fn args(items: &[Sexpr], name: &str) -> Option<String> {
    let list = pcb_sexpr::find_child_list(items, name)?;
    let args: Vec<String> = list[1..].iter().map(|arg| arg.to_string()).collect();
    Some(args.join(" "))
}

fn atom(items: &[Sexpr], name: &str) -> Option<String> {
    pcb_sexpr::find_child_list(items, name)?
        .get(1)?
        .as_atom()
        .map(String::from)
}

/// The `(x, y)` of the child list `(at x y ...)`.
fn at(items: &[Sexpr]) -> (f64, f64) {
    let at = pcb_sexpr::find_child_list(items, "at").unwrap_or_default();
    let number = |index: usize| {
        let value = at.get(index);
        value
            .and_then(|v| v.as_float().or(v.as_int().map(|n| n as f64)))
            .unwrap_or(0.0)
    };
    (number(1), number(2))
}

fn property(items: &[Sexpr], name: &str) -> Option<String> {
    pcb_sexpr::find_all_child_lists(items, "property")
        .into_iter()
        .find(|property| property.get(1).and_then(Sexpr::as_atom) == Some(name))
        .and_then(|property| property.get(2)?.as_atom().map(String::from))
}

/// The board's footprints by reference.
pub fn footprints(board: &str) -> BTreeMap<String, Placed> {
    let root = pcb_sexpr::parse(board).expect("a board that parses");
    let top = root.as_list().expect("a board");
    let mut groups = BTreeMap::new();
    for group in pcb_sexpr::find_all_child_lists(top, "group") {
        let name = group.get(1).and_then(Sexpr::as_atom).unwrap_or_default();
        let members = pcb_sexpr::find_child_list(group, "members").unwrap_or_default();
        for member in members.iter().skip(1).filter_map(Sexpr::as_atom) {
            groups.insert(member.to_string(), name.to_string());
        }
    }
    let mut footprints = BTreeMap::new();
    for items in pcb_sexpr::find_all_child_lists(top, "footprint") {
        let uuid = atom(items, "uuid").unwrap_or_default();
        let pads = pcb_sexpr::find_all_child_lists(items, "pad")
            .into_iter()
            .map(|pad| Pad {
                number: pad[1].as_atom().unwrap_or_default().to_string(),
                at: at(pad),
                uuid: atom(pad, "uuid").unwrap_or_default(),
                net: atom(pad, "net"),
            });
        let placed = Placed {
            fpid: items[1].as_atom().unwrap_or_default().to_string(),
            path: property(items, "Path").unwrap_or_default(),
            at: at(items),
            placement: format!(
                "at=({}) layer={} locked={}",
                args(items, "at").unwrap_or_default(),
                atom(items, "layer").unwrap_or_default(),
                atom(items, "locked").is_some_and(|locked| locked == "yes"),
            ),
            group: groups.get(&uuid).cloned(),
            pads: pads.collect(),
            uuid,
        };
        footprints.insert(property(items, "Reference").unwrap_or_default(), placed);
    }
    footprints
}

/// The board's footprint with `reference`.
pub fn footprint(board: &str, reference: &str) -> Result<Placed> {
    let found = footprints(board).remove(reference);
    found.with_context(|| format!("Footprint {reference} not found"))
}

/// The board's top-level items of the `kinds`, as written.
pub fn items(board: &str, kinds: &[&str]) -> Vec<String> {
    let root = pcb_sexpr::parse(board).expect("a board that parses");
    let top = root.as_list().expect("a board").iter();
    top.filter(|node| tag(node).is_some_and(|kind| kinds.contains(&kind)))
        .map(|node| board[node.span.start..node.span.end].to_string())
        .collect()
}

/// The board's tracks and vias, as written.
pub fn tracks(board: &str) -> Vec<String> {
    items(board, &["segment", "arc", "via"])
}

/// What sync puts on a board, one line per item in file order: footprints
/// with their placement and pad nets, routing, zones, graphics and groups.
pub fn summary(board: &str) -> String {
    let root = pcb_sexpr::parse(board).expect("a board that parses");
    let top = root.as_list().expect("a board");
    // What a group's members are called.
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    for node in top {
        let (Some(items), Some(kind)) = (node.as_list(), tag(node)) else {
            continue;
        };
        let label = match kind {
            "footprint" => property(items, "Reference").unwrap_or_default(),
            "group" => format!("group:{}", items[1].as_atom().unwrap_or_default()),
            _ => kind.to_string(),
        };
        labels.insert(atom(items, "uuid").unwrap_or_default(), label);
    }
    let mut lines = Vec::new();
    for node in top {
        let Some(items) = node.as_list() else {
            continue;
        };
        let Some(kind) = tag(node) else { continue };
        let show = |name: &str| args(items, name).unwrap_or_else(|| "-".to_string());
        lines.push(match kind {
            "footprint" => {
                let reference = property(items, "Reference").unwrap_or_default();
                let pads: Vec<String> = pcb_sexpr::find_all_child_lists(items, "pad")
                    .into_iter()
                    .map(|pad| {
                        let pintype = atom(pad, "pintype").map(|t| format!("({t})"));
                        format!(
                            "{}={}{}",
                            pad[1].as_atom().unwrap_or_default(),
                            atom(pad, "net").unwrap_or_else(|| "-".to_string()),
                            pintype.unwrap_or_default()
                        )
                    })
                    .collect();
                let line = format!(
                    "footprint {reference} path={} fpid={} value={} at=({}) layer={} attr=({}) pads=[{}]",
                    property(items, "Path").unwrap_or_default(),
                    items[1].as_atom().unwrap_or_default(),
                    property(items, "Value").unwrap_or_default(),
                    show("at"),
                    show("layer"),
                    show("attr"),
                    pads.join(" "),
                );
                line
            }
            "segment" | "arc" => {
                format!(
                    "{kind} net={} layer={} ({}) -> ({})",
                    show("net"),
                    show("layer"),
                    show("start"),
                    show("end")
                )
            }
            "via" => {
                format!("via net={} layers={} ({})", show("net"), show("layers"), show("at"))
            }
            "zone" => {
                let layer = args(items, "layer").or_else(|| args(items, "layers"));
                format!(
                    "zone net={} layer={} priority={}",
                    show("net"),
                    layer.unwrap_or_default(),
                    show("priority")
                )
            }
            "group" => {
                let name = items[1].as_atom().unwrap_or_default();
                let members = pcb_sexpr::find_child_list(items, "members").unwrap_or_default();
                let mut members: Vec<&str> = members
                    .iter()
                    .skip(1)
                    .filter_map(Sexpr::as_atom)
                    .map(|uuid| labels.get(uuid).map_or("?", String::as_str))
                    .collect();
                members.sort();
                format!("group {name} members=[{}]", members.join(" "))
            }
            _ if kind.starts_with("gr_") || kind == "dimension" => {
                format!("{kind} layer={}", show("layer"))
            }
            _ => continue,
        });
    }
    lines.join("\n")
}
